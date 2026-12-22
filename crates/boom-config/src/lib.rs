use boom_core::GatewayError;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::env;

/// Re-export of `boom_core::types::WindowLimit` — single source of truth.
///
/// Defined in boom-core (the leaf crate) so both boom-config (YAML parse) and
/// boom-limiter (plan model) reference the same type without boom-limiter
/// depending on boom-config. The serde helper also lives in boom-core for the
/// same reason — every module that owns a `Vec<WindowLimit>` field needs it.
pub use boom_core::types::WindowLimit;

/// Re-export of the serde helper — see `boom_core::types::deserialize_window_limit_vec`.
pub use boom_core::types::deserialize_window_limit_vec;

/// Field manifest — single source of truth for which config fields are
/// editable from the dashboard UI. See `manifest.rs` and CLAUDE.md §9.
pub mod manifest;

/// Top-level gateway configuration, loaded from YAML.
/// Compatible with litellm's `proxy_server_config.yaml` format.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct Config {
    #[serde(default)]
    pub model_list: Vec<ModelEntry>,
    #[serde(default)]
    pub general_settings: GeneralSettings,
    #[serde(default)]
    pub router_settings: RouterSettings,
    #[serde(default)]
    pub server: ServerSettings,
    #[serde(default)]
    pub rate_limit: RateLimitSettings,
    /// Limiter delta-sync cadence (multi-instance incremental protocol).
    #[serde(default)]
    pub quota_sync: QuotaSyncSettings,
    /// Instance telemetry snapshot cadence (dashboard cross-instance view).
    #[serde(default)]
    pub instance_telemetry: InstanceTelemetrySettings,
    #[serde(default)]
    pub plan_settings: PlanSettings,
    /// Reusable billing templates — referenced by `model_info.cost_template`.
    /// Lets ops define one rate set (e.g. deepseek-v3 pricing) and bind it to
    /// multiple deployments without repeating the cost fields per model.
    #[serde(default)]
    pub cost_templates: Vec<CostTemplate>,
    #[serde(default)]
    pub deployment_health_check: DeploymentHealthCheckSettings,
    /// Prompt log configuration (transparent pass-through to boom-promptlog).
    #[serde(default)]
    pub prompt_log: Option<serde_json::Value>,
    /// OTel traces configuration — gateway-side W3C trace context + OTLP
    /// traces exporter. Independent of `prompt_log`: the four combinations
    /// (logs on/off × traces on/off) are all supported. See `TraceConfig`.
    #[serde(default)]
    pub trace: Option<TraceConfig>,
    /// Gateway hook configuration. Optional — when absent or all entries
    /// disabled, the gateway runs as if the hook framework didn't exist.
    #[serde(default)]
    pub hooks: HooksConfig,
    /// Client blocklist — declarative rules that reject requests from
    /// specific agent clients (matched by headers / body fields / prompt
    /// content) with a configurable message. Optional; absent = no blocking.
    #[serde(default)]
    pub client_blocklist: Option<ClientBlocklistConfig>,
    /// Cross-model rollback targets (rollback-design.md §3.2), model →
    /// target. YAML is the SEED source (first boot against an empty
    /// `boom_model_rollback_target`) and the RUNTIME source in no-DB mode;
    /// with a DB the table is authoritative and this section is inert
    /// (reload ignores it). Carried by the config export/write-back so a
    /// disaster-recovery restart keeps the targets.
    #[serde(default, deserialize_with = "deserialize_rollback_targets")]
    pub rollback_targets: std::collections::BTreeMap<String, Vec<String>>,
}

/// Top-level hook configuration. Each entry corresponds to one hook point
/// the gateway exposes. All entries default to disabled, so omitting the
/// whole `hooks` block is equivalent to "no hooks".
#[derive(Debug, Deserialize, Serialize, Clone, Default, PartialEq, Eq)]
pub struct HooksConfig {
    #[serde(default)]
    pub pre_auth: PreAuthHookConfig,
}

/// Configuration for the `pre_auth` hook point.
///
/// ```yaml
/// hooks:
///   pre_auth:
///     enabled: true
///     path: /etc/gateway/hooks/libmyhook.so
///     failure_mode: allow          # "allow" (default) | "deny"
///     allowed_headers: [ucid]      # headers forwarded to the hook
///     config: |                     # free-form string, passed to hook_init
///       db_url: postgres://…
/// ```
///
/// When `enabled` is false (or `path` is empty), the gateway skips this hook
/// point entirely and authentication runs as if no hook existed.
///
/// `failure_mode`:
/// - `allow`: hook call failure (panic / error code / overflow) → fall back to
///   the original raw_key and run native authentication. Default. Keeps the
///   gateway fully functional when a misconfigured hook breaks.
/// - `deny`: hook call failure → reject the request with 500. Use when a
///   missing hook is a security-relevant event and silent fallback is worse.
#[derive(Debug, Deserialize, Serialize, Clone, Default, PartialEq, Eq)]
pub struct PreAuthHookConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub failure_mode: HookFailureMode,
    #[serde(default)]
    pub allowed_headers: Vec<String>,
    #[serde(default)]
    pub config: String,
}

/// Behaviour when a hook call itself fails (panic, error code, overflow).
///
/// `Allow` is the default because the hook framework is optional — a broken
/// hook must not bring down the gateway. `Deny` is opt-in for sites that
/// treat hook failure as a security event.
#[derive(Debug, Deserialize, Serialize, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum HookFailureMode {
    #[default]
    Allow,
    Deny,
}

impl HooksConfig {
    /// Returns true if no hook point is enabled. Lets the gateway skip all
    /// hook machinery with a single check in the hot path.
    pub fn is_empty(&self) -> bool {
        !self.pre_auth.enabled
    }
}

/// A reusable billing rate template.
///
/// All rates are **USD per million tokens** — write `0.27` for $0.27/1M tokens,
/// not `0.00000027`. The gateway converts to per-token internally.
///
/// ```yaml
/// cost_templates:
///   - name: deepseek-v3
///     input_cost_per_million_tokens: 0.27
///     cached_input_cost_per_million_tokens: 0.014   # 1/20 of input
///     output_cost_per_million_tokens: 1.10
/// ```
///
/// Bind a model to a template via `model_info.cost_template: deepseek-v3`.
/// Template fields override any inline cost fields on the model (avoids
/// ambiguity when both are set).
#[derive(Debug, Deserialize, Serialize, Clone, Default)]
pub struct CostTemplate {
    pub name: String,
    #[serde(default)]
    pub input_cost_per_million_tokens: Option<f64>,
    /// USD per million cached input tokens (KV-cache hit). Usually 1/N of
    /// input price. When None / 0 → cache hits billed at the regular input rate.
    #[serde(default)]
    pub cached_input_cost_per_million_tokens: Option<f64>,
    #[serde(default)]
    pub output_cost_per_million_tokens: Option<f64>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct DeploymentHealthCheckSettings {
    #[serde(default)]
    pub auto_offline_enabled: bool,
    #[serde(default)]
    pub auto_recovery_enabled: bool,
    #[serde(default = "default_health_check_path")]
    pub path: String,
    #[serde(default = "default_failure_threshold")]
    pub failure_threshold: u32,
    #[serde(default = "default_recovery_threshold")]
    pub recovery_threshold: u32,
    #[serde(default = "default_offline_check_interval_secs")]
    pub offline_check_interval_secs: u64,
    #[serde(default = "default_recovery_check_interval_secs")]
    pub recovery_check_interval_secs: u64,
    #[serde(default)]
    pub request_failure_auto_offline_enabled: bool,
    #[serde(default = "default_request_failure_threshold")]
    pub request_failure_threshold: u32,
}

impl Default for DeploymentHealthCheckSettings {
    fn default() -> Self {
        Self {
            auto_offline_enabled: false,
            auto_recovery_enabled: false,
            path: default_health_check_path(),
            failure_threshold: default_failure_threshold(),
            recovery_threshold: default_recovery_threshold(),
            offline_check_interval_secs: default_offline_check_interval_secs(),
            recovery_check_interval_secs: default_recovery_check_interval_secs(),
            request_failure_auto_offline_enabled: false,
            request_failure_threshold: default_request_failure_threshold(),
        }
    }
}

fn default_health_check_path() -> String {
    "/metric".to_string()
}
fn default_failure_threshold() -> u32 {
    3
}
fn default_recovery_threshold() -> u32 {
    2
}
fn default_offline_check_interval_secs() -> u64 {
    30
}
fn default_recovery_check_interval_secs() -> u64 {
    60
}
fn default_request_failure_threshold() -> u32 {
    3
}

/// Re-export of `boom_core::types::PlanType` so config consumers don't need
/// to depend on boom-limiter. Defined in boom-core as the single source of truth.
pub use boom_core::types::PlanType;

/// A single plan definition in YAML config (plan name comes from the HashMap key).
///
/// A plan is a **generic template** — all limit fields apply uniformly to
/// whichever entity (key or team) the plan is assigned to. The `type` field
/// only acts as a guard against misassignment: `type=team` plans can only be
/// assigned to teams, `type=key` plans only to keys (typically team plans
/// carry larger quotas so mis-assigning them to a single key would be
/// dangerous).
///
/// Field names therefore carry **no** `key_` / `team_` prefix — there is only
/// one set of limits per plan.
///
/// `window_limits` accepts multi-dimensional entries — see [`WindowLimit`].
/// The legacy `rpm_limit` / `tpm_limit` fields are kept as 1-minute-window
/// convenience shorthand; they get merged into the effective window list as
/// a synthetic 60s entry at evaluation time, so configs can mix the
/// shorthand and the explicit `window_limits`.
#[derive(Debug, Deserialize, Serialize, Clone, Default)]
pub struct PlanConfig {
    #[serde(default)]
    pub r#type: PlanType,
    /// Only used when type=Team. Plan name applied to each member key.
    #[serde(default)]
    pub member_plan: Option<String>,

    #[serde(default)]
    pub concurrency_limit: Option<u32>,
    #[serde(default)]
    pub rpm_limit: Option<u64>,
    #[serde(default)]
    pub tpm_limit: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_window_limit_vec")]
    pub window_limits: Vec<WindowLimit>,
    #[serde(default)]
    pub total_token_limit: Option<u64>,
    #[serde(default)]
    pub total_cost_limit: Option<rust_decimal::Decimal>,

    /// Optional time-based schedule overrides.
    #[serde(default)]
    pub schedule: Vec<ScheduleSlotConfig>,
}

/// A time-based schedule slot within a plan.
///
/// Slots override the base plan fields during their active time window.
/// Like the plan itself, slot fields are **generic** (no key_/team_ prefix)
/// — they apply to whichever entity the parent plan is assigned to.
///
/// ```yaml
/// schedule:
///   - hours: "9:00-21:00"
///     concurrency_limit: 4
///     rpm_limit: 60
///   - hours: "21:00-9:00"
///     concurrency_limit: 8
///     rpm_limit: 120
/// ```
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct ScheduleSlotConfig {
    /// Time range, e.g. "9:00-21:00" or "21:00-9:00" (cross-midnight).
    pub hours: String,
    #[serde(default)]
    pub concurrency_limit: Option<u32>,
    #[serde(default)]
    pub rpm_limit: Option<u64>,
    #[serde(default)]
    pub tpm_limit: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_window_limit_vec")]
    pub window_limits: Vec<WindowLimit>,
}

/// Top-level plan settings section.
///
/// ```yaml
/// plan_settings:
///   default_plan: "basic"
///   default_team_plan: "team_basic"
///   plans:
///     basic:
///       concurrency_limit: 4
///       rpm_limit: 60
///       window_limits: [[100, 18000]]
/// ```
#[derive(Debug, Deserialize, Serialize, Clone, Default)]
pub struct PlanSettings {
    /// Name of the plan to use for keys without an explicit assignment.
    pub default_plan: Option<String>,
    /// Name of the plan to use for teams without an explicit assignment.
    pub default_team_plan: Option<String>,
    /// Plan name → plan definition.
    #[serde(default)]
    pub plans: HashMap<String, PlanConfig>,
}

/// Model metadata — compatible with litellm's `model_info` field.
///
/// Pricing is configured exclusively via `cost_templates` (top-level YAML
/// section). Inline cost fields were removed to avoid ambiguity with
/// template rates — a single source of truth per model.
///
/// ```yaml
/// model_info:
///   cost_template: deepseek-v3      # reference into cost_templates
///   quota_count_ratio: 2            # each request counts as 2 against quota
/// ```
#[derive(Debug, Deserialize, Serialize, Clone, Default)]
pub struct ModelInfo {
    pub id: Option<String>,
    /// Quota count multiplier for this model.
    /// Each request consumes `quota_count_ratio` units instead of 1.
    /// Defaults to 1 when not set.
    pub quota_count_ratio: Option<u64>,
    /// Reference to a `cost_templates` entry by name. Single source of
    /// pricing truth — the gateway looks up rates here, never inline.
    #[serde(default)]
    pub cost_template: Option<String>,
}

/// Per-deployment flow control configuration.
///
/// ```yaml
/// flow_control:
///   model_queue_limit: 50
///   model_context_limit: 5000000
/// ```
pub use boom_core::InflightScope;

#[derive(Debug, Deserialize, Serialize, Clone, Default)]
pub struct FlowControlEntry {
    /// Max concurrent in-flight requests. 0 or unset = no limit.
    #[serde(default)]
    pub model_queue_limit: Option<u32>,
    /// Max total input context chars across all in-flight requests. 0 or unset = no limit.
    #[serde(default)]
    pub model_context_limit: Option<u64>,
    /// Whether `model_queue_limit` is per-node (`per_node`, default) or a
    /// cluster-wide total automatically split across live instances (`cluster`).
    #[serde(default)]
    pub inflight_scope: InflightScope,
}

/// Unified model visibility parameter. Mutually exclusive by construction —
/// replaces the former pair of `general_settings.public_models` (global list)
/// and the private-only `allowed_teams` marker.
///
/// - `Normal` (default): normal permission rules — key/team model whitelists,
///   empty list = all public-pool models, `*` wildcard, etc.
/// - `Public`: accessible without any per-key permission configuration.
/// - `Private`: only keys of the teams listed in `allowed_teams` may access.
#[derive(Debug, Deserialize, Serialize, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum ModelVisibility {
    #[default]
    Normal,
    Public,
    Private,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct ModelEntry {
    pub model_name: String,
    pub litellm_params: ProviderParams,
    #[serde(default)]
    pub model_info: Option<ModelInfo>,
    /// Per-deployment flow control (queue + context limits).
    #[serde(default)]
    pub flow_control: Option<FlowControlEntry>,
    /// When true, this deployment also serves as a catch-all for unmatched model names.
    /// The same deployment is registered under both its real name and "*".
    #[serde(default)]
    pub serve_not_match: bool,
    /// When false, the deployment is written to DB (visible in dashboard) but
    /// excluded from the in-memory routing table. Default: true.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Attach `X-BooM-Client-Type: <label>` to every outgoing request routed
    /// to this deployment. Label is `anthropic` for `/v1/messages`, `anonymous`
    /// otherwise. Default: false.
    #[serde(default)]
    pub client_type_header: bool,
    /// Unified access-control state. See [`ModelVisibility`].
    ///
    /// Backward compatibility: entries written before this field existed that
    /// carry a non-empty `allowed_teams` list but no `visibility` are inferred
    /// as `Private` by the loader (the old semantic of that marker). An empty
    /// `allowed_teams: []` is treated as residue and keeps `Normal`.
    #[serde(default)]
    pub visibility: ModelVisibility,
    /// Team ACL — meaningful only when `visibility: private`. `Some(teams)`
    /// grants access to keys of those team_ids; `Some([])` = locked for
    /// everyone. Stored as team_id (stable), not team_alias. Ignored (and
    /// should be absent) for normal/public models.
    #[serde(default)]
    pub allowed_teams: Option<Vec<String>>,
}

/// Provider params — compatible with litellm's `litellm_params` format.
///
/// The `model` field follows litellm's `provider/model-id` convention:
///   - `openai/gpt-4` → OpenAI provider, model `gpt-4`
///   - `anthropic/claude-sonnet-4-20250514` → Anthropic
///   - `azure/my-deployment` → Azure OpenAI
///   - `gemini/gemini-2.0-flash` → Google Gemini
///   - `bedrock/anthropic.claude-3-sonnet` → AWS Bedrock
///   - `gpt-4` → auto-detected as OpenAI
///   - `claude-3-opus` → auto-detected as Anthropic
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct ProviderParams {
    /// Model string in litellm format: `[provider/]model-id`.
    pub model: String,
    /// API key (supports ${ENV_VAR} and os.environ/VAR syntax).
    pub api_key: Option<String>,
    /// API base URL override.
    pub api_base: Option<String>,
    /// Azure OpenAI API version.
    pub api_version: Option<String>,
    /// AWS region for Bedrock.
    pub aws_region_name: Option<String>,
    /// AWS access key ID.
    pub aws_access_key_id: Option<String>,
    /// AWS secret access key.
    pub aws_secret_access_key: Option<String>,
    /// RPM limit for this deployment.
    pub rpm: Option<u64>,
    /// TPM limit for this deployment.
    pub tpm: Option<u64>,
    /// Request timeout in seconds.
    #[serde(default = "default_timeout")]
    pub timeout: u64,
    /// Custom headers to send with every request.
    #[serde(default)]
    pub headers: HashMap<String, String>,
    /// Fill missing OpenAI-compatible request fields for this deployment.
    #[serde(default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub request_defaults: serde_json::Map<String, serde_json::Value>,
    /// Temperature override.
    pub temperature: Option<f64>,
    /// Max tokens override.
    pub max_tokens: Option<u32>,
    /// Context capability declaration for rollback tiering (tokens, per-request
    /// ceiling). Deployments sharing a model_name are partitioned into tiers
    /// by this value; a context-length error on one tier falls back to a
    /// strictly larger tier. NULL = not participating.
    ///
    /// Distinct from flow_control's `max_context_len` (chars, aggregate
    /// in-flight budget for queue admission).
    #[serde(default)]
    pub max_context_tokens: Option<u64>,
}

impl ProviderParams {
    /// Parse the `model` field to determine provider type and actual model ID.
    ///
    /// Returns `(provider_type, actual_model_id)`.
    pub fn resolve_provider_and_model(&self) -> (String, String) {
        if let Some((provider, model)) = self.model.split_once('/') {
            // Explicit prefix: `openai/gpt-4`, `anthropic/claude-3`, etc.
            (provider.to_string(), model.to_string())
        } else {
            // No prefix — auto-detect from model name.
            let provider = auto_detect_provider(&self.model);
            (provider, self.model.clone())
        }
    }
}

fn default_timeout() -> u64 {
    1200
}

/// Auto-detect provider from model name when no explicit prefix is given.
fn auto_detect_provider(model: &str) -> String {
    let lower = model.to_lowercase();

    // OpenAI models
    if lower.starts_with("gpt-")
        || lower.starts_with("o1-")
        || lower.starts_with("o3-")
        || lower.starts_with("o4-")
        || lower.starts_with("text-")
        || lower.starts_with("dall-e-")
        || lower.starts_with("chatgpt-")
        || lower.starts_with("ft:gpt-")
    {
        return "openai".to_string();
    }

    // Anthropic models
    if lower.starts_with("claude-") {
        return "anthropic".to_string();
    }

    // Google models
    if lower.starts_with("gemini-") || lower.starts_with("gemma-") {
        return "gemini".to_string();
    }

    // Bedrock models (common prefixes)
    if lower.starts_with("anthropic.")
        || lower.starts_with("amazon.")
        || lower.starts_with("meta.")
        || lower.starts_with("cohere.")
        || lower.starts_with("ai21.")
        || lower.starts_with("mistral.")
    {
        return "bedrock".to_string();
    }

    // Azure — typically uses explicit prefix, but if someone names their deployment
    // differently, they should use `azure/deployment-name`.
    // Default fallback to openai.
    tracing::warn!(
        "Could not auto-detect provider for model '{}', defaulting to openai",
        model
    );
    "openai".to_string()
}

/// Accepts the legacy singular `user_tag_header: "X-Header"` string as a
/// 1-element list alongside the current `user_tag_headers: [..]` form.
fn string_or_vec_opt<'de, D>(d: D) -> Result<Option<Vec<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum StringOrVec {
        One(String),
        Many(Vec<String>),
    }
    Ok(Option::<StringOrVec>::deserialize(d)?.map(|v| match v {
        StringOrVec::One(s) => vec![s],
        StringOrVec::Many(v) => v,
    }))
}

