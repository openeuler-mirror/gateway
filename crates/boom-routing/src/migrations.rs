/// DDL for boom_model_deployment table.
pub fn deployment_ddl() -> &'static str {
    r#"
CREATE TABLE IF NOT EXISTS boom_model_deployment (
    id                UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    model_name        TEXT    NOT NULL,
    litellm_model     TEXT    NOT NULL,
    api_key           TEXT,
    api_key_env       BOOLEAN NOT NULL DEFAULT false,
    api_base          TEXT,
    api_version       TEXT,
    aws_region_name   TEXT,
    aws_access_key_id TEXT,
    aws_secret_access_key TEXT,
    rpm               BIGINT,
    tpm               BIGINT,
    timeout           BIGINT  NOT NULL DEFAULT 1200,
    headers           JSONB   NOT NULL DEFAULT '{}',
    request_defaults  JSONB   NOT NULL DEFAULT '{}',
    temperature       DOUBLE PRECISION,
    max_tokens        INTEGER,
    max_context_tokens BIGINT,
    enabled           BOOLEAN NOT NULL DEFAULT true,
    auto_disabled     BOOLEAN NOT NULL DEFAULT false,
    source            TEXT    NOT NULL DEFAULT 'yaml',
    deployment_id     TEXT,
    client_type_header BOOLEAN NOT NULL DEFAULT false,
    created_at        TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at        TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_boom_deployment_model ON boom_model_deployment(model_name);
"#
}

/// Deployment request defaults; empty objects preserve existing behavior.
pub fn migration_add_request_defaults() -> &'static str {
    "ALTER TABLE boom_model_deployment ADD COLUMN IF NOT EXISTS request_defaults JSONB NOT NULL DEFAULT '{}';"
}

/// Migration: add auto_disabled column to existing tables.
pub fn migration_add_auto_disabled() -> &'static str {
    r#"
ALTER TABLE boom_model_deployment ADD COLUMN IF NOT EXISTS auto_disabled BOOLEAN NOT NULL DEFAULT false;
"#
}

/// Migration: add allowed_teams column (team ACL for private models).
/// NULL = public pool (normal permission rules); JSONB array = private model
/// accessible only to keys of the listed team_ids; empty array = locked for
/// all teams. Default NULL keeps every existing deployment public.
pub fn migration_add_allowed_teams() -> &'static str {
    r#"
ALTER TABLE boom_model_deployment ADD COLUMN IF NOT EXISTS allowed_teams JSONB;
"#
}

/// Migration: add `max_context_tokens` — context capability declaration for
/// rollback tiering (tokens, per-request ceiling; NULL = not participating).
/// Distinct from `max_context_len` (flow-control: chars, aggregate in-flight
/// budget for queue admission).
pub fn migration_add_max_context_tokens() -> &'static str {
    r#"
ALTER TABLE boom_model_deployment ADD COLUMN IF NOT EXISTS max_context_tokens BIGINT;
"#
}

/// Model-level rollback target table (docs/rollback-design.md §3.2):
/// multiple targets per model — PK (model_name, target_model) prevents
/// duplicate pairs. The `priority` column orders same-tier targets
/// (lower = tried first; defaults to 0 = insertion order).
pub fn migration_create_rollback_target() -> &'static str {
    r#"
CREATE TABLE IF NOT EXISTS boom_model_rollback_target (
    model_name   TEXT NOT NULL,
    target_model TEXT NOT NULL,
    priority     INT NOT NULL DEFAULT 0,
    updated_at   TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (model_name, target_model)
)
"#
}

