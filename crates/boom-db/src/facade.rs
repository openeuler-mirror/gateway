//! 方言无关查询门面 —— Stage 3（Pg/MySql 双 arm）。
//!
//! 三个自由构造器 `q` / `qa` / `qs` 对应 sqlx 的 query / query_as /
//! query_scalar。**PG arm 字节直通**：bind 即刻用原值（保留原类型的
//! NULL OID 语义）急编码进 `PgArguments`，SQL 文本经手不变——线上
//! 行为与 Stage 1 完全一致。**MySql arm 惰性渲染**：execute 时先经
//! [`crate::dialect`] 翻译（占位符文本序、ANY 列表长度已知），再由
//! bind 时留存的擦除副本（[`crate::args::LazyArg`]）构建参数。
//!
//! 为什么是自由函数而不是 `pool.q()`：seed/update 上下文只有
//! `&mut DbConnection` 没有 pool 实例；执行器永远是 execute/fetch 的
//! 参数（与 sqlx 形状一致），构造期不需要。
//!
//! 绑定语义照抄 `sqlx::Query::bind`：bind 即刻编码；编码失败先 latch，
//! execute/fetch 时浮出（错误文案带参数序号）。
//!
//! 执行器抽象是 [`BiExec`]（sealed）而不是 sqlx `Executor`：后者唯一
//! assoc type `Database` 无法同时指向 Postgres/MySql。终接方法
//! （execute/fetch_*）泛型于 `E: BiExec`，业务调用点语法形状与
//! Stage 1 一致（`.execute(&pool)` / `.execute(&mut tx)` /
//! `.execute(&mut *conn)` 全部继续编译）。

use std::borrow::Cow;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicU8, Ordering};

use sqlx::mysql::{MySql, MySqlArguments, MySqlPool, MySqlQueryResult, MySqlRow};
use sqlx::postgres::{PgArguments, PgQueryResult, PgRow, Postgres};
use sqlx::sqlite::{Sqlite, SqliteArguments, SqlitePool, SqliteQueryResult, SqliteRow};
use sqlx::{Arguments, Encode, FromRow, Type};

use crate::args::{BiArgCapture, LazyArg};
use crate::dialect::{self, Dialect};

type AnyError = Box<dyn std::error::Error + Send + Sync>;

mod sealed {
    pub trait Sealed {}
}

/// 多后端行映射 bound。`#[derive(FromRow)]` 是行泛型的（`R: Row`），
/// 业务结构体对 PG / MySQL / SQLite 同时满足，无需任何额外实现。
pub trait BiFromRow:
    for<'r> FromRow<'r, PgRow> + for<'r> FromRow<'r, MySqlRow> + for<'r> FromRow<'r, SqliteRow>
{
}
impl<T> BiFromRow for T where
    T: for<'r> FromRow<'r, PgRow> + for<'r> FromRow<'r, MySqlRow> + for<'r> FromRow<'r, SqliteRow>
{
}

/// DB 句柄门面。方言是 bootstrap 配置（URL scheme 决定），
/// 生命周期内不切换。
#[derive(Clone, Debug)]
pub enum Db {
    Pg(sqlx::PgPool),
    GaussM(MySqlPool),
    MySql {
        pool: MySqlPool,
        /// 池级默认语句超时（ms）——[`crate::tx::begin_with_timeout`]
        /// 收紧后、事务终结时恢复的目标值。
        stmt_timeout_ms: u32,
    },
    Sqlite(SqlitePool),
}

impl Db {
    /// PG 池句柄（boom-db 内部 PG-only 分支用；业务 crate 不感知）。
    pub fn pg(&self) -> &sqlx::PgPool {
        match self {
            Db::Pg(pool) => pool,
            Db::GaussM(_) | Db::MySql { .. } | Db::Sqlite(_) => {
                panic!("pg() called on a non-PG Db")
            }
        }
    }

    pub fn dialect(&self) -> Dialect {
        match self {
            Db::Pg(_) => Dialect::Pg,
            Db::GaussM(_) | Db::MySql { .. } => Dialect::MySql,
            Db::Sqlite(_) => Dialect::Sqlite,
        }
    }

    /// 开启事务（对应 `Pool::begin`）。事务对象内持有池克隆，返回
    /// `'static` 事务——不借用调用方的池引用。
    pub async fn begin(&self) -> Result<DbTransaction<'static>, sqlx::Error> {
        match self {
            Db::Pg(pool) => Ok(DbTransaction::Pg(pool.begin().await?)),
            Db::GaussM(pool) => Ok(DbTransaction::GaussM(crate::gauss_m::Transaction::begin(pool).await?)),
            Db::MySql { pool, .. } => Ok(DbTransaction::MySql {
                tx: pool.begin().await?,
                restore_ms: None,
            }),
            Db::Sqlite(pool) => Ok(DbTransaction::Sqlite(pool.begin().await?)),
        }
    }

    /// 关闭池（对应 `Pool::close`）：标记关闭并等待在途连接归还。
    pub async fn close(&self) {
        match self {
            Db::Pg(pool) => pool.close().await,
            Db::GaussM(pool) | Db::MySql { pool, .. } => pool.close().await,
            Db::Sqlite(pool) => pool.close().await,
        }
    }

    /// 从池取一条连接。site 双轨需要连接同一性（MySql
    /// `LAST_INSERT_ID()` 只在插入的那条连接上可见）。
    pub async fn acquire(&self) -> Result<DbConnection, sqlx::Error> {
        match self {
            Db::Pg(pool) => Ok(DbConnection::Pg(pool.acquire().await?)),
            Db::GaussM(pool) => Ok(DbConnection::GaussM(pool.acquire().await?)),
            Db::MySql { pool, .. } => Ok(DbConnection::MySql(pool.acquire().await?)),
            Db::Sqlite(pool) => Ok(DbConnection::Sqlite(pool.acquire().await?)),
        }
    }
}

