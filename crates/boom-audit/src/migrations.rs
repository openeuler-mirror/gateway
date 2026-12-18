use boom_db::{q, qs, run_ddl, DbConnection, DbError, Dialect};

/// DDL for boom_request_log table + indexes.
///
/// Dialect notes (MySql arm): 本串只含 `CREATE TABLE`——PG 串内嵌的基础
/// 索引与 [`run_request_log_migration`] 的历史 ALTER/升级索引全部由探针
/// 先行（MySQL 无 `CREATE INDEX IF NOT EXISTS` / `ADD COLUMN IF NOT
/// EXISTS` / `CONCURRENTLY`）。进索引的 TEXT 列（`key_hash` / `model` /
/// `api_path`）转 `VARCHAR(255)`；`id` 是 `BINARY(16)`（sqlx Uuid 原生编
/// 解码，`UUID_TO_BIN` 等价 PG `gen_random_uuid()`，均 v4）；audit 的
/// INSERT 列清单不含 id（靠 DEFAULT）且从不按 id 反查，无需回读。
pub fn request_log_ddl(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Pg => r#"
CREATE TABLE IF NOT EXISTS boom_request_log (
    id             UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    request_id     TEXT,
    key_hash       TEXT NOT NULL,
    key_name       TEXT,
    key_alias      TEXT,
    team_id        TEXT,
    model          TEXT NOT NULL,
    api_path       TEXT NOT NULL,
    is_stream      BOOLEAN NOT NULL DEFAULT false,
    status_code    SMALLINT NOT NULL DEFAULT 200,
    error_type     TEXT,
    error_message  TEXT,
    input_tokens   INTEGER,
    output_tokens  INTEGER,
    duration_ms    INTEGER,
    created_at     TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_request_log_created ON boom_request_log(created_at DESC);
CREATE INDEX IF NOT EXISTS idx_request_log_key_hash ON boom_request_log(key_hash);
CREATE INDEX IF NOT EXISTS idx_request_log_model ON boom_request_log(model);
"#,
        Dialect::MySql => r#"
CREATE TABLE IF NOT EXISTS boom_request_log (
    id             BINARY(16) PRIMARY KEY DEFAULT (UUID_TO_BIN(UUID())),
    request_id     TEXT,
    key_hash       VARCHAR(255) NOT NULL,
    key_name       TEXT,
    key_alias      TEXT,
    team_id        TEXT,
    model          VARCHAR(255) NOT NULL,
    api_path       VARCHAR(255) NOT NULL,
    is_stream      BOOLEAN NOT NULL DEFAULT false,
    status_code    SMALLINT NOT NULL DEFAULT 200,
    error_type     TEXT,
    error_message  TEXT,
    input_tokens   INTEGER,
    output_tokens  INTEGER,
    duration_ms    INTEGER,
    created_at     DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6)
);
"#,
        Dialect::Sqlite => r#"
CREATE TABLE IF NOT EXISTS boom_request_log (
    id             BLOB PRIMARY KEY DEFAULT (randomblob(16)),
    request_id     TEXT,
    key_hash       TEXT NOT NULL,
    key_name       TEXT,
    key_alias      TEXT,
    team_id        TEXT,
    model          TEXT NOT NULL,
    api_path       TEXT NOT NULL,
    is_stream      BOOLEAN NOT NULL DEFAULT false,
    status_code    SMALLINT NOT NULL DEFAULT 200,
    error_type     TEXT,
    error_message  TEXT,
    input_tokens   INTEGER,
    output_tokens  INTEGER,
    duration_ms    INTEGER,
    created_at     TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now'))
);
"#,
    }
}

/// Run the request_log migration on a single connection (DDL is idempotent).
///
/// The caller is expected to have set `lock_timeout` on `conn` already —
/// boom-main's `run_all_migrations` does this for the whole
/// migration sequence. All `boom_request_log` DDL lives here, the sole owner
/// of that table per the architecture rules.
///
/// Dialect dispatch: PG arm 保持原编排逐语句等价（逐条 q/execute_alter +
/// CONCURRENTLY+fallback；表已分区时只做加列对齐，索引归 retention 模块）；
/// MySql arm 以 `existing_columns`/`index_missing`
/// 探针先行——错误同样吞掉（execute_alter 的历史语义：列添加非致命），
/// InnoDB online DDL 建索引不阻塞写入（CONCURRENTLY 的等价物）。
pub async fn run_request_log_migration(conn: &mut DbConnection) -> Result<(), DbError> {
    match conn.dialect() {
        Dialect::Pg => run_request_log_migration_pg(conn).await,
        Dialect::MySql => run_request_log_migration_mysql(conn).await,
        Dialect::Sqlite => run_request_log_migration_sqlite(conn).await,
    }
}

