use axum::extract::{Multipart, Path, Query};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Extension;
use axum::Json;
use boom_core::key_format::is_valid_prefix;
use chrono::NaiveDateTime;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{json, Value};
use boom_db::{q, qa, qs, FromRow};
use std::sync::Arc;
use uuid::Uuid;

use crate::auth::{hash_token, AdminSession};
use crate::state::DashboardState;

/// Deserialize `Option<Option<T>>` so JSON `null` is distinguished from a
/// missing field. Used for `plan_name` in key-assignment requests where the
/// three states must round-trip through the API:
///   - field absent       → `None`             (no-op for assign; "use default" for create)
///   - `plan_name: null`  → `Some(None)`       (explicit "no plan" — does NOT fall back)
///   - `plan_name: "x"`   → `Some(Some("x"))`  (explicit plan assignment)
fn deserialize_some<'de, T, D>(deserializer: D) -> Result<Option<T>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Deserialize::deserialize(deserializer).map(Some)
}

/// Maximum allowed length of the user-supplied `tag` string. Tags are free
/// text (Unicode OK) but capped to keep cell rendering sane.
const MAX_TAG_LEN: usize = 64;

/// Generate a (raw_key, hashed_token, optional_prefix) triple for a new key.
///
/// The hash always covers the entire raw key (e.g. `sk-{prefix}-{secret}` or
/// `sk-{secret}`), matching the /v1 authenticate path byte-for-byte. Prefix
/// tamper detection is implicit — any change to the prefix portion changes
/// the digest, so the DB lookup fails.
///
/// Callers must validate the prefix themselves and reject invalid values
/// with a 400 — this helper silently drops an invalid prefix to keep the
/// invariant "DB never stores an invalid prefix" at the validation layer.
fn generate_key_material(requested_prefix: Option<&str>) -> (String, String, Option<String>) {
    let secret = hex::encode(Uuid::new_v4().as_bytes());
    match requested_prefix.filter(|p| is_valid_prefix(p)) {
        Some(p) => {
            let raw = format!("sk-{}-{}", p, secret);
            let hashed = hash_token(&raw);
            (raw, hashed, Some(p.to_string()))
        }
        None => {
            let raw = format!("sk-{}", secret);
            let hashed = hash_token(&raw);
            (raw, hashed, None)
        }
    }
}

/// Validate the `key_prefix` and `tag` fields of a creation request.
///
/// Returns `Some(Response)` (a 400) when validation fails, otherwise `None`.
/// Centralized here so the single-key, batch, and import paths all enforce
/// the same rule — invalid prefixes get rejected rather than silently
/// falling back to the legacy `sk-{secret}` form.
fn validate_prefix_and_tag(req: &CreateKeyRequest) -> Option<Response> {
    if let Some(ref p) = req.key_prefix {
        if !p.is_empty() && !is_valid_prefix(p) {
            return Some((
                axum::http::StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": format!(
                        "Invalid key_prefix '{}': must be 1-50 ASCII alphanumeric chars [a-zA-Z0-9]",
                        p
                    )
                })),
            )
                .into_response());
        }
    }
    if let Some(ref tag) = req.tag {
        if tag.chars().count() > MAX_TAG_LEN {
            return Some((
                axum::http::StatusCode::BAD_REQUEST,
                Json(json!({ "error": format!("Invalid tag: length must be <= {} chars", MAX_TAG_LEN) })),
            )
                .into_response());
        }
    }
    None
}

/// Validate the numeric limit fields shared by the create/update/batch paths.
///
/// Negative RPM/TPM are nonsensical and get silently cast to a huge `u64` at
/// auth time (effectively disabling the limit), while a negative or non-finite
/// `max_budget` can never be a meaningful spend cap. A malformed
/// `budget_duration` would silently degrade to a lifetime budget at auth time.
/// Reject all of them up front so bad admin input is a 400 instead of corrupt
/// or silently-ignored quota state.
fn validate_key_limits(
    rpm_limit: Option<i64>,
    tpm_limit: Option<i64>,
    max_budget: Option<f64>,
    max_parallel_requests: Option<i32>,
    budget_duration: Option<&str>,
) -> Result<(), String> {
    if let Some(v) = rpm_limit {
        if v < 0 {
            return Err("Invalid rpm_limit: must be >= 0".to_string());
        }
    }
    if let Some(v) = tpm_limit {
        if v < 0 {
            return Err("Invalid tpm_limit: must be >= 0".to_string());
        }
    }
    if let Some(v) = max_budget {
        if !v.is_finite() || v < 0.0 {
            return Err("Invalid max_budget: must be a finite number >= 0".to_string());
        }
    }
    if let Some(v) = max_parallel_requests {
        if v < 0 {
            return Err("Invalid max_parallel_requests: must be >= 0".to_string());
        }
    }
    // An empty string is the dashboard's "clear this field" signal, so only
    // non-blank values are format-checked.
    if let Some(raw) = budget_duration {
        if !raw.trim().is_empty() && boom_core::types::parse_budget_duration_secs(raw).is_none() {
            return Err("Invalid budget_duration: expected <n><s|m|h|d|w>, e.g. 30d".to_string());
        }
    }
    Ok(())
}

/// Reject the dead-config combination: `max_budget > 0` on a key that a plan
/// (explicit assignment, default-plan fallback, or team plan) will govern.
/// Runtime policy is fallback-only — the budget would never execute, and the
/// admin would set a cap that silently does nothing. Same reject-up-front
/// spirit as [`validate_key_limits`].
fn budget_plan_conflict(
    plan_store: &boom_limiter::PlanStore,
    max_budget: Option<f64>,
    plan_name: &Option<Option<String>>,
    team_id: Option<&str>,
) -> Option<String> {
    let budget = max_budget.filter(|b| b.is_finite() && *b > 0.0)?;
    let plan_governed = match plan_name {
        // Explicit "no plan" → no key-layer plan; team layer still counts.
        Some(None) => false,
        // Explicit assignment → governed.
        Some(Some(_)) => true,
        // Field absent → default_plan fallback governs when one exists.
        None => plan_store.get_default_plan_name().is_some(),
    } || team_id
        .filter(|t| !t.is_empty())
        .and_then(|t| plan_store.resolve_team_plan(t))
        .is_some();
    plan_governed.then(|| {
        format!(
            "max_budget ({budget}) conflicts with a governing plan: the runtime policy is \
             fallback-only, so a plan-governed key's budget never executes. \
             Move the cap into the plan's cost limits, or clear the plan/team assignment."
        )
    })
}

/// Current stored `max_budget` for a key (update payloads use COALESCE
/// semantics — an absent field leaves the stored value in force).
async fn state_key_budget(db_pool: &boom_db::DbPool, token_hash: &str) -> Option<f64> {
    qs::<Option<f64>>(
        r#"SELECT max_budget FROM "boom_verification_token" WHERE token = $1"#,
    )
    .bind(token_hash)
    .fetch_one(db_pool)
    .await
    .ok()
    .flatten()
}

/// Current stored `team_id` for a key (None row → None; NULL column → None).
async fn state_key_team(db_pool: &boom_db::DbPool, token_hash: &str) -> Option<String> {
    qs::<Option<String>>(
        r#"SELECT team_id FROM "boom_verification_token" WHERE token = $1"#,
    )
    .bind(token_hash)
    .fetch_one(db_pool)
    .await
    .ok()
    .flatten()
}

/// Best-effort rollback for a token row inserted during creation when the
/// follow-up plan assignment fails. Keeping the row would leave the key with
/// no rate-limiting plan while the API reports an error — the silently
/// unlimited state this module must not produce.
///
/// Returns `true` when the row is gone (deleted now or already absent) and
/// `false` when the DELETE failed. Callers must surface the `false` case:
/// the orphan token is still a valid, unlimited key and needs manual cleanup.
async fn rollback_inserted_key(pool: &boom_db::DbPool, token_hash: &str) -> bool {
    match q(r#"DELETE FROM "boom_verification_token" WHERE token = $1"#)
        .bind(token_hash)
        .execute(pool)
        .await
    {
        Ok(_) => true,
        Err(e) => {
            tracing::error!(
                token_hash = %token_hash,
                "Failed to roll back key after plan assignment failure — \
                 an orphan token remains and must be deleted manually: {}",
                e
            );
            false
        }
    }
}

// ═══════════════════════════════════════════════════════════
// Plan management (delegated to PlanStore)
// ═══════════════════════════════════════════════════════════

pub async fn list_plans(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
) -> Json<Value> {
    let plans = state.plan_store.list_plans();
    Json(json!({"plans": plans}))
}

#[derive(Debug, Deserialize)]
pub struct UpsertPlanRequest {
    pub name: String,
    #[serde(default)]
    pub r#type: boom_limiter::PlanType,
    #[serde(default)]
    pub member_plan: Option<String>,
    #[serde(default)]
    pub concurrency_limit: Option<u32>,
    #[serde(default)]
    pub rpm_limit: Option<u64>,
    #[serde(default)]
    pub tpm_limit: Option<u64>,
    #[serde(
        default,
        deserialize_with = "boom_core::types::deserialize_window_limit_vec"
    )]
    pub window_limits: Vec<boom_core::types::WindowLimit>,
    #[serde(default)]
    pub total_token_limit: Option<u64>,
    #[serde(default)]
    pub total_cost_limit: Option<rust_decimal::Decimal>,
    #[serde(default)]
    pub schedule: Vec<boom_limiter::ScheduleSlot>,
}

pub async fn upsert_plan(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Json(req): Json<UpsertPlanRequest>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let plan = boom_limiter::RateLimitPlan {
        name: req.name.clone(),
        r#type: req.r#type,
        member_plan: req.member_plan,
        concurrency_limit: req.concurrency_limit,
        rpm_limit: req.rpm_limit,
        tpm_limit: req.tpm_limit,
        window_limits: req.window_limits,
        total_token_limit: req.total_token_limit,
        total_cost_limit: req.total_cost_limit,
        schedule: req.schedule.clone(),
    };

    if let Err(msg) = plan.validate_schedule_overlap() {
        return Err((StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))));
    }

    // Persist to DB via PlanStore. A write failure must not be reported as
    // success: the plan would silently keep running on its previous limits and
    // only "revert" on the next refresh. `upsert_plan_db` touches the in-memory
    // store only after the DB write succeeds, so bailing out here leaves no
    // inconsistent state behind.
    if let Some(ref pool) = state.db_pool {
        state
            .plan_store
            .upsert_plan_db(pool, &plan)
            .await
            .map_err(|e| {
                tracing::error!("Failed to persist plan to DB: {}", e);
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": "Failed to persist plan" })),
                )
            })?;
    } else {
        state.plan_store.upsert_plan(plan);
    }

    Ok(Json(json!({
        "ok": true,
        "plan_name": req.name,
    })))
}

pub async fn delete_plan(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Path(name): Path<String>,
) -> Json<Value> {
    let deleted = if let Some(ref pool) = state.db_pool {
        match state.plan_store.delete_plan_db(pool, &name).await {
            Ok(d) => d,
            Err(e) => {
                tracing::error!("Failed to delete plan from DB: {}", e);
                false
            }
        }
    } else {
        state.plan_store.delete_plan(&name)
    };

    Json(json!({"ok": deleted, "plan_name": name}))
}

/// PUT /admin/plans/default — swap the default plan (key or team flavor).
/// Body: `{ "plan_name": "name" | null, "team": false }`. `null` clears the
/// flag without setting a new default. DB flag swap + in-memory pointer in
/// one step (no reload round-trip).
#[derive(Debug, Deserialize)]
pub struct SetDefaultPlanRequest {
    pub plan_name: Option<String>,
    #[serde(default)]
    pub team: bool,
}

pub async fn set_default_plan(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Json(req): Json<SetDefaultPlanRequest>,
) -> Response {
    let db_pool = match &state.db_pool {
        Some(pool) => pool,
        None => return Json(json!({"error": "Database not available"})).into_response(),
    };
    if let Some(ref name) = req.plan_name {
        if !state
            .plan_store
            .list_plans()
            .iter()
            .any(|p| &p.name == name)
        {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": format!("plan '{}' not found", name)})),
            )
                .into_response();
        }
    }
    let result = if req.team {
        boom_limiter::PlanStore::set_default_team_db(
            db_pool,
            &state.plan_store,
            req.plan_name.as_deref(),
        )
        .await
    } else {
        boom_limiter::PlanStore::set_default_db(
            db_pool,
            &state.plan_store,
            req.plan_name.as_deref(),
        )
        .await
    };
    match result {
        Ok(true) => Json(json!({
            "ok": true,
            "team": req.team,
            "plan_name": req.plan_name,
        }))
        .into_response(),
        Ok(false) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "plan not found"})),
        )
            .into_response(),
        Err(e) => {
            tracing::error!("set_default_plan failed: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "Internal error"})),
            )
                .into_response()
        }
    }
}

/// PUT /admin/blocklist/enabled — flip the global blocklist switch
/// (`boom_client_blocklist_state` single row). Body: `{ "enabled": bool }`.
#[derive(Debug, Deserialize)]
pub struct SetBlocklistEnabledRequest {
    pub enabled: bool,
}

pub async fn set_blocklist_enabled(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Json(req): Json<SetBlocklistEnabledRequest>,
) -> Response {
    let db_pool = match &state.db_pool {
        Some(pool) => pool,
        None => return Json(json!({"error": "Database not available"})).into_response(),
    };
    match state
        .block_rule_store
        .set_enabled_db(db_pool, req.enabled)
        .await
    {
        Ok(()) => {
            tracing::info!(enabled = req.enabled, "Blocklist switch updated");
            Json(json!({"ok": true, "enabled": req.enabled})).into_response()
        }
        Err(e) => {
            tracing::error!("set_blocklist_enabled failed: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "Internal error"})),
            )
                .into_response()
        }
    }
}

/// PUT /admin/user-tag-headers — set the DB-authoritative user_tag header
/// list (`boom_user_tag_config` single row). Body: `{ "headers": ["h1", ...] }`.
/// Up to 3 non-empty entries; empty list disables the feature. DB write
/// first, memory second — a DB failure returns 500 and leaves the running
/// list untouched.
#[derive(Debug, Deserialize)]
pub struct SetUserTagHeadersRequest {
    pub headers: Vec<String>,
}

pub async fn set_user_tag_headers(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Json(req): Json<SetUserTagHeadersRequest>,
) -> Response {
    const MAX_USER_TAG_HEADERS: usize = 3;
    let headers: Vec<String> = req
        .headers
        .into_iter()
        .map(|h| h.trim().to_string())
        .filter(|h| !h.is_empty())
        .collect();
    if headers.len() > MAX_USER_TAG_HEADERS {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": format!("at most {MAX_USER_TAG_HEADERS} user_tag headers are supported")
            })),
        )
            .into_response();
    }
    let db_pool = match &state.db_pool {
        Some(pool) => pool,
        None => return Json(json!({"error": "Database not available"})).into_response(),
    };
    match state.user_tag_store.set_headers_db(db_pool, headers).await {
        Ok(()) => {
            tracing::info!(
                headers = ?state.user_tag_store.get(),
                "user_tag header list updated"
            );
            Json(json!({"ok": true, "headers": state.user_tag_store.get()})).into_response()
        }
        Err(e) => {
            tracing::error!("set_user_tag_headers failed: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "Internal error"})),
            )
                .into_response()
        }
    }
}

// ═══════════════════════════════════════════════════════════
// Trace metrics switch (boom_config KV)
// ═══════════════════════════════════════════════════════════

/// GET /admin/trace/metrics-enabled — DB-semantic switch value + the YAML
/// trace master switch, so the frontend can warn when the switch is on but
/// the master gate keeps `/metrics` dark.
pub async fn get_trace_metrics_enabled(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
) -> Response {
    let enabled = state.trace.metrics_enabled().await;
    let trace_enabled = state.trace.trace_enabled().await;
    Json(json!({
        "enabled": enabled,
        "trace_enabled": trace_enabled,
    }))
    .into_response()
}

/// PUT /admin/trace/metrics-enabled — flip the DB-authoritative metrics
/// channel switch (`boom_config` KV `trace_metrics_enabled`). Body:
/// `{ "enabled": bool }`. DB write first, memory second — a DB failure
/// returns 500 and leaves the running channel untouched. The effective
/// channel state is `trace master switch && this switch` (computed inside
/// the registry).
#[derive(Debug, Deserialize)]
pub struct SetTraceMetricsEnabledRequest {
    pub enabled: bool,
}

pub async fn set_trace_metrics_enabled(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Json(req): Json<SetTraceMetricsEnabledRequest>,
) -> Response {
    let db_pool = match &state.db_pool {
        Some(pool) => pool,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": "Database not available — metrics switch is DB-backed; \
                              use trace.metrics.enabled in YAML for no-DB mode"
                })),
            )
                .into_response()
        }
    };
    match crate::config_kv::set_bool(
        db_pool,
        crate::config_kv::TRACE_METRICS_ENABLED,
        req.enabled,
    )
    .await
    {
        Ok(()) => {
            state.trace.set_metrics_enabled(req.enabled).await;
            // Cross-instance: peers re-adopt the KV switch on their next
            // revision poll (≤5s).
            boom_state::revision::bump_best_effort(db_pool, boom_state::revision::CATEGORY_TRACE)
                .await;
            tracing::info!(enabled = req.enabled, "Trace metrics switch updated");
            Json(json!({"ok": true, "enabled": req.enabled})).into_response()
        }
        Err(e) => {
            tracing::error!("set_trace_metrics_enabled failed: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "Internal error"})),
            )
                .into_response()
        }
    }
}

// ═══════════════════════════════════════════════════════════
// Quota decision base (boom_config KV)
// ═══════════════════════════════════════════════════════════

/// GET /admin/decision-base — current enforcement view.
pub async fn get_decision_base(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
) -> Response {
    Json(json!({ "shared": state.limiter.decision_shared() })).into_response()
}

/// PUT /admin/decision-base — flip the DB-authoritative quota decision base
/// (`boom_config` KV `decision_base_shared`). Body: `{ "shared": bool }`.
/// DB write first, local memory second, then a revision bump so peer
/// instances re-adopt on their next poll (≤5s). Counter data is unaffected —
/// the incremental push protocol runs in both modes.
#[derive(Debug, Deserialize)]
pub struct SetDecisionBaseRequest {
    pub shared: bool,
}

pub async fn set_decision_base(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Json(req): Json<SetDecisionBaseRequest>,
) -> Response {
    let db_pool =
        match &state.db_pool {
            Some(pool) => pool,
            None => return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": "Database not available — decision base is a DB-backed cluster switch"
                })),
            )
                .into_response(),
        };
    match crate::config_kv::set_bool(db_pool, crate::config_kv::DECISION_BASE_SHARED, req.shared)
        .await
    {
        Ok(()) => {
            state.limiter.set_decision_shared(req.shared);
            boom_state::revision::bump_best_effort(db_pool, boom_state::CATEGORY_QUOTA).await;
            tracing::info!(shared = req.shared, "Quota decision base updated");
            Json(json!({"ok": true, "shared": req.shared})).into_response()
        }
        Err(e) => {
            tracing::error!("set_decision_base failed: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "Internal error"})),
            )
                .into_response()
        }
    }
}

// ═══════════════════════════════════════════════════════════
// Rate-limit fallback (boom_config KV)
// ═══════════════════════════════════════════════════════════

/// PUT /admin/rate-limit-fallback — replace the DB-authoritative fallback
/// limits for plan-less keys (`boom_config` KV `rate_limit_fallback`; the
/// YAML `rate_limit` section is seed-only). DB write first, local memory
/// second, then a CATEGORY_PLAN bump so peer instances re-adopt on their
/// next poll (≤5s). Window pairs are validated at this boundary (the YAML
/// path stays lenient for back-compat; the API must not persist junk).
#[derive(Debug, Deserialize)]
pub struct SetRateLimitFallbackRequest {
    pub enabled: bool,
    pub default_rpm: u64,
    pub default_tpm: Option<u64>,
    #[serde(default)]
    pub window_limits: Vec<Vec<u64>>,
}

pub async fn set_rate_limit_fallback(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Json(req): Json<SetRateLimitFallbackRequest>,
) -> Response {
    for pair in &req.window_limits {
        if pair.len() != 2 || pair[0] == 0 || pair[1] == 0 {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": "window_limits entries must be [count, window_seconds] pairs with both > 0"
                })),
            )
                .into_response();
        }
    }
    let db_pool = match &state.db_pool {
        Some(pool) => pool,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": "Database not available — fallback limits are DB-backed; \
                              edit the rate_limit section in YAML for no-DB mode"
                })),
            )
                .into_response()
        }
    };
    let fallback = boom_limiter::RateLimitFallback {
        enabled: req.enabled,
        default_rpm: req.default_rpm,
        default_tpm: req.default_tpm,
        window_limits: req.window_limits,
    };
    let json = match serde_json::to_value(&fallback) {
        Ok(v) => v,
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "Internal error"})),
            )
                .into_response()
        }
    };
    let reply_value = json.clone();
    match crate::config_kv::set_value(db_pool, crate::config_kv::RATE_LIMIT_FALLBACK, json).await {
        Ok(()) => {
            state.plan_store.set_fallback(fallback);
            boom_state::revision::bump_best_effort(db_pool, boom_state::CATEGORY_PLAN).await;
            tracing::info!("Rate-limit fallback updated");
            Json(json!({"ok": true, "rate_limit": reply_value})).into_response()
        }
        Err(e) => {
            tracing::error!("set_rate_limit_fallback failed: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "Internal error"})),
            )
                .into_response()
        }
    }
}

/// PUT /admin/models/rollback-target — set or clear a model's cross-model
/// rollback target (`boom_model_rollback_target`, model-level single value;
/// rollback-design.md §3.2). The write is owned by boom-main via the
/// AdminCommand channel: validation needs the live deployment store (target
/// must have ≥1 online instance — an emptied group's lingering empty key
/// must not be misjudged as a valid target). No-DB mode rejects here: the
/// target table is DB-backed.
#[derive(Debug, Deserialize)]
pub struct SetModelRollbackTargetRequest {
    pub model_name: String,
    /// Full target list. Empty array or null clears all targets.
    /// Backward compat: a single string is also accepted.
    #[serde(default, deserialize_with = "deserialize_target_list")]
    pub targets: Option<Vec<String>>,
}

/// Accept both a single string and an array of strings.
fn deserialize_target_list<'de, D>(deserializer: D) -> Result<Option<Vec<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error;
    let v = serde_json::Value::deserialize(deserializer)?;
    match v {
        serde_json::Value::Null => Ok(None),
        serde_json::Value::String(s) => Ok(Some(vec![s])),
        serde_json::Value::Array(arr) => {
            // Strict: a non-string entry is an authoring mistake (a silently
            // dropped number turns a typo'd target into "no target" with
            // only an s2_unset trace) — reject instead of filtering.
            let mut list = Vec::with_capacity(arr.len());
            for item in arr {
                match item.as_str() {
                    Some(s) => list.push(s.to_string()),
                    None => {
                        return Err(D::Error::custom(
                            "targets: array entries must all be strings",
                        ))
                    }
                }
            }
            Ok(Some(list))
        }
        _ => Err(D::Error::custom("targets: expected string, array, or null")),
    }
}

pub async fn set_model_rollback_target(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Json(req): Json<SetModelRollbackTargetRequest>,
) -> Response {
    if state.db_pool.is_none() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": "Database not available — rollback targets are DB-backed; \
                          no-DB mode has no cross-model rollback (stage2)"
            })),
        )
            .into_response();
    }
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    if state
        .admin_tx
        .send(crate::state::AdminCommand::SetModelRollbackTarget {
            model_name: req.model_name,
            targets: req.targets,
            reply: reply_tx,
        })
        .await
        .is_err()
    {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "Admin command handler unavailable"})),
        )
            .into_response();
    }
    match reply_rx.await {
        Ok(Ok(v)) => Json(v).into_response(),
        Ok(Err(msg)) => (StatusCode::BAD_REQUEST, Json(json!({"error": msg}))).into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "Admin command handler dropped reply"})),
        )
            .into_response(),
    }
}

/// PUT /admin/model-config — set a model's LOGICAL-model config
/// (`boom_model_config`: visibility ACL / quota ratio / cost template
/// binding). Full-replace semantics: all four fields, absent/null clears.
/// The write is owned by boom-main via the AdminCommand channel (DB upsert +
/// CATEGORY_ROUTING bump + immediate local apply). No-DB mode rejects here.
#[derive(Debug, Deserialize)]
pub struct ModelConfigRequest {
    pub model_name: String,
    pub visibility: String,
    /// Team ACL — meaningful only for visibility="private".
    #[serde(default)]
    pub allowed_teams: Option<Vec<String>>,
    /// Billing count multiplier; null/absent = 1.
    #[serde(default)]
    pub quota_count_ratio: Option<i64>,
    /// Reference to a cost template by name; null/empty = no binding.
    #[serde(default)]
    pub cost_template: Option<String>,
}

pub async fn set_model_config(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Json(req): Json<ModelConfigRequest>,
) -> Response {
    if state.db_pool.is_none() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": "Database not available — model config is DB-backed; \
                          edit visibility/quota/cost_template in YAML for no-DB mode"
            })),
        )
            .into_response();
    }
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    if state
        .admin_tx
        .send(crate::state::AdminCommand::SetModelConfig {
            req,
            reply: reply_tx,
        })
        .await
        .is_err()
    {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "Admin command handler unavailable"})),
        )
            .into_response();
    }
    match reply_rx.await {
        Ok(Ok(v)) => Json(v).into_response(),
        Ok(Err(msg)) => (StatusCode::BAD_REQUEST, Json(json!({"error": msg}))).into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "Admin command handler dropped reply"})),
        )
            .into_response(),
    }
}

/// PUT /admin/router-policy — replace the DB-authoritative scheduling
/// policy group (`boom_router_policy` single row; the YAML
/// `router_settings` counterparts are seed-only). The write is owned by
/// boom-main via the AdminCommand channel: applying a new group rebuilds
/// the scheduling policy object and — on a schedule_policy flip — the KV
/// trie, which needs AppState machinery the dashboard must not touch
/// (CLAUDE.md §5). No-DB mode rejects here: YAML is the authority there.
pub async fn set_router_policy(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Json(policy): Json<boom_routing::RouterPolicy>,
) -> Response {
    if state.db_pool.is_none() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": "Database not available — the scheduling policy group is DB-backed; \
                          edit the router_settings section in YAML for no-DB mode"
            })),
        )
            .into_response();
    }
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    if state
        .admin_tx
        .send(crate::state::AdminCommand::SetRouterPolicy {
            policy,
            reply: reply_tx,
        })
        .await
        .is_err()
    {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "Admin command handler unavailable"})),
        )
            .into_response();
    }
    match reply_rx.await {
        Ok(Ok(v)) => Json(json!({"ok": true, "router_policy": v})).into_response(),
        Ok(Err(msg)) => (StatusCode::BAD_REQUEST, Json(json!({"error": msg}))).into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "Admin command handler dropped reply"})),
        )
            .into_response(),
    }
}

/// PUT /admin/router-behavior — replace the DB-authoritative router
/// behavior trio (`boom_config` KV `router_behavior`; the YAML
/// `router_settings` counterparts are seed-only). The write is owned by
/// boom-main via the AdminCommand channel: applying a new trio swaps the
/// live inner config, which needs AppState machinery the dashboard must
/// not touch (CLAUDE.md §5). Header entries are validated at this API
/// boundary (RFC 7230 token shape: non-empty, no whitespace, no ':') —
/// the YAML loader stays lenient for back-compat. No-DB mode rejects
/// here: YAML is the authority there.
#[derive(Debug, Deserialize)]
pub struct SetRouterBehaviorRequest {
    pub enable_priority_header: bool,
    pub strip_claude_code_attribution: bool,
    #[serde(default)]
    pub forward_client_headers: Vec<String>,
}

pub async fn set_router_behavior(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Json(req): Json<SetRouterBehaviorRequest>,
) -> Response {
    for h in &req.forward_client_headers {
        if h.is_empty() || h.chars().any(|c| c.is_whitespace() || c == ':') {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": "forward_client_headers entries must be non-empty header \
                              names without whitespace or ':'"
                })),
            )
                .into_response();
        }
    }
    if req.forward_client_headers.len() > 64 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": "forward_client_headers supports at most 64 entries"
            })),
        )
            .into_response();
    }
    if state.db_pool.is_none() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": "Database not available — the behavior switches are DB-backed; \
                          edit the router_settings section in YAML for no-DB mode"
            })),
        )
            .into_response();
    }
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    if state
        .admin_tx
        .send(crate::state::AdminCommand::SetRouterBehavior {
            enable_priority_header: req.enable_priority_header,
            strip_claude_code_attribution: req.strip_claude_code_attribution,
            forward_client_headers: req.forward_client_headers,
            reply: reply_tx,
        })
        .await
        .is_err()
    {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "Admin command handler unavailable"})),
        )
            .into_response();
    }
    match reply_rx.await {
        Ok(Ok(v)) => Json(json!({"ok": true, "router_behavior": v})).into_response(),
        Ok(Err(msg)) => (StatusCode::BAD_REQUEST, Json(json!({"error": msg}))).into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "Admin command handler dropped reply"})),
        )
            .into_response(),
    }
}

// ═══════════════════════════════════════════════════════════
// Key management (DB operations)
// ═══════════════════════════════════════════════════════════

/// Row mapper for the keys list query.
/// Types must match boom-auth's VerificationToken to avoid runtime decode errors.
#[derive(Debug, FromRow)]
struct KeyRow {
    token: String,
    key_name: Option<String>,
    key_alias: Option<String>,
    #[sqlx(default)]
    key_prefix: Option<String>,
    #[sqlx(default)]
    tag: Option<String>,
    user_id: Option<String>,
    team_id: Option<String>,
    /// litellm stores models as text[] in PostgreSQL (JSON in MySQL).
    models: boom_db::StrVec,
    blocked: Option<bool>,
    rpm_limit: Option<i64>,
    tpm_limit: Option<i64>,
    max_parallel_requests: Option<i32>,
    max_budget: Option<f64>,
    budget_duration: Option<String>,
    expires: Option<NaiveDateTime>,
    metadata: Option<serde_json::Value>,
    created_at: Option<NaiveDateTime>,
}

#[derive(Debug, Deserialize)]
pub struct ListKeysQuery {
    #[serde(default = "default_page")]
    pub page: i64,
    #[serde(default = "default_per_page")]
    pub per_page: i64,
    pub search: Option<String>,
    #[serde(default)]
    pub vip_only: Option<String>,
    /// Filter by plan assignment.
    ///   - unset            → no filter
    ///   - "unassigned"     → keys with no DB row (follows default_plan)
    ///   - "no_plan"        → keys explicitly configured to have no plan
    ///   - "none"           → legacy alias for "unassigned"
    ///   - any other string → keys whose effective plan_name matches exactly
    #[serde(default)]
    pub plan: Option<String>,
}

fn default_page() -> i64 {
    1
}
fn default_per_page() -> i64 {
    50
}

fn normalize_pagination(page: i64, per_page: i64) -> (i64, i64) {
    (page.max(1), per_page.clamp(1, 1000))
}

// ── Shared rate-limit evaluation (mirrors boom-main check_plan_limits) ──
//
// The keys table and the limited-keys modal must report every layer the
// request path enforces: key plan windows (`{kh}:__plan__`), team plan
// windows (`__team__{tid}:__plan__`), legacy per-model windows (`{kh}:{model}:{secs}`)
// for keys without a key plan, plan cumulative total_token/total_cost limits,
// and per-key max_budget only when no plan governs (fallback-only policy).

#[derive(Debug, Clone)]
struct EvalWindow {
    scope: &'static str,
    model: Option<String>,
    window_secs: u64,
    counts: u64,
    tokens: u64,
    costs_micros: u64,
    remaining_secs: u64,
    limit_counts: Option<u64>,
    limit_tokens: Option<u64>,
    limit_costs: Option<rust_decimal::Decimal>,
    exceeded: bool,
    utilization: f64,
}

#[derive(Debug, Default)]
struct PlanTotalEval {
    key_tokens: u64,
    key_token_limit: Option<u64>,
    key_token_exceeded: bool,
    key_cost_micros: u64,
    key_cost_limit: Option<rust_decimal::Decimal>,
    key_cost_exceeded: bool,
    team_tokens: u64,
    team_token_limit: Option<u64>,
    team_token_exceeded: bool,
    team_cost_micros: u64,
    team_cost_limit: Option<rust_decimal::Decimal>,
    team_cost_exceeded: bool,
    exceeded: bool,
}

impl PlanTotalEval {
    fn has_limits(&self) -> bool {
        self.key_token_limit.is_some()
            || self.key_cost_limit.is_some()
            || self.team_token_limit.is_some()
            || self.team_cost_limit.is_some()
    }
}

struct KeyLimitState {
    windows: Vec<EvalWindow>,
    primary: Option<EvalWindow>,
    window_limited: bool,
    total_limited: bool,
    budget_limited: bool,
    budget_eligible: bool,
    plan_total: PlanTotalEval,
    team_plan_name: Option<String>,
}

struct LimitEvalInputs {
    cumulative: std::collections::HashMap<boom_limiter::QuotaScope, boom_limiter::CumulativeDb>,
    plan_windows: std::collections::HashMap<String, Vec<boom_limiter::WindowUsage>>,
    legacy_windows: std::collections::HashMap<String, Vec<boom_limiter::LegacyWindowUsage>>,
    team_windows: std::collections::HashMap<String, Vec<boom_limiter::WindowUsage>>,
    now: u64,
}

async fn load_limit_eval_inputs(
    db_pool: &boom_db::DbPool,
    rows: &[KeyRow],
) -> Result<LimitEvalInputs, boom_db::DbError> {
    let key_hashes: Vec<String> = rows.iter().map(|r| r.token.clone()).collect();
    let mut team_ids: Vec<String> = rows
        .iter()
        .filter_map(|r| r.team_id.clone())
        .filter(|t| !t.is_empty())
        .collect();
    team_ids.sort_unstable();
    team_ids.dedup();

    let mut scopes: Vec<boom_limiter::QuotaScope> = key_hashes
        .iter()
        .map(|h| boom_limiter::QuotaScope::Key {
            key_hash: h.clone(),
        })
        .collect();
    scopes.extend(
        team_ids
            .iter()
            .map(|t| boom_limiter::QuotaScope::Team {
                team_id: t.clone(),
            }),
    );

    let cumulative = boom_limiter::peek_cumulative_batch_db(db_pool, &scopes).await?;
    let plan_windows = boom_limiter::peek_plan_windows_db(db_pool, &key_hashes).await?;
    let legacy_windows = boom_limiter::peek_legacy_windows_db(db_pool, &key_hashes).await?;
    let team_windows = boom_limiter::peek_team_plan_windows_db(db_pool, &team_ids).await?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    Ok(LimitEvalInputs {
        cumulative,
        plan_windows,
        legacy_windows,
        team_windows,
        now,
    })
}

const KEY_ROW_SELECT: &str = r#"SELECT token, key_name, key_alias, key_prefix, tag, user_id, team_id, models,
                      blocked, rpm_limit, tpm_limit, max_parallel_requests, max_budget,
                      budget_duration, expires, metadata, created_at
               FROM "boom_verification_token""#;

async fn fetch_all_key_rows(db_pool: &boom_db::DbPool) -> Result<Vec<KeyRow>, boom_db::DbError> {
    let rows: Vec<KeyRow> = qa(KEY_ROW_SELECT).fetch_all(db_pool).await?;
    Ok(rows)
}

async fn fetch_key_row_by_hash(
    db_pool: &boom_db::DbPool,
    token_hash: &str,
) -> Result<Option<KeyRow>, boom_db::DbError> {
    let sql = format!(r#"{} WHERE token = $1"#, KEY_ROW_SELECT);
    let rows: Vec<KeyRow> = qa(sql.as_str()).bind(token_hash).fetch_all(db_pool).await?;
    Ok(rows.into_iter().next())
}

fn aligned_remaining_secs(secs: u64, now: u64) -> u64 {
    if secs == 0 {
        0
    } else {
        secs - (now % secs)
    }
}

fn slot_min_u64(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (x, None) => x,
        (None, y) => y,
    }
}

