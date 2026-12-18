use boom_db::{index_missing, q, run_ddl, DbConnection, DbError, Dialect};

/// DDL for the response store tables (Response.md §6.8, ADR-02 checkpoint
/// model). Idempotent — safe on every startup.
///
/// Dialect notes (MySql arm): 本串只含两张 `CREATE TABLE`——PG 串内嵌的
/// 三个二级索引由 [`run`] 以 `index_missing` 探针先行。PK/FK 列
/// （`id` / `response_id`）→ `VARCHAR(255)`；`key_hash` 进索引 →
/// `VARCHAR(255)`；`REFERENCES … ON DELETE CASCADE` MySQL 原生支持
/// （InnoDB 自动为 FK 列建索引）。
pub fn response_store_ddl(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Pg => r#"
CREATE TABLE IF NOT EXISTS boom_response (
    id                   TEXT PRIMARY KEY,
    previous_response_id TEXT,
    key_hash             TEXT NOT NULL,
    model                TEXT NOT NULL,
    instructions         TEXT,
    tools_json           JSONB,
    history_item_ids     JSONB NOT NULL,
    status               TEXT NOT NULL,
    response_json        JSONB NOT NULL,
    created_at           TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    expires_at           TIMESTAMPTZ NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_boom_response_expires ON boom_response (expires_at);
CREATE INDEX IF NOT EXISTS idx_boom_response_key_hash ON boom_response (key_hash);

CREATE TABLE IF NOT EXISTS boom_response_item (
    id          TEXT NOT NULL,
    response_id TEXT NOT NULL REFERENCES boom_response(id) ON DELETE CASCADE,
    seq         INTEGER NOT NULL,
    data        JSONB NOT NULL,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    -- Composite PK: passthrough item ids are upstream-minted and only
    -- unique WITHIN one response (e.g. per-conversation counters) — a
    -- global single-column PK would fail the whole persist on collisions.
    PRIMARY KEY (response_id, id)
);

CREATE INDEX IF NOT EXISTS idx_boom_response_item_resp ON boom_response_item (response_id, seq);
"#,
        Dialect::MySql => r#"
CREATE TABLE IF NOT EXISTS boom_response (
    id                   VARCHAR(255) PRIMARY KEY,
    previous_response_id VARCHAR(255),
    key_hash             VARCHAR(255) NOT NULL,
    model                TEXT NOT NULL,
    instructions         TEXT,
    tools_json           JSON,
    history_item_ids     JSON NOT NULL,
    status               TEXT NOT NULL,
    response_json        JSON NOT NULL,
    created_at           DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
    expires_at           DATETIME(6) NOT NULL
);

CREATE TABLE IF NOT EXISTS boom_response_item (
    id          VARCHAR(255) NOT NULL,
    response_id VARCHAR(255) NOT NULL,
    seq         INTEGER NOT NULL,
    data        JSON NOT NULL,
    created_at  DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
    PRIMARY KEY (response_id, id),
    CONSTRAINT fk_boom_response_item_resp
        FOREIGN KEY (response_id) REFERENCES boom_response (id) ON DELETE CASCADE
);
"#,
        Dialect::Sqlite => r#"
CREATE TABLE IF NOT EXISTS boom_response (
    id                   TEXT PRIMARY KEY,
    previous_response_id TEXT,
    key_hash             TEXT NOT NULL,
    model                TEXT NOT NULL,
    instructions         TEXT,
    tools_json           TEXT,
    history_item_ids     TEXT NOT NULL,
    status               TEXT NOT NULL,
    response_json        TEXT NOT NULL,
    created_at           TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now')),
    expires_at           TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_boom_response_expires ON boom_response (expires_at);
CREATE INDEX IF NOT EXISTS idx_boom_response_key_hash ON boom_response (key_hash);

CREATE TABLE IF NOT EXISTS boom_response_item (
    id          TEXT NOT NULL,
    response_id TEXT NOT NULL REFERENCES boom_response(id) ON DELETE CASCADE,
    seq         INTEGER NOT NULL,
    data        TEXT NOT NULL,
    created_at  TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now')),
    PRIMARY KEY (response_id, id)
);

CREATE INDEX IF NOT EXISTS idx_boom_response_item_resp ON boom_response_item (response_id, seq);
"#,
    }
}

/// Run the response-store migration: a dedicated connection with a
/// best-effort `lock_timeout` (GaussDB may not support it), then the
/// idempotent DDL as one raw batch (dollar-quote safe).
///
/// MySql arm: CREATE 批次后以 `index_missing` 探针补三个二级索引
/// （MySQL 无 `CREATE INDEX IF NOT EXISTS`；InnoDB online DDL 不锁写）。
pub async fn run(pool: &boom_db::DbPool) -> Result<(), boom_db::DbError> {
    let mut conn = boom_db::prepare_migration_conn(pool).await?;
    run_on_conn(&mut conn).await
}

async fn run_on_conn(conn: &mut DbConnection) -> Result<(), DbError> {
    match conn.dialect() {
        Dialect::Pg => run_ddl(conn, response_store_ddl(Dialect::Pg)).await,
        Dialect::Sqlite => run_ddl(conn, response_store_ddl(Dialect::Sqlite)).await,
        Dialect::MySql => {
            run_ddl(conn, response_store_ddl(Dialect::MySql)).await?;
            let indexes: &[(&str, &str, &str)] = &[
                (
                    "boom_response",
                    "idx_boom_response_expires",
                    "CREATE INDEX idx_boom_response_expires ON boom_response (expires_at)",
                ),
                (
                    "boom_response",
                    "idx_boom_response_key_hash",
                    "CREATE INDEX idx_boom_response_key_hash ON boom_response (key_hash)",
                ),
                (
                    "boom_response_item",
                    "idx_boom_response_item_resp",
                    "CREATE INDEX idx_boom_response_item_resp ON boom_response_item (response_id, seq)",
                ),
            ];
            for (table, name, ddl) in indexes {
                if index_missing(conn, table, name).await {
                    q(*ddl).execute(&mut *conn).await?;
                }
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mysql_ddl_avoids_pg_only_syntax() {
        let ddl = response_store_ddl(Dialect::MySql);
        let lower = ddl.to_lowercase();
        for banned in [
            "timestamptz",
            "jsonb",
            "now()",
            "create index if not exists",
            " text primary key",
        ] {
            assert!(
                !lower.contains(banned),
                "MySql DDL contains PG-only syntax {banned:?}:\n{ddl}"
            );
        }
        assert!(ddl.contains("id                   VARCHAR(255) PRIMARY KEY"));
        // FK 显式命名（MySQL 的 inline REFERENCES 在多语句批里同样合法，
        // 但命名约束便于运维识别）。
        assert!(ddl.contains("CONSTRAINT fk_boom_response_item_resp"));
    }

    #[test]
    fn pg_ddl_strings_preserved() {
        let ddl = response_store_ddl(Dialect::Pg);
        assert!(ddl.contains("id                   TEXT PRIMARY KEY"));
        assert!(ddl.contains("REFERENCES boom_response(id) ON DELETE CASCADE"));
        assert!(ddl.contains("CREATE INDEX IF NOT EXISTS idx_boom_response_expires"));
    }
}
