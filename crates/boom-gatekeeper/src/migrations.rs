//! DDL for the `boom_client_block_rule` table and the
//! `boom_client_blocklist_state` single-row table (owned by this crate,
//! applied centrally by boom-main's `migrations.rs` orchestrator).
//!
//! Dialect notes (MySql arm)：`TEXT` PK 列 → `VARCHAR(255)`（MySQL TEXT
//! 不能做 PK）；`JSONB` → `JSON`；`TIMESTAMPTZ` → `DATETIME(6)`；带字面量
//! DEFAULT 的 `source` → `VARCHAR(64)`（MySQL TEXT 无字面量 DEFAULT）。
//! `CHECK (id = 1)` MySQL 8.0.16+ 强制执行（更早版本解析忽略）。

/// Idempotent DDL — `CREATE TABLE IF NOT EXISTS`, executed on a connection
/// that already holds the dashboard migration lock.
pub fn block_rule_ddl(dialect: boom_db::Dialect) -> &'static str {
    match dialect {
        boom_db::Dialect::Pg => r#"CREATE TABLE IF NOT EXISTS boom_client_block_rule (
    rule_name  TEXT PRIMARY KEY,
    enabled    BOOLEAN NOT NULL DEFAULT true,
    conditions JSONB NOT NULL,
    action     JSONB NOT NULL,
    source     TEXT NOT NULL DEFAULT 'db',
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
)"#,
        boom_db::Dialect::MySql => r#"CREATE TABLE IF NOT EXISTS boom_client_block_rule (
    rule_name  VARCHAR(255) PRIMARY KEY,
    enabled    BOOLEAN NOT NULL DEFAULT true,
    conditions JSON NOT NULL,
    action     JSON NOT NULL,
    source     VARCHAR(64) NOT NULL DEFAULT 'db',
    updated_at DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6)
)"#,
        boom_db::Dialect::Sqlite => r#"CREATE TABLE IF NOT EXISTS boom_client_block_rule (
    rule_name  TEXT PRIMARY KEY,
    enabled    BOOLEAN NOT NULL DEFAULT true,
    conditions TEXT NOT NULL,
    action     TEXT NOT NULL,
    source     TEXT NOT NULL DEFAULT 'db',
    updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now'))
)"#,
    }
}

/// The global blocklist switch, DB-backed so it survives restarts and is
/// shared across future instances. Single row (`id = 1`), created disabled
/// on fresh databases — the boot path adopts the YAML `client_blocklist.
/// enabled` value (or defaults to enabled) when the row is absent, so a
/// fresh DB never silently turns interception off.
pub fn blocklist_state_ddl(dialect: boom_db::Dialect) -> &'static str {
    match dialect {
        boom_db::Dialect::Pg => r#"CREATE TABLE IF NOT EXISTS boom_client_blocklist_state (
    id         INTEGER PRIMARY KEY DEFAULT 1 CHECK (id = 1),
    enabled    BOOLEAN NOT NULL DEFAULT false,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
)"#,
        boom_db::Dialect::MySql => r#"CREATE TABLE IF NOT EXISTS boom_client_blocklist_state (
    id         INTEGER PRIMARY KEY DEFAULT 1 CHECK (id = 1),
    enabled    BOOLEAN NOT NULL DEFAULT false,
    updated_at DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6)
)"#,
        boom_db::Dialect::Sqlite => r#"CREATE TABLE IF NOT EXISTS boom_client_blocklist_state (
    id         INTEGER PRIMARY KEY DEFAULT 1 CHECK (id = 1),
    enabled    BOOLEAN NOT NULL DEFAULT false,
    updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now'))
)"#,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use boom_db::Dialect;

    #[test]
    fn mysql_ddl_avoids_pg_only_syntax() {
        for ddl in [block_rule_ddl(Dialect::MySql), blocklist_state_ddl(Dialect::MySql)] {
            let lower = ddl.to_lowercase();
            for banned in ["timestamptz", "jsonb", "now()", " text primary key"] {
                assert!(
                    !lower.contains(banned),
                    "MySql DDL contains PG-only syntax {banned:?}:\n{ddl}"
                );
            }
        }
        assert!(block_rule_ddl(Dialect::MySql).contains("rule_name  VARCHAR(255) PRIMARY KEY"));
    }

    #[test]
    fn pg_ddl_strings_preserved() {
        assert!(block_rule_ddl(Dialect::Pg).contains("rule_name  TEXT PRIMARY KEY"));
        assert!(blocklist_state_ddl(Dialect::Pg).contains("TIMESTAMPTZ NOT NULL DEFAULT NOW()"));
    }
}
