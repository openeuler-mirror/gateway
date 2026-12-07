//! 连接池构建与会话守卫。
//!
//! 本进程打开的每个池都必须经过 [`pool_with_timeout_guards`]：
//! 只有 `acquire_timeout`（有界 checkout）而没有语句/锁超时守卫时，
//! 一处 GaussDB 行锁等待或卡死的语句就会把调用方永远挂住——而
//! AdminCommand 曾经是全命令通道，一条卡死就能冻结整个控制平面。
//!
//! 三层守卫：
//! - `statement_timeout`：连接建立后任何单条查询的时限，错误上抛而非挂死。
//! - `lock_timeout`：把"无限等待别的事务的行锁"（多实例热点行：
//!   `boom_router_policy`、`boom_config` KV）变成看板可展示的快速失败。
//! - `idle_in_transaction_session_timeout`（仅主池）：释放进程内僵尸
//!   事务持有的锁。
//!
//! 对不支持的参数宽容：GaussDB 兼容模式可能拒绝较新的 GUC，SET 失败
//! 只告警一次（首连接），连接照常建立——与 seed advisory lock 相同的
//! 降级姿态。没有守卫时该部署保持旧的"无界挂死"行为。

use sqlx::PgPool;

/// 双池 profile。
///
/// - [`PoolProfile::Main`]：主池（转发/auth/routing），max=30，
///   statement_timeout=15s，带 idle-in-tx 守卫。
/// - [`PoolProfile::Dashboard`]：看板专用池（聚合查询合法地更慢），
///   max=3，statement_timeout=60s，与主池同 DSN、独立连接组——
///   转发路径永不触碰此池，看板聚合也无法饿死转发。
/// - [`PoolProfile::LogWriter`]：审计日志批量写专用池，max=8，
///   statement_timeout=10s——批量 INSERT 是唯一负载。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolProfile {
    Main,
    Dashboard,
    LogWriter,
}

impl PoolProfile {
    fn max_connections(&self) -> u32 {
        match self {
            PoolProfile::Main => 30,
            PoolProfile::Dashboard => 3,
            PoolProfile::LogWriter => 8,
        }
    }

    fn statement_timeout(&self) -> &'static str {
        match self {
            PoolProfile::Main => "15s",
            PoolProfile::Dashboard => "60s",
            PoolProfile::LogWriter => "10s",
        }
    }

    fn idle_in_transaction_secs(&self) -> Option<u64> {
        match self {
            PoolProfile::Main => Some(60),
            PoolProfile::Dashboard | PoolProfile::LogWriter => None,
        }
    }
}

/// 按给定 profile 建池并连接。统一超时守卫入口（见模块文档）。
pub async fn connect_pool(url: &str, profile: PoolProfile) -> Result<PgPool, sqlx::Error> {
    let opts = sqlx::postgres::PgPoolOptions::new()
        .max_connections(profile.max_connections())
        .acquire_timeout(std::time::Duration::from_secs(10))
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

/// 主池（转发路径）。
pub async fn connect_main_pool(url: &str) -> Result<PgPool, sqlx::Error> {
    connect_pool(url, PoolProfile::Main).await
}

/// 看板专用池（聚合查询）。
pub async fn connect_dashboard_pool(url: &str) -> Result<PgPool, sqlx::Error> {
    connect_pool(url, PoolProfile::Dashboard).await
}

/// 审计日志批量写专用池。
pub async fn connect_log_pool(url: &str) -> Result<PgPool, sqlx::Error> {
    connect_pool(url, PoolProfile::LogWriter).await
}

/// 给池构建器挂上 per-connection 超时守卫。
fn pool_with_timeout_guards(
    opts: sqlx::postgres::PgPoolOptions,
    statement_timeout: &str,
    lock_timeout: &str,
    idle_in_transaction_secs: Option<u64>,
) -> sqlx::postgres::PgPoolOptions {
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
                    warn_timeout_guard_rejected(
                        "idle_in_transaction_session_timeout",
                        &v,
                        &e,
                    );
                }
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
