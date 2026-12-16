use crate::extractor::{CachedJson, RequiredAuth};
use crate::request_log::{
    log_error, log_error_with_usage, log_request, RequestLog,
};
use crate::state::AppState;
use axum::extract::{ConnectInfo, Path, State};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::IntoResponse;
use axum::Json;
use boom_core::anthropic::{
    anthropic_request_to_openai, openai_response_to_anthropic, AnthropicStreamTranscoder,
};
use boom_core::kv_event::PreparedPrefix;
use boom_core::provider::{ProviderBilling, ProviderCallContext, ProviderCost};
use boom_core::responses::{
    normalize_input_items, openai_chat_to_responses_with_custom_tools,
    previous_response_id_without_store, responses_request_to_openai_with_history, ResponsesRequest,
    ResponsesStreamTranscoder,
};
use boom_core::types::*;
use boom_core::GatewayError;
use boom_ctxaware::AgentStatsTracker;
use boom_flowcontrol::FlowControlledStream;
use boom_limiter::{
    decimal_to_micros, micros_to_decimal, ConcurrencyGuard, CumulativeKind, GuardedStream,
    PlanStore, QuotaScope, RateLimitPlan,
};
use boom_promptlog::{PromptLogEntry, PromptLogStream};
use boom_routing::{InFlightGuard, ModelCostRate, Router};
use boom_trace::{parse_traceparent, TraceGuard, W3cContext};
use futures::StreamExt;
use std::convert::Infallible;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Instant;

#[allow(clippy::too_many_arguments)]
/// Prompt-log rollback evidence (design 2026-12-15): the first failed
/// deployment, the ORIGIN error, and the per-hop timeline with full error
/// text — assembled from the dispatch outcome. `None` when the request
/// never entered the rollback chain (direct hit / hop-0 guard failure):
/// the key then serializes away and legacy entries stay shape-identical.
/// The audit row deliberately does NOT carry this (debug info belongs to
/// the debug channel; the Logs/KVC-DFX pages are untouched).
fn rollback_prompt_log_json(
    first_error: Option<&str>,
    hops: &[crate::dispatch::ExecutedHop],
) -> Option<serde_json::Value> {
    if first_error.is_none() && hops.is_empty() {
        return None;
    }
    Some(serde_json::json!({
        // The chain's entry point: hops[0].from is the FIRST failed
        // deployment (the timeline records retry hops only, so [0]'s
        // `from` is the origin instance).
        "first_failed": hops.first().and_then(|h| h.from.clone()),
        "first_error": first_error,
        "hops": hops
            .iter()
            .map(|h| {
                serde_json::json!({
                    "stage": h.stage.label(),
                    "from": h.from,
                    "to": h.to,
                    "ms": h.ms,
                    "error": h.error,
                })
            })
            .collect::<Vec<_>>(),
    }))
}

fn write_prompt_log_error(
    state: &AppState,
    should_capture: bool,
    request_body: Option<&Arc<serde_json::Value>>,
    trace_id: Option<String>,
    request_id: &str,
    identity: &AuthIdentity,
    model: &str,
    api_path: &str,
    is_stream: bool,
    client_ip: &str,
    headers: Option<&std::collections::HashMap<String, String>>,
    error: &GatewayError,
    raw_capture: Option<&boom_core::provider::SharedRawCapture>,
    pl_raw_capture: Option<&boom_core::provider::SharedRawCapture>,
    rollback: Option<serde_json::Value>,
    start: Instant,
    trace_guard: Option<&mut boom_trace::TraceGuard>,
) {
    // Mark the trace span as ending in error (does not short-circuit — we
    // still write prompt log entries below when should_capture is on).
    if let Some(g) = trace_guard {
        g.mark_error(error.error_type().to_string(), error.to_string());
    }
    // Trace: snapshot the raw upstream exchange onto the span before any drain
    // below — and before the `!should_capture` early return, since trace body
    // capture is independent of the prompt log channel.
    if let Some(cap) = raw_capture {
        let inner = state.inner.load();
        if let Some(trace_cfg) = inner.config.trace.as_ref() {
            if trace_cfg.enabled && trace_cfg.capture_body {
                stamp_upstream_exchange(
                    &state.trace,
                    request_id,
                    cap,
                    trace_cfg.max_body_bytes,
                    trace_cfg.capture_tool_details,
                );
            }
        }
    }
    if !should_capture {
        return;
    }
    let Some(request_body) = request_body else {
        return;
    };

    let request_entry = PromptLogEntry::new_request(
        request_id,
        trace_id,
        &identity.key_hash,
        identity.key_alias.as_deref(),
        identity.team_alias.as_deref(),
        model,
        api_path,
        is_stream,
        request_body.clone(),
        Some(client_ip),
        headers.cloned(),
    );
    state.prompt_log_writer.send(request_entry.clone());

    let mut response_entry = PromptLogEntry::new_response_from(&request_entry);
    // Raw upstream exchange from the provider side channel. The channel may
    // exist because trace voted for it — record into the entry only when the
    // prompt log's own capture_raw_upstream switch is on (pl_raw_capture).
    // Covers upstream HTTP error bodies and parse failures uniformly.
    if let Some(cap) = pl_raw_capture {
        response_entry.set_raw_exchange(cap.take_request_body(), cap.take_response_body());
    }
    // Parse failures carry the raw upstream body — record it verbatim
    // (when capture_raw_upstream did not supply it via raw_response) so
    // non-standard upstreams are diagnosable from the prompt log alone.
    // Valid JSON bodies are stored as JSON; non-JSON bodies fall back to a
    // string value.
    if pl_raw_capture.is_none() {
        if let Some(raw) = error.raw_upstream_body() {
            let raw_value = serde_json::from_str::<serde_json::Value>(raw)
                .unwrap_or_else(|_| serde_json::Value::String(raw.to_string()));
            response_entry.set_raw_upstream_response(Arc::new(raw_value));
        }
    }
    response_entry.set_response(Arc::new(openai_error_body(error)));
    response_entry.set_status(
        error.status_code() as i32,
        start.elapsed().as_millis() as u64,
    );
    let error_code = match error {
        GatewayError::ModelNotFound(_) | GatewayError::ModelNotAllowed(_) => {
            boom_promptlog::error_code::MODEL_NOT_ALLOWED
        }
        GatewayError::ClientBlocked { .. } => boom_promptlog::error_code::CLIENT_BLOCKED,
        GatewayError::AuthError(_) | GatewayError::KeyExpired | GatewayError::KeyBlocked => {
            boom_promptlog::error_code::AUTH_FAILED
        }
        GatewayError::RateLimitExceeded { .. } | GatewayError::ConcurrencyExceeded { .. } => {
            boom_promptlog::error_code::RATE_LIMITED
        }
        GatewayError::UpstreamTimeout => boom_promptlog::error_code::TIMEOUT,
        GatewayError::UpstreamError { .. }
        | GatewayError::ProviderError(_)
        | GatewayError::UpstreamParseError { .. } => boom_promptlog::error_code::UPSTREAM_ERROR,
        GatewayError::ConfigError(_) | GatewayError::InternalError(_) => {
            boom_promptlog::error_code::INTERNAL_ERROR
        }
        _ => boom_promptlog::error_code::UPSTREAM_ERROR,
    };
    response_entry.set_error(error_code, error.to_string());
    if let Some(rb) = rollback {
        response_entry.set_rollback(std::sync::Arc::new(rb));
    }
    state.prompt_log_writer.send(response_entry);
}

fn mark_trace_error(trace_guard: &mut Option<TraceGuard>, error: &GatewayError) {
    if let Some(g) = trace_guard.as_mut() {
        g.mark_error(error.error_type().to_string(), error.to_string());
    }
}

/// The child `traceparent` for the upstream call, plus the inbound
/// `tracestate` to forward. A synthetic root has an empty `trace_state`, so
/// it never inherits an unrelated inbound `tracestate`.
fn upstream_child_trace_context(
    parent: &W3cContext,
    gateway_span_id: [u8; 8],
) -> (String, Option<String>) {
    (
        boom_trace::build_child_traceparent(parent.trace_id, gateway_span_id, parent.sampled),
        (!parent.trace_state.is_empty()).then(|| parent.trace_state.clone()),
    )
}

/// Snapshot the provider-side raw capture into per-attempt span records:
/// 1-based numbering, provider as recorded, request body only when non-empty,
/// response frames joined with the SSE frame separator. Retained bodies are
/// capped at `max_body_bytes` (0 = unlimited) so the span — and through it
/// the active map, the recent ring and the OTLP queue — never pins full
/// MB-scale upstream exchanges.
fn map_raw_attempts(
    attempts: Vec<boom_core::provider::RawAttempt>,
    max_body_bytes: usize,
) -> Vec<boom_trace::UpstreamAttempt> {
    attempts
        .into_iter()
        .enumerate()
        .map(|(idx, attempt)| boom_trace::UpstreamAttempt {
            attempt: idx as u32 + 1,
            provider: attempt.provider,
            request_body: cap_body(attempt.request_body, max_body_bytes),
            response_body: join_frames_within_cap(&attempt.response_frames, max_body_bytes),
        })
        .collect()
}
/// Cap a retained attempt body at `max_body_bytes` (0 = unlimited); an
/// empty body stays `None` so the "no body" semantics are preserved.
fn cap_body(body: String, max_body_bytes: usize) -> Option<String> {
    if body.is_empty() {
        return None;
    }
    Some(if max_body_bytes == 0 {
        body
    } else {
        boom_trace::truncate_at_byte_boundary(body, max_body_bytes)
    })
}

/// Join SSE frames with `\n\n` while staying inside `max_body_bytes`
/// (0 = unlimited): frames are appended one at a time and the join is cut at
/// the first frame that crosses the cap, so the full multi-frame join is
/// never materialized just to be truncated afterwards. The `\n\n` separator
/// is preserved for every frame kept and "no frames" stays `None`.
fn join_frames_within_cap(frames: &[String], max_body_bytes: usize) -> Option<String> {
    if frames.is_empty() {
        return None;
    }
    let mut joined = String::new();
    for (idx, frame) in frames.iter().enumerate() {
        if idx > 0 {
            joined.push_str("\n\n");
        }
        joined.push_str(frame);
        if max_body_bytes != 0 && joined.len() > max_body_bytes {
            return Some(boom_trace::truncate_at_byte_boundary(
                joined,
                max_body_bytes,
            ));
        }
    }
    Some(joined)
}

/// Stamp the raw upstream exchange on the active span: attempts first, then
/// the provider-bound input from the LAST parseable request body (retries
/// append, so the last call is the one that served the response). An
/// unparseable body leaves provider-bound input as captured and only logs
/// at debug level; the attempts are still recorded.
///
/// MUST run before the prompt log drains the capture channel via
/// `take_request_body` / `take_response_body`, otherwise the span sees an
/// empty exchange.
fn stamp_upstream_exchange(
    reg: &boom_trace::TraceRegistry,
    request_id: &str,
    cap: &boom_core::provider::SharedRawCapture,
    max_body_bytes: usize,
    capture_tool_details: bool,
) {
    let raw_attempts = cap.snapshot_attempts();
    let bound = raw_attempts
        .iter()
        .rev()
        .find_map(|attempt| serde_json::from_str::<serde_json::Value>(&attempt.request_body).ok());
    let had_body = raw_attempts
        .iter()
        .any(|attempt| !attempt.request_body.is_empty());
    let attempts = map_raw_attempts(raw_attempts, max_body_bytes);
    reg.record_span_upstream_attempts(request_id, attempts);
    if let Some(body) = bound {
        reg.set_span_provider_bound_request(
            request_id,
            Arc::new(body),
            max_body_bytes,
            capture_tool_details,
        );
    } else if had_body {
        tracing::debug!(
            request_id = %request_id,
            "upstream request body is not JSON; provider-bound input left as captured"
        );
    }
}

/// Extract client IP from request headers with TCP fallback.
/// Priority: X-Real-IP > X-Forwarded-For (first IP) > TCP remote addr > "unknown".
pub(crate) fn extract_client_ip(
    headers: &axum::http::HeaderMap,
    remote_addr: Option<std::net::SocketAddr>,
) -> String {
    // Try X-Real-IP first (set by nginx etc.)
    if let Some(val) = headers.get("X-Real-IP").and_then(|v| v.to_str().ok()) {
        let ip = val.trim();
        if !ip.is_empty() {
            return ip.to_string();
        }
    }
    // Try X-Forwarded-For (first IP in the list).
    if let Some(val) = headers.get("X-Forwarded-For").and_then(|v| v.to_str().ok()) {
        if let Some(ip) = val.split(',').next() {
            let ip = ip.trim();
            if !ip.is_empty() {
                return ip.to_string();
            }
        }
    }
    // Fallback to TCP connection remote address.
    if let Some(addr) = remote_addr {
        return addr.ip().to_string();
    }
    "unknown".to_string()
}

/// Policy label for the request log's schedule_policy column on the
/// non-kvc routing path. Every routed request gets its real policy name so
/// the schedule analytics report can attribute it (NULL shows up as
/// 'unknown' there). "kvc_aware" is normalized to the orchestrator's "kvc"
/// short label so single-candidate fallbacks share the same series name.
pub(crate) fn routing_policy_label(router: &Router) -> String {
    match router.policy_name().as_str() {
        "kvc_aware" => "kvc".to_string(),
        other => other.to_string(),
    }
}

/// Per-user attribution tags: one slot per configured header (max 3), stored
/// as the independent `boom_request_log.user_tag1/2/3` columns. Slot i holds
/// the value of configured header i — stable slot positions, so reordering
/// the header list changes which slot a value lands in.
pub(crate) use boom_core::UserTags;

/// Extract the per-user attribution tags from the configured headers.
///
/// `configured` is the DB-authoritative header-name list (UserTagStore, up
/// to 3 entries). Each slot is filled independently: a missing or
/// whitespace-only header leaves that slot NULL (slots are NOT compressed),
/// and each value is truncated to 256 bytes at a char boundary (header
/// values can legally reach 8 KiB). Repeated occurrences of one header are
/// joined with ','. All-NULL when the feature is unconfigured — display-only
/// attribution, never used for auth/routing decisions.
pub(crate) fn extract_user_tags(
    configured: &[String],
    headers: &axum::http::HeaderMap,
) -> UserTags {
    const USER_TAG_MAX_BYTES: usize = 256;
    const USER_TAG_MAX_HEADERS: usize = 3;

    let mut tags: UserTags = [None, None, None];
    for (slot, raw) in configured.iter().take(USER_TAG_MAX_HEADERS).enumerate() {
        let raw = raw.trim();
        if raw.is_empty() {
            continue;
        }
        // Normalize to lowercase so config edits that only change case
        // still hit the same header. from_bytes also rejects invalid names.
        let Ok(name) = axum::http::HeaderName::from_bytes(raw.to_ascii_lowercase().as_bytes())
        else {
            continue;
        };
        // from_utf8_lossy, not to_str(): header values may legally carry
        // non-ASCII bytes (obs-text), and dropping them would lose
        // attribution for e.g. non-ASCII usernames.
        let values: Vec<String> = headers
            .get_all(&name)
            .iter()
            .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
            .collect();
        let mut joined = values.join(",").trim().to_string();
        if joined.is_empty() {
            continue;
        }
        if joined.len() > USER_TAG_MAX_BYTES {
            let mut end = USER_TAG_MAX_BYTES;
            while end > 0 && !joined.is_char_boundary(end) {
                end -= 1;
            }
            joined.truncate(end);
        }
        tags[slot] = Some(joined);
    }
    tags
}

fn new_request_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

// ============================================================
// Rate-limit helpers
// ============================================================

/// Resolve a key's effective (rpm, tpm) limits.
///
/// `rate_limit.enabled` is the **fallback switch**, not a global on/off:
/// - `enabled=true` (default): keys with no plan and no DB rpm/tpm_limit
///   inherit `default_rpm` / `default_tpm` as a safety net.
/// - `enabled=false`: unconfigured keys get no fallback — only keys that
///   carry their own limits (plan assignment or DB columns) are constrained.
///
/// Keys with explicit configuration always win over the fallback. Zero values
/// are dropped — interpreted as "no limit" rather than "block all", matching
/// how litellm treats `rpm_limit: 0`.
fn effective_key_limits(
    identity: &AuthIdentity,
    cfg: &boom_limiter::RateLimitFallback,
) -> (Option<u64>, Option<u64>) {
    if !cfg.enabled {
        return (
            identity.rpm_limit.filter(|v| *v > 0),
            identity.tpm_limit.filter(|v| *v > 0),
        );
    }
    let rpm = identity
        .rpm_limit
        .or(Some(cfg.default_rpm))
        .filter(|v| *v > 0);
    let tpm = identity.tpm_limit.or(cfg.default_tpm).filter(|v| *v > 0);
    (rpm, tpm)
}

/// Materialize the fallback `window_limits` list. Empty when the fallback
/// switch is off — operator explicitly opted out, so the section's custom
/// windows must not constrain traffic either.
fn effective_window_limits(
    raw: &[Vec<u64>],
    cfg: &boom_limiter::RateLimitFallback,
) -> Vec<boom_core::types::WindowLimit> {
    if !cfg.enabled {
        return Vec::new();
    }
    raw.iter()
        .filter_map(|w| {
            if w.len() >= 2 {
                Some(boom_core::types::WindowLimit {
                    counts: Some(w[0]),
                    tokens: None,
                    costs: None,
                    window_secs: w[1],
                })
            } else {
                None
            }
        })
        .collect()
}

/// Fold rpm/tpm shorthand into the 60s slot of an existing window list.
///
/// Rules:
/// - If a 60s counts window already exists (from explicit `window_limits`),
///   leave its `counts` alone (user config wins over shorthand) but attach
///   `tpm` to its `tokens` dimension when unset — so a single window admits
///   both caps instead of spawning a parallel 60s window.
/// - Otherwise push a new 60s window carrying whichever of rpm/tpm is set.
/// - No-op when both are None.
fn fold_rpm_tpm_into_60s(
    windows: &mut Vec<boom_core::types::WindowLimit>,
    rpm: Option<u64>,
    tpm: Option<u64>,
) {
    if rpm.is_none() && tpm.is_none() {
        return;
    }
    let has_60s_counts = windows
        .iter()
        .any(|w| w.window_secs == 60 && w.counts.is_some());
    if !has_60s_counts {
        windows.push(boom_core::types::WindowLimit {
            counts: rpm,
            tokens: tpm,
            costs: None,
            window_secs: 60,
        });
    } else if tpm.is_some() {
        if let Some(slot) = windows
            .iter_mut()
            .find(|w| w.window_secs == 60 && w.counts.is_some() && w.tokens.is_none())
        {
            slot.tokens = tpm;
        }
    }
}

// ═══════════════════════════════════════════════════════════
// Prompt logging — records request/response metadata on the prompt log
// ═══════════════════════════════════════════════════════════

// ============================================================
// InFlightStream — wraps a stream with an InFlightGuard so the
// guard is released when the stream is fully consumed or dropped.
// ============================================================

struct InFlightStream<S> {
    inner: S,
    _guard: InFlightGuard,
}

impl<S> InFlightStream<S> {
    fn new(inner: S, guard: InFlightGuard) -> Self {
        Self {
            inner,
            _guard: guard,
        }
    }
}

impl<S: futures::Stream + Unpin> futures::Stream for InFlightStream<S> {
    type Item = S::Item;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.inner).poll_next(cx)
    }
}

// ============================================================
// LoggedStream — delays log write until the stream is fully consumed
// ============================================================

type UsageTracker = std::sync::Arc<std::sync::Mutex<UsageTrackerState>>;

/// Accumulated usage from the upstream stream, read by LoggedStream on drop.
#[derive(Default, Clone)]
struct UsageTrackerState {
    prompt_tokens: Option<i32>,
    completion_tokens: Option<i32>,
    /// Real KV-cache hit reported by vLLM in the final usage chunk
    /// (prompt_tokens_details.cached_tokens). None if the chunk didn't carry it.
    cached_tokens: Option<i32>,
    /// Anthropic-style explicit prompt-cache split (issue #57). Carried on
    /// StreamUsage's internal-only slots by the Anthropic stream converter.
    cache_read_input_tokens: Option<i32>,
    cache_creation_input_tokens: Option<i32>,
    /// Reasoning tokens (OpenAI completion_tokens_details.reasoning_tokens).
    reasoning_tokens: Option<i32>,
}

impl UsageTrackerState {
    /// Merge one stream chunk's usage. Per-field last-value-wins, but a
    /// chunk that omits a field (None) never erases an earlier value:
    /// Anthropic reports input tokens in message_start and output tokens in
    /// the final message_delta, so a naive "overwrite everything" merge
    /// would null out input_tokens once the last chunk landed.
    fn note_chunk_usage(&mut self, u: &StreamUsage) {
        if u.prompt_tokens.is_some() {
            self.prompt_tokens = u.prompt_tokens;
        }
        if u.completion_tokens.is_some() {
            self.completion_tokens = u.completion_tokens;
        }
        if let Some(cached) = u
            .prompt_tokens_details
            .as_ref()
            .and_then(|d| d.cached_tokens)
        {
            self.cached_tokens = Some(cached as i32);
        }
        if u.cache_read_input_tokens.is_some() {
            self.cache_read_input_tokens = u.cache_read_input_tokens;
        }
        if u.cache_creation_input_tokens.is_some() {
            self.cache_creation_input_tokens = u.cache_creation_input_tokens;
        }
        if let Some(reasoning) = u
            .completion_tokens_details
            .as_ref()
            .and_then(|d| d.reasoning_tokens)
        {
            self.reasoning_tokens = Some(reasoning as i32);
        }
    }
}

#[derive(Default, Clone)]
struct StreamMetaState {
    response_id: Option<String>,
    response_model: Option<String>,
    finish_reasons: std::collections::BTreeMap<u32, String>,
    stream_error: Option<(String, String)>,
}

type StreamMetaTracker = Arc<std::sync::Mutex<StreamMetaState>>;

/// Finish reasons recorded on the span for a streamed request. An in-band
/// failure sentinel wins; a stream that ended without any terminal marker is
/// reported as `interrupted` instead of an empty list — a markerless end is
/// the one state the client observes as a cut stream, not a completion.
fn stream_finish_reasons(meta: &StreamMetaState) -> Vec<String> {
    if meta.stream_error.is_some() {
        return vec!["error".to_string()];
    }
    if meta.finish_reasons.is_empty() {
        return vec!["interrupted".to_string()];
    }
    meta.finish_reasons.values().cloned().collect()
}

fn note_stream_response_id(tracker: &StreamMetaTracker, response_id: &str) {
    if response_id.is_empty() {
        return;
    }
    if let Ok(mut state) = tracker.lock() {
        if state.response_id.is_none() {
            state.response_id = Some(response_id.to_string());
        }
    }
}

fn note_stream_chunk_meta(tracker: &StreamMetaTracker, chunk: &ChatStreamChunk) {
    let Ok(mut state) = tracker.lock() else {
        return;
    };
    if state.response_id.is_none() && !chunk.id.is_empty() {
        state.response_id = Some(chunk.id.clone());
    }
    if state.response_model.is_none() && !chunk.model.is_empty() {
        state.response_model = Some(chunk.model.clone());
    }
    for choice in &chunk.choices {
        if let Some(reason) = choice
            .finish_reason
            .as_ref()
            .filter(|reason| !reason.is_empty())
        {
            state
                .finish_reasons
                .entry(choice.index)
                .or_insert_with(|| reason.clone());
        }
    }
}

fn note_stream_error(tracker: &StreamMetaTracker, error_type: &str, message: String) {
    if let Ok(mut state) = tracker.lock() {
        if state.stream_error.is_none() {
            state.stream_error = Some((error_type.to_string(), message));
        }
    }
}

/// Stable, low-cardinality `error.type` for an in-stream upstream failure.
///
/// The failure sentinel is assembled from provider-controlled `code`/`type`
/// fields, so forwarding them verbatim would let arbitrary upstream values
/// become the span attribute / metric label. R6 requires a bounded
/// vocabulary, so mirror `boom_promptlog::entry::error_code::from_stream_sentinel`:
/// only the known `timeout` class survives; every other provider failure
/// merges into `upstream_error`, the same value `GatewayError::error_type()`
/// reports for typed failures.
fn stable_stream_error_type(error: &serde_json::Value) -> &'static str {
    let code = error
        .get("code")
        .or_else(|| error.get("type"))
        .and_then(serde_json::Value::as_str);
    match code {
        Some("timeout") => "timeout",
        _ => "upstream_error",
    }
}

fn stream_failure_sink(
    tracker: StreamMetaTracker,
) -> Arc<dyn Fn(&serde_json::Value) + Send + Sync> {
    Arc::new(move |error| {
        let message = error
            .get("message")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| error.to_string());
        note_stream_error(&tracker, stable_stream_error_type(error), message);
    })
}
/// Wrapper stream that writes the request log when dropped (i.e. when the
/// stream has been fully consumed or the connection is torn down).
/// This captures the *real* duration for streaming requests instead of
/// recording the time at which the stream *started*.
///
/// Also settles the `PlanCharge` (token + cost attribution) on drop, using
/// the final usage from `usage_tracker` once the stream has completed.
struct LoggedStream<S> {
    inner: S,
    log_writer: Option<Arc<crate::request_log::LogWriter>>,
    log: Option<RequestLog>,
    start: Instant,
    first_token_at: Option<Instant>,
    /// Chunks observed on the stream (first chunk included; the terminating
    /// `None` poll is not counted). Pure struct fields — the per-chunk cost
    /// is two assignments; registry lookups happen once at Drop.
    chunk_count: u64,
    last_chunk_at: Option<Instant>,
    usage: UsageTracker,
    agent_stats: Option<Arc<AgentStatsTracker>>,
    /// Plan charge to settle on drop. None when running without quota tracking
    /// (e.g. legacy per-model RPM path with no plan).
    plan_charge: Option<PlanCharge>,
    /// Provider-supplied actual cost. Set only by composite providers.
    provider_billing: Option<ProviderBilling>,
    /// Trace guard — when Some, finalizes the gateway span on stream Drop.
    /// Moved into the stream wrapper on the streaming path so the span's
    /// end_time is the actual stream-end time (not handler-return time).
    trace_guard: Option<boom_trace::TraceGuard>,
    stream_meta: Option<StreamMetaTracker>,
}

impl<S> LoggedStream<S> {
    fn new(
        inner: S,
        log_writer: Option<Arc<crate::request_log::LogWriter>>,
        log: RequestLog,
        start: Instant,
        usage: UsageTracker,
        agent_stats: Option<Arc<AgentStatsTracker>>,
    ) -> Self {
        Self {
            inner,
            log_writer,
            log: Some(log),
            start,
            first_token_at: None,
            chunk_count: 0,
            last_chunk_at: None,
            usage,
            agent_stats,
            plan_charge: None,
            provider_billing: None,
            trace_guard: None,
            stream_meta: None,
        }
    }

    /// Attach a `PlanCharge` to be settled on drop. Caller MUST have already
    /// called `commit()` on the charge (so limiter counters are incremented)
    /// and `take_concurrency_guard()` (so the concurrency guard is attached
    /// to the inner GuardedStream). The remaining settle step (token + cost
    /// attribution) is performed here when the stream finishes.
    fn with_plan_charge(mut self, charge: PlanCharge) -> Self {
        self.plan_charge = Some(charge);
        self
    }

    fn with_provider_billing(mut self, billing: ProviderBilling) -> Self {
        self.provider_billing = Some(billing);
        self
    }

    /// Attach the trace guard so its Drop runs at stream end (not at
    /// handler return — which is before the stream is actually consumed).
    fn with_trace_guard(mut self, guard: boom_trace::TraceGuard) -> Self {
        self.trace_guard = Some(guard);
        self
    }

    fn with_stream_meta(mut self, tracker: StreamMetaTracker) -> Self {
        self.stream_meta = Some(tracker);
        self
    }
}

impl<S> Drop for LoggedStream<S> {
    fn drop(&mut self) {
        let observed_usage = self
            .usage
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default();
        let provider_usage = self
            .provider_billing
            .as_ref()
            .and_then(ProviderBilling::actual_usage);
        let preferred = preferred_stream_usage(&observed_usage, provider_usage.as_ref());

        // Stamp the stream-shaped metrics fields + the gen_ai usage
        // attributes before the trace guard's own Drop (fields drop after
        // this method) finalizes the span — this is where TTFT / chunk
        // stats / upstream end / final usage become known.
        let stream_meta = self
            .stream_meta
            .as_ref()
            .and_then(|tracker| tracker.lock().ok().map(|state| state.clone()));
        if let Some(g) = self.trace_guard.as_mut() {
            g.set_duration_ms(self.start.elapsed().as_millis() as u64);
            if let Some(first) = self.first_token_at {
                g.set_ttft_ms((first - self.start).as_millis() as u64);
            }
            if let Some(meta) = stream_meta {
                let finish_reasons = stream_finish_reasons(&meta);
                stamp_response_metadata(
                    g,
                    meta.response_id.as_deref().unwrap_or(""),
                    meta.response_model.as_deref().unwrap_or(""),
                    &finish_reasons,
                );
                if let Some((error_type, message)) = meta.stream_error {
                    g.mark_error(error_type, message);
                }
            }
            let gen_ms = match (self.first_token_at, self.last_chunk_at) {
                (Some(f), Some(l)) => (l - f).as_millis() as u64,
                _ => 0,
            };
            g.set_chunk_stats(self.chunk_count, gen_ms);
            g.note_upstream_end();
            stamp_gen_ai_usage_attrs(g, &preferred);
        }

        if let Some(mut log) = self.log.take() {
            log.duration_ms = Some(self.start.elapsed().as_millis() as i32);
            log.ttft_ms = self
                .first_token_at
                .map(|t| (t - self.start).as_millis() as i32);
            log.input_tokens = preferred.input_tokens;
            log.output_tokens = preferred.output_tokens;
            log.cached_tokens = preferred.cached_tokens;
            // Account tokens to agent stats before moving log into log_request.
            if let Some(tracker) = &self.agent_stats {
                let input = log.input_tokens.unwrap_or(0) as u64;
                let output = log.output_tokens.unwrap_or(0) as u64;
                if input > 0 || output > 0 {
                    tracker.record_tokens(&log.api_path, input, output);
                }
            }
            log_request(self.log_writer.as_deref(), log);
        }
        // Settle the plan charge with real token counts from the stream.
        // If the stream errored or was cancelled before the final usage
        // chunk arrived, composite providers can supply usage and cost from
        // successful child calls through ProviderBilling.
        if let Some(mut charge) = self.plan_charge.take() {
            let actual_cost = self
                .provider_billing
                .as_ref()
                .and_then(ProviderBilling::actual_cost);
            charge.settle(
                preferred.input_tokens.unwrap_or(0).max(0) as u64,
                preferred.cached_tokens.unwrap_or(0).max(0) as u64,
                preferred.output_tokens.unwrap_or(0).max(0) as u64,
                actual_cost,
            );
        }
    }
}

/// Preferred usage view consumed by the request log, quota settle and the
/// `gen_ai.usage.*` trace attributes: the provider-billing view wins when
/// it totals higher than what the stream observed (composite providers
/// report the union of successful child calls).
#[derive(Default, Debug, Clone, PartialEq)]
struct PreferredUsage {
    input_tokens: Option<i32>,
    output_tokens: Option<i32>,
    /// vLLM-style cache hit (`prompt_tokens_details.cached_tokens`) — the
    /// audit column / quota discount basis (unchanged semantics).
    cached_tokens: Option<i64>,
    /// Anthropic-style explicit prompt-cache split (issue #57, trace attrs).
    cache_read_input_tokens: Option<i32>,
    cache_creation_input_tokens: Option<i32>,
    /// Reasoning-token subset of output (OpenAI wire field, issue #57).
    reasoning_tokens: Option<i32>,
}

impl PreferredUsage {
    /// Build the view for the non-stream paths from the response's `Usage`
    /// (the provider already parsed it out of the upstream body). `None`
    /// (upstream reported no usage) yields an all-absent view.
    fn from_response_usage(usage: Option<&Usage>) -> Self {
        let Some(u) = usage else {
            return Self::default();
        };
        Self {
            input_tokens: Some(u.prompt_tokens.min(i32::MAX as u32) as i32),
            output_tokens: Some(u.completion_tokens.min(i32::MAX as u32) as i32),
            cached_tokens: u
                .prompt_tokens_details
                .as_ref()
                .and_then(|d| d.cached_tokens)
                .map(i64::from),
            cache_read_input_tokens: u
                .cache_read_input_tokens
                .map(|v| v.min(i32::MAX as u32) as i32),
            cache_creation_input_tokens: u
                .cache_creation_input_tokens
                .map(|v| v.min(i32::MAX as u32) as i32),
            reasoning_tokens: u
                .completion_tokens_details
                .as_ref()
                .and_then(|d| d.reasoning_tokens)
                .map(|v| v.min(i32::MAX as u32) as i32),
        }
    }
}

fn preferred_stream_usage(
    observed: &UsageTrackerState,
    provider: Option<&Usage>,
) -> PreferredUsage {
    let observed_total = i64::from(observed.prompt_tokens.unwrap_or(0).max(0))
        + i64::from(observed.completion_tokens.unwrap_or(0).max(0));
    let provider_total = provider.map_or(0, |usage| {
        i64::from(usage.prompt_tokens) + i64::from(usage.completion_tokens)
    });
    if provider_total > observed_total {
        PreferredUsage::from_response_usage(provider)
    } else {
        let provider_cached = provider
            .and_then(|usage| usage.prompt_tokens_details.as_ref())
            .and_then(|details| details.cached_tokens)
            .map(i64::from);
        PreferredUsage {
            input_tokens: observed.prompt_tokens,
            output_tokens: observed.completion_tokens,
            cached_tokens: observed.cached_tokens.map(i64::from).or(provider_cached),
            // Explicit Anthropic split first; vLLM's cached_tokens is also a
            // cache-read subset of input, so it stands in when the upstream
            // only reports the OpenAI-style field.
            cache_read_input_tokens: observed.cache_read_input_tokens.or(observed.cached_tokens),
            cache_creation_input_tokens: observed.cache_creation_input_tokens,
            reasoning_tokens: observed.reasoning_tokens,
        }
    }
}

/// Stamp the OpenTelemetry gen_ai usage attributes (issue #57) onto the
/// request span. Absent fields stay absent — "upstream didn't report" is
/// the same NULL semantics as the request log columns.
fn stamp_gen_ai_usage_attrs(g: &boom_trace::TraceGuard, u: &PreferredUsage) {
    use boom_core::trace::SpanAttributeValue as V;
    if let Some(v) = u.input_tokens {
        g.set_attribute("gen_ai.usage.input_tokens", V::Int(i64::from(v)));
    }
    if let Some(v) = u.output_tokens {
        g.set_attribute("gen_ai.usage.output_tokens", V::Int(i64::from(v)));
    }
    if let Some(v) = u.cache_read_input_tokens {
        g.set_attribute("gen_ai.usage.cache_read.input_tokens", V::Int(i64::from(v)));
    }
    if let Some(v) = u.cache_creation_input_tokens {
        g.set_attribute(
            "gen_ai.usage.cache_write.input_tokens",
            V::Int(i64::from(v)),
        );
    }
    if let Some(v) = u.reasoning_tokens {
        g.set_attribute("gen_ai.usage.reasoning.output_tokens", V::Int(i64::from(v)));
    }
}

fn stamp_response_metadata(
    g: &boom_trace::TraceGuard,
    response_id: &str,
    response_model: &str,
    finish_reasons: &[String],
) {
    if !response_id.trim().is_empty() {
        g.set_response_id(response_id);
    }
    if !response_model.trim().is_empty() {
        g.set_response_model(response_model);
    }
    if !finish_reasons.is_empty() {
        g.set_response_finish_reasons(finish_reasons);
    }
}

fn stamp_responses_nonstream_metadata(
    g: &boom_trace::TraceGuard,
    upstream: &ChatCompletionResponse,
    public: &boom_core::responses::ResponseObject,
) {
    let finish_reasons = upstream
        .choices
        .iter()
        .filter_map(|choice| choice.finish_reason.clone())
        .collect::<Vec<_>>();
    stamp_response_metadata(g, &public.id, &upstream.model, &finish_reasons);
}

fn stamp_provider_attribution(
    g: &boom_trace::TraceGuard,
    provider_type: &str,
    deployment_id: Option<&str>,
    response_model: &str,
) {
    g.set_provider_type(provider_type);
    g.set_deployment(
        deployment_id.map(str::to_string),
        if response_model.trim().is_empty() {
            None
        } else {
            Some(response_model.to_string())
        },
    );
}

/// Stamp the OpenTelemetry gen_ai sampling params (issue #57) from the typed
/// client request. Absent params stay absent (OTel semconv: don't emit what
/// the caller didn't set).
fn stamp_gen_ai_request_params(
    g: &boom_trace::TraceGuard,
    max_tokens: Option<u32>,
    temperature: Option<f64>,
    top_p: Option<f64>,
    top_k: Option<u64>,
) {
    use boom_core::trace::SpanAttributeValue as V;
    if let Some(v) = max_tokens {
        g.set_attribute("gen_ai.request.max_tokens", V::Int(i64::from(v)));
    }
    if let Some(v) = temperature {
        g.set_attribute("gen_ai.request.temperature", V::Double(v));
    }
    if let Some(v) = top_p {
        g.set_attribute("gen_ai.request.top_p", V::Double(v));
    }
    if let Some(v) = top_k {
        g.set_attribute(
            "gen_ai.request.top_k",
            V::Int(v.min(i64::MAX as u64) as i64),
        );
    }
}

/// `top_k` has no typed slot on the request structs (it is not an OpenAI
/// chat field) — clients that send it land in the `extra` catch-all.
fn top_k_from_extra(extra: &serde_json::Map<String, serde_json::Value>) -> Option<u64> {
    extra.get("top_k").and_then(|v| v.as_u64())
}

impl<S: futures::Stream + Unpin> futures::Stream for LoggedStream<S> {
    type Item = S::Item;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let result = self.inner.poll_next_unpin(cx);
        if result.is_ready() {
            if self.first_token_at.is_none() {
                self.first_token_at = Some(Instant::now());
            }
            if matches!(result, Poll::Ready(Some(_))) {
                self.chunk_count += 1;
                self.last_chunk_at = Some(Instant::now());
            }
        }
        result
    }
}

// ============================================================
// Chat Completions
// ============================================================

/// Post-success rollback bookkeeping (docs/rollback-design.md §4.1) — ONE
/// copy shared by all 3 handlers × stream/non-stream paths. When a retry
/// served the request: audit label carrying the stage, key-binding
/// correction (on_outcome → the deployment that actually served), per-hop
/// trace rendering. Otherwise, on a capable pool with a trie prefix hit:
/// the convergence counter (memory-follow numerator). `schedule_policy` is
/// the handler's mutable label — taken and re-stamped in place.
#[allow(clippy::too_many_arguments)]
fn rb_success_bookkeeping(
    state: &AppState,
    identity: &AuthIdentity,
    resolved_model: &str,
    deployment_id: Option<&str>,
    schedule_policy: &mut Option<String>,
    rollback_from: &Option<String>,
    rollback_stage: Option<&boom_rollback::FallbackStage>,
    rollback_hops: &[crate::dispatch::ExecutedHop],
    rb_capable: bool,
    kv_hit_blocks: Option<i64>,
    trace_guard: Option<&boom_trace::TraceGuard>,
    rollback_serving_model: &str,
) {
    if rollback_from.is_some() {
        // Audit suffix carries the stage (design §4.1): stage1 keeps the
        // legacy `+rollback`, stage2 uses `+rollback-cross` which contains
        // the `+rollback` substring — existing ILIKE filters match both.
        let suffix = rollback_stage
            .map(|s| s.audit_suffix())
            .unwrap_or("+rollback");
        *schedule_policy = schedule_policy.take().map(|p| format!("{}{}", p, suffix));
        // Key-affinity binding must land in the model domain the request was
        // actually SERVED under (review 2026-11-30): on a stage2 cross-model
        // hop the deployment belongs to the TARGET pool — binding it under
        // the source model name would create a preferred_id that no source
        // candidate ever matches (dead entry, affinity count inflated until
        // TTL sweep). rollback_serving_model == resolved_model except on the
        // stage2 hop, where attempt returns the target model — same
        // rationale as the kvc trie's serving_model distinction.
        state.router.notify_outcome(
            Some(&identity.key_hash),
            rollback_serving_model,
            deployment_id,
            true,
        );
        if let Some(g) = trace_guard {
            // Per-hop rendering (design §4.1): an A1→A2→B1 chain records
            // BOTH hops — the middle hop must not be lost. One attribute
            // (set_attribute overwrites), hop list joined with " | ".
            let line = rollback_hops
                .iter()
                .map(|h| {
                    format!(
                        "{}:{}→{} ({}ms)",
                        h.stage.label(),
                        h.from.as_deref().unwrap_or("-"),
                        h.to.as_deref().unwrap_or("-"),
                        h.ms
                    )
                })
                .collect::<Vec<_>>()
                .join(" | ");
            g.set_attribute(
                "boom-gateway.rollback",
                boom_core::trace::SpanAttributeValue::String(line),
            );
        }
    } else if rb_capable && kv_hit_blocks.map(|b| b > 0).unwrap_or(false) {
        state.rollback_stats.record_affinity_direct(resolved_model);
    }
}

pub async fn chat_completions(
    State(state): State<AppState>,
    auth: RequiredAuth,
    headers: axum::http::HeaderMap,
    ConnectInfo(remote_addr): ConnectInfo<std::net::SocketAddr>,
    CachedJson(req): CachedJson<ChatCompletionRequest>,
) -> Result<impl IntoResponse, GatewayErrorReply> {
    chat_completions_inner(
        state,
        auth,
        &headers,
        Some(remote_addr),
        req,
        "/v1/chat/completions",
    )
    .await
}

/// Shared inner logic for chat completions and legacy completions.
// The non-stream rollback Retried arm reassigns fc_guard without a later
// read — the assignment itself is load-bearing (holds the fallback's fc
// slot until scope end), so the dead-store lint is suppressed here.
#[allow(unused_assignments)]
async fn chat_completions_inner(
    state: AppState,
    mut auth: RequiredAuth,
    headers: &axum::http::HeaderMap,
    remote_addr: Option<std::net::SocketAddr>,
    mut req: ChatCompletionRequest,
    api_path: &str,
) -> Result<impl IntoResponse, GatewayErrorReply> {
    let start = Instant::now();
    let request_id = new_request_id();
    let client_ip = extract_client_ip(headers, remote_addr);
    let inner = state.inner.load();
    let user_tags = extract_user_tags(&state.user_tag_store.get(), headers);
    // pre_auth hook may have decided to rewrite the request's model (along
    // with the key). Apply before any downstream consumer — check_model_access
    // will then verify the rewritten model is in the key's whitelist.
    if let Some(new_model) = auth.take_new_model() {
        req.model = new_model;
    }
    let identity = auth.identity();
    let model = req.model.clone();
    let is_stream = req.stream.unwrap_or(false);

    tracing::info!(request_id = %request_id, model = %model, stream = is_stream, path = api_path, "chat_completions request started");

    // Shared edge prep (blocklist + prompt-log + trace body capture) —
    // dedup'd with the messages/responses handlers via prepare_edge_request;
    // field-level changes land there, not per-handler.
    let trace_cfg = inner.config.trace.clone().unwrap_or_default();
    let prep = prepare_edge_request(
        &state,
        identity,
        headers,
        &req,
        &model,
        api_path,
        is_stream,
        &request_id,
        &client_ip,
        user_tags.clone(),
        start,
    )
    .map_err(|e| GatewayErrorReply(e, is_stream))?;
    let prompt_log_should = prep.prompt_log_should;
    let prompt_log_raw_capture = prep.raw_capture;
    let prompt_log_pl_raw_capture = prep.pl_raw_capture;
    let prompt_log_req_body = prep.req_body;
    let shared_req_body = prep.body;
    let prompt_log_sender = prep.sender;
    let prompt_log_rid = prep.rid;
    let prompt_log_model = prep.model;
    let prompt_log_headers = prep.headers;
    let prompt_log_trace_id = prep.trace_id;

    // Fold `"tools": []` to None before any routing consumer sees it (vLLM
    // and friends reject the empty array). prepare_edge_request serialized
    // the wire-faithful body first, so the blocklist / prompt log / trace
    // span keep the original body.
    req.normalize_empty_tools();

    // Trace channel: parse W3C context, run filter, open a TraceGuard if the
    // request qualifies. The guard lives for the handler scope and finalizes
    // on Drop (OK or ERROR based on whether `mark_error` was called). Body
    // Arc is shared between the span's `llm_request` / `llm_response`
    // attributes and the prompt log entry — zero-copy.
    let w3c_ctx: Option<W3cContext> = headers
        .get("traceparent")
        .and_then(|v| v.to_str().ok())
        .and_then(parse_traceparent);
    let should_trace = trace_export_eligible(&trace_cfg, w3c_ctx.as_ref());
    // Full-coverage guard (issue #49): a span is created for every request
    // so metrics see all traffic — a synthetic W3C context stands in when
    // the client sent no traceparent. `should_trace` only gates OTLP trace
    // export, not metrics.
    let synthetic_w3c = boom_trace::synthetic_context(&request_id);
    let mut trace_guard = TraceGuard::start(
        state.trace.clone(),
        request_id.clone(),
        w3c_ctx.as_ref().unwrap_or(&synthetic_w3c),
        model.clone(),
        api_path.to_string(),
        is_stream,
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0) as u64,
        should_trace,
    );
    // Capture request body for the span attribute (if capture_body on). Uses
    // the shared prep body so trace body capture works with the prompt log
    // off or the key excluded — the channels switch independently.
    if let (Some(g), Some(body)) = (trace_guard.as_ref(), shared_req_body.as_ref()) {
        if trace_cfg.capture_body {
            g.set_llm_request(
                body.clone(),
                trace_cfg.max_body_bytes,
                trace_cfg.capture_tool_details,
            );
        }
    }

    // 1. Model access check (deployment-aware, alias-aware).
    check_model_access(identity, &req.model, &state.router).map_err(|e| {
        mark_trace_error(&mut trace_guard, &e);
        log_error(
            &state,
            identity,
            &model,
            api_path,
            is_stream,
            start,
            &e,
            Some(request_id.clone()),
            None,
            None,
            Some(client_ip.clone()),
            user_tags.clone(),
        );
        GatewayErrorReply(e, false)
    })?;

    // 1b. Resolve the request model through alias mapping.
    let resolved_model = state.router.resolve_model_name(&req.model);

    // 2. Plan-based or default rate limiting.
    let rate_limit_cfg = state.plan_store.fallback();
    let window_limits = effective_window_limits(&rate_limit_cfg.window_limits, &rate_limit_cfg);
    let weight = resolve_quota_weight(&req.model, &state);
    let resolved_model_for_quota = resolve_model_name(&req.model, &state);

    // Apply global fallbacks so unconfigured keys still get a cap. Without
    // this, a key with no DB-set rpm/tpm AND no plan would slip past the
    // legacy rate-limit path entirely. The fallback only fills in gaps —
    // an explicit DB value always wins. When rate_limit.enabled=false the
    // defaults are skipped (key's own DB limits still apply).
    let (effective_rpm, effective_tpm) = effective_key_limits(identity, &rate_limit_cfg);

    let mut plan_charge = check_plan_limits(
        &state,
        &state.plan_store,
        &state.limiter,
        &identity.key_hash,
        identity.team_id.as_deref(),
        &req.model,
        &resolved_model_for_quota,
        effective_rpm,
        effective_tpm,
        identity.max_budget,
        identity.budget_period_secs,
        identity.max_parallel_requests,
        &window_limits,
        weight,
    )
    .await
    .map_err(|e| {
        mark_trace_error(&mut trace_guard, &e);
        log_error(
            &state,
            identity,
            &model,
            api_path,
            is_stream,
            start,
            &e,
            Some(request_id.clone()),
            None,
            None,
            Some(client_ip.clone()),
            user_tags.clone(),
        );
        GatewayErrorReply(e, false)
    })?;

    let input_chars: usize = req
        .messages
        .iter()
        .map(|m| match &m.content {
            boom_core::types::MessageContent::Text(t) => t.len(),
            boom_core::types::MessageContent::Parts(parts) => parts
                .iter()
                .map(|p| match p {
                    boom_core::types::ContentPart::Text { text } => text.len(),
                    _ => 0,
                })
                .sum(),
            boom_core::types::MessageContent::Null => 0,
        })
        .sum();
    log_request_summary(
        &request_id,
        identity,
        &model,
        input_chars,
        is_stream,
        api_path,
        &plan_charge,
    );

    // 3. Route (kvc-aware or default). All kvc business logic (tokenize +
    //    trie + select + dfx) is inside kvc_orchestrator — the handler just
    //    gets a RouteResult or None (fallback). plan_charge is NOT passed in;
    //    it stays in the handler scope, preserving the two-phase commit.
    let candidates = state.router.candidates_for(&resolved_model);
    // Rollback targets fetched BEFORE route(): the single-candidate prefix-
    // card fast path (kvc.rs) needs to know whether a stage2 retry could
    // ever read the card (2026-12-16 CPU regression fix — no target =>
    // skip prefix serialisation/hashing/learning entirely).
    let rb_targets_all = state.deployment_store.rollback_targets_of(&resolved_model);
    let route_start = Instant::now();
    let kvc_route = state
        .kvc_orchestrator
        .route(
            &inner.config,
            &resolved_model,
            &identity.key_hash,
            input_chars as u64,
            &req,
            candidates.as_deref().unwrap_or(&[]),
            !rb_targets_all.is_empty(),
        )
        .await;

    // inflight_model / kv_hit_blocks / kv_input_blocks are rebound to the
    // SERVING hop on a successful retry (Fix A + Fix B, 2026-12-14).
    let (
        provider,
        deployment_id,
        mut inflight_model,
        schedule_policy,
        mut kv_hit_blocks,
        mut kv_input_blocks,
        trie_blocks,
        trie_max_blocks,
        request_bytes,
        prepared,
    ) = match kvc_route {
        Some(r) => (
            r.provider,
            r.deployment_id,
            r.inflight_model.unwrap_or_default(),
            r.schedule_policy,
            r.kv_hit_blocks,
            r.kv_input_blocks,
            r.trie_blocks,
            r.trie_max_blocks,
            r.request_bytes,
            r.prepared,
        ),
        None => {
            // kvc disabled / no match — fallback to default routing
            let selection = state
                .router
                .select_provider_with_prefix(
                    &resolved_model,
                    Some(&identity.key_hash),
                    input_chars as u64,
                    &PreparedPrefix::default(),
                )
                .ok_or_else(|| {
                    let e = GatewayError::ModelNotFound(resolved_model.clone());
                    mark_trace_error(&mut trace_guard, &e);
                    log_error(
                        &state,
                        identity,
                        &model,
                        api_path,
                        is_stream,
                        start,
                        &e,
                        Some(request_id.clone()),
                        None,
                        None,
                        Some(client_ip.clone()),
                        user_tags.clone(),
                    );
                    GatewayErrorReply(e, false)
                })?;
            let did = selection.provider.deployment_id().map(|s| s.to_string());
            let im = state.router.resolve_model_name(&resolved_model);
            // Policy label via the shared helper (HEAD's c0db6e55 and the
            // upstream PR131 inline mapping are the same fix — keep the
            // helper; kvc_aware normalizes to "kvc"). Empty prepared card:
            // the kvc orchestrator fills it when it computes a prefix.
            (
                selection.provider,
                did,
                im,
                Some(routing_policy_label(&state.router)),
                None,
                None,
                None,
                None,
                None,
                PreparedPrefix::default(),
            )
        }
    };
    let routing_ms = route_start.elapsed().as_millis() as u64;

    // 3.5. Flow control — the acquire moved INTO dispatch::attempt (the
    // unified entry owns the whole call lifecycle). Queue-wait DFX now
    // comes back on the outcome (`ok.queue_wait_ms`), bound after the
    // call; `None` = deployment had no flow control slot (pass-through).
    let is_vip = is_vip_key(&identity.metadata);
    let mut queue_wait_ms: Option<i32> = None;

    // Stamp trace attributes that the issue requires: request.id (always),
    // time_in_queue (from fc_guard), user.id (extracted from tracestate
    // when the inbound request carries one — conventionally the
    // `opencode_user_id` key but configurable per-deployment via the
    // tracestate filter). No-op when trace channel is off.
    if let Some(g) = trace_guard.as_ref() {
        use boom_core::trace::SpanAttributeValue;
        g.set_attribute(
            "boom-gateway.request.id",
            SpanAttributeValue::String(request_id.clone()),
        );
        stamp_provider_attribution(
            g,
            provider.provider_type(),
            deployment_id.as_deref(),
            &inflight_model,
        );
        g.set_routing_duration_ms(routing_ms);
        // time_in_queue is stamped after attempt() returns — the acquire
        // lives inside the unified entry (post-outcome block below).
        if let Some(w3c) = w3c_ctx.as_ref() {
            if let Some(uid) = w3c.tracestate_value("opencode_user_id") {
                g.set_attribute("boom-gateway.user.id", SpanAttributeValue::String(uid));
            }
        }
        // gen_ai.request.* sampling params from the typed client request
        // (issue #57) — stamped from the request itself, not the captured
        // body, so they survive capture_body=false and body truncation.
        stamp_gen_ai_request_params(
            g,
            req.max_tokens.or(req.max_completion_tokens),
            req.temperature,
            req.top_p,
            top_k_from_extra(&req.extra),
        );
    }

    // Attach gateway-internal headers (e.g. X-Gateway-Priority), the
    // deployment's custom headers, plus the client-whitelisted headers.
    // Compose priority: gateway-injected > deployment custom > client
    // whitelist (clients cannot spoof VIP priority).
    req.gateway_headers = compose_gateway_headers(
        headers,
        &inner.config.router_settings.forward_client_headers,
        provider.custom_headers(),
        is_vip,
        inner.config.router_settings.enable_priority_header,
        api_path,
        provider.client_type_header(),
    );
    // Inject the child traceparent for the upstream LLM call. With a valid
    // inbound context, the gateway span becomes the upstream parent and the
    // inbound trace id / sampled flag / tracestate are preserved. When the
    // trace channel is disabled, `propagate_only` still forwards the original
    // context unchanged (W3C proxy-node minimum obligation). A request with
    // no valid inbound context injects nothing unless it is export-eligible,
    // in which case it hangs under the synthetic root span.
    if let Some(w3c) = w3c_ctx.as_ref() {
        if let Some(g) = trace_guard.as_ref() {
            let (child_tp, child_ts) = upstream_child_trace_context(w3c, g.child_parent_span_id());
            insert_header_ci(&mut req.gateway_headers, "traceparent", child_tp);
            if let Some(ts) = child_ts {
                insert_header_ci(&mut req.gateway_headers, "tracestate", ts);
            }
        } else if trace_cfg.propagate_only {
            // Trace channel off but propagate_only=true: forward the inbound
            // traceparent unchanged. Read back the raw header value we
            // already parsed.
            if let Some(raw) = headers.get("traceparent").and_then(|v| v.to_str().ok()) {
                insert_header_ci(&mut req.gateway_headers, "traceparent", raw.to_string());
            }
            if let Some(raw) = headers.get("tracestate").and_then(|v| v.to_str().ok()) {
                insert_header_ci(&mut req.gateway_headers, "tracestate", raw.to_string());
            }
        }
    } else if should_trace {
        // No valid inbound context, but a synthetic root is export-eligible:
        // hang the upstream call under the gateway span. The synthetic root
        // carries no tracestate, so none is inherited.
        if let Some(g) = trace_guard.as_ref() {
            let (child_tp, _) =
                upstream_child_trace_context(&synthetic_w3c, g.child_parent_span_id());
            insert_header_ci(&mut req.gateway_headers, "traceparent", child_tp);
        }
    }
    let provider_billing = ProviderBilling::default();
    let provider_context = ProviderCallContext {
        key_hash: identity.key_hash.clone(),
        key_alias: identity.key_alias.clone(),
        is_vip,
        api_path: api_path.to_string(),
        billing: provider_billing.clone(),
    };

    // Capture request body for debug recording if debug mode is enabled.
    let debug_req_body = if state.debug_store.is_enabled() {
        serde_json::to_string(&req).ok()
    } else {
        None
    };

    // Hand the raw capture channel to the provider (taken out at its send
    // site; never serialized).
    req.raw_capture = prompt_log_raw_capture.clone();

    // 4. Route to provider — the dispatch::attempt unified entry.
    // ── docs/rollback-design.md §4 (refactor 2026-12-14): attempt()
    // owns the whole call lifecycle for every hop — flow-control acquire
    // (first + swaps), provider call (verbatim / header-rebound clone),
    // HEALTH AT THE CALL-RESULT MOMENT (Err → report the hop's
    // deployment BEFORE any recovery decision; Ok → reset the serving
    // deployment), stats terminals, and the planner consult
    // (boom-rollback is now a PURE decision library — no provider
    // calls, no flow control, no health). The handler's success path
    // carries zero body copies; each fired retry pays one clone for the
    // header rebind inside the entry. Inert pools are NOT branched here:
    // the planner answers Stop with zero events, matching the old
    // never-entered-chain semantics. ──
    let rb_patterns = inner.config.router_settings.rollback.effective_patterns();
    let rb_capable = boom_rollback::chain_capable(
        candidates.as_deref().unwrap_or(&[]).len(),
        !rb_targets_all.is_empty(),
    );
    let rb_perm_gate = rb_permission_gate(&state, identity, &resolved_model);
    let dispatch_args = crate::dispatch::AttemptArgs {
        state: &state,
        first: boom_rollback::Hop {
            provider: provider.clone(),
            deployment_id: deployment_id.clone(),
            model: resolved_model.clone(),
            stage: boom_rollback::FallbackStage::Same,
        },
        first_kv_hit_blocks: kv_hit_blocks.unwrap_or_default() as u64,
        first_kv_input_blocks: kv_input_blocks.unwrap_or_default() as u64,
        candidates: candidates.as_deref().unwrap_or(&[]),
        patterns: &rb_patterns,
        target_models: &rb_targets_all,
        perm_gate: Some(&rb_perm_gate),
        prepared: &prepared,
        fc_timeout: std::time::Duration::from_secs(
            inner
                .config
                .router_settings
                .flow_control_queue_timeout_secs(),
        ),
        is_vip,
        key_alias: identity.key_alias.clone(),
        key_hash: Some(identity.key_hash.clone()),
        input_chars: input_chars as u64,
        call: if is_stream {
            crate::dispatch::call_stream
        } else {
            crate::dispatch::call_chat
        },
        req: &req,
        call_ctx: Some(provider_context.clone()),
        on_upstream_start: Some(std::sync::Arc::new({
            // nit #8: stamp AFTER the FC acquire (inside dispatch), so
            // upstream duration excludes the queue wait. Direct registry
            // call (TraceGuard is not Clone; the registry IS shared).
            let trace = state.trace.clone();
            let rid = request_id.clone();
            move || {
                trace.note_upstream_started(
                    &rid,
                    chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0) as u64,
                );
            }
        })),
    };
    // Identity locals, rebound to the SERVING hop on a successful retry.
    let mut provider = provider;
    let mut deployment_id = deployment_id;
    let mut fc_guard: Option<boom_flowcontrol::FlowControlGuard> = None;
    let mut schedule_policy = schedule_policy;
    let mut rollback_from: Option<String> = None;
    let mut rollback_stage: Option<boom_rollback::FallbackStage> = None;
    let mut rollback_hops: Vec<crate::dispatch::ExecutedHop> = Vec::new();
    // ORIGIN (first-attempt) error text — prompt-log rollback evidence.
    let mut rollback_first_error: Option<String> = None;
    let mut rollback_serving_model: String = resolved_model.clone();
    // Err terminal — PURE reporting: finalize (400 passthrough),
    // partial-usage settle, audit + prompt-log writes. NO health call:
    // every failed hop was already reported inside attempt() at its
    // call-result moment (the old rb_fail! macro's health call is
    // deliberately gone — the absorbed-failure blind spot it left on
    // rescued requests was the refactor's reason to exist).
    macro_rules! rb_terminal {
        ($err:expr, $stream:expr) => {{
            // Finalize FIRST so the audit row records the client-visible status
            // (400 passthrough for context errors), not the masked 502.
            let rb_final = boom_rollback::finalize_error(
                $err.error,
                rb_patterns,
                Some(&state.rollback_stats),
                Some(&resolved_model),
                deployment_id.as_deref(),
                !rb_capable,
            );
            let partial_usage = provider_billing.actual_usage();
            settle_partial_provider_accounting(&mut plan_charge, &provider_billing);
            log_error_with_usage(
                &state,
                &identity,
                &model,
                api_path,
                $stream,
                start,
                &rb_final,
                Some(request_id.clone()),
                deployment_id.clone(),
                debug_req_body.clone(),
                Some(client_ip.clone()),
                user_tags.clone(),
                partial_usage.as_ref(),
                queue_wait_ms,
                schedule_policy.clone(),
            );
            write_prompt_log_error(
                &state,
                prompt_log_should,
                prompt_log_req_body.as_ref(),
                prompt_log_trace_id.clone(),
                &request_id,
                &identity,
                &model,
                api_path,
                $stream,
                &client_ip,
                prompt_log_headers.as_ref(),
                &rb_final,
                prompt_log_raw_capture.as_ref(),
                prompt_log_pl_raw_capture.as_ref(),
                // Rollback evidence for the debug channel: first failure
                // + per-hop errors from the dispatch outcome.
                rollback_prompt_log_json($err.first_error.as_deref(), &$err.hops),
                start,
                trace_guard.as_mut(),
            );
            return Err(GatewayErrorReply(rb_final, $stream));
        }};
    }

    if is_stream {
        // note_upstream_start fires inside dispatch (post-FC-acquire —
        // nit #8: keep the queue wait OUT of upstream duration).
        // The unified entry: first attempt + any retry hops (health /
        // stats / planner inside). One Box<AttemptValue> per request —
        // downcast back to the concrete stream here.
        let outcome = crate::dispatch::attempt(&dispatch_args).await;
        let ok = match outcome {
            Ok(ok) => ok,
            Err(err) => {
                queue_wait_ms = err.queue_wait_ms.map(|v| v.min(i32::MAX as u32) as i32);
                // Error-row attribution (review nit #7): bind the LAST
                // failed hop's deployment — the old rb_rebind! rebound
                // identity before the terminal logged, so the row pointed
                // at the hop that produced the final error. hops[0] is the
                // deepest executed hop here (timeline is ordered).
                deployment_id = err.hops.last().and_then(|h| h.to.clone()).or(deployment_id);
                rb_terminal!(err, true)
            }
        };
        let stream = match ok.value.0.downcast::<boom_core::types::ChatStream>() {
            Ok(boxed) => *boxed,
            Err(_) => unreachable!("stream flavor boxes a ChatStream"),
        };
        // Rebind the handler's identity locals to the SERVING hop.
        provider = ok.provider;
        deployment_id = ok.deployment_id;
        fc_guard = ok.fc_guard;
        rollback_from = ok.hops.first().and_then(|h| h.from.clone());
        rollback_stage = if ok.retried { Some(ok.stage) } else { None };
        rollback_hops = ok.hops;
        rollback_first_error = ok.first_error;
        rollback_serving_model = ok.serving_model.clone();
        // Fix A (2026-12-14): model_name / inflight / request-rate follow
        // the SERVING model — stage2 rows used to keep the source model.
        inflight_model = ok.serving_model.clone();
        kv_hit_blocks = Some(ok.kv_hit_blocks as i64);
        kv_input_blocks = Some(ok.kv_input_blocks as i64);
        queue_wait_ms = ok.queue_wait_ms.map(|v| v.min(i32::MAX as u32) as i32);
        if let Some(g) = trace_guard.as_ref() {
            use boom_core::trace::SpanAttributeValue;
            if let Some(qw) = queue_wait_ms {
                g.set_attribute("boom-gateway.time_in_queue", SpanAttributeValue::Int(qw as i64));
                g.set_queue_wait_ms(qw as u64);
            }
        }
        // The args borrow `prepared`; release before moving it into the
        // trie record below.
        drop(dispatch_args);
        // Provider accepted the request — commit the plan charge now.
        let _decision = plan_charge.commit();
        // reset_request_failure moved INTO attempt (Ok hop → reset).
        // Trie learning: admission success is the "it fits" proof — record
        // only on the Ok path (Err prefixes must never learn, design §7).
        // Learning gate (2026-12-16 CPU fix): a single-candidate source
        // pool's direct-success learning is never read (select short-
        // circuits at len==1) — only multi-candidate source pools, or a
        // retried request (stage2 rescue records in the serving/target
        // model's domain), warrant the trie insert. Skipping restores the
        // old zero-cost fast path for single-instance models.
        if ok.retried || candidates.as_deref().map(|c| c.len() > 1).unwrap_or(false) {
            state.kvc_orchestrator.record_success(
                &rollback_serving_model,
                provider.kv_worker_id(),
                prepared,
            );
        }
        // ── Rollback bookkeeping (design §6) — shared single copy. ──
        rb_success_bookkeeping(
            &state,
            identity,
            &resolved_model,
            deployment_id.as_deref(),
            &mut schedule_policy,
            &rollback_from,
            rollback_stage.as_ref(),
            &rollback_hops,
            rb_capable,
            kv_hit_blocks,
            trace_guard.as_ref(),
            &rollback_serving_model,
        );
        if let Some(g) = trace_guard.as_ref() {
            stamp_provider_attribution(
                g,
                provider.provider_type(),
                deployment_id.as_deref(),
                provider
                    .models()
                    .first()
                    .map_or(inflight_model.as_str(), String::as_str),
            );
        }
        let usage = UsageTracker::default();
        let stream_meta = StreamMetaTracker::default();
        let sse_stream = sse_stream_from_chat_stream(stream, usage.clone(), stream_meta.clone());
        let inflight_guard = if let Some(ref did) = deployment_id {
            InFlightGuard::new_for_deployment(
                state.inflight.clone(),
                &inflight_model,
                did,
                input_chars as u64,
            )
        } else {
            InFlightGuard::new(state.inflight.clone(), &inflight_model, input_chars as u64)
        };
        let tracked = InFlightStream::new(sse_stream, inflight_guard);
        // Wrap with flow control guard (held until stream ends).
        let flow_controlled = match fc_guard {
            Some(g) => FlowControlledStream::new(tracked, g),
            None => FlowControlledStream::passthrough(tracked),
        };
        let guarded = GuardedStream::new(flow_controlled, plan_charge.take_concurrency_guard());

        // Provider returned a stream — count as a successfully handled request.
        state.agent_stats.record(api_path);
        if let Some(ref did) = deployment_id {
            state.request_rate.record(did, &inflight_model);
        }

        let api_path_owned = api_path.to_string();
        // The span-stamping sinks below need the id (and model for the
        // assembled response) after both move into RequestLog.
        let trace_sink_rid = request_id.clone();
        let trace_sink_model = model.clone();
        let logged = LoggedStream::new(
            guarded,
            state.log_writer.clone(),
            RequestLog {
                request_id: Some(request_id),
                key_hash: identity.key_hash.clone(),
                key_name: identity.key_name.clone(),
                key_alias: identity.key_alias.clone(),
                team_id: identity.team_id.clone(),
                model,
                model_name: Some(inflight_model.clone()),
                api_path: api_path_owned,
                is_stream: true,
                status_code: 200,
                error_type: None,
                error_message: None,
                input_tokens: None,
                output_tokens: None,
                duration_ms: None,
                ttft_ms: None,
                deployment_id,
                client_ip: Some(client_ip.clone()),
                cached_tokens: None,
                schedule_policy: schedule_policy.clone(),
                kv_hit_blocks,
                kv_input_blocks,
                trie_blocks,
                trie_max_blocks,
                request_tokens: request_bytes,
                queue_wait_ms,
                user_tags: user_tags.clone(),
            },
            start,
            usage,
            Some(state.agent_stats.clone()),
        )
        .with_plan_charge(plan_charge)
        .with_provider_billing(provider_billing);
        // Move the trace guard into the stream wrapper so its Drop runs at
        // stream end (the actual response completion time), not at handler
        // return. `.take()` returns None on the non-streaming path; the
        // guard there drops at handler return — which is also the response
        // completion (non-streaming returns the body in the same future).
        let logged = match trace_guard.take() {
            Some(g) => logged.with_trace_guard(g),
            None => logged,
        };
        let logged = logged.with_stream_meta(stream_meta.clone());

        // Wrap with prompt log stream if enabled, then wrap in Sse.
        if let Some(sender) = prompt_log_sender {
            if let Some(req_body) = prompt_log_req_body {
                let prompt_entry = PromptLogEntry::new_request(
                    prompt_log_rid.as_deref().unwrap_or_default(),
                    prompt_log_trace_id.clone(),
                    &identity.key_hash,
                    identity.key_alias.as_deref(),
                    identity.team_alias.as_deref(),
                    prompt_log_model.as_deref().unwrap_or_default(),
                    api_path,
                    true,
                    req_body,
                    Some(&client_ip),
                    prompt_log_headers.clone(),
                );
                // Ship the Request-phase entry immediately so the prompt log
                // reflects this request even if the client disconnects before
                // any upstream bytes arrive. The stream wrapper's Drop will
                // emit the matching Response-phase entry via `new_response_from`.
                let _ = sender.try_send(prompt_entry.clone());
                let response_id_slot = new_streamed_response_id_slot();
                let mut prompt_logged = PromptLogStream::new(
                    logged,
                    sender,
                    prompt_entry,
                    sse_raw_data_extractor(response_id_slot.clone()),
                );
                // Rollback evidence rides the enricher hook (runs at Drop,
                // before the response entry ships) — computed HERE while
                // the outcome locals are alive. SINGLE ENRICHER SLOT:
                // with_entry_enricher OVERWRITES, so the rb injection is
                // merged into the unconditional stamp/raw-capture enricher
                // below — attaching it separately let the stamp call
                // overwrite it (2026-12-16 production bug: every streamed
                // rescued request lost its rollback node).
                let rb_arc = rollback_prompt_log_json(
                    rollback_first_error.as_deref(),
                    &rollback_hops,
                )
                .map(std::sync::Arc::new);
                prompt_logged =
                    prompt_logged.with_failure_sink(stream_failure_sink(stream_meta.clone()));
                // Trace llm_response for streams: the sink stamps the
                // assembled response on the still-active span BEFORE the
                // inner LoggedStream's Drop finalizes it.
                if trace_cfg.enabled && trace_cfg.capture_body {
                    let reg = state.trace.clone();
                    let maxb = trace_cfg.max_body_bytes;
                    let tool_details = trace_cfg.capture_tool_details;
                    let raw_capture = prompt_log_raw_capture.clone();
                    prompt_logged = prompt_logged.with_response_sink(Arc::new(move |resp| {
                        reg.set_span_response_body(&trace_sink_rid, Arc::clone(resp), maxb);
                        // Snapshot before the inner Drop finalizes the span.
                        if let Some(cap) = raw_capture.as_ref() {
                            stamp_upstream_exchange(&reg, &trace_sink_rid, cap, maxb, tool_details);
                        }
                    }));
                }
                // The enricher runs after the wrapper's Drop assembled the
                // response: stamp the upstream response id (chatcmpl-…)
                // captured from the chunks over the request-uuid placeholder,
                // then inject provider-owned metadata (raw upstream
                // exchange) — AFTER the inner stream's Drop so trace
                // finalization side effects and the final captured frames
                // are visible.
                let stamp = stamp_streamed_response_id(response_id_slot);
                let raw_capture = prompt_log_pl_raw_capture.clone();
                prompt_logged = prompt_logged.with_entry_enricher(Arc::new(move |entry| {
                    stamp(entry);
                    if let Some(cap) = raw_capture.as_ref() {
                        entry.set_raw_exchange(cap.take_request_body(), cap.take_response_body());
                    }
                    // Rollback evidence — merged into this (the only) enricher
                    // slot; see the rb_arc comment above.
                    if let Some(rb) = rb_arc.as_ref() {
                        entry.set_rollback(std::sync::Arc::clone(rb));
                    }
                }));
                let response =
                    Sse::new(sse_item_to_event(prompt_logged)).keep_alive(KeepAlive::default());
                return Ok(response.into_response());
            }
        } else if trace_cfg.enabled && trace_cfg.capture_body {
            // Trace-only stream (prompt log off or key excluded): wrap
            // purely to assemble the streamed response and stamp it on the
            // span — symmetric with the non-stream trace-only path and with
            // the request-side capture. No prompt log entry ships.
            let reg = state.trace.clone();
            let maxb = trace_cfg.max_body_bytes;
            let tool_details = trace_cfg.capture_tool_details;
            let raw_capture = prompt_log_raw_capture.clone();
            let trace_logged = PromptLogStream::new_trace_only(
                logged,
                trace_sink_rid.clone(),
                trace_sink_model.clone(),
                sse_raw_data_extractor(new_streamed_response_id_slot()),
            )
            .with_response_sink(Arc::new(move |resp| {
                reg.set_span_response_body(&trace_sink_rid, Arc::clone(resp), maxb);
                // Snapshot before the inner Drop finalizes the span.
                if let Some(cap) = raw_capture.as_ref() {
                    stamp_upstream_exchange(&reg, &trace_sink_rid, cap, maxb, tool_details);
                }
            }));
            let trace_logged =
                trace_logged.with_failure_sink(stream_failure_sink(stream_meta.clone()));
            let response =
                Sse::new(sse_item_to_event(trace_logged)).keep_alive(KeepAlive::default());
            return Ok(response.into_response());
        }
        let response = Sse::new(sse_item_to_event(logged)).keep_alive(KeepAlive::default());
        Ok(response.into_response())
    } else {
        // In-flight guard covers the UPSTREAM CALL window — created before
        // attempt() per the old placement (review #2: post-attempt placement
        // left the tracker at zero for the whole call, degrading
        // lowest-load scheduling and the Concurrency card). It binds the
        // FIRST deployment; a rescued request rebinds identity but the guard
        // stays (old chain semantics — non-stream rebind kept the guard too).
        let _inflight = if let Some(ref did) = deployment_id {
            InFlightGuard::new_for_deployment(
                state.inflight.clone(),
                &inflight_model,
                did,
                input_chars as u64,
            )
        } else {
            InFlightGuard::new(state.inflight.clone(), &inflight_model, input_chars as u64)
        };
        // note_upstream_start moved INTO dispatch (after the FC acquire,
        // before the provider call — review nit #8: stamping here would
        // have counted the FC queue wait into upstream duration).
        // The unified entry (non-stream flavor). One Box<AttemptValue>
        // per request — downcast back to the concrete response here.
        let outcome = crate::dispatch::attempt(&dispatch_args).await;
        let ok = match outcome {
            Ok(ok) => ok,
            Err(err) => {
                queue_wait_ms = err.queue_wait_ms.map(|v| v.min(i32::MAX as u32) as i32);
                deployment_id = err.hops.last().and_then(|h| h.to.clone()).or(deployment_id);
                rb_terminal!(err, false)
            }
        };
        let response = match ok.value.0.downcast::<ChatCompletionResponse>() {
            Ok(boxed) => *boxed,
            Err(_) => unreachable!("non-stream flavor boxes a ChatCompletionResponse"),
        };
        // Rebind the handler's identity locals to the SERVING hop.
        provider = ok.provider;
        deployment_id = ok.deployment_id;
        fc_guard = ok.fc_guard; // released at scope end (response complete)
        rollback_from = ok.hops.first().and_then(|h| h.from.clone());
        rollback_stage = if ok.retried { Some(ok.stage) } else { None };
        rollback_hops = ok.hops;
        rollback_first_error = ok.first_error;
        rollback_serving_model = ok.serving_model.clone();
        // Fix A (2026-12-14): model_name / inflight / request-rate follow
        // the SERVING model — stage2 rows used to keep the source model.
        inflight_model = ok.serving_model.clone();
        kv_hit_blocks = Some(ok.kv_hit_blocks as i64);
        kv_input_blocks = Some(ok.kv_input_blocks as i64);
        queue_wait_ms = ok.queue_wait_ms.map(|v| v.min(i32::MAX as u32) as i32);
        if let Some(g) = trace_guard.as_ref() {
            use boom_core::trace::SpanAttributeValue;
            if let Some(qw) = queue_wait_ms {
                g.set_attribute("boom-gateway.time_in_queue", SpanAttributeValue::Int(qw as i64));
                g.set_queue_wait_ms(qw as u64);
            }
        }
        if let Some(g) = trace_guard.as_ref() {
            g.note_upstream_end();
        }
        // The args borrow `prepared`; release before moving it into the
        // trie record below.
        drop(dispatch_args);
        // Provider accepted the request — commit the plan charge now.
        let _decision = plan_charge.commit();
        // Release concurrency guard now (non-streaming: response is already complete,
        // concurrency slot no longer needed once we have the full response).
        drop(plan_charge.take_concurrency_guard());
        // reset_request_failure moved INTO attempt (Ok hop → reset).
        // Trie learning: admission success is the "it fits" proof — record
        // only on the Ok path (Err prefixes must never learn, design §7).
        // Learning gate (2026-12-16 CPU fix): a single-candidate source
        // pool's direct-success learning is never read (select short-
        // circuits at len==1) — only multi-candidate source pools, or a
        // retried request (stage2 rescue records in the serving/target
        // model's domain), warrant the trie insert. Skipping restores the
        // old zero-cost fast path for single-instance models.
        if ok.retried || candidates.as_deref().map(|c| c.len() > 1).unwrap_or(false) {
            state.kvc_orchestrator.record_success(
                &rollback_serving_model,
                provider.kv_worker_id(),
                prepared,
            );
        }
        // ── Rollback bookkeeping (design §6) — shared single copy. ──
        rb_success_bookkeeping(
            &state,
            identity,
            &resolved_model,
            deployment_id.as_deref(),
            &mut schedule_policy,
            &rollback_from,
            rollback_stage.as_ref(),
            &rollback_hops,
            rb_capable,
            kv_hit_blocks,
            trace_guard.as_ref(),
            &rollback_serving_model,
        );
        if let Some(g) = trace_guard.as_ref() {
            stamp_provider_attribution(
                g,
                provider.provider_type(),
                deployment_id.as_deref(),
                provider
                    .models()
                    .first()
                    .map_or(inflight_model.as_str(), String::as_str),
            );
        }

        let duration_ms = start.elapsed().as_millis() as i32;
        // None = upstream did not report usage → log NULL, settle 0 tokens.
        let usage = response.usage.as_ref();
        let input_tokens = usage.map(|u| u.prompt_tokens as i32);
        let output_tokens = usage.map(|u| u.completion_tokens as i32);
        if let Some(g) = trace_guard.as_ref() {
            let finish_reasons = response
                .choices
                .iter()
                .filter_map(|choice| choice.finish_reason.clone())
                .collect::<Vec<_>>();
            stamp_response_metadata(g, &response.id, &response.model, &finish_reasons);
            stamp_gen_ai_usage_attrs(g, &PreferredUsage::from_response_usage(usage));
        }
        // Settle quota: real token counts from vLLM go to key + team cumulative
        // and 1-min TPM windows. Cost is computed from the model's cost_rate;
        // cached_tokens get the discounted rate when configured.
        let provider_cached = usage
            .and_then(|u| u.prompt_tokens_details.as_ref())
            .and_then(|d| d.cached_tokens);
        plan_charge.settle(
            input_tokens.unwrap_or(0) as u64,
            provider_cached.unwrap_or(0) as u64,
            output_tokens.unwrap_or(0) as u64,
            provider_billing.actual_cost(),
        );
        // Preserve Option: None = upstream didn't return cached_tokens (no KV
        // hit data), Some(0) = upstream explicitly reported 0 cached. The
        // anomaly detector and 24h hit-rate queries rely on this distinction.
        let cached_tokens = provider_cached.map(|c| c as i64);

        // Provider returned a response — count as a successfully handled request.
        state.agent_stats.record(api_path);
        if let Some(ref did) = deployment_id {
            state.request_rate.record(did, &inflight_model);
        }

        // The span key outlives the RequestLog move below; the trace stamp
        // (before the prompt-log drains) still targets the active span.
        let trace_rid = request_id.clone();
        log_request(
            state.log_writer.as_deref(),
            RequestLog {
                request_id: Some(request_id),
                key_hash: identity.key_hash.clone(),
                key_name: identity.key_name.clone(),
                key_alias: identity.key_alias.clone(),
                team_id: identity.team_id.clone(),
                model,
                model_name: Some(inflight_model.clone()),
                api_path: api_path.to_string(),
                is_stream: false,
                status_code: 200,
                error_type: None,
                error_message: None,
                input_tokens,
                output_tokens,
                duration_ms: Some(duration_ms),
                ttft_ms: None,
                deployment_id,
                client_ip: Some(client_ip.clone()),
                cached_tokens,
                schedule_policy: schedule_policy.clone(),
                kv_hit_blocks,
                kv_input_blocks,
                trie_blocks,
                trie_max_blocks,
                request_tokens: request_bytes,
                queue_wait_ms,
                user_tags: user_tags.clone(),
            },
        );
        state.agent_stats.record_tokens(
            api_path,
            input_tokens.unwrap_or(0) as u64,
            output_tokens.unwrap_or(0) as u64,
        );

        // Normalize internal ContentPart::Reasoning to standard OpenAI `reasoning_content`
        // field so clients receive {"reasoning_content": "..."} instead of non-standard
        // content parts with type "reasoning".
        let mut resp = response;
        for choice in &mut resp.choices {
            choice.message.normalize_reasoning_for_openai();
        }

        // Assembled response body — ONE Arc shared by the prompt log entry
        // and the trace span; built when either channel wants it so trace
        // body capture works with the prompt log off or the key excluded.
        let resp_arc: Option<Arc<serde_json::Value>> =
            if prompt_log_sender.is_some() || (trace_cfg.enabled && trace_cfg.capture_body) {
                Some(Arc::new(
                    serde_json::to_value(&resp).unwrap_or(serde_json::Value::Null),
                ))
            } else {
                None
            };
        // Trace: snapshot the raw upstream exchange before the prompt log
        // drains the capture channel below (`take_request_body` /
        // `take_response_body`) — the span's copy must be taken first.
        if trace_cfg.enabled && trace_cfg.capture_body {
            if let Some(cap) = prompt_log_raw_capture.as_ref() {
                stamp_upstream_exchange(
                    &state.trace,
                    &trace_rid,
                    cap,
                    trace_cfg.max_body_bytes,
                    trace_cfg.capture_tool_details,
                );
            }
        }
        // Prompt log: emit Request-phase immediately, then Response-phase
        // with the assembled response body and status. (For non-streaming,
        // both phases fire nearly back-to-back; that's fine.)
        if let Some(sender) = prompt_log_sender {
            if let Some(req_body) = prompt_log_req_body {
                let request_entry = PromptLogEntry::new_request(
                    prompt_log_rid.as_deref().unwrap_or_default(),
                    prompt_log_trace_id.clone(),
                    &identity.key_hash,
                    identity.key_alias.as_deref(),
                    identity.team_alias.as_deref(),
                    prompt_log_model.as_deref().unwrap_or_default(),
                    api_path,
                    false,
                    req_body,
                    Some(client_ip.as_str()),
                    prompt_log_headers.clone(),
                );
                let _ = sender.try_send(request_entry.clone());
                let mut response_entry = PromptLogEntry::new_response_from(&request_entry);
                if let Some(ra) = resp_arc.clone() {
                    response_entry.set_response(ra);
                }
                if let Some(cap) = prompt_log_pl_raw_capture.as_ref() {
                    response_entry
                        .set_raw_exchange(cap.take_request_body(), cap.take_response_body());
                }
                // Rollback evidence (debug channel): first failure +
                // per-hop errors, only when the chain fired.
                if let Some(rb) =
                    rollback_prompt_log_json(rollback_first_error.as_deref(), &rollback_hops)
                {
                    response_entry.set_rollback(std::sync::Arc::new(rb));
                }
                response_entry.set_status(200, duration_ms as u64);
                let _ = sender.try_send(response_entry);
            }
        }
        // Span sees the same Arc — zero-copy body single-source.
        if let (Some(g), Some(ra)) = (trace_guard.as_ref(), resp_arc) {
            if trace_cfg.capture_body {
                g.set_llm_response(ra, trace_cfg.max_body_bytes);
            }
        }

        Ok(Json(resp).into_response())
    }
}

// ============================================================
// Legacy Completions (OpenAI /v1/completions, /completions)
// ============================================================

pub async fn completions(
    State(state): State<AppState>,
    auth: RequiredAuth,
    headers: axum::http::HeaderMap,
    ConnectInfo(remote_addr): ConnectInfo<std::net::SocketAddr>,
    CachedJson(req): CachedJson<CompletionRequest>,
) -> Result<impl IntoResponse, GatewayErrorReply> {
    let chat_req = req.into_chat_request();
    chat_completions_inner(
        state,
        auth,
        &headers,
        Some(remote_addr),
        chat_req,
        "/v1/completions",
    )
    .await
}

// ============================================================
// List Models
// ============================================================

pub async fn list_models(
    State(state): State<AppState>,
    auth: RequiredAuth,
) -> Result<Json<serde_json::Value>, GatewayErrorReply> {
    let identity = auth.identity();

    // Collect all visible model names (deployments + non-hidden aliases, excluding "*").
    let all_names = state.router.visible_model_names();

    let visible: Vec<ModelInfo> = if identity.models.is_empty() {
        // Unrestricted key — show all visible models except private ones
        // (those require the key's team to be in the model's ACL).
        all_names
            .iter()
            .filter(|name| {
                let resolved = state
                    .router
                    .resolve_model(name)
                    .unwrap_or_else(|| name.to_string());
                !state.router.is_private_model(name) && !state.router.is_private_model(&resolved)
                    || state
                        .router
                        .team_can_access(name, identity.team_id.as_deref())
                    || state
                        .router
                        .team_can_access(&resolved, identity.team_id.as_deref())
            })
            .map(|name| ModelInfo {
                id: name.clone(),
                object: "model".to_string(),
                created: 0,
                owned_by: "boom-gateway".to_string(),
            })
            .collect()
    } else {
        // Restricted key — show models the key has access to + public models.
        all_names
            .iter()
            .filter(|name| is_model_visible(name, identity, &state.router))
            .map(|name| ModelInfo {
                id: name.clone(),
                object: "model".to_string(),
                created: 0,
                owned_by: "boom-gateway".to_string(),
            })
            .collect()
    };

    Ok(Json(serde_json::json!({
        "object": "list",
        "data": visible,
    })))
}

// ============================================================
// Get Single Model
// ============================================================

pub async fn get_model(
    State(state): State<AppState>,
    auth: RequiredAuth,
    Path(model_id): Path<String>,
) -> Result<Json<serde_json::Value>, GatewayErrorReply> {
    let identity = auth.identity();

    // Collect all visible model names (same logic as list_models).
    let all_names = state.router.visible_model_names();

    let is_accessible = if identity.models.is_empty() {
        // Unrestricted key — everything except private models the key's team
        // isn't authorized for.
        let resolved = state
            .router
            .resolve_model(&model_id)
            .unwrap_or_else(|| model_id.to_string());
        !state.router.is_private_model(&model_id) && !state.router.is_private_model(&resolved)
            || state
                .router
                .team_can_access(&model_id, identity.team_id.as_deref())
            || state
                .router
                .team_can_access(&resolved, identity.team_id.as_deref())
    } else {
        // Restricted key — check if model_id is in the accessible set (including public models).
        all_names
            .iter()
            .filter(|name| is_model_visible(name, identity, &state.router))
            .any(|name| name == &model_id)
    };

    if !is_accessible || !all_names.iter().any(|n| n == &model_id) {
        return Err(GatewayErrorReply(
            GatewayError::ModelNotFound(model_id),
            false,
        ));
    }

    Ok(Json(serde_json::json!({
        "id": model_id,
        "object": "model",
        "created": 0,
        "owned_by": "boom-gateway",
    })))
}

// ============================================================
// Unsupported Endpoints (return proper OpenAI-style errors)
// ============================================================

macro_rules! unsupported_handler {
    ($name:ident, $label:expr) => {
        pub async fn $name(
            State(_state): State<AppState>,
            _auth: RequiredAuth,
        ) -> Result<axum::http::StatusCode, GatewayErrorReply> {
            Err(GatewayErrorReply(
                GatewayError::NotSupported($label.to_string()),
                false,
            ))
        }
    };
}

unsupported_handler!(
    embeddings,
    "The /v1/embeddings endpoint is not supported by BooMGateway"
);
unsupported_handler!(
    audio_speech,
    "The /v1/audio/speech endpoint is not supported by BooMGateway"
);
unsupported_handler!(
    audio_transcriptions,
    "The /v1/audio/transcriptions endpoint is not supported by BooMGateway"
);
unsupported_handler!(
    moderations,
    "The /v1/moderations endpoint is not supported by BooMGateway"
);

// ============================================================
// Health Check
// ============================================================

#[derive(serde::Serialize)]
pub struct HealthResponse {
    pub status: String,
    pub version: String,
    pub instance_id: String,
    pub uptime_secs: u64,
    pub db_connected: bool,
    pub models_count: usize,
    pub reload_count: u64,
    pub last_reload_at: Option<String>,
}

pub async fn health_check(State(state): State<AppState>) -> Json<HealthResponse> {
    let inner = state.inner.load();
    let uptime = chrono::Utc::now()
        .signed_duration_since(inner.health.started_at)
        .num_seconds();

    Json(HealthResponse {
        status: "ok".to_string(),
        version: boom_core::BOOM_VERSION.to_string(),
        instance_id: state.instance_id.to_string(),
        uptime_secs: uptime as u64,
        db_connected: inner.health.db_connected,
        models_count: state.deployment_store.len(),
        reload_count: inner.health.reload_count,
        last_reload_at: Some(inner.health.last_reload_at.to_rfc3339()),
    })
}

pub async fn liveness_check() -> &'static str {
    "ok"
}

/// Prometheus scrape endpoint (pull model, issue #49). No auth — same trust
/// boundary as `/health`: rely on network isolation; labels are
/// low-cardinality and carry no keys/user ids. 404 when
/// `trace.metrics.enabled` is off so a stale scrape config surfaces as
/// target-down instead of a silently empty body.
pub async fn prometheus_metrics(State(state): State<AppState>) -> axum::response::Response {
    match state.trace.prometheus_text() {
        Some(text) => (
            axum::http::StatusCode::OK,
            [(
                axum::http::header::CONTENT_TYPE,
                "text/plain; version=0.0.4; charset=utf-8",
            )],
            text,
        )
            .into_response(),
        None => (axum::http::StatusCode::NOT_FOUND, "metrics disabled\n").into_response(),
    }
}

pub async fn readiness_check(State(state): State<AppState>) -> impl IntoResponse {
    let inner = state.inner.load();
    if inner.health.db_connected || inner.config.general_settings.database_url.is_none() {
        axum::http::StatusCode::OK
    } else {
        axum::http::StatusCode::SERVICE_UNAVAILABLE
    }
}

// ============================================================
// Admin: Config Reload (hot-reload trigger)
// ============================================================

#[derive(serde::Serialize)]
pub struct ReloadResponse {
    pub status: String,
    pub message: String,
}

/// POST /admin/config/reload
///
/// Requires master key. Re-reads config.yaml and atomically swaps
/// the running state. New requests immediately see the new config;
/// in-flight requests complete with the old state untouched.
pub async fn admin_reload_config(
    State(state): State<AppState>,
    auth: RequiredAuth,
) -> Result<Json<ReloadResponse>, GatewayErrorReply> {
    // Only master key can trigger reload.
    let identity = auth.identity();
    if identity.key_hash != "master" {
        return Err(GatewayErrorReply(
            GatewayError::AuthError("Only master key can trigger config reload".to_string()),
            false,
        ));
    }

    match state.reload().await {
        Ok(summary) => Ok(Json(ReloadResponse {
            status: "ok".to_string(),
            message: summary,
        })),
        Err(e) => Err(GatewayErrorReply(
            GatewayError::ConfigError(format!("Reload failed: {}", e)),
            false,
        )),
    }
}

// ============================================================
// Admin: Plan Management
// ============================================================

/// PUT /admin/plans — create or update a rate limit plan.
pub async fn admin_upsert_plan(
    State(state): State<AppState>,
    auth: RequiredAuth,
    Json(plan): Json<RateLimitPlan>,
) -> Result<Json<serde_json::Value>, GatewayErrorReply> {
    require_master(auth.identity())?;
    let name = plan.name.clone();
    // Controlled master-only admin write: require_master above authenticates the
    // request, and the plan change is audit logged below.
    state.plan_store.upsert_plan(plan);
    tracing::info!(plan = %name, "Plan upserted");
    Ok(Json(serde_json::json!({
        "status": "ok",
        "message": format!("Plan '{}' saved", name),
    })))
}

/// GET /admin/plans — list all plans.
pub async fn admin_list_plans(
    State(state): State<AppState>,
    auth: RequiredAuth,
) -> Result<Json<serde_json::Value>, GatewayErrorReply> {
    require_master(auth.identity())?;
    let plans = state.plan_store.list_plans();
    Ok(Json(serde_json::json!({ "plans": plans })))
}

/// DELETE /admin/plans/{name} — delete a plan (clears key assignments).
pub async fn admin_delete_plan(
    State(state): State<AppState>,
    auth: RequiredAuth,
    Path(name): Path<String>,
) -> Result<Json<serde_json::Value>, GatewayErrorReply> {
    require_master(auth.identity())?;
    if state.plan_store.delete_plan(&name) {
        tracing::info!(plan = %name, "Plan deleted");
        Ok(Json(serde_json::json!({
            "status": "ok",
            "message": format!("Plan '{}' deleted", name),
        })))
    } else {
        Err(GatewayErrorReply(
            GatewayError::ConfigError(format!("Plan '{}' not found", name)),
            false,
        ))
    }
}

/// POST /admin/plans/assign — assign a key to a plan.
#[derive(serde::Deserialize)]
pub struct AssignRequest {
    key_hash: String,
    plan_name: String,
}

pub async fn admin_assign_key(
    State(state): State<AppState>,
    auth: RequiredAuth,
    Json(body): Json<AssignRequest>,
) -> Result<Json<serde_json::Value>, GatewayErrorReply> {
    require_master(auth.identity())?;
    // The same master-only admin boundary covers assignment; the write result
    // is checked and the assignment is audit logged below.
    let result = if let Some(ref pool) = state.db_pool {
        state
            .plan_store
            .assign_key_db(pool, &body.key_hash, &body.plan_name)
            .await
    } else {
        state.plan_store.assign_key(&body.key_hash, &body.plan_name)
    };
    result.map_err(|e| GatewayErrorReply(GatewayError::ConfigError(e), false))?;
    tracing::info!(key_hash = %body.key_hash, plan = %body.plan_name, "Key assigned to plan");
    Ok(Json(serde_json::json!({
        "status": "ok",
        "message": format!("Key '{}' assigned to plan '{}'", body.key_hash, body.plan_name),
    })))
}

/// DELETE /admin/plans/assign/{key_hash} — unassign a key from its plan.
pub async fn admin_unassign_key(
    State(state): State<AppState>,
    auth: RequiredAuth,
    Path(key_hash): Path<String>,
) -> Result<Json<serde_json::Value>, GatewayErrorReply> {
    require_master(auth.identity())?;
    let removed = if let Some(ref pool) = state.db_pool {
        state
            .plan_store
            .unassign_key_db(pool, &key_hash)
            .await
            .map_err(|e| GatewayErrorReply(GatewayError::ConfigError(e), false))?
    } else {
        state.plan_store.unassign_key(&key_hash)
    };
    if removed {
        tracing::info!(key_hash = %key_hash, "Key unassigned from plan");
        Ok(Json(serde_json::json!({
            "status": "ok",
            "message": format!("Key '{}' unassigned", key_hash),
        })))
    } else {
        Err(GatewayErrorReply(
            GatewayError::ConfigError(format!("Key '{}' not assigned to any plan", key_hash)),
            false,
        ))
    }
}

/// GET /admin/plans/assignments — list all key-to-plan assignments.
pub async fn admin_list_assignments(
    State(state): State<AppState>,
    auth: RequiredAuth,
) -> Result<Json<serde_json::Value>, GatewayErrorReply> {
    require_master(auth.identity())?;
    let assignments = state.plan_store.list_assignments();
    let data: Vec<_> = assignments
        .into_iter()
        .map(|(key_hash, plan_name)| {
            serde_json::json!({
                "key_hash": key_hash,
                "plan_name": plan_name,
            })
        })
        .collect();
    Ok(Json(serde_json::json!({ "assignments": data })))
}

fn require_master(identity: &AuthIdentity) -> Result<(), GatewayErrorReply> {
    if identity.key_hash != "master" {
        return Err(GatewayErrorReply(
            GatewayError::AuthError("Only master key can manage plans".to_string()),
            false,
        ));
    }
    Ok(())
}

// ============================================================
// Admin: deployment enable/disable knob
// ============================================================

/// PUT /admin/deployments/{deployment_id}/enabled — body {"enabled": bool}.
///
/// Flip a deployment's `enabled` flag by deployment_id without going
/// through the dashboard. Operator semantics (enabling clears
/// auto_disabled); the write bumps CATEGORY_ROUTING so peer instances
/// converge, and this instance reloads the affected model groups (incl.
/// the "*" wildcard) immediately. Requires DB + master key.
#[derive(serde::Deserialize)]
pub struct SetDeploymentEnabledRequest {
    pub enabled: bool,
}

pub async fn admin_set_deployment_enabled(
    State(state): State<AppState>,
    auth: RequiredAuth,
    Path(deployment_id): Path<String>,
    Json(body): Json<SetDeploymentEnabledRequest>,
) -> Result<Json<serde_json::Value>, GatewayErrorReply> {
    require_master(auth.identity())?;
    let pool = state.db_pool.as_ref().ok_or_else(|| {
        GatewayErrorReply(
            GatewayError::ConfigError("test endpoint requires a database".to_string()),
            false,
        )
    })?;
    let models = boom_routing::DeploymentStore::set_enabled_db(pool, &deployment_id, body.enabled)
        .await
        .map_err(|e| {
            GatewayErrorReply(
                GatewayError::ConfigError(format!("DB update failed: {e}")),
                false,
            )
        })?;
    if models.is_empty() {
        return Err(GatewayErrorReply(
            GatewayError::ConfigError(format!("deployment_id '{deployment_id}' not found")),
            false,
        ));
    }
    for model in &models {
        crate::admin_command::reload_model_deployments(&state, model).await;
    }
    tracing::info!(
        deployment_id = %deployment_id,
        enabled = body.enabled,
        models = ?models,
        "deployment enabled flag set"
    );
    Ok(Json(serde_json::json!({
        "status": "ok",
        "deployment_id": deployment_id,
        "enabled": body.enabled,
        "models": models,
    })))
}

// ============================================================
// Internal: cross-instance prompt-log entry fetch
// ============================================================

/// GET /internal/prompt-log/entry/{request_id}
///
/// Serves a prompt-log entry pair from THIS instance's local segments.
/// Master-key only — peer dashboards authenticate with the shared master
/// key. Prompt-log segments are instance-local (YAML-private `dir`), so
/// when a dashboard serves a request that landed on a peer instance, it
/// proxies here instead of reading shared storage.
pub async fn internal_prompt_log_entry(
    State(state): State<AppState>,
    auth: RequiredAuth,
    Path(request_id): Path<String>,
) -> axum::response::Response {
    if let Err(e) = require_master(auth.identity()) {
        return e.into_response();
    }
    let query = state.prompt_log_query.clone();
    let pair = tokio::task::spawn_blocking(move || query.find_pair(&request_id))
        .await
        .unwrap_or_default();

    match (pair.request, pair.response) {
        (None, None) => (
            axum::http::StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "Request not found in prompt logs"})),
        )
            .into_response(),
        (Some(req), None) => Json(serde_json::to_value(req).unwrap_or_default()).into_response(),
        (None, Some(resp)) => Json(serde_json::to_value(resp).unwrap_or_default()).into_response(),
        (Some(req), Some(resp)) => Json(serde_json::json!({
            "request": serde_json::to_value(req).unwrap_or_default(),
            "response": serde_json::to_value(resp).unwrap_or_default(),
        }))
        .into_response(),
    }
}

// ============================================================
// Error Response — stream-aware wrappers
// ============================================================

/// OpenAI-style error reply. When `is_stream` is true, returns SSE format
/// so streaming clients receive a clear error instead of hanging.
pub struct GatewayErrorReply(pub GatewayError, pub bool /* is_stream */);

fn openai_error_body(error: &GatewayError) -> serde_json::Value {
    serde_json::json!({
        "error": {
            "message": error.to_string(),
            "type": error.error_type(),
            // ClientBlocked carries the rule's configured code string
            // ("client_blocked" by default); everything else keeps the
            // numeric status as the code.
            "code": match error.client_block_code() {
                Some(code) => serde_json::json!(code),
                None => serde_json::json!(error.status_code()),
            },
        }
    })
}

impl IntoResponse for GatewayErrorReply {
    fn into_response(self) -> axum::response::Response {
        let status = axum::http::StatusCode::from_u16(self.0.status_code())
            .unwrap_or(axum::http::StatusCode::INTERNAL_SERVER_ERROR);

        if self.1 {
            // Streaming mode: return SSE-formatted error so the client
            // (which expects text/event-stream) can parse it correctly.
            let body = openai_error_body(&self.0);
            let data = serde_json::to_string(&body).unwrap_or_default();
            let sse_body = format!("data: {data}\n\ndata: [DONE]\n\n");

            let mut response = sse_body.into_response();
            *response.status_mut() = status;
            response.headers_mut().insert(
                axum::http::header::CONTENT_TYPE,
                "text/event-stream".parse().unwrap(),
            );
            response.headers_mut().insert(
                axum::http::header::CACHE_CONTROL,
                "no-cache".parse().unwrap(),
            );
            if let GatewayError::RateLimitExceeded {
                retry_after_secs: Some(secs),
                ..
            } = self.0
            {
                response.headers_mut().insert(
                    axum::http::header::RETRY_AFTER,
                    secs.to_string().parse().unwrap(),
                );
            }
            response
        } else {
            // Non-streaming: standard JSON error.
            let body = openai_error_body(&self.0);

            let mut response = (status, Json(body)).into_response();
            if let GatewayError::RateLimitExceeded {
                retry_after_secs: Some(secs),
                ..
            } = self.0
            {
                response.headers_mut().insert(
                    axum::http::header::RETRY_AFTER,
                    secs.to_string().parse().unwrap(),
                );
            }
            response
        }
    }
}

impl From<GatewayError> for GatewayErrorReply {
    fn from(e: GatewayError) -> Self {
        GatewayErrorReply(e, false)
    }
}

// ============================================================
// Model Visibility Helper (shared by list_models + get_model)
// ============================================================

/// Check if a model name should be visible to a restricted key.
/// Considers: key whitelist, aliases, model visibility (public/private),
/// and the private-model team ACL (private models are visible only to keys
/// of ACL teams).
fn is_model_visible(name: &str, identity: &AuthIdentity, router: &Router) -> bool {
    // Public model — always visible.
    if router.is_public_model(name) {
        return true;
    }
    let resolved = router
        .resolve_model(name)
        .unwrap_or_else(|| name.to_string());
    if router.is_public_model(&resolved) {
        return true;
    }
    // Private model (or an alias to one) — visible only to ACL teams.
    if router.is_private_model(name) || router.is_private_model(&resolved) {
        return identity.key_hash == "master"
            || router.team_can_access(name, identity.team_id.as_deref())
            || router.team_can_access(&resolved, identity.team_id.as_deref());
    }
    let key_models = &identity.models;
    // Direct match in key's allowed list.
    if key_models.iter().any(|m| m == name && m != "*") {
        return true;
    }
    // If name is an alias, check if key has access to target model.
    if let Some(target) = router.resolve_model(name) {
        if key_models.iter().any(|m| m == &target && m != "*") {
            return true;
        }
    }
    // If name is a deployment (target), check if key has an alias that maps to it.
    for allowed in key_models {
        if allowed == "*" {
            continue;
        }
        if let Some(target) = router.resolve_model(allowed) {
            if target == name {
                return true;
            }
        }
    }
    false
}

// ============================================================
// Model Access Check (deployment-aware, uses stores)
// ============================================================

/// Check client blocklist rules for an incoming (already authenticated)
/// request. Called at both LLM entry points — `chat_completions_inner` and
/// `messages` — after identity extraction, before model access checks, so
/// audit rows carry key attribution.
///
/// On match:
/// - audit: `log_error_with_usage` (ClientBlocked is not a dedup member →
///   every rejection is logged in full)
/// - prompt log: `write_prompt_log_error` with `should_capture=true` — the
///   full request body is captured even when the key isn't in the sampling
///   whitelist
/// - response: 403 (or the rule's configured status) with the rule's message
///
/// `body` is the serialized request JSON, shared with the prompt log's
/// request capture (ONE `serde_json::to_value(&req)` per request, gated on
/// blocklist-armed || prompt-log-sampled at the call sites — zero cost when
/// neither applies). None (serialization failure) skips the check — the
/// request then fails naturally at schema validation.
#[allow(clippy::too_many_arguments)]
fn check_client_block_rules(
    state: &AppState,
    identity: &AuthIdentity,
    headers: &axum::http::HeaderMap,
    body: Option<Arc<serde_json::Value>>,
    model: &str,
    api_path: &str,
    is_stream: bool,
    request_id: &str,
    client_ip: &str,
    user_tags: UserTags,
    start: Instant,
) -> Result<(), GatewayError> {
    // Hot-path fast exit: no rules loaded or blocklist disabled.
    if state.block_rule_store.is_empty() || !state.block_rule_store.is_enabled() {
        return Ok(());
    }
    let Some(body) = body else {
        return Ok(());
    };
    let Some(m) = state.block_rule_store.check(
        |name| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        },
        &body,
    ) else {
        return Ok(());
    };

    let err = GatewayError::ClientBlocked {
        status: m.action.effective_status(),
        message: m.action.message.clone(),
        code: m.action.effective_code().to_string(),
    };
    tracing::warn!(
        request_id = %request_id,
        rule = %m.rule_name,
        key = identity.key_alias.as_deref().or(identity.key_name.as_deref()).unwrap_or("-"),
        model = model,
        "request blocked by client blocklist rule"
    );

    // Audit log — full fidelity, never deduped.
    crate::request_log::log_error_with_usage(
        state,
        identity,
        model,
        api_path,
        is_stream,
        start,
        &err,
        Some(request_id.to_string()),
        None,
        None,
        Some(client_ip.to_string()),
        user_tags,
        None,
        None,
        None,
    );

    // Debug detail — rule name + per-condition evidence (which field held
    // what value), plus the full request body. Only captured while the logs
    // page's debug toggle is on; gated here to skip serialization otherwise.
    if state.debug_store.is_enabled() {
        state.debug_store.record(boom_core::DebugErrorEntry {
            request_id: request_id.to_string(),
            key_hash: identity.key_hash.clone(),
            key_alias: identity.key_alias.clone(),
            model: model.to_string(),
            api_path: api_path.to_string(),
            is_stream,
            created_at: chrono::Utc::now().to_rfc3339(),
            status_code: err.status_code(),
            error_type: err.error_type().to_string(),
            error_message: format!("rule '{}': {}", m.rule_name, m.action.message),
            upstream_status: None,
            upstream_body: None,
            request_body: serde_json::to_string(&body).ok(),
            block_rule: Some(serde_json::json!({
                "rule": m.rule_name,
                "conditions": m.matched,
            })),
        });
    }

    // Prompt log — forced full capture, bypasses key sampling. The body Arc
    // is shared with the caller's prompt-log capture, no extra copy.
    let header_snapshot = snapshot_prompt_log_headers(state, headers);
    write_prompt_log_error(
        state,
        true,
        Some(&body),
        None,
        request_id,
        identity,
        model,
        api_path,
        is_stream,
        client_ip,
        header_snapshot.as_ref(),
        &err,
        None,
        None,
        // Pre-dispatch failure — no rollback chain to record.
        None,
        start,
        None,
    );

    Err(err)
}

/// Snapshot whitelisted request headers for the prompt log. Empty
/// `record_headers` config = capture nothing (security default to avoid
/// leaking Authorization/Cookie/etc). Header names lowercased on both sides.
fn snapshot_prompt_log_headers(
    state: &AppState,
    headers: &axum::http::HeaderMap,
) -> Option<std::collections::HashMap<String, String>> {
    let cfg = state.prompt_log_writer.config();
    if cfg.record_headers.is_empty() {
        return None;
    }
    let allow: std::collections::HashSet<&str> =
        cfg.record_headers.iter().map(|s| s.as_str()).collect();
    let mut map = std::collections::HashMap::new();
    for (name, val) in headers.iter() {
        let name_lower = name.as_str().to_lowercase();
        if allow.contains(name_lower.as_str()) {
            if let Ok(v) = val.to_str() {
                map.insert(name_lower, v.to_string());
            }
        }
    }
    if map.is_empty() {
        None
    } else {
        Some(map)
    }
}

/// Cross-model permission gate for stage2 (PR #184 review, S2): returns a
/// closure deciding target-model accessibility for this key. Invoked ONLY
/// inside the rollback chain (attempt stage2) — the request's success path
/// never pays a permission check. Denials are warn-logged once per unique
/// (key_hash, model, target) triple (rb_perm_dedup; the map resets on
/// rollback-target reconcile so a new target or grant re-warns) and
/// silently counted otherwise. The gate covers EVERY key class —
/// public/private/team-ACL/wildcard/alias/master — and unrestricted keys
/// do NOT bypass private-model team ACL (security fix 2026-11-30).
fn rb_permission_gate<'a>(
    state: &'a AppState,
    identity: &'a AuthIdentity,
    model: &'a str,
) -> impl Fn(&str) -> bool + 'a {
    move |target: &str| {
        if check_model_access(identity, target, &state.router).is_ok() {
            return true;
        }
        // Deduplicated warn: only log when the (key, model, target) triple
        // is new. Persistent misconfiguration doesn't flood. The map is
        // cleared on every rollback-target reconcile; between reconciles it
        // is capped — churny keys against a misconfigured target must not
        // grow AppState without bound. Clearing only affects warn frequency
        // (the deny decision and the s2 counter are unaffected).
        let dedup_key = format!("{}:{}:{}", identity.key_hash, model, target);
        const RB_PERM_DEDUP_CAP: usize = 4096;
        if state.rb_perm_dedup.len() >= RB_PERM_DEDUP_CAP {
            state.rb_perm_dedup.clear();
        }
        state.rb_perm_dedup.entry(dedup_key).or_insert_with(|| {
            tracing::warn!(
                key = ?identity.key_name,
                model = %model,
                target = %target,
                "stage2 target filtered: key lacks access to rollback target model"
            );
        });
        false
    }
}

/// Check if an identity can access the given model, considering the gateway's
/// configured deployments and model aliases.
fn check_model_access(
    identity: &AuthIdentity,
    model: &str,
    router: &Router,
) -> Result<(), GatewayError> {
    // Public model — bypass all key-level whitelist checks.
    // Match both the requested name and its alias target (if any).
    if router.is_public_model(model) {
        return Ok(());
    }
    let resolved = router
        .resolve_model(model)
        .unwrap_or_else(|| model.to_string());
    if router.is_public_model(&resolved) {
        return Ok(());
    }

    // Private model (team ACL on the deployment). The ACL fully replaces the
    // normal whitelist rules: an unrestricted key (empty models list) or a
    // `*` wildcard does NOT grant access — only the key's team_id being in
    // the ACL does. The master key (key_hash == "master", no team) bypasses.
    // Check the alias target too, so an alias pointing at a private model
    // cannot be used as a side door.
    if router.is_private_model(model) || router.is_private_model(&resolved) {
        if identity.key_hash == "master"
            || router.team_can_access(model, identity.team_id.as_deref())
            || router.team_can_access(&resolved, identity.team_id.as_deref())
        {
            tracing::debug!(
                "check_model_access: key={:?}, model={}, result=allow (private model, team ACL)",
                identity.key_name,
                model
            );
            return Ok(());
        }
        tracing::debug!(
            "check_model_access: key={:?}, model={}, team={:?}, result=deny (private model, team not in ACL)",
            identity.key_name, model, identity.team_id
        );
        return Err(GatewayError::ModelNotAllowed(model.to_string()));
    }

    // Unrestricted key
    if identity.models.is_empty() {
        tracing::debug!(
            "check_model_access: key={:?}, model={}, result=allow (unrestricted)",
            identity.key_name,
            model
        );
        return Ok(());
    }

    // Direct match
    if identity.models.iter().any(|m| m == model) {
        tracing::debug!(
            "check_model_access: key={:?}, model={}, result=allow (direct match)",
            identity.key_name,
            model
        );
        return Ok(());
    }

    // Alias match: requested model is an alias -> check if target is in key_models
    if let Some(target) = router.resolve_model(model) {
        if identity.models.iter().any(|m| m == &target) {
            tracing::debug!(
                "check_model_access: key={:?}, model={}, result=allow (alias -> target={})",
                identity.key_name,
                model,
                target
            );
            return Ok(());
        }
    }

    // Reverse alias: key_models has an alias that targets the requested model
    for allowed in &identity.models {
        if let Some(target) = router.resolve_model(allowed) {
            if target == model {
                tracing::debug!(
                    "check_model_access: key={:?}, model={}, result=allow (key has alias '{}' -> this model)",
                    identity.key_name, model, allowed
                );
                return Ok(());
            }
        }
    }

    // Not in key_models — check if it's a configured model or a wildcard case
    let has_wildcard = identity.models.iter().any(|m| m == "*");
    let model_configured = router.is_model_configured(model);

    if model_configured {
        tracing::debug!(
            "check_model_access: key={:?}, model={}, result=deny (configured model, not in key_models={:?})",
            identity.key_name, model, identity.models
        );
        return Err(GatewayError::ModelNotAllowed(model.to_string()));
    }

    if has_wildcard {
        tracing::debug!(
            "check_model_access: key={:?}, model={}, result=allow (wildcard fallback)",
            identity.key_name,
            model
        );
        return Ok(());
    }

    tracing::debug!(
        "check_model_access: key={:?}, model={}, result=deny (no match, no wildcard, key_models={:?})",
        identity.key_name, model, identity.models
    );
    Err(GatewayError::ModelNotAllowed(model.to_string()))
}

// ============================================================
// Plan-based Rate Limiting Helper
// ============================================================

/// A pending plan charge: created by `check_plan_limits` (peek-only, no
/// counters incremented), committed by `PlanCharge::commit` once the upstream
/// provider has accepted the request. Composite providers also commit when
/// successful child calls have produced an actual cost before the parent call
/// fails. If dropped without commit, no quota is consumed — the
/// ConcurrencyGuard is released via its own Drop.
///
/// Settle is called separately (after the response is fully consumed) to
/// record token/cost usage against key + team quota counters.
///
/// This implements principle 1: "未服务不计费" — plan counters are only
/// incremented after the provider accepts the request or reports successful
/// child-call cost.
#[allow(dead_code)]
pub struct PlanCharge {
    limiter: Arc<boom_limiter::SlidingWindowLimiter>,
    key: RateLimitKey,
    /// Multi-dim window limits as resolved from the plan (shorthand merged in).
    /// All three dimensions (counts / tokens / costs) flow through the same
    /// limiter — no separate QuotaStore path anymore.
    window_limits: Vec<boom_core::types::WindowLimit>,
    weight: u64,
    /// Held until `take_concurrency_guard` moves it onto GuardedStream.
    /// Drop releases the key concurrency slot (RAII).
    concurrency_guard: Option<ConcurrencyGuard>,
    /// Team concurrency guard — separate field so it can have its own RAII
    /// drop semantics independently of the key guard.
    team_concurrency_guard: Option<ConcurrencyGuard>,

    /// Team dimension RateLimitKey + windows. None when key has no team or
    /// team has no plan. Same three-dim shape as key side.
    team_key: Option<RateLimitKey>,
    team_window_limits: Option<Vec<boom_core::types::WindowLimit>>,

    /// Quota scope for the key (used by settle_usage to address cumulative).
    key_scope: QuotaScope,
    /// Quota scope for the team (used by settle_usage). None when no team.
    team_scope: Option<QuotaScope>,

    /// Per-model cost rate (input + output cost per token in USD).
    /// Zero if no rate is configured for this model.
    cost_rate: ModelCostRate,

    /// For display in log_request_summary.
    plan_name: Option<String>,
    /// Team plan name (if team plan was applied).
    team_plan_name: Option<String>,
    rpm_limit_display: u64,
    concurrency_display: u32,
    concurrency_limit_display: Option<u32>,
    /// Pre-commit peek remaining (for log before commit).
    peek_remaining: u64,
    committed: bool,
    /// True after settle has been called. Prevents double-settle.
    settled: bool,
}

impl PlanCharge {
    /// Commit the charge: increment counts dimension by `weight` for both
    /// key and (if set) team windows. MUST be called only after
    /// the provider accepted the request, or after a composite provider
    /// reported successful child-call cost.
    ///
    /// Tokens/costs dimensions are NOT incremented here — they roll forward
    /// in `settle` once real token counts are known.
    pub fn commit(&mut self) -> RateLimitDecision {
        let decision = self
            .limiter
            .commit_counts(&self.key, &self.window_limits, self.weight);
        // Team dimension: same commit_counts path so team aggregate rate is
        // enforced. Without this, the peek in check_plan_limits always sees
        // zero team counters and never rejects.
        if let (Some(tk), Some(tw)) = (&self.team_key, &self.team_window_limits) {
            let _ = self.limiter.commit_counts(tk, tw, self.weight);
        }
        self.committed = true;
        decision
    }

    /// Move the ConcurrencyGuard out so it can be attached to GuardedStream
    /// and released when the stream ends. Called after `commit()`.
    pub fn take_concurrency_guard(&mut self) -> Option<ConcurrencyGuard> {
        self.concurrency_guard.take()
    }

    /// Remaining quota for display. Post-commit value if committed, else peek.
    pub fn display_remaining(&self) -> u64 {
        // After normalization, "remaining" reflects the smallest active counts
        // window (already computed inside peek/commit). Just reuse peek value
        // since commit returns the same kind of decision.
        self.peek_remaining
    }

    /// Settle the request: add input/output tokens + cost to the key and
    /// (if set) the team's window tokens/costs + cumulative counters.
    /// Idempotent — a second call is a no-op. Only valid after `commit()`.
    ///
    /// `cached_tokens` is the KV-cache hit count reported by vLLM in
    /// `prompt_tokens_details.cached_tokens`. When the model's cost rate has
    /// a separate `cached_input_cost_per_token`, cached hits are billed at
    /// the discounted rate; otherwise at the regular input rate.
    pub fn settle(
        &mut self,
        input_tokens: u64,
        cached_tokens: u64,
        output_tokens: u64,
        actual_cost: Option<ProviderCost>,
    ) {
        if !self.committed || self.settled {
            return;
        }
        self.settled = true;

        let (regular_input_cost, cached_input_cost, output_cost) = actual_cost.map_or_else(
            || {
                self.cost_rate
                    .compute_cost_breakdown(input_tokens, cached_tokens, output_tokens)
            },
            |cost| (cost.regular_input, cost.cached_input, cost.output),
        );
        let regular_input_micros = decimal_to_micros(regular_input_cost);
        let cached_input_micros = decimal_to_micros(cached_input_cost);
        let output_micros = decimal_to_micros(output_cost);

        // Key dimension.
        self.limiter.settle_usage(
            &self.key,
            &self.key_scope,
            &self.window_limits,
            input_tokens,
            output_tokens,
            regular_input_micros,
            cached_input_micros,
            output_micros,
        );

        // Team dimension.
        if let (Some(tk), Some(tw), Some(ts)) =
            (&self.team_key, &self.team_window_limits, &self.team_scope)
        {
            self.limiter.settle_usage(
                tk,
                ts,
                tw,
                input_tokens,
                output_tokens,
                regular_input_micros,
                cached_input_micros,
                output_micros,
            );
        }
    }
}

fn settle_partial_provider_accounting(
    plan_charge: &mut PlanCharge,
    provider_billing: &ProviderBilling,
) {
    let usage = provider_billing.actual_usage();
    let cost = provider_billing.actual_cost();
    if usage.is_some() || cost.is_some() {
        let _ = plan_charge.commit();
        let usage = usage.unwrap_or_default();
        let cached_tokens = usage
            .prompt_tokens_details
            .as_ref()
            .and_then(|details| details.cached_tokens)
            .unwrap_or(0);
        plan_charge.settle(
            u64::from(usage.prompt_tokens),
            u64::from(cached_tokens),
            u64::from(usage.completion_tokens),
            cost,
        );
    }
}

impl Drop for PlanCharge {
    fn drop(&mut self) {
        if !self.committed {
            tracing::debug!(
                key = ?self.key,
                committed = false,
                "PlanCharge dropped without commit — no quota consumed"
            );
        } else if !self.settled {
            // Committed but never settled (e.g. provider error after commit,
            // or streaming dropped mid-flight without a final usage chunk).
            // The limiter's counts dimension was already incremented by
            // commit() and will expire naturally — no rollback needed.
            // tokens/costs dimensions and cumulative counters are NOT
            // incremented (settle was never called), so TPM windows and
            // lifetime totals stay uncounted.
            tracing::debug!(
                key = ?self.key,
                "PlanCharge dropped without settle — counts dim stays, tokens/costs untouched"
            );
        }
    }
}

/// Resolve the quota weight for a model, handling alias resolution.
/// If the model is an alias, resolves to the target model first.
/// Returns the `quota_count_ratio` for the resolved model, defaulting to 1.
fn resolve_quota_weight(model: &str, state: &AppState) -> u64 {
    let resolved = state
        .router
        .resolve_model(model)
        .unwrap_or_else(|| model.to_string());
    state.deployment_store.get_quota_ratio(&resolved)
}

/// Resolve the model name for cost-rate / quota attribution. Alias-resolved
/// so the cost rate matches the actual upstream deployment.
fn resolve_model_name(model: &str, state: &AppState) -> String {
    state
        .router
        .resolve_model(model)
        .unwrap_or_else(|| model.to_string())
}

/// Check if a key has VIP status from metadata.
fn is_vip_key(metadata: &serde_json::Value) -> bool {
    metadata
        .as_object()
        .and_then(|m| m.get("vip"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

/// Build gateway-internal HTTP headers to attach to the upstream request.
///
/// Returns an empty map (no extra headers) unless priority-header injection is
/// explicitly enabled via `router_settings.enable_priority_header`. This keeps
/// normal deployments clean and only emits `X-Gateway-Priority` when a
/// downstream scheduler is being rolled out.
fn build_gateway_headers(
    is_vip: bool,
    enable_priority_header: bool,
    api_path: &str,
    client_type_enabled: bool,
) -> std::collections::HashMap<String, String> {
    let mut headers = std::collections::HashMap::new();
    if enable_priority_header {
        let priority = if is_vip { 100 } else { 0 };
        headers.insert("X-Gateway-Priority".to_string(), priority.to_string());
    }
    if client_type_enabled {
        let kind = boom_ctxaware::classify(api_path);
        headers.insert(
            boom_ctxaware::CLIENT_TYPE_HEADER.to_string(),
            kind.wire_label().to_string(),
        );
    }
    headers
}

/// Filter client `HeaderMap` through a whitelist of header names. Returns
/// the permitted, non-blocked client headers — the first pass of the
/// `req.gateway_headers` side-channel.
///
/// Empty whitelist = forward nothing (default-deny, matching historical
/// behavior where the gateway rewrites every upstream header itself).
///
/// Hard-blocked names/prefixes — see `boom_core::is_hard_blocked_header`
/// (single source of truth, shared with the deployment custom header
/// sanitizer).
///
/// Header name matching is case-insensitive (RFC 9110 §5.1): incoming names
/// arrive pre-lowercased by the `http` crate, so only the whitelist entries
/// need normalization for comparison. Output keys keep the whitelist entry's
/// original spelling (e.g. `X-Request-Id`) — the client's wire-case is
/// already lost at inbound parse, and the whitelist spelling is the only
/// case the operator controls end-to-end through the gateway.
fn forward_client_headers(
    client_headers: &axum::http::HeaderMap,
    whitelist: &[String],
) -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::new();
    if whitelist.is_empty() {
        return out;
    }
    let wl: std::collections::HashMap<String, &str> = whitelist
        .iter()
        .map(|s| (s.to_lowercase(), s.as_str()))
        .collect();
    for (name, value) in client_headers.iter() {
        let lower = name.as_str().to_lowercase();
        if boom_core::is_hard_blocked_header(&lower) {
            continue;
        }
        if let Some(&orig) = wl.get(lower.as_str()) {
            if let Ok(v) = value.to_str() {
                out.insert(orig.to_string(), v.to_string());
            }
        }
    }
    out
}

/// Insert into the upstream-header map, replacing any existing entry for
/// the same logical (case-insensitive) header name. Map keys keep their
/// original spelling, so a plain `HashMap::insert` would silently miss a
/// differently-cased twin and the provider layer would send both values.
fn insert_header_ci(
    map: &mut std::collections::HashMap<String, String>,
    name: &str,
    value: String,
) {
    let lower = name.to_lowercase();
    map.retain(|k, _| k.to_lowercase() != lower);
    map.insert(name.to_string(), value);
}

/// Compose the full upstream-header side-channel in fixed priority order:
/// client whitelist pass first, deployment custom headers second,
/// gateway-injected values last (highest priority). Centralizing the merge
/// keeps the override order consistent across the OpenAI and Anthropic
/// paths.
///
/// Keys keep their original spelling; override semantics are
/// case-insensitive via `insert_header_ci` — a client cannot spoof
/// `x-gateway-priority` because the gateway's entry replaces any
/// same-named client entry regardless of spelling.
fn compose_gateway_headers(
    client_headers: &axum::http::HeaderMap,
    whitelist: &[String],
    custom: &[(String, String)],
    is_vip: bool,
    enable_priority_header: bool,
    api_path: &str,
    client_type_enabled: bool,
) -> std::collections::HashMap<String, String> {
    let mut headers = forward_client_headers(client_headers, whitelist);
    // Deployment-level custom headers override the client pass but stay
    // below gateway-injected values. Already sanitized at provider creation
    // (reserved keys, hard-blocked and transport-critical names dropped).
    for (k, v) in custom {
        insert_header_ci(&mut headers, k, v.clone());
    }
    for (k, v) in build_gateway_headers(
        is_vip,
        enable_priority_header,
        api_path,
        client_type_enabled,
    ) {
        insert_header_ci(&mut headers, &k, v);
    }
    headers
}

/// Build a RateLimitExceeded error with full scope info.
fn rate_limit_exceeded(
    retry_after_secs: Option<u64>,
    message: String,
    limit_type: &'static str,
    scope: &'static str,
    scope_id: String,
    plan_name: Option<String>,
) -> GatewayError {
    GatewayError::RateLimitExceeded {
        retry_after_secs,
        message,
        limit_type,
        scope: Some(scope),
        scope_id: Some(scope_id),
        plan_name,
    }
}

/// Peek the total cost counter (stored as integer micros) against a Decimal
/// cost limit. Converts the limit to micros for comparison.
/// Returns Some(error) if exceeded, None if OK.
/// Build a RateLimitExceeded error for a `total_token_limit` (cumulative).
/// Reads both input + output cumulative and rejects if their sum ≥ limit.
fn peek_total_token_limit(
    limiter: &boom_limiter::SlidingWindowLimiter,
    scope: &QuotaScope,
    limit: u64,
    scope_label: &'static str,
    scope_id: &str,
    plan_name: Option<&str>,
    limit_type: &'static str,
) -> Option<GatewayError> {
    let input = limiter.peek_cumulative(scope, CumulativeKind::TotalInputTokens);
    let output = limiter.peek_cumulative(scope, CumulativeKind::TotalOutputTokens);
    if input + output >= limit {
        let plan_str = plan_name
            .map(|n| format!("Plan '{}', ", n))
            .unwrap_or_default();
        Some(rate_limit_exceeded(
            None,
            format!(
                "{}Total token limit exceeded. Current: {}, Limit: {}",
                plan_str,
                input + output,
                limit
            ),
            limit_type,
            scope_label,
            scope_id.to_string(),
            plan_name.map(|s| s.to_string()),
        ))
    } else {
        None
    }
}

/// Build a RateLimitExceeded error for a `total_cost_limit` (cumulative).
/// Cost is stored as micros internally; the limit is Decimal USD.
fn peek_total_cost_limit(
    limiter: &boom_limiter::SlidingWindowLimiter,
    scope: &QuotaScope,
    limit: rust_decimal::Decimal,
    scope_label: &'static str,
    scope_id: &str,
    plan_name: Option<&str>,
    limit_type: &'static str,
) -> Option<GatewayError> {
    let limit_micros = decimal_to_micros(limit);
    let current_micros = limiter.peek_cumulative(scope, CumulativeKind::TotalCost);
    if current_micros >= limit_micros {
        let plan_str = plan_name
            .map(|n| format!("Plan '{}', ", n))
            .unwrap_or_default();
        Some(rate_limit_exceeded(
            None,
            format!(
                "{}Total cost limit exceeded. Current: ${}, Limit: ${}",
                plan_str,
                micros_to_decimal(current_micros),
                limit
            ),
            limit_type,
            scope_label,
            scope_id.to_string(),
            plan_name.map(|s| s.to_string()),
        ))
    } else {
        None
    }
}

/// Map a RateLimitDecision rejection to a RateLimitExceeded error, choosing
/// a `limit_type` and message based on which window dimension rejected.
///
/// Three orthogonal axes determine the output:
/// - `rejected_kind`: Counts (RPM) / Tokens (TPM) / Costs (cost-per-window)
/// - `rejected_window_secs`: 60 = per-minute, other = custom window
/// - `scope_label + plan_name`: key / team / plan / default
///
/// 12 base combinations (3 kinds × 2 window sizes × 2 scope paths), plus
/// plan-name variants for the team/key-with-plan cases.
fn map_decision_to_err(
    decision: &RateLimitDecision,
    scope_label: &'static str,
    scope_id: &str,
    requested_model: &str,
    plan_name: Option<&str>,
) -> GatewayError {
    let is_team = scope_label == "team";
    let secs = decision.rejected_window_secs;
    let per_min = matches!(secs, Some(60) | None);
    // Default to Counts when peek_only didn't populate rejected_kind (legacy
    // callers / defensive). Counts is the RPM dimension — the historical
    // default before TPM/cost were added — so old paths keep their old message.
    let kind = decision.rejected_kind.unwrap_or(LimitDimension::Counts);

    // ── Per-axis label components ──
    // kind → ("RPM"/"TPM"/"cost", unit suffix for /min and per-Ns)
    let (kind_word, kind_unit_min, kind_unit_window) = match kind {
        LimitDimension::Counts => ("RPM", "req/min", "requests"),
        LimitDimension::Tokens => ("TPM", "tokens/min", "tokens"),
        LimitDimension::Costs => ("cost", "/min", "cost"),
    };
    // limit display: cost uses micros_to_decimal for human-readable $.
    let limit_display = match kind {
        LimitDimension::Costs => format!("${}", boom_limiter::micros_to_decimal(decision.limit)),
        _ => decision.limit.to_string(),
    };

    // ── limit_type + message ──
    let (limit_type, message) = if per_min {
        // Per-minute window (60s or legacy None).
        match (is_team, plan_name) {
            (true, Some(pn)) => match kind {
                LimitDimension::Counts => (
                    "team_rpm_limit",
                    format!(
                        "Team '{}' RPM limit exceeded. Plan: {}, Limit: {}/min",
                        scope_id, pn, decision.limit
                    ),
                ),
                LimitDimension::Tokens => (
                    "team_tpm_limit",
                    format!(
                        "Team '{}' TPM limit exceeded. Plan: {}, Limit: {} tokens/min",
                        scope_id, pn, decision.limit
                    ),
                ),
                LimitDimension::Costs => (
                    "team_cost_limit",
                    format!(
                        "Team '{}' cost limit exceeded. Plan: {}, Limit: ${}/min",
                        scope_id,
                        pn,
                        boom_limiter::micros_to_decimal(decision.limit)
                    ),
                ),
            },
            (false, Some(pn)) => match kind {
                LimitDimension::Counts => (
                    "plan_rpm_limit",
                    format!(
                        "Plan '{}' RPM limit exceeded. Limit: {}/min",
                        pn, decision.limit
                    ),
                ),
                LimitDimension::Tokens => (
                    "plan_tpm_limit",
                    format!(
                        "Plan '{}' TPM limit exceeded. Limit: {} tokens/min",
                        pn, decision.limit
                    ),
                ),
                LimitDimension::Costs => (
                    "plan_cost_limit",
                    format!(
                        "Plan '{}' cost limit exceeded. Limit: ${}/min",
                        pn,
                        boom_limiter::micros_to_decimal(decision.limit)
                    ),
                ),
            },
            (true, None) => match kind {
                LimitDimension::Counts => (
                    "team_rpm_limit",
                    format!(
                        "Team '{}' RPM limit exceeded. Limit: {}/min",
                        scope_id, decision.limit
                    ),
                ),
                LimitDimension::Tokens => (
                    "team_tpm_limit",
                    format!(
                        "Team '{}' TPM limit exceeded. Limit: {} tokens/min",
                        scope_id, decision.limit
                    ),
                ),
                LimitDimension::Costs => (
                    "team_cost_limit",
                    format!(
                        "Team '{}' cost limit exceeded. Limit: ${}/min",
                        scope_id,
                        boom_limiter::micros_to_decimal(decision.limit)
                    ),
                ),
            },
            (false, None) => match kind {
                LimitDimension::Counts => (
                    "rpm_limit",
                    format!(
                        "RPM limit exceeded. Model: {}, Limit: {}/min",
                        requested_model, decision.limit
                    ),
                ),
                LimitDimension::Tokens => (
                    "tpm_limit",
                    format!(
                        "TPM limit exceeded. Model: {}, Limit: {} tokens/min",
                        requested_model, decision.limit
                    ),
                ),
                LimitDimension::Costs => (
                    "cost_limit",
                    format!(
                        "Cost limit exceeded. Model: {}, Limit: ${}/min",
                        requested_model,
                        boom_limiter::micros_to_decimal(decision.limit)
                    ),
                ),
            },
        }
    } else {
        // Custom window (not 60s, not None).
        let s = secs.unwrap_or(60);
        match (is_team, plan_name) {
            (true, Some(pn)) => (
                "team_window_limit",
                format!(
                    "Team '{}' window {} limit exceeded. Plan: {}, Limit: {} {} per {}s",
                    scope_id, kind_word, pn, limit_display, kind_unit_window, s
                ),
            ),
            (false, Some(pn)) => (
                "plan_window_limit",
                format!(
                    "Plan '{}' window {} limit exceeded. Limit: {} {} per {}s",
                    pn, kind_word, limit_display, kind_unit_window, s
                ),
            ),
            (true, None) => (
                "team_window_limit",
                format!(
                    "Team '{}' window {} limit exceeded. Limit: {} {} per {}s",
                    scope_id, kind_word, limit_display, kind_unit_window, s
                ),
            ),
            (false, None) => (
                "window_limit",
                format!(
                    "Window {} limit exceeded. Model: {}, Limit: {} {} per {}s",
                    kind_word, requested_model, limit_display, kind_unit_window, s
                ),
            ),
        }
    };

    // Suppress unused warning when kind_word isn't read in per-min path.
    let _ = (kind_word, kind_unit_min);

    GatewayError::RateLimitExceeded {
        retry_after_secs: decision.retry_after_secs,
        message,
        limit_type,
        scope: Some(scope_label),
        scope_id: Some(scope_id.to_string()),
        plan_name: plan_name.map(|s| s.to_string()),
    }
}

/// Check plan-based limits (peek-only, no counters incremented) if a plan is
/// assigned, otherwise fall back to default per-model rate limits.
///
/// Double-layer check:
/// 1. Team layer (if key has team_id and team has a plan assigned)
/// 2. Key layer (with default_plan fallback)
///
/// Each layer peeks ALL three window dimensions (counts / tokens / costs)
/// via a single `limiter.peek_only` call; cumulative total_token / total_cost
/// are peeked separately.
///
/// Reject if EITHER layer exceeds ANY configured limit. Team layer first
/// (outer box). Returns a `PlanCharge` driving the subsequent commit + settle.
async fn check_plan_limits(
    state: &AppState,
    plan_store: &Arc<PlanStore>,
    limiter: &Arc<boom_limiter::SlidingWindowLimiter>,
    key_hash: &str,
    team_id: Option<&str>,
    requested_model: &str,
    resolved_model: &str,
    rpm_limit: Option<u64>,
    tpm_limit: Option<u64>,
    max_budget: Option<f64>,
    budget_period_secs: Option<u64>,
    // Key's own in-flight cap (`boom_verification_token.max_parallel_requests`).
    // Enforced in both the plan-based and legacy paths; the stricter of this
    // and the plan's `concurrency_limit` wins.
    max_parallel_requests: Option<u32>,
    window_limits: &[boom_core::types::WindowLimit],
    weight: u64,
) -> Result<PlanCharge, GatewayError> {
    // ── Resolve key plan with 3-state semantics ──
    //   None              → key never configured: follow default_plan
    //   Some(None)        → user explicitly chose "no plan": NO default fallback
    //   Some(Some(name))  → user explicitly assigned plan `name`
    let key_plan: Option<RateLimitPlan> = plan_store.resolve_effective_key_plan(key_hash);

    // ── Resolve team plan (if team_id is set) ──
    let team_plan: Option<RateLimitPlan> =
        team_id.and_then(|tid| plan_store.resolve_team_plan(tid));

    // If neither key nor team has a plan → fall back to legacy per-model RPM/TPM limits.
    // window_limits came from the global rate_limit config; rpm_limit/tpm_limit
    // are per-key (already merged with global defaults at the call site).
    if key_plan.is_none() && team_plan.is_none() {
        let key_scope = QuotaScope::Key {
            key_hash: key_hash.to_string(),
        };

        // ── Per-key max_budget (legacy spend cap) ──
        // Fallback-only, like rpm/tpm: a key's own limits apply only when no
        // plan (key or team) governs the request, so we never stack a second
        // cost cap on top of a plan's total_cost_limit/cost windows.
        //
        // The token row's `spend` column is never updated per request, so the
        // auth-time `is_budget_exceeded()` check never trips; enforce against
        // the live cumulative counter instead — the same counter the dashboard
        // shows as `spend`. A zero budget follows the same "0 = no limit"
        // convention as rpm/tpm, and a `budget_duration` scopes the counter to
        // the current period so the cap resets on its own.
        if let Some(budget) = max_budget {
            if budget.is_finite() && budget > 0.0 {
                let budget_micros = (budget * 1_000_000.0).round() as i64;
                let spent_micros = match budget_period_secs.filter(|secs| *secs > 0) {
                    Some(period_secs) => {
                        limiter.peek_budget_period_cost_micros(&key_scope, period_secs)
                    }
                    None => limiter.peek_cumulative(&key_scope, CumulativeKind::TotalCost),
                } as i64;
                if spent_micros >= budget_micros {
                    return Err(GatewayError::BudgetExceeded);
                }
            }
        }

        let mut legacy_windows: Vec<boom_core::types::WindowLimit> = window_limits.to_vec();
        fold_rpm_tpm_into_60s(&mut legacy_windows, rpm_limit, tpm_limit);

        let rl_key = RateLimitKey {
            key_hash: key_hash.to_string(),
            model: requested_model.to_string(),
        };
        let decision = limiter.peek_only(&rl_key, &legacy_windows, weight).await;
        if !decision.allowed {
            return Err(map_decision_to_err(
                &decision,
                "key",
                key_hash,
                requested_model,
                None,
            ));
        }

        let cost_rate = state.deployment_store.get_cost_rate(resolved_model);
        // No plan → the only per-key in-flight cap is the litellm-compatible
        // `max_parallel_requests` column. Without this guard the field is
        // silently ignored and concurrent requests all slip through.
        let key_max_parallel = max_parallel_requests.filter(|v| *v > 0);
        let key_concurrency_guard = key_max_parallel
            .map(|limit| {
                plan_store.try_acquire(key_hash, limit).ok_or_else(|| {
                    GatewayError::ConcurrencyExceeded {
                        limit,
                        message: format!("Concurrency limit exceeded. Limit: {}", limit),
                    }
                })
            })
            .transpose()?;
        let concurrency_display = plan_store.get_concurrency(key_hash);
        return Ok(PlanCharge {
            limiter: limiter.clone(),
            key: rl_key,
            window_limits: legacy_windows,
            weight,
            concurrency_guard: key_concurrency_guard,
            team_concurrency_guard: None,
            team_key: None,
            team_window_limits: None,
            key_scope,
            team_scope: None,
            cost_rate,
            plan_name: None,
            team_plan_name: None,
            rpm_limit_display: decision.limit,
            concurrency_display,
            concurrency_limit_display: key_max_parallel,
            peek_remaining: decision.remaining,
            committed: false,
            settled: false,
        });
    } else if let Some(budget) = max_budget.filter(|b| b.is_finite() && *b > 0.0) {
        // Fallback-only policy means a plan-governed key's own budget is
        // dead config — surface it instead of leaving the admin wondering
        // why the cap never trips (write-time rejection covers new keys;
        // this catches pre-existing rows and team/default-plan changes).
        tracing::warn!(
            key_hash_prefix = %key_hash.get(..8.min(key_hash.len())).unwrap_or(""),
            max_budget = budget,
            "per-key max_budget ignored: a plan governs this key (fallback-only policy);              move the cap into the plan's cost limits or clear the plan assignment"
        );
    }

    // ── Plan-based path: team layer first, then key layer ──
    let key_plan_ref = key_plan.as_ref();
    let team_plan_ref = team_plan.as_ref();

    // 1a. Team concurrency guard
    let team_concurrency_guard = if let (Some(tp), Some(tid)) = (team_plan_ref, team_id) {
        let (tc_limit, _, _) = tp.effective_limits();
        if let Some(limit) = tc_limit {
            Some(plan_store.try_acquire_team(tid, limit).ok_or_else(|| {
                GatewayError::ConcurrencyExceeded {
                    limit,
                    message: format!(
                        "Team concurrency limit exceeded. Team: {}, Plan: {}, Limit: {}",
                        tid, tp.name, limit
                    ),
                }
            })?)
        } else {
            None
        }
    } else {
        None
    };

    // Helper: drop team guard early on error.
    macro_rules! fail_team {
        ($e:expr) => {{
            drop(team_concurrency_guard);
            return Err($e);
        }};
    }

    // 1b. Team window peek (all three dimensions) + cumulative peeks.
    let team_plan_name = team_plan_ref.map(|p| p.name.clone());
    let mut team_commit_key: Option<RateLimitKey> = None;
    let mut team_commit_windows: Option<Vec<boom_core::types::WindowLimit>> = None;
    let mut team_scope_capture: Option<QuotaScope> = None;
    if let (Some(tp), Some(tid)) = (team_plan_ref, team_id) {
        let (_, team_windows, team_stale) = tp.effective_limits();
        let team_rl_key = RateLimitKey {
            key_hash: format!("__team__{}", tid),
            model: "__plan__".to_string(),
        };
        if !team_stale.is_empty() {
            limiter.clear_windows(&team_rl_key, &team_stale);
        }

        let team_decision = limiter.peek_only(&team_rl_key, &team_windows, weight).await;
        if !team_decision.allowed {
            fail_team!(map_decision_to_err(
                &team_decision,
                "team",
                tid,
                requested_model,
                Some(&tp.name),
            ));
        }

        // Cumulative checks.
        let team_scope = QuotaScope::Team {
            team_id: tid.to_string(),
        };
        if let Some(limit) = tp.total_token_limit {
            if let Some(e) = peek_total_token_limit(
                limiter,
                &team_scope,
                limit,
                "team",
                tid,
                Some(&tp.name),
                "team_total_token",
            ) {
                fail_team!(e);
            }
        }
        if let Some(limit) = tp.total_cost_limit {
            if let Some(e) = peek_total_cost_limit(
                limiter,
                &team_scope,
                limit,
                "team",
                tid,
                Some(&tp.name),
                "team_total_cost",
            ) {
                fail_team!(e);
            }
        }

        team_commit_key = Some(team_rl_key);
        team_commit_windows = Some(team_windows);
        team_scope_capture = Some(team_scope);
    }

    // 2a. Key concurrency guard. In the plan path the plan governs: the key's
    // own litellm-compatible `max_parallel_requests` column is only a fallback
    // for the no-plan path, so it is deliberately ignored once a plan (key or
    // team) applies. The counter is still keyed by `key_hash` so the
    // dashboard's in-flight gauge stays accurate.
    let (plan_concurrency_limit, plan_window_limits, stale_limits) = match key_plan_ref {
        Some(p) => p.effective_limits(),
        None => (None, Vec::new(), Vec::new()),
    };
    let plan_name = key_plan_ref.map(|p| p.name.clone());

    let key_concurrency_guard = if let Some(limit) = plan_concurrency_limit {
        Some(plan_store.try_acquire(key_hash, limit).ok_or_else(|| {
            let msg = match &plan_name {
                Some(pn) => format!("Concurrency limit exceeded. Plan: {}, Limit: {}", pn, limit),
                None => format!("Concurrency limit exceeded. Limit: {}", limit),
            };
            GatewayError::ConcurrencyExceeded {
                limit,
                message: msg,
            }
        })?)
    } else {
        None
    };

    macro_rules! fail_key {
        ($e:expr) => {{
            drop(key_concurrency_guard);
            drop(team_concurrency_guard);
            return Err($e);
        }};
    }

    // 2b. Key window peek + cumulative peeks
    let key_rl_key = RateLimitKey {
        key_hash: key_hash.to_string(),
        model: "__plan__".to_string(),
    };
    if !stale_limits.is_empty() {
        limiter.clear_windows(&key_rl_key, &stale_limits);
    }

    let key_scope = QuotaScope::Key {
        key_hash: key_hash.to_string(),
    };

    // When key_plan is set, peek against the plan windows. Otherwise (team-only
    // path), use the legacy per-model fallback so the key still has its own
    // counts dimension guarding RPM.
    let key_decision = if let Some(kp) = key_plan_ref {
        let d = limiter
            .peek_only(&key_rl_key, &plan_window_limits, weight)
            .await;
        if !d.allowed {
            fail_key!(map_decision_to_err(
                &d,
                "key",
                key_hash,
                requested_model,
                Some(&kp.name),
            ));
        }
        // Cumulative checks for the key plan.
        if let Some(limit) = kp.total_token_limit {
            if let Some(e) = peek_total_token_limit(
                limiter,
                &key_scope,
                limit,
                "key",
                key_hash,
                Some(&kp.name),
                "key_total_token",
            ) {
                fail_key!(e);
            }
        }
        if let Some(limit) = kp.total_cost_limit {
            if let Some(e) = peek_total_cost_limit(
                limiter,
                &key_scope,
                limit,
                "key",
                key_hash,
                Some(&kp.name),
                "key_total_cost",
            ) {
                fail_key!(e);
            }
        }
        d
    } else {
        // Team-only path: build legacy windows for the key (rpm/tpm shorthand
        // + caller-supplied window_limits).
        let mut legacy_windows: Vec<boom_core::types::WindowLimit> = window_limits.to_vec();
        fold_rpm_tpm_into_60s(&mut legacy_windows, rpm_limit, tpm_limit);
        let fallback_key = RateLimitKey {
            key_hash: key_hash.to_string(),
            model: requested_model.to_string(),
        };
        let d = limiter
            .peek_only(&fallback_key, &legacy_windows, weight)
            .await;
        if !d.allowed {
            fail_key!(map_decision_to_err(
                &d,
                "key",
                key_hash,
                requested_model,
                None,
            ));
        }
        d
    };

    // ── All checks passed — assemble PlanCharge ──
    let cost_rate = state.deployment_store.get_cost_rate(resolved_model);
    let concurrency_display = plan_store.get_concurrency(key_hash);

    // Pick the right key + windows to commit/settle against. When key_plan is
    // set, use the plan windows; otherwise fall back to legacy per-model.
    let (commit_key, commit_windows) = if key_plan_ref.is_some() {
        (key_rl_key.clone(), plan_window_limits.clone())
    } else {
        (
            RateLimitKey {
                key_hash: key_hash.to_string(),
                model: requested_model.to_string(),
            },
            {
                let mut w = window_limits.to_vec();
                fold_rpm_tpm_into_60s(&mut w, rpm_limit, tpm_limit);
                w
            },
        )
    };

    Ok(PlanCharge {
        limiter: limiter.clone(),
        key: commit_key,
        window_limits: commit_windows,
        weight,
        concurrency_guard: key_concurrency_guard,
        team_concurrency_guard,
        team_key: team_commit_key,
        team_window_limits: team_commit_windows,
        key_scope,
        team_scope: team_scope_capture,
        cost_rate,
        plan_name,
        team_plan_name,
        rpm_limit_display: key_decision.limit,
        concurrency_display,
        concurrency_limit_display: plan_concurrency_limit,
        peek_remaining: key_decision.remaining,
        committed: false,
        settled: false,
    })
}

/// Rate-limit resolution shared by the WS transport wrappers below —
/// identical to the in-handler `check_plan_limits` call site (same plan
/// resolution, windows, weight, budget source), so a WS frame is judged by
/// exactly the same policy an HTTP request with the same key+model gets.
fn ws_rate_limit_inputs(
    state: &AppState,
    identity: &AuthIdentity,
    requested_model: &str,
) -> (
    Vec<boom_core::types::WindowLimit>,
    u64,
    String,
    Option<u64>,
    Option<u64>,
    Option<f64>,
    Option<u64>,
    Option<u32>,
) {
    let rate_limit_cfg = state.plan_store.fallback();
    let window_limits = effective_window_limits(&rate_limit_cfg.window_limits, &rate_limit_cfg);
    let weight = resolve_quota_weight(requested_model, state);
    let resolved_model_for_quota = resolve_model_name(requested_model, state);
    let (effective_rpm, effective_tpm) = effective_key_limits(identity, &rate_limit_cfg);
    (
        window_limits,
        weight,
        resolved_model_for_quota,
        effective_rpm,
        effective_tpm,
        identity.max_budget,
        identity.budget_period_secs,
        identity.max_parallel_requests,
    )
}

/// Peek-only rate-limit preflight for the WebSocket transport. Design
/// invariant §5.1: a rate-limited create holds NO capacity — the mux
/// admission (lane slot + byte budget) must not be occupied by a create
/// the plan layer is about to reject. This resolves the same check the
/// handler runs (peek-only by construction) and drops the charge without
/// committing: concurrency guards are released immediately, no counter
/// moves. The authoritative check+commit still runs inside
/// `routes::responses` for inference creates; a create that passes here
/// and races past the limit inside is the same window the HTTP path has
/// between peek and commit.
pub async fn responses_rate_preflight(
    state: &AppState,
    identity: &AuthIdentity,
    requested_model: &str,
) -> Result<(), GatewayError> {
    let (
        window_limits,
        weight,
        resolved_model_for_quota,
        rpm,
        tpm,
        budget,
        budget_period,
        max_parallel,
    ) = ws_rate_limit_inputs(state, identity, requested_model);
    let charge = check_plan_limits(
        state,
        &state.plan_store,
        &state.limiter,
        &identity.key_hash,
        identity.team_id.as_deref(),
        requested_model,
        &resolved_model_for_quota,
        rpm,
        tpm,
        budget,
        budget_period,
        max_parallel,
        &window_limits,
        weight,
    )
    .await?;
    drop(charge); // peek-only: guards released, nothing committed
    Ok(())
}

/// Rate-limit check + counts commit for `generate:false` WS creates. These
/// are served locally (no inference, no `routes::responses` pass), so the
/// counts-dimension commit an inference create gets inside the handler
/// must happen here — otherwise store-only creates are invisible to RPM
/// counters and budget enforcement (a free, unmetered write path). Tokens
/// and costs stay at zero: nothing was generated.
///
/// The concurrency guard acquired by `check_plan_limits` is dropped on
/// return — there is no upstream in-flight to hold it against.
pub async fn responses_charge_local(
    state: &AppState,
    identity: &AuthIdentity,
    requested_model: &str,
) -> Result<(), GatewayError> {
    let (
        window_limits,
        weight,
        resolved_model_for_quota,
        rpm,
        tpm,
        budget,
        budget_period,
        max_parallel,
    ) = ws_rate_limit_inputs(state, identity, requested_model);
    let mut charge = check_plan_limits(
        state,
        &state.plan_store,
        &state.limiter,
        &identity.key_hash,
        identity.team_id.as_deref(),
        requested_model,
        &resolved_model_for_quota,
        rpm,
        tpm,
        budget,
        budget_period,
        max_parallel,
        &window_limits,
        weight,
    )
    .await?;
    charge.commit();
    Ok(())
}

// ============================================================
// Helpers
// ============================================================

/// Print a concise one-line summary of an accepted request to the server console.
fn log_request_summary(
    request_id: &str,
    identity: &AuthIdentity,
    model: &str,
    input_chars: usize,
    is_stream: bool,
    api_path: &str,
    plan_charge: &PlanCharge,
) {
    let key_display = identity
        .key_alias
        .as_deref()
        .or(identity.key_name.as_deref())
        .or(identity.user_id.as_deref())
        .unwrap_or("-");
    let plan_display = plan_charge.plan_name.as_deref().unwrap_or("-");
    let concurrency_display = match plan_charge.concurrency_limit_display {
        Some(limit) => format!("{}/{}", plan_charge.concurrency_display, limit),
        None => "-".to_string(),
    };
    tracing::info!(
        "[{}] {} {} stream={} key={} plan={} rpm={}/{} input_chars={} concurrency={}",
        &request_id[..8],
        api_path,
        model,
        is_stream,
        key_display,
        plan_display,
        plan_charge.display_remaining(),
        plan_charge.rpm_limit_display,
        input_chars,
        concurrency_display,
    );
}

/// The OpenAI SSE terminator. The upstream `data: [DONE]` sentinel is
/// consumed by the provider parser (it can't be represented as a
/// `ChatStreamChunk`), so the gateway re-emits it here to stay spec-compliant
/// with strict OpenAI clients that wait for `[DONE]` before treating the
/// stream as complete.
fn done_sse_item() -> SseItem {
    SseItem {
        event: Event::default().data("[DONE]"),
        json_data: "[DONE]".to_string(),
        chat_chunk: None,
    }
}

fn sse_stream_from_chat_stream(
    stream: ChatStream,
    usage: UsageTracker,
    stream_meta: StreamMetaTracker,
) -> impl futures::Stream<Item = Result<SseItem, Infallible>> {
    let (tx, rx) = tokio::sync::mpsc::channel::<SseItem>(32);
    tokio::spawn(async move {
        let mut stream = std::pin::pin!(stream);
        loop {
            let result = tokio::select! {
                _ = tx.closed() => return,
                result = stream.next() => result,
            };
            let Some(result) = result else {
                let _ = tx.send(done_sse_item()).await;
                return;
            };
            match result {
                Ok(chunk) => {
                    note_stream_chunk_meta(&stream_meta, &chunk);
                    if let Some(ref u) = chunk.usage {
                        if let Ok(mut g) = usage.lock() {
                            g.note_chunk_usage(u);
                        }
                    }

                    let data = serde_json::to_string(&chunk).unwrap_or_default();
                    if tx
                        .send(SseItem {
                            event: Event::default().data(&data),
                            json_data: data,
                            chat_chunk: Some(chunk),
                        })
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
                Err(e) => {
                    note_stream_error(&stream_meta, e.error_type(), e.to_string());
                    tracing::error!("SSE stream error (OpenAI): {}", e);
                    let error_data =
                        serde_json::to_string(&openai_error_body(&e)).unwrap_or_default();
                    let _ = tx
                        .send(SseItem {
                            event: Event::default().data(&error_data),
                            json_data: error_data,
                            chat_chunk: None,
                        })
                        .await;
                    let _ = tx.send(done_sse_item()).await;
                    return;
                }
            }
        }
    });
    tokio_stream::wrappers::ReceiverStream::new(rx).map(Ok)
}

// ============================================================
// Anthropic Messages
// ============================================================

// See chat_completions_inner for the unused_assignments rationale (the
// non-stream rollback Retried arm's load-bearing fc_guard reassignment).
#[allow(unused_assignments)]
pub async fn messages(
    State(state): State<AppState>,
    mut auth: RequiredAuth,
    headers: axum::http::HeaderMap,
    ConnectInfo(remote_addr): ConnectInfo<std::net::SocketAddr>,
    CachedJson(mut req): CachedJson<AnthropicMessagesRequest>,
) -> Result<impl IntoResponse, AnthropicErrorReply> {
    let start = Instant::now();
    let request_id = new_request_id();
    let client_ip = extract_client_ip(&headers, Some(remote_addr));
    let inner = state.inner.load();
    let user_tags = extract_user_tags(&state.user_tag_store.get(), &headers);

    // pre_auth hook may have decided to rewrite the request's model (along
    // with the key). Apply before anthropic_request_to_openai so the
    // converted openai_req inherits the rewritten model — downstream
    // check_model_access / limiter / prompt log / trace all see new_model.
    if let Some(new_model) = auth.take_new_model() {
        req.model = new_model;
    }
    let identity = auth.identity();

    // Optional body rewrite: strip Claude Code's attribution block from the
    // system prompt. Done before anthropic_request_to_openai so that both the
    // converted openai_req and the prompt-log capture below see the cleaned
    // body in one shot.
    if inner.config.router_settings.strip_claude_code_attribution
        && crate::rewrite::strip_cc_attribution_anthropic(&mut req)
    {
        tracing::debug!(
            request_id = %request_id,
            "stripped claude code attribution block from anthropic system prompt"
        );
    }

    let mut openai_req = anthropic_request_to_openai(&req);
    let model = openai_req.model.clone();
    let is_stream = openai_req.stream.unwrap_or(false);

    tracing::info!(request_id = %request_id, model = %model, stream = is_stream, "messages request started");

    // Shared edge prep (blocklist + prompt-log capture) — dedup'd with the
    // responses handler; field-level changes land in prepare_edge_request.
    let prep = prepare_edge_request(
        &state,
        identity,
        &headers,
        &req,
        &model,
        "/v1/messages",
        is_stream,
        &request_id,
        &client_ip,
        user_tags.clone(),
        start,
    )
    .map_err(|e| AnthropicErrorReply(e, is_stream))?;
    let prompt_log_should = prep.prompt_log_should;
    let prompt_log_raw_capture = prep.raw_capture;
    let prompt_log_pl_raw_capture = prep.pl_raw_capture;
    let prompt_log_req_body = prep.req_body;
    let shared_req_body = prep.body;
    let prompt_log_sender = prep.sender;
    let prompt_log_rid = prep.rid;
    let prompt_log_model = prep.model;
    let prompt_log_headers = prep.headers;
    let prompt_log_trace_id = prep.trace_id;

    // Trace channel: parse W3C context, run filter, open a TraceGuard if the
    // request qualifies. See the chat_completions path for the long-form
    // explanation — both handlers share the same logic.
    let trace_cfg = inner.config.trace.clone().unwrap_or_default();
    let w3c_ctx: Option<W3cContext> = headers
        .get("traceparent")
        .and_then(|v| v.to_str().ok())
        .and_then(parse_traceparent);
    let should_trace = trace_export_eligible(&trace_cfg, w3c_ctx.as_ref());
    // Guard is created unconditionally (metrics need full coverage); a
    // synthetic W3C context stands in when the client sent no traceparent.
    // `should_trace` gates OTLP trace export only — the export switch
    // decides whether a synthetic root is eligible — not metrics.
    let synthetic_w3c = boom_trace::synthetic_context(&request_id);
    let mut trace_guard = TraceGuard::start(
        state.trace.clone(),
        request_id.clone(),
        w3c_ctx.as_ref().unwrap_or(&synthetic_w3c),
        model.clone(),
        "/v1/messages".to_string(),
        is_stream,
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0) as u64,
        should_trace,
    );
    // Span body capture uses the shared prep body — independent of the prompt
    // log being enabled for this key.
    if let (Some(g), Some(body)) = (trace_guard.as_ref(), shared_req_body.as_ref()) {
        if trace_cfg.capture_body {
            g.set_llm_request(
                body.clone(),
                trace_cfg.max_body_bytes,
                trace_cfg.capture_tool_details,
            );
        }
    }

    // 1. Model access check (deployment-aware, alias-aware).
    check_model_access(identity, &openai_req.model, &state.router).map_err(|e| {
        mark_trace_error(&mut trace_guard, &e);
        log_error(
            &state,
            identity,
            &model,
            "/v1/messages",
            is_stream,
            start,
            &e,
            Some(request_id.clone()),
            None,
            None,
            Some(client_ip.clone()),
            user_tags.clone(),
        );
        AnthropicErrorReply(e, is_stream)
    })?;

    // 1b. Resolve the request model through alias mapping.
    let resolved_model = state.router.resolve_model_name(&openai_req.model);

    // 2. Plan-based or default rate limiting.
    let rate_limit_cfg = state.plan_store.fallback();
    let window_limits = effective_window_limits(&rate_limit_cfg.window_limits, &rate_limit_cfg);
    let weight = resolve_quota_weight(&openai_req.model, &state);
    let resolved_model_for_quota = resolve_model_name(&openai_req.model, &state);

    let (effective_rpm, effective_tpm) = effective_key_limits(identity, &rate_limit_cfg);

    let mut plan_charge = check_plan_limits(
        &state,
        &state.plan_store,
        &state.limiter,
        &identity.key_hash,
        identity.team_id.as_deref(),
        &openai_req.model,
        &resolved_model_for_quota,
        effective_rpm,
        effective_tpm,
        identity.max_budget,
        identity.budget_period_secs,
        identity.max_parallel_requests,
        &window_limits,
        weight,
    )
    .await
    .map_err(|e| {
        mark_trace_error(&mut trace_guard, &e);
        log_error(
            &state,
            identity,
            &model,
            "/v1/messages",
            is_stream,
            start,
            &e,
            Some(request_id.clone()),
            None,
            None,
            Some(client_ip.clone()),
            user_tags.clone(),
        );
        AnthropicErrorReply(e, is_stream)
    })?;

    let input_chars: usize = req
        .messages
        .iter()
        .map(|m| match &m.content {
            boom_core::types::AnthropicContent::Text(t) => t.len(),
            boom_core::types::AnthropicContent::Blocks(blocks) => blocks
                .iter()
                .map(|b| match b {
                    boom_core::types::AnthropicContentBlock::Text { text, .. } => text.len(),
                    _ => 0,
                })
                .sum(),
        })
        .sum();
    log_request_summary(
        &request_id,
        identity,
        &model,
        input_chars,
        is_stream,
        "/v1/messages",
        &plan_charge,
    );

    // 3. Route (kvc-aware or default). All kvc business logic is inside
    //    kvc_orchestrator — the handler just gets a RouteResult or None.
    //    Resolve real candidates here (mirrors the OpenAI path): route() needs
    //    them for select_with_candidates — passing empty makes it return None
    //    before the trie query, which would degrade every /v1/messages request
    //    to key_affinity and never request a full KV report.
    let candidates = state.router.candidates_for(&resolved_model);
    // Rollback targets fetched BEFORE route(): the single-candidate prefix-
    // card fast path (kvc.rs) needs to know whether a stage2 retry could
    // ever read the card (2026-12-16 CPU regression fix — no target =>
    // skip prefix serialisation/hashing/learning entirely).
    let rb_targets_all = state.deployment_store.rollback_targets_of(&resolved_model);
    let route_start = Instant::now();
    let kvc_route = state
        .kvc_orchestrator
        .route(
            &inner.config,
            &resolved_model,
            &identity.key_hash,
            input_chars as u64,
            &openai_req,
            candidates.as_deref().unwrap_or(&[]),
            !rb_targets_all.is_empty(),
        )
        .await;

    // inflight_model / kv_hit_blocks / kv_input_blocks rebind to the
    // SERVING hop on a successful retry (Fix A + Fix B, 2026-12-14).
    let (
        provider,
        deployment_id,
        mut inflight_model,
        schedule_policy,
        mut kv_hit_blocks,
        mut kv_input_blocks,
        trie_blocks,
        trie_max_blocks,
        request_bytes,
        prepared,
    ) = match kvc_route {
        Some(r) => (
            r.provider,
            r.deployment_id,
            r.inflight_model.unwrap_or_default(),
            r.schedule_policy,
            r.kv_hit_blocks,
            r.kv_input_blocks,
            r.trie_blocks,
            r.trie_max_blocks,
            r.request_bytes,
            r.prepared,
        ),
        None => {
            // kvc disabled / no match — fallback to default routing
            let selection = state
                .router
                .select_provider_with_prefix(
                    &resolved_model,
                    Some(&identity.key_hash),
                    input_chars as u64,
                    &PreparedPrefix::default(),
                )
                .ok_or_else(|| {
                    let e = GatewayError::ModelNotFound(resolved_model.clone());
                    mark_trace_error(&mut trace_guard, &e);
                    log_error(
                        &state,
                        identity,
                        &model,
                        "/v1/messages",
                        is_stream,
                        start,
                        &e,
                        Some(request_id.clone()),
                        None,
                        None,
                        Some(client_ip.clone()),
                        user_tags.clone(),
                    );
                    AnthropicErrorReply(e, is_stream)
                })?;
            let did = selection.provider.deployment_id().map(|s| s.to_string());
            let im = state.router.resolve_model_name(&resolved_model);
            // Policy label via the shared helper (HEAD's c0db6e55 and the
            // upstream PR131 inline mapping are the same fix — keep the
            // helper; kvc_aware normalizes to "kvc"). Empty prepared card:
            // the kvc orchestrator fills it when it computes a prefix.
            (
                selection.provider,
                did,
                im,
                Some(routing_policy_label(&state.router)),
                None,
                None,
                None,
                None,
                None,
                PreparedPrefix::default(),
            )
        }
    };
    let routing_ms = route_start.elapsed().as_millis() as u64;

    // 3.5. Flow control — the acquire moved INTO dispatch::attempt.
    let is_vip = is_vip_key(&identity.metadata);
    let mut queue_wait_ms: Option<i32> = None;

    // Stamp trace attributes (request.id, time_in_queue, user.id). Mirror
    // of the chat_completions path.
    if let Some(g) = trace_guard.as_ref() {
        use boom_core::trace::SpanAttributeValue;
        g.set_attribute(
            "boom-gateway.request.id",
            SpanAttributeValue::String(request_id.clone()),
        );
        stamp_provider_attribution(
            g,
            provider.provider_type(),
            deployment_id.as_deref(),
            &inflight_model,
        );
        g.set_routing_duration_ms(routing_ms);
        // time_in_queue is stamped after attempt() returns — the acquire
        // lives inside the unified entry (post-outcome block below).
        if let Some(w3c) = w3c_ctx.as_ref() {
            if let Some(uid) = w3c.tracestate_value("opencode_user_id") {
                g.set_attribute("boom-gateway.user.id", SpanAttributeValue::String(uid));
            }
        }
        // gen_ai.request.* from the original Anthropic wire request (top_k
        // only exists in this protocol's `extra`). issue #57.
        stamp_gen_ai_request_params(
            g,
            req.max_tokens,
            req.temperature,
            req.top_p,
            top_k_from_extra(&req.extra),
        );
    }

    // Attach gateway-internal headers (e.g. X-Gateway-Priority), the
    // deployment's custom headers, plus the client-whitelisted headers.
    // Compose priority: gateway-injected > deployment custom > client
    // whitelist. `/v1/messages` path.
    openai_req.gateway_headers = compose_gateway_headers(
        &headers,
        &inner.config.router_settings.forward_client_headers,
        provider.custom_headers(),
        is_vip,
        inner.config.router_settings.enable_priority_header,
        "/v1/messages",
        provider.client_type_header(),
    );
    // Inject child traceparent — see chat_completions path for the long-form
    // explanation of the valid-context / propagate_only / synthetic branching.
    if let Some(w3c) = w3c_ctx.as_ref() {
        if let Some(g) = trace_guard.as_ref() {
            let (child_tp, child_ts) = upstream_child_trace_context(w3c, g.child_parent_span_id());
            insert_header_ci(&mut openai_req.gateway_headers, "traceparent", child_tp);
            if let Some(ts) = child_ts {
                insert_header_ci(&mut openai_req.gateway_headers, "tracestate", ts);
            }
        } else if trace_cfg.propagate_only {
            if let Some(raw) = headers.get("traceparent").and_then(|v| v.to_str().ok()) {
                insert_header_ci(
                    &mut openai_req.gateway_headers,
                    "traceparent",
                    raw.to_string(),
                );
            }
            if let Some(raw) = headers.get("tracestate").and_then(|v| v.to_str().ok()) {
                insert_header_ci(
                    &mut openai_req.gateway_headers,
                    "tracestate",
                    raw.to_string(),
                );
            }
        }
    } else if should_trace {
        if let Some(g) = trace_guard.as_ref() {
            let (child_tp, _) =
                upstream_child_trace_context(&synthetic_w3c, g.child_parent_span_id());
            insert_header_ci(&mut openai_req.gateway_headers, "traceparent", child_tp);
        }
    }

    // Capture request body for debug recording if debug mode is enabled.
    let debug_req_body = if state.debug_store.is_enabled() {
        serde_json::to_string(&req).ok()
    } else {
        None
    };

    // Hand the raw capture channel to the provider (taken out at its send
    // site; never serialized).
    openai_req.raw_capture = prompt_log_raw_capture.clone();

    // 4. Route to provider — the dispatch::attempt unified entry (see
    // the chat handler for the full contract; boom-rollback is a pure
    // decision library, health is reported per-hop inside the entry).
    let rb_patterns = inner.config.router_settings.rollback.effective_patterns();
    let rb_capable = boom_rollback::chain_capable(
        candidates.as_deref().unwrap_or(&[]).len(),
        !rb_targets_all.is_empty(),
    );
    let rb_perm_gate = rb_permission_gate(&state, identity, &resolved_model);
    let dispatch_args = crate::dispatch::AttemptArgs {
        state: &state,
        first: boom_rollback::Hop {
            provider: provider.clone(),
            deployment_id: deployment_id.clone(),
            model: resolved_model.clone(),
            stage: boom_rollback::FallbackStage::Same,
        },
        first_kv_hit_blocks: kv_hit_blocks.unwrap_or_default() as u64,
        first_kv_input_blocks: kv_input_blocks.unwrap_or_default() as u64,
        candidates: candidates.as_deref().unwrap_or(&[]),
        patterns: &rb_patterns,
        target_models: &rb_targets_all,
        perm_gate: Some(&rb_perm_gate),
        prepared: &prepared,
        fc_timeout: std::time::Duration::from_secs(
            inner
                .config
                .router_settings
                .flow_control_queue_timeout_secs(),
        ),
        is_vip,
        key_alias: identity.key_alias.clone(),
        key_hash: Some(identity.key_hash.clone()),
        input_chars: input_chars as u64,
        call: if is_stream {
            crate::dispatch::call_stream
        } else {
            crate::dispatch::call_chat
        },
        req: &openai_req,
        call_ctx: None,
        on_upstream_start: Some(std::sync::Arc::new({
            // nit #8: stamp AFTER the FC acquire (inside dispatch), so
            // upstream duration excludes the queue wait. Direct registry
            // call (TraceGuard is not Clone; the registry IS shared).
            let trace = state.trace.clone();
            let rid = request_id.clone();
            move || {
                trace.note_upstream_started(
                    &rid,
                    chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0) as u64,
                );
            }
        })),
    };
    // Identity locals, rebound to the SERVING hop on a successful retry.
    let mut provider = provider;
    let mut deployment_id = deployment_id;
    let mut fc_guard: Option<boom_flowcontrol::FlowControlGuard> = None;
    let mut schedule_policy = schedule_policy;
    let mut rollback_from: Option<String> = None;
    let mut rollback_stage: Option<boom_rollback::FallbackStage> = None;
    let mut rollback_hops: Vec<crate::dispatch::ExecutedHop> = Vec::new();
    // ORIGIN (first-attempt) error text — prompt-log rollback evidence.
    let mut rollback_first_error: Option<String> = None;
    let mut rollback_serving_model: String = resolved_model.clone();
    // Err terminal — PURE reporting (no rollback/health semantics: every
    // failed hop was already reported inside attempt()).
    macro_rules! rb_terminal {
        ($err:expr, $stream:expr) => {{
            // Finalize FIRST so the audit row records the client-visible status.
            let rb_final = boom_rollback::finalize_error(
                $err.error,
                rb_patterns,
                Some(&state.rollback_stats),
                Some(&resolved_model),
                deployment_id.as_deref(),
                !rb_capable,
            );
            crate::request_log::log_error_with_policy(
                &state,
                &identity,
                &model,
                "/v1/messages",
                $stream,
                start,
                &rb_final,
                Some(request_id.clone()),
                deployment_id.clone(),
                debug_req_body.clone(),
                Some(client_ip.clone()),
                user_tags.clone(),
                schedule_policy.clone(),
            );
            write_prompt_log_error(
                &state,
                prompt_log_should,
                prompt_log_req_body.as_ref(),
                prompt_log_trace_id.clone(),
                &request_id,
                &identity,
                &model,
                "/v1/messages",
                $stream,
                &client_ip,
                prompt_log_headers.as_ref(),
                &rb_final,
                prompt_log_raw_capture.as_ref(),
                prompt_log_pl_raw_capture.as_ref(),
                // Rollback evidence for the debug channel: first failure
                // + per-hop errors from the dispatch outcome.
                rollback_prompt_log_json($err.first_error.as_deref(), &$err.hops),
                start,
                trace_guard.as_mut(),
            );
            // plan_charge drops here without commit — no quota consumed.
            return Err(AnthropicErrorReply(rb_final, $stream));
        }};
    }
    if is_stream {
        // note_upstream_start fires inside dispatch (post-FC-acquire).
        let outcome = crate::dispatch::attempt(&dispatch_args).await;
        let ok = match outcome {
            Ok(ok) => ok,
            Err(err) => {
                queue_wait_ms = err.queue_wait_ms.map(|v| v.min(i32::MAX as u32) as i32);
                // Error-row attribution (review nit #7): bind the LAST
                // failed hop's deployment — the old rb_rebind! rebound
                // identity before the terminal logged, so the row pointed
                // at the hop that produced the final error. hops[0] is the
                // deepest executed hop here (timeline is ordered).
                deployment_id = err.hops.last().and_then(|h| h.to.clone()).or(deployment_id);
                rb_terminal!(err, true)
            }
        };
        let stream = match ok.value.0.downcast::<boom_core::types::ChatStream>() {
            Ok(boxed) => *boxed,
            Err(_) => unreachable!("stream flavor boxes a ChatStream"),
        };
        provider = ok.provider;
        deployment_id = ok.deployment_id;
        fc_guard = ok.fc_guard;
        rollback_from = ok.hops.first().and_then(|h| h.from.clone());
        rollback_stage = if ok.retried { Some(ok.stage) } else { None };
        rollback_hops = ok.hops;
        rollback_first_error = ok.first_error;
        rollback_serving_model = ok.serving_model.clone();
        // Fix A: model_name / inflight / request-rate follow the SERVING model.
        inflight_model = ok.serving_model.clone();
        kv_hit_blocks = Some(ok.kv_hit_blocks as i64);
        kv_input_blocks = Some(ok.kv_input_blocks as i64);
        queue_wait_ms = ok.queue_wait_ms.map(|v| v.min(i32::MAX as u32) as i32);
        if let Some(g) = trace_guard.as_ref() {
            use boom_core::trace::SpanAttributeValue;
            if let Some(qw) = queue_wait_ms {
                g.set_attribute("boom-gateway.time_in_queue", SpanAttributeValue::Int(qw as i64));
                g.set_queue_wait_ms(qw as u64);
            }
        }
        drop(dispatch_args);
        // Provider accepted the request — commit the plan charge now.
        let _decision = plan_charge.commit();
        // reset_request_failure moved INTO attempt (Ok hop → reset).
        // Trie learning: admission success is the "it fits" proof — record
        // only on the Ok path (Err prefixes must never learn, design §7).
        // Learning gate (2026-12-16 CPU fix): a single-candidate source
        // pool's direct-success learning is never read (select short-
        // circuits at len==1) — only multi-candidate source pools, or a
        // retried request (stage2 rescue records in the serving/target
        // model's domain), warrant the trie insert. Skipping restores the
        // old zero-cost fast path for single-instance models.
        if ok.retried || candidates.as_deref().map(|c| c.len() > 1).unwrap_or(false) {
            state.kvc_orchestrator.record_success(
                &rollback_serving_model,
                provider.kv_worker_id(),
                prepared,
            );
        }
        // ── Rollback bookkeeping (design §6) — shared single copy. ──
        rb_success_bookkeeping(
            &state,
            identity,
            &resolved_model,
            deployment_id.as_deref(),
            &mut schedule_policy,
            &rollback_from,
            rollback_stage.as_ref(),
            &rollback_hops,
            rb_capable,
            kv_hit_blocks,
            trace_guard.as_ref(),
            &rollback_serving_model,
        );
        if let Some(g) = trace_guard.as_ref() {
            stamp_provider_attribution(
                g,
                provider.provider_type(),
                deployment_id.as_deref(),
                provider
                    .models()
                    .first()
                    .map_or(inflight_model.as_str(), String::as_str),
            );
        }
        let usage = UsageTracker::default();
        let stream_meta = StreamMetaTracker::default();
        let sse_stream = sse_stream_from_anthropic_chat_stream(
            stream,
            model.clone(),
            usage.clone(),
            stream_meta.clone(),
        );
        let inflight_guard = if let Some(ref did) = deployment_id {
            InFlightGuard::new_for_deployment(
                state.inflight.clone(),
                &inflight_model,
                did,
                input_chars as u64,
            )
        } else {
            InFlightGuard::new(state.inflight.clone(), &inflight_model, input_chars as u64)
        };
        let tracked = InFlightStream::new(sse_stream, inflight_guard);
        let flow_controlled = match fc_guard {
            Some(g) => FlowControlledStream::new(tracked, g),
            None => FlowControlledStream::passthrough(tracked),
        };
        let guarded = GuardedStream::new(flow_controlled, plan_charge.take_concurrency_guard());

        // Provider returned a stream — count as a successfully handled request.
        state.agent_stats.record("/v1/messages");
        if let Some(ref did) = deployment_id {
            state.request_rate.record(did, &inflight_model);
        }

        // Wrap with LoggedStream — log is written when stream finishes (Drop).
        // Sink id/model kept alive past the RequestLog move (see chat path).
        let trace_sink_rid = request_id.clone();
        let trace_sink_model = model.clone();
        let logged = LoggedStream::new(
            guarded,
            state.log_writer.clone(),
            RequestLog {
                request_id: Some(request_id),
                key_hash: identity.key_hash.clone(),
                key_name: identity.key_name.clone(),
                key_alias: identity.key_alias.clone(),
                team_id: identity.team_id.clone(),
                model,
                model_name: Some(inflight_model.clone()),
                api_path: "/v1/messages".to_string(),
                is_stream: true,
                status_code: 200,
                error_type: None,
                error_message: None,
                input_tokens: None,
                output_tokens: None,
                duration_ms: None, // filled by LoggedStream::drop
                ttft_ms: None,
                deployment_id,
                client_ip: Some(client_ip.clone()),
                cached_tokens: None,
                schedule_policy: schedule_policy.clone(),
                kv_hit_blocks,
                kv_input_blocks,
                trie_blocks,
                trie_max_blocks,
                request_tokens: request_bytes,
                queue_wait_ms,
                user_tags: user_tags.clone(),
            },
            start,
            usage,
            Some(state.agent_stats.clone()),
        )
        .with_plan_charge(plan_charge);
        // Move the trace guard into the stream wrapper (mirror of the
        // chat_completions path — see comment there for the rationale).
        let logged = match trace_guard.take() {
            Some(g) => logged.with_trace_guard(g),
            None => logged,
        };
        let logged = logged.with_stream_meta(stream_meta.clone());

        // Wrap with prompt log stream if enabled, then wrap in Sse.
        if let Some(sender) = prompt_log_sender {
            if let Some(req_body) = prompt_log_req_body {
                let prompt_entry = PromptLogEntry::new_request(
                    prompt_log_rid.as_deref().unwrap_or_default(),
                    prompt_log_trace_id.clone(),
                    &identity.key_hash,
                    identity.key_alias.as_deref(),
                    identity.team_alias.as_deref(),
                    prompt_log_model.as_deref().unwrap_or_default(),
                    "/v1/messages",
                    true,
                    req_body,
                    Some(client_ip.as_str()),
                    prompt_log_headers.clone(),
                );
                // Request-phase fires immediately. Stream wrapper's Drop
                // emits the Response-phase entry with assembled content.
                let _ = sender.try_send(prompt_entry.clone());
                let response_id_slot = new_streamed_response_id_slot();
                let mut prompt_logged = PromptLogStream::new(
                    logged,
                    sender,
                    prompt_entry,
                    sse_anthropic_extractor(response_id_slot.clone()),
                );
                // Rollback evidence rides the enricher hook (runs at Drop,
                // before the response entry ships) — computed HERE while
                // the outcome locals are alive. SINGLE ENRICHER SLOT:
                // with_entry_enricher OVERWRITES, so the rb injection is
                // merged into the unconditional stamp/raw-capture enricher
                // below — attaching it separately let the stamp call
                // overwrite it (2026-12-16 production bug: every streamed
                // rescued request lost its rollback node).
                let rb_arc = rollback_prompt_log_json(
                    rollback_first_error.as_deref(),
                    &rollback_hops,
                )
                .map(std::sync::Arc::new);
                prompt_logged =
                    prompt_logged.with_failure_sink(stream_failure_sink(stream_meta.clone()));
                // Trace llm_response for streams — see chat path comment.
                if trace_cfg.enabled && trace_cfg.capture_body {
                    let reg = state.trace.clone();
                    let maxb = trace_cfg.max_body_bytes;
                    prompt_logged = prompt_logged.with_response_sink(Arc::new(move |resp| {
                        reg.set_span_response_body(&trace_sink_rid, Arc::clone(resp), maxb);
                    }));
                }
                // Stamp the transcoded message id (msg_…) captured from
                // message_start over the request-uuid placeholder, then
                // inject the raw upstream exchange — after the inner stream
                // finished so all captured frames are visible.
                let stamp = stamp_streamed_response_id(response_id_slot);
                let raw_capture = prompt_log_pl_raw_capture.clone();
                prompt_logged = prompt_logged.with_entry_enricher(Arc::new(move |entry| {
                    stamp(entry);
                    if let Some(cap) = raw_capture.as_ref() {
                        entry.set_raw_exchange(cap.take_request_body(), cap.take_response_body());
                    }
                    // Rollback evidence — merged into this (the only) enricher
                    // slot; see the rb_arc comment above.
                    if let Some(rb) = rb_arc.as_ref() {
                        entry.set_rollback(std::sync::Arc::clone(rb));
                    }
                }));
                let response =
                    Sse::new(sse_item_to_event(prompt_logged)).keep_alive(KeepAlive::default());
                return Ok(response.into_response());
            }
        } else if trace_cfg.enabled && trace_cfg.capture_body {
            // Trace-only stream — see the chat path comment. Anthropic
            // extractor drives the assembly.
            let reg = state.trace.clone();
            let maxb = trace_cfg.max_body_bytes;
            let trace_logged = PromptLogStream::new_trace_only(
                logged,
                trace_sink_rid.clone(),
                trace_sink_model.clone(),
                sse_anthropic_extractor(new_streamed_response_id_slot()),
            )
            .with_response_sink(Arc::new(move |resp| {
                reg.set_span_response_body(&trace_sink_rid, Arc::clone(resp), maxb);
            }));
            let trace_logged =
                trace_logged.with_failure_sink(stream_failure_sink(stream_meta.clone()));
            let response =
                Sse::new(sse_item_to_event(trace_logged)).keep_alive(KeepAlive::default());
            return Ok(response.into_response());
        }
        let response = Sse::new(sse_item_to_event(logged)).keep_alive(KeepAlive::default());
        Ok(response.into_response())
    } else {
        let _inflight = if let Some(ref did) = deployment_id {
            InFlightGuard::new_for_deployment(
                state.inflight.clone(),
                &inflight_model,
                did,
                input_chars as u64,
            )
        } else {
            InFlightGuard::new(state.inflight.clone(), &inflight_model, input_chars as u64)
        };
        // note_upstream_start fires inside dispatch (post-FC-acquire).
        let outcome = crate::dispatch::attempt(&dispatch_args).await;
        let ok = match outcome {
            Ok(ok) => ok,
            Err(err) => {
                queue_wait_ms = err.queue_wait_ms.map(|v| v.min(i32::MAX as u32) as i32);
                deployment_id = err.hops.last().and_then(|h| h.to.clone()).or(deployment_id);
                rb_terminal!(err, false)
            }
        };
        let response = match ok.value.0.downcast::<ChatCompletionResponse>() {
            Ok(boxed) => *boxed,
            Err(_) => unreachable!("non-stream flavor boxes a ChatCompletionResponse"),
        };
        provider = ok.provider;
        deployment_id = ok.deployment_id;
        fc_guard = ok.fc_guard; // released at scope end
        rollback_from = ok.hops.first().and_then(|h| h.from.clone());
        rollback_stage = if ok.retried { Some(ok.stage) } else { None };
        rollback_hops = ok.hops;
        rollback_first_error = ok.first_error;
        rollback_serving_model = ok.serving_model.clone();
        // Fix A: model_name / inflight / request-rate follow the SERVING model.
        inflight_model = ok.serving_model.clone();
        kv_hit_blocks = Some(ok.kv_hit_blocks as i64);
        kv_input_blocks = Some(ok.kv_input_blocks as i64);
        queue_wait_ms = ok.queue_wait_ms.map(|v| v.min(i32::MAX as u32) as i32);
        if let Some(g) = trace_guard.as_ref() {
            use boom_core::trace::SpanAttributeValue;
            if let Some(qw) = queue_wait_ms {
                g.set_attribute("boom-gateway.time_in_queue", SpanAttributeValue::Int(qw as i64));
                g.set_queue_wait_ms(qw as u64);
            }
        }
        if let Some(g) = trace_guard.as_ref() {
            g.note_upstream_end();
        }
        drop(dispatch_args);
        // Provider accepted the request — commit the plan charge now.
        let _decision = plan_charge.commit();
        // Release concurrency guard now (non-streaming: response is already complete).
        drop(plan_charge.take_concurrency_guard());
        // reset_request_failure moved INTO attempt (Ok hop → reset).
        // Trie learning: admission success is the "it fits" proof — record
        // only on the Ok path (Err prefixes must never learn, design §7).
        // Learning gate (2026-12-16 CPU fix): a single-candidate source
        // pool's direct-success learning is never read (select short-
        // circuits at len==1) — only multi-candidate source pools, or a
        // retried request (stage2 rescue records in the serving/target
        // model's domain), warrant the trie insert. Skipping restores the
        // old zero-cost fast path for single-instance models.
        if ok.retried || candidates.as_deref().map(|c| c.len() > 1).unwrap_or(false) {
            state.kvc_orchestrator.record_success(
                &rollback_serving_model,
                provider.kv_worker_id(),
                prepared,
            );
        }
        // ── Rollback bookkeeping (design §6) — shared single copy. ──
        rb_success_bookkeeping(
            &state,
            identity,
            &resolved_model,
            deployment_id.as_deref(),
            &mut schedule_policy,
            &rollback_from,
            rollback_stage.as_ref(),
            &rollback_hops,
            rb_capable,
            kv_hit_blocks,
            trace_guard.as_ref(),
            &rollback_serving_model,
        );
        if let Some(g) = trace_guard.as_ref() {
            stamp_provider_attribution(
                g,
                provider.provider_type(),
                deployment_id.as_deref(),
                provider
                    .models()
                    .first()
                    .map_or(inflight_model.as_str(), String::as_str),
            );
        }

        let duration_ms = start.elapsed().as_millis() as i32;
        // None = upstream did not report usage → log NULL, settle 0 tokens.
        let usage = response.usage.as_ref();
        let input_tokens = usage.map(|u| u.prompt_tokens as i32);
        let output_tokens = usage.map(|u| u.completion_tokens as i32);
        if let Some(g) = trace_guard.as_ref() {
            stamp_gen_ai_usage_attrs(g, &PreferredUsage::from_response_usage(usage));
        }
        // Settle quota: real token counts from vLLM go to key + team cumulative
        // and 1-min TPM windows. Cost is computed from the model's cost_rate;
        // cached_tokens get the discounted rate when configured.
        let provider_cached = usage
            .and_then(|u| u.prompt_tokens_details.as_ref())
            .and_then(|d| d.cached_tokens);
        plan_charge.settle(
            input_tokens.unwrap_or(0) as u64,
            provider_cached.unwrap_or(0) as u64,
            output_tokens.unwrap_or(0) as u64,
            None,
        );
        // Preserve Option: None = upstream didn't return cached_tokens (no KV
        // hit data), Some(0) = upstream explicitly reported 0 cached. The
        // anomaly detector and 24h hit-rate queries rely on this distinction.
        let cached_tokens = provider_cached.map(|c| c as i64);

        // Provider returned a response — count as a successfully handled request.
        state.agent_stats.record("/v1/messages");
        if let Some(ref did) = deployment_id {
            state.request_rate.record(did, &inflight_model);
        }

        log_request(
            state.log_writer.as_deref(),
            RequestLog {
                request_id: Some(request_id),
                key_hash: identity.key_hash.clone(),
                key_name: identity.key_name.clone(),
                key_alias: identity.key_alias.clone(),
                team_id: identity.team_id.clone(),
                model,
                model_name: Some(inflight_model.clone()),
                api_path: "/v1/messages".to_string(),
                is_stream: false,
                status_code: 200,
                error_type: None,
                error_message: None,
                input_tokens,
                output_tokens,
                duration_ms: Some(duration_ms),
                ttft_ms: None,
                deployment_id,
                client_ip: Some(client_ip.clone()),
                cached_tokens,
                schedule_policy: schedule_policy.clone(),
                kv_hit_blocks,
                kv_input_blocks,
                trie_blocks,
                trie_max_blocks,
                request_tokens: request_bytes,
                queue_wait_ms,
                user_tags: user_tags.clone(),
            },
        );
        state.agent_stats.record_tokens(
            "/v1/messages",
            input_tokens.unwrap_or(0) as u64,
            output_tokens.unwrap_or(0) as u64,
        );

        let anthropic_resp = openai_response_to_anthropic(&response);
        if let Some(g) = trace_guard.as_ref() {
            let finish_reasons = anthropic_resp
                .stop_reason
                .iter()
                .cloned()
                .collect::<Vec<_>>();
            stamp_response_metadata(
                g,
                &anthropic_resp.id,
                &anthropic_resp.model,
                &finish_reasons,
            );
        }

        // Assembled response body — ONE Arc shared by the prompt log entry
        // and the trace span; built when either channel wants it so trace
        // body capture works with the prompt log off or the key excluded.
        let resp_arc: Option<Arc<serde_json::Value>> =
            if prompt_log_sender.is_some() || (trace_cfg.enabled && trace_cfg.capture_body) {
                Some(Arc::new(
                    serde_json::to_value(&anthropic_resp).unwrap_or(serde_json::Value::Null),
                ))
            } else {
                None
            };
        // Prompt log: emit Request-phase immediately, then Response-phase with
        // the converted Anthropic response. The raw gateway→upstream exchange
        // (when enabled) travels only on the Response-phase entry.
        if let Some(sender) = prompt_log_sender {
            if let Some(req_body) = prompt_log_req_body {
                let request_entry = PromptLogEntry::new_request(
                    prompt_log_rid.as_deref().unwrap_or_default(),
                    prompt_log_trace_id.clone(),
                    &identity.key_hash,
                    identity.key_alias.as_deref(),
                    identity.team_alias.as_deref(),
                    prompt_log_model.as_deref().unwrap_or_default(),
                    "/v1/messages",
                    false,
                    req_body,
                    Some(client_ip.as_str()),
                    prompt_log_headers.clone(),
                );
                let _ = sender.try_send(request_entry.clone());
                let mut response_entry = PromptLogEntry::new_response_from(&request_entry);
                if let Some(cap) = prompt_log_pl_raw_capture.as_ref() {
                    response_entry
                        .set_raw_exchange(cap.take_request_body(), cap.take_response_body());
                }
                if let Some(ra) = resp_arc.clone() {
                    response_entry.set_response(ra);
                }
                // Rollback evidence (debug channel): first failure +
                // per-hop errors, only when the chain fired.
                if let Some(rb) =
                    rollback_prompt_log_json(rollback_first_error.as_deref(), &rollback_hops)
                {
                    response_entry.set_rollback(std::sync::Arc::new(rb));
                }
                response_entry.set_status(200, duration_ms as u64);
                let _ = sender.try_send(response_entry);
            }
        }
        // Span sees the same Arc — zero-copy body single-source.
        if let (Some(g), Some(ra)) = (trace_guard.as_ref(), resp_arc) {
            if trace_cfg.capture_body {
                g.set_llm_response(ra, trace_cfg.max_body_bytes);
            }
        }

        Ok(Json(anthropic_resp).into_response())
    }
}

/// Convert an OpenAI stream into Anthropic-format SSE events via a transcoder + channel.
fn sse_stream_from_anthropic_chat_stream(
    stream: ChatStream,
    model: String,
    usage: UsageTracker,
    stream_meta: StreamMetaTracker,
) -> impl futures::Stream<Item = Result<SseItem, Infallible>> {
    let (tx, rx) = tokio::sync::mpsc::channel::<SseItem>(64);

    tokio::spawn(async move {
        let mut transcoder = AnthropicStreamTranscoder::new(model);
        note_stream_response_id(&stream_meta, transcoder.message_id());
        let mut stream = std::pin::pin!(stream);

        while let Some(result) = stream.next().await {
            match result {
                Ok(chunk) => {
                    note_stream_chunk_meta(&stream_meta, &chunk);
                    // Extract usage from the chunk (OpenAI sends usage in
                    // the final chunk; Anthropic spreads it across
                    // message_start / message_delta).
                    if let Some(ref u) = chunk.usage {
                        if let Ok(mut g) = usage.lock() {
                            g.note_chunk_usage(u);
                        }
                    }
                    let events = transcoder.transcode(&chunk);
                    for ev in events {
                        let item = SseItem {
                            event: Event::default().event(&ev.event).data(&ev.data),
                            json_data: ev.data,
                            chat_chunk: None,
                        };
                        if tx.send(item).await.is_err() {
                            return;
                        }
                    }
                }
                Err(e) => {
                    note_stream_error(&stream_meta, e.error_type(), e.to_string());
                    tracing::error!("SSE stream error (Anthropic): {}", e);
                    let error_data = serde_json::json!({
                        "type": "error",
                        "error": { "type": "api_error", "message": "Upstream error" }
                    });
                    let data_str = error_data.to_string();
                    let _ = tx
                        .send(SseItem {
                            event: Event::default().event("error").data(&data_str),
                            json_data: data_str,
                            chat_chunk: None,
                        })
                        .await;
                    return;
                }
            }
        }

        // Flush any held finish events (e.g. if usage chunk never arrived).
        for ev in transcoder.drain() {
            let item = SseItem {
                event: Event::default().event(&ev.event).data(&ev.data),
                json_data: ev.data,
                chat_chunk: None,
            };
            if tx.send(item).await.is_err() {
                return;
            }
        }
    });

    tokio_stream::wrappers::ReceiverStream::new(rx).map(Ok)
}

// ============================================================
// Anthropic Error Response
// ============================================================

pub struct AnthropicErrorReply(pub GatewayError, pub bool /* is_stream */);

impl IntoResponse for AnthropicErrorReply {
    fn into_response(self) -> axum::response::Response {
        let status = axum::http::StatusCode::from_u16(self.0.status_code())
            .unwrap_or(axum::http::StatusCode::INTERNAL_SERVER_ERROR);

        if self.1 {
            // Streaming mode: return Anthropic SSE error event.
            let body = serde_json::json!({
                "type": "error",
                "error": {
                    "type": self.0.error_type(),
                    "message": self.0.to_string(),
                }
            });
            let data = serde_json::to_string(&body).unwrap_or_default();
            let sse_body = format!("event: error\ndata: {data}\n\n");

            let mut response = sse_body.into_response();
            *response.status_mut() = status;
            response.headers_mut().insert(
                axum::http::header::CONTENT_TYPE,
                "text/event-stream".parse().unwrap(),
            );
            response.headers_mut().insert(
                axum::http::header::CACHE_CONTROL,
                "no-cache".parse().unwrap(),
            );
            if let GatewayError::RateLimitExceeded {
                retry_after_secs: Some(secs),
                ..
            } = self.0
            {
                response.headers_mut().insert(
                    axum::http::header::RETRY_AFTER,
                    secs.to_string().parse().unwrap(),
                );
            }
            response
        } else {
            // Non-streaming: standard Anthropic JSON error.
            let body = serde_json::json!({
                "type": "error",
                "error": {
                    "type": self.0.error_type(),
                    "message": self.0.to_string(),
                }
            });

            let mut response = (status, Json(body)).into_response();
            if let GatewayError::RateLimitExceeded {
                retry_after_secs: Some(secs),
                ..
            } = self.0
            {
                response.headers_mut().insert(
                    axum::http::header::RETRY_AFTER,
                    secs.to_string().parse().unwrap(),
                );
            }
            response
        }
    }
}

impl From<GatewayError> for AnthropicErrorReply {
    fn from(e: GatewayError) -> Self {
        AnthropicErrorReply(e, false)
    }
}

// ============================================================
// OpenAI Responses API (/v1/responses)
// ============================================================

/// Entry point mirroring `messages`: protocol conversion at the edge, the
/// whole middle of the pipeline (auth → limits → routing → provider →
/// audit/计费 wrappers) is the shared chat machinery (Response.md §6.6).
/// Edge-request observability prep shared by the protocol-edge handlers
/// (chat / messages / responses): ONE body serialization feeds the blocklist
/// check, the prompt log, and the trace span's body capture; prompt-log
/// capture fields are gathered once. This is the dedup point the
/// three-pipeline review asked for — field-level changes land HERE, not
/// per-handler.
struct EdgeRequestPrep {
    prompt_log_should: bool,
    raw_capture: Option<Arc<boom_core::provider::RawCaptureChannel>>,
    /// Channel view for the prompt log's OWN raw recording — Some only when
    /// `prompt_log_should && capture_raw_upstream` (same Arc as `raw_capture`;
    /// the channel exists if ANY consumer voted, but each consumer takes from
    /// it under its own switch). Trace voting arms the channel without
    /// arming prompt-log raw recording.
    pl_raw_capture: Option<Arc<boom_core::provider::RawCaptureChannel>>,
    /// Prompt-log-gated view of `body` (None when the key/team is excluded).
    req_body: Option<Arc<serde_json::Value>>,
    /// Shared serialized body — Some whenever ANY consumer needs it
    /// (blocklist / prompt log / trace body capture). Trace reads this so
    /// its body capture works with the prompt log off or the key excluded —
    /// the two channels switch independently.
    body: Option<Arc<serde_json::Value>>,
    sender: Option<boom_promptlog::PromptLogSender>,
    rid: Option<String>,
    model: Option<String>,
    headers: Option<std::collections::HashMap<String, String>>,
    trace_id: Option<String>,
}

/// Decide whether this request should export a trace span. `enabled` is the
/// master switch; with a valid inbound context the existing report filter is
/// authoritative, otherwise the synthetic-root switch decides.
fn trace_export_eligible(config: &boom_config::TraceConfig, w3c: Option<&W3cContext>) -> bool {
    config.enabled
        && w3c.map_or(config.export_without_traceparent, |w| {
            boom_trace::trace_filter_matches(
                &config.report_filter.tracestate_keys,
                &config.report_filter.trace_id_regex,
                w,
            )
        })
}

#[allow(clippy::too_many_arguments)]
fn prepare_edge_request<T: serde::Serialize>(
    state: &AppState,
    identity: &boom_core::types::AuthIdentity,
    headers: &axum::http::HeaderMap,
    req: &T,
    model: &str,
    api_path: &str,
    is_stream: bool,
    request_id: &str,
    client_ip: &str,
    user_tags: UserTags,
    start: std::time::Instant,
) -> Result<EdgeRequestPrep, GatewayError> {
    let prompt_log_should = state
        .prompt_log_writer
        .should_capture(&identity.key_hash, identity.team_id.as_deref());
    let blocklist_armed = state.block_rule_store.is_enabled() && !state.block_rule_store.is_empty();
    // Trace votes on body construction independently: enabled && capture_body
    // is channel-level (every span carries the same attribute set) and keeps
    // non-exported spans useful for metrics; raw provider-exchange capture is
    // per-request and additionally requires export eligibility.
    let trace_cfg = state.inner.load().config.trace.clone().unwrap_or_default();
    let trace_wants_body = trace_cfg.enabled && trace_cfg.capture_body;
    let trace_w3c: Option<W3cContext> = headers
        .get("traceparent")
        .and_then(|v| v.to_str().ok())
        .and_then(parse_traceparent);
    let trace_should_raw =
        trace_cfg.capture_body && trace_export_eligible(&trace_cfg, trace_w3c.as_ref());
    let req_body_value: Option<Arc<serde_json::Value>> =
        if blocklist_armed || prompt_log_should || trace_wants_body {
            serde_json::to_value(req).ok().map(Arc::new)
        } else {
            None
        };

    check_client_block_rules(
        state,
        identity,
        headers,
        if blocklist_armed {
            req_body_value.clone()
        } else {
            None
        },
        model,
        api_path,
        is_stream,
        request_id,
        client_ip,
        user_tags,
        start,
    )?;

    let capture_raw = (prompt_log_should && state.prompt_log_writer.config().capture_raw_upstream)
        || trace_should_raw;
    let pl_wants_raw = prompt_log_should && state.prompt_log_writer.config().capture_raw_upstream;
    let pl_req_body = if prompt_log_should {
        req_body_value.clone()
    } else {
        None
    };
    let raw_channel = if capture_raw {
        Some(Arc::new(boom_core::provider::RawCaptureChannel::default()))
    } else {
        None
    };
    Ok(EdgeRequestPrep {
        prompt_log_should,
        raw_capture: raw_channel.clone(),
        pl_raw_capture: if pl_wants_raw { raw_channel } else { None },
        req_body: pl_req_body,
        body: req_body_value,
        sender: if prompt_log_should {
            Some(state.prompt_log_writer.sender())
        } else {
            None
        },
        rid: if prompt_log_should {
            Some(request_id.to_string())
        } else {
            None
        },
        model: if prompt_log_should {
            Some(model.to_string())
        } else {
            None
        },
        headers: if prompt_log_should {
            snapshot_prompt_log_headers(state, headers)
        } else {
            None
        },
        trace_id: if prompt_log_should {
            headers
                .get("traceparent")
                .and_then(|v| v.to_str().ok())
                .map(String::from)
        } else {
            None
        },
    })
}

// See chat_completions_inner for the unused_assignments rationale (the
// non-stream rollback Retried arm's load-bearing fc_guard reassignment).
#[allow(unused_assignments)]
pub async fn responses(
    State(state): State<AppState>,
    mut auth: RequiredAuth,
    headers: axum::http::HeaderMap,
    ConnectInfo(remote_addr): ConnectInfo<std::net::SocketAddr>,
    CachedJson(mut req): CachedJson<ResponsesRequest>,
) -> Result<axum::response::Response, ResponsesErrorReply> {
    let start = Instant::now();
    let request_id = new_request_id();
    let client_ip = extract_client_ip(&headers, Some(remote_addr));
    let inner = state.inner.load();
    let user_tags = extract_user_tags(&state.user_tag_store.get(), &headers);

    // pre_auth hook model rewrite — same position as the messages path so the
    // converted request inherits the new model everywhere downstream.
    if let Some(new_model) = auth.take_new_model() {
        req.model = new_model;
    }
    let identity = auth.identity();

    // P1: response-store policy. previous_response_id is honored when the
    // store is available (DB + responses_store.enabled); otherwise it fails
    // fast — silent-ignore hands the client a wrong semantic (Response.md R8).
    let store_cfg = inner
        .config
        .general_settings
        .responses_store
        .clone()
        .unwrap_or_default();
    let store_available = state.response_store.is_enabled() && store_cfg.enabled;
    let mut effective_req = req.clone();
    let mut history_items: Vec<serde_json::Value> = Vec::new();
    if let Some(prev_id) = req.previous_response_id.clone() {
        if !store_available {
            let e = previous_response_id_without_store();
            log_error(
                &state,
                identity,
                &req.model,
                "/v1/responses",
                req.stream.unwrap_or(false),
                start,
                &e,
                Some(request_id.clone()),
                None,
                None,
                Some(client_ip.clone()),
                user_tags.clone(),
            );
            return Err(ResponsesErrorReply(e));
        }
        // Rehydrate BEFORE routing: the rebuilt full history participates in
        // KV-prefix affinity scoring, so continuations naturally stick to the
        // previous turn's worker (Response.md §6.8).
        match state
            .response_store
            .rehydrate(&prev_id, &identity.key_hash)
            .await
        {
            Ok(turn) => {
                history_items = turn.items;
                // Tools inheritance when the client omits them; instructions
                // are NOT auto-inherited (OpenAI semantics).
                if effective_req.tools.is_none() {
                    effective_req.tools = turn.tools;
                }
            }
            Err(boom_responses::ResponseStoreError::NotFound) => {
                // Uniform 404: missing, expired, or another key's id. Log the
                // miss context at debug — Codex WS continuation probes hit
                // this on every resume (locally-derived ids), and the probe
                // is followed by a successful full replay; operators grepping
                // for errors need to know this class is expected.
                tracing::debug!(
                    request_id = %request_id,
                    previous_response_id = %prev_id,
                    "previous_response_id not found (client should replay full history)"
                );
                let e = GatewayError::ResponseNotFound(prev_id.clone());
                log_error(
                    &state,
                    identity,
                    &req.model,
                    "/v1/responses",
                    req.stream.unwrap_or(false),
                    start,
                    &e,
                    Some(request_id.clone()),
                    None,
                    None,
                    Some(client_ip.clone()),
                    user_tags.clone(),
                );
                return Err(ResponsesErrorReply(e));
            }
            Err(other) => {
                let e = GatewayError::InternalError(format!("response store: {other}"));
                log_error(
                    &state,
                    identity,
                    &req.model,
                    "/v1/responses",
                    req.stream.unwrap_or(false),
                    start,
                    &e,
                    Some(request_id.clone()),
                    None,
                    None,
                    Some(client_ip.clone()),
                    user_tags.clone(),
                );
                return Err(ResponsesErrorReply(e));
            }
        }
    }

    // Guards (conversation / background / built-in tools / unsupported input
    // items) + conversion into the chat kernel, rehydrated history prepended.
    let mut openai_req = responses_request_to_openai_with_history(&effective_req, &history_items)
        .map_err(|e| {
        log_error(
            &state,
            identity,
            &req.model,
            "/v1/responses",
            req.stream.unwrap_or(false),
            start,
            &e,
            Some(request_id.clone()),
            None,
            None,
            Some(client_ip.clone()),
            user_tags.clone(),
        );
        ResponsesErrorReply(e)
    })?;
    let model = openai_req.model.clone();
    let is_stream = openai_req.stream.unwrap_or(false);

    tracing::info!(request_id = %request_id, model = %model, stream = is_stream, "responses request started");

    // Response identity minted by the gateway (LiteLLM-style id ownership).
    let response_id = format!("resp_{}", uuid::Uuid::new_v4().simple());
    let created_at = chrono::Utc::now().timestamp().max(0) as u64;

    // P1 persistence: `store` defaults to true; skipped for store:false and
    // P0.5: names declared type:"custom" — tool calls for them restore the
    // custom_tool_call contract on the way out (Codex depends on it).
    let custom_tool_names: std::collections::HashSet<String> = req
        .tools
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .filter(|t| t.get("type").and_then(|v| v.as_str()) == Some("custom"))
        .filter_map(|t| t.get("name").and_then(|n| n.as_str()).map(String::from))
        .collect();

    // when the response store is unavailable. Only completed/incomplete turns
    // are checkpointed (failed turns are not retrievable continuations).
    // force_persist (responses_store): store the turn even when the client
    // sent store:false — Codex requests store:false but still chains on the
    // returned id (previous_response_id), which 404s without a checkpoint.
    let persist_eligible = store_available && (store_cfg.force_persist || req.store != Some(false));
    let mut persist_ctx = if persist_eligible {
        Some(ResponsesPersistCtx {
            response_id: response_id.clone(),
            previous_response_id: req.previous_response_id.clone(),
            key_hash: identity.key_hash.clone(),
            model: req.model.clone(),
            instructions: req.instructions.clone(),
            tools: effective_req.tools.clone(),
            history_items: history_items.clone(),
            input_items: normalize_input_items(&req),
            ttl_secs: store_cfg.ttl_secs,
            max_history_items: store_cfg.max_history_items,
        })
    } else {
        None
    };

    // Shared edge prep (blocklist + prompt-log capture) — dedup'd with the
    // messages handler; field-level changes land in prepare_edge_request.
    let prep = prepare_edge_request(
        &state,
        identity,
        &headers,
        &req,
        &model,
        "/v1/responses",
        is_stream,
        &request_id,
        &client_ip,
        user_tags.clone(),
        start,
    )
    .map_err(ResponsesErrorReply)?;
    let prompt_log_should = prep.prompt_log_should;
    let prompt_log_raw_capture = prep.raw_capture;
    let prompt_log_pl_raw_capture = prep.pl_raw_capture;
    let prompt_log_req_body = prep.req_body;
    let shared_req_body = prep.body;
    let prompt_log_sender = prep.sender;
    let prompt_log_rid = prep.rid;
    let prompt_log_model = prep.model;
    let prompt_log_headers = prep.headers;
    let prompt_log_trace_id = prep.trace_id;

    // Trace channel — same shape as the chat/messages paths.
    let trace_cfg = inner.config.trace.clone().unwrap_or_default();
    let w3c_ctx: Option<W3cContext> = headers
        .get("traceparent")
        .and_then(|v| v.to_str().ok())
        .and_then(parse_traceparent);
    let should_trace = trace_export_eligible(&trace_cfg, w3c_ctx.as_ref());
    // Guard is created unconditionally (metrics need full coverage); a
    // synthetic W3C context stands in when the client sent no traceparent.
    // `should_trace` gates OTLP trace export only — the export switch
    // decides whether a synthetic root is eligible — not metrics.
    let synthetic_w3c = boom_trace::synthetic_context(&request_id);
    let mut trace_guard = TraceGuard::start(
        state.trace.clone(),
        request_id.clone(),
        w3c_ctx.as_ref().unwrap_or(&synthetic_w3c),
        model.clone(),
        "/v1/responses".to_string(),
        is_stream,
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0) as u64,
        should_trace,
    );
    // Span body capture uses the shared prep body — independent of the prompt
    // log being enabled for this key.
    if let (Some(g), Some(body)) = (trace_guard.as_ref(), shared_req_body.as_ref()) {
        if trace_cfg.capture_body {
            g.set_llm_request(
                body.clone(),
                trace_cfg.max_body_bytes,
                trace_cfg.capture_tool_details,
            );
        }
    }

    // 1. Model access check (deployment-aware, alias-aware).
    check_model_access(identity, &openai_req.model, &state.router).map_err(|e| {
        mark_trace_error(&mut trace_guard, &e);
        log_error(
            &state,
            identity,
            &model,
            "/v1/responses",
            is_stream,
            start,
            &e,
            Some(request_id.clone()),
            None,
            None,
            Some(client_ip.clone()),
            user_tags.clone(),
        );
        ResponsesErrorReply(e)
    })?;

    // 1b. Resolve the request model through alias mapping.
    let resolved_model = state.router.resolve_model_name(&openai_req.model);

    // 2. Plan-based or default rate limiting.
    let rate_limit_cfg = state.plan_store.fallback();
    let window_limits = effective_window_limits(&rate_limit_cfg.window_limits, &rate_limit_cfg);
    let weight = resolve_quota_weight(&openai_req.model, &state);
    let resolved_model_for_quota = resolve_model_name(&openai_req.model, &state);
    let (effective_rpm, effective_tpm) = effective_key_limits(identity, &rate_limit_cfg);

    let mut plan_charge = check_plan_limits(
        &state,
        &state.plan_store,
        &state.limiter,
        &identity.key_hash,
        identity.team_id.as_deref(),
        &openai_req.model,
        &resolved_model_for_quota,
        effective_rpm,
        effective_tpm,
        identity.max_budget,
        identity.budget_period_secs,
        identity.max_parallel_requests,
        &window_limits,
        weight,
    )
    .await
    .map_err(|e| {
        mark_trace_error(&mut trace_guard, &e);
        log_error(
            &state,
            identity,
            &model,
            "/v1/responses",
            is_stream,
            start,
            &e,
            Some(request_id.clone()),
            None,
            None,
            Some(client_ip.clone()),
            user_tags.clone(),
        );
        ResponsesErrorReply(e)
    })?;

    let input_chars: usize = openai_req
        .messages
        .iter()
        .map(|m| match &m.content {
            MessageContent::Text(t) => t.len(),
            MessageContent::Parts(parts) => parts
                .iter()
                .map(|p| match p {
                    ContentPart::Text { text } => text.len(),
                    _ => 0,
                })
                .sum(),
            MessageContent::Null => 0,
        })
        .sum();
    log_request_summary(
        &request_id,
        identity,
        &model,
        input_chars,
        is_stream,
        "/v1/responses",
        &plan_charge,
    );

    // 3. Route (kvc-aware or default).
    let candidates = state.router.candidates_for(&resolved_model);
    // Rollback targets fetched BEFORE route(): the single-candidate prefix-
    // card fast path (kvc.rs) needs to know whether a stage2 retry could
    // ever read the card (2026-12-16 CPU regression fix — no target =>
    // skip prefix serialisation/hashing/learning entirely).
    let rb_targets_all = state.deployment_store.rollback_targets_of(&resolved_model);
    let route_start = Instant::now();
    let kvc_route = state
        .kvc_orchestrator
        .route(
            &inner.config,
            &resolved_model,
            &identity.key_hash,
            input_chars as u64,
            &openai_req,
            candidates.as_deref().unwrap_or(&[]),
            !rb_targets_all.is_empty(),
        )
        .await;

    // inflight_model / kv_hit_blocks / kv_input_blocks rebind to the
    // SERVING hop on a successful retry (Fix A + Fix B, 2026-12-14).
    let (
        provider,
        deployment_id,
        mut inflight_model,
        schedule_policy,
        mut kv_hit_blocks,
        mut kv_input_blocks,
        trie_blocks,
        trie_max_blocks,
        request_bytes,
        prepared,
    ) = match kvc_route {
        Some(r) => (
            r.provider,
            r.deployment_id,
            r.inflight_model.unwrap_or_default(),
            r.schedule_policy,
            r.kv_hit_blocks,
            r.kv_input_blocks,
            r.trie_blocks,
            r.trie_max_blocks,
            r.request_bytes,
            r.prepared,
        ),
        None => {
            let selection = state
                .router
                .select_provider_with_prefix(
                    &resolved_model,
                    Some(&identity.key_hash),
                    input_chars as u64,
                    &PreparedPrefix::default(),
                )
                .ok_or_else(|| {
                    let e = GatewayError::ModelNotFound(resolved_model.clone());
                    mark_trace_error(&mut trace_guard, &e);
                    log_error(
                        &state,
                        identity,
                        &model,
                        "/v1/responses",
                        is_stream,
                        start,
                        &e,
                        Some(request_id.clone()),
                        None,
                        None,
                        Some(client_ip.clone()),
                        user_tags.clone(),
                    );
                    ResponsesErrorReply(e)
                })?;
            let did = selection.provider.deployment_id().map(|s| s.to_string());
            let im = state.router.resolve_model_name(&resolved_model);
            // Policy label via the shared helper (HEAD's c0db6e55 and the
            // upstream PR131 inline mapping are the same fix — keep the
            // helper; kvc_aware normalizes to "kvc"). Empty prepared card:
            // the kvc orchestrator fills it when it computes a prefix.
            (
                selection.provider,
                did,
                im,
                Some(routing_policy_label(&state.router)),
                None,
                None,
                None,
                None,
                None,
                PreparedPrefix::default(),
            )
        }
    };
    let routing_ms = route_start.elapsed().as_millis() as u64;

    // 3.5. Flow control — the acquire moved INTO dispatch::attempt.
    let is_vip = is_vip_key(&identity.metadata);
    let mut queue_wait_ms: Option<i32> = None;

    if let Some(g) = trace_guard.as_ref() {
        use boom_core::trace::SpanAttributeValue;
        g.set_attribute(
            "boom-gateway.request.id",
            SpanAttributeValue::String(request_id.clone()),
        );
        stamp_provider_attribution(
            g,
            provider.provider_type(),
            deployment_id.as_deref(),
            &inflight_model,
        );
        g.set_routing_duration_ms(routing_ms);
        // time_in_queue is stamped after attempt() returns — the acquire
        // lives inside the unified entry (post-outcome block below).
        if let Some(w3c) = w3c_ctx.as_ref() {
            if let Some(uid) = w3c.tracestate_value("opencode_user_id") {
                g.set_attribute("boom-gateway.user.id", SpanAttributeValue::String(uid));
            }
        }
        // gen_ai.request.* from the original Responses wire request
        // (max_output_tokens maps to gen_ai.request.max_tokens). issue #57.
        stamp_gen_ai_request_params(
            g,
            req.max_output_tokens,
            req.temperature,
            req.top_p,
            top_k_from_extra(&req.extra),
        );
    }

    // Gateway-internal + deployment custom + client-whitelisted headers.
    openai_req.gateway_headers = compose_gateway_headers(
        &headers,
        &inner.config.router_settings.forward_client_headers,
        provider.custom_headers(),
        is_vip,
        inner.config.router_settings.enable_priority_header,
        "/v1/responses",
        provider.client_type_header(),
    );
    // Inject child traceparent — see chat_completions path for the branching.
    if let Some(w3c) = w3c_ctx.as_ref() {
        if let Some(g) = trace_guard.as_ref() {
            let (child_tp, child_ts) = upstream_child_trace_context(w3c, g.child_parent_span_id());
            insert_header_ci(&mut openai_req.gateway_headers, "traceparent", child_tp);
            if let Some(ts) = child_ts {
                insert_header_ci(&mut openai_req.gateway_headers, "tracestate", ts);
            }
        } else if trace_cfg.propagate_only {
            if let Some(raw) = headers.get("traceparent").and_then(|v| v.to_str().ok()) {
                insert_header_ci(
                    &mut openai_req.gateway_headers,
                    "traceparent",
                    raw.to_string(),
                );
            }
            if let Some(raw) = headers.get("tracestate").and_then(|v| v.to_str().ok()) {
                insert_header_ci(
                    &mut openai_req.gateway_headers,
                    "tracestate",
                    raw.to_string(),
                );
            }
        }
    } else if should_trace {
        if let Some(g) = trace_guard.as_ref() {
            let (child_tp, _) =
                upstream_child_trace_context(&synthetic_w3c, g.child_parent_span_id());
            insert_header_ci(&mut openai_req.gateway_headers, "traceparent", child_tp);
        }
    }

    let debug_req_body = if state.debug_store.is_enabled() {
        serde_json::to_string(&req).ok()
    } else {
        None
    };
    openai_req.raw_capture = prompt_log_raw_capture.clone();

    // P2 native passthrough (Response.md §6.9): a `protocol: responses`
    // deployment receives the ORIGINAL Responses body (gateway-side fields
    // stripped, rehydrated history inlined) via the side channel; the chat
    // conversion above still drove routing/limits/audit. Chat requests to
    // this deployment are unaffected — they carry no passthrough body.
    let mut dropped_header: Option<String> = None;
    if true {
        // Chat-expressibility pre-flight, POST-routing (R2, Codex-compat
        // revision): non-expressible tools/items are DROPPED from the chat
        // view with a loud warn — Codex sends web_search & friends
        // unconditionally and a 400 bricks the whole session; structural
        // errors still fail fast. Passthrough deployments skip this
        // entirely, so native-only types reach their upstream.
        let dropped =
            boom_core::responses::validate_conversion_supported(&effective_req).map_err(|e| {
                log_error(
                    &state,
                    identity,
                    &req.model,
                    "/v1/responses",
                    req.stream.unwrap_or(false),
                    start,
                    &e,
                    Some(request_id.clone()),
                    None,
                    None,
                    Some(client_ip.clone()),
                    user_tags.clone(),
                );
                ResponsesErrorReply(e)
            })?;
        if !dropped.is_empty() {
            tracing::warn!(
                request_id = %request_id,
                model = %req.model,
                dropped = ?dropped,
                "conversion deployment dropped non-expressible tools/items (client loses those capabilities)"
            );
        }
        // Client-visible signal for the same fact: the 200 body carries no
        // trace of the dropped tools, and "tool available but not called" is
        // indistinguishable from "tool dropped" without this header.
        dropped_header = (!dropped.is_empty()).then(|| {
            // HeaderValue::from_str only accepts visible ASCII — anything
            // else (control chars, non-ASCII tool names) would make it Err
            // and silently drop the signal. Replace, don't reject; cap by
            // popping chars (String::truncate panics on a non-char boundary).
            let mut v: String = dropped
                .join("; ")
                .chars()
                .map(|c| {
                    if (32..127).contains(&(c as u32)) {
                        c
                    } else {
                        '?'
                    }
                })
                .collect();
            while v.len() > 512 {
                v.pop();
            }
            v
        });
    }

    // 4. Route to provider — the dispatch::attempt unified entry (see
    // the chat handler for the full contract; boom-rollback is a pure
    // decision library, health is reported per-hop inside the entry).
    let rb_patterns = inner.config.router_settings.rollback.effective_patterns();
    let rb_capable = boom_rollback::chain_capable(
        candidates.as_deref().unwrap_or(&[]).len(),
        !rb_targets_all.is_empty(),
    );
    let rb_perm_gate = rb_permission_gate(&state, identity, &resolved_model);
    let dispatch_args = crate::dispatch::AttemptArgs {
        state: &state,
        first: boom_rollback::Hop {
            provider: provider.clone(),
            deployment_id: deployment_id.clone(),
            model: resolved_model.clone(),
            stage: boom_rollback::FallbackStage::Same,
        },
        first_kv_hit_blocks: kv_hit_blocks.unwrap_or_default() as u64,
        first_kv_input_blocks: kv_input_blocks.unwrap_or_default() as u64,
        candidates: candidates.as_deref().unwrap_or(&[]),
        patterns: &rb_patterns,
        target_models: &rb_targets_all,
        perm_gate: Some(&rb_perm_gate),
        prepared: &prepared,
        fc_timeout: std::time::Duration::from_secs(
            inner
                .config
                .router_settings
                .flow_control_queue_timeout_secs(),
        ),
        is_vip,
        key_alias: identity.key_alias.clone(),
        key_hash: Some(identity.key_hash.clone()),
        input_chars: input_chars as u64,
        call: if is_stream {
            crate::dispatch::call_stream
        } else {
            crate::dispatch::call_chat
        },
        req: &openai_req,
        call_ctx: None,
        on_upstream_start: Some(std::sync::Arc::new({
            // nit #8: stamp AFTER the FC acquire (inside dispatch), so
            // upstream duration excludes the queue wait. Direct registry
            // call (TraceGuard is not Clone; the registry IS shared).
            let trace = state.trace.clone();
            let rid = request_id.clone();
            move || {
                trace.note_upstream_started(
                    &rid,
                    chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0) as u64,
                );
            }
        })),
    };
    // Identity locals, rebound to the SERVING hop on a successful retry.
    let mut provider = provider;
    let mut deployment_id = deployment_id;
    let mut fc_guard: Option<boom_flowcontrol::FlowControlGuard> = None;
    let mut schedule_policy = schedule_policy;
    let mut rollback_from: Option<String> = None;
    let mut rollback_stage: Option<boom_rollback::FallbackStage> = None;
    let mut rollback_hops: Vec<crate::dispatch::ExecutedHop> = Vec::new();
    // ORIGIN (first-attempt) error text — prompt-log rollback evidence.
    let mut rollback_first_error: Option<String> = None;
    let mut rollback_serving_model: String = resolved_model.clone();
    // Streaming failure is delivered IN-STREAM (responses_failed_sse);
    // non-streaming is a plain error return. persist_ctx uses take() so
    // the macro can expand on both the first-error and retry-error paths.
    // Err terminal — PURE reporting (no rollback/health semantics: every
    // failed hop was already reported inside attempt() at its
    // call-result moment).
    //
    // Streaming failure is delivered IN-STREAM (responses_failed_sse);
    // non-streaming is a plain error return. persist_ctx uses take() so
    // the macro can expand on both the first-error and retry-error paths.
    macro_rules! rb_terminal { ($err:expr, $stream:expr) => {{
        // Finalize FIRST so the audit row records the client-visible status.
        let rb_final = boom_rollback::finalize_error($err.error, rb_patterns, Some(&state.rollback_stats), Some(&resolved_model), deployment_id.as_deref(), !rb_capable);
        crate::request_log::log_error_with_policy(&state, &identity, &model, "/v1/responses", $stream, start, &rb_final, Some(request_id.clone()), deployment_id.clone(), debug_req_body.clone(), Some(client_ip.clone()), user_tags.clone(), schedule_policy.clone());
        write_prompt_log_error(
            &state,
            prompt_log_should,
            prompt_log_req_body.as_ref(),
            prompt_log_trace_id.clone(),
            &request_id,
            &identity,
            &model,
            "/v1/responses",
            $stream,
            &client_ip,
            prompt_log_headers.as_ref(),
            &rb_final,
            prompt_log_raw_capture.as_ref(),
            prompt_log_pl_raw_capture.as_ref(),
            rollback_prompt_log_json($err.first_error.as_deref(), &$err.hops),
            start,
            trace_guard.as_mut(),
        );
        // health: reported per-hop inside attempt() — no terminal call.
        if $stream {
            // response.created was already promised on the wire — deliver
            // the failure in-stream and checkpoint the failed turn.
            let (mut failed_resp, final_obj) =
                responses_failed_sse(&model, &response_id, created_at, &rb_final);
            if let Some(v) = dropped_header.take() {
                if let Ok(hv) = axum::http::HeaderValue::from_str(&v) {
                    failed_resp.headers_mut().insert("x-boom-dropped-tools", hv);
                }
            }
            if let Some(ctx) = persist_ctx.take() {
                let turn = ctx.into_turn("failed", Vec::new(), final_obj);
                if let Err(persist_err) = state.response_store.persist_turn(turn).await {
                    tracing::warn!(
                        response_id = %response_id,
                        error = %persist_err,
                        "responses store persist failed (failed turn) — next previous_response_id will 404"
                    );
                }
            }
            return Ok(failed_resp);
        } else {
            return Err(ResponsesErrorReply(rb_final));
        }
    }} }

    if is_stream {
        // note_upstream_start fires inside dispatch (post-FC-acquire).
        let outcome = crate::dispatch::attempt(&dispatch_args).await;
        let ok = match outcome {
            Ok(ok) => ok,
            Err(err) => {
                queue_wait_ms = err.queue_wait_ms.map(|v| v.min(i32::MAX as u32) as i32);
                // Error-row attribution (review nit #7): bind the LAST
                // failed hop's deployment — the old rb_rebind! rebound
                // identity before the terminal logged, so the row pointed
                // at the hop that produced the final error. hops[0] is the
                // deepest executed hop here (timeline is ordered).
                deployment_id = err.hops.last().and_then(|h| h.to.clone()).or(deployment_id);
                rb_terminal!(err, true)
            }
        };
        let stream = match ok.value.0.downcast::<boom_core::types::ChatStream>() {
            Ok(boxed) => *boxed,
            Err(_) => unreachable!("stream flavor boxes a ChatStream"),
        };
        provider = ok.provider;
        deployment_id = ok.deployment_id;
        fc_guard = ok.fc_guard;
        rollback_from = ok.hops.first().and_then(|h| h.from.clone());
        rollback_stage = if ok.retried { Some(ok.stage) } else { None };
        rollback_hops = ok.hops;
        rollback_first_error = ok.first_error;
        rollback_serving_model = ok.serving_model.clone();
        // Fix A: model_name / inflight / request-rate follow the SERVING model.
        inflight_model = ok.serving_model.clone();
        kv_hit_blocks = Some(ok.kv_hit_blocks as i64);
        kv_input_blocks = Some(ok.kv_input_blocks as i64);
        queue_wait_ms = ok.queue_wait_ms.map(|v| v.min(i32::MAX as u32) as i32);
        if let Some(g) = trace_guard.as_ref() {
            use boom_core::trace::SpanAttributeValue;
            if let Some(qw) = queue_wait_ms {
                g.set_attribute("boom-gateway.time_in_queue", SpanAttributeValue::Int(qw as i64));
                g.set_queue_wait_ms(qw as u64);
            }
        }
        drop(dispatch_args);
        let _decision = plan_charge.commit();
        // reset_request_failure moved INTO attempt (Ok hop → reset).
        // Trie learning: admission success is the "it fits" proof — record
        // only on the Ok path (Err prefixes must never learn, design §7).
        // Learning gate (2026-12-16 CPU fix): a single-candidate source
        // pool's direct-success learning is never read (select short-
        // circuits at len==1) — only multi-candidate source pools, or a
        // retried request (stage2 rescue records in the serving/target
        // model's domain), warrant the trie insert. Skipping restores the
        // old zero-cost fast path for single-instance models.
        if ok.retried || candidates.as_deref().map(|c| c.len() > 1).unwrap_or(false) {
            state.kvc_orchestrator.record_success(
                &rollback_serving_model,
                provider.kv_worker_id(),
                prepared,
            );
        }
        // ── Rollback bookkeeping (design §6) — shared single copy. ──
        rb_success_bookkeeping(
            &state,
            identity,
            &resolved_model,
            deployment_id.as_deref(),
            &mut schedule_policy,
            &rollback_from,
            rollback_stage.as_ref(),
            &rollback_hops,
            rb_capable,
            kv_hit_blocks,
            trace_guard.as_ref(),
            &rollback_serving_model,
        );
        if let Some(g) = trace_guard.as_ref() {
            stamp_provider_attribution(
                g,
                provider.provider_type(),
                deployment_id.as_deref(),
                provider
                    .models()
                    .first()
                    .map_or(inflight_model.as_str(), String::as_str),
            );
        }
        let usage = UsageTracker::default();
        let stream_meta = StreamMetaTracker::default();
        let sse_stream = sse_stream_from_responses_chat_stream(
            stream,
            model.clone(),
            response_id.clone(),
            created_at,
            usage.clone(),
            persist_ctx,
            state.response_store.clone(),
            stream_meta.clone(),
        );
        let inflight_guard = if let Some(ref did) = deployment_id {
            InFlightGuard::new_for_deployment(
                state.inflight.clone(),
                &inflight_model,
                did,
                input_chars as u64,
            )
        } else {
            InFlightGuard::new(state.inflight.clone(), &inflight_model, input_chars as u64)
        };
        let tracked = InFlightStream::new(sse_stream, inflight_guard);
        let flow_controlled = match fc_guard {
            Some(g) => FlowControlledStream::new(tracked, g),
            None => FlowControlledStream::passthrough(tracked),
        };
        let guarded = GuardedStream::new(flow_controlled, plan_charge.take_concurrency_guard());

        state.agent_stats.record("/v1/responses");
        if let Some(ref did) = deployment_id {
            state.request_rate.record(did, &inflight_model);
        }

        // Sink id/model kept alive past the RequestLog move (see chat path).
        let trace_sink_rid = request_id.clone();
        let trace_sink_model = model.clone();
        let logged = LoggedStream::new(
            guarded,
            state.log_writer.clone(),
            RequestLog {
                request_id: Some(request_id),
                key_hash: identity.key_hash.clone(),
                key_name: identity.key_name.clone(),
                key_alias: identity.key_alias.clone(),
                team_id: identity.team_id.clone(),
                model,
                model_name: Some(inflight_model.clone()),
                api_path: "/v1/responses".to_string(),
                is_stream: true,
                status_code: 200,
                error_type: None,
                error_message: None,
                input_tokens: None,
                output_tokens: None,
                duration_ms: None, // filled by LoggedStream::drop
                ttft_ms: None,
                deployment_id,
                client_ip: Some(client_ip.clone()),
                cached_tokens: None,
                schedule_policy: schedule_policy.clone(),
                kv_hit_blocks,
                kv_input_blocks,
                trie_blocks,
                trie_max_blocks,
                request_tokens: request_bytes,
                queue_wait_ms,
                user_tags: user_tags.clone(),
            },
            start,
            usage,
            Some(state.agent_stats.clone()),
        )
        .with_plan_charge(plan_charge);
        let logged = match trace_guard.take() {
            Some(g) => logged.with_trace_guard(g),
            None => logged,
        };
        let logged = logged.with_stream_meta(stream_meta.clone());

        if let Some(sender) = prompt_log_sender {
            if let Some(req_body) = prompt_log_req_body {
                let prompt_entry = PromptLogEntry::new_request(
                    prompt_log_rid.as_deref().unwrap_or_default(),
                    prompt_log_trace_id.clone(),
                    &identity.key_hash,
                    identity.key_alias.as_deref(),
                    identity.team_alias.as_deref(),
                    prompt_log_model.as_deref().unwrap_or_default(),
                    "/v1/responses",
                    true,
                    req_body,
                    Some(client_ip.as_str()),
                    prompt_log_headers.clone(),
                );
                let _ = sender.try_send(prompt_entry.clone());
                let response_id_slot = new_streamed_response_id_slot();
                let mut prompt_logged = PromptLogStream::new(
                    logged,
                    sender,
                    prompt_entry,
                    sse_responses_extractor(response_id_slot.clone()),
                );
                // Rollback evidence rides the enricher hook (runs at Drop,
                // before the response entry ships) — computed HERE while
                // the outcome locals are alive. SINGLE ENRICHER SLOT:
                // with_entry_enricher OVERWRITES, so the rb injection is
                // merged into the unconditional stamp/raw-capture enricher
                // below — attaching it separately let the stamp call
                // overwrite it (2026-12-16 production bug: every streamed
                // rescued request lost its rollback node).
                let rb_arc = rollback_prompt_log_json(
                    rollback_first_error.as_deref(),
                    &rollback_hops,
                )
                .map(std::sync::Arc::new);
                prompt_logged =
                    prompt_logged.with_failure_sink(stream_failure_sink(stream_meta.clone()));
                // Trace llm_response for streams — see chat path comment.
                if trace_cfg.enabled && trace_cfg.capture_body {
                    let reg = state.trace.clone();
                    let maxb = trace_cfg.max_body_bytes;
                    prompt_logged = prompt_logged.with_response_sink(Arc::new(move |resp| {
                        reg.set_span_response_body(&trace_sink_rid, Arc::clone(resp), maxb);
                    }));
                }
                // Stamp the gateway-minted resp_ id (captured from
                // response.created — the id the client chains on with
                // previous_response_id) over the request-uuid placeholder,
                // then inject the raw upstream exchange.
                let stamp = stamp_streamed_response_id(response_id_slot);
                let raw_capture = prompt_log_pl_raw_capture.clone();
                prompt_logged = prompt_logged.with_entry_enricher(Arc::new(move |entry| {
                    stamp(entry);
                    if let Some(cap) = raw_capture.as_ref() {
                        entry.set_raw_exchange(cap.take_request_body(), cap.take_response_body());
                    }
                    // Rollback evidence — merged into this (the only) enricher
                    // slot; see the rb_arc comment above.
                    if let Some(rb) = rb_arc.as_ref() {
                        entry.set_rollback(std::sync::Arc::clone(rb));
                    }
                }));
                let response =
                    Sse::new(sse_item_to_event(prompt_logged)).keep_alive(KeepAlive::default());
                let mut resp = response.into_response();
                if let Some(v) = dropped_header.take() {
                    if let Ok(hv) = axum::http::HeaderValue::from_str(&v) {
                        resp.headers_mut().insert("x-boom-dropped-tools", hv);
                    }
                }
                return Ok(resp);
            }
        } else if trace_cfg.enabled && trace_cfg.capture_body {
            // Trace-only stream — see the chat path comment. Responses
            // extractor drives the assembly; dropped-tools header mirrors
            // the other two branches.
            let reg = state.trace.clone();
            let maxb = trace_cfg.max_body_bytes;
            let trace_logged = PromptLogStream::new_trace_only(
                logged,
                trace_sink_rid.clone(),
                trace_sink_model.clone(),
                sse_responses_extractor(new_streamed_response_id_slot()),
            )
            .with_response_sink(Arc::new(move |resp| {
                reg.set_span_response_body(&trace_sink_rid, Arc::clone(resp), maxb);
            }));
            let trace_logged =
                trace_logged.with_failure_sink(stream_failure_sink(stream_meta.clone()));
            let response =
                Sse::new(sse_item_to_event(trace_logged)).keep_alive(KeepAlive::default());
            let mut resp = response.into_response();
            if let Some(v) = dropped_header.take() {
                if let Ok(hv) = axum::http::HeaderValue::from_str(&v) {
                    resp.headers_mut().insert("x-boom-dropped-tools", hv);
                }
            }
            return Ok(resp);
        }
        let response = Sse::new(sse_item_to_event(logged)).keep_alive(KeepAlive::default());
        let mut resp = response.into_response();
        if let Some(v) = dropped_header.take() {
            if let Ok(hv) = axum::http::HeaderValue::from_str(&v) {
                resp.headers_mut().insert("x-boom-dropped-tools", hv);
            }
        }
        Ok(resp)
    } else {
        // In-flight guard covers the UPSTREAM CALL window (review #2 —
        // created pre-attempt, binds the first deployment; old semantics).
        let _inflight = if let Some(ref did) = deployment_id {
            InFlightGuard::new_for_deployment(
                state.inflight.clone(),
                &inflight_model,
                did,
                input_chars as u64,
            )
        } else {
            InFlightGuard::new(state.inflight.clone(), &inflight_model, input_chars as u64)
        };
        // note_upstream_start fires inside dispatch (post-FC-acquire).
        let outcome = crate::dispatch::attempt(&dispatch_args).await;
        let ok = match outcome {
            Ok(ok) => ok,
            Err(err) => {
                queue_wait_ms = err.queue_wait_ms.map(|v| v.min(i32::MAX as u32) as i32);
                deployment_id = err.hops.last().and_then(|h| h.to.clone()).or(deployment_id);
                rb_terminal!(err, false)
            }
        };
        let response = match ok.value.0.downcast::<ChatCompletionResponse>() {
            Ok(boxed) => *boxed,
            Err(_) => unreachable!("non-stream flavor boxes a ChatCompletionResponse"),
        };
        provider = ok.provider;
        deployment_id = ok.deployment_id;
        fc_guard = ok.fc_guard; // released at scope end
        rollback_from = ok.hops.first().and_then(|h| h.from.clone());
        rollback_stage = if ok.retried { Some(ok.stage) } else { None };
        rollback_hops = ok.hops;
        rollback_first_error = ok.first_error;
        rollback_serving_model = ok.serving_model.clone();
        // Fix A: model_name / inflight / request-rate follow the SERVING model.
        inflight_model = ok.serving_model.clone();
        kv_hit_blocks = Some(ok.kv_hit_blocks as i64);
        kv_input_blocks = Some(ok.kv_input_blocks as i64);
        queue_wait_ms = ok.queue_wait_ms.map(|v| v.min(i32::MAX as u32) as i32);
        if let Some(g) = trace_guard.as_ref() {
            use boom_core::trace::SpanAttributeValue;
            if let Some(qw) = queue_wait_ms {
                g.set_attribute("boom-gateway.time_in_queue", SpanAttributeValue::Int(qw as i64));
                g.set_queue_wait_ms(qw as u64);
            }
        }
        if let Some(g) = trace_guard.as_ref() {
            g.note_upstream_end();
        }
        let _decision = plan_charge.commit();
        drop(plan_charge.take_concurrency_guard());
        // reset_request_failure moved INTO attempt (Ok hop → reset).
        // Trie learning: admission success is the "it fits" proof — record
        // only on the Ok path (Err prefixes must never learn, design §7).
        // Learning gate (2026-12-16 CPU fix): a single-candidate source
        // pool's direct-success learning is never read (select short-
        // circuits at len==1) — only multi-candidate source pools, or a
        // retried request (stage2 rescue records in the serving/target
        // model's domain), warrant the trie insert. Skipping restores the
        // old zero-cost fast path for single-instance models.
        if ok.retried || candidates.as_deref().map(|c| c.len() > 1).unwrap_or(false) {
            state.kvc_orchestrator.record_success(
                &rollback_serving_model,
                provider.kv_worker_id(),
                prepared,
            );
        }
        // ── Rollback bookkeeping (design §6) — shared single copy. ──
        rb_success_bookkeeping(
            &state,
            identity,
            &resolved_model,
            deployment_id.as_deref(),
            &mut schedule_policy,
            &rollback_from,
            rollback_stage.as_ref(),
            &rollback_hops,
            rb_capable,
            kv_hit_blocks,
            trace_guard.as_ref(),
            &rollback_serving_model,
        );
        if let Some(g) = trace_guard.as_ref() {
            stamp_provider_attribution(
                g,
                provider.provider_type(),
                deployment_id.as_deref(),
                provider
                    .models()
                    .first()
                    .map_or(inflight_model.as_str(), String::as_str),
            );
        }

        let duration_ms = start.elapsed().as_millis() as i32;
        let usage = response.usage.as_ref();
        let input_tokens = usage.map(|u| u.prompt_tokens as i32);
        let output_tokens = usage.map(|u| u.completion_tokens as i32);
        if let Some(g) = trace_guard.as_ref() {
            stamp_gen_ai_usage_attrs(g, &PreferredUsage::from_response_usage(usage));
        }
        let provider_cached = usage
            .and_then(|u| u.prompt_tokens_details.as_ref())
            .and_then(|d| d.cached_tokens);
        plan_charge.settle(
            input_tokens.unwrap_or(0) as u64,
            provider_cached.unwrap_or(0) as u64,
            output_tokens.unwrap_or(0) as u64,
            None,
        );
        let cached_tokens = provider_cached.map(|c| c as i64);

        state.agent_stats.record("/v1/responses");
        if let Some(ref did) = deployment_id {
            state.request_rate.record(did, &inflight_model);
        }

        log_request(
            state.log_writer.as_deref(),
            RequestLog {
                request_id: Some(request_id),
                key_hash: identity.key_hash.clone(),
                key_name: identity.key_name.clone(),
                key_alias: identity.key_alias.clone(),
                team_id: identity.team_id.clone(),
                model: model.clone(),
                model_name: Some(inflight_model.clone()),
                api_path: "/v1/responses".to_string(),
                is_stream: false,
                status_code: 200,
                error_type: None,
                error_message: None,
                input_tokens,
                output_tokens,
                duration_ms: Some(duration_ms),
                ttft_ms: None,
                deployment_id,
                client_ip: Some(client_ip.clone()),
                cached_tokens,
                schedule_policy: schedule_policy.clone(),
                kv_hit_blocks,
                kv_input_blocks,
                trie_blocks,
                trie_max_blocks,
                request_tokens: request_bytes,
                queue_wait_ms,
                user_tags: user_tags.clone(),
            },
        );
        state.agent_stats.record_tokens(
            "/v1/responses",
            input_tokens.unwrap_or(0) as u64,
            output_tokens.unwrap_or(0) as u64,
        );

        // Conversion path returns our typed ResponseObject.
        let response_object = openai_chat_to_responses_with_custom_tools(
            &response,
            &model,
            &response_id,
            created_at,
            &custom_tool_names,
        );
        if let Some(g) = trace_guard.as_ref() {
            stamp_responses_nonstream_metadata(g, &response, &response_object);
        }
        let responses_value: serde_json::Value =
            serde_json::to_value(&response_object).unwrap_or(serde_json::Value::Null);

        // Assembled response body — ONE Arc shared by the prompt log entry
        // and the trace span; built when either channel wants it so trace
        // body capture works with the prompt log off or the key excluded.
        let resp_arc: Option<Arc<serde_json::Value>> =
            if prompt_log_sender.is_some() || (trace_cfg.enabled && trace_cfg.capture_body) {
                Some(Arc::new(responses_value.clone()))
            } else {
                None
            };
        // Prompt log (non-stream): emit Request-phase then Response-phase
        // with the assembled ResponseObject — mirrors the chat-completions
        // non-stream path. Stream requests are wrapped by PromptLogStream in
        // the branch above; without this, non-stream /v1/responses requests
        // produced zero prompt-log entries.
        if let Some(sender) = prompt_log_sender {
            if let Some(req_body) = prompt_log_req_body {
                let request_entry = PromptLogEntry::new_request(
                    prompt_log_rid.as_deref().unwrap_or_default(),
                    prompt_log_trace_id.clone(),
                    &identity.key_hash,
                    identity.key_alias.as_deref(),
                    identity.team_alias.as_deref(),
                    prompt_log_model.as_deref().unwrap_or_default(),
                    "/v1/responses",
                    false,
                    req_body,
                    Some(client_ip.as_str()),
                    prompt_log_headers.clone(),
                );
                let _ = sender.try_send(request_entry.clone());
                let mut response_entry = PromptLogEntry::new_response_from(&request_entry);
                if let Some(ra) = resp_arc.clone() {
                    response_entry.set_response(ra);
                }
                if let Some(cap) = prompt_log_pl_raw_capture.as_ref() {
                    response_entry
                        .set_raw_exchange(cap.take_request_body(), cap.take_response_body());
                }
                // Rollback evidence (debug channel): first failure +
                // per-hop errors, only when the chain fired.
                if let Some(rb) =
                    rollback_prompt_log_json(rollback_first_error.as_deref(), &rollback_hops)
                {
                    response_entry.set_rollback(std::sync::Arc::new(rb));
                }
                response_entry.set_status(200, duration_ms as u64);
                let _ = sender.try_send(response_entry);
            }
        }
        // Span sees the same Arc — zero-copy body single-source.
        if let (Some(g), Some(ra)) = (trace_guard.as_ref(), resp_arc) {
            if trace_cfg.capture_body {
                g.set_llm_response(ra, trace_cfg.max_body_bytes);
            }
        }

        // P1 persist (non-stream): awaited on purpose — the OpenAI contract
        // makes the id retrievable/continuable as soon as POST returns.
        if let Some(ctx) = persist_ctx {
            let status = responses_value["status"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            if status == "completed" || status == "incomplete" {
                let turn = ctx.into_turn(
                    &status,
                    responses_value["output"]
                        .as_array()
                        .cloned()
                        .unwrap_or_default(),
                    responses_value.clone(),
                );
                if let Err(e) = state.response_store.persist_turn(turn).await {
                    tracing::warn!("responses store persist failed: {e}");
                }
            }
        }

        let mut resp = Json(responses_value).into_response();
        if let Some(v) = dropped_header {
            if let Ok(hv) = axum::http::HeaderValue::from_str(&v) {
                resp.headers_mut().insert("x-boom-dropped-tools", hv);
            }
        }
        Ok(resp)
    }
}

/// Convert an OpenAI stream into Responses SSE events via the transcoder +
/// channel. Sends response.created/in_progress first (the wire contract
/// promises them before any upstream token), then one event batch per chunk;
/// upstream errors become in-stream response.failed; the stream always ends
/// on a terminal event with no `[DONE]` sentinel.
///
/// P1: after the terminal event the turn is checkpointed (the transcoder
/// owns the final output items) — including failed turns and client
/// disconnects: `response.created` hands the id out on the wire, and every
/// client-visible id must land in the store or the next
/// previous_response_id 404s with an id the gateway itself minted.
fn sse_stream_from_responses_chat_stream(
    stream: ChatStream,
    model: String,
    response_id: String,
    created_at: u64,
    usage: UsageTracker,
    persist: Option<ResponsesPersistCtx>,
    store: Arc<boom_responses::ResponseStore>,
    stream_meta: StreamMetaTracker,
) -> impl futures::Stream<Item = Result<SseItem, Infallible>> {
    let (tx, rx) = tokio::sync::mpsc::channel::<SseItem>(64);

    tokio::spawn(async move {
        let mut transcoder = ResponsesStreamTranscoder::new(&model, &response_id, created_at);
        note_stream_response_id(&stream_meta, &response_id);
        let mut stream = std::pin::pin!(stream);
        // NO early return may skip the persist tail. `client_gone` marks a
        // mid-stream disconnect: close items locally (events discarded) so
        // the turn still reaches a terminal status and gets checkpointed.
        let mut client_gone = false;

        for ev in transcoder.begin() {
            let item = SseItem {
                event: Event::default().event(&ev.event).data(&ev.data),
                json_data: ev.data,
                chat_chunk: None,
            };
            if tx.send(item).await.is_err() {
                client_gone = true;
                break;
            }
        }

        if !client_gone {
            while let Some(result) = stream.next().await {
                match result {
                    Ok(chunk) => {
                        note_stream_chunk_meta(&stream_meta, &chunk);
                        if let Some(ref u) = chunk.usage {
                            if let Ok(mut g) = usage.lock() {
                                g.note_chunk_usage(u);
                            }
                        }
                        for ev in transcoder.transcode(&chunk) {
                            let item = SseItem {
                                event: Event::default().event(&ev.event).data(&ev.data),
                                json_data: ev.data,
                                chat_chunk: None,
                            };
                            if tx.send(item).await.is_err() {
                                client_gone = true;
                                break;
                            }
                        }
                        if client_gone {
                            break;
                        }
                    }
                    Err(e) => {
                        note_stream_error(&stream_meta, e.error_type(), e.to_string());
                        tracing::error!("SSE stream error (Responses): {}", e);
                        for ev in transcoder.fail(&e) {
                            let item = SseItem {
                                event: Event::default().event(&ev.event).data(&ev.data),
                                json_data: ev.data,
                                chat_chunk: None,
                            };
                            let _ = tx.send(item).await;
                        }
                        break; // failed terminal — fall through to the persist tail
                    }
                }
            }
        }

        if !client_gone {
            for ev in transcoder.drain() {
                let item = SseItem {
                    event: Event::default().event(&ev.event).data(&ev.data),
                    json_data: ev.data,
                    chat_chunk: None,
                };
                // No client_gone flag here: drain() is eager, so the
                // transcoder already reached its terminal state — dropping
                // the remaining events can't strand the persist tail.
                if tx.send(item).await.is_err() {
                    break; // client gone — persist tail still runs below
                }
            }
        } else {
            // Client vanished after response.created exposed the id — the
            // checkpoint must still exist (the events themselves are moot).
            let _ = transcoder.drain();
        }

        // Terminal event sent — checkpoint the turn. Failed turns are
        // checkpointed too: the client was handed this round's id in the
        // response.failed event, so the id MUST stay resolvable — otherwise
        // the next previous_response_id 404s with an id the gateway itself
        // returned (the real-LLM chain-break trap).
        if let (Some(ctx), Some(final_obj)) = (persist, transcoder.final_response_object()) {
            let status = final_obj["status"].as_str().unwrap_or_default().to_string();
            if status == "completed" || status == "incomplete" || status == "failed" {
                let response_id = ctx.response_id.clone();
                let output_items = final_obj["output"].as_array().cloned().unwrap_or_default();
                let turn = ctx.into_turn(&status, output_items, final_obj.clone());
                if let Err(e) = store.persist_turn(turn).await {
                    tracing::warn!(
                        response_id = %response_id,
                        error = %e,
                        "responses store persist failed (stream) — next previous_response_id will 404"
                    );
                }
            }
        }
    });

    tokio_stream::wrappers::ReceiverStream::new(rx).map(Ok)
}

/// Full SSE body for "created already promised, upstream call failed": an
/// in-stream response.failed per Response.md §6.5 rule 2. HTTP 200 — the SSE
/// stream has started, so the failure must not surface as a late HTTP error.
/// Also returns the final failed Response object so the caller can checkpoint
/// the turn (the client chains on this id).
fn responses_failed_sse(
    model: &str,
    response_id: &str,
    created_at: u64,
    e: &GatewayError,
) -> (axum::response::Response, serde_json::Value) {
    let mut transcoder = ResponsesStreamTranscoder::new(model, response_id, created_at);
    let mut body = String::new();
    for ev in transcoder.begin().into_iter().chain(transcoder.fail(e)) {
        body.push_str(&format!("event: {}\ndata: {}\n\n", ev.event, ev.data));
    }
    let final_obj = transcoder
        .final_response_object()
        .cloned()
        .unwrap_or_else(|| serde_json::json!({ "id": response_id, "status": "failed" }));
    let mut response = body.into_response();
    response.headers_mut().insert(
        axum::http::header::CONTENT_TYPE,
        "text/event-stream".parse().unwrap(),
    );
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        "no-cache".parse().unwrap(),
    );
    (response, final_obj)
}

// ============================================================
// Responses Error Response (OpenAI error shape)
// ============================================================

pub struct ResponsesErrorReply(pub GatewayError);

impl IntoResponse for ResponsesErrorReply {
    fn into_response(self) -> axum::response::Response {
        let status = axum::http::StatusCode::from_u16(self.0.status_code())
            .unwrap_or(axum::http::StatusCode::INTERNAL_SERVER_ERROR);
        let body = openai_error_body(&self.0);
        let mut response = (status, Json(body)).into_response();
        if let GatewayError::RateLimitExceeded {
            retry_after_secs: Some(secs),
            ..
        } = self.0
        {
            response.headers_mut().insert(
                axum::http::header::RETRY_AFTER,
                secs.to_string().parse().unwrap(),
            );
        }
        response
    }
}

impl From<GatewayError> for ResponsesErrorReply {
    fn from(e: GatewayError) -> Self {
        ResponsesErrorReply(e)
    }
}

// ============================================================
// Responses P1: persistence context + retrieval
// ============================================================

/// Everything needed to checkpoint one completed turn. Assembled at handler
/// start (when the store is enabled and `store != false`), consumed at
/// completion: non-stream after the response is built, stream after the
/// terminal event (the transcoder owns the final output items).
struct ResponsesPersistCtx {
    response_id: String,
    previous_response_id: Option<String>,
    key_hash: String,
    model: String,
    instructions: Option<String>,
    tools: Option<Vec<serde_json::Value>>,
    /// Rehydrated prior-turn items (empty without previous_response_id).
    history_items: Vec<serde_json::Value>,
    /// The current turn's input items (normalized Responses shape).
    input_items: Vec<serde_json::Value>,
    ttl_secs: u64,
    max_history_items: usize,
}

impl ResponsesPersistCtx {
    /// Next-turn checkpoint = prior history ‖ current input ‖ current output.
    fn into_turn(
        self,
        status: &str,
        output_items: Vec<serde_json::Value>,
        response_json: serde_json::Value,
    ) -> boom_responses::PersistTurn {
        let mut items = self.history_items;
        items.extend(self.input_items);
        items.extend(output_items);
        boom_responses::PersistTurn {
            response_id: self.response_id,
            previous_response_id: self.previous_response_id,
            key_hash: self.key_hash,
            model: self.model,
            instructions: self.instructions,
            tools: self.tools,
            items,
            status: status.to_string(),
            response_json,
            ttl_secs: self.ttl_secs,
            max_history_items: self.max_history_items,
        }
    }
}

/// GET /v1/responses/{id} — retrieve a stored response. Scoped to the
/// requesting key: missing, expired, `store:false`, and cross-key ids are one
/// uniform 404 (no existence leak). Store disabled → also 404.
pub async fn get_response(
    State(state): State<AppState>,
    auth: RequiredAuth,
    axum::extract::Path(response_id): axum::extract::Path<String>,
) -> Result<axum::response::Response, ResponsesErrorReply> {
    let identity = auth.identity();
    match state
        .response_store
        .get(&response_id, &identity.key_hash)
        .await
    {
        Ok(Some(json)) => Ok(Json(json).into_response()),
        Ok(None) => Err(ResponsesErrorReply(GatewayError::ResponseNotFound(
            response_id,
        ))),
        // Disabled is the documented uniform-404 case (no existence leak),
        // not a 500 — matches the doc comment on this handler.
        Err(boom_responses::ResponseStoreError::Disabled) => Err(ResponsesErrorReply(
            GatewayError::ResponseNotFound(response_id),
        )),
        Err(e) => Err(ResponsesErrorReply(GatewayError::InternalError(format!(
            "response store: {e}"
        )))),
    }
}

/// Prompt-log extractor for Responses SSE events: captures text deltas (and
/// tool-call argument deltas as content) from the event stream. Any event
/// carrying a `response` object exposes the gateway-minted `resp_` id (the
/// one the client chains on with previous_response_id) — captured into the
/// slot for the enricher stamp.
fn sse_responses_extractor(
    response_id_slot: StreamedResponseIdSlot,
) -> impl FnMut(&Result<SseItem, Infallible>) -> Option<boom_promptlog::ChunkDelta> + Unpin {
    use boom_promptlog::ChunkDelta;
    move |item: &Result<SseItem, Infallible>| match item {
        Ok(sse_item) => {
            let raw = sse_item.json_data.as_str();
            if raw.is_empty() || raw == "[DONE]" {
                return None;
            }
            let v: serde_json::Value = match serde_json::from_str(raw) {
                Ok(v) => v,
                Err(_) => return None,
            };
            if let Some(id) = v.pointer("/response/id").and_then(|i| i.as_str()) {
                note_streamed_response_id(&response_id_slot, id);
            }
            match v.get("type").and_then(|t| t.as_str()).unwrap_or("") {
                "response.output_text.delta" => Some(ChunkDelta {
                    content: v.get("delta").and_then(|d| d.as_str()).map(String::from),
                    finish_reason: None,
                    usage: None,
                    error: None,
                    ..Default::default()
                }),
                "response.function_call_arguments.delta" => Some(ChunkDelta {
                    content: v.get("delta").and_then(|d| d.as_str()).map(String::from),
                    finish_reason: None,
                    usage: None,
                    error: None,
                    ..Default::default()
                }),
                // Mid-stream upstream failure: the failed terminal carries an
                // error object — surface it as the failure sentinel so the
                // wrapper logs 5xx + the error code instead of the
                // CLIENT_DISCONNECTED mislabel (same class as the completed/
                // incomplete fix above).
                "response.failed" => {
                    let error = v
                        .pointer("/response/error")
                        .cloned()
                        .filter(|e| !e.is_null());
                    Some(ChunkDelta {
                        content: None,
                        finish_reason: None,
                        usage: None,
                        error,
                        ..Default::default()
                    })
                }
                // Terminal events must surface a finish_reason — otherwise
                // PromptLogStream never marks StreamEnd::Finished and every
                // completed /v1/responses stream logs 499 CLIENT_DISCONNECTED
                // (the conservative mislabel; full content+usage was right
                // there in the entry).
                "response.completed" => {
                    let usage = v
                        .pointer("/response/usage")
                        .cloned()
                        .filter(|u| !u.is_null());
                    Some(ChunkDelta {
                        content: None,
                        finish_reason: Some("stop".to_string()),
                        usage,
                        error: None,
                        ..Default::default()
                    })
                }
                "response.incomplete" => {
                    let usage = v
                        .pointer("/response/usage")
                        .cloned()
                        .filter(|u| !u.is_null());
                    // Map the Responses incomplete reason onto the chat
                    // finish_reason vocabulary (max_output_tokens → length).
                    let reason = v
                        .pointer("/response/incomplete_details/reason")
                        .and_then(|r| r.as_str())
                        .map(String::from)
                        .map(|r| {
                            if r == "max_output_tokens" {
                                "length".to_string()
                            } else {
                                r
                            }
                        });
                    // incomplete IS terminal even without a reason — default
                    // to "length" so the wrapper marks Finished, not Truncated.
                    Some(ChunkDelta {
                        content: None,
                        finish_reason: Some(reason.unwrap_or_else(|| "length".to_string())),
                        usage,
                        error: None,
                        ..Default::default()
                    })
                }
                _ => None,
            }
        }
        Err(_) => None,
    }
}

// ============================================================
// SSE Content Extraction for Prompt Log
// ============================================================

/// Newtype that pairs an axum SSE Event with its raw JSON data string.
/// This allows PromptLogStream to extract content without depending on axum
/// (axum 0.8 Event does not expose a public data getter).
struct SseItem {
    event: Event,
    json_data: String,
    /// The typed chunk this item's json_data was serialized from — set only
    /// on the OpenAI chat path (`sse_stream_from_chat_stream`). Lets the
    /// prompt-log extractor read fields directly instead of re-parsing the
    /// JSON string. `ChatStreamChunk` is a closed type (unknown upstream
    /// fields are dropped at provider parse time), so the typed fields carry
    /// exactly the information re-parsing json_data would find. `None` on
    /// error-body, `[DONE]`, and transcoder-minted items — those still go
    /// through the json_data path.
    chat_chunk: Option<ChatStreamChunk>,
}

/// Convert a stream of `Result<SseItem, Infallible>` into `Result<Event, Infallible>`
/// for consumption by `Sse::new()`.
fn sse_item_to_event<S>(stream: S) -> impl futures::Stream<Item = Result<Event, Infallible>>
where
    S: futures::Stream<Item = Result<SseItem, Infallible>>,
{
    use futures::StreamExt;
    stream.map(|item| item.map(|sse_item| sse_item.event))
}

/// Shared slot carrying the streamed response's real id from the extractor
/// closure (which parses every chunk) to the entry enricher (which runs after
/// `PromptLogStream`'s Drop assembled the response). The gateway request uuid
/// the wrapper stamps as a placeholder gets overwritten with the id the
/// client actually saw — mirroring the non-streaming path, which logs the
/// provider response's id verbatim.
type StreamedResponseIdSlot = Arc<std::sync::Mutex<Option<String>>>;

fn new_streamed_response_id_slot() -> StreamedResponseIdSlot {
    Arc::new(std::sync::Mutex::new(None))
}

/// Record the first non-empty id a chunk exposes (OpenAI repeats the same
/// `chatcmpl-…` on every chunk; Anthropic/Responses carry it on the opening
/// event) — first-wins, later chunks are no-ops.
fn note_streamed_response_id(slot: &StreamedResponseIdSlot, id: &str) {
    if id.is_empty() {
        return;
    }
    let mut g = slot.lock().unwrap();
    if g.is_none() {
        *g = Some(id.to_string());
    }
}

/// Enricher half of the slot protocol: stamp the captured id onto the
/// assembled response's `id` field. No-op when no chunk carried one (stream
/// truncated before the first chunk, or a provider that puts no id on
/// chunks) — the wrapper's request-uuid placeholder then stands.
fn stamp_streamed_response_id(
    slot: StreamedResponseIdSlot,
) -> impl Fn(&mut PromptLogEntry) + Send + Sync + 'static {
    move |entry| {
        let Some(id) = slot.lock().ok().and_then(|mut g| g.take()) else {
            return;
        };
        if let Some(resp) = entry.response.as_mut() {
            let r = Arc::make_mut(resp);
            if let Some(obj) = r.as_object_mut() {
                obj.insert("id".to_string(), serde_json::Value::String(id));
            }
        }
    }
}

/// Returns a closure that extracts raw JSON data from an SSE stream item.
/// The upstream `chatcmpl-…` id (repeated on every OpenAI-shaped chunk) is
/// captured into the slot for the enricher stamp — the assembled response
/// then carries the provider id, matching the non-stream log.
fn sse_raw_data_extractor(
    response_id_slot: StreamedResponseIdSlot,
) -> impl FnMut(&Result<SseItem, Infallible>) -> Option<boom_promptlog::ChunkDelta> + Unpin {
    // `ToolCallDelta` is reached through its defining module — this task
    // deliberately keeps its diff to stream.rs and routes.rs.
    use boom_promptlog::stream::ToolCallDelta;
    use boom_promptlog::ChunkDelta;
    // OpenAI SSE chunks have shape `{"choices": [{"delta": {"content": "..."}, "finish_reason": ...}], "usage": {...}}`.
    // We parse the raw SSE `data:` payload and pull out content / finish_reason / usage.
    // For non-OpenAI chunks (or malformed JSON), return None — the wrapper just
    // won't accumulate from that chunk, no harm done.
    move |item: &Result<SseItem, Infallible>| match item {
        Ok(sse_item) => {
            // Typed fast path: `chat_chunk` is attached exactly where
            // `json_data` is that chunk's re-serialization, so every field
            // the JSON path below would parse back out is already in hand.
            // Error bodies, `[DONE]`, and transcoder-minted items carry no
            // chunk and keep the full JSON path (error sentinel lives there).
            if let Some(chunk) = &sse_item.chat_chunk {
                note_streamed_response_id(&response_id_slot, &chunk.id);
                let choice = chunk.choices.first();
                let delta = choice.map(|c| &c.delta);
                let tool_calls = delta
                    .and_then(|d| d.tool_calls.as_ref())
                    .map(|calls| {
                        calls
                            .iter()
                            .map(|call| ToolCallDelta {
                                index: call.index as u64,
                                id: call.id.clone(),
                                name: call.function.as_ref().and_then(|f| f.name.clone()),
                                arguments: call.function.as_ref().and_then(|f| f.arguments.clone()),
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                return Some(ChunkDelta {
                    content: delta.and_then(|d| d.content.clone()),
                    finish_reason: choice.and_then(|c| c.finish_reason.clone()),
                    usage: chunk
                        .usage
                        .as_ref()
                        .map(|u| serde_json::to_value(u).unwrap_or_default()),
                    error: None,
                    reasoning: delta.and_then(|d| d.reasoning_content.clone()),
                    tool_calls,
                });
            }
            let raw = sse_item.json_data.as_str();
            if raw.is_empty() || raw == "[DONE]" {
                return None;
            }
            let v: serde_json::Value = match serde_json::from_str(raw) {
                Ok(v) => v,
                Err(_) => return None,
            };
            if let Some(id) = v.get("id").and_then(|i| i.as_str()) {
                note_streamed_response_id(&response_id_slot, id);
            }
            // In-stream error event ({"error": {...}}, no choices/finish/usage):
            // surface as the failure sentinel — otherwise the stream ends
            // marker-less and Drop mislabels a real upstream failure as 499
            // CLIENT_DISCONNECTED.
            if v.get("error").is_some_and(serde_json::Value::is_object) {
                let err = &v["error"];
                return Some(ChunkDelta {
                    content: None,
                    finish_reason: None,
                    usage: None,
                    error: Some(serde_json::json!({
                        "code": err.get("type").or_else(|| err.get("code"))
                            .and_then(|c| c.as_str()).unwrap_or("upstream_error"),
                        "message": err.get("message").and_then(|m| m.as_str()).unwrap_or(""),
                    })),
                    ..Default::default()
                });
            }
            let choices = v.get("choices").and_then(|c| c.as_array());
            let first_choice = choices.and_then(|c| c.first());
            let delta = first_choice.and_then(|c| c.get("delta"));
            let content = delta
                .and_then(|d| d.get("content"))
                .and_then(|c| c.as_str())
                .map(|s| s.to_string());
            let reasoning = delta
                .and_then(|d| d.get("reasoning_content").or_else(|| d.get("reasoning")))
                .and_then(|r| r.as_str())
                .map(|s| s.to_string());
            let tool_calls = delta
                .and_then(|d| d.get("tool_calls"))
                .and_then(|c| c.as_array())
                .map(|calls| {
                    calls
                        .iter()
                        .enumerate()
                        .map(|(position, call)| ToolCallDelta {
                            index: call
                                .get("index")
                                .and_then(|i| i.as_u64())
                                .unwrap_or(position as u64),
                            id: call.get("id").and_then(|i| i.as_str()).map(String::from),
                            name: call
                                .pointer("/function/name")
                                .and_then(|n| n.as_str())
                                .map(String::from),
                            arguments: call
                                .pointer("/function/arguments")
                                .and_then(|a| a.as_str())
                                .map(String::from),
                        })
                        .collect()
                })
                .unwrap_or_default();
            let finish_reason = first_choice
                .and_then(|c| c.get("finish_reason"))
                .and_then(|f| f.as_str())
                .map(|s| s.to_string());
            let usage = v.get("usage").cloned();
            Some(ChunkDelta {
                content,
                finish_reason,
                usage,
                error: None,
                reasoning,
                tool_calls,
            })
        }
        Err(_) => None,
    }
}

/// Returns a closure that extracts content / stop_reason / usage from
/// Anthropic-format SSE chunks. Used on the `/v1/messages` path where the
/// stream has been transcoded to Anthropic shape by `AnthropicStreamTranscoder`.
///
/// Anthropic chunk types we care about:
/// - `content_block_delta` with `delta.type=="text_delta"` → `delta.text`
/// - `content_block_delta` with `delta.type=="thinking_delta"` → `delta.thinking`
///   (recorded as a `--- thinking ---` block; user opted to keep it in the
///   accumulated content so model reasoning is recoverable from prompt log)
/// - `message_delta` → `delta.stop_reason` + `usage`
/// - `message_start` → `message.usage.input_tokens` (for prompt-tokens capture
///   when the upstream doesn't include them in the final message_delta); the
///   `message.id` (transcoder-minted, the one the client sees) is captured
///   into the slot for the enricher stamp
///
/// Other chunk types (content_block_start/stop, message_stop, ping) return
/// None — the wrapper just skips them.
fn sse_anthropic_extractor(
    response_id_slot: StreamedResponseIdSlot,
) -> impl FnMut(&Result<SseItem, Infallible>) -> Option<boom_promptlog::ChunkDelta> + Unpin {
    use boom_promptlog::ChunkDelta;
    // Toggle so the prompt log shows model thinking as a distinct block
    // instead of blending it into the user-facing text.
    static THINKING_OPEN: &str = "\n--- thinking ---\n";
    static THINKING_CLOSE: &str = "\n--- response ---\n";
    let mut in_thinking = false;
    move |item: &Result<SseItem, Infallible>| match item {
        Ok(sse_item) => {
            let raw = sse_item.json_data.as_str();
            if raw.is_empty() || raw == "[DONE]" {
                return None;
            }
            let v: serde_json::Value = match serde_json::from_str(raw) {
                Ok(v) => v,
                Err(_) => return None,
            };
            let chunk_type = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
            match chunk_type {
                // Anthropic mid-stream error event: surface as the failure
                // sentinel (same mislabel fix as the chat/responses paths).
                "error" => {
                    let err = v
                        .get("error")
                        .cloned()
                        .unwrap_or_else(|| serde_json::json!({}));
                    Some(ChunkDelta {
                        content: None,
                        finish_reason: None,
                        usage: None,
                        error: Some(serde_json::json!({
                            "code": err.get("type").and_then(|t| t.as_str()).unwrap_or("upstream_error"),
                            "message": err.get("message").and_then(|m| m.as_str()).unwrap_or(""),
                        })),
                        ..Default::default()
                    })
                }
                "content_block_delta" => {
                    let delta = v.get("delta");
                    let delta_type = delta
                        .and_then(|d| d.get("type"))
                        .and_then(|t| t.as_str())
                        .unwrap_or("");
                    let (text, marker_open, marker_close) = match delta_type {
                        "text_delta" => (
                            delta.and_then(|d| d.get("text")).and_then(|t| t.as_str()),
                            None,
                            if std::mem::replace(&mut in_thinking, false) {
                                Some(THINKING_CLOSE)
                            } else {
                                None
                            },
                        ),
                        "thinking_delta" => (
                            delta
                                .and_then(|d| d.get("thinking"))
                                .and_then(|t| t.as_str()),
                            if !std::mem::replace(&mut in_thinking, true) {
                                Some(THINKING_OPEN)
                            } else {
                                None
                            },
                            None,
                        ),
                        _ => return None,
                    };
                    let content = match (marker_open, text, marker_close) {
                        (Some(open), Some(t), Some(close)) => format!("{}{}{}", open, t, close),
                        (Some(open), Some(t), None) => format!("{}{}", open, t),
                        (None, Some(t), Some(close)) => format!("{}{}", t, close),
                        (None, Some(t), None) => t.to_string(),
                        _ => return None,
                    };
                    Some(ChunkDelta {
                        content: Some(content),
                        finish_reason: None,
                        usage: None,
                        error: None,
                        ..Default::default()
                    })
                }
                "message_delta" => {
                    let stop_reason = v
                        .get("delta")
                        .and_then(|d| d.get("stop_reason"))
                        .and_then(|s| s.as_str())
                        .map(|s| s.to_string());
                    let usage = v.get("usage").cloned();
                    // Close an in-flight thinking block before the message ends
                    // so the log doesn't leave an unterminated marker.
                    let trailing_close = if std::mem::replace(&mut in_thinking, false) {
                        Some(THINKING_CLOSE.to_string())
                    } else {
                        None
                    };
                    match (trailing_close, stop_reason.as_ref(), usage.as_ref()) {
                        (Some(c), _, _) => Some(ChunkDelta {
                            content: Some(c),
                            finish_reason: stop_reason,
                            usage,
                            error: None,
                            ..Default::default()
                        }),
                        (_, Some(_), _) | (_, _, Some(_)) => Some(ChunkDelta {
                            content: None,
                            finish_reason: stop_reason,
                            usage,
                            error: None,
                            ..Default::default()
                        }),
                        _ => None,
                    }
                }
                "message_start" => {
                    // message_start carries the message id (minted by the
                    // transcoder — the one the client sees and can reference)
                    // plus input_tokens; the id goes to the slot for the
                    // enricher stamp, the usage surfaces for prompt-tokens
                    // capture. The terminal message_delta may overwrite the
                    // usage with the final count, which is fine.
                    if let Some(id) = v.pointer("/message/id").and_then(|i| i.as_str()) {
                        note_streamed_response_id(&response_id_slot, id);
                    }
                    let usage = v.get("message").and_then(|m| m.get("usage")).cloned();
                    if usage.is_some() {
                        Some(ChunkDelta {
                            content: None,
                            finish_reason: None,
                            usage,
                            error: None,
                            ..Default::default()
                        })
                    } else {
                        None
                    }
                }
                _ => None,
            }
        }
        Err(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        build_gateway_headers, compose_gateway_headers, done_sse_item, extract_user_tags,
        forward_client_headers, insert_header_ci, is_vip_key, mark_trace_error,
        new_streamed_response_id_slot, note_stream_chunk_meta, note_stream_response_id,
        parse_traceparent, preferred_stream_usage, sse_anthropic_extractor, sse_raw_data_extractor,
        sse_stream_from_chat_stream, stamp_gen_ai_request_params, stamp_gen_ai_usage_attrs,
        stamp_provider_attribution, stamp_response_metadata, stamp_responses_nonstream_metadata,
        stamp_streamed_response_id, stream_failure_sink, stream_finish_reasons,
        trace_export_eligible, upstream_child_trace_context, LoggedStream, PreferredUsage,
        StreamMetaState, StreamMetaTracker, UsageTracker, UsageTrackerState, UserTags,
    };
    use axum::http::{HeaderMap, HeaderName, HeaderValue};
    use boom_core::trace::SpanAttributeValue;
    use boom_core::types::{
        ChatStream, ChatStreamChunk, FunctionCallDelta, MessageRole, PromptTokensDetails,
        StreamChoice, StreamDelta, StreamUsage, ToolCallDelta, Usage,
    };
    use boom_core::GatewayError;
    use boom_core::TraceApi;
    use boom_promptlog::{LogPhase, PromptLogEntry, PromptLogStream};
    use futures::StreamExt;
    use serde_json::json;
    use std::convert::Infallible;
    use std::sync::Arc;

    #[test]
    fn vip_true_in_metadata() {
        let meta = json!({"vip": true});
        assert!(is_vip_key(&meta));
    }

    #[test]
    fn vip_false_in_metadata() {
        let meta = json!({"vip": false});
        assert!(!is_vip_key(&meta));
    }

    fn test_identity() -> boom_core::types::AuthIdentity {
        boom_core::types::AuthIdentity {
            key_hash: "k".to_string(),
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
        }
    }

    fn w3c_with_trace_id(trace_id: [u8; 16]) -> boom_trace::W3cContext {
        boom_trace::W3cContext {
            trace_id,
            parent_span_id: [0u8; 8],
            sampled: false,
            trace_state: String::new(),
        }
    }

    #[test]
    fn trace_export_eligible_missing_context_follows_switch() {
        let mut cfg = boom_config::TraceConfig {
            enabled: true,
            ..Default::default()
        };
        cfg.export_without_traceparent = false;
        assert!(!trace_export_eligible(&cfg, None));
        cfg.export_without_traceparent = true;
        assert!(trace_export_eligible(&cfg, None));
    }

    #[test]
    fn trace_export_eligible_valid_context_ignores_switch_and_uses_filter() {
        let w3c = w3c_with_trace_id([0xab; 16]);
        for switch in [false, true] {
            let matching = boom_config::TraceConfig {
                enabled: true,
                export_without_traceparent: switch,
                report_filter: boom_config::TraceFilterConfig {
                    tracestate_keys: Vec::new(),
                    trace_id_regex: Some("^ab".to_string()),
                },
                ..Default::default()
            };
            assert!(trace_export_eligible(&matching, Some(&w3c)));

            let mismatched = boom_config::TraceConfig {
                enabled: true,
                export_without_traceparent: switch,
                report_filter: boom_config::TraceFilterConfig {
                    tracestate_keys: Vec::new(),
                    trace_id_regex: Some("^cd".to_string()),
                },
                ..Default::default()
            };
            assert!(!trace_export_eligible(&mismatched, Some(&w3c)));
        }
    }

    #[test]
    fn trace_export_eligible_disabled_is_always_false() {
        let cfg = boom_config::TraceConfig {
            enabled: false,
            export_without_traceparent: true,
            ..Default::default()
        };
        assert!(!trace_export_eligible(&cfg, None));
    }

    async fn state_from_yaml(yaml: &str) -> crate::state::AppState {
        let config: boom_config::Config = serde_yaml::from_str(yaml).expect("parse config yaml");
        crate::state::AppState::from_config(config, None)
            .await
            .expect("build AppState")
    }

    #[tokio::test]
    async fn trace_only_mode_still_captures_shared_body() {
        // Regression for the trace↔prompt-log decoupling: with the prompt log
        // off (and no blocklist rules), trace's enabled+capture_body must
        // still construct the shared body. The old gate starved trace of
        // body capture whenever the prompt log was disabled or excluded the
        // key.
        let state = state_from_yaml(
            r#"
server: { port: 18080 }
general_settings:
  master_key: __YOUR_API_KEY__
trace:
  enabled: true
  capture_body: true
"#,
        )
        .await;
        let prep = super::prepare_edge_request(
            &state,
            &test_identity(),
            &HeaderMap::new(),
            &json!({"model": "m", "messages": []}),
            "m",
            "/v1/chat/completions",
            false,
            "req-trace-only",
            "127.0.0.1",
            [None, None, None],
            std::time::Instant::now(),
        )
        .expect("prep ok");
        assert!(
            prep.body.is_some(),
            "trace-only mode must construct the shared body"
        );
        assert!(prep.req_body.is_none(), "prompt log stays off");
        assert!(!prep.prompt_log_should);
    }

    #[tokio::test]
    async fn all_channels_off_constructs_no_body() {
        // Zero overhead when no consumer wants the body.
        let state = state_from_yaml(
            r#"
server: { port: 18080 }
general_settings:
  master_key: __YOUR_API_KEY__
"#,
        )
        .await;
        let prep = super::prepare_edge_request(
            &state,
            &test_identity(),
            &HeaderMap::new(),
            &json!({"model": "m", "messages": []}),
            "m",
            "/v1/chat/completions",
            false,
            "req-all-off",
            "127.0.0.1",
            [None, None, None],
            std::time::Instant::now(),
        )
        .expect("prep ok");
        assert!(prep.body.is_none());
        assert!(prep.req_body.is_none());
    }

    #[tokio::test]
    async fn promptlog_excluded_key_does_not_starve_trace_body() {
        // promptlog's per-key exclusion list must only affect promptlog —
        // trace still gets the shared body for the same key.
        let state = state_from_yaml(
            r#"
server: { port: 18080 }
general_settings:
  master_key: __YOUR_API_KEY__
prompt_log:
  enabled: true
  excluded_keys: [k]
trace:
  enabled: true
  capture_body: true
"#,
        )
        .await;
        let prep = super::prepare_edge_request(
            &state,
            &test_identity(),
            &HeaderMap::new(),
            &json!({"model": "m", "messages": []}),
            "m",
            "/v1/chat/completions",
            false,
            "req-excluded",
            "127.0.0.1",
            [None, None, None],
            std::time::Instant::now(),
        )
        .expect("prep ok");
        assert!(!prep.prompt_log_should, "key is excluded from prompt log");
        assert!(prep.req_body.is_none());
        assert!(
            prep.body.is_some(),
            "trace body capture is key-exclusion-agnostic"
        );
    }

    fn user_tag_settings(headers: &[&str]) -> Vec<String> {
        headers.iter().map(|h| h.to_string()).collect()
    }

    fn headers_with(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.append(
                HeaderName::from_bytes(k.as_bytes()).unwrap(),
                HeaderValue::from_str(v).unwrap(),
            );
        }
        h
    }

    fn tags(a: Option<&str>, b: Option<&str>, c: Option<&str>) -> UserTags {
        [
            a.map(String::from),
            b.map(String::from),
            c.map(String::from),
        ]
    }

    #[test]
    fn user_tag_unconfigured_returns_all_none() {
        let headers = headers_with(&[("x-user-tag", "demo_user")]);
        assert_eq!(
            extract_user_tags(&user_tag_settings(&[]), &headers),
            tags(None, None, None)
        );
    }

    #[test]
    fn user_tag_lookup_is_case_insensitive() {
        // Config in canonical case, request header in another case — HTTP
        // header lookup is case-insensitive. Only the value is stored.
        let settings = user_tag_settings(&["X-User-Tag"]);
        let headers = headers_with(&[("x-USER-TAG", "demo_user")]);
        assert_eq!(
            extract_user_tags(&settings, &headers),
            tags(Some("demo_user"), None, None)
        );
    }

    #[test]
    fn user_tag_missing_header_leaves_slot_null() {
        let settings = user_tag_settings(&["X-User-Tag"]);
        let headers = headers_with(&[("x-other", "demo_peer")]);
        assert_eq!(
            extract_user_tags(&settings, &headers),
            tags(None, None, None)
        );
    }

    #[test]
    fn user_tag_blank_value_leaves_slot_null() {
        let settings = user_tag_settings(&["X-User-Tag"]);
        let headers = headers_with(&[("x-user-tag", "   ")]);
        assert_eq!(
            extract_user_tags(&settings, &headers),
            tags(None, None, None)
        );
    }

    #[test]
    fn user_tag_empty_config_string_leaves_slots_null() {
        let settings = user_tag_settings(&["  "]);
        let headers = headers_with(&[("x-user-tag", "demo_user")]);
        assert_eq!(
            extract_user_tags(&settings, &headers),
            tags(None, None, None)
        );
    }

    #[test]
    fn user_tag_joins_repeated_headers_with_comma() {
        let settings = user_tag_settings(&["X-User-Tag"]);
        let headers = headers_with(&[("x-user-tag", "demo_user"), ("x-user-tag", "demo_peer")]);
        assert_eq!(
            extract_user_tags(&settings, &headers),
            tags(Some("demo_user,demo_peer"), None, None)
        );
    }

    #[test]
    fn user_tag_multi_header_fills_slots_in_config_order() {
        // Slot i holds configured header i's value, regardless of header
        // arrival order.
        let settings = user_tag_settings(&["X-User-Tag", "X-Request-Id", "X-Trace-Id"]);
        let headers = headers_with(&[
            ("x-trace-id", "world"),
            ("x-user-tag", "hello"),
            ("x-request-id", "321"),
        ]);
        assert_eq!(
            extract_user_tags(&settings, &headers),
            tags(Some("hello"), Some("321"), Some("world"))
        );
    }

    #[test]
    fn user_tag_caps_at_three_configured_headers() {
        let settings = user_tag_settings(&["A-Hdr", "B-Hdr", "C-Hdr", "D-Hdr"]);
        let headers = headers_with(&[
            ("a-hdr", "1"),
            ("b-hdr", "2"),
            ("c-hdr", "3"),
            ("d-hdr", "4"),
        ]);
        assert_eq!(
            extract_user_tags(&settings, &headers),
            tags(Some("1"), Some("2"), Some("3"))
        );
    }

    #[test]
    fn user_tag_missing_middle_header_keeps_slot_stable() {
        // Slots are NOT compressed: a missing header leaves its slot NULL,
        // so later values stay in their configured positions.
        let settings = user_tag_settings(&["A-Hdr", "B-Hdr", "C-Hdr"]);
        let headers = headers_with(&[("a-hdr", "1"), ("c-hdr", "3")]);
        assert_eq!(
            extract_user_tags(&settings, &headers),
            tags(Some("1"), None, Some("3"))
        );
    }

    #[test]
    fn user_tag_truncates_long_value_at_256_bytes() {
        let settings = user_tag_settings(&["X-User-Tag"]);
        let long = "a".repeat(300);
        let headers = headers_with(&[("x-user-tag", long.as_str())]);
        assert_eq!(
            extract_user_tags(&settings, &headers),
            tags(Some(&"a".repeat(256)), None, None)
        );
    }

    #[test]
    fn user_tag_truncation_respects_char_boundary() {
        // 3-byte CJK chars: 86 chars = 258 bytes → truncate to ≤256 at a
        // char boundary → 85 chars = 255 bytes.
        let settings = user_tag_settings(&["X-User-Tag"]);
        let long = "中".repeat(86);
        let headers = headers_with(&[("x-user-tag", long.as_str())]);
        assert_eq!(
            extract_user_tags(&settings, &headers),
            tags(Some(&"中".repeat(85)), None, None)
        );
    }

    #[test]
    fn user_tag_invalid_config_header_name_leaves_slots_null() {
        // Spaces make an invalid header name — from_bytes rejects it.
        let settings = user_tag_settings(&["Bad Header Name"]);
        let headers = headers_with(&[("x-user-tag", "demo_user")]);
        assert_eq!(
            extract_user_tags(&settings, &headers),
            tags(None, None, None)
        );
    }

    #[test]
    fn vip_missing_from_metadata() {
        let meta = json!({"some_other_field": 123});
        assert!(!is_vip_key(&meta));
    }

    #[test]
    fn empty_object_metadata() {
        let meta = json!({});
        assert!(!is_vip_key(&meta));
    }

    #[test]
    fn null_metadata() {
        let meta = json!(null);
        assert!(!is_vip_key(&meta));
    }

    #[test]
    fn vip_is_string_not_bool() {
        let meta = json!({"vip": "true"});
        assert!(!is_vip_key(&meta), "string 'true' should not count as VIP");
    }

    #[test]
    fn vip_is_number_not_bool() {
        let meta = json!({"vip": 1});
        assert!(!is_vip_key(&meta), "numeric 1 should not count as VIP");
    }

    #[test]
    fn headers_enabled_vip_gives_100() {
        let headers = build_gateway_headers(true, true, "/v1/chat/completions", false);
        assert_eq!(
            headers.get("X-Gateway-Priority").map(String::as_str),
            Some("100")
        );
    }

    #[test]
    fn headers_enabled_normal_gives_0() {
        let headers = build_gateway_headers(false, true, "/v1/chat/completions", false);
        assert_eq!(
            headers.get("X-Gateway-Priority").map(String::as_str),
            Some("0")
        );
    }

    #[test]
    fn headers_disabled_vip_is_empty() {
        let headers = build_gateway_headers(true, false, "/v1/chat/completions", false);
        assert!(
            headers.is_empty(),
            "no header should be injected when disabled"
        );
    }

    #[test]
    fn headers_disabled_normal_is_empty() {
        let headers = build_gateway_headers(false, false, "/v1/chat/completions", false);
        assert!(
            headers.is_empty(),
            "no header should be injected when disabled"
        );
    }

    #[test]
    fn client_type_header_anthropic_on_messages() {
        let headers = build_gateway_headers(false, false, "/v1/messages", true);
        assert_eq!(
            headers.get("X-BooM-Client-Type").map(String::as_str),
            Some("anthropic"),
        );
    }

    #[test]
    fn client_type_header_anonymous_on_chat_completions() {
        let headers = build_gateway_headers(false, false, "/v1/chat/completions", true);
        assert_eq!(
            headers.get("X-BooM-Client-Type").map(String::as_str),
            Some("anonymous"),
        );
    }

    #[test]
    fn client_type_header_omitted_when_disabled() {
        let headers = build_gateway_headers(false, false, "/v1/messages", false);
        assert!(!headers.contains_key("X-BooM-Client-Type"));
    }

    /// Helper: build a HeaderMap from `(name, value)` pairs.
    fn header_map(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (n, v) in pairs {
            h.insert(
                HeaderName::from_bytes(n.as_bytes()).unwrap(),
                HeaderValue::from_str(v).unwrap(),
            );
        }
        h
    }

    #[test]
    fn forward_client_headers_empty_whitelist_forwards_nothing() {
        let client = header_map(&[("user-agent", "my-app/1.0"), ("x-custom", "abc")]);
        let out = forward_client_headers(&client, &[]);
        assert!(out.is_empty(), "empty whitelist must forward nothing");
    }

    #[test]
    fn forward_client_headers_whitelisted_name_is_forwarded() {
        let client = header_map(&[("user-agent", "my-app/1.0"), ("x-custom", "abc")]);
        let wl = vec!["user-agent".to_string()];
        let out = forward_client_headers(&client, &wl);
        assert_eq!(
            out.get("user-agent").map(String::as_str),
            Some("my-app/1.0")
        );
        assert!(
            !out.contains_key("x-custom"),
            "non-whitelisted header dropped"
        );
    }

    #[test]
    fn forward_client_headers_case_insensitive_match() {
        // Client sends `User-Agent` (mixed case); whitelist lists `user-agent`.
        let client = header_map(&[("User-Agent", "my-app/1.0")]);
        let wl = vec!["user-agent".to_string()];
        let out = forward_client_headers(&client, &wl);
        assert_eq!(
            out.get("user-agent").map(String::as_str),
            Some("my-app/1.0"),
            "header name matching must be case-insensitive"
        );
    }

    #[test]
    fn forward_client_headers_mixed_case_whitelist_entry_matches_and_preserves_spelling() {
        // Whitelist entry carries uppercase letters — must still match the
        // (pre-lowercased) incoming name, and the forwarded key keeps the
        // whitelist spelling. Regression: entries used verbatim never
        // matched, silently dropping the header.
        let client = header_map(&[("x-request-id", "req-123"), ("X-Custom-Header", "abc")]);
        let wl = vec!["X-Request-Id".to_string(), "x-custom-header".to_string()];
        let out = forward_client_headers(&client, &wl);
        assert_eq!(out.get("X-Request-Id").map(String::as_str), Some("req-123"));
        assert_eq!(out.get("x-custom-header").map(String::as_str), Some("abc"));
        assert_eq!(out.len(), 2, "both whitelisted headers must be forwarded");
    }

    #[test]
    fn forward_client_headers_blocks_gateway_controlled_prefix() {
        // Even when listed in the whitelist, x-gateway-* must be hard-dropped
        // so clients cannot spoof VIP priority.
        let client = header_map(&[("x-gateway-priority", "100")]);
        let wl = vec!["x-gateway-priority".to_string()];
        let out = forward_client_headers(&client, &wl);
        assert!(
            out.is_empty(),
            "x-gateway-* must be hard-blocked even if whitelisted"
        );
    }

    #[test]
    fn forward_client_headers_blocks_boom_prefix() {
        let client = header_map(&[("x-boom-client-type", "spoofed")]);
        let wl = vec!["x-boom-client-type".to_string()];
        let out = forward_client_headers(&client, &wl);
        assert!(
            out.is_empty(),
            "x-boom-* must be hard-blocked even if whitelisted"
        );
    }

    #[test]
    fn forward_client_headers_blocks_auth_and_session_names() {
        let client = header_map(&[
            ("authorization", "Bearer __YOUR_TOKEN__"),
            ("x-api-key", "__YOUR_API_KEY__"),
            ("api-key", "__YOUR_API_KEY__"),
            ("cookie", "session=abc"),
            ("set-cookie", "session=abc"),
            ("surrogate-key", "evil"),
        ]);
        // Whitelist lists ALL of them — the function must still drop every one.
        let wl = vec![
            "authorization".to_string(),
            "x-api-key".to_string(),
            "api-key".to_string(),
            "cookie".to_string(),
            "set-cookie".to_string(),
            "surrogate-key".to_string(),
        ];
        let out = forward_client_headers(&client, &wl);
        assert!(
            out.is_empty(),
            "auth/session/surrogate names must be hard-blocked"
        );
    }

    #[test]
    fn compose_gateway_headers_injects_gateway_value_overriding_client() {
        // Client whitelists `X-Gateway-Priority` (mixed case — will be
        // hard-blocked in the client pass) and `user-agent` (forwarded).
        // The gateway then injects its own `X-Gateway-Priority: 0`, which
        // must be present and override any (blocked) client attempt.
        let client = header_map(&[
            ("user-agent", "my-app/1.0"),
            ("x-gateway-priority", "100"), // client attempts to spoof VIP
        ]);
        let wl = vec!["user-agent".to_string(), "X-Gateway-Priority".to_string()];
        let out = compose_gateway_headers(
            &client,
            &wl,
            /* custom */ &[],
            /* is_vip */ false,
            /* enable_priority_header */ true,
            "/v1/chat/completions",
            /* client_type_enabled */ false,
        );
        // Client UA forwarded under the whitelist entry's spelling.
        assert_eq!(
            out.get("user-agent").map(String::as_str),
            Some("my-app/1.0")
        );
        // Gateway value wins over the client spoof attempt, under the
        // gateway-emitted spelling, with no case-variant duplicate left over.
        assert_eq!(
            out.get("X-Gateway-Priority").map(String::as_str),
            Some("0"),
            "gateway-injected value must win over client spoof attempt"
        );
        assert!(
            !out.contains_key("x-gateway-priority"),
            "no lowercase twin may remain alongside the injected entry"
        );
        assert_eq!(out.len(), 2, "only UA and priority should be in the map");
    }

    #[test]
    fn insert_header_ci_replaces_case_variant_twin() {
        // Post-compose injections (traceparent/tracestate) must replace a
        // whitelisted client entry even when the spellings differ in case —
        // otherwise the provider layer would send both values upstream.
        let mut map = std::collections::HashMap::new();
        map.insert("Traceparent".to_string(), "client-value".to_string());
        insert_header_ci(&mut map, "traceparent", "gateway-value".to_string());
        assert_eq!(
            map.len(),
            1,
            "case-variant twin must be replaced, not duplicated"
        );
        assert_eq!(
            map.get("traceparent").map(String::as_str),
            Some("gateway-value")
        );
    }

    #[test]
    fn compose_gateway_headers_custom_layer_priority() {
        // Fixed priority: gateway-injected > deployment custom > client
        // whitelist. Here the client pass and the deployment custom pass
        // claim `x-shared` (spelled differently per source — overrides are
        // case-insensitive); gateway-injected names can never collide with
        // custom entries because the creation-time sanitizer drops them.
        let client = header_map(&[("x-shared", "client")]);
        let wl = vec!["x-shared".to_string()];
        let custom = vec![
            ("X-Shared".to_string(), "deployment".to_string()),
            ("X-Deploy-Only".to_string(), "yes".to_string()),
        ];
        let out = compose_gateway_headers(
            &client,
            &wl,
            &custom,
            /* is_vip */ false,
            /* enable_priority_header */ true,
            "/v1/chat/completions",
            /* client_type_enabled */ false,
        );
        // Deployment custom beat the client pass under its own spelling.
        assert_eq!(out.get("X-Shared").map(String::as_str), Some("deployment"));
        assert!(
            !out.contains_key("x-shared"),
            "client-spelled twin must not remain"
        );
        // Deployment-only header passes through untouched.
        assert_eq!(out.get("X-Deploy-Only").map(String::as_str), Some("yes"));
        // Gateway-injected priority is present alongside.
        assert_eq!(out.get("X-Gateway-Priority").map(String::as_str), Some("0"));
        assert_eq!(out.len(), 3);
    }

    #[test]
    fn provider_usage_fills_missing_stream_usage() {
        let observed = UsageTrackerState::default();
        let provider = Usage {
            prompt_tokens: 7,
            completion_tokens: 3,
            total_tokens: 10,
            prompt_tokens_details: Some(PromptTokensDetails {
                cached_tokens: Some(2),
            }),
            ..Usage::default()
        };

        assert_eq!(
            preferred_stream_usage(&observed, Some(&provider)),
            PreferredUsage {
                input_tokens: Some(7),
                output_tokens: Some(3),
                cached_tokens: Some(2),
                ..PreferredUsage::default()
            }
        );
    }

    #[test]
    fn observed_stream_usage_is_not_double_counted() {
        let observed = UsageTrackerState {
            prompt_tokens: Some(7),
            completion_tokens: Some(3),
            ..UsageTrackerState::default()
        };
        let provider = Usage {
            prompt_tokens: 7,
            completion_tokens: 3,
            total_tokens: 10,
            prompt_tokens_details: Some(PromptTokensDetails {
                cached_tokens: Some(2),
            }),
            ..Usage::default()
        };

        assert_eq!(
            preferred_stream_usage(&observed, Some(&provider)),
            PreferredUsage {
                input_tokens: Some(7),
                output_tokens: Some(3),
                cached_tokens: Some(2),
                ..PreferredUsage::default()
            }
        );
    }

    #[test]
    fn anthropic_chunk_sequence_preserves_input_tokens() {
        // message_start reports input tokens, the final message_delta reports
        // output tokens and omits the input — the delta chunk must not erase
        // the input recorded at start.
        let mut tracker = UsageTrackerState::default();
        tracker.note_chunk_usage(&StreamUsage {
            prompt_tokens: Some(120),
            completion_tokens: Some(0),
            cache_read_input_tokens: Some(64),
            cache_creation_input_tokens: Some(32),
            ..StreamUsage::default()
        });
        tracker.note_chunk_usage(&StreamUsage {
            prompt_tokens: None,
            completion_tokens: Some(80),
            ..StreamUsage::default()
        });
        assert_eq!(tracker.prompt_tokens, Some(120));
        assert_eq!(tracker.completion_tokens, Some(80));
        assert_eq!(tracker.cache_read_input_tokens, Some(64));
        assert_eq!(tracker.cache_creation_input_tokens, Some(32));
    }

    #[test]
    fn openai_final_chunk_reasoning_and_cache_flow_through() {
        // OpenAI-compatible final usage chunk carries the KV-cache hit in
        // prompt_tokens_details and reasoning in completion_tokens_details.
        let raw = r#"{"id":"x","object":"chat.completion.chunk","created":0,"model":"m",
            "choices":[],"usage":{"prompt_tokens":100,"completion_tokens":50,
            "prompt_tokens_details":{"cached_tokens":40},
            "completion_tokens_details":{"reasoning_tokens":12}}}"#;
        let chunk: ChatStreamChunk = serde_json::from_str(raw).unwrap();
        let mut tracker = UsageTrackerState::default();
        tracker.note_chunk_usage(chunk.usage.as_ref().unwrap());
        assert_eq!(tracker.prompt_tokens, Some(100));
        assert_eq!(tracker.completion_tokens, Some(50));
        assert_eq!(tracker.cached_tokens, Some(40));
        assert_eq!(tracker.reasoning_tokens, Some(12));
        // vLLM-style cached_tokens doubles as the cache-read subset.
        let preferred = preferred_stream_usage(&tracker, None);
        assert_eq!(preferred.cache_read_input_tokens, Some(40));
        assert_eq!(preferred.reasoning_tokens, Some(12));
        assert_eq!(preferred.cache_creation_input_tokens, None);
    }

    #[test]
    fn gen_ai_request_params_stamped_on_span() {
        let registry = boom_trace::TraceRegistry::new();
        registry.set_enabled_for_test(true);
        let w3c =
            parse_traceparent("00-0af76598164860bd9a43d7c1a31725ab-00f067aa0ba902b7-01").unwrap();
        let guard = boom_trace::TraceGuard::start(
            registry.clone(),
            "req-params".to_string(),
            &w3c,
            "m".to_string(),
            "/v1/chat/completions".to_string(),
            false,
            0,
            true,
        )
        .expect("guard");
        stamp_gen_ai_request_params(&guard, Some(4096), Some(0.7), Some(0.9), Some(50));
        stamp_gen_ai_usage_attrs(
            &guard,
            &PreferredUsage {
                input_tokens: Some(120),
                output_tokens: Some(80),
                cache_read_input_tokens: Some(64),
                cache_creation_input_tokens: Some(32),
                reasoning_tokens: Some(12),
                cached_tokens: None,
            },
        );
        let attrs = registry
            .with_span_mut("req-params", |s| s.attributes.clone())
            .expect("span alive");
        let get = |key: &str| attrs.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone());
        use boom_core::trace::SpanAttributeValue as V;
        assert_eq!(get("gen_ai.request.max_tokens"), Some(V::Int(4096)));
        assert_eq!(get("gen_ai.request.temperature"), Some(V::Double(0.7)));
        assert_eq!(get("gen_ai.request.top_p"), Some(V::Double(0.9)));
        assert_eq!(get("gen_ai.request.top_k"), Some(V::Int(50)));
        assert_eq!(get("gen_ai.usage.input_tokens"), Some(V::Int(120)));
        assert_eq!(get("gen_ai.usage.output_tokens"), Some(V::Int(80)));
        assert_eq!(
            get("gen_ai.usage.cache_read.input_tokens"),
            Some(V::Int(64))
        );
        assert_eq!(
            get("gen_ai.usage.cache_write.input_tokens"),
            Some(V::Int(32))
        );
        assert_eq!(get("gen_ai.usage.cache_creation.input_tokens"), None);
        assert_eq!(
            get("gen_ai.usage.reasoning.output_tokens"),
            Some(V::Int(12))
        );
        drop(guard);
    }

    fn traced_guard_with_stream(
        request_id: &str,
        is_stream: bool,
    ) -> (Arc<boom_trace::TraceRegistry>, boom_trace::TraceGuard) {
        let registry = boom_trace::TraceRegistry::new();
        registry.set_enabled_for_test(true);
        let w3c =
            parse_traceparent("00-0af76598164860bd9a43d7c1a31725ab-00f067aa0ba902b7-01").unwrap();
        let guard = boom_trace::TraceGuard::start(
            registry.clone(),
            request_id.to_string(),
            &w3c,
            "requested-model".to_string(),
            "/v1/chat/completions".to_string(),
            is_stream,
            0,
            true,
        )
        .expect("guard");
        (registry, guard)
    }

    fn traced_guard(request_id: &str) -> (Arc<boom_trace::TraceRegistry>, boom_trace::TraceGuard) {
        traced_guard_with_stream(request_id, false)
    }

    fn traced_stream_guard(
        request_id: &str,
    ) -> (Arc<boom_trace::TraceRegistry>, boom_trace::TraceGuard) {
        traced_guard_with_stream(request_id, true)
    }

    #[test]
    fn response_metadata_skips_empty_values() {
        let (registry, guard) = traced_guard("req-empty-response-meta");
        stamp_response_metadata(&guard, "", "", &[]);
        registry.with_span_mut("req-empty-response-meta", |span| {
            assert_eq!(span.response_model, None);
            assert!(!span.attributes.iter().any(|(key, _)| {
                matches!(
                    key.as_str(),
                    "gen_ai.response.id" | "gen_ai.response.finish_reasons"
                )
            }));
        });
    }

    #[test]
    fn response_metadata_preserves_id_model_and_reason_array() {
        let (registry, guard) = traced_guard("req-response-meta");
        stamp_response_metadata(
            &guard,
            "resp-1",
            "actual-model",
            &["stop".to_string(), "length".to_string()],
        );
        registry.with_span_mut("req-response-meta", |span| {
            assert_eq!(span.response_model.as_deref(), Some("actual-model"));
            assert!(span.attributes.iter().any(|(key, value)| {
                key == "gen_ai.response.id"
                    && matches!(value, boom_core::trace::SpanAttributeValue::String(id) if id == "resp-1")
            }));
            assert!(span.attributes.iter().any(|(key, value)| {
                key == "gen_ai.response.finish_reasons"
                    && matches!(value, boom_core::trace::SpanAttributeValue::Json(reasons) if reasons.as_array().is_some_and(|items| items.len() == 2))
            }));
        });
    }

    #[test]
    fn responses_nonstream_metadata_uses_upstream_model_and_client_id() {
        let (registry, guard) = traced_guard("req-responses-nonstream-model");
        let upstream = boom_core::types::ChatCompletionResponse {
            id: "upstream-chat-id".to_string(),
            object: "chat.completion".to_string(),
            created: 0,
            model: "demo-model".to_string(),
            choices: Vec::new(),
            usage: None,
            system_fingerprint: None,
            raw_response: None,
        };
        let public = boom_core::responses::ResponseObject {
            id: "resp-client".to_string(),
            object: "response",
            created_at: 0,
            status: "completed".to_string(),
            model: "hosted_vllm/demo-model".to_string(),
            output: Vec::new(),
            usage: None,
            incomplete_details: None,
            error: None,
        };
        stamp_responses_nonstream_metadata(&guard, &upstream, &public);
        registry.with_span_mut("req-responses-nonstream-model", |span| {
            assert_eq!(span.response_model.as_deref(), Some("demo-model"));
            assert!(span.attributes.iter().any(|(key, value)| {
                key == "gen_ai.response.id"
                    && matches!(value, boom_core::trace::SpanAttributeValue::String(id) if id == "resp-client")
            }));
        });
    }

    #[tokio::test]
    async fn trace_error_uses_stable_type_and_marks_failed_span() {
        let (registry, guard) = traced_guard("req-early-error");
        let mut guard = Some(guard);
        let error = GatewayError::ModelNotFound("private-model".to_string());
        let expected_type = error.error_type().to_string();
        mark_trace_error(&mut guard, &error);
        let error_type = registry
            .with_span_mut("req-early-error", |span| span.error_type.clone())
            .expect("span alive");
        assert_eq!(error_type, Some(expected_type));
        assert_ne!(error_type, Some(error.to_string()));
        drop(guard);
        assert_eq!(registry.snapshot().await.total_spans_error, 1);
    }

    #[test]
    fn provider_attribution_overwrites_initial_route_with_final_target() {
        let (registry, guard) = traced_guard("req-final-provider");
        guard.set_provider_type("openai");
        guard.set_deployment(Some("dep-old".to_string()), Some("old-model".to_string()));
        stamp_provider_attribution(&guard, "hosted_vllm", Some("dep-new"), "new-model");
        registry.with_span_mut("req-final-provider", |span| {
            assert_eq!(span.provider_type.as_deref(), Some("hosted_vllm"));
            assert_eq!(span.deployment_id.as_deref(), Some("dep-new"));
            assert_eq!(span.response_model.as_deref(), Some("new-model"));
        });
    }

    fn terminal_chunk() -> ChatStreamChunk {
        ChatStreamChunk {
            id: "chatcmpl-test".to_string(),
            object: "chat.completion.chunk".to_string(),
            created: 0,
            model: "test-model".to_string(),
            choices: vec![StreamChoice {
                index: 0,
                delta: StreamDelta {
                    role: None,
                    content: None,
                    tool_calls: None,
                    reasoning_content: None,
                },
                finish_reason: Some("stop".to_string()),
            }],
            usage: None,
        }
    }

    #[tokio::test]
    async fn stream_emits_done_sentinel_on_normal_end() {
        let chunk = ChatStreamChunk {
            id: "chatcmpl-test".to_string(),
            object: "chat.completion.chunk".to_string(),
            created: 0,
            model: "test-model".to_string(),
            choices: vec![StreamChoice {
                index: 0,
                delta: StreamDelta {
                    role: Some(MessageRole::Assistant),
                    content: Some("hi".to_string()),
                    tool_calls: None,
                    reasoning_content: None,
                },
                finish_reason: None,
            }],
            usage: None,
        };
        let stream: ChatStream =
            Box::pin(futures::stream::iter(vec![Ok(chunk), Ok(terminal_chunk())]));
        let sse = sse_stream_from_chat_stream(
            stream,
            UsageTracker::default(),
            StreamMetaTracker::default(),
        );

        let items: Vec<_> = sse
            .collect::<Vec<Result<_, Infallible>>>()
            .await
            .into_iter()
            .map(|r| r.unwrap())
            .collect();
        assert!(!items.is_empty());
        let last = items.last().unwrap();
        assert_eq!(last.json_data, "[DONE]");
    }

    #[tokio::test]
    async fn stream_passes_tool_call_fragments_through_unaggregated() {
        let tool_chunk = |args: &str, finish: Option<&str>| ChatStreamChunk {
            id: "chatcmpl-test".to_string(),
            object: "chat.completion.chunk".to_string(),
            created: 0,
            model: "test-model".to_string(),
            choices: vec![StreamChoice {
                index: 0,
                delta: StreamDelta {
                    role: None,
                    content: None,
                    tool_calls: Some(vec![ToolCallDelta {
                        index: 0,
                        id: None,
                        call_type: None,
                        function: Some(FunctionCallDelta {
                            name: None,
                            arguments: Some(args.to_string()),
                        }),
                    }]),
                    reasoning_content: None,
                },
                finish_reason: finish.map(|s| s.to_string()),
            }],
            usage: None,
        };

        // Incremental fragments including a self-contained trailing fragment
        // must be forwarded verbatim, in order — no buffering, no flush chunk.
        let fragments = [
            "{\"na",
            "me\": \"get_",
            "weather\", \"city\": \"BJ\"}",
            "{}",
        ];
        let mut chunks: Vec<Result<ChatStreamChunk, GatewayError>> =
            fragments.iter().map(|a| Ok(tool_chunk(a, None))).collect();
        chunks.push(Ok(tool_chunk("", Some("tool_calls"))));

        let stream: ChatStream = Box::pin(futures::stream::iter(chunks));
        let sse = sse_stream_from_chat_stream(
            stream,
            UsageTracker::default(),
            StreamMetaTracker::default(),
        );

        let items: Vec<_> = sse
            .collect::<Vec<Result<_, Infallible>>>()
            .await
            .into_iter()
            .map(|r| r.unwrap())
            .collect();
        // N data chunks + [DONE]; no injected flush chunk.
        assert_eq!(items.len(), fragments.len() + 2);

        for (i, expected) in fragments.iter().enumerate() {
            let chunk: ChatStreamChunk = serde_json::from_str(&items[i].json_data).unwrap();
            let args = chunk.choices[0].delta.tool_calls.as_ref().unwrap()[0]
                .function
                .as_ref()
                .unwrap()
                .arguments
                .as_deref()
                .unwrap_or("");
            assert_eq!(args, *expected, "fragment {} reordered or altered", i);
        }
        let finish_chunk: ChatStreamChunk =
            serde_json::from_str(&items[fragments.len()].json_data).unwrap();
        assert_eq!(
            finish_chunk.choices[0].finish_reason.as_deref(),
            Some("tool_calls")
        );
        assert_eq!(items.last().unwrap().json_data, "[DONE]");
    }

    #[tokio::test]
    async fn prompt_log_stream_records_upstream_chatcmpl_id() {
        // The assembled streaming response must carry the upstream chatcmpl id
        // (present on every chunk the client sees), not the gateway's internal
        // request uuid — matching the non-streaming log, which records the
        // provider's response id verbatim.
        let text_chunk = |content: &str, finish: Option<&str>| ChatStreamChunk {
            id: "chatcmpl-upstream-9".to_string(),
            object: "chat.completion.chunk".to_string(),
            created: 0,
            model: "test-model".to_string(),
            choices: vec![StreamChoice {
                index: 0,
                delta: StreamDelta {
                    role: None,
                    content: Some(content.to_string()),
                    tool_calls: None,
                    reasoning_content: None,
                },
                finish_reason: finish.map(|s| s.to_string()),
            }],
            usage: None,
        };
        let chunks: Vec<Result<ChatStreamChunk, GatewayError>> =
            vec![Ok(text_chunk("Hi", None)), Ok(text_chunk("", Some("stop")))];
        let stream: ChatStream = Box::pin(futures::stream::iter(chunks));
        let sse = sse_stream_from_chat_stream(
            stream,
            UsageTracker::default(),
            StreamMetaTracker::default(),
        );

        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        let req = PromptLogEntry::new_request(
            "gateway-request-uuid",
            None,
            "kh",
            None,
            None,
            "test-model",
            "/v1/chat/completions",
            true,
            Arc::new(json!({})),
            None,
            None,
        );
        let response_id_slot = new_streamed_response_id_slot();
        let mut wrapper = PromptLogStream::new(
            sse,
            boom_promptlog::PromptLogSender::for_tests(tx),
            req,
            sse_raw_data_extractor(response_id_slot.clone()),
        )
        .with_entry_enricher(Arc::new(stamp_streamed_response_id(response_id_slot)));
        while wrapper.next().await.is_some() {}
        drop(wrapper);

        let entry = rx.recv().await.expect("response entry sent");
        assert_eq!(entry.phase, LogPhase::Response);
        let resp = entry.response.expect("response set");
        assert_eq!(resp["id"], "chatcmpl-upstream-9");
        assert_eq!(resp["choices"][0]["message"]["content"], "Hi");
    }

    #[test]
    fn anthropic_extractor_pulls_message_id_from_message_start() {
        let response_id_slot = new_streamed_response_id_slot();
        let mut f = sse_anthropic_extractor(response_id_slot.clone());
        let item = Ok(super::SseItem {
            event: axum::response::sse::Event::default(),
            json_data: r#"{"type":"message_start","message":{"id":"msg_transcoded_1","usage":{"input_tokens":5,"output_tokens":0}}}"#.to_string(),
            chat_chunk: None,
        });
        let delta = f(&item).expect("message_start yields a delta");
        assert_eq!(
            response_id_slot.lock().unwrap().as_deref(),
            Some("msg_transcoded_1")
        );
        assert!(delta.usage.is_some());
    }

    #[test]
    fn stream_finish_reasons_error_sentinel_wins() {
        let mut meta = StreamMetaState::default();
        meta.finish_reasons.insert(0, "stop".to_string());
        meta.stream_error = Some(("upstream_error".to_string(), "boom".to_string()));
        assert_eq!(stream_finish_reasons(&meta), vec!["error".to_string()]);
    }

    #[test]
    fn stream_finish_reasons_markerless_is_interrupted() {
        let meta = StreamMetaState::default();
        assert_eq!(
            stream_finish_reasons(&meta),
            vec!["interrupted".to_string()]
        );
    }

    #[test]
    fn stream_finish_reasons_preserve_choice_order() {
        let mut meta = StreamMetaState::default();
        // Inserted out of order — the BTreeMap key is the choice index.
        meta.finish_reasons.insert(1, "length".to_string());
        meta.finish_reasons.insert(0, "stop".to_string());
        assert_eq!(
            stream_finish_reasons(&meta),
            vec!["stop".to_string(), "length".to_string()]
        );
    }

    #[test]
    fn raw_extractor_pulls_reasoning_and_tool_call_delta() {
        let mut extract = sse_raw_data_extractor(new_streamed_response_id_slot());
        let item = Ok(super::SseItem {
            event: axum::response::sse::Event::default(),
            json_data: concat!(
                r#"{"choices":[{"index":0,"delta":{"reasoning_content":"r","tool_calls":"#,
                r#"[{"index":0,"id":"c1","function":{"name":"f","arguments":"{\""}}]}}]}"#
            )
            .to_string(),
            chat_chunk: None,
        });
        let delta = extract(&item).expect("delta extracted");
        assert_eq!(delta.reasoning.as_deref(), Some("r"));
        let call = delta.tool_calls.first().expect("tool call extracted");
        assert_eq!(call.index, 0);
        assert_eq!(call.id.as_deref(), Some("c1"));
        assert_eq!(call.name.as_deref(), Some("f"));
        assert_eq!(call.arguments.as_deref(), Some("{\""));
    }

    #[tokio::test]
    async fn stream_preserves_chunk_order_and_count() {
        let text_chunk = |content: &str| ChatStreamChunk {
            id: "chatcmpl-test".to_string(),
            object: "chat.completion.chunk".to_string(),
            created: 0,
            model: "test-model".to_string(),
            choices: vec![StreamChoice {
                index: 0,
                delta: StreamDelta {
                    role: None,
                    content: Some(content.to_string()),
                    tool_calls: None,
                    reasoning_content: None,
                },
                finish_reason: None,
            }],
            usage: None,
        };
        let stream: ChatStream = Box::pin(futures::stream::iter(vec![
            Ok(text_chunk("a")),
            Ok(text_chunk("b")),
            Ok(text_chunk("c")),
            Ok(terminal_chunk()),
        ]));
        let sse = sse_stream_from_chat_stream(
            stream,
            UsageTracker::default(),
            StreamMetaTracker::default(),
        );

        let items: Vec<_> = sse
            .collect::<Vec<Result<_, Infallible>>>()
            .await
            .into_iter()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(items.len(), 5);
        for (i, expected) in ["a", "b", "c", ""].iter().enumerate() {
            let chunk: ChatStreamChunk = serde_json::from_str(&items[i].json_data).unwrap();
            let content = chunk.choices[0].delta.content.as_deref().unwrap_or("");
            assert_eq!(content, *expected);
        }
        assert_eq!(items.last().unwrap().json_data, "[DONE]");
    }

    #[tokio::test]
    async fn stream_emits_done_sentinel_after_error() {
        let stream: ChatStream = Box::pin(futures::stream::iter(vec![Err(
            GatewayError::UpstreamError {
                status: 500,
                message: "boom".into(),
            },
        )]));
        let sse = sse_stream_from_chat_stream(
            stream,
            UsageTracker::default(),
            StreamMetaTracker::default(),
        );

        let items: Vec<_> = sse
            .collect::<Vec<Result<_, Infallible>>>()
            .await
            .into_iter()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(items.len(), 2);
        let error_body: serde_json::Value = serde_json::from_str(&items[0].json_data).unwrap();
        assert!(error_body.get("error").is_some());
        assert_eq!(items[1].json_data, "[DONE]");
    }

    #[tokio::test]
    async fn done_sse_item_carries_literal_done() {
        let item = done_sse_item();
        assert_eq!(item.json_data, "[DONE]");
    }

    fn empty_stream_delta() -> StreamDelta {
        StreamDelta {
            role: None,
            content: None,
            tool_calls: None,
            reasoning_content: None,
        }
    }

    fn stream_meta_chunk(delta: StreamDelta) -> ChatStreamChunk {
        ChatStreamChunk {
            id: "chatcmpl-meta".to_string(),
            object: "chat.completion.chunk".to_string(),
            created: 0,
            model: "actual-model".to_string(),
            choices: vec![StreamChoice {
                index: 0,
                delta,
                finish_reason: None,
            }],
            usage: None,
        }
    }

    #[test]
    fn stream_metadata_is_first_wins_and_preserves_client_ids() {
        let tracker = StreamMetaTracker::default();
        note_stream_response_id(&tracker, "msg_real");
        let mut first = stream_meta_chunk(StreamDelta {
            content: Some("hello".to_string()),
            ..StreamDelta {
                role: None,
                content: None,
                tool_calls: None,
                reasoning_content: None,
            }
        });
        first.id = "chatcmpl-not-used".to_string();
        first.choices[0].finish_reason = Some("stop".to_string());
        note_stream_chunk_meta(&tracker, &first);
        note_stream_response_id(&tracker, "msg_later");
        let mut second = stream_meta_chunk(StreamDelta {
            role: None,
            content: None,
            tool_calls: None,
            reasoning_content: None,
        });
        second.model = "later-model".to_string();
        second.choices[0].finish_reason = Some("length".to_string());
        note_stream_chunk_meta(&tracker, &second);
        let state = tracker.lock().unwrap();
        assert_eq!(state.response_id.as_deref(), Some("msg_real"));
        assert_eq!(state.response_model.as_deref(), Some("actual-model"));
        assert_eq!(
            state.finish_reasons.get(&0).map(String::as_str),
            Some("stop")
        );
        drop(state);

        let responses_tracker = StreamMetaTracker::default();
        note_stream_response_id(&responses_tracker, "resp_real");
        assert_eq!(
            responses_tracker.lock().unwrap().response_id.as_deref(),
            Some("resp_real")
        );
    }

    #[tokio::test]
    async fn openai_producer_records_stable_stream_error() {
        let tracker = StreamMetaTracker::default();
        let stream: ChatStream = Box::pin(futures::stream::iter(vec![Err(
            GatewayError::UpstreamTimeout,
        )]));
        let sse = sse_stream_from_chat_stream(stream, UsageTracker::default(), tracker.clone());
        let _items: Vec<_> = sse.collect::<Vec<Result<_, Infallible>>>().await;
        let state = tracker.lock().unwrap();
        let (error_type, message) = state.stream_error.as_ref().expect("stream error recorded");
        assert_eq!(error_type, "timeout");
        assert!(!message.is_empty());
    }

    fn request_log_for_stream_test() -> crate::request_log::RequestLog {
        crate::request_log::RequestLog {
            request_id: None,
            key_hash: String::new(),
            key_name: None,
            key_alias: None,
            team_id: None,
            model: "requested-model".to_string(),
            model_name: None,
            api_path: "/v1/chat/completions".to_string(),
            is_stream: true,
            status_code: 200,
            error_type: None,
            error_message: None,
            input_tokens: None,
            output_tokens: None,
            duration_ms: None,
            ttft_ms: None,
            deployment_id: None,
            client_ip: None,
            cached_tokens: None,
            schedule_policy: None,
            kv_hit_blocks: None,
            kv_input_blocks: None,
            trie_blocks: None,
            trie_max_blocks: None,
            request_tokens: None,
            queue_wait_ms: None,
            user_tags: [None, None, None],
        }
    }

    #[tokio::test]
    async fn logged_stream_drop_consumes_metadata_ttft_and_error() {
        let (registry, guard) = traced_stream_guard("req-stream-drop");
        registry.set_metrics_enabled(true);
        let start = std::time::Instant::now();
        let tracker = StreamMetaTracker::default();
        {
            let mut state = tracker.lock().unwrap();
            state.response_id = Some("chatcmpl-real".to_string());
            state.response_model = Some("actual-model".to_string());
            state.finish_reasons.insert(0, "stop".to_string());
            state.stream_error = Some(("upstream_error".to_string(), "boom".to_string()));
        }
        let mut logged = LoggedStream::new(
            futures::stream::iter(vec![stream_meta_chunk(empty_stream_delta())]),
            None,
            request_log_for_stream_test(),
            start,
            UsageTracker::default(),
            None,
        )
        .with_trace_guard(guard)
        .with_stream_meta(tracker);
        let _ = logged.next().await;
        drop(logged);

        let snapshot = registry.snapshot().await;
        assert_eq!(snapshot.total_spans_error, 1);
        let span = &snapshot.recent[0];
        assert_eq!(span.status, boom_core::trace::SpanStatus::Error);
        assert_eq!(span.error_message.as_deref(), Some("boom"));
        assert!(span.attributes.iter().any(|(key, value)| {
            key == "gen_ai.response.id"
                && matches!(value, boom_core::trace::SpanAttributeValue::String(id) if id == "chatcmpl-real")
        }));
        assert!(span.attributes.iter().any(|(key, value)| {
            key == "gen_ai.response.finish_reasons"
                && matches!(value, boom_core::trace::SpanAttributeValue::Json(reasons) if reasons.as_array().is_some_and(|items| items.len() == 1 && items[0] == "error"))
        }));
        let metrics = registry.prometheus_text().expect("metrics enabled");
        assert!(metrics.contains("gen_ai.client.operation.time_to_first_chunk_seconds_sum"));
        assert!(metrics.contains("error.type=\"upstream_error\""));
    }

    #[tokio::test]
    async fn stream_failure_sink_keeps_error_type_stable_and_message_whole() {
        // R6: the in-stream failure sentinel carries provider-controlled
        // `code`/`type` values, so neither may leak into the bounded
        // `error.type` vocabulary; the complete message must still reach the
        // span.
        let (registry, guard) = traced_stream_guard("req-stream-fail-stable-type");
        registry.set_metrics_enabled(true);
        let tracker = StreamMetaTracker::default();
        let sink = stream_failure_sink(tracker.clone());
        sink(&serde_json::json!({
            "code": "provider_specific_code_9876",
            "type": "provider_specific_type_9876",
            "message": "upstream exploded at 14:02 (retryable=false)",
        }));

        let logged = LoggedStream::new(
            futures::stream::empty::<ChatStreamChunk>(),
            None,
            request_log_for_stream_test(),
            std::time::Instant::now(),
            UsageTracker::default(),
            None,
        )
        .with_trace_guard(guard)
        .with_stream_meta(tracker);
        drop(logged);

        let snapshot = registry.snapshot().await;
        let span = &snapshot.recent[0];
        assert_eq!(span.status, boom_core::trace::SpanStatus::Error);
        assert_eq!(
            span.error_message.as_deref(),
            Some("upstream exploded at 14:02 (retryable=false)")
        );
        let metrics = registry.prometheus_text().expect("metrics enabled");
        assert!(metrics.contains("error.type=\"upstream_error\""));
        assert!(!metrics.contains("provider_specific_code_9876"));
        assert!(!metrics.contains("provider_specific_type_9876"));
    }

    #[tokio::test]
    async fn role_only_first_chunk_sets_ttft() {
        let (registry, guard) = traced_stream_guard("req-no-valid-content");
        registry.set_metrics_enabled(true);
        let tracker = StreamMetaTracker::default();
        let role_chunk = stream_meta_chunk(StreamDelta {
            role: Some(MessageRole::Assistant),
            content: None,
            tool_calls: None,
            reasoning_content: None,
        });
        note_stream_chunk_meta(&tracker, &role_chunk);
        let mut logged = LoggedStream::new(
            futures::stream::iter(vec![role_chunk]),
            None,
            request_log_for_stream_test(),
            std::time::Instant::now(),
            UsageTracker::default(),
            None,
        )
        .with_trace_guard(guard)
        .with_stream_meta(tracker);
        let _ = logged.next().await;
        drop(logged);
        let metrics = registry.prometheus_text().expect("metrics enabled");
        assert!(metrics.contains("gen_ai.client.operation.time_to_first_chunk_seconds"));
    }

    // ---- Task 9: raw capture → span attempts / provider-bound input ----

    #[test]
    fn map_raw_attempts_numbers_from_one_and_joins_frames() {
        let cap = boom_core::provider::RawCaptureChannel::default();
        cap.record_request_body("openai", r#"{"model":"m1"}"#);
        cap.push_response_frame("f1".to_string());
        cap.push_response_frame("f2".to_string());
        cap.record_request_body("azure", r#"{"model":"m2"}"#);

        let attempts = super::map_raw_attempts(cap.snapshot_attempts(), 0);

        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0].attempt, 1);
        assert_eq!(attempts[1].attempt, 2);
        assert_eq!(attempts[0].provider, "openai");
        assert_eq!(attempts[1].provider, "azure");
        assert_eq!(
            attempts[0].request_body.as_deref(),
            Some(r#"{"model":"m1"}"#)
        );
        assert_eq!(attempts[0].response_body.as_deref(), Some("f1\n\nf2"));
        assert_eq!(attempts[1].response_body, None);
    }

    #[test]
    fn map_raw_attempts_omits_empty_request_body() {
        let cap = boom_core::provider::RawCaptureChannel::default();
        cap.push_response_frame("only-frames".to_string());

        let attempts = super::map_raw_attempts(cap.snapshot_attempts(), 0);

        assert_eq!(attempts.len(), 1);
        assert_eq!(
            attempts[0].request_body, None,
            "empty body must not become Some(\"\")"
        );
        assert_eq!(attempts[0].response_body.as_deref(), Some("only-frames"));
    }

    #[test]
    fn map_raw_attempts_caps_request_body_to_max() {
        let cap = boom_core::provider::RawCaptureChannel::default();
        cap.record_request_body("openai", &"x".repeat(200));

        let attempts = super::map_raw_attempts(cap.snapshot_attempts(), 64);

        let body = attempts[0].request_body.as_deref().expect("body kept");
        assert!(
            body.len() <= 64,
            "request body retained {} bytes",
            body.len()
        );
        assert!(body.is_char_boundary(body.len()));
    }

    #[test]
    fn map_raw_attempts_joins_multi_frame_response_within_cap() {
        let cap = boom_core::provider::RawCaptureChannel::default();
        cap.push_response_frame("f1".to_string());
        cap.push_response_frame("f2".to_string());
        cap.push_response_frame("f3".to_string());

        let attempts = super::map_raw_attempts(cap.snapshot_attempts(), 5);

        let response = attempts[0]
            .response_body
            .as_deref()
            .expect("joined frames kept");
        assert!(
            response.len() <= 5,
            "response join retained {} bytes",
            response.len()
        );
        assert!(
            response.starts_with("f1\n\n"),
            "SSE separator preserved within the cap"
        );
        assert!(response.is_char_boundary(response.len()));
    }

    #[test]
    fn map_raw_attempts_truncation_respects_utf8_boundary() {
        let cap = boom_core::provider::RawCaptureChannel::default();
        // Each CJK char is 3 bytes, so the 8-byte cap cuts mid-character.
        cap.record_request_body("openai", &"你".repeat(10));
        cap.push_response_frame("好".repeat(10));

        let attempts = super::map_raw_attempts(cap.snapshot_attempts(), 8);

        let body = attempts[0].request_body.as_deref().expect("body kept");
        assert!(
            body.len() <= 8,
            "request body retained {} bytes",
            body.len()
        );
        assert!(body.is_char_boundary(body.len()));
        let response = attempts[0].response_body.as_deref().expect("response kept");
        assert!(
            response.len() <= 8,
            "response body retained {} bytes",
            response.len()
        );
        assert!(response.is_char_boundary(response.len()));
    }

    #[test]
    fn map_raw_attempts_zero_cap_keeps_full_bodies() {
        let cap = boom_core::provider::RawCaptureChannel::default();
        let big = "x".repeat(500);
        cap.record_request_body("openai", &big);
        cap.push_response_frame("f1".to_string());
        cap.push_response_frame("f2".to_string());

        let attempts = super::map_raw_attempts(cap.snapshot_attempts(), 0);

        assert_eq!(attempts[0].request_body.as_deref(), Some(big.as_str()));
        assert_eq!(attempts[0].response_body.as_deref(), Some("f1\n\nf2"));
    }

    fn span_attr(
        registry: &boom_trace::TraceRegistry,
        request_id: &str,
        key: &str,
    ) -> Option<serde_json::Value> {
        registry
            .with_span_mut(request_id, |span| {
                span.attributes
                    .iter()
                    .find(|(k, _)| k == key)
                    .map(|(_, value)| match value {
                        SpanAttributeValue::Json(json) => (**json).clone(),
                        other => panic!("attribute {key} is not JSON: {other:?}"),
                    })
            })
            .expect("active span")
    }

    #[test]
    fn stamp_upstream_exchange_skips_provider_bound_on_invalid_json() {
        let rid = "req-stamp-invalid";
        let (registry, _guard) = traced_guard(rid);
        registry.with_span_mut(rid, |span| {
            span.set_llm_request(
                Arc::new(json!({
                    "messages": [{"role": "user", "content": "client"}],
                    "tools": [{"type": "function", "function": {"name": "weather"}}]
                })),
                16 * 1024,
                true,
            );
        });
        let before = registry
            .with_span_mut(rid, |span| span.attributes.clone())
            .expect("active span");

        let cap = Arc::new(boom_core::provider::RawCaptureChannel::default());
        cap.record_request_body("openai", "not-json");
        cap.push_response_frame("f1".to_string());
        super::stamp_upstream_exchange(&registry, rid, &cap, 16 * 1024, false);

        let (attempts, after) = registry
            .with_span_mut(rid, |span| {
                (span.upstream_attempts.clone(), span.attributes.clone())
            })
            .expect("active span");
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].attempt, 1);
        assert_eq!(attempts[0].provider, "openai");
        assert_eq!(attempts[0].request_body.as_deref(), Some("not-json"));
        assert_eq!(attempts[0].response_body.as_deref(), Some("f1"));
        assert_eq!(
            after, before,
            "an unparseable body must not touch provider-bound input"
        );
    }

    #[test]
    fn stamp_upstream_exchange_refreshes_provider_bound_from_last_parseable_body() {
        let rid = "req-stamp-valid";
        let (registry, _guard) = traced_guard(rid);
        registry.with_span_mut(rid, |span| {
            span.set_llm_request(
                Arc::new(json!({"messages": [{"role": "user", "content": "client"}]})),
                16 * 1024,
                false,
            );
        });

        let cap = Arc::new(boom_core::provider::RawCaptureChannel::default());
        cap.record_request_body(
            "openai",
            r#"{"messages":[{"role":"user","content":"attempt-one"}]}"#,
        );
        cap.record_request_body(
            "azure",
            r#"{"messages":[{"role":"user","content":"attempt-two"}]}"#,
        );
        cap.record_request_body("fallback", "not-json");
        super::stamp_upstream_exchange(&registry, rid, &cap, 16 * 1024, false);

        let attempts = registry
            .with_span_mut(rid, |span| span.upstream_attempts.clone())
            .expect("active span");
        assert_eq!(
            attempts.len(),
            3,
            "an unparseable trailing attempt is still recorded"
        );
        assert_eq!(
            attempts.iter().map(|a| a.attempt).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );

        let bound = span_attr(&registry, rid, "gen_ai.input.messages").expect("input messages");
        assert_eq!(bound[0]["parts"][0]["content"], "attempt-two");
        let client = span_attr(&registry, rid, "boom-gateway.llm_request").expect("client body");
        assert_eq!(client["messages"][0]["content"], "client");
    }

    #[test]
    fn stamp_upstream_exchange_caps_attempt_bodies_to_max() {
        let rid = "req-stamp-capped";
        let (registry, _guard) = traced_guard(rid);
        let cap = Arc::new(boom_core::provider::RawCaptureChannel::default());
        cap.record_request_body("openai", &"x".repeat(200));
        cap.push_response_frame("y".repeat(200));

        super::stamp_upstream_exchange(&registry, rid, &cap, 64, false);

        let attempts = registry
            .with_span_mut(rid, |span| span.upstream_attempts.clone())
            .expect("active span");
        assert_eq!(attempts.len(), 1);
        let request = attempts[0].request_body.as_deref().expect("request kept");
        assert!(
            request.len() <= 64,
            "request body retained {} bytes",
            request.len()
        );
        let response = attempts[0].response_body.as_deref().expect("response kept");
        assert!(
            response.len() <= 64,
            "response body retained {} bytes",
            response.len()
        );
    }

    #[test]
    fn stamp_upstream_exchange_parses_uncapped_request_before_capping() {
        let rid = "req-stamp-uncapped-parse";
        let (registry, _guard) = traced_guard(rid);
        let cap = Arc::new(boom_core::provider::RawCaptureChannel::default());
        let body = json!({
            "messages": [{"role": "user", "content": format!("full-request-{}", "x".repeat(200))}]
        });
        cap.record_request_body("openai", &body.to_string());

        super::stamp_upstream_exchange(&registry, rid, &cap, 64, false);

        let bound = span_attr(&registry, rid, "gen_ai.input.messages")
            .expect("provider-bound input must be parsed from the uncapped JSON");
        assert_eq!(bound[0]["role"], "user");
        let attempts = registry
            .with_span_mut(rid, |span| span.upstream_attempts.clone())
            .expect("active span");
        assert!(attempts[0]
            .request_body
            .as_deref()
            .is_some_and(|body| body.len() <= 64));
    }

    #[tokio::test]
    async fn trace_mode_arms_raw_capture_even_with_prompt_log_off() {
        let state = state_from_yaml(
            r#"
server: { port: 18080 }
general_settings:
  master_key: __YOUR_API_KEY__
trace:
  enabled: true
  capture_body: true
"#,
        )
        .await;
        // Empty report filter ⇒ every request with a valid traceparent matches.
        let headers = headers_with(&[(
            "traceparent",
            "00-0af76598164860bd9a43d7c1a31725ab-00f067aa0ba902b7-01",
        )]);
        let prep = super::prepare_edge_request(
            &state,
            &test_identity(),
            &headers,
            &json!({"model": "m", "messages": []}),
            "m",
            "/v1/chat/completions",
            false,
            "req-trace-raw",
            "127.0.0.1",
            [None, None, None],
            std::time::Instant::now(),
        )
        .expect("prep ok");
        assert!(!prep.prompt_log_should);
        assert!(
            prep.raw_capture.is_some(),
            "traced requests capture the raw exchange"
        );
        assert!(
            prep.pl_raw_capture.is_none(),
            "trace arming the channel must NOT arm prompt-log raw recording"
        );
    }

    #[tokio::test]
    async fn prompt_log_raw_switch_arms_pl_capture() {
        let state = state_from_yaml(
            r#"
server: { port: 18080 }
general_settings:
  master_key: __YOUR_API_KEY__
prompt_log:
  enabled: true
  dir: "/tmp/prompt-log-raw-switch-test"
  capture_raw_upstream: true
"#,
        )
        .await;
        let prep = super::prepare_edge_request(
            &state,
            &test_identity(),
            &HeaderMap::new(),
            &json!({"model": "m", "messages": []}),
            "m",
            "/v1/chat/completions",
            false,
            "req-pl-raw-on",
            "127.0.0.1",
            [None, None, None],
            std::time::Instant::now(),
        )
        .expect("prep ok");
        assert!(
            prep.pl_raw_capture.is_some(),
            "capture_raw_upstream=true ⇒ prompt log records the raw exchange"
        );
    }

    #[tokio::test]
    async fn trace_armed_channel_does_not_leak_into_prompt_log_raw() {
        let state = state_from_yaml(
            r#"
server: { port: 18080 }
general_settings:
  master_key: __YOUR_API_KEY__
prompt_log:
  enabled: true
  dir: "/tmp/prompt-log-raw-leak-test"
  capture_raw_upstream: false
trace:
  enabled: true
  capture_body: true
"#,
        )
        .await;
        let headers = headers_with(&[(
            "traceparent",
            "00-0af76598164860bd9a43d7c1a31725ab-00f067aa0ba902b7-01",
        )]);
        let prep = super::prepare_edge_request(
            &state,
            &test_identity(),
            &headers,
            &json!({"model": "m", "messages": []}),
            "m",
            "/v1/chat/completions",
            false,
            "req-pl-raw-leak",
            "127.0.0.1",
            [None, None, None],
            std::time::Instant::now(),
        )
        .expect("prep ok");
        assert!(
            prep.raw_capture.is_some(),
            "trace votes for the provider side channel"
        );
        assert!(
            prep.pl_raw_capture.is_none(),
            "capture_raw_upstream=false ⇒ prompt log entry must not carry bg_request/raw_response"
        );
    }

    #[tokio::test]
    async fn untraced_request_without_prompt_log_captures_nothing() {
        let state = state_from_yaml(
            r#"
server: { port: 18080 }
general_settings:
  master_key: __YOUR_API_KEY__
trace:
  enabled: true
  capture_body: true
"#,
        )
        .await;
        let prep = super::prepare_edge_request(
            &state,
            &test_identity(),
            &HeaderMap::new(),
            &json!({"model": "m", "messages": []}),
            "m",
            "/v1/chat/completions",
            false,
            "req-untraced",
            "127.0.0.1",
            [None, None, None],
            std::time::Instant::now(),
        )
        .expect("prep ok");
        assert!(
            prep.raw_capture.is_none(),
            "no exported trace ⇒ no raw side channel"
        );
    }

    #[tokio::test]
    async fn no_traceparent_export_switch_controls_raw_capture() {
        let off = state_from_yaml(
            r#"
server: { port: 18080 }
general_settings:
  master_key: __YOUR_API_KEY__
trace:
  enabled: true
  capture_body: true
"#,
        )
        .await;
        let off_prep = super::prepare_edge_request(
            &off,
            &test_identity(),
            &HeaderMap::new(),
            &json!({"model": "m", "messages": []}),
            "m",
            "/v1/chat/completions",
            false,
            "req-no-header-off",
            "127.0.0.1",
            [None, None, None],
            std::time::Instant::now(),
        )
        .expect("prep ok");
        assert!(
            off_prep.raw_capture.is_none(),
            "switch off ⇒ no synthetic root ⇒ no raw side channel"
        );

        let on = state_from_yaml(
            r#"
server: { port: 18080 }
general_settings:
  master_key: __YOUR_API_KEY__
trace:
  enabled: true
  capture_body: true
  export_without_traceparent: true
"#,
        )
        .await;
        let on_prep = super::prepare_edge_request(
            &on,
            &test_identity(),
            &HeaderMap::new(),
            &json!({"model": "m", "messages": []}),
            "m",
            "/v1/chat/completions",
            false,
            "req-no-header-on",
            "127.0.0.1",
            [None, None, None],
            std::time::Instant::now(),
        )
        .expect("prep ok");
        assert!(
            on_prep.raw_capture.is_some(),
            "switch on ⇒ synthetic root exports ⇒ raw side channel armed"
        );
    }

    #[tokio::test]
    async fn capture_body_false_disables_raw_even_when_export_eligible() {
        let state = state_from_yaml(
            r#"
server: { port: 18080 }
general_settings:
  master_key: __YOUR_API_KEY__
trace:
  enabled: true
  capture_body: false
  export_without_traceparent: true
"#,
        )
        .await;
        let prep = super::prepare_edge_request(
            &state,
            &test_identity(),
            &HeaderMap::new(),
            &json!({"model": "m", "messages": []}),
            "m",
            "/v1/chat/completions",
            false,
            "req-no-body-raw",
            "127.0.0.1",
            [None, None, None],
            std::time::Instant::now(),
        )
        .expect("prep ok");
        assert!(
            prep.raw_capture.is_none(),
            "capture_body=false must not arm the raw side channel"
        );
    }

    #[test]
    fn upstream_child_trace_context_uses_synthetic_root_and_gateway_span() {
        let synthetic = boom_trace::synthetic_context("req-synthetic-root");
        let gateway_span_id = [0x11u8; 8];
        let (child_tp, child_ts) = upstream_child_trace_context(&synthetic, gateway_span_id);
        assert!(child_ts.is_none(), "synthetic root inherits no tracestate");
        let child = parse_traceparent(&child_tp).expect("child traceparent parses");
        assert_eq!(child.trace_id, synthetic.trace_id);
        assert_eq!(child.parent_span_id, gateway_span_id);
        assert!(child.sampled);
        assert_ne!(child.trace_id, [0u8; 16], "synthetic trace id is non-zero");
        assert_ne!(
            child.parent_span_id, [0u8; 8],
            "gateway span id is non-zero"
        );
    }

    #[test]
    fn upstream_child_trace_context_preserves_valid_parent_and_sampled() {
        let w3c = boom_trace::W3cContext {
            trace_id: [0x0a; 16],
            parent_span_id: [0x22; 8],
            sampled: false,
            trace_state: "vendor=1".to_string(),
        };
        let gateway_span_id = [0x11u8; 8];
        let (child_tp, child_ts) = upstream_child_trace_context(&w3c, gateway_span_id);
        assert_eq!(child_ts.as_deref(), Some("vendor=1"));
        let child = parse_traceparent(&child_tp).expect("child traceparent parses");
        assert_eq!(child.trace_id, w3c.trace_id);
        assert_eq!(child.parent_span_id, gateway_span_id);
        assert_ne!(child.parent_span_id, w3c.parent_span_id);
        assert!(!child.sampled, "valid sampled=0 is preserved");
    }
}
