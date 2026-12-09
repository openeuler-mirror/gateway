use boom_db::{q, run_ddl, DbConnection, DbError, Dialect};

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
    }
}

/// Run the request_log migration on a single connection (DDL is idempotent).
///
/// The caller is expected to have set `lock_timeout` on `conn` already —
/// boom-main's `run_all_migrations` does this for the whole
/// migration sequence. All `boom_request_log` DDL lives here, the sole owner
/// of that table per the architecture rules.
///
/// Dialect dispatch: PG arm 保持原编排逐字节不变（逐条 q/execute_alter +
/// CONCURRENTLY+fallback）；MySql arm 以 `existing_columns`/`index_missing`
/// 探针先行——错误同样吞掉（execute_alter 的历史语义：列添加非致命），
/// InnoDB online DDL 建索引不阻塞写入（CONCURRENTLY 的等价物）。
pub async fn run_request_log_migration(conn: &mut DbConnection) -> Result<(), DbError> {
    match conn.dialect() {
        Dialect::Pg => run_request_log_migration_pg(conn).await,
        Dialect::MySql => run_request_log_migration_mysql(conn).await,
    }
}

/// PG arm：与 boom-audit 历史编排逐字节一致（勿动——PG 无损硬约束）。
async fn run_request_log_migration_pg(conn: &mut DbConnection) -> Result<(), DbError> {
    // CREATE TABLE + base indexes.
    for stmt in request_log_ddl(Dialect::Pg).split(';') {
        let trimmed = stmt.trim();
        if !trimmed.is_empty() {
            q(trimmed).execute(&mut *conn).await?;
        }
    }
    // key_alias: litellm-compatible alias for display.
    execute_alter(
        conn,
        r#"ALTER TABLE boom_request_log ADD COLUMN IF NOT EXISTS key_alias TEXT"#,
    )
    .await;
    // deployment_id: resolved deployment id at request time.
    execute_alter(
        conn,
        r#"ALTER TABLE boom_request_log ADD COLUMN IF NOT EXISTS deployment_id TEXT"#,
    )
    .await;
    // model_name: resolved deployment model name (may differ from requested model).
    execute_alter(
        conn,
        r#"ALTER TABLE boom_request_log ADD COLUMN IF NOT EXISTS model_name TEXT"#,
    )
    .await;
    // client_ip: tracking the originating client IP.
    execute_alter(
        conn,
        r#"ALTER TABLE boom_request_log ADD COLUMN IF NOT EXISTS client_ip TEXT"#,
    )
    .await;
    let _ = q(
        r#"CREATE INDEX IF NOT EXISTS idx_request_log_model_name ON boom_request_log(model_name)"#,
    )
    .execute(&mut *conn)
    .await;
    // ttft_ms: streaming Time-To-First-Token.
    execute_alter(
        conn,
        r#"ALTER TABLE boom_request_log ADD COLUMN IF NOT EXISTS ttft_ms INTEGER"#,
    )
    .await;
    // Composite index for dashboard time-window aggregations filtering by api_path.
    let _ = q(
        r#"CREATE INDEX IF NOT EXISTS idx_request_log_created_apipath
           ON boom_request_log(created_at DESC, api_path)"#,
    )
    .execute(&mut *conn)
    .await;
    // cached_tokens: vLLM-reported real KV-cache hit (prompt_tokens_details.cached_tokens).
    execute_alter(
        conn,
        r#"ALTER TABLE boom_request_log ADD COLUMN IF NOT EXISTS cached_tokens BIGINT"#,
    )
    .await;
    // DFX scheduling observability — columns on boom_request_log (one INSERT,
    // no JOIN needed for dashboard). Raw counts; ratios derived on read.
    execute_alter(conn, r#"ALTER TABLE boom_request_log ADD COLUMN IF NOT EXISTS schedule_policy TEXT"#).await;
    execute_alter(conn, r#"ALTER TABLE boom_request_log ADD COLUMN IF NOT EXISTS kv_hit_blocks BIGINT"#).await;
    execute_alter(conn, r#"ALTER TABLE boom_request_log ADD COLUMN IF NOT EXISTS kv_input_blocks BIGINT"#).await;
    execute_alter(conn, r#"ALTER TABLE boom_request_log ADD COLUMN IF NOT EXISTS trie_blocks BIGINT"#).await;
    execute_alter(conn, r#"ALTER TABLE boom_request_log ADD COLUMN IF NOT EXISTS trie_max_blocks BIGINT"#).await;
    execute_alter(conn, r#"ALTER TABLE boom_request_log ADD COLUMN IF NOT EXISTS request_tokens BIGINT"#).await;
    // queue_wait_ms: time the request spent waiting in the gateway's
    // per-deployment flow control queue before being dispatched to
    // upstream. Pairs with ttft_ms / duration_ms to decompose total
    // latency into queue + upstream + gateway overhead. NULL when the
    // deployment has no flow control slot (pass-through) or on the
    // error paths that fire before acquire() returns.
    execute_alter(conn, r#"ALTER TABLE boom_request_log ADD COLUMN IF NOT EXISTS queue_wait_ms INTEGER"#).await;
    // user_tag1/2/3: values of the configured user_tag_headers (up to 3),
    // one independent column per configured header in list order — identifies
    // which end user made the request when a key is shared by multiple users.
    // NULL slot = header unconfigured or absent on the request. The legacy
    // ';' joined `user_tag` column predating these is NOT created, read, or
    // migrated — leftover columns/data in existing databases are the
    // operator's to drop manually (a per-boot backfill scan of the whole
    // table cost more than the data was worth).
    execute_alter(conn, r#"ALTER TABLE boom_request_log ADD COLUMN IF NOT EXISTS user_tag1 TEXT"#).await;
    execute_alter(conn, r#"ALTER TABLE boom_request_log ADD COLUMN IF NOT EXISTS user_tag2 TEXT"#).await;
    execute_alter(conn, r#"ALTER TABLE boom_request_log ADD COLUMN IF NOT EXISTS user_tag3 TEXT"#).await;
    // instance_id: stable id (server.instance_id or derived host:port) of
    // the gateway instance that recorded the row — per-instance attribution
    // on the analytics board. NULL on rows written by older binaries.
    execute_alter(conn, r#"ALTER TABLE boom_request_log ADD COLUMN IF NOT EXISTS instance_id TEXT"#).await;
    // Composite index for per-key log pagination (user dashboard logs page):
    // WHERE key_hash = $1 ORDER BY created_at DESC LIMIT/OFFSET. Without it
    // the planner fetches ALL of a busy key's rows and sorts them on every
    // page view. CONCURRENTLY avoids blocking the batch INSERT writer while
    // the index builds on a large table; fall back to a plain CREATE INDEX
    // for PG-compatible backends that don't support it (some GaussDB builds).
    // A failed CONCURRENTLY build can leave an INVALID index behind, so the
    // fallback drops it first instead of relying on IF NOT EXISTS.
    let concurrent = q(
        r#"CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_request_log_key_created
           ON boom_request_log(key_hash, created_at DESC)"#,
    )
    .execute(&mut *conn)
    .await;
    if let Err(e) = concurrent {
        tracing::warn!(
            "CREATE INDEX CONCURRENTLY failed ({}), falling back to plain CREATE INDEX",
            e
        );
        let _ = q(r#"DROP INDEX IF EXISTS idx_request_log_key_created"#)
            .execute(&mut *conn)
            .await;
        let _ = q(
            r#"CREATE INDEX IF NOT EXISTS idx_request_log_key_created
               ON boom_request_log(key_hash, created_at DESC)"#,
        )
        .execute(&mut *conn)
        .await;
    }
    // Composite index for the analytics model detail page: windows filter
    // on one model over a time range (WHERE model = $1 AND created_at >=
    // $2). Same CONCURRENTLY-with-fallback shape as above.
    let concurrent = q(
        r#"CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_request_log_model_created
           ON boom_request_log(model, created_at DESC)"#,
    )
    .execute(&mut *conn)
    .await;
    if let Err(e) = concurrent {
        tracing::warn!(
            "CREATE INDEX CONCURRENTLY failed ({}), falling back to plain CREATE INDEX",
            e
        );
        let _ = q(r#"DROP INDEX IF EXISTS idx_request_log_model_created"#)
            .execute(&mut *conn)
            .await;
        let _ = q(
            r#"CREATE INDEX IF NOT EXISTS idx_request_log_model_created
               ON boom_request_log(model, created_at DESC)"#,
        )
        .execute(&mut *conn)
        .await;
    }
    Ok(())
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