/// Migration: upgrade the old single-target table (PK=model_name) to the
/// multi-target schema (composite PK + priority column). Existing rows are
/// preserved with priority=0. Runs as ALTER statements guarded by column
/// existence checks (idempotent).
pub async fn migration_upgrade_rollback_target_multi(
    conn: &mut sqlx::PgConnection,
) -> Result<(), sqlx::Error> {
    // Add priority column if missing
    let has_priority: Option<(i32,)> = sqlx::query_as(
        "SELECT 1 FROM information_schema.columns \
         WHERE table_name = 'boom_model_rollback_target' AND column_name = 'priority' LIMIT 1",
    )
    .fetch_optional(&mut *conn)
    .await?;
    if has_priority.is_none() {
        sqlx::query("ALTER TABLE boom_model_rollback_target ADD COLUMN priority INT NOT NULL DEFAULT 0")
            .execute(&mut *conn)
            .await?;
    }

    // Drop old PK (model_name) and add composite PK if needed
    let has_composite_pk: Option<(i32,)> = sqlx::query_as(
        "SELECT 1 FROM pg_constraint \
         WHERE conrelid = 'boom_model_rollback_target'::regclass \
           AND contype = 'p' AND pg_get_constraintdef(oid) LIKE '%model_name, target_model%' LIMIT 1",
    )
    .fetch_optional(&mut *conn)
    .await?;
    if has_composite_pk.is_none() {
        // Drop the old single-column PK (ignore error — may not exist)
        let _ = sqlx::query(
            "ALTER TABLE boom_model_rollback_target DROP CONSTRAINT boom_model_rollback_target_pkey",
        )
        .execute(&mut *conn)
        .await;
        // Add composite PK
        sqlx::query(
            "ALTER TABLE boom_model_rollback_target \
             ADD PRIMARY KEY (model_name, target_model)",
        )
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// Intent-carrying removal of `rollback_enabled` (the Models-page pool
/// toggle). Participation is now the `max_context_tokens` DECLARATION alone,
/// so the old toggle's expressed intent must not be lost: any pool that had
/// a disabled instance was inert as a whole under the all-or-nothing gate —
/// clear every declaration in such pools so their behavior is UNCHANGED
/// (still no rollback) after the column is dropped. Cleared values are
/// logged as a recovery trail; operators opt back in by re-declaring in the
/// dashboard. No-op on fresh DBs (the column no longer exists there).
pub async fn migration_drop_rollback_enabled(
    conn: &mut sqlx::PgConnection,
) -> Result<(), sqlx::Error> {
    let exists: Option<(i32,)> = sqlx::query_as(
        "SELECT 1 FROM information_schema.columns \
         WHERE table_name = 'boom_model_deployment' AND column_name = 'rollback_enabled' LIMIT 1",
    )
    .fetch_optional(&mut *conn)
    .await?;
    if exists.is_none() {
        return Ok(());
    }

    // Recovery trail BEFORE clearing (this is the only record of the values).
    let affected: Vec<(String, Option<String>, Option<i64>)> = sqlx::query_as(
        "SELECT model_name, deployment_id, max_context_tokens \
         FROM boom_model_deployment d \
         WHERE d.max_context_tokens IS NOT NULL \
           AND EXISTS (SELECT 1 FROM boom_model_deployment x \
                      WHERE x.model_name = d.model_name AND x.rollback_enabled = false) \
         ORDER BY model_name, created_at",
    )
    .fetch_all(&mut *conn)
    .await?;
    if !affected.is_empty() {
        tracing::warn!(
            count = affected.len(),
            "rollback migration: clearing max_context_tokens on {} declaration(s) in pools that had rollback disabled (toggle OFF was the operator's expressed intent). Recovery trail follows; re-declare in the dashboard to opt back in.",
            affected.len()
        );
        for (model, deploy, tokens) in &affected {
            tracing::warn!(
                model = %model,
                deployment_id = %deploy.as_deref().unwrap_or("-"),
                max_context_tokens = tokens.unwrap_or(0),
                "cleared declaration (rollback was disabled for this pool)"
            );
        }
        sqlx::query(
            "UPDATE boom_model_deployment d \
             SET max_context_tokens = NULL, updated_at = NOW() \
             WHERE d.max_context_tokens IS NOT NULL \
               AND EXISTS (SELECT 1 FROM boom_model_deployment x \
                           WHERE x.model_name = d.model_name AND x.rollback_enabled = false)",
        )
        .execute(&mut *conn)
        .await?;
    }

    sqlx::query("ALTER TABLE boom_model_deployment DROP COLUMN IF EXISTS rollback_enabled")
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Migration: add the unified `visibility` column ('normal' | 'public' |
/// 'private', default 'normal').
///
/// Deliberately NO data-migration UPDATE here. The original
/// `UPDATE ... SET visibility='private' WHERE allowed_teams IS NOT NULL AND
/// visibility='normal'` re-ran on every boot and could never match a real
/// row: `allowed_teams` was introduced by the same commit as this column
/// (so pre-existing rows are NULL), and every write path since (CRUD,
/// seed, legacy sync) persists a non-NULL ACL only together with
/// visibility='private'. It only ever fired on accidental normal+ACL
/// states, silently re-privatizing models on each restart. Read paths
/// (visibility_from_db) already fail safe to Normal on stale combos.
pub fn migration_add_visibility() -> &'static str {
    r#"
ALTER TABLE boom_model_deployment ADD COLUMN IF NOT EXISTS visibility TEXT NOT NULL DEFAULT 'normal';
"#
}

/// Migration: backfill deployment_id for legacy rows (NULL or '').
///
/// All insert paths (seed_rows_db / create_db / insert_yaml_source_db)
/// auto-generate a UUID when deployment_id is missing — FlowController
/// requires a non-empty id to register a slot. Rows written before that
/// behavior existed (or via direct SQL) can still carry NULL/'': those rows
/// lose their flow-control slot and fall back to host-derived kv identity.
///
/// Unlike the removed visibility backfill (whose WHERE could never match a
/// real row and silently re-privatized on every boot), this UPDATE only
/// matches identity-less rows, and the fill makes them non-matching —
/// genuinely idempotent, fires at most once per row.
pub fn migration_backfill_deployment_id() -> &'static str {
    r#"
UPDATE boom_model_deployment
SET deployment_id = gen_random_uuid()::text, updated_at = NOW()
WHERE deployment_id IS NULL OR deployment_id = '';
"#
}

/// DDL for boom_model_alias table.
pub fn alias_ddl() -> &'static str {
    r#"
CREATE TABLE IF NOT EXISTS boom_model_alias (
    alias_name    TEXT PRIMARY KEY,
    target_model  TEXT    NOT NULL,
    hidden        BOOLEAN NOT NULL DEFAULT false,
    source        TEXT    NOT NULL DEFAULT 'yaml',
    updated_at    TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
"#
}

/// DDL for boom_workflow_definition — one row per named workflow. The
/// definition body is the serialized `WorkflowDefinitionConfig` (tagged
/// enum: type + roles) stored as JSONB so new workflow kinds land without
/// column churn.
pub fn workflow_definition_ddl() -> &'static str {
    r#"
CREATE TABLE IF NOT EXISTS boom_workflow_definition (
    name       TEXT PRIMARY KEY,
    definition JSONB NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
"#
}

/// DDL for boom_workflow_model — virtual model name → workflow binding
/// (the YAML `workflow_settings.models` map, one row per entry).
pub fn workflow_model_ddl() -> &'static str {
    r#"
CREATE TABLE IF NOT EXISTS boom_workflow_model (
    model_name    TEXT PRIMARY KEY,
    workflow_name TEXT NOT NULL,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at    TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
"#
}

/// DDL for boom_cost_template — billing rate templates referenced by
/// `boom_model_deployment.model_info->>'cost_template'`.
pub fn cost_template_ddl() -> &'static str {
    r#"
CREATE TABLE IF NOT EXISTS boom_cost_template (
    name                                 TEXT PRIMARY KEY,
    input_cost_per_million_tokens        DOUBLE PRECISION,
    cached_input_cost_per_million_tokens DOUBLE PRECISION,
    output_cost_per_million_tokens       DOUBLE PRECISION,
    created_at                           TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at                           TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
"#
}

/// DDL for boom_router_policy — the cluster scheduling policy group
/// (CLAUDE.md §7 global domain, single row). Seeded from the YAML
/// `router_settings` group on first boot; DB-authoritative afterwards.
/// `kvc_max_blocks` (← `kvc_aware.max_blocks`) is nullable on purpose:
/// deployments that created the table before the column existed get NULL,
/// and `read_or_seed` backfills it from the YAML value once (one-time
/// migration, DB authoritative thereafter).
pub fn router_policy_ddl() -> &'static str {
    r#"
CREATE TABLE IF NOT EXISTS boom_router_policy (
    id                              INTEGER PRIMARY KEY DEFAULT 1 CHECK (id = 1),
    schedule_policy                 TEXT NOT NULL DEFAULT 'round_robin',
    key_affinity_context_threshold  BIGINT NOT NULL DEFAULT 0,
    key_affinity_ttl_secs           BIGINT,
    rebalance_threshold             SMALLINT NOT NULL DEFAULT 20,
    kvc_router_ttl_secs             DOUBLE PRECISION NOT NULL DEFAULT 1200,
    kvc_max_blocks                  BIGINT,
    updated_at                      TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
"#
}

/// Add `kvc_max_blocks` to pre-existing boom_router_policy tables (the
/// CREATE above only helps fresh installs; IF NOT EXISTS never alters an
/// existing table).
pub fn router_policy_max_blocks_ddl() -> &'static str {
    r#"
ALTER TABLE boom_router_policy ADD COLUMN IF NOT EXISTS kvc_max_blocks BIGINT;
"#
}
