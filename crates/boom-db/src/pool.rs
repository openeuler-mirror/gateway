//! 连接池构建与会话守卫。
//!
//! 本进程打开的每个池都必须经过超时守卫：
//! 只有 `acquire_timeout`（有界 checkout）而没有语句/锁超时守卫时，
//! 一处 GaussDB 行锁等待或卡死的语句就会把调用方永远挂住——而
//! AdminCommand 曾经是全命令通道，一条卡死就能冻结整个控制平面。
//!
//! 三层守卫（PG）：
//! - `statement_timeout`：连接建立后任何单条查询的时限，错误上抛而非挂死。
//! - `lock_timeout`：把"无限等待别的事务的行锁"（多实例热点行：
//!   `boom_router_policy`、`boom_config` KV）变成看板可展示的快速失败。
//! - `idle_in_transaction_session_timeout`（仅主池）：释放进程内僵尸
//!   事务持有的锁。
//!
//! MySql arm 的等价守卫（语义差异如实标注）：
//! - `max_execution_time`：**仅 SELECT 生效**（MySQL 限制），写语句
//!   无语句级时限；
//! - `innodb_lock_wait_timeout`：行锁等待（默认 50s → 5s/迁移 10s）；
//! - `time_zone = '+00:00'`：DATETIME 按 UTC 读写，对齐 PG
//!   TIMESTAMPTZ 语义。
//!
//! 对不支持的参数宽容：GaussDB 兼容模式可能拒绝较新的 GUC，SET 失败
//! 只告警一次（首连接），连接照常建立——与 seed advisory lock 相同的
//! 降级姿态。没有守卫时该部署保持旧的"无界挂死"行为。

use crate::dialect::{dialect_of_url, Dialect};
use crate::facade::Db;
use sqlx::mysql::{MySqlPool, MySqlPoolOptions};
use sqlx::postgres::PgPool;
use sqlx::postgres::PgPoolOptions;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use std::str::FromStr;

/// 双池 profile。
///
/// - [`PoolProfile::Main`]：主池（转发/auth/routing），max=30，
///   statement_timeout=15s，带 idle-in-tx 守卫。
/// - [`PoolProfile::Dashboard`]：看板专用池（聚合查询合法地更慢），
///   max=4，statement_timeout=60s，与主池同 DSN、独立连接组——
///   转发路径永不触碰此池，看板聚合也无法饿死转发。
/// - [`PoolProfile::LogWriter`]：审计日志批量写专用池，max=8，
///   statement_timeout=10s——批量 INSERT 是唯一负载。
/// - [`PoolProfile::LogsQuery`]：交互式请求日志查询专用池
///   （`GET /admin/logs`、`/user/logs`），max=4、acquire=5s、
///   statement_timeout=10s——与 Dashboard 池的 60s 聚合隔离，
///   慢聚合不能饿死日志页（PR #202 的池隔离思路）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolProfile {
    Main,
    Dashboard,
    LogWriter,
    LogsQuery,
}

impl PoolProfile {
    fn max_connections(&self) -> u32 {
        match self {
            PoolProfile::Main => 30,
            PoolProfile::Dashboard => 4,
            PoolProfile::LogWriter => 8,
            PoolProfile::LogsQuery => 4,
        }
    }

    fn acquire_timeout_secs(&self) -> u64 {
        match self {
            PoolProfile::LogsQuery => 5,
            _ => 10,
        }
    }

    fn statement_timeout(&self) -> &'static str {
        match self {
            PoolProfile::Main => "15s",
            PoolProfile::Dashboard => "60s",
            PoolProfile::LogWriter | PoolProfile::LogsQuery => "10s",
        }
    }

    fn statement_timeout_ms(&self) -> u32 {
        match self {
            PoolProfile::Main => 15_000,
            PoolProfile::Dashboard => 60_000,
            PoolProfile::LogWriter | PoolProfile::LogsQuery => 10_000,
        }
    }

    fn idle_in_transaction_secs(&self) -> Option<u64> {
        match self {
            PoolProfile::Main => Some(60),
            _ => None,
        }
    }
}

/// 主池（转发路径）。
pub async fn connect_main_pool(url: &str) -> Result<Db, sqlx::Error> {
    connect_profiled(url, PoolProfile::Main).await
}

/// 看板专用池（聚合查询）。
pub async fn connect_dashboard_pool(url: &str) -> Result<Db, sqlx::Error> {
    connect_profiled(url, PoolProfile::Dashboard).await
}

