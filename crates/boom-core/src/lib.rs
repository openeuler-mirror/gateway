pub mod alert;
pub mod anthropic;
pub mod context_error;
pub mod config_view;
pub mod debug_store;
pub mod error;
pub mod instance_telemetry;
pub mod key_format;
pub mod kv_event;
pub mod normalize;
pub mod otlp_config;
pub mod provider;
pub mod request_defaults;
pub mod responses;
pub mod stressmon;
pub mod trace;
pub mod types;

pub use alert::{Alert, AlertApi, AlertKind, AlertNotifier, AlertSnapshot, AlertStatus};
pub use config_view::ConfigViewApi;
pub use debug_store::{DebugErrorEntry, DebugErrorStore};
pub use error::GatewayError;
pub use key_format::is_valid_prefix;
pub use kv_event::{KvIndexBackend, KvIndexStatsSnapshot, KvModelIndexStats};
pub use instance_telemetry::{InstanceTelemetry, InflightStat, RateSeries, RateTelemetry};
pub use otlp_config::OtlpConfig;
pub use types::{is_hard_blocked_header, InflightScope, UserTags};
pub use provider::{
    Authenticator, DeploymentQueueInfo, KeyAliasLookup, Provider, QueueSlotSnapshot,
};
pub use stressmon::{StressHistorySample, StressmonApi, StressmonSample, StressmonSnapshot};
pub use trace::{
    ExporterStatusSnapshot, ProbeResult, RequestSpan, SpanStatus, TraceApi, TraceSnapshot,
};

/// Diagnostic counter for audit-log drops (channel full or batch INSERT
/// failures). Implemented by boom-main's LogWriter; consumed by the dashboard
/// debug page. Narrow trait so dashboard doesn't depend on LogWriter's
/// concrete type.
pub trait LogDroppedCounter: Send + Sync + 'static {
    /// Total logs dropped since process start.
    fn dropped_count(&self) -> u64;
}

/// Gateway release version, derived from the workspace package version
/// (Cargo.toml `version.workspace = true`) — single source of truth, no
/// hand-maintained copy to drift. Frontend prepends "v" for display, so
/// keep this bare (no "v" prefix).
pub const BOOM_VERSION: &str = env!("CARGO_PKG_VERSION");
