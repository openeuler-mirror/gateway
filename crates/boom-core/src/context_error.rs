//! Context-length error identification — rollback L1 (design doc §4).
//!
//! Identifies upstream "context too long" rejections so the rollback chain
//! (PR4) can fall back to a larger-capability tier. Conservative by design:
//! an unmatched error is NEVER a context error — a false positive would
//! retry a non-context failure on the fallback tier.
//!
//! Input contract: `GatewayError::UpstreamError.message` carries the raw
//! upstream response body (boom-provider puts `resp.text()` there verbatim),
//! so JSON bodies are parsed for `error.code` / `error.message` first;
//! non-JSON bodies fall back to substring matching on the raw text.
//!
//! Matching rules (per `router_settings.rollback.context.patterns`):
//! - `code:<CODE>` — exact match against the JSON `error.code` field;
//! - anything else — substring match against the error message text
//!   (the JSON inner message when parseable, the raw body otherwise).
//! - Empty pattern list = identification off (never matches) — an explicit
//!   way to disable via config; the serde default list is non-empty.
//!
//! Numeric extraction (for PR4's smallest-sufficient-tier selection):
//! - requested tokens: `<digits>` after `requested`, suffix ` token`
//!   (GLM "you requested 210625 tokens", vLLM same phrasing);
//! - max tokens: after `length is ` (GLM "maximum input length is 204799",
//!   vLLM "maximum context length is 262144") or the Anthropic shape
//!   `<n> tokens > <m> maximum`.
//!
//! All scanners are flat `while` loops over byte slices — no recursion, no
//! regex engine, bounded stack by construction.

use crate::error::GatewayError;

/// Identification result. `matched` is the decision; the token numbers are
/// best-effort hints (present on the empirically verified GLM / vLLM /
/// Anthropic error shapes, `None` on anything else — the match still holds).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ContextErrorMatch {
    pub matched: bool,
    /// Tokens the request asked for (parsed from the error text).
    pub requested_tokens: Option<u64>,
    /// The rejecting instance's actual context limit (parsed from the text).
    pub max_tokens: Option<u64>,
}

impl ContextErrorMatch {
    pub fn is_match(&self) -> bool {
        self.matched
    }
}

/// Built-in pattern table (serde default for
/// `router_settings.rollback.context.patterns`). Covers the empirically
/// verified GLM / vLLM / Anthropic stacks.
pub const DEFAULT_CONTEXT_ERROR_PATTERNS: &[&str] = &[
    "code:InputTokenExceeded",      // GLM (error.code, exact)
    "code:context_length_exceeded", // OpenAI / Azure (error.code, exact)
    "maximum input length",         // GLM (message substring)
    "maximum context length",       // vLLM / OpenAI (message substring)
    "prompt is too long",           // Anthropic (message substring)
];

/// Identify a context-length error from an upstream rejection.
///
/// Only HTTP 400 can match: every verified stack rejects over-long prompts
/// at admission with 400; treating other statuses as context errors would
/// be guesswork (and 401/403 have their own failure paths).
pub fn identify(status: u16, upstream_body: &str, patterns: &[String]) -> ContextErrorMatch {
    if status != 400 {
        return ContextErrorMatch::default();
    }

    // ── Surface extraction: JSON first, raw text fallback. Flat. ──
    // The parsed Value stays alive for the whole function so the borrowed
    // message slice remains valid through the numeric scans below.
    // A JSON body exposes ONLY its structured surfaces (error.code /
    // error.message) — falling back to the raw text would let substring
    // patterns accidentally match JSON structure (code/type field names).
    // Non-JSON bodies match on the raw text.
    let parsed: Option<serde_json::Value> = serde_json::from_str(upstream_body).ok();
    let mut code: Option<&str> = None;
    let mut message_text: &str = if parsed.is_some() { "" } else { upstream_body };
    if let Some(v) = parsed.as_ref() {
        // Conventional shapes, tried in order: {"error":{"code","message"}},
        // {"error":"plain"}, {"message":"plain"}.
        if let Some(err) = v.get("error") {
            if let Some(c) = err.get("code").and_then(|c| c.as_str()) {
                code = Some(c);
            }
            if let Some(m) = err.get("message").and_then(|m| m.as_str()) {
                message_text = m;
            } else if let Some(m) = err.as_str() {
                message_text = m;
            }
        } else if let Some(m) = v.get("message").and_then(|m| m.as_str()) {
            message_text = m;
        }
    }

    // ── Pattern evaluation: flat loop, first hit wins. ──
    let mut matched = false;
    for pattern in patterns {
        if let Some(code_pat) = pattern.strip_prefix("code:") {
            if let Some(code) = code {
                if code == code_pat {
                    matched = true;
                    break;
                }
            }
        } else if !pattern.is_empty() && message_text.contains(pattern.as_str()) {
            matched = true;
            break;
        }
    }
    if !matched {
        return ContextErrorMatch::default();
    }

    // ── Numeric hints: flat scanners, best-effort. ──
    ContextErrorMatch {
        matched: true,
        // requested: GLM/old-vLLM put it after "requested"; new-vLLM splits
        // it ("you requested 64000 output tokens and your prompt contains
        // at least 198145 input tokens, for a total of at least 262145
        // tokens") — the total sits after "total of at least"; Anthropic
        // puts it BEFORE " tokens > ".
        requested_tokens: number_after(message_text, "requested", " token")
            .or_else(|| number_after(message_text, "total of at least ", " token"))
            .or_else(|| number_before(message_text, " tokens > ")),
        max_tokens: number_after(message_text, "length is ", " token")
            .or_else(|| number_after(message_text, " tokens > ", " maximum")),
    }
}

impl GatewayError {
    /// L1 identification on a gateway error. Only
    /// [`GatewayError::UpstreamError`] carries an upstream status + body;
    /// every other variant (auth, timeout, parse, …) is a non-match.
    pub fn context_error_match(&self, patterns: &[String]) -> ContextErrorMatch {
        match self {
            Self::UpstreamError { status, message } => identify(*status, message, patterns),
            _ => ContextErrorMatch::default(),
        }
    }
}

