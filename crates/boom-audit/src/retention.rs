//! `boom_request_log` 分区化与老化（§3 表所有权：本 crate 独占该表全部
//! SQL/DDL，分区相关目录探测同样落在这里）。
//!
//! 对账器（reconciler）原语——无状态、幂等、无独立状态机存储：
//!   - 期望状态 = `boom_config` KV 策略（`enabled` / `max_age_days`，
//!     dashboard 写入 + revision 广播，≤5s 增量对账）；
//!   - 实际状态 = catalog 探测（relkind / 子分区清单 / 能力探测）；
//!   - 每轮"探测 → 补齐 → 回收"，多实例任意顺序执行结果一致。
//!
//! 迁移是**单事务原子翻转**（PG 事务性 DDL）：加 CHECK 约束 → VALIDATE
//! → 重命名 legacy → 建分区父表（LIKE 精确复制 31 列）→ 父表索引（空表
//! 瞬时）→ ATTACH（约束恰好蕴含分区边界，免全表扫描）。任一步失败整批
//! 回滚，量表原样保留，下一轮重试；不存在"约束残留"或"缺表窗口"等
//! 中间态。约束的 NOT VALID 语义保证加约束当刻起新写入即受检——而边界
//! 取次日北京时间午夜，任何"今天"写入天然满足，写入方全程无感。
//!
//! 后端形状（shape）：上述 PG 形状并非处处可用——openGauss/GaussDB 内核
//! 禁止裸 `PARTITION BY`（CREATE 时必须内联分区定义列表），且没有
//! ATTACH。能力探测先试 PG 形状，失败则对后端完整演练 openGauss 形状
//! 的每条生产语法（内联首分区建表 + ADD/DROP PARTITION + EXCHANGE +
//! pg_partition 清单），全过才宣称支持；演练结论（形状、ADD 括号形式、
//! 清单来源）进程级缓存。GaussDB 形状迁移：RENAME legacy → 对齐 EXCHANGE
//! 严格匹配（DROP 主键与旧索引）→ 建父表（内联 `[MINVALUE, t0)` 分区）
//! → EXCHANGE 零拷贝换入 legacy 数据 → 丢空壳 → 父表索引 → ANALYZE。
//! 两形状语义一致：北京日界、7 天预建、advisory 锁、单事务原子翻转。
//!
//! 老化语义：分区覆盖 `[day, day+1)`，上界 ≤ now−max_age 即整区 DROP
//! （DETACH+DROP 单事务）。可见性硬保证——任何 age < max_age 的行必落
//! 在未回收分区；可见窗口 ∈ [max_age, max_age+1 天)，只多不少。

use std::collections::HashSet;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Days, FixedOffset, NaiveDate, NaiveDateTime, Utc};
use serde::{Deserialize, Serialize};

use boom_db::{
    prepare_migration_conn, q, qa, qs, run_ddl, Db, DbConnection, DbError, DbPool, Dialect,
};

/// 策略 KV 的 JSON 形状。缺失/损坏 → Default（disabled 零动作，前向兼容：
/// 旧版本不认识该 KV，新版本见到缺失同样按未启用处理）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetentionConfig {
    pub enabled: bool,
    pub max_age_days: i64,
}

impl Default for RetentionConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_age_days: 30,
        }
    }
}

impl RetentionConfig {
    /// 解析 KV 值。`None` / 非 object / 字段缺失 / 类型不符 → 各自默认；
    /// `max_age_days` 钳制 1..=3650。
    pub fn from_kv(value: Option<serde_json::Value>) -> Self {
        let default = Self::default();
        let Some(map) = value.and_then(|v| v.as_object().cloned()) else {
            return default;
        };
        Self {
            enabled: map
                .get("enabled")
                .and_then(|v| v.as_bool())
                .unwrap_or(default.enabled),
            max_age_days: map
                .get("max_age_days")
                .and_then(|v| v.as_i64())
                .unwrap_or(default.max_age_days)
                .clamp(1, 3650),
        }
    }
}

/// 单轮对账结果——供调用方打日志/上报观测。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconcileOutcome {
    /// 量表 + 未启用：零动作。
    Inactive,
    /// 方言/能力不支持分区（MySQL arm、部分 PG 兼容库）——拒绝启用。
    Unsupported,
    /// 迁移会话锁被其他实例持有——本轮跳过。
    MigrationLocked,
    /// 完成了量表 → 分区表的一次性迁移。
    Migrated,
    /// 已分区稳态：补齐未来分区，启用时回收了 `dropped` 个过期分区。
    Maintained { dropped: usize },
}

impl ReconcileOutcome {
    pub fn describe(&self) -> String {
        match self {
            Self::Inactive => "inactive (plain table, retention disabled)".into(),
            Self::Unsupported => "partitioning unsupported on this dialect/backend".into(),
            Self::MigrationLocked => "migration locked by another instance".into(),
            Self::Migrated => "migrated boom_request_log to partitioned table".into(),
            Self::Maintained { dropped } => format!("maintained partitions, dropped {dropped}"),
        }
    }
}

/// 迁移后父表上的分区索引——定义必须与 legacy 量表既有索引**逐列一致**，
/// ATTACH 时 PG 才会自动把 legacy 分区的同名定义索引挂到父索引下（免重建）。
/// 索引名用 `idx_request_log_p_` 前缀：索引名 schema 级唯一，不能与 legacy
/// 撞名；legacy 索引 ATTACH 后保留原名继续服务。
const PARENT_INDEXES: &[(&str, &str)] = &[
    (
        "idx_request_log_p_created",
        "ON boom_request_log (created_at DESC)",
    ),
    (
        "idx_request_log_p_key_hash",
        "ON boom_request_log (key_hash)",
    ),
    ("idx_request_log_p_model", "ON boom_request_log (model)"),
    (
        "idx_request_log_p_model_name",
        "ON boom_request_log (model_name)",
    ),
    (
        "idx_request_log_p_created_apipath",
        "ON boom_request_log (created_at DESC, api_path)",
    ),
    (
        "idx_request_log_p_key_created",
        "ON boom_request_log (key_hash, created_at DESC)",
    ),
    (
        "idx_request_log_p_model_created",
        "ON boom_request_log (model, created_at DESC)",
    ),
];

/// 量表改名后的落分区名（迁移后成为 `[MINVALUE, t0)` 分区）。PG 形状下
/// 该表本体 ATTACH 为分区、保留此名；GaussDB 形状下仅作 RENAME 中转名。
const LEGACY_TABLE: &str = "boom_request_log_legacy";
/// GaussDB 形状迁移时内联首分区的名字：覆盖 `[MINVALUE, t0)`，承载 legacy
/// 全部存量数据（EXCHANGE 换入）。无日期后缀 → [`partition_day`] 返回
/// None，老化按 MAX(created_at) 等效判定。
const LEGACY_PARTITION: &str = "boom_request_log_p_legacy";
/// 日分区名前缀，后缀 `yyyymmdd` = 分区起始日（北京日历日——自有契约，
/// 用名字而非解析 pg_get_expr 拿边界）。
const PARTITION_NAME_PREFIX: &str = "boom_request_log_p_";
/// 预建未来分区天数：>=7 保证"降级回旧版本"窗口内旧二进制照样可用
/// （旧版对分区父表的 SELECT/INSERT 透明，无需感知分区存在）。
const CREATE_AHEAD_DAYS: i64 = 7;
/// 迁移互斥——会话级 advisory 锁（进程崩溃自动释放；显式解锁后才归还
/// 连接进池）。取值与 seed 锁同段 arbitrary-but-stable。
const MIGRATION_LOCK_KEY: i64 = 7_243_104_220;
/// 老化回收互斥——事务级 advisory 锁（每个 DROP 事务内抢锁）。
const AGING_LOCK_KEY: i64 = 7_243_104_221;
/// 迁移 CHECK 约束名（ATTACH 免扫描的证明约束，随事务原子生灭）。
const PRE_PARTITION_CHECK: &str = "boom_request_log_pre_partition";