#[derive(Debug, Deserialize, Serialize, Clone, Default)]
pub struct GeneralSettings {
    /// Master key for admin access.
    pub master_key: Option<String>,
    /// PostgreSQL database URL (compatible with litellm schema).
    pub database_url: Option<String>,
    /// Signing key for dashboard session JWTs (HS256). Intentionally NOT
    /// derived from `master_key`: anyone who knows the master key (API
    /// clients, a leaked config file) must not be able to forge arbitrary
    /// dashboard sessions, including admin-role ones. Pin this to an
    /// independent random value when sessions must survive restarts or be
    /// shared across replicas; when unset, boom-main generates a random
    /// per-process key and sessions end on restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dashboard_session_secret: Option<String>,
    /// Legacy v2 toggle. Removed in v3: the gateway now always uses YAML as
    /// the declarative truth source and DB as the runtime authority — see
    /// CLAUDE.md §7. Kept as a silent serde alias so old YAMLs that still
    /// set `store_model_in_db: true|false` parse without error.
    #[serde(default, alias = "store_model_in_db")]
    _legacy_store_model_in_db: bool,
    /// Up to 3 HTTP headers whose values are recorded (values only, one
    /// independent `boom_request_log.user_tagN` column per header in list
    /// order, e.g. `user_tag_headers: [X-User-Tag, X-User-Id]` →
    /// user_tag1=demo_user, user_tag2=7f3a) for per-user attribution when one
    /// key is shared by multiple users. None/empty disables extraction.
    /// Display-only attribution — must never participate in auth/routing
    /// decisions.
    #[serde(
        default,
        alias = "user_tag_header",
        deserialize_with = "string_or_vec_opt"
    )]
    pub user_tag_headers: Option<Vec<String>>,
    /// DEPRECATED — superseded by per-model `visibility: public`
    /// (see [`ModelVisibility`]). Kept for YAML backward compatibility: on
    /// load, names here are merged into the matching deployments' Public
    /// state (with a warning). No longer editable in the dashboard, and no
    /// longer exported on config round-trip — edit the model's visibility
    /// instead.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub public_models: Vec<String>,
    /// Response store for `/v1/responses` stateful continuation
    /// (`previous_response_id`). None ≡ defaults (enabled, 30-day TTL).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub responses_store: Option<ResponsesStoreSettings>,
    /// WebSocket transport for `/v1/responses` (GET upgrade). None ≡
    /// defaults (disabled — rollout switch off, connection limits at the
    /// design values).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub responses_ws: Option<ResponsesWsSettings>,
}

/// Response store tunables.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResponsesStoreSettings {
    #[serde(default = "default_responses_enabled")]
    pub enabled: bool,
    #[serde(default = "default_responses_ttl_secs")]
    pub ttl_secs: u64,
    #[serde(default = "default_responses_max_history_items")]
    pub max_history_items: usize,
    /// Persist every completed turn even when the client sends
    /// `store: false`. Clients like Codex request store:false yet still
    /// chain on the returned id (`previous_response_id`), which 404s
    /// without a checkpoint. With force_persist the id stays continuable;
    /// OpenAI-semantics strict operators leave this off (default).
    #[serde(default)]
    pub force_persist: bool,
}
fn default_responses_enabled() -> bool {
    true
}
fn default_responses_ttl_secs() -> u64 {
    2_592_000
}
fn default_responses_max_history_items() -> usize {
    1000
}
impl Default for ResponsesStoreSettings {
    fn default() -> Self {
        Self {
            enabled: default_responses_enabled(),
            ttl_secs: default_responses_ttl_secs(),
            max_history_items: default_responses_max_history_items(),
            force_persist: false,
        }
    }
}

/// WebSocket transport tunables for `/v1/responses` (`GET` upgrade).
/// Process-level YAML (§7 私域配置): connection limits are per-instance
/// knobs, not cluster business data. `enabled` is the rollout switch —
/// the endpoint 404s while it is off, so merging the transport never
/// flips production traffic over unannounced.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResponsesWsSettings {
    /// Endpoint switch (rollout). Default false: the WS upgrade path
    /// rejects until a deployment opts in.
    #[serde(default = "default_responses_ws_enabled")]
    pub enabled: bool,
    /// Per-connection outstanding create requests.
    #[serde(default = "default_responses_ws_max_outstanding_requests")]
    pub max_outstanding_requests: usize,
    /// Per-connection in-flight input-bytes budget.
    #[serde(default = "default_responses_ws_max_outstanding_bytes")]
    pub max_outstanding_bytes: usize,
    /// Distinct stream_id lanes per connection.
    #[serde(default = "default_responses_ws_max_session_lanes")]
    pub max_session_lanes: usize,
    /// Single outbound frame cap (checked before enqueue).
    #[serde(default = "default_responses_ws_max_stream_event_bytes")]
    pub max_stream_event_bytes: usize,
    /// Outbound channel capacity (frames buffered ahead of the writer).
    #[serde(default = "default_responses_ws_outbound_buffer")]
    pub outbound_buffer: usize,
    /// Single-frame send timeout; an unwriteable client is disconnected.
    #[serde(default = "default_responses_ws_send_timeout_ms")]
    pub send_timeout_ms: u64,
    /// Concurrent WS connections per API key (per instance).
    #[serde(default = "default_responses_ws_max_connections_per_key")]
    pub max_connections_per_key: usize,
}
fn default_responses_ws_enabled() -> bool {
    false
}
fn default_responses_ws_max_outstanding_requests() -> usize {
    64
}
fn default_responses_ws_max_outstanding_bytes() -> usize {
    12 * 1024 * 1024
}
fn default_responses_ws_max_session_lanes() -> usize {
    128
}
fn default_responses_ws_max_stream_event_bytes() -> usize {
    256 * 1024
}
fn default_responses_ws_outbound_buffer() -> usize {
    64
}
fn default_responses_ws_send_timeout_ms() -> u64 {
    10_000
}
fn default_responses_ws_max_connections_per_key() -> usize {
    4
}
impl Default for ResponsesWsSettings {
    fn default() -> Self {
        Self {
            enabled: default_responses_ws_enabled(),
            max_outstanding_requests: default_responses_ws_max_outstanding_requests(),
            max_outstanding_bytes: default_responses_ws_max_outstanding_bytes(),
            max_session_lanes: default_responses_ws_max_session_lanes(),
            max_stream_event_bytes: default_responses_ws_max_stream_event_bytes(),
            outbound_buffer: default_responses_ws_outbound_buffer(),
            send_timeout_ms: default_responses_ws_send_timeout_ms(),
            max_connections_per_key: default_responses_ws_max_connections_per_key(),
        }
    }
}

/// Model alias configuration — supports both simple string and extended format with `hidden`.
///
/// Examples in YAML:
///   Simple:    `"gpt-4": "gpt-4o"`
///   Extended:  `"GPT-4": { model: "gpt-4o", hidden: true }`
#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(untagged)]
pub enum ModelGroupAlias {
    Simple(String),
    Extended {
        model: String,
        #[serde(default)]
        hidden: bool,
    },
}

impl ModelGroupAlias {
    pub fn target_model(&self) -> &str {
        match self {
            ModelGroupAlias::Simple(s) => s,
            ModelGroupAlias::Extended { model, .. } => model,
        }
    }

    pub fn is_hidden(&self) -> bool {
        match self {
            ModelGroupAlias::Simple(_) => false,
            ModelGroupAlias::Extended { hidden, .. } => *hidden,
        }
    }
}

/// Rollback policy framework — `router_settings.rollback`
/// (docs/rollback-design.md §3.1).
///
/// ```yaml
/// router_settings:
///   rollback:
///     patterns:                     # new home (flat)
///       - "code:InputTokenExceeded"
///       - "maximum context length"
///     context:                       # legacy home — still deserialized
///       patterns: [ ... ]            # (compat with pre-rename YAML)
/// ```
///
/// No switch lives here: rollback availability is derived from the two
/// configs (context declarations + rollback targets, both DB). This section
/// only carries the identification patterns used by the final-error 400
/// passthrough and the stage2 context capability gate — they are NOT an
/// on/off switch.
#[derive(Debug, Deserialize, Serialize, Clone, Default)]
pub struct RollbackSettings {
    /// Identification patterns — new flat home (`rollback.patterns`).
    /// Each entry is matched against the upstream error `code` first
    /// (entries prefixed `code:`, exact match), then as a case-insensitive
    /// substring of the error message. Defaults cover the GLM / vLLM /
    /// Anthropic stacks (empirically verified).
    ///
    /// Empty + no legacy value = the built-in defaults (via
    /// [`RollbackSettings::effective_patterns`]). Known ambiguity: an
    /// intentionally-empty new-style list cannot be distinguished from
    /// "unset" — accepted, since disabling identification is expressed by
    /// removing both keys and relies on the legacy default instead.
    #[serde(default)]
    pub patterns: Vec<String>,
    /// Legacy nested home (`rollback.context.patterns`) — deserialized for
    /// YAML written before the rename. `effective_patterns()` prefers the
    /// new flat list when non-empty, else this one.
    #[serde(default)]
    pub context: ContextRollbackSettings,
}

impl RollbackSettings {
    /// The patterns in effect: new flat home wins when non-empty, else the
    /// legacy nested home (which carries the built-in defaults).
    pub fn effective_patterns(&self) -> &[String] {
        if !self.patterns.is_empty() {
            &self.patterns
        } else {
            &self.context.patterns
        }
    }
}

/// Context-length rollback strategy settings.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct ContextRollbackSettings {
    /// Error-identification patterns. Each entry is matched against the
    /// upstream error `code` first (entries prefixed `code:`, exact match),
    /// then as a case-insensitive substring of the error message. Defaults
    /// cover the GLM / vLLM / Anthropic stacks (empirically verified).
    #[serde(default = "default_context_rollback_patterns")]
    pub patterns: Vec<String>,
}

impl Default for ContextRollbackSettings {
    fn default() -> Self {
        Self {
            patterns: default_context_rollback_patterns(),
        }
    }
}