fn slot_min_decimal(
    a: Option<rust_decimal::Decimal>,
    b: Option<rust_decimal::Decimal>,
) -> Option<rust_decimal::Decimal> {
    match (a, b) {
        (Some(x), Some(y)) => Some(if x <= y { x } else { y }),
        (x, None) => x,
        (None, y) => y,
    }
}

fn merge_window_limits(limits: &[boom_core::types::WindowLimit]) -> Vec<boom_core::types::WindowLimit> {
    let mut out: Vec<boom_core::types::WindowLimit> = Vec::new();
    for wl in limits {
        if wl.is_empty() {
            continue;
        }
        match out.iter_mut().find(|w| w.window_secs == wl.window_secs) {
            Some(existing) => {
                existing.counts = slot_min_u64(existing.counts, wl.counts);
                existing.tokens = slot_min_u64(existing.tokens, wl.tokens);
                existing.costs = slot_min_decimal(existing.costs, wl.costs);
            }
            None => out.push(wl.clone()),
        }
    }
    out
}

fn make_eval_window(
    scope: &'static str,
    model: Option<String>,
    wl: &boom_core::types::WindowLimit,
    counts: u64,
    tokens: u64,
    costs_micros: u64,
    remaining_secs: u64,
) -> EvalWindow {
    let limit_costs_micros = wl.costs.map(boom_limiter::decimal_to_micros);
    let mut exceeded = false;
    let mut utilization = 0.0f64;
    if let Some(c) = wl.counts {
        if counts >= c {
            exceeded = true;
        }
        if c > 0 {
            utilization = utilization.max(counts as f64 / c as f64);
        }
    }
    if let Some(t) = wl.tokens {
        if tokens >= t {
            exceeded = true;
        }
        if t > 0 {
            utilization = utilization.max(tokens as f64 / t as f64);
        }
    }
    if let Some(cm) = limit_costs_micros {
        if costs_micros >= cm {
            exceeded = true;
        }
        if cm > 0 {
            utilization = utilization.max(costs_micros as f64 / cm as f64);
        }
    }
    EvalWindow {
        scope,
        model,
        window_secs: wl.window_secs,
        counts,
        tokens,
        costs_micros,
        remaining_secs,
        limit_counts: wl.counts,
        limit_tokens: wl.tokens,
        limit_costs: wl.costs,
        exceeded,
        utilization,
    }
}

fn eval_plan_windows(
    scope: &'static str,
    limits: &[boom_core::types::WindowLimit],
    rows: &[boom_limiter::WindowUsage],
    now: u64,
) -> Vec<EvalWindow> {
    let merged = merge_window_limits(limits);
    merged
        .iter()
        .map(|wl| match rows.iter().find(|u| u.window_secs == wl.window_secs) {
            Some(u) => make_eval_window(
                scope,
                None,
                wl,
                u.counts,
                u.tokens,
                u.costs_micros,
                u.window_secs.saturating_sub(u.elapsed_secs),
            ),
            None => make_eval_window(
                scope,
                None,
                wl,
                0,
                0,
                0,
                aligned_remaining_secs(wl.window_secs, now),
            ),
        })
        .collect()
}

fn eval_legacy_windows(
    limits: &[boom_core::types::WindowLimit],
    rows: &[boom_limiter::LegacyWindowUsage],
    now: u64,
) -> Vec<EvalWindow> {
    let merged = merge_window_limits(limits);
    if merged.is_empty() {
        return Vec::new();
    }
    let mut models: Vec<&str> = rows.iter().map(|r| r.model.as_str()).collect();
    models.sort_unstable();
    models.dedup();
    if models.is_empty() {
        return merged
            .iter()
            .map(|wl| {
                make_eval_window(
                    "legacy",
                    None,
                    wl,
                    0,
                    0,
                    0,
                    aligned_remaining_secs(wl.window_secs, now),
                )
            })
            .collect();
    }
    let mut out = Vec::new();
    for model in models {
        for wl in &merged {
            let found = rows
                .iter()
                .find(|u| u.model.as_str() == model && u.window_secs == wl.window_secs);
            match found {
                Some(u) => out.push(make_eval_window(
                    "legacy",
                    Some(model.to_string()),
                    wl,
                    u.counts,
                    u.tokens,
                    u.costs_micros,
                    u.window_secs.saturating_sub(u.elapsed_secs),
                )),
                None => out.push(make_eval_window(
                    "legacy",
                    Some(model.to_string()),
                    wl,
                    0,
                    0,
                    0,
                    aligned_remaining_secs(wl.window_secs, now),
                )),
            }
        }
    }
    out
}

fn budget_spend_for_key(
    r: &KeyRow,
    cum_db: Option<&boom_limiter::CumulativeDb>,
    now: u64,
) -> (u64, String) {
    match r
        .budget_duration
        .as_deref()
        .and_then(boom_core::types::parse_budget_duration_secs)
    {
        Some(secs) => {
            let micros = cum_db
                .map(|c| c.budget_period_spend_micros(secs, now))
                .unwrap_or(0);
            (
                micros,
                format!(
                    "period({raw})",
                    raw = r.budget_duration.clone().unwrap_or_default()
                ),
            )
        }
        None => (
            cum_db.map(|c| c.display.total_cost_micros).unwrap_or(0),
            "lifetime".to_string(),
        ),
    }
}

fn evaluate_key_limits(
    plan_store: &boom_limiter::PlanStore,
    fallback: &boom_limiter::RateLimitFallback,
    inputs: &LimitEvalInputs,
    r: &KeyRow,
) -> KeyLimitState {
    let key_plan = plan_store.resolve_effective_key_plan(&r.token);
    let team_id = r.team_id.as_deref().filter(|t| !t.is_empty());
    let team_plan = team_id.and_then(|tid| plan_store.resolve_team_plan(tid));

    let mut windows: Vec<EvalWindow> = Vec::new();
    if let Some(kp) = &key_plan {
        let (_, limits, _) = kp.effective_limits();
        let rows = inputs
            .plan_windows
            .get(&r.token)
            .map(|v| v.as_slice())
            .unwrap_or(&[]);
        windows.extend(eval_plan_windows("key_plan", &limits, rows, inputs.now));
    } else {
        let rpm = r.rpm_limit.filter(|v| *v > 0).map(|v| v as u64);
        let tpm = r.tpm_limit.filter(|v| *v > 0).map(|v| v as u64);
        let limits = fallback.legacy_windows(rpm, tpm);
        let rows = inputs
            .legacy_windows
            .get(&r.token)
            .map(|v| v.as_slice())
            .unwrap_or(&[]);
        windows.extend(eval_legacy_windows(&limits, rows, inputs.now));
    }
    if let (Some(tp), Some(tid)) = (&team_plan, team_id) {
        let (_, limits, _) = tp.effective_limits();
        let rows = inputs
            .team_windows
            .get(tid)
            .map(|v| v.as_slice())
            .unwrap_or(&[]);
        windows.extend(eval_plan_windows("team_plan", &limits, rows, inputs.now));
    }

    let window_limited = windows.iter().any(|w| w.exceeded);

    let key_cum = inputs
        .cumulative
        .get(&boom_limiter::QuotaScope::Key {
            key_hash: r.token.clone(),
        });
    let team_cum = team_id.and_then(|tid| {
        inputs
            .cumulative
            .get(&boom_limiter::QuotaScope::Team {
                team_id: tid.to_string(),
            })
    });

    let mut plan_total = PlanTotalEval::default();
    if let Some(kp) = &key_plan {
        let (inp, outp, cost) = key_cum
            .map(|c| {
                (
                    c.display.input_tokens,
                    c.display.output_tokens,
                    c.display.total_cost_micros,
                )
            })
            .unwrap_or((0, 0, 0));
        plan_total.key_tokens = inp.saturating_add(outp);
        plan_total.key_cost_micros = cost;
        plan_total.key_token_limit = kp.total_token_limit;
        plan_total.key_cost_limit = kp.total_cost_limit;
        if let Some(lim) = kp.total_token_limit {
            plan_total.key_token_exceeded = plan_total.key_tokens >= lim;
        }
        if let Some(lim) = kp.total_cost_limit {
            plan_total.key_cost_exceeded = cost >= boom_limiter::decimal_to_micros(lim);
        }
    }
    if let Some(tp) = &team_plan {
        let (inp, outp, cost) = team_cum
            .map(|c| {
                (
                    c.display.input_tokens,
                    c.display.output_tokens,
                    c.display.total_cost_micros,
                )
            })
            .unwrap_or((0, 0, 0));
        plan_total.team_tokens = inp.saturating_add(outp);
        plan_total.team_cost_micros = cost;
        plan_total.team_token_limit = tp.total_token_limit;
        plan_total.team_cost_limit = tp.total_cost_limit;
        if let Some(lim) = tp.total_token_limit {
            plan_total.team_token_exceeded = plan_total.team_tokens >= lim;
        }
        if let Some(lim) = tp.total_cost_limit {
            plan_total.team_cost_exceeded = cost >= boom_limiter::decimal_to_micros(lim);
        }
    }
    plan_total.exceeded = plan_total.key_token_exceeded
        || plan_total.key_cost_exceeded
        || plan_total.team_token_exceeded
        || plan_total.team_cost_exceeded;
    let total_limited = plan_total.exceeded;

    let budget_eligible = key_plan.is_none() && team_plan.is_none();
    let budget_limited = if budget_eligible {
        match r.max_budget.filter(|b| b.is_finite() && *b > 0.0) {
            Some(max) => {
                let budget_micros = (max * 1_000_000.0).round() as i64;
                let (spent_micros, _) = budget_spend_for_key(r, key_cum, inputs.now);
                spent_micros as i64 >= budget_micros
            }
            None => false,
        }
    } else {
        false
    };

    let primary = windows.iter().cloned().max_by(|a, b| {
        a.utilization
            .total_cmp(&b.utilization)
            .then_with(|| a.counts.cmp(&b.counts))
            .then_with(|| a.tokens.cmp(&b.tokens))
            .then_with(|| a.costs_micros.cmp(&b.costs_micros))
            .then_with(|| a.window_secs.cmp(&b.window_secs))
    });

    KeyLimitState {
        windows,
        primary,
        window_limited,
        total_limited,
        budget_limited,
        budget_eligible,
        plan_total,
        team_plan_name: team_plan.as_ref().map(|p| p.name.clone()),
    }
}

fn limited_reasons(
    window_limited: bool,
    total_limited: bool,
    budget_limited: bool,
) -> Vec<&'static str> {
    let mut reasons = Vec::new();
    if window_limited {
        reasons.push("window");
    }
    if total_limited {
        reasons.push("total");
    }
    if budget_limited {
        reasons.push("budget");
    }
    reasons
}

fn micros_to_cost_string(micros: u64) -> String {
    (rust_decimal::Decimal::from(micros) / rust_decimal::Decimal::from(1_000_000u64)).to_string()
}

fn eval_window_json(w: &EvalWindow) -> Value {
    json!({
        "scope": w.scope,
        "model": w.model,
        "window_secs": w.window_secs,
        "counts": w.counts,
        "tokens": w.tokens,
        "cost": micros_to_cost_string(w.costs_micros),
        "limit_counts": w.limit_counts,
        "limit_tokens": w.limit_tokens,
        "limit_cost": w.limit_costs.map(|d| d.to_string()),
        "remaining_secs": w.remaining_secs,
        "exceeded": w.exceeded,
        "utilization": w.utilization,
    })
}

fn plan_total_json(p: &PlanTotalEval) -> Value {
    json!({
        "key_tokens": p.key_tokens,
        "key_token_limit": p.key_token_limit,
        "key_token_exceeded": p.key_token_exceeded,
        "key_cost": micros_to_cost_string(p.key_cost_micros),
        "key_cost_limit": p.key_cost_limit.map(|d| d.to_string()),
        "key_cost_exceeded": p.key_cost_exceeded,
        "team_tokens": p.team_tokens,
        "team_token_limit": p.team_token_limit,
        "team_token_exceeded": p.team_token_exceeded,
        "team_cost": micros_to_cost_string(p.team_cost_micros),
        "team_cost_limit": p.team_cost_limit.map(|d| d.to_string()),
        "team_cost_exceeded": p.team_cost_exceeded,
        "exceeded": p.exceeded,
    })
}