/// 能力探测缓存：0=未探测 1=PG 形状 2=GaussDB 形状 3=不支持。进程级
/// 一次——语法不支持是永久事实，不重试；重启进程重新探测。
static CAPABILITY: AtomicU8 = AtomicU8::new(0);

/// 后端 DDL 形状。探测按 PG → GaussDB 顺序实测，首个全序列通过的胜出。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    /// PostgreSQL 原生：裸 `PARTITION BY` 空父表 + `ATTACH PARTITION`。
    Pg,
    /// openGauss/GaussDB 内核：CREATE 时内联分区定义列表 + ADD/DROP
    /// PARTITION + EXCHANGE，分区清单走 pg_partition。
    GaussDb,
}

/// 探测沉淀的形状细节。`add_paren`：ADD PARTITION 分区项是否括号包裹
/// （openGauss 语法图两种形式并存，实测择一缓存）；`listing_pg_partition`：
/// 分区清单来源（openGauss 内核的分区登记在 pg_partition，PG 系在
/// pg_inherits——探测以真实可查询为准，不做内核版本白名单）。
#[derive(Debug, Clone, Copy)]
struct ShapeProfile {
    shape: Shape,
    add_paren: bool,
    listing_pg_partition: bool,
}

const PG_PROFILE: ShapeProfile = ShapeProfile {
    shape: Shape::Pg,
    add_paren: false,
    listing_pg_partition: false,
};

static SHAPE: OnceLock<ShapeProfile> = OnceLock::new();

/// 探测结论（调用方保证 [`capability_verified`] 先行；未缓存时回退 PG
/// 形状——真 PG 上永远成立）。
fn shape_profile() -> ShapeProfile {
    SHAPE.get().copied().unwrap_or(PG_PROFILE)
}

/// 分区与老化的日历基准：固定北京时间（UTC+8）。分区日边界、分区名
/// 后缀、老化 cutoff 全部取北京日历日——运维的"昨天"与分区一一对应。
/// 固定偏移（非机器本地时区）：多实例对同一墙钟算出同一边界，不受
/// 各机器 TZ 影响。不做可配时区——分区边界创建后不可变，可配时区需要
/// 时代定格/桥接机制，复杂度远超收益。
fn policy_offset() -> FixedOffset {
    FixedOffset::east_opt(8 * 3600).expect("UTC+8 is a valid fixed offset")
}

/// 对账入口。单轮语义：探测实际状态 → 补齐/迁移 → 回收。
/// 参数收 owned（`Db` 是 Arc 句柄、`RetentionConfig` 两个标量）：调用方
/// 在 `tokio::spawn` 边界上传引用会触发 rustc auto-trait 推断误报
/// （"Send is not general enough"，rust-lang/rust#102211 一族），owned
/// 形状让 future 自持数据、无生命周期参数，检查可具体化。
pub async fn reconcile(pool: DbPool, config: RetentionConfig) -> Result<ReconcileOutcome, DbError> {
    if pool.dialect() != Dialect::Pg {
        return Ok(ReconcileOutcome::Unsupported);
    }
    let mut conn = pool.acquire().await?;
    let partitioned = request_log_partitioned(&mut conn).await;
    drop(conn);

    if !partitioned {
        if !config.enabled {
            return Ok(ReconcileOutcome::Inactive);
        }
        return migrate(&pool).await;
    }

    ensure_future_partitions(&pool, Utc::now()).await?;
    let dropped = if config.enabled {
        drop_expired(&pool, config.max_age_days).await?
    } else {
        0
    };
    Ok(ReconcileOutcome::Maintained { dropped })
}

/// 看板状态查询：能力支持 / 是否已分区 / 现有分区名清单。
pub struct PartitionStatus {
    pub supported: bool,
    pub partitioned: bool,
    pub partitions: Vec<String>,
}

pub async fn partition_status(pool: &Db) -> Result<PartitionStatus, DbError> {
    if pool.dialect() != Dialect::Pg {
        return Ok(PartitionStatus {
            supported: false,
            partitioned: false,
            partitions: Vec::new(),
        });
    }
    let mut conn = pool.acquire().await?;
    let supported = capability_verified(&mut conn).await;
    let partitioned = request_log_partitioned(&mut conn).await;
    let partitions = if partitioned {
        child_partitions(&mut conn).await?
    } else {
        Vec::new()
    };
    Ok(PartitionStatus {
        supported,
        partitioned,
        partitions,
    })
}

/// catalog 探测：boom_request_log 是否已是分区父表。PG 形状查 relkind 'p'；
/// GaussDB 形状查 pg_partition（openGauss 分区父表登记 parttype 'r'）。
/// 表不存在 / 探测出错 → false（迁移路径上幂等 DDL 兜底，语义与
/// `boom_db` 探针一致：探测绝不把本可成功的启动变成失败）。
pub(crate) async fn request_log_partitioned(conn: &mut DbConnection) -> bool {
    if !capability_verified(conn).await {
        return false;
    }
    match shape_profile().shape {
        Shape::Pg => {
            let sql = r#"SELECT c.relkind FROM pg_class c
                 WHERE c.oid = to_regclass($1) AND pg_table_is_visible(c.oid)"#;
            qs::<String>(sql)
                .bind("boom_request_log")
                .fetch_optional(&mut *conn)
                .await
                .ok()
                .flatten()
                .is_some_and(|k| k == "p")
        }
        Shape::GaussDb => qs::<bool>(
            "SELECT EXISTS (SELECT 1 FROM pg_partition \
             WHERE relname = $1 AND parttype = 'r')",
        )
        .bind("boom_request_log")
        .fetch_one(&mut *conn)
        .await
        .unwrap_or(false),
    }
}

