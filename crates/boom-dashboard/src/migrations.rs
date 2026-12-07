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

use sqlx::PgConnection;

/// `boom_config` KV 表（含历史 shape 修复）。
///
/// 被废弃的 config-db-authority 实验（P1/P2，在 7bf138d 回退）曾把
/// boom_config 建成带 `section` 列的形态。IF NOT EXISTS 无法把它演化
/// 回 KV 形态——先探测列形态再显式 DROP（ba4b68f 时代 section_store
/// 条件性 legacy-KV DROP 的镜像，方向相反）。Section 行属于已回退的
/// 实验线，当前代码无任何读者。
pub async fn ensure_config_kv_table(conn: &mut PgConnection) -> Result<(), sqlx::Error> {
    let section_shaped: Option<String> = sqlx::query_scalar(
        r#"SELECT column_name FROM information_schema.columns
           WHERE table_name = 'boom_config' AND column_name = 'section'"#,
    )
    .fetch_optional(&mut *conn)
    .await?;
    if section_shaped.is_some() {
        sqlx::query("DROP TABLE boom_config").execute(&mut *conn).await?;
        tracing::info!(
            "Dropped section-shaped boom_config (reverted config-db-authority experiment leftover)"
        );
    }
    sqlx::query(
        r#"CREATE TABLE IF NOT EXISTS boom_config (
            key         TEXT PRIMARY KEY,
            value       JSONB NOT NULL,
            updated_at  TIMESTAMPTZ NOT NULL DEFAULT NOW()
        )"#,
    )
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// `boom_team_table`（team 元数据）。
pub async fn ensure_team_table(conn: &mut PgConnection) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"CREATE TABLE IF NOT EXISTS boom_team_table (
            team_id     TEXT PRIMARY KEY,
            team_alias  TEXT,
            models      TEXT[] DEFAULT '{}',
            created_at  TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            updated_at  TIMESTAMPTZ NOT NULL DEFAULT NOW()
        )"#,
    )
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// `boom_verification_token`（litellm 兼容密钥表，boom-auth 只读）。
///
/// 幂等 ALTER：为前缀密钥特性加 `key_prefix` 列、为用户自分类加
/// `tag` 列（均已存在时 no-op；上面 CREATE 的新表已含两列）。
/// `tag` 向后兼容——旧行为 NULL。
pub async fn ensure_verification_token_table(conn: &mut PgConnection) -> Result<(), sqlx::Error> {
    boom_db::run_ddl(conn, verification_token_ddl()).await?;
    let _ = sqlx::query(
        r#"ALTER TABLE "boom_verification_token" ADD COLUMN IF NOT EXISTS key_prefix TEXT"#,
    )
    .execute(&mut *conn)
    .await;
    let _ = sqlx::query(
        r#"ALTER TABLE "boom_verification_token" ADD COLUMN IF NOT EXISTS tag TEXT"#,
    )
    .execute(&mut *conn)
    .await;
    Ok(())
}

/// DDL for `boom_verification_token` (boom-auth table).
/// Defined here because boom-dashboard cannot depend on boom-auth per architecture rules.
fn verification_token_ddl() -> &'static str {
    r#"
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
"#
}