pub async fn list_keys(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Query(query): Query<ListKeysQuery>,
) -> Response {
    let db_pool = match &state.db_pool {
        Some(pool) => pool,
        None => {
            return Json(json!({"error": "Database not available"})).into_response();
        }
    };

    let search_pattern = query
        .search
        .as_deref()
        .map(|s| format!("%{}%", s.replace('%', "\\%").replace('_', "\\_")));

    // Fetch ALL keys from DB (no LIMIT/OFFSET) for global usage sorting.
    let rows: Vec<KeyRow> = if let Some(ref pattern) = search_pattern {
        match qa(
            r#"SELECT token, key_name, key_alias, key_prefix, tag, user_id, team_id, models,
                      blocked, rpm_limit, tpm_limit, max_parallel_requests, max_budget,
                      budget_duration, expires, metadata, created_at
               FROM "boom_verification_token"
               WHERE (key_name ILIKE $1 OR key_alias ILIKE $1 OR user_id ILIKE $1 OR token ILIKE $1)"#,
        )
        .bind(pattern)
        .fetch_all(db_pool)
        .await
        {
            Ok(r) => r,
            Err(e) => {
                tracing::error!("Dashboard list_keys query failed: {}", e);
                return (
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    "Internal error",
                )
                    .into_response();
            }
        }
    } else {
        match qa(
            r#"SELECT token, key_name, key_alias, key_prefix, tag, user_id, team_id, models,
                      blocked, rpm_limit, tpm_limit, max_parallel_requests, max_budget,
                      budget_duration, expires, metadata, created_at
               FROM "boom_verification_token""#,
        )
        .fetch_all(db_pool)
        .await
        {
            Ok(r) => r,
            Err(e) => {
                tracing::error!("Dashboard list_keys query failed: {}", e);
                return (
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    "Internal error",
                )
                    .into_response();
            }
        }
    };

    let _total_before_filter = rows.len() as i64;

    // DB-authoritative quota reads: cumulative (keys + teams), key-plan,
    // legacy per-model and team-plan window rows — batched queries, the same
    // cluster-consistent source the user dashboard reads.
    let inputs = match load_limit_eval_inputs(db_pool, &rows).await {
        Ok(i) => i,
        Err(e) => {
            tracing::error!("Dashboard list_keys quota query failed: {}", e);
            return (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "Internal error",
            )
                .into_response();
        }
    };
    let fallback = state.plan_store.fallback();
    let now_epoch = inputs.now;

    let mut keys: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            let token_prefix = format!("{}...", &r.token[..8.min(r.token.len())]);
            let explicit = state.plan_store.get_plan_name_explicit(&r.token);
            let plan_assignment_kind = match explicit {
                None => "default",
                Some(None) => "no_plan",
                Some(Some(_)) => "plan",
            };
            let plan_name = match &explicit {
                Some(Some(n)) => Some(n.clone()),
                None => state.plan_store.get_default_plan_name(),
                Some(None) => None,
            };

            let eval = evaluate_key_limits(&state.plan_store, &fallback, &inputs, &r);
            let (usage_count, usage_tokens, usage_cost_micros, usage_reset_secs) =
                match &eval.primary {
                    Some(w) => (
                        Some(w.counts),
                        Some(w.tokens),
                        Some(w.costs_micros),
                        w.remaining_secs,
                    ),
                    None => (None, None, None, 0u64),
                };
            let usage_cost = usage_cost_micros.map(|micros| {
                rust_decimal::Decimal::from(micros) / rust_decimal::Decimal::from(1_000_000)
            });

            let key_scope = boom_limiter::QuotaScope::Key {
                key_hash: r.token.clone(),
            };
            let cum_db = inputs.cumulative.get(&key_scope);
            let total_cost_micros = cum_db.map(|c| c.display.total_cost_micros).unwrap_or(0);
            let total_cost = rust_decimal::Decimal::from(total_cost_micros)
                / rust_decimal::Decimal::from(1_000_000);

            let (budget_spend_micros, budget_scope) = budget_spend_for_key(&r, cum_db, now_epoch);
            let budget_period_spend = (rust_decimal::Decimal::from(budget_spend_micros)
                / rust_decimal::Decimal::from(1_000_000))
            .to_string();

            let reasons =
                limited_reasons(eval.window_limited, eval.total_limited, eval.budget_limited);
            let limited_by = if reasons.is_empty() {
                serde_json::Value::Null
            } else {
                json!(reasons.join("+"))
            };

            json!({
                "token_prefix": token_prefix,
                "token_hash": r.token,
                "key_name": r.key_name,
                "key_alias": r.key_alias,
                "key_prefix": r.key_prefix,
                "tag": r.tag,
                "user_id": r.user_id,
                "team_id": r.team_id,
                "models": r.models,
                "spend": total_cost.to_string(),
                "total_cost": total_cost.to_string(),
                "budget_scope": budget_scope,
                "budget_period_spend": budget_period_spend,
                "max_budget": r.max_budget,
                "blocked": r.blocked.unwrap_or(false),
                "rpm_limit": r.rpm_limit,
                "tpm_limit": r.tpm_limit,
                "max_parallel_requests": r.max_parallel_requests,
                "budget_duration": r.budget_duration,
                "expires": r.expires.map(|d| d.to_string()),
                "metadata": r.metadata,
                "created_at": r.created_at.map(|d| d.to_string()),
                "usage_count": usage_count,
                "usage_reset_secs": usage_reset_secs,
                "usage_tokens": usage_tokens,
                "usage_cost": usage_cost.map(|d| d.to_string()),
                "usage_scope": eval.primary.as_ref().map(|w| w.scope),
                "usage_window_secs": eval.primary.as_ref().map(|w| w.window_secs),
                "usage_model": eval.primary.as_ref().and_then(|w| w.model.clone()),
                "usage_utilization": eval.primary.as_ref().map(|w| w.utilization),
                "plan_name": plan_name,
                "plan_assignment_kind": plan_assignment_kind,
                "limited_by": limited_by,
                "limited_reasons": reasons,
            })
        })
        .collect();

    // Sort globally by window usage descending (counts, then tokens, then cost).
    keys.sort_by(|a, b| {
        let u = |v: &Value, k: &str| v.get(k).and_then(|x| x.as_u64()).unwrap_or(0);
        u(b, "usage_count")
            .cmp(&u(a, "usage_count"))
            .then_with(|| u(b, "usage_tokens").cmp(&u(a, "usage_tokens")))
            .then_with(|| {
                let ca = a
                    .get("usage_cost")
                    .and_then(|v| v.as_str())
                    .and_then(|s| s.parse::<rust_decimal::Decimal>().ok())
                    .unwrap_or(rust_decimal::Decimal::ZERO);
                let cb = b
                    .get("usage_cost")
                    .and_then(|v| v.as_str())
                    .and_then(|s| s.parse::<rust_decimal::Decimal>().ok())
                    .unwrap_or(rust_decimal::Decimal::ZERO);
                cb.cmp(&ca)
            })
            .then_with(|| {
                let ha = a.get("token_hash").and_then(|v| v.as_str()).unwrap_or("");
                let hb = b.get("token_hash").and_then(|v| v.as_str()).unwrap_or("");
                ha.cmp(hb)
            })
    });

    let has_reason = |k: &Value, r: &str| {
        k.get("limited_reasons")
            .and_then(|v| v.as_array())
            .map(|arr| arr.iter().any(|x| x.as_str() == Some(r)))
            .unwrap_or(false)
    };
    let now = chrono::Utc::now().naive_utc();
    let mut s_active = 0i64;
    let mut s_blocked = 0i64;
    let mut s_expired = 0i64;
    let mut s_vip = 0i64;
    let mut s_limited_window = 0i64;
    let mut s_limited_total = 0i64;
    let mut s_limited_budget = 0i64;
    let mut spend_sum = rust_decimal::Decimal::ZERO;
    for k in &keys {
        let blocked = k.get("blocked").and_then(|v| v.as_bool()).unwrap_or(false);
        let expired = k
            .get("expires")
            .and_then(|v| v.as_str())
            .and_then(|s| chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S").ok())
            .map(|d| d < now)
            .unwrap_or(false);
        if blocked {
            s_blocked += 1;
        }
        if expired {
            s_expired += 1;
        }
        if !blocked && !expired {
            s_active += 1;
        }
        if k.get("metadata")
            .and_then(|m| m.get("vip"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            s_vip += 1;
        }
        if has_reason(k, "window") {
            s_limited_window += 1;
        }
        if has_reason(k, "total") {
            s_limited_total += 1;
        }
        if has_reason(k, "budget") {
            s_limited_budget += 1;
        }
        if let Some(c) = k
            .get("total_cost")
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse::<rust_decimal::Decimal>().ok())
        {
            spend_sum += c;
        }
    }
    let summary = json!({
        "total": keys.len() as i64,
        "active": s_active,
        "blocked": s_blocked,
        "expired": s_expired,
        "vip": s_vip,
        // Union — a key limited by any dimension counts once.
        "limited_now": keys.iter()
            .filter(|k| k.get("limited_by").and_then(|v| v.as_str()).is_some())
            .count() as i64,
        "limited_by_window": s_limited_window,
        "limited_by_budget": s_limited_budget,
        "limited_by_total": s_limited_total,
        "spend_sum": spend_sum.to_string(),
    });

    // Filter VIP-only if requested.
    if query.vip_only.as_deref() == Some("true") || query.vip_only.as_deref() == Some("1") {
        keys.retain(|k| {
            k.get("metadata")
                .and_then(|m| m.get("vip"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
        });
    }

    // Filter by plan assignment. Three sentinels + name match:
    //   - "unassigned" → no DB row (follows default_plan at runtime)
    //   - "no_plan"    → explicit row with plan_name IS NULL
    //   - "none"       → legacy alias for "unassigned"
    //   - any other    → keys whose effective plan_name matches exactly
    if let Some(ref plan_filter) = query.plan {
        match plan_filter.as_str() {
            "unassigned" | "none" => keys.retain(|k| {
                k.get("plan_assignment_kind").and_then(|v| v.as_str()) == Some("default")
            }),
            "no_plan" => keys.retain(|k| {
                k.get("plan_assignment_kind").and_then(|v| v.as_str()) == Some("no_plan")
            }),
            name => keys.retain(|k| k.get("plan_name").and_then(|v| v.as_str()) == Some(name)),
        }
    }

    let filtered_total = keys.len() as i64;

    // In-memory pagination.
    let (page, per_page) = normalize_pagination(query.page, query.per_page);
    let offset = ((page - 1) * per_page) as usize;
    let page_keys: Vec<Value> = keys
        .into_iter()
        .skip(offset)
        .take(per_page as usize)
        .collect();

    Json(json!({
        "keys": page_keys,
        "page": page,
        "per_page": per_page,
        "total": filtered_total,
        "summary": summary,
    }))
    .into_response()
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct CreateKeyRequest {
    pub key_alias: Option<String>,
    /// Legacy display name. Defaults to key_alias if not provided.
    pub key_name: Option<String>,
    /// Optional key prefix shown in the raw key (e.g. `sk-prod-<secret>`).
    /// Must match `[a-zA-Z0-9]{1,8}`; invalid values are rejected with 400.
    pub key_prefix: Option<String>,
    /// Optional user-supplied classification tag. Free text, ≤64 chars.
    /// Not part of the raw key — purely a dashboard/display field.
    pub tag: Option<String>,
    pub user_id: Option<String>,
    pub team_id: Option<String>,
    pub models: Option<Vec<String>>,
    pub max_budget: Option<f64>,
    pub budget_duration: Option<String>,
    pub rpm_limit: Option<i64>,
    pub tpm_limit: Option<i64>,
    /// litellm-compatible per-key in-flight cap. 0 / empty = unlimited.
    /// The gateway enforces min(this, plan.concurrency_limit).
    pub max_parallel_requests: Option<i32>,
    pub expires: Option<String>,
    pub metadata: Option<serde_json::Value>,
    /// Plan assignment for the new key. Three states:
    ///   - field absent (`None`)            → follow default_plan at runtime
    ///   - `null`   (`Some(None)`)          → explicit "no plan" (no default fallback)
    ///   - `"name"` (`Some(Some(name))`)    → assign to plan `name`
    #[serde(default, deserialize_with = "deserialize_some")]
    pub plan_name: Option<Option<String>>,
}

pub async fn create_key(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Json(req): Json<CreateKeyRequest>,
) -> Response {
    let db_pool = match &state.db_pool {
        Some(pool) => pool,
        None => {
            return Json(json!({"error": "Database not available"})).into_response();
        }
    };

    // 0. Validate user-supplied prefix and tag. Reject instead of silently
    //    falling back, so users learn the rule rather than getting mystery
    //    legacy keys.
    if let Some(resp) = validate_prefix_and_tag(&req) {
        return resp;
    }

    // 0a. Reject negative / non-finite numeric limits and malformed durations.
    if let Err(msg) = validate_key_limits(
        req.rpm_limit,
        req.tpm_limit,
        req.max_budget,
        req.max_parallel_requests,
        req.budget_duration.as_deref(),
    ) {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response();
    }

    // 0b. Reject a budget that a governing plan would silently disable.
    if let Some(msg) = budget_plan_conflict(
        &state.plan_store,
        req.max_budget,
        &req.plan_name,
        req.team_id.as_deref(),
    ) {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response();
    }

    // 1. Generate raw key + token hash + optional prefix metadata.
    //    Prefixed keys hash only the secret portion; legacy keys hash the
    //    whole raw_key so old DB rows remain matchable.
    let (raw_key, token_hash, key_prefix) = generate_key_material(req.key_prefix.as_deref());

    // 1b. Validate the requested plan BEFORE the INSERT using the exact same
    //     rules the assignment path applies (plan exists + not type=team).
    //     Delegating to PlanStore prevents this pre-check from drifting out
    //     of sync when assignment-side rules change.
    if let Some(Some(ref plan_name)) = req.plan_name {
        if let Err(msg) = state
            .plan_store
            .validate_plan_for_key(plan_name, &token_hash)
        {
            return (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response();
        }
    }

    // 1c. Check key_alias dedup (if provided).
    if let Some(ref alias) = req.key_alias {
        let exists: bool = qs(
            r#"SELECT EXISTS(SELECT 1 FROM "boom_verification_token" WHERE key_alias = $1)"#,
        )
        .bind(alias)
        .fetch_one(db_pool)
        .await
        .unwrap_or(false);

        if exists {
            return (
                axum::http::StatusCode::CONFLICT,
                Json(json!({ "error": format!("key_alias '{}' already exists", alias) })),
            )
                .into_response();
        }
    }

    // 2. Parse optional expires.
    let expires: Option<NaiveDateTime> = req
        .expires
        .as_deref()
        .and_then(|s| NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S").ok());
    let mut models_list: Vec<String> = req.models.unwrap_or_default();
    if models_list.iter().any(|m| m == "all-team-models") {
        models_list = vec!["all-team-models".to_string()];
    }

    // 3. INSERT into DB. (key_name defaults to key_alias)
    let key_name = req.key_name.or(req.key_alias.clone());
    let result = q(
        r#"INSERT INTO "boom_verification_token"
           (token, key_name, key_alias, key_prefix, tag, user_id, team_id, models, spend, blocked,
            rpm_limit, tpm_limit, max_parallel_requests, max_budget, budget_duration, expires,
            metadata, created_at, updated_at)
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 0.0, false, $9, $10, $11, $12, $13, $14, $15, NOW(), NOW())"#,
    )
    .bind(&token_hash)
    .bind(&key_name)
    .bind(&req.key_alias)
    .bind(&key_prefix)
    .bind(&req.tag)
    .bind(&req.user_id)
    .bind(&req.team_id)
    .bind(&models_list)
    .bind(req.rpm_limit)
    .bind(req.tpm_limit)
    .bind(req.max_parallel_requests)
    .bind(req.max_budget)
    .bind(&req.budget_duration)
    .bind(expires)
    .bind(req.metadata.as_ref().unwrap_or(&serde_json::json!({})))
    .execute(db_pool)
    .await;

    if let Err(e) = result {
        tracing::error!("Dashboard create_key insert failed: {}", e);
        return (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "Internal error" })),
        )
            .into_response();
    }

    // 4. Plan assignment (3 states — see CreateKeyRequest::plan_name).
    //    - None            → no row written (runtime follows default_plan)
    //    - Some(None)      → row with plan_name IS NULL (no default fallback)
    //    - Some(Some(name))→ row with plan_name = name
    //    Skip DB write when the explicit assignment is the same as default_plan:
    //    no row needed; default fallback already yields the right plan at runtime.
    //
    //    The token row is already committed at this point. Any assignment
    //    failure (e.g. the plan was deleted between validation and here, or a
    //    DB error) must NOT be left as a warning: roll the token back so we
    //    never hand out a key without the requested rate-limiting plan.
    match req.plan_name {
        None => {}
        Some(None) => {
            if let Err(e) = state
                .plan_store
                .assign_key_no_plan_db(db_pool, &token_hash)
                .await
            {
                tracing::error!("'No plan' assignment failed, rolling back key: {}", e);
                let rolled_back = rollback_inserted_key(db_pool, &token_hash).await;
                let msg = if rolled_back {
                    format!(
                        "Key creation failed: could not persist 'no plan' assignment: {}",
                        e
                    )
                } else {
                    format!(
                        "Key creation failed: could not persist 'no plan' assignment: {}; \
                         rollback failed, orphan token '{}' must be deleted manually",
                        e, token_hash
                    )
                };
                let mut body = json!({ "error": msg });
                if !rolled_back {
                    body["rollback_failed"] = json!(true);
                }
                return (StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response();
            }
        }
        Some(Some(ref plan_name)) => {
            let is_default =
                state.plan_store.get_default_plan_name().as_deref() == Some(plan_name.as_str());
            let result = if is_default {
                state.plan_store.assign_key(&token_hash, plan_name)
            } else {
                state
                    .plan_store
                    .assign_key_db(db_pool, &token_hash, plan_name)
                    .await
            };
            if let Err(e) = result {
                tracing::error!(
                    plan = %plan_name,
                    "Plan assignment failed, rolling back key: {}",
                    e
                );
                let rolled_back = rollback_inserted_key(db_pool, &token_hash).await;
                let msg = if rolled_back {
                    format!(
                        "Key creation failed: could not assign plan '{}': {}",
                        plan_name, e
                    )
                } else {
                    format!(
                        "Key creation failed: could not assign plan '{}': {}; \
                         rollback failed, orphan token '{}' must be deleted manually",
                        plan_name, e, token_hash
                    )
                };
                let mut body = json!({ "error": msg });
                if !rolled_back {
                    body["rollback_failed"] = json!(true);
                }
                return (StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response();
            }
        }
    }

    // 5. Return the raw key (only shown once).
    Json(json!({
        "key": raw_key,
        "token_hash": token_hash,
        "key_alias": req.key_alias,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub struct UpdateKeyRequest {
    pub key_name: Option<String>,
    pub key_alias: Option<String>,
    pub user_id: Option<String>,
    /// Team reassignment. Some("team_id") moves the key to that team;
    /// Some("") (empty string) removes the key from its team (sets NULL).
    /// None leaves the team_id untouched.
    pub team_id: Option<String>,
    pub models: Option<Vec<String>>,
    pub max_budget: Option<f64>,
    pub budget_duration: Option<String>,
    pub rpm_limit: Option<i64>,
    pub tpm_limit: Option<i64>,
    /// Per-key in-flight cap override. null keeps the current value
    /// (COALESCE semantics, same as rpm/tpm).
    pub max_parallel_requests: Option<i32>,
    /// Optional user-supplied classification tag (≤64 chars). Empty string
    /// clears the tag; null leaves it untouched (COALESCE semantics).
    pub tag: Option<String>,
    pub expires: Option<String>,
    pub metadata: Option<serde_json::Value>,
}

pub async fn update_key(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Path(token_hash): Path<String>,
    Json(req): Json<UpdateKeyRequest>,
) -> Response {
    let db_pool = match &state.db_pool {
        Some(pool) => pool,
        None => {
            return Json(json!({"error": "Database not available"})).into_response();
        }
    };

    // Check key_alias uniqueness if provided.
    if let Some(ref alias) = req.key_alias {
        if !alias.is_empty() {
            let exists: bool = qs(
                r#"SELECT EXISTS(SELECT 1 FROM "boom_verification_token" WHERE key_alias = $1 AND token != $2)"#,
            )
            .bind(alias)
            .bind(&token_hash)
            .fetch_one(db_pool)
            .await
            .unwrap_or(false);

            if exists {
                return (
                    axum::http::StatusCode::CONFLICT,
                    format!("key_alias '{}' already exists", alias),
                )
                    .into_response();
            }
        }
    }

    // Validate tag length if provided. Empty string is allowed (clears tag);
    // null skips the update entirely.
    if let Some(ref tag) = req.tag {
        if tag.chars().count() > MAX_TAG_LEN {
            return (
                axum::http::StatusCode::BAD_REQUEST,
                format!("Invalid tag: length must be <= {} chars", MAX_TAG_LEN),
            )
                .into_response();
        }
    }

    // Reject negative / non-finite numeric limits and malformed durations
    // (same rule as create).
    if let Err(msg) = validate_key_limits(
        req.rpm_limit,
        req.tpm_limit,
        req.max_budget,
        req.max_parallel_requests,
        req.budget_duration.as_deref(),
    ) {
        return (StatusCode::BAD_REQUEST, msg).into_response();
    }

    // Same budget/plan exclusivity as create, resolved against the key's
    // EFFECTIVE config: an update may set a budget on a key that a plan (or
    // its new team) already governs. COALESCE semantics mean req.max_budget
    // None can still leave a stored budget in force — resolve the row's
    // current values first (the UPDATE body is built below from req + row).
    {
        // Only police edits that TOUCH the conflict axes — a pre-existing
        // dead-config key must still be renamable/unblockable (the runtime
        // warn covers it); rejecting every edit would lock legacy keys.
        let budget_touched = req.max_budget.is_some_and(|b| b > 0.0);
        let team_touched = req.team_id.as_deref().is_some_and(|t| !t.is_empty());
        if !budget_touched && !team_touched {
            {} // fall through: unrelated-field edits pass
        } else {
            let effective_budget = req
                .max_budget
                .or(state_key_budget(db_pool, &token_hash).await);
            let effective_team = match req.team_id.as_deref() {
                // Some("") clears the team — no team layer for the conflict check.
                Some("") => None,
                // Some(team) reassigns; None keeps the stored value.
                Some(_) => req.team_id.clone(),
                None => state_key_team(db_pool, &token_hash).await,
            };
            let explicit_3state = state.plan_store.get_plan_name_explicit(&token_hash);
            if let Some(msg) = budget_plan_conflict(
                &state.plan_store,
                effective_budget,
                &explicit_3state,
                effective_team.as_deref(),
            ) {
                return (StatusCode::BAD_REQUEST, msg).into_response();
            }
        }
    }

    let models_list: Option<Vec<String>> = req.models.as_ref().map(|v| {
        if v.iter().any(|m| m == "all-team-models") {
            vec!["all-team-models".to_string()]
        } else {
            v.clone()
        }
    });

    // Team reassignment: Some("") → NULL (remove from team), Some(id) → id
    // (must exist in boom_team_table), None → leave untouched. We bind the
    // validated Option<&str> separately so SQL `COALESCE($N, team_id)` keeps
    // the old value when client omitted the field.
    let team_id_resolved: Option<&str> = req.team_id.as_deref();
    if let Some(id) = team_id_resolved {
        if !id.is_empty() {
            let exists: bool = qs(
                r#"SELECT EXISTS(SELECT 1 FROM boom_team_table WHERE team_id = $1)"#,
            )
            .bind(id)
            .fetch_one(db_pool)
            .await
            .unwrap_or(false);
            if !exists {
                return (
                    axum::http::StatusCode::BAD_REQUEST,
                    format!("Team '{}' not found", id),
                )
                    .into_response();
            }
        }
    }

    let expires: Option<NaiveDateTime> = req
        .expires
        .as_deref()
        .and_then(|s| NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S").ok());

    let result = q(
        r#"UPDATE "boom_verification_token"
           SET key_name = COALESCE($2, key_name),
               key_alias = COALESCE($3, key_alias),
               user_id = COALESCE($4, user_id),
               team_id = CASE WHEN $5::text IS NULL THEN team_id
                              WHEN $5::text = '' THEN NULL
                              ELSE $5::text END,
               models = COALESCE($6, models),
               max_budget = COALESCE($7, max_budget),
               budget_duration = COALESCE($8, budget_duration),
               rpm_limit = COALESCE($9, rpm_limit),
               tpm_limit = COALESCE($10, tpm_limit),
               max_parallel_requests = COALESCE($11, max_parallel_requests),
               tag = COALESCE($12, tag),
               expires = COALESCE($13, expires),
               metadata = COALESCE($14, metadata),
               updated_at = NOW()
           WHERE token = $1"#,
    )
    .bind(&token_hash)
    .bind(&req.key_name)
    .bind(&req.key_alias)
    .bind(&req.user_id)
    .bind(team_id_resolved)
    .bind(&models_list)
    .bind(req.max_budget)
    .bind(&req.budget_duration)
    .bind(req.rpm_limit)
    .bind(req.tpm_limit)
    .bind(req.max_parallel_requests)
    .bind(&req.tag)
    .bind(expires)
    .bind(&req.metadata)
    .execute(db_pool)
    .await;

    match result {
        Ok(r) if r.rows_affected() > 0 => {
            let _ = state
                .admin_tx
                .send(crate::state::AdminCommand::InvalidateAuthCache {
                    token_hashes: vec![token_hash.clone()],
                })
                .await;
            // Cross-instance: peers drop their auth caches on the next
            // revision poll (≤5s); the 60s TTL remains the backstop.
            boom_state::revision::bump_best_effort(db_pool, boom_state::revision::CATEGORY_AUTH)
                .await;
            Json(json!({"ok": true})).into_response()
        }
        Ok(_) => (axum::http::StatusCode::NOT_FOUND, "Key not found").into_response(),
        Err(e) => {
            tracing::error!("Dashboard update_key failed: {}", e);
            (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "Internal error",
            )
                .into_response()
        }
    }
}

pub async fn block_key(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Path(token_hash): Path<String>,
) -> Response {
    let db_pool = match &state.db_pool {
        Some(pool) => pool,
        None => {
            return Json(json!({"error": "Database not available"})).into_response();
        }
    };

    let result = q(
        r#"UPDATE "boom_verification_token" SET blocked = true, updated_at = NOW() WHERE token = $1"#,
    )
    .bind(&token_hash)
    .execute(db_pool)
    .await;

    match result {
        Ok(r) if r.rows_affected() > 0 => {
            let _ = state
                .admin_tx
                .send(crate::state::AdminCommand::InvalidateAuthCache {
                    token_hashes: vec![token_hash.clone()],
                })
                .await;
            // Cross-instance: peers drop their auth caches on the next
            // revision poll (≤5s); the 60s TTL remains the backstop.
            boom_state::revision::bump_best_effort(db_pool, boom_state::revision::CATEGORY_AUTH)
                .await;
            Json(json!({"ok": true})).into_response()
        }
        Ok(_) => (axum::http::StatusCode::NOT_FOUND, "Key not found").into_response(),
        Err(e) => {
            tracing::error!("Dashboard block_key failed: {}", e);
            (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "Internal error",
            )
                .into_response()
        }
    }
}

pub async fn unblock_key(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Path(token_hash): Path<String>,
) -> Response {
    let db_pool = match &state.db_pool {
        Some(pool) => pool,
        None => {
            return Json(json!({"error": "Database not available"})).into_response();
        }
    };

    let result = q(
        r#"UPDATE "boom_verification_token" SET blocked = false, updated_at = NOW() WHERE token = $1"#,
    )
    .bind(&token_hash)
    .execute(db_pool)
    .await;

    match result {
        Ok(r) if r.rows_affected() > 0 => {
            let _ = state
                .admin_tx
                .send(crate::state::AdminCommand::InvalidateAuthCache {
                    token_hashes: vec![token_hash.clone()],
                })
                .await;
            // Cross-instance: peers drop their auth caches on the next
            // revision poll (≤5s); the 60s TTL remains the backstop.
            boom_state::revision::bump_best_effort(db_pool, boom_state::revision::CATEGORY_AUTH)
                .await;
            Json(json!({"ok": true})).into_response()
        }
        Ok(_) => (axum::http::StatusCode::NOT_FOUND, "Key not found").into_response(),
        Err(e) => {
            tracing::error!("Dashboard unblock_key failed: {}", e);
            (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "Internal error",
            )
                .into_response()
        }
    }
}

/// Hard-delete a key and every trace of it across the gateway's tables.
///
/// Order matters: clear rate-limit state and plan assignment BEFORE the
/// token row, so a concurrent request that resolves the identity doesn't
/// race against an in-flight limiter check and leave orphan counters. The
/// cleanup helpers are owned by boom-limiter (`SlidingWindowLimiter` and
/// `PlanStore`); `boom_verification_token` is the litellm-compatible row
/// we already write to in `block_key` / `unblock_key`.
///
/// Cleanup failures are logged as warnings, not returned as errors — the
/// user's intent is "delete this key", and a stale counter or dangling
/// plan assignment is harmless once the token row is gone (no future
/// request can resolve to a deleted token).
pub async fn delete_key(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Path(token_hash): Path<String>,
) -> Response {
    let db_pool = match &state.db_pool {
        Some(pool) => pool,
        None => {
            return Json(json!({"error": "Database not available"})).into_response();
        }
    };

    if let Err(e) = state.limiter.clear_key_all(db_pool, &token_hash).await {
        tracing::warn!(error = %e, "delete_key: clear_key_all failed (continuing)");
    }
    if let Err(e) = state.plan_store.unassign_key_db(db_pool, &token_hash).await {
        tracing::warn!(error = %e, "delete_key: unassign_key_db failed (continuing)");
    }

    let result = q(r#"DELETE FROM "boom_verification_token" WHERE token = $1"#)
        .bind(&token_hash)
        .execute(db_pool)
        .await;

    match result {
        Ok(r) if r.rows_affected() > 0 => {
            let _ = state
                .admin_tx
                .send(crate::state::AdminCommand::InvalidateAuthCache {
                    token_hashes: vec![token_hash.clone()],
                })
                .await;
            // Cross-instance: peers drop their auth caches on the next
            // revision poll (≤5s); the 60s TTL remains the backstop.
            boom_state::revision::bump_best_effort(db_pool, boom_state::revision::CATEGORY_AUTH)
                .await;
            Json(json!({"ok": true})).into_response()
        }
        Ok(_) => (axum::http::StatusCode::NOT_FOUND, "Key not found").into_response(),
        Err(e) => {
            tracing::error!("Dashboard delete_key failed: {}", e);
            (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "Internal error",
            )
                .into_response()
        }
    }
}

// ═══════════════════════════════════════════════════════════
// Assignment management
// ═══════════════════════════════════════════════════════════

#[derive(Debug, Deserialize, Default)]
pub struct AssignmentsQuery {
    pub page: Option<usize>,
    pub page_size: Option<usize>,
}

pub async fn list_assignments(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Query(params): Query<AssignmentsQuery>,
) -> Json<Value> {
    let assignments = state.plan_store.list_assignments();
    let total = assignments.len();
    let page = params.page.unwrap_or(1).max(1);
    let page_size = params.page_size.unwrap_or(20).clamp(1, 200);
    let offset = (page - 1) * page_size;

    if offset >= assignments.len() {
        return Json(json!({
            "assignments": [],
            "total": total,
            "page": page,
            "page_size": page_size,
        }));
    }

    // Only lookup aliases for the current page slice.
    let page_slice = &assignments[offset..assignments.len().min(offset + page_size)];
    let hashes: Vec<&str> = page_slice.iter().map(|(h, _)| h.as_str()).collect();
    let alias_map = state.auth.lookup_key_aliases(&hashes).await;

    let result: Vec<Value> = page_slice
        .iter()
        .map(|(key_hash, plan_name)| {
            let key_alias = alias_map.get(key_hash).and_then(|a| a.clone());
            let token_prefix = format!("{}...", &key_hash[..8.min(key_hash.len())]);
            json!({
                "key_hash": key_hash,
                "plan_name": plan_name,
                "key_alias": key_alias,
                "token_prefix": token_prefix,
            })
        })
        .collect();

    Json(json!({
        "assignments": result,
        "total": total,
        "page": page,
        "page_size": page_size,
    }))
}

#[derive(Debug, Deserialize)]
pub struct AssignRequest {
    pub key_hash: String,
    /// Three states (same semantics as CreateKeyRequest::plan_name):
    ///   - field absent (`None`)            → no-op (preserved for legacy callers that always send a string)
    ///   - `null`   (`Some(None)`)          → explicit "no plan" (no default fallback)
    ///   - `"name"` (`Some(Some(name))`)    → assign to plan `name`
    #[serde(default, deserialize_with = "deserialize_some")]
    pub plan_name: Option<Option<String>>,
}

pub async fn assign_key(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Json(req): Json<AssignRequest>,
) -> Response {
    // Assigning a plan to a budgeted key creates the dead-config combo the
    // create/update paths reject — same rule here.
    if let (Some(db_pool), Some(Some(_))) = (&state.db_pool, &req.plan_name) {
        let budget = state_key_budget(db_pool, &req.key_hash).await;
        let team = state_key_team(db_pool, &req.key_hash).await;
        if let Some(msg) =
            budget_plan_conflict(&state.plan_store, budget, &req.plan_name, team.as_deref())
        {
            return (axum::http::StatusCode::BAD_REQUEST, msg).into_response();
        }
    }

    // For backward compat: callers that send a non-null plan_name route to
    // assign_key_db. Sending null routes to assign_key_no_plan_db. Sending
    // the field absent is a no-op (legacy callers always include it).
    match req.plan_name {
        Some(None) => {
            if let Some(ref pool) = state.db_pool {
                match state
                    .plan_store
                    .assign_key_no_plan_db(pool, &req.key_hash)
                    .await
                {
                    Ok(()) => Json(json!({"ok": true})).into_response(),
                    Err(e) => (axum::http::StatusCode::BAD_REQUEST, e).into_response(),
                }
            } else {
                state.plan_store.assign_key_no_plan(&req.key_hash);
                Json(json!({"ok": true})).into_response()
            }
        }
        Some(Some(ref name)) => {
            if let Some(ref pool) = state.db_pool {
                match state
                    .plan_store
                    .assign_key_db(pool, &req.key_hash, name)
                    .await
                {
                    Ok(()) => Json(json!({"ok": true})).into_response(),
                    Err(e) => (axum::http::StatusCode::BAD_REQUEST, e).into_response(),
                }
            } else {
                match state.plan_store.assign_key(&req.key_hash, name) {
                    Ok(()) => Json(json!({"ok": true})).into_response(),
                    Err(e) => (axum::http::StatusCode::BAD_REQUEST, e).into_response(),
                }
            }
        }
        None => (
            axum::http::StatusCode::BAD_REQUEST,
            "plan_name is required (send null for explicit no-plan)",
        )
            .into_response(),
    }
}

pub async fn unassign_key(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Path(key_hash): Path<String>,
) -> Json<Value> {
    let removed = if let Some(ref pool) = state.db_pool {
        match state.plan_store.unassign_key_db(pool, &key_hash).await {
            Ok(r) => r,
            Err(e) => {
                tracing::error!("Failed to delete assignment from DB: {}", e);
                false
            }
        }
    } else {
        state.plan_store.unassign_key(&key_hash)
    };

    Json(json!({"ok": removed}))
}

#[derive(Debug, Deserialize)]
pub struct AssignTeamRequest {
    pub team_id: String,
    pub plan_name: String,
}

/// Reject assigning a team plan when member keys carry a live budget — the
/// fallback-only policy would silently disable every one of them (same rule
/// as the per-key paths, applied at the team layer).
async fn team_has_budgeted_members(db_pool: &boom_db::DbPool, team_id: &str) -> i64 {
    qs::<i64>(
        r#"SELECT COUNT(*) FROM "boom_verification_token"
            WHERE team_id = $1 AND max_budget IS NOT NULL AND max_budget > 0"#,
    )
    .bind(team_id)
    .fetch_one(db_pool)
    .await
    .unwrap_or(0)
}

pub async fn assign_team_plan(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Json(req): Json<AssignTeamRequest>,
) -> Response {
    // Team-plan assignment governs every member key at once — a member with
    // its own budget would become dead config in bulk (per-key paths reject
    // the same combo individually).
    if let Some(ref pool) = state.db_pool {
        let budgeted = team_has_budgeted_members(pool, &req.team_id).await;
        if budgeted > 0 {
            return (
                axum::http::StatusCode::BAD_REQUEST,
                format!(
                    "team '{}' has {} member key(s) with max_budget set; the fallback-only \
                     policy would silently ignore those budgets under a team plan. \
                     Clear the member budgets or move the caps into the plan.",
                    req.team_id, budgeted
                ),
            )
                .into_response();
        }
    }
    if let Some(ref pool) = state.db_pool {
        match state
            .plan_store
            .assign_team_db(pool, &req.team_id, &req.plan_name)
            .await
        {
            Ok(()) => Json(json!({"ok": true})).into_response(),
            Err(e) => (axum::http::StatusCode::BAD_REQUEST, e).into_response(),
        }
    } else {
        match state.plan_store.assign_team(&req.team_id, &req.plan_name) {
            Ok(()) => Json(json!({"ok": true})).into_response(),
            Err(e) => (axum::http::StatusCode::BAD_REQUEST, e).into_response(),
        }
    }
}

pub async fn unassign_team_plan(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Path(team_id): Path<String>,
) -> Response {
    let removed = if let Some(ref pool) = state.db_pool {
        match state.plan_store.unassign_team_db(pool, &team_id).await {
            Ok(r) => r,
            Err(e) => {
                tracing::error!("Failed to delete team assignment from DB: {}", e);
                return (
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    format!("unassign_team_db failed: {e}"),
                )
                    .into_response();
            }
        }
    } else {
        state.plan_store.unassign_team(&team_id)
    };

    Json(json!({"ok": removed})).into_response()
}

// ═══════════════════════════════════════════════════════════
// Usage query
// ═══════════════════════════════════════════════════════════

pub async fn get_key_usage(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Path(key_hash): Path<String>,
) -> Json<Value> {
    // Cluster-wide DB truth (≤ one quota_sync interval stale); falls back to
    // empty windows when no DB is configured or the query fails.
    let db_windows = match &state.db_pool {
        Some(pool) => boom_limiter::peek_key_windows_db(pool, &key_hash)
            .await
            .unwrap_or_else(|e| {
                tracing::error!("Dashboard get_key_usage query failed: {}", e);
                Vec::new()
            }),
        None => Vec::new(),
    };
    let windows: Vec<Value> = db_windows
        .into_iter()
        .map(|w| {
            json!({
                "cache_key": w.cache_key,
                "count": w.counts,
                "window_secs": w.window_secs,
                "elapsed_secs": w.elapsed_secs,
            })
        })
        .collect();

    let concurrency = state.plan_store.get_concurrency(&key_hash);

    Json(json!({
        "key_hash": key_hash,
        "concurrency": concurrency,
        "windows": windows,
    }))
}

// ═══════════════════════════════════════════════════════════
// Batch key creation
// ═══════════════════════════════════════════════════════════

pub async fn batch_create_keys(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Json(reqs): Json<Vec<CreateKeyRequest>>,
) -> Response {
    let db_pool = match &state.db_pool {
        Some(pool) => pool,
        None => {
            return Json(json!({"error": "Database not available"})).into_response();
        }
    };

    let mut created = Vec::new();
    let mut skipped = Vec::new();

    for req in reqs {
        match insert_single_key(&state, db_pool, req).await {
            CreateOutcome::Created {
                key,
                token_hash,
                key_alias,
            } => {
                created.push(json!({
                    "key": key,
                    "token_hash": token_hash,
                    "key_alias": key_alias,
                }));
            }
            CreateOutcome::Skipped { key_alias, reason } => {
                skipped.push(json!({
                    "key_alias": key_alias,
                    "reason": reason,
                }));
            }
        }
    }

    Json(json!({
        "created": created,
        "skipped": skipped,
        "created_count": created.len(),
        "skipped_count": skipped.len(),
    }))
    .into_response()
}

/// Outcome of inserting one key. Shared by [`batch_create_keys`] and
/// [`import_keys`] so they report identical shapes.
enum CreateOutcome {
    Created {
        key: String,
        token_hash: String,
        key_alias: Option<String>,
    },
    Skipped {
        key_alias: Option<String>,
        reason: &'static str,
    },
}

/// Insert a single key from a [`CreateKeyRequest`]. Encapsulates alias dedup,
/// generation, INSERT, and optional plan assignment so both the JSON-array
/// batch endpoint and the file-import endpoint stay in lockstep.
async fn insert_single_key(
    state: &DashboardState,
    db_pool: &boom_db::DbPool,
    req: CreateKeyRequest,
) -> CreateOutcome {
    // Validate prefix and tag up front so batch/import paths reject bad
    // rows with a precise reason rather than silently degrading.
    if let Some(p) = req.key_prefix.as_ref() {
        if !p.is_empty() && !is_valid_prefix(p) {
            return CreateOutcome::Skipped {
                key_alias: req.key_alias,
                reason: "invalid_prefix",
            };
        }
    }
    if let Some(t) = req.tag.as_ref() {
        if t.chars().count() > MAX_TAG_LEN {
            return CreateOutcome::Skipped {
                key_alias: req.key_alias,
                reason: "invalid_tag",
            };
        }
    }
    if validate_key_limits(
        req.rpm_limit,
        req.tpm_limit,
        req.max_budget,
        req.max_parallel_requests,
        req.budget_duration.as_deref(),
    )
    .is_err()
    {
        return CreateOutcome::Skipped {
            key_alias: req.key_alias,
            reason: "invalid_limits",
        };
    }
    // Budget that a governing plan would silently disable (same rule as the
    // single-create endpoint, reported as a batch skip instead of a 400).
    if budget_plan_conflict(
        &state.plan_store,
        req.max_budget,
        &req.plan_name,
        req.team_id.as_deref(),
    )
    .is_some()
    {
        return CreateOutcome::Skipped {
            key_alias: req.key_alias,
            reason: "budget_plan_conflict",
        };
    }
    // Dedup check on key_alias.
    if let Some(ref alias) = req.key_alias {
        let exists: bool = qs(
            r#"SELECT EXISTS(SELECT 1 FROM "boom_verification_token" WHERE key_alias = $1)"#,
        )
        .bind(alias)
        .fetch_one(db_pool)
        .await
        .unwrap_or(false);

        if exists {
            return CreateOutcome::Skipped {
                key_alias: req.key_alias,
                reason: "duplicate",
            };
        }
    }

    let (raw_key, token_hash, key_prefix) = generate_key_material(req.key_prefix.as_deref());

    // Reject plans that cannot be assigned to a key (missing or type=team)
    // before inserting — same rule the assignment path enforces, via the
    // shared PlanStore validation so the two stay in lockstep.
    if let Some(Some(ref plan_name)) = req.plan_name {
        if state
            .plan_store
            .validate_plan_for_key(plan_name, &token_hash)
            .is_err()
        {
            return CreateOutcome::Skipped {
                key_alias: req.key_alias,
                reason: "invalid_plan",
            };
        }
    }

    let expires: Option<NaiveDateTime> = req
        .expires
        .as_deref()
        .and_then(|s| NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S").ok());

    let mut models_list: Vec<String> = req.models.clone().unwrap_or_default();
    if models_list.iter().any(|m| m == "all-team-models") {
        models_list = vec!["all-team-models".to_string()];
    }
    let key_name = req.key_name.clone().or(req.key_alias.clone());

    let result = q(
        r#"INSERT INTO "boom_verification_token"
           (token, key_name, key_alias, key_prefix, tag, user_id, team_id, models, spend, blocked,
            rpm_limit, tpm_limit, max_parallel_requests, max_budget, budget_duration, expires,
            metadata, created_at, updated_at)
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 0.0, false, $9, $10, $11, $12, $13, $14, $15, NOW(), NOW())"#,
    )
    .bind(&token_hash)
    .bind(&key_name)
    .bind(&req.key_alias)
    .bind(&key_prefix)
    .bind(&req.tag)
    .bind(&req.user_id)
    .bind(&req.team_id)
    .bind(&models_list)
    .bind(req.rpm_limit)
    .bind(req.tpm_limit)
    .bind(req.max_parallel_requests)
    .bind(req.max_budget)
    .bind(&req.budget_duration)
    .bind(expires)
    .bind(req.metadata.as_ref().unwrap_or(&serde_json::json!({})))
    .execute(db_pool)
    .await;

    match result {
        Ok(_) => {
            // Plan assignment — 3 states (see CreateKeyRequest::plan_name).
            // Any failure here must roll the token back: a key without the
            // requested plan would be silently unlimited, and the row was
            // already reported as created otherwise.
            match req.plan_name {
                None => {}
                Some(None) => {
                    if let Err(e) = state
                        .plan_store
                        .assign_key_no_plan_db(db_pool, &token_hash)
                        .await
                    {
                        tracing::error!("'No plan' assignment failed, rolling back key: {}", e);
                        let rolled_back = rollback_inserted_key(db_pool, &token_hash).await;
                        return CreateOutcome::Skipped {
                            key_alias: req.key_alias,
                            reason: if rolled_back {
                                "assignment_failed"
                            } else {
                                "rollback_failed"
                            },
                        };
                    }
                }
                Some(Some(ref plan_name)) => {
                    let is_default = state.plan_store.get_default_plan_name().as_deref()
                        == Some(plan_name.as_str());
                    let result = if is_default {
                        state.plan_store.assign_key(&token_hash, plan_name)
                    } else {
                        state
                            .plan_store
                            .assign_key_db(db_pool, &token_hash, plan_name)
                            .await
                    };
                    if let Err(e) = result {
                        tracing::error!(
                            plan = %plan_name,
                            "Plan assignment failed, rolling back key: {}",
                            e
                        );
                        let rolled_back = rollback_inserted_key(db_pool, &token_hash).await;
                        return CreateOutcome::Skipped {
                            key_alias: req.key_alias,
                            reason: if rolled_back {
                                "assignment_failed"
                            } else {
                                "rollback_failed"
                            },
                        };
                    }
                }
            }
            CreateOutcome::Created {
                key: raw_key,
                token_hash,
                key_alias: req.key_alias,
            }
        }
        Err(e) => {
            tracing::error!("Dashboard insert_single_key failed: {}", e);
            CreateOutcome::Skipped {
                key_alias: req.key_alias,
                reason: "db_error",
            }
        }
    }
}

// ═══════════════════════════════════════════════════════════
// File-based batch import (JSONL or CSV)
// ═══════════════════════════════════════════════════════════

/// `multipart/form-data` field name expected from the dashboard uploader.
const IMPORT_FIELD_NAME: &str = "file";

/// Hard upper bound on a single uploaded file. Guards against accidental
/// giant uploads (an admin pasting a 100MB log file by mistake) OOMing the
/// handler — admin permission is already required, but defense in depth.
/// 1 MiB comfortably covers 10k-line payloads at expected per-row sizes.
const IMPORT_MAX_BYTES: usize = 1024 * 1024;

/// Hard upper bound on parsed rows. Even below the byte cap, a malicious or
/// buggy file with extreme per-line density shouldn't trigger unbounded
/// inserts. 10k rows matches the byte cap at ~100 B/row headroom.
const IMPORT_MAX_ROWS: usize = 10_000;

pub async fn import_keys(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    mut multipart: Multipart,
) -> Response {
    let db_pool = match &state.db_pool {
        Some(pool) => pool,
        None => {
            return Json(json!({"error": "Database not available"})).into_response();
        }
    };

    // 1. Pull the first file field from multipart.
    let mut file_bytes: Option<Vec<u8>> = None;
    let mut file_name: Option<String> = None;
    while let Ok(Some(mut field)) = multipart.next_field().await {
        if field.name() == Some(IMPORT_FIELD_NAME) {
            file_name = field.file_name().map(|s| s.to_string());
            // Cap field size by chunked reads — axum's Multipart has no
            // per-field byte limit by default, so we enforce IMPORT_MAX_BYTES
            // ourselves. Reject early once the limit is crossed.
            let mut buf = Vec::new();
            let mut exceeded = false;
            while let Ok(Some(chunk)) = field.chunk().await {
                if buf.len() + chunk.len() > IMPORT_MAX_BYTES {
                    exceeded = true;
                    break;
                }
                buf.extend_from_slice(&chunk);
            }
            if exceeded {
                return Json(json!({
                    "error": format!(
                        "Upload exceeds the {} byte (1 MiB) limit",
                        IMPORT_MAX_BYTES
                    ),
                }))
                .into_response();
            }
            file_bytes = Some(buf);
            break;
        }
        // Drain any other fields so the connection can be reused.
        let _ = field.bytes().await;
    }
    let (bytes, name) = match (file_bytes, file_name) {
        (Some(b), Some(n)) => (b, n),
        _ => {
            return (
                axum::http::StatusCode::BAD_REQUEST,
                "Missing 'file' field in multipart upload",
            )
                .into_response();
        }
    };

    // 2. Route by extension.
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
    let (parsed_reqs, parse_errors) = match ext.as_deref() {
        Some("jsonl") => parse_jsonl(&bytes),
        Some("csv") => parse_csv(&bytes),
        _ => {
            return (
                axum::http::StatusCode::BAD_REQUEST,
                "Unsupported file extension; use .jsonl or .csv",
            )
                .into_response();
        }
    };

    // 3. Cap parsed row count. Truncate rather than reject so the user can
    //    still see parse_errors for the rows that did come through, with an
    //    explicit flag in the response noting that the rest were dropped.
    let truncated = parsed_reqs.len() > IMPORT_MAX_ROWS;
    let parsed_total = parsed_reqs.len();
    let parsed_reqs = if truncated {
        parsed_reqs
            .into_iter()
            .take(IMPORT_MAX_ROWS)
            .collect::<Vec<_>>()
    } else {
        parsed_reqs
    };

    // 4. Insert each parsed request via the shared helper.
    //
    // The original CreateKeyRequest is cloned so we can hand it to the insert
    // helper (which takes it by value) AND keep a copy to build the download
    // attachment. The download mirrors the upload format with one extra
    // `api_key` column appended, so the user can keep the same file as their
    // roster without re-keying the rest of the fields by hand.
    let mut created = Vec::new();
    let mut created_with_req: Vec<(CreateKeyRequest, String)> = Vec::new();
    let mut skipped = Vec::new();
    for req in parsed_reqs {
        match insert_single_key(&state, db_pool, req.clone()).await {
            CreateOutcome::Created {
                key,
                token_hash,
                key_alias,
            } => {
                created_with_req.push((req, key.clone()));
                created.push(json!({
                    "key": key,
                    "token_hash": token_hash,
                    "key_alias": key_alias,
                }));
            }
            CreateOutcome::Skipped { key_alias, reason } => {
                skipped.push(json!({
                    "key_alias": key_alias,
                    "reason": reason,
                }));
            }
        }
    }

    let download = build_key_download(&name, &created_with_req);

    Json(json!({
        "file_name": name,
        "format": ext,
        "parsed": parsed_total,
        "inserted": created.len(),
        "truncated": truncated,
        "max_rows": IMPORT_MAX_ROWS,
        "parse_errors": parse_errors,
        "created": created,
        "skipped": skipped,
        "created_count": created.len(),
        "skipped_count": skipped.len(),
        "download": download,
    }))
    .into_response()
}

/// Build a same-format download attachment that mirrors the upload and
/// appends an `api_key` column/field for each successfully created key.
///
/// Rows that were skipped or failed to parse are NOT included — they have no
/// key to ship back. The user still sees them in the on-screen tables, but
/// the download is the canonical "what just got created" artifact.
///
/// CSV output keeps the same column order as `CsvKeyRow` (the parse schema)
/// plus a trailing `api_key` column; `models` is rejoined with `|` to round-
/// trip the in-cell separator. JSONL output adds an `api_key` field to each
/// object, preserving the original field set.
fn build_key_download(original_name: &str, created: &[(CreateKeyRequest, String)]) -> Value {
    if created.is_empty() {
        return Value::Null;
    }

    let stem = original_name
        .rsplit_once('.')
        .map(|(s, _)| s)
        .unwrap_or(original_name);
    let ext = original_name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase());
    let (ext, content, mime) = match ext.as_deref() {
        Some("csv") => {
            let mut buf = Vec::new();
            {
                let mut wtr = csv::Writer::from_writer(&mut buf);
                // Header must mirror CsvKeyRow field order, plus api_key.
                let _ = wtr.write_record([
                    "key_alias",
                    "key_name",
                    "key_prefix",
                    "tag",
                    "user_id",
                    "team_id",
                    "models",
                    "rpm_limit",
                    "tpm_limit",
                    "max_parallel_requests",
                    "max_budget",
                    "budget_duration",
                    "expires",
                    "metadata",
                    "plan_name",
                    "api_key",
                ]);
                for (req, key) in created {
                    let _ = wtr.write_record(&[
                        req.key_alias.clone().unwrap_or_default(),
                        req.key_name.clone().unwrap_or_default(),
                        req.key_prefix.clone().unwrap_or_default(),
                        req.tag.clone().unwrap_or_default(),
                        req.user_id.clone().unwrap_or_default(),
                        req.team_id.clone().unwrap_or_default(),
                        req.models.as_ref().map(|v| v.join("|")).unwrap_or_default(),
                        req.rpm_limit.map(|v| v.to_string()).unwrap_or_default(),
                        req.tpm_limit.map(|v| v.to_string()).unwrap_or_default(),
                        req.max_parallel_requests
                            .map(|v| v.to_string())
                            .unwrap_or_default(),
                        req.max_budget.map(|v| v.to_string()).unwrap_or_default(),
                        req.budget_duration.clone().unwrap_or_default(),
                        req.expires.clone().unwrap_or_default(),
                        req.metadata
                            .as_ref()
                            .map(|v| v.to_string())
                            .unwrap_or_default(),
                        req.plan_name
                            .as_ref()
                            .and_then(|inner| inner.as_deref())
                            .unwrap_or_default()
                            .to_string(),
                        key.clone(),
                    ]);
                }
                let _ = wtr.flush();
            }
            (
                "csv".to_string(),
                String::from_utf8_lossy(&buf).to_string(),
                "text/csv",
            )
        }
        _ => {
            // Default to JSONL — covers .jsonl uploads and the unlikely case
            // of an unknown extension (we still want to give the user a file).
            let mut lines = Vec::with_capacity(created.len());
            for (req, key) in created {
                // Serialize the original request, then merge `api_key` in.
                // Round-tripping via Value preserves field order and avoids
                // hand-listing every field here.
                let mut obj = serde_json::to_value(req).unwrap_or_else(|_| json!({}));
                if let Some(map) = obj.as_object_mut() {
                    map.insert("api_key".to_string(), Value::String(key.clone()));
                }
                lines.push(serde_json::to_string(&obj).unwrap_or_default());
            }
            let content = lines.join("\n");
            ("jsonl".to_string(), content, "application/x-ndjson")
        }
    };

    json!({
        "filename": format!("{}-with-keys.{}", stem, ext),
        "content": content,
        "mime": mime,
        "rows": created.len(),
    })
}

/// Parse a JSONL file into requests plus per-line errors.
///
/// Each non-empty line is one JSON object matching `CreateKeyRequest`.
/// Blank lines are skipped silently. Lines that fail JSON parsing or fail
/// required-field checks (`key_alias` is the only soft-required field,
/// since blank alias rows would otherwise be unidentifiable in the UI)
/// are reported with 1-based line numbers.
fn parse_jsonl(bytes: &[u8]) -> (Vec<CreateKeyRequest>, Vec<Value>) {
    let text = match std::str::from_utf8(bytes) {
        Ok(s) => s,
        Err(_) => {
            return (
                vec![],
                vec![json!({
                    "line": 0,
                    "reason": "file is not valid UTF-8",
                })],
            );
        }
    };

    let mut reqs = Vec::new();
    let mut errors = Vec::new();
    for (idx, raw_line) in text.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match serde_json::from_str::<CreateKeyRequest>(trimmed) {
            Ok(req) => reqs.push(req),
            Err(e) => {
                errors.push(json!({
                    "line": line_no,
                    "reason": format!("invalid JSON: {}", e),
                }));
            }
        }
    }
    (reqs, errors)
}

/// CSV row schema. Fields map 1:1 onto [`CreateKeyRequest`].
///
/// `models` uses `|` (pipe) as in-cell separator so Excel users don't have
/// to fight quoted commas. `metadata` is a single JSON object string.
/// Empty cells become `None`.
#[derive(Debug, Deserialize)]
struct CsvKeyRow {
    key_alias: Option<String>,
    key_name: Option<String>,
    key_prefix: Option<String>,
    tag: Option<String>,
    user_id: Option<String>,
    team_id: Option<String>,
    models: Option<String>,
    rpm_limit: Option<i64>,
    tpm_limit: Option<i64>,
    max_parallel_requests: Option<i32>,
    max_budget: Option<f64>,
    budget_duration: Option<String>,
    expires: Option<String>,
    metadata: Option<String>,
    plan_name: Option<String>,
}

fn parse_csv(bytes: &[u8]) -> (Vec<CreateKeyRequest>, Vec<Value>) {
    let mut rdr = csv::Reader::from_reader(bytes);

    let mut reqs = Vec::new();
    let mut errors = Vec::new();
    for (idx, record) in rdr.deserialize::<CsvKeyRow>().enumerate() {
        let line_no = idx + 2; // 1-based header + 1-based data offset
        let row = match record {
            Ok(r) => r,
            Err(e) => {
                errors.push(json!({
                    "line": line_no,
                    "reason": format!("CSV parse error: {}", e),
                }));
                continue;
            }
        };

        // Split `models` on `|`, dropping empty fragments.
        let models = row
            .models
            .map(|s| {
                s.split('|')
                    .map(|x| x.trim().to_string())
                    .filter(|x| !x.is_empty())
                    .collect::<Vec<_>>()
            })
            .filter(|v| !v.is_empty());

        // Parse `metadata` JSON string → Value. Bad JSON leaves the field as
        // an error rather than silently dropping it.
        let metadata = match row.metadata.as_deref() {
            None => None,
            Some("") => None,
            Some(s) => match serde_json::from_str::<serde_json::Value>(s) {
                Ok(v) => Some(v),
                Err(e) => {
                    errors.push(json!({
                        "line": line_no,
                        "reason": format!("metadata is not valid JSON: {}", e),
                    }));
                    continue;
                }
            },
        };

        reqs.push(CreateKeyRequest {
            key_alias: row.key_alias.filter(|s| !s.is_empty()),
            key_name: row.key_name.filter(|s| !s.is_empty()),
            key_prefix: row.key_prefix.filter(|s| !s.is_empty()),
            tag: row.tag.filter(|s| !s.is_empty()),
            user_id: row.user_id.filter(|s| !s.is_empty()),
            team_id: row.team_id.filter(|s| !s.is_empty()),
            models,
            max_budget: row.max_budget,
            budget_duration: row.budget_duration.filter(|s| !s.is_empty()),
            rpm_limit: row.rpm_limit,
            tpm_limit: row.tpm_limit,
            max_parallel_requests: row.max_parallel_requests,
            expires: row.expires.filter(|s| !s.is_empty()),
            metadata,
            // CSV is a flat-string format — can't carry the three-state
            // Option<Option<String>>. Non-empty string → Some(Some(name));
            // empty/missing → None (use default at runtime). "Explicit no-plan"
            // cannot be expressed in CSV; use JSONL import/export instead.
            plan_name: row.plan_name.filter(|s| !s.is_empty()).map(Some),
        });
    }
    (reqs, errors)
}

// ═══════════════════════════════════════════════════════════
// Model deployment management (DB + memory)
// ═══════════════════════════════════════════════════════════

#[derive(Debug, Deserialize)]
pub struct CreateDeploymentRequest {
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
    #[serde(default = "default_timeout")]
    pub timeout: i64,
    #[serde(default)]
    pub headers: std::collections::HashMap<String, String>,
    #[serde(default, deserialize_with = "deserialize_some")]
    pub request_defaults: Option<serde_json::Map<String, serde_json::Value>>,
    pub temperature: Option<f64>,
    pub max_tokens: Option<i32>,
    #[serde(default = "default_true_val")]
    pub enabled: bool,
    #[serde(default)]
    pub deployment_id: Option<String>,
    /// Max concurrent in-flight requests (flow control, 0 = no limit).
    #[serde(default)]
    pub max_inflight_queue_len: Option<i32>,
    /// Scope for `max_inflight_queue_len`: "per_node" (default) | "cluster".
    #[serde(default)]
    pub inflight_scope: Option<String>,
    /// Max total input context chars across in-flight requests (flow control, 0 = no limit).
    #[serde(default)]
    pub max_context_len: Option<i64>,
    /// Context capability declaration for rollback tiering (tokens, NULL =
    /// not participating). Distinct from max_context_len (flow-control chars).
    #[serde(default)]
    pub max_context_tokens: Option<i64>,
    /// Attach `X-BooM-Client-Type` header to outgoing requests (default false).
    #[serde(default)]
    pub client_type_header: bool,
    /// When true, this deployment also serves as catch-all for unmatched model names.
    #[serde(default)]
    pub serve_not_match: bool,
    /// Cost metadata (input/cached/output cost per million tokens).
    #[serde(default)]
    pub model_info: Option<serde_json::Value>,
    /// Model-level visibility (`boom_model_config`): "normal" (default) |
    /// "public" | "private". Sent by the create form's visibility
    /// selector; persists ONLY when non-normal — absent/normal keeps the
    /// "no config row = default" contract for existing models (RB-010
    /// fix 2026-12-15: the field used to be silently dropped by serde,
    /// so a model created as private was actually Normal — the stage2
    /// permission gate could never fire).
    #[serde(default)]
    pub visibility: Option<String>,
    /// Team ACL — meaningful (and required) only for
    /// visibility="private".
    #[serde(default)]
    pub allowed_teams: Option<Vec<String>>,
}

/// One row-level update in a batch commit. The deployment fields arrive
/// flattened alongside `id` (target row) and `base_updated_at` — the
/// `updated_at` value the editor captured when it loaded the row, used as
/// the optimistic-lock baseline.
#[derive(serde::Deserialize)]
pub struct BatchDeploymentUpdate {
    pub id: uuid::Uuid,
    pub base_updated_at: Option<String>,
    #[serde(flatten)]
    pub req: CreateDeploymentRequest,
}

/// One row-level delete in a batch commit, with its optimistic-lock baseline.
#[derive(serde::Deserialize)]
pub struct BatchDeploymentDelete {
    pub id: uuid::Uuid,
    pub base_updated_at: Option<String>,
}

/// Body of `POST /dashboard/api/admin/models/batch-commit` — the two-phase
/// (draft → atomic commit) editor's submit payload. All three lists are
/// applied in ONE transaction: either the whole page of edits lands or
/// nothing does (e.g. moving a deployment from model A to B can never
/// half-apply).
#[derive(serde::Deserialize)]
pub struct BatchCommitRequest {
    #[serde(default)]
    pub updates: Vec<BatchDeploymentUpdate>,
    #[serde(default)]
    pub creates: Vec<CreateDeploymentRequest>,
    #[serde(default)]
    pub deletes: Vec<BatchDeploymentDelete>,
}

fn default_timeout() -> i64 {
    1200
}
fn default_true_val() -> bool {
    true
}

pub async fn list_models(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
) -> Response {
    let db_pool = match &state.db_pool {
        Some(pool) => pool,
        None => {
            return Json(json!({"error": "Database not available"})).into_response();
        }
    };

    let rows = match boom_routing::DeploymentStore::list_all_db(db_pool).await {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("Dashboard list_models query failed: {}", e);
            return Json(json!({"error": "Internal error"})).into_response();
        }
    };

    // Model-level config (visibility ACL / quota ratio / cost template
    // binding) — one authoritative row per model in boom_model_config; the
    // per-deployment columns are frozen defaults and no longer returned.
    let model_configs = match boom_routing::list_model_configs_db(db_pool).await {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("Dashboard list_models model_configs query failed: {}", e);
            return Json(json!({"error": "Internal error"})).into_response();
        }
    };

    let models: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            // Cost rate lives in the DeploymentStore's in-memory cost_rates
            // map (seeded from config, not the DB table). Convert per-token
            // Decimal → per-million Decimal for display; the front-end shows
            // "input / cached / output" per 1M tokens.
            let rate = state.deployment_store.get_cost_rate(&r.model_name);
            let one_million = rust_decimal::Decimal::from(1_000_000);
            let per_million = |v: rust_decimal::Decimal| -> String {
                if v.is_zero() {
                    "0".to_string()
                } else {
                    (v * one_million).to_string()
                }
            };
            let mut v = json!({
                "id": r.id,
                "model_name": r.model_name,
                "litellm_model": r.litellm_model,
                "api_key": r.api_key,
                "api_key_env": r.api_key_env.unwrap_or(false),
                "api_base": r.api_base,
                "api_version": r.api_version,
                "aws_region_name": r.aws_region_name,
                "aws_access_key_id": r.aws_access_key_id,
                "aws_secret_access_key": r.aws_secret_access_key,
                "rpm": r.rpm,
                "tpm": r.tpm,
                "timeout": r.timeout,
                "headers": r.headers,
                "request_defaults": r.request_defaults,
                "temperature": r.temperature,
                "max_tokens": r.max_tokens,
                "enabled": r.enabled.unwrap_or(true),
                "auto_disabled": r.auto_disabled.unwrap_or(false),
                "source": r.source,
                "deployment_id": r.deployment_id,
                "max_inflight_queue_len": r.max_inflight_queue_len,
                "inflight_scope": r.inflight_scope.clone().unwrap_or_else(|| "per_node".to_string()),
                "max_context_len": r.max_context_len,
                "max_context_tokens": r.max_context_tokens,
                "client_type_header": r.client_type_header.unwrap_or(false),
                "serve_not_match": r.serve_not_match,
                // Model-level cross-model rollback targets (ordered list).
                // Backward compat: `rollback_target` = first target (single).
                "rollback_targets": state.deployment_store.rollback_targets_of(&r.model_name),
                "rollback_target": state.deployment_store.rollback_target_of(&r.model_name),
                "model_info": r.model_info,
                "cost_per_million": {
                    "input": per_million(rate.input_cost_per_token),
                    "cached_input": per_million(rate.cached_input_cost_per_token),
                    "output": per_million(rate.output_cost_per_token),
                },
                "created_at": r.created_at.map(|d| d.to_string()),
                "updated_at": r.updated_at.map(|d| d.to_string()),
            });
            // Mask long-lived credentials at the boundary. The edit form
            // detects "****" and clears the input so COALESCE on update
            // preserves the stored value when the user leaves it empty.
            // headers values are NOT masked here — scrubbing them would
            // break edits (update_db writes headers verbatim, not COALESCE).
            if let Some(obj) = v.as_object_mut() {
                for k in ["api_key", "aws_access_key_id", "aws_secret_access_key"] {
                    if let Some(val) = obj.get_mut(k) {
                        if !val.is_null() {
                            *val = Value::String("****".to_string());
                        }
                    }
                }
            }
            v
        })
        .collect();

    Json(json!({
        "models": models,
        "model_configs": model_configs,
    }))
    .into_response()
}
pub async fn create_model(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Json(req): Json<CreateDeploymentRequest>,
) -> Response {
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();

    if state
        .admin_tx
        .send(crate::state::AdminCommand::CreateModel {
            req,
            reply: reply_tx,
        })
        .await
        .is_err()
    {
        return (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "Admin command handler unavailable",
        )
            .into_response();
    }

    match reply_rx.await {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(msg)) => Json(json!({"error": msg})).into_response(),
        Err(_) => (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "Admin command handler dropped reply",
        )
            .into_response(),
    }
}

pub async fn update_model(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Path(id): Path<Uuid>,
    Json(req): Json<CreateDeploymentRequest>,
) -> Response {
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();

    if state
        .admin_tx
        .send(crate::state::AdminCommand::UpdateModel {
            id,
            req,
            reply: reply_tx,
        })
        .await
        .is_err()
    {
        return (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "Admin command handler unavailable",
        )
            .into_response();
    }

    match reply_rx.await {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(msg)) => Json(json!({"error": msg})).into_response(),
        Err(_) => (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "Admin command handler dropped reply",
        )
            .into_response(),
    }
}

pub async fn delete_model(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Path(id): Path<Uuid>,
) -> Response {
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();

    if state
        .admin_tx
        .send(crate::state::AdminCommand::DeleteModel {
            id,
            reply: reply_tx,
        })
        .await
        .is_err()
    {
        return (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "Admin command handler unavailable",
        )
            .into_response();
    }

    match reply_rx.await {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(msg)) => Json(json!({"error": msg})).into_response(),
        Err(_) => (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "Admin command handler dropped reply",
        )
            .into_response(),
    }
}