/// PG arm：与 boom-audit 历史编排逐语句等价（勿动——PG 无损硬约束）。
///
/// 已分区（relkind 'p'）时走精简路径：只做加列对齐，跳过表/索引 DDL——
/// 父表索引归 retention 模块（`idx_request_log_p_` 前缀）；在此对分区父表
/// CREATE INDEX 会自动传播到全部既有分区，等于对大 legacy 分区做索引重建。
/// 分区父表上的 ALTER ADD COLUMN 自动传播到全部分区，加列演进无需感知分区化。
async fn run_request_log_migration_pg(conn: &mut DbConnection) -> Result<(), DbError> {
    if super::retention::request_log_partitioned(conn).await {
        for sql in REQUEST_LOG_PG_ALTERS {
            execute_alter(conn, sql).await;
        }
        return Ok(());
    }
    // CREATE TABLE + base indexes.
    for stmt in request_log_ddl(Dialect::Pg).split(';') {
        let trimmed = stmt.trim();
        if !trimmed.is_empty() {
            q(trimmed).execute(&mut *conn).await?;
        }
    }
    for sql in REQUEST_LOG_PG_ALTERS {
        execute_alter(conn, sql).await;
    }
    // 探针"出错即 false"（能力结论还会进程级缓存为不支持）：已分区的
    // 父表可能被误判为 legacy——下面的旧名 CREATE INDEX 会在分区父表上
    // 传播重建（阻塞，且与 retention 管理的 idx_request_log_p_* 重复）。
    // 索引 DDL 前直查 catalog 复核，命中即跳过索引段并告警。
    if super::retention::partitioned_parent_direct(conn).await {
        tracing::warn!(
            "boom_request_log is a partitioned parent but the partition probe \
             returned false — skipping legacy index DDL (indexes owned by retention)"
        );
        return Ok(());
    }
    let _ = q(
        r#"CREATE INDEX IF NOT EXISTS idx_request_log_model_name ON boom_request_log(model_name)"#,
    )
    .execute(&mut *conn)
    .await;
    // Composite index for dashboard time-window aggregations filtering by api_path.
    let _ = q(
        r#"CREATE INDEX IF NOT EXISTS idx_request_log_created_apipath
           ON boom_request_log(created_at DESC, api_path)"#,
    )
    .execute(&mut *conn)
    .await;
    for &(index_name, index_def) in REQUEST_LOG_INDEXES {
        create_index_concurrently(conn, index_name, index_def).await;
    }
    Ok(())
}