/// 池化连接（多 arm）。迁移连接（`prepare_migration_conn`）与
/// `Db::acquire` 返回本类型。
#[derive(Debug)]
pub enum DbConnection {
    Pg(sqlx::pool::PoolConnection<Postgres>),
    GaussM(sqlx::pool::PoolConnection<MySql>),
    MySql(sqlx::pool::PoolConnection<MySql>),
    Sqlite(sqlx::pool::PoolConnection<Sqlite>),
}

impl DbConnection {
    pub fn dialect(&self) -> Dialect {
        match self {
            DbConnection::Pg(_) => Dialect::Pg,
            DbConnection::GaussM(_) | DbConnection::MySql(_) => Dialect::MySql,
            DbConnection::Sqlite(_) => Dialect::Sqlite,
        }
    }
}

/// 事务（多 arm）。
///
/// MySql arm 的 `restore_ms`：`begin_with_timeout` 用 `SET SESSION`
/// 收紧语句超时（MySQL 无事务级等价物），commit/rollback 时恢复池
/// 默认值。**直接 drop 不 commit/rollback 的路径会泄漏该会话值**——
/// 连接归还池后下个使用者继承 10s 超时；既有调用点全部显式
/// commit/rollback，新增事务路径必须保持这一纪律。
#[derive(Debug)]
pub enum DbTransaction<'c> {
    Pg(sqlx::Transaction<'c, Postgres>),
    GaussM(crate::gauss_m::Transaction),
    MySql {
        tx: sqlx::Transaction<'c, MySql>,
        restore_ms: Option<u32>,
    },
    Sqlite(sqlx::Transaction<'c, Sqlite>),
}

impl DbTransaction<'_> {
    pub async fn commit(self) -> Result<(), sqlx::Error> {
        match self {
            DbTransaction::Pg(tx) => tx.commit().await,
            DbTransaction::GaussM(tx) => tx.finish("COMMIT").await,
            DbTransaction::MySql { mut tx, restore_ms } => {
                if let Some(ms) = restore_ms {
                    let _ = sqlx::query(&format!("SET SESSION max_execution_time = {ms}"))
                        .execute(&mut *tx)
                        .await;
                }
                tx.commit().await
            }
            DbTransaction::Sqlite(tx) => tx.commit().await,
        }
    }

    pub async fn rollback(self) -> Result<(), sqlx::Error> {
        match self {
            DbTransaction::Pg(tx) => tx.rollback().await,
            DbTransaction::GaussM(tx) => tx.finish("ROLLBACK").await,
            DbTransaction::MySql { mut tx, restore_ms } => {
                if let Some(ms) = restore_ms {
                    let _ = sqlx::query(&format!("SET SESSION max_execution_time = {ms}"))
                        .execute(&mut *tx)
                        .await;
                }
                tx.rollback().await
            }
            DbTransaction::Sqlite(tx) => tx.rollback().await,
        }
    }
}

/// 执行结果（多 arm）。业务侧只用 `rows_affected`。
#[derive(Debug)]
pub enum DbQueryResult {
    Pg(PgQueryResult),
    MySql(MySqlQueryResult),
    Sqlite(SqliteQueryResult),
}

impl DbQueryResult {
    pub fn rows_affected(&self) -> u64 {
        match self {
            DbQueryResult::Pg(r) => r.rows_affected(),
            DbQueryResult::MySql(r) => r.rows_affected(),
            DbQueryResult::Sqlite(r) => r.rows_affected(),
        }
    }
}

// ── BiExec：双后端执行器（sealed） ──

/// 双后端执行器抽象。实现集封闭：`&Db`（池）、`DbConnection` /
/// `DbTransaction`（按 `&mut` 使用），外加 `&mut T` 组合毯实现——
/// 覆盖 `.execute(&pool)` / `.execute(&mut tx)` / `.execute(&mut *conn)`
/// / `.execute(&mut exec)`（泛型 seed 上下文）全部既有调用形状。
/// Boxed future（sqlx `Executor` 同款姿态）。RPITIT 在 async_trait
/// 嵌套场景会触发 rust#100013 的已知限制，dyn 擦除规避之。
pub type BiBoxFuture<'s, T> =
    std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 's>>;

pub trait BiExec: sealed::Sealed + Send {
    /// 本执行器实例的方言——site 双轨代码的分派依据（§Phase 2 计划：
    /// 翻译器覆盖不了的 SQL 在业务侧按此分支，PG 字符串原样保留）。
    fn dialect(&self) -> Dialect;

