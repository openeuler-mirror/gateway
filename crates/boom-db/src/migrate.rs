use crate::facade::{Db, DbConnection, q, qa, qs};
use crate::dialect::Dialect;

/// schema 兼容版本。方言层行为变更（如占位符编译规则改变）时递增，
/// 多实例启动校验据此拒绝混合版本（同一集群必须同方言同版本）。
pub const SCHEMA_VERSION: i64 = 1;

/// 取得专用迁移连接：acquire 单连接 + 锁等待守卫。
///
/// 所有迁移语句跑在同一连接上且带超时——池会跨连接复用语句，单连接
/// SET 不影响其他连接。lock_timeout 让 ALTER TABLE / CREATE INDEX
/// 不会被上个崩溃进程的陈旧锁无限挂住（GaussDB 分布式表）。部分
/// PG 兼容库（openGauss）不支持 lock_timeout：告警继续——稳态下多数
/// ALTER 本就是幂等 no-op。MySql arm 等价物是
/// `innodb_lock_wait_timeout`（默认 50s → 10s）。
pub async fn prepare_migration_conn(pool: &Db) -> Result<DbConnection, sqlx::Error> {
    match pool {
        Db::Pg(p) => {
            let mut conn = p.acquire().await?;
            if let Err(e) = sqlx::query("SET lock_timeout = '10s'")
                .execute(&mut *conn)
                .await
            {
                tracing::warn!(
                    "SET lock_timeout failed on migration connection (continuing without timeout protection): {}",
                    e
                );
            }
            Ok(DbConnection::Pg(conn))
        }
        Db::GaussM(_) => pool.acquire().await,
        Db::MySql { pool, .. } => {
            let mut conn = pool.acquire().await?;
            if let Err(e) = sqlx::query("SET SESSION innodb_lock_wait_timeout = 10")
                .execute(&mut *conn)
                .await
            {
                tracing::warn!(
                    "SET innodb_lock_wait_timeout failed on migration connection \
                     (continuing without timeout protection): {}",
                    e
                );
            }
            Ok(DbConnection::MySql(conn))
        }
        Db::Sqlite(p) => {
            let conn = p.acquire().await?;
            Ok(DbConnection::Sqlite(conn))
        }
    }
}

/// 执行多语句 DDL 字符串（单连接，方言各自的串——DDL 双轨由调用方
/// 保证，本函数不翻译）。
///
/// 走 sqlx 的 raw simple-query 协议，保证含分号的 PL/pgSQL
/// `DO $$ ... $$` 块作为整体下发而不被客户端拆开。早先的
/// `split(';')` 方案破坏了 dollar quoting——`DO $$ BEGIN ... ; ...
/// END $$` 会被切成未闭合的片段。
///
/// 注意：raw_sql 的 future 类型生命周期参数繁多，以具体类型出现在
/// `tokio::spawn` 边界可达的 generator 里会触发 rustc auto-trait 推断
/// 误报（"Send is not general enough"，rust#102211 一族）——Box::pin
/// 压不住，因为 Send 证明在任何借用形状下都同样过不去 HRTB。唯一可靠
/// 的规避是让该调用不落入 Send 要求内：在后台任务中经
/// `spawn_blocking` + `Handle::block_on` 执行包含本函数的调用链（见
/// boom-main 的 retention reconciler 任务）。启动期迁移（block_on 上下
/// 文，无 Send 要求）不受影响。
pub async fn run_ddl(conn: &mut DbConnection, ddl: &str) -> Result<(), sqlx::Error> {
    match conn {
        DbConnection::Pg(c) => {
            sqlx::raw_sql(ddl).execute(&mut **c).await?;
        }
        DbConnection::GaussM(c) => {
            let ddl = crate::gauss_m::ddl(ddl);
            for stmt in crate::gauss_m::statements(&ddl)? {
                sqlx::Executor::execute(&mut **c, stmt).await?;
            }
        }
        DbConnection::MySql(c) => {
            sqlx::raw_sql(ddl).execute(&mut **c).await?;
        }
        DbConnection::Sqlite(c) => {
            sqlx::raw_sql(ddl).execute(&mut **c).await?;
        }
    }
    Ok(())
}