/// Scan `text` for `key`, then parse the first digit-run after it; the
/// number is accepted only when `required_suffix` immediately follows the
/// digits (conservative: "requested 210625 tokens" yes, "requested by the
/// client" no). Digit-runs that fail the suffix or overflow u64 are skipped
/// and the scan continues at the next key occurrence. Flat loop, no
/// recursion.
fn number_after(text: &str, key: &str, required_suffix: &str) -> Option<u64> {
    let mut from = 0usize;
    while let Some(rel) = text[from..].find(key) {
        let key_end = from + rel + key.len();
        let bytes = text.as_bytes();
        // Skip whitespace between the key and the number.
        let mut i = key_end;
        while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t') {
            i += 1;
        }
        let digits_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i > digits_start {
            let parsed = text[digits_start..i].parse::<u64>().ok();
            if let Some(n) = parsed {
                if text[i..].starts_with(required_suffix) {
                    return Some(n);
                }
            }
        }
        // No acceptable number at this occurrence — continue scanning.
        from = key_end;
    }
    None
}

/// Mirror of [`number_after`] for the Anthropic shape, where the requested
/// count sits BEFORE the key ("210000 tokens > 200000 maximum"): find the
/// key, walk back over whitespace, parse the digit-run ending there. Flat
/// loop, no recursion.
fn number_before(text: &str, key: &str) -> Option<u64> {
    let bytes = text.as_bytes();
    let mut from = 0usize;
    while let Some(rel) = text[from..].find(key) {
        let key_start = from + rel;
        let mut i = key_start;
        while i > 0 && (bytes[i - 1] == b' ' || bytes[i - 1] == b'\t') {
            i -= 1;
        }
        let digits_end = i;
        while i > 0 && bytes[i - 1].is_ascii_digit() {
            i -= 1;
        }
        if i < digits_end {
            if let Ok(n) = text[i..digits_end].parse::<u64>() {
                return Some(n);
            }
        }
        from = key_start + key.len();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default_patterns() -> Vec<String> {
        DEFAULT_CONTEXT_ERROR_PATTERNS
            .iter()
            .map(|p| p.to_string())
            .collect()
    }

    // ── Real-world samples (empirically verified shapes) ──

    const GLM_BODY: &str = r#"{"error":{"code":"InputTokenExceeded","type":"invalid_request_error","message":"This model's maximum input length is 204799 tokens. However, you requested 210625 tokens. Please reduce the length of the prompt or the messages.","param":null}}"#;

    const VLLM_BODY: &str = r#"{"object":"error","message":"This model's maximum context length is 262144 tokens. However, you requested 262145 tokens. ","type":"BadRequestError","param":null,"code":400}"#;

    const ANTHROPIC_BODY: &str = r#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: 210000 tokens > 200000 maximum"}}"#;

    #[test]
    fn glm_sample_matches_with_numbers() {
        let m = identify(400, GLM_BODY, &default_patterns());
        assert!(m.is_match());
        assert_eq!(m.requested_tokens, Some(210625));
        assert_eq!(m.max_tokens, Some(204799));
    }

    #[test]
    fn vllm_sample_matches_with_numbers() {
        let m = identify(400, VLLM_BODY, &default_patterns());
        assert!(m.is_match());
        assert_eq!(m.requested_tokens, Some(262145));
        assert_eq!(m.max_tokens, Some(262144));
    }

    const OPENAI_BODY: &str = r#"{"error":{"message":"This model's maximum context length is 16385 tokens. However, you requested 17285 tokens, which is the length of the messages and tools you submitted. Please reduce the length of the messages or tools.","type":"invalid_request_error","param":"messages","code":"context_length_exceeded"}}"#;

    #[test]
    fn openai_sample_matches_with_numbers() {
        let m = identify(400, OPENAI_BODY, &default_patterns());
        assert!(m.is_match());
        assert_eq!(m.requested_tokens, Some(17285));
        assert_eq!(m.max_tokens, Some(16385));
        // code-only 命中路径：message 换成无关措辞，code 仍命中
        let code_only = r#"{"error":{"code":"context_length_exceeded","message":"nope"}}"#;
        assert!(identify(400, code_only, &default_patterns()).is_match());
    }

    #[test]
    fn anthropic_sample_matches_with_numbers() {
        let m = identify(400, ANTHROPIC_BODY, &default_patterns());
        assert!(m.is_match());
        assert_eq!(m.requested_tokens, Some(210000));
        assert_eq!(m.max_tokens, Some(200000));
    }

    // ── Wrapper-shaped upstream bodies ("text: {json}") ──

    /// Real production shape: the upstream prefixes the JSON with an
    /// exception-style message and the inner `code` is a NUMERIC status
    /// echo. Before wrapper handling, every extractor failed on this body
    /// and the three recording paths each fell to their own placeholder
    /// ("unknown" / "HTTP_400"), splitting one request across codes.
    const WRAPPER_BODY: &str = concat!(
        r#"Context length exceeded: {"error":{"message":"This model's maximum context length is 262144 tokens. "#,
        r#"However, you requested 64000 output tokens and your prompt contains at least 198145 input tokens, "#,
        r#"for a total of at least 262145 tokens.","type":"BadRequestError","param":"input_tokens","code":400}}"#,
    );

    #[test]
    fn wrapper_body_code_extraction_falls_to_message_snippet() {
        // Numeric code is an HTTP-status echo → not a string code → None.
        assert_eq!(extract_error_code(WRAPPER_BODY), None);
        // The message IS reachable through the wrapper.
        let msg = extract_error_message(WRAPPER_BODY).expect("message extracted");
        assert!(
            msg.starts_with("This model's maximum context length is"),
            "{}",
            msg
        );
        // Canonical format: reason snippet + HTTP(status), never
        // "unknown"/"HTTP_400".
        let e = GatewayError::UpstreamError {
            status: 400,
            message: WRAPPER_BODY.to_string(),
        };
        let code = error_code_of(&e);
        assert!(
            code.starts_with("This model's maximum context length is"),
            "{}",
            code
        );
        assert!(code.ends_with("HTTP(400)"), "{}", code);
        assert!(!code.contains("HTTP_400"));
        assert!(!code.contains("unknown"));
    }

    #[test]
    fn error_code_map_caps_distinct_shapes() {
        use std::sync::atomic::Ordering;
        let pm = PerModelRollback::default();
        // 灌满 64 个不同形态
        for i in 0..PerModelRollback::MAX_DISTINCT_CODES {
            pm.record_error_code("retry_error", &format!("shape-{i}"));
        }
        // 第 65 个新形态 → 丢弃
        pm.record_error_code("retry_error", "shape-new");
        assert_eq!(pm.error_codes.len(), PerModelRollback::MAX_DISTINCT_CODES);
        assert!(!pm.error_codes.contains_key("retry_error:shape-new"));
        // 既有键继续计数
        pm.record_error_code("retry_error", "shape-0");
        assert_eq!(
            pm.error_codes
                .get("retry_error:shape-0")
                .unwrap()
                .load(Ordering::Relaxed),
            2
        );
    }

    #[test]
    fn wrapper_body_with_string_code_is_found() {
        let body = r#"boom: {"error":{"code":"InputTokenExceeded","message":"x"}}"#;
        assert_eq!(
            extract_error_code(body).as_deref(),
            Some("InputTokenExceeded")
        );
    }

    #[test]
    fn wrapper_body_identifies_as_context_error() {
        // L1 works through the wrapper via raw-text substring matching.
        let m = identify(400, WRAPPER_BODY, &default_patterns());
        assert!(m.matched, "wrapper body must identify as a context error");
        assert_eq!(m.requested_tokens, Some(262145));
        assert_eq!(m.max_tokens, Some(262144));
    }

    // ── Matching semantics ──

    #[test]
    fn code_exact_match_beats_odd_message() {
        // code 命中：即使 message 是非上下文措辞
        let body = r#"{"error":{"code":"InputTokenExceeded","message":"nope"}}"#;
        assert!(identify(400, body, &default_patterns()).is_match());
    }

    #[test]
    fn non_400_never_matches() {
        for status in [401u16, 403, 404, 429, 500, 502, 503] {
            let m = identify(status, GLM_BODY, &default_patterns());
            assert!(!m.is_match(), "status {} must not match", status);
        }
    }

    #[test]
    fn unrelated_400_does_not_match() {
        let body = r#"{"error":{"code":"InvalidModel","message":"model not found"}}"#;
        assert!(!identify(400, body, &default_patterns()).is_match());
        assert!(!identify(400, "bad request", &default_patterns()).is_match());
    }

    #[test]
    fn non_json_body_falls_back_to_substring() {
        // 非 JSON 原文命中 message 子串
        let raw = "BadRequestError: This model's maximum context length is 4096 tokens. However, you requested 5000 tokens.";
        let m = identify(400, raw, &default_patterns());
        assert!(m.is_match());
        assert_eq!(m.requested_tokens, Some(5000));
        assert_eq!(m.max_tokens, Some(4096));
    }

    #[test]
    fn code_prefix_is_exact_message_pattern_is_substring() {
        // code:InputTokenExceeded 精确匹配 code 字段
        let body = r#"{"error":{"code":"InputTokenExceeded"}}"#;
        let code_pat = vec!["code:InputTokenExceeded".to_string()];
        assert!(identify(400, body, &code_pat).is_match());
        // 不带 code: 前缀的同名模式只做 message 子串——code-only body 不命中
        let msg_pat = vec!["InputTokenExceeded".to_string()];
        assert!(!identify(400, body, &msg_pat).is_match());
        // 但 message 里包含该词时命中
        let body2 = r#"{"error":{"message":"error InputTokenExceeded occurred"}}"#;
        assert!(identify(400, body2, &msg_pat).is_match());
    }

    #[test]
    fn custom_patterns_and_empty_list() {
        let body = r#"{"error":{"code":"CtxTooLong","message":"whatever"}}"#;
        let custom = vec!["code:CtxTooLong".to_string()];
        assert!(identify(400, body, &custom).is_match());
        // 空模式表 = 识别关闭
        assert!(!identify(400, GLM_BODY, &[]).is_match());
    }

    #[test]
    fn malformed_numbers_dont_panic_or_block_match() {
        // 溢出 u64 的数字串：跳过，不 panic，匹配保持
        let raw =
            "maximum context length is 99999999999999999999999999 tokens. you requested 12 tokens";
        let m = identify(400, raw, &default_patterns());
        assert!(m.is_match());
        assert_eq!(m.requested_tokens, Some(12));
        assert_eq!(m.max_tokens, None, "overflowing max run must be skipped");
        // requested 无 token 后缀 → None，匹配保持
        let raw2 = "maximum context length is 100 tokens. requested by the client";
        let m2 = identify(400, raw2, &default_patterns());
        assert!(m2.is_match());
        assert_eq!(m2.requested_tokens, None);
        assert_eq!(m2.max_tokens, Some(100));
    }

    #[test]
    fn gateway_error_helper_delegates_and_gates() {
        let e = GatewayError::UpstreamError {
            status: 400,
            message: GLM_BODY.to_string(),
        };
        let m = e.context_error_match(&default_patterns());
        assert!(m.is_match());
        assert_eq!(m.requested_tokens, Some(210625));

        // 非 UpstreamError 变体：直接 no-match
        let other = GatewayError::ProviderError("x".to_string());
        assert!(!other.context_error_match(&default_patterns()).is_match());
        // UpstreamError 但非 400：no-match
        let e401 = GatewayError::UpstreamError {
            status: 401,
            message: GLM_BODY.to_string(),
        };
        assert!(!e401.context_error_match(&default_patterns()).is_match());
    }

    #[test]
    fn number_after_scanner_basics() {
        assert_eq!(
            number_after("you requested 42 tokens", "requested", " token"),
            Some(42)
        );
        assert_eq!(
            number_after(
                "requested 7 tokens twice: requested 8 tokens",
                "requested",
                " token"
            ),
            Some(7)
        );
        assert_eq!(
            number_after("requested 9 people", "requested", " token"),
            None
        );
        assert_eq!(number_after("nothing here", "requested", " token"), None);
        assert_eq!(
            number_after("a tokens > 5 maximum", " tokens > ", " maximum"),
            Some(5)
        );
        assert_eq!(
            number_after(" tokens >  maximum", " tokens > ", " maximum"),
            None
        );
        assert_eq!(
            number_before("210000 tokens > 200000 maximum", " tokens > "),
            Some(210000)
        );
        assert_eq!(
            number_before("no digits tokens > 5 maximum", " tokens > "),
            None
        );
        assert_eq!(number_before("nothing", " tokens > "), None);
    }
}

// ═══════════════════════════════════════════════════════════════════
// ═══════════════════════════════════════════════════════════════════
// RollbackStats — chain-level counters for the debug page
// (docs/rollback-design.md §6.1)
// ═══════════════════════════════════════════════════════════════════

/// Process-lifetime rollback counters, mirroring the KvcSchedulerStats
/// pattern: held at AppState top level (survives config reloads — the
/// module's functions are stateless, so per-module fields would reset).
///
/// Chain vocabulary (rollback-design.md §6.1). Three invariants hold by
/// construction (the debug pane displays them):
///   ① triggers == s1_selected + s1_no_candidate
///   ② s1_error + s1_no_candidate ==
///     s2_selected + s2_unset + s2_permission_denied + s2_no_target
///       + s2_gate_skipped
///   ③ s1_selected == s1_success + s1_error + s1_guard_error + s1_cancelled
///     s2_selected == s2_success + s2_error + s2_guard_error + s2_cancelled
/// (guard errors, the permission gate, and cancellation are terminal — a
/// guard-swap failure made no provider call, a gated-out stage2 makes none,
/// and a cancelled hop (request future dropped mid-retry, client
/// disconnect) lost its real terminal — the Drop backstop records the
/// cancelled bucket so ③ closes; none of the three flows into stage2.)
///
/// Pools the chain never runs on (chain_capable == false — handler's
/// non-clone path) produce NO records at all: "不生效不可怕，不可见才
/// 可怕" cuts both ways — zero counters IS the visibility for them.
#[derive(Default)]
pub struct RollbackStats {
    /// Provider Err entering the chain (every admission-phase error on a
    /// capable pool — no error-class filter; design U1).
    triggers: std::sync::atomic::AtomicU64,
    // ── stage1 (same-model retry) ──
    /// A stage1 candidate was selected (retry follows).
    s1_selected: std::sync::atomic::AtomicU64,
    /// No stage1 candidate (single-instance pool, or the error class's
    /// candidate set is empty — e.g. context error in an all-undeclared
    /// pool). These flow straight to the stage2 evaluation.
    s1_no_candidate: std::sync::atomic::AtomicU64,
    s1_success: std::sync::atomic::AtomicU64,
    /// The stage1 retry call itself failed → stage2 evaluation.
    s1_error: std::sync::atomic::AtomicU64,
    /// Stage1 guard swap failed — terminal (no call made).
    s1_guard_error: std::sync::atomic::AtomicU64,
    /// Stage1 retry cancelled mid-flight (request future dropped between
    /// selection and terminal — client disconnect). Closes invariant ③
    /// under cancellation; see record_s1_cancelled.
    s1_cancelled: std::sync::atomic::AtomicU64,
    // ── stage2 (cross-model retry) ──
    /// Stage2 evaluated, no rollback target configured.
    s2_unset: std::sync::atomic::AtomicU64,
    /// Stage2 evaluated, target configured, but the key lacks access to
    /// the target model — stage2 blocked by permission (design U9 revised).
    s2_permission_denied: std::sync::atomic::AtomicU64,
    /// Stage2 evaluated, target pool has no candidates (empty/gone, or
    /// no declared instances for a context error — design §4.2).
    s2_no_target: std::sync::atomic::AtomicU64,
    /// Context capability gate skipped stage2 (target's best declared
    /// tier < requested tokens — provably futile, design §4.2).
    s2_gate_skipped: std::sync::atomic::AtomicU64,
    s2_selected: std::sync::atomic::AtomicU64,
    s2_success: std::sync::atomic::AtomicU64,
    s2_error: std::sync::atomic::AtomicU64,
    s2_guard_error: std::sync::atomic::AtomicU64,
    s2_cancelled: std::sync::atomic::AtomicU64,
    // ── final disposition ──
    /// Final error matched the context patterns → the client got a 400
    /// passthrough (agents stop retrying; design U10). CHAIN failures only
    /// — feeds the 未救回 breakdown's context bucket.
    passthrough_400: std::sync::atomic::AtomicU64,
    /// Same pattern match but on a chain-UNARMED pool (inert branch: single
    /// instance / no target — rb_fail! runs finalize without any chain
    /// events). Kept separate so the 未救回 breakdown never attributes
    /// non-chain passthroughs to chain failures (review 2026-12-01).
    passthrough_400_inert: std::sync::atomic::AtomicU64,
    /// First-try affinity direct hit on a rollback-capable pool
    /// (convergence-rate numerator — memory-follow is working).
    affinity_direct: std::sync::atomic::AtomicU64,
    /// Per-model breakdown (debug pane tree view).
    models: dashmap::DashMap<String, PerModelRollback>,
}

/// Serializable point-in-time snapshot. Field names are the dashboard API
/// contract (`GET /admin/stats/rollback`) AND the per-model event
/// vocabulary — the frontend tree keys map event names directly.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct RollbackStatsSnapshot {
    pub triggers: u64,
    pub s1_selected: u64,
    pub s1_no_candidate: u64,
    pub s1_success: u64,
    pub s1_error: u64,
    pub s1_guard_error: u64,
    pub s1_cancelled: u64,
    pub s2_unset: u64,
    pub s2_permission_denied: u64,
    pub s2_no_target: u64,
    pub s2_gate_skipped: u64,
    pub s2_selected: u64,
    pub s2_success: u64,
    pub s2_error: u64,
    pub s2_guard_error: u64,
    pub s2_cancelled: u64,
    pub passthrough_400: u64,
    pub passthrough_400_inert: u64,
    pub affinity_direct: u64,
    /// Per-model tree breakdown (keyed by model_name).
    pub models: std::collections::BTreeMap<String, PerModelRollbackSnapshot>,
}