/// 直查 catalog 的分区父表复核——不经能力缓存（探针"出错即 false"且能力
/// 结论进程级缓存，已分区父表可能被误判为 legacy，把阻塞索引构建打到
/// 分区父表上）。双形状并查：PG 原生 relkind 'p'；openGauss 内核分区
/// 父表 relkind 是 'r'，登记在 pg_partition（parttype='r'）。任一命中即
/// 分区父表；查询失败一律 false 走原路径（探测绝不把启动变成失败）。
pub(crate) async fn partitioned_parent_direct(conn: &mut DbConnection) -> bool {
    let pg_native = qs::<String>(
        r#"SELECT c.relkind FROM pg_class c
         WHERE c.oid = to_regclass($1) AND pg_table_is_visible(c.oid)"#,
    )
    .bind("boom_request_log")
    .fetch_optional(&mut *conn)
    .await
    .ok()
    .flatten()
    .is_some_and(|k| k == "p");
    if pg_native {
        return true;
    }
    qs::<bool>(
        "SELECT EXISTS (SELECT 1 FROM pg_partition \
         WHERE relname = $1 AND parttype = 'r')",
    )
    .bind("boom_request_log")
    .fetch_one(&mut *conn)
    .await
    .unwrap_or(false)
}

/// catalog 快照：父表的全部子分区名（含 legacy 落分区，按名排序）。
/// 清单来源按探测结论分派（pg_partition / pg_inherits）。
async fn child_partitions(conn: &mut DbConnection) -> Result<Vec<String>, DbError> {
    if !capability_verified(conn).await {
        return Ok(Vec::new());
    }
    let sql = if shape_profile().listing_pg_partition {
        "SELECT relname FROM pg_partition \
         WHERE parentid = $1::regclass AND parttype = 'p' ORDER BY relname"
    } else {
        "SELECT c.relname FROM pg_inherits i \
         JOIN pg_class c ON c.oid = i.inhrelid \
         WHERE i.inhparent = $1::regclass ORDER BY c.relname"
    };
    Ok(qs::<String>(sql)
        .bind("boom_request_log")
        .fetch_all(&mut *conn)
        .await
        .unwrap_or_default())
}

/// 补齐未来分区：对 `today .. today+CREATE_AHEAD_DAYS` 逐日建分区。PG 形状
/// `CREATE TABLE IF NOT EXISTS ... PARTITION OF`，already-exists / overlap
/// 报错吞掉（debug）；GaussDB 形状 `ADD PARTITION`（只能尾部追加，按天
/// 升序补齐即保持连续）。无锁并发安全：幂等 DDL 即正确性保证。建分区对
/// 父表取排他锁——走 migration 连接（lock_timeout 10s）防排队长查询时把
/// LogWriter 的写入无限期堵在锁队列后面。
async fn ensure_future_partitions(pool: &Db, now: DateTime<Utc>) -> Result<(), DbError> {
    let mut conn = prepare_migration_conn(pool).await?;
    ensure_future_partitions_by_conn(&mut conn, now, None).await
}

async fn ensure_future_partitions_by_conn(
    conn: &mut DbConnection,
    now: DateTime<Utc>,
    skip_before: Option<NaiveDate>,
) -> Result<(), DbError> {
    let names = child_partitions(conn).await?;
    let existing: HashSet<NaiveDate> = names.iter().filter_map(|n| partition_day(n)).collect();
    // 日序列按北京日历日推进——与分区名后缀、迁移边界同一基准。
    let today = now.with_timezone(&policy_offset()).date_naive();
    match shape_profile().shape {
        Shape::Pg => {
            // skip = legacy 上界日（首个日分区的起始日）：迁移路径显式传入；
            // 稳态从既有日分区名纯内存推导（pg_partition.boundaries 兜底仅
            // GaussDb 形状可达——PG 形状 legacy-only 边角由下方 overlap 吞错
            // 兜底，无源可推时"今天"必然与 legacy 包含重叠报错被吞、次日
            // 分区正常建成）。边界字面量必须 +08:00——与迁移边界 t0、
            // partition_expired 的北京日契约同一基准（+00 会造成 8 小时
            // 分区缺口与提前删除，两种都破坏可见窗口硬保证）。
            let skip = match skip_before {
                Some(d) => Some(d),
                None => names.iter().filter_map(|n| partition_day(n)).min(),
            };
            for offset in 0..CREATE_AHEAD_DAYS {
                let Some(day) = today.checked_add_days(Days::new(offset as u64)) else {
                    break;
                };
                if existing.contains(&day) || skip.is_some_and(|s| day < s) {
                    continue;
                }
                let Some(upper) = day.checked_add_days(Days::new(1)) else {
                    break;
                };
                let name = day_partition_name(day);
                let sql = format!(
                    "CREATE TABLE IF NOT EXISTS {name} PARTITION OF boom_request_log \
                     FOR VALUES FROM ('{day} 00:00:00+08:00') TO ('{upper} 00:00:00+08:00')"
                );
                if let Err(e) = q(&sql).execute(&mut *conn).await {
                    let msg = e.to_string();
                    // "overlap" 子串同时覆盖 PG 的 "would overlap" 与他处
                    // "overlaps"；可吞场景：另一实例抢先建成，或 legacy-only
                    // 边角下"今天"与 legacy 包含重叠。
                    if msg.contains("already exists") || msg.contains("overlap") {
                        tracing::debug!(partition = %name, "partition create raced/overlapped: {msg}");
                    } else {
                        tracing::warn!(partition = %name, error = %msg, "partition create failed");
                        return Err(e);
                    }
                }
            }
            Ok(())
        }
        Shape::GaussDb => {
            // skip 基准 = legacy 落分区上界的北京日：ADD 只能尾部追加，上界
            // 不大于既有末分区上界的分区无法创建（迁移刚完成时"今天"被
            // legacy 覆盖，正是此情形）。显式传入（迁移路径）优先；稳态从
            // 既有日分区推导（范围分区连续 → 首个日分区的起始日即 legacy
            // 上界日）；只有 legacy 分区时回读 pg_partition.boundaries。
            let skip = match skip_before {
                Some(d) => Some(d),
                None => legacy_covered_day(conn, &names).await?,
            };
            let missing = gaussdb_missing_days(&existing, today, skip);
            for day in missing {
                let Some(upper) = day.checked_add_days(Days::new(1)) else {
                    break;
                };
                let name = day_partition_name(day);
                let item = format!("PARTITION {name} VALUES LESS THAN ('{upper} 00:00:00+08:00')");
                let sql = gaussdb_add_sql(&item, shape_profile().add_paren);
                if let Err(e) = q(&sql).execute(&mut *conn).await {
                    // 竞态复核：清单里已出现即吞掉（另一实例抢先建成）；
                    // 否则如实上报。
                    let now_exists = child_partitions(conn).await?.contains(&name);
                    if now_exists {
                        tracing::debug!(partition = %name, "partition add raced: {}", e);
                    } else {
                        tracing::warn!(partition = %name, error = %e, "partition add failed");
                        return Err(e);
                    }
                }
            }
            Ok(())
        }
    }
}

/// GaussDB 形状 ADD PARTITION 语句（分区项是否括号包裹由探测实测决定）。
fn gaussdb_add_sql(item: &str, add_paren: bool) -> String {
    if add_paren {
        format!("ALTER TABLE boom_request_log ADD PARTITION ({item})")
    } else {
        format!("ALTER TABLE boom_request_log ADD {item}")
    }
}