/// POST /dashboard/api/admin/models/batch-commit — apply a page of model
/// deployment edits atomically (two-phase editor submit). Errors come back
/// as `{error}` JSON; optimistic-lock conflicts use status 409 plus a
/// `{conflict}` array so the front-end can offer keep-draft vs refresh.
pub async fn batch_commit_models(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Json(req): Json<BatchCommitRequest>,
) -> Response {
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();

    if state
        .admin_tx
        .send(crate::state::AdminCommand::BatchCommitDeployments {
            req,
            reply: reply_tx,
        })
        .await
        .is_err()
    {
        return (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "Admin command handler unavailable",
        )
            .into_response();
    }

    match reply_rx.await {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(msg)) => {
            // Structured conflict payload: "CONFLICT:" prefix + JSON array of
            // stale rows, produced by the batch handler's optimistic check.
            if let Some(detail) = msg.strip_prefix("CONFLICT:") {
                let conflict: serde_json::Value =
                    serde_json::from_str(detail).unwrap_or(serde_json::Value::Null);
                return (
                    axum::http::StatusCode::CONFLICT,
                    Json(json!({"error": "concurrent modification detected", "conflict": conflict})),
                )
                    .into_response();
            }
            Json(json!({"error": msg})).into_response()
        }
        Err(_) => (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "Admin command handler dropped reply",
        )
            .into_response(),
    }
}

/// POST /dashboard/api/admin/models/import-from-yaml — import model
/// deployments that exist in the YAML model_list but are missing from the DB
/// (matched by model_name; existing models are never overwritten). Reply
/// reports `{imported, skipped, failed}` name lists.
pub async fn import_models_from_yaml(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
) -> Response {
    exec_admin_json_cmd(&state, |reply| {
        crate::state::AdminCommand::ImportModelsFromYaml { reply }
    })
    .await
}

// ═══════════════════════════════════════════════════════════
// Cost template management (DB-authoritative)
// ═══════════════════════════════════════════════════════════

#[derive(Debug, Deserialize)]
pub struct UpsertCostTemplateRequest {
    pub name: String,
    #[serde(default)]
    pub input_cost_per_million_tokens: Option<f64>,
    #[serde(default)]
    pub cached_input_cost_per_million_tokens: Option<f64>,
    #[serde(default)]
    pub output_cost_per_million_tokens: Option<f64>,
}

/// Send an AdminCommand carrying a `Result<Value, String>` oneshot reply and
/// await the answer. Shared plumbing for cost-template CRUD handlers.
async fn exec_admin_json_cmd(
    state: &std::sync::Arc<DashboardState>,
    build: impl FnOnce(
        tokio::sync::oneshot::Sender<Result<Value, String>>,
    ) -> crate::state::AdminCommand,
) -> Response {
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    if state.admin_tx.send(build(reply_tx)).await.is_err() {
        return (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "Admin command handler unavailable",
        )
            .into_response();
    }
    match reply_rx.await {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(msg)) => Json(json!({"error": msg})).into_response(),
        Err(_) => (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "Admin command handler dropped reply",
        )
            .into_response(),
    }
}

/// List cost templates as a flat array sorted by name.
pub async fn list_cost_templates(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
) -> Response {
    Json(json!({"templates": state.cost_template_store.list()})).into_response()
}

pub async fn upsert_cost_template(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Json(req): Json<UpsertCostTemplateRequest>,
) -> Response {
    exec_admin_json_cmd(&state, |reply| {
        crate::state::AdminCommand::UpsertCostTemplate { req, reply }
    })
    .await
}

pub async fn delete_cost_template(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Path(name): Path<String>,
) -> Response {
    exec_admin_json_cmd(&state, |reply| {
        crate::state::AdminCommand::DeleteCostTemplate { name, reply }
    })
    .await
}

// ═══════════════════════════════════════════════════════════
// Model alias management (DB + memory)
// ═══════════════════════════════════════════════════════════

#[derive(Debug, Deserialize)]
pub struct CreateAliasRequest {
    pub alias_name: String,
    pub target_model: String,
    #[serde(default)]
    pub hidden: bool,
}

pub async fn list_aliases(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
) -> Response {
    let db_pool = match &state.db_pool {
        Some(pool) => pool,
        None => {
            return Json(json!({"error": "Database not available"})).into_response();
        }
    };

    let rows = match boom_routing::AliasStore::list_all_db(db_pool).await {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("Dashboard list_aliases query failed: {}", e);
            return Json(json!({"error": "Internal error"})).into_response();
        }
    };

    let aliases: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            json!({
                "alias_name": r.alias_name,
                "target_model": r.target_model,
                "hidden": r.hidden.unwrap_or(false),
                "source": r.source,
                "updated_at": r.updated_at.map(|d| d.to_string()),
            })
        })
        .collect();

    Json(json!({"aliases": aliases})).into_response()
}

pub async fn create_alias(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Json(req): Json<CreateAliasRequest>,
) -> Response {
    let db_pool = match &state.db_pool {
        Some(pool) => pool,
        None => {
            return Json(json!({"error": "Database not available"})).into_response();
        }
    };

    let input = boom_routing::AliasInput {
        alias_name: req.alias_name.clone(),
        target_model: req.target_model.clone(),
        hidden: req.hidden,
    };

    if let Err(e) = state.alias_store.create_db(db_pool, &input).await {
        tracing::error!("Dashboard create_alias failed: {}", e);
        return Json(json!({"error": "Internal error"})).into_response();
    }

    tracing::info!(alias = %req.alias_name, target = %req.target_model, "Alias created");
    Json(json!({
        "ok": true,
        "alias_name": req.alias_name,
    }))
    .into_response()
}

pub async fn update_alias(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Path(alias_name): Path<String>,
    Json(req): Json<CreateAliasRequest>,
) -> Response {
    let db_pool = match &state.db_pool {
        Some(pool) => pool,
        None => {
            return Json(json!({"error": "Database not available"})).into_response();
        }
    };

    let input = boom_routing::AliasInput {
        alias_name: req.alias_name.clone(),
        target_model: req.target_model.clone(),
        hidden: req.hidden,
    };

    match state
        .alias_store
        .update_db(db_pool, &alias_name, &input)
        .await
    {
        Ok(true) => Json(json!({"ok": true})).into_response(),
        Ok(false) => Json(json!({"error": "Alias not found"})).into_response(),
        Err(e) => {
            tracing::error!("Dashboard update_alias failed: {}", e);
            Json(json!({"error": "Internal error"})).into_response()
        }
    }
}

pub async fn delete_alias(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Path(alias_name): Path<String>,
) -> Response {
    let db_pool = match &state.db_pool {
        Some(pool) => pool,
        None => {
            return Json(json!({"error": "Database not available"})).into_response();
        }
    };

    match state.alias_store.delete_db(db_pool, &alias_name).await {
        Ok(true) => {
            tracing::info!(alias = %alias_name, "Alias deleted");
            Json(json!({
                "ok": true,
                "alias_name": alias_name,
            }))
            .into_response()
        }
        Ok(false) => Json(json!({"error": "Alias not found"})).into_response(),
        Err(e) => {
            tracing::error!("Dashboard delete_alias failed: {}", e);
            Json(json!({"error": "Internal error"})).into_response()
        }
    }
}

// ═══════════════════════════════════════════════════════════
// Client Blocklist Rules
// ═══════════════════════════════════════════════════════════

#[derive(Deserialize)]
pub struct BlockRuleRequest {
    pub name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub conditions: Vec<boom_gatekeeper::ConfigMatchCondition>,
    pub action: boom_gatekeeper::ConfigBlockAction,
}

fn default_true() -> bool {
    true
}

impl BlockRuleRequest {
    fn into_input(self) -> boom_gatekeeper::BlockRuleInput {
        boom_gatekeeper::BlockRuleInput {
            name: self.name,
            enabled: self.enabled,
            conditions: self.conditions,
            action: self.action,
        }
    }
}

pub async fn list_client_block_rules(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
) -> Response {
    let db_pool = match &state.db_pool {
        Some(pool) => pool,
        None => {
            return Json(json!({"error": "Database not available"})).into_response();
        }
    };

    let rows = match boom_gatekeeper::BlockRuleStore::list_all_db(db_pool).await {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("Dashboard list_client_block_rules query failed: {}", e);
            return Json(json!({"error": "Internal error"})).into_response();
        }
    };

    let rules: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            json!({
                "name": r.rule_name,
                "enabled": r.enabled.unwrap_or(true),
                "conditions": r.conditions.unwrap_or(Value::Array(vec![])),
                "action": r.action.unwrap_or(Value::Null),
                "source": r.source,
                "updated_at": r.updated_at.map(|d| d.to_string()),
            })
        })
        .collect();

    Json(json!({
        "rules": rules,
        "blocklist_enabled": state.block_rule_store.is_enabled(),
    }))
    .into_response()
}

pub async fn create_client_block_rule(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Json(req): Json<BlockRuleRequest>,
) -> Response {
    let db_pool = match &state.db_pool {
        Some(pool) => pool,
        None => {
            return Json(json!({"error": "Database not available"})).into_response();
        }
    };

    // Validate (regex compile, non-empty conditions, field syntax, status
    // range) BEFORE writing — a rule that would be skipped at load time must
    // not look saved. 400 with the compile error.
    let input = req.into_input();
    let rule = boom_gatekeeper::ConfigBlockRule {
        name: input.name.clone(),
        enabled: input.enabled,
        conditions: input.conditions.clone(),
        action: input.action.clone(),
    };
    if let Err(e) = boom_gatekeeper::BlockRuleStore::compile_rule(&rule) {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": e}))).into_response();
    }

    if let Err(e) = state.block_rule_store.create_db(db_pool, &input).await {
        tracing::error!("Dashboard create_client_block_rule failed: {}", e);
        return Json(json!({"error": "Internal error"})).into_response();
    }

    tracing::info!(rule = %rule.name, "Client block rule created");
    Json(json!({
        "ok": true,
        "name": rule.name,
        "blocklist_enabled": state.block_rule_store.is_enabled(),
    }))
    .into_response()
}

pub async fn update_client_block_rule(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Path(rule_name): Path<String>,
    Json(req): Json<BlockRuleRequest>,
) -> Response {
    let db_pool = match &state.db_pool {
        Some(pool) => pool,
        None => {
            return Json(json!({"error": "Database not available"})).into_response();
        }
    };

    let input = req.into_input();
    let rule = boom_gatekeeper::ConfigBlockRule {
        name: input.name.clone(),
        enabled: input.enabled,
        conditions: input.conditions.clone(),
        action: input.action.clone(),
    };
    if let Err(e) = boom_gatekeeper::BlockRuleStore::compile_rule(&rule) {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": e}))).into_response();
    }

    match state
        .block_rule_store
        .update_db(db_pool, &rule_name, &input)
        .await
    {
        Ok(true) => Json(json!({
            "ok": true,
            "blocklist_enabled": state.block_rule_store.is_enabled(),
        }))
        .into_response(),
        Ok(false) => Json(json!({"error": "Rule not found"})).into_response(),
        Err(e) => {
            tracing::error!("Dashboard update_client_block_rule failed: {}", e);
            Json(json!({"error": "Internal error"})).into_response()
        }
    }
}

pub async fn delete_client_block_rule(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Path(rule_name): Path<String>,
) -> Response {
    let db_pool = match &state.db_pool {
        Some(pool) => pool,
        None => {
            return Json(json!({"error": "Database not available"})).into_response();
        }
    };

    match state.block_rule_store.delete_db(db_pool, &rule_name).await {
        Ok(true) => {
            tracing::info!(rule = %rule_name, "Client block rule deleted");
            Json(json!({
                "ok": true,
                "name": rule_name,
            }))
            .into_response()
        }
        Ok(false) => Json(json!({"error": "Rule not found"})).into_response(),
        Err(e) => {
            tracing::error!("Dashboard delete_client_block_rule failed: {}", e);
            Json(json!({"error": "Internal error"})).into_response()
        }
    }
}

// ═══════════════════════════════════════════════════════════
// Request Logs
// ═══════════════════════════════════════════════════════════

#[derive(Debug, Deserialize)]
pub struct ListLogsQuery {
    #[serde(default = "default_page")]
    pub page: i64,
    #[serde(default = "default_per_page")]
    pub per_page: i64,
    pub key_hash: Option<String>,
    pub model: Option<String>,
    pub status: Option<String>,
    // Column-level filters (partial match via ILIKE where applicable)
    pub request_id: Option<String>,
    pub key_alias: Option<String>,
    pub api_path: Option<String>,
    pub status_code: Option<i16>,
    pub stream: Option<String>,
    pub error: Option<String>,
    pub team_alias: Option<String>,
    pub policy: Option<String>,
    /// Multi-instance ops: restrict rows to one gateway instance (stable
    /// instance id, e.g. "127.0.0.1:8080"). ILIKE for prefix matching.
    pub instance_id: Option<String>,
    pub client_ip: Option<String>,
    /// Time window: "1h" / "6h" / "24h" (default) / "3d" / "7d" / "30d" / "all".
    /// Bounds the scan to the created_at index range so filters only apply within
    /// the window instead of scanning the whole ever-growing log table.
    pub range: Option<String>,
    /// Skip the bounded `COUNT(*)` query and rely on `per_page + 1` probing for
    /// `has_next` (used by tables that do not render total page counts).
    #[serde(default)]
    pub skip_count: bool,
}

const DEFAULT_LOGS_RANGE: &str = "24h";

/// Resolve the range param to a lower bound on created_at.
/// Unknown values fall back to the 24h default.
fn logs_range_from(range: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    let now = chrono::Utc::now();
    match range {
        "all" => None,
        "1h" => Some(now - chrono::Duration::hours(1)),
        "6h" => Some(now - chrono::Duration::hours(6)),
        "24h" => Some(now - chrono::Duration::hours(24)),
        "3d" => Some(now - chrono::Duration::days(3)),
        "7d" => Some(now - chrono::Duration::days(7)),
        "30d" => Some(now - chrono::Duration::days(30)),
        _ => Some(now - chrono::Duration::hours(24)),
    }
}

pub async fn list_logs(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Query(query): Query<ListLogsQuery>,
) -> Response {
    let db_pool = match state.logs_pool() {
        Some(pool) => pool,
        None => {
            return Json(json!({"error": "Database not available"})).into_response();
        }
    };

    let range = query.range.as_deref().unwrap_or(DEFAULT_LOGS_RANGE);
    let range_from = logs_range_from(range);

    // §3 DDL/SQL 所有权:boom_request_log 的全部 SQL 在 boom-audit。
    // Dashboard 只做 HTTP 解析 + 响应组装。
    let audit_query = boom_audit::LogsQuery {
        page: query.page,
        per_page: query.per_page,
        range_from,
        key_hash: query.key_hash,
        model: query.model,
        status: query.status,
        request_id: query.request_id,
        key_alias: query.key_alias,
        api_path: query.api_path,
        status_code: query.status_code,
        stream: query.stream,
        error: query.error,
        team_alias: query.team_alias,
        policy: query.policy,
        instance_id: query.instance_id,
        client_ip: query.client_ip,
        skip_count: query.skip_count,
    };
    let page_result = match boom_audit::list_logs(db_pool, audit_query).await {
        Ok(p) => p,
        Err(e) => {
            let msg = e.to_string();
            tracing::error!("Dashboard list_logs query failed: {}", msg);
            if boom_db::is_statement_timeout(&e) {
                return (
                    StatusCode::GATEWAY_TIMEOUT,
                    Json(json!({
                        "error": "query timeout",
                        "timeout_hint": true,
                    })),
                )
                    .into_response();
            }
            return (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "Internal error",
            )
                .into_response();
        }
    };
    let has_next = boom_audit::has_next(&page_result);
    let per_page = page_result.per_page;
    let total = page_result.total;
    let logs: Vec<Value> = page_result
        .logs
        .into_iter()
        .take(per_page as usize)
        .map(|r| {
            // Fix A (2026-12-14): the Model column follows the SERVING
            // model — `model_name` carries the rollback target on a stage2
            // rescue (previously the column kept the source model while the
            // deployment half already pointed at the target pool, a
            // self-contradictory cell). Fall back to `model` for pre-fix rows.
            let base_model = r.model_name.clone().unwrap_or_else(|| r.model.clone());
            let display_model = match &r.deployment_id {
                Some(did) if !did.is_empty() => format!("{}:{}", base_model, did),
                _ => base_model,
            };
            json!({
                "request_id": r.request_id,
                "key_hash": r.key_hash,
                "key_name": r.key_name,
                "key_alias": r.key_alias,
                "team_id": r.team_id,
                "team_alias": r.team_alias,
                "model": display_model,
                "api_path": r.api_path,
                "is_stream": r.is_stream,
                "status_code": r.status_code,
                "error_type": r.error_type,
                "error_message": r.error_message,
                "input_tokens": r.input_tokens,
                "output_tokens": r.output_tokens,
                "cached_tokens": r.cached_tokens,
                "duration_ms": r.duration_ms,
                "ttft_ms": r.ttft_ms,
                "created_at": r.created_at.map(|d| d.to_rfc3339()),
                "client_ip": r.client_ip,
                "policy": r.schedule_policy.clone().unwrap_or_default(),
                "instance_id": r.instance_id,
                "kv_hit_blocks": r.kv_hit_blocks,
                "kv_input_blocks": r.kv_input_blocks,
                "trie_blocks": r.trie_blocks,
                "trie_max_blocks": r.trie_max_blocks,
                "request_tokens": r.request_tokens,
                "queue_wait_ms": r.queue_wait_ms,
                "user_tag1": r.user_tag1,
                "user_tag2": r.user_tag2,
                "user_tag3": r.user_tag3,
            })
        })
        .collect();

    Json(json!({
        "logs": logs,
        "page": page_result.page,
        "per_page": per_page,
        "has_next": has_next,
        "total": total,
        "total_capped": page_result.total_capped,
    }))
    .into_response()
}

// ═══════════════════════════════════════════════════════════
// Teams
// ═══════════════════════════════════════════════════════════

// Note: team listing is handled by `quota_overview` — it returns team rows
// joined with cumulative counters, effective plan limits, and prompt-log
// excluded status. The dedicated `list_teams` handler was removed to avoid
// divergent data sources (boom_request_log SUM vs cumulative counters).

#[derive(Debug, Deserialize)]
pub struct CreateTeamRequest {
    pub team_id: String,
    pub team_alias: Option<String>,
    /// Allowed models. Empty or containing "all-team-models" = all models allowed.
    #[serde(default)]
    pub models: Vec<String>,
}

