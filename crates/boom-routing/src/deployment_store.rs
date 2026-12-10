use boom_core::provider::Provider;
use boom_db::{q, qa, qs, DbError, DbPool, Dialect, FromRow, Json};
use dashmap::DashMap;
use rust_decimal::Decimal;
use serde::Serialize;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

/// Unified per-model access-control state in memory. Derived from the
/// `visibility` + `allowed_teams` DB columns (or the YAML equivalents) on
/// every load path; see boom_config::ModelVisibility for the user-facing
/// semantics of each variant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VisibilityState {
    /// Default: normal permission rules (key/team whitelists).
    Normal,
    /// Accessible without any per-key permission configuration.
    Public,
    /// Only keys of the listed team_ids may access (empty = locked for all).
    Private(Vec<String>),
}

impl From<(boom_config::ModelVisibility, Option<Vec<String>>)> for VisibilityState {
    fn from((vis, teams): (boom_config::ModelVisibility, Option<Vec<String>>)) -> Self {
        match vis {
            boom_config::ModelVisibility::Normal => VisibilityState::Normal,
            boom_config::ModelVisibility::Public => VisibilityState::Public,
            boom_config::ModelVisibility::Private => {
                VisibilityState::Private(teams.unwrap_or_default())
            }
        }
    }
}

/// Per-model cost rates for billing/quota accounting.
///
/// Stored separately from `DeploymentRow` because cost is metadata that
/// survives reloads and may be set even when no live deployment exists yet.
#[derive(Debug, Clone, Default)]
pub struct ModelCostRate {
    pub input_cost_per_token: Decimal,
    /// Cost per cached input token (KV-cache hit). Zero when no separate
    /// cache pricing is configured — cache hits then billed at input rate.
    pub cached_input_cost_per_token: Decimal,
    pub output_cost_per_token: Decimal,
}

impl ModelCostRate {
    pub fn new(input: Decimal, output: Decimal) -> Self {
        Self {
            input_cost_per_token: input,
            cached_input_cost_per_token: Decimal::ZERO,
            output_cost_per_token: output,
        }
    }

    /// Full constructor with cached input pricing.
    pub fn with_cached(input: Decimal, cached: Decimal, output: Decimal) -> Self {
        Self {
            input_cost_per_token: input,
            cached_input_cost_per_token: cached,
            output_cost_per_token: output,
        }
    }

    /// Compute total cost for a request given token counts.
    /// When `cached_input_cost_per_token` is zero, cache hits are billed
    /// at the regular input rate (legacy behavior).
    pub fn compute_cost(
        &self,
        input_tokens: u64,
        cached_tokens: u64,
        output_tokens: u64,
    ) -> Decimal {
        let (regular_input, cached_input, output) =
            self.compute_cost_breakdown(input_tokens, cached_tokens, output_tokens);
        regular_input + cached_input + output
    }

    /// Compute the three cost components separately:
    /// (regular_input, cached_input, output). Cached hits use the discounted
    /// `cached_input_cost_per_token` when configured; otherwise the regular
    /// input rate applies.
    pub fn compute_cost_breakdown(
        &self,
        input_tokens: u64,
        cached_tokens: u64,
        output_tokens: u64,
    ) -> (Decimal, Decimal, Decimal) {
        let cached = cached_tokens.min(input_tokens);
        let non_cached = input_tokens.saturating_sub(cached);
        let regular_input_cost = self.input_cost_per_token * Decimal::from(non_cached);
        let cached_input_cost = if self.cached_input_cost_per_token.is_zero() {
            self.input_cost_per_token * Decimal::from(cached)
        } else {
            self.cached_input_cost_per_token * Decimal::from(cached)
        };
        let output_cost = self.output_cost_per_token * Decimal::from(output_tokens);
        (regular_input_cost, cached_input_cost, output_cost)
    }

    pub fn is_zero(&self) -> bool {
        self.input_cost_per_token.is_zero()
            && self.cached_input_cost_per_token.is_zero()
            && self.output_cost_per_token.is_zero()
    }
}

/// In-memory store for model deployments.
/// Survives config reloads — updated incrementally via DB or YAML seed.
pub struct DeploymentStore {
    /// model_name → list of provider deployments.
    deployments: DashMap<String, Vec<Arc<dyn Provider>>>,
    /// model_name → round-robin counter.
    rr_counters: DashMap<String, AtomicUsize>,
    /// model_name → quota count ratio (default 1).
    quota_ratios: DashMap<String, u64>,
    /// model_name → cost rates for billing.
    cost_rates: DashMap<String, ModelCostRate>,
    /// model_name → unified access-control state (see [`VisibilityState`]).
    /// Absent = Normal. Mirrors the per-row `visibility` + `allowed_teams`
    /// columns at model_name granularity: the newest row carrying a non-normal
    /// visibility wins, and removal of a model's deployments clears the entry.
    model_visibility: DashMap<String, VisibilityState>,
    /// model_name → ordered rollback target list (docs/rollback-design.md §3.2).
    /// Multiple targets per model; ordered by priority then name.
    rollback_targets: DashMap<String, Vec<String>>,
}

/// Full deployment row from boom_model_deployment table.
/// Used for list queries and snapshots.
#[derive(Debug, FromRow, Serialize)]
pub struct DeploymentRow {
    pub id: uuid::Uuid,
    pub model_name: String,
    pub litellm_model: String,
    pub api_key: Option<String>,
    pub api_key_env: Option<bool>,
    pub api_base: Option<String>,
    pub api_version: Option<String>,
    pub aws_region_name: Option<String>,
    pub aws_access_key_id: Option<String>,
    pub aws_secret_access_key: Option<String>,
    pub rpm: Option<i64>,
    pub tpm: Option<i64>,
    pub timeout: i64,
    pub headers: serde_json::Value,
    pub request_defaults: serde_json::Value,
    pub temperature: Option<f64>,
    pub max_tokens: Option<i32>,
    pub enabled: Option<bool>,
    pub auto_disabled: Option<bool>,
    pub source: Option<String>,
    pub deployment_id: Option<String>,
    pub quota_count_ratio: Option<i64>,
    pub max_inflight_queue_len: Option<i32>,
    #[sqlx(default)]
    pub inflight_scope: Option<String>,
    pub max_context_len: Option<i64>,
    pub client_type_header: Option<bool>,
    /// Whether this deployment also serves as catch-all for unmatched model
    /// names. Mirrors ModelEntry.serve_not_match in boom-config. Defaults to
    /// false for legacy rows.
    #[sqlx(default)]
    pub serve_not_match: bool,
    /// Cost metadata JSONB (input/cached/output cost per million, etc.).
    /// Mirrors ModelEntry.model_info. NULL for legacy rows.
    #[sqlx(default)]
    pub model_info: Option<serde_json::Value>,
    /// Team ACL (JSONB array of team_ids). NULL unless visibility='private'.
    /// Empty array = private but locked for all teams.
    #[sqlx(default)]
    pub allowed_teams: Option<serde_json::Value>,
    /// Unified access-control state: 'normal' | 'public' | 'private'.
    #[sqlx(default)]
    pub visibility: Option<String>,
    /// Context capability declaration for rollback tiering (tokens).
    /// NULL = not participating.
    #[sqlx(default)]
    pub max_context_tokens: Option<i64>,
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
    pub updated_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Minimal deployment row for provider creation.
///
/// Besides the provider-building columns this also carries the derived-state
/// columns (flow control limits, quota ratio, cost metadata) so that
/// `reload_model_deployments` can apply EVERY in-memory consumer of a row in
/// one place — not just the provider list. Dropping columns here re-introduces
/// the "saved in web UI but not effective until manual reload" class of bug.
#[derive(Debug, FromRow)]
pub struct DeploymentProviderRow {
    pub model_name: String,
    pub litellm_model: String,
    pub api_key: Option<String>,
    pub api_key_env: Option<bool>,
    pub api_base: Option<String>,
    pub api_version: Option<String>,
    pub aws_region_name: Option<String>,
    pub timeout: i64,
    pub headers: serde_json::Value,
    pub request_defaults: serde_json::Value,
    pub deployment_id: Option<String>,
    pub client_type_header: Option<bool>,
    /// Whether this deployment also serves as catch-all for unmatched model
    /// names. Mirrors ModelEntry.serve_not_match in boom-config. Defaults to
    /// false for legacy rows.
    #[sqlx(default)]
    pub serve_not_match: bool,
    /// Derived-state columns (FlowController slots, quota ratio, cost rates).
    #[sqlx(default)]
    pub quota_count_ratio: Option<i64>,
    #[sqlx(default)]
    pub max_inflight_queue_len: Option<i32>,
    #[sqlx(default)]
    pub inflight_scope: Option<String>,
    #[sqlx(default)]
    pub max_context_len: Option<i64>,
    /// Context capability for rollback tiering (tokens). NULL = not
    /// participating.
    #[sqlx(default)]
    pub max_context_tokens: Option<i64>,
    #[sqlx(default)]
    pub model_info: Option<serde_json::Value>,
    /// Team ACL (JSONB array of team_ids). NULL unless visibility='private'.
    #[sqlx(default)]
    pub allowed_teams: Option<serde_json::Value>,
    /// Unified access-control state: 'normal' | 'public' | 'private'.
    #[sqlx(default)]
    pub visibility: Option<String>,
}

/// Minimal deployment row used by boom-main health monitor.
#[derive(Debug, FromRow, Clone)]
pub struct DeploymentHealthTarget {
    pub model_name: String,
    pub deployment_id: String,
    pub api_base: Option<String>,
    pub enabled: Option<bool>,
    pub auto_disabled: Option<bool>,
}

/// Canonical list of user-editable columns on `boom_model_deployment`, in the
/// order they appear in `DeploymentInput` field order.
///
/// **Single source of truth.** When you add/remove/rename a column:
/// 1. Update `DEPLOYMENT_CORE_COLUMNS` here
/// 2. Update `DeploymentInput` fields + bind sites in `create_db` / `update_db`
/// 3. Update `DeploymentRow` (if read back) and the SELECT column list
/// 4. Update the matching `FieldMeta` in `boom-config/src/manifest.rs`
/// 5. Update dashboard frontend (`app.js` form) + i18n (`i18n.js`)
/// 6. Add a DB migration in `boom-main/migrations/`
///
/// `id`, `source`, `auto_disabled`, `created_at`, `updated_at` are DB-managed
/// (DEFAULT / explicit literal / trigger) and intentionally excluded.
///
/// The unit tests at the bottom of this file enforce that every column in
/// this const appears in the INSERT and UPDATE statements — they fail the
/// build if you forget a column.
pub const DEPLOYMENT_CORE_COLUMNS: &[&str] = &[
    "model_name",
    "litellm_model",
    "api_key",
    "api_key_env",
    "api_base",
    "api_version",
    "aws_region_name",
    "aws_access_key_id",
    "aws_secret_access_key",
    "rpm",
    "tpm",
    "timeout",
    "headers",
    "temperature",
    "max_tokens",
    "enabled",
    "deployment_id",
    "quota_count_ratio",
    "max_inflight_queue_len",
    "max_context_len",
    "client_type_header",
    "serve_not_match",
    "model_info",
    "allowed_teams",
    "visibility",
    "max_context_tokens",
    "request_defaults",
    "inflight_scope",
];

/// Build an INSERT statement for `boom_model_deployment` from the canonical
/// column list. `source_literal` is `'yaml'` or `'db'` — hardcoded into the
/// VALUES as a literal so it can never be parameter-injected by accident.
/// `RETURNING id` is PG-only（MySQL 走客户端生成 id + 显式插入，见
/// [`insert_and_fetch_id`]——`LAST_INSERT_ID()` 只对 AUTO_INCREMENT 列
/// 有效，`BINARY(16)` UUID 主键恒返 0）。
fn deployment_insert_sql(source_literal: &'static str, dialect: Dialect) -> String {
    let cols = DEPLOYMENT_CORE_COLUMNS.join(", ");
    match dialect {
        Dialect::Pg => {
            let placeholders = (1..=DEPLOYMENT_CORE_COLUMNS.len())
                .map(|i| format!("${}", i))
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "INSERT INTO boom_model_deployment ({cols}, source) \
                 VALUES ({placeholders}, '{src}') RETURNING id",
                cols = cols,
                placeholders = placeholders,
                src = source_literal,
            )
        }
        // MySQL：id 列显式在最前（$1），业务列顺延 $2..$29。
        Dialect::MySql => {
            let placeholders = (2..=DEPLOYMENT_CORE_COLUMNS.len() + 1)
                .map(|i| format!("${}", i))
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "INSERT INTO boom_model_deployment (id, {cols}, source) \
                 VALUES ($1, {placeholders}, '{src}')",
                cols = cols,
                placeholders = placeholders,
                src = source_literal,
            )
        }
    }
}

