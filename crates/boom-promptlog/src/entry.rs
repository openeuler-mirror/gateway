use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;

/// Which phase of the request lifecycle this entry records.
///
/// `Request` entries are written the moment a request enters the gateway —
/// before the upstream is contacted. `Response` entries are written at
/// completion (success, error, or disconnect) and reference the same
/// `request_id` so the two halves can be correlated downstream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogPhase {
    Request,
    Response,
}

/// A single prompt log entry — one line in a JSONL file.
///
/// Entries come in two phases (see [`LogPhase`]):
/// - `Request` phase: `request` is set, response fields are `None`. Written
///   the moment the request enters the gateway so it's available even if the
///   upstream hangs or the client disconnects.
/// - `Response` phase: `response` is set (assembled full body for streams, not
///   chunk arrays), plus `status_code` / `duration_ms` / `error_code`. The
///   shared identity fields (`request_id` / `key_hash` / `team_alias` / `model`
///   / `api_path` / `is_stream` / `client_ip` / `domain_account` / `headers`)
///   are duplicated into both phases so each phase can be indexed independently.
///
/// `trace_id` links the two phases for downstream correlation. If the inbound
/// request carried a W3C `traceparent` header, that trace id is reused;
/// otherwise the gateway mints one at request entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PromptLogEntry {
    pub phase: LogPhase,
    pub request_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    pub timestamp: String,
    pub key_hash: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub team_alias: Option<String>,
    pub model: String,
    pub api_path: String,
    pub is_stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_ip: Option<String>,
    /// Domain account derived from key_alias (last space-separated segment).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub domain_account: Option<String>,
    /// Whitelisted request headers snapshot (keys lowercased). Populated only
    /// when `prompt_log.record_headers` is non-empty. Carried in BOTH phases
    /// so a response entry can be correlated by user-supplied headers (e.g.
    /// `X-Trace-Id`) without joining back to the request entry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub headers: Option<HashMap<String, String>>,
    // ── Request phase ─────────────────────────────────────────────
    /// `Arc<serde_json::Value>` so the same allocation is shared with
    /// `boom_trace::RequestSpan`'s `boom-gateway.llm_request` attribute
    /// (single-source-of-truth for the request body across both channels).
    /// serde serializes `Arc<T>` transparently as `T`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request: Option<Arc<serde_json::Value>>,
    // ── Response phase ───────────────────────────────────────────
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// Assembled full response body. For streaming responses this is the
    /// reconstructed ChatCompletion-style JSON (content concatenated, not a
    /// chunk array). For non-streaming responses it's the literal body.
    /// `Arc` so the same allocation is shared with `boom_trace::RequestSpan`'s
    /// `boom-gateway.llm_response` attribute.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response: Option<Arc<serde_json::Value>>,
    /// Raw upstream response before any gateway format conversion.
    /// Only populated when `capture_raw_upstream` is enabled and the endpoint
    /// performs format conversion (e.g., `/v1/messages`).
    ///
    /// Legacy field — superseded by `raw_response` (which covers all
    /// providers/paths); kept for reading historical JSONL files.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_upstream_response: Option<Arc<serde_json::Value>>,
    /// Exact request body the gateway assembled and sent to the upstream,
    /// serialized at the provider send site — byte-identical to the wire
    /// bytes. Stored as a single string. Only when `capture_raw_upstream`
    /// is enabled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bg_request: Option<String>,
    /// Raw upstream response as a single string. Non-streaming: the literal
    /// body (including upstream HTTP error bodies). Streaming: SSE frames
    /// joined with `\n\n`, preserving `event:`/`data:` prefixes, comments,
    /// `[DONE]`, and frames that failed JSON parsing. Only when
    /// `capture_raw_upstream` is enabled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_response: Option<String>,
    /// Standardized error code for failed/interrupted requests. See
    /// `StreamErrorCode` for the canonical values. `None` on success.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    /// Rollback-chain evidence (Response phase only): the first failed
    /// deployment, the origin error, and the per-hop timeline with full
    /// error text. Populated by boom-main when the request went through
    /// the rollback chain (rescued or terminal); `None` on direct hits —
    /// the key serializes away, so legacy segments and readers stay
    /// compatible in both directions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rollback: Option<Arc<serde_json::Value>>,
}