pub async fn create_team(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Json(req): Json<CreateTeamRequest>,
) -> Response {
    let db_pool = match &state.db_pool {
        Some(pool) => pool,
        None => return Json(json!({"error": "Database not available"})).into_response(),
    };

    if req.team_id.trim().is_empty() {
        return (axum::http::StatusCode::BAD_REQUEST, "team_id is required").into_response();
    }

    // team full-access is now stored as `[]` (empty array) per litellm semantic.
    // Legacy rows with ["all-team-models"] still render as full-access via
    // renderTeamModels/formatTeamModels — no migration needed.
    let models = req.models;

    let result = q(
        r#"INSERT INTO boom_team_table (team_id, team_alias, models, created_at, updated_at)
           VALUES ($1, $2, $3, NOW(), NOW())"#,
    )
    .bind(&req.team_id)
    .bind(&req.team_alias)
    .bind(&models)
    .execute(db_pool)
    .await;

    match result {
        Ok(_) => {
            // No member keys exist yet, so no peer cache is stale today —
            // the bump keeps the "every auth-class DB write broadcasts"
            // rule uniform and future-proof.
            boom_state::revision::bump_best_effort(db_pool, boom_state::revision::CATEGORY_AUTH)
                .await;
            Json(json!({
                "ok": true,
                "team_id": req.team_id,
                "team_alias": req.team_alias,
                "models": models,
            }))
            .into_response()
        }
        Err(e) => {
            let msg = e.to_string();
            if msg.contains("duplicate key") || msg.contains("violates unique") {
                return (
                    axum::http::StatusCode::CONFLICT,
                    format!("team_id '{}' already exists", req.team_id),
                )
                    .into_response();
            }
            tracing::error!("Dashboard create_team failed: {}", e);
            (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "Internal error",
            )
                .into_response()
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct UpdateTeamRequest {
    pub team_alias: Option<String>,
    #[serde(default)]
    pub models: Option<Vec<String>>,
}

pub async fn update_team(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Path(team_id): Path<String>,
    Json(req): Json<UpdateTeamRequest>,
) -> Response {
    let db_pool = match &state.db_pool {
        Some(pool) => pool,
        None => return Json(json!({"error": "Database not available"})).into_response(),
    };

    // team full-access is now stored as `[]` (empty array) per litellm semantic.
    // No normalize needed — frontend submit [] for full access; legacy rows
    // with ["all-team-models"] render correctly via renderTeamModels.
    let models = req.models;

    let result = q(
        r#"UPDATE boom_team_table
           SET team_alias = COALESCE($2, team_alias),
               models = COALESCE($3, models),
               updated_at = NOW()
           WHERE team_id = $1"#,
    )
    .bind(&team_id)
    .bind(&req.team_alias)
    .bind(&models)
    .execute(db_pool)
    .await;

    match result {
        Ok(r) if r.rows_affected() > 0 => {
            // Team models/alias are baked into each key's auth cache entry,
            // so a team edit must evict every member key's cached entry.
            // Single-table query on a small admin table, low-frequency path.
            let member_tokens: Vec<String> = qs(
                r#"SELECT token FROM "boom_verification_token" WHERE team_id = $1"#,
            )
            .bind(&team_id)
            .fetch_all(db_pool)
            .await
            .unwrap_or_default();
            if !member_tokens.is_empty() {
                let _ = state
                    .admin_tx
                    .send(crate::state::AdminCommand::InvalidateAuthCache {
                        token_hashes: member_tokens,
                    })
                    .await;
                // Cross-instance: team edit changes resolved identity for
                // every member key — peers drop caches on next poll.
                boom_state::revision::bump_best_effort(
                    db_pool,
                    boom_state::revision::CATEGORY_AUTH,
                )
                .await;
            }
            Json(json!({"ok": true})).into_response()
        }
        Ok(_) => (axum::http::StatusCode::NOT_FOUND, "Team not found").into_response(),
        Err(e) => {
            tracing::error!("Dashboard update_team failed: {}", e);
            (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "Internal error",
            )
                .into_response()
        }
    }
}

pub async fn delete_team(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Path(team_id): Path<String>,
) -> Response {
    let db_pool = match &state.db_pool {
        Some(pool) => pool,
        None => return Json(json!({"error": "Database not available"})).into_response(),
    };

    // Check if team has keys.
    let key_count: i64 =
        qs(r#"SELECT COUNT(*) FROM boom_verification_token WHERE team_id = $1"#)
            .bind(&team_id)
            .fetch_one(db_pool)
            .await
            .unwrap_or(0);

    if key_count > 0 {
        return (
            axum::http::StatusCode::CONFLICT,
            format!("Cannot delete team: {} key(s) still assigned", key_count),
        )
            .into_response();
    }

    let result = q(r#"DELETE FROM boom_team_table WHERE team_id = $1"#)
        .bind(&team_id)
        .execute(db_pool)
        .await;

    match result {
        Ok(r) if r.rows_affected() > 0 => {
            // Team had no keys (checked above), so no peer auth cache holds
            // it — bump anyway for rule uniformity.
            boom_state::revision::bump_best_effort(db_pool, boom_state::revision::CATEGORY_AUTH)
                .await;
            Json(json!({"ok": true, "team_id": team_id})).into_response()
        }
        Ok(_) => (axum::http::StatusCode::NOT_FOUND, "Team not found").into_response(),
        Err(e) => {
            tracing::error!("Dashboard delete_team failed: {}", e);
            (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "Internal error",
            )
                .into_response()
        }
    }
}

// ═══════════════════════════════════════════════════════════
// Daily Business Volume (analytics board)
// ═══════════════════════════════════════════════════════════

#[derive(Debug, Deserialize)]
pub struct DailyStatsParams {
    /// `?force=1` — re-aggregate from the DB before responding (manual
    /// refresh button). String (not bool) so `force=1` works — serde's
    /// bool only accepts literal `true`/`false` in query strings. Any
    /// presence of the param triggers a refresh.
    pub force: Option<String>,
    /// `?range=today|1d|3d|7d` (default today).
    pub range: Option<String>,
}

pub async fn get_daily_stats(
    _session: AdminSession,
    Query(params): Query<DailyStatsParams>,
    Extension(state): Extension<Arc<DashboardState>>,
) -> Response {
    let range = match boom_audit::StatsRange::from_param(params.range.as_deref().unwrap_or("today"))
    {
        Some(r) => r,
        None => {
            return Json(json!({
                "ready": false,
                "error": "invalid range (expected today|1d|3d|7d)",
            }))
            .into_response()
        }
    };
    let Some(pool) = &state.db_pool else {
        return Json(json!({
            "ready": false,
            "error": "daily stats unavailable (no database configured)",
        }))
        .into_response();
    };
    // Presence-based refresh: no background task keeps any window warm —
    // the first request lazy-loads it, and while the page is being viewed
    // the frontend poll re-aggregates at most once per TTL (5 min).
    // Nobody viewing → no requests → zero DB sync.
    let ttl = 300;
    let snap = match state
        .daily_stats
        .snapshot_for(range, pool, ttl, params.force.is_some())
        .await
    {
        Ok(s) => Some(s),
        // Refresh failed: serve the last good snapshot rather than an
        // unavailable page — stale data beats no data on a dashboard.
        Err(e) => {
            tracing::warn!("Daily stats refresh failed ({}): {e}", range.as_str());
            state.daily_stats.current(range)
        }
    };
    match snap {
        Some(snap) => {
            let mut v = serde_json::to_value(&*snap).unwrap_or_else(|_| json!({}));
            if let Some(obj) = v.as_object_mut() {
                obj.insert("ready".to_string(), json!(true));
            }
            Json(v).into_response()
        }
        // No snapshot yet: the first refresh is still pending or keeps
        // failing. The frontend shows a loading/unavailable state instead
        // of zeros — zeros here would read as "no traffic", which is a
        // different message.
        None => Json(json!({
            "ready": false,
            "error": "daily stats unavailable (refresh pending or failing)",
        }))
        .into_response(),
    }
}

// ═══════════════════════════════════════════════════════════
// Analytics Detail Pages (model / consumption / schedule)
// ═══════════════════════════════════════════════════════════
//
// Same presence-driven lifecycle as the daily stats above: lazy load on
// first request, TTL 300s while the page is viewed, force=1 manual
// refresh, stale snapshot served when a refresh fails. The caches live in
// DashboardState.analytics (AnalyticsHub).

/// Model drill-down from the analytics overview's model table.
/// `model` is the requested model literal (the column the overview groups
/// by — numbers reconcile exactly). Accepts `?range=today|1d|3d|7d&force=1`.
pub async fn get_model_detail(
    _session: AdminSession,
    Path(model): Path<String>,
    Query(params): Query<DailyStatsParams>,
    Extension(state): Extension<Arc<DashboardState>>,
) -> Response {
    let range = match boom_audit::StatsRange::from_param(params.range.as_deref().unwrap_or("today"))
    {
        Some(r) => r,
        None => {
            return Json(json!({
                "ready": false,
                "error": "invalid range (expected today|1d|3d|7d)",
            }))
            .into_response()
        }
    };
    let Some(pool) = &state.db_pool else {
        return Json(json!({
            "ready": false,
            "error": "model stats unavailable (no database configured)",
        }))
        .into_response();
    };
    let key = format!("{model}|{}", range.as_str());
    let snap = match state
        .analytics
        .model
        .get_or_refresh(&key, 300, params.force.is_some(), || {
            boom_audit::analytics::query_model_detail(&model, range, pool)
        })
        .await
    {
        Ok(s) => Some(s),
        // Refresh failed: serve the last good snapshot rather than an
        // unavailable page — stale data beats no data on a dashboard.
        Err(e) => {
            tracing::warn!(
                "Model detail refresh failed ({model}, {}): {e}",
                range.as_str()
            );
            state.analytics.model.current(&key)
        }
    };
    match snap {
        Some(snap) => {
            let mut v = serde_json::to_value(&*snap).unwrap_or_else(|_| json!({}));
            if let Some(obj) = v.as_object_mut() {
                obj.insert("ready".to_string(), json!(true));
            }
            Json(v).into_response()
        }
        None => Json(json!({
            "ready": false,
            "error": "model stats unavailable (refresh pending or failing)",
        }))
        .into_response(),
    }
}

/// Consumption overview: token spend by key / team / end-user tag / client
/// IP plus a token-volume series. Accepts `?range=today|1d|3d|7d&force=1`.
pub async fn get_consumption_stats(
    _session: AdminSession,
    Query(params): Query<DailyStatsParams>,
    Extension(state): Extension<Arc<DashboardState>>,
) -> Response {
    let range = match boom_audit::StatsRange::from_param(params.range.as_deref().unwrap_or("today"))
    {
        Some(r) => r,
        None => {
            return Json(json!({
                "ready": false,
                "error": "invalid range (expected today|1d|3d|7d)",
            }))
            .into_response()
        }
    };
    let Some(pool) = &state.db_pool else {
        return Json(json!({
            "ready": false,
            "error": "consumption stats unavailable (no database configured)",
        }))
        .into_response();
    };
    let key = range.as_str().to_string();
    let snap = match state
        .analytics
        .consumption
        .get_or_refresh(&key, 300, params.force.is_some(), || {
            boom_audit::analytics::query_consumption(range, pool)
        })
        .await
    {
        Ok(s) => Some(s),
        Err(e) => {
            tracing::warn!("Consumption refresh failed ({}): {e}", range.as_str());
            state.analytics.consumption.current(&key)
        }
    };
    match snap {
        Some(snap) => {
            let mut v = serde_json::to_value(&*snap).unwrap_or_else(|_| json!({}));
            if let Some(obj) = v.as_object_mut() {
                obj.insert("ready".to_string(), json!(true));
            }
            Json(v).into_response()
        }
        None => Json(json!({
            "ready": false,
            "error": "consumption stats unavailable (refresh pending or failing)",
        }))
        .into_response(),
    }
}

/// Single-key consumption drill-down. Direct query (no cache — key
/// cardinality is unbounded); accepts `?range=today|1d|3d|7d`.
pub async fn get_consumption_key_detail(
    _session: AdminSession,
    Path(key_hash): Path<String>,
    Query(params): Query<DailyStatsParams>,
    Extension(state): Extension<Arc<DashboardState>>,
) -> Response {
    let range = match boom_audit::StatsRange::from_param(params.range.as_deref().unwrap_or("today"))
    {
        Some(r) => r,
        None => {
            return Json(json!({
                "ready": false,
                "error": "invalid range (expected today|1d|3d|7d)",
            }))
            .into_response()
        }
    };
    let Some(pool) = &state.db_pool else {
        return Json(json!({
            "ready": false,
            "error": "key stats unavailable (no database configured)",
        }))
        .into_response();
    };
    match boom_audit::analytics::query_key_consumption_detail(&key_hash, range, pool).await {
        Ok(snap) => {
            let mut v = serde_json::to_value(&snap).unwrap_or_else(|_| json!({}));
            if let Some(obj) = v.as_object_mut() {
                obj.insert("ready".to_string(), json!(true));
            }
            Json(v).into_response()
        }
        Err(e) => {
            tracing::warn!("Key consumption detail failed ({key_hash}): {e}");
            Json(json!({
                "ready": false,
                "error": "key stats query failed",
            }))
            .into_response()
        }
    }
}

/// Schedule & cache history: policy distribution trend, KV/trie/provider
/// cache ratio trends, per-policy comparison. Accepts
/// `?range=today|1d|3d|7d&force=1`.
pub async fn get_schedule_stats(
    _session: AdminSession,
    Query(params): Query<DailyStatsParams>,
    Extension(state): Extension<Arc<DashboardState>>,
) -> Response {
    let range = match boom_audit::StatsRange::from_param(params.range.as_deref().unwrap_or("today"))
    {
        Some(r) => r,
        None => {
            return Json(json!({
                "ready": false,
                "error": "invalid range (expected today|1d|3d|7d)",
            }))
            .into_response()
        }
    };
    let Some(pool) = &state.db_pool else {
        return Json(json!({
            "ready": false,
            "error": "schedule stats unavailable (no database configured)",
        }))
        .into_response();
    };
    let key = range.as_str().to_string();
    let snap = match state
        .analytics
        .schedule
        .get_or_refresh(&key, 300, params.force.is_some(), || {
            boom_audit::analytics::query_schedule(range, pool)
        })
        .await
    {
        Ok(s) => Some(s),
        Err(e) => {
            tracing::warn!("Schedule refresh failed ({}): {e}", range.as_str());
            state.analytics.schedule.current(&key)
        }
    };
    match snap {
        Some(snap) => {
            let mut v = serde_json::to_value(&*snap).unwrap_or_else(|_| json!({}));
            if let Some(obj) = v.as_object_mut() {
                obj.insert("ready".to_string(), json!(true));
            }
            Json(v).into_response()
        }
        None => Json(json!({
            "ready": false,
            "error": "schedule stats unavailable (refresh pending or failing)",
        }))
        .into_response(),
    }
}

/// Per-instance usage breakdown: how the window's traffic splits across
/// gateway instances (stable ids), each with its own error rate and
/// latency. Accepts `?range=today|1d|3d|7d&force=1`.
pub async fn get_instance_stats(
    _session: AdminSession,
    Query(params): Query<DailyStatsParams>,
    Extension(state): Extension<Arc<DashboardState>>,
) -> Response {
    let range = match boom_audit::StatsRange::from_param(params.range.as_deref().unwrap_or("today"))
    {
        Some(r) => r,
        None => {
            return Json(json!({
                "ready": false,
                "error": "invalid range (expected today|1d|3d|7d)",
            }))
            .into_response()
        }
    };
    let Some(pool) = &state.db_pool else {
        return Json(json!({
            "ready": false,
            "error": "instance stats unavailable (no database configured)",
        }))
        .into_response();
    };
    let key = range.as_str().to_string();
    let snap = match state
        .analytics
        .instance
        .get_or_refresh(&key, 300, params.force.is_some(), || {
            boom_audit::analytics::query_instances(range, pool)
        })
        .await
    {
        Ok(s) => Some(s),
        Err(e) => {
            tracing::warn!("Instance stats refresh failed ({}): {e}", range.as_str());
            state.analytics.instance.current(&key)
        }
    };
    match snap {
        Some(snap) => {
            let mut v = serde_json::to_value(&*snap).unwrap_or_else(|_| json!({}));
            if let Some(obj) = v.as_object_mut() {
                obj.insert("ready".to_string(), json!(true));
            }
            Json(v).into_response()
        }
        None => Json(json!({
            "ready": false,
            "error": "instance stats unavailable (refresh pending or failing)",
        }))
        .into_response(),
    }
}

// ═══════════════════════════════════════════════════════════
// In-Flight Request Stats (real-time)
// ═══════════════════════════════════════════════════════════

pub async fn get_inflight_stats(
    _session: AdminSession,
    Extension(state): Extension<Arc<DashboardState>>,
) -> Response {
    use std::collections::HashMap;

    let flowcontrol_stats = state.flow_controller.get_stats();
    let queued_waiters = state.flow_controller.get_queued_waiters();
    let dispatched_keys = state.flow_controller.get_dispatched_keys();

    // Build lookup: deployment_id → queued waiter entries.
    let queued_map: HashMap<&str, &Vec<boom_flowcontrol::QueuedWaiterEntry>> = queued_waiters
        .iter()
        .map(|q| (q.deployment_id.as_str(), &q.waiters))
        .collect();

    // Build lookup: deployment_id → dispatched key entries.
    let dispatched_map: HashMap<&str, &Vec<boom_flowcontrol::DispatchedKeyEntry>> = dispatched_keys
        .iter()
        .map(|d| (d.deployment_id.as_str(), &d.keys))
        .collect();

    let mut rows: HashMap<String, serde_json::Value> = HashMap::new();

    // 1. All FlowControl deployments (primary data source).
    for fc in &flowcontrol_stats {
        let model = state
            .deployment_store
            .find_model_by_deployment_id(&fc.deployment_id)
            .unwrap_or_else(|| "-".to_string());
        let queued_keys: Vec<serde_json::Value> = queued_map
            .get(fc.deployment_id.as_str())
            .map(|entries| {
                entries
                    .iter()
                    .map(|e| {
                        json!({
                            "key_alias": e.key_alias,
                            "is_vip": e.is_vip,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let key_stats =
            aggregate_dispatched_keys(dispatched_map.get(fc.deployment_id.as_str()).copied());
        rows.insert(
            fc.deployment_id.clone(),
            json!({
                "model": model,
                "deployment_id": fc.deployment_id,
                "fc_queue": fc.waiters + fc.vip_waiters,
                "in_reqs": fc.current_inflight,
                "in_reqs_max": fc.max_inflight,
                "in_reqs_configured_max": fc.configured_max_inflight,
                "inflight_scope": fc.inflight_scope.as_str(),
                "in_context": fc.current_context,
                "in_context_max": fc.max_context,
                "queued_keys": queued_keys,
                "key_stats": key_stats,
            }),
        );
    }

    // 2. Per-deployment fallback — deployments without FC config.
    //    Use deployment-level stats from InFlightTracker so each deployment
    //    shows up as a separate row with its own deployment_id.
    let covered_deployments: std::collections::HashSet<String> = rows.keys().cloned().collect();
    for d in state.inflight.get_deployment_stats() {
        if covered_deployments.contains(&d.deployment_id) {
            continue;
        }
        rows.insert(
            d.deployment_id.clone(),
            json!({
                "model": d.model,
                "deployment_id": d.deployment_id,
                "fc_queue": 0,
                "in_reqs": d.inflight_requests,
                "in_reqs_max": 0,
                "in_reqs_configured_max": 0,
                "inflight_scope": "per_node",
                "in_context": d.inflight_input_chars,
                "in_context_max": 0,
                "queued_keys": [],
                "key_stats": [],
            }),
        );
    }

    // 3. Fill in the rest from DeploymentStore — deployments with no FC
    //    config and no in-flight requests still show as zero rows, so the
    //    stats page reflects every deployed model. Real model names are
    //    enumerated before the "*" wildcard key: a serve_not_match
    //    deployment is registered under both, and should be attributed to
    //    its real model.
    let mut model_names = state.deployment_store.model_names();
    model_names.sort_by_key(|m| m == "*");
    for model_name in &model_names {
        if let Some(providers) = state.deployment_store.get_providers(model_name) {
            for p in &providers {
                if let Some(did) = p.deployment_id() {
                    rows.entry(did.to_string()).or_insert_with(|| {
                        json!({
                            "model": model_name,
                            "deployment_id": did,
                            "fc_queue": 0,
                            "in_reqs": 0,
                            "in_reqs_max": 0,
                            "in_reqs_configured_max": 0,
                            "inflight_scope": "per_node",
                            "in_context": 0,
                            "in_context_max": 0,
                            "queued_keys": [],
                            "key_stats": [],
                        })
                    });
                }
            }
        }
    }

    // Sort: deployments resolvable to a model come first (alphabetical),
    // then deployments whose model is "-" (no longer in deployment_store,
    // i.e. disabled/removed config) sink to the bottom — still alphabetical
    // among themselves.
    let mut result: Vec<_> = rows.into_values().collect();
    result.sort_by(|a, b| {
        let am = a["model"].as_str().unwrap_or("");
        let bm = b["model"].as_str().unwrap_or("");
        let a_disabled = am == "-";
        let b_disabled = bm == "-";
        a_disabled.cmp(&b_disabled).then_with(|| {
            am.cmp(bm).then_with(|| {
                a["deployment_id"]
                    .as_str()
                    .unwrap_or("")
                    .cmp(b["deployment_id"].as_str().unwrap_or(""))
            })
        })
    });

    // Peer instances: live rows other than ours, each carrying its last
    // telemetry snapshot (counters only). Best-effort — on any failure the
    // page degrades to the local-only view it has always had.
    let mut peers = serde_json::Map::new();
    if let Some(pool) = &state.db_pool {
        match boom_state::registry::live_instances(
            pool,
            std::time::Duration::from_secs(boom_state::INSTANCE_TTL_SECS),
        )
        .await
        {
            Ok(instances) => {
                for inst in instances {
                    if inst.instance_id == *state.instance_id {
                        continue; // Self renders from live memory.
                    }
                    // NULL (fresh takeover, pre-telemetry binary) or an
                    // unparseable snapshot → the peer contributes no rows.
                    if let Some(t) = inst
                        .snapshot
                        .as_deref()
                        .and_then(|s| serde_json::from_str::<boom_core::InstanceTelemetry>(s).ok())
                    {
                        peers.insert(inst.instance_id, json!(t));
                    }
                }
            }
            Err(e) => {
                tracing::debug!(error = %e, "peer telemetry unavailable; showing local view only");
            }
        }
    }

    Json(json!({
        "deployments": result,
        "peers": peers,
        "self_instance_id": &*state.instance_id,
        "cluster_nodes": state.flow_controller.cluster_topology().0,
    }))
    .into_response()
}

/// Instance roster for the topbar identity strip: self (the instance serving
/// this page) plus live peers from the heartbeat registry. Identity display
/// only — per-row/per-chart instance data stays in its own endpoints.
pub async fn list_instances(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
) -> Response {
    let mut peers: Vec<String> = Vec::new();
    if let Some(pool) = &state.db_pool {
        match boom_state::registry::live_instances(
            pool,
            std::time::Duration::from_secs(boom_state::INSTANCE_TTL_SECS),
        )
        .await
        {
            Ok(instances) => {
                for inst in instances {
                    if inst.instance_id != *state.instance_id {
                        peers.push(inst.instance_id.to_string());
                    }
                }
            }
            Err(e) => {
                tracing::debug!(error = %e, "instance registry unavailable; topbar shows self only");
            }
        }
    }
    peers.sort();
    Json(json!({
        "self": &*state.instance_id,
        "peers": peers,
    }))
    .into_response()
}

/// Aggregate dispatched key entries by key_alias, returning per-key request counts.
fn aggregate_dispatched_keys(
    keys: Option<&Vec<boom_flowcontrol::DispatchedKeyEntry>>,
) -> Vec<serde_json::Value> {
    let entries = match keys {
        Some(e) => e,
        None => return Vec::new(),
    };
    // Aggregate by key_alias, tracking count and is_vip (true if any entry was VIP).
    let mut acc: std::collections::HashMap<String, (u64, bool)> = std::collections::HashMap::new();
    for entry in entries {
        let e = acc.entry(entry.key_alias.clone()).or_insert((0, false));
        e.0 += 1;
        e.1 = e.1 || entry.is_vip;
    }
    let mut result: Vec<serde_json::Value> = acc
        .into_iter()
        .map(|(alias, (count, is_vip))| {
            json!({
                "key_alias": alias,
                "request_count": count,
                "is_vip": is_vip,
            })
        })
        .collect();
    result.sort_by(|a, b| {
        b["request_count"]
            .as_u64()
            .cmp(&a["request_count"].as_u64())
    });
    result
}

// ═══════════════════════════════════════════════════════════
// Deployment 24h Summary (off the auto-refresh path)
// ═══════════════════════════════════════════════════════════

/// GET /admin/stats/deployments/summary — 24h per-deployment aggregates.
/// Computed on demand (page load + Refresh button), NOT on the 3s auto-poll.
/// SQL lives in boom-audit (§3 table ownership).
pub async fn get_deployment_summary_24h(
    _session: AdminSession,
    Extension(state): Extension<Arc<DashboardState>>,
) -> Response {
    let pool = match &state.db_pool {
        Some(p) => p,
        None => return Json(json!({"error": "Database not available"})).into_response(),
    };

    let rows = match boom_audit::analytics::query_deployment_summary_24h(pool).await {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("Failed to query deployment summary: {}", e);
            return Json(json!({"error": e.to_string()})).into_response();
        }
    };

    let deployments: Vec<serde_json::Value> = rows
        .into_iter()
        .map(|r| {
            let avg = |sum: i64, count: i64| -> Option<f64> {
                if count == 0 {
                    None
                } else {
                    Some(sum as f64 / count as f64)
                }
            };
            let prefix_hit = |cached: i64, input: i64| -> Option<f64> {
                if input > 0 {
                    Some(cached as f64 / input as f64 * 100.0)
                } else {
                    None
                }
            };
            json!({
                "deployment_id": r.deployment_id,
                "total_requests": r.total_requests,
                "avg_input_tokens": avg(r.sum_input_tokens, r.input_count),
                "avg_output_tokens": avg(r.sum_output_tokens, r.output_count),
                "avg_ttft_ms": avg(r.sum_ttft_ms, r.ttft_count),
                "prefix_hit_rate": prefix_hit(r.sum_cached_tokens, r.sum_cache_input_tokens),
                "sum_cached_tokens": r.sum_cached_tokens,
                "sum_cache_input_tokens": r.sum_cache_input_tokens,
            })
        })
        .collect();

    Json(json!({
        "deployments": deployments,
        "window_hours": 24,
    }))
    .into_response()
}

// ═══════════════════════════════════════════════════════════
// Rebalance Move Stats (per deployment, in/out counts)
// ═══════════════════════════════════════════════════════════

pub async fn get_rebalance_moves(
    _session: AdminSession,
    Extension(state): Extension<Arc<DashboardState>>,
) -> Response {
    let moves = state.rebalance_move_tracker.snapshot();
    Json(json!({ "moves": moves })).into_response()
}

// ═══════════════════════════════════════════════════════════
// Rollback Stats (global counters, process lifetime)
// ═══════════════════════════════════════════════════════════

/// 维测:识别自检——把上游报错 body 对着当前生效 patterns 跑一遍识别
/// 与码提取,离线验证新报错形态是否会被命中,零副作用(不写任何计数)。
#[derive(serde::Deserialize)]
pub struct RollbackSelfTestRequest {
    /// Upstream HTTP status (default 400 — the L1 status gate).
    pub status: Option<u16>,
    /// Raw upstream error body.
    pub body: String,
}

pub async fn rollback_self_test(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    axum::Json(req): axum::Json<RollbackSelfTestRequest>,
) -> Response {
    let status = req.status.unwrap_or(400);
    let patterns = state
        .rollback_patterns
        .read()
        .map(|g| g.clone())
        .unwrap_or_default();
    let m = boom_core::context_error::identify(status, &req.body, &patterns);
    let e = boom_core::GatewayError::UpstreamError {
        status,
        message: req.body.clone(),
    };
    let code = boom_core::context_error::error_code_of(&e);
    Json(json!({
        "matched": m.matched,
        "requested_tokens": m.requested_tokens,
        "max_tokens": m.max_tokens,
        "code": code,
        "pattern_count": patterns.len(),
    }))
    .into_response()
}

pub async fn get_rollback_stats(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
) -> Response {
    // Snapshot field names are the API contract. Invariants
    // (rollback-design.md §6.1, displayed on the pane):
    //   ① triggers == s1_selected + s1_no_candidate
    //   ② s1_error + s1_no_candidate == s2_selected + s2_unset
    //      + s2_permission_denied + s2_no_target + s2_gate_skipped
    //   ③ s1_selected == s1_success + s1_error + s1_guard_error + s1_cancelled
    //     s2_selected == s2_success + s2_error + s2_guard_error + s2_cancelled
    //
    // `pools` carries the per-model rollback STATE as the three capability
    // labels (design §6.2): stage1 / context / stage2 — each label shows
    // the model's ACTUAL capability, not "what was configured". Labels
    // derive from ROUTABLE (enabled) rows + the in-memory rollback-target
    // map. No-DB mode derives from the in-memory store instead (stage2 is
    // always ✗ there — the target table is DB-backed).
    let mut v = serde_json::to_value(state.rollback_stats.snapshot())
        .unwrap_or_else(|_| serde_json::json!({}));
    let pools: Vec<serde_json::Value> = match &state.db_pool {
        Some(db_pool) => match boom_routing::DeploymentStore::list_all_db(db_pool).await {
            Ok(rows) => {
                use std::collections::{BTreeMap, HashMap, HashSet};
                // Group RAW rows by model (expansion shows every row incl.
                // disabled, with its original declaration); label verdicts
                // use ENABLED rows only. has_rows/enabled_counts drive the
                // target-side stage2 labels (gone vs 0-instances).
                let mut by_model: BTreeMap<String, Vec<&boom_routing::DeploymentRow>> =
                    BTreeMap::new();
                let mut has_rows: HashSet<String> = HashSet::new();
                let mut enabled_counts: HashMap<String, usize> = HashMap::new();
                let mut target_declared: HashMap<String, bool> = HashMap::new();
                for r in &rows {
                    has_rows.insert(r.model_name.clone());
                    if r.enabled.unwrap_or(true) {
                        *enabled_counts.entry(r.model_name.clone()).or_insert(0) += 1;
                        if r.max_context_tokens.is_some() {
                            target_declared.insert(r.model_name.clone(), true);
                        }
                    }
                    by_model.entry(r.model_name.clone()).or_default().push(r);
                }
                by_model
                    .into_iter()
                    .map(|(model, rs)| {
                        let enabled_rows: Vec<&boom_routing::DeploymentRow> =
                            rs.iter().copied().filter(|r| r.enabled.unwrap_or(true)).collect();
                        let declared = declared_len(&enabled_rows);
                        pool_json(
                            &state,
                            &model,
                            enabled_rows.len(),
                            declared,
                            &has_rows,
                            &enabled_counts,
                            &target_declared,
                            rs.iter().map(|r| {
                                json!({
                                    "deployment_id": r.deployment_id.clone().unwrap_or_else(|| r.id.to_string()),
                                    "max_context_tokens": r.max_context_tokens,
                                    "enabled": r.enabled.unwrap_or(true),
                                })
                            }).collect(),
                        )
                    })
                    .collect()
            }
            Err(_) => Vec::new(),
        },
        // No-DB mode: derive pools from the in-memory store (YAML-built
        // providers). Rollback targets come from the YAML section too (the
        // mem map — the DB table is the authority only where a DB exists),
        // so stage2 labels compute exactly like the DB branch.
        None => {
            use std::collections::{HashMap, HashSet};
            let names = state.deployment_store.model_names();
            let mut has_rows: HashSet<String> = HashSet::new();
            let mut enabled_counts: HashMap<String, usize> = HashMap::new();
            let mut target_declared: HashMap<String, bool> = HashMap::new();
            for m in &names {
                has_rows.insert(m.clone());
                let providers = state.deployment_store.get_providers(m).unwrap_or_default();
                *enabled_counts.entry(m.clone()).or_insert(0) += providers.len();
                if providers.iter().any(|p| p.max_context_tokens().is_some()) {
                    target_declared.insert(m.clone(), true);
                }
            }
            names
                .iter()
                .map(|model| {
                    let providers = state
                        .deployment_store
                        .get_providers(model)
                        .unwrap_or_default();
                    let declared = providers
                        .iter()
                        .filter(|p| p.max_context_tokens().is_some())
                        .count();
                    pool_json(
                        &state,
                        model,
                        providers.len(),
                        declared,
                        &has_rows,
                        &enabled_counts,
                        &target_declared,
                        providers
                            .iter()
                            .map(|p| {
                                json!({
                                    "deployment_id": p.deployment_id().map(str::to_string),
                                    "max_context_tokens": p.max_context_tokens(),
                                    "enabled": true,
                                })
                            })
                            .collect(),
                    )
                })
                .collect()
        }
    };
    v["pools"] = json!(pools);
    Json(v).into_response()
}

/// Compose one pool's three-label JSON (rollback-design.md §6.2):
/// - stage1  ✓ ⇔ ≥2 routable instances (availability retry, no config
///   prerequisite — U16);
/// - context ✓ ⇔ stage1 ✓ && some declaration exists (declaration =
///   context capability proof; stage1 ✗ collapses context to ✗);
/// - stage2  ✓ ⇔ target configured && target pool has routable instances
///   (`plain` = target pool all-undeclared → plain policy ordering there);
///   ✗ reasons: unset / no_instances (rows exist, all disabled) / gone
///   (dangling target — direct DB writes only).
///   No-DB mode computes the same way: targets come from the YAML section
///   (mem map), pools from the in-memory store.
fn pool_json(
    state: &std::sync::Arc<DashboardState>,
    model: &str,
    routable: usize,
    declared: usize,
    has_rows: &std::collections::HashSet<String>,
    enabled_counts: &std::collections::HashMap<String, usize>,
    target_declared: &std::collections::HashMap<String, bool>,
    deployments: Vec<serde_json::Value>,
) -> serde_json::Value {
    let stage1_ok = routable >= 2;
    // Context-capability pool rescue (label states, rollback-design.md
    // §6.2): FULL = ≥2 declared instances (a context error anywhere has a
    // declared-tier retry); FALLBACK = ≤1 declared but multi-instance —
    // with the stage1 B-extension, context errors still get ONE
    // plain-ordered undeclared retry (heterogeneous pools: undeclared
    // siblings' real ceilings are unknown); NONE = single-instance pool
    // (no retry target exists, fallback or otherwise).
    let pool_rescue = if declared >= 2 {
        "full"
    } else if routable >= 2 {
        "fallback"
    } else {
        "none"
    };
    let context_ok = stage1_ok;
    let targets = state.deployment_store.rollback_targets_of(model);
    let target = targets.first().cloned(); // backward compat: first target for single-target checks
                                           // Multi-target capability (review 2026-11-30): the chain tries ANY
                                           // target in priority order (attempt.rs usable.find(gate)) — the label
                                           // must reflect that, not just the first entry. `plain` (rescue via an
                                           // all-undeclared target pool) only when EVERY usable target is
                                           // undeclared; any declared target offers the declared-tier path, which
                                           // is not the plain one-shot.
    let (stage2_ok, stage2_reason, stage2_plain) = if targets.is_empty() {
        (false, "unset", false)
    } else {
        let mut ok = false;
        let mut all_undeclared = true;
        for t in targets.iter().filter(|t| has_rows.contains(*t)) {
            if enabled_counts.get(t).copied().unwrap_or(0) > 0 {
                ok = true;
                if target_declared.get(t).copied().unwrap_or(false) {
                    all_undeclared = false;
                }
            }
        }
        if ok {
            (true, "", all_undeclared)
        } else {
            let any_rows = targets.iter().any(|t| has_rows.contains(t));
            if any_rows {
                (false, "no_instances", false)
            } else {
                (false, "gone", false)
            }
        }
    };
    // Cross-model context rescue (B ruling): ANY stage2-ok target can
    // rescue a context error — a declared target via its declared
    // instances, an all-undeclared target via the plain-ordered one-shot
    // (design §4.2). So cross_ok == stage2_ok.
    let cross_ok = stage2_ok;
    json!({
        "model": model,
        "stage1": {
            "ok": stage1_ok,
            "reason": if stage1_ok { "" } else { "single" },
        },
        "context": {
            "ok": context_ok,
            // "single" inherits stage1's unavailability; "none_declared"
            // only when stage1 is fine but the pool has no declarations.
            "reason": if context_ok { "" } else { "single" },
            // Label-state inputs (§6.2): pool_rescue =
            // full/fallback/none, cross_ok = context errors rescuable via
            // the target model.
            "pool_rescue": pool_rescue,
            "cross_ok": cross_ok,
        },
        "stage2": {
            "ok": stage2_ok,
            "reason": stage2_reason,
            "plain": stage2_plain,
        },
        "rollback_targets": targets,
        // Backward compat: first target (for single-target rendering paths).
        "rollback_target": target,
        "deployments": deployments,
    })
}

fn declared_len(rows: &[&boom_routing::DeploymentRow]) -> usize {
    rows.iter()
        .filter(|r| r.max_context_tokens.is_some())
        .count()
}
// ═══════════════════════════════════════════════════════════
// KVC Scheduler Stats (global counters, process lifetime)
// ═══════════════════════════════════════════════════════════

pub async fn get_kvc_scheduler_stats(
    _session: AdminSession,
    Extension(state): Extension<Arc<DashboardState>>,
) -> Response {
    // Snapshot serializes with field names total/affinity/cold/lowest_load/
    // rebalance. Invariant: total == affinity + cold + lowest_load + rebalance
    // (single-candidate short-circuits make no decision and are not counted).
    Json(json!(state.kvc_stats.snapshot())).into_response()
}

// ═══════════════════════════════════════════════════════════
// KVC Index (trie memory-state snapshot, point-in-time)
// ═══════════════════════════════════════════════════════════

pub async fn get_kvc_index_stats(
    _session: AdminSession,
    Extension(state): Extension<Arc<DashboardState>>,
) -> Response {
    // kv_index is an ArcSwap<Option<...>>: None = schedule_policy ≠ kvc_aware
    // (or no subsystem built). stats_snapshot() collects owned data — the
    // guard is dropped before the async config read below.
    let mut snap = {
        let guard = state.kv_index.load();
        let Some(idx) = (**guard).as_ref() else {
            return Json(json!({"enabled": false})).into_response();
        };
        serde_json::to_value(idx.stats_snapshot()).unwrap_or_else(|_| json!({}))
    };
    // TTL is process config (router_settings), not trie-owned state — merge
    // it here so the dashboard sees one coherent object. Config stores it as
    // f64 (whole seconds in practice) — emit integers for clean display.
    if let Ok(cfg) = state.config_view.config_json().await {
        if let Some(ttl) = cfg["router_settings"]["kvc_aware"]["router_ttl_secs"].as_f64() {
            snap["ttl_secs"] = if ttl.fract() == 0.0 {
                json!(ttl as u64)
            } else {
                json!(ttl)
            };
            // TTL=0 (or non-finite) disables time-based pruning: timestamps
            // are still maintained in the LRU, but no block will expire by
            // TTL under this mode. Report 0 pending instead of leaking the
            // raw LRU length (which equals the whole block count) to the UI.
            if !ttl.is_finite() || ttl <= 0.0 {
                snap["ttl_pending"] = json!(0);
            }
        }
    }
    if let Some(obj) = snap.as_object_mut() {
        obj.insert("enabled".to_string(), json!(true));
    }
    Json(snap).into_response()
}

// ═══════════════════════════════════════════════════════════
// KVC Hit Calibration (predicted trie hit vs actual cached_tokens)
// ═══════════════════════════════════════════════════════════

pub async fn get_kvc_calibration(
    _session: AdminSession,
    Extension(state): Extension<Arc<DashboardState>>,
    Query(q): Query<StatsRangeQuery>,
) -> Response {
    let parsed = match ResolvedRange::parse(&q) {
        Ok(p) => p,
        Err(e) => return Json(json!({"error": e})).into_response(),
    };
    // Calibration is a DB aggregation — the 1h in-memory shortcut does not
    // apply (logs live in boom_request_log only). SQL lives in boom-audit
    // (§3 table ownership).
    let window = parsed.resolved.to_window();
    let pool = match &state.db_pool {
        Some(p) => p,
        None => return Json(json!({"error": "Database not available"})).into_response(),
    };
    let from = window.from;
    let to = window.to;

    let calib = match boom_audit::analytics::query_kvc_calibration(pool, from, to).await {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("Failed to query kvc calibration: {}", e);
            return Json(json!({"error": e.to_string()})).into_response();
        }
    };
    let (cells, agg, excluded) = (calib.cells, calib.agg, calib.excluded);

    let n = agg.n.max(0) as u64;
    let avg_pred = if agg.sum_pred_input.unwrap_or(0) > 0 {
        agg.sum_pred_hit.unwrap_or(0) as f64 / agg.sum_pred_input.unwrap() as f64
    } else {
        0.0
    };
    let avg_actual = if agg.sum_actual_input.unwrap_or(0) > 0 {
        agg.sum_actual_hit.unwrap_or(0) as f64 / agg.sum_actual_input.unwrap() as f64
    } else {
        0.0
    };
    let over = agg.over_n.unwrap_or(0).max(0) as u64;
    let under = agg.under_n.unwrap_or(0).max(0) as u64;
    let diag = n.saturating_sub(over).saturating_sub(under);

    Json(json!({
        "window": window_json(&window),
        "grid": cells.iter().map(|c| json!({
            "pred_bin": c.pred_bin,
            "actual_bin": c.actual_bin,
            "n": c.n,
        })).collect::<Vec<_>>(),
        "summary": {
            "n": n,
            "avg_pred_ratio": avg_pred,
            "avg_actual_ratio": avg_actual,
            "over_n": over,
            "under_n": under,
            "diag_n": diag,
        },
        "excluded": excluded.max(0) as u64,
    }))
    .into_response()
}

// ═══════════════════════════════════════════════════════════
// Audit Log Drop Counter (channel full or batch INSERT failures)
// ═══════════════════════════════════════════════════════════

pub async fn get_audit_log_stats(
    _session: AdminSession,
    Extension(state): Extension<Arc<DashboardState>>,
) -> Response {
    let dropped = state
        .log_dropped
        .as_ref()
        .map(|c| c.dropped_count())
        .unwrap_or(0);
    let db_configured = state.log_dropped.is_some();
    Json(json!({
        "dropped": dropped,
        "db_configured": db_configured,
    }))
    .into_response()
}

// ═══════════════════════════════════════════════════════════
// Time-windowed Stats (Agent Statistics + Request Rate)
// ═══════════════════════════════════════════════════════════

use crate::stats_timeseries::{ResolvedRange, StatsRangeQuery, TimeWindow};

fn window_json(w: &TimeWindow) -> serde_json::Value {
    json!({
        "from": w.from.to_rfc3339(),
        "to": w.to.to_rfc3339(),
        "bucket_secs": w.bucket_secs,
    })
}

pub async fn get_request_rate_stats(
    _session: AdminSession,
    Extension(state): Extension<Arc<DashboardState>>,
    Query(q): Query<StatsRangeQuery>,
) -> Response {
    let parsed = match ResolvedRange::parse(&q) {
        Ok(p) => p,
        Err(e) => return Json(json!({"error": e})).into_response(),
    };

    if parsed.use_memory {
        let window = parsed.resolved.to_window();
        let all = state.request_rate.snapshot_all();
        let buckets = window.expected_buckets();
        // Minute epoch of each expected bucket — the tracker's buckets are
        // wall-clock minute-aligned tumbling counters, so peer snapshots can
        // be summed by minute. Only meaningful for the 1h window (60 × 1min).
        let expected_min: Vec<i64> = buckets.iter().map(|t| t.timestamp() / 60).collect();
        let first_min = expected_min.first().copied().unwrap_or(0);
        let expected_ts: Vec<String> = buckets.into_iter().map(|t| t.to_rfc3339()).collect();

        // Reshape per-deployment snapshots into per-model groups. Each model
        // group carries a fixed, alphabetically-ordered deployment_id list and
        // per-bucket segments aligned to that order — so the frontend can
        // render stacked bars with stable segment positions across buckets.
        let mut total_counts: Vec<u64> = vec![0u64; expected_ts.len()];
        // model -> (deployment_id -> bucket counts)
        let mut by_model: std::collections::BTreeMap<
            String,
            std::collections::HashMap<String, Vec<u64>>,
        > = std::collections::BTreeMap::new();

        for (dep_id, model, data) in all.into_iter() {
            // Tracker has exactly 60 buckets aligned to (now - 59min) .. now,
            // which matches the 1h TimeWindow's expected_buckets ordering.
            let counts: Vec<u64> = data.into_iter().map(|(_, c)| c).collect();
            if dep_id == "_total" {
                total_counts = counts;
                continue;
            }
            // Pad / truncate to expected length just in case.
            let mut v = counts;
            v.resize(expected_ts.len(), 0u64);
            // Series are attributed by the model name recorded at request
            // time (same value audit logs), NOT by reverse-looking-up the
            // live store — a deleted/renamed deployment would otherwise show
            // as "-" or flip between old/new names. All-zero series (traffic
            // aged out of the 60-min window) are dropped entirely.
            if v.iter().all(|&c| c == 0) {
                continue;
            }
            by_model.entry(model).or_default().insert(dep_id, v);
        }

        // Peer snapshots: minute-aligned buckets sum exactly by wall-clock
        // minute, so every dashboard renders the cluster total without
        // per-instance splits. Same display-only semantics as the in-flight
        // peers (≤3s stale); on any failure the chart stays local-only.
        if window.bucket_secs == 60 {
            if let Some(pool) = &state.db_pool {
                if let Ok(instances) = boom_state::registry::live_instances(
                    pool,
                    std::time::Duration::from_secs(boom_state::INSTANCE_TTL_SECS),
                )
                .await
                {
                    for inst in instances {
                        if inst.instance_id == *state.instance_id {
                            continue; // Self renders from live memory.
                        }
                        let Some(t) = inst.snapshot.as_deref().and_then(|s| {
                            serde_json::from_str::<boom_core::InstanceTelemetry>(s).ok()
                        }) else {
                            continue;
                        };
                        if t.rate_1h.base_min == 0 {
                            continue; // Writer predates the rate histogram.
                        }
                        for (dep_id, series) in &t.rate_1h.series {
                            let n = series.counts.len();
                            for (i, &c) in series.counts.iter().enumerate() {
                                if c == 0 {
                                    continue;
                                }
                                let min =
                                    t.rate_1h.base_min.saturating_sub((n - 1 - i) as u64) as i64;
                                // The 1h window is [now-60min, now) while the
                                // tracker's newest bucket is the current wall
                                // minute — the local pass zips tracker bucket
                                // k onto slot k, so wall-minute data renders
                                // one slot early. Mirror that exactly: a peer
                                // minute maps to (min - 1)'s slot, or local
                                // and peer views disagree by one bucket.
                                let pos = min - first_min - 1;
                                if pos < 0 || pos as usize >= expected_min.len() {
                                    continue;
                                }
                                let entry = by_model
                                    .entry(series.model.clone())
                                    .or_default()
                                    .entry(dep_id.clone())
                                    .or_insert_with(|| vec![0u64; expected_min.len()]);
                                entry[pos as usize] += c;
                                total_counts[pos as usize] += c;
                            }
                        }
                    }
                }
            }
        }
        // Peer traffic aged out of the window can leave all-zero series —
        // drop them like the local pass does.
        by_model.retain(|_, deps| {
            deps.retain(|_, v| !v.iter().all(|&c| c == 0));
            !deps.is_empty()
        });

        let mut charts: Vec<serde_json::Value> = Vec::new();

        // _total first — single color, no segments.
        charts.push(json!({
            "model": "ALL",
            "deployment_id": "_total",
            "events": build_rate_events_simple(&expected_ts, &total_counts),
        }));

        for (model, dep_counts) in by_model.iter() {
            // Fixed segment order: deployment_id alphabetical. Stable across
            // buckets and across reloads.
            let mut dep_order: Vec<String> = dep_counts.keys().cloned().collect();
            dep_order.sort();
            let segments_per_dep: Vec<(String, &Vec<u64>)> = dep_order
                .iter()
                .map(|d| (d.clone(), dep_counts.get(d).unwrap()))
                .collect();
            charts.push(json!({
                "model": model,
                "deployments": dep_order,
                "events": build_rate_events_segmented(&expected_ts, &segments_per_dep),
            }));
        }

        return Json(json!({
            "window": window_json(&window),
            "charts": charts,
        }))
        .into_response();
    }

    let window = parsed.resolved.to_window();
    let pool = match &state.db_pool {
        Some(p) => p,
        None => return Json(json!({"error": "Database not available"})).into_response(),
    };

    let bucket_secs = window.bucket_secs;
    let from = window.from;
    let to = window.to;
    let from_epoch = from.timestamp();

    // SQL lives in boom-audit (§3 table ownership).
    let rows_res =
        boom_audit::analytics::query_request_rate_buckets(pool, from_epoch, bucket_secs, from, to)
            .await;

    let rows = match rows_res {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("Failed to query request_rate stats: {}", e);
            return Json(json!({"error": e.to_string()})).into_response();
        }
    };

    let expected: Vec<i64> = window
        .expected_buckets()
        .into_iter()
        .map(|t| t.timestamp())
        .collect();

    // Group by model → deployment_id → bucket count. Deployments are ordered
    // alphabetically per model so stacked-bar segment positions are stable.
    // Attribution uses the model_name logged at request time (immutable
    // fact), NOT a reverse lookup against the live store — deleted/renamed
    // models keep their historical series under the name they served under.
    let mut total_by_bucket: std::collections::HashMap<i64, i64> = std::collections::HashMap::new();
    // model -> (deployment_id -> (bucket_epoch -> count))
    let mut by_model: std::collections::BTreeMap<
        String,
        std::collections::HashMap<String, std::collections::HashMap<i64, i64>>,
    > = std::collections::BTreeMap::new();

    for row in rows {
        by_model
            .entry(row.model_name)
            .or_default()
            .entry(row.deployment_id)
            .or_default()
            .insert(row.bucket_epoch, row.total);
        *total_by_bucket.entry(row.bucket_epoch).or_insert(0) += row.total;
    }

    let mut charts: Vec<serde_json::Value> = Vec::new();

    // _total first — single color, no segments.
    charts.push(json!({
        "model": "ALL",
        "deployment_id": "_total",
        "events": build_rate_events(&expected, &total_by_bucket),
    }));

    for (model, dep_map) in by_model.iter() {
        let mut dep_order: Vec<String> = dep_map.keys().cloned().collect();
        dep_order.sort();
        // For each expected bucket, build a segment array in dep_order.
        let events: Vec<serde_json::Value> = expected
            .iter()
            .map(|ep| {
                let ts = chrono::DateTime::<chrono::Utc>::from_timestamp(*ep, 0)
                    .unwrap_or_else(chrono::Utc::now);
                let segments: Vec<serde_json::Value> = dep_order
                    .iter()
                    .map(|d| {
                        let cnt = dep_map.get(d).and_then(|m| m.get(ep)).copied().unwrap_or(0);
                        json!({ "deployment_id": d, "count": cnt })
                    })
                    .collect();
                json!({ "ts": ts.to_rfc3339(), "segments": segments })
            })
            .collect();
        charts.push(json!({
            "model": model,
            "deployments": dep_order,
            "events": events,
        }));
    }

    Json(json!({
        "window": window_json(&window),
        "charts": charts,
    }))
    .into_response()
}

fn build_rate_events(
    expected: &[i64],
    counts: &std::collections::HashMap<i64, i64>,
) -> Vec<serde_json::Value> {
    expected
        .iter()
        .map(|ep| {
            let ts = chrono::DateTime::<chrono::Utc>::from_timestamp(*ep, 0)
                .unwrap_or_else(chrono::Utc::now);
            json!({
                "ts": ts.to_rfc3339(),
                "count": counts.get(ep).copied().unwrap_or(0),
            })
        })
        .collect()
}

/// Build events for the _total chart (no segments).
fn build_rate_events_simple(expected_ts: &[String], counts: &[u64]) -> Vec<serde_json::Value> {
    expected_ts
        .iter()
        .enumerate()
        .map(|(i, ts)| {
            let c = counts.get(i).copied().unwrap_or(0);
            json!({ "ts": ts, "count": c })
        })
        .collect()
}

/// Build events for a per-model chart with per-deployment segments.
/// `segments_per_dep` is an ordered list of (deployment_id, per-bucket counts);
/// the order is the fixed segment order used across all buckets.
fn build_rate_events_segmented(
    expected_ts: &[String],
    segments_per_dep: &[(String, &Vec<u64>)],
) -> Vec<serde_json::Value> {
    expected_ts
        .iter()
        .enumerate()
        .map(|(i, ts)| {
            let segs: Vec<serde_json::Value> = segments_per_dep
                .iter()
                .map(|(dep, counts)| {
                    let c = counts.get(i).copied().unwrap_or(0);
                    json!({ "deployment_id": dep, "count": c })
                })
                .collect();
            json!({ "ts": ts, "segments": segs })
        })
        .collect()
}

// ═══════════════════════════════════════════════════════════
// Agent Stats (client-type breakdown)
// ═══════════════════════════════════════════════════════════

pub async fn get_agent_stats(
    _session: AdminSession,
    Extension(state): Extension<Arc<DashboardState>>,
    Query(q): Query<StatsRangeQuery>,
) -> Response {
    let parsed = match ResolvedRange::parse(&q) {
        Ok(p) => p,
        Err(e) => return Json(json!({"error": e})).into_response(),
    };

    if parsed.use_memory {
        let snap = state.agent_stats.snapshot();
        let window = parsed.resolved.to_window();
        let expected_ts: Vec<String> = window
            .expected_buckets()
            .into_iter()
            .map(|t| t.to_rfc3339())
            .collect();
        // Tracker has 60 buckets aligned to (now - 59min) .. now; pair each by index.
        let events: Vec<serde_json::Value> = snap
            .events
            .into_iter()
            .enumerate()
            .map(|(i, b)| {
                json!({
                    "ts": expected_ts.get(i).cloned().unwrap_or_default(),
                    "total": b.total,
                    "anthropic": b.anthropic,
                    "input_tokens_total": b.input_tokens_total,
                    "input_tokens_anthropic": b.input_tokens_anthropic,
                    "output_tokens_total": b.output_tokens_total,
                    "output_tokens_anthropic": b.output_tokens_anthropic,
                })
            })
            .collect();
        return Json(json!({
            "window": window_json(&window),
            "events": events,
            "summary": serde_json::to_value(&snap.summary).unwrap_or_default(),
        }))
        .into_response();
    }

    let window = parsed.resolved.to_window();
    let pool = match &state.db_pool {
        Some(p) => p,
        None => return Json(json!({"error": "Database not available"})).into_response(),
    };

    let bucket_secs = window.bucket_secs;
    let from = window.from;
    let to = window.to;
    let from_epoch = from.timestamp();

    // SQL lives in boom-audit (§3 table ownership).
    let rows_res =
        boom_audit::analytics::query_agent_buckets(pool, from_epoch, bucket_secs, from, to).await;

    let rows = match rows_res {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("Failed to query agent stats: {}", e);
            return Json(json!({"error": e.to_string()})).into_response();
        }
    };

    let by_epoch: std::collections::HashMap<i64, boom_audit::analytics::AgentBucketRow> =
        rows.into_iter().map(|r| (r.bucket_epoch, r)).collect();

    let mut events: Vec<serde_json::Value> = Vec::new();
    let mut total: u64 = 0;
    let mut anthropic: u64 = 0;
    let mut input_tokens_total: u64 = 0;
    let mut input_tokens_anthropic: u64 = 0;
    let mut output_tokens_total: u64 = 0;
    let mut output_tokens_anthropic: u64 = 0;
    for ts in window.expected_buckets() {
        let ep = ts.timestamp();
        let (t, a, it, ia, ot, oa) = match by_epoch.get(&ep) {
            Some(r) => (
                r.total as u64,
                r.anthropic as u64,
                r.input_tokens_total as u64,
                r.input_tokens_anthropic as u64,
                r.output_tokens_total as u64,
                r.output_tokens_anthropic as u64,
            ),
            None => (0, 0, 0, 0, 0, 0),
        };
        total += t;
        anthropic += a;
        input_tokens_total += it;
        input_tokens_anthropic += ia;
        output_tokens_total += ot;
        output_tokens_anthropic += oa;
        events.push(json!({
            "ts": ts.to_rfc3339(),
            "total": t,
            "anthropic": a,
            "input_tokens_total": it,
            "input_tokens_anthropic": ia,
            "output_tokens_total": ot,
            "output_tokens_anthropic": oa,
        }));
    }
    let ratio = if total == 0 {
        0.0
    } else {
        anthropic as f64 / total as f64
    };
    let input_token_ratio = if input_tokens_total == 0 {
        0.0
    } else {
        input_tokens_anthropic as f64 / input_tokens_total as f64
    };
    let output_token_ratio = if output_tokens_total == 0 {
        0.0
    } else {
        output_tokens_anthropic as f64 / output_tokens_total as f64
    };

    Json(json!({
        "window": window_json(&window),
        "events": events,
        "summary": {
            "total": total,
            "anthropic": anthropic,
            "ratio": ratio,
            "input_tokens_total": input_tokens_total,
            "input_tokens_anthropic": input_tokens_anthropic,
            "input_token_ratio": input_token_ratio,
            "output_tokens_total": output_tokens_total,
            "output_tokens_anthropic": output_tokens_anthropic,
            "output_token_ratio": output_token_ratio,
        },
    }))
    .into_response()
}

// ═══════════════════════════════════════════════════════════
// Rate Limit Window Reset
// ═══════════════════════════════════════════════════════════

/// POST /admin/limits/reset/{key_hash} — clear all rate limit windows for one key.
/// DB-authoritative: deletes the shared counter rows (dashboard reads them
/// directly) and broadcasts a revision bump so every instance drops its
/// in-memory counters. Cumulative metering is deliberately untouched.
pub async fn reset_limits_for_key(
    _session: AdminSession,
    Extension(state): Extension<Arc<DashboardState>>,
    Path(key_hash): Path<String>,
) -> Response {
    tracing::info!(key_hash = %key_hash, "Admin resetting rate limit windows for key");
    let cleared = match &state.db_pool {
        Some(pool) => {
            // A team plan that is itself over a window limit would keep this
            // key blocked after deleting only the key's own rows — cascade the
            // team-plan windows when that layer is what is exceeded.
            let mut team_ids: Vec<String> = Vec::new();
            if let Ok(Some(row)) = fetch_key_row_by_hash(pool, &key_hash).await {
                if let Ok(inputs) =
                    load_limit_eval_inputs(pool, std::slice::from_ref(&row)).await
                {
                    let fallback = state.plan_store.fallback();
                    let eval =
                        evaluate_key_limits(&state.plan_store, &fallback, &inputs, &row);
                    if eval
                        .windows
                        .iter()
                        .any(|w| w.scope == "team_plan" && w.exceeded)
                    {
                        if let Some(tid) =
                            row.team_id.as_deref().filter(|t| !t.is_empty())
                        {
                            team_ids.push(tid.to_string());
                        }
                    }
                }
            }
            let key_hashes = [key_hash.clone()];
            match state
                .limiter
                .reset_windows_for_keys_db(pool, &key_hashes, &team_ids)
                .await
            {
                Ok((db_deleted, local_cleared)) => db_deleted.max(local_cleared as u64),
                Err(e) => {
                    tracing::error!(key_hash = %key_hash, error = %e, "reset_limits_for_key failed");
                    return (
                        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({"ok": false, "error": format!("Reset failed: {}", e)})),
                    )
                        .into_response();
                }
            }
        }
        None => state.limiter.clear_for_key(&key_hash) as u64,
    };
    Json(json!({
        "ok": true,
        "cleared": cleared,
        "message": format!("Cleared {} window counter(s) for key '{}'", cleared, key_hash)
    }))
    .into_response()
}

/// POST /admin/limits/reset — clear all rate limit windows for all keys.
/// DB-authoritative (see `reset_limits_for_key`). Only sliding windows;
/// cumulative metering (spend / budget enforcement) is deliberately untouched.
pub async fn reset_limits_all(
    _session: AdminSession,
    Extension(state): Extension<Arc<DashboardState>>,
) -> Response {
    tracing::info!("Admin resetting ALL rate limit windows");
    let cleared = match &state.db_pool {
        Some(pool) => match state.limiter.reset_all_windows_db(pool).await {
            Ok((db_deleted, local_cleared)) => db_deleted.max(local_cleared as u64),
            Err(e) => {
                tracing::error!(error = %e, "reset_limits_all failed");
                return (
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"ok": false, "error": format!("Reset failed: {}", e)})),
                )
                    .into_response();
            }
        },
        None => state.limiter.clear_all_windows() as u64,
    };
    Json(json!({
        "ok": true,
        "cleared": cleared,
        "message": format!("Cleared all {} window counter(s)", cleared)
    }))
    .into_response()
}

/// GET /admin/limits/limited — full in-window usage view of every key that is
/// currently limited (window, plan total, or budget layer). Same evaluation
/// as the keys table / request path (`check_plan_limits`).
pub async fn get_limited_keys(
    _session: AdminSession,
    Extension(state): Extension<Arc<DashboardState>>,
) -> Response {
    let db_pool = match &state.db_pool {
        Some(pool) => pool,
        None => {
            return Json(json!({"error": "Database not available"})).into_response();
        }
    };
    let rows = match fetch_all_key_rows(db_pool).await {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("get_limited_keys query failed: {}", e);
            return (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "Internal error",
            )
                .into_response();
        }
    };
    let inputs = match load_limit_eval_inputs(db_pool, &rows).await {
        Ok(i) => i,
        Err(e) => {
            tracing::error!("get_limited_keys quota query failed: {}", e);
            return (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "Internal error",
            )
                .into_response();
        }
    };
    let fallback = state.plan_store.fallback();

    let mut entries: Vec<(f64, u64, String, Value)> = Vec::new();
    for r in &rows {
        let eval = evaluate_key_limits(&state.plan_store, &fallback, &inputs, r);
        let reasons = limited_reasons(eval.window_limited, eval.total_limited, eval.budget_limited);
        if reasons.is_empty() {
            continue;
        }
        let token_prefix = format!("{}...", &r.token[..8.min(r.token.len())]);
        let explicit = state.plan_store.get_plan_name_explicit(&r.token);
        let plan_name = match &explicit {
            Some(Some(n)) => Some(n.clone()),
            None => state.plan_store.get_default_plan_name(),
            Some(None) => None,
        };
        let key_scope = boom_limiter::QuotaScope::Key {
            key_hash: r.token.clone(),
        };
        let cum_db = inputs.cumulative.get(&key_scope);
        let mut windows = eval.windows.clone();
        windows.sort_by(|a, b| {
            b.exceeded
                .cmp(&a.exceeded)
                .then_with(|| b.utilization.total_cmp(&a.utilization))
                .then_with(|| b.window_secs.cmp(&a.window_secs))
        });
        let windows_json: Vec<Value> = windows.iter().map(eval_window_json).collect();

        let budget_json = if eval.budget_eligible
            && r.max_budget.is_some_and(|b| b.is_finite() && b > 0.0)
        {
            let (spend_micros, scope) = budget_spend_for_key(r, cum_db, inputs.now);
            let budget_micros = (r.max_budget.unwrap_or(0.0) * 1_000_000.0).round() as i64;
            Some(json!({
                "max_budget": r.max_budget,
                "spend": micros_to_cost_string(spend_micros),
                "scope": scope,
                "exceeded": spend_micros as i64 >= budget_micros,
            }))
        } else {
            None
        };

        let utilization = eval.primary.as_ref().map(|w| w.utilization).unwrap_or(0.0);
        let counts = eval.primary.as_ref().map(|w| w.counts).unwrap_or(0);
        let value = json!({
            "token_prefix": token_prefix,
            "token_hash": r.token,
            "key_name": r.key_name,
            "key_alias": r.key_alias,
            "key_prefix": r.key_prefix,
            "user_id": r.user_id,
            "team_id": r.team_id,
            "plan_name": plan_name,
            "team_plan_name": eval.team_plan_name,
            "limited_by": reasons.join("+"),
            "limited_reasons": reasons,
            "windows": windows_json,
            "plan_total": if eval.plan_total.has_limits() {
                Some(plan_total_json(&eval.plan_total))
            } else {
                None
            },
            "budget": budget_json,
        });
        entries.push((utilization, counts, r.token.clone(), value));
    }

    entries.sort_by(|a, b| {
        b.0.total_cmp(&a.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    let keys: Vec<Value> = entries.into_iter().map(|(_, _, _, v)| v).collect();
    Json(json!({
        "total": keys.len(),
        "keys": keys,
    }))
    .into_response()
}

/// POST /admin/limits/reset-limited — clear the sliding-window counters of
/// every currently limited key (plus any team-plan namespace whose windows
/// are exceeded). Cumulative metering (plan totals / budget) is deliberately
/// untouched, so keys limited only by `total`/`budget` stay limited.
pub async fn reset_limited_keys(
    _session: AdminSession,
    Extension(state): Extension<Arc<DashboardState>>,
) -> Response {
    let db_pool = match &state.db_pool {
        Some(pool) => pool,
        None => {
            return Json(json!({"error": "Database not available"})).into_response();
        }
    };
    let rows = match fetch_all_key_rows(db_pool).await {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("reset_limited_keys query failed: {}", e);
            return (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"ok": false, "error": format!("Reset failed: {}", e)})),
            )
                .into_response();
        }
    };
    let inputs = match load_limit_eval_inputs(db_pool, &rows).await {
        Ok(i) => i,
        Err(e) => {
            tracing::error!("reset_limited_keys quota query failed: {}", e);
            return (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"ok": false, "error": format!("Reset failed: {}", e)})),
            )
                .into_response();
        }
    };
    let fallback = state.plan_store.fallback();
    let mut key_hashes: Vec<String> = Vec::new();
    let mut team_ids: Vec<String> = Vec::new();
    for r in &rows {
        let eval = evaluate_key_limits(&state.plan_store, &fallback, &inputs, r);
        let reasons = limited_reasons(eval.window_limited, eval.total_limited, eval.budget_limited);
        if reasons.is_empty() {
            continue;
        }
        key_hashes.push(r.token.clone());
        if eval
            .windows
            .iter()
            .any(|w| w.scope == "team_plan" && w.exceeded)
        {
            if let Some(tid) = r.team_id.as_deref().filter(|t| !t.is_empty()) {
                team_ids.push(tid.to_string());
            }
        }
    }
    team_ids.sort_unstable();
    team_ids.dedup();

    if key_hashes.is_empty() {
        return Json(json!({
            "ok": true,
            "reset_keys": 0,
            "reset_teams": 0,
            "cleared": 0,
            "message": "No limited keys to reset"
        }))
        .into_response();
    }
    tracing::info!(
        keys = key_hashes.len(),
        teams = team_ids.len(),
        "Admin resetting rate limit windows for limited keys"
    );
    match state
        .limiter
        .reset_windows_for_keys_db(db_pool, &key_hashes, &team_ids)
        .await
    {
        Ok((db_deleted, local_cleared)) => {
            let cleared = db_deleted.max(local_cleared as u64);
            Json(json!({
                "ok": true,
                "reset_keys": key_hashes.len(),
                "reset_teams": team_ids.len(),
                "cleared": cleared,
                "message": format!(
                    "Cleared {} window counter(s) for {} limited key(s)",
                    cleared, key_hashes.len()
                )
            }))
            .into_response()
        }
        Err(e) => {
            tracing::error!(error = %e, "reset_limited_keys failed");
            (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"ok": false, "error": format!("Reset failed: {}", e)})),
            )
                .into_response()
        }
    }
}