fn default_context_rollback_patterns() -> Vec<String> {
    vec![
        "code:InputTokenExceeded".to_string(),
        "code:context_length_exceeded".to_string(),
        "maximum input length".to_string(),
        "maximum context length".to_string(),
        "prompt is too long".to_string(),
    ]
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct RouterSettings {
    /// Scheduling policy: round_robin (default) or key_affinity.
    #[serde(default = "default_schedule_policy", alias = "routing_strategy")]
    pub schedule_policy: String,
    /// Model group aliases: alias_name → target_model_name.
    #[serde(default)]
    pub model_group_alias: HashMap<String, ModelGroupAlias>,
    /// Key-affinity: short-context bypass threshold (input chars). Requests
    /// smaller than this skip key affinity and ride the lowest-load pick —
    /// re-prefill of a short input is cheap, so there is no cache value to
    /// protect. 0 = always use affinity. Default: 0.
    #[serde(default)]
    pub key_affinity_context_threshold: u64,
    /// Key-affinity: idle TTL (seconds) for key→deployment bindings. A key
    /// idle longer than the TTL loses its binding and is re-spread by
    /// bindings/capacity ratio on its next request. `None`/0 = bindings
    /// never expire. Align with the upstream prefix-cache survival window —
    /// a binding that outlives the cache has no reuse upside, only load
    /// rigidity.
    #[serde(default)]
    pub key_affinity_ttl_secs: Option<u64>,
    /// Key-affinity: rebalance threshold (percentage, 1..=100).
    /// Shared rebalance threshold for key_affinity AND kvc_aware: if the
    /// preferred/winning provider's utilization exceeds the least-loaded
    /// candidate's by more than this percentage, hand off to the least-loaded
    /// (so it can build cache / spread load by capacity). Utilization =
    /// (in-flight + queued) * 100 / max_inflight per deployment.
    /// key_affinity applies it per-key (migration); kvc_aware applies it
    /// per-request at the scoring stage. Default: 20.
    /// (serde alias keeps the old `key_affinity_rebalance_threshold` name
    /// working for existing configs.)
    #[serde(
        default = "default_rebalance_threshold",
        alias = "key_affinity_rebalance_threshold"
    )]
    pub rebalance_threshold: u8,
    /// KV-cache aware routing settings.
    #[serde(default)]
    pub kvc_aware: KvcAwareSettings,
    /// Rollback policy framework (generic name by design — the Config page
    /// card is「回落策略」and context-length is the first strategy
    /// sub-section; future strategies extend as siblings under
    /// `rollback.<strategy>`).
    #[serde(default)]
    pub rollback: RollbackSettings,
    /// When true, inject the `X-Gateway-Priority` header into upstream requests
    /// (consumed by the downstream load-aware scheduler). Default false: no extra
    /// header is injected, keeping normal flows clean. Enable this only when
    /// rolling out downstream so that downstream schedulers can read request priority.
    #[serde(default)]
    pub enable_priority_header: bool,
    /// Maximum time a request may wait in a deployment flow-control queue.
    /// Omitted configs retain the historical 1200-second behavior.
    #[serde(default)]
    pub flow_control_queue_timeout_secs: Option<u64>,
    /// Strip Claude Code's `x-anthropic-billing-header` attribution block from
    /// `/v1/messages` request bodies before forwarding upstream.
    ///
    /// Why: Claude Code injects a standalone text block whose content begins
    /// with `x-anthropic-billing-header: cc_version=...; cch=<random>; ...`
    /// at the head of the system prompt. The per-request `cch=` field
    /// invalidates byte-exact KV-cache prefix matching on every request,
    /// causing 100% prefix-cache miss on non-Anthropic backends. Enabling
    /// this drops the entire block (matching vLLM PR #36829), restoring
    /// cache hits.
    ///
    /// Default `false`. Only enable when routing Claude Code to non-Anthropic
    /// backends (vLLM, Bedrock, OpenAI-compatible); stripping may trip
    /// Anthropic's anti-piracy defenses when forwarding to the official API.
    ///
    /// Only affects `/v1/messages`. OpenAI `/v1/chat/completions` requests
    /// are untouched (Claude Code does not inject this header on the OpenAI
    /// protocol).
    #[serde(default)]
    pub strip_claude_code_attribution: bool,
    /// Whitelist of client header names to forward to upstream providers.
    ///
    /// HTTP header names are case-insensitive — entries are normalized to
    /// lowercase at load time and matched case-insensitively against the
    /// incoming `HeaderMap`. An empty list (default) forwards nothing,
    /// matching historical behavior: the gateway rewrites all upstream
    /// headers itself.
    ///
    /// Gateway-controlled names (`x-gateway-*`, `x-boom-*`) and
    /// auth/session names (`authorization`, `x-api-key`, `api-key`,
    /// `cookie`, `set-cookie`, `surrogate-key`) are forcibly dropped from
    /// client input even when listed here — operators cannot accidentally
    /// let clients spoof VIP priority or leak session state. Gateway-
    /// injected values for the same name always win (inserted after the
    /// client whitelist pass, overriding any collision).
    ///
    /// Only the value-matching, non-blocked subset of client headers
    /// reaches the upstream `reqwest` request — see
    /// `boom_main::routes::forward_client_headers`.
    #[serde(default)]
    pub forward_client_headers: Vec<String>,
}

impl RouterSettings {
    pub fn flow_control_queue_timeout_secs(&self) -> u64 {
        self.flow_control_queue_timeout_secs.unwrap_or(1200)
    }
}

/// Default maximum cache-loss penalty (percentage points) when handing off a
/// warm prefix to an under-capacity target in `kvc_aware` mode.
pub const DEFAULT_KVC_IDLE_CACHE_PENALTY_PCT: u64 = 40;
/// Default base cache-loss penalty (percentage points at 100% target
/// utilization) when both winner and target are saturated in `kvc_aware` mode.
pub const DEFAULT_KVC_DUAL_FULL_BASE_PENALTY_PCT: u64 = 300;
/// Upper bound for configurable `kvc_aware` cache-loss penalty percentages.
pub const MAX_KVC_CACHE_PENALTY_PCT: u64 = 10_000;

/// Settings for KV-cache aware routing.
///
/// Deliberately minimal: the prefix trie's chunking granularity (block size
/// 512B) is a code constant, not a knob — misconfigured tiny blocks (e.g. 1B)
/// turn every request into ~100k trie nodes and fragment the allocator
/// (observed: RSS pinned ~1.4G above live heap). Scoring is pure prefix
/// affinity (hit_ratio); load balancing is handled by round-robin tie-breaks,
/// the router-level rebalance_threshold, and the optional cache-loss penalty
/// caps below.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct KvcAwareSettings {
    /// Maximum number of indexed blocks across all models/workers.
    /// When exceeded, the least recently stored blocks are evicted. Default: 500,000.
    #[serde(default = "default_max_blocks")]
    pub max_blocks: usize,
    /// TTL in seconds for approximate-mode blocks. The trie is self-learned
    /// (gateway records routed prefixes); without a real evict signal from
    /// vLLM, blocks expire by wall-clock to bound over-approximation. A
    /// background sweep prunes blocks older than this TTL. Default: 1200.0.
    #[serde(default = "default_router_ttl_secs")]
    pub router_ttl_secs: f64,
    /// Maximum extra load-gap percentage points required before handing off a
    /// warm prefix to an under-capacity target (0 disables the penalty;
    /// scaled linearly up to 32 KiB of lost prefix). Default: 40.
    #[serde(default = "default_idle_cache_penalty_pct")]
    pub idle_cache_penalty_pct: u64,
    /// Base dual-full cache-loss penalty in percentage points at 100% target
    /// utilization (0 disables the penalty; scaled by lost prefix up to 64 KiB
    /// and target overload ratio). Default: 300.
    #[serde(default = "default_dual_full_base_penalty_pct")]
    pub dual_full_base_penalty_pct: u64,
}

impl Default for KvcAwareSettings {
    fn default() -> Self {
        Self {
            max_blocks: default_max_blocks(),
            router_ttl_secs: default_router_ttl_secs(),
            idle_cache_penalty_pct: default_idle_cache_penalty_pct(),
            dual_full_base_penalty_pct: default_dual_full_base_penalty_pct(),
        }
    }
}

impl KvcAwareSettings {
    /// Validate semantic constraints serde cannot enforce.
    pub fn validate(&self) -> Result<(), GatewayError> {
        // router_ttl_secs: 0 disables the TTL prune task (LRU-only); >0 is the TTL in seconds.
        // Must be finite and non-negative: NaN and ±∞ are rejected — ∞ would panic
        // Duration::from_secs_f64 in spawn_kv_prune_task.
        if !self.router_ttl_secs.is_finite() || self.router_ttl_secs < 0.0 {
            return Err(GatewayError::ConfigError(format!(
                "router_settings.kvc_aware.router_ttl_secs must be finite and >= 0 (0 disables TTL prune), got {}",
                self.router_ttl_secs
            )));
        }
        // max_blocks: 0 triggers a silent fallback to 500_000 in LruCache::new; reject so
        // the configured value is honored (or the user learns it is invalid).
        if self.max_blocks == 0 {
            return Err(GatewayError::ConfigError(
                "router_settings.kvc_aware.max_blocks must be > 0".to_string(),
            ));
        }
        if self.idle_cache_penalty_pct > MAX_KVC_CACHE_PENALTY_PCT {
            return Err(GatewayError::ConfigError(format!(
                "router_settings.kvc_aware.idle_cache_penalty_pct must be 0..={MAX_KVC_CACHE_PENALTY_PCT}, got {}",
                self.idle_cache_penalty_pct
            )));
        }
        if self.dual_full_base_penalty_pct > MAX_KVC_CACHE_PENALTY_PCT {
            return Err(GatewayError::ConfigError(format!(
                "router_settings.kvc_aware.dual_full_base_penalty_pct must be 0..={MAX_KVC_CACHE_PENALTY_PCT}, got {}",
                self.dual_full_base_penalty_pct
            )));
        }
        Ok(())
    }
}

fn default_router_ttl_secs() -> f64 {
    1200.0
}

fn default_max_blocks() -> usize {
    500_000
}

fn default_idle_cache_penalty_pct() -> u64 {
    DEFAULT_KVC_IDLE_CACHE_PENALTY_PCT
}

fn default_dual_full_base_penalty_pct() -> u64 {
    DEFAULT_KVC_DUAL_FULL_BASE_PENALTY_PCT
}

fn default_schedule_policy() -> String {
    "round_robin".to_string()
}

fn default_rebalance_threshold() -> u8 {
    20
}

/// Manual so the omitted-section path (`#[serde(default)]` on `Config`'s
/// field, env bootstrap, `RouterSettings::default()` callers) gets the SAME
/// values as the omitted-FIELD path — `derive(Default)` would ignore the
/// `#[serde(default = "...")]` fns and yield `""` / 0.
impl Default for RouterSettings {
    fn default() -> Self {
        Self {
            schedule_policy: default_schedule_policy(),
            model_group_alias: HashMap::new(),
            key_affinity_context_threshold: 0,
            key_affinity_ttl_secs: None,
            rebalance_threshold: default_rebalance_threshold(),
            kvc_aware: KvcAwareSettings::default(),
            rollback: RollbackSettings::default(),
            enable_priority_header: false,
            flow_control_queue_timeout_secs: None,
            strip_claude_code_attribution: false,
            forward_client_headers: Vec::new(),
        }
    }
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct ServerSettings {
    #[serde(default = "default_host")]
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default = "default_workers")]
    pub workers: usize,
    /// Stable instance identity (private domain — per-instance config,
    /// never broadcast). Unset → derived "host:port", so the id always
    /// exists. With a shared DB, boot fails loudly when two instances
    /// resolve the same id (see boom_state::registry::register) — a
    /// multi-instance deployment therefore needs explicit unique ids.
    #[serde(default)]
    pub instance_id: Option<String>,
}

impl Default for ServerSettings {
    fn default() -> Self {
        Self {
            host: default_host(),
            port: default_port(),
            workers: default_workers(),
            instance_id: None,
        }
    }
}

fn default_host() -> String {
    "0.0.0.0".to_string()
}
fn default_port() -> u16 {
    4000
}
fn default_workers() -> usize {
    4
}

/// Cadence of the limiter's incremental delta sync (windows + cumulative
/// counters → DB). Process-level (per-instance) parameter: reload-effective,
/// not business config. Clamped to 30–600s at read time; default 60s.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct QuotaSyncSettings {
    #[serde(default = "default_quota_sync_interval_secs")]
    pub interval_secs: u64,
}

fn default_quota_sync_interval_secs() -> u64 {
    60
}

impl Default for QuotaSyncSettings {
    fn default() -> Self {
        Self {
            interval_secs: default_quota_sync_interval_secs(),
        }
    }
}

impl QuotaSyncSettings {
    /// Effective interval, clamped to the supported 30s–600s band. A YAML
    /// value outside the band clamps (not rejects) — the sync must never be
    /// turned into a hot-loop or silently disabled by a typo.
    pub fn effective_interval_secs(&self) -> u64 {
        self.interval_secs.clamp(30, 600)
    }
}

/// Cadence of the instance telemetry snapshot write
/// (`boom_instance_state.snapshot`, per-instance in-flight counters for the
/// dashboard's cross-instance view). Process-level parameter:
/// reload-effective, not broadcast. Clamped to 1–30s; default 3s.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct InstanceTelemetrySettings {
    #[serde(default = "default_instance_telemetry_interval_secs")]
    pub interval_secs: u64,
}

fn default_instance_telemetry_interval_secs() -> u64 {
    3
}

impl Default for InstanceTelemetrySettings {
    fn default() -> Self {
        Self {
            interval_secs: default_instance_telemetry_interval_secs(),
        }
    }
}

impl InstanceTelemetrySettings {
    /// Clamped, never rejected: the write must not become a hot-loop nor
    /// silently stop on a typo.
    pub fn effective_interval_secs(&self) -> u64 {
        self.interval_secs.clamp(1, 30)
    }
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
pub struct RateLimitSettings {
    /// Fallback switch for keys without explicit rate configuration.
    ///
    /// When true (default), `default_rpm` / `default_tpm` / `window_limits`
    /// are applied to any key that has no plan assignment AND no DB-set
    /// rpm/tpm_limit — i.e. the unconfigured-key safety net is active.
    ///
    /// When false, unconfigured keys are not rate-limited at all by the
    /// fallback path; only keys that carry their own limits (via plan or
    /// DB column) are constrained. Keys with explicit configuration are
    /// never affected by this switch.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Per-key fallback RPM. Applied only when a key has neither a plan
    /// assignment nor its own `rpm_limit` in the DB. Acts as the last-mile
    /// safety net so unconfigured keys still get a sane rate cap.
    #[serde(default = "default_rpm")]
    pub default_rpm: u64,
    /// Per-key fallback TPM. Same precedence as `default_rpm` — only kicks in
    /// for plan-less, DB-unset keys.
    #[serde(default)]
    pub default_tpm: Option<u64>,
    /// Custom window limits: [[count, window_seconds], ...].
    /// Example: [[100, 18000]] = 100 requests per 5 hours.
    /// Applied at the key scope in the legacy (plan-less) path.
    #[serde(default)]
    pub window_limits: Vec<Vec<u64>>,
}

impl Default for RateLimitSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            default_rpm: default_rpm(),
            default_tpm: None,
            window_limits: vec![],
        }
    }
}

fn default_true() -> bool {
    true
}
fn default_rpm() -> u64 {
    60
}

/// Resolve environment variable references in a string.
/// Supports both `${VAR_NAME}` and `os.environ/VAR_NAME` syntax.
pub fn resolve_env_value(value: &str) -> String {
    let trimmed = value.trim();
    if let Some(var_name) = trimmed.strip_prefix("${").and_then(|s| s.strip_suffix('}')) {
        env::var(var_name).unwrap_or_else(|_| value.to_string())
    } else if let Some(var_name) = trimmed.strip_prefix("os.environ/") {
        env::var(var_name).unwrap_or_else(|_| value.to_string())
    } else {
        value.to_string()
    }
}