/// Recursively estimate a `serde_json::Value`'s heap footprint: strings by
/// content length (+ String header), containers by their children (+ per-node
/// overhead). Tracks the serialized size closely enough for eviction policy
/// without paying for a serialization pass.
fn approx_value_size(v: &serde_json::Value) -> usize {
    match v {
        serde_json::Value::Null => 8,
        serde_json::Value::Bool(_) => 1,
        serde_json::Value::Number(_) => 24,
        serde_json::Value::String(s) => s.len() + 16,
        serde_json::Value::Array(a) => 16 + a.iter().map(approx_value_size).sum::<usize>(),
        serde_json::Value::Object(o) => o
            .iter()
            .map(|(k, v)| k.len() + 24 + approx_value_size(v))
            .sum::<usize>()
            + 16,
    }
}

/// Canonical error codes used in `PromptLogEntry::error_code`. Stored as
/// strings (not an enum) so the JSONL schema stays open for new codes without
/// a migration. Keep this list in sync with `boom_core::GatewayError` variants.
pub mod error_code {
    pub const CLIENT_DISCONNECTED: &str = "CLIENT_DISCONNECTED";
    /// Normalize an in-stream failure sentinel's code to the SAME
    /// (status, error_code) pair the non-stream error path records:
    /// `timeout` → 504/TIMEOUT; every other upstream/provider failure
    /// (upstream_error / provider_error / upstream_parse_error, plus
    /// provider-reported error types like server_error / overloaded_error)
    /// → 502/UPSTREAM_ERROR, merged — per-code statistics must not split
    /// the same failure class across paths.
    pub fn from_stream_sentinel(code: &str) -> (i32, String) {
        match code {
            "timeout" => (504, TIMEOUT.to_string()),
            _ => (502, UPSTREAM_ERROR.to_string()),
        }
    }
    pub const UPSTREAM_ERROR: &str = "UPSTREAM_ERROR";
    pub const TIMEOUT: &str = "TIMEOUT";
    pub const MODEL_NOT_ALLOWED: &str = "MODEL_NOT_ALLOWED";
    pub const CLIENT_BLOCKED: &str = "CLIENT_BLOCKED";
    pub const RATE_LIMITED: &str = "RATE_LIMITED";
    pub const AUTH_FAILED: &str = "AUTH_FAILED";
    pub const BAD_REQUEST: &str = "BAD_REQUEST";
    pub const INTERNAL_ERROR: &str = "INTERNAL_ERROR";
}

impl PromptLogEntry {
    /// Conservative in-memory size estimate, consumed by the OTLP queue's
    /// byte budget (`OtlpConfig.max_queue_bytes`). JSON values are sized
    /// recursively by node count — no serialization, just cheap pointer
    /// walking — since this runs on every push and eviction. Over-estimating
    /// only drops earlier (safe direction for a budget).
    pub(crate) fn estimated_bytes(&self) -> usize {
        512
            + self.request.as_ref().map_or(0, |v| approx_value_size(v))
            + self.response.as_ref().map_or(0, |v| approx_value_size(v))
            + self.raw_upstream_response.as_ref().map_or(0, |v| approx_value_size(v))
            + self.bg_request.as_ref().map_or(0, |s| s.len() + 16)
            + self.raw_response.as_ref().map_or(0, |s| s.len() + 16)
            + self.headers.as_ref().map_or(0, |h| {
                h.iter().map(|(k, v)| k.len() + v.len() + 32).sum::<usize>()
            })
            + self.request_id.len()
            + self.model.len()
            + self.key_hash.len()
            + self.api_path.len()
            + self.error_message.as_ref().map_or(0, |m| m.len() + 16)
    }

    /// Build the Request-phase entry at request ingress.
    ///
    /// `trace_id` should be the W3C traceparent-derived id when available;
    /// pass `None` and the gateway will mint one upstream. The returned entry
    /// only carries request-phase fields — response fields stay `None`.
    #[allow(clippy::too_many_arguments)]
    pub fn new_request(
        request_id: &str,
        trace_id: Option<String>,
        key_hash: &str,
        key_alias: Option<&str>,
        team_alias: Option<&str>,
        model: &str,
        api_path: &str,
        is_stream: bool,
        request_body: Arc<serde_json::Value>,
        client_ip: Option<&str>,
        headers: Option<HashMap<String, String>>,
    ) -> Self {
        let domain_account = key_alias
            .and_then(|a| a.rsplit_once(' ').map(|(_, last)| last.to_string()));
        Self {
            phase: LogPhase::Request,
            request_id: request_id.to_string(),
            trace_id,
            timestamp: chrono::Utc::now().to_rfc3339(),
            key_hash: key_hash.to_string(),
            team_alias: team_alias.map(|s| s.to_string()),
            model: model.to_string(),
            api_path: api_path.to_string(),
            is_stream,
            client_ip: client_ip.map(|s| s.to_string()),
            domain_account,
            headers,
            request: Some(request_body),
            status_code: None,
            duration_ms: None,
            response: None,
            raw_upstream_response: None,
            bg_request: None,
            raw_response: None,
            error_code: None,
            error_message: None,
            rollback: None,
        }
    }

