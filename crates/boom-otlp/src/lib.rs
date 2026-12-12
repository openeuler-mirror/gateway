//! boom-otlp — the OTLP/HTTP export mechanism leaf.
//!
//! One crate owns the wire-and-state machinery that the logs channel
//! (boom-promptlog) and the traces channel (boom-trace) share:
//!
//! - **HTTP transport**: POST `{endpoint}/v1/{logs|traces}` with
//!   `application/x-protobuf`, per-request timeout, and the configured
//!   extra headers on every push. Retryable failures (network errors,
//!   timeout, 429/502/503/504) back off at 2s→4s (× jitter,
//!   Retry-After honored). 400 is terminal, 413 splits the batch, and
//!   auth/routing errors fail
//!   fast to Offline instead of holding the batch through retries.
//! - **Result-oriented Online/Offline state machine**: three failed
//!   attempts drive the transport Offline; a successful probe (empty
//!   export request) drives it back Online. All state is atomic —
//!   `is_offline()` is a lock-free hot-path read.
//! - **Hot-swappable config**: the `OtlpConfig` lives in an `ArcSwap`
//!   inside the transport. Endpoint / headers / timeout / batch knobs
//!   change on the next send or probe — no exporter rebuild, no task
//!   restart, no queued-data loss on reload.
//! - **Uniform `Resource`**: service.name / service.version /
//!   service.instance.id (+ optional deployment.environment.name) for
//!   both channels, built from the live config.
//!
//! This crate is mechanism only (boom-state pattern): it knows nothing
//! about prompt log entries or request spans — the signal crates own
//! conversion and decide *what* and *when* to push. Loss accounting is
//! caller-side (`record_dropped`), surfaced here via `status_snapshot`.
//!
//! The dashboard consumes the status through boom-core's
//! `ExporterStatusSnapshot` / `ProbeResult` (re-exported below), so
//! boom-dashboard never depends on this crate.

use std::io::Write as _;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use bytes::Bytes;
use flate2::write::GzEncoder;
use flate2::Compression;
use opentelemetry_proto::tonic::collector::logs::v1::{ExportLogsServiceRequest, ExportLogsServiceResponse};
use opentelemetry_proto::tonic::collector::trace::v1::{ExportTraceServiceRequest, ExportTraceServiceResponse};
use opentelemetry_proto::tonic::common::v1::{
    any_value::Value as OtlpAnyValue, AnyValue, InstrumentationScope, KeyValue as OtlpKeyValue,
};
use opentelemetry_proto::tonic::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
use opentelemetry_proto::tonic::resource::v1::Resource;
use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, ScopeSpans, Span as OtlpSpan};
use prost::Message as ProstMessage;

use boom_core::trace::{ExporterStatusSnapshot, ProbeResult};
use boom_core::OtlpConfig;

/// Outcome of an OTLP HTTP push.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendError {
    /// Endpoint unreachable or returned a service/configuration error; transport
    /// has transitioned to Offline.
    Unavailable,
    /// An ordered prefix has been accepted or permanently rejected.
    /// Retry only the suffix beginning at this item index.
    Partial { processed: usize },
    /// Invalid data (HTTP 400). Retrying the same batch cannot repair it.
    InvalidData,
    /// Endpoint returned HTTP 413 Payload Too Large. Transport remains Online
    /// so the batch helper can binary-split the batch or drop a single
    /// oversized poison item.
    PayloadTooLarge,
}

impl SendError {
    pub fn processed(self) -> usize {
        match self {
            Self::Partial { processed } => processed,
            _ => 0,
        }
    }
}

/// Exact protobuf wire size of a single OTLP `LogRecord`, used by callers to
/// enforce `OtlpConfig::max_batch_bytes` before encoding a full batch.
pub fn log_record_encoded_len(record: &LogRecord) -> usize {
    record.encoded_len()
}

fn gzip_compress(raw: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
    encoder.write_all(raw)?;
    encoder.finish()
}

const STATUS_ONLINE: u8 = 0;
const STATUS_OFFLINE: u8 = 1;

/// Send attempts before the transport goes Offline. Retryable failures
/// between attempts back off at RETRY_BASE_SECS × 2^n — the ~6s span
/// (2s + 4s, before per-request timeouts) rides out the sub-6s blips
/// that would otherwise flappy-trigger Offline (and the alert).
const MAX_SEND_ATTEMPTS: u32 = 3;

/// First backoff between retryable send attempts; doubles each retry.
const RETRY_BASE_SECS: u64 = 2;

/// Upper clamp for a server-provided Retry-After (seconds) so a bogus
/// value can't park the exporter for minutes.
const RETRY_AFTER_MAX_SECS: u64 = 30;

/// Whether a failed response is worth retrying. Follows the OTel
/// collector exporterhelper set: rate limiting and gateway-style upstream
/// failures are transient; other codes (auth, routing, payload) fail
/// identically on every retry, so they go straight to Offline.
fn is_retryable_status(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 429 | 502 | 503 | 504)
}

/// Parse a Retry-After header (delta-seconds form only), clamped to
/// [1, RETRY_AFTER_MAX_SECS].
fn parse_retry_after(value: Option<&str>) -> Option<u64> {
    let secs = value?.trim().parse::<u64>().ok()?;
    Some(secs.clamp(1, RETRY_AFTER_MAX_SECS))
}

