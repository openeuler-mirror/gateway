use crate::GatewayError;
use futures::Stream;
use serde::ser::SerializeMap;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::pin::Pin;

/// Lenient deserializers for upstream-facing types: OpenAI-compatible
/// backends occasionally emit explicit `null`s or non-integer numbers for
/// fields the gateway treats as load-bearing. `#[serde(default)]` alone only
/// covers a *missing* field — an explicit `null` still fails the whole
/// payload. These helpers cover both.
mod lenient {
    use serde::de::Error;
    use serde::{Deserialize, Deserializer};

    pub fn u32_lenient<'de, D: Deserializer<'de>>(d: D) -> Result<u32, D::Error> {
        let v = serde_json::Value::deserialize(d)?;
        match v {
            serde_json::Value::Null => Ok(0),
            serde_json::Value::Number(n) => {
                let f = n.as_f64().unwrap_or(0.0);
                Ok(f.max(0.0).min(u32::MAX as f64) as u32)
            }
            other => Err(Error::custom(format!("expected number, got {other}"))),
        }
    }

    pub fn u64_lenient<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
        let v = serde_json::Value::deserialize(d)?;
        match v {
            serde_json::Value::Null => Ok(0),
            serde_json::Value::Number(n) => {
                let f = n.as_f64().unwrap_or(0.0);
                Ok(f.max(0.0).min(u64::MAX as f64) as u64)
            }
            other => Err(Error::custom(format!("expected number, got {other}"))),
        }
    }

    pub fn string_lenient<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
        let v = serde_json::Value::deserialize(d)?;
        match v {
            serde_json::Value::Null => Ok(String::new()),
            serde_json::Value::String(s) => Ok(s),
            other => Err(Error::custom(format!("expected string, got {other}"))),
        }
    }
}

// ============================================================
// Message Types (OpenAI-compatible)
// ============================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MessageRole {
    System,
    User,
    Assistant,
    Tool,
    /// Unknown roles from other OpenAI-compatible dialects (e.g. OpenAI's
    /// newer "developer", legacy "function"). A closed enum here used to fail
    /// the whole response parse (or silently drop the stream chunk) on such
    /// values; degrading keeps the payload flowing, serialized back as
    /// "unknown".
    #[serde(rename = "unknown")]
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MessageContent {
    Text(String),
    Parts(Vec<ContentPart>),
    Null,
}

impl Default for MessageContent {
    fn default() -> Self {
        MessageContent::Text(String::new())
    }
}

#[derive(Debug, Clone)]
pub enum ContentPart {
    Text {
        text: String,
    },
    ImageUrl {
        image_url: ImageUrl,
    },
    /// Carries Anthropic "thinking" content through the internal OpenAI-format pipeline.
    /// Non-Anthropic providers concatenate this as regular text; the Anthropic provider
    /// converts it back to a `{"type":"thinking"}` block.
    Reasoning {
        reasoning: String,
    },
    /// Content part with a type the gateway doesn't model (audio, file, ...).
    /// The raw JSON is preserved verbatim and serialized back as-is: lossless
    /// pass-through beats failing the whole payload on a closed type set.
    /// (Serde is implemented by hand below — an internally-tagged derive has
    /// no way to capture unmatched tags.)
    Unknown(serde_json::Value),
}