    /// Build the Response-phase entry by cloning the shared identity fields
    /// from a Request-phase entry. Caller then sets response body / status /
    /// duration / error via the setters below.
    pub fn new_response_from(request_entry: &PromptLogEntry) -> Self {
        Self {
            phase: LogPhase::Response,
            request_id: request_entry.request_id.clone(),
            trace_id: request_entry.trace_id.clone(),
            timestamp: chrono::Utc::now().to_rfc3339(),
            key_hash: request_entry.key_hash.clone(),
            team_alias: request_entry.team_alias.clone(),
            model: request_entry.model.clone(),
            api_path: request_entry.api_path.clone(),
            is_stream: request_entry.is_stream,
            client_ip: request_entry.client_ip.clone(),
            domain_account: request_entry.domain_account.clone(),
            headers: request_entry.headers.clone(),
            request: None,
            status_code: None,
            duration_ms: None,
            response: None,
            raw_upstream_response: None,
            bg_request: None,
            raw_response: None,
            error_code: None,
            error_message: None,
            rollback: None,
        }
    }

    pub fn set_response(&mut self, response: Arc<serde_json::Value>) {
        self.response = Some(response);
    }

    pub fn set_raw_upstream_response(&mut self, raw: Arc<serde_json::Value>) {
        self.raw_upstream_response = Some(raw);
    }

    /// Stamp the raw gateway→upstream exchange captured by the provider
    /// side channel (only when `capture_raw_upstream` is enabled).
    pub fn set_raw_exchange(&mut self, bg_request: Option<String>, raw_response: Option<String>) {
        self.bg_request = bg_request;
        self.raw_response = raw_response;
    }

    pub fn set_status(&mut self, status_code: i32, duration_ms: u64) {
        self.status_code = Some(status_code);
        self.duration_ms = Some(duration_ms);
    }

    pub fn set_error(&mut self, error_code: &str, error_message: String) {
        self.error_code = Some(error_code.to_string());
        self.error_message = Some(error_message);
    }