    fn run_execute<'s>(
        &'s mut self,
        sql: &'s str,
        args: BiArgs,
    ) -> BiBoxFuture<'s, Result<DbQueryResult, sqlx::Error>>;

    fn run_fetch_all<'s, T>(
        &'s mut self,
        sql: &'s str,
        args: BiArgs,
    ) -> impl std::future::Future<Output = Result<Vec<T>, sqlx::Error>> + Send + 's
    where
        T: Send + Unpin + BiFromRow;

    fn run_fetch_one<'s, T>(
        &'s mut self,
        sql: &'s str,
        args: BiArgs,
    ) -> impl std::future::Future<Output = Result<T, sqlx::Error>> + Send + 's
    where
        T: Send + Unpin + BiFromRow;

    fn run_fetch_optional<'s, T>(
        &'s mut self,
        sql: &'s str,
        args: BiArgs,
    ) -> impl std::future::Future<Output = Result<Option<T>, sqlx::Error>> + Send + 's
    where
        T: Send + Unpin + BiFromRow;
}

impl sealed::Sealed for &Db {}
impl BiExec for &Db {
    fn dialect(&self) -> Dialect {
        Db::dialect(self)
    }

    fn run_execute<'s>(
        &'s mut self,
        sql: &'s str,
        args: BiArgs,
    ) -> BiBoxFuture<'s, Result<DbQueryResult, sqlx::Error>> {
        Box::pin(async move {
            match self {
                Db::Pg(pool) => Ok(DbQueryResult::Pg(
                    sqlx::query_with(sql, args.into_pg()?)
                        .execute(pool)
                        .await?,
                )),
                Db::MySql { pool, .. } => {
                    let (msql, margs) = dialect::mysql_render(sql, args.mysql_erased()?)?;
                    Ok(DbQueryResult::MySql(
                        sqlx::query_with(&msql, margs).execute(pool).await?,
                    ))
                }
                Db::GaussM(c) => {
                    let text = crate::gauss_m::render(sql, &args.erased)?;
                    Ok(DbQueryResult::MySql(sqlx::Executor::execute(&*c, text.as_str()).await?))
                }
                Db::Sqlite(pool) => {
                    let (ssql, sargs) = dialect::sqlite_render(sql, args.mysql_erased()?)?;
                    Ok(DbQueryResult::Sqlite(
                        sqlx::query_with(&ssql, sargs).execute(pool).await?,
                    ))
                }
            }
        })
    }

    fn run_fetch_all<'s, T>(
        &'s mut self,
        sql: &'s str,
        args: BiArgs,
    ) -> impl std::future::Future<Output = Result<Vec<T>, sqlx::Error>> + Send + 's
    where
        T: Send + Unpin + BiFromRow,
    {
        Box::pin(async move {
            match self {
                Db::Pg(pool) => Ok(
                    sqlx::query_as_with::<Postgres, T, PgArguments>(sql, args.into_pg()?)
                        .fetch_all(pool)
                        .await?,
                ),
                Db::MySql { pool, .. } => {
                    let (msql, margs) = dialect::mysql_render(sql, args.mysql_erased()?)?;
                    Ok(sqlx::query_as_with::<MySql, T, MySqlArguments>(&msql, margs)
                        .fetch_all(pool)
                        .await?)
                }
                Db::GaussM(c) => {
                    let text = crate::gauss_m::render(sql, &args.erased)?;
                    sqlx::Executor::fetch_all(&*c, text.as_str()).await?.iter().map(T::from_row).collect()
                }
                Db::Sqlite(pool) => {
                    let (ssql, sargs) = dialect::sqlite_render(sql, args.mysql_erased()?)?;
                    Ok(
                        sqlx::query_as_with::<Sqlite, T, SqliteArguments<'_>>(&ssql, sargs)
                            .fetch_all(pool)
                            .await?,
                    )
                }
            }
        })
    }

    fn run_fetch_one<'s, T>(
        &'s mut self,
        sql: &'s str,
        args: BiArgs,
    ) -> impl std::future::Future<Output = Result<T, sqlx::Error>> + Send + 's
    where
        T: Send + Unpin + BiFromRow,
    {
        Box::pin(async move {
            match self {
                Db::Pg(pool) => {
                    sqlx::query_as_with::<Postgres, T, PgArguments>(sql, args.into_pg()?)
                        .fetch_one(pool)
                        .await
                }
                Db::MySql { pool, .. } => {
                    let (msql, margs) = dialect::mysql_render(sql, args.mysql_erased()?)?;
                    sqlx::query_as_with::<MySql, T, MySqlArguments>(&msql, margs)
                        .fetch_one(pool)
                        .await
                }
                Db::GaussM(c) => {
                    let text = crate::gauss_m::render(sql, &args.erased)?;
                    T::from_row(&sqlx::Executor::fetch_one(&*c, text.as_str()).await?)
                }
                Db::Sqlite(pool) => {
                    let (ssql, sargs) = dialect::sqlite_render(sql, args.mysql_erased()?)?;
                    sqlx::query_as_with::<Sqlite, T, SqliteArguments<'_>>(&ssql, sargs)
                        .fetch_one(pool)
                        .await
                }
            }
        })
    }

    fn run_fetch_optional<'s, T>(
        &'s mut self,
        sql: &'s str,
        args: BiArgs,
    ) -> impl std::future::Future<Output = Result<Option<T>, sqlx::Error>> + Send + 's
    where
        T: Send + Unpin + BiFromRow,
    {
        Box::pin(async move {
            match self {
                Db::Pg(pool) => {
                    sqlx::query_as_with::<Postgres, T, PgArguments>(sql, args.into_pg()?)
                        .fetch_optional(pool)
                        .await
                }
                Db::MySql { pool, .. } => {
                    let (msql, margs) = dialect::mysql_render(sql, args.mysql_erased()?)?;
                    sqlx::query_as_with::<MySql, T, MySqlArguments>(&msql, margs)
                        .fetch_optional(pool)
                        .await
                }
                Db::GaussM(c) => {
                    let text = crate::gauss_m::render(sql, &args.erased)?;
                    sqlx::Executor::fetch_optional(&*c, text.as_str()).await?.as_ref().map(T::from_row).transpose()
                }
                Db::Sqlite(pool) => {
                    let (ssql, sargs) = dialect::sqlite_render(sql, args.mysql_erased()?)?;
                    sqlx::query_as_with::<Sqlite, T, SqliteArguments<'_>>(&ssql, sargs)
                        .fetch_optional(pool)
                        .await
                }
            }
        })
    }
}