/// Per-model rollback counters for the debug pane's tree breakdown.
/// Keyed by model_name; entries live for the process lifetime.
///
/// Event vocabulary (snapshot field names — no alias layer):
/// "trigger" / "s1_selected" / "s1_no_candidate" / "s1_success" /
/// "s1_error" / "s1_guard_error" / "s2_unset" / "s2_no_target" /
/// "s2_gate_skipped" / "s2_selected" / "s2_success" / "s2_error" /
/// "s2_guard_error" / "passthrough_400" / "affinity_direct".
/// The s1_/s2_ prefix IS the stage dimension on the deploys edges.
#[derive(Default)]
pub struct PerModelRollback {
    /// event name → count.
    pub events: dashmap::DashMap<String, std::sync::atomic::AtomicU64>,
    /// Error-code breakdown for error-carrying events. Key = "{event}:{code}".
    pub error_codes: dashmap::DashMap<String, std::sync::atomic::AtomicU64>,
    /// Deployment-dimension tallies per event (from / from→to), the
    /// s1_/s2_ prefix carrying the stage. Key = "{event}:{code}|{edge}".
    /// Bounded by MAX_DISTINCT_DEPLOYS.
    pub deploys: dashmap::DashMap<String, std::sync::atomic::AtomicU64>,
    /// Cumulative retry duration (ms) — divide by success count for avg.
    pub retry_ms_sum: std::sync::atomic::AtomicU64,
    /// Successful retries (per-model; the avg denominator).
    pub retry_success_n: std::sync::atomic::AtomicU64,
}

