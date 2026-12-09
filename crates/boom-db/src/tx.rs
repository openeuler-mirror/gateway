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
    }
}
