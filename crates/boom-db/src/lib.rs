//! boom-db — DB 访问机制叶子（第四机制叶子，与 boom-state / boom-otlp 同级）。
//!
//! 职责：驱动对接层——连接池构建/守卫、事务助手、查询门面（`q`/`qa`/`qs`，
//! 方言无关的调用点形状）、MySql 方言翻译层（[`dialect`]）、GaussDB 兼容
//! upsert 原语、幂等 DDL 执行框架、方言一致性标记表（`boom_db_meta`）。
//! 业务 crate 只面向本 crate 的类型（`DbPool`/`DbError`/`q`/`qa`/`qs`/
//! `StrVec`），不直接感知驱动。
//!
//! 方言选择是 bootstrap 配置：`database_url` 的 URL scheme（`mysql://`
//! → MySql；`gaussdb-m://` → 高斯 M 文本协议；`postgres://` / 缺省 → PG，行为与既有完全一致）。同一时刻
//! 只跑一种数据库模式；`boom_db_meta.dialect` 运行时校验多实例一致。
//!
//! 非职责：SQL 语句内容与表 schema 归各业务 crate（§3 表所有权的延伸）；
//! 集群协调归 boom-state——本 crate 只做单实例视角的驱动抽象与启动期
//! 一次性方言校验。
//!
//! 迁移契约（PG 行为字节等价）：bind 双记录——原值（含原类型 NULL OID）
//! 急编码进 `PgArguments`，同时留擦除副本给 MySql 惰性渲染；PG arm 的
//! SQL 文本与绑定序列经手不变。

pub mod args;
pub mod db_util;
pub mod dialect;
pub mod facade;
mod gauss_m;
pub mod migrate;
pub mod pool;
pub mod tx;

pub use args::{BiArgCapture, StrVec};
pub use dialect::{dialect_of_url, Dialect};
pub use facade::{
    q, qa, qs, BiExec, BiFromRow, BiQuery, BiQueryAs, BiQueryBuilder, BiQueryScalar, Db,
    DbConnection, DbQueryResult, DbTransaction,
};
pub use migrate::{
    column_not_nullable, columns_missing, ensure_db_meta, existing_columns, index_missing,
    pgxc_class_state, prepare_migration_conn, run_ddl, table_missing, PgxcClass, SCHEMA_VERSION,
};
pub use pool::{
    connect_dashboard_pool, connect_log_pool, connect_logs_query_pool, connect_main_pool,
};
pub use tx::{
    begin_with_budget, begin_with_timeout, is_statement_timeout, set_tx_statement_timeout,
};

/// 池句柄门面（业务侧统一写 `DbPool`）。
pub type DbPool = Db;

/// 注意：FromRow 的 derive 生成代码引用绝对路径 `::sqlx::*`
/// （sqlx-macros-core 不做 crate name 解析，经 re-export 别名无法
/// 满足），含 `#[derive(FromRow)]` 结构的 crate 必须保留 sqlx 作为
/// 直接依赖（仅链接用途）；业务源码零 sqlx 引用由收口的 grep 守卫
/// 测试强制。
pub use sqlx::{Error as DbError, FromRow, Row as DbRow};
pub use sqlx::types::Json;