impl Config {
    /// Validate semantic constraints that serde cannot enforce (e.g. numeric
    /// ranges). Returns the first violation as a `ConfigError`.
    ///
    /// Called by [`load_config`] so both startup and hot-reload reject bad
    /// values instead of silently misbehaving.
    pub fn validate(&self) -> Result<(), GatewayError> {
        // Compose per-section validation. Each settings struct owns its own
        // semantic checks; Config::validate just orchestrates them so new
        // sections plug in without growing this method.
        for entry in &self.model_list {
            let params = &entry.litellm_params;
            boom_core::request_defaults::validate_for_model(
                &params.model,
                &params.request_defaults,
            )
            .map_err(|err| {
                GatewayError::ConfigError(format!("model_list entry '{}': {err}", entry.model_name))
            })?;
        }
        self.router_settings.kvc_aware.validate()?;
        if self
            .router_settings
            .flow_control_queue_timeout_secs
            .is_some_and(|seconds| seconds == 0)
        {
            return Err(GatewayError::ConfigError(
                "router_settings.flow_control_queue_timeout_secs must be greater than zero"
                    .to_string(),
            ));
        }
        Ok(())
    }

    /// Look up a [`CostTemplate`] by name. Used wherever a model's
    /// `model_info.cost_template` reference needs to be resolved to actual
    /// rates. Centralizing the lookup keeps the "cost_templates is the only
    /// source of pricing truth" rule in one place.
    pub fn lookup_cost_template(&self, name: &str) -> Option<&CostTemplate> {
        self.cost_templates.iter().find(|t| t.name == name)
    }
}

/// Parse and validate a YAML configuration document string (with `${VAR}` and
/// `os.environ/VAR` expansion applied). Shared by [`load_config`] and
/// [`serialize_and_validate_raw_yaml`] so disk loads and pre-write validation
/// enforce identical rules.
pub fn parse_and_validate_config_str(content: &str) -> Result<Config, GatewayError> {
    // Resolve env vars in raw YAML before parsing.
    let resolved = resolve_env_vars_in_text(content);

    let mut config: Config = serde_yaml::from_str(&resolved)
        .map_err(|e| GatewayError::ConfigError(format!("Failed to parse config: {}", e)))?;

    // Validate semantic constraints (numeric ranges, etc.) that serde cannot.
    config.validate()?;

    // Resolve env vars in string fields after parsing.
    config.general_settings.master_key = config
        .general_settings
        .master_key
        .take()
        .map(|v| resolve_env_value(&v));
    config.general_settings.database_url = config
        .general_settings
        .database_url
        .take()
        .map(|v| resolve_env_value(&v));
    config.general_settings.dashboard_session_secret = config
        .general_settings
        .dashboard_session_secret
        .take()
        .map(|v| resolve_env_value(&v));

    for entry in &mut config.model_list {
        let p = &mut entry.litellm_params;
        p.api_key = p.api_key.take().map(|v| resolve_env_value(&v));
        p.api_base = p.api_base.take().map(|v| resolve_env_value(&v));
        p.aws_access_key_id = p.aws_access_key_id.take().map(|v| resolve_env_value(&v));
        p.aws_secret_access_key = p
            .aws_secret_access_key
            .take()
            .map(|v| resolve_env_value(&v));
        for v in p.headers.values_mut() {
            *v = resolve_env_value(v);
        }
    }

    // Validate the shared rebalance threshold when a policy that uses it is
    // active (key_affinity applies it per-key; kvc_aware at scoring stage).
    if matches!(
        config.router_settings.schedule_policy.as_str(),
        "key_affinity" | "kvc_aware"
    ) {
        let t = config.router_settings.rebalance_threshold;
        if t == 0 || t > 100 {
            return Err(GatewayError::ConfigError(format!(
                "rebalance_threshold must be 1..=100 (percentage), got {}",
                t
            )));
        }
    }

    Ok(config)
}

/// Serialize a raw `serde_yaml::Value` document and validate that the rendered
/// YAML parses and passes all [`Config`] semantic checks after environment
/// variable expansion. Returns `(yaml_string, parsed_config)` so callers can
/// reject invalid updates before overwriting `config.yaml` or rolling `.bak`.
pub fn serialize_and_validate_raw_yaml(
    value: &serde_yaml::Value,
) -> Result<(String, Config), GatewayError> {
    let yaml_str = serde_yaml::to_string(value)
        .map_err(|e| GatewayError::ConfigError(format!("Failed to serialize YAML: {}", e)))?;
    let config = parse_and_validate_config_str(&yaml_str)?;
    Ok((yaml_str, config))
}

/// Load config from a YAML file with env var resolution.
/// Compatible with litellm's `proxy_server_config.yaml`.
pub fn load_config(path: &str) -> Result<Config, GatewayError> {
    let content = std::fs::read_to_string(path)
        .map_err(|e| GatewayError::ConfigError(format!("Failed to read config {}: {}", path, e)))?;

    let config = parse_and_validate_config_str(&content)?;

    tracing::info!(
        "Config loaded: {} model(s), policy={}",
        config.model_list.len(),
        config.router_settings.schedule_policy,
    );

    Ok(config)
}

/// Build a minimal boot config from environment variables alone — the
/// no-YAML startup path. Requires BOTH:
///   - `BOOM_MASTER_KEY`   — admin/auth bootstrap
///   - `BOOM_DATABASE_URL` — business config source (models/plans)
///
/// Optional: `BOOM_DASHBOARD_SESSION_SECRET` pins the dashboard session JWT
/// signing key (must NOT be the master key); when absent the dashboard
/// generates a random per-process key.
///
/// Without a YAML file these are the two things nothing else can supply:
/// no way to authenticate and nowhere to load business config from. All
/// other sections take their YAML-omitted defaults by deserializing a
/// one-section document through the normal serde path (NOT
/// `Config::default()`, which would bypass the `#[serde(default = "...")]`
/// field functions and zero out numeric defaults like kvc max_blocks).
pub fn bootstrap_from_env() -> Result<Config, GatewayError> {
    bootstrap_from_env_with_db(None)
}

/// Same as [`bootstrap_from_env`], allowing a CLI flag (e.g. `--sqlite`) to
/// supply `database_url` without mutating process environment variables.
pub fn bootstrap_from_env_with_db(
    database_url_override: Option<&str>,
) -> Result<Config, GatewayError> {
    let read_var = |name: &str| env::var(name).ok().filter(|v| !v.trim().is_empty());
    let master_key = read_var("BOOM_MASTER_KEY");
    let database_url = database_url_override
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| read_var("BOOM_DATABASE_URL"));
    let dashboard_session_secret = read_var("BOOM_DASHBOARD_SESSION_SECRET");

    if master_key.is_none() || database_url.is_none() {
        return Err(GatewayError::ConfigError(
            "no config file found and environment bootstrap incomplete: starting without \
             a YAML file requires both BOOM_MASTER_KEY and BOOM_DATABASE_URL to be set \
             (or pass --config <path>, or --sqlite [path] with BOOM_MASTER_KEY)"
                .to_string(),
        ));
    }

    let mut general = serde_yaml::Mapping::new();
    general.insert(
        "master_key".into(),
        serde_yaml::Value::String(master_key.unwrap()),
    );
    general.insert(
        "database_url".into(),
        serde_yaml::Value::String(database_url.unwrap()),
    );
    if let Some(secret) = dashboard_session_secret {
        general.insert(
            "dashboard_session_secret".into(),
            serde_yaml::Value::String(secret),
        );
    }
    let mut root = serde_yaml::Mapping::new();
    root.insert(
        "general_settings".into(),
        serde_yaml::Value::Mapping(general),
    );

    let config: Config = serde_yaml::from_value(serde_yaml::Value::Mapping(root)).map_err(|e| {
        GatewayError::ConfigError(format!("Failed to build bootstrap config: {}", e))
    })?;
    config.validate()?;

    tracing::info!(
        "Bootstrapped minimal config from environment (no YAML file): master key + \
         database URL from BOOM_* env vars; business config will be loaded from the database"
    );
    Ok(config)
}

/// Replace ${VAR} and os.environ/VAR patterns in raw text.
fn resolve_env_vars_in_text(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut chars = text.char_indices().peekable();
    let text_bytes = text.as_bytes();

    while let Some((i, ch)) = chars.next() {
        if ch == '$' && i + 1 < text.len() && text_bytes[i + 1] == b'{' {
            if let Some(end) = find_closing_brace(text, i + 2) {
                let var_name = &text[i + 2..end];
                if is_valid_env_var(var_name) {
                    result.push_str(
                        &env::var(var_name).unwrap_or_else(|_| format!("${{{}}}", var_name)),
                    );
                    for (j, _) in chars.by_ref() {
                        if j >= end {
                            break;
                        }
                    }
                    continue;
                }
            }
        }
        result.push(ch);
    }

    // Handle os.environ/VAR patterns
    result = result
        .split("os.environ/")
        .enumerate()
        .map(|(i, part)| {
            if i == 0 {
                part.to_string()
            } else {
                let end = part
                    .find(|c: char| !c.is_alphanumeric() && c != '_')
                    .unwrap_or(part.len());
                let var_name = &part[..end];
                let rest = &part[end..];
                let resolved =
                    env::var(var_name).unwrap_or_else(|_| format!("os.environ/{}", var_name));
                format!("{}{}", resolved, rest)
            }
        })
        .collect();

    result
}

fn find_closing_brace(text: &str, start: usize) -> Option<usize> {
    for (i, ch) in text[start..].char_indices() {
        if ch == '}' {
            return Some(start + i);
        }
        if !ch.is_alphanumeric() && ch != '_' {
            return None;
        }
    }
    None
}

fn is_valid_env_var(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || c == '_')
}

// ─────────────────────────────────────────────────────────────────────
// Raw YAML I/O (used by web admin path)
// ─────────────────────────────────────────────────────────────────────

/// Read a YAML file as a raw `serde_yaml::Value` WITHOUT resolving env vars.
///
/// The typed `load_config()` resolves env vars at parse time, which would leak
/// secrets (`${OPENAI_API_KEY}` → `sk-...`) if serialized back to disk. The web
/// admin path must read raw, mutate only the edited section, and write back —
/// preserving env references in untouched sections.
pub fn read_raw_yaml(path: &str) -> Result<serde_yaml::Value, GatewayError> {
    let content = std::fs::read_to_string(path)
        .map_err(|e| GatewayError::ConfigError(format!("Failed to read config {}: {}", path, e)))?;
    serde_yaml::from_str(&content)
        .map_err(|e| GatewayError::ConfigError(format!("Failed to parse YAML: {}", e)))
}

/// Write a `serde_yaml::Value` to the config file.
///
/// Strategy: serialize → truncate target in place → write → fsync. No tmp
/// file, no rename. This is **non-atomic** — a crash mid-write leaves the
/// target file in a half-written state.
///
/// Rationale: the previous tmp+rename strategy tripped on Docker/K8s bind-
/// mounted single files, where `rename(2)` over the mount point fails with
/// `EBUSY`/`EXDEV`/`EINVAL` (kernel-level restriction on mount points, not
/// a permission issue). The error codes vary across container runtimes and
/// filesystems, so matching them precisely is fragile. Direct overwrite
/// bypasses the rename restriction entirely and works uniformly across
/// regular files and bind-mounted files.
///
/// The non-atomicity trade-off is acceptable because:
///   1. config.yaml is small (~tens of KB), so the truncate→write→fsync
///      window is sub-millisecond — crash exposure is negligible.
///   2. v3's three-source model (YAML + DB + in-memory) means a corrupted
///      YAML no longer takes the gateway down: in-memory state keeps routing
///      working, and DB has the committed rows for the next restart.
///   3. `backup_yaml` writes a `.bak` of the previous content before each
///      write, providing a manual recovery path if the worst case happens.
///
/// Function name kept as `write_yaml_atomic` to avoid churning the call sites
/// in boom-main; the atomicity guarantee is now best-effort, not strict.
pub fn write_yaml_atomic(path: &str, value: &serde_yaml::Value) -> Result<(), GatewayError> {
    let yaml_str = serde_yaml::to_string(value)
        .map_err(|e| GatewayError::ConfigError(format!("Failed to serialize YAML: {}", e)))?;
    write_yaml_string_atomic(path, &yaml_str)
}

/// String-serialized variant of [`write_yaml_atomic`] — same truncate →
/// write → fsync strategy and the same bind-mount rationale. Used when the
/// caller already holds the serialized document (e.g. the export/write-back
/// pipeline composes the YAML text once and shares it between download and
/// file write).
pub fn write_yaml_string_atomic(path: &str, yaml_str: &str) -> Result<(), GatewayError> {
    // Open with truncate + create so we overwrite in place. O_TRUNC avoids
    // leaving stale tail bytes if the new content is shorter than the old
    // (config.yaml can shrink when a deployment is deleted).
    let target = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
        .map_err(|e| {
            GatewayError::ConfigError(format!(
                "Failed to open target for overwrite {}: {}",
                path, e
            ))
        })?;

    use std::io::Write;
    let mut target = target;
    target.write_all(yaml_str.as_bytes()).map_err(|e| {
        GatewayError::ConfigError(format!("Failed to write target {}: {}", path, e))
    })?;
    target.sync_all().map_err(|e| {
        GatewayError::ConfigError(format!("Failed to fsync target {}: {}", path, e))
    })?;
    drop(target);

    Ok(())
}

/// Set a value at a nested YAML path (e.g., `["server", "host"]`), replacing
/// the target node wholesale.
///
/// Creates intermediate mappings as needed. Used by full-section snapshot
/// export (`merge_runtime_sections`) where exact replacement is desired. For
/// partial dashboard/API edits that must preserve unexposed sibling fields,
/// env-var references, and masked secrets, use [`merge_yaml_path`].
pub fn set_yaml_path(
    root: &mut serde_yaml::Value,
    path: &[&str],
    new_value: serde_yaml::Value,
) -> Result<(), GatewayError> {
    if path.is_empty() {
        *root = new_value;
        return Ok(());
    }

    let mut current = root;
    for (i, segment) in path.iter().enumerate() {
        let is_last = i == path.len() - 1;
        if !current.is_mapping() {
            return Err(GatewayError::ConfigError(format!(
                "YAML path segment '{}' expects a mapping",
                segment
            )));
        }
        let mapping = current.as_mapping_mut().unwrap();
        let key = serde_yaml::Value::String((*segment).to_string());
        if is_last {
            mapping.insert(key, new_value);
            return Ok(());
        }
        if !mapping.contains_key(&key) {
            mapping.insert(
                key.clone(),
                serde_yaml::Value::Mapping(serde_yaml::Mapping::new()),
            );
        }
        current = mapping.get_mut(&key).unwrap();
    }
    Ok(())
}

/// Placeholder string written by [`mask_secrets_in_place`].
pub const SECRET_MASK: &str = "****";

/// Paths whose `Mapping` keys are user-defined dictionary entries
/// (`HashMap<String, V>`) rather than struct fields. Updating one of these
/// replaces the key set (so deleted entries are removed) while still preserving
/// unedited env-var references and masked secret values on retained keys.
fn is_freeform_map_path(path: &[&str]) -> bool {
    matches!(
        path,
        ["prompt_log", "otlp", "headers"] | ["trace", "otlp", "headers"]
    )
}

