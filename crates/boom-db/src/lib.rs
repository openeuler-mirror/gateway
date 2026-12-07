//! boom-db — DB 访问机制叶子（第四机制叶子，与 boom-state / boom-otlp 同级）。
//!
//! 职责：PG 驱动对接层——连接池构建/守卫、事务助手、GaussDB 兼容 upsert
//! 原语、幂等 DDL 执行框架、方言一致性标记表（`boom_db_meta`）。
//! Phase 2 将在此 crate 内引入 MySQL/Oracle 方言后端；业务 crate 只面向
//! 本 crate 的类型（`DbPool`/`DbError`），不直接感知驱动。
//!
//! 非职责：SQL 语句内容与表 schema 归各业务 crate（§3 表所有权的延伸）；
//! 集群协调归 boom-state——本 crate 只做单实例视角的驱动抽象与启动期
//! 一次性方言校验。
//!
//! 迁移契约（Phase 1，PG 无感迁移）：re-export 原生 sqlx 类型
//! （`DbPool = PgPool`、`DbError = sqlx::Error`），业务 crate 的 SQL 字符串
//! 与执行路径一字不变，仅类型来源统一到本 crate。

pub mod db_util;
pub mod migrate;
pub mod pool;
pub mod tx;

pub use migrate::{
    column_not_nullable, columns_missing, ensure_db_meta, pgxc_class_state, prepare_migration_conn,
    run_ddl, table_missing, PgxcClass, DIALECT, SCHEMA_VERSION,
};
pub use pool::{connect_dashboard_pool, connect_log_pool, connect_main_pool};
pub use tx::begin_with_timeout;

pub use sqlx::Error as DbError;
pub use sqlx::PgConnection;
pub use sqlx::PgPool as DbPool;