/// `update_db` 的 PG SQL：CTE 捕获语句快照的 pre-update model_name
/// （RETURNING 只能看到新行像）。§9 强制函数：列覆盖测试直接断言本常量。
const UPDATE_DB_SQL_PG: &str = r#"WITH old AS (
                   SELECT model_name FROM boom_model_deployment WHERE id = $1
               )
               UPDATE boom_model_deployment
               SET model_name = $2, litellm_model = $3,
                   api_key = COALESCE($4, api_key),
                   api_key_env = $5,
                   api_base = COALESCE($6, api_base),
                   api_version = COALESCE($7, api_version),
                   aws_region_name = COALESCE($8, aws_region_name),
                   aws_access_key_id = COALESCE($9, aws_access_key_id),
                   aws_secret_access_key = COALESCE($10, aws_secret_access_key),
                   rpm = $11, tpm = $12, timeout = $13, headers = $14,
                   temperature = $15, max_tokens = $16, enabled = $17,
                   auto_disabled = CASE WHEN $17 = true THEN false
                                       WHEN enabled IS NOT FALSE AND $17 = false THEN false
                                       ELSE auto_disabled END,
                   deployment_id = COALESCE(NULLIF($18, ''), deployment_id),
                   quota_count_ratio = $19,
                   max_inflight_queue_len = $20, max_context_len = $21,
                   client_type_header = $22,
                   serve_not_match = $23,
                   model_info = COALESCE($24, model_info),
                   allowed_teams = $25,
                   visibility = $26,
                   max_context_tokens = $27,
                   request_defaults = $28,
                   inflight_scope = COALESCE($29, inflight_scope),
                   updated_at = NOW()
               WHERE id = $1
               RETURNING (SELECT model_name FROM old) AS old_model_name"#;

/// `update_db` 的 MySQL SQL：无 CTE+RETURNING——FOR UPDATE 锁行取旧名后
/// 普通 UPDATE（同 SET 列表；列覆盖测试同样断言本常量）。
const UPDATE_DB_SQL_MYSQL: &str = r#"UPDATE boom_model_deployment
                   SET model_name = $2, litellm_model = $3,
                   api_key = COALESCE($4, api_key),
                   api_key_env = $5,
                   api_base = COALESCE($6, api_base),
                   api_version = COALESCE($7, api_version),
                   aws_region_name = COALESCE($8, aws_region_name),
                   aws_access_key_id = COALESCE($9, aws_access_key_id),
                   aws_secret_access_key = COALESCE($10, aws_secret_access_key),
                   rpm = $11, tpm = $12, timeout = $13, headers = $14,
                   temperature = $15, max_tokens = $16, enabled = $17,
                   auto_disabled = CASE WHEN $17 = true THEN false
                                       WHEN enabled IS NOT FALSE AND $17 = false THEN false
                                       ELSE auto_disabled END,
                   deployment_id = COALESCE(NULLIF($18, ''), deployment_id),
                   quota_count_ratio = $19,
                   max_inflight_queue_len = $20, max_context_len = $21,
                   client_type_header = $22,
                   serve_not_match = $23,
                   model_info = COALESCE($24, model_info),
                   allowed_teams = $25,
                   visibility = $26,
                   max_context_tokens = $27,
                   request_defaults = $28,
                   inflight_scope = COALESCE($29, inflight_scope),
                   updated_at = NOW()
                   WHERE id = $1"#;

/// Serialize a team ACL for the JSONB `allowed_teams` column.
/// None is stored as SQL NULL; Some(list) as a JSON array.
fn allowed_teams_json(teams: &Option<Vec<String>>) -> serde_json::Value {
    match teams {
        None => serde_json::Value::Null,
        Some(list) => serde_json::json!(list),
    }
}

/// Parse the JSONB `allowed_teams` column back into a team ACL.
/// NULL / malformed → None. `[]` → Some(empty) = private, locked for all teams.
pub fn parse_allowed_teams(value: &Option<serde_json::Value>) -> Option<Vec<String>> {
    match value {
        None => None,
        Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::Array(arr)) => Some(
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect(),
        ),
        // Non-array garbage: treat as locked rather than guessing intent.
        Some(_) => Some(Vec::new()),
    }
}

/// `visibility` column value for a [`boom_config::ModelVisibility`].
fn visibility_str(v: boom_config::ModelVisibility) -> &'static str {
    match v {
        boom_config::ModelVisibility::Normal => "normal",
        boom_config::ModelVisibility::Public => "public",
        boom_config::ModelVisibility::Private => "private",
    }
}

/// Parse the `visibility` TEXT column. Unknown values fail safe to Normal.
fn parse_visibility_str(s: &Option<String>) -> boom_config::ModelVisibility {
    match s.as_deref() {
        Some("public") => boom_config::ModelVisibility::Public,
        Some("private") => boom_config::ModelVisibility::Private,
        Some("normal") | None | Some(_) => boom_config::ModelVisibility::Normal,
    }
}

/// Combine the `visibility` + `allowed_teams` DB columns into the in-memory
/// state. Strictly trusts the visibility column, so a stale non-NULL
/// allowed_teams on a 'normal' row cannot silently re-privatize a model the
/// operator switched back to normal.
pub fn visibility_from_db(
    vis: &Option<String>,
    allowed_teams: &Option<serde_json::Value>,
) -> VisibilityState {
    match parse_visibility_str(vis) {
        boom_config::ModelVisibility::Public => VisibilityState::Public,
        boom_config::ModelVisibility::Private => {
            VisibilityState::Private(parse_allowed_teams(allowed_teams).unwrap_or_default())
        }
        boom_config::ModelVisibility::Normal => VisibilityState::Normal,
    }
}