/// GaussDB 形状的待建日序列：预建窗口 `today .. today+CREATE_AHEAD_DAYS`
/// 内缺的日，升序输出（ADD 只能尾部追加，升序补齐即保持连续）。跳过
/// legacy 覆盖到的日（上界不大于既有末分区上界，无法追加创建）。
fn gaussdb_missing_days(
    existing: &HashSet<NaiveDate>,
    today: NaiveDate,
    skip_before: Option<NaiveDate>,
) -> Vec<NaiveDate> {
    let mut missing = Vec::new();
    for offset in 0..CREATE_AHEAD_DAYS {
        let Some(day) = today.checked_add_days(Days::new(offset as u64)) else {
            break;
        };
        if existing.contains(&day) || skip_before.is_some_and(|s| day < s) {
            continue;
        }
        missing.push(day);
    }
    missing
}

/// legacy 落分区覆盖到的北京日（= 首个日分区的起始日）。无日分区时回读
/// pg_partition.boundaries（openGauss：范围分区上边界，unnest 摊平规避
/// 数组类型解码）；解析失败如实报错——静默跳过会让分区缺口无人补齐。
async fn legacy_covered_day(
    conn: &mut DbConnection,
    names: &[String],
) -> Result<Option<NaiveDate>, DbError> {
    if let Some(min) = names.iter().filter_map(|n| partition_day(n)).min() {
        return Ok(Some(min));
    }
    if !names.iter().any(|n| partition_day(n).is_none()) {
        return Ok(None); // 无 legacy 落分区，无需跳过
    }
    let rows: Vec<(String, String)> = qa("SELECT relname, unnest(boundaries) FROM pg_partition \
         WHERE parentid = $1::regclass AND parttype = 'p'")
    .bind("boom_request_log")
    .fetch_all(&mut *conn)
    .await?;
    for (relname, bound) in rows {
        if partition_day(&relname).is_some() {
            continue;
        }
        if let Some(day) = parse_bound_day(&bound) {
            return Ok(Some(day));
        }
    }
    Err(DbError::Configuration(
        "legacy partition upper bound unparseable from pg_partition.boundaries".into(),
    ))
}

/// 分区上界串 → 北京日。上界恒为某日午夜（带时区），其北京日历日即该
/// 分区"起始日"语义下的覆盖基准。时区后缀手工定位（openGauss 归一化形态
/// 不定：`+08` / `+08:00` / `+0800`、可带分数秒），只认带时区形态——
/// 无时区的串语义不明，宁可报错不做含糊假设。
fn parse_bound_day(s: &str) -> Option<NaiveDate> {
    let s = s.trim().trim_matches('"');
    // 日期部分恒为首 10 字符；时区符号只出现在其后的时间部分。
    let sign_idx = 10 + s.get(10..)?.find(['+', '-'])?;
    let (naive, tz) = s.split_at(sign_idx);
    let (h, m) = parse_tz_offset(tz)?;
    let offset = FixedOffset::east_opt(h * 3600 + m * 60)?;
    let naive = NaiveDateTime::parse_from_str(naive.trim_end(), "%Y-%m-%d %H:%M:%S%.f")
        .or_else(|_| NaiveDateTime::parse_from_str(naive, "%Y-%m-%d %H:%M:%S"))
        .ok()?;
    let utc_naive = naive - chrono::Duration::seconds(offset.local_minus_utc() as i64);
    Some(
        DateTime::<FixedOffset>::from_naive_utc_and_offset(utc_naive, offset)
            .with_timezone(&policy_offset())
            .date_naive(),
    )
}

/// 时区后缀 → (时, 分)。`+08` / `+08:00` / `+0800` 三形态。
fn parse_tz_offset(tz: &str) -> Option<(i32, i32)> {
    let (sign, rest) = match tz.as_bytes().first()? {
        b'+' => (1, &tz[1..]),
        b'-' => (-1, &tz[1..]),
        _ => return None,
    };
    let (h, m) = if let Some((h, m)) = rest.split_once(':') {
        (h, m)
    } else if rest.len() == 2 {
        (rest, "00")
    } else {
        (&rest[..2], &rest[2..])
    };
    let h: i32 = h.parse().ok()?;
    let m: i32 = m.parse().ok()?;
    Some((sign * h, sign * m))
}

/// 老化回收：上界过期的分区逐个回收（单事务，statement_timeout 10s——
/// 回收对父表取 ACCESS EXCLUSIVE，超时上限把 LogWriter 的写入停顿限制在
/// 可感知的量级）。PG 形状 DETACH+DROP 两步；GaussDB 形状 `DROP PARTITION`
/// 单语句直删。每个回收事务内抢事务级 advisory 锁——多实例同一时刻只有
/// 一个实例执行。另一实例抢先回收导致的 "is not a partition / does not
/// exist" 吞掉。
async fn drop_expired(pool: &Db, max_age_days: i64) -> Result<usize, DbError> {
    let mut conn = pool.acquire().await?;
    let now = Utc::now();
    let shape = shape_profile().shape;
    let names = child_partitions(&mut conn).await?;
    let mut dropped = 0usize;

    for name in names {
        let expired = match partition_day(&name) {
            Some(day) => partition_expired(day, now, max_age_days),
            // legacy 落分区：上界未知，用 MAX(created_at)（索引 O(1)）等效
            // 判定。openGauss 内核分区不能按 relname 直查，走 PARTITION()
            // 限定语法。
            None => {
                let sql = match shape {
                    Shape::Pg => format!("SELECT MAX(created_at) FROM {name}"),
                    Shape::GaussDb => {
                        format!("SELECT MAX(created_at) FROM boom_request_log PARTITION ({name})")
                    }
                };
                let max: Option<DateTime<Utc>> = qs(sql).fetch_optional(&mut conn).await?.flatten();
                match max {
                    Some(m) => m <= now - chrono::Duration::days(max_age_days),
                    None => continue, // 空分区留着无害
                }
            }
        };
        if !expired {
            continue;
        }

        let mut tx = boom_db::begin_with_timeout(pool).await?;
        let locked: bool = qs("SELECT pg_try_advisory_xact_lock($1)")
            .bind(AGING_LOCK_KEY)
            .fetch_one(&mut tx)
            .await?;
        if !locked {
            tx.rollback().await?;
            return Ok(dropped); // 另一实例在回收，本轮收工
        }
        let outcome = match shape {
            Shape::Pg => {
                let detach = format!("ALTER TABLE boom_request_log DETACH PARTITION {name}");
                match q(&detach).execute(&mut tx).await {
                    Ok(_) => q(format!("DROP TABLE {name}")).execute(&mut tx).await,
                    Err(e) => Err(e),
                }
            }
            Shape::GaussDb => {
                q(format!(
                    "ALTER TABLE boom_request_log DROP PARTITION {name}"
                ))
                .execute(&mut tx)
                .await
            }
        };
        match outcome {
            Ok(_) => {
                tx.commit().await?;
                dropped += 1;
                tracing::info!(partition = %name, "aged-out partition dropped");
            }
            Err(e) => {
                tx.rollback().await?;
                if droppable_race(&e.to_string()) {
                    tracing::debug!(partition = %name, "partition already dropped: {}", e);
                } else {
                    tracing::error!(partition = %name, error = %e, "partition drop failed");
                    return Err(e);
                }
            }
        }
    }
    Ok(dropped)
}