/// catalog 探测：表是否尚不存在？true = CREATE 确实需要。
/// 探测出错时返回 true，让调用方回落到（幂等的）DDL——探测绝不能把
/// 一个本可成功的启动变成失败。这是普通 SELECT：只拿弱 catalog 锁，
/// 永不排在别的事务的 in-flight 事务后面。
pub async fn table_missing(conn: &mut DbConnection, table: &str) -> bool {
    let sql = match conn.dialect() {
        Dialect::Pg => r#"SELECT EXISTS (
               SELECT 1 FROM information_schema.tables
               WHERE table_schema = current_schema() AND table_name = $1
           )"#,
        // MySQL 无 current_schema()，DATABASE() 是等价物。
        Dialect::MySql => r#"SELECT EXISTS (
               SELECT 1 FROM information_schema.tables
               WHERE table_schema = DATABASE() AND table_name = $1
           )"#,
        Dialect::Sqlite => r#"SELECT EXISTS (
               SELECT 1 FROM sqlite_master
               WHERE type = 'table' AND name = $1
           )"#,
    };
    qs::<bool>(sql)
        .bind(table)
        .fetch_one(&mut *conn)
        .await
        .map(|exists| !exists)
        .unwrap_or(true)
}

/// catalog 探测：`columns` 中是否有缺失？true = ALTER 确实需要。
/// 探测出错语义同 [`table_missing`]。`ANY($2)` 在 MySql arm 经方言
/// 翻译器展开为 IN 列表。
pub async fn columns_missing(conn: &mut DbConnection, table: &str, columns: &[&str]) -> bool {
    let sql = match conn.dialect() {
        Dialect::Pg => r#"SELECT COUNT(*) FROM information_schema.columns
           WHERE table_schema = current_schema()
             AND table_name = $1
             AND column_name = ANY($2)"#,
        Dialect::MySql => r#"SELECT COUNT(*) FROM information_schema.columns
           WHERE table_schema = DATABASE()
             AND table_name = $1
             AND column_name = ANY($2)"#,
        Dialect::Sqlite => r#"SELECT COUNT(*) FROM pragma_table_info($1)
           WHERE name = ANY($2)"#,
    };
    qs::<i64>(sql)
        .bind(table)
        .bind(columns.iter().map(|c| c.to_string()).collect::<Vec<_>>())
        .fetch_one(&mut *conn)
        .await
        .map(|n| (n as usize) < columns.len())
        .unwrap_or(true)
}

