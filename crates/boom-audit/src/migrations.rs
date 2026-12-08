/// DDL for boom_request_log table + indexes.
pub fn request_log_ddl() -> &'static str {
    r#"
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
"#
}

/// Run the request_log migration on a single connection (DDL is idempotent).
///
/// The caller is expected to have set `lock_timeout` on `conn` already —
/// `boom_dashboard::migrations::run_migrations` does this for the whole
/// migration sequence. All `boom_request_log` DDL lives here, the sole owner
/// of that table per the architecture rules.
pub async fn run_request_log_migration(conn: &mut sqlx::PgConnection) -> Result<(), sqlx::Error> {
    // CREATE TABLE + base indexes.
    for stmt in request_log_ddl().split(';') {
        let trimmed = stmt.trim();
        if !trimmed.is_empty() {
            sqlx::query(trimmed).execute(&mut *conn).await?;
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
    let _ = sqlx::query(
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
    let _ = sqlx::query(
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
    for &(index_name, index_def) in REQUEST_LOG_INDEXES {
        create_index_concurrently(conn, index_name, index_def).await;
    }
    Ok(())
}

/// 控制台日志查询与统计看板所需的高频索引（统一走 CONCURRENTLY + 暖重启探测）。
const REQUEST_LOG_INDEXES: &[(&str, &str)] = &[
    // Per-key log pagination (user dashboard logs page):
    // WHERE key_hash = $1 ORDER BY created_at DESC LIMIT/OFFSET.
    (
        "idx_request_log_key_created",
        "ON boom_request_log(key_hash, created_at DESC)",
    ),
    // Analytics model detail page & exact `=model` filter:
    // WHERE model = $1 AND created_at >= $2 ORDER BY created_at DESC.
    (
        "idx_request_log_model_created",
        "ON boom_request_log(model, created_at DESC)",
    ),
    // Exact or prefix lookup by request_id (UUID / req-*).
    (
        "idx_request_log_request_id",
        "ON boom_request_log(request_id text_pattern_ops) WHERE request_id IS NOT NULL",
    ),
    // Exact or prefix lookup by client_ip ordered by newest first.
    (
        "idx_request_log_client_ip_created",
        "ON boom_request_log(client_ip text_pattern_ops, created_at DESC) WHERE client_ip IS NOT NULL",
    ),
    // Partial index (~1% rows) for error_type filters without scanning 200 OK rows.
    (
        "idx_request_log_error_created",
        "ON boom_request_log(created_at DESC) WHERE error_type IS NOT NULL",
    ),
    // Partial index (~1% rows) for status=error and non-200 status_code filters.
    (
        "idx_request_log_non200_created",
        "ON boom_request_log(status_code, created_at DESC) WHERE status_code != 200",
    ),
    // Case-insensitive prefix lookup for model filter (lower(model) LIKE 'xxx%').
    (
        "idx_request_log_model_lower_created",
        "ON boom_request_log(lower(model) text_pattern_ops, created_at DESC)",
    ),
    // Multi-instance log filter (instance_id LIKE 'xxx%' ORDER BY created_at DESC).
    (
        "idx_request_log_instance_created",
        "ON boom_request_log(instance_id text_pattern_ops, created_at DESC) WHERE instance_id IS NOT NULL",
    ),
];

/// 以 `CREATE INDEX CONCURRENTLY` 创建索引（不阻塞 LogWriter 批量写入）。
///
/// - 暖重启先查 `pg_class`/`pg_index`（纯只读 SELECT），索引已有效则直接跳过零 DDL；
/// - 若在大表上因 `statement_timeout` 超时失败，仅清理无效索引并告警，**不降级为锁表建索引**；
/// - 仅在底层兼容库不支持 `CONCURRENTLY`（如部分 GaussDB 版本）时回退普通 `CREATE INDEX`。
async fn create_index_concurrently(
    conn: &mut sqlx::PgConnection,
    index_name: &str,
    index_def: &str,
) {
    let valid_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1
             FROM pg_class c
             JOIN pg_index i ON i.indexrelid = c.oid
             WHERE c.relname = $1 AND i.indisvalid AND pg_table_is_visible(c.oid)
         )",
    )
    .bind(index_name)
    .fetch_one(&mut *conn)
    .await
    .unwrap_or(false);
    if valid_exists {
        return;
    }

    let concurrent_sql = format!("CREATE INDEX CONCURRENTLY IF NOT EXISTS {index_name} {index_def}");
    let Err(e) = sqlx::query(&concurrent_sql).execute(&mut *conn).await else {
        return;
    };

    let msg = e.to_string();
    if msg.contains("statement timeout") || msg.contains("canceling statement") {
        tracing::warn!(
            index = index_name,
            error = %msg,
            "CREATE INDEX CONCURRENTLY timed out on large table; skipping blocking fallback. \
             Run manually off-peak: {}",
            concurrent_sql
        );
        let _ = sqlx::query(&format!("DROP INDEX CONCURRENTLY IF EXISTS {index_name}"))
            .execute(&mut *conn)
            .await;
        return;
    }

    tracing::warn!(
        index = index_name,
        error = %msg,
        "CREATE INDEX CONCURRENTLY failed, falling back to plain CREATE INDEX"
    );
    let _ = sqlx::query(&format!("DROP INDEX IF EXISTS {index_name}"))
        .execute(&mut *conn)
        .await;
    let plain_sql = format!("CREATE INDEX IF NOT EXISTS {index_name} {index_def}");
    if let Err(plain_err) = sqlx::query(&plain_sql).execute(&mut *conn).await {
        tracing::warn!(
            index = index_name,
            error = %plain_err,
            "Plain CREATE INDEX fallback also failed (continuing startup)"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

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
        assert!(names.contains("idx_request_log_request_id"));
        assert!(names.contains("idx_request_log_client_ip_created"));
        assert!(names.contains("idx_request_log_error_created"));
        assert!(names.contains("idx_request_log_non200_created"));
        assert!(names.contains("idx_request_log_model_lower_created"));
        assert!(names.contains("idx_request_log_instance_created"));
    }
}

/// DDL for the `boom_user_tag_config` single-row table: the DB-authoritative
/// copy of the `user_tag_headers` list (header names whose values are recorded
/// into `boom_request_log.user_tag1/2/3` for per-user attribution on shared
/// keys).
/// The row is absent on fresh databases — the boot path adopts the YAML
/// `general_settings.user_tag_headers` value as the seed, after which the DB
/// is authoritative and the YAML section is inert.
pub fn user_tag_config_ddl() -> &'static str {
    r#"CREATE TABLE IF NOT EXISTS boom_user_tag_config (
    id         INTEGER PRIMARY KEY DEFAULT 1 CHECK (id = 1),
    headers    JSONB NOT NULL DEFAULT '[]',
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
)"#
}

/// Run an idempotent `ALTER TABLE ... ADD COLUMN IF NOT EXISTS` best-effort:
/// returns Ok even if the DB refuses the statement (some PG-compatible
/// backends reject `IF NOT EXISTS`). Errors on the base `CREATE TABLE`
/// above are propagated, but column additions are non-fatal.
async fn execute_alter(conn: &mut sqlx::PgConnection, sql: &str) {
    let _ = sqlx::query(sql).execute(&mut *conn).await;
}
