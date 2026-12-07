//! 请求日志的错误装配层。批量写入管道（channel + 批量 INSERT + 重试）
//! 已迁入 boom-audit `writer.rs`（表所有权归 boom-audit，§3）；本模块
//! 只保留依赖 AppState / AuthIdentity / DebugStore 的错误路径胶水，
//! 并重导出管道公共面，使 routes.rs / state.rs 的既有引用零改动。

pub use boom_audit::{log_request, start_log_writer, LogWriter, RequestLog};

use std::sync::LazyLock;
use std::time::{Duration, Instant};

use boom_core::types::AuthIdentity;
use boom_core::types::Usage;
use boom_core::{DebugErrorEntry, GatewayError};
use crate::state::AppState;

/// Dedup cache for log suppression (expected rejections, model/key access
/// errors, upstream failures, auth failures).
/// Key: "{error_type}:{key_hash}:{model}", auto-expires after 60 s.
/// Within the window, only the first error per (type, key, model) is written
/// to DB and console; subsequent occurrences are silently dropped.
static REJECTION_DEDUP: LazyLock<moka::sync::Cache<String, ()>> = LazyLock::new(|| {
    moka::sync::Cache::builder()
        .time_to_live(Duration::from_secs(60))
        .max_capacity(10_000)
        .build()
});

/// Helper to log an error from a route handler. Call this before returning the error.
/// `request_body` is an optional serialized request JSON for debug recording.
pub fn log_error(
    state: &AppState,
    identity: &AuthIdentity,
    model: &str,
    api_path: &str,
    is_stream: bool,
    start: Instant,
    error: &GatewayError,
    request_id: Option<String>,
    deployment_id: Option<String>,
    request_body: Option<String>,
    client_ip: Option<String>,
    user_tags: crate::routes::UserTags,
) {
    log_error_with_usage(
        state,
        identity,
        model,
        api_path,
        is_stream,
        start,
        error,
        request_id,
        deployment_id,
        request_body,
        client_ip,
        user_tags,
        None,
        None,
        None,
    );
}

/// [`log_error`] + the scheduling-policy label — for error paths that
/// already went through routing (e.g. rollback finalize). Plain error rows
/// used to persist NULL schedule_policy, so the audit Policy column showed
/// "-" and the policy filter came up empty exactly for the requests one
/// wants to filter by (miss / inert / retry-error rows).
pub fn log_error_with_policy(
    state: &AppState,
    identity: &AuthIdentity,
    model: &str,
    api_path: &str,
    is_stream: bool,
    start: Instant,
    error: &GatewayError,
    request_id: Option<String>,
    deployment_id: Option<String>,
    request_body: Option<String>,
    client_ip: Option<String>,
    user_tags: crate::routes::UserTags,
    schedule_policy: Option<String>,
) {
    log_error_with_usage(
        state,
        identity,
        model,
        api_path,
        is_stream,
        start,
        error,
        request_id,
        deployment_id,
        request_body,
        client_ip,
        user_tags,
        None,
        None,
        schedule_policy,
    );
}

/// Same as `log_error` but with an explicit `queue_wait_ms` value.
///
/// Used by the flow-control timeout path: the request actually queued
/// before timing out, so its audit log must record the wait. Other error
/// paths default to `None` via `log_error` (the request never entered
/// the queue, or the queue wait is unknown at the error site).
pub fn log_error_with_queue_wait(
    state: &AppState,
    identity: &AuthIdentity,
    model: &str,
    api_path: &str,
    is_stream: bool,
    start: Instant,
    error: &GatewayError,
    request_id: Option<String>,
    deployment_id: Option<String>,
    request_body: Option<String>,
    client_ip: Option<String>,
    user_tags: crate::routes::UserTags,
    queue_wait_ms: Option<i32>,
) {
    log_error_with_usage(
        state,
        identity,
        model,
        api_path,
        is_stream,
        start,
        error,
        request_id,
        deployment_id,
        request_body,
        client_ip,
        user_tags,
        None,
        queue_wait_ms,
        None,
    );
}

/// Log an auth-phase error from the extractor, before `AuthIdentity` exists.
///
/// Constructs a minimal identity keyed by `hash_token(raw_key)` — enough to
/// populate `boom_request_log` (whose `key_hash` column is NOT NULL) and to
/// drive `REJECTION_DEDUP` for `KeyExpired` / `KeyBlocked` / `AuthError`.
///
/// `AuthError` (401) is deduped like the other members — one console + DB
/// record per (type, key) per 60s window. The `model` column is filled with
/// the placeholder `"<auth>"` because the request hasn't been routed yet and
/// the real model is unknown.
///
/// `raw_key` is the original key string the client sent (before any
/// `pre_auth` hook replacement). Hashing it here is consistent with
/// `DbAuthenticator::hash_token`, so dedup keys line up with the
/// in-DB `key_hash` column for the same key.
pub fn log_auth_error(
    state: &AppState,
    raw_key: &str,
    api_path: &str,
    start: Instant,
    error: &GatewayError,
    request_id: Option<String>,
    client_ip: Option<String>,
    user_tags: crate::routes::UserTags,
) {
    let key_hash = boom_auth::DbAuthenticator::hash_token(raw_key);
    let identity = AuthIdentity {
        key_hash,
        key_name: None,
        key_alias: None,
        user_id: None,
        team_id: None,
        team_alias: None,
        models: vec![],
        team_models: vec![],
        rpm_limit: None,
        tpm_limit: None,
        max_parallel_requests: None,
        max_budget: None,
        budget_period_secs: None,
        spend: 0.0,
        blocked: false,
        expires_at: None,
        metadata: serde_json::Value::Null,
    };

    log_error_with_usage(
        state,
        &identity,
        "<auth>",
        api_path,
        false,
        start,
        error,
        request_id,
        None,
        None,
        client_ip,
        user_tags,
        None,
        None,
        None,
    );

}