/// 既有加列序列（PG 形状，历史顺序保留）。列语义注释随语句：
///   - key_alias: litellm-compatible alias for display。
///   - deployment_id: resolved deployment id at request time。
///   - model_name: resolved deployment model name (may differ from requested model)。
///   - client_ip: tracking the originating client IP。
///   - ttft_ms: streaming Time-To-First-Token。
///   - cached_tokens: vLLM-reported real KV-cache hit (prompt_tokens_details.cached_tokens)。
///   - schedule_policy / kv_*_blocks / trie_* / request_tokens: DFX scheduling
///     observability — columns on boom_request_log (one INSERT, no JOIN needed
///     for dashboard). Raw counts; ratios derived on read。
///   - queue_wait_ms: time the request spent waiting in the gateway's
///     per-deployment flow control queue before being dispatched to upstream.
///     NULL when the deployment has no flow control slot (pass-through) or on
///     the error paths that fire before acquire() returns。
///   - user_tag1/2/3: values of the configured user_tag_headers (up to 3), one
///     independent column per configured header in list order — identifies
///     which end user made the request when a key is shared by multiple users.
///     NULL slot = header unconfigured or absent on the request。The legacy
///     ';' joined `user_tag` column predating these is NOT created, read, or
///     migrated — leftover columns/data in existing databases are the
///     operator's to drop manually (a per-boot backfill scan of the whole
///     table cost more than the data was worth)。
///   - instance_id: stable id (server.instance_id or derived host:port) of
///     the gateway instance that recorded the row — per-instance attribution
///     on the analytics board。NULL on rows written by older binaries。
const REQUEST_LOG_PG_ALTERS: &[&str] = &[
    r#"ALTER TABLE boom_request_log ADD COLUMN IF NOT EXISTS key_alias TEXT"#,
    r#"ALTER TABLE boom_request_log ADD COLUMN IF NOT EXISTS deployment_id TEXT"#,
    r#"ALTER TABLE boom_request_log ADD COLUMN IF NOT EXISTS model_name TEXT"#,
    r#"ALTER TABLE boom_request_log ADD COLUMN IF NOT EXISTS client_ip TEXT"#,
    r#"ALTER TABLE boom_request_log ADD COLUMN IF NOT EXISTS ttft_ms INTEGER"#,
    r#"ALTER TABLE boom_request_log ADD COLUMN IF NOT EXISTS cached_tokens BIGINT"#,
    r#"ALTER TABLE boom_request_log ADD COLUMN IF NOT EXISTS schedule_policy TEXT"#,
    r#"ALTER TABLE boom_request_log ADD COLUMN IF NOT EXISTS kv_hit_blocks BIGINT"#,
    r#"ALTER TABLE boom_request_log ADD COLUMN IF NOT EXISTS kv_input_blocks BIGINT"#,
    r#"ALTER TABLE boom_request_log ADD COLUMN IF NOT EXISTS trie_blocks BIGINT"#,
    r#"ALTER TABLE boom_request_log ADD COLUMN IF NOT EXISTS trie_max_blocks BIGINT"#,
    r#"ALTER TABLE boom_request_log ADD COLUMN IF NOT EXISTS request_tokens BIGINT"#,
    r#"ALTER TABLE boom_request_log ADD COLUMN IF NOT EXISTS queue_wait_ms INTEGER"#,
    r#"ALTER TABLE boom_request_log ADD COLUMN IF NOT EXISTS user_tag1 TEXT"#,
    r#"ALTER TABLE boom_request_log ADD COLUMN IF NOT EXISTS user_tag2 TEXT"#,
    r#"ALTER TABLE boom_request_log ADD COLUMN IF NOT EXISTS user_tag3 TEXT"#,
    r#"ALTER TABLE boom_request_log ADD COLUMN IF NOT EXISTS instance_id TEXT"#,
];

/// 既有复合索引（仅保留存量索引，不向千万级大表追加新索引；统一走 CONCURRENTLY + 暖重启探测）。
const REQUEST_LOG_INDEXES: &[(&str, &str)] = &[
    // Per-key log pagination & key_alias -> key_hash pushdown:
    // WHERE key_hash = $1 / ANY($1) ORDER BY created_at DESC LIMIT/OFFSET.
    (
        "idx_request_log_key_created",
        "ON boom_request_log(key_hash, created_at DESC)",
    ),
    // Analytics model detail page & model -> exact model pushdown:
    // WHERE model = $1 / ANY($1) AND created_at >= $2 ORDER BY created_at DESC.
    (
        "idx_request_log_model_created",
        "ON boom_request_log(model, created_at DESC)",
    ),
];