/// True when `text` contains a `${VAR}` or `os.environ/VAR` reference
/// recognized by [`resolve_env_vars_in_text`].
pub fn contains_env_reference(text: &str) -> bool {
    let bytes = text.as_bytes();
    for (i, ch) in text.char_indices() {
        if ch == '$' && i + 1 < text.len() && bytes[i + 1] == b'{' {
            if let Some(end) = find_closing_brace(text, i + 2) {
                if is_valid_env_var(&text[i + 2..end]) {
                    return true;
                }
            }
        }
    }
    for (i, part) in text.split("os.environ/").enumerate() {
        if i > 0 {
            let end = part
                .find(|c: char| !c.is_alphanumeric() && c != '_')
                .unwrap_or(part.len());
            if is_valid_env_var(&part[..end]) {
                return true;
            }
        }
    }
    false
}

fn should_preserve_raw_string(old_raw: &str, new_val: &str) -> bool {
    if old_raw == new_val {
        return true;
    }
    if contains_env_reference(new_val) {
        return false;
    }
    contains_env_reference(old_raw) && resolve_env_vars_in_text(old_raw) == new_val
}

fn merge_yaml_node(
    full_path: &[&str],
    field_name: Option<&str>,
    existing: &mut serde_yaml::Value,
    incoming: serde_yaml::Value,
) {
    if !existing.is_null()
        && field_name.is_some_and(is_secret_field)
        && incoming.as_str() == Some(SECRET_MASK)
    {
        return;
    }

    if let (serde_yaml::Value::String(old_s), serde_yaml::Value::String(new_s)) =
        (&*existing, &incoming)
    {
        if should_preserve_raw_string(old_s, new_s) {
            return;
        }
    }

    if is_freeform_map_path(full_path) {
        if let serde_yaml::Value::Mapping(new_map) = incoming {
            let old_map = existing.as_mapping();
            let mut merged = serde_yaml::Mapping::new();
            for (k, new_v) in new_map {
                let key_name = k.as_str();
                let mut child_path: Vec<&str> = full_path.to_vec();
                if let Some(kn) = key_name {
                    child_path.push(kn);
                }
                if let Some(old_v) = old_map.and_then(|m| m.get(&k)) {
                    let mut slot = old_v.clone();
                    merge_yaml_node(&child_path, key_name, &mut slot, new_v);
                    merged.insert(k, slot);
                } else if !(key_name.is_some_and(is_secret_field)
                    && new_v.as_str() == Some(SECRET_MASK))
                {
                    merged.insert(k, new_v);
                }
            }
            *existing = serde_yaml::Value::Mapping(merged);
            return;
        }
        *existing = incoming;
        return;
    }

    match existing {
        serde_yaml::Value::Mapping(old_map) if incoming.is_mapping() => {
            let serde_yaml::Value::Mapping(new_map) = incoming else {
                unreachable!();
            };
            for (k, new_v) in new_map {
                let key_name = k.as_str();
                let mut child_path: Vec<&str> = full_path.to_vec();
                if let Some(kn) = key_name {
                    child_path.push(kn);
                }
                if let Some(old_v) = old_map.get_mut(&k) {
                    merge_yaml_node(&child_path, key_name, old_v, new_v);
                } else if !(key_name.is_some_and(is_secret_field)
                    && new_v.as_str() == Some(SECRET_MASK))
                {
                    old_map.insert(k, new_v);
                }
            }
        }
        slot => {
            *slot = incoming;
        }
    }
}

/// Merge `new_value` into `root` at `path` (e.g. `["prompt_log"]` or
/// `["server", "port"]`) with schema-aware preservation:
///
/// - Struct mappings merge recursively so omitted sibling/nested fields in
///   `config.yaml` (e.g. `prompt_log.jsonl_export`, `server.instance_id`,
///   `trace.capture_tool_details`, `router_settings.rollback`) survive partial
///   form saves.
/// - Free-form dictionary leaves (`*.otlp.headers`) replace their key set
///   so deleted entries are removed.
/// - Unedited `${VAR}` / `os.environ/VAR` references survive when the caller
///   echoes back the resolved runtime value from `GET /admin/config`.
/// - Secret fields (`Authorization`, `master_key`, `api_key`, etc.) keep their
///   stored value when the caller echoes back the `"****"` mask.
pub fn merge_yaml_path(
    root: &mut serde_yaml::Value,
    path: &[&str],
    new_value: serde_yaml::Value,
) -> Result<(), GatewayError> {
    if path.is_empty() {
        merge_yaml_node(&[], None, root, new_value);
        return Ok(());
    }

    if root.is_null() {
        *root = serde_yaml::Value::Mapping(serde_yaml::Mapping::new());
    }

    let mut current = root;
    for (i, segment) in path.iter().enumerate() {
        let is_last = i == path.len() - 1;
        if !current.is_mapping() {
            return Err(GatewayError::ConfigError(format!(
                "YAML path segment '{}' expects a mapping",
                segment
            )));
        }
        let mapping = current.as_mapping_mut().unwrap();
        let key = serde_yaml::Value::String((*segment).to_string());
        if is_last {
            if let Some(existing) = mapping.get_mut(&key) {
                merge_yaml_node(path, Some(segment), existing, new_value);
            } else {
                let mut slot = serde_yaml::Value::Null;
                merge_yaml_node(path, Some(segment), &mut slot, new_value);
                if !slot.is_null() || mapping.contains_key(&key) {
                    mapping.insert(key, slot);
                } else {
                    mapping.insert(key, serde_yaml::Value::Null);
                }
            }
            return Ok(());
        }
        let needs_map = mapping.get(&key).is_none_or(|v| v.is_null());
        if needs_map {
            mapping.insert(
                key.clone(),
                serde_yaml::Value::Mapping(serde_yaml::Mapping::new()),
            );
        }
        current = mapping.get_mut(&key).unwrap();
    }
    Ok(())
}

/// 写路径字段改名登记：`(section, canonical, 旧别名列表)`。
///
/// 字段改名若带 serde `alias`（如 `schedule_policy` ← `routing_strategy`），
/// YAML 写路径（点状 patch / 导出合成）只写 canonical 键，存量文件里的
/// 旧别名键不会被覆盖清除。同一 mapping 里两键并存时，serde 把字段名与
/// 别名视为同源，直接判 `duplicate field` 拒绝整份文件——patch 校验失败、
/// 导出/回写产物重启即炸。写路径合并后调用
/// [`strip_renamed_field_aliases`] 清旧键：canonical 键存在才清（只剩旧
/// 别名键时保留——值经 alias 仍可解析，清了反而丢值）。
const FIELD_RENAMES: &[(&str, &str, &[&str])] = &[
    ("router_settings", "schedule_policy", &["routing_strategy"]),
    ("router_settings", "rebalance_threshold", &["key_affinity_rebalance_threshold"]),
];

/// 清掉改名字段的旧别名键（登记表见 [`FIELD_RENAMES`]）。返回被清除的
/// `section.alias` 列表供调用方打点。幂等：无双键时是 no-op。
pub fn strip_renamed_field_aliases(root: &mut serde_yaml::Value) -> Vec<String> {
    let mut stripped = Vec::new();
    for (section, canonical, aliases) in FIELD_RENAMES {
        let Some(sec) = root.get_mut(*section).and_then(|s| s.as_mapping_mut()) else {
            continue;
        };
        let canonical_key = serde_yaml::Value::String((*canonical).to_string());
        if !sec.contains_key(&canonical_key) {
            continue;
        }
        for alias in *aliases {
            let alias_key = serde_yaml::Value::String(alias.to_string());
            if sec.remove(&alias_key).is_some() {
                stripped.push(format!("{}.{}", section, alias));
            }
        }
    }
    stripped
}

/// Field names whose values must never be shown to the browser. Case-insensitive.
///
/// Covers litellm secret fields (master_key, database_url, api_key, aws
/// credentials) plus common HTTP header names that routinely carry secrets
/// (authorization, x-api-key, token, bearer, cookie, set-cookie,
/// proxy-authorization). The header set is needed because model deployments
/// accept a free-form `headers` map.
const SECRET_FIELD_NAMES: &[&str] = &[
    "master_key",
    "dashboard_session_secret",
    "database_url",
    "api_key",
    "aws_access_key_id",
    "aws_secret_access_key",
    "authorization",
    "x-api-key",
    "api-key",
    "token",
    "bearer",
    "cookie",
    "set-cookie",
    "proxy-authorization",
];

/// True if a JSON/YAML key (case-insensitive) names a secret field.
pub fn is_secret_field(name: &str) -> bool {
    SECRET_FIELD_NAMES
        .iter()
        .any(|s| name.eq_ignore_ascii_case(s))
}