impl sealed::Sealed for DbConnection {}
impl BiExec for DbConnection {
    fn dialect(&self) -> Dialect {
        DbConnection::dialect(self)
    }

    fn run_execute<'s>(
        &'s mut self,
        sql: &'s str,
        args: BiArgs,
    ) -> BiBoxFuture<'s, Result<DbQueryResult, sqlx::Error>> {
        Box::pin(async move {
            match self {
                DbConnection::Pg(c) => Ok(DbQueryResult::Pg(
                    sqlx::query_with(sql, args.into_pg()?)
                        .execute(&mut **c)
                        .await?,
                )),
                DbConnection::MySql(c) => {
                    let (msql, margs) = dialect::mysql_render(sql, args.mysql_erased()?)?;
                    Ok(DbQueryResult::MySql(
                        sqlx::query_with(&msql, margs).execute(&mut **c).await?,
                    ))
                }
                DbConnection::GaussM(c) => {
                    let text = crate::gauss_m::render(sql, &args.erased)?;
                    Ok(DbQueryResult::MySql(sqlx::Executor::execute(&mut **c, text.as_str()).await?))
                }
                DbConnection::Sqlite(c) => {
                    let (ssql, sargs) = dialect::sqlite_render(sql, args.mysql_erased()?)?;
                    Ok(DbQueryResult::Sqlite(
                        sqlx::query_with(&ssql, sargs).execute(&mut **c).await?,
                    ))
                }
            }
        })
    }

    fn run_fetch_all<'s, T>(
        &'s mut self,
        sql: &'s str,
        args: BiArgs,
    ) -> impl std::future::Future<Output = Result<Vec<T>, sqlx::Error>> + Send + 's
    where
        T: Send + Unpin + BiFromRow,
    {
        Box::pin(async move {
            match self {
                DbConnection::Pg(c) => {
                    sqlx::query_as_with::<Postgres, T, PgArguments>(sql, args.into_pg()?)
                        .fetch_all(&mut **c)
                        .await
                }
                DbConnection::MySql(c) => {
                    let (msql, margs) = dialect::mysql_render(sql, args.mysql_erased()?)?;
                    sqlx::query_as_with::<MySql, T, MySqlArguments>(&msql, margs)
                        .fetch_all(&mut **c)
                        .await
                }
                DbConnection::GaussM(c) => {
                    let text = crate::gauss_m::render(sql, &args.erased)?;
                    sqlx::Executor::fetch_all(&mut **c, text.as_str()).await?.iter().map(T::from_row).collect()
                }
                DbConnection::Sqlite(c) => {
                    let (ssql, sargs) = dialect::sqlite_render(sql, args.mysql_erased()?)?;
                    sqlx::query_as_with::<Sqlite, T, SqliteArguments<'_>>(&ssql, sargs)
                        .fetch_all(&mut **c)
                        .await
                }
            }
        })
    }

    fn run_fetch_one<'s, T>(
        &'s mut self,
        sql: &'s str,
        args: BiArgs,
    ) -> impl std::future::Future<Output = Result<T, sqlx::Error>> + Send + 's
    where
        T: Send + Unpin + BiFromRow,
    {
        Box::pin(async move {
            match self {
                DbConnection::Pg(c) => {
                    sqlx::query_as_with::<Postgres, T, PgArguments>(sql, args.into_pg()?)
                        .fetch_one(&mut **c)
                        .await
                }
                DbConnection::MySql(c) => {
                    let (msql, margs) = dialect::mysql_render(sql, args.mysql_erased()?)?;
                    sqlx::query_as_with::<MySql, T, MySqlArguments>(&msql, margs)
                        .fetch_one(&mut **c)
                        .await
                }
                DbConnection::GaussM(c) => {
                    let text = crate::gauss_m::render(sql, &args.erased)?;
                    T::from_row(&sqlx::Executor::fetch_one(&mut **c, text.as_str()).await?)
                }
                DbConnection::Sqlite(c) => {
                    let (ssql, sargs) = dialect::sqlite_render(sql, args.mysql_erased()?)?;
                    sqlx::query_as_with::<Sqlite, T, SqliteArguments<'_>>(&ssql, sargs)
                        .fetch_one(&mut **c)
                        .await
                }
            }
        })
    }

    fn run_fetch_optional<'s, T>(
        &'s mut self,
        sql: &'s str,
        args: BiArgs,
    ) -> impl std::future::Future<Output = Result<Option<T>, sqlx::Error>> + Send + 's
    where
        T: Send + Unpin + BiFromRow,
    {
        Box::pin(async move {
            match self {
                DbConnection::Pg(c) => {
                    sqlx::query_as_with::<Postgres, T, PgArguments>(sql, args.into_pg()?)
                        .fetch_optional(&mut **c)
                        .await
                }
                DbConnection::MySql(c) => {
                    let (msql, margs) = dialect::mysql_render(sql, args.mysql_erased()?)?;
                    sqlx::query_as_with::<MySql, T, MySqlArguments>(&msql, margs)
                        .fetch_optional(&mut **c)
                        .await
                }
                DbConnection::GaussM(c) => {
                    let text = crate::gauss_m::render(sql, &args.erased)?;
                    sqlx::Executor::fetch_optional(&mut **c, text.as_str()).await?.as_ref().map(T::from_row).transpose()
                }
                DbConnection::Sqlite(c) => {
                    let (ssql, sargs) = dialect::sqlite_render(sql, args.mysql_erased()?)?;
                    sqlx::query_as_with::<Sqlite, T, SqliteArguments<'_>>(&ssql, sargs)
                        .fetch_optional(&mut **c)
                        .await
                }
            }
        })
    }
}

