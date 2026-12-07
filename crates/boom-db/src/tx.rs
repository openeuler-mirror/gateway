use sqlx::PgPool;

/// 开启一个带 `SET LOCAL statement_timeout = '10s'` 的事务。
///
/// 用于多查询读事务（看板聚合、日志分页主/计数双查询）：
/// 语句级超时防全表扫把调用方挂死。`SET LOCAL` 的作用域是当前事务，
/// 提交/回滚后自动失效，不污染归还池的连接。
pub async fn begin_with_timeout(
    pool: &PgPool,
) -> Result<sqlx::Transaction<'_, sqlx::Postgres>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL statement_timeout = '10s'")
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}