// ═══════════════════════════════════════════════════════════
// Debug Error Recording
// ═══════════════════════════════════════════════════════════
// Always compiled — no compile-time gate on the debug workflow.

pub async fn get_debug_status(
    _session: AdminSession,
    Extension(state): Extension<Arc<DashboardState>>,
) -> Json<Value> {
    Json(json!({
        "enabled": state.debug_store.is_enabled(),
        "entries": state.debug_store.len(),
    }))
}

#[derive(Debug, Deserialize)]
pub struct DebugToggleRequest {
    pub enabled: bool,
}

pub async fn toggle_debug(
    _session: AdminSession,
    Extension(state): Extension<Arc<DashboardState>>,
    Json(req): Json<DebugToggleRequest>,
) -> Json<Value> {
    state.debug_store.set_enabled(req.enabled);
    // Debug mode only drives the in-memory DebugErrorStore (upstream error
    // bodies + block-rule evidence, per-key FIFO). It must NOT touch the
    // prompt-log config: raw upstream exchange recording is solely owned by
    // `prompt_log.capture_raw_upstream` — coupling them here silently enabled
    // full request-body capture for every request while debugging.
    tracing::info!(
        enabled = req.enabled,
        "Debug toggled (debug error recording only)"
    );
    Json(json!({
        "ok": true,
        "enabled": req.enabled,
    }))
}

pub async fn get_debug_error(
    _session: AdminSession,
    Extension(state): Extension<Arc<DashboardState>>,
    Path(request_id): Path<String>,
) -> Response {
    match state.debug_store.get(&request_id) {
        Some(entry) => Json(json!({"debug_error": entry})).into_response(),
        None => (
            axum::http::StatusCode::NOT_FOUND,
            "Debug entry not found (not recorded or expired)",
        )
            .into_response(),
    }
}

// ═══════════════════════════════════════════════════════════
// Hot-Reload Config
// ═══════════════════════════════════════════════════════════

pub async fn reload_config(
    _session: AdminSession,
    Extension(state): Extension<Arc<DashboardState>>,
) -> Response {
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();

    if state
        .admin_tx
        .send(crate::state::AdminCommand::ReloadConfig { reply: reply_tx })
        .await
        .is_err()
    {
        return (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "Admin command handler unavailable",
        )
            .into_response();
    }

    match reply_rx.await {
        Ok(Ok(msg)) => Json(json!({"ok": true, "message": msg})).into_response(),
        Ok(Err(msg)) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, msg).into_response(),
        Err(_) => (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "Admin command handler dropped reply",
        )
            .into_response(),
    }
}

// ═══════════════════════════════════════════════════════════
// Config Page (read full config + surgical section update)
// ═══════════════════════════════════════════════════════════

/// GET /admin/config — return the live in-memory config as JSON.
/// Sensitive fields (`master_key`, `database_url`, `api_key`, `aws_*_key`)
/// are masked to null by boom-main before serialization.
///
/// Reads through `ConfigViewApi` (direct, NOT the AdminCommand channel):
/// the serialized channel let one stuck write wedge every config-page
/// load — reads have no ordering requirement against writes.
pub async fn get_config(
    _session: AdminSession,
    Extension(state): Extension<Arc<DashboardState>>,
) -> Response {
    match state.config_view.config_json().await {
        Ok(value) => Json(value).into_response(),
        Err(msg) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, msg).into_response(),
    }
}

/// GET /admin/config/schema — return the field manifest (declarative UI schema).
/// Transparent passthrough of `boom_config::manifest::*`. See CLAUDE.md §9.
/// Direct read, same rationale as `get_config`.
pub async fn get_config_schema(
    _session: AdminSession,
    Extension(state): Extension<Arc<DashboardState>>,
) -> Response {
    Json(state.config_view.config_schema_json()).into_response()
}

/// GET /admin/config/export — download the full current config as YAML.
/// The document carries real secrets (api_key, master_key) from the DB and
/// the raw YAML — it is a recovery artifact, not a display view (that's
/// GetConfig, which masks). Frontend turns it into a Blob download.
pub async fn export_config(
    _session: AdminSession,
    Extension(state): Extension<Arc<DashboardState>>,
) -> Response {
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    if state
        .admin_tx
        .send(crate::state::AdminCommand::ExportConfig { reply: reply_tx })
        .await
        .is_err()
    {
        return (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "Admin command handler unavailable",
        )
            .into_response();
    }
    match reply_rx.await {
        Ok(Ok(yaml)) => Json(json!({
            "filename": "config.yaml",
            "content": yaml,
            "mime": "application/yaml",
        }))
        .into_response(),
        Ok(Err(msg)) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, msg).into_response(),
        Err(_) => (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "Admin command handler dropped reply",
        )
            .into_response(),
    }
}

/// POST /admin/config/writeback — write the full current config to the
/// startup YAML file (rolls a `.bak` first). Manual snapshot refresh for
/// rollback/disaster recovery; the file goes stale as soon as it returns.
pub async fn writeback_config(
    _session: AdminSession,
    Extension(state): Extension<Arc<DashboardState>>,
) -> Response {
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    if state
        .admin_tx
        .send(crate::state::AdminCommand::WriteBackConfig { reply: reply_tx })
        .await
        .is_err()
    {
        return (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "Admin command handler unavailable",
        )
            .into_response();
    }
    match reply_rx.await {
        Ok(Ok(msg)) => Json(json!({"ok": true, "message": msg})).into_response(),
        Ok(Err(msg)) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, msg).into_response(),
        Err(_) => (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "Admin command handler dropped reply",
        )
            .into_response(),
    }
}

/// PUT /admin/config — surgical or batched config path update.
/// Accepts either `{ "path": "dotted.path", "value": <json> }` or
/// `{ "patches": [{ "path": "dotted.path", "value": <json> }, ...] }`.
/// Validates in memory before writing, then triggers a single reload.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct ConfigPatchEntry {
    pub path: String,
    pub value: serde_json::Value,
}

#[derive(Debug, serde::Deserialize)]
#[serde(untagged)]
pub enum UpdateConfigBody {
    Single(ConfigPatchEntry),
    Batch { patches: Vec<ConfigPatchEntry> },
}

impl UpdateConfigBody {
    fn into_patches(self) -> Vec<(String, serde_json::Value)> {
        match self {
            Self::Single(entry) => vec![(entry.path, entry.value)],
            Self::Batch { patches } => patches.into_iter().map(|e| (e.path, e.value)).collect(),
        }
    }
}

pub async fn update_config(
    _session: AdminSession,
    Extension(state): Extension<Arc<DashboardState>>,
    axum::Json(body): axum::Json<UpdateConfigBody>,
) -> Response {
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    if state
        .admin_tx
        .send(crate::state::AdminCommand::UpdateConfigSections {
            patches: body.into_patches(),
            reply: reply_tx,
        })
        .await
        .is_err()
    {
        return (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "Admin command handler unavailable"})),
        )
            .into_response();
    }
    match reply_rx.await {
        Ok(Ok(msg)) => Json(json!({"ok": true, "message": msg})).into_response(),
        Ok(Err(msg)) => {
            let status = if msg.starts_with("Failed to read config:")
                || msg.starts_with("Failed to write config:")
                || msg.starts_with("Saved but reload failed:")
            {
                axum::http::StatusCode::INTERNAL_SERVER_ERROR
            } else {
                axum::http::StatusCode::BAD_REQUEST
            };
            (status, Json(json!({"error": msg}))).into_response()
        }
        Err(_) => (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "Admin command handler dropped reply"})),
        )
            .into_response(),
    }
}

// ═══════════════════════════════════════════════════════════
// Prompt Log Controls
// ═══════════════════════════════════════════════════════════

pub async fn get_prompt_log_status(
    _session: AdminSession,
    Extension(state): Extension<Arc<DashboardState>>,
) -> Json<Value> {
    let cfg = state.prompt_log_query.config_snapshot();
    Json(json!({
        "enabled": cfg.enabled,
        "excluded_keys": cfg.excluded_keys,
        "excluded_teams": cfg.excluded_teams,
        // Effective retention policy: the DB-adopted global value in DB
        // mode, the YAML value in no-DB mode. Rendered by the Logs page
        // retention form.
        "retention": cfg.retention,
    }))
}

/// PUT `/admin/prompt-log-retention` — replace the DB-authoritative
/// retention policy (`boom_config` KV `prompt_log_retention`; the YAML
/// `retention` section is seed-only). The write is owned by boom-main via
/// the AdminCommand channel (the writer handle lives in AppState).
/// Values are validated at this API boundary (the YAML path stays lenient
/// for back-compat; the API must not persist junk). CATEGORY_PROMPTLOG
/// broadcast: every instance re-adopts the policy on its next poll (≤5s)
/// and enforces it against its own local segment directory. No-DB mode
/// rejects here: YAML is the authority there.
#[derive(Debug, Deserialize)]
pub struct SetPromptLogRetentionRequest {
    /// Master switch: false = never age (unbounded growth, the default).
    #[serde(default)]
    pub enabled: bool,
    /// 0 disables time-based aging.
    pub max_age_days: u64,
    /// 0 = unlimited total size cap.
    pub max_total_gb: u64,
    /// 0 disables the disk watermark; 100 never triggers.
    pub disk_pct_watermark: u8,
}

pub async fn set_prompt_log_retention(
    _session: AdminSession,
    Extension(state): Extension<Arc<DashboardState>>,
    Json(req): Json<SetPromptLogRetentionRequest>,
) -> Response {
    if state.db_pool.is_none() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": "Database not available — the retention policy is DB-backed; \
                          edit the prompt_log.retention section in YAML for no-DB mode"
            })),
        )
            .into_response();
    }
    let retention = boom_promptlog::RetentionConfig {
        enabled: req.enabled,
        max_age_days: req.max_age_days,
        max_total_gb: req.max_total_gb,
        disk_pct_watermark: req.disk_pct_watermark,
    };
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    if state
        .admin_tx
        .send(crate::state::AdminCommand::SetPromptLogRetention {
            retention,
            reply: reply_tx,
        })
        .await
        .is_err()
    {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "Admin command handler unavailable"})),
        )
            .into_response();
    }
    match reply_rx.await {
        Ok(Ok(v)) => Json(json!({"ok": true, "retention": v})).into_response(),
        Ok(Err(msg)) => (StatusCode::BAD_REQUEST, Json(json!({"error": msg}))).into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "Admin command handler dropped reply"})),
        )
            .into_response(),
    }
}

/// GET `/admin/request-log/retention` — the DB-authoritative audit-log
/// retention/partitioning policy plus the live partition status probed from
/// the shared schema (`boom_audit::retention::partition_status`). Rendered
/// by the analytics board's audit-retention card.
pub async fn get_request_log_retention(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
) -> Response {
    let Some(db_pool) = &state.db_pool else {
        return Json(json!({
            "enabled": false,
            "max_age_days": 30,
            "supported": false,
            "partitioned": false,
            "partitions": [],
        }))
        .into_response();
    };
    let config = boom_audit::RetentionConfig::from_kv(
        crate::config_kv::get_value(db_pool, crate::config_kv::REQUEST_LOG_RETENTION)
            .await
            .unwrap_or(None),
    );
    let (supported, partitioned, partitions) =
        match boom_audit::partition_status(db_pool).await {
            Ok(s) => (s.supported, s.partitioned, s.partitions),
            Err(e) => {
                tracing::warn!("request-log partition status probe failed: {}", e);
                (true, false, Vec::new())
            }
        };
    Json(json!({
        "enabled": config.enabled,
        "max_age_days": config.max_age_days,
        "supported": supported,
        "partitioned": partitioned,
        "partitions": partitions,
    }))
    .into_response()
}

/// PUT `/admin/request-log/retention` — replace the DB-authoritative
/// audit-log retention/partitioning policy (`boom_config` KV
/// `request_log_retention`). Straight KV write + CATEGORY_REQUESTLOG_RETENTION
/// bump: there is no per-instance in-memory policy to swap (each instance's
/// reconciler re-reads the KV every cycle and on the bump), so no
/// AdminCommand round-trip is needed — the `decision_base` precedent.
/// Schema changes (partition migration / aging) are advisory-lock coordinated
/// inside boom-audit, so peers need only re-read promptly. No-DB mode
/// rejects: the plain table has nothing to age.
#[derive(Debug, Deserialize)]
pub struct SetRequestLogRetentionRequest {
    /// Master switch: false = leave the plain table alone (the default).
    #[serde(default)]
    pub enabled: bool,
    /// Partitioned visibility window in days (clamped 1..=3650 by
    /// `RetentionConfig::from_kv` on every reader).
    pub max_age_days: i64,
}

pub async fn set_request_log_retention(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Json(req): Json<SetRequestLogRetentionRequest>,
) -> Response {
    let db_pool = match &state.db_pool {
        Some(pool) => pool,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": "Database not available — the retention policy is DB-backed"
                })),
            )
                .into_response()
        }
    };
    let max_age_days = req.max_age_days.clamp(1, 3650);
    match crate::config_kv::set_value(
        db_pool,
        crate::config_kv::REQUEST_LOG_RETENTION,
        serde_json::json!({"enabled": req.enabled, "max_age_days": max_age_days}),
    )
    .await
    {
        Ok(()) => {
            boom_state::revision::bump_best_effort(db_pool, boom_state::CATEGORY_REQUESTLOG_RETENTION)
                .await;
            tracing::info!(
                enabled = req.enabled,
                max_age_days,
                "Request-log retention policy updated"
            );
            Json(json!({
                "ok": true,
                "enabled": req.enabled,
                "max_age_days": max_age_days,
            }))
            .into_response()
        }
        Err(e) => {
            tracing::error!("set_request_log_retention failed: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "Internal error"})),
            )
                .into_response()
        }
    }
}

/// POST `/admin/prompt-log/otlp-ping` — probe a remote OTLP collector.
/// Body: `{ "endpoint": "...", "headers": {...}, "timeout_secs": 10 }`.
/// Sends an empty `ExportLogsServiceRequest` and returns `{ok, latency_ms}`
/// on success or `{ok:false, error}` on failure. Used by the connectivity
/// indicator above the endpoint input on the prompt-log card.
#[derive(Debug, Deserialize)]
pub struct PingOtlpEndpointRequest {
    pub endpoint: String,
    #[serde(default)]
    pub headers: std::collections::HashMap<String, String>,
    #[serde(default = "default_ping_timeout_secs")]
    pub timeout_secs: u64,
}
fn default_ping_timeout_secs() -> u64 {
    5
}