impl<'c> sealed::Sealed for DbTransaction<'c> {}
impl<'c> BiExec for DbTransaction<'c> {
    fn dialect(&self) -> Dialect {
        match self {
            DbTransaction::Pg(_) => Dialect::Pg,
            DbTransaction::GaussM(_) | DbTransaction::MySql { .. } => Dialect::MySql,
            DbTransaction::Sqlite(_) => Dialect::Sqlite,
        }
    }

    fn run_execute<'s>(
        &'s mut self,
        sql: &'s str,
        args: BiArgs,
    ) -> BiBoxFuture<'s, Result<DbQueryResult, sqlx::Error>> {
        Box::pin(async move {
            match self {
                DbTransaction::Pg(tx) => Ok(DbQueryResult::Pg(
                    sqlx::query_with(sql, args.into_pg()?)
                        .execute(&mut **tx)
                        .await?,
                )),
                DbTransaction::MySql { tx, .. } => {
                    let (msql, margs) = dialect::mysql_render(sql, args.mysql_erased()?)?;
                    Ok(DbQueryResult::MySql(
                        sqlx::query_with(&msql, margs).execute(&mut **tx).await?,
                    ))
                }
                DbTransaction::GaussM(c) => {
                    let text = crate::gauss_m::render(sql, &args.erased)?;
                    Ok(DbQueryResult::MySql(sqlx::Executor::execute(&mut *c.conn, text.as_str()).await?))
                }
                DbTransaction::Sqlite(tx) => {
                    let (ssql, sargs) = dialect::sqlite_render(sql, args.mysql_erased()?)?;
                    Ok(DbQueryResult::Sqlite(
                        sqlx::query_with(&ssql, sargs).execute(&mut **tx).await?,
                    ))
                }
            }
        })
    }

    fn run_fetch_all<'s, T>(
        &'s mut self,
        sql: &'s str,
        args: BiArgs,
    ) -> impl std::future::Future<Output = Result<Vec<T>, sqlx::Error>> + Send + 's
    where
        T: Send + Unpin + BiFromRow,
    {
        Box::pin(async move {
            match self {
                DbTransaction::Pg(tx) => {
                    sqlx::query_as_with::<Postgres, T, PgArguments>(sql, args.into_pg()?)
                        .fetch_all(&mut **tx)
                        .await
                }
                DbTransaction::MySql { tx, .. } => {
                    let (msql, margs) = dialect::mysql_render(sql, args.mysql_erased()?)?;
                    sqlx::query_as_with::<MySql, T, MySqlArguments>(&msql, margs)
                        .fetch_all(&mut **tx)
                        .await
                }
                DbTransaction::GaussM(c) => {
                    let text = crate::gauss_m::render(sql, &args.erased)?;
                    sqlx::Executor::fetch_all(&mut *c.conn, text.as_str()).await?.iter().map(T::from_row).collect()
                }
                DbTransaction::Sqlite(tx) => {
                    let (ssql, sargs) = dialect::sqlite_render(sql, args.mysql_erased()?)?;
                    sqlx::query_as_with::<Sqlite, T, SqliteArguments<'_>>(&ssql, sargs)
                        .fetch_all(&mut **tx)
                        .await
                }
            }
        })
    }

    fn run_fetch_one<'s, T>(
        &'s mut self,
        sql: &'s str,
        args: BiArgs,
    ) -> impl std::future::Future<Output = Result<T, sqlx::Error>> + Send + 's
    where
        T: Send + Unpin + BiFromRow,
    {
        Box::pin(async move {
            match self {
                DbTransaction::Pg(tx) => {
                    sqlx::query_as_with::<Postgres, T, PgArguments>(sql, args.into_pg()?)
                        .fetch_one(&mut **tx)
                        .await
                }
                DbTransaction::MySql { tx, .. } => {
                    let (msql, margs) = dialect::mysql_render(sql, args.mysql_erased()?)?;
                    sqlx::query_as_with::<MySql, T, MySqlArguments>(&msql, margs)
                        .fetch_one(&mut **tx)
                        .await
                }
                DbTransaction::GaussM(c) => {
                    let text = crate::gauss_m::render(sql, &args.erased)?;
                    T::from_row(&sqlx::Executor::fetch_one(&mut *c.conn, text.as_str()).await?)
                }
                DbTransaction::Sqlite(tx) => {
                    let (ssql, sargs) = dialect::sqlite_render(sql, args.mysql_erased()?)?;
                    sqlx::query_as_with::<Sqlite, T, SqliteArguments<'_>>(&ssql, sargs)
                        .fetch_one(&mut **tx)
                        .await
                }
            }
        })
    }

    fn run_fetch_optional<'s, T>(
        &'s mut self,
        sql: &'s str,
        args: BiArgs,
    ) -> impl std::future::Future<Output = Result<Option<T>, sqlx::Error>> + Send + 's
    where
        T: Send + Unpin + BiFromRow,
    {
        Box::pin(async move {
            match self {
                DbTransaction::Pg(tx) => {
                    sqlx::query_as_with::<Postgres, T, PgArguments>(sql, args.into_pg()?)
                        .fetch_optional(&mut **tx)
                        .await
                }
                DbTransaction::MySql { tx, .. } => {
                    let (msql, margs) = dialect::mysql_render(sql, args.mysql_erased()?)?;
                    sqlx::query_as_with::<MySql, T, MySqlArguments>(&msql, margs)
                        .fetch_optional(&mut **tx)
                        .await
                }
                DbTransaction::GaussM(c) => {
                    let text = crate::gauss_m::render(sql, &args.erased)?;
                    sqlx::Executor::fetch_optional(&mut *c.conn, text.as_str()).await?.as_ref().map(T::from_row).transpose()
                }
                DbTransaction::Sqlite(tx) => {
                    let (ssql, sargs) = dialect::sqlite_render(sql, args.mysql_erased()?)?;
                    sqlx::query_as_with::<Sqlite, T, SqliteArguments<'_>>(&ssql, sargs)
                        .fetch_optional(&mut **tx)
                        .await
                }
            }
        })
    }
}