/// 并发回收竞态的可吞错误形态（另一实例已 DETACH/DROP）。
fn droppable_race(msg: &str) -> bool {
    msg.contains("is not a partition") || msg.contains("does not exist")
}

/// 一次性迁移（量表 → 分区表）。会话级 advisory 锁互斥，锁内：
/// 能力探测 → 单事务原子翻转（隐式事务：simple-query 多语句全有全无）。
async fn migrate(pool: &Db) -> Result<ReconcileOutcome, DbError> {
    let mut conn = prepare_migration_conn(pool).await?;
    // 主池连接建立时已带 session 级 statement_timeout=15s（boom-db pool
    // 守卫，after_connect set_config）——会杀掉大表 VALIDATE CONSTRAINT
    //（分钟级，见 migrate_pg 注释）。迁移连接显式解除语句超时；个别
    // 兼容库拒 SET 时仅告警退化为池默认。仅本连接生效——归还池后该
    // 连接保留 0 超时直至生命周期回收，与 lock_timeout SET 同款模式。
    if let Err(e) = q("SET statement_timeout = 0").execute(&mut conn).await {
        tracing::warn!(
            "SET statement_timeout=0 failed on migration connection: {}",
            e
        );
    }

    let locked: bool = qs("SELECT pg_try_advisory_lock($1)")
        .bind(MIGRATION_LOCK_KEY)
        .fetch_one(&mut conn)
        .await?;
    if !locked {
        return Ok(ReconcileOutcome::MigrationLocked);
    }

    let result = migrate_locked(&mut conn).await;
    // 所有路径显式解锁后再把连接归还池——池连接不得携带会话锁。
    let _: Result<bool, _> = qs("SELECT pg_advisory_unlock($1)")
        .bind(MIGRATION_LOCK_KEY)
        .fetch_one(&mut conn)
        .await;
    result
}

async fn migrate_locked(conn: &mut DbConnection) -> Result<ReconcileOutcome, DbError> {
    if !capability_verified(conn).await {
        return Ok(ReconcileOutcome::Unsupported);
    }
    // 能力探测通过后再看一次实际状态：等待锁期间可能已被其他实例迁移。
    if request_log_partitioned(conn).await {
        return Ok(ReconcileOutcome::Migrated);
    }

    // 迁移边界 = 明日北京时间午夜：约束生效当刻起新写入受检，而"今天"
    // （北京日）的 created_at 天然 < 明日——写入方全程无感；迁移期间持续
    // 写入的行全部落进 legacy 分区（< t0），无丢行窗口。
    let t0_day = next_policy_midnight(Utc::now());
    let t0 = format!("{} 00:00:00+08:00", t0_day.format("%Y-%m-%d"));

    match shape_profile().shape {
        Shape::Pg => migrate_pg(conn, &t0).await?,
        Shape::GaussDb => migrate_gaussdb(conn, &t0).await?,
    }
    tracing::info!(boundary = %t0, "boom_request_log migrated to partitioned table");

    ensure_future_partitions_by_conn(conn, Utc::now(), Some(t0_day)).await?;
    Ok(ReconcileOutcome::Migrated)
}

/// PG 形状迁移：CHECK 证明约束 → RENAME → 建空父表 → 父表索引 → ATTACH
/// 零拷贝挂入 legacy。单事务原子翻转。
async fn migrate_pg(conn: &mut DbConnection, t0: &str) -> Result<(), DbError> {
    let mut ddl = format!(
        "ALTER TABLE boom_request_log RENAME TO {LEGACY_TABLE};
         ALTER TABLE {LEGACY_TABLE} ADD CONSTRAINT {PRE_PARTITION_CHECK}
             CHECK (created_at < '{t0}') NOT VALID;
         ALTER TABLE {LEGACY_TABLE} VALIDATE CONSTRAINT {PRE_PARTITION_CHECK};
         CREATE TABLE boom_request_log (LIKE {LEGACY_TABLE} INCLUDING DEFAULTS)
             PARTITION BY RANGE (created_at);\n"
    );
    for (index_name, index_def) in PARENT_INDEXES {
        ddl.push_str(&format!(
            "CREATE INDEX IF NOT EXISTS {index_name} {index_def};\n"
        ));
    }
    ddl.push_str(&format!(
        "ALTER TABLE boom_request_log ATTACH PARTITION {LEGACY_TABLE} \
         FOR VALUES FROM (MINVALUE) TO ('{t0}');"
    ));
    // run_ddl 走 simple-query 协议：多语句隐式包裹为单事务，任一步失败
    // 整批回滚，量表原样保留。VALIDATE 在大表上可能耗时数分钟——SHARE
    // UPDATE EXCLUSIVE 不阻塞写入；迁移连接显式 SET statement_timeout=0
    // 抵消主池的 15s 会话守卫（仅 lock_timeout 限锁等待）。GaussDB 形状
    // 同走 run_ddl 单事务（EXCHANGE 等分区 DDL 均事务性；若个别版本在
    // 事务块内拒绝，失败即整批回滚，可观测）。
    run_ddl(conn, &ddl).await
}

/// GaussDB 形状迁移：openGauss 内核禁止裸 `PARTITION BY` 与 ATTACH——
/// 内联首分区承载 `[MINVALUE, t0)`，legacy 数据经 EXCHANGE 零拷贝换入。
/// EXCHANGE 要求列/索引/表约束**个数与定义严格一致**（openGauss 文档
/// 条款）：主键与旧索引先 DROP 对齐，交换后再以父表索引重建。单事务
/// 原子翻转，catalog 读取驱动 DROP 清单（不赌 IF EXISTS 语法面）。
async fn migrate_gaussdb(conn: &mut DbConnection, t0: &str) -> Result<(), DbError> {
    let pk: Option<String> = qs::<String>(
        "SELECT conname FROM pg_constraint \
         WHERE conrelid = $1::regclass AND contype = 'p'",
    )
    .bind("boom_request_log")
    .fetch_optional(&mut *conn)
    .await?;
    let legacy_indexes: Vec<String> = qs::<String>(
        "SELECT indexname FROM pg_indexes \
         WHERE schemaname = current_schema() AND tablename = $1 ORDER BY indexname",
    )
    .bind("boom_request_log")
    .fetch_all(&mut *conn)
    .await?;
    run_ddl(
        conn,
        &gaussdb_migration_ddl(t0, pk.as_deref(), &legacy_indexes),
    )
    .await
}

/// GaussDB 形状迁移 DDL 构造（纯函数，单测覆盖语句顺序）。
fn gaussdb_migration_ddl(t0: &str, pk: Option<&str>, legacy_indexes: &[String]) -> String {
    let mut ddl = format!("ALTER TABLE boom_request_log RENAME TO {LEGACY_TABLE};\n");
    if let Some(pk) = pk {
        ddl.push_str(&format!(
            "ALTER TABLE {LEGACY_TABLE} DROP CONSTRAINT {pk};\n"
        ));
    }
    for idx in legacy_indexes {
        ddl.push_str(&format!("DROP INDEX {idx};\n"));
    }
    ddl.push_str(&format!(
        "CREATE TABLE boom_request_log (LIKE {LEGACY_TABLE} INCLUDING DEFAULTS) \
         PARTITION BY RANGE (created_at) \
         (PARTITION {LEGACY_PARTITION} VALUES LESS THAN ('{t0}'));\n\
         ALTER TABLE boom_request_log EXCHANGE PARTITION ({LEGACY_PARTITION}) \
         WITH TABLE {LEGACY_TABLE};\n\
         DROP TABLE {LEGACY_TABLE};\n"
    ));
    for (index_name, index_def) in PARENT_INDEXES {
        ddl.push_str(&format!("CREATE INDEX {index_name} {index_def};\n"));
    }
    ddl.push_str("ANALYZE boom_request_log;");
    ddl
}