/// 审计日志批量写专用池。
pub async fn connect_log_pool(url: &str) -> Result<Db, sqlx::Error> {
    connect_profiled(url, PoolProfile::LogWriter).await
}

/// 交互式请求日志查询专用池（`/admin/logs`、`/user/logs`）。
pub async fn connect_logs_query_pool(url: &str) -> Result<Db, sqlx::Error> {
    connect_profiled(url, PoolProfile::LogsQuery).await
}

/// URL scheme 分派（bootstrap 方言的唯一判定点）。
async fn connect_profiled(url: &str, profile: PoolProfile) -> Result<Db, sqlx::Error> {
    match dialect_of_url(url) {
        Ok(Dialect::Pg) => {
            crate::facade::note_connected_dialect(Dialect::Pg);
            Ok(Db::Pg(connect_pg_pool(url, profile).await?))
        }
        Ok(Dialect::MySql) => {
            crate::facade::note_connected_dialect(Dialect::MySql);
            connect_mysql_pool(url, profile).await
        }
        Ok(Dialect::Sqlite) => {
            crate::facade::note_connected_dialect(Dialect::Sqlite);
            connect_sqlite_pool(url, profile).await
        }
        Err(msg) => Err(sqlx::Error::Configuration(msg.into())),
    }
}

/// 按给定 profile 建 PG 池并连接。统一超时守卫入口（见模块文档）。
pub async fn connect_pg_pool(url: &str, profile: PoolProfile) -> Result<PgPool, sqlx::Error> {
    let opts = PgPoolOptions::new()
        .max_connections(profile.max_connections())
        .acquire_timeout(std::time::Duration::from_secs(profile.acquire_timeout_secs()))
        .idle_timeout(std::time::Duration::from_secs(600))
        .max_lifetime(std::time::Duration::from_secs(1800));
    pool_with_timeout_guards(
        opts,
        profile.statement_timeout(),
        "5s",
        profile.idle_in_transaction_secs(),
    )
    .connect(url)
    .await
}

/// MySql 池：等价守卫集 + `stmt_timeout_ms` 随柄携带
/// （`begin_with_timeout` 恢复语义用）。
async fn connect_mysql_pool(url: &str, profile: PoolProfile) -> Result<Db, sqlx::Error> {
    let stmt_timeout_ms = profile.statement_timeout_ms();
    let opts = MySqlPoolOptions::new()
        .max_connections(profile.max_connections())
        .acquire_timeout(std::time::Duration::from_secs(profile.acquire_timeout_secs()))
        .idle_timeout(std::time::Duration::from_secs(600))
        .max_lifetime(std::time::Duration::from_secs(1800));
    if url.trim().split_once("://").is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("gaussdb-m")) {
        return crate::gauss_m::connect(opts, url.trim(), stmt_timeout_ms).await;
    }
    let opts = mysql_pool_with_guards(opts, stmt_timeout_ms);
    let pool: MySqlPool = opts.connect(url).await?;
    Ok(Db::MySql {
        pool,
        stmt_timeout_ms,
    })
}

/// SQLite 单机嵌入式池：WAL + foreign_keys + busy_timeout，自动创建缺失的父目录与库文件。
async fn connect_sqlite_pool(url: &str, profile: PoolProfile) -> Result<Db, sqlx::Error> {
    let trimmed = url.trim();
    let is_memory = trimmed.eq_ignore_ascii_case("sqlite::memory:")
        || trimmed.contains("mode=memory");

    if !is_memory {
        ensure_sqlite_parent_dir(trimmed)?;
    }

    let mut connect_opts = SqliteConnectOptions::from_str(trimmed)?
        .create_if_missing(true)
        .foreign_keys(true)
        .busy_timeout(std::time::Duration::from_secs(10));

    if !is_memory {
        connect_opts = connect_opts
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal);
    }

    let max_conns = if is_memory {
        1
    } else {
        match profile {
            PoolProfile::Main => 8,
            PoolProfile::Dashboard => 2,
            PoolProfile::LogWriter => 1,
            PoolProfile::LogsQuery => 2,
        }
    };

    let pool = SqlitePoolOptions::new()
        .max_connections(max_conns)
        .acquire_timeout(std::time::Duration::from_secs(profile.acquire_timeout_secs()))
        .idle_timeout(if is_memory {
            None
        } else {
            Some(std::time::Duration::from_secs(600))
        })
        .max_lifetime(if is_memory {
            None
        } else {
            Some(std::time::Duration::from_secs(1800))
        })
        .connect_with(connect_opts)
        .await?;

    Ok(Db::Sqlite(pool))
}