    /// Attach the rollback-chain evidence (first failure + per-hop errors).
    /// Response-phase only; `None` entries keep the key out of the JSONL.
    pub fn set_rollback(&mut self, rollback: Arc<serde_json::Value>) {
        self.rollback = Some(rollback);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_request_marks_phase_and_leaves_response_none() {
        let entry = PromptLogEntry::new_request(
            "req-1",
            Some("trace-abc".to_string()),
            "keyhash",
            Some("team foo"),
            Some("team-a"),
            "gpt-4",
            "/v1/chat/completions",
            false,
            Arc::new(serde_json::json!({"messages": []})),
            Some("127.0.0.1"),
            None,
        );
        assert_eq!(entry.phase, LogPhase::Request);
        assert_eq!(entry.request_id, "req-1");
        assert_eq!(entry.trace_id.as_deref(), Some("trace-abc"));
        assert_eq!(entry.domain_account.as_deref(), Some("foo"));
        assert!(entry.request.is_some());
        assert!(entry.response.is_none());
        assert!(entry.status_code.is_none());
        assert!(entry.error_code.is_none());
    }

    #[test]
    fn new_response_from_clones_shared_identity_and_sets_phase() {
        let req = PromptLogEntry::new_request(
            "req-2",
            Some("trace-xyz".to_string()),
            "kh",
            Some("acct bar"),
            Some("team-b"),
            "claude-3",
            "/v1/messages",
            true,
            Arc::new(serde_json::json!({})),
            None,
            Some(HashMap::from([("x-trace-id".to_string(), "t1".to_string())])),
        );
        let mut resp = PromptLogEntry::new_response_from(&req);
        assert_eq!(resp.phase, LogPhase::Response);
        assert_eq!(resp.request_id, "req-2");
        assert_eq!(resp.trace_id.as_deref(), Some("trace-xyz"));
        assert_eq!(resp.key_hash, "kh");
        assert_eq!(resp.team_alias.as_deref(), Some("team-b"));
        assert_eq!(resp.model, "claude-3");
        assert!(resp.is_stream);
        assert_eq!(
            resp.headers.as_ref().and_then(|h| h.get("x-trace-id")),
            Some(&"t1".to_string())
        );
        // Response-phase should not carry the request body.
        assert!(resp.request.is_none());
        assert!(resp.response.is_none());

        // Setters mutate response-phase fields.
        resp.set_status(200, 1234);
        resp.set_response(Arc::new(serde_json::json!({"id": "resp-2"})));
        assert_eq!(resp.status_code, Some(200));
        assert_eq!(resp.duration_ms, Some(1234));
        assert!(resp.response.is_some());

        resp.set_error(error_code::CLIENT_DISCONNECTED, "client gone".to_string());
        assert_eq!(resp.error_code.as_deref(), Some(error_code::CLIENT_DISCONNECTED));
        assert_eq!(resp.error_message.as_deref(), Some("client gone"));
    }

    #[test]
    fn phase_serializes_as_lowercase_string() {
        let req = PromptLogEntry::new_request(
            "r",
            None,
            "k",
            None,
            None,
            "m",
            "/p",
            false,
            Arc::new(serde_json::json!({})),
            None,
            None,
        );
        let v = serde_json::to_value(&req).unwrap();
        assert_eq!(v["phase"], "request");

        let resp = PromptLogEntry::new_response_from(&req);
        let v = serde_json::to_value(&resp).unwrap();
        assert_eq!(v["phase"], "response");
    }

    /// Two PromptLogEntry objects pointing at the same Arc should share
    /// the allocation — the foundation of the body single-source design.
    #[test]
    fn body_arc_is_shared_between_request_and_clone() {
        let body = Arc::new(serde_json::json!({"messages": [{"role": "user", "content": "hi"}]}));
        let strong_count_before = Arc::strong_count(&body);
        let entry = PromptLogEntry::new_request(
            "req-arc",
            None,
            "kh",
            None,
            None,
            "m",
            "/p",
            false,
            body.clone(),
            None,
            None,
        );
        // entry.request holds a clone of the Arc, so strong_count incremented.
        assert!(Arc::strong_count(&body) > strong_count_before);
        // The body data is the same — Arc derefs transparently.
        assert_eq!(
            entry.request.as_ref().unwrap().as_ref(),
            &serde_json::json!({"messages": [{"role": "user", "content": "hi"}]})
        );
    }

    /// The `rollback` evidence field: absent when never set (legacy shape
    /// identical), present with the exact JSON when set — the segment
    /// format's both-direction compatibility hinges on this skip.
    #[test]
    fn rollback_field_serializes_only_when_set() {
        let req = PromptLogEntry::new_request(
            "req-rb",
            None,
            "kh",
            None,
            None,
            "m",
            "/v1/chat/completions",
            true,
            Arc::new(serde_json::json!({})),
            None,
            None,
        );
        let mut resp = PromptLogEntry::new_response_from(&req);
        resp.set_status(200, 42);

        // Not set → key absent.
        let plain = serde_json::to_value(&resp).unwrap();
        assert!(plain.get("rollback").is_none());

        // Set → key carries the evidence object verbatim.
        resp.set_rollback(Arc::new(serde_json::json!({
            "first_failed": "a1",
            "first_error": "upstream_error HTTP(500): boom",
            "hops": [
                {"stage": "same", "from": "a1", "to": "a2", "ms": 3, "error": null}
            ]
        })));
        let with_rb = serde_json::to_value(&resp).unwrap();
        let rb = with_rb.get("rollback").expect("rollback key present");
        assert_eq!(rb.get("first_failed"), Some(&serde_json::json!("a1")));
        assert_eq!(
            rb["hops"][0].get("to"),
            Some(&serde_json::json!("a2"))
        );

        // And the legacy reader direction: an entry WITHOUT the field
        // deserializes back with rollback == None.
        let back: PromptLogEntry = serde_json::from_value(plain).unwrap();
        assert!(back.rollback.is_none());
    }
}