/// Recursively replace values of secret fields with `"****"`. Null values are
/// preserved so the UI can distinguish "configured" (shows ****) from "unset"
/// (shows empty). Used to scrub the GET /admin/config response.
pub fn mask_secrets_in_place(value: &mut serde_json::Value) {
    const MASK: &str = "****";
    if let Some(obj) = value.as_object_mut() {
        for (k, v) in obj.iter_mut() {
            if is_secret_field(k) {
                if !v.is_null() {
                    *v = serde_json::Value::String(MASK.to_string());
                }
            } else {
                mask_secrets_in_place(v);
            }
        }
    } else if let Some(arr) = value.as_array_mut() {
        for v in arr {
            mask_secrets_in_place(v);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bootstrap_from_env_requires_both_vars_and_applies_serde_defaults() {
        // One test fn on purpose: both parts mutate the same env vars, and
        // tests within a crate run in parallel threads.
        let key = "BOOM_MASTER_KEY";
        let db = "BOOM_DATABASE_URL";

        env::remove_var(key);
        env::remove_var(db);
        let err = bootstrap_from_env().unwrap_err();
        let msg = format!("{}", err);
        assert!(msg.contains("BOOM_MASTER_KEY"), "msg: {}", msg);
        assert!(msg.contains("BOOM_DATABASE_URL"), "msg: {}", msg);

        env::set_var(key, "__YOUR_API_KEY__");
        assert!(bootstrap_from_env().is_err());
        env::remove_var(key);

        env::set_var(
            db,
            "postgres://__YOUR_DB_USER__:__YOUR_DB_PASSWORD__@__YOUR_DB_HOST__/__YOUR_DB_NAME__",
        );
        assert!(bootstrap_from_env().is_err());
        env::remove_var(db);

        env::set_var(key, "__YOUR_API_KEY__");
        env::set_var(
            db,
            "postgres://__YOUR_DB_USER__:__YOUR_DB_PASSWORD__@__YOUR_DB_HOST__/__YOUR_DB_NAME__",
        );
        let cfg = bootstrap_from_env().expect("both vars set");
        assert_eq!(
            cfg.general_settings.master_key.as_deref(),
            Some("__YOUR_API_KEY__")
        );
        assert_eq!(
            cfg.general_settings.database_url.as_deref(),
            Some("postgres://__YOUR_DB_USER__:__YOUR_DB_PASSWORD__@__YOUR_DB_HOST__/__YOUR_DB_NAME__")
        );
        // Field-level `#[serde(default = "...")]` functions must run — this
        // is why bootstrap parses a document instead of Config::default().
        assert_eq!(cfg.router_settings.schedule_policy, "round_robin");
        assert!(cfg.server.port > 0);
        assert!(cfg.model_list.is_empty());

        env::remove_var(key);
        env::remove_var(db);
    }

    #[test]
    fn rollback_settings_and_model_entry_parse() {
        // Omitted rollback section → built-in patterns (GLM / vLLM /
        // Anthropic, empirically verified).
        let cfg: Config = serde_yaml::from_str("server:\n  port: 4000\n").unwrap();
        let pats = &cfg.router_settings.rollback.context.patterns;
        assert!(
            pats.contains(&"code:InputTokenExceeded".to_string()),
            "{:?}",
            pats
        );
        assert!(pats.iter().any(|p| p.contains("maximum context length")));

        // Custom patterns round-trip.
        let cfg: Config = serde_yaml::from_str(
            "server:\n  port: 4000\nrouter_settings:\n  rollback:\n    context:\n      patterns:\n        - \"code:SomeCode\"\n        - \"prompt is too long\"\n",
        )
        .unwrap();
        assert_eq!(
            cfg.router_settings.rollback.context.patterns,
            vec![
                "code:SomeCode".to_string(),
                "prompt is too long".to_string()
            ]
        );
    }

    #[test]
    fn test_mask_secrets_in_place_masks_known_fields() {
        let mut v = serde_json::json!({
            "master_key": "__YOUR_API_KEY__",
            "database_url": "postgres://__YOUR_DB_USER__:__YOUR_DB_PASSWORD__@__YOUR_DB_HOST__/__YOUR_DB_NAME__",
            "model_list": [
                {
                    "litellm_params": {
                        "api_key": "__YOUR_API_KEY__",
                        "model": "demo_model",
                        "headers": {
                            "Authorization": "__YOUR_TOKEN__",
                            "X-Custom": "keep-me"
                        }
                    }
                }
            ],
            "router_settings": {
                "schedule_policy": "round_robin"
            }
        });
        mask_secrets_in_place(&mut v);

        assert_eq!(v["master_key"], "****");
        assert_eq!(v["database_url"], "****");
        assert_eq!(v["model_list"][0]["litellm_params"]["api_key"], "****");
        assert_eq!(
            v["model_list"][0]["litellm_params"]["headers"]["Authorization"],
            "****"
        );
        // Non-secret fields preserved verbatim, including case-insensitive
        // matching for Authorization.
        assert_eq!(v["model_list"][0]["litellm_params"]["model"], "demo_model");
        assert_eq!(
            v["model_list"][0]["litellm_params"]["headers"]["X-Custom"],
            "keep-me"
        );
        assert_eq!(v["router_settings"]["schedule_policy"], "round_robin");
    }

    #[test]
    fn test_mask_secrets_in_place_preserves_null() {
        // Null means "field unset" — UI must distinguish from "configured".
        let mut v = serde_json::json!({
            "master_key": null,
            "api_key": "__YOUR_API_KEY__"
        });
        mask_secrets_in_place(&mut v);
        assert!(v["master_key"].is_null());
        assert_eq!(v["api_key"], "****");
    }

    #[test]
    fn test_explicit_provider_prefix() {
        let params = ProviderParams {
            model: "openai/gpt-4-turbo".to_string(),
            api_key: None,
            api_base: None,
            api_version: None,
            aws_region_name: None,
            aws_access_key_id: None,
            aws_secret_access_key: None,
            rpm: None,
            tpm: None,
            timeout: 120,
            headers: HashMap::new(),
            request_defaults: serde_json::Map::new(),
            temperature: None,
            max_tokens: None,
            max_context_tokens: None,
        };
        let (provider, model) = params.resolve_provider_and_model();
        assert_eq!(provider, "openai");
        assert_eq!(model, "gpt-4-turbo");
    }

    #[test]
    fn test_auto_detect_openai() {
        let params = ProviderParams {
            model: "gpt-4o".to_string(),
            api_key: None,
            api_base: None,
            api_version: None,
            aws_region_name: None,
            aws_access_key_id: None,
            aws_secret_access_key: None,
            rpm: None,
            tpm: None,
            timeout: 120,
            headers: HashMap::new(),
            request_defaults: serde_json::Map::new(),
            temperature: None,
            max_tokens: None,
            max_context_tokens: None,
        };
        let (provider, model) = params.resolve_provider_and_model();
        assert_eq!(provider, "openai");
        assert_eq!(model, "gpt-4o");
    }

    #[test]
    fn test_auto_detect_anthropic() {
        assert_eq!(auto_detect_provider("claude-3-opus"), "anthropic");
    }

    #[test]
    fn test_auto_detect_gemini() {
        assert_eq!(auto_detect_provider("gemini-2.0-flash"), "gemini");
    }

    #[test]
    fn test_validate_request_defaults_provider() {
        let mut config: Config = serde_yaml::from_str(
            "model_list:
              - model_name: test-deployment
                litellm_params:
                  model: vllm/claude-model
                  request_defaults:
                    temperature: 0.2",
        )
        .unwrap();
        assert!(config.validate().is_ok());

        for (model, provider) in [
            ("anthropic/claude-model", "anthropic"),
            ("azure/deployment", "azure"),
            ("gemini/model", "gemini"),
            ("bedrock/model", "bedrock"),
            ("claude-model", "anthropic"),
            ("amazon.model", "bedrock"),
        ] {
            config.model_list[0].litellm_params.model = model.into();
            let error = config.validate().unwrap_err().to_string();
            assert!(error.contains("test-deployment"), "{error}");
            assert!(error.contains("request_defaults"), "{error}");
            assert!(error.contains(&format!("provider: {provider}")), "{error}");
        }

        config.model_list[0].litellm_params.request_defaults.clear();
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_validate_kvc_aware_params() {
        // Defaults (max_blocks=500_000, ttl=1200) pass.
        let mut config: Config = serde_yaml::from_str("{}").unwrap();
        assert!(config.validate().is_ok(), "defaults should be valid");

        // router_ttl_secs: 0 = valid (disables TTL prune); negative / NaN / ±∞ → reject.
        config.router_settings.kvc_aware.router_ttl_secs = 0.0;
        assert!(
            config.validate().is_ok(),
            "router_ttl_secs=0 should be valid (disables TTL)"
        );
        config.router_settings.kvc_aware.router_ttl_secs = -1.0;
        assert!(
            config.validate().is_err(),
            "negative ttl should be rejected"
        );
        config.router_settings.kvc_aware.router_ttl_secs = f64::NAN;
        assert!(config.validate().is_err(), "NaN ttl should be rejected");
        config.router_settings.kvc_aware.router_ttl_secs = f64::INFINITY;
        assert!(
            config.validate().is_err(),
            "infinite ttl should be rejected"
        );
        config.router_settings.kvc_aware.router_ttl_secs = 120.0;

        // max_blocks = 0 → reject (silent 500_000 fallback otherwise).
        config.router_settings.kvc_aware.max_blocks = 0;
        assert!(
            config.validate().is_err(),
            "max_blocks=0 should be rejected"
        );
        config.router_settings.kvc_aware.max_blocks = 500_000;

        // cache-loss penalties: defaults 40 / 300; 0..=MAX valid; > MAX rejected.
        assert_eq!(
            config.router_settings.kvc_aware.idle_cache_penalty_pct,
            DEFAULT_KVC_IDLE_CACHE_PENALTY_PCT
        );
        assert_eq!(
            config.router_settings.kvc_aware.dual_full_base_penalty_pct,
            DEFAULT_KVC_DUAL_FULL_BASE_PENALTY_PCT
        );
        config.router_settings.kvc_aware.idle_cache_penalty_pct = 0;
        config.router_settings.kvc_aware.dual_full_base_penalty_pct = 0;
        assert!(config.validate().is_ok(), "zero penalties should be valid");
        config.router_settings.kvc_aware.idle_cache_penalty_pct = MAX_KVC_CACHE_PENALTY_PCT;
        config.router_settings.kvc_aware.dual_full_base_penalty_pct = MAX_KVC_CACHE_PENALTY_PCT;
        assert!(config.validate().is_ok(), "max penalties should be valid");
        config.router_settings.kvc_aware.idle_cache_penalty_pct = MAX_KVC_CACHE_PENALTY_PCT + 1;
        assert!(
            config.validate().is_err(),
            "idle_cache_penalty_pct above max should be rejected"
        );
        config.router_settings.kvc_aware.idle_cache_penalty_pct =
            DEFAULT_KVC_IDLE_CACHE_PENALTY_PCT;
        config.router_settings.kvc_aware.dual_full_base_penalty_pct = MAX_KVC_CACHE_PENALTY_PCT + 1;
        assert!(
            config.validate().is_err(),
            "dual_full_base_penalty_pct above max should be rejected"
        );
        config.router_settings.kvc_aware.dual_full_base_penalty_pct =
            DEFAULT_KVC_DUAL_FULL_BASE_PENALTY_PCT;
    }

    #[test]
    fn test_window_limit_compact_array_syntax() {
        // Compact array form: [counts, tokens, costs, window_secs]
        let yaml = r#"
plan_settings:
  default_plan: basic
  plans:
    basic:
      window_limits:
        - [1000, null, null, 3600]
        - [null, 5000000, 5.0, 3600]
        - [null, null, 1.0, 60]
    team_plan:
      window_limits:
        - counts: 5000
          tokens: 50000000
          costs: 50.0
          window_secs: 86400
"#;
        let config: Config = serde_yaml::from_str(yaml).unwrap();
        let basic = &config.plan_settings.plans["basic"];
        assert_eq!(basic.window_limits.len(), 3);

        let w0 = &basic.window_limits[0];
        assert_eq!(w0.counts, Some(1000));
        assert_eq!(w0.tokens, None);
        assert_eq!(w0.costs, None);
        assert_eq!(w0.window_secs, 3600);

        let w1 = &basic.window_limits[1];
        assert_eq!(w1.counts, None);
        assert_eq!(w1.tokens, Some(5_000_000));
        assert!(w1.costs.is_some());
        assert_eq!(w1.window_secs, 3600);

        let w2 = &basic.window_limits[2];
        assert_eq!(w2.counts, None);
        assert_eq!(w2.tokens, None);
        assert!(w2.costs.is_some());
        assert_eq!(w2.window_secs, 60);

        // Verbose object form for team plan
        let team_plan = &config.plan_settings.plans["team_plan"];
        assert_eq!(team_plan.window_limits.len(), 1);
        let tw = &team_plan.window_limits[0];
        assert_eq!(tw.counts, Some(5000));
        assert_eq!(tw.tokens, Some(50_000_000));
        assert!(tw.costs.is_some());
        assert_eq!(tw.window_secs, 86400);
    }

    #[test]
    fn test_window_limit_legacy_pair_still_works_via_convenience_shorthand() {
        // The legacy convenience fields rpm_limit / tpm_limit are
        // independent of window_limits — they get merged in
        // boom-limiter::RateLimitPlan::effective_limits. Verify they still
        // parse and store as Option<u64>.
        let yaml = r#"
plan_settings:
  plans:
    legacy:
      rpm_limit: 60
      tpm_limit: 100000
"#;
        let config: Config = serde_yaml::from_str(yaml).unwrap();
        let legacy = &config.plan_settings.plans["legacy"];
        assert_eq!(legacy.rpm_limit, Some(60));
        assert_eq!(legacy.tpm_limit, Some(100_000));
        // No window_limits configured → empty vec.
        assert!(legacy.window_limits.is_empty());
    }

    #[test]
    fn test_general_settings_user_tag_headers() {
        // Explicit list parses through, order preserved.
        let yaml = r#"
general_settings:
  user_tag_headers: ["X-User-Tag", "X-Request-Id"]
"#;
        let config: Config = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(
            config.general_settings.user_tag_headers,
            Some(vec!["X-User-Tag".to_string(), "X-Request-Id".to_string()])
        );

        // Legacy singular key with a plain string → 1-element list.
        let yaml = "general_settings:\n  user_tag_header: \"X-User-Tag\"\n";
        let config: Config = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(
            config.general_settings.user_tag_headers,
            Some(vec!["X-User-Tag".to_string()])
        );

        // Absent → None (feature disabled).
        let config: Config = serde_yaml::from_str("model_list: []").unwrap();
        assert!(config.general_settings.user_tag_headers.is_none());

        // Empty string entry → kept as-is; trim-and-skip happens at the
        // extraction use site.
        let yaml = "general_settings:\n  user_tag_header: \"\"\n";
        let config: Config = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(
            config.general_settings.user_tag_headers,
            Some(vec![String::new()])
        );
    }

    #[test]
    fn test_set_yaml_path_overwrites_existing() {
        let yaml = "server:\n  host: 0.0.0.0\n  port: 4000\n";
        let mut value: serde_yaml::Value = serde_yaml::from_str(yaml).unwrap();
        set_yaml_path(
            &mut value,
            &["server", "port"],
            serde_yaml::Value::Number(serde_yaml::Number::from(8080)),
        )
        .unwrap();
        let port = value
            .get("server")
            .unwrap()
            .get("port")
            .unwrap()
            .as_u64()
            .unwrap();
        assert_eq!(port, 8080);
        // Untouched field preserved.
        let host = value
            .get("server")
            .unwrap()
            .get("host")
            .unwrap()
            .as_str()
            .unwrap();
        assert_eq!(host, "0.0.0.0");
    }

    #[test]
    fn test_set_yaml_path_creates_missing_intermediate() {
        let mut value: serde_yaml::Value = serde_yaml::Value::Mapping(serde_yaml::Mapping::new());
        set_yaml_path(
            &mut value,
            &["router_settings", "schedule_policy"],
            serde_yaml::Value::String("key_affinity".to_string()),
        )
        .unwrap();
        let policy = value
            .get("router_settings")
            .unwrap()
            .get("schedule_policy")
            .unwrap()
            .as_str()
            .unwrap();
        assert_eq!(policy, "key_affinity");
    }

    #[test]
    fn test_strip_renamed_field_aliases_only_when_canonical_present() {
        // 双键并存（点状 patch / 导出合并后的形态）→ 清旧别名键、留 canonical。
        let mut dual: serde_yaml::Value = serde_yaml::from_str(
            "router_settings:\n  routing_strategy: round_robin\n  schedule_policy: kvc_aware\n",
        )
        .unwrap();
        let stripped = strip_renamed_field_aliases(&mut dual);
        assert_eq!(stripped, vec!["router_settings.routing_strategy".to_string()]);
        let rs = dual.get("router_settings").unwrap();
        assert_eq!(rs.get("schedule_policy").unwrap().as_str(), Some("kvc_aware"));
        assert!(rs.get("routing_strategy").is_none());

        // 只有旧别名键（本次没写 canonical）→ 不动：值经 serde alias 仍可
        // 解析，清了反而把用户的策略丢回默认。
        let mut legacy: serde_yaml::Value =
            serde_yaml::from_str("router_settings:\n  routing_strategy: round_robin\n").unwrap();
        assert!(strip_renamed_field_aliases(&mut legacy).is_empty());
        assert!(
            legacy
                .get("router_settings")
                .unwrap()
                .get("routing_strategy")
                .is_some()
        );

        // 无 router_settings 节 / 节不是 mapping → no-op，不 panic。
        let mut bare: serde_yaml::Value = serde_yaml::from_str("server:\n  port: 4000\n").unwrap();
        assert!(strip_renamed_field_aliases(&mut bare).is_empty());
        let mut not_map: serde_yaml::Value =
            serde_yaml::from_str("router_settings: oops\n").unwrap();
        assert!(strip_renamed_field_aliases(&mut not_map).is_empty());

        // 登记表第二个字段 rebalance_threshold ← key_affinity_rebalance_threshold
        // （同类问题漏网回归钉：双键并存 → 清旧留新；仅旧键 → 保留）。
        let mut rebalance: serde_yaml::Value = serde_yaml::from_str(
            "router_settings:\n  key_affinity_rebalance_threshold: 15\n  rebalance_threshold: 35\n",
        )
        .unwrap();
        let stripped = strip_renamed_field_aliases(&mut rebalance);
        assert_eq!(
            stripped,
            vec!["router_settings.key_affinity_rebalance_threshold".to_string()]
        );
        let rs = rebalance.get("router_settings").unwrap();
        assert_eq!(rs.get("rebalance_threshold").unwrap().as_u64(), Some(35));
        assert!(rs.get("key_affinity_rebalance_threshold").is_none());

        let mut legacy_rebalance: serde_yaml::Value = serde_yaml::from_str(
            "router_settings:\n  key_affinity_rebalance_threshold: 15\n",
        )
        .unwrap();
        assert!(strip_renamed_field_aliases(&mut legacy_rebalance).is_empty());
    }

    #[test]
    fn test_dual_key_document_parses_only_after_alias_strip() {
        // 回归钉：双键文档 serde 判 duplicate field（字段名与别名同源），
        // strip 后整份文件可被 Config 正常解析。
        let mut root: serde_yaml::Value = serde_yaml::from_str(
            "server:\n  port: 4000\nrouter_settings:\n  routing_strategy: round_robin\n  schedule_policy: kvc_aware\n",
        )
        .unwrap();
        let err = serde_yaml::from_value::<Config>(root.clone()).unwrap_err();
        assert!(
            err.to_string().contains("duplicate field"),
            "dual-key doc must fail as duplicate field, got: {}",
            err
        );
        strip_renamed_field_aliases(&mut root);
        let cfg: Config = serde_yaml::from_value(root).unwrap();
        assert_eq!(cfg.router_settings.schedule_policy, "kvc_aware");

        // 同款钉 rebalance_threshold：双键文档 strip 后解析出 canonical 值。
        let mut reb: serde_yaml::Value = serde_yaml::from_str(
            "server:\n  port: 4000\nrouter_settings:\n  key_affinity_rebalance_threshold: 15\n  rebalance_threshold: 35\n",
        )
        .unwrap();
        assert!(serde_yaml::from_value::<Config>(reb.clone()).is_err());
        strip_renamed_field_aliases(&mut reb);
        let cfg: Config = serde_yaml::from_value(reb).unwrap();
        assert_eq!(cfg.router_settings.rebalance_threshold, 35);
    }

    #[test]
    fn test_read_raw_yaml_preserves_env_refs() {
        // env var references like ${VAR} must survive the raw read; if they
        // were resolved, dumping the value back would leak real secrets.
        let dir = std::env::temp_dir();
        let path = dir.join("boom_config_test_raw.yaml");
        std::fs::write(
            &path,
            "model_list:\n  - model_name: gpt-4\n    litellm_params:\n      model: openai/gpt-4\n      api_key: ${OPENAI_API_KEY}\n",
        )
        .unwrap();

        let raw = read_raw_yaml(path.to_str().unwrap()).unwrap();
        let api_key = raw
            .get("model_list")
            .unwrap()
            .get(0)
            .unwrap()
            .get("litellm_params")
            .unwrap()
            .get("api_key")
            .unwrap()
            .as_str()
            .unwrap();
        assert_eq!(api_key, "${OPENAI_API_KEY}");

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_write_yaml_atomic_round_trip() {
        let dir = std::env::temp_dir();
        let path = dir.join("boom_config_test_atomic.yaml");
        let mut value: serde_yaml::Value = serde_yaml::Value::Mapping(serde_yaml::Mapping::new());
        set_yaml_path(
            &mut value,
            &["server", "host"],
            serde_yaml::Value::String("127.0.0.1".to_string()),
        )
        .unwrap();
        write_yaml_atomic(path.to_str().unwrap(), &value).unwrap();

        // File should exist with expected content; no .tmp leftover.
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains("127.0.0.1"));
        assert!(!std::path::Path::exists(
            path.with_extension("yaml.tmp").as_ref()
        ));

        let _ = std::fs::remove_file(&path);
    }
}

// ── OTel Traces ──────────────────────────────────────────────────────────────

/// Top-level OTel traces configuration. Lives here (typed) rather than as a
/// `serde_json::Value` pass-through (like `prompt_log`) because the trace
/// config carries new gateway-owned fields (`capture_body`, `max_body_bytes`,
/// `propagate_only`, `report_filter`) — these are boom-config's responsibility,
/// and the field manifest (CLAUDE.md §9) should enforce coverage.
///
/// `otlp` reuses `boom_core::OtlpConfig` (the leaf-crate single source of
/// truth, shared with boom-promptlog's `PromptLogConfig.otlp`).
///
/// The four-combination matrix (prompt_log × trace on/off) is enforced by the
/// independence of this struct from `PromptLogConfig` — both channels read
/// their own switch and consult the body Arc independently.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
pub struct TraceConfig {
    /// Master switch for the trace channel. When false, no spans are created,
    /// nothing is enqueued to the OTLP traces exporter, and the slow ring is
    /// not populated. `propagate_only` controls whether traceparent headers
    /// are still forwarded.
    #[serde(default)]
    pub enabled: bool,
    /// OTLP exporter configuration. Same shape as `prompt_log.otlp` (they
    /// share `boom_core::OtlpConfig`) — but the trace exporter targets
    /// `/v1/traces`, the log exporter targets `/v1/logs`. Independent batch
    /// queue + state machine: one channel hanging does not affect the other.
    #[serde(default)]
    pub otlp: boom_core::OtlpConfig,
    /// When true, span attributes include `boom-gateway.llm_request` and
    /// `boom-gateway.llm_response` (body, shared Arc with prompt log entries
    /// when both channels are on — zero-copy). When false, only metadata
    /// attributes (request.id, time_in_queue, user.id) are set.
    #[serde(default = "default_trace_capture_body")]
    pub capture_body: bool,
    /// When true, `gen_ai.tool.definitions` also carries each tool's
    /// description and parameters. Default false — names and types only.
    #[serde(default)]
    pub capture_tool_details: bool,
    /// Body truncation threshold (bytes). Bodies larger than this are
    /// truncated to the threshold and a `boom-gateway.body_truncated=true`
    /// attribute is set. Default 16 KiB — large enough for typical prompts,
    /// small enough to keep span payloads reasonable.
    #[serde(default = "default_trace_max_body_bytes")]
    pub max_body_bytes: usize,
    /// When true, the gateway still propagates inbound `traceparent` /
    /// `tracestate` to the upstream LLM call even when `enabled=false`. This
    /// is the W3C proxy-node minimum obligation — the gateway forwards
    /// trace context without producing any spans itself. Default true.
    #[serde(default = "default_trace_propagate_only")]
    pub propagate_only: bool,
    /// When true and the request carries no valid `traceparent`, export the
    /// gateway-created synthetic root span instead of dropping it. Default
    /// false keeps the pre-existing behavior; `enabled` still gates all
    /// tracing, and `otlp.enabled` still gates actual export.
    #[serde(default)]
    pub export_without_traceparent: bool,
    /// Filter that decides which inbound requests get a span. A request must
    /// match the filter (any tracestate key OR trace_id regex) to be traced.
    /// Lets ops trace a subset (e.g. only `opencode_user_id` traffic) without
    /// paying for full-fidelity tracing on every request.
    #[serde(default)]
    pub report_filter: TraceFilterConfig,
    /// Prometheus pull channel (issue #49). When enabled (and the trace
    /// master switch is on), the gateway serves `GET /metrics` with the
    /// semantic-convention metrics. Effective switch:
    /// `trace.enabled && trace.metrics.enabled`.
    #[serde(default)]
    pub metrics: MetricsConfig,
}

/// Configuration for the `/metrics` Prometheus endpoint. Kept deliberately
/// minimal — bucket boundaries and the exposition path are compile-time
/// constants, not knobs.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Default)]
pub struct MetricsConfig {
    /// Serve `GET /metrics` (no auth — same trust boundary as `/health`;
    /// labels are low-cardinality and carry no keys/user ids). Default
    /// false.
    #[serde(default)]
    pub enabled: bool,
}

fn default_trace_capture_body() -> bool {
    true
}

fn default_trace_max_body_bytes() -> usize {
    16 * 1024
}

fn default_trace_propagate_only() -> bool {
    true
}

impl Default for TraceConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            otlp: boom_core::OtlpConfig::default(),
            capture_body: default_trace_capture_body(),
            capture_tool_details: false,
            max_body_bytes: default_trace_max_body_bytes(),
            propagate_only: default_trace_propagate_only(),
            export_without_traceparent: false,
            report_filter: TraceFilterConfig::default(),
            metrics: MetricsConfig::default(),
        }
    }
}

