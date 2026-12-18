use crate::facade::{Db, DbTransaction};

/// 开启一个带 10s 语句超时的事务。
///
/// 用于多查询读事务（看板聚合、日志分页主/计数双查询）：语句级超时防
/// 全表扫把调用方挂死。
///
/// - PG：`SET LOCAL statement_timeout = '10s'`——作用域是当前事务，
///   提交/回滚后自动失效，不污染归还池的连接。
/// - MySql：没有事务级等价物，用 `SET SESSION max_execution_time`
///   收紧；commit/rollback 时由 [`DbTransaction`] 恢复池默认值（直接
///   drop 不终结的路径会泄漏会话值，见该类型文档）。
pub async fn begin_with_timeout(pool: &Db) -> Result<DbTransaction<'_>, sqlx::Error> {
    match pool {
        Db::Pg(p) => {
            let mut tx = p.begin().await?;
            sqlx::query("SET LOCAL statement_timeout = '10s'")
                .execute(&mut *tx)
                .await?;
            Ok(DbTransaction::Pg(tx))
        }
        Db::GaussM(_) => Ok(begin_with_budget(pool, std::time::Duration::from_secs(10)).await?.0),
        Db::MySql {
            pool,
            stmt_timeout_ms,
        } => {
            let mut tx = pool.begin().await?;
            sqlx::query("SET SESSION max_execution_time = 10000")
                .execute(&mut *tx)
                .await?;
            Ok(DbTransaction::MySql {
                tx,
                restore_ms: Some(*stmt_timeout_ms),
            })
        }
        Db::Sqlite(p) => Ok(DbTransaction::Sqlite(p.begin().await?)),
    }
}

/// 开启一个带自定义语句超时预算的事务，并返回后端 pid。
///
/// 与 [`begin_with_timeout`] 的差异：超时时长由调用方给定（如日志查询
/// 的 10s 主/计数共享预算、计数阶段收窄到 3s），并返回 PG 后端 pid 供
/// 客户端中止守卫（`pg_cancel_backend`）尽力中断慢 SQL。
///
/// - PG：`set_config('statement_timeout', $1, true)`（事务局部，提交/
///   回滚自动失效）+ `pg_backend_pid()`。
/// - MySql：`SET SESSION max_execution_time`（仅 SELECT 生效，日志查询
///   恰好全为 SELECT）收紧，commit/rollback 恢复池默认值；无跨连接
///   取消原语，pid 返回 0——调用方守卫按 0 不武装。
pub async fn begin_with_budget(
    pool: &Db,
    timeout: std::time::Duration,
) -> Result<(DbTransaction<'static>, i32), sqlx::Error> {
    let ms = timeout.as_millis().max(1);
    match pool {
        Db::Pg(p) => {
            let mut tx = p.begin().await?;
            // `::bigint` 归一化后端类型：原生 PG 的 pg_backend_pid() 返回 INT4，
            // 部分 PG 兼容库（GaussDB 系）返回 INT8——sqlx 按列类型 OID 严格
            // 校验，i32 解码在后者上直接报 INT4/INT8 不兼容。统一加宽到
            // INT8 按 i64 解码，pid 数值恒在 i32 范围内收窄无损。
            let (pid, _): (i64, Option<String>) = sqlx::query_as(
                "SELECT pg_backend_pid()::bigint, set_config('statement_timeout', $1, true)",
            )
            .bind(format!("{ms}ms"))
            .fetch_one(&mut *tx)
            .await?;
            Ok((DbTransaction::Pg(tx), pid as i32))
        }
        Db::GaussM(_) => {
            let mut tx = pool.begin().await?;
            set_tx_statement_timeout(&mut tx, timeout).await?;
            Ok((tx, 0))
        }
        Db::MySql {
            pool,
            stmt_timeout_ms,
        } => {
            let mut tx = pool.begin().await?;
            sqlx::query(&format!("SET SESSION max_execution_time = {ms}"))
                .execute(&mut *tx)
                .await?;
            Ok((
                DbTransaction::MySql {
                    tx,
                    restore_ms: Some(*stmt_timeout_ms),
                },
                0,
            ))
        }
        Db::Sqlite(p) => Ok((DbTransaction::Sqlite(p.begin().await?), 0)),
    }
}

/// 事务中途收窄语句超时（如日志查询在计数阶段把预算收窄到 3s）。
///
/// - PG：`set_config(..., true)` 事务局部，提交/回滚自动失效。
/// - MySql：`SET SESSION` 会话级——commit/rollback 时由 [`DbTransaction`]
///   的 restore_ms 恢复池默认值（直接 drop 的路径会泄漏，调用方须显式
///   终结事务）。
pub async fn set_tx_statement_timeout(
    tx: &mut DbTransaction<'_>,
    timeout: std::time::Duration,
) -> Result<(), sqlx::Error> {
    let ms = timeout.as_millis().max(1);
    match tx {
        DbTransaction::Pg(t) => {
            sqlx::query("SELECT set_config('statement_timeout', $1, true)")
                .bind(format!("{ms}ms"))
                .execute(&mut **t)
                .await?;
        }
        DbTransaction::GaussM(t) => {
            let sql = format!("SET LOCAL statement_timeout = {ms}");
            sqlx::Executor::execute(&mut *t.conn, sql.as_str()).await?;
        }
        DbTransaction::MySql { tx: t, .. } => {
            sqlx::query(&format!("SET SESSION max_execution_time = {ms}"))
                .execute(&mut **t)
                .await?;
        }
        DbTransaction::Sqlite(_) => {
            // SQLite has no per-statement timeout SQL knob; lock waits are
            // bounded by PRAGMA busy_timeout configured on connection open.
        }
    }
    Ok(())
}

/// 识别 PG 与 MySQL 两族后端的语句执行超时错误。
///
/// - PG / GaussDB PG：SQLSTATE `57014`（`query_canceled`），或错误文案含
///   `statement timeout` / `canceling statement`。
/// - MySQL / GaussDB M：错误码 `3024`（`ER_QUERY_TIMEOUT`），或错误文案含
///   `maximum statement execution time exceeded` / `max_execution_time`。
pub fn is_statement_timeout(err: &sqlx::Error) -> bool {
    if let sqlx::Error::Database(db_err) = err {
        if let Some(code) = db_err.code() {
            if code.as_ref() == "57014" || code.as_ref() == "3024" {
                return true;
            }
        }
    }
    let msg = err.to_string().to_ascii_lowercase();
    msg.contains("statement timeout")
        || msg.contains("canceling statement")
        || msg.contains("maximum statement execution time exceeded")
        || msg.contains("max_execution_time")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statement_timeout_matches_pg_and_mysql_variants() {
        assert!(is_statement_timeout(&sqlx::Error::Protocol(
            "canceling statement due to statement timeout".into()
        )));
        assert!(is_statement_timeout(&sqlx::Error::Protocol(
            "ERROR 3024 (HY000): Query execution was interrupted, maximum statement execution time exceeded".into()
        )));
        assert!(!is_statement_timeout(&sqlx::Error::Protocol(
            "syntax error at or near \"dm\"".into()
        )));
    }
}