impl<T> sealed::Sealed for &mut T where T: sealed::Sealed + ?Sized {}
impl<T: BiExec + ?Sized> BiExec for &mut T {
    fn dialect(&self) -> Dialect {
        (**self).dialect()
    }

    fn run_execute<'s>(
        &'s mut self,
        sql: &'s str,
        args: BiArgs,
    ) -> BiBoxFuture<'s, Result<DbQueryResult, sqlx::Error>> {
        (**self).run_execute(sql, args)
    }

    fn run_fetch_all<'s, T2>(
        &'s mut self,
        sql: &'s str,
        args: BiArgs,
    ) -> impl std::future::Future<Output = Result<Vec<T2>, sqlx::Error>> + Send + 's
    where
        T2: Send + Unpin + BiFromRow,
    {
        (**self).run_fetch_all(sql, args)
    }

    fn run_fetch_one<'s, T2>(
        &'s mut self,
        sql: &'s str,
        args: BiArgs,
    ) -> impl std::future::Future<Output = Result<T2, sqlx::Error>> + Send + 's
    where
        T2: Send + Unpin + BiFromRow,
    {
        (**self).run_fetch_one(sql, args)
    }

    fn run_fetch_optional<'s, T2>(
        &'s mut self,
        sql: &'s str,
        args: BiArgs,
    ) -> impl std::future::Future<Output = Result<Option<T2>, sqlx::Error>> + Send + 's
    where
        T2: Send + Unpin + BiFromRow,
    {
        (**self).run_fetch_optional(sql, args)
    }
}

// ── 绑定参数累积器（双容器） ──

/// `BiArgs::bind` 的 MySQL 参数捕获门控：
/// - `0`（未初始化，单测/未建池场景）：默认同时捕获，保持单测与未建池构造行为不变；
/// - `1`（纯 PG 进程）：跳过 `value.capture()`，消除 PG 路径（尤其审计 6 万参数批写）的冗余堆克隆；
/// - `2`（MySQL 活跃）：始终捕获；单调升级不回退（多库混测进程安全）。
const CAPTURE_UNSET: u8 = 0;
const CAPTURE_PG_ONLY: u8 = 1;
const CAPTURE_MYSQL_ACTIVE: u8 = 2;

static ARG_CAPTURE_MODE: AtomicU8 = AtomicU8::new(CAPTURE_UNSET);

/// 由连接池构建入口在 bootstrap 期调用，通知 `BiArgs` 当前活跃方言。
pub(crate) fn note_connected_dialect(dialect: Dialect) {
    match dialect {
        Dialect::Pg => {
            let _ = ARG_CAPTURE_MODE.compare_exchange(
                CAPTURE_UNSET,
                CAPTURE_PG_ONLY,
                Ordering::Relaxed,
                Ordering::Relaxed,
            );
        }
        Dialect::MySql | Dialect::Sqlite => {
            ARG_CAPTURE_MODE.store(CAPTURE_MYSQL_ACTIVE, Ordering::Relaxed);
        }
    }
}

#[inline]
fn should_capture_mysql_args() -> bool {
    ARG_CAPTURE_MODE.load(Ordering::Relaxed) != CAPTURE_PG_ONLY
}

/// 绑定参数累积器（双容器）。
///
/// PG 进程下跳过 `erased` 捕获，避免把所有字符串/JSON/数组参数额外克隆一份再丢弃；
/// MySQL 或未建池单测环境下同时保留 `erased` 供方言翻译器惰性渲染。
#[derive(Default)]
pub struct BiArgs {
    pg: PgArguments,
    erased: Vec<LazyArg>,
    error: Option<AnyError>,
}

impl BiArgs {
    /// bind 即刻编码进 `PgArguments`；失败 latch 到执行期浮出。
    fn bind<'q, T>(&mut self, value: T)
    where
        T: 'q + Encode<'q, Postgres> + Type<Postgres> + BiArgCapture,
    {
        self.bind_with_capture(value, should_capture_mysql_args());
    }