impl Serialize for ContentPart {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            ContentPart::Text { text } => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("type", "text")?;
                map.serialize_entry("text", text)?;
                map.end()
            }
            ContentPart::ImageUrl { image_url } => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("type", "image_url")?;
                map.serialize_entry("image_url", image_url)?;
                map.end()
            }
            ContentPart::Reasoning { reasoning } => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("type", "reasoning")?;
                map.serialize_entry("reasoning", reasoning)?;
                map.end()
            }
            ContentPart::Unknown(raw) => raw.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for ContentPart {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let v = serde_json::Value::deserialize(deserializer)?;
        Ok(match v.get("type").and_then(|t| t.as_str()) {
            Some("text") => ContentPart::Text {
                text: v
                    .get("text")
                    .and_then(|t| t.as_str())
                    .unwrap_or_default()
                    .to_string(),
            },
            Some("image_url") => match v.get("image_url") {
                Some(iu) => serde_json::from_value::<ImageUrl>(iu.clone())
                    .map(|image_url| ContentPart::ImageUrl { image_url })
                    .unwrap_or(ContentPart::Unknown(v)),
                None => ContentPart::Unknown(v),
            },
            Some("reasoning") => ContentPart::Reasoning {
                reasoning: v
                    .get("reasoning")
                    .and_then(|r| r.as_str())
                    .unwrap_or_default()
                    .to_string(),
            },
            _ => ContentPart::Unknown(v),
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageUrl {
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub role: MessageRole,
    #[serde(default)]
    pub content: MessageContent,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// Reasoning content from models like OpenAI o1/o3 (non-streaming).
    /// Carried through the internal format for Anthropic round-tripping.
    /// Accepts `reasoning` as an alias for GLM/zhipu-style upstream responses.
    #[serde(skip_serializing_if = "Option::is_none", alias = "reasoning")]
    pub reasoning_content: Option<String>,
}

impl Message {
    /// Extract `ContentPart::Reasoning` from content parts into `reasoning_content`.
    /// Ensures OpenAI-format responses use the standard `reasoning_content` field
    /// instead of the internal `{"type": "reasoning"}` content part type.
    pub fn normalize_reasoning_for_openai(&mut self) {
        let parts = match &mut self.content {
            MessageContent::Parts(parts) => std::mem::take(parts),
            _ => return,
        };

        let mut reasoning = String::new();
        let mut other = Vec::new();
        for p in parts {
            match p {
                ContentPart::Reasoning { reasoning: r } => reasoning.push_str(&r),
                p => other.push(p),
            }
        }

        if !reasoning.is_empty() {
            self.reasoning_content = Some(reasoning);
        }

        self.content = if other.is_empty() {
            MessageContent::Text(String::new())
        } else if other.len() == 1 && matches!(&other[0], ContentPart::Text { .. }) {
            match other.into_iter().next() {
                Some(ContentPart::Text { text }) => MessageContent::Text(text),
                _ => unreachable!(),
            }
        } else {
            MessageContent::Parts(other)
        };
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    #[serde(default, deserialize_with = "lenient::string_lenient")]
    pub id: String,
    #[serde(rename = "type", default, deserialize_with = "lenient::string_lenient")]
    pub call_type: String,
    #[serde(default)]
    pub function: FunctionCall,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FunctionCall {
    #[serde(default, deserialize_with = "lenient::string_lenient")]
    pub name: String,
    #[serde(default, deserialize_with = "lenient::string_lenient")]
    pub arguments: String,
}

// ============================================================
// Chat Completion Request (OpenAI-compatible)
// ============================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatCompletionRequest {
    // Identity
    pub model: String,
    // Core data
    pub messages: Vec<Message>,
    // Hard constraints
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_completion_tokens: Option<u32>,
    // Tools
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<Tool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<serde_json::Value>,
    // Output shape
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_format: Option<serde_json::Value>,
    // Sampling
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frequency_penalty: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub presence_penalty: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seed: Option<i64>,
    // Termination
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop: Option<StopSequence>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub n: Option<u32>,
    // Streaming
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream: Option<bool>,
    // Debug / observability
    #[serde(skip_serializing_if = "Option::is_none")]
    pub logprobs: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_logprobs: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub logit_bias: Option<serde_json::Value>,
    // Attribution
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// Catch-all: accepts all fields during deserialization so requests are
    /// never rejected for unknown keys, and forwards them as-is to OpenAI-
    /// compatible upstreams. The OpenAI protocol field set is open (new fields
    /// like `service_tier`, `store`, `reasoning_effort`, `prompt_cache_key`
    /// arrive faster than the gateway can whitelist them), so for the OpenAI→
    /// OpenAI path we pass through everything clients send. Cross-protocol
    /// paths (OpenAI→Anthropic) build their own body and only carry selected
    /// fields — this struct's `extra` doesn't leak there.
    ///
    /// Gateway-internal side channels (`gateway_headers`, `kv_cache_report_full`)
    /// are kept on separate `#[serde(skip)]` fields and never leak into the
    /// upstream body.
    #[serde(default, flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
    /// Gateway-internal HTTP headers to inject into the upstream request —
    /// a side channel from the route layer to the provider layer that never
    /// touches serde (never parsed from client body, preventing spoofing;
    /// never serialized into the upstream JSON body).
    ///
    /// Carries three categories, merged by the route layer:
    /// 1. **Client-whitelisted headers** — entries from the client's
    ///    `HeaderMap` whose lowercased name appears in
    ///    `router_settings.forward_client_headers` (after hard-blocking
    ///    via [`is_hard_blocked_header`]).
    /// 2. **Deployment custom headers** — the deployment's
    ///    `litellm_params.headers` map, sanitized at provider creation.
    ///    Overrides same-named client-whitelisted values.
    /// 3. **Gateway-injected headers** — `X-Gateway-Priority`,
    ///    `X-BooM-Client-Type`, etc., built by `build_gateway_headers`.
    ///
    /// Merge priority is fixed: gateway-injected > deployment custom >
    /// client-whitelisted. Operators cannot let a client spoof VIP priority
    /// by listing `x-gateway-priority` in the whitelist — that name is
    /// hard-blocked anyway (see [`is_hard_blocked_header`]).
    #[serde(skip)]
    pub gateway_headers: HashMap<String, String>,
    /// Internal flag: when true, the gateway asks the upstream inference engine
    /// to report all currently-cached (reusable) prefix blocks — not just newly
    /// allocated ones — so the KV-cache index stays in sync with the engine's
    /// prefix cache. This struct carries only the intent; the concrete
    /// wire-format injection lives in the provider layer (see OpenAI provider),
    /// not in this core type. Not set by clients — set by the gateway after routing.
    #[serde(skip, default)]
    pub kv_cache_report_full: bool,
    /// Internal flag: set when this request was converted from the Anthropic
    /// `/v1/messages` protocol by `anthropic_request_to_openai`. Consumed by
    /// the OpenAI provider to translate Anthropic-only params (`thinking`)
    /// into their OpenAI equivalents (`reasoning_effort`). Never parsed from
    /// client bodies, never serialized into the upstream JSON.
    #[serde(skip, default)]
    pub from_anthropic_protocol: bool,
    /// Raw capture side channel for prompt logging — set by the route layer
    /// when `prompt_log.capture_raw_upstream` is enabled, taken out by the
    /// provider at its send site to record the exact request/response bytes
    /// exchanged with the upstream. Same serde-skip pattern as
    /// `gateway_headers`: never parsed from client bodies (no spoofing),
    /// never serialized into the upstream JSON.
    #[serde(skip)]
    pub raw_capture: Option<crate::provider::SharedRawCapture>,
}

impl ChatCompletionRequest {
    /// Fold `"tools": []` to `None`. The two forms are semantically identical,
    /// but some upstreams (vLLM, Gemini) reject the empty array, so protocol
    /// entries canonicalize before routing.
    pub fn normalize_empty_tools(&mut self) {
        if self.tools.as_ref().is_some_and(|t| t.is_empty()) {
            self.tools = None;
        }
    }
}

/// Header names/prefixes that must never be sourced from client input or
/// deployment `headers` config — the single source of truth for the
/// gateway's header-spoofing policy. Shared by the client-whitelist pass
/// (`boom_main::routes::forward_client_headers`) and the deployment custom
/// header sanitizer (`boom_provider::create_provider`).
///
/// - `x-gateway-*`, `x-boom-*` — gateway-controlled (priority, client type)
/// - `authorization`, `x-api-key`, `api-key` — provider re-injects from
///   deployment credentials; configurable per-source would break the
///   gateway's key management
/// - `cookie`, `set-cookie` — RFC 6265 proxy stripping, prevents session leakage
/// - `surrogate-key` — gateway routes KV-cache by `key_hash`, never client
pub fn is_hard_blocked_header(lower_name: &str) -> bool {
    lower_name.starts_with("x-gateway-")
        || lower_name.starts_with("x-boom-")
        || matches!(
            lower_name,
            "authorization" | "x-api-key" | "api-key" | "cookie" | "set-cookie" | "surrogate-key"
        )
}

// ============================================================
// Legacy Completion Request (OpenAI /v1/completions)
// ============================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompletionRequest {
    // Identity
    pub model: String,
    // Core data
    pub prompt: CompletionPrompt,
    // Hard constraints
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    // Sampling
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f64>,
    // Termination
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop: Option<StopSequence>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub n: Option<u32>,
    // Suffix (legacy completion-specific)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suffix: Option<String>,
    // Streaming
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream: Option<bool>,
    /// Catch-all for provider-specific parameters.
    #[serde(default, flatten, skip_serializing)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// The `prompt` field in legacy completions: string, array of strings.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CompletionPrompt {
    String(String),
    Strings(Vec<String>),
}

impl CompletionRequest {
    /// Convert a legacy completion request into a ChatCompletionRequest
    /// by wrapping the prompt in a user message.
    pub fn into_chat_request(self) -> ChatCompletionRequest {
        let content = match &self.prompt {
            CompletionPrompt::String(s) => s.clone(),
            CompletionPrompt::Strings(v) => v.join("\n"),
        };
        ChatCompletionRequest {
            model: self.model,
            messages: vec![Message {
                role: MessageRole::User,
                content: MessageContent::Text(content),
                name: None,
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
            }],
            temperature: self.temperature,
            top_p: self.top_p,
            max_tokens: self.max_tokens,
            max_completion_tokens: None,
            stream: self.stream,
            stop: self.stop,
            n: self.n,
            tools: None,
            tool_choice: None,
            response_format: None,
            frequency_penalty: None,
            presence_penalty: None,
            seed: None,
            user: None,
            logprobs: None,
            top_logprobs: None,
            logit_bias: None,
            extra: self.extra,
            gateway_headers: HashMap::new(),
            kv_cache_report_full: false,
            from_anthropic_protocol: false,
            raw_capture: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum StopSequence {
    Single(String),
    Multiple(Vec<String>),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tool {
    #[serde(rename = "type")]
    pub tool_type: String,
    pub function: ToolFunction,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolFunction {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub parameters: serde_json::Value,
}

// ============================================================
// Chat Completion Response (OpenAI-compatible)
// ============================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatCompletionResponse {
    /// Passthrough identity fields default to empty/0 when a non-standard
    /// upstream omits them (or sends an explicit `null`) — they are never
    /// load-bearing for gateway logic, and neither case must fail the whole
    /// response parse.
    #[serde(default, deserialize_with = "lenient::string_lenient")]
    pub id: String,
    #[serde(default, deserialize_with = "lenient::string_lenient")]
    pub object: String,
    #[serde(default, deserialize_with = "lenient::u64_lenient")]
    pub created: u64,
    #[serde(default, deserialize_with = "lenient::string_lenient")]
    pub model: String,
    /// Usage-only / non-standard upstreams (e.g. nemotron-class vLLM) can
    /// answer 200 WITHOUT `choices` — same leniency as the stream side
    /// (StreamChoice comment below): default to empty instead of failing
    /// the whole parse with a 502. Empty output surfaces downstream (empty
    /// response output / empty chat completion), never as a parse error.
    #[serde(default)]
    pub choices: Vec<Choice>,
    /// None = upstream did not report usage (non-standard backend). Token
    /// accounting (audit log, quota settle, KV hit rate) is then skipped
    /// rather than fabricating zeros.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system_fingerprint: Option<String>,
    /// Raw upstream response text (before any parsing), set by providers.
    /// Not serialized — only used for logging/observability.
    #[serde(skip)]
    pub raw_response: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Choice {
    #[serde(default, deserialize_with = "lenient::u32_lenient")]
    pub index: u32,
    pub message: Message,
    pub finish_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub logprobs: Option<serde_json::Value>,
}

/// Header values extracted from the configured user_tag_headers (up to 3,
/// one slot per header in list order) — per-user attribution when one key
/// is shared by multiple users. NULL slot = header unconfigured or absent.
///
/// Owned here (not boom-main) so boom-audit's RequestLog row type can carry
/// it without an upward dependency; the extractor stays in boom-main.
pub type UserTags = [Option<String>; 3];

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Usage {
    /// Aligned with the streaming StreamUsage leniency: a non-standard
    /// backend that reports `usage` but omits/nulls one of these used to
    /// fail the entire response parse — worse than reporting no usage at
    /// all. Missing or null now counts as 0.
    #[serde(default, deserialize_with = "lenient::u32_lenient")]
    pub prompt_tokens: u32,
    #[serde(default, deserialize_with = "lenient::u32_lenient")]
    pub completion_tokens: u32,
    #[serde(default, deserialize_with = "lenient::u32_lenient")]
    pub total_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_creation_input_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_read_input_tokens: Option<u32>,
    /// OpenAI-style prompt token breakdown. vLLM populates
    /// `cached_tokens` here with the real KV-cache hit (local HBM prefix
    /// cache + external KV transfer), used by the gateway for DFX.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_tokens_details: Option<PromptTokensDetails>,
    /// OpenAI-style completion token breakdown (o1/o3-style reasoning
    /// models report `reasoning_tokens` here). Consumed by the trace
    /// channel (`gen_ai.usage.reasoning.output_tokens`, issue #57).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_tokens_details: Option<CompletionTokensDetails>,
}

/// Breakdown of prompt tokens (OpenAI `prompt_tokens_details`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PromptTokensDetails {
    /// Tokens that hit the KV cache (skipped prefill). From vLLM this is the
    /// real cache hit (HBM + external store).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_tokens: Option<u32>,
}

/// Breakdown of completion tokens (OpenAI `completion_tokens_details`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CompletionTokensDetails {
    /// Reasoning tokens produced before the visible output (o1/o3-style
    /// reasoning models). None = upstream did not report the breakdown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u32>,
}

// ============================================================
// Streaming Types (SSE chunks)
// ============================================================

pub type ChatStream = Pin<Box<dyn Stream<Item = Result<ChatStreamChunk, GatewayError>> + Send>>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatStreamChunk {
    /// Same leniency as ChatCompletionResponse: identity fields default when
    /// missing (or null); `choices` defaults to empty so usage-only final
    /// chunks from non-standard upstreams still parse instead of being
    /// silently dropped.
    #[serde(default, deserialize_with = "lenient::string_lenient")]
    pub id: String,
    #[serde(default, deserialize_with = "lenient::string_lenient")]
    pub object: String,
    #[serde(default, deserialize_with = "lenient::u64_lenient")]
    pub created: u64,
    #[serde(default, deserialize_with = "lenient::string_lenient")]
    pub model: String,
    #[serde(default)]
    pub choices: Vec<StreamChoice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<StreamUsage>,
}

/// Usage stats returned in the last SSE chunk of a stream.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StreamUsage {
    pub prompt_tokens: Option<i32>,
    pub completion_tokens: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_tokens_details: Option<PromptTokensDetails>,
    /// Reasoning-token subset of `completion_tokens` (OpenAI wire field;
    /// consumed by the trace channel, issue #57). Serialized back to
    /// clients — it is OpenAI's own schema.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_tokens_details: Option<CompletionTokensDetails>,
    /// Anthropic prompt-caching split. There is no OpenAI wire slot for
    /// these, so they are carried as internal-only fields (never serialized
    /// to clients, never parsed from upstream JSON) — set programmatically
    /// by the Anthropic stream converter, read by the gateway's usage
    /// tracker for `gen_ai.usage.cache_*` trace attributes.
    #[serde(skip)]
    pub cache_read_input_tokens: Option<i32>,
    #[serde(skip)]
    pub cache_creation_input_tokens: Option<i32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamChoice {
    #[serde(default, deserialize_with = "lenient::u32_lenient")]
    pub index: u32,
    pub delta: StreamDelta,
    pub finish_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamDelta {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<MessageRole>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCallDelta>>,
    /// Reasoning content (OpenAI o1/o3 `reasoning_content`, Anthropic `thinking`).
    /// Accepts `reasoning` as an alias for GLM/zhipu-style upstream streams.
    #[serde(skip_serializing_if = "Option::is_none", alias = "reasoning")]
    pub reasoning_content: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallDelta {
    /// Some OpenAI-compatible backends omit `index` in tool_call deltas when
    /// only one call is in flight (a well-known compatibility gap). Missing
    /// it used to fail the chunk parse and silently drop the tool call.
    #[serde(default, deserialize_with = "lenient::u32_lenient")]
    pub index: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub call_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub function: Option<FunctionCallDelta>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FunctionCallDelta {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arguments: Option<String>,
}

// ============================================================
// Model Info
// ============================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelInfo {
    pub id: String,
    pub object: String,
    pub created: u64,
    pub owned_by: String,
}

// ============================================================
// Auth Identity (resolved after key validation)
// ============================================================

#[derive(Debug, Clone)]
pub struct AuthIdentity {
    pub key_hash: String,
    pub key_name: Option<String>,
    pub key_alias: Option<String>,
    pub user_id: Option<String>,
    pub team_id: Option<String>,
    /// Human-readable team alias (from boom_team_table.team_alias).
    pub team_alias: Option<String>,
    /// Allowed models from key. May contain model group names (e.g. "all-team-models").
    pub models: Vec<String>,
    /// Resolved models from the key's team (boom_team_table.models).
    /// Used as fallback when key's models contain group names.
    pub team_models: Vec<String>,
    pub rpm_limit: Option<u64>,
    pub tpm_limit: Option<u64>,
    /// litellm-compatible per-key in-flight cap (`max_parallel_requests`).
    /// 0 / absent = unlimited.
    pub max_parallel_requests: Option<u32>,
    pub max_budget: Option<f64>,
    /// `budget_duration` parsed into seconds (e.g. "30d" → 2592000).
    /// `None` means the budget is a lifetime cap instead of a per-period one.
    pub budget_period_secs: Option<u64>,
    pub spend: f64,
    pub blocked: bool,
    pub expires_at: Option<chrono::NaiveDateTime>,
    pub metadata: serde_json::Value,
}

impl AuthIdentity {
    /// Check if this identity is allowed to call the given model.
    ///
    /// Models list is pre-resolved during authenticate():
    /// - "all-team-models" → expanded to team's models (empty = all allowed)
    /// - "all-proxy-models" → cleared (all allowed)
    /// - Empty list → all models allowed
    /// - Non-empty list → exact match or wildcard "*"
    ///
    /// Simple direct-match check (used internally).
    /// Deployment-aware wildcard logic is handled in the route handler.
    pub fn can_call_model(&self, model: &str) -> bool {
        if self.models.is_empty() {
            return true;
        }
        self.models.iter().any(|m| m == model)
    }

    /// Check if the key has expired.
    pub fn is_expired(&self) -> bool {
        match self.expires_at {
            Some(exp) => chrono::Utc::now().naive_utc() > exp,
            None => false,
        }
    }

    /// Check if the budget is exceeded.
    ///
    /// `max_budget <= 0` means "no limit" (same as rpm/tpm), so a freshly
    /// created key with `max_budget = 0` is never blocked at auth time.
    pub fn is_budget_exceeded(&self) -> bool {
        match self.max_budget {
            Some(budget) if budget > 0.0 => self.spend >= budget,
            _ => false,
        }
    }
}

/// Parse a `budget_duration` string into seconds.
///
/// Accepted forms are `<positive integer><unit>` where the unit is one of
/// `s`, `m`, `h`, `d`, `w` (long names such as `day`/`days` also work).
/// Returns `None` for malformed input, a zero value, or an overflowing
/// multiplication — a zero-length period would reset the budget on every
/// request, so it must never be treated as valid.
pub fn parse_budget_duration_secs(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    let unit_start = trimmed.find(|c: char| !c.is_ascii_digit())?;
    let (digits, unit) = trimmed.split_at(unit_start);
    let value: u64 = digits.parse().ok()?;
    if value == 0 {
        return None;
    }
    let multiplier = match unit.to_ascii_lowercase().as_str() {
        "s" | "sec" | "secs" | "second" | "seconds" => 1,
        "m" | "min" | "mins" | "minute" | "minutes" => 60,
        "h" | "hr" | "hrs" | "hour" | "hours" => 3_600,
        "d" | "day" | "days" => 86_400,
        "w" | "week" | "weeks" => 604_800,
        _ => return None,
    };
    value.checked_mul(multiplier)
}

// ============================================================
// Anthropic Messages API Types
// ============================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnthropicMessagesRequest {
    // Identity
    pub model: String,
    // Instruction
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<AnthropicSystemContent>,
    // Core data
    pub messages: Vec<AnthropicMessage>,
    // Hard constraints
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    // Tools
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<AnthropicTool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<serde_json::Value>,
    // Reasoning control
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<serde_json::Value>,
    // Sampling
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f64>,
    // Termination
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_sequences: Option<Vec<String>>,
    // Streaming
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream: Option<bool>,
    // Attribution
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Value>,
    // Catch-all (must be last; serde flatten)
    #[serde(default, flatten, skip_serializing)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnthropicMessage {
    pub role: String,
    pub content: AnthropicContent,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AnthropicContent {
    Text(String),
    Blocks(Vec<AnthropicContentBlock>),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AnthropicSystemContent {
    Text(String),
    Blocks(Vec<AnthropicSystemBlock>),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnthropicSystemBlock {
    #[serde(rename = "type")]
    pub block_type: String,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum AnthropicContentBlock {
    #[serde(rename = "text")]
    Text {
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<serde_json::Value>,
    },
    #[serde(rename = "image")]
    Image { source: serde_json::Value },
    #[serde(rename = "tool_use")]
    ToolUse {
        id: String,
        name: String,
        input: serde_json::Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<serde_json::Value>,
    },
    #[serde(rename = "tool_result")]
    ToolResult {
        tool_use_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        content: Option<AnthropicContent>,
        #[serde(skip_serializing_if = "Option::is_none")]
        is_error: Option<bool>,
    },
    #[serde(rename = "thinking")]
    Thinking { thinking: String },
    #[serde(rename = "redacted_thinking")]
    RedactedThinking { data: String },
    #[serde(rename = "document")]
    Document {
        source: serde_json::Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        context: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        citations: Option<serde_json::Value>,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnthropicTool {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub input_schema: serde_json::Value,
}

// --- Anthropic Response ---

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnthropicMessagesResponse {
    pub id: String,
    #[serde(rename = "type")]
    pub response_type: String,
    pub role: String,
    pub content: Vec<AnthropicResponseContentBlock>,
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_sequence: Option<String>,
    pub usage: AnthropicUsage,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum AnthropicResponseContentBlock {
    #[serde(rename = "text")]
    Text { text: String },
    #[serde(rename = "tool_use")]
    ToolUse {
        id: String,
        name: String,
        input: serde_json::Value,
    },
    #[serde(rename = "thinking")]
    Thinking { thinking: String },
    #[serde(rename = "redacted_thinking")]
    RedactedThinking { data: String },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnthropicUsage {
    pub input_tokens: u32,
    pub output_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_creation_input_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_read_input_tokens: Option<u32>,
}

// ============================================================
// Rate Limit Types
// ============================================================

/// Plan type — determines which set of limits applies.
///
/// - `Key` (default): plan is assigned to a key. Only `key_*` fields apply.
/// - `Team`: plan is assigned to a team. Only `team_*` fields apply.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize, Hash, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
#[derive(Default)]
pub enum PlanType {
    #[default]
    Key,
    Team,
}

/// Scope for a model deployment's `max_inflight_queue_len` limit.
///
/// - `PerNode` (default): `max_inflight_queue_len` applies to each gateway
///   instance independently (legacy behavior).
/// - `Cluster`: `max_inflight_queue_len` represents the cluster-wide total;
///   each live gateway instance automatically derives its deterministic local
///   share from the active cluster membership in `boom_instance_state`.
#[derive(Debug, Clone, Copy, Default, serde::Serialize, serde::Deserialize, Hash, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum InflightScope {
    #[default]
    PerNode,
    Cluster,
}

impl InflightScope {
    pub const PER_NODE_STR: &'static str = "per_node";
    pub const CLUSTER_STR: &'static str = "cluster";

    pub fn as_str(&self) -> &'static str {
        match self {
            InflightScope::PerNode => Self::PER_NODE_STR,
            InflightScope::Cluster => Self::CLUSTER_STR,
        }
    }

    pub fn parse_strict(s: &str) -> Option<Self> {
        match s.trim() {
            "per_node" => Some(InflightScope::PerNode),
            "cluster" => Some(InflightScope::Cluster),
            _ => None,
        }
    }

    pub fn from_db_str(s: Option<&str>) -> Self {
        s.and_then(Self::parse_strict).unwrap_or_default()
    }
}
#[derive(Debug, Clone, Hash, Eq, PartialEq)]
pub struct RateLimitKey {
    pub key_hash: String,
    pub model: String,
}

/// Which dimension of a `WindowLimit` triggered a rejection.
///
/// `WindowLimit` is three-dimensional (counts / tokens / costs); when a peek
/// rejects, the limiter reports which dimension denied so the gateway can
/// produce an accurate error message (RPM vs TPM vs cost, etc.).
#[derive(Debug, Clone, Copy, Hash, Eq, PartialEq)]
pub enum LimitDimension {
    /// Request-count dimension (`WindowLimit.counts`). RPM-style limit.
    Counts,
    /// Token-count dimension (`WindowLimit.tokens`). TPM-style limit.
    Tokens,
    /// Cost dimension (`WindowLimit.costs`, USD Decimal → micros internally).
    Costs,
}

#[derive(Debug, Clone)]
pub struct RateLimitDecision {
    pub allowed: bool,
    pub remaining: u64,
    pub limit: u64,
    pub reset_at: chrono::DateTime<chrono::Utc>,
    pub retry_after_secs: Option<u64>,
    /// When `allowed` is false, the window duration that triggered the rejection.
    /// 60 = RPM/TPM/cost-per-minute window, other = custom window limit.
    pub rejected_window_secs: Option<u64>,
    /// When `allowed` is false, which dimension (counts/tokens/costs) denied.
    /// `None` for the allowed path or for legacy callers that don't populate it.
    pub rejected_kind: Option<LimitDimension>,
}

/// A multi-dimensional sliding-window limit entry.
///
/// One entry can cap up to three dimensions simultaneously within a sliding
/// window of `window_secs`:
///   - `counts`: number of requests
///   - `tokens`: total tokens (input + output, including cached)
///   - `costs`:  total cost in USD (Decimal)
///
/// Any subset of dimensions may be set; `None` means "no cap on this dimension".
/// The gateway checks each configured dimension and rejects the request when
/// the **current cumulative** value already meets or exceeds the limit (peek
/// semantics — the request that pushes the counter past the limit is allowed
/// through, the next one is rejected).
///
/// Defined here in boom-core (the leaf crate) so both boom-config (YAML parse)
/// and boom-limiter (plan model) reference the same type without boom-limiter
/// depending on boom-config — keeps the module dependency graph clean.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowLimit {
    pub counts: Option<u64>,
    pub tokens: Option<u64>,
    pub costs: Option<rust_decimal::Decimal>,
    pub window_secs: u64,
}

impl Default for WindowLimit {
    fn default() -> Self {
        Self {
            counts: None,
            tokens: None,
            costs: None,
            window_secs: 60,
        }
    }
}

impl WindowLimit {
    /// True if no dimension is configured (no-op entry).
    pub fn is_empty(&self) -> bool {
        self.counts.is_none() && self.tokens.is_none() && self.costs.is_none()
    }
}

/// Serde helper: accept both compact array form `[counts, tokens, costs, window_secs]`
/// (with `null` for unused dimensions) and verbose object form. The array form
/// requires exactly 4 elements to keep field positions unambiguous.
///
/// Lives in boom-core so every boom-* module that owns a struct with
/// `Vec<WindowLimit>` fields can attach it via `#[serde(deserialize_with = ...)]`
/// without depending on boom-config.
pub fn deserialize_window_limit_vec<'de, D>(deserializer: D) -> Result<Vec<WindowLimit>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Helper {
        Array(Option<u64>, Option<u64>, Option<rust_decimal::Decimal>, u64),
        Object {
            #[serde(default)]
            counts: Option<u64>,
            #[serde(default)]
            tokens: Option<u64>,
            #[serde(default)]
            costs: Option<rust_decimal::Decimal>,
            window_secs: u64,
        },
    }

    let helpers = Vec::<Helper>::deserialize(deserializer)?;
    Ok(helpers
        .into_iter()
        .map(|h| match h {
            Helper::Array(counts, tokens, costs, window_secs) => WindowLimit {
                counts,
                tokens,
                costs,
                window_secs,
            },
            Helper::Object {
                counts,
                tokens,
                costs,
                window_secs,
            } => WindowLimit {
                counts,
                tokens,
                costs,
                window_secs,
            },
        })
        .collect())
}

#[cfg(test)]
mod header_policy_tests {
    use crate::is_hard_blocked_header;

    #[test]
    fn blocks_gateway_controlled_prefixes_and_auth_session_names() {
        for name in [
            "x-gateway-priority",
            "x-boom-client-type",
            "authorization",
            "x-api-key",
            "api-key",
            "cookie",
            "set-cookie",
            "surrogate-key",
        ] {
            assert!(is_hard_blocked_header(name), "{name} must be blocked");
        }
    }

    #[test]
    fn allows_ordinary_custom_names() {
        for name in [
            "x-request-id",
            "user-agent",
            "anthropic-beta",
            "x-custom-header",
        ] {
            assert!(!is_hard_blocked_header(name), "{name} must be allowed");
        }
    }
}

#[cfg(test)]
mod budget_duration_tests {
    use crate::types::parse_budget_duration_secs;

    #[test]
    fn parses_supported_units() {
        assert_eq!(parse_budget_duration_secs("1s"), Some(1));
        assert_eq!(parse_budget_duration_secs("15m"), Some(900));
        assert_eq!(parse_budget_duration_secs("12h"), Some(43_200));
        assert_eq!(parse_budget_duration_secs("7d"), Some(604_800));
        assert_eq!(parse_budget_duration_secs("2w"), Some(1_209_600));
        assert_eq!(parse_budget_duration_secs(" 30d "), Some(2_592_000));
        assert_eq!(parse_budget_duration_secs("1D"), Some(86_400));
        assert_eq!(parse_budget_duration_secs("2days"), Some(172_800));
    }

    #[test]
    fn rejects_invalid_values() {
        for raw in ["", "d", "30", "0d", "-1d", "1.5d", "1y", "abc", "30 d"] {
            assert_eq!(
                parse_budget_duration_secs(raw),
                None,
                "{raw:?} must be rejected"
            );
        }
        // Multiplication overflow must not wrap into a tiny period.
        assert_eq!(parse_budget_duration_secs("18446744073709551615w"), None);
    }
}

#[cfg(test)]
mod request_normalization_tests {
    use super::*;

    fn req_with_tools(tools: Option<Vec<Tool>>) -> ChatCompletionRequest {
        ChatCompletionRequest {
            model: "m".to_string(),
            messages: vec![],
            temperature: None,
            top_p: None,
            max_tokens: None,
            max_completion_tokens: None,
            stream: None,
            stop: None,
            n: None,
            tools,
            tool_choice: None,
            response_format: None,
            frequency_penalty: None,
            presence_penalty: None,
            seed: None,
            user: None,
            logprobs: None,
            top_logprobs: None,
            logit_bias: None,
            extra: serde_json::Map::new(),
            gateway_headers: HashMap::new(),
            kv_cache_report_full: false,
            from_anthropic_protocol: false,
            raw_capture: None,
        }
    }

    #[test]
    fn empty_tools_fold_to_none() {
        let mut req = req_with_tools(Some(vec![]));
        req.normalize_empty_tools();
        assert!(req.tools.is_none());
    }

    #[test]
    fn nonempty_tools_untouched() {
        let tools = vec![Tool {
            tool_type: "function".to_string(),
            function: ToolFunction {
                name: "bash".to_string(),
                description: None,
                parameters: serde_json::json!({"type": "object"}),
            },
        }];
        let mut req = req_with_tools(Some(tools));
        req.normalize_empty_tools();
        assert_eq!(req.tools.as_ref().unwrap().len(), 1);
    }

    #[test]
    fn absent_tools_stay_none() {
        let mut req = req_with_tools(None);
        req.normalize_empty_tools();
        assert!(req.tools.is_none());
    }
}