/// 以 `CREATE INDEX CONCURRENTLY` 创建索引（不阻塞 LogWriter 批量写入）。
///
/// PG-arm 专用（`pg_class`/`pg_index` 目录探测）。
/// - 暖重启先查 `pg_class`/`pg_index`（纯只读 SELECT），索引已有效则直接跳过零 DDL；
/// - 若在大表上因 `statement_timeout` 超时失败，仅清理无效索引并告警，**不降级为锁表建索引**；
/// - 仅在底层兼容库不支持 `CONCURRENTLY`（如部分 GaussDB 版本）时回退普通 `CREATE INDEX`。
async fn create_index_concurrently(
    conn: &mut DbConnection,
    index_name: &str,
    index_def: &str,
) {
    let valid_exists: bool = qs::<bool>(
        "SELECT EXISTS (
             SELECT 1
             FROM pg_class c
             JOIN pg_index i ON i.indexrelid = c.oid
             WHERE c.relname = $1 AND i.indisvalid AND pg_table_is_visible(c.oid)
         )",
    )
    .bind(index_name)
    .fetch_optional(&mut *conn)
    .await
    .unwrap_or(None)
    .unwrap_or(false);
    if valid_exists {
        return;
    }

    let concurrent_sql = format!("CREATE INDEX CONCURRENTLY IF NOT EXISTS {index_name} {index_def}");
    let Err(e) = q(&concurrent_sql).execute(&mut *conn).await else {
        return;
    };

    let msg = e.to_string();
    if boom_db::is_statement_timeout(&e) {
        tracing::warn!(
            index = index_name,
            error = %msg,
            "CREATE INDEX CONCURRENTLY timed out on large table; skipping blocking fallback. \
             Run manually off-peak: {}",
            concurrent_sql
        );
        let _ = q(format!("DROP INDEX CONCURRENTLY IF EXISTS {index_name}"))
            .execute(&mut *conn)
            .await;
        return;
    }

    tracing::warn!(
        index = index_name,
        error = %msg,
        "CREATE INDEX CONCURRENTLY failed, falling back to plain CREATE INDEX"
    );
    let _ = q(format!("DROP INDEX IF EXISTS {index_name}"))
        .execute(&mut *conn)
        .await;
    let plain_sql = format!("CREATE INDEX IF NOT EXISTS {index_name} {index_def}");
    if let Err(plain_err) = q(&plain_sql).execute(&mut *conn).await {
        tracing::warn!(
            index = index_name,
            error = %plain_err,
            "Plain CREATE INDEX fallback also failed (continuing startup)"
        );
    }
}

/// MySql arm：CREATE（原生幂等）→ `existing_columns` 批量探针 → 缺失列
/// 逐条补 → `index_missing` 探针补索引。列定义与 PG execute_alter 序列
/// 一一对应（`model_name` 进索引 → VARCHAR(255)）。
async fn run_request_log_migration_mysql(conn: &mut DbConnection) -> Result<(), DbError> {
    run_ddl(conn, request_log_ddl(Dialect::MySql)).await?;

    // (列名, 列定义) —— 与 PG execute_alter 序列同序。
    let add_columns: &[(&str, &str)] = &[
        ("key_alias", "TEXT"),
        ("deployment_id", "TEXT"),
        ("model_name", "VARCHAR(255)"),
        ("client_ip", "TEXT"),
        ("ttft_ms", "INTEGER"),
        ("cached_tokens", "BIGINT"),
        ("schedule_policy", "TEXT"),
        ("kv_hit_blocks", "BIGINT"),
        ("kv_input_blocks", "BIGINT"),
        ("trie_blocks", "BIGINT"),
        ("trie_max_blocks", "BIGINT"),
        ("request_tokens", "BIGINT"),
        ("queue_wait_ms", "INTEGER"),
        ("user_tag1", "TEXT"),
        ("user_tag2", "TEXT"),
        ("user_tag3", "TEXT"),
        ("instance_id", "TEXT"),
    ];
    let existing = boom_db::existing_columns(conn, "boom_request_log").await;
    for (col, decl) in add_columns {
        if !existing.iter().any(|c| c == col) {
            // 吞错语义与 execute_alter 一致（列添加非致命）。
            let _ = q(format!("ALTER TABLE boom_request_log ADD COLUMN {col} {decl}"))
                .execute(&mut *conn)
                .await;
        }
    }

    // (索引名, 串) —— 基础 3 条 + 升级 2 条 + 复合 2 条。InnoDB online
    // DDL 建索引不锁写（CONCURRENTLY 的等价物），无需 fallback。
    let indexes: &[(&str, &str)] = &[
        (
            "idx_request_log_created",
            "CREATE INDEX idx_request_log_created ON boom_request_log (created_at DESC)",
        ),
        (
            "idx_request_log_key_hash",
            "CREATE INDEX idx_request_log_key_hash ON boom_request_log (key_hash)",
        ),
        (
            "idx_request_log_model",
            "CREATE INDEX idx_request_log_model ON boom_request_log (model)",
        ),
        (
            "idx_request_log_model_name",
            "CREATE INDEX idx_request_log_model_name ON boom_request_log (model_name)",
        ),
        (
            "idx_request_log_created_apipath",
            "CREATE INDEX idx_request_log_created_apipath ON boom_request_log (created_at DESC, api_path)",
        ),
        (
            "idx_request_log_key_created",
            "CREATE INDEX idx_request_log_key_created ON boom_request_log (key_hash, created_at DESC)",
        ),
        (
            "idx_request_log_model_created",
            "CREATE INDEX idx_request_log_model_created ON boom_request_log (model, created_at DESC)",
        ),
    ];
    for (name, ddl) in indexes {
        if boom_db::index_missing(conn, "boom_request_log", name).await {
            let _ = q(*ddl).execute(&mut *conn).await;
        }
    }
    Ok(())
}