/// Filter for which inbound requests get a span. Matches if EITHER the
/// tracestate carries any of `tracestate_keys` OR the trace_id matches
/// `trace_id_regex` (regex search). Both empty ⇒ trace every request.
///
/// This is intentionally config-driven (not hardcoded to opencode) so the
/// same gateway can be re-point at different upstream agents by editing YAML
/// rather than rebuilding.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Default)]
pub struct TraceFilterConfig {
    /// tracestate keys whose presence triggers tracing. Example:
    /// `["opencode_user_id"]` — any request whose tracestate carries this key
    /// is traced. Multiple keys OR-match (any one present triggers).
    #[serde(default)]
    pub tracestate_keys: Vec<String>,
    /// Optional regex applied to the W3C trace_id (32-char lowercase hex).
    /// When set, a match triggers tracing (in addition to tracestate_keys).
    /// Use a leading anchor (`^`) for prefix matching.
    #[serde(default)]
    pub trace_id_regex: Option<String>,
}

#[cfg(test)]
mod trace_config_tests {
    use super::*;

    #[test]
    fn trace_config_defaults_to_disabled_but_propagating() {
        let cfg = TraceConfig::default();
        assert!(!cfg.enabled);
        assert!(cfg.propagate_only, "propagate_only defaults true");
        assert!(cfg.capture_body, "capture_body defaults true");
        assert_eq!(cfg.max_body_bytes, 16 * 1024);
        assert!(cfg.report_filter.tracestate_keys.is_empty());
        assert!(cfg.report_filter.trace_id_regex.is_none());
    }

    #[test]
    fn trace_config_parses_from_yaml() {
        let yaml = r#"
enabled: true
otlp:
  enabled: true
  endpoint: http://example.internal:4318
capture_body: false
max_body_bytes: 4096
propagate_only: false
report_filter:
  tracestate_keys: [opencode_user_id]
  trace_id_regex: "^abc"
"#;
        let cfg: TraceConfig = serde_yaml::from_str(yaml).unwrap();
        assert!(cfg.enabled);
        assert!(!cfg.propagate_only);
        assert!(!cfg.capture_body);
        assert_eq!(cfg.max_body_bytes, 4096);
        assert_eq!(
            cfg.report_filter.tracestate_keys,
            vec!["opencode_user_id".to_string()]
        );
        assert_eq!(cfg.report_filter.trace_id_regex.as_deref(), Some("^abc"));
        assert!(!cfg.metrics.enabled);
    }

    #[test]
    fn trace_config_parses_metrics_section() {
        let yaml = "enabled: true\nmetrics:\n  enabled: true\n";
        let cfg: TraceConfig = serde_yaml::from_str(yaml).unwrap();
        assert!(cfg.metrics.enabled);
    }

    #[test]
    fn trace_config_parses_export_without_traceparent() {
        let cfg: Config =
            serde_yaml::from_str("trace:\n  export_without_traceparent: true\n").unwrap();
        assert!(cfg.trace.expect("trace section").export_without_traceparent);

        let cfg: TraceConfig = serde_yaml::from_str("enabled: true\n").unwrap();
        assert!(!cfg.export_without_traceparent, "defaults false");
    }

    #[test]
    fn trace_config_parses_capture_tool_details() {
        let cfg: Config = serde_yaml::from_str("trace:\n  capture_tool_details: true\n").unwrap();
        assert!(cfg.trace.expect("trace section").capture_tool_details);

        let cfg: Config = serde_yaml::from_str("trace:\n  enabled: true\n").unwrap();
        assert!(!cfg.trace.expect("trace section").capture_tool_details);
    }

    #[test]
    fn trace_config_omitting_all_fields_uses_defaults() {
        let yaml = "enabled: true\n";
        let cfg: TraceConfig = serde_yaml::from_str(yaml).unwrap();
        assert!(cfg.enabled);
        assert!(cfg.propagate_only);
        assert!(cfg.capture_body);
        assert_eq!(cfg.max_body_bytes, 16 * 1024);
    }
}

#[cfg(test)]
mod write_yaml_tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    /// `write_yaml_atomic` writes a YAML value to a non-existent file. This is
    /// the first-write path (file is created with O_CREAT).
    #[test]
    fn write_yaml_atomic_creates_new_file() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        let path_str = path.to_str().unwrap();

        let value = serde_yaml::Value::Mapping({
            let mut m = serde_yaml::Mapping::new();
            m.insert("hello".into(), "world".into());
            m
        });

        write_yaml_atomic(path_str, &value).expect("write should succeed");

        let written = fs::read_to_string(&path).unwrap();
        assert!(written.contains("hello: world"));
        // No tmp file should ever be created in the direct-overwrite strategy
        assert!(!dir.path().join("config.yaml.tmp").exists());
    }

    /// Overwrite path: when the target already exists with longer content,
    /// `write_yaml_atomic` must replace it via truncate (not append, not leave
    /// stale tail). This is the critical O_TRUNC assertion — config.yaml can
    /// shrink when a deployment is deleted, and without truncate the old tail
    /// would corrupt the new content.
    #[test]
    fn write_yaml_atomic_overwrites_existing_shorter() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        fs::write(&path, "old: this-is-much-longer-than-the-new-value\n").unwrap();

        let value = serde_yaml::Value::Mapping({
            let mut m = serde_yaml::Mapping::new();
            m.insert("new".into(), "short".into());
            m
        });

        write_yaml_atomic(path.to_str().unwrap(), &value).expect("write should succeed");

        let written = fs::read_to_string(&path).unwrap();
        assert!(written.contains("new: short"));
        // Stale tail from the longer old content must NOT remain
        assert!(!written.contains("this-is-much-longer"));
        assert_eq!(written.trim_end(), "new: short");
    }

    /// Truncate is the core guarantee of the direct-overwrite strategy. Old
    /// content of 100 bytes, new content of 10 bytes — the file must end up
    /// exactly 10 bytes, not 100 (stale tail) or 110 (append).
    #[test]
    fn write_yaml_atomic_truncates_when_new_content_shorter() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        fs::write(&path, "x".repeat(100)).unwrap();

        let value = serde_yaml::Value::String("y".repeat(10));

        write_yaml_atomic(path.to_str().unwrap(), &value).expect("write should succeed");

        let written = fs::read_to_string(&path).unwrap();
        assert_eq!(
            written.len(),
            10 + 1,
            "must truncate to new length (+ newline)"
        );
        assert!(written.chars().all(|c| c == 'y' || c == '\n'));
    }

    /// Overwrite in place does not leave a `.tmp` artifact behind. This is
    /// the explicit guarantee that distinguishes the new strategy from the
    /// old tmp+rename: there is no tmp file at any point in the write path.
    #[test]
    fn write_yaml_atomic_never_creates_tmp_file() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.yaml");

        let value = serde_yaml::Value::Mapping({
            let mut m = serde_yaml::Mapping::new();
            m.insert("k".into(), "v".into());
            m
        });

        // First write (file doesn't exist)
        write_yaml_atomic(path.to_str().unwrap(), &value).unwrap();
        assert!(!dir.path().join("config.yaml.tmp").exists());

        // Second write (file exists, overwrite path)
        write_yaml_atomic(path.to_str().unwrap(), &value).unwrap();
        assert!(!dir.path().join("config.yaml.tmp").exists());
    }

    /// `write_yaml_atomic` returns `ConfigError` (not panic) when the parent
    /// directory doesn't exist — caller (persist_config_in_place) relies on
    /// this to surface a warning instead of crashing.
    #[test]
    fn write_yaml_atomic_errors_when_parent_dir_missing() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("nonexistent-dir").join("config.yaml");

        let value = serde_yaml::Value::Mapping(serde_yaml::Mapping::new());

        let result = write_yaml_atomic(path.to_str().unwrap(), &value);
        match result {
            Err(GatewayError::ConfigError(_)) => {}
            other => panic!("expected ConfigError, got {:?}", other),
        }
    }

    /// Serialization failure surfaces as ConfigError, not panic. Hard to
    /// trigger with serde_yaml directly (it serializes most things), but the
    /// contract must hold: any error in the write path becomes a ConfigError
    /// so callers can surface it as a warning.
    #[test]
    fn write_yaml_atomic_handles_existing_file_with_create_flag() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        // Pre-existing content
        fs::write(&path, "previous: content\n").unwrap();

        let value = serde_yaml::Value::Mapping({
            let mut m = serde_yaml::Mapping::new();
            m.insert("after".into(), "overwrite".into());
            m
        });

        write_yaml_atomic(path.to_str().unwrap(), &value).expect("overwrite should succeed");

        let written = fs::read_to_string(&path).unwrap();
        assert!(written.contains("after: overwrite"));
        assert!(!written.contains("previous"));
    }
}

// ── Client Blocklist ─────────────────────────────────────────────────────────

/// Top-level `client_blocklist` section: declarative rules that reject
/// requests from specific agent clients. Matched after authentication (audit
/// rows carry key attribution) and before model access checks.
///
/// Field addressing inside `MatchCondition::field`:
/// - `header.<name>` — request header, case-insensitive name lookup
/// - `body.<json_pointer>` — request-body field, e.g. `body.model`,
///   `body.system`, `body.messages.0.content`, `body.tools`; extracted value
///   is stringified (strings verbatim, everything else JSON-encoded)
/// - `body` — the whole request body serialized as text
///
/// This is an ops lever, not a security boundary: headers and prompts are
/// client-controlled and can be forged. The strong boundary remains key
/// blocking / model permissions.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
pub struct ClientBlocklistConfig {
    /// Master switch. When false, all rules are skipped on the hot path.
    #[serde(default = "default_blocklist_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub rules: Vec<BlockRule>,
}

fn default_blocklist_enabled() -> bool {
    true
}

impl Default for ClientBlocklistConfig {
    fn default() -> Self {
        Self {
            enabled: default_blocklist_enabled(),
            rules: Vec::new(),
        }
    }
}

/// One named blocking rule. Conditions inside a rule are ANDed; the first
/// matching enabled rule wins and its action is applied.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
pub struct BlockRule {
    /// Unique rule name (primary key in `boom_client_block_rule`).
    pub name: String,
    #[serde(default = "default_rule_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub conditions: Vec<MatchCondition>,
    pub action: BlockAction,
}

fn default_rule_enabled() -> bool {
    true
}

/// A single match condition against a request field.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
pub struct MatchCondition {
    /// Field selector — see `ClientBlocklistConfig` docs for the syntax.
    pub field: String,
    pub op: BlockOp,
    /// Expected value. Ignored for `exists`.
    #[serde(default)]
    pub value: String,
}

#[derive(Debug, Deserialize, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum BlockOp {
    Eq,
    Contains,
    Regex,
    Prefix,
    Exists,
}

/// What to answer when a rule matches.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
pub struct BlockAction {
    /// HTTP status for the rejection. Default 403.
    #[serde(default = "default_block_status")]
    pub status: Option<u16>,
    /// Human-readable rejection reason returned in the error body.
    pub message: String,
    /// Error `code` in the OpenAI-style error body. Default "client_blocked".
    #[serde(default = "default_block_code")]
    pub code: Option<String>,
}

fn default_block_status() -> Option<u16> {
    Some(403)
}

fn default_block_code() -> Option<String> {
    Some("client_blocked".to_string())
}

impl BlockAction {
    pub fn effective_status(&self) -> u16 {
        self.status.unwrap_or(403)
    }

    pub fn effective_code(&self) -> &str {
        self.code.as_deref().unwrap_or("client_blocked")
    }
}

