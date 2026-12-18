//! Dashboard 自有表的 DDL provider（`boom_config` KV、`boom_team_table`、
//! `boom_verification_token`）。
//!
//! 编排（顺序、探测、执行）归 boom-main `migrations.rs`——dashboard
//! 不再编排其他 crate 的 DDL；执行原语（幂等探测、raw_sql 多语句
//! DDL、lock_timeout 会话）归 boom-db。本模块只声明"我的表长什么样"。
//!
//! 注意：`boom_verification_token` / `boom_team_table` 是 boom-auth 的
//! 领域数据但 DDL 归 dashboard——auth 只读，而唯一写方 dashboard 被架构
//! 规则禁止依赖 boom-auth，因此 DDL 挂靠在写方一侧。
//!
//! Dialect dispatch（MySql arm）：`TEXT[]` → `JSON`（配 StrVec 编解码）、
//! `JSONB` → `JSON`、`TIMESTAMP`/`TIMESTAMPTZ` → `DATETIME(6)`（无时区
//! 语义，字面值即 UTC——连接守卫 `time_zone='+00:00'` 对齐）；`timestamp`
//! 无 tz 列同样用 DATETIME（2038 界与隐式时区转换都不引入）。PK 列
//! TEXT → VARCHAR(255)（MySQL TEXT 不能做 PK）；带字面量 DEFAULT 的
//! TEXT → VARCHAR(64)（MySQL TEXT 无字面量 DEFAULT）。

use boom_db::{q, qs, DbConnection, DbError, Dialect};

/// `boom_config` KV 表（含历史 shape 修复）。
///
/// 被废弃的 config-db-authority 实验（P1/P2，在 7bf138d 回退）曾把
/// boom_config 建成带 `section` 列的形态。IF NOT EXISTS 无法把它演化
/// 回 KV 形态——先探测列形态再显式 DROP（ba4b68f 时代 section_store
/// 条件性 legacy-KV DROP 的镜像，方向相反）。Section 行属于已回退的
/// 实验线，当前代码无任何读者。
pub async fn ensure_config_kv_table(conn: &mut DbConnection) -> Result<(), DbError> {
    let is_section_shaped = if conn.dialect() == Dialect::Sqlite {
        boom_db::existing_columns(conn, "boom_config")
            .await
            .iter()
            .any(|c| c == "section")
    } else {
        let section_shaped: Option<String> = qs(
            r#"SELECT column_name FROM information_schema.columns
               WHERE table_name = 'boom_config' AND column_name = 'section'"#,
        )
        .fetch_optional(&mut *conn)
        .await?;
        section_shaped.is_some()
    };
    if is_section_shaped {
        q("DROP TABLE boom_config").execute(&mut *conn).await?;
        tracing::info!(
            "Dropped section-shaped boom_config (reverted config-db-authority experiment leftover)"
        );
    }
    q(config_kv_ddl(conn.dialect())).execute(&mut *conn).await?;
    Ok(())
}

fn config_kv_ddl(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Pg => r#"CREATE TABLE IF NOT EXISTS boom_config (
            key         TEXT PRIMARY KEY,
            value       JSONB NOT NULL,
            updated_at  TIMESTAMPTZ NOT NULL DEFAULT NOW()
        )"#,
        // `key` 反引号：KEY 是 MySQL 保留字（业务 DML 侧由 boom-db 翻译器
        // 的 word 规则统一加反引号，两侧形态一致）。
        Dialect::MySql => r#"CREATE TABLE IF NOT EXISTS boom_config (
            `key`       VARCHAR(255) PRIMARY KEY,
            value       JSON NOT NULL,
            updated_at  DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6)
        )"#,
        Dialect::Sqlite => r#"CREATE TABLE IF NOT EXISTS boom_config (
            key         TEXT PRIMARY KEY,
            value       TEXT NOT NULL,
            updated_at  TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now'))
        )"#,
    }
}

/// `boom_team_table`（team 元数据）。
pub async fn ensure_team_table(conn: &mut DbConnection) -> Result<(), DbError> {
    q(team_table_ddl(conn.dialect()))
        .execute(&mut *conn)
        .await?;
    Ok(())
}