    fn bind_with_capture<'q, T>(&mut self, value: T, capture_mysql: bool)
    where
        T: 'q + Encode<'q, Postgres> + Type<Postgres> + BiArgCapture,
    {
        let argument_number = self.pg.len() + 1;
        if capture_mysql {
            self.erased.push(value.capture());
        }
        if let Err(error) = self.pg.add(value) {
            self.error =
                Some(format!("Encoding argument ${argument_number} failed: {error}").into());
        }
    }

    fn into_pg(self) -> Result<PgArguments, sqlx::Error> {
        match self.error {
            Some(e) => Err(sqlx::Error::Encode(e)),
            None => Ok(self.pg),
        }
    }

    fn mysql_erased(&self) -> Result<&[LazyArg], sqlx::Error> {
        if self.pg.len() > 0 && self.erased.len() != self.pg.len() {
            return Err(sqlx::Error::Encode(
                "MySQL query executed with arguments bound under PG-only capture mode".into(),
            ));
        }
        Ok(&self.erased)
    }
}

// ── 查询族：BiQuery / BiQueryAs / BiQueryScalar ──

/// 裸执行查询（对应 `sqlx::query`）——只有 `execute`；行数据读取走
/// [`qa`] / [`qs`]。
pub struct BiQuery<'a> {
    sql: Cow<'a, str>,
    args: BiArgs,
}

impl<'a> BiQuery<'a> {
    pub fn bind<T>(mut self, value: T) -> Self
    where
        T: 'a + Encode<'a, Postgres> + Type<Postgres> + BiArgCapture,
    {
        self.args.bind(value);
        self
    }

    pub async fn execute<E>(self, mut exec: E) -> Result<DbQueryResult, sqlx::Error>
    where
        E: BiExec,
    {
        let sql = self.sql;
        exec.run_execute(sql.as_ref(), self.args).await
    }
}

/// 映射查询（对应 `sqlx::query_as`）；`T` 经 `#[derive(boom_db::FromRow)]`。
pub struct BiQueryAs<'a, T> {
    sql: Cow<'a, str>,
    args: BiArgs,
    _out: PhantomData<fn() -> T>,
}

impl<'a, T> BiQueryAs<'a, T> {
    pub fn bind<U>(mut self, value: U) -> Self
    where
        U: 'a + Encode<'a, Postgres> + Type<Postgres> + BiArgCapture,
    {
        self.args.bind(value);
        self
    }

    pub async fn fetch_all<E>(self, mut exec: E) -> Result<Vec<T>, sqlx::Error>
    where
        E: BiExec,
        T: Send + Unpin + BiFromRow,
    {
        let sql = self.sql;
        exec.run_fetch_all::<T>(sql.as_ref(), self.args).await
    }

    pub async fn fetch_one<E>(self, mut exec: E) -> Result<T, sqlx::Error>
    where
        E: BiExec,
        T: Send + Unpin + BiFromRow,
    {
        let sql = self.sql;
        exec.run_fetch_one::<T>(sql.as_ref(), self.args).await
    }

    pub async fn fetch_optional<E>(self, mut exec: E) -> Result<Option<T>, sqlx::Error>
    where
        E: BiExec,
        T: Send + Unpin + BiFromRow,
    {
        let sql = self.sql;
        exec.run_fetch_optional::<T>(sql.as_ref(), self.args).await
    }
}

/// 标量查询（对应 `sqlx::query_scalar`）。
pub struct BiQueryScalar<'a, T> {
    sql: Cow<'a, str>,
    args: BiArgs,
    _out: PhantomData<fn() -> T>,
}

impl<'a, T> BiQueryScalar<'a, T> {
    pub fn bind<U>(mut self, value: U) -> Self
    where
        U: 'a + Encode<'a, Postgres> + Type<Postgres> + BiArgCapture,
    {
        self.args.bind(value);
        self
    }

    pub async fn fetch_all<E>(self, mut exec: E) -> Result<Vec<T>, sqlx::Error>
    where
        E: BiExec,
        (T,): Send + Unpin + BiFromRow,
    {
        let sql = self.sql;
        let rows = exec.run_fetch_all::<(T,)>(sql.as_ref(), self.args).await?;
        Ok(rows.into_iter().map(|(v,)| v).collect())
    }

    pub async fn fetch_one<E>(self, mut exec: E) -> Result<T, sqlx::Error>
    where
        E: BiExec,
        (T,): Send + Unpin + BiFromRow,
    {
        let sql = self.sql;
        let (v,) = exec.run_fetch_one::<(T,)>(sql.as_ref(), self.args).await?;
        Ok(v)
    }

    pub async fn fetch_optional<E>(self, mut exec: E) -> Result<Option<T>, sqlx::Error>
    where
        E: BiExec,
        (T,): Send + Unpin + BiFromRow,
    {
        let sql = self.sql;
        let row = exec
            .run_fetch_optional::<(T,)>(sql.as_ref(), self.args)
            .await?;
        Ok(row.map(|(v,)| v))
    }
}

// ── 构造器 ──

/// 构造裸执行查询（对应 `sqlx::query`）。
pub fn q<'a>(sql: impl Into<Cow<'a, str>>) -> BiQuery<'a> {
    BiQuery {
        sql: sql.into(),
        args: BiArgs::default(),
    }
}

/// 构造映射查询（对应 `sqlx::query_as`）。
pub fn qa<'a, T>(sql: impl Into<Cow<'a, str>>) -> BiQueryAs<'a, T> {
    BiQueryAs {
        sql: sql.into(),
        args: BiArgs::default(),
        _out: PhantomData,
    }
}

