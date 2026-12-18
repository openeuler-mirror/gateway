use boom_db::{q, qa, DbError, DbPool, Dialect, FromRow};
use serde::Serialize;

use crate::cost_template_store::CostTemplateStore;
use crate::deployment_store::{visibility_from_db, DeploymentRow, DeploymentStore, ModelCostRate};

/// Model-level configuration row (`boom_model_config`, model_name PK).
///
/// Carries everything that semantically belongs to the LOGICAL model rather
/// than to a concrete deployment: access semantics (visibility + team ACL)
/// and accounting semantics (quota count ratio + cost template binding).
/// Enforcement happens at model_name granularity before routing, so these
/// are configured once per model — the per-deployment aggregation rules
/// this table replaces (newest-non-normal-wins / newest-row-wins) are gone.
#[derive(Debug, FromRow, Serialize, Clone)]
pub struct ModelConfigRow {
    pub model_name: String,
    #[sqlx(default)]
    pub visibility: Option<String>,
    /// Team ACL (JSONB array of team_ids). Meaningful only when
    /// visibility='private'; NULL otherwise.
    #[sqlx(default)]
    pub allowed_teams: Option<serde_json::Value>,
    /// Billing count multiplier (each request consumes N quota units).
    /// NULL = 1.
    #[sqlx(default)]
    pub quota_count_ratio: Option<i64>,
    /// Reference to a `boom_cost_template` entry by name. NULL = no rate.
    #[sqlx(default)]
    pub cost_template: Option<String>,
    #[sqlx(default)]
    pub updated_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Write input for `boom_model_config` (dashboard / YAML seed carrier).
#[derive(Debug, Clone)]
pub struct ModelConfigInput {
    pub model_name: String,
    pub visibility: String,
    pub allowed_teams: Option<Vec<String>>,
    pub quota_count_ratio: Option<i64>,
    pub cost_template: Option<String>,
}

/// DDL for `boom_model_config` (CREATE self-idempotent in both dialects).
/// Orchestrated by boom-main via `boom_db::run_ddl`, same as the
/// rollback-target table.
pub fn model_config_ddl(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Pg => r#"
CREATE TABLE IF NOT EXISTS boom_model_config (
    model_name        TEXT PRIMARY KEY,
    visibility        TEXT NOT NULL DEFAULT 'normal',
    allowed_teams     JSONB,
    quota_count_ratio BIGINT,
    cost_template     TEXT,
    updated_at        TIMESTAMPTZ NOT NULL DEFAULT NOW()
)
"#,
        Dialect::MySql => r#"
CREATE TABLE IF NOT EXISTS boom_model_config (
    model_name        VARCHAR(255) PRIMARY KEY,
    visibility        VARCHAR(64) NOT NULL DEFAULT 'normal',
    allowed_teams     JSON,
    quota_count_ratio BIGINT,
    cost_template     TEXT,
    updated_at        DATETIME(6) NOT NULL DEFAULT CURRENT_TIMESTAMP(6)
)
"#,
        Dialect::Sqlite => r#"
CREATE TABLE IF NOT EXISTS boom_model_config (
    model_name        TEXT PRIMARY KEY,
    visibility        TEXT NOT NULL DEFAULT 'normal',
    allowed_teams     TEXT,
    quota_count_ratio BIGINT,
    cost_template     TEXT,
    updated_at        TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now'))
)
"#,
    }
}

/// Serialize the team ACL for the JSONB column (same convention as
/// deployment rows: None → SQL NULL, Some(list) → JSON array).
pub(crate) fn allowed_teams_json(teams: &Option<Vec<String>>) -> serde_json::Value {
    match teams {
        None => serde_json::Value::Null,
        Some(list) => serde_json::json!(list),
    }
}

const MODEL_CONFIG_COLS: &str =
    "model_name, visibility, allowed_teams, quota_count_ratio, cost_template, updated_at";

/// List all model config rows (dashboard reads + full reconcile).
pub async fn list_model_configs_db(pool: &DbPool) -> Result<Vec<ModelConfigRow>, DbError> {
    qa::<ModelConfigRow>(format!(
        "SELECT {MODEL_CONFIG_COLS} FROM boom_model_config ORDER BY model_name"
    ))
    .fetch_all(pool)
    .await
}