fn team_table_ddl(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Pg => r#"CREATE TABLE IF NOT EXISTS boom_team_table (
            team_id     TEXT PRIMARY KEY,
            team_alias  TEXT,
            models      TEXT[] DEFAULT '{}',
            created_at  TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            updated_at  TIMESTAMPTZ NOT NULL DEFAULT NOW()
        )"#,
        // models: StrVec 的 MySql 编码是 JSON 数组文本——列形态 JSON 对齐。
        Dialect::MySql => r#"CREATE TABLE IF NOT EXISTS boom_team_table (
            team_id     VARCHAR(255) PRIMARY KEY,
            team_alias  TEXT,
            models      JSON,
            created_at  DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6),
            updated_at  DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6)
        )"#,
        Dialect::Sqlite => r#"CREATE TABLE IF NOT EXISTS boom_team_table (
            team_id     TEXT PRIMARY KEY,
            team_alias  TEXT,
            models      TEXT DEFAULT '[]',
            created_at  TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now')),
            updated_at  TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now'))
        )"#,
    }
}

/// `boom_verification_token`（litellm 兼容密钥表，boom-auth 只读）。
///
/// 幂等 ALTER：为前缀密钥特性加 `key_prefix` 列、为用户自分类加
/// `tag` 列（均已存在时 no-op；上面 CREATE 的新表已含两列）。
/// `tag` 向后兼容——旧行为 NULL。
pub async fn ensure_verification_token_table(conn: &mut DbConnection) -> Result<(), DbError> {
    boom_db::run_ddl(conn, verification_token_ddl(conn.dialect())).await?;
    // MySql arm 无 ADD COLUMN IF NOT EXISTS——探针先行（PG arm 保持
    // let _ = 吞错原语义：部分 PG 兼容库拒绝 IF NOT EXISTS）。
    match conn.dialect() {
        Dialect::Pg => {
            let _ = q(
                r#"ALTER TABLE "boom_verification_token" ADD COLUMN IF NOT EXISTS key_prefix TEXT"#,
            )
            .execute(&mut *conn)
            .await;
            let _ = q(
                r#"ALTER TABLE "boom_verification_token" ADD COLUMN IF NOT EXISTS tag TEXT"#,
            )
            .execute(&mut *conn)
            .await;
        }
        Dialect::MySql | Dialect::Sqlite => {
            let existing = boom_db::existing_columns(conn, "boom_verification_token").await;
            for (col, decl) in [("key_prefix", "TEXT"), ("tag", "TEXT")] {
                if !existing.iter().any(|c| c == col) {
                    let _ = q(format!(
                        "ALTER TABLE boom_verification_token ADD COLUMN {col} {decl}"
                    ))
                    .execute(&mut *conn)
                    .await;
                }
            }
        }
    }
    Ok(())
}