/// Serializable per-model snapshot.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct PerModelRollbackSnapshot {
    /// event name → count (the s1_/s2_ prefix carries the stage).
    pub events: std::collections::BTreeMap<String, u64>,
    /// Error-code breakdown. Key = "{event}:{code}".
    pub error_codes: std::collections::BTreeMap<String, u64>,
    /// Deployment tallies per event: key "{event}:{code}|{from}" (no
    /// retry) or "{event}:{code}|{from}→{to}" (retry edge). Rendered as
    /// mono sub-rows in the tree.
    pub deploys: std::collections::BTreeMap<String, u64>,
    /// Average retry duration in ms (None when no successful retries yet).
    pub avg_retry_ms: Option<u64>,
}

impl PerModelRollback {
    /// Distinct-code cap per model. The code key comes from the upstream
    /// message SNIPPET when no structured error.code exists — a chatty
    /// upstream that prefixes messages with timestamps/request-ids would
    /// mint a new key per request and grow the map without bound
    /// (~250B/entry; 10K req/day ≈ 2.5MB/day). Real error shapes are a
    /// handful; 64 is generous. Beyond the cap new keys are dropped (the
    /// totals keep counting — only the per-code breakdown saturates).
    const MAX_DISTINCT_CODES: usize = 64;

    /// Deploy-dimension cap per model: keys are deployment ids (deployment
    /// churn — delete/re-add mints new uuids — grows the map slowly). Real
    /// pools have a handful of instances; 64 is generous.
    const MAX_DISTINCT_DEPLOYS: usize = 64;

