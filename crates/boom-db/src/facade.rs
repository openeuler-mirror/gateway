//! 方言无关查询门面 —— Stage 1（Pg arm only）。
//!
//! 三个自由构造器 `q` / `qa` / `qs` 对应 sqlx 的 query / query_as /
//! query_scalar：整体转调 sqlx 公开 API（`*_with` 构造器 + 急编码
//! `PgArguments`），SQL 文本与绑定序列经手不变——PG 线上行为字节等价。
//!
//! 为什么是自由函数而不是 `pool.q()`：seed/update 上下文只有
//! `&mut DbConnection` 没有 pool 实例；执行器永远是 execute/fetch 的
//! 参数（与 sqlx 形状一致），构造期不需要。
//!
//! 绑定语义照抄 `sqlx::Query::bind`：bind 即刻编码；编码失败先 latch，
//! execute/fetch 时浮出（错误文案带参数序号）。
//!
//! Stage 3（MySQL 后端）演化承诺：方言分派（`$N`→`?` 渲染、按目标后端
//! 编码）全部封闭在本模块；业务调用点语法形状不变。

use std::borrow::Cow;
use std::marker::PhantomData;

use sqlx::postgres::PgArguments;
use sqlx::{Arguments, Encode, FromRow, Type};

type AnyError = Box<dyn std::error::Error + Send + Sync>;

/// DB 句柄门面。Stage 1 只有 Pg arm；Stage 3 增 `MySql` arm。
///
/// 为 `&Db` 实现 sqlx `Executor`（转发内层池）作迁移桥：`DbPool` 别名
/// 翻转后，未迁移的 `sqlx::query(..).execute(pool)` 调用点继续编译，
/// 支持按 crate 增量迁移而非一次性 big-bang。
#[derive(Clone, Debug)]
pub enum Db {
    Pg(sqlx::PgPool),
}

impl Db {
    /// PG 池句柄（boom-db 内部/迁移代码用；业务 crate 不感知）。
    pub fn pg(&self) -> &sqlx::PgPool {
        match self {
            Db::Pg(pool) => pool,
        }
    }

    /// 开启事务（对应 `PgPool::begin`）。事务对象内持有池克隆，返回
    /// `'static` 事务——不借用调用方的池引用。
    pub async fn begin(&self) -> Result<crate::DbTransaction<'static>, sqlx::Error> {
        self.pg().begin().await
    }

    /// 关闭池（对应 `PgPool::close`）：标记关闭并等待在途连接归还。
    pub async fn close(&self) {
        self.pg().close().await;
    }
}

impl<'c> sqlx::Executor<'c> for &'c Db {
    type Database = sqlx::Postgres;

    fn fetch_many<'e, 'q: 'e, E>(
        self,
        query: E,
    ) -> futures_core::stream::BoxStream<
        'e,
        Result<sqlx::Either<sqlx::postgres::PgQueryResult, sqlx::postgres::PgRow>, sqlx::Error>,
    >
    where
        'c: 'e,
        E: 'q + sqlx::Execute<'q, Self::Database>,
    {
        self.pg().fetch_many(query)
    }

    fn fetch_optional<'e, 'q: 'e, E>(
        self,
        query: E,
    ) -> futures_core::future::BoxFuture<'e, Result<Option<sqlx::postgres::PgRow>, sqlx::Error>>
    where
        'c: 'e,
        E: 'q + sqlx::Execute<'q, Self::Database>,
    {
        self.pg().fetch_optional(query)
    }

    fn prepare_with<'e, 'q: 'e>(
        self,
        sql: &'q str,
        parameters: &'e [<Self::Database as sqlx::Database>::TypeInfo],
    ) -> futures_core::future::BoxFuture<
        'e,
        Result<<Self::Database as sqlx::Database>::Statement<'q>, sqlx::Error>,
    > {
        self.pg().prepare_with(sql, parameters)
    }

    fn describe<'e, 'q: 'e>(
        self,
        sql: &'q str,
    ) -> futures_core::future::BoxFuture<'e, Result<sqlx::Describe<Self::Database>, sqlx::Error>>
    where
        'c: 'e,
    {
        self.pg().describe(sql)
    }
}

/// 绑定参数累积器（boom-db 内部）。
#[derive(Default)]
struct BiArgs {
    args: PgArguments,
    error: Option<AnyError>,
}

impl BiArgs {
    /// bind 即刻编码进 `PgArguments`；失败 latch 到执行期浮出。
    fn bind<'q, T>(&mut self, value: T)
    where
        T: 'q + Encode<'q, sqlx::Postgres> + Type<sqlx::Postgres>,
    {
        let argument_number = self.args.len() + 1;
        if let Err(error) = self.args.add(value) {
            self.error =
                Some(format!("Encoding argument ${argument_number} failed: {error}").into());
        }
    }

    fn into_args(self) -> Result<PgArguments, sqlx::Error> {
        match self.error {
            Some(e) => Err(sqlx::Error::Encode(e)),
            None => Ok(self.args),
        }
    }
}

/// 裸执行查询（对应 `sqlx::query`）——只有 `execute`；行数据读取走
/// [`qa`] / [`qs`]。
pub struct BiQuery<'a> {
    sql: Cow<'a, str>,
    args: BiArgs,
}

impl<'a> BiQuery<'a> {
    pub fn bind<T>(mut self, value: T) -> Self
    where
        T: 'a + Encode<'a, sqlx::Postgres> + Type<sqlx::Postgres>,
    {
        self.args.bind(value);
        self
    }

