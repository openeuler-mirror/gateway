use boom_db::{q, DbError, DbPool, Dialect};

/// One row per live gateway process. `snapshot` is a JSON blob (TEXT,
/// serialized by the caller) carrying coarse telemetry for the cluster
/// overview page. `started_at`/`heartbeat_at` default to DB NOW().
pub fn instance_state_ddl(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Pg => r#"
CREATE TABLE IF NOT EXISTS boom_instance_state (
    instance_id     TEXT PRIMARY KEY,
    hostname        TEXT NOT NULL,
    pid             BIGINT NOT NULL,
    version         TEXT,
    advertise_addr  TEXT,
    snapshot        TEXT,
    started_at      TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    heartbeat_at    TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
"#,
        // instance_id 是 `host:port` 形短标识（PK 列 TEXT → VARCHAR）。
        Dialect::MySql => r#"
CREATE TABLE IF NOT EXISTS boom_instance_state (
    instance_id     VARCHAR(255) PRIMARY KEY,
    hostname        TEXT NOT NULL,
    pid             BIGINT NOT NULL,
    version         TEXT,
    advertise_addr  TEXT,
    snapshot        TEXT,
    started_at      DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
    heartbeat_at    DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6)
);
"#,
        Dialect::Sqlite => r#"
CREATE TABLE IF NOT EXISTS boom_instance_state (
    instance_id     TEXT PRIMARY KEY,
    hostname        TEXT NOT NULL,
    pid             BIGINT NOT NULL,
    version         TEXT,
    advertise_addr  TEXT,
    snapshot        TEXT,
    started_at      TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now')),
    heartbeat_at    TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now'))
);
"#,
    }
}

/// DB-as-changelog signal table. Writers bump the category counter after
/// committing a business write; instances poll and reconcile the changed
/// category. Tiny table, cheap to poll cluster-wide.
pub fn config_revision_ddl(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Pg => r#"
CREATE TABLE IF NOT EXISTS boom_config_revision (
    category    TEXT PRIMARY KEY,
    revision    BIGINT NOT NULL DEFAULT 0,
    updated_at  TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
"#,
        Dialect::MySql => r#"
CREATE TABLE IF NOT EXISTS boom_config_revision (
    category    VARCHAR(255) PRIMARY KEY,
    revision    BIGINT NOT NULL DEFAULT 0,
    updated_at  DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6)
);
"#,
        Dialect::Sqlite => r#"
CREATE TABLE IF NOT EXISTS boom_config_revision (
    category    TEXT PRIMARY KEY,
    revision    BIGINT NOT NULL DEFAULT 0,
    updated_at  TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now'))
);
"#,
    }
}

pub async fn run(pool: &DbPool) -> Result<(), DbError> {
    let dialect = pool.dialect();
    q(instance_state_ddl(dialect)).execute(pool).await?;
    q(config_revision_ddl(dialect)).execute(pool).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ddl_is_gaussdb_safe() {
        // GaussDB: no ON CONFLICT in DDL/DML, TEXT PKs, DB-side NOW().
        for ddl in [instance_state_ddl(Dialect::Pg), config_revision_ddl(Dialect::Pg)] {
            let lower = ddl.to_lowercase();
            assert!(lower.contains("create table if not exists"));
            assert!(!lower.contains("on conflict"));
            assert!(
                !lower.contains("uuid"),
                "TEXT ids only — no native uuid type"
            );
        }
    }

    #[test]
    fn mysql_ddl_avoids_pg_only_syntax() {
        for ddl in [instance_state_ddl(Dialect::MySql), config_revision_ddl(Dialect::MySql)] {
            let lower = ddl.to_lowercase();
            for banned in ["timestamptz", "now()", " text primary key"] {
                assert!(
                    !lower.contains(banned),
                    "MySql DDL contains PG-only syntax {banned:?}:\n{ddl}"
                );
            }
        }
        assert!(instance_state_ddl(Dialect::MySql).contains("instance_id     VARCHAR(255) PRIMARY KEY"));
        assert!(config_revision_ddl(Dialect::MySql).contains("category    VARCHAR(255) PRIMARY KEY"));
    }
}