/// Backoff before the next attempt: the server's Retry-After when
/// present, else RETRY_BASE_SECS × 2^failed_attempt scaled by a
/// 0.5–1.0 jitter so multi-instance retry storms de-synchronize.
fn backoff_secs(failed_attempt: u32, retry_after: Option<u64>) -> u64 {
    if let Some(secs) = retry_after {
        return secs;
    }
    let base = RETRY_BASE_SECS << failed_attempt;
    let jitter = 0.5 + nanos_fract() * 0.5;
    (((base as f64) * jitter).max(1.0)).ceil() as u64
}

fn nanos_fract() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| f64::from(d.subsec_nanos()) / 1e9)
        .unwrap_or(0.5)
}

/// Which OTLP signal this transport pushes. A transport is bound to one
/// signal at construction — the two channels never share a transport
/// (their state machines age independently).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalPath {
    Logs,
    Traces,
}

impl SignalPath {
    fn url_segment(&self) -> &'static str {
        match self {
            SignalPath::Logs => "logs",
            SignalPath::Traces => "traces",
        }
    }

    /// An empty export request for this signal — the probe body. A real
    /// collector answers 200 for an empty batch, which is what separates
    /// "collector up and speaking OTLP" from "network unreachable".
    fn empty_request(&self) -> Vec<u8> {
        match self {
            SignalPath::Logs => ExportLogsServiceRequest { resource_logs: Vec::new() }.encode_to_vec(),
            SignalPath::Traces => {
                ExportTraceServiceRequest { resource_spans: Vec::new() }.encode_to_vec()
            }
        }
    }
}

/// Shared HTTP transport with an Online/Offline state machine and a
/// hot-swappable config. Always held as `Arc`; the signal crates keep one
/// per channel for the process lifetime.
///
/// Loss semantics are the caller's: this type never drops data (it only
/// sends what it's handed), but it doesn't buffer either — callers decide
/// what happens between a failed send and the next attempt. The traces
/// channel re-queues; the logs channel re-reads from its segment store.
pub struct OtlpTransport {
    /// Built once with no global timeout — the per-request timeout comes
    /// from the live config, so a timeout change hot-applies without a
    /// client rebuild (connection pool survives reloads).
    client: reqwest::Client,
    config: Arc<ArcSwap<OtlpConfig>>,
    signal: SignalPath,
    status: AtomicU8,
    consecutive_probe_failures: AtomicU64,
    /// Unix epoch secs of the last failure (flush or probe). 0 = never.
    last_failure_ts: AtomicU64,
    /// Unix epoch secs of the last Offline → Online recovery. 0 = never.
    last_recovery_ts: AtomicU64,
    total_offline_episodes: AtomicU64,
    /// Records deliberately discarded by the caller (queue eviction on the
    /// traces channel, retention-outran-export on the logs channel).
    dropped_count: AtomicU64,
}

impl OtlpTransport {
    /// Build a transport. Fails only if the HTTP client cannot initialize
    /// (TLS backend issue) — callers log-and-degrade, never panic.
    pub fn new(config: OtlpConfig, signal: SignalPath) -> Result<Arc<Self>, String> {
        let client = reqwest::Client::builder()
            .build()
            .map_err(|e| format!("build OTLP http client: {e}"))?;
        Ok(Arc::new(Self {
            client,
            config: Arc::new(ArcSwap::from_pointee(config)),
            signal,
            status: AtomicU8::new(STATUS_ONLINE),
            consecutive_probe_failures: AtomicU64::new(0),
            last_failure_ts: AtomicU64::new(0),
            last_recovery_ts: AtomicU64::new(0),
            total_offline_episodes: AtomicU64::new(0),
            dropped_count: AtomicU64::new(0),
        }))
    }

    /// Hot-swap the config. Takes effect at the next send / probe /
    /// status snapshot — no task restart, no data loss.
    pub fn update_config(&self, config: OtlpConfig) {
        self.config.store(Arc::new(config));
    }

    pub fn config(&self) -> OtlpConfig {
        self.config.load().as_ref().clone()
    }