    pub async fn execute<'c, E>(self, exec: E) -> Result<sqlx::postgres::PgQueryResult, sqlx::Error>
    where
        E: sqlx::Executor<'c, Database = sqlx::Postgres>,
    {
        let sql = self.sql;
        sqlx::query_with(sql.as_ref(), self.args.into_args()?)
            .execute(exec)
            .await
    }
}

/// 映射查询（对应 `sqlx::query_as`）；`T` 经 `#[derive(boom_db::FromRow)]`。
pub struct BiQueryAs<'a, T> {
    sql: Cow<'a, str>,
    args: BiArgs,
    _out: PhantomData<fn() -> T>,
}

impl<'a, T> BiQueryAs<'a, T>
where
    T: Send + Unpin,
    T: for<'r> FromRow<'r, sqlx::postgres::PgRow>,
{
    pub fn bind<U>(mut self, value: U) -> Self
    where
        U: 'a + Encode<'a, sqlx::Postgres> + Type<sqlx::Postgres>,
    {
        self.args.bind(value);
        self
    }

    pub async fn fetch_all<'c, E>(self, exec: E) -> Result<Vec<T>, sqlx::Error>
    where
        E: sqlx::Executor<'c, Database = sqlx::Postgres>,
    {
        let sql = self.sql;
        sqlx::query_as_with::<sqlx::Postgres, T, PgArguments>(sql.as_ref(), self.args.into_args()?)
            .fetch_all(exec)
            .await
    }

    pub async fn fetch_one<'c, E>(self, exec: E) -> Result<T, sqlx::Error>
    where
        E: sqlx::Executor<'c, Database = sqlx::Postgres>,
    {
        let sql = self.sql;
        sqlx::query_as_with::<sqlx::Postgres, T, PgArguments>(sql.as_ref(), self.args.into_args()?)
            .fetch_one(exec)
            .await
    }

    pub async fn fetch_optional<'c, E>(self, exec: E) -> Result<Option<T>, sqlx::Error>
    where
        E: sqlx::Executor<'c, Database = sqlx::Postgres>,
    {
        let sql = self.sql;
        sqlx::query_as_with::<sqlx::Postgres, T, PgArguments>(sql.as_ref(), self.args.into_args()?)
            .fetch_optional(exec)
            .await
    }
}

/// 标量查询（对应 `sqlx::query_scalar`）。
pub struct BiQueryScalar<'a, T> {
    sql: Cow<'a, str>,
    args: BiArgs,
    _out: PhantomData<fn() -> T>,
}

impl<'a, T> BiQueryScalar<'a, T>
where
    T: Send + Unpin,
    (T,): Send + Unpin + for<'r> FromRow<'r, sqlx::postgres::PgRow>,
{
    pub fn bind<U>(mut self, value: U) -> Self
    where
        U: 'a + Encode<'a, sqlx::Postgres> + Type<sqlx::Postgres>,
    {
        self.args.bind(value);
        self
    }

    pub async fn fetch_all<'c, E>(self, exec: E) -> Result<Vec<T>, sqlx::Error>
    where
        E: sqlx::Executor<'c, Database = sqlx::Postgres>,
    {
        let sql = self.sql;
        sqlx::query_scalar_with::<sqlx::Postgres, T, PgArguments>(
            sql.as_ref(),
            self.args.into_args()?,
        )
        .fetch_all(exec)
        .await
    }

    pub async fn fetch_one<'c, E>(self, exec: E) -> Result<T, sqlx::Error>
    where
        E: sqlx::Executor<'c, Database = sqlx::Postgres>,
    {
        let sql = self.sql;
        sqlx::query_scalar_with::<sqlx::Postgres, T, PgArguments>(
            sql.as_ref(),
            self.args.into_args()?,
        )
        .fetch_one(exec)
        .await
    }

    pub async fn fetch_optional<'c, E>(self, exec: E) -> Result<Option<T>, sqlx::Error>
    where
        E: sqlx::Executor<'c, Database = sqlx::Postgres>,
    {
        let sql = self.sql;
        sqlx::query_scalar_with::<sqlx::Postgres, T, PgArguments>(
            sql.as_ref(),
            self.args.into_args()?,
        )
        .fetch_optional(exec)
        .await
    }
}

/// 构造裸执行查询（对应 `sqlx::query`）。
pub fn q<'a>(sql: impl Into<Cow<'a, str>>) -> BiQuery<'a> {
    BiQuery {
        sql: sql.into(),
        args: BiArgs::default(),
    }
}

/// 构造映射查询（对应 `sqlx::query_as`）。
pub fn qa<'a, T>(sql: impl Into<Cow<'a, str>>) -> BiQueryAs<'a, T>
where
    T: for<'r> FromRow<'r, sqlx::postgres::PgRow>,
{
    BiQueryAs {
        sql: sql.into(),
        args: BiArgs::default(),
        _out: PhantomData,
    }
}

/// 构造标量查询（对应 `sqlx::query_scalar`）。
pub fn qs<'a, T>(sql: impl Into<Cow<'a, str>>) -> BiQueryScalar<'a, T>
where
    (T,): for<'r> FromRow<'r, sqlx::postgres::PgRow>,
{
    BiQueryScalar {
        sql: sql.into(),
        args: BiArgs::default(),
        _out: PhantomData,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bind_accumulates_in_order() {
        let query = q("SELECT $1, $2").bind(1_i32).bind("x".to_string());
        assert_eq!(query.args.args.len(), 2);
        assert!(query.args.error.is_none());
    }

    #[test]
    fn constructors_default_to_zero_args() {
        assert_eq!(q("SELECT 1").args.args.len(), 0);
        assert_eq!(qa::<(i64,)>("SELECT 1").args.args.len(), 0);
        assert_eq!(qs::<i64>("SELECT 1").args.args.len(), 0);
    }
}