/// SQLite arm：CREATE → 探针补列 → `CREATE INDEX IF NOT EXISTS`。
async fn run_request_log_migration_sqlite(conn: &mut DbConnection) -> Result<(), DbError> {
    run_ddl(conn, request_log_ddl(Dialect::Sqlite)).await?;

    let add_columns: &[(&str, &str)] = &[
        ("key_alias", "TEXT"),
        ("deployment_id", "TEXT"),
        ("model_name", "TEXT"),
        ("client_ip", "TEXT"),
        ("ttft_ms", "INTEGER"),
        ("cached_tokens", "BIGINT"),
        ("schedule_policy", "TEXT"),
        ("kv_hit_blocks", "BIGINT"),
        ("kv_input_blocks", "BIGINT"),
        ("trie_blocks", "BIGINT"),
        ("trie_max_blocks", "BIGINT"),
        ("request_tokens", "BIGINT"),
        ("queue_wait_ms", "INTEGER"),
        ("user_tag1", "TEXT"),
        ("user_tag2", "TEXT"),
        ("user_tag3", "TEXT"),
        ("instance_id", "TEXT"),
    ];
    let existing = boom_db::existing_columns(conn, "boom_request_log").await;
    for (col, decl) in add_columns {
        if !existing.iter().any(|c| c == col) {
            let _ = q(format!("ALTER TABLE boom_request_log ADD COLUMN {col} {decl}"))
                .execute(&mut *conn)
                .await;
        }
    }

    let indexes: &[&str] = &[
        "CREATE INDEX IF NOT EXISTS idx_request_log_created ON boom_request_log (created_at DESC)",
        "CREATE INDEX IF NOT EXISTS idx_request_log_key_hash ON boom_request_log (key_hash)",
        "CREATE INDEX IF NOT EXISTS idx_request_log_model ON boom_request_log (model)",
        "CREATE INDEX IF NOT EXISTS idx_request_log_model_name ON boom_request_log (model_name)",
        "CREATE INDEX IF NOT EXISTS idx_request_log_created_apipath ON boom_request_log (created_at DESC, api_path)",
        "CREATE INDEX IF NOT EXISTS idx_request_log_key_created ON boom_request_log (key_hash, created_at DESC)",
        "CREATE INDEX IF NOT EXISTS idx_request_log_model_created ON boom_request_log (model, created_at DESC)",
    ];
    for ddl in indexes {
        let _ = q(*ddl).execute(&mut *conn).await;
    }
    Ok(())
}

/// DDL for the `boom_user_tag_config` single-row table: the DB-authoritative
/// copy of the `user_tag_headers` list (header names whose values are recorded
/// into `boom_request_log.user_tag1/2/3` for per-user attribution on shared
/// keys).
/// The row is absent on fresh databases — the boot path adopts the YAML
/// `general_settings.user_tag_headers` value as the seed, after which the DB
/// is authoritative and the YAML section is inert.
///
/// Dialect notes (MySql arm): `JSONB` → `JSON` + 括号默认值（8.0.13+）；
/// `CHECK (id = 1)` 8.0.16+ 强制执行。
pub fn user_tag_config_ddl(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Pg => r#"CREATE TABLE IF NOT EXISTS boom_user_tag_config (
    id         INTEGER PRIMARY KEY DEFAULT 1 CHECK (id = 1),
    headers    JSONB NOT NULL DEFAULT '[]',
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
)"#,
        Dialect::MySql => r#"CREATE TABLE IF NOT EXISTS boom_user_tag_config (
    id         INTEGER PRIMARY KEY DEFAULT 1 CHECK (id = 1),
    headers    JSON NOT NULL DEFAULT ('[]'),
    updated_at DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6)
)"#,
        Dialect::Sqlite => r#"CREATE TABLE IF NOT EXISTS boom_user_tag_config (
    id         INTEGER PRIMARY KEY DEFAULT 1 CHECK (id = 1),
    headers    TEXT NOT NULL DEFAULT '[]',
    updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now'))
)"#,
    }
}