/// DDL for `boom_verification_token` (boom-auth table).
/// Defined here because boom-dashboard cannot depend on boom-auth per architecture rules.
fn verification_token_ddl(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Pg => r#"
CREATE TABLE IF NOT EXISTS "boom_verification_token" (
    token TEXT PRIMARY KEY,
    key_name TEXT,
    key_alias TEXT,
    key_prefix TEXT,
    tag TEXT,
    user_id TEXT,
    team_id TEXT,
    models TEXT[] DEFAULT '{}',
    aliases JSONB,
    config JSONB,
    spend DOUBLE PRECISION DEFAULT 0.0,
    expires TIMESTAMP,
    blocked BOOLEAN DEFAULT false,
    max_parallel_requests INTEGER,
    tpm_limit BIGINT,
    rpm_limit BIGINT,
    max_budget DOUBLE PRECISION,
    budget_duration TEXT,
    budget_reset_at TIMESTAMP,
    allowed_cache_controls TEXT[] DEFAULT '{}',
    allowed_routes TEXT[] DEFAULT '{}',
    metadata JSONB DEFAULT '{}',
    model_spend JSONB,
    model_max_budget JSONB,
    budget_id TEXT,
    organization_id TEXT,
    created_at TIMESTAMP DEFAULT NOW(),
    created_by TEXT,
    updated_at TIMESTAMP DEFAULT NOW()
)
"#,
        // 双引号标识符去除（MySQL 默认双引号是字符串字面量）；
        // TEXT[]（models / allowed_cache_controls / allowed_routes）→ JSON
        // 与 StrVec 编解码对齐；metadata DEFAULT ('{}') 括号形式。
        Dialect::MySql => r#"
CREATE TABLE IF NOT EXISTS boom_verification_token (
    token VARCHAR(255) PRIMARY KEY,
    key_name TEXT,
    key_alias TEXT,
    key_prefix TEXT,
    tag TEXT,
    user_id TEXT,
    team_id TEXT,
    models JSON,
    aliases JSON,
    config JSON,
    spend DOUBLE PRECISION DEFAULT 0.0,
    expires DATETIME(6),
    blocked BOOLEAN DEFAULT false,
    max_parallel_requests INTEGER,
    tpm_limit BIGINT,
    rpm_limit BIGINT,
    max_budget DOUBLE PRECISION,
    budget_duration TEXT,
    budget_reset_at DATETIME(6),
    allowed_cache_controls JSON,
    allowed_routes JSON,
    metadata JSON DEFAULT ('{}'),
    model_spend JSON,
    model_max_budget JSON,
    budget_id TEXT,
    organization_id TEXT,
    created_at DATETIME(6) DEFAULT CURRENT_TIMESTAMP(6),
    created_by TEXT,
    updated_at DATETIME(6) DEFAULT CURRENT_TIMESTAMP(6)
)
"#,
        Dialect::Sqlite => r#"
CREATE TABLE IF NOT EXISTS boom_verification_token (
    token TEXT PRIMARY KEY,
    key_name TEXT,
    key_alias TEXT,
    key_prefix TEXT,
    tag TEXT,
    user_id TEXT,
    team_id TEXT,
    models TEXT DEFAULT '[]',
    aliases TEXT,
    config TEXT,
    spend REAL DEFAULT 0.0,
    expires TEXT,
    blocked BOOLEAN DEFAULT false,
    max_parallel_requests INTEGER,
    tpm_limit BIGINT,
    rpm_limit BIGINT,
    max_budget REAL,
    budget_duration TEXT,
    budget_reset_at TEXT,
    allowed_cache_controls TEXT DEFAULT '[]',
    allowed_routes TEXT DEFAULT '[]',
    metadata TEXT DEFAULT '{}',
    model_spend TEXT,
    model_max_budget TEXT,
    budget_id TEXT,
    organization_id TEXT,
    created_at TEXT DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now')),
    created_by TEXT,
    updated_at TEXT DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now'))
)
"#,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mysql_ddls() -> Vec<&'static str> {
        vec![
            config_kv_ddl(Dialect::MySql),
            team_table_ddl(Dialect::MySql),
            verification_token_ddl(Dialect::MySql),
        ]
    }

    #[test]
    fn mysql_ddl_avoids_pg_only_syntax() {
        for ddl in mysql_ddls() {
            let lower = ddl.to_lowercase();
            for banned in [
                "timestamptz",
                "jsonb",
                "text[]",
                "now()",
                "add column if not exists",
                "\"boom_verification_token\"",
            ] {
                assert!(
                    !lower.contains(banned),
                    "MySql DDL contains PG-only syntax {banned:?}:\n{ddl}"
                );
            }
        }
        // 时间列不得用 TIMESTAMP 类型（2038 界 + 隐式时区转换）——列声明
        // 形如 `expires TIMESTAMP`，带前导空格匹配可避开 DEFAULT
        // CURRENT_TIMESTAMP(6)（前导是下划线）。
        assert!(!verification_token_ddl(Dialect::MySql).to_lowercase().contains(" timestamp"));
    }

    #[test]
    fn mysql_text_array_columns_are_json() {
        let ddl = verification_token_ddl(Dialect::MySql);
        assert!(ddl.contains("models JSON"));
        assert!(ddl.contains("allowed_cache_controls JSON"));
        assert!(ddl.contains("allowed_routes JSON"));
        let team = team_table_ddl(Dialect::MySql);
        assert!(team.contains("models      JSON"));
    }

    #[test]
    fn mysql_reserved_word_key_backticked() {
        assert!(config_kv_ddl(Dialect::MySql).contains("`key`       VARCHAR(255) PRIMARY KEY"));
    }

    #[test]
    fn pg_ddl_strings_preserved() {
        assert!(verification_token_ddl(Dialect::Pg).contains("models TEXT[] DEFAULT '{}'"));
        assert!(verification_token_ddl(Dialect::Pg).contains("expires TIMESTAMP"));
        assert!(team_table_ddl(Dialect::Pg).contains("models      TEXT[] DEFAULT '{}'"));
        assert!(config_kv_ddl(Dialect::Pg).contains("value       JSONB NOT NULL"));
    }
}