/// Canonical SELECT column list for full-row reads (`DeploymentRow`).
/// Adds the DB-managed columns to `DEPLOYMENT_CORE_COLUMNS`.
const DEPLOYMENT_ROW_SELECT_COLUMNS: &str = concat!(
    "id, model_name, litellm_model, api_key, api_key_env, api_base, api_version, ",
    "aws_region_name, aws_access_key_id, aws_secret_access_key, ",
    "rpm, tpm, timeout, headers, temperature, max_tokens, enabled, auto_disabled, ",
    "source, deployment_id, quota_count_ratio, ",
    "max_inflight_queue_len, max_context_len, client_type_header, ",
    "serve_not_match, model_info, allowed_teams, visibility, ",
    "max_context_tokens, request_defaults, inflight_scope, created_at, updated_at"
);

/// Canonical SELECT column list for provider-building reads
/// (`DeploymentProviderRow`). Shared by every loader that feeds
/// `build_provider_from_row` — per-model, wildcard, and full reconcile loads.
const PROVIDER_ROW_COLUMNS: &str = concat!(
    "model_name, litellm_model, api_key, api_key_env, api_base, api_version, ",
    "aws_region_name, timeout, headers, deployment_id, client_type_header, ",
    "serve_not_match, quota_count_ratio, max_inflight_queue_len, ",
    "max_context_len, max_context_tokens, ",
    "model_info, allowed_teams, visibility, request_defaults, inflight_scope"
);

/// SQL for `snapshot_db` — config export MUST include disabled rows.
///
/// Extracted as a const so the `snapshot_db_includes_disabled_rows` test can
/// statically verify the absence of `enabled IS NOT FALSE`. Putting the filter
/// back here would silently turn "disable" into "delete" on the next
/// `persist_config_in_place` → `sync_yaml_to_db` round-trip.
const SNAPSHOT_DB_SQL: &str = "SELECT id, model_name, litellm_model, api_key, api_key_env, api_base, api_version, aws_region_name, aws_access_key_id, aws_secret_access_key, rpm, tpm, timeout, headers, temperature, max_tokens, enabled, auto_disabled, source, deployment_id, quota_count_ratio, max_inflight_queue_len, max_context_len, client_type_header, serve_not_match, model_info, allowed_teams, visibility, max_context_tokens, request_defaults, inflight_scope, created_at, updated_at FROM boom_model_deployment ORDER BY model_name, created_at";

/// Input for creating/updating a deployment in DB.
///
/// Also used as the YAML→DB sync carrier (formerly `YamlDeploymentData`).
/// The YAML path always resolves env-vars before sync, so it passes
/// `api_key_env: Some(false)` to indicate "value is literal, not env-named".
#[derive(Debug, Clone)]
pub struct DeploymentInput {
    pub model_name: String,
    pub litellm_model: String,
    pub api_key: Option<String>,
    pub api_key_env: Option<bool>,
    pub api_base: Option<String>,
    pub api_version: Option<String>,
    pub aws_region_name: Option<String>,
    pub aws_access_key_id: Option<String>,
    pub aws_secret_access_key: Option<String>,
    pub rpm: Option<i64>,
    pub tpm: Option<i64>,
    pub timeout: i64,
    pub headers: serde_json::Value,
    pub request_defaults: serde_json::Value,
    pub temperature: Option<f64>,
    pub max_tokens: Option<i32>,
    pub enabled: bool,
    pub deployment_id: Option<String>,
    pub quota_count_ratio: i64,
    pub max_inflight_queue_len: Option<i32>,
    /// `None` on update preserves the existing DB column via COALESCE;
    /// inserts default `None` to `per_node`.
    pub inflight_scope: Option<boom_core::InflightScope>,
    pub max_context_len: Option<i64>,
    pub client_type_header: bool,
    pub serve_not_match: bool,
    pub model_info: Option<serde_json::Value>,
    /// Team ACL. Meaningful only when visibility = Private; None otherwise.
    pub allowed_teams: Option<Vec<String>>,
    /// Unified access-control state. Private consumes `allowed_teams`;
    /// Normal/Public ignore it (and should carry None).
    pub visibility: boom_config::ModelVisibility,
    /// Context capability declaration for rollback tiering (tokens).
    /// NULL = not participating.
    pub max_context_tokens: Option<i64>,
}

impl DeploymentStore {
    pub fn new() -> Self {
        Self {
            deployments: DashMap::new(),
            rr_counters: DashMap::new(),
            quota_ratios: DashMap::new(),
            cost_rates: DashMap::new(),
            model_visibility: DashMap::new(),
            rollback_targets: DashMap::new(),
        }
    }

    // ── In-memory operations ──

    // ── Rollback targets (docs/rollback-design.md §3.2) ──
    //
    // Model-level single value: one cross-model rollback target per model.
    // The structural single-target guarantee lives in the DB (PK on
    // model_name), not in conventions here.

    /// The model's cross-model rollback targets (ordered by priority then
    /// name). Empty = no targets configured.
    pub fn rollback_targets_of(&self, model: &str) -> Vec<String> {
        self.rollback_targets
            .get(model)
            .map(|e| e.value().clone())
            .unwrap_or_default()
    }

    /// Backward compat: first target (single-target callers).
    pub fn rollback_target_of(&self, model: &str) -> Option<String> {
        self.rollback_targets_of(model).into_iter().next()
    }

    /// In-memory target upsert WITHOUT a DB write — the no-DB bootstrap /
    /// test path. The DB stays the authority wherever one exists:
    /// `reload_rollback_targets_db` replaces this map wholesale on
    /// reconcile, so a mem-only value never outlives a DB reconcile.
    pub fn set_rollback_target_mem(&self, model: &str, target: Option<&str>) {
        match target {
            Some(t) => {
                self.rollback_targets
                    .insert(model.to_string(), vec![t.to_string()]);
            }
            None => {
                self.rollback_targets.remove(model);
            }
        }
    }

    /// Multi-target in-memory set (test / no-DB bootstrap path).
    pub fn set_rollback_targets_mem(&self, model: &str, targets: &[String]) {
        if targets.is_empty() {
            self.rollback_targets.remove(model);
        } else {
            self.rollback_targets
                .insert(model.to_string(), targets.to_vec());
        }
    }

    /// Clear the in-memory target map (no-DB reload rebuilds it from YAML).
    pub fn clear_rollback_targets_mem(&self) {
        self.rollback_targets.clear();
    }

    /// All targets from DB (config export / write-back snapshot — the
    /// disaster-recovery artifact must carry them, design §3.2).
    pub async fn rollback_targets_db(pool: &DbPool) -> Result<Vec<(String, String)>, DbError> {
        qa::<(String, String)>(
            r#"SELECT model_name, target_model FROM boom_model_rollback_target
               ORDER BY model_name, priority, target_model"#,
        )
        .fetch_all(pool)
        .await
    }

    /// Seed targets from YAML into an EMPTY boom_model_rollback_target
    /// (first boot). Runs on the seed transaction; the marker row makes the
    /// whole pass once-only.
    pub async fn seed_rollback_targets_db<E: boom_db::BiExec>(
        mut conn: E,
        targets: &[(String, String)],
    ) -> Result<usize, DbError> {
        let mut n = 0;
        for (i, (model, target)) in targets.iter().enumerate() {
            // No ON CONFLICT (GaussDB): UPDATE first, INSERT if 0 rows.
            let updated = q(
                "UPDATE boom_model_rollback_target \
                 SET priority = $3, updated_at = NOW() \
                 WHERE model_name = $1 AND target_model = $2",
            )
            .bind(model)
            .bind(target)
            .bind(i as i32)
            .execute(&mut conn)
            .await?;
            let n_rows = if updated.rows_affected() > 0 {
                updated.rows_affected() as usize
            } else {
                let res = q(
                    "INSERT INTO boom_model_rollback_target (model_name, target_model, priority) \
                     VALUES ($1, $2, $3)",
                )
                .bind(model)
                .bind(target)
                .bind(i as i32)
                .execute(&mut conn)
                .await?;
                res.rows_affected() as usize
            };
            n += n_rows;
        }
        Ok(n)
    }