pub async fn ping_otlp_endpoint(
    _session: AdminSession,
    Extension(state): Extension<Arc<DashboardState>>,
    Json(req): Json<PingOtlpEndpointRequest>,
) -> Response {
    if req.endpoint.trim().is_empty() {
        return Json(json!({"ok": false, "error": "endpoint not configured"})).into_response();
    }
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    if state
        .admin_tx
        .send(crate::state::AdminCommand::PingOtlpEndpoint {
            endpoint: req.endpoint.clone(),
            headers: req.headers.clone(),
            timeout_secs: req.timeout_secs,
            reply: reply_tx,
        })
        .await
        .is_err()
    {
        return (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "Admin command handler unavailable",
        )
            .into_response();
    }
    match reply_rx.await {
        Ok(Ok(latency_ms)) => Json(json!({
            "ok": true,
            "latency_ms": latency_ms,
        }))
        .into_response(),
        Ok(Err(e)) => Json(json!({"ok": false, "error": e})).into_response(),
        Err(_) => (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "Admin command handler dropped reply",
        )
            .into_response(),
    }
}

/// GET `/admin/prompt-log/otlp-status` — read the live OTLP exporter's state
/// machine snapshot. Returns `{ok:true, status: "online"|"offline", ...}` when
/// an exporter is configured, or `{ok:true, status:"disabled"}` when OTLP is
/// not configured (None from the writer). The dashboard polls this every 5s
/// to drive the connectivity indicator.
///
/// Direct read via `PromptLogQueryApi::otlp_status()` (cheap atomic
/// snapshot) — NOT the AdminCommand channel. The 5s poll used to queue
/// behind every serialized write; a stuck command piled these up as
/// pending requests until the browser's per-origin connection limit
/// froze the whole dashboard.
pub async fn otlp_status(
    _session: AdminSession,
    Extension(state): Extension<Arc<DashboardState>>,
) -> Response {
    match state.prompt_log_query.otlp_status() {
        Some(snap) => Json(json!({
            "ok": true,
            "status": snap.status,
            "endpoint": snap.endpoint,
            "last_failure_ts": snap.last_failure_ts,
            "last_recovery_ts": snap.last_recovery_ts,
            "consecutive_probe_failures": snap.consecutive_probe_failures,
            "total_offline_episodes": snap.total_offline_episodes,
            "total_dropped_during_offline": snap.total_dropped_during_offline,
            "dropped_count": snap.dropped_count,
        }))
        .into_response(),
        None => Json(json!({
            "ok": true,
            "status": "disabled",
            "endpoint": "",
        }))
        .into_response(),
    }
}

/// POST `/admin/prompt-log/otlp-probe` — manually trigger a probe on the
/// live exporter. On success transitions Offline → Online and returns
/// `{ok:true, latency_ms}`; on failure returns `{ok:false, error}` (does
/// NOT drive Online → Offline — only repeated flush failures do that).
/// Used by the dashboard's "Probe now" button when the operator wants to
/// attempt recovery before the next periodic tick.
pub async fn probe_otlp(
    _session: AdminSession,
    Extension(state): Extension<Arc<DashboardState>>,
) -> Response {
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    if state
        .admin_tx
        .send(crate::state::AdminCommand::ProbeOtlp { reply: reply_tx })
        .await
        .is_err()
    {
        return (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "Admin command handler unavailable",
        )
            .into_response();
    }
    match reply_rx.await {
        Ok(Some(boom_promptlog::ProbeResult::Ok { latency_ms })) => Json(json!({
            "ok": true,
            "latency_ms": latency_ms,
        }))
        .into_response(),
        Ok(Some(boom_promptlog::ProbeResult::Fail { error })) => {
            Json(json!({"ok": false, "error": error})).into_response()
        }
        Ok(None) => Json(json!({
            "ok": false,
            "error": "OTLP not configured",
        }))
        .into_response(),
        Err(_) => (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "Admin command handler dropped reply",
        )
            .into_response(),
    }
}

#[derive(Debug, Deserialize)]
pub struct PromptLogToggleRequest {
    pub enabled: bool,
}

pub async fn toggle_prompt_log(
    _session: AdminSession,
    Extension(state): Extension<Arc<DashboardState>>,
    Json(req): Json<PromptLogToggleRequest>,
) -> Json<Value> {
    let new_cfg = state
        .prompt_log_query
        .full_config()
        .with_enabled(req.enabled);
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    let _ = state
        .admin_tx
        .send(crate::state::AdminCommand::UpdatePromptLogConfig {
            config: new_cfg,
            reply: reply_tx,
        })
        .await;
    let _ = reply_rx.await;
    tracing::info!(enabled = req.enabled, "Prompt log toggled via dashboard");
    Json(json!({
        "ok": true,
        "enabled": req.enabled,
    }))
}

#[derive(Debug, Deserialize)]
pub struct PromptLogTeamRequest {
    pub team_id: String,
    /// true = exclude this team from logging, false = include.
    pub excluded: bool,
}

pub async fn toggle_team_prompt_log(
    _session: AdminSession,
    Extension(state): Extension<Arc<DashboardState>>,
    Json(req): Json<PromptLogTeamRequest>,
) -> Json<Value> {
    let new_cfg = state
        .prompt_log_query
        .full_config()
        .with_team_excluded(&req.team_id, req.excluded);
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    let _ = state
        .admin_tx
        .send(crate::state::AdminCommand::UpdatePromptLogConfig {
            config: new_cfg,
            reply: reply_tx,
        })
        .await;
    let _ = reply_rx.await;
    tracing::info!(team_id = %req.team_id, excluded = req.excluded, "Prompt log team exclusion toggled");
    Json(json!({
        "ok": true,
        "team_id": req.team_id,
        "excluded": req.excluded,
    }))
}

#[derive(Debug, Deserialize)]
pub struct PromptLogKeyRequest {
    pub key_hash: String,
    /// true = exclude this key from logging, false = include.
    pub excluded: bool,
}

pub async fn toggle_key_prompt_log(
    _session: AdminSession,
    Extension(state): Extension<Arc<DashboardState>>,
    Json(req): Json<PromptLogKeyRequest>,
) -> Json<Value> {
    let new_cfg = state
        .prompt_log_query
        .full_config()
        .with_key_excluded(&req.key_hash, req.excluded);
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    let _ = state
        .admin_tx
        .send(crate::state::AdminCommand::UpdatePromptLogConfig {
            config: new_cfg,
            reply: reply_tx,
        })
        .await;
    let _ = reply_rx.await;
    tracing::info!(key_hash = %req.key_hash, excluded = req.excluded, "Prompt log key exclusion toggled");
    Json(json!({
        "ok": true,
        "key_hash": req.key_hash,
        "excluded": req.excluded,
    }))
}

// ═══════════════════════════════════════════════════════════
// Prompt Log Entry Viewer
// ═══════════════════════════════════════════════════════════

#[derive(Debug, Deserialize)]
pub struct PromptLogEntryQuery {
    /// Instance that served the request (`boom_request_log.instance_id`).
    /// Absent or self → serve from the local segment store. A peer id →
    /// proxy to that instance's /internal endpoint (segments are
    /// instance-local; there is no shared prompt-log storage).
    pub instance_id: Option<String>,
}

/// GET /admin/prompt-log/entry/{request_id}?instance_id=xxx
///
/// Looks up both phases of the given request_id via `PromptLogQueryApi`.
/// request_id is generated by the gateway and globally unique, so it is the
/// only lookup key — no key/team scoping needed. `find_pair` does bounded
/// disk I/O (bloom-pruned block reads), so it runs on the blocking pool.
pub async fn get_prompt_log_entry(
    _session: AdminSession,
    Extension(state): Extension<Arc<DashboardState>>,
    Path(request_id): Path<String>,
    Query(query): Query<PromptLogEntryQuery>,
) -> Response {
    if let Some(target) = query.instance_id {
        if target != *state.instance_id {
            return proxy_prompt_log_entry(&state, &target, &request_id).await;
        }
    }

    let query = state.prompt_log_query.clone();
    let pair = tokio::task::spawn_blocking(move || query.find_pair(&request_id))
        .await
        .unwrap_or_default();

    match (pair.request, pair.response) {
        (None, None) => (
            axum::http::StatusCode::NOT_FOUND,
            Json(json!({"error": "Request not found in prompt logs"})),
        )
            .into_response(),
        (Some(req), None) => Json(serde_json::to_value(req).unwrap_or_default()).into_response(),
        (None, Some(resp)) => Json(serde_json::to_value(resp).unwrap_or_default()).into_response(),
        (Some(req), Some(resp)) => Json(json!({
            "request": serde_json::to_value(req).unwrap_or_default(),
            "response": serde_json::to_value(resp).unwrap_or_default(),
        }))
        .into_response(),
    }
}

/// 502 helper for the cross-instance prompt-log proxy — one shape for every
/// failure (peer down, no advertised address, fetch/timeout error) so the
/// frontend renders a single consistent error surface.
fn prompt_log_proxy_error(reason: String) -> Response {
    tracing::warn!(reason = %reason, "cross-instance prompt-log fetch failed");
    (StatusCode::BAD_GATEWAY, Json(json!({"error": reason}))).into_response()
}

/// Serve a prompt-log entry from a peer instance. Prompt-log segments are
/// instance-local (YAML-private `dir`), so the dashboard proxies to the
/// owning instance's `GET /internal/prompt-log/entry/{id}` — master-key
/// authenticated, 5s timeout. Any failure is a 502; the frontend surfaces
/// the message in the viewer modal.
async fn proxy_prompt_log_entry(
    state: &DashboardState,
    target: &str,
    request_id: &str,
) -> Response {
    let Some(pool) = &state.db_pool else {
        return prompt_log_proxy_error("no DB pool — cannot locate peer instance".into());
    };
    let Some(master_key) = state.master_key() else {
        return prompt_log_proxy_error("master key not configured".into());
    };
    let instances = match boom_state::registry::live_instances(
        pool,
        std::time::Duration::from_secs(boom_state::INSTANCE_TTL_SECS),
    )
    .await
    {
        Ok(v) => v,
        Err(e) => return prompt_log_proxy_error(format!("instance registry unavailable: {e}")),
    };
    let Some(inst) = instances.into_iter().find(|i| i.instance_id == target) else {
        return prompt_log_proxy_error(format!(
            "instance '{target}' is not live (shut down or heartbeat expired)"
        ));
    };
    let Some(advertised) = inst.advertise_addr.as_deref() else {
        return prompt_log_proxy_error(format!(
            "instance '{target}' does not advertise an address"
        ));
    };
    // A wildcard bind (0.0.0.0 / ::) is not routable from peers — resolve
    // it to the registered hostname, the same identity takeover arbitration
    // trusts.
    let addr = match advertised.split_once(':') {
        Some((host, _)) if host != "0.0.0.0" && host != "::" && !host.is_empty() => {
            advertised.to_string()
        }
        Some((_, port)) => format!("{}:{port}", inst.hostname),
        None => advertised.to_string(),
    };

    let Ok(mut url) = reqwest::Url::parse(&format!("http://{addr}/")) else {
        return prompt_log_proxy_error(format!("invalid peer address '{addr}'"));
    };
    if let Ok(mut seg) = url.path_segments_mut() {
        seg.extend(["internal", "prompt-log", "entry", request_id]);
    }

    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
    {
        Ok(c) => c,
        Err(e) => return prompt_log_proxy_error(format!("http client build failed: {e}")),
    };
    match client.get(url).bearer_auth(&master_key).send().await {
        Ok(resp) => {
            let status =
                StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            let body = resp.bytes().await.unwrap_or_default();
            (
                status,
                [(axum::http::header::CONTENT_TYPE, "application/json")],
                body,
            )
                .into_response()
        }
        Err(e) => prompt_log_proxy_error(format!("peer fetch failed ({addr}): {e}")),
    }
}

// ═══════════════════════════════════════════════════════════
// Quota management — team-organized view of cumulative / window
// counters across all keys & teams. Cumulative/window reads all
// go to the shared DB (cluster-wide truth, at most one quota_sync
// interval stale) — the in-memory limiter only tracks keys that
// have served traffic on this instance.
// ═══════════════════════════════════════════════════════════

#[derive(Debug, FromRow)]
struct QuotaKeyRow {
    token: String,
    key_alias: Option<String>,
    key_name: Option<String>,
    user_id: Option<String>,
    blocked: Option<bool>,
    created_at: Option<NaiveDateTime>,
}
/// totals, plus a synthetic "no_team" entry for keys without a team.
///
/// GaussDB distributed note: each SELECT is a single-table query (no
/// cross-table JOINs). Cumulative counters come from the shared DB
/// (`boom_rate_limit_cumulative`, cluster-wide and at most one quota_sync
/// interval stale), not the local limiter.
pub async fn quota_overview(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
) -> Response {
    let db_pool = match &state.db_pool {
        Some(pool) => pool,
        None => return Json(json!({"error": "Database not available"})).into_response(),
    };

    // 1. Teams metadata (now includes models array).
    let team_rows: Vec<(String, Option<String>, Option<boom_db::StrVec>)> =
        match qa("SELECT team_id, team_alias, models FROM boom_team_table")
            .fetch_all(db_pool)
            .await
        {
            Ok(r) => r,
            Err(e) => {
                tracing::error!("quota_overview teams query failed: {}", e);
                return (
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    format!("quota_overview teams query failed: {e}"),
                )
                    .into_response();
            }
        };

    // 2. Keys-per-team counts.
    let key_count_rows: Vec<(Option<String>, i64)> = match qa(
        "SELECT team_id, COUNT(*)::BIGINT FROM boom_verification_token GROUP BY team_id",
    )
    .fetch_all(db_pool)
    .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("quota_overview key_count query failed: {}", e);
            return (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                format!("quota_overview key_count query failed: {e}"),
            )
                .into_response();
        }
    };

    // 3. token → team_id (so we can bucket key-level cumulative by team).
    let token_team_rows: Vec<(String, Option<String>)> =
        match qa("SELECT token, team_id FROM boom_verification_token")
            .fetch_all(db_pool)
            .await
        {
            Ok(r) => r,
            Err(e) => {
                tracing::error!("quota_overview token_team query failed: {}", e);
                return (
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    format!("quota_overview token_team query failed: {e}"),
                )
                    .into_response();
            }
        };

    // 4. Cumulative counters (team scope for team totals, key scope for the
    // no-team rollup) — one batched DB read; cluster-wide truth, at most one
    // quota_sync interval stale, consistent with /admin/keys.
    let mut scopes: Vec<boom_limiter::QuotaScope> = team_rows
        .iter()
        .map(|(team_id, _, _)| boom_limiter::QuotaScope::Team {
            team_id: team_id.clone(),
        })
        .collect();
    scopes.extend(
        token_team_rows
            .iter()
            .filter(|(_, t)| t.is_none())
            .map(|(token, _)| boom_limiter::QuotaScope::Key {
                key_hash: token.clone(),
            }),
    );
    let cumulative_db = match boom_limiter::peek_cumulative_batch_db(db_pool, &scopes).await {
        Ok(m) => m,
        Err(e) => {
            tracing::error!("quota_overview cumulative query failed: {}", e);
            return (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                format!("quota_overview cumulative query failed: {e}"),
            )
                .into_response();
        }
    };
    let team_cum: std::collections::HashMap<String, (i64, i64, i64)> = team_rows
        .iter()
        .map(|(team_id, _, _)| {
            let cum = cumulative_db
                .get(&boom_limiter::QuotaScope::Team {
                    team_id: team_id.clone(),
                })
                .map(|c| {
                    (
                        c.display.input_tokens as i64,
                        c.display.output_tokens as i64,
                        c.display.total_cost_micros as i64,
                    )
                })
                .unwrap_or((0, 0, 0));
            (team_id.clone(), cum)
        })
        .collect();

    // team_id → key_count.
    let mut team_key_count: std::collections::HashMap<String, i64> =
        std::collections::HashMap::new();
    let mut no_team_key_count: i64 = 0;
    for (tid, n) in &key_count_rows {
        match tid {
            Some(t) => {
                team_key_count
                    .entry(t.clone())
                    .and_modify(|v| *v += n)
                    .or_insert(*n);
            }
            None => no_team_key_count += n,
        }
    }

    // team_id of each token (for no-team cumulative aggregation).
    let token_team: std::collections::HashMap<String, Option<String>> =
        token_team_rows.iter().cloned().collect();

    // No-team cumulative: sum the DB key counters of tokens whose
    // team_id IS NULL.
    let mut no_team_cum = (0i64, 0i64, 0i64);
    for (token, _) in token_team_rows.iter().filter(|(_, t)| t.is_none()) {
        if let Some(c) = cumulative_db.get(&boom_limiter::QuotaScope::Key {
            key_hash: token.clone(),
        }) {
            no_team_cum.0 += c.display.input_tokens as i64;
            no_team_cum.1 += c.display.output_tokens as i64;
            no_team_cum.2 += c.display.total_cost_micros as i64;
        }
    }

    // team → plan_name lookup (explicit assignments only).
    let team_plans: std::collections::HashMap<String, String> = state
        .plan_store
        .list_team_assignments()
        .into_iter()
        .collect();

    // prompt-log excluded teams — read once, lookup in loop.
    let excluded_teams: Vec<String> = state
        .prompt_log_query
        .config_snapshot()
        .excluded_teams
        .clone();

    // Build teams vector sorted by cost DESC, then tokens DESC.
    let mut teams: Vec<Value> = team_rows
        .into_iter()
        .map(|(team_id, team_alias, models)| {
            let cum = team_cum.get(&team_id).copied().unwrap_or((0, 0, 0));
            let explicit_plan = team_plans.get(&team_id).cloned();
            let effective_plan_name = explicit_plan
                .clone()
                .or_else(|| state.plan_store.get_default_team_plan_name());
            // Resolve full plan to compute effective limits.
            let effective_limits = state.plan_store.resolve_team_plan(&team_id).map(|p| {
                let (concurrency_limit, window_limits, _) = p.effective_limits();
                // rpm_limit is the 60s counts dimension (folded into window_limits).
                let rpm_limit = window_limits
                    .iter()
                    .find(|w| w.window_secs == 60)
                    .and_then(|w| w.counts);
                let wl_json: Vec<serde_json::Value> = window_limits
                    .iter()
                    .map(|w| {
                        let counts = w
                            .counts
                            .map(serde_json::Value::from)
                            .unwrap_or(serde_json::Value::Null);
                        let tokens = w
                            .tokens
                            .map(serde_json::Value::from)
                            .unwrap_or(serde_json::Value::Null);
                        let costs = w
                            .costs
                            .map(|c| serde_json::Value::String(c.to_string()))
                            .unwrap_or(serde_json::Value::Null);
                        serde_json::json!([counts, tokens, costs, w.window_secs])
                    })
                    .collect();
                json!({
                    "concurrency_limit": concurrency_limit,
                    "rpm_limit": rpm_limit,
                    "tpm_limit": p.tpm_limit,
                    "window_limits": wl_json,
                    "total_token_limit": p.total_token_limit,
                    "total_cost_limit": p.total_cost_limit.map(|c| c.to_string()),
                })
            });
            let prompt_log_excluded = excluded_teams.iter().any(|t| t == &team_id);
            json!({
                "team_id": team_id,
                "team_alias": team_alias,
                "models": models.unwrap_or_default(),
                "key_count": team_key_count.get(&team_id).copied().unwrap_or(0),
                "plan_name": effective_plan_name,
                "plan_explicit": explicit_plan.is_some(),
                "effective_limits": effective_limits,
                "prompt_log_excluded": prompt_log_excluded,
                "total_input_tokens": cum.0,
                "total_output_tokens": cum.1,
                "total_cost_micros": cum.2,
                "total_cost": boom_limiter::micros_to_decimal(cum.2.max(0) as u64).to_string(),
            })
        })
        .collect();
    teams.sort_by(|a, b| {
        let ca = a["total_cost_micros"].as_i64().unwrap_or(0);
        let cb = b["total_cost_micros"].as_i64().unwrap_or(0);
        cb.cmp(&ca).then_with(|| {
            let ta = a["total_input_tokens"].as_i64().unwrap_or(0);
            let tb = b["total_input_tokens"].as_i64().unwrap_or(0);
            tb.cmp(&ta)
        })
    });

    let no_team = json!({
        "team_id": null,
        "team_alias": null,
        "key_count": no_team_key_count,
        "plan_name": null,
        "total_input_tokens": no_team_cum.0,
        "total_output_tokens": no_team_cum.1,
        "total_cost_micros": no_team_cum.2,
        "total_cost": boom_limiter::micros_to_decimal(no_team_cum.2.max(0) as u64).to_string(),
    });

    // Suppress unused warning while keeping the lookup map for future use.
    let _ = token_team;

    let default_team_plan = state.plan_store.get_default_team_plan_name();
    Json(json!({
        "teams": teams,
        "no_team": no_team,
        "default_team_plan": default_team_plan,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub struct QuotaKeysQuery {
    #[serde(default = "default_page")]
    pub page: i64,
    #[serde(default = "default_per_page_50")]
    pub per_page: i64,
    #[serde(default)]
    pub search: Option<String>,
    /// cost | tokens | alias. Default: cost.
    #[serde(default)]
    pub sort: Option<String>,
}

fn default_per_page_50() -> i64 {
    50
}

/// GET /admin/quota/team/{team_id} — paginated keys within one team.
pub async fn quota_team_keys(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Path(team_id): Path<String>,
    Query(q): Query<QuotaKeysQuery>,
) -> Response {
    quota_keys_inner(&state, Some(team_id), &q).await
}

/// GET /admin/quota/unassigned — paginated keys with no team.
pub async fn quota_unassigned_keys(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Query(q): Query<QuotaKeysQuery>,
) -> Response {
    quota_keys_inner(&state, None, &q).await
}

async fn quota_keys_inner(
    state: &DashboardState,
    team_id: Option<String>,
    q: &QuotaKeysQuery,
) -> Response {
    let db_pool = match &state.db_pool {
        Some(pool) => pool,
        None => return Json(json!({"error": "Database not available"})).into_response(),
    };
    let (page, per_page) = normalize_pagination(q.page, q.per_page);
    let offset = (page - 1) * per_page;

    let search_pattern = q
        .search
        .as_deref()
        .map(|s| format!("%{}%", s.replace('%', "\\%").replace('_', "\\_")));

    // Single-table query on boom_verification_token (no JOINs).
    let where_clause = match (&team_id, &search_pattern) {
        (Some(_), Some(_)) => " WHERE team_id = $1 AND (key_alias ILIKE $2 OR key_name ILIKE $2 OR user_id ILIKE $2 OR token ILIKE $2)",
        (Some(_), None) => " WHERE team_id = $1",
        (None, Some(_)) => " WHERE team_id IS NULL AND (key_alias ILIKE $1 OR key_name ILIKE $1 OR user_id ILIKE $1 OR token ILIKE $1)",
        (None, None) => " WHERE team_id IS NULL",
    };

    // ── Branch on sort mode ──
    // For alias / created_at: SQL-side sort + pagination (cheap, scalable).
    // For cost / tokens: fetch full result set (capped at 5000), look up
    // cumulative from the shared DB, then sort + slice in memory.
    let in_memory_sort = matches!(q.sort.as_deref(), Some("cost") | Some("tokens"));

    let mut sort_truncated = false;
    let rows: Vec<QuotaKeyRow> = if in_memory_sort {
        // ── In-memory sort path: fetch up to 5001 rows to detect truncation.
        const IN_MEMORY_SORT_CAP: i64 = 5000;
        let limit_idx = if team_id.is_some() && search_pattern.is_some() {
            3
        } else if team_id.is_some() || search_pattern.is_some() {
            2
        } else {
            1
        };
        let sql = format!(
            "SELECT token, key_alias, key_name, user_id, blocked, created_at \
             FROM boom_verification_token{where_clause} \
             ORDER BY created_at DESC LIMIT ${limit_idx}"
        );
        let mut query = qa::<QuotaKeyRow>(sql.as_str());
        if let Some(tid) = &team_id {
            query = query.bind(tid);
        }
        if let Some(pat) = &search_pattern {
            query = query.bind(pat);
        }
        query = query.bind(IN_MEMORY_SORT_CAP + 1);
        let mut fetched: Vec<QuotaKeyRow> = match query.fetch_all(db_pool).await {
            Ok(r) => r,
            Err(e) => {
                tracing::error!("quota_keys_inner in-memory sort query failed: {}", e);
                return (
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    format!("quota_keys_inner query failed: {e}"),
                )
                    .into_response();
            }
        };
        if fetched.len() as i64 > IN_MEMORY_SORT_CAP {
            sort_truncated = true;
            fetched.truncate(IN_MEMORY_SORT_CAP as usize);
        }
        fetched
    } else {
        // ── SQL-side sort path ──
        let sort_clause = match q.sort.as_deref().unwrap_or("created") {
            "alias" => "COALESCE(key_alias, key_name, token) ASC",
            _ => "created_at DESC",
        };
        let limit_idx = if team_id.is_some() && search_pattern.is_some() {
            3
        } else if team_id.is_some() || search_pattern.is_some() {
            2
        } else {
            1
        };
        let offset_idx = limit_idx + 1;
        let sql = format!(
            "SELECT token, key_alias, key_name, user_id, blocked, created_at FROM boom_verification_token{where_clause} ORDER BY {sort_clause} LIMIT ${limit_idx} OFFSET ${offset_idx}"
        );

        let mut query = qa::<QuotaKeyRow>(sql.as_str());
        if let Some(tid) = &team_id {
            query = query.bind(tid);
        }
        if let Some(pat) = &search_pattern {
            query = query.bind(pat);
        }
        query = query.bind(per_page).bind(offset);
        match query.fetch_all(db_pool).await {
            Ok(r) => r,
            Err(e) => {
                tracing::error!("quota_keys_inner query failed: {}", e);
                return (
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    format!("quota_keys_inner query failed: {e}"),
                )
                    .into_response();
            }
        }
    };

    // Total count with same WHERE.
    let count_sql = format!("SELECT COUNT(*) FROM boom_verification_token{where_clause}");
    let mut count_query = qs::<i64>(count_sql.as_str());
    if let Some(tid) = &team_id {
        count_query = count_query.bind(tid);
    }
    if let Some(pat) = &search_pattern {
        count_query = count_query.bind(pat);
    }
    let total: i64 = match count_query.fetch_one(db_pool).await {
        Ok(n) => n,
        Err(e) => {
            tracing::error!("quota_keys_inner count failed: {}", e);
            return (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                format!("quota_keys_inner count failed: {e}"),
            )
                .into_response();
        }
    };

    // Cumulative counters — one batched DB read (cluster-wide truth, at
    // most one quota_sync interval stale), consistent with /admin/keys and
    // /admin/quota/overview.
    let key_cum: std::collections::HashMap<String, (i64, i64, i64)> = {
        let scopes: Vec<boom_limiter::QuotaScope> = rows
            .iter()
            .map(|r| boom_limiter::QuotaScope::Key {
                key_hash: r.token.clone(),
            })
            .collect();
        match boom_limiter::peek_cumulative_batch_db(db_pool, &scopes).await {
            Ok(m) => m
                .into_iter()
                .map(|(scope, c)| {
                    let boom_limiter::QuotaScope::Key { key_hash } = scope else {
                        return (String::new(), (0, 0, 0));
                    };
                    (
                        key_hash,
                        (
                            c.display.input_tokens as i64,
                            c.display.output_tokens as i64,
                            c.display.total_cost_micros as i64,
                        ),
                    )
                })
                .collect(),
            Err(e) => {
                tracing::error!("quota_keys_inner cumulative query failed: {}", e);
                return (
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    format!("quota_keys_inner cumulative query failed: {e}"),
                )
                    .into_response();
            }
        }
    };

    // In-memory sort + page slice (only for cost/tokens mode).
    let page_rows: Vec<QuotaKeyRow> = if in_memory_sort {
        let mut sortable: Vec<(QuotaKeyRow, (i64, i64, i64))> = rows
            .into_iter()
            .map(|r| {
                let c = key_cum.get(&r.token).copied().unwrap_or((0, 0, 0));
                (r, c)
            })
            .collect();
        match q.sort.as_deref() {
            Some("cost") => {
                sortable.sort_by(|a, b| {
                    // DESC by tcost, tiebreak by tokens DESC.
                    b.1 .2
                        .cmp(&a.1 .2)
                        .then_with(|| (b.1 .0 + b.1 .1).cmp(&(a.1 .0 + a.1 .1)))
                });
            }
            Some("tokens") => {
                sortable.sort_by(|a, b| {
                    // DESC by tin+tout, tiebreak by tcost DESC.
                    (b.1 .0 + b.1 .1)
                        .cmp(&(a.1 .0 + a.1 .1))
                        .then_with(|| b.1 .2.cmp(&a.1 .2))
                });
            }
            _ => {}
        }
        sortable
            .into_iter()
            .skip(offset as usize)
            .take(per_page as usize)
            .map(|(r, _)| r)
            .collect()
    } else {
        rows
    };

    let keys: Vec<Value> = page_rows
        .into_iter()
        .map(|r| {
            let key_hash = r.token.clone();
            let plan_name = state
                .plan_store
                .resolve_plan(&key_hash)
                .or_else(|| state.plan_store.get_default_plan())
                .map(|p| p.name);
            let concurrency = state.plan_store.get_concurrency(&key_hash);
            let cum = key_cum.get(&r.token).copied().unwrap_or((0, 0, 0));
            json!({
                "token": r.token,
                "token_prefix": format!("{}...", &r.token[..8.min(r.token.len())]),
                "key_alias": r.key_alias,
                "key_name": r.key_name,
                "user_id": r.user_id,
                "blocked": r.blocked.unwrap_or(false),
                "created_at": r.created_at.map(|d| d.to_string()),
                "plan_name": plan_name,
                "concurrency": concurrency,
                "total_input_tokens": cum.0,
                "total_output_tokens": cum.1,
                "total_cost_micros": cum.2,
                "total_cost": boom_limiter::micros_to_decimal(cum.2.max(0) as u64).to_string(),
            })
        })
        .collect();

    Json(json!({
        "keys": keys,
        "page": page,
        "per_page": per_page,
        "total": total,
        "team_id": team_id,
        "sort_truncated": sort_truncated,
    }))
    .into_response()
}

/// GET /admin/quota/key/{key_hash}/windows — current per-window consumption
/// for one key (lazy-loaded when admin expands a row).
pub async fn quota_key_windows(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Path(key_hash): Path<String>,
) -> Response {
    // Resolve plan limits for this key.
    let plan = state
        .plan_store
        .resolve_plan(&key_hash)
        .or_else(|| state.plan_store.get_default_plan());
    let (_, plan_window_limits, _) =
        plan.as_ref()
            .map(|p| p.effective_limits())
            .unwrap_or((None, vec![], vec![]));
    // rpm_limit is the 60s counts dimension (folded into window_limits).
    let plan_rpm = plan_window_limits
        .iter()
        .find(|w| w.window_secs == 60)
        .and_then(|w| w.counts);

    // All three dimensions come from one DB read of the key's non-expired
    // window rows (model windows + plan namespace) — cluster-wide truth,
    // at most one quota_sync interval stale.
    let db_pool = match &state.db_pool {
        Some(pool) => pool,
        None => return Json(json!({"error": "Database not available"})).into_response(),
    };
    let db_windows = match boom_limiter::peek_key_windows_db(db_pool, &key_hash).await {
        Ok(rows) => rows,
        Err(e) => {
            tracing::error!("quota_key_windows query failed: {}", e);
            return (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                format!("quota_key_windows query failed: {e}"),
            )
                .into_response();
        }
    };

    // counts dimension
    let mut counts_by_secs: std::collections::HashMap<u64, (u64, u64)> =
        std::collections::HashMap::new();
    // tokens / costs dimensions (only rows that recorded them)
    let mut tokens_by_secs: std::collections::HashMap<u64, (u64, u64)> =
        std::collections::HashMap::new();
    let mut costs_by_secs: std::collections::HashMap<u64, (u64, u64)> =
        std::collections::HashMap::new();
    for w in db_windows {
        let remaining = w.window_secs.saturating_sub(w.elapsed_secs);
        let e = counts_by_secs
            .entry(w.window_secs)
            .or_insert((0, remaining));
        e.0 = e.0.saturating_add(w.counts);
        if remaining < e.1 {
            e.1 = remaining;
        }
        if w.tokens > 0 {
            let e = tokens_by_secs
                .entry(w.window_secs)
                .or_insert((0, remaining));
            e.0 = e.0.saturating_add(w.tokens);
            if remaining < e.1 {
                e.1 = remaining;
            }
        }
        if w.costs_micros > 0 {
            let e = costs_by_secs.entry(w.window_secs).or_insert((0, remaining));
            e.0 = e.0.saturating_add(w.costs_micros);
            if remaining < e.1 {
                e.1 = remaining;
            }
        }
    }

    let mut seen_secs: std::collections::BTreeSet<u64> = std::collections::BTreeSet::new();
    for wl in &plan_window_limits {
        seen_secs.insert(wl.window_secs);
    }
    for &s in counts_by_secs.keys() {
        seen_secs.insert(s);
    }
    for &s in tokens_by_secs.keys() {
        seen_secs.insert(s);
    }
    for &s in costs_by_secs.keys() {
        seen_secs.insert(s);
    }

    let windows: Vec<Value> = seen_secs
        .iter()
        .map(|&secs| {
            let wl = plan_window_limits.iter().find(|w| w.window_secs == secs);
            let counts_limit =
                wl.and_then(|w| w.counts)
                    .or(if secs == 60 { plan_rpm } else { None });
            let tokens_limit = wl.and_then(|w| w.tokens);
            let costs_limit = wl.and_then(|w| w.costs);

            let mut dims = serde_json::Map::new();
            if let Some(limit) = counts_limit {
                let cur = counts_by_secs.get(&secs).map(|&(c, _)| c).unwrap_or(0);
                dims.insert(
                    "counts".to_string(),
                    json!({ "current": cur, "limit": limit }),
                );
            }
            if let Some(limit) = tokens_limit {
                let cur = tokens_by_secs.get(&secs).map(|&(c, _)| c).unwrap_or(0);
                dims.insert(
                    "tokens".to_string(),
                    json!({ "current": cur, "limit": limit }),
                );
            }
            if let Some(limit) = costs_limit {
                let cur_micros = costs_by_secs.get(&secs).map(|&(c, _)| c).unwrap_or(0);
                dims.insert(
                    "costs".to_string(),
                    json!({
                        "current_micros": cur_micros,
                        "current": boom_limiter::micros_to_decimal(cur_micros).to_string(),
                        "limit": limit.to_string(),
                        "limit_micros": boom_limiter::decimal_to_micros(limit),
                    }),
                );
            }

            let remaining = counts_by_secs
                .get(&secs)
                .map(|(_, r)| *r)
                .or_else(|| tokens_by_secs.get(&secs).map(|(_, r)| *r))
                .or_else(|| costs_by_secs.get(&secs).map(|(_, r)| *r))
                .unwrap_or(secs);

            json!({
                "window_secs": secs,
                "remaining_secs": remaining,
                "dims": dims,
            })
        })
        .collect();

    // Cumulative counters for this key — same DB truth.
    let cumulative = match boom_limiter::peek_cumulative_db(db_pool, &key_hash).await {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("quota_key_windows cumulative query failed: {}", e);
            return (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                format!("quota_key_windows cumulative query failed: {e}"),
            )
                .into_response();
        }
    };
    let total_in = cumulative.input_tokens;
    let total_out = cumulative.output_tokens;
    let total_cost_micros = cumulative.total_cost_micros;

    Json(json!({
        "key_hash": key_hash,
        "windows": windows,
        "cumulative": {
            "total_input_tokens": total_in,
            "total_output_tokens": total_out,
            "total_tokens": total_in.saturating_add(total_out),
            "total_cost_micros": total_cost_micros,
            "total_cost": boom_limiter::micros_to_decimal(total_cost_micros).to_string(),
            "total_token_limit": plan.as_ref().and_then(|p| p.total_token_limit),
            "total_cost_limit": plan.as_ref().and_then(|p| p.total_cost_limit).map(|d| d.to_string()),
        },
    }))
    .into_response()
}

/// POST /admin/quota/reset/key/{key_hash} — clear one key's cumulative +
/// window counters (memory + DB). Also clears SlidingWindowLimiter counts.
/// Returns previous cumulative values.
pub async fn quota_reset_key(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Path(key_hash): Path<String>,
) -> Response {
    let db_pool = match &state.db_pool {
        Some(pool) => pool,
        None => return Json(json!({"error": "Database not available"})).into_response(),
    };
    let limiter_cleared = state.limiter.clear_for_key(&key_hash);
    match state.limiter.clear_key_all(db_pool, &key_hash).await {
        Ok(snap) => {
            tracing::info!(key_hash = %key_hash, limiter_cleared, "Admin reset key quota");
            Json(json!({
                "key_hash": key_hash,
                "limiter_windows_cleared": limiter_cleared,
                "previous": {
                    "total_input_tokens": snap.input_tokens,
                    "total_output_tokens": snap.output_tokens,
                    "total_cost_micros": snap.total_cost_micros,
                    "total_cost": boom_limiter::micros_to_decimal(snap.total_cost_micros).to_string(),
                    "regular_input_cost_micros": snap.regular_input_cost_micros,
                    "regular_input_cost": boom_limiter::micros_to_decimal(snap.regular_input_cost_micros).to_string(),
                    "cached_input_cost_micros": snap.cached_input_cost_micros,
                    "cached_input_cost": boom_limiter::micros_to_decimal(snap.cached_input_cost_micros).to_string(),
                    "output_cost_micros": snap.output_cost_micros,
                    "output_cost": boom_limiter::micros_to_decimal(snap.output_cost_micros).to_string(),
                },
            }))
            .into_response()
        }
        Err(e) => {
            tracing::error!("quota_reset_key failed: {}", e);
            (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": format!("Reset failed: {}", e)})),
            )
                .into_response()
        }
    }
}

/// POST /admin/quota/reset/team/{team_id} — clear team + all member keys.
pub async fn quota_reset_team(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Path(team_id): Path<String>,
) -> Response {
    let db_pool = match &state.db_pool {
        Some(pool) => pool,
        None => return Json(json!({"error": "Database not available"})).into_response(),
    };

    // Fetch member key hashes for cascade reset.
    let member_keys: Vec<String> = match qs::<String>(
        r#"SELECT token FROM boom_verification_token WHERE team_id = $1"#,
    )
    .bind(&team_id)
    .fetch_all(db_pool)
    .await
    {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("quota_reset_team member fetch failed: {}", e);
            return (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                format!("member fetch failed: {e}"),
            )
                .into_response();
        }
    };

    // Clear limiter counts for team + each member (limiter cache_key has no
    // team dimension, so we iterate member keys).
    let mut limiter_cleared = 0usize;
    for kh in &member_keys {
        limiter_cleared += state.limiter.clear_for_key(kh);
    }

    let member_count = member_keys.len();
    match state
        .limiter
        .reset_team_all(db_pool, &team_id, &member_keys)
        .await
    {
        Ok(()) => {
            tracing::info!(team_id = %team_id, member_count, limiter_cleared, "Admin reset team quota");
            Json(json!({
                "team_id": team_id,
                "member_keys_reset": member_count,
                "limiter_windows_cleared": limiter_cleared,
            }))
            .into_response()
        }
        Err(e) => {
            tracing::error!("quota_reset_team failed: {}", e);
            (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": format!("Reset failed: {}", e)})),
            )
                .into_response()
        }
    }
}

/// POST /admin/quota/reset/key/{key_hash}/cumulative — clear only cumulative
/// counters (memory + DB). Subtracts the pre-reset value from the key's team
/// rollup so team = Σ members stays consistent. Windows untouched.
pub async fn quota_reset_key_cumulative(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Path(key_hash): Path<String>,
) -> Response {
    let db_pool = match &state.db_pool {
        Some(pool) => pool,
        None => return Json(json!({"error": "Database not available"})).into_response(),
    };

    // Look up the key's team (for rollup subtraction). None if no team.
    // team_id is a nullable column, so decode as Option<String> — otherwise a
    // NULL value fails to decode into String and the handler returns 500.
    let team_id: Option<String> = match qs::<Option<String>>(
        r#"SELECT team_id FROM boom_verification_token WHERE token = $1"#,
    )
    .bind(&key_hash)
    .fetch_optional(db_pool)
    .await
    {
        Ok(v) => v.flatten(),
        Err(e) => {
            tracing::error!("quota_reset_key_cumulative team lookup failed: {}", e);
            return (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                format!("team lookup failed: {e}"),
            )
                .into_response();
        }
    };

    match state
        .limiter
        .clear_key_cumulative_db(db_pool, &key_hash, team_id.as_deref())
        .await
    {
        Ok(snap) => {
            tracing::info!(key_hash = %key_hash, team_id = ?team_id, "Admin reset key cumulative");
            Json(json!({
                "key_hash": key_hash,
                "team_id": team_id,
                "scope": "cumulative",
                "previous": {
                    "total_input_tokens": snap.input_tokens,
                    "total_output_tokens": snap.output_tokens,
                    "total_cost_micros": snap.total_cost_micros,
                    "total_cost": boom_limiter::micros_to_decimal(snap.total_cost_micros).to_string(),
                    "regular_input_cost_micros": snap.regular_input_cost_micros,
                    "regular_input_cost": boom_limiter::micros_to_decimal(snap.regular_input_cost_micros).to_string(),
                    "cached_input_cost_micros": snap.cached_input_cost_micros,
                    "cached_input_cost": boom_limiter::micros_to_decimal(snap.cached_input_cost_micros).to_string(),
                    "output_cost_micros": snap.output_cost_micros,
                    "output_cost": boom_limiter::micros_to_decimal(snap.output_cost_micros).to_string(),
                },
            }))
            .into_response()
        }
        Err(e) => {
            tracing::error!("quota_reset_key_cumulative failed: {}", e);
            (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": format!("Reset failed: {}", e)})),
            )
                .into_response()
        }
    }
}

/// POST /admin/quota/reset/key/{key_hash}/windows — clear only current
/// windows: limiter multi-dim counters (counts + tokens + costs).
/// Cumulative counters untouched.
pub async fn quota_reset_key_windows(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Path(key_hash): Path<String>,
) -> Response {
    let db_pool = match &state.db_pool {
        Some(pool) => pool,
        None => return Json(json!({"error": "Database not available"})).into_response(),
    };
    let limiter_cleared = state.limiter.clear_for_key(&key_hash);
    match state.limiter.clear_key_windows_db(db_pool, &key_hash).await {
        Ok(quota_windows_cleared) => {
            tracing::info!(key_hash = %key_hash, limiter_cleared, quota_windows_cleared, "Admin reset key windows");
            Json(json!({
                "key_hash": key_hash,
                "scope": "windows",
                "limiter_windows_cleared": limiter_cleared,
                "quota_windows_cleared": quota_windows_cleared,
            }))
            .into_response()
        }
        Err(e) => {
            tracing::error!("quota_reset_key_windows failed: {}", e);
            (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": format!("Reset failed: {}", e)})),
            )
                .into_response()
        }
    }
}

/// POST /admin/quota/reset/team/{team_id}/cumulative — clear team cumulative +
/// cascade to member keys. Windows untouched.
pub async fn quota_reset_team_cumulative(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Path(team_id): Path<String>,
) -> Response {
    let db_pool = match &state.db_pool {
        Some(pool) => pool,
        None => return Json(json!({"error": "Database not available"})).into_response(),
    };
    let member_keys: Vec<String> = match qs::<String>(
        r#"SELECT token FROM boom_verification_token WHERE team_id = $1"#,
    )
    .bind(&team_id)
    .fetch_all(db_pool)
    .await
    {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("quota_reset_team_cumulative member fetch failed: {}", e);
            return (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                format!("member fetch failed: {e}"),
            )
                .into_response();
        }
    };
    let member_count = member_keys.len();
    match state
        .limiter
        .clear_team_cumulative_db(db_pool, &team_id, &member_keys)
        .await
    {
        Ok(_) => {
            tracing::info!(team_id = %team_id, member_count, "Admin reset team cumulative");
            Json(json!({
                "team_id": team_id,
                "scope": "cumulative",
                "member_keys_reset": member_count,
            }))
            .into_response()
        }
        Err(e) => {
            tracing::error!("quota_reset_team_cumulative failed: {}", e);
            (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": format!("Reset failed: {}", e)})),
            )
                .into_response()
        }
    }
}