/// 能力探测：先试 PG 形状（与迁移完全相同的语法形状建临时分区表再丢弃），
/// 失败则对 openGauss/GaussDB 内核跑完整演练序列——生产路径要用到的每条
/// 语法（内联首分区建表、ADD/DROP PARTITION、EXCHANGE、pg_partition 清单）
/// 逐一实测，全过才缓存 GaussDB 形状。直接对目标后端做诚实测试，不做
/// 版本号白名单。探测名带随机后缀避免多实例并发撞名。
async fn capability_verified(conn: &mut DbConnection) -> bool {
    match CAPABILITY.load(Ordering::Relaxed) {
        1 | 2 => return true,
        3 => return false,
        _ => {}
    }
    let profile = probe_shape(conn).await;
    let code = match profile {
        Some(p) => {
            let _ = SHAPE.set(p); // 并发探测竞态：后来者静默让位，结论等价
            match p.shape {
                Shape::Pg => 1,
                Shape::GaussDb => 2,
            }
        }
        None => 3,
    };
    CAPABILITY.store(code, Ordering::Relaxed);
    code != 3
}

async fn probe_shape(conn: &mut DbConnection) -> Option<ShapeProfile> {
    if probe_pg_shape(conn).await {
        return Some(PG_PROFILE);
    }
    probe_gaussdb_shape(conn).await
}

/// PG 形状探针：裸 `PARTITION BY` 建空分区父表（迁移同形状）。
async fn probe_pg_shape(conn: &mut DbConnection) -> bool {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let scratch = format!("boom_request_log_cap_probe_{nanos}");
    let create = format!(
        "CREATE TABLE {scratch} (LIKE boom_request_log INCLUDING DEFAULTS) \
         PARTITION BY RANGE (created_at)"
    );
    let verified = match q(&create).execute(&mut *conn).await {
        Ok(_) => {
            let _ = q(format!("DROP TABLE {scratch}")).execute(&mut *conn).await;
            true
        }
        Err(e) => {
            tracing::warn!(
                error = %e,
                "declarative partitioning probe failed — trying GaussDB shape"
            );
            false
        }
    };
    verified
}

/// openGauss/GaussDB 形状探针：全序列演练。任一步失败 → best-effort 清理
/// 后返回 None（落到"不支持"）。两侧 scratch 列严格一致、无索引无约束，
/// 满足 EXCHANGE 的严格匹配条款。
async fn probe_gaussdb_shape(conn: &mut DbConnection) -> Option<ShapeProfile> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let parent = format!("boom_request_log_cap_g_{nanos}");
    let child = format!("boom_request_log_cap_c_{nanos}");

    let result = probe_gaussdb_steps(conn, &parent, &child).await;
    // 失败路径同样清理 scratch；均 best-effort。
    let _ = q(format!("DROP TABLE IF EXISTS {parent}"))
        .execute(&mut *conn)
        .await;
    let _ = q(format!("DROP TABLE IF EXISTS {child}"))
        .execute(&mut *conn)
        .await;
    if result.is_none() {
        tracing::warn!(
            "GaussDB-shaped partitioning probe failed — retention refused on this backend"
        );
    }
    result
}

async fn probe_gaussdb_steps(
    conn: &mut DbConnection,
    parent: &str,
    child: &str,
) -> Option<ShapeProfile> {
    // 1) 建分区表：内联分区定义列表（openGauss 语法要求），LIKE 与迁移同形状。
    if let Err(e) = q(format!(
        "CREATE TABLE {parent} (LIKE boom_request_log INCLUDING DEFAULTS) \
         PARTITION BY RANGE (created_at) \
         (PARTITION pp0 VALUES LESS THAN ('2030-01-01 00:00:00+08'))"
    ))
    .execute(&mut *conn)
    .await
    {
        tracing::warn!(error = %e, "gaussdb probe: create partitioned table failed");
        return None;
    }
    // 2) ADD PARTITION：语法图两种形式并存，实测择一缓存。
    let item = "PARTITION pp1 VALUES LESS THAN ('2031-01-01 00:00:00+08')";
    let add_paren = if q(format!("ALTER TABLE {parent} ADD {item}"))
        .execute(&mut *conn)
        .await
        .is_ok()
    {
        false
    } else if q(format!("ALTER TABLE {parent} ADD PARTITION ({item})"))
        .execute(&mut *conn)
        .await
        .is_ok()
    {
        true
    } else {
        tracing::warn!("gaussdb probe: ADD PARTITION rejected in both forms");
        return None;
    };
    // 3) 分区清单来源：pg_partition（openGauss）或 pg_inherits（PG 系），
    //    以真实可查到 2 个分区为准。父表 OID 解析用 `$1::regclass`（9.2
    //    内核原生 cast，官方文档同款）而非 `to_regclass()`（PG 9.4 才有，
    //    openGauss 内核无此函数）。两侧查询失败/行数异常均如实记日志——
    //    清单来源选错会让补齐/老化全链路失明，不能吞。
    let pgpart = qs::<String>(
        "SELECT relname FROM pg_partition \
         WHERE parentid = $1::regclass AND parttype = 'p' ORDER BY relname",
    )
    .bind(parent)
    .fetch_all(&mut *conn)
    .await;
    let mut listing_pg_partition = false;
    let mut listed = false;
    match pgpart {
        Ok(rows) if rows.len() == 2 => {
            listing_pg_partition = true;
            listed = true;
        }
        Ok(rows) => tracing::warn!(
            count = rows.len(),
            "gaussdb probe: pg_partition listing unexpected count"
        ),
        Err(e) => tracing::warn!(error = %e, "gaussdb probe: pg_partition listing query failed"),
    }
    if !listed {
        let inherits = qs::<String>(
            "SELECT c.relname FROM pg_inherits i \
             JOIN pg_class c ON c.oid = i.inhrelid \
             WHERE i.inhparent = $1::regclass ORDER BY c.relname",
        )
        .bind(parent)
        .fetch_all(&mut *conn)
        .await;
        match inherits {
            Ok(rows) if rows.len() == 2 => listed = true,
            Ok(rows) => tracing::warn!(
                count = rows.len(),
                "gaussdb probe: pg_inherits listing unexpected count"
            ),
            Err(e) => {
                tracing::warn!(error = %e, "gaussdb probe: pg_inherits listing query failed")
            }
        }
    }
    if !listed {
        tracing::warn!("gaussdb probe: partition listing visible in neither catalog");
        return None;
    }
    // 4) DROP PARTITION。
    if let Err(e) = q(format!("ALTER TABLE {parent} DROP PARTITION pp1"))
        .execute(&mut *conn)
        .await
    {
        tracing::warn!(error = %e, "gaussdb probe: DROP PARTITION failed");
        return None;
    }
    // 5) EXCHANGE：普通表与分区身份互换（迁移的 legacy 零拷贝换入路径）。
    if let Err(e) = q(format!(
        "CREATE TABLE {child} (LIKE boom_request_log INCLUDING DEFAULTS)"
    ))
    .execute(&mut *conn)
    .await
    {
        tracing::warn!(error = %e, "gaussdb probe: create exchange table failed");
        return None;
    }
    if let Err(e) = q(format!(
        "ALTER TABLE {parent} EXCHANGE PARTITION (pp0) WITH TABLE {child}"
    ))
    .execute(&mut *conn)
    .await
    {
        tracing::warn!(error = %e, "gaussdb probe: EXCHANGE PARTITION failed");
        return None;
    }
    Some(ShapeProfile {
        shape: Shape::GaussDb,
        add_paren,
        listing_pg_partition,
    })
}

