use crate::facade::Db;
use sqlx::pool::PoolConnection;
use sqlx::PgConnection;

/// 本进程实现的方言（Phase 1：仅 PG/GaussDB）。
/// Phase 2 由配置分派 mysql/oracle；`boom_db_meta` 表保证多实例一致。
pub const DIALECT: &str = "pg";

/// schema 兼容版本。方言层行为变更（如占位符编译规则改变）时递增，
/// 多实例启动校验据此拒绝混合版本（同一集群必须同方言同版本）。
pub const SCHEMA_VERSION: i64 = 1;

/// 取得专用迁移连接：acquire 单连接 + `SET lock_timeout`。
///
/// 所有迁移语句跑在同一连接上且带超时——池会跨连接复用语句，单连接
/// SET 不影响其他连接。lock_timeout 让 ALTER TABLE / CREATE INDEX
/// 不会被上个崩溃进程的陈旧锁无限挂住（GaussDB 分布式表）。部分
/// PG 兼容库（openGauss）不支持 lock_timeout：告警继续——稳态下多数
/// ALTER 本就是幂等 no-op。
pub async fn prepare_migration_conn(
    pool: &Db,
) -> Result<PoolConnection<sqlx::Postgres>, sqlx::Error> {
    let mut conn = pool.pg().acquire().await?;
    if let Err(e) = sqlx::query("SET lock_timeout = '10s'")
        .execute(&mut *conn)
        .await
    {
        tracing::warn!(
            "SET lock_timeout failed on migration connection (continuing without timeout protection): {}",
            e
        );
    }
    Ok(conn)
}

/// 执行多语句 DDL 字符串（单连接）。
///
/// 走 sqlx 的 raw simple-query 协议，保证含分号的 PL/pgSQL
/// `DO $$ ... $$` 块作为整体下发而不被客户端拆开。早先的
/// `split(';')` 方案破坏了 dollar quoting——`DO $$ BEGIN ... ; ...
/// END $$` 会被切成未闭合的片段。
pub async fn run_ddl(conn: &mut PgConnection, ddl: &str) -> Result<(), sqlx::Error> {
    sqlx::raw_sql(ddl).execute(&mut *conn).await?;
    Ok(())
}

/// catalog 探测：表是否尚不存在？true = CREATE 确实需要。
/// 探测出错时返回 true，让调用方回落到（幂等的）DDL——探测绝不能把
/// 一个本可成功的启动变成失败。这是普通 SELECT：只拿弱 catalog 锁，
/// 永不排在别的事务的 in-flight 事务后面。
pub async fn table_missing(conn: &mut PgConnection, table: &str) -> bool {
    sqlx::query_scalar(
        r#"SELECT EXISTS (
               SELECT 1 FROM information_schema.tables
               WHERE table_schema = current_schema() AND table_name = $1
           )"#,
    )
    .bind(table)
    .fetch_one(&mut *conn)
    .await
    .map(|exists: bool| !exists)
    .unwrap_or(true)
}

/// catalog 探测：`columns` 中是否有缺失？true = ALTER 确实需要。
/// 探测出错语义同 [`table_missing`]。
pub async fn columns_missing(conn: &mut PgConnection, table: &str, columns: &[&str]) -> bool {
    sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM information_schema.columns
           WHERE table_schema = current_schema()
             AND table_name = $1
             AND column_name = ANY($2)"#,
    )
    .bind(table)
    .bind(columns.iter().map(|c| c.to_string()).collect::<Vec<_>>())
    .fetch_one(&mut *conn)
    .await
    .map(|n: i64| (n as usize) < columns.len())
    .unwrap_or(true)
}

/// catalog 探测：列缺失或仍为 NOT NULL？true = relax-ALTER 确实需要。
/// 探测出错语义同 [`table_missing`]。
pub async fn column_not_nullable(conn: &mut PgConnection, table: &str, column: &str) -> bool {
    sqlx::query_scalar(
        r#"SELECT is_nullable FROM information_schema.columns
           WHERE table_schema = current_schema()
             AND table_name = $1
             AND column_name = $2"#,
    )
    .bind(table)
    .bind(column)
    .fetch_optional(&mut *conn)
    .await
    .map(|nullable: Option<String>| nullable.as_deref() != Some("YES"))
    .unwrap_or(true)
}