    /// Event names are the SNAPSHOT FIELD NAMES — the single vocabulary
    /// shared by per-model counters, error_codes and deploys keys, the
    /// frontend eventKeys and the snapshot struct. No short-name alias
    /// layer anywhere.
    pub fn record(&self, event: &str) {
        self.events
            .entry(event.to_string())
            .or_default()
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// Record one deployment-dimension tally under an event + ITS code —
    /// the JOINT distribution, so the tree can nest edges under the exact
    /// error code they occurred with (multi-code nodes stay truthful).
    /// Key: "{event}:{code}|{edge}" (edge = "from" or "from→to"; code may
    /// be empty for codeless decisions like s1_selected). Same full-name
    /// prefix scheme as error_codes.
    fn record_deploy(&self, event: &str, code: &str, from: Option<&str>, to: Option<&str>) {
        let edge = match (from, to) {
            (Some(f), Some(t2)) => format!("{}→{}", f, t2),
            (Some(f), None) => f.to_string(),
            _ => return, // no deployment identity — nothing useful to tally
        };
        let key = format!("{}:{}|{}", event, code, edge);
        if self.deploys.len() >= Self::MAX_DISTINCT_DEPLOYS && !self.deploys.contains_key(&key) {
            return;
        }
        self.deploys
            .entry(key)
            .or_default()
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// Record an error code for any event type. Key = "{event}:{code}".
    pub fn record_error_code(&self, event: &str, code: &str) {
        let key = format!("{}:{}", event, code);
        if self.error_codes.len() >= Self::MAX_DISTINCT_CODES
            && !self.error_codes.contains_key(&key)
        {
            return; // cap reached and this is a NEW shape — drop it
        }
        self.error_codes
            .entry(key)
            .or_default()
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// Record a successful retry with its duration (ms) for avg computation.
    /// The event label itself is recorded by the caller via `record()`.
    pub fn record_success_ms(&self, ms: u64) {
        self.retry_success_n
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.retry_ms_sum
            .fetch_add(ms, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> PerModelRollbackSnapshot {
        use std::sync::atomic::Ordering::Relaxed;
        PerModelRollbackSnapshot {
            events: self
                .events
                .iter()
                .map(|e| (e.key().clone(), e.value().load(Relaxed)))
                .collect(),
            error_codes: self
                .error_codes
                .iter()
                .map(|e| (e.key().clone(), e.value().load(Relaxed)))
                .collect(),
            deploys: self
                .deploys
                .iter()
                .map(|e| (e.key().clone(), e.value().load(Relaxed)))
                .collect(),
            avg_retry_ms: {
                let count = self.retry_success_n.load(Relaxed);
                self.retry_ms_sum.load(Relaxed).checked_div(count)
            },
        }
    }
}

impl RollbackStats {
    pub fn new() -> Self {
        Self::default()
    }

    /// Per-model event recording — call alongside the global bump at each
    /// increment point. The tree on the debug pane renders from this map.
    fn record_model(&self, model: &str, event: &str) {
        // entry() is upsert semantics — single shard lock acquisition
        // regardless of key existence (vs get_mut + entry double lock).
        self.models
            .entry(model.to_string())
            .or_default()
            .record(event);
    }

    /// Record an error code for a specific model and event type.
    fn record_model_error_code(&self, model: &str, event: &str, code: &str) {
        self.models
            .entry(model.to_string())
            .or_default()
            .record_error_code(event, code);
    }

    /// Deployment-dimension tally for a specific model and event. The
    /// s1_/s2_ event prefix is the stage dimension on the edge key
    /// (rollback-design.md §6.1 — e.g. "s2_success:HTTP_500|A1→B1").
    fn record_model_deploys(
        &self,
        model: &str,
        event: &str,
        code: &str,
        from: Option<&str>,
        to: Option<&str>,
    ) {
        self.models
            .entry(model.to_string())
            .or_default()
            .record_deploy(event, code, from, to);
    }

    fn record_model_success_ms(&self, model: &str, ms: u64) {
        self.models
            .entry(model.to_string())
            .or_default()
            .record_success_ms(ms);
    }

    /// Snapshot of per-model counters, sorted by model name.
    pub fn model_snapshots(&self) -> std::collections::BTreeMap<String, PerModelRollbackSnapshot> {
        self.models
            .iter()
            .map(|entry| (entry.key().clone(), entry.value().snapshot()))
            .collect()
    }

    fn rb_bump(field: &std::sync::atomic::AtomicU64) {
        field.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    // ═══ Error-event recording: one composite method per event ═══
    // THE ONLY way error stats are produced. Each takes the ERROR and
    // derives the tree code internally via [`error_code_of`] — callers
    // cannot hand-craft codes, so one request shows the identical code
    // string under every tree section. The error_codes key is the SNAPSHOT
    // FIELD NAME (e.g. "s1_error:HTTP_500"), which is exactly the
    // frontend's eventKey — the two sides match by construction, no alias
    // layer.
    //
    // Bump placement (invariants ①②③ above):
    // - record_trigger bumps triggers only (every chain entry).
    // - s1_* decision methods bump their own counter; s1_selected/s1_no_
    //   candidate partition triggers (inv ①).
    // - s2_unset/no_target/gate_skipped/selected partition the stage2
    //   entries = s1_error + s1_no_candidate (inv ②).
    // - success/error/guard are outcomes of a selection (inv ③) — they do
    //   NOT bump the decision counters.

    /// Chain entry: a provider Err on a capable pool. Every chain counts
    /// exactly one trigger, whatever happens after.
    pub fn record_trigger(&self, model: &str, error: &GatewayError, from: Option<&str>) -> String {
        Self::rb_bump(&self.triggers);
        self.record_model(model, "trigger");
        let code = error_code_of(error);
        self.record_model_error_code(model, "trigger", &code);
        self.record_model_deploys(model, "trigger", &code, from, None);
        code
    }

    /// stage1 decision: no same-model candidate (single-instance pool, or
    /// the error class's candidate set is empty — context error in an
    /// all-undeclared pool). Flows into the stage2 evaluation.
    pub fn record_s1_no_candidate(
        &self,
        model: &str,
        error: Option<&GatewayError>,
        from: Option<&str>,
    ) {
        Self::rb_bump(&self.s1_no_candidate);
        self.record_model(model, "s1_no_candidate");
        if let Some(e) = error {
            let code = error_code_of(e);
            self.record_model_error_code(model, "s1_no_candidate", &code);
            self.record_model_deploys(model, "s1_no_candidate", &code, from, None);
        }
    }

    /// stage1 decision: a candidate was selected (retry follows).
    pub fn record_s1_selected(&self, model: &str, from: Option<&str>, to: Option<&str>) {
        Self::rb_bump(&self.s1_selected);
        self.record_model(model, "s1_selected");
        self.record_model_deploys(model, "s1_selected", "", from, to);
    }

    /// stage1 retry succeeded. `fixed_error` = the ORIGINAL error the
    /// chain recovered from — its code feeds the success tree's sub-rows
    /// ("修复了什么错误、各多少次").
    pub fn record_s1_success(
        &self,
        model: &str,
        fixed_error: &GatewayError,
        ms: u64,
        from: Option<&str>,
        to: Option<&str>,
    ) {
        Self::rb_bump(&self.s1_success);
        self.record_model(model, "s1_success");
        self.record_model_success_ms(model, ms);
        let code = error_code_of(fixed_error);
        self.record_model_error_code(model, "s1_success", &code);
        self.record_model_deploys(model, "s1_success", &code, from, to);
    }

    /// stage1 retry call failed (guard swap succeeded — a call was made)
    /// → stage2 evaluation.
    pub fn record_s1_error(
        &self,
        model: &str,
        error: &GatewayError,
        from: Option<&str>,
        to: Option<&str>,
    ) {
        Self::rb_bump(&self.s1_error);
        self.record_model(model, "s1_error");
        let code = error_code_of(error);
        self.record_model_error_code(model, "s1_error", &code);
        self.record_model_deploys(model, "s1_error", &code, from, to);
    }

    /// stage1 guard swap failed — terminal (no retry call was made).
    pub fn record_s1_guard_error(
        &self,
        model: &str,
        error: &GatewayError,
        from: Option<&str>,
        to: Option<&str>,
    ) {
        Self::rb_bump(&self.s1_guard_error);
        self.record_model(model, "s1_guard_error");
        let code = error_code_of(error);
        self.record_model_error_code(model, "s1_guard_error", &code);
        self.record_model_deploys(model, "s1_guard_error", &code, from, to);
    }

    /// Stage1 retry cancelled mid-flight: the request future was dropped
    /// (client disconnect) between selection and the terminal record. The
    /// terminal bucket is lost forever, so the guard (attempt.rs) records
    /// this bucket instead — invariant ③ stays closed under cancellation
    /// (production 2026-12-01: 触发4/失败3 never reconciled; stress runs
    /// showed thousands of these under client-timeout overload).
    pub fn record_s1_cancelled(&self, model: &str, from: Option<&str>, to: Option<&str>) {
        Self::rb_bump(&self.s1_cancelled);
        self.record_model(model, "s1_cancelled");
        // No error code: the terminal outcome is unknowable (cancelled).
        // Empty code segment mirrors s1_selected's deploy-edge key shape.
        self.record_model_deploys(model, "s1_cancelled", "", from, to);
    }

    /// stage2 counterpart of [`record_s1_cancelled`].
    pub fn record_s2_cancelled(&self, model: &str, from: Option<&str>, to: Option<&str>) {
        Self::rb_bump(&self.s2_cancelled);
        self.record_model(model, "s2_cancelled");
        self.record_model_deploys(model, "s2_cancelled", "", from, to);
    }

    /// stage2 evaluation: no rollback target configured for the model.
    pub fn record_s2_unset(&self, model: &str) {
        Self::rb_bump(&self.s2_unset);
        self.record_model(model, "s2_unset");
    }

    /// stage2 evaluation: target configured but key lacks access — blocked.
    /// Distinct from s2_unset (no target configured): operators need to
    /// tell "forgot to configure" from "configured but key can't use it".
    pub fn record_s2_permission_denied(&self, model: &str) {
        Self::rb_bump(&self.s2_permission_denied);
        self.record_model(model, "s2_permission_denied");
    }

    /// stage2 evaluation: target configured but no candidates (pool
    /// empty/gone, or a context error with no declared instances in the
    /// target pool — design §4.2: an undeclared instance is not a context
    /// rollback target). `error` = the error that drove the chain here.
    pub fn record_s2_no_target(
        &self,
        model: &str,
        error: Option<&GatewayError>,
        from: Option<&str>,
    ) {
        Self::rb_bump(&self.s2_no_target);
        self.record_model(model, "s2_no_target");
        if let Some(e) = error {
            let code = error_code_of(e);
            self.record_model_error_code(model, "s2_no_target", &code);
            self.record_model_deploys(model, "s2_no_target", &code, from, None);
        }
    }

    /// stage2 context capability gate: the target's best declared tier is
    /// below the parsed requested tokens — provably futile, skipped
    /// (design §4.2). `error` = the original context error (code feeds the
    /// tree).
    pub fn record_s2_gate_skipped(&self, model: &str, error: &GatewayError, from: Option<&str>) {
        Self::rb_bump(&self.s2_gate_skipped);
        self.record_model(model, "s2_gate_skipped");
        let code = error_code_of(error);
        self.record_model_error_code(model, "s2_gate_skipped", &code);
        self.record_model_deploys(model, "s2_gate_skipped", &code, from, None);
    }

    /// stage2 decision: a cross-model candidate was selected (retry follows).
    pub fn record_s2_selected(&self, model: &str, from: Option<&str>, to: Option<&str>) {
        Self::rb_bump(&self.s2_selected);
        self.record_model(model, "s2_selected");
        self.record_model_deploys(model, "s2_selected", "", from, to);
    }

    /// stage2 retry succeeded (cross-model). `fixed_error` = the ORIGINAL
    /// error the chain recovered from.
    pub fn record_s2_success(
        &self,
        model: &str,
        fixed_error: &GatewayError,
        ms: u64,
        from: Option<&str>,
        to: Option<&str>,
    ) {
        Self::rb_bump(&self.s2_success);
        self.record_model(model, "s2_success");
        self.record_model_success_ms(model, ms);
        let code = error_code_of(fixed_error);
        self.record_model_error_code(model, "s2_success", &code);
        self.record_model_deploys(model, "s2_success", &code, from, to);
    }

    /// stage2 retry call failed.
    pub fn record_s2_error(
        &self,
        model: &str,
        error: &GatewayError,
        from: Option<&str>,
        to: Option<&str>,
    ) {
        Self::rb_bump(&self.s2_error);
        self.record_model(model, "s2_error");
        let code = error_code_of(error);
        self.record_model_error_code(model, "s2_error", &code);
        self.record_model_deploys(model, "s2_error", &code, from, to);
    }

    /// stage2 guard swap failed — terminal.
    pub fn record_s2_guard_error(
        &self,
        model: &str,
        error: &GatewayError,
        from: Option<&str>,
        to: Option<&str>,
    ) {
        Self::rb_bump(&self.s2_guard_error);
        self.record_model(model, "s2_guard_error");
        let code = error_code_of(error);
        self.record_model_error_code(model, "s2_guard_error", &code);
        self.record_model_deploys(model, "s2_guard_error", &code, from, to);
    }

    /// Final passthrough: the client got the identified context error back
    /// (after the 502→400 conversion). Outside all three invariants;
    /// per-model part only when the model is known.
    pub fn record_passthrough_400(
        &self,
        model: Option<&str>,
        error: &GatewayError,
        from: Option<&str>,
    ) -> String {
        Self::rb_bump(&self.passthrough_400);
        let code = error_code_of(error);
        if let Some(m) = model {
            self.record_model(m, "passthrough_400");
            self.record_model_error_code(m, "passthrough_400", &code);
            self.record_model_deploys(m, "passthrough_400", &code, from, None);
        }
        code
    }

    /// Chain-EXTERNAL passthrough: the same pattern match on a pool the
    /// chain never armed (inert branch). Separate counter + separate
    /// per-model event name so the 未救回 breakdown (which partitions
    /// CHAIN failures) cannot absorb non-chain requests.
    pub fn record_passthrough_400_inert(
        &self,
        model: Option<&str>,
        error: &GatewayError,
        from: Option<&str>,
    ) -> String {
        Self::rb_bump(&self.passthrough_400_inert);
        let code = error_code_of(error);
        if let Some(m) = model {
            self.record_model(m, "passthrough_400_inert");
            self.record_model_error_code(m, "passthrough_400_inert", &code);
            self.record_model_deploys(m, "passthrough_400_inert", &code, from, None);
        }
        code
    }

    /// First-try affinity direct hit on a capable pool (convergence-rate
    /// numerator). Success metric — no code, not part of invariant ①.
    pub fn record_affinity_direct(&self, model: &str) {
        Self::rb_bump(&self.affinity_direct);
        self.record_model(model, "affinity_direct");
    }

    pub fn snapshot(&self) -> RollbackStatsSnapshot {
        use std::sync::atomic::Ordering::Relaxed;
        RollbackStatsSnapshot {
            triggers: self.triggers.load(Relaxed),
            s1_selected: self.s1_selected.load(Relaxed),
            s1_no_candidate: self.s1_no_candidate.load(Relaxed),
            s1_success: self.s1_success.load(Relaxed),
            s1_error: self.s1_error.load(Relaxed),
            s1_guard_error: self.s1_guard_error.load(Relaxed),
            s1_cancelled: self.s1_cancelled.load(Relaxed),
            s2_unset: self.s2_unset.load(Relaxed),
            s2_permission_denied: self.s2_permission_denied.load(Relaxed),
            s2_no_target: self.s2_no_target.load(Relaxed),
            s2_gate_skipped: self.s2_gate_skipped.load(Relaxed),
            s2_selected: self.s2_selected.load(Relaxed),
            s2_success: self.s2_success.load(Relaxed),
            s2_error: self.s2_error.load(Relaxed),
            s2_guard_error: self.s2_guard_error.load(Relaxed),
            s2_cancelled: self.s2_cancelled.load(Relaxed),
            passthrough_400: self.passthrough_400.load(Relaxed),
            passthrough_400_inert: self.passthrough_400_inert.load(Relaxed),
            affinity_direct: self.affinity_direct.load(Relaxed),
            models: self.model_snapshots(),
        }
    }
}

/// Extract the upstream error code from an error body (e.g. "InputTokenExceeded").
/// Returns None for non-JSON bodies or bodies without an error.code field.
/// Used by the rollback stats to show WHY each model's errors occurred.
/// Unified error identifier: the most useful "why" string for the debug
/// pane's per-model tree. Tries the upstream JSON error.code first (e.g.
/// "InputTokenExceeded"), falls back to the HTTP status (e.g. "HTTP_502"),
/// then to the GatewayError variant name (e.g. "timeout"). Used by ALL
/// error-code recording paths so every tree sub-row shows the same style.
/// THE public error-extraction function — every recording path (attempt.rs
/// ×4, routes.rs else-branches, finalize.rs) goes through here and through
/// nowhere else, so one request's code is identical across every tree
/// section. Priority: string error.code → error.message snippet (40 chars,
/// word-boundary cut) → first-line snippet → HTTP(status) fallback, in the
/// canonical "reason… HTTP(status)" format.
pub fn error_code_of(error: &GatewayError) -> String {
    match error {
        GatewayError::UpstreamError { status, message } => {
            if let Some(code) = extract_error_code(message) {
                return code;
            }
            let reason = extract_error_message(message)
                .or_else(|| first_line_snippet(message))
                .unwrap_or_default();
            let reason = reason.trim_end();
            if reason.is_empty() {
                format!("HTTP({})", status)
            } else {
                format!("{} HTTP({})", reason, status)
            }
        }
        other => other.error_type().to_string(),
    }
}

/// Parse the top-level `error` object out of an upstream body. Handles both
/// a bare JSON document and the common "text: {json}" wrapper shape —
/// upstreams frequently prefix the JSON with an exception-style message
/// (`Context length exceeded: {"error":{…}}`). Without the wrapper
/// handling, the whole body fails `from_str` and every extractor falls to
/// its placeholder (that is how one request ended up as "unknown" on one
/// recording path and "HTTP_400" on another).
fn error_object(body: &str) -> Option<serde_json::Value> {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .or_else(|| {
            body.find('{')
                .and_then(|i| serde_json::from_str(&body[i..]).ok())
        })
        .filter(|v| v.get("error").is_some())
}

/// Shorten to at most `max` chars, cutting at the last whitespace when
/// truncation happens — never mid-word/mid-number ("…length is 2" reads
/// like corrupted data when the source said "262144").
fn shorten(s: &str, max: usize) -> Option<String> {
    let mut short: String = s.chars().take(max).collect();
    if short.chars().count() == max {
        if let Some(pos) = short.rfind(' ') {
            short.truncate(pos);
        }
    }
    let short = short.trim_end().to_string();
    if short.is_empty() {
        None
    } else {
        Some(short)
    }
}

/// Extract error.message from JSON body, shortened to 40 chars.
fn extract_error_message(body: &str) -> Option<String> {
    let v = error_object(body)?;
    let msg = v.get("error")?.get("message")?.as_str()?;
    shorten(msg, 40)
}

/// First non-empty line, shortened to 40 chars.
fn first_line_snippet(body: &str) -> Option<String> {
    let line = body.lines().map(str::trim).find(|l| !l.is_empty())?;
    shorten(line, 40)
}

/// Extract error.code from a JSON body (string codes only — a numeric
/// `code` like `"code": 400` is an HTTP-status echo, not an error code).
/// Wrapper-tolerant: see [`error_object`]. Private — external callers use
/// [`error_code_of`], the single public extraction entry.
fn extract_error_code(body: &str) -> Option<String> {
    let v = error_object(body)?;
    v.get("error")?.get("code")?.as_str().map(str::to_string)
}