/// Read one model's config row (per-model reload path).
pub async fn get_model_config_db(
    pool: &DbPool,
    model_name: &str,
) -> Result<Option<ModelConfigRow>, DbError> {
    qa::<ModelConfigRow>(format!(
        "SELECT {MODEL_CONFIG_COLS} FROM boom_model_config WHERE model_name = $1"
    ))
    .bind(model_name)
    .fetch_optional(pool)
    .await
}

/// Insert-or-update one model config row (dashboard write path / migration
/// materializer). GaussDB-compatible upsert via the shared macro.
pub async fn upsert_model_config_db(pool: &DbPool, input: &ModelConfigInput) -> Result<(), DbError> {
    let teams = allowed_teams_json(&input.allowed_teams);
    boom_db::gaussdb_upsert!(
        pool,
        || q(
            r#"UPDATE boom_model_config
               SET visibility = $2, allowed_teams = $3,
                   quota_count_ratio = $4, cost_template = $5,
                   updated_at = NOW()
               WHERE model_name = $1"#,
        )
        .bind(&input.model_name)
        .bind(&input.visibility)
        .bind(&teams)
        .bind(input.quota_count_ratio)
        .bind(&input.cost_template),
        || q(
            r#"INSERT INTO boom_model_config
                   (model_name, visibility, allowed_teams, quota_count_ratio, cost_template)
               VALUES ($1, $2, $3, $4, $5)"#,
        )
        .bind(&input.model_name)
        .bind(&input.visibility)
        .bind(&teams)
        .bind(input.quota_count_ratio)
        .bind(&input.cost_template)
    )?;
    Ok(())
}

/// Seed model-config rows from YAML into an EMPTY `boom_model_config`
/// table (DB first-boot import). Runs on the transaction connection held
/// by the caller (`seed_if_empty`) — the caller guarantees the table is
/// empty and the seed is serialized by an advisory lock.
pub async fn seed_model_configs_db<E: boom_db::BiExec>(
    mut conn: E,
    inputs: &[ModelConfigInput],
) -> Result<usize, DbError> {
    for input in inputs {
        let teams = allowed_teams_json(&input.allowed_teams);
        q(
            r#"INSERT INTO boom_model_config
                   (model_name, visibility, allowed_teams, quota_count_ratio, cost_template)
               VALUES ($1, $2, $3, $4, $5)"#,
        )
        .bind(&input.model_name)
        .bind(&input.visibility)
        .bind(&teams)
        .bind(input.quota_count_ratio)
        .bind(&input.cost_template)
        .execute(&mut conn)
        .await?;
    }
    if !inputs.is_empty() {
        tracing::info!(
            "Seeded {} model config row(s) from YAML into DB",
            inputs.len()
        );
    }
    Ok(inputs.len())
}

/// Distinct model names whose config binds the given cost template
/// (cost-template CRUD impact listing).
pub async fn model_configs_using_cost_template(
    pool: &DbPool,
    template_name: &str,
) -> Result<Vec<String>, DbError> {
    let rows: Vec<(String,)> = qa::<(String,)>(
        "SELECT DISTINCT model_name FROM boom_model_config WHERE cost_template = $1",
    )
    .bind(template_name)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|(n,)| n).collect())
}

/// Delete one model's config row. Returns whether a row existed.
pub async fn delete_model_config_db(pool: &DbPool, model_name: &str) -> Result<bool, DbError> {
    let result = q("DELETE FROM boom_model_config WHERE model_name = $1")
        .bind(model_name)
        .execute(pool)
        .await?;
    Ok(result.rows_affected() > 0)
}

/// Apply a model config row to the runtime store: stores the raw row mirror
/// and pushes the derived state (visibility state, quota ratio, cost rate).
/// `None` resets the model to defaults (absent = Normal / ratio 1 / no rate).
pub fn apply_model_config(
    store: &DeploymentStore,
    templates: &CostTemplateStore,
    model_name: &str,
    row: Option<&ModelConfigRow>,
) {
    let Some(row) = row else {
        store.remove_model_config(model_name);
        store.set_visibility(model_name, crate::deployment_store::VisibilityState::Normal);
        store.set_quota_ratio(model_name, 1);
        store.set_cost_rate(model_name, ModelCostRate::default());
        return;
    };
    store.set_model_config(row.clone());
    store.set_visibility(
        model_name,
        visibility_from_db(&row.visibility, &row.allowed_teams),
    );
    let ratio = row.quota_count_ratio.unwrap_or(1).max(0) as u64;
    store.set_quota_ratio(model_name, ratio);
    let rate = cost_rate_from_template_name(templates, model_name, row.cost_template.as_deref());
    store.set_cost_rate(model_name, rate.unwrap_or_default());
}