/// pgxc_class 探测结果（GaussDB DISTRIBUTE BY 步骤用）。
pub enum PgxcClass {
    /// 分布式 openGauss/GaussDB，表尚未登记——ALTER 应执行。
    NeedsDistribute,
    /// 分布式部署，表已被先前启动登记（本代码只写 REPLICATION）——跳过。
    AlreadyDistributed,
    /// 无 pgxc_class catalog：单节点 PG / openGauss。
    /// ALTER 会是语法错误——静默跳过。
    NotDistributed,
    /// 探测失败（意外的 catalog 形态）——回落到尝试 ALTER，保持探测前行为。
    ProbeFailed,
}

pub async fn pgxc_class_state(conn: &mut PgConnection) -> PgxcClass {
    let has_catalog: bool = match sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_class WHERE relname = 'pgxc_class')",
    )
    .fetch_one(&mut *conn)
    .await
    {
        Ok(exists) => exists,
        Err(_) => return PgxcClass::ProbeFailed,
    };
    if !has_catalog {
        return PgxcClass::NotDistributed;
    }
    match sqlx::query_scalar(
        r#"SELECT EXISTS (
               SELECT 1 FROM pgxc_class
               WHERE pcrelid = 'boom_rate_limit_cumulative'::regclass
           )"#,
    )
    .fetch_one(&mut *conn)
    .await
    {
        Ok(true) => PgxcClass::AlreadyDistributed,
        Ok(false) => PgxcClass::NeedsDistribute,
        Err(_) => PgxcClass::ProbeFailed,
    }
}

/// `boom_db_meta` 单行表：方言一致性 fail-fast 标记。
///
/// 多实例同步一致性依赖"所有实例连同一个 DB"这一隐式假设；本表把
/// 它升级为显式契约：首启写入 (dialect, schema_version)，后续实例
/// 启动时校验不一致即拒绝启动——防止运维把实例 B 指向另一个库时
/// 静默分裂成单实例集群。多实例并发首启的写入竞态由
/// gaussdb upsert（UPDATE→INSERT→重试）安全收敛。
pub async fn ensure_db_meta(conn: &mut PgConnection) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"CREATE TABLE IF NOT EXISTS boom_db_meta (
            id             INT PRIMARY KEY,
            dialect        TEXT NOT NULL,
            schema_version BIGINT NOT NULL,
            updated_at     TIMESTAMPTZ NOT NULL DEFAULT NOW()
        )"#,
    )
    .execute(&mut *conn)
    .await?;

    let existing: Option<(String, i64)> =
        sqlx::query_as("SELECT dialect, schema_version FROM boom_db_meta WHERE id = 1")
            .fetch_optional(&mut *conn)
            .await?;

    match existing {
        Some((dialect, version)) if dialect == DIALECT => {
            if version != SCHEMA_VERSION {
                return Err(sqlx::Error::Configuration(
                    format!(
                        "boom_db_meta schema_version mismatch: DB has {version}, binary expects \
                         {SCHEMA_VERSION} — a mixed-version cluster is not supported; upgrade all \
                         instances to the same gateway build"
                    )
                    .into(),
                ));
            }
        }
        Some((dialect, _)) => {
            return Err(sqlx::Error::Configuration(
                format!(
                    "boom_db_meta dialect mismatch: DB was created for '{dialect}', this binary \
                     runs '{DIALECT}' — all instances of one cluster must use the same database \
                     dialect"
                )
                .into(),
            ));
        }
        None => {
            crate::gaussdb_upsert!(
                &mut *conn,
                || sqlx::query(
                    "UPDATE boom_db_meta SET dialect = $1, schema_version = $2, \
                     updated_at = NOW() WHERE id = 1"
                )
                .bind(DIALECT)
                .bind(SCHEMA_VERSION),
                || sqlx::query(
                    "INSERT INTO boom_db_meta (id, dialect, schema_version) VALUES (1, $1, $2)"
                )
                .bind(DIALECT)
                .bind(SCHEMA_VERSION)
            )?;
        }
    }
    Ok(())
}
