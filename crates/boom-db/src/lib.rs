//! boom-db — DB 访问机制叶子（第四机制叶子，与 boom-state / boom-otlp 同级）。
//!
//! 职责：驱动对接层——连接池构建/守卫、事务助手、查询门面（`q`/`qa`/`qs`，
//! 方言无关的调用点形状）、GaussDB 兼容 upsert 原语、幂等 DDL 执行框架、
//! 方言一致性标记表（`boom_db_meta`）。Phase 2 的 MySQL 后端在此 crate 内
//! 落位；业务 crate 只面向本 crate 的类型（`DbPool`/`DbError`/`q`/`qa`/`qs`），
//! 不直接感知驱动。
//!
//! 非职责：SQL 语句内容与表 schema 归各业务 crate（§3 表所有权的延伸）；
//! 集群协调归 boom-state——本 crate 只做单实例视角的驱动抽象与启动期
//! 一次性方言校验。
//!
//! 迁移契约（Stage 1，PG 行为字节等价）：`DbPool` 从 sqlx 别名翻转为
//! `Db` 门面（enum，当前仅 Pg arm）；`&Db` 实现 sqlx `Executor` 转发内层
//! 池作迁移桥——未迁移的 `sqlx::query(..).execute(pool)` 调用点继续编译，
//! 支持按 crate 增量迁移。业务 SQL 字符串与执行路径一字不变。

pub mod db_util;
pub mod facade;
pub mod migrate;
pub mod pool;
pub mod tx;

pub use facade::{q, qa, qs, BiQuery, BiQueryAs, BiQueryScalar, Db};
pub use migrate::{
    column_not_nullable, columns_missing, ensure_db_meta, pgxc_class_state, prepare_migration_conn,
    run_ddl, table_missing, PgxcClass, DIALECT, SCHEMA_VERSION,
};
pub use pool::{connect_dashboard_pool, connect_log_pool, connect_main_pool};
pub use tx::begin_with_timeout;

/// 池句柄门面（原 `sqlx::PgPool` 别名，Stage 1 翻转）。
pub type DbPool = Db;
/// 连接类型（Stage 3 翻转为门面类型；业务签名写本名字，届时不改文本）。
pub type DbConnection = sqlx::PgConnection;
/// 事务类型（同上）。
pub type DbTransaction<'c> = sqlx::Transaction<'c, sqlx::Postgres>;

/// 注意：FromRow 的 derive 生成代码引用绝对路径 `::sqlx::*`
/// （sqlx-macros-core 不做 crate name 解析，经 re-export 别名无法
/// 满足），含 `#[derive(FromRow)]` 结构的 crate 必须保留 sqlx 作为
/// 直接依赖（仅链接用途）；业务源码零 sqlx 引用由收口的 grep 守卫
/// 测试强制。
pub use sqlx::{Error as DbError, FromRow, QueryBuilder, Row as DbRow};
pub use sqlx::types::Json;
