//! OTLP exporter configuration — shared between boom-promptlog (logs) and
//! boom-trace (traces) so the two channels share one config type. Lives
//! here in boom-core (rather than boom-config) because it's a runtime
//! shape carried inside `PromptLogConfig` / `TraceConfig`, not a top-level
//! YAML section, and both leaf crates already depend on boom-core.
//!
//! Default values are picked to match `boom_promptlog`'s historical
//! defaults so existing YAML configs keep working.

use serde::{Deserialize, Serialize};

/// OTLP/HTTP exporter config. Used as `prompt_log.otlp` and `trace.otlp`.
/// Endpoint is OTLP/HTTP base (e.g. `http://example.internal:4318`); the
/// exporter appends `/v1/logs` or `/v1/traces` itself.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct OtlpConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub endpoint: String,
    #[serde(default = "default_service_name")]
    pub service_name: String,
    /// Defaults to the gateway's CARGO_PKG_VERSION when None.
    #[serde(default)]
    pub service_version: Option<String>,
    /// Optional deployment environment recorded as `deployment.environment.name`.
    #[serde(default)]
    pub environment: Option<String>,
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
    #[serde(default = "default_batch_size")]
    pub batch_size: usize,
    #[serde(default = "default_flush_interval_secs")]
    pub flush_interval_secs: u64,
    /// Per-attribute byte budget. Bodies that exceed this get truncated and
    /// the record's `dropped_attributes_count` is incremented.
    #[serde(default = "default_max_attribute_bytes")]
    pub max_attribute_bytes: usize,
    /// Extra HTTP headers to attach to OTLP POSTs (e.g. SaaS backend auth).
    #[serde(default)]
    pub headers: std::collections::HashMap<String, String>,
    /// In-memory queue cap. When full, oldest entries are dropped with a
    /// `tracing::warn!` — the gateway must never block on OTLP.
    #[serde(default = "default_max_queue_size")]
    pub max_queue_size: usize,
    /// In-memory queue byte budget. Bodies make span size unbounded, so a
    /// count cap alone can't bound memory — when queued bytes exceed this,
    /// oldest entries are dropped (same policy as `max_queue_size`).
    #[serde(default = "default_max_queue_bytes")]
    pub max_queue_bytes: usize,
    /// Uncompressed protobuf limit for multi-item requests (`0` = unlimited).
    /// A larger single item is attempted once and dropped on HTTP 413.
    /// Prevents oversized batches from triggering HTTP 413 Payload Too Large on
    /// collectors/proxies with 4 MiB default body limits.
    #[serde(default = "default_max_batch_bytes")]
    pub max_batch_bytes: usize,
    /// HTTP Content-Encoding compression for OTLP push bodies (`"gzip"` or
    /// `"none"`). Defaults to `"gzip"`.
    #[serde(default = "default_compression")]
    pub compression: String,
}

impl OtlpConfig {
    /// Whether HTTP gzip compression is enabled for non-empty OTLP payloads.
    pub fn gzip_enabled(&self) -> bool {
        self.compression.trim().eq_ignore_ascii_case("gzip")
    }
}

impl Default for OtlpConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            endpoint: String::new(),
            service_name: default_service_name(),
            service_version: None,
            environment: None,
            timeout_secs: default_timeout_secs(),
            batch_size: default_batch_size(),
            flush_interval_secs: default_flush_interval_secs(),
            max_attribute_bytes: default_max_attribute_bytes(),
            headers: std::collections::HashMap::new(),
            max_queue_size: default_max_queue_size(),
            max_queue_bytes: default_max_queue_bytes(),
            max_batch_bytes: default_max_batch_bytes(),
            compression: default_compression(),
        }
    }
}

fn default_service_name() -> String {
    "boom-gateway".to_string()
}

fn default_timeout_secs() -> u64 {
    10
}

fn default_batch_size() -> usize {
    512
}

fn default_flush_interval_secs() -> u64 {
    5
}

fn default_max_attribute_bytes() -> usize {
    4096
}

fn default_max_queue_size() -> usize {
    10000
}

fn default_max_queue_bytes() -> usize {
    64 * 1024 * 1024
}

fn default_max_batch_bytes() -> usize {
    4 * 1024 * 1024
}

fn default_compression() -> String {
    "gzip".to_string()
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn environment_deserializes_optional_value() {
        let configured: OtlpConfig = serde_yaml::from_str("environment: prod").unwrap();
        assert_eq!(configured.environment.as_deref(), Some("prod"));

        let empty: OtlpConfig = serde_yaml::from_str("environment: \"\"").unwrap();
        assert_eq!(empty.environment.as_deref(), Some(""));

        let missing = OtlpConfig::default();
        assert_eq!(missing.environment, None);
    }

    #[test]
    fn batch_bytes_and_compression_defaults_and_overrides() {
        let def: OtlpConfig = serde_yaml::from_str("enabled: true").unwrap();
        assert_eq!(def.max_batch_bytes, 4 * 1024 * 1024);
        assert_eq!(def.compression, "gzip");
        assert!(def.gzip_enabled());

        let custom: OtlpConfig =
            serde_yaml::from_str("max_batch_bytes: 1048576\ncompression: none").unwrap();
        assert_eq!(custom.max_batch_bytes, 1_048_576);
        assert!(!custom.gzip_enabled());
    }
}