/// Run an idempotent `ALTER TABLE ... ADD COLUMN IF NOT EXISTS` best-effort:
/// returns Ok even if the DB refuses the statement (some PG-compatible
/// backends reject `IF NOT EXISTS`). Errors on the base `CREATE TABLE`
/// above are propagated, but column additions are non-fatal.
async fn execute_alter(conn: &mut DbConnection, sql: &str) {
    let _ = q(sql).execute(&mut *conn).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn pg_alters_are_column_only_no_indexes() {
        // 共享常量同时服务量表与分区父表两条路径：父表上 CREATE INDEX 会
        // 传播到全部既有分区（大 legacy 分区重建），索引严禁进本列表。
        assert!(!REQUEST_LOG_PG_ALTERS.is_empty());
        for sql in REQUEST_LOG_PG_ALTERS {
            assert!(sql.contains("ADD COLUMN IF NOT EXISTS"), "non-add-column alter: {sql}");
            assert!(!sql.to_lowercase().contains("create index"), "index in ALTER list: {sql}");
        }
    }

    #[test]
    fn request_log_indexes_have_unique_names_and_valid_target() {
        let mut names = HashSet::new();
        for &(name, def) in REQUEST_LOG_INDEXES {
            assert!(
                names.insert(name),
                "duplicate index name in REQUEST_LOG_INDEXES: {name}"
            );
            assert!(
                name.starts_with("idx_request_log_"),
                "unexpected index prefix: {name}"
            );
            assert!(
                def.starts_with("ON boom_request_log("),
                "index definition must target boom_request_log: {name} -> {def}"
            );
        }
        assert_eq!(names.len(), 2, "must not add new indexes to boom_request_log");
        assert!(names.contains("idx_request_log_key_created"));
        assert!(names.contains("idx_request_log_model_created"));
    }

    #[test]
    fn mysql_ddl_avoids_pg_only_syntax() {
        for ddl in [request_log_ddl(Dialect::MySql), user_tag_config_ddl(Dialect::MySql)] {
            let lower = ddl.to_lowercase();
            for banned in [
                "timestamptz",
                "jsonb",
                "gen_random_uuid",
                "text[]",
                "now()",
                "concurrently",
                "add column if not exists",
                "create index if not exists",
            ] {
                assert!(
                    !lower.contains(banned),
                    "MySql DDL contains PG-only syntax {banned:?}:\n{ddl}"
                );
            }
        }
    }

    #[test]
    fn mysql_ddl_uuid_pk_is_binary16() {
        let ddl = request_log_ddl(Dialect::MySql);
        assert!(ddl.contains("id             BINARY(16) PRIMARY KEY DEFAULT (UUID_TO_BIN(UUID()))"));
        // 进索引的 TEXT 列转 VARCHAR。
        assert!(ddl.contains("key_hash       VARCHAR(255) NOT NULL"));
        assert!(ddl.contains("model          VARCHAR(255) NOT NULL"));
        assert!(ddl.contains("api_path       VARCHAR(255) NOT NULL"));
    }

    #[test]
    fn pg_ddl_strings_preserved() {
        assert!(request_log_ddl(Dialect::Pg).contains("id             UUID PRIMARY KEY DEFAULT gen_random_uuid()"));
        assert!(request_log_ddl(Dialect::Pg).contains("CREATE INDEX IF NOT EXISTS idx_request_log_created"));
        assert!(user_tag_config_ddl(Dialect::Pg).contains("headers    JSONB NOT NULL DEFAULT '[]'"));
    }
}