/// 分区起始日 ← 分区名（legacy 分区无日期后缀 → None）。
fn partition_day(name: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(name.strip_prefix(PARTITION_NAME_PREFIX)?, "%Y%m%d").ok()
}

fn day_partition_name(day: NaiveDate) -> String {
    format!("{PARTITION_NAME_PREFIX}{}", day.format("%Y%m%d"))
}

/// 迁移边界日 = 北京时间的明天（t0 = 该日 00:00+08:00）。
fn next_policy_midnight(now: DateTime<Utc>) -> NaiveDate {
    now.with_timezone(&policy_offset())
        .date_naive()
        .checked_add_days(Days::new(1))
        .unwrap_or_else(|| now.with_timezone(&policy_offset()).date_naive())
}

/// 回收判定：分区覆盖 `[day, day+1)`（北京日），上界 ≤ now−max_age 即
/// 整区过期。可见性硬保证：age < max_age 的行 created_at > now−max_age
/// ≥ 分区上界，必不在被回收分区里。
fn partition_expired(day: NaiveDate, now: DateTime<Utc>, max_age_days: i64) -> bool {
    let cutoff = (now - chrono::Duration::days(max_age_days))
        .with_timezone(&policy_offset())
        .date_naive();
    day < cutoff // day+1 ≤ cutoff ⟺ day < cutoff（日期粒度）
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn from_kv_defaults_on_absent_or_malformed() {
        assert_eq!(RetentionConfig::from_kv(None), RetentionConfig::default());
        assert_eq!(
            RetentionConfig::from_kv(Some(serde_json::json!("garbage"))),
            RetentionConfig::default()
        );
        assert_eq!(
            RetentionConfig::from_kv(Some(serde_json::json!({}))),
            RetentionConfig::default()
        );
        assert_eq!(
            RetentionConfig::from_kv(Some(serde_json::json!({"enabled": "yes"}))),
            RetentionConfig::default()
        );
    }

    #[test]
    fn from_kv_parses_and_clamps() {
        let cfg = RetentionConfig::from_kv(Some(serde_json::json!(
            {"enabled": true, "max_age_days": 7}
        )));
        assert!(cfg.enabled);
        assert_eq!(cfg.max_age_days, 7);
        // 未给 enabled → disabled（字段各自默认，不做隐式联动）。
        let cfg = RetentionConfig::from_kv(Some(serde_json::json!({"max_age_days": 7})));
        assert!(!cfg.enabled);
        assert_eq!(cfg.max_age_days, 7);
        let cfg = RetentionConfig::from_kv(Some(serde_json::json!(
            {"enabled": true, "max_age_days": 0}
        )));
        assert_eq!(cfg.max_age_days, 1);
        let cfg = RetentionConfig::from_kv(Some(serde_json::json!(
            {"enabled": true, "max_age_days": 99999}
        )));
        assert_eq!(cfg.max_age_days, 3650);
    }

    #[test]
    fn partition_name_roundtrip_and_legacy() {
        let day = NaiveDate::from_ymd_opt(2026, 12, 15).unwrap();
        let name = day_partition_name(day);
        assert_eq!(name, "boom_request_log_p_20261215");
        assert_eq!(partition_day(&name), Some(day));
        assert_eq!(partition_day("boom_request_log_legacy"), None);
        assert_eq!(partition_day("boom_request_log_p_garbage"), None);
        assert_eq!(partition_day("boom_request_log_p_20269999"), None);
    }

    #[test]
    fn expired_boundary_respects_visibility_guarantee() {
        let now = Utc.with_ymd_and_hms(2026, 12, 20, 12, 0, 0).unwrap();
        let d19 = NaiveDate::from_ymd_opt(2026, 12, 19).unwrap();
        let d18 = NaiveDate::from_ymd_opt(2026, 12, 18).unwrap();
        let d10 = NaiveDate::from_ymd_opt(2026, 12, 10).unwrap();
        // max_age=1：cutoff = 12-19；d19 上界 12-20 00:00 > cutoff → 保留
        // （d19 23:59 写入的行此刻 age=12h < 1 天，必须在）。
        assert!(!partition_expired(d19, now, 1));
        assert!(partition_expired(d18, now, 1));
        assert!(partition_expired(d10, now, 1));
        // max_age=30：全部保留。
        assert!(!partition_expired(d10, now, 30));
    }

    #[test]
    fn parent_indexes_match_legacy_definitions_and_names_unique() {
        let mut names = HashSet::new();
        for (name, def) in PARENT_INDEXES {
            assert!(names.insert(*name), "duplicate parent index name: {name}");
            assert!(name.starts_with("idx_request_log_p_"), "bad prefix: {name}");
            assert!(def.starts_with("ON boom_request_log ("), "bad def: {def}");
        }
        assert_eq!(
            names.len(),
            7,
            "parent must carry all 7 legacy index shapes"
        );
        // 定义列清单必须与 legacy 既有索引逐列一致（ATTACH 自动挂载的前提）。
        let expected_defs: HashSet<&str> = [
            "ON boom_request_log (created_at DESC)",
            "ON boom_request_log (key_hash)",
            "ON boom_request_log (model)",
            "ON boom_request_log (model_name)",
            "ON boom_request_log (created_at DESC, api_path)",
            "ON boom_request_log (key_hash, created_at DESC)",
            "ON boom_request_log (model, created_at DESC)",
        ]
        .into_iter()
        .collect();
        let actual_defs: HashSet<&str> = PARENT_INDEXES.iter().map(|(_, d)| *d).collect();
        assert_eq!(actual_defs, expected_defs);
    }

    #[test]
    fn next_policy_midnight_follows_beijing_day() {
        // UTC 12-14 23:59:59 = 北京 12-15 07:59 → 北京"明天" = 12-16。
        let now = Utc.with_ymd_and_hms(2026, 12, 14, 23, 59, 59).unwrap();
        assert_eq!(
            next_policy_midnight(now),
            NaiveDate::from_ymd_opt(2026, 12, 16).unwrap()
        );
        // UTC 12-14 16:00:00 = 北京 12-15 00:00（北京日翻转点）→ 明天 12-16。
        let now = Utc.with_ymd_and_hms(2026, 12, 14, 16, 0, 0).unwrap();
        assert_eq!(
            next_policy_midnight(now),
            NaiveDate::from_ymd_opt(2026, 12, 16).unwrap()
        );
        // UTC 12-15 15:59:59 = 北京 12-15 23:59:59 → 明天仍是 12-16。
        let now = Utc.with_ymd_and_hms(2026, 12, 15, 15, 59, 59).unwrap();
        assert_eq!(
            next_policy_midnight(now),
            NaiveDate::from_ymd_opt(2026, 12, 16).unwrap()
        );
    }

    #[test]
    fn expired_boundary_is_beijing_calendar_day() {
        // 北京日历日基准的判别时刻：UTC 12-20 16:30 = 北京 12-21 00:30。
        // max_age=1 → cutoff = 北京 12-20；北京日 12-19 分区（含"北京昨天
        // 凌晨"段）此刻整区过期——UTC 基准会把它留到次日，这正是两基准
        // 的差异所在。
        let now = Utc.with_ymd_and_hms(2026, 12, 20, 16, 30, 0).unwrap();
        let d19 = NaiveDate::from_ymd_opt(2026, 12, 19).unwrap();
        let d20 = NaiveDate::from_ymd_opt(2026, 12, 20).unwrap();
        assert!(partition_expired(d19, now, 1));
        assert!(!partition_expired(d20, now, 1));
        // 一般可见性保证（北京视角）：CST 12-20 20:00（= UTC 12-20 12:00），
        // cutoff = 北京 12-19 → 北京"昨天"(12-19)分区整区可见——昨天
        // 23:59 写入的行此刻 age=20h < 1 天，必须在。
        let now = Utc.with_ymd_and_hms(2026, 12, 20, 12, 0, 0).unwrap();
        assert!(!partition_expired(d20, now, 1));
        assert!(!partition_expired(d19, now, 1));
    }

    #[test]
    fn gaussdb_migration_ddl_orders_exchange_sequence() {
        let ddl = gaussdb_migration_ddl(
            "2026-12-16 00:00:00+08:00",
            Some("boom_request_log_pkey"),
            &[
                "idx_request_log_created".into(),
                "idx_request_log_key_hash".into(),
                "idx_request_log_model".into(),
            ],
        );
        let pos = |needle: &str| {
            ddl.find(needle)
                .unwrap_or_else(|| panic!("missing: {needle}"))
        };
        // 顺序：RENAME → 主键/索引对齐（EXCHANGE 严格匹配）→ 内联首分区
        // CREATE → EXCHANGE 零拷贝换入 → 空壳 DROP → 父表索引 → ANALYZE。
        assert!(
            pos("RENAME TO boom_request_log_legacy") < pos("DROP CONSTRAINT boom_request_log_pkey")
        );
        assert!(pos("DROP CONSTRAINT") < pos("DROP INDEX idx_request_log_created"));
        assert!(
            pos("DROP INDEX idx_request_log_model") < pos("(PARTITION boom_request_log_p_legacy")
        );
        assert!(
            pos("(PARTITION boom_request_log_p_legacy VALUES LESS THAN ('2026-12-16 00:00:00+08:00'))")
                < pos("EXCHANGE PARTITION")
        );
        assert!(
            pos(
                "EXCHANGE PARTITION (boom_request_log_p_legacy) WITH TABLE boom_request_log_legacy"
            ) < pos("DROP TABLE boom_request_log_legacy")
        );
        assert!(
            pos("DROP TABLE boom_request_log_legacy")
                < pos("CREATE INDEX idx_request_log_p_created")
        );
        assert!(pos("CREATE INDEX idx_request_log_p_model_created") < pos("ANALYZE"));
        assert_eq!(ddl.matches("CREATE INDEX").count(), 7);
        assert_eq!(ddl.matches("EXCHANGE PARTITION").count(), 1);
        assert!(ddl.contains("PARTITION BY RANGE (created_at)"));
        // 无主键的量表：不产生 DROP CONSTRAINT 语句。
        let ddl = gaussdb_migration_ddl("2026-12-16 00:00:00+08:00", None, &[]);
        assert!(!ddl.contains("DROP CONSTRAINT"));
    }

    #[test]
    fn gaussdb_add_partition_statement_forms() {
        let day = NaiveDate::from_ymd_opt(2026, 12, 16).unwrap();
        let name = day_partition_name(day);
        let upper = day.checked_add_days(Days::new(1)).unwrap();
        let item = format!("PARTITION {name} VALUES LESS THAN ('{upper} 00:00:00+08:00')");
        assert_eq!(
            gaussdb_add_sql(&item, false),
            "ALTER TABLE boom_request_log ADD PARTITION boom_request_log_p_20261216 \
             VALUES LESS THAN ('2026-12-17 00:00:00+08:00')"
        );
        assert_eq!(
            gaussdb_add_sql(&item, true),
            "ALTER TABLE boom_request_log ADD PARTITION \
             (PARTITION boom_request_log_p_20261216 VALUES LESS THAN ('2026-12-17 00:00:00+08:00'))"
        );
    }

    #[test]
    fn gaussdb_missing_days_ascending_and_skip_covered() {
        let day = |d| NaiveDate::from_ymd_opt(2026, 12, d).unwrap();
        let today = day(19);
        let mut existing = HashSet::new();
        existing.insert(day(15)); // 仅存的日分区 = legacy 上界日
        existing.insert(day(19));
        // skip_before=12-15：15 之前的日不可追加创建；19 已存在跳过；
        // 20..=25 升序补齐。
        let missing = gaussdb_missing_days(&existing, today, Some(day(15)));
        assert_eq!(
            missing,
            vec![day(20), day(21), day(22), day(23), day(24), day(25)]
        );
        // 无既有日分区 + skip=None（调用方兜底推导失败不该发生；None 视为不跳过）。
        let missing = gaussdb_missing_days(&HashSet::new(), today, None);
        assert_eq!(
            missing,
            vec![
                day(19),
                day(20),
                day(21),
                day(22),
                day(23),
                day(24),
                day(25)
            ]
        );
    }

    #[test]
    fn parse_bound_day_accepts_tz_forms_only() {
        // 上界串来自 pg_partition.boundaries（时区归一化形态不定），
        // 带时区的按北京日历日解析。
        let d = parse_bound_day("2026-12-15 16:00:00+00").unwrap(); // = 北京 12-16
        assert_eq!(d, NaiveDate::from_ymd_opt(2026, 12, 16).unwrap());
        let d = parse_bound_day("2026-12-16 00:00:00+08").unwrap();
        assert_eq!(d, NaiveDate::from_ymd_opt(2026, 12, 16).unwrap());
        let d = parse_bound_day("\"2026-12-16 00:00:00.5+08\"").unwrap();
        assert_eq!(d, NaiveDate::from_ymd_opt(2026, 12, 16).unwrap());
        // 无时区语义不明 → 拒绝（宁可报错不假设）。
        assert_eq!(parse_bound_day("2026-12-16 00:00:00"), None);
        assert_eq!(parse_bound_day("garbage"), None);
    }
}