/// Resolve a cost template name into the per-token rate used by billing.
/// Shared by the model-config apply path and the no-DB YAML build path.
pub fn cost_rate_from_template_name(
    templates: &CostTemplateStore,
    model_name: &str,
    template_name: Option<&str>,
) -> Option<ModelCostRate> {
    use rust_decimal::prelude::FromPrimitive;
    let per_million_to_per_token = |v: Option<f64>| -> Option<rust_decimal::Decimal> {
        v.and_then(rust_decimal::Decimal::from_f64)
            .map(|d| d / rust_decimal::Decimal::from(1_000_000))
    };

    let template_rates = template_name.and_then(|tn| {
        templates.lookup(tn).map(|t| {
            (
                t.input_cost_per_million_tokens,
                t.cached_input_cost_per_million_tokens,
                t.output_cost_per_million_tokens,
            )
        })
    });

    if let (Some(tn), None) = (template_name, &template_rates) {
        tracing::warn!(
            model = %model_name,
            template = %tn,
            "cost_template not found — no rate registered"
        );
    }

    let (src_input, src_cached, src_output) = template_rates?;
    let input_rate = per_million_to_per_token(src_input);
    let cached_rate = per_million_to_per_token(src_cached);
    let output_rate = per_million_to_per_token(src_output);

    Some(ModelCostRate::with_cached(
        input_rate.unwrap_or_default(),
        cached_rate.unwrap_or_default(),
        output_rate.unwrap_or_default(),
    ))
}

/// One-time materialization: derive per-model config rows from the legacy
/// per-deployment columns and write them into `boom_model_config`, using the
/// same aggregation conventions the reconcile path used before this table
/// existed (visibility: newest non-normal row wins with its ACL;
/// quota ratio / cost template: newest row wins). Idempotent by upsert;
/// call sites gate on a `boom_config_meta` marker so it runs exactly once.
pub async fn migrate_model_config_from_deployments(pool: &DbPool) -> Result<usize, DbError> {
    let rows: Vec<DeploymentRow> =
        qa::<DeploymentRow>(crate::deployment_store::SNAPSHOT_DB_SQL).fetch_all(pool).await?;

    // rows are ordered by model_name, created_at — group per model keeping
    // order; visibility scans newest-first for non-normal.
    use std::collections::BTreeMap;
    let mut by_model: BTreeMap<String, Vec<&DeploymentRow>> = BTreeMap::new();
    for row in &rows {
        by_model.entry(row.model_name.clone()).or_default().push(row);
    }

    let mut written = 0usize;
    for (model_name, rows) in &by_model {
        let vis = rows
            .iter()
            .rev()
            .find_map(|r| match visibility_from_db(&r.visibility, &r.allowed_teams) {
                crate::deployment_store::VisibilityState::Normal => None,
                other => Some(other),
            })
            .unwrap_or(crate::deployment_store::VisibilityState::Normal);

        let last = rows.last().expect("non-empty by construction");
        let (vis_str, teams) = match vis {
            crate::deployment_store::VisibilityState::Normal => ("normal".to_string(), None),
            crate::deployment_store::VisibilityState::Public => ("public".to_string(), None),
            crate::deployment_store::VisibilityState::Private(acl) => {
                ("private".to_string(), Some(acl))
            }
        };
        let ratio = last.quota_count_ratio;
        let template = last
            .model_info
            .as_ref()
            .and_then(|info| info.get("cost_template"))
            .and_then(|v| v.as_str())
            .map(str::to_string);

        let any = vis_str != "normal"
            || teams.is_some()
            || ratio.map(|r| r != 1).unwrap_or(false)
            || template.is_some();
        if !any {
            continue;
        }

        let input = ModelConfigInput {
            model_name: model_name.clone(),
            visibility: vis_str,
            allowed_teams: teams,
            quota_count_ratio: ratio,
            cost_template: template,
        };
        upsert_model_config_db(pool, &input).await?;
        written += 1;
    }

    Ok(written)
}