    /// Whether ANY row (enabled or disabled) still exists for a model — the
    /// "group still exists" check for the rollback-target cascade trigger.
    /// In-memory `deployment_count` is NOT this: an all-disabled group keeps
    /// 0 live providers while its rows (and re-enable path) still exist.
    pub async fn model_group_exists_db(
        pool: &DbPool,
        model_name: &str,
    ) -> Result<bool, DbError> {
        let row: Option<(i64,)> =
            qa::<(i64,)>(r#"SELECT 1 FROM boom_model_deployment WHERE model_name = $1 LIMIT 1"#)
                .bind(model_name)
                .fetch_optional(pool)
                .await?;
        Ok(row.is_some())
    }

    /// Full reload from DB (small table — no incremental need). Called by the
    /// boot/reload reconciler and the CATEGORY_ROUTING watcher branch after a
    /// peer writes a target. Replaces the map wholesale: DB is the authority.
    pub async fn reload_rollback_targets_db(&self, pool: &DbPool) -> Result<(), DbError> {
        let rows: Vec<(String, String, i32)> = qa::<(String, String, i32)>(
            r#"SELECT model_name, target_model, priority FROM boom_model_rollback_target
               ORDER BY model_name, priority, target_model"#,
        )
        .fetch_all(pool)
        .await?;
        // Per-key incremental replace (CLAUDE.md §7 "reconciliation never clears
        // the store"): the old clear+rebuild left a window where concurrent
        // readers saw an empty/partial map mid-reload. Each model's entry now
        // flips atomically (DashMap per-key insert/remove) — a reader sees the
        // old or the new target list, never a global blank.
        let mut desired: std::collections::BTreeMap<String, Vec<String>> =
            std::collections::BTreeMap::new();
        for (model, target, _prio) in rows {
            desired.entry(model).or_default().push(target);
        }
        for (model, targets) in &desired {
            self.rollback_targets.insert(model.clone(), targets.clone());
        }
        let stale: Vec<String> = self
            .rollback_targets
            .iter()
            .map(|e| e.key().clone())
            .filter(|k| !desired.contains_key(k))
            .collect();
        for k in stale {
            self.rollback_targets.remove(&k);
        }
        Ok(())
    }

    /// Multi-target write: DELETE existing rows for the model, then INSERT
    /// the new list with sequential priorities. Single transaction. The DB
    /// write bumps CATEGORY_ROUTING (config-class broadcast — peers
    /// reconcile within 5s) and the memory map is updated in the same call.
    /// No provider rebuild: targets never participate in provider
    /// construction.
    pub async fn set_rollback_targets_db(
        &self,
        pool: &DbPool,
        model_name: &str,
        targets: &[String],
    ) -> Result<(), DbError> {
        let mut tx = pool
            .begin()
            .await
            .map_err(|e| DbError::Configuration(Box::new(e)))?;
        q("DELETE FROM boom_model_rollback_target WHERE model_name = $1")
            .bind(model_name)
            .execute(&mut tx)
            .await?;
        for (i, t) in targets.iter().enumerate() {
            // No ON CONFLICT (GaussDB, same as router_policy.rs): UPDATE
            // first, INSERT if 0 rows. We already DELETEd all rows for this
            // model, so the INSERT only races with a concurrent writer.
            let updated = q(
                "UPDATE boom_model_rollback_target \
                 SET priority = $3, updated_at = NOW() \
                 WHERE model_name = $1 AND target_model = $2",
            )
            .bind(model_name)
            .bind(t)
            .bind(i as i32)
            .execute(&mut tx)
            .await?;
            if updated.rows_affected() == 0 {
                q(
                    "INSERT INTO boom_model_rollback_target (model_name, target_model, priority) \
                     VALUES ($1, $2, $3)",
                )
                .bind(model_name)
                .bind(t)
                .bind(i as i32)
                .execute(&mut tx)
                .await?;
            }
        }
        tx.commit()
            .await
            .map_err(|e| DbError::Configuration(Box::new(e)))?;
        if targets.is_empty() {
            self.rollback_targets.remove(model_name);
        } else {
            self.rollback_targets
                .insert(model_name.to_string(), targets.to_vec());
        }
        boom_state::revision::bump_best_effort(pool, boom_state::revision::CATEGORY_ROUTING).await;
        Ok(())
    }

    /// Cascade cleanup when a model group becomes empty (last row deleted or
    /// renamed away): drop the group's own target config AND every reference
    /// pointing at it (design U14 — a dangling reference would silently
    /// re-activate when a same-named model is recreated later; nobody would
    /// re-confirm that link). Returns the model names whose references were
    /// cleaned, for the delete/rename reply (non-silent operator feedback).
    pub async fn cleanup_rollback_targets_db(
        &self,
        pool: &DbPool,
        gone_model: &str,
    ) -> Result<Vec<String>, DbError> {
        // Names of models that referenced the gone model (report BEFORE deleting).
        let referrers: Vec<(String,)> = qa::<(String,)>(
            r#"SELECT model_name FROM boom_model_rollback_target WHERE target_model = $1"#,
        )
        .bind(gone_model)
        .fetch_all(pool)
        .await?;
        let referrers: Vec<String> = referrers.into_iter().map(|(m,)| m).collect();

        let res = q(
            r#"DELETE FROM boom_model_rollback_target
               WHERE model_name = $1 OR target_model = $1"#,
        )
        .bind(gone_model)
        .execute(pool)
        .await?;
        if res.rows_affected() > 0 {
            // Memory: drop the gone model's own entry + every referrer entry.
            self.rollback_targets.remove(gone_model);
            self.rollback_targets
                .retain(|_k, v| !v.iter().any(|t| t.as_str() == gone_model));
            boom_state::revision::bump_best_effort(pool, boom_state::revision::CATEGORY_ROUTING)
                .await;
        }
        Ok(referrers)
    }

    /// Replace all deployments for a model name.
    pub fn set_deployments(&self, model_name: String, providers: Vec<Arc<dyn Provider>>) -> bool {
        self.rr_counters.remove(&model_name);
        self.deployments.insert(model_name, providers);
        true
    }

    /// Add a single deployment to an existing model group (or create it).
    pub fn add_deployment(&self, model_name: &str, provider: Arc<dyn Provider>) -> bool {
        self.deployments
            .entry(model_name.to_string())
            .or_default()
            .push(provider);
        true
    }

    /// Set the unified access-control state for a model. `Normal` clears the
    /// entry (absent = Normal is the default state).
    pub fn set_visibility(&self, model_name: &str, state: VisibilityState) {
        match state {
            VisibilityState::Normal => {
                self.model_visibility.remove(model_name);
            }
            other => {
                self.model_visibility.insert(model_name.to_string(), other);
            }
        }
    }

    /// Current access-control state of a model. Absent entries are Normal.
    pub fn visibility(&self, model_name: &str) -> VisibilityState {
        self.model_visibility
            .get(model_name)
            .map(|r| r.value().clone())
            .unwrap_or(VisibilityState::Normal)
    }

    /// Whether the model is public (bypasses all per-key permission checks).
    pub fn is_public_model(&self, model_name: &str) -> bool {
        matches!(self.visibility(model_name), VisibilityState::Public)
    }

    /// Whether the model is private (team ACL governs access).
    pub fn is_private_model(&self, model_name: &str) -> bool {
        matches!(self.visibility(model_name), VisibilityState::Private(_))
    }

    /// Check whether a team_id is granted access to a model. For private
    /// models this is the only authorization criterion (ACL membership).
    /// Returns true for normal/public models — callers apply their own rules
    /// for those states.
    pub fn team_can_access(&self, model_name: &str, team_id: Option<&str>) -> bool {
        match self.visibility(model_name) {
            VisibilityState::Private(acl) => match team_id {
                Some(tid) => acl.iter().any(|t| t == tid),
                None => false,
            },
            VisibilityState::Normal | VisibilityState::Public => true,
        }
    }

    /// Remove all state for the given model name: providers, round-robin
    /// counter, visibility, quota ratio, and cost rate. Returns true if the
    /// model existed. Flow-control slots and rate series are keyed by
    /// deployment_id and are released by the caller.
    pub fn remove_deployments(&self, model_name: &str) -> bool {
        self.rr_counters.remove(model_name);
        self.model_visibility.remove(model_name);
        self.quota_ratios.remove(model_name);
        self.cost_rates.remove(model_name);
        self.deployments.remove(model_name).is_some()
    }

    /// Clear all deployments (used before full reload).
    pub fn clear(&self) {
        self.rr_counters.clear();
        self.deployments.clear();
        self.quota_ratios.clear();
        self.cost_rates.clear();
        self.model_visibility.clear();
    }

    /// Set the quota count ratio for a model.
    pub fn set_quota_ratio(&self, model_name: &str, ratio: u64) {
        self.quota_ratios.insert(model_name.to_string(), ratio);
    }

    /// Get the quota count ratio for a model. Returns 1 if not set.
    pub fn get_quota_ratio(&self, model_name: &str) -> u64 {
        self.quota_ratios.get(model_name).map(|r| *r).unwrap_or(1)
    }

    /// Set the per-model cost rate (input + output cost per token in USD).
    pub fn set_cost_rate(&self, model_name: &str, rate: ModelCostRate) {
        if rate.is_zero() {
            self.cost_rates.remove(model_name);
        } else {
            self.cost_rates.insert(model_name.to_string(), rate);
        }
    }

    /// Get the per-model cost rate. Returns a zero rate if not set.
    pub fn get_cost_rate(&self, model_name: &str) -> ModelCostRate {
        self.cost_rates
            .get(model_name)
            .map(|r| r.value().clone())
            .unwrap_or_default()
    }

    /// Select a provider via round-robin for the given model.
    /// Returns None if no deployments exist.
    pub fn select(&self, model_name: &str) -> Option<Arc<dyn Provider>> {
        let providers = self.deployments.get(model_name)?;
        if providers.is_empty() {
            return None;
        }
        if providers.len() == 1 {
            return Some(providers[0].clone());
        }

        let counter = self
            .rr_counters
            .entry(model_name.to_string())
            .or_insert_with(|| AtomicUsize::new(0));
        let idx = counter.fetch_add(1, Ordering::Relaxed);
        Some(providers[idx % providers.len()].clone())
    }

    /// Get all providers for a model (for custom scheduling).
    pub fn get_providers(&self, model_name: &str) -> Option<Vec<Arc<dyn Provider>>> {
        self.deployments.get(model_name).map(|r| r.value().clone())
    }

    /// Get all model names (deployment keys).
    pub fn model_names(&self) -> Vec<String> {
        self.deployments.iter().map(|r| r.key().clone()).collect()
    }

    /// Check if a model name has deployments.
    pub fn contains(&self, model_name: &str) -> bool {
        self.deployments.contains_key(model_name)
    }

    /// Get the number of deployments for a model.
    pub fn deployment_count(&self, model_name: &str) -> usize {
        self.deployments
            .get(model_name)
            .map(|r| r.value().len())
            .unwrap_or(0)
    }

    /// Total number of unique model names.
    pub fn len(&self) -> usize {
        self.deployments.len()
    }

    /// Whether no models are configured.
    pub fn is_empty(&self) -> bool {
        self.deployments.is_empty()
    }

    /// Total deployment count across all models.
    pub fn total_deployments(&self) -> usize {
        self.deployments.iter().map(|r| r.value().len()).sum()
    }

    /// Reverse lookup: find the model_name that owns a deployment with the given deployment_id.
    pub fn find_model_by_deployment_id(&self, deployment_id: &str) -> Option<String> {
        for entry in self.deployments.iter() {
            for provider in entry.value().iter() {
                if provider.deployment_id() == Some(deployment_id) {
                    return Some(entry.key().clone());
                }
            }
        }
        None
    }

    /// Remove a single deployment by deployment_id from every key it appears
    /// under (both its real model_name and the "*" wildcard when
    /// serve_not_match registered it there). Used by CRUD handlers that
    /// incrementally update memory after a DB write, instead of clearing +
    /// rebuilding the whole model group.
    ///
    /// We keep an empty list (rather than removing the key) so
    /// `resolve_candidates` can distinguish "configured but all down" from
    /// "never configured" — the empty list suppresses wildcard fallthrough.
    pub fn remove_deployment_by_deployment_id(&self, deployment_id: &str) {
        for mut entry in self.deployments.iter_mut() {
            entry
                .value_mut()
                .retain(|p| p.deployment_id() != Some(deployment_id));
        }
    }

    // ── DB operations (boom_routing owns boom_model_deployment table) ──

    /// Seed deployments from YAML into an EMPTY boom_model_deployment table
    /// (DB first-boot import). Rows carry source='yaml' provenance. Runs on
    /// the transaction connection held by the caller (`seed_if_empty`) — the
    /// caller guarantees the table is empty and the seed is serialized by an
    /// advisory lock. deployment_id is auto-generated when missing, matching
    /// `create_db` (FlowController requires a non-empty id to register a slot).
    pub async fn seed_rows_db<E: boom_db::BiExec>(
        mut conn: E,
        deployments: &[DeploymentInput],
    ) -> Result<usize, DbError> {
        let dialect = conn.dialect();
        let insert_sql = deployment_insert_sql("yaml", dialect);
        for d in deployments {
            let deployment_id: String = match &d.deployment_id {
                Some(id) if !id.is_empty() => id.clone(),
                _ => uuid::Uuid::new_v4().to_string(),
            };
            // MySql arm 的 INSERT 以 (id, …) 开头——$1 是行主键（客户端
            // 生成 v4；BINARY(16) 非自增，LAST_INSERT_ID 不可用）。
            let mut query = q(insert_sql.as_str());
            if dialect == Dialect::MySql {
                query = query.bind(uuid::Uuid::new_v4());
            }
            query
                .bind(&d.model_name)
                .bind(&d.litellm_model)
                .bind(&d.api_key)
                .bind(d.api_key_env.unwrap_or(false))
                .bind(&d.api_base)
                .bind(&d.api_version)
                .bind(&d.aws_region_name)
                .bind(&d.aws_access_key_id)
                .bind(&d.aws_secret_access_key)
                .bind(d.rpm)
                .bind(d.tpm)
                .bind(d.timeout)
                .bind(&d.headers)
                .bind(d.temperature)
                .bind(d.max_tokens)
                .bind(d.enabled)
                .bind(&deployment_id)
                .bind(d.quota_count_ratio)
                .bind(d.max_inflight_queue_len)
                .bind(d.max_context_len)
                .bind(d.client_type_header)
                .bind(d.serve_not_match)
                .bind(d.model_info.as_ref().unwrap_or(&serde_json::Value::Null))
                .bind(allowed_teams_json(&d.allowed_teams))
                .bind(visibility_str(d.visibility))
                // DEPLOYMENT_CORE_COLUMNS tail (positions 26-27). Missing
                // here = "bind supplies 25 parameters but statement requires
                // 27" on every fresh-DB YAML boot (e2e-caught).
                .bind(d.max_context_tokens)
                .bind(&d.request_defaults)
                .bind(d.inflight_scope.unwrap_or_default().as_str())
                .execute(&mut conn)
                .await?;
        }

        tracing::info!(
            "Seeded {} deployment(s) from YAML into DB",
            deployments.len()
        );
        Ok(deployments.len())
    }

    /// Load every enabled deployment row (provider creation happens in
    /// caller). The DB is the runtime authority — no source filter.
    pub async fn load_all_enabled_rows(
        pool: &boom_db::DbPool,
    ) -> Result<Vec<DeploymentProviderRow>, DbError> {
        qa::<DeploymentProviderRow>(format!(
            r#"SELECT {PROVIDER_ROW_COLUMNS}
               FROM boom_model_deployment
               WHERE enabled IS NOT FALSE
               ORDER BY model_name, created_at"#,
        ))
        .fetch_all(pool)
        .await
    }

    /// Distinct model names across ALL rows (enabled and disabled). The
    /// reconcile removal diff uses this — a model whose rows are all disabled
    /// must keep an EMPTY provider list ("configured but all down"), not be
    /// removed from the store ("never configured" falls through to '*').
    pub async fn distinct_model_names(pool: &boom_db::DbPool) -> Result<Vec<String>, DbError> {
        qs::<String>(
            r#"SELECT DISTINCT model_name FROM boom_model_deployment ORDER BY model_name"#,
        )
        .fetch_all(pool)
        .await
    }

    /// Load all deployment rows that can be probed by the health monitor.
    pub async fn list_health_check_targets(
        pool: &boom_db::DbPool,
    ) -> Result<Vec<DeploymentHealthTarget>, DbError> {
        qa::<DeploymentHealthTarget>(
            r#"SELECT model_name, deployment_id, api_base, enabled, auto_disabled
               FROM boom_model_deployment
               WHERE deployment_id IS NOT NULL
               ORDER BY model_name, created_at"#,
        )
        .fetch_all(pool)
        .await
    }

    /// Load rows that were auto-disabled by the health monitor
    /// (`enabled=false AND auto_disabled=true`). This is the alert
    /// reconciler's source of truth: manual disables have
    /// `auto_disabled=false` and are excluded.
    pub async fn list_auto_disabled(
        pool: &boom_db::DbPool,
    ) -> Result<Vec<DeploymentHealthTarget>, DbError> {
        qa::<DeploymentHealthTarget>(
            r#"SELECT model_name, deployment_id, api_base, enabled, auto_disabled
               FROM boom_model_deployment
               WHERE enabled = false AND auto_disabled = true AND deployment_id IS NOT NULL
               ORDER BY model_name, created_at"#,
        )
        .fetch_all(pool)
        .await
    }

    /// Load enabled deployment rows for a specific model (for reload after update/delete).
    pub async fn load_model_rows(
        pool: &boom_db::DbPool,
        model_name: &str,
    ) -> Result<Vec<DeploymentProviderRow>, DbError> {
        qa::<DeploymentProviderRow>(format!(
            r#"SELECT {PROVIDER_ROW_COLUMNS}
               FROM boom_model_deployment
               WHERE model_name = $1 AND enabled IS NOT FALSE
               ORDER BY created_at"#,
        ))
        .bind(model_name)
        .fetch_all(pool)
        .await
    }

    /// Load every enabled deployment flagged `serve_not_match=true`. These
    /// providers are also registered under the "*" wildcard key, so the
    /// wildcard reload after a per-model CRUD rebuilds "*" from this set
    /// instead of leaving stale Arc<dyn Provider> entries pointing at removed
    /// deployments.
    pub async fn load_wildcard_rows(
        pool: &boom_db::DbPool,
    ) -> Result<Vec<DeploymentProviderRow>, DbError> {
        qa::<DeploymentProviderRow>(format!(
            r#"SELECT {PROVIDER_ROW_COLUMNS}
               FROM boom_model_deployment
               WHERE serve_not_match = true AND enabled IS NOT FALSE
               ORDER BY created_at"#,
        ))
        .fetch_all(pool)
        .await
    }

    /// Distinct model_names whose model_info references the given cost
    /// template — the re-rate set after a template CRUD. Includes disabled
    /// rows: cost metadata survives enable/disable flips.
    pub async fn models_using_cost_template(
        pool: &boom_db::DbPool,
        template_name: &str,
    ) -> Result<Vec<String>, DbError> {
        let rows: Vec<(String,)> = qa::<(String,)>(
            r#"SELECT DISTINCT model_name FROM boom_model_deployment
               WHERE model_info->>'cost_template' = $1"#,
        )
        .bind(template_name)
        .fetch_all(pool)
        .await?;
        Ok(rows.into_iter().map(|(n,)| n).collect())
    }

    /// Create a deployment in DB. Returns the new row ID.
    ///
    /// If `deployment_id` is None, auto-generates a UUID. FlowController
    /// requires a non-empty deployment_id to register a slot, so without this
    /// auto-generation, web-configured `max_inflight` / `max_context` would
    /// silently no-op (the root cause of stats page showing no inflight data).
    pub async fn create_db(
        pool: &boom_db::DbPool,
        input: &DeploymentInput,
    ) -> Result<uuid::Uuid, DbError> {
        Self::insert_and_fetch_id(pool, input, "db").await
    }

    /// Insert a deployment row tagged source='yaml' — the explicit
    /// "import from YAML" path (Dashboard button). Same shape as
    /// [`Self::create_db`] but keeps the yaml provenance so imported rows are
    /// distinguishable from web-CRUD rows, matching what the boot seed writes.
    pub async fn insert_yaml_source_db(
        pool: &boom_db::DbPool,
        input: &DeploymentInput,
    ) -> Result<uuid::Uuid, DbError> {
        Self::insert_and_fetch_id(pool, input, "yaml").await
    }

    /// INSERT + 新行 ID 的方言双轨（两条 create 路径共用）：
    /// - PG：`INSERT … RETURNING id`，单语句原子取回。
    /// - MySQL：id 由客户端生成（v4，与 PG `gen_random_uuid()` 等熵）并
    ///   显式插入 id 列——`LAST_INSERT_ID()` 只对 AUTO_INCREMENT 列有效，
    ///   `BINARY(16)` 主键恒返 0，无法反查。
    async fn insert_and_fetch_id<E: boom_db::BiExec>(
        mut conn: E,
        input: &DeploymentInput,
        source: &'static str,
    ) -> Result<uuid::Uuid, DbError> {
        let deployment_id: String = match &input.deployment_id {
            Some(d) if !d.is_empty() => d.clone(),
            _ => uuid::Uuid::new_v4().to_string(),
        };
        match conn.dialect() {
            Dialect::Pg => {
                let (id,) = qa::<(uuid::Uuid,)>(deployment_insert_sql(source, Dialect::Pg))
                    .bind(&input.model_name)
                    .bind(&input.litellm_model)
                    .bind(&input.api_key)
                    .bind(input.api_key_env.unwrap_or(false))
                    .bind(&input.api_base)
                    .bind(&input.api_version)
                    .bind(&input.aws_region_name)
                    .bind(&input.aws_access_key_id)
                    .bind(&input.aws_secret_access_key)
                    .bind(input.rpm)
                    .bind(input.tpm)
                    .bind(input.timeout)
                    .bind(&input.headers)
                    .bind(input.temperature)
                    .bind(input.max_tokens)
                    .bind(input.enabled)
                    .bind(&deployment_id)
                    .bind(input.quota_count_ratio)
                    .bind(input.max_inflight_queue_len)
                    .bind(input.max_context_len)
                    .bind(input.client_type_header)
                    .bind(input.serve_not_match)
                    .bind(
                        input
                            .model_info
                            .as_ref()
                            .unwrap_or(&serde_json::Value::Null),
                    )
                    .bind(allowed_teams_json(&input.allowed_teams))
                    .bind(visibility_str(input.visibility))
                    .bind(input.max_context_tokens)
                    .bind(&input.request_defaults)
                    .bind(input.inflight_scope.unwrap_or_default().as_str())
                    .fetch_one(&mut conn)
                    .await?;
                Ok(id)
            }
            Dialect::MySql => {
                let id = uuid::Uuid::new_v4();
                q(deployment_insert_sql(source, Dialect::MySql))
                    .bind(id)
                    .bind(&input.model_name)
                    .bind(&input.litellm_model)
                    .bind(&input.api_key)
                    .bind(input.api_key_env.unwrap_or(false))
                    .bind(&input.api_base)
                    .bind(&input.api_version)
                    .bind(&input.aws_region_name)
                    .bind(&input.aws_access_key_id)
                    .bind(&input.aws_secret_access_key)
                    .bind(input.rpm)
                    .bind(input.tpm)
                    .bind(input.timeout)
                    .bind(&input.headers)
                    .bind(input.temperature)
                    .bind(input.max_tokens)
                    .bind(input.enabled)
                    .bind(&deployment_id)
                    .bind(input.quota_count_ratio)
                    .bind(input.max_inflight_queue_len)
                    .bind(input.max_context_len)
                    .bind(input.client_type_header)
                    .bind(input.serve_not_match)
                    .bind(
                        input
                            .model_info
                            .as_ref()
                            .unwrap_or(&serde_json::Value::Null),
                    )
                    .bind(allowed_teams_json(&input.allowed_teams))
                    .bind(visibility_str(input.visibility))
                    .bind(input.max_context_tokens)
                    .bind(&input.request_defaults)
                    .bind(input.inflight_scope.unwrap_or_default().as_str())
                    .execute(&mut conn)
                    .await?;
                Ok(id)
            }
        }
    }

    /// Read the current defaults and lock the deployment until the caller
    /// writes its update, so an omitted field cannot overwrite a concurrent edit.
    pub async fn request_defaults_for_update<E: boom_db::BiExec>(
        mut conn: E,
        id: uuid::Uuid,
    ) -> Result<Option<serde_json::Map<String, serde_json::Value>>, DbError> {
        let defaults = qs::<Json<serde_json::Map<String, serde_json::Value>>>(
            "SELECT request_defaults FROM boom_model_deployment WHERE id = $1 FOR UPDATE",
        )
        .bind(id)
        .fetch_optional(&mut conn)
        .await?;
        Ok(defaults.map(|defaults| defaults.0))
    }

    /// Transaction-scoped insert for the batch-commit path: the caller owns
    /// the transaction (atomic multi-row commit) and the revision bump.
    pub async fn create_db_tx<E: boom_db::BiExec>(
        conn: E,
        input: &DeploymentInput,
    ) -> Result<uuid::Uuid, DbError> {
        Self::insert_and_fetch_id(conn, input, "db").await
    }

    /// Transaction-scoped delete (FOR UPDATE + DELETE) for the batch-commit
    /// path. No revision bump — the batch caller bumps once after commit.
    /// Returns (model_name, deployment_id) of the deleted row.
    pub async fn delete_db_tx<E: boom_db::BiExec>(
        mut conn: E,
        id: uuid::Uuid,
    ) -> Result<Option<(String, Option<String>)>, DbError> {
        let info: Option<(String, Option<String>)> = qa::<(String, Option<String>)>(
            "SELECT model_name, deployment_id FROM boom_model_deployment WHERE id = $1 FOR UPDATE",
        )
        .bind(id)
        .fetch_optional(&mut conn)
        .await?;
        let (model_name, deployment_id) = match info {
            Some(t) => t,
            None => return Ok(None),
        };
        q("DELETE FROM boom_model_deployment WHERE id = $1")
            .bind(id)
            .execute(&mut conn)
            .await?;
        Ok(Some((model_name, deployment_id)))
    }

    /// Lock one row (FOR UPDATE) and read its identity + updated_at — the
    /// batch-commit optimistic-lock pre-check. The caller compares the
    /// returned timestamp (serialized the same way `list_models` does)
    /// against the baseline the editor captured, inside the same
    /// transaction that will perform the writes, so the check is race-free
    /// against concurrent editors.
    pub async fn lock_row_for_batch<E: boom_db::BiExec>(
        mut conn: E,
        id: uuid::Uuid,
    ) -> Result<Option<(String, Option<String>, Option<String>)>, DbError> {
        let row: Option<(
            String,
            Option<String>,
            Option<chrono::DateTime<chrono::Utc>>,
        )> = qa::<(String, Option<String>, Option<chrono::DateTime<chrono::Utc>>)>(
            "SELECT model_name, deployment_id, updated_at FROM boom_model_deployment WHERE id = $1 FOR UPDATE",
        )
        .bind(id)
        .fetch_optional(&mut conn)
        .await?;
        Ok(row.map(|(m, d, u)| (m, d, u.map(|t| t.to_string()))))
    }

    /// Update a deployment in DB by ID. Returns the row's previous
    /// model_name (None = row not found) so callers can converge the old
    /// model group in memory when the update renamed it — otherwise the old
    /// key keeps stale providers and lingers in /v1/models until a full
    /// reload.
    pub async fn update_db<E: boom_db::BiExec>(
        mut conn: E,
        id: uuid::Uuid,
        input: &DeploymentInput,
    ) -> Result<Option<String>, DbError> {
        if conn.dialect() == Dialect::MySql {
            // MySQL 无 CTE+RETURNING 形状：先 FOR UPDATE 锁行取旧名再
            // UPDATE（调用方传入事务连接，两步同事务原子——锁保持到
            // commit；池直连时存在窗口，生产调用点全为事务）。
            let old: Option<(Option<String>,)> =
                qa::<(Option<String>,)>(
                    "SELECT model_name FROM boom_model_deployment WHERE id = $1 FOR UPDATE",
                )
                .bind(id)
                .fetch_optional(&mut conn)
                .await?;
            let old_model_name = match old {
                Some(name) => name.0,
                None => return Ok(None),
            };
            q(UPDATE_DB_SQL_MYSQL)
            .bind(id)
            .bind(&input.model_name)
            .bind(&input.litellm_model)
            .bind(&input.api_key)
            .bind(input.api_key_env.unwrap_or(false))
            .bind(&input.api_base)
            .bind(&input.api_version)
            .bind(&input.aws_region_name)
            .bind(&input.aws_access_key_id)
            .bind(&input.aws_secret_access_key)
            .bind(input.rpm)
            .bind(input.tpm)
            .bind(input.timeout)
            .bind(&input.headers)
            .bind(input.temperature)
            .bind(input.max_tokens)
            .bind(input.enabled)
            .bind(&input.deployment_id)
            .bind(input.quota_count_ratio)
            .bind(input.max_inflight_queue_len)
            .bind(input.max_context_len)
            .bind(input.client_type_header)
            .bind(input.serve_not_match)
            .bind(
                input
                    .model_info
                    .as_ref()
                    .unwrap_or(&serde_json::Value::Null),
            )
            .bind(allowed_teams_json(&input.allowed_teams))
            .bind(visibility_str(input.visibility))
            .bind(input.max_context_tokens)
            .bind(&input.request_defaults)
            .bind(input.inflight_scope.map(|s| s.as_str()))
            .execute(&mut conn)
            .await?;
            return Ok(old_model_name);
        }
        // PG：CTE 捕获语句快照的 pre-update model_name；RETURNING 只能
        // 看到新行像。
        let result = qa::<(Option<String>,)>(UPDATE_DB_SQL_PG)
        .bind(id)
        .bind(&input.model_name)
        .bind(&input.litellm_model)
        .bind(&input.api_key)
        .bind(input.api_key_env.unwrap_or(false))
        .bind(&input.api_base)
        .bind(&input.api_version)
        .bind(&input.aws_region_name)
        .bind(&input.aws_access_key_id)
        .bind(&input.aws_secret_access_key)
        .bind(input.rpm)
        .bind(input.tpm)
        .bind(input.timeout)
        .bind(&input.headers)
        .bind(input.temperature)
        .bind(input.max_tokens)
        .bind(input.enabled)
        .bind(&input.deployment_id)
        .bind(input.quota_count_ratio)
        .bind(input.max_inflight_queue_len)
        .bind(input.max_context_len)
        .bind(input.client_type_header)
        .bind(input.serve_not_match)
        .bind(
            input
                .model_info
                .as_ref()
                .unwrap_or(&serde_json::Value::Null),
        )
        .bind(allowed_teams_json(&input.allowed_teams))
        .bind(visibility_str(input.visibility))
        .bind(input.max_context_tokens)
        .bind(&input.request_defaults)
        .bind(input.inflight_scope.map(|s| s.as_str()))
        .fetch_optional(&mut conn)
        .await?;
        Ok(result.and_then(|(old_model_name,)| old_model_name))
    }

    /// Delete a deployment from DB by ID. Returns (model_name, deployment_id) of the deleted row.
    pub async fn delete_db(
        pool: &boom_db::DbPool,
        id: uuid::Uuid,
    ) -> Result<Option<(String, Option<String>)>, DbError> {
        // Get info before deleting.
        let info: Option<(String, Option<String>)> = qa::<(String, Option<String>)>(
            r#"SELECT model_name, deployment_id FROM boom_model_deployment WHERE id = $1"#,
        )
        .bind(id)
        .fetch_optional(pool)
        .await?;

        let (model_name, deployment_id) = match info {
            Some(t) => t,
            None => return Ok(None),
        };

        q(r#"DELETE FROM boom_model_deployment WHERE id = $1"#)
            .bind(id)
            .execute(pool)
            .await?;

        boom_state::revision::bump_best_effort(pool, boom_state::revision::CATEGORY_ROUTING).await;
        Ok(Some((model_name, deployment_id)))
    }

    /// Auto-disable a deployment: set enabled=false, auto_disabled=true.
    /// Returns the actual model_name of the disabled deployment, or None if not found.
    /// Deliberately NO revision bump: this is a runtime health event from
    /// this instance's connectivity view, not a config edit — peers keep
    /// their own health judgment (only the CRUD methods broadcast).
    pub async fn auto_disable_db(
        pool: &boom_db::DbPool,
        deployment_id: &str,
    ) -> Result<Option<String>, DbError> {
        let row: Option<(String,)> = if pool.dialect() == Dialect::MySql {
            // MySQL 无 RETURNING：WHERE 保证 affected>0 ⇔ 本次翻转
            // （false→true 恒变化），翻转后回读即本次禁用的行。
            let res = q(
                "UPDATE boom_model_deployment \
                 SET enabled = false, auto_disabled = true, updated_at = NOW() \
                 WHERE deployment_id = $1 AND enabled IS NOT FALSE",
            )
            .bind(deployment_id)
            .execute(pool)
            .await?;
            if res.rows_affected() == 0 {
                None
            } else {
                qa::<(String,)>(
                    "SELECT model_name FROM boom_model_deployment WHERE deployment_id = $1",
                )
                .bind(deployment_id)
                .fetch_optional(pool)
                .await?
            }
        } else {
            qa::<(String,)>(
                r#"UPDATE boom_model_deployment
                   SET enabled = false, auto_disabled = true, updated_at = NOW()
                   WHERE deployment_id = $1 AND enabled IS NOT FALSE
                   RETURNING model_name"#,
            )
            .bind(deployment_id)
            .fetch_optional(pool)
            .await?
        };

        if row.is_none() {
            tracing::warn!(
                deployment_id = %deployment_id,
                "No rows updated — deployment_id may not exist in DB"
            );
        }
        Ok(row.map(|(name,)| name))
    }
    /// Auto-enable: set enabled=true, auto_disabled=false. Returns the
    /// model_name of the re-enabled deployment, or None if not found.
    /// Deliberately NO revision bump (health event, see auto_disable_db).
    pub async fn auto_enable_db(
        pool: &boom_db::DbPool,
        deployment_id: &str,
    ) -> Result<Option<String>, DbError> {
        let row: Option<(String,)> = if pool.dialect() == Dialect::MySql {
            // 同 auto_disable_db 的双轨形状。
            let res = q(
                "UPDATE boom_model_deployment \
                 SET enabled = true, auto_disabled = false, updated_at = NOW() \
                 WHERE deployment_id = $1 AND auto_disabled = true",
            )
            .bind(deployment_id)
            .execute(pool)
            .await?;
            if res.rows_affected() == 0 {
                None
            } else {
                qa::<(String,)>(
                    "SELECT model_name FROM boom_model_deployment WHERE deployment_id = $1",
                )
                .bind(deployment_id)
                .fetch_optional(pool)
                .await?
            }
        } else {
            qa::<(String,)>(
                r#"UPDATE boom_model_deployment
                   SET enabled = true, auto_disabled = false, updated_at = NOW()
                   WHERE deployment_id = $1 AND auto_disabled = true
                   RETURNING model_name"#,
            )
            .bind(deployment_id)
            .fetch_optional(pool)
            .await?
        };

        if row.is_none() {
            tracing::warn!(
                deployment_id = %deployment_id,
                "No rows updated — deployment may not exist or was not auto-disabled"
            );
        }
        Ok(row.map(|(name,)| name))
    }
    /// Unconditionally set `enabled` by deployment_id (operator semantics
    /// — enabling clears `auto_disabled`, disabling preserves it,
    /// mirroring update_db's CASE). Unlike the auto_* health events this
    /// is a config-style edit, so it bumps CATEGORY_ROUTING.
    /// Returns the model_name(s) of the updated rows (empty = not found).
    pub async fn set_enabled_db(
        pool: &boom_db::DbPool,
        deployment_id: &str,
        enabled: bool,
    ) -> Result<Vec<String>, DbError> {
        let rows: Vec<(String,)> = if pool.dialect() == Dialect::MySql {
            // PG RETURNING 对幂等更新（值已相同）仍返回行；MySQL
            // changed-rows 不计——按目标态回读对齐 PG 语义。
            q(
                "UPDATE boom_model_deployment \
                 SET enabled = $2, \
                     auto_disabled = CASE WHEN $2 THEN false ELSE auto_disabled END, \
                     updated_at = NOW() \
                 WHERE deployment_id = $1",
            )
            .bind(deployment_id)
            .bind(enabled)
            .execute(pool)
            .await?;
            qa::<(String,)>(
                "SELECT model_name FROM boom_model_deployment \
                 WHERE deployment_id = $1 AND enabled = $2",
            )
            .bind(deployment_id)
            .bind(enabled)
            .fetch_all(pool)
            .await?
        } else {
            qa::<(String,)>(
                r#"UPDATE boom_model_deployment
                   SET enabled = $2,
                       auto_disabled = CASE WHEN $2 THEN false ELSE auto_disabled END,
                       updated_at = NOW()
                   WHERE deployment_id = $1
                   RETURNING model_name"#,
            )
            .bind(deployment_id)
            .bind(enabled)
            .fetch_all(pool)
            .await?
        };
        boom_state::revision::bump_best_effort(pool, boom_state::revision::CATEGORY_ROUTING).await;
        Ok(rows.into_iter().map(|(name,)| name).collect())
    }

    pub async fn list_all_db(pool: &boom_db::DbPool) -> Result<Vec<DeploymentRow>, DbError> {
        qa::<DeploymentRow>(format!(
            "SELECT {} FROM boom_model_deployment ORDER BY model_name, created_at",
            DEPLOYMENT_ROW_SELECT_COLUMNS,
        ))
        .fetch_all(pool)
        .await
    }

    /// Snapshot all deployments from DB (for config export).
    ///
    /// Includes disabled rows so YAML round-trip preserves `enabled: false`
    /// state — turning "disable" into "delete" on export/re-seed. Routing
    /// exclusion is handled by the loader, which filters disabled rows for
    /// the in-memory routing table.
    pub async fn snapshot_db(pool: &boom_db::DbPool) -> Result<Vec<DeploymentRow>, DbError> {
        qa::<DeploymentRow>(SNAPSHOT_DB_SQL)
            .fetch_all(pool)
            .await
    }
}

impl Default for DeploymentStore {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// UPDATE statements (both dialects) must mention every column in
    /// `DEPLOYMENT_CORE_COLUMNS`. This is the architectural forcing function —
    /// adding a column to the const without updating the UPDATE SQL fails the
    /// build. The assertions run directly on the consts `update_db` executes,
    /// so they cannot drift from the real statements. See
    /// CLAUDE.md §9 配置字段单一真相源.
    #[test]
    fn update_sql_mentions_all_core_columns() {
        for (dialect, update_sql) in [("pg", UPDATE_DB_SQL_PG), ("mysql", UPDATE_DB_SQL_MYSQL)] {
            for col in DEPLOYMENT_CORE_COLUMNS {
                let needle = format!(" {} ", col);
                assert!(
                    update_sql.contains(&needle)
                        || update_sql.contains(&format!("{} =", col)),
                    "column `{}` is in DEPLOYMENT_CORE_COLUMNS but missing from update_db \
                     {dialect} SQL.\n\
                     Add it to the UPDATE statement in `deployment_store.rs::update_db`.\n\
                     See CLAUDE.md §9.",
                    col,
                );
            }
            // Empty-string deployment_id must keep the existing id — same guard
            // as the insert paths' `!d.is_empty()` (FlowController keys on it).
            assert!(
                update_sql.contains("NULLIF($18, '')"),
                "update_db {dialect} must treat empty deployment_id as 'keep existing'"
            );
        }
        // 双轨 SET 列表必须逐字一致（只有 CTE/RETURNING/WHERE 尾部差异）。
        let pg_set = UPDATE_DB_SQL_PG
            .split("SET")
            .nth(1)
            .and_then(|s| s.split("WHERE id = $1\n               RETURNING").next())
            .unwrap()
            .trim_end();
        let mysql_set = UPDATE_DB_SQL_MYSQL
            .split("SET")
            .nth(1)
            .and_then(|s| s.split("WHERE id = $1").next())
            .unwrap()
            .trim_end();
        assert_eq!(pg_set, mysql_set);
    }

    /// INSERT (both 'yaml' and 'db' variants) must mention every core column.
    /// The INSERT SQL is generated from the const, so this test guards against
    /// future regressions if the generator is ever hand-edited.
    #[test]
    fn insert_sql_mentions_all_core_columns() {
        for source in ["yaml", "db"] {
            let sql = deployment_insert_sql(source, Dialect::Pg);
            for col in DEPLOYMENT_CORE_COLUMNS {
                // Match column-name boundaries (not substrings of other names).
                let needle = format!(", {},", col);
                let needle_first = format!("({},", col);
                let needle_last = format!(", {})", col);
                assert!(
                    sql.contains(&needle)
                        || sql.contains(&needle_first)
                        || sql.contains(&needle_last)
                        || sql.contains(&format!("({} ,", col)),
                    "column `{}` missing from INSERT({}) SQL: {}",
                    col,
                    source,
                    sql,
                );
            }
        }
    }

    /// SELECT column list must mention every core column (plus the meta cols).
    #[test]
    fn select_sql_mentions_all_core_columns() {
        for col in DEPLOYMENT_CORE_COLUMNS {
            let needle_comma = format!(", {},", col);
            let needle_first = format!("{} ", col);
            assert!(
                DEPLOYMENT_ROW_SELECT_COLUMNS.contains(&needle_comma)
                    || DEPLOYMENT_ROW_SELECT_COLUMNS.starts_with(&needle_first)
                    || DEPLOYMENT_ROW_SELECT_COLUMNS.contains(&format!(" {}", col)),
                "column `{}` missing from DEPLOYMENT_ROW_SELECT_COLUMNS",
                col,
            );
        }
    }

    /// Bind-count guard: the INSERT statements carry one placeholder per core
    /// column, and a missing `.bind()` in the chain is only caught at RUNTIME
    /// ("bind message supplies N parameters, but prepared statement requires
    /// M") on a fresh-DB YAML boot — the column-mention tests above cannot see
    /// it. Scrape this file's own source and count `.bind(` between each
    /// INSERT executor and its `.execute(`.
    #[test]
    fn insert_bind_chains_match_core_column_count() {
        let src = include_str!("deployment_store.rs");
        for fname in ["fn seed_rows_db", "fn create_db"] {
            let start = src
                .find(fname)
                .unwrap_or_else(|| panic!("function `{}` not found in source", fname));
            let body = &src[start..];
            // The bind chain ends at the first terminal call — different
            // executors are used across the INSERT paths (.execute / .fetch_*).
            let end = [
                ".execute(",
                ".fetch_one(",
                ".fetch_all(",
                ".fetch_optional(",
            ]
            .iter()
            .filter_map(|t| body.find(t))
            .min()
            .unwrap_or_else(|| panic!("no executor call after `{}`", fname));
            let chain = &body[..end];
            let binds = chain.matches(".bind(").count();
            // MySql arm 的 INSERT 以 (id, …) 开头：客户端生成的主键占
            // 链首一个额外 bind（BINARY(16) 非自增、LAST_INSERT_ID 不可用）。
            let has_mysql_id_bind = chain.contains("bind(uuid::Uuid::new_v4())");
            let expected = DEPLOYMENT_CORE_COLUMNS.len() + usize::from(has_mysql_id_bind);
            assert_eq!(
                binds,
                expected,
                "`{}` binds {} value(s) but INSERT has {} column(s) — add the missing .bind() (CLAUDE.md §9)",
                fname,
                binds,
                expected,
            );
        }
    }

    /// `snapshot_db` MUST include disabled rows so YAML round-trip preserves
    /// `enabled: false` state. The earlier `WHERE enabled IS NOT FALSE` filter
    /// caused disabled deployments to vanish from YAML after
    /// `persist_config_in_place`, and the subsequent `sync_yaml_to_db` would
    /// physically DELETE the source='db' row — effectively turning "disable"
    /// into "delete". This test prevents the filter from being re-introduced.
    #[test]
    fn snapshot_db_includes_disabled_rows() {
        assert!(
            !SNAPSHOT_DB_SQL
                .to_lowercase()
                .contains("enabled is not false"),
            "snapshot_db SQL must NOT filter by enabled. \
             Putting `WHERE enabled IS NOT FALSE` back here causes disabled \
             deployments to be lost on YAML round-trip. See CLAUDE.md §9."
        );
        assert!(
            SNAPSHOT_DB_SQL
                .to_lowercase()
                .contains("order by model_name"),
            "snapshot_db SQL must ORDER BY model_name for deterministic output"
        );
    }

    /// `DEPLOYMENT_CORE_COLUMNS` must not contain duplicates.
    #[test]
    fn core_columns_has_no_duplicates() {
        let mut seen = std::collections::HashSet::new();
        for col in DEPLOYMENT_CORE_COLUMNS {
            assert!(
                seen.insert(*col),
                "duplicate column `{}` in DEPLOYMENT_CORE_COLUMNS",
                col
            );
        }
    }

    /// Team ACL JSONB round-trip: None → NULL → None,
    /// Some(teams) → array → Some(teams), Some(empty) → [] → Some(empty).
    #[test]
    fn allowed_teams_json_roundtrip() {
        assert!(allowed_teams_json(&None).is_null());
        assert_eq!(parse_allowed_teams(&Some(allowed_teams_json(&None))), None);

        let acl = Some(vec!["team-a".to_string(), "team-b".to_string()]);
        let encoded = allowed_teams_json(&acl);
        assert_eq!(parse_allowed_teams(&Some(encoded)), acl);

        let locked = Some(Vec::<String>::new());
        let encoded = allowed_teams_json(&locked);
        assert_eq!(parse_allowed_teams(&Some(encoded)), locked);

        // Non-array garbage fails closed: private with empty grant set.
        assert_eq!(
            parse_allowed_teams(&Some(serde_json::json!("oops"))),
            Some(Vec::new())
        );
    }

    /// visibility + allowed_teams columns combine into the in-memory state.
    /// The DB loader strictly trusts the visibility column; a stale ACL on a
    /// 'normal' row is ignored, not inferred.
    #[test]
    fn visibility_from_db_combines_columns() {
        use boom_config::ModelVisibility;

        assert_eq!(
            visibility_from_db(&Some("normal".into()), &None),
            VisibilityState::Normal
        );
        assert_eq!(
            visibility_from_db(&Some("public".into()), &None),
            VisibilityState::Public
        );
        assert_eq!(
            visibility_from_db(&Some("private".into()), &Some(serde_json::json!(["t1"]))),
            VisibilityState::Private(vec!["t1".to_string()])
        );
        // private without an ACL list = locked for everyone.
        assert_eq!(
            visibility_from_db(&Some("private".into()), &None),
            VisibilityState::Private(Vec::new())
        );
        // Stale allowed_teams on a normal row must NOT re-privatize.
        assert_eq!(
            visibility_from_db(&Some("normal".into()), &Some(serde_json::json!(["t1"]))),
            VisibilityState::Normal
        );
        // Unknown value fails safe to normal.
        assert_eq!(
            visibility_from_db(&Some("garbage".into()), &None),
            VisibilityState::Normal
        );
        assert_eq!(visibility_from_db(&None, &None), VisibilityState::Normal);
        assert_eq!(visibility_str(ModelVisibility::Public), "public");
    }
}