/// Error logging variant for composite providers that may have completed
/// successful child calls before the parent request failed.
///
/// `queue_wait_ms` carries the flow-control queue wait when this is the
/// flow-control timeout path; pass `None` for all other error sites
/// (request never queued, or queue wait unknown).
pub fn log_error_with_usage(
    state: &AppState,
    identity: &AuthIdentity,
    model: &str,
    api_path: &str,
    is_stream: bool,
    start: Instant,
    error: &GatewayError,
    request_id: Option<String>,
    deployment_id: Option<String>,
    request_body: Option<String>,
    client_ip: Option<String>,
    user_tags: crate::routes::UserTags,
    usage: Option<&Usage>,
    queue_wait_ms: Option<i32>,
    schedule_policy: Option<String>,
) {
    if error.should_dedup_log() {
        let dedup_key = format!("{}:{}:{}", error.error_type(), identity.key_hash, model);
        if REJECTION_DEDUP.get(&dedup_key).is_some() {
            // Deduplicated — skip both DB log and console output.
            return;
        }
        REJECTION_DEDUP.insert(dedup_key, ());
        // First rejection in this window — log to console and DB.
        tracing::warn!(
            status_code = error.status_code(),
            error_type = error.error_type(),
            key = identity.key_alias.as_deref().or(identity.key_name.as_deref()).unwrap_or("-"),
            model = model,
            "{:.80}",
            error.to_string()
        );
    }

    // Explicit label wins (rollback finalize paths pass the captured label,
    // with "+rollback" provenance after a successful fallback). Otherwise
    // deployment_id discriminates routed vs rejected: errors with a
    // deployment got past routing, so label them with the live policy;
    // pre-routing failures (auth/limits/model-not-found) never consulted
    // the policy and stay NULL.
    let schedule_policy = schedule_policy.or_else(|| {
        deployment_id
            .as_ref()
            .map(|_| crate::routes::routing_policy_label(&state.router))
    });

    log_request(
        state.log_writer.as_deref(),
        RequestLog {
            request_id: request_id.clone(),
            key_hash: identity.key_hash.clone(),
            key_name: identity.key_name.clone(),
            key_alias: identity.key_alias.clone(),
            team_id: identity.team_id.clone(),
            model: model.to_string(),
            model_name: None,
            api_path: api_path.to_string(),
            is_stream,
            status_code: error.status_code(),
            error_type: Some(error.error_type().to_string()),
            error_message: Some(error.to_string()),
            input_tokens: usage.map(|usage| {
                usage.prompt_tokens.min(i32::MAX as u32) as i32
            }),
            output_tokens: usage.map(|usage| {
                usage.completion_tokens.min(i32::MAX as u32) as i32
            }),
            duration_ms: Some(start.elapsed().as_millis() as i32),
            ttft_ms: None,
            deployment_id,
            client_ip: client_ip.clone(),
            cached_tokens: usage
                .and_then(|usage| usage.prompt_tokens_details.as_ref())
                .and_then(|details| details.cached_tokens)
                .map(i64::from),
            schedule_policy,
            kv_hit_blocks: None,
            kv_input_blocks: None,
            trie_blocks: None,
            trie_max_blocks: None,
            request_tokens: None,
            queue_wait_ms,
            user_tags,
        },
    );

    // Debug recording — capture upstream errors with full request body.
    // `context_length_exceeded` is included: rollback passthrough rows are
    // exactly the ones an operator filters for and drills into — without
    // it the Debug-page error viewer 404s on those request_ids.
    if state.debug_store.is_enabled() && error.should_log_to_db() {
        let error_type = error.error_type();
        if error_type == "upstream_error"
            || error_type == "provider_error"
            || error_type == "timeout"
            || error_type == "context_length_exceeded"
        {
            let (upstream_status, upstream_body) = match error {
                GatewayError::UpstreamError { status, message } => {
                    (Some(*status), Some(message.clone()))
                }
                // Rollback 502→400 passthrough: the variant carries the raw
                // upstream message (the original status was 400).
                GatewayError::ContextLengthExceeded(message) => {
                    (Some(400), Some(message.clone()))
                }
                _ => (None, None),
            };

            let rid = request_id.unwrap_or_default();
            if !rid.is_empty() {
                state.debug_store.record(DebugErrorEntry {
                    request_id: rid,
                    key_hash: identity.key_hash.clone(),
                    key_alias: identity.key_alias.clone(),
                    model: model.to_string(),
                    api_path: api_path.to_string(),
                    is_stream,
                    created_at: chrono::Utc::now().to_rfc3339(),
                    status_code: error.status_code(),
                    error_type: error_type.to_string(),
                    error_message: error.to_string(),
                    upstream_status,
                    upstream_body,
                    request_body,
                    block_rule: None,
                });
            }
        }
    }
}