    /// The OTLP `Resource` for this gateway — service.name / version /
    /// instance.id plus the optional deployment environment. Both channels
    /// emit the same identity, so backend JOINs and per-instance
    /// attribution work uniformly.
    pub fn resource(&self) -> Resource {
        let cfg = self.config.load();
        let service_version = cfg
            .service_version
            .clone()
            .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());
        let mut attributes = vec![
            kv_string("service.name", &cfg.service_name),
            kv_string("service.version", &service_version),
            kv_string("service.instance.id", &service_instance_id()),
        ];
        if let Some(environment) = cfg
            .environment
            .as_deref()
            .map(str::trim)
            .filter(|environment| !environment.is_empty())
        {
            attributes.push(kv_string("deployment.environment.name", environment));
        }
        Resource {
            attributes,
            ..Default::default()
        }
    }

    /// `true` while the transport is in Offline status. Lock-free atomic
    /// read — safe on any hot path.
    pub fn is_offline(&self) -> bool {
        self.status.load(Ordering::Relaxed) == STATUS_OFFLINE
    }

    /// Account records the caller discarded. Surfaced via
    /// `status_snapshot` so the dashboard can distinguish "pushing fine"
    /// from "pushing, but shedding".
    pub fn record_dropped(&self, n: u64) {
        if n > 0 {
            self.dropped_count.fetch_add(n, Ordering::Relaxed);
        }
    }

    /// Read-only runtime state. Cheap (atomic loads only) — the dashboard
    /// polls this every 5s.
    pub fn status_snapshot(&self) -> ExporterStatusSnapshot {
        let endpoint = self.config.load().endpoint.clone();
        ExporterStatusSnapshot {
            status: if self.is_offline() { "offline".into() } else { "online".into() },
            endpoint,
            last_failure_ts: read_atomic_opt(&self.last_failure_ts),
            last_recovery_ts: read_atomic_opt(&self.last_recovery_ts),
            consecutive_probe_failures: self.consecutive_probe_failures.load(Ordering::Relaxed),
            total_offline_episodes: self.total_offline_episodes.load(Ordering::Relaxed),
            total_dropped_during_offline: 0,
            dropped_count: self.dropped_count.load(Ordering::Relaxed),
        }
    }

    /// Push one batch of converted log records wrapped in `ResourceLogs`.
    /// On HTTP 413 Payload Too Large, splits the batch in half (or drops a
    /// single oversized poison record and bumps `dropped_count`) without
    /// driving the transport Offline.
    pub async fn send_logs(&self, resource_logs: Vec<ResourceLogs>) -> Result<(), SendError> {
        self.send_items_with_413_split(&resource_logs, |chunk| {
            ExportLogsServiceRequest {
                resource_logs: chunk.to_vec(),
            }
            .encode_to_vec()
        })
        .await
    }

    /// Push one batch of OTLP `LogRecord`s packed into a single merged
    /// `ResourceLogs` / `ScopeLogs` envelope (eliminating per-record
    /// `Resource` duplication), with automatic 413 binary-splitting and
    /// single-item poison drop.
    pub async fn send_log_records(
        &self,
        scope_name: &str,
        scope_version: &str,
        records: Vec<LogRecord>,
    ) -> Result<(), SendError> {
        let resource = self.resource();
        let scope = InstrumentationScope {
            name: scope_name.to_string(),
            version: scope_version.to_string(),
            ..Default::default()
        };
        self.send_items_with_413_split(&records, |chunk| {
            ExportLogsServiceRequest {
                resource_logs: vec![ResourceLogs {
                    resource: Some(resource.clone()),
                    scope_logs: vec![ScopeLogs {
                        scope: Some(scope.clone()),
                        log_records: chunk.to_vec(),
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
            }
            .encode_to_vec()
        })
        .await
    }

    /// Push one batch of converted spans wrapped in `ResourceSpans`.
    /// Same 413 split / single-item poison drop contract as [`Self::send_logs`].
    pub async fn send_traces(&self, resource_spans: Vec<ResourceSpans>) -> Result<(), SendError> {
        self.send_items_with_413_split(&resource_spans, |chunk| {
            ExportTraceServiceRequest {
                resource_spans: chunk.to_vec(),
            }
            .encode_to_vec()
        })
        .await
    }

    /// Push one batch of OTLP `Span`s packed into a single merged
    /// `ResourceSpans` / `ScopeSpans` envelope (eliminating per-span
    /// `Resource` duplication), with automatic 413 binary-splitting and
    /// single-item poison drop.
    pub async fn send_trace_spans(
        &self,
        scope_name: &str,
        scope_version: &str,
        spans: Vec<OtlpSpan>,
    ) -> Result<(), SendError> {
        let resource = self.resource();
        let scope = InstrumentationScope {
            name: scope_name.to_string(),
            version: scope_version.to_string(),
            ..Default::default()
        };
        self.send_items_with_413_split(&spans, |chunk| {
            ExportTraceServiceRequest {
                resource_spans: vec![ResourceSpans {
                    resource: Some(resource.clone()),
                    scope_spans: vec![ScopeSpans {
                        scope: Some(scope.clone()),
                        spans: chunk.to_vec(),
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
            }
            .encode_to_vec()
        })
        .await
    }

    /// Iterative order-preserving 413 binary splitter shared by both signals.
    /// When a collector rejects a batch with HTTP 413, splits the slice in
    /// half and sends left then right without marking the transport Offline.
    /// If a single item still triggers 413, drops only that poison item,
    /// accounts it via [`Self::record_dropped`], and continues so the queue
    /// or disk cursor never deadlocks.
    async fn send_items_with_413_split<T, F>(
        &self,
        items: &[T],
        encode_chunk: F,
    ) -> Result<(), SendError>
    where
        F: Fn(&[T]) -> Vec<u8>,
    {
        if items.is_empty() {
            return Ok(());
        }
        let mut pending: Vec<&[T]> = vec![items];
        let limit = self.config.load().max_batch_bytes;
        let mut processed = 0;
        while let Some(chunk) = pending.pop() {
            let encoded = encode_chunk(chunk);
            let encoded_len = encoded.len();
            // The queue estimates exclude protobuf envelopes. Check the actual
            // uncompressed request before sending. An indivisible item gets
            // one chance at the receiver even when larger than the batch target.
            if limit > 0 && encoded_len > limit && chunk.len() > 1 {
                let (left, right) = chunk.split_at(chunk.len() / 2);
                pending.push(right);
                pending.push(left);
                continue;
            }
            match self.send_body(Bytes::from(encoded)).await {
                Ok(()) => {}
                Err(SendError::InvalidData) => {
                    self.record_dropped(chunk.len() as u64);
                    tracing::warn!(items = chunk.len(), signal = self.signal.url_segment(),
                        "OTLP HTTP 400: discarding rejected data without replay");
                }
                Err(SendError::PayloadTooLarge) => {
                    if chunk.len() > 1 {
                        let mid = chunk.len() / 2;
                        let (left, right) = chunk.split_at(mid);
                        tracing::warn!(
                            signal = self.signal.url_segment(),
                            batch_items = chunk.len(),
                            payload_bytes = encoded_len,
                            left_items = left.len(),
                            right_items = right.len(),
                            "OTLP 413 Payload Too Large — splitting batch in half"
                        );
                        // LIFO stack: push right first so left is sent first.
                        pending.push(right);
                        pending.push(left);
                        continue;
                    } else {
                        tracing::warn!(
                            signal = self.signal.url_segment(),
                            payload_bytes = encoded_len,
                            "OTLP 413 Payload Too Large on single item — dropping oversized poison record"
                        );
                        self.record_dropped(1);
                    }
                }
                Err(err) if processed == 0 => return Err(err),
                Err(_) => return Err(SendError::Partial { processed }),
            }
            processed += chunk.len();
        }
        Ok(())
    }

    /// Probe with the transport's own client and the live config: an empty
    /// export request, single attempt. Success transitions Offline →
    /// Online; failure records a probe failure but never drives Online →
    /// Offline (only send failures do that).
    ///
    /// This is both the periodic-tick probe and the dashboard's manual
    /// "Probe now" action.
    pub async fn probe(&self) -> ProbeResult {
        match self.probe_once().await {
            Ok(latency_ms) => {
                self.transition_to_online();
                ProbeResult::Ok { latency_ms }
            }
            Err(e) => {
                self.record_probe_failure();
                ProbeResult::Fail { error: e }
            }
        }
    }

    async fn probe_once(&self) -> Result<u64, String> {
        let (url, timeout, headers, _gzip) = self.request_params();
        let mut builder = self
            .client
            .post(&url)
            .header("Content-Type", "application/x-protobuf")
            .timeout(timeout)
            .body(self.signal.empty_request());
        for (k, v) in &headers {
            builder = builder.header(k, v);
        }
        let started = std::time::Instant::now();
        match builder.send().await {
            Ok(resp) if resp.status().is_success() => Ok(started.elapsed().as_millis() as u64),
            Ok(resp) => Err(format!("HTTP {}", resp.status())),
            Err(e) => Err(format!("{e}")),
        }
    }

    /// Endpoint URL, per-request timeout and extra headers off the LIVE
    /// config — a reload that changes any of them applies to the very
    /// next push, and the headers ride on real pushes (not just probes).
    fn request_params(&self) -> (String, Duration, Vec<(String, String)>, bool) {
        let cfg = self.config.load();
        let url = format!(
            "{}/v1/{}",
            cfg.endpoint.trim_end_matches('/'),
            self.signal.url_segment()
        );
        let timeout = Duration::from_secs(cfg.timeout_secs.max(1));
        let headers = cfg
            .headers
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        (url, timeout, headers, cfg.gzip_enabled())
    }

    // HTTP 200 can contain a partial-success acknowledgement. It does not
    // identify the rejected records. Replaying it would duplicate accepted data.
    async fn account_response(&self, mut response: reqwest::Response) {
        const MAX_ACK_BYTES: usize = 64 * 1024;
        let mut body = Vec::new();
        loop {
            match response.chunk().await {
                Ok(Some(chunk)) if body.len() + chunk.len() <= MAX_ACK_BYTES => {
                    body.extend_from_slice(&chunk);
                }
                Ok(None) => break,
                _ => {
                    tracing::warn!(signal = self.signal.url_segment(), "Unreadable or oversized OTLP acknowledgement");
                    return;
                }
            }
        }
        if body.is_empty() {
            return;
        }
        let partial = match self.signal {
            SignalPath::Logs => ExportLogsServiceResponse::decode(body.as_slice())
                .map(|r| r.partial_success.map(|p| (p.rejected_log_records, p.error_message))),
            SignalPath::Traces => ExportTraceServiceResponse::decode(body.as_slice())
                .map(|r| r.partial_success.map(|p| (p.rejected_spans, p.error_message))),
        };
        match partial {
            Ok(Some((rejected, reason))) => {
                self.record_dropped(rejected.max(0) as u64);
                // A collector can echo arbitrary prompt text in error_message.
                tracing::warn!(signal = self.signal.url_segment(), rejected,
                    has_message = !reason.is_empty(), "OTLP partial success");
            }
            Err(err) => tracing::warn!(signal = self.signal.url_segment(), %err, "Invalid OTLP acknowledgement"),
            Ok(None) => {}
        }
    }

    async fn send_body(&self, body: Bytes) -> Result<(), SendError> {
        let (url, timeout, headers, gzip) = self.request_params();
        let (wire_body, compressed) = if gzip && !body.is_empty() {
            match gzip_compress(&body) {
                Ok(gz) => (Bytes::from(gz), true),
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        signal = self.signal.url_segment(),
                        "OTLP gzip compression failed; falling back to uncompressed body"
                    );
                    (body, false)
                }
            }
        } else {
            (body, false)
        };
        let mut attempt = 0u32;
        loop {
            let mut builder = self
                .client
                .post(&url)
                .header("Content-Type", "application/x-protobuf")
                .timeout(timeout)
                .body(wire_body.clone());
            if compressed {
                builder = builder.header("Content-Encoding", "gzip");
            }
            for (k, v) in &headers {
                builder = builder.header(k, v);
            }
            let retry_after = match builder.send().await {
                Ok(resp) if resp.status().is_success() => {
                    self.account_response(resp).await;
                    return Ok(());
                }
                Ok(resp) if resp.status() == reqwest::StatusCode::BAD_REQUEST => {
                    return Err(SendError::InvalidData);
                }
                Ok(resp) => {
                    let status = resp.status();
                    if status == reqwest::StatusCode::PAYLOAD_TOO_LARGE {
                        tracing::warn!(
                            status = %status,
                            signal = self.signal.url_segment(),
                            wire_bytes = wire_body.len(),
                            compressed,
                            "OTLP push rejected with 413 Payload Too Large"
                        );
                        return Err(SendError::PayloadTooLarge);
                    }
                    let retry_after = parse_retry_after(
                        resp.headers()
                            .get(reqwest::header::RETRY_AFTER)
                            .and_then(|v| v.to_str().ok()),
                    );
                    tracing::warn!(
                        attempt = attempt + 1,
                        status = %status,
                        signal = self.signal.url_segment(),
                        "OTLP push returned non-success status"
                    );
                    if !is_retryable_status(status) {
                        self.transition_to_offline();
                        return Err(SendError::Unavailable);
                    }
                    retry_after
                }
                Err(e) => {
                    tracing::warn!(
                        attempt = attempt + 1,
                        error = %e,
                        signal = self.signal.url_segment(),
                        "OTLP push failed"
                    );
                    None
                }
            };
            attempt += 1;
            if attempt >= MAX_SEND_ATTEMPTS {
                self.transition_to_offline();
                return Err(SendError::Unavailable);
            }
            tokio::time::sleep(Duration::from_secs(backoff_secs(attempt - 1, retry_after))).await;
        }
    }

    fn transition_to_offline(&self) {
        let prev = self.status.swap(STATUS_OFFLINE, Ordering::Relaxed);
        self.last_failure_ts.store(now_epoch_secs(), Ordering::Relaxed);
        if prev == STATUS_ONLINE {
            self.total_offline_episodes.fetch_add(1, Ordering::Relaxed);
        }
        tracing::warn!(
            endpoint = %self.config.load().endpoint,
            episodes = self.total_offline_episodes.load(Ordering::Relaxed),
            "OTLP offline — sends suspended until a probe succeeds"
        );
    }

    fn transition_to_online(&self) {
        let prev = self.status.swap(STATUS_ONLINE, Ordering::Relaxed);
        if prev == STATUS_OFFLINE {
            self.last_recovery_ts.store(now_epoch_secs(), Ordering::Relaxed);
            self.consecutive_probe_failures.store(0, Ordering::Relaxed);
            tracing::info!(
                endpoint = %self.config.load().endpoint,
                "OTLP recovered — resuming push"
            );
        }
    }

    fn record_probe_failure(&self) {
        self.consecutive_probe_failures
            .fetch_add(1, Ordering::Relaxed);
        self.last_failure_ts.store(now_epoch_secs(), Ordering::Relaxed);
    }
}

/// Standalone one-shot probe of a NOT-yet-saved endpoint (the dashboard
/// "Test" button): builds its own client, sends an empty export request
/// for the signal, single attempt, returns round-trip latency in ms.
/// Doesn't touch any transport's state machine.
pub async fn ping_endpoint(config: &OtlpConfig, signal: SignalPath) -> Result<u64, String> {
    if config.endpoint.trim().is_empty() {
        return Err("endpoint not configured".to_string());
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(config.timeout_secs.max(1)))
        .build()
        .map_err(|e| format!("build client: {e}"))?;
    let url = format!(
        "{}/v1/{}",
        config.endpoint.trim_end_matches('/'),
        signal.url_segment()
    );
    let mut builder = client
        .post(&url)
        .header("Content-Type", "application/x-protobuf")
        .body(signal.empty_request());
    for (k, v) in &config.headers {
        builder = builder.header(k, v);
    }
    let started = std::time::Instant::now();
    match builder.send().await {
        Ok(resp) if resp.status().is_success() => Ok(started.elapsed().as_millis() as u64),
        Ok(resp) => Err(format!("HTTP {}", resp.status())),
        Err(e) => Err(format!("{e}")),
    }
}

/// Stable per-process instance identity emitted as
/// `service.instance.id`. HOSTNAME is set in most container runtimes;
/// /etc/hostname covers bare Linux; the pid suffix guarantees uniqueness
/// even when both are absent.
pub fn service_instance_id() -> String {
    let host = std::env::var("HOSTNAME")
        .ok()
        .filter(|h| !h.is_empty())
        .or_else(|| {
            std::fs::read_to_string("/etc/hostname")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "unknown".to_string());
    format!("{host}-{}", std::process::id())
}

/// Serialize a JSON value to a string bounded at `cap` bytes (0 =
/// unlimited). Work is O(cap), not O(document): a multi-MB captured body
/// never materializes as a full string only to be truncated afterwards.
/// The result is cut on a UTF-8 boundary when the cap fires; the returned
/// flag says whether truncation happened (callers surface it as
/// `dropped_attributes_count`).
pub fn bounded_json_string(value: &serde_json::Value, cap: usize) -> (String, bool) {
    if cap == 0 {
        return (serde_json::to_string(value).unwrap_or_default(), false);
    }
    let mut writer = CappedWriter::new(cap);
    match serde_json::to_writer(&mut writer, value) {
        Ok(()) => (writer.finish(), false),
        // Writer refused more bytes past the cap — serde_json surfaces it
        // as an error; what was written so far is the truncated payload.
        Err(_) => (writer.finish(), true),
    }
}

/// io::Write sink that accepts at most `cap` bytes, then errors to make
/// serde_json abort — shared with the truncation-at-boundary finish.
struct CappedWriter {
    buf: Vec<u8>,
    cap: usize,
}

impl CappedWriter {
    fn new(cap: usize) -> Self {
        Self {
            buf: Vec::with_capacity(cap.min(64 * 1024)),
            cap,
        }
    }

    fn finish(mut self) -> String {
        // Cut back to a char boundary — the cap can land mid-UTF-8.
        while !self.buf.is_empty() && std::str::from_utf8(&self.buf).is_err() {
            self.buf.pop();
        }
        String::from_utf8(self.buf).unwrap_or_default()
    }
}

impl std::io::Write for CappedWriter {
    fn write(&mut self, chunk: &[u8]) -> std::io::Result<usize> {
        let room = self.cap - self.buf.len();
        if room == 0 {
            return Err(std::io::Error::other("cap reached"));
        }
        let take = chunk.len().min(room);
        self.buf.extend_from_slice(&chunk[..take]);
        if self.buf.len() == self.cap {
            return Err(std::io::Error::other("cap reached"));
        }
        Ok(take)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn kv_string(key: &str, value: &str) -> OtlpKeyValue {
    OtlpKeyValue {
        key: key.to_string(),
        value: Some(AnyValue {
            value: Some(OtlpAnyValue::StringValue(value.to_string())),
        }),
        ..Default::default()
    }
}

fn read_atomic_opt(a: &AtomicU64) -> Option<u64> {
    let v = a.load(Ordering::Relaxed);
    if v == 0 { None } else { Some(v) }
}

fn now_epoch_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_instance_id_is_stable_within_process() {
        assert_eq!(service_instance_id(), service_instance_id());
        assert!(service_instance_id().contains('-'));
    }

    #[test]
    fn bounded_json_string_caps_without_full_serialization() {
        let big = serde_json::json!({"data": "x".repeat(10 * 1024 * 1024)});
        let (s, truncated) = bounded_json_string(&big, 1024);
        assert!(truncated);
        assert!(s.len() <= 1024);
        assert!(s.starts_with("{\"data\":"));

        let small = serde_json::json!({"a": 1});
        let (s, truncated) = bounded_json_string(&small, 4096);
        assert!(!truncated);
        assert_eq!(s, "{\"a\":1}");
        // cap 0 = unlimited
        let (s, truncated) = bounded_json_string(&small, 0);
        assert!(!truncated);
        assert_eq!(s, "{\"a\":1}");
    }

    #[test]
    fn config_hot_swap_visible_to_snapshot_and_params() {
        let t = OtlpTransport::new(
            OtlpConfig {
                endpoint: "http://first".into(),
                ..Default::default()
            },
            SignalPath::Logs,
        )
        .unwrap();
        assert_eq!(t.status_snapshot().endpoint, "http://first");
        assert_eq!(t.request_params().0, "http://first/v1/logs");

        t.update_config(OtlpConfig {
            endpoint: "http://second".into(),
            ..Default::default()
        });
        assert_eq!(t.status_snapshot().endpoint, "http://second");
        assert_eq!(t.request_params().0, "http://second/v1/logs");
    }

    #[test]
    fn resource_carries_uniform_identity() {
        let t = OtlpTransport::new(
            OtlpConfig {
                service_name: "boom-gateway".into(),
                environment: Some(" prod ".into()),
                ..Default::default()
            },
            SignalPath::Traces,
        )
        .unwrap();
        let r = t.resource();
        let get = |k: &str| {
            r.attributes
                .iter()
                .find(|a| a.key == k)
                .and_then(|a| a.value.as_ref())
                .and_then(|v| v.value.as_ref())
                .map(|v| match v {
                    OtlpAnyValue::StringValue(s) => s.clone(),
                    _ => String::new(),
                })
        };
        assert_eq!(get("service.name").as_deref(), Some("boom-gateway"));
        assert_eq!(
            get("deployment.environment.name").as_deref(),
            Some("prod"),
            "environment must be trimmed"
        );
        assert!(get("service.instance.id").unwrap().contains('-'));
    }

    #[test]
    fn empty_requests_encode_per_signal() {
        // Empty export requests encode to zero bytes (protobuf omits empty
        // repeated fields) — still a valid body collectors answer 200, and
        // what the old per-crate senders emitted too.
        let logs = SignalPath::Logs.empty_request();
        let traces = SignalPath::Traces.empty_request();
        ExportLogsServiceRequest::decode(logs.as_ref()).unwrap();
        ExportTraceServiceRequest::decode(traces.as_ref()).unwrap();
    }

    #[test]
    fn retryable_status_follows_exporterhelper_set() {
        use reqwest::StatusCode;
        for retryable in [
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::BAD_GATEWAY,
            StatusCode::SERVICE_UNAVAILABLE,
            StatusCode::GATEWAY_TIMEOUT,
        ] {
            assert!(is_retryable_status(retryable), "{retryable} must retry");
        }
        for fatal in [200u16, 400, 401, 403, 404, 413, 500] {
            let code = StatusCode::from_u16(fatal).unwrap();
            assert!(!is_retryable_status(code), "{code} must fail fast");
        }
    }

    #[test]
    fn retry_after_parses_and_clamps() {
        assert_eq!(parse_retry_after(None), None);
        assert_eq!(parse_retry_after(Some("garbage")), None);
        assert_eq!(parse_retry_after(Some(" 3 ")), Some(3));
        // 0 and negatives-ish clamp up to 1; absurd values clamp down.
        assert_eq!(parse_retry_after(Some("0")), Some(1));
        assert_eq!(parse_retry_after(Some("9999")), Some(RETRY_AFTER_MAX_SECS));
    }

    #[test]
    fn backoff_doubles_with_jitter_and_honors_retry_after() {
        // Jitter factor [0.5, 1.0) on base 2/4 must stay inside [1,2]/[2,4].
        for _ in 0..128 {
            let first = backoff_secs(0, None);
            assert!((1..=2).contains(&first), "first backoff {first} outside [1,2]");
            let second = backoff_secs(1, None);
            assert!((2..=4).contains(&second), "second backoff {second} outside [2,4]");
        }
        // Server-provided Retry-After overrides the doubling entirely.
        assert_eq!(backoff_secs(0, Some(7)), 7);
        assert_eq!(backoff_secs(1, Some(7)), 7);
    }

    async fn read_http_request(
        sock: &mut tokio::net::TcpStream,
    ) -> Option<(String, Vec<u8>)> {
        use tokio::io::AsyncReadExt;
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let header_end = loop {
            let n = sock.read(&mut tmp).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
        let content_len = headers
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                if k.eq_ignore_ascii_case("content-length") {
                    v.trim().parse::<usize>().ok()
                } else {
                    None
                }
            })
            .unwrap_or(0);
        while buf.len() < header_end + content_len {
            let n = sock.read(&mut tmp).await.ok()?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        let body = buf[header_end..header_end + content_len.min(buf.len() - header_end)].to_vec();
        Some((headers, body))
    }

    fn maybe_gunzip(headers: &str, body: &[u8]) -> (bool, Vec<u8>) {
        use flate2::read::GzDecoder;
        use std::io::Read;
        let is_gzip = headers.lines().any(|l| {
            l.split_once(':').is_some_and(|(k, v)| {
                k.eq_ignore_ascii_case("content-encoding") && v.trim().eq_ignore_ascii_case("gzip")
            })
        });
        if is_gzip {
            let mut dec = GzDecoder::new(body);
            let mut out = Vec::new();
            dec.read_to_end(&mut out).expect("valid gzip payload");
            (true, out)
        } else {
            (false, body.to_vec())
        }
    }

    async fn scripted_receiver(
        replies: Vec<(u16, &'static [u8])>,
    ) -> (String, tokio::task::JoinHandle<Vec<usize>>) {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut sizes = Vec::new();
            for (status, body) in replies {
                let (mut sock, _) = listener.accept().await.unwrap();
                let (headers, payload) = read_http_request(&mut sock).await.unwrap();
                sizes.push(maybe_gunzip(&headers, &payload).1.len());
                let header = format!(
                    "HTTP/1.1 {status} Reply\r\nContent-Type: application/x-protobuf\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                sock.write_all(header.as_bytes()).await.unwrap();
                sock.write_all(body).await.unwrap();
            }
            sizes
        });
        (format!("http://{addr}"), server)
    }

    #[tokio::test]
    async fn partial_success_and_bad_data_are_counted_without_replay() {
        for signal in [SignalPath::Traces, SignalPath::Logs] {
            // Both OTLP responses encode partial_success.rejected_* as field 1.
            let (endpoint, server) = scripted_receiver(vec![
                (200, b"\x0a\x02\x08\x01"), (400, b""), (200, b""),
            ]).await;
            let t = OtlpTransport::new(OtlpConfig { endpoint, ..Default::default() }, signal).unwrap();
            for expected in [1, 3, 3] {
                match signal {
                    SignalPath::Traces => t.send_trace_spans("t", "1", vec![OtlpSpan::default(); 2]).await.unwrap(),
                    SignalPath::Logs => t.send_log_records("l", "1", vec![LogRecord::default(); 2]).await.unwrap(),
                }
                assert_eq!(t.status_snapshot().dropped_count, expected);
                assert!(!t.is_offline());
            }
            assert_eq!(server.await.unwrap().len(), 3);
        }
    }

    #[tokio::test]
    async fn split_reports_prefix_and_checks_encoded_envelope() {
        let (endpoint, server) = scripted_receiver(vec![(413, b""), (200, b""), (500, b"")]).await;
        let t = OtlpTransport::new(OtlpConfig { endpoint, ..Default::default() }, SignalPath::Traces).unwrap();
        let spans = vec![OtlpSpan { name: "a".repeat(300), ..Default::default() }; 2];
        let err = t.send_trace_spans("t", "1", spans.clone()).await.unwrap_err();
        assert_eq!(err.processed(), 1);
        assert!(t.is_offline());
        let sizes = server.await.unwrap();
        let limit = sizes[0] - 1;
        let (endpoint, server) = scripted_receiver(vec![(200, b""), (200, b"")]).await;
        let t = OtlpTransport::new(OtlpConfig { endpoint, max_batch_bytes: limit, ..Default::default() }, SignalPath::Traces).unwrap();
        t.send_trace_spans("t", "1", spans).await.unwrap();
        let actual = tokio::time::timeout(Duration::from_secs(3), server).await.unwrap().unwrap();
        assert_eq!(actual, sizes[1..]);
        assert!(actual.iter().all(|&n| n <= limit));
    }

    #[tokio::test]
    async fn send_trace_spans_merges_single_resource_and_gzips() {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = Arc::new(std::sync::Mutex::new(Vec::<(bool, ExportTraceServiceRequest)>::new()));
        let captured_srv = captured.clone();

        let srv = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let (headers, body) = read_http_request(&mut sock).await.unwrap();
                let (is_gzip, raw) = maybe_gunzip(&headers, &body);
                let req = ExportTraceServiceRequest::decode(raw.as_ref()).unwrap();
                captured_srv.lock().unwrap().push((is_gzip, req));
                sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await
                    .unwrap();
            }
        });

        let t = OtlpTransport::new(
            OtlpConfig {
                endpoint: format!("http://{addr}"),
                compression: "gzip".into(),
                ..Default::default()
            },
            SignalPath::Traces,
        )
        .unwrap();
        let spans: Vec<OtlpSpan> = (0..3)
            .map(|i| OtlpSpan {
                name: format!("span-{i}"),
                attributes: vec![kv_string("payload", &"a".repeat(2048))],
                ..Default::default()
            })
            .collect();
        t.send_trace_spans("boom-trace", "1.0.0", spans.clone())
            .await
            .unwrap();

        // Hot-switch compression to "none" and send again.
        t.update_config(OtlpConfig {
            endpoint: format!("http://{addr}"),
            compression: "none".into(),
            ..Default::default()
        });
        t.send_trace_spans("boom-trace", "1.0.0", spans)
            .await
            .unwrap();

        srv.await.unwrap();
        let items = captured.lock().unwrap();
        assert_eq!(items.len(), 2);
        assert!(items[0].0, "default gzip mode must set Content-Encoding: gzip");
        assert_eq!(items[0].1.resource_spans.len(), 1, "merged into one ResourceSpans");
        assert_eq!(items[0].1.resource_spans[0].scope_spans.len(), 1);
        assert_eq!(items[0].1.resource_spans[0].scope_spans[0].spans.len(), 3);
        assert!(!items[1].0, "compression=none must send raw protobuf");
        assert_eq!(items[1].1.resource_spans.len(), 1);
    }

    #[tokio::test]
    async fn send_trace_spans_413_splits_batch_without_going_offline() {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let delivered = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let delivered_srv = delivered.clone();

        // Reject any batch with > 2 spans (HTTP 413), accept <= 2 spans (200).
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let Some((headers, body)) = read_http_request(&mut sock).await else {
                    continue;
                };
                let (_, raw) = maybe_gunzip(&headers, &body);
                let req = ExportTraceServiceRequest::decode(raw.as_ref()).unwrap();
                let names: Vec<String> = req
                    .resource_spans
                    .into_iter()
                    .flat_map(|rs| rs.scope_spans)
                    .flat_map(|ss| ss.spans)
                    .map(|s| s.name)
                    .collect();
                if names.len() > 2 {
                    let _ = sock
                        .write_all(
                            b"HTTP/1.1 413 Payload Too Large\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                } else {
                    delivered_srv.lock().unwrap().extend(names);
                    let _ = sock
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                    if delivered_srv.lock().unwrap().len() >= 4 {
                        break;
                    }
                }
            }
        });

        let t = OtlpTransport::new(
            OtlpConfig {
                endpoint: format!("http://{addr}"),
                compression: "none".into(),
                ..Default::default()
            },
            SignalPath::Traces,
        )
        .unwrap();
        let spans: Vec<OtlpSpan> = (0..4)
            .map(|i| OtlpSpan {
                name: format!("s-{i}"),
                ..Default::default()
            })
            .collect();
        t.send_trace_spans("boom-trace", "1.0.0", spans)
            .await
            .unwrap();
        srv.await.unwrap();

        assert_eq!(*delivered.lock().unwrap(), vec!["s-0", "s-1", "s-2", "s-3"]);
        let snap = t.status_snapshot();
        assert_eq!(snap.status, "online");
        assert_eq!(snap.total_offline_episodes, 0);
        assert_eq!(snap.dropped_count, 0);
    }

    #[tokio::test]
    async fn send_log_records_413_skips_single_poison_item_and_delivers_rest() {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let delivered = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let delivered_srv = delivered.clone();

        // Reject any uncompressed payload > 1024 bytes with 413.
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let Some((headers, body)) = read_http_request(&mut sock).await else {
                    continue;
                };
                let (_, raw) = maybe_gunzip(&headers, &body);
                if raw.len() > 1024 {
                    let _ = sock
                        .write_all(
                            b"HTTP/1.1 413 Payload Too Large\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                    continue;
                }
                let req = ExportLogsServiceRequest::decode(raw.as_ref()).unwrap();
                for rl in req.resource_logs {
                    for sl in rl.scope_logs {
                        for lr in sl.log_records {
                            if let Some(AnyValue {
                                value: Some(OtlpAnyValue::StringValue(s)),
                            }) = lr.body
                            {
                                delivered_srv.lock().unwrap().push(s);
                            }
                        }
                    }
                }
                let _ = sock
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
                if delivered_srv.lock().unwrap().len() >= 2 {
                    break;
                }
            }
        });

        let t = OtlpTransport::new(
            OtlpConfig {
                endpoint: format!("http://{addr}"),
                compression: "none".into(),
                ..Default::default()
            },
            SignalPath::Logs,
        )
        .unwrap();

        let mk_rec = |body: &str, attr_len: usize| LogRecord {
            body: Some(AnyValue {
                value: Some(OtlpAnyValue::StringValue(body.to_string())),
            }),
            attributes: if attr_len > 0 {
                vec![kv_string("big", &"x".repeat(attr_len))]
            } else {
                Vec::new()
            },
            ..Default::default()
        };
        let records = vec![
            mk_rec("ok-1", 10),
            mk_rec("poison-2", 4096),
            mk_rec("ok-3", 10),
        ];
        t.send_log_records("boom-promptlog", "1.0.0", records)
            .await
            .unwrap();
        srv.await.unwrap();

        assert_eq!(*delivered.lock().unwrap(), vec!["ok-1", "ok-3"]);
        let snap = t.status_snapshot();
        assert_eq!(snap.status, "online");
        assert_eq!(snap.total_offline_episodes, 0);
        assert_eq!(snap.dropped_count, 1, "only the single poison item is dropped");
    }
}