/// POST /admin/quota/reset/team/{team_id}/windows — clear team windows +
/// member keys' windows (limiter multi-dim counters).
/// Cumulative untouched.
pub async fn quota_reset_team_windows(
    _session: AdminSession,
    Extension(state): Extension<std::sync::Arc<DashboardState>>,
    Path(team_id): Path<String>,
) -> Response {
    let db_pool = match &state.db_pool {
        Some(pool) => pool,
        None => return Json(json!({"error": "Database not available"})).into_response(),
    };
    let member_keys: Vec<String> = match qs::<String>(
        r#"SELECT token FROM boom_verification_token WHERE team_id = $1"#,
    )
    .bind(&team_id)
    .fetch_all(db_pool)
    .await
    {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("quota_reset_team_windows member fetch failed: {}", e);
            return (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                format!("member fetch failed: {e}"),
            )
                .into_response();
        }
    };

    // Clear limiter counts for each member (limiter cache_key has no team dim).
    let mut limiter_cleared = 0usize;
    for kh in &member_keys {
        limiter_cleared += state.limiter.clear_for_key(kh);
    }

    let member_count = member_keys.len();
    match state
        .limiter
        .clear_team_windows_db(db_pool, &team_id, &member_keys)
        .await
    {
        Ok(quota_windows_cleared) => {
            tracing::info!(team_id = %team_id, member_count, limiter_cleared, quota_windows_cleared, "Admin reset team windows");
            Json(json!({
                "team_id": team_id,
                "scope": "windows",
                "member_keys_reset": member_count,
                "limiter_windows_cleared": limiter_cleared,
                "quota_windows_cleared": quota_windows_cleared,
            }))
            .into_response()
        }
        Err(e) => {
            tracing::error!("quota_reset_team_windows failed: {}", e);
            (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": format!("Reset failed: {}", e)})),
            )
                .into_response()
        }
    }
}

// ── System Pressure ────────────────────────────────────────────────────
//
// With a DB the canonical view is `boom_stress_sample`: one 10s MAX point
// per instance per wall-aligned bucket, 24h retention. Every dashboard —
// including this instance's own series — reads the same rows, so any page
// shows the same cluster picture (stress metrics are physical quantities,
// never summed: one line per instance). The client caches the full window
// and polls with `since` for incremental points only.
//
// Without a DB the page degrades to this instance's in-process ring
// (same 10s points, 24h, single series).

#[derive(Debug, Deserialize)]
pub struct StressHistoryQuery {
    /// Only return points with `ts > since` (unix secs). `0` (default) is
    /// the initial full-window load.
    #[serde(default)]
    pub since: i64,
}

pub async fn get_stress_history(
    _session: AdminSession,
    Extension(state): Extension<Arc<DashboardState>>,
    Query(q): Query<StressHistoryQuery>,
) -> Response {
    // Self-process meta regardless of mode (uptime card + worker count).
    let meta = state.stressmon.timeseries(0).await;

    // Per-instance uptime for the uptime strip. Self comes from process
    // meta (exact); peers from boom-state's registry API (§3: the
    // boom_instance_state SQL lives in boom-state).
    let mut uptimes = serde_json::Map::new();
    if let Some(pool) = &state.db_pool {
        if let Ok(rows) = boom_state::registry::live_instance_uptimes(
            pool,
            std::time::Duration::from_secs(boom_state::INSTANCE_TTL_SECS),
        )
        .await
        {
            for (id, secs) in rows {
                uptimes.insert(id, serde_json::json!(secs.max(0)));
            }
        }
    }
    uptimes.insert(
        state.instance_id.to_string(),
        serde_json::json!(meta.uptime_secs),
    );

    if state.db_pool.is_some() {
        let rows = state.stressmon.history(q.since).await;
        // Rows are ts-ordered; group per instance preserving that order.
        let mut order: Vec<String> = Vec::new();
        let mut grouped: std::collections::HashMap<String, Vec<serde_json::Value>> =
            std::collections::HashMap::new();
        for r in rows {
            let entry = grouped.entry(r.instance_id.clone()).or_insert_with(|| {
                order.push(r.instance_id.clone());
                Vec::new()
            });
            entry.push(serde_json::json!({
                "ts": r.ts,
                "cpu_pct": r.cpu_pct,
                "rss_bytes": r.rss_bytes,
                "worker_queue_depth": r.worker_queue_depth,
                "blocking_tasks_queued": r.blocking_tasks_queued,
                "inflight": r.inflight,
                "fc_queue": r.fc_queue,
            }));
        }
        let instances: Vec<serde_json::Value> = order
            .into_iter()
            .map(|id| serde_json::json!({ "instance_id": id, "samples": grouped[&id] }))
            .collect();
        return Json(serde_json::json!({
            "num_workers": meta.num_workers,
            "uptime_secs": meta.uptime_secs,
            "self_instance_id": &*state.instance_id,
            "uptimes": uptimes,
            "instances": instances,
        }))
        .into_response();
    }

    // No-DB fallback: local ring only, self is the whole cluster.
    Json(serde_json::json!({
        "num_workers": meta.num_workers,
        "uptime_secs": meta.uptime_secs,
        "self_instance_id": &*state.instance_id,
        "uptimes": uptimes,
        "instances": [{
            "instance_id": &*state.instance_id,
            "samples": meta.samples,
        }],
    }))
    .into_response()
}

// ═══════════════════════════════════════════════════════════
// Anomaly detection — IQR-based outlier scan per dimension
// ═══════════════════════════════════════════════════════════

/// Query params for `GET /admin/debug/anomalies`.
///
/// `range` accepts `1d` / `3d` / `7d` (days, anchored to "now"). `dim` accepts
/// one of four column names; values are whitelisted before SQL interpolation
/// (never bind user input directly into a SQL identifier).
#[derive(Debug, Deserialize)]
pub struct AnomalyQuery {
    #[serde(default = "default_anomaly_range")]
    pub range: String,
    #[serde(default = "default_anomaly_dim")]
    pub dim: String,
}

fn default_anomaly_range() -> String {
    "1d".to_string()
}
fn default_anomaly_dim() -> String {
    "key_hash".to_string()
}

// Whitelisted dimension for the anomaly GROUP BY — `boom_audit::analytics::
// AnomalyDim` (the interpolated column names belong to the audit query).
// Display-name resolution for hash-like dims runs here (see
// `fetch_anomaly_aliases`): the alias tables' DDL is homed in dashboard.

/// Convert `range=1d|3d|7d` to seconds. Defaults to 1 day on any
/// unrecognised input (the frontend only sends those three).
fn anomaly_range_secs(s: &str) -> i64 {
    match s {
        "1d" => 86_400,
        "3d" => 3 * 86_400,
        "7d" => 7 * 86_400,
        _ => 86_400,
    }
}

/// One IQR box: P25, P75, IQR, and the lower/upper fences used to flag
/// outliers. Lower fence can be negative for non-negative metrics (e.g.
/// hit_rate); the comparison in `flag` clamps to 0 on the low side.
#[derive(Debug, Clone, serde::Serialize)]
struct IqrBox {
    p25: Option<f64>,
    p75: Option<f64>,
    iqr: Option<f64>,
    lower: Option<f64>,
    upper: Option<f64>,
}

impl IqrBox {
    /// `Some("high"|"low")` if `value` falls outside the fences; `None`
    /// if it sits inside the IQR band. Returns `None` when the box itself
    /// has no samples (P25/P75 NULL).
    fn flag(&self, value: Option<f64>) -> Option<&'static str> {
        let (Some(_), Some(_), Some(iqr), Some(lower), Some(upper)) =
            (self.p25, self.p75, self.iqr, self.lower, self.upper)
        else {
            return None;
        };
        // IQR==0 means the middle 50% are identical (e.g. all queue_wait=0).
        // Flag only strict outsiders, otherwise every group tied with the
        // median would be reported as anomaly.
        if iqr == 0.0 {
            return None;
        }
        let v = value?;
        if v > upper {
            Some("high")
        } else if v < lower.max(0.0) {
            Some("low")
        } else {
            None
        }
    }

    /// Severity score = how many IQR-widths the value sits past the fence.
    /// Same conditions as `flag`: None when the box has no samples, when
    /// IQR is degenerate, or when the value sits inside the band. Used to
    /// rank outliers so the table can surface the worst offenders first.
    fn severity(&self, value: Option<f64>) -> Option<f64> {
        let (Some(_), Some(_), Some(iqr), Some(lower), Some(upper)) =
            (self.p25, self.p75, self.iqr, self.lower, self.upper)
        else {
            return None;
        };
        if iqr == 0.0 {
            return None;
        }
        let v = value?;
        let lower_clamped = lower.max(0.0);
        if v > upper {
            Some((v - upper) / iqr)
        } else if v < lower_clamped {
            Some((lower_clamped - v) / iqr)
        } else {
            None
        }
    }

    fn empty() -> Self {
        IqrBox {
            p25: None,
            p75: None,
            iqr: None,
            lower: None,
            upper: None,
        }
    }

    fn build(p25: Option<f64>, p75: Option<f64>) -> Self {
        match (p25, p75) {
            (Some(a), Some(b)) => {
                let iqr = b - a;
                let lower = a - 1.5 * iqr;
                let upper = b + 1.5 * iqr;
                IqrBox {
                    p25: Some(a),
                    p75: Some(b),
                    iqr: Some(iqr),
                    lower: Some(lower),
                    upper: Some(upper),
                }
            }
            _ => IqrBox::empty(),
        }
    }
}

/// Fetch (id → alias) for the anomaly display-name resolution. Empty map on
/// any error — the page stays functional with raw keys (display-only
/// decoration; same degradation the old LEFT JOIN had when the alias was
/// unset). The SQL targets the alias tables whose DDL is homed in this
/// crate (boom_verification_token / boom_team_table).
async fn fetch_anomaly_aliases(
    pool: &boom_db::DbPool,
    sql: &str,
    keys: &[String],
) -> std::collections::HashMap<String, Option<String>> {
    match qa::<(String, Option<String>)>(sql)
        .bind(keys)
        .fetch_all(pool)
        .await
    {
        Ok(rows) => rows.into_iter().collect(),
        Err(e) => {
            tracing::warn!(
                "anomaly alias lookup failed (falling back to raw keys): {}",
                e
            );
            Default::default()
        }
    }
}

/// `GET /dashboard/api/admin/debug/anomalies?range=1d&dim=key_hash`
///
/// IQR-based outlier scan. Two SQL passes in one audit-side query:
///   1. Compute population P25/P75 (and err-rate avg) for six metrics.
///   2. GROUP BY `dim`, compute per-group averages; require ≥10 requests
///      per group so a one-off request can't single-handedly flag a key.
///
/// Rust compares each group's averages against the population IQR fences
/// and returns the subset that fall outside. Error rate uses an absolute
/// threshold (3× population avg) since binary 0/1 values don't have a
/// meaningful IQR.
///
/// NOT auto-refreshed by the frontend — the caller must hit Refresh.
/// `statement_timeout=10s` bounds worst-case cost on big tables.
pub async fn get_anomalies(
    _session: AdminSession,
    Extension(state): Extension<Arc<DashboardState>>,
    Query(q): Query<AnomalyQuery>,
) -> Response {
    let dim = match boom_audit::analytics::AnomalyDim::parse(&q.dim) {
        Some(d) => d,
        None => {
            return Json(json!({
                "error": format!("invalid dim '{}'; expected one of: key_hash, model, deployment_id, team_id", q.dim),
            }))
            .into_response();
        }
    };
    let range_secs = anomaly_range_secs(&q.range);
    let now = chrono::Utc::now();
    let from = now - chrono::Duration::seconds(range_secs);
    let to = now;

    let pool = match &state.db_pool {
        Some(p) => p,
        None => {
            return Json(json!({"error": "Database not available"})).into_response();
        }
    };

    let dim_col = dim.column();

    // SQL lives in boom-audit (§3 table ownership). The original inline
    // query LEFT JOINed the alias tables for display names; that resolution
    // now runs as a separate post-pass below — the alias tables' DDL is
    // homed in dashboard, so audit aggregates its own table alone.
    let (center, groups) =
        match boom_audit::analytics::query_anomaly_scan(pool, from, to, dim).await {
            Ok(v) => v,
            Err(e) => {
                let msg = e.to_string();
                let timeout_hint = boom_db::is_statement_timeout(&e);
                tracing::error!("Failed to query anomalies: {}", msg);
                return Json(json!({
                    "error": msg,
                    "timeout_hint": timeout_hint,
                }))
                .into_response();
            }
        };

    // Display-name resolution: current alias for key_hash / team_id groups,
    // from the alias tables homed in this crate. COALESCE semantics — a
    // missing row or NULL alias falls back to the raw key. For
    // model/deployment_id dims the column already stores the human-facing
    // name, so no lookup and alias = group_key.
    let keys: Vec<String> = groups.iter().filter_map(|g| g.group_key.clone()).collect();
    let aliases: std::collections::HashMap<String, Option<String>> =
        match dim {
            boom_audit::analytics::AnomalyDim::KeyHash => fetch_anomaly_aliases(
                pool,
                r#"SELECT token, key_alias FROM "boom_verification_token" WHERE token = ANY($1)"#,
                &keys,
            )
            .await,
            boom_audit::analytics::AnomalyDim::TeamId => {
                fetch_anomaly_aliases(
                    pool,
                    r#"SELECT team_id, team_alias FROM boom_team_table WHERE team_id = ANY($1)"#,
                    &keys,
                )
                .await
            }
            boom_audit::analytics::AnomalyDim::Model
            | boom_audit::analytics::AnomalyDim::DeploymentId => Default::default(),
        };

    let duration_box = IqrBox::build(center.duration_p25, center.duration_p75);
    let ttft_box = IqrBox::build(center.ttft_p25, center.ttft_p75);
    let queue_box = IqrBox::build(center.queue_p25, center.queue_p75);
    let input_box = IqrBox::build(center.input_p25, center.input_p75);
    let hit_rate_box = IqrBox::build(center.hit_rate_p25, center.hit_rate_p75);
    // Error rate is binary per request; use 3× population average as the
    // absolute threshold. Floor at 1% so a near-zero population rate (e.g.
    // 0.001) doesn't flag every group with a single 5xx.
    let err_avg = center.err_rate_avg.unwrap_or(0.0);
    let err_threshold = (err_avg * 3.0).max(0.01);

    let mut outliers: Vec<Value> = Vec::new();
    for g in &groups {
        let mut metrics = serde_json::Map::new();
        let mut severity_sum = 0.0f64;
        let mut metric_count = 0u32;

        if let Some(dir) = duration_box.flag(g.duration_avg) {
            let sev = duration_box.severity(g.duration_avg).unwrap_or(0.0);
            severity_sum += sev;
            metric_count += 1;
            metrics.insert(
                "duration_ms".to_string(),
                json!({"value": g.duration_avg, "direction": dir, "severity": sev}),
            );
        }
        if let Some(dir) = ttft_box.flag(g.ttft_avg) {
            let sev = ttft_box.severity(g.ttft_avg).unwrap_or(0.0);
            severity_sum += sev;
            metric_count += 1;
            metrics.insert(
                "ttft_ms".to_string(),
                json!({"value": g.ttft_avg, "direction": dir, "severity": sev}),
            );
        }
        if let Some(dir) = queue_box.flag(g.queue_avg) {
            let sev = queue_box.severity(g.queue_avg).unwrap_or(0.0);
            severity_sum += sev;
            metric_count += 1;
            metrics.insert(
                "queue_wait_ms".to_string(),
                json!({"value": g.queue_avg, "direction": dir, "severity": sev}),
            );
        }
        if let Some(dir) = input_box.flag(g.input_avg) {
            let sev = input_box.severity(g.input_avg).unwrap_or(0.0);
            severity_sum += sev;
            metric_count += 1;
            metrics.insert(
                "input_tokens".to_string(),
                json!({"value": g.input_avg, "direction": dir, "severity": sev}),
            );
        }
        if let Some(dir) = hit_rate_box.flag(g.hit_rate_avg) {
            let sev = hit_rate_box.severity(g.hit_rate_avg).unwrap_or(0.0);
            severity_sum += sev;
            metric_count += 1;
            metrics.insert(
                "hit_rate".to_string(),
                json!({"value": g.hit_rate_avg, "direction": dir, "severity": sev}),
            );
        }
        // Error rate: absolute threshold, not IQR. Severity here is measured
        // in threshold multiples (how many × of the 3× baseline above it).
        let err_val = g.err_rate.unwrap_or(0.0);
        if err_val > err_threshold && err_val > 0.0 {
            let sev = (err_val - err_threshold) / err_threshold;
            severity_sum += sev;
            metric_count += 1;
            metrics.insert(
                "err_rate".to_string(),
                json!({"value": err_val, "direction": "high", "severity": sev}),
            );
        }

        if !metrics.is_empty() {
            let alias = g
                .group_key
                .as_ref()
                .and_then(|k| aliases.get(k).cloned().flatten())
                .or_else(|| g.group_key.clone());
            outliers.push(json!({
                "group_key": g.group_key,
                "alias": alias,
                "req_count": g.req_count,
                "metrics": metrics,
                "severity": severity_sum,
                "metric_count": metric_count,
            }));
        }
    }

    // Sort by total severity descending — worst offenders first.
    outliers.sort_by(|a, b| {
        let sa = a.get("severity").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let sb = b.get("severity").and_then(|v| v.as_f64()).unwrap_or(0.0);
        sb.partial_cmp(&sa).unwrap_or(std::cmp::Ordering::Equal)
    });

    Json(json!({
        "range": q.range,
        "dim": dim_col,
        "window": {
            "from": from.to_rfc3339(),
            "to": to.to_rfc3339(),
            "range_secs": range_secs,
        },
        "centers": {
            "duration_ms":   duration_box,
            "ttft_ms":       ttft_box,
            "queue_wait_ms": queue_box,
            "input_tokens":  input_box,
            "hit_rate":      hit_rate_box,
            "err_rate": {
                "avg": err_avg,
                "threshold": err_threshold,
            },
        },
        "outliers": outliers,
        "total_groups": groups.len(),
        "total_outliers": outliers.len(),
    }))
    .into_response()
}

// ═══════════════════════════════════════════════════════════
// OTel Traces — active span table + slow ring + OTLP exporter status.
// Reads through `Arc<dyn boom_core::TraceApi>` so boom-dashboard stays
// leaf-of-boom-core (no dep on boom-trace). The dashboard page polls
// snapshot every 2s for the "active spans" + "slow ring" tables, and
// the OTLP status endpoint every 5s for the connectivity indicator
// (mirrors the prompt-log OTLP status cadence).
// ═══════════════════════════════════════════════════════════

/// GET `/admin/trace/snapshot` — active + slow spans + counters.
/// Returns the in-memory snapshot (no DB hit). Polled by the admin
/// trace page every 2s for the live "active spans" table.
pub async fn trace_snapshot(
    _session: AdminSession,
    Extension(state): Extension<Arc<DashboardState>>,
) -> Response {
    let snap = state.trace.snapshot().await;
    Json(snap).into_response()
}

// ═══════════════════════════════════════════════════════════
// Alerts — active alerts + history, maintained by boom-main's alert
// reconciler. Reads through `Arc<dyn boom_core::AlertApi>` so
// boom-dashboard stays leaf-of-boom-core (no dep on boom-alert).
// The status page polls this for the nav red/green light and the
// alert cards.
// ═══════════════════════════════════════════════════════════

/// GET `/admin/alerts` — alert snapshot (healthy flag, active alerts,
/// cleared history). In-memory, no DB hit.
pub async fn alerts_snapshot(
    _session: AdminSession,
    Extension(state): Extension<Arc<DashboardState>>,
) -> Response {
    let snap = state.alerts.snapshot().await;
    Json(snap).into_response()
}

/// GET `/admin/trace/otlp-status` — live OTLP traces exporter state.
/// Returns `{ok:true, status:"online"|"offline", endpoint, ...}` when
/// configured, or `{ok:true, status:"disabled"}` when trace channel is
/// off. Mirrors the prompt-log `otlp-status` contract.
pub async fn trace_otlp_status(
    _session: AdminSession,
    Extension(state): Extension<Arc<DashboardState>>,
) -> Response {
    match state.trace.otlp_status().await {
        Some(snap) => Json(json!({
            "ok": true,
            "status": snap.status,
            "endpoint": snap.endpoint,
            "last_failure_ts": snap.last_failure_ts,
            "last_recovery_ts": snap.last_recovery_ts,
            "consecutive_probe_failures": snap.consecutive_probe_failures,
            "total_offline_episodes": snap.total_offline_episodes,
            "total_dropped_during_offline": snap.total_dropped_during_offline,
            "dropped_count": snap.dropped_count,
        }))
        .into_response(),
        None => Json(json!({
            "ok": true,
            "status": "disabled",
            "endpoint": "",
        }))
        .into_response(),
    }
}

/// POST `/admin/trace/otlp-probe` — manually probe the OTLP traces
/// exporter. On success returns `{ok:true, latency_ms}`; on failure
/// returns `{ok:false, error}`. Does NOT drive Online → Offline (only
/// repeated flush failures do) — same semantics as prompt-log's probe.
pub async fn trace_otlp_probe(
    _session: AdminSession,
    Extension(state): Extension<Arc<DashboardState>>,
) -> Response {
    match state.trace.probe_otlp().await {
        Some(boom_core::ProbeResult::Ok { latency_ms }) => {
            Json(json!({ "ok": true, "latency_ms": latency_ms })).into_response()
        }
        Some(boom_core::ProbeResult::Fail { error }) => {
            Json(json!({ "ok": false, "error": error })).into_response()
        }
        None => Json(json!({
            "ok": false,
            "error": "OTLP traces exporter not configured"
        }))
        .into_response(),
    }
}

/// POST `/admin/trace/otlp-ping` — probe a remote OTLP traces collector.
/// Body: `{ "endpoint": "...", "headers": {...}, "timeout_secs": 5 }`.
/// Sends an empty `ExportTraceServiceRequest` and returns `{ok, latency_ms}`
/// on success or `{ok:false, error}` on failure. Used by the connectivity
/// indicator above the endpoint input on the trace card — operator can
/// type a new endpoint and test it before saving. Symmetric with
/// `ping_otlp_endpoint` (the prompt-log equivalent).
pub async fn ping_trace_otlp_endpoint(
    _session: AdminSession,
    Extension(state): Extension<Arc<DashboardState>>,
    Json(req): Json<PingOtlpEndpointRequest>,
) -> Response {
    if req.endpoint.trim().is_empty() {
        return Json(json!({"ok": false, "error": "endpoint not configured"})).into_response();
    }
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
    if state
        .admin_tx
        .send(crate::state::AdminCommand::PingTraceOtlpEndpoint {
            endpoint: req.endpoint.clone(),
            headers: req.headers.clone(),
            timeout_secs: req.timeout_secs,
            reply: reply_tx,
        })
        .await
        .is_err()
    {
        return (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "Admin command handler unavailable",
        )
            .into_response();
    }
    match reply_rx.await {
        Ok(Ok(latency_ms)) => Json(json!({
            "ok": true,
            "latency_ms": latency_ms,
        }))
        .into_response(),
        Ok(Err(e)) => Json(json!({"ok": false, "error": e})).into_response(),
        Err(_) => (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "Admin command handler dropped reply",
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::{normalize_pagination, validate_key_limits, CreateKeyRequest};

    /// Numeric limits must reject negatives / non-finite budgets but accept
    /// absent values (unlimited) and zero.
    #[test]
    fn validate_key_limits_rejects_invalid_values() {
        assert!(validate_key_limits(None, None, None, None, None).is_ok());
        assert!(validate_key_limits(Some(0), Some(0), Some(0.0), Some(0), None).is_ok());
        assert!(
            validate_key_limits(Some(60), Some(1000), Some(12.5), Some(4), Some("30d")).is_ok()
        );
        // Empty/blank duration means "clear the field", not invalid input.
        assert!(validate_key_limits(None, None, None, None, Some("")).is_ok());
        assert!(validate_key_limits(None, None, None, None, Some("   ")).is_ok());

        assert!(validate_key_limits(Some(-1), None, None, None, None).is_err());
        assert!(validate_key_limits(None, Some(-1), None, None, None).is_err());
        assert!(validate_key_limits(None, None, Some(-0.01), None, None).is_err());
        assert!(validate_key_limits(None, None, Some(f64::NAN), None, None).is_err());
        assert!(validate_key_limits(None, None, Some(f64::INFINITY), None, None).is_err());
        assert!(validate_key_limits(None, None, None, Some(-1), None).is_err());

        // Malformed durations must fail here instead of silently becoming a
        // lifetime budget at auth time.
        for raw in ["1mo", "30", "d", "0d", "1.5d"] {
            assert!(
                validate_key_limits(None, None, None, None, Some(raw)).is_err(),
                "{raw:?} must be rejected"
            );
        }
    }

    #[test]
    fn normalize_pagination_clamps_invalid_values() {
        assert_eq!(normalize_pagination(0, 0), (1, 1));
        assert_eq!(normalize_pagination(-3, -20), (1, 1));
        assert_eq!(normalize_pagination(2, 5000), (2, 1000));
    }

    /// CSV import must honor a `max_parallel_requests` column instead of
    /// silently dropping it, while files without the column keep working
    /// (header-based mapping → missing field = None).
    #[test]
    fn csv_import_reads_max_parallel_requests() {
        let with_column = "key_alias,max_parallel_requests\nalice,1\nbob,\n";
        let (reqs, errors) = super::parse_csv(with_column.as_bytes());
        assert!(errors.is_empty(), "unexpected errors: {errors:?}");
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].max_parallel_requests, Some(1));
        assert_eq!(reqs[1].max_parallel_requests, None);

        let legacy = "key_alias,rpm_limit\ncarol,60\n";
        let (reqs, errors) = super::parse_csv(legacy.as_bytes());
        assert!(errors.is_empty(), "unexpected errors: {errors:?}");
        assert_eq!(reqs[0].max_parallel_requests, None);
        assert_eq!(reqs[0].rpm_limit, Some(60));
    }

    /// Lock in the three-state JSON semantics of `CreateKeyRequest::plan_name`:
    ///   - field absent      → None             (use default_plan at runtime)
    ///   - `plan_name: null`  → Some(None)       (explicit "no plan")
    ///   - `plan_name: "x"`   → Some(Some("x"))  (assign to plan "x")
    ///
    /// Regression guard: if the deserialize_some helper breaks, these will fail.
    #[test]
    fn create_key_request_plan_name_three_state_deserialization() {
        let absent: CreateKeyRequest = serde_json::from_str(r#"{"key_alias":"a"}"#).unwrap();
        assert_eq!(absent.plan_name, None);

        let null: CreateKeyRequest =
            serde_json::from_str(r#"{"key_alias":"a","plan_name":null}"#).unwrap();
        assert_eq!(null.plan_name, Some(None));

        let named: CreateKeyRequest =
            serde_json::from_str(r#"{"key_alias":"a","plan_name":"default"}"#).unwrap();
        assert_eq!(named.plan_name, Some(Some("default".to_string())));
    }

    #[test]
    fn logs_range_from_supports_short_windows_and_defaults_to_24h() {
        let now = chrono::Utc::now();
        assert!(super::logs_range_from("all").is_none());

        let assert_near_secs = |range: &str, expected_secs: i64| {
            let from = super::logs_range_from(range).expect("bounded range must return Some");
            let diff = (now - from).num_seconds();
            assert!(
                (diff - expected_secs).abs() <= 5,
                "range={range}: expected ~{expected_secs}s ago, got {diff}s"
            );
        };
        assert_near_secs("1h", 3_600);
        assert_near_secs("6h", 6 * 3_600);
        assert_near_secs("24h", 24 * 3_600);
        assert_near_secs("3d", 3 * 86_400);
        assert_near_secs("7d", 7 * 86_400);
        assert_near_secs("30d", 30 * 86_400);
        assert_near_secs("unknown", 24 * 3_600);
    }
}