/// catalog 探测：列缺失或仍为 NOT NULL？true = relax-ALTER 确实需要。
/// 探测出错语义同 [`table_missing`]。
pub async fn column_not_nullable(conn: &mut DbConnection, table: &str, column: &str) -> bool {
    if conn.dialect() == Dialect::Sqlite {
        return qs::<i64>(r#"SELECT "notnull" FROM pragma_table_info($1) WHERE name = $2"#)
            .bind(table)
            .bind(column)
            .fetch_optional(&mut *conn)
            .await
            .map(|notnull| notnull != Some(0))
            .unwrap_or(true);
    }
    let sql = match conn.dialect() {
        Dialect::Pg => r#"SELECT is_nullable FROM information_schema.columns
           WHERE table_schema = current_schema()
             AND table_name = $1
             AND column_name = $2"#,
        Dialect::MySql => r#"SELECT is_nullable FROM information_schema.columns
           WHERE table_schema = DATABASE()
             AND table_name = $1
             AND column_name = $2"#,
        Dialect::Sqlite => unreachable!(),
    };
    qs::<String>(sql)
        .bind(table)
        .bind(column)
        .fetch_optional(&mut *conn)
        .await
        .map(|nullable| nullable.as_deref() != Some("YES"))
        .unwrap_or(true)
}

/// catalog 快照：表已有哪些列？暖库 MySql arm 的批量探针——把逐列
/// `columns_missing` 合并成一次 SELECT。表不存在/探测出错返回空表
/// （调用方一般先 CREATE，空表意味着"全部缺失"的保守方向）。
pub async fn existing_columns(conn: &mut DbConnection, table: &str) -> Vec<String> {
    let sql = match conn.dialect() {
        Dialect::Pg => r#"SELECT column_name FROM information_schema.columns
           WHERE table_schema = current_schema() AND table_name = $1"#,
        Dialect::MySql => r#"SELECT column_name FROM information_schema.columns
           WHERE table_schema = DATABASE() AND table_name = $1"#,
        Dialect::Sqlite => r#"SELECT name FROM pragma_table_info($1)"#,
    };
    qs::<String>(sql)
        .bind(table)
        .fetch_all(&mut *conn)
        .await
        .unwrap_or_default()
}

/// catalog 探测：索引是否尚不存在？true = CREATE INDEX 确实需要。
///
/// MySql arm 专用前置件——MySQL 8 没有 `CREATE INDEX IF NOT EXISTS`
/// （MariaDB 才有），幂等只能靠探针先行。PG 有原生 IF NOT EXISTS，
/// 正常不经过本探针；给出等价实现只是保持函数自洽。探测出错语义同
/// [`table_missing`]：返回 true，让幂等 DDL 兜底。
///
/// MySQL 的 information_schema.statistics 一行对应索引的一列（复合索引
/// 多行），COUNT(*) == 0 即索引不存在。
pub async fn index_missing(conn: &mut DbConnection, table: &str, index: &str) -> bool {
    let sql = match conn.dialect() {
        Dialect::Pg => r#"SELECT COUNT(*) FROM pg_indexes
           WHERE schemaname = current_schema() AND tablename = $1 AND indexname = $2"#,
        Dialect::MySql => r#"SELECT COUNT(*) FROM information_schema.statistics
           WHERE table_schema = DATABASE() AND table_name = $1 AND index_name = $2"#,
        Dialect::Sqlite => r#"SELECT COUNT(*) FROM sqlite_master
           WHERE type = 'index' AND tbl_name = $1 AND name = $2"#,
    };
    qs::<i64>(sql)
        .bind(table)
        .bind(index)
        .fetch_one(&mut *conn)
        .await
        .map(|n| n == 0)
        .unwrap_or(true)
}

/// pgxc_class 探测结果（GaussDB DISTRIBUTE BY 步骤用）。
pub enum PgxcClass {
    /// 分布式 openGauss/GaussDB，表尚未登记——ALTER 应执行。
    NeedsDistribute,
    /// 分布式部署，表已被先前启动登记（本代码只写 REPLICATION）——跳过。
    AlreadyDistributed,
    /// 无 pgxc_class catalog：单节点 PG / openGauss / MySQL。
    /// ALTER 会是语法错误——静默跳过。
    NotDistributed,
    /// 探测失败（意外的 catalog 形态）——回落到尝试 ALTER，保持探测前行为。
    ProbeFailed,
}

pub async fn pgxc_class_state(conn: &mut DbConnection) -> PgxcClass {
    let DbConnection::Pg(conn) = conn else {
        // MySql / 任何非 PG 连接：无 pgxc catalog，跳过 DISTRIBUTE BY。
        return PgxcClass::NotDistributed;
    };
    let has_catalog: bool = match sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_class WHERE relname = 'pgxc_class')",
    )
    .fetch_one(&mut **conn)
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
    .fetch_one(&mut **conn)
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
pub async fn ensure_db_meta(conn: &mut DbConnection) -> Result<(), sqlx::Error> {
    let dialect = conn.dialect();
    let dialect_str = if matches!(conn, DbConnection::GaussM(_)) { "gaussdb-m" } else { dialect.as_str() };

    // 探针先行：暖库上不发 CREATE TABLE IF NOT EXISTS，避免不必要的元数据锁。
    if table_missing(conn, "boom_db_meta").await {
        let ddl = match dialect {
            Dialect::Pg => r#"CREATE TABLE IF NOT EXISTS boom_db_meta (
                id             INT PRIMARY KEY,
                dialect        TEXT NOT NULL,
                schema_version BIGINT NOT NULL,
                updated_at     TIMESTAMPTZ NOT NULL DEFAULT NOW()
            )"#,
            Dialect::MySql => r#"CREATE TABLE IF NOT EXISTS boom_db_meta (
                id             INT PRIMARY KEY,
                dialect        VARCHAR(32) NOT NULL,
                schema_version BIGINT NOT NULL,
                updated_at     DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6)
            )"#,
            Dialect::Sqlite => r#"CREATE TABLE IF NOT EXISTS boom_db_meta (
                id             INTEGER PRIMARY KEY,
                dialect        TEXT NOT NULL,
                schema_version BIGINT NOT NULL,
                updated_at     TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now'))
            )"#,
        };
        q(ddl).execute(&mut *conn).await?;
    }

    // The marker is immutable. A concurrent initializer may have a different
    // binary version. Never UPDATE its row, even after a duplicate-key error.
    const READ: &str = "SELECT dialect, schema_version FROM boom_db_meta WHERE id = 1";
    let mut existing = qa::<(String, i64)>(READ).fetch_optional(&mut *conn).await?;
    if existing.is_none() {
        if let Err(err) = q(
            "INSERT INTO boom_db_meta (id, dialect, schema_version) VALUES (1, $1, $2)",
        )
            .bind(dialect_str)
            .bind(SCHEMA_VERSION)
            .execute(&mut *conn)
            .await
        {
            if !err.as_database_error().is_some_and(|e| e.is_unique_violation()) {
                return Err(err);
            }
        }
        existing = qa::<(String, i64)>(READ).fetch_optional(&mut *conn).await?;
    }

    match existing {
        Some((found, version)) if found == dialect_str => {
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
        Some((found, _)) => {
            return Err(sqlx::Error::Configuration(
                format!(
                    "boom_db_meta dialect mismatch: DB was created for '{found}', this binary \
                     runs '{dialect_str}' — all instances of one cluster must use the same \
                     database dialect"
                )
                .into(),
            ));
        }
        None => return Err(sqlx::Error::RowNotFound),
    }
    Ok(())
}