/// 若 SQLite URL 指向磁盘文件路径，自动创建尚不存在的父目录（单机开箱即用）。
fn ensure_sqlite_parent_dir(url: &str) -> Result<(), sqlx::Error> {
    let rest = url
        .strip_prefix("sqlite://")
        .or_else(|| url.strip_prefix("SQLITE://"))
        .or_else(|| url.strip_prefix("sqlite:"))
        .or_else(|| url.strip_prefix("SQLITE:"))
        .unwrap_or(url);
    let path_part = rest.split('?').next().unwrap_or(rest);
    if path_part.is_empty() || path_part == ":memory:" || path_part.starts_with("file:") {
        return Ok(());
    }
    let path = std::path::Path::new(path_part);
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            std::fs::create_dir_all(parent).map_err(|e| {
                sqlx::Error::Configuration(
                    format!("failed to create sqlite parent directory '{}': {e}", parent.display())
                        .into(),
                )
            })?;
        }
    }
    Ok(())
}

/// 给 PG 池构建器挂上 per-connection 超时守卫。
fn pool_with_timeout_guards(
    opts: PgPoolOptions,
    statement_timeout: &str,
    lock_timeout: &str,
    idle_in_transaction_secs: Option<u64>,
) -> PgPoolOptions {
    let statement_timeout = statement_timeout.to_string();
    let lock_timeout = lock_timeout.to_string();
    opts.after_connect(move |conn, _meta| {
        let statement_timeout = statement_timeout.clone();
        let lock_timeout = lock_timeout.clone();
        let idle_in_transaction_secs = idle_in_transaction_secs;
        Box::pin(async move {
            if let Err(e) = sqlx::query("SELECT set_config('statement_timeout', $1, false)")
                .bind(&statement_timeout)
                .execute(&mut *conn)
                .await
            {
                warn_timeout_guard_rejected("statement_timeout", &statement_timeout, &e);
            }
            if let Err(e) = sqlx::query("SELECT set_config('lock_timeout', $1, false)")
                .bind(&lock_timeout)
                .execute(&mut *conn)
                .await
            {
                warn_timeout_guard_rejected("lock_timeout", &lock_timeout, &e);
            }
            if let Some(secs) = idle_in_transaction_secs {
                let v = format!("{secs}s");
                if let Err(e) = sqlx::query(
                    "SELECT set_config('idle_in_transaction_session_timeout', $1, false)",
                )
                .bind(&v)
                .execute(&mut *conn)
                .await
                {
                    warn_timeout_guard_rejected("idle_in_transaction_session_timeout", &v, &e);
                }
            }
            Ok(())
        })
    })
}

/// 给 MySql 池构建器挂上 per-connection 会话守卫。
fn mysql_pool_with_guards(opts: MySqlPoolOptions, stmt_timeout_ms: u32) -> MySqlPoolOptions {
    let max_exec = format!("SET SESSION max_execution_time = {stmt_timeout_ms}");
    opts.after_connect(move |conn, _meta| {
        let max_exec = max_exec.clone();
        Box::pin(async move {
            // UTC 对齐（TIMESTAMPTZ 语义）：DATETIME 一律按 UTC 读写。
            if let Err(e) = sqlx::query("SET time_zone = '+00:00'")
                .execute(&mut *conn)
                .await
            {
                warn_timeout_guard_rejected("time_zone", "+00:00", &e);
            }
            // 仅 SELECT 生效（MySQL 限制）：写语句无语句级时限。
            if let Err(e) = sqlx::query(&max_exec).execute(&mut *conn).await {
                warn_timeout_guard_rejected(
                    "max_execution_time",
                    &stmt_timeout_ms.to_string(),
                    &e,
                );
            }
            if let Err(e) = sqlx::query("SET SESSION innodb_lock_wait_timeout = 5")
                .execute(&mut *conn)
                .await
            {
                warn_timeout_guard_rejected("innodb_lock_wait_timeout", "5", &e);
            }
            Ok(())
        })
    })
}

/// 守卫被拒绝时每进程只告警一次——按连接刷屏会淹没第一条可定位的。
fn warn_timeout_guard_rejected(name: &str, value: &str, e: &sqlx::Error) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static ANY_WARNED: AtomicBool = AtomicBool::new(false);
    if !ANY_WARNED.swap(true, Ordering::Relaxed) {
        tracing::warn!(
            param = name,
            value = value,
            error = %e,
            "database rejected a pool timeout guard — statements on this \
             deployment can hang unbounded (GaussDB compat mode?)"
        );
    }
}