/// 构造标量查询（对应 `sqlx::query_scalar`）。
pub fn qs<'a, T>(sql: impl Into<Cow<'a, str>>) -> BiQueryScalar<'a, T> {
    BiQueryScalar {
        sql: sql.into(),
        args: BiArgs::default(),
        _out: PhantomData,
    }
}

// ── BiQueryBuilder：双后端 QueryBuilder（push_values 子集） ──

/// 双后端 QueryBuilder（对应 `sqlx::QueryBuilder` 的 new/push_sql/
/// push_values/push_bind/build 子集，audit writer 批量插入专用）。
///
/// PG 文本格式逐字节复刻 sqlx：`VALUES ($1, $2), ($3, $4)`（分隔符
/// ", "，与 sqlx `push_values` 一致——黄金对单测锁定）；参数经原值
/// 类型急编码，NULL 保留原类型 OID。MySql 侧 build 产物走翻译器
/// （`$N` → `?`，纯位置序）。批量上限由调用方保证（MySQL 65535
/// 占位符协议限，writer 是 30 列 × 2000 行 = 60000）。
pub struct BiQueryBuilder {
    sql: String,
    args: BiArgs,
    in_values_row: bool,
    row_first_bind: bool,
}

impl BiQueryBuilder {
    pub fn new(prefix: &str) -> Self {
        BiQueryBuilder {
            sql: prefix.to_string(),
            args: BiArgs::default(),
            in_values_row: false,
            row_first_bind: false,
        }
    }

    pub fn push_sql(&mut self, sql: &str) -> &mut Self {
        self.sql.push_str(sql);
        self
    }

    /// 构造 `VALUES ($1, …), (…)`。行闭包收 `&mut BiQueryBuilder`，
    /// 只应调用 `push_bind`（与 sqlx `Separated` 的用法约束一致）。
    pub fn push_values<I, F>(&mut self, rows: I, mut push_row: F) -> &mut Self
    where
        I: IntoIterator,
        F: FnMut(&mut BiQueryBuilder, I::Item),
    {
        self.sql.push_str("VALUES ");
        let mut first_tuple = true;
        for row in rows {
            if !first_tuple {
                self.sql.push_str(", ");
            }
            first_tuple = false;
            self.sql.push('(');
            self.in_values_row = true;
            self.row_first_bind = true;
            push_row(self, row);
            self.in_values_row = false;
            self.sql.push(')');
        }
        self
    }

    pub fn push_bind<'q, T>(&mut self, value: T) -> &mut Self
    where
        T: 'q + Encode<'q, Postgres> + Type<Postgres> + BiArgCapture,
    {
        if self.in_values_row && !self.row_first_bind {
            self.sql.push_str(", ");
        }
        self.row_first_bind = false;
        let n = self.args.pg.len() + 1;
        self.sql.push('$');
        self.sql.push_str(&n.to_string());
        self.args.bind(value);
        self
    }

    /// 产出可执行查询（可对任意 `E: BiExec` 执行）。二次 build 产出
    /// 空查询（与 sqlx 一致：参数已被 take）。
    pub fn build(&mut self) -> BiQuery<'static> {
        BiQuery {
            sql: Cow::Owned(std::mem::take(&mut self.sql)),
            args: std::mem::take(&mut self.args),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bind_accumulates_in_order() {
        let query = q("SELECT $1, $2").bind(1_i32).bind("x".to_string());
        assert_eq!(query.args.erased.len(), 2);
        assert_eq!(query.args.pg.len(), 2);
        assert!(query.args.error.is_none());
    }

    #[test]
    fn constructors_default_to_zero_args() {
        assert_eq!(q("SELECT 1").args.erased.len(), 0);
        assert_eq!(qa::<(i64,)>("SELECT 1").args.erased.len(), 0);
        assert_eq!(qs::<i64>("SELECT 1").args.erased.len(), 0);
    }

    #[test]
    fn builder_text_replicates_sqlx_push_values_format() {
        let mut qb = BiQueryBuilder::new("INSERT INTO t (a, b) ");
        qb.push_values(0..2, |b, i| {
            b.push_bind(format!("x{i}")).push_bind(i);
        });
        let built = qb.build();
        assert_eq!(
            built.sql,
            "INSERT INTO t (a, b) VALUES ($1, $2), ($3, $4)"
        );
        assert_eq!(built.args.pg.len(), 4);
        assert_eq!(built.args.erased.len(), 4);
    }

    #[test]
    fn builder_empty_values_keeps_placeholder_sane() {
        let mut qb = BiQueryBuilder::new("INSERT INTO t (a) ");
        qb.push_values(std::iter::empty::<i64>(), |b, v| {
            b.push_bind(v);
        });
        let built = qb.build();
        assert_eq!(built.sql, "INSERT INTO t (a) VALUES ");
    }

    #[test]
    fn pg_only_mode_skips_mysql_erased_capture() {
        let mut args = BiArgs::default();
        args.bind_with_capture(1_i32, false);
        args.bind_with_capture("heavy-string".to_string(), false);

        assert_eq!(args.pg.len(), 2);
        assert_eq!(
            args.erased.len(),
            0,
            "PG-only mode must skip LazyArg cloning"
        );
        assert!(
            args.mysql_erased().is_err(),
            "MySQL execution must reject arguments captured in PG-only mode"
        );
    }
}