#[cfg(test)]
mod client_blocklist_tests {
    use super::*;

    #[test]
    fn parses_full_section() {
        let yaml = r#"
client_blocklist:
  enabled: true
  rules:
    - name: block-cursor
      enabled: true
      conditions:
        - { field: header.user-agent, op: contains, value: "cursor" }
        - { field: body.model, op: eq, value: "gpt-4o" }
      action:
        status: 403
        message: "blocked"
        code: cursor_banned
"#;
        let cfg: Config = serde_yaml::from_str(yaml).unwrap();
        let bl = cfg.client_blocklist.expect("section present");
        assert!(bl.enabled);
        assert_eq!(bl.rules.len(), 1);
        let rule = &bl.rules[0];
        assert_eq!(rule.name, "block-cursor");
        assert_eq!(rule.conditions.len(), 2);
        assert_eq!(rule.conditions[0].field, "header.user-agent");
        assert_eq!(rule.conditions[0].op, BlockOp::Contains);
        assert_eq!(rule.action.effective_code(), "cursor_banned");
        assert_eq!(rule.action.effective_status(), 403);
    }

    #[test]
    fn absent_section_is_none_and_defaults_apply() {
        let cfg: Config = serde_yaml::from_str("model_list: []\n").unwrap();
        assert!(cfg.client_blocklist.is_none());

        let yaml = r#"
client_blocklist:
  rules:
    - name: minimal
      conditions:
        - { field: body, op: exists }
      action: { message: "no" }
"#;
        let cfg: Config = serde_yaml::from_str(yaml).unwrap();
        let bl = cfg.client_blocklist.unwrap();
        // enabled / rule enabled default to true; action defaults kick in.
        assert!(bl.enabled);
        assert!(bl.rules[0].enabled);
        assert_eq!(bl.rules[0].action.effective_status(), 403);
        assert_eq!(bl.rules[0].action.effective_code(), "client_blocked");
        assert_eq!(bl.rules[0].conditions[0].op, BlockOp::Exists);
    }

    #[test]
    fn unknown_op_fails_to_parse() {
        let yaml = r#"
client_blocklist:
  rules:
    - name: bad
      conditions:
        - { field: body, op: wildcard, value: x }
      action: { message: "no" }
"#;
        assert!(serde_yaml::from_str::<Config>(yaml).is_err());
    }

    #[test]
    fn quota_sync_defaults_and_clamp() {
        // Absent section → default interval 60s.
        let cfg: Config = serde_yaml::from_str("server: {}\n").unwrap();
        assert_eq!(cfg.quota_sync.effective_interval_secs(), 60);
        // In-band value passes through; out-of-band values clamp to the
        // 30–600s boundaries (never a hot loop, never silently disabled).
        let cfg: Config = serde_yaml::from_str("quota_sync: { interval_secs: 45 }\n").unwrap();
        assert_eq!(cfg.quota_sync.effective_interval_secs(), 45);
        let cfg: Config = serde_yaml::from_str("quota_sync: { interval_secs: 1 }\n").unwrap();
        assert_eq!(cfg.quota_sync.effective_interval_secs(), 30);
        let cfg: Config = serde_yaml::from_str("quota_sync: { interval_secs: 99999 }\n").unwrap();
        assert_eq!(cfg.quota_sync.effective_interval_secs(), 600);
    }
}

#[cfg(test)]
mod responses_ws_settings_tests {
    use super::*;

    #[test]
    fn responses_ws_defaults_to_disabled_with_design_limits() {
        // Absent section ≡ disabled endpoint, design-doc limit values —
        // merging the transport never flips production traffic over
        // unannounced.
        let gs = GeneralSettings::default();
        let cfg = gs.responses_ws.clone().unwrap_or_default();
        assert!(!cfg.enabled, "rollout switch defaults off");
        assert_eq!(cfg.max_outstanding_requests, 64);
        assert_eq!(cfg.max_outstanding_bytes, 12 * 1024 * 1024);
        assert_eq!(cfg.max_session_lanes, 128);
        assert_eq!(cfg.max_stream_event_bytes, 256 * 1024);
        assert_eq!(cfg.outbound_buffer, 64);
        assert_eq!(cfg.send_timeout_ms, 10_000);
        assert_eq!(cfg.max_connections_per_key, 4);
    }

    #[test]
    fn responses_ws_partial_section_fills_defaults() {
        // Only the switch is set — the rest stays at the design values so a
        // minimal YAML enablement is not a footgun of zero-limits.
        let yaml = "responses_ws:\n  enabled: true\n";
        let gs: GeneralSettings = serde_yaml::from_str(yaml).unwrap();
        let cfg = gs.responses_ws.expect("section parsed");
        assert!(cfg.enabled);
        assert_eq!(cfg.max_outstanding_requests, 64);
        assert_eq!(cfg.send_timeout_ms, 10_000);
        assert_eq!(cfg.max_connections_per_key, 4);
    }

    #[test]
    fn responses_ws_full_section_parses() {
        let yaml = "\
responses_ws:
  enabled: true
  max_outstanding_requests: 16
  max_outstanding_bytes: 1048576
  max_session_lanes: 8
  max_stream_event_bytes: 65536
  outbound_buffer: 32
  send_timeout_ms: 5000
  max_connections_per_key: 2
";
        let gs: GeneralSettings = serde_yaml::from_str(yaml).unwrap();
        let cfg = gs.responses_ws.expect("section parsed");
        assert!(cfg.enabled);
        assert_eq!(cfg.max_outstanding_requests, 16);
        assert_eq!(cfg.max_outstanding_bytes, 1_048_576);
        assert_eq!(cfg.max_session_lanes, 8);
        assert_eq!(cfg.max_stream_event_bytes, 65_536);
        assert_eq!(cfg.outbound_buffer, 32);
        assert_eq!(cfg.send_timeout_ms, 5_000);
        assert_eq!(cfg.max_connections_per_key, 2);
    }
}

#[cfg(test)]
mod merge_yaml_path_tests {
    use super::*;

    fn yaml(src: &str) -> serde_yaml::Value {
        serde_yaml::from_str(src).expect("valid yaml")
    }

    #[test]
    fn preserves_unexposed_siblings_and_nested_fields_across_sections() {
        let mut root = yaml(
            r#"
server:
  host: 0.0.0.0
  port: 4000
  workers: 4
  instance_id: gw-node-a
general_settings:
  responses_store:
    enabled: true
    ttl_secs: 2592000
    max_history_items: 1000
    force_persist: true
prompt_log:
  enabled: false
  dir: /data/prompt_logs
  segment:
    max_segment_mb: 512
    max_segment_age_secs: 86400
    block_bytes: 10485760
  jsonl_export:
    enabled: true
    dir: os.environ/BOOM_TEST_MERGE_EXPORT_DIR
    max_file_mb: 128
    max_files: 9
    max_file_age_secs: 900
  otlp:
    enabled: false
    environment: prod
trace:
  enabled: false
  capture_tool_details: true
  otlp:
    enabled: false
    environment: prod
router_settings:
  schedule_policy: round_robin
  model_group_alias:
    gpt-4: gpt-4o
  rollback:
    context:
      patterns:
        - code:CustomOverflow
"#,
        );

        // Partial section updates omit unexposed fields across all 5 cards.
        merge_yaml_path(
            &mut root,
            &["server"],
            yaml("host: 127.0.0.1\nport: 4100\nworkers: 8\n"),
        )
        .unwrap();
        merge_yaml_path(
            &mut root,
            &["general_settings", "responses_store"],
            yaml("enabled: true\nttl_secs: 3600\nmax_history_items: 200\n"),
        )
        .unwrap();
        merge_yaml_path(
            &mut root,
            &["prompt_log"],
            yaml("enabled: true\nsegment:\n  max_segment_mb: 256\notlp:\n  enabled: true\n"),
        )
        .unwrap();
        merge_yaml_path(&mut root, &["trace"], yaml("enabled: true\n")).unwrap();
        merge_yaml_path(
            &mut root,
            &["router_settings"],
            yaml("flow_control_queue_timeout_secs: 300\n"),
        )
        .unwrap();

        assert_eq!(root["server"]["port"].as_u64(), Some(4100));
        assert_eq!(root["server"]["instance_id"].as_str(), Some("gw-node-a"));
        assert_eq!(
            root["general_settings"]["responses_store"]["force_persist"].as_bool(),
            Some(true)
        );
        assert_eq!(
            root["prompt_log"]["segment"]["max_segment_mb"].as_u64(),
            Some(256)
        );
        assert_eq!(
            root["prompt_log"]["segment"]["block_bytes"].as_u64(),
            Some(10_485_760)
        );
        assert_eq!(
            root["prompt_log"]["jsonl_export"]["dir"].as_str(),
            Some("os.environ/BOOM_TEST_MERGE_EXPORT_DIR")
        );
        assert_eq!(
            root["prompt_log"]["otlp"]["environment"].as_str(),
            Some("prod")
        );
        assert_eq!(root["trace"]["capture_tool_details"].as_bool(), Some(true));
        assert_eq!(root["trace"]["otlp"]["environment"].as_str(), Some("prod"));
        assert_eq!(
            root["router_settings"]["rollback"]["context"]["patterns"][0].as_str(),
            Some("code:CustomOverflow")
        );
        assert_eq!(
            root["router_settings"]["model_group_alias"]["gpt-4"].as_str(),
            Some("gpt-4o")
        );

        // Partial sub-section update on jsonl_export flips only `enabled`
        // without dropping `dir` or rotation caps.
        merge_yaml_path(
            &mut root,
            &["prompt_log"],
            yaml("jsonl_export:\n  enabled: false\n"),
        )
        .unwrap();
        assert_eq!(
            root["prompt_log"]["jsonl_export"]["enabled"].as_bool(),
            Some(false)
        );
        assert_eq!(
            root["prompt_log"]["jsonl_export"]["dir"].as_str(),
            Some("os.environ/BOOM_TEST_MERGE_EXPORT_DIR")
        );
        assert_eq!(
            root["prompt_log"]["jsonl_export"]["max_files"].as_u64(),
            Some(9)
        );
    }

    #[test]
    fn preserves_env_references_when_resolved_value_echoed_back() {
        let var_a = "BOOM_MERGE_ENV_REF_A";
        let var_b = "BOOM_MERGE_ENV_REF_B";
        env::set_var(var_a, "/mnt/logs/node1");
        env::set_var(var_b, "http://collector.internal:4318");

        let mut root = yaml(
            r#"
prompt_log:
  dir: os.environ/BOOM_MERGE_ENV_REF_A
  otlp:
    endpoint: ${BOOM_MERGE_ENV_REF_B}
"#,
        );

        // Echoing back the runtime-resolved values keeps both env references.
        merge_yaml_path(
            &mut root,
            &["prompt_log"],
            yaml("dir: /mnt/logs/node1\notlp:\n  endpoint: http://collector.internal:4318\n"),
        )
        .unwrap();
        assert_eq!(
            root["prompt_log"]["dir"].as_str(),
            Some("os.environ/BOOM_MERGE_ENV_REF_A")
        );
        assert_eq!(
            root["prompt_log"]["otlp"]["endpoint"].as_str(),
            Some("${BOOM_MERGE_ENV_REF_B}")
        );

        // Explicitly changing to a new value updates it.
        merge_yaml_path(
            &mut root,
            &["prompt_log", "dir"],
            serde_yaml::Value::String("/mnt/logs/override".to_owned()),
        )
        .unwrap();
        assert_eq!(
            root["prompt_log"]["dir"].as_str(),
            Some("/mnt/logs/override")
        );

        env::remove_var(var_a);
        env::remove_var(var_b);
    }

    #[test]
    fn replaces_freeform_headers_map_while_preserving_masked_secrets() {
        let mut root = yaml(
            r#"
prompt_log:
  otlp:
    headers:
      Authorization: ${OTEL_SECRET_HEADER}
      X-Api-Key: real-key-value
      X-Legacy: drop-me
"#,
        );

        // UI echoes "****" for masked secret keys, drops X-Legacy, adds X-Team.
        merge_yaml_path(
            &mut root,
            &["prompt_log", "otlp", "headers"],
            yaml("Authorization: \"****\"\nX-Api-Key: \"****\"\nX-Team: core\n"),
        )
        .unwrap();

        let headers = root["prompt_log"]["otlp"]["headers"]
            .as_mapping()
            .expect("headers mapping");
        assert_eq!(
            headers
                .get(serde_yaml::Value::String("Authorization".into()))
                .and_then(|v| v.as_str()),
            Some("${OTEL_SECRET_HEADER}")
        );
        assert_eq!(
            headers
                .get(serde_yaml::Value::String("X-Api-Key".into()))
                .and_then(|v| v.as_str()),
            Some("real-key-value")
        );
        assert_eq!(
            headers
                .get(serde_yaml::Value::String("X-Team".into()))
                .and_then(|v| v.as_str()),
            Some("core")
        );
        assert!(!headers.contains_key(serde_yaml::Value::String("X-Legacy".into())));

        // Rotating a secret to a non-mask value updates it; removing a secret
        // key from the map deletes it.
        merge_yaml_path(
            &mut root,
            &["prompt_log", "otlp", "headers"],
            yaml("Authorization: Bearer rotated-secret\nX-Team: core\n"),
        )
        .unwrap();
        let headers = root["prompt_log"]["otlp"]["headers"].as_mapping().unwrap();
        assert_eq!(
            headers
                .get(serde_yaml::Value::String("Authorization".into()))
                .and_then(|v| v.as_str()),
            Some("Bearer rotated-secret")
        );
        assert!(!headers.contains_key(serde_yaml::Value::String("X-Api-Key".into())));
    }

    #[test]
    fn serialize_and_validate_rejects_invalid_semantics() {
        let mut root = yaml("server:\n  port: 4000\n");
        merge_yaml_path(
            &mut root,
            &["router_settings", "kvc_aware", "max_blocks"],
            serde_yaml::Value::Number(0.into()),
        )
        .unwrap();
        let err = serialize_and_validate_raw_yaml(&root)
            .unwrap_err()
            .to_string();
        assert!(err.contains("max_blocks"), "{err}");
    }
}
/// YAML compatibility: `rollback_targets` accepts both a single string and
/// a list of strings per model — a single value is wrapped into a Vec.
/// ```yaml
/// rollback_targets:
///   model-a: model-b                  # single (legacy)
///   model-b: [model-c, model-d]      # list
/// ```
fn deserialize_rollback_targets<'de, D>(
    deserializer: D,
) -> Result<std::collections::BTreeMap<String, Vec<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error;
    let value = serde_json::Value::deserialize(deserializer)?;
    let mut result = std::collections::BTreeMap::new();
    if let serde_json::Value::Object(map) = value {
        for (k, v) in map {
            let targets = match v {
                serde_json::Value::String(s) => vec![s],
                serde_json::Value::Array(arr) => {
                    // Strict: a non-string entry is an authoring mistake —
                    // reject instead of silently dropping it (a dropped
                    // entry turns a typo'd target into "no target").
                    let mut list = Vec::with_capacity(arr.len());
                    for item in arr {
                        match item.as_str() {
                            Some(s) => list.push(s.to_string()),
                            None => {
                                return Err(D::Error::custom(format!(
                                    "rollback_targets[{k}]: array entries must all be strings"
                                )))
                            }
                        }
                    }
                    list
                }
                _ => {
                    return Err(D::Error::custom(format!(
                        "rollback_targets[{k}]: expected string or array"
                    )))
                }
            };
            result.insert(k, targets);
        }
    }
    Ok(result)
}
