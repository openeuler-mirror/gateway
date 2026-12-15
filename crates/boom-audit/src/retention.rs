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
//! 老化语义：分区覆盖 `[day, day+1)`，上界 ≤ now−max_age 即整区 DROP
//! （DETACH+DROP 单事务）。可见性硬保证——任何 age < max_age 的行必落
//! 在未回收分区；可见窗口 ∈ [max_age, max_age+1 天)，只多不少。

use std::collections::HashSet;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Days, FixedOffset, NaiveDate, Utc};
use serde::{Deserialize, Serialize};

use boom_db::{
    q, qs, prepare_migration_conn, run_ddl, Db, DbConnection, DbError, DbPool, Dialect,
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
    ("idx_request_log_p_key_hash", "ON boom_request_log (key_hash)"),
    ("idx_request_log_p_model", "ON boom_request_log (model)"),
    ("idx_request_log_p_model_name", "ON boom_request_log (model_name)"),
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

/// 量表改名后的落分区名（迁移后成为 `[MINVALUE, t0)` 分区）。
const LEGACY_TABLE: &str = "boom_request_log_legacy";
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

/// 能力探测缓存：0=未探测 1=支持 2=不支持。进程级一次——语法不支持是
/// 永久事实，不重试；重启进程重新探测。
static CAPABILITY: AtomicU8 = AtomicU8::new(0);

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

/// catalog 探测：boom_request_log 是否已是分区父表（relkind 'p'）。
/// 表不存在 / 探测出错 → false（迁移路径上幂等 DDL 兜底，语义与
/// `boom_db` 探针一致：探测绝不把本可成功的启动变成失败）。
pub(crate) async fn request_log_partitioned(conn: &mut DbConnection) -> bool {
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

/// catalog 快照：父表的全部子分区名（含 legacy 落分区，按名排序）。
async fn child_partitions(conn: &mut DbConnection) -> Result<Vec<String>, DbError> {
    let sql = r#"SELECT c.relname FROM pg_inherits i
         JOIN pg_class c ON c.oid = i.inhrelid
         WHERE i.inhparent = to_regclass($1) ORDER BY c.relname"#;
    Ok(qs::<String>(sql)
        .bind("boom_request_log")
        .fetch_all(&mut *conn)
        .await
        .unwrap_or_default())
}

/// 补齐未来分区：对 `today .. today+CREATE_AHEAD_DAYS` 逐日
/// `CREATE TABLE IF NOT EXISTS ... PARTITION OF`，竞态 / 与 legacy 边界
/// 重叠的 already-exists / overlap 报错吞掉（debug），其余错误上报。
/// 无锁并发安全：幂等 DDL 即正确性保证。CREATE PARTITION OF 对父表取
/// ACCESS EXCLUSIVE——走 migration 连接（lock_timeout 10s）防排队长查询
/// 时把 LogWriter 的写入无限期堵在锁队列后面。
async fn ensure_future_partitions(pool: &Db, now: DateTime<Utc>) -> Result<(), DbError> {
    let mut conn = prepare_migration_conn(pool).await?;
    ensure_future_partitions_by_conn(&mut conn, now).await
}

async fn ensure_future_partitions_by_conn(
    conn: &mut DbConnection,
    now: DateTime<Utc>,
) -> Result<(), DbError> {
    let existing: HashSet<NaiveDate> = child_partitions(conn)
        .await?
        .iter()
        .filter_map(|n| partition_day(n))
        .collect();
    // 日序列按北京日历日推进——与分区名后缀、迁移边界同一基准。
    let today = now.with_timezone(&policy_offset()).date_naive();
    for offset in 0..CREATE_AHEAD_DAYS {
        let Some(day) = today.checked_add_days(Days::new(offset as u64)) else {
            break;
        };
        if existing.contains(&day) {
            continue;
        }
        let Some(upper) = day.checked_add_days(Days::new(1)) else {
            break;
        };
        let name = day_partition_name(day);
        let sql = format!(
            "CREATE TABLE IF NOT EXISTS {name} PARTITION OF boom_request_log \
             FOR VALUES FROM ('{day} 00:00:00+00') TO ('{upper} 00:00:00+00')"
        );
        if let Err(e) = q(&sql).execute(&mut *conn).await {
            let msg = e.to_string();
            if msg.contains("already exists") || msg.contains("overlaps") {
                tracing::debug!(partition = %name, "partition create raced/overlapped: {msg}");
            } else {
                tracing::warn!(partition = %name, error = %msg, "partition create failed");
                return Err(e);
            }
        }
    }
    Ok(())
}

/// 老化回收：上界过期的日分区与 legacy 分区逐个 DETACH+DROP（单事务，
/// statement_timeout 10s——DETACH 对父表取 ACCESS EXCLUSIVE，超时上限
/// 把 LogWriter 的写入停顿限制在可感知的量级）。每个回收事务内抢事务级
/// advisory 锁——多实例同一时刻只有一个实例执行。另一实例抢先回收导致
/// 的 "is not a partition / does not exist" 吞掉。
async fn drop_expired(pool: &Db, max_age_days: i64) -> Result<usize, DbError> {
    let mut conn = pool.acquire().await?;
    let now = Utc::now();
    let names = child_partitions(&mut conn).await?;
    let mut dropped = 0usize;

    for name in names {
        let expired = match partition_day(&name) {
            Some(day) => partition_expired(day, now, max_age_days),
            // legacy 落分区：上界未知，用 MAX(created_at)（索引 O(1)）等效判定。
            None => {
                let sql = format!("SELECT MAX(created_at) FROM {LEGACY_TABLE}");
                let max: Option<DateTime<Utc>> = qs(sql)
                    .fetch_optional(&mut conn)
                    .await?
                    .flatten();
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
        let detach = format!("ALTER TABLE boom_request_log DETACH PARTITION {name}");
        let drop = format!("DROP TABLE {name}");
        let outcome = q(&detach).execute(&mut tx).await;
        let outcome = match outcome {
            Ok(_) => q(&drop).execute(&mut tx).await,
            Err(e) => Err(e),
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
    let t0 = format!(
        "{} 00:00:00+08:00",
        next_policy_midnight(Utc::now()).format("%Y-%m-%d")
    );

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
    // UPDATE EXCLUSIVE 不阻塞写入；迁移连接刻意只设 lock_timeout（不设
    // 语句超时）。
    Box::pin(run_ddl(conn, &ddl)).await?;
    tracing::info!(boundary = %t0, "boom_request_log migrated to partitioned table");

    ensure_future_partitions_by_conn(conn, Utc::now()).await?;
    Ok(ReconcileOutcome::Migrated)
}

/// 能力探测：用与迁移**完全相同的语法形状**建临时分区表再丢弃——
/// 直接对目标后端（含 GaussDB M 模式等 PG 兼容库）做诚实测试，
/// 不做版本号白名单。探测名带随机后缀避免多实例并发撞名。
async fn capability_verified(conn: &mut DbConnection) -> bool {
    match CAPABILITY.load(Ordering::Relaxed) {
        1 => return true,
        2 => return false,
        _ => {}
    }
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
                "declarative partitioning probe failed — retention refused on this backend"
            );
            false
        }
    };
    CAPABILITY.store(if verified { 1 } else { 2 }, Ordering::Relaxed);
    verified
}

/// 分区起始日 ← 分区名（legacy 分区无日期后缀 → None）。
fn partition_day(name: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(
        name.strip_prefix(PARTITION_NAME_PREFIX)?,
        "%Y%m%d",
    )
    .ok()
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
        assert_eq!(names.len(), 7, "parent must carry all 7 legacy index shapes");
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
}
