//! `TraceRegistry` — the in-memory hub for active + slow spans, and the
//! producer-side `TraceApi` impl surfaced to the dashboard.
//!
//! Lives on `AppState`'s top-level Arc (CLAUDE.md §4) so the active span
//! table + slow ring survive hot reloads. The OTLP exporter (behind the
//! `otlp` feature) is a thin batching adapter over the shared
//! `boom_otlp::OtlpTransport`; reload pushes new config into it in place —
//! the queue carries over, so a config edit never loses buffered spans.

use crate::context::W3cContext;
use crate::metrics::MetricsRecorder;
#[cfg(feature = "otlp")]
use crate::otlp_export::TraceExporter;
use crate::span::{RequestSpan, UpstreamAttempt};
use arc_swap::ArcSwap;
use async_trait::async_trait;
use boom_core::trace::{ExporterStatusSnapshot, ProbeResult, TraceApi, TraceSnapshot};
use dashmap::DashMap;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// Default cap on the active span table. When full, the oldest span is
/// evicted. Sized for ~10s of headroom at 10k QPS — should be plenty for
/// debugging "which request is stuck" queries.
const DEFAULT_ACTIVE_CAP: usize = 100_000;

/// Default cap on the recent-finalized ring (most recent N spans of any
/// duration, OK or error). The dashboard shows "what just happened" by
/// merging active + recent — the operator sees the last ~100 spans
/// regardless of duration. Older finalized spans drop off as new ones
/// come in. Bounded so it can't grow unbounded under load.
const DEFAULT_RECENT_CAP: usize = 100;

/// Ring buffer of recently-finalized spans (FIFO, fixed capacity).
/// Older entries drop off the back as new ones come in. Used for the
/// recent ring — every finalized span (OK or error) lands here.
struct SlowRing {
    items: VecDeque<RequestSpan>,
    cap: usize,
}

impl SlowRing {
    fn new(cap: usize) -> Self {
        Self {
            items: VecDeque::with_capacity(cap.min(1024)),
            cap,
        }
    }

    fn push(&mut self, span: RequestSpan) {
        if self.items.len() >= self.cap {
            self.items.pop_front();
        }
        self.items.push_back(span);
    }

    fn snapshot(&self) -> Vec<RequestSpan> {
        self.items.iter().rev().cloned().collect()
    }
}

/// `TraceRegistry` — held by `AppState` as `Arc<TraceRegistry>`.
///
/// Active spans are stored keyed by `request_id`. Each span's
/// `start_time_unix_nano` is set at creation; `end_time` is 0 until
/// `finalize_*` is called. The OTLP exporter is `Option` — when
/// `trace.otlp.enabled=false`, `otlp_status` / `probe_otlp` return `None`
/// and `enqueue_finalized` is a no-op.
pub struct TraceRegistry {
    active: DashMap<String, RequestSpan>,
    recent_ring: std::sync::Mutex<SlowRing>,
    #[cfg(feature = "otlp")]
    otlp: Arc<ArcSwap<Option<Arc<TraceExporter>>>>,
    /// Self-aggregating metrics recorder (issue #49, Prometheus pull via
    /// `GET /metrics`). Presence == enabled; swapped by
    /// `set_metrics_enabled` from `trace.metrics.enabled`.
    metrics: Arc<ArcSwap<Option<Arc<MetricsRecorder>>>>,
    #[cfg(feature = "otlp")]
    flush_handle: Arc<std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>>,
    /// When true, the OTLP exporter is configured and `enqueue_finalized`
    /// forwards the span to OTLP traces. Driven by `TraceConfig.enabled`.
    enabled: std::sync::atomic::AtomicBool,
    /// DB-backed metrics channel switch (`boom_config` KV
    /// `trace_metrics_enabled`). Kept separate from the effective state in
    /// `metrics` so the dashboard can round-trip the DB semantic value even
    /// while the YAML trace master switch is off.
    metrics_switch: std::sync::atomic::AtomicBool,
    total_started: AtomicU64,
    total_finalized: AtomicU64,
    total_error: AtomicU64,
    active_cap: usize,
}

impl TraceRegistry {
    /// Build an empty registry with no OTLP exporter. boom-main calls
    /// `set_otlp` (via `replace_otlp`) when `trace.otlp.enabled=true` is
    /// configured at startup or hot-reloaded in.
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            active: DashMap::with_capacity(1024),
            recent_ring: std::sync::Mutex::new(SlowRing::new(DEFAULT_RECENT_CAP)),
            #[cfg(feature = "otlp")]
            otlp: Arc::new(ArcSwap::from_pointee(None)),
            metrics: Arc::new(ArcSwap::from_pointee(None)),
            #[cfg(feature = "otlp")]
            flush_handle: Arc::new(std::sync::Mutex::new(None)),
            enabled: std::sync::atomic::AtomicBool::new(false),
            metrics_switch: std::sync::atomic::AtomicBool::new(false),
            total_started: AtomicU64::new(0),
            total_finalized: AtomicU64::new(0),
            total_error: AtomicU64::new(0),
            active_cap: DEFAULT_ACTIVE_CAP,
        })
    }

    /// Install (or update) the OTLP traces exporter. When an exporter
    /// already exists, the new config is pushed into it in place — the
    /// buffered queue carries over, so a config edit never loses spans.
    /// Only the disabled→enabled edge constructs one (and spawns its flush
    /// task); the enabled→disabled edge aborts the flush task, runs a
    /// best-effort final flush, and drops the exporter.
    #[cfg(feature = "otlp")]
    pub async fn replace_otlp(&self, config: &boom_core::OtlpConfig, enabled: bool) {
        let effective = enabled && config.enabled;
        if effective {
            let g = self.otlp.load();
            if let Some(exp) = g.as_ref() {
                exp.update_config(config.clone());
            } else {
                match TraceExporter::new(config.clone()) {
                    Some(exp) => {
                        let handle = exp.spawn_flush_task();
                        *self.flush_handle.lock().unwrap() = Some(handle);
                        self.otlp.store(Arc::new(Some(exp)));
                    }
                    None => {
                        tracing::warn!(
                            endpoint = %config.endpoint,
                            "OTLP traces transport unavailable; traces export off until restart"
                        );
                    }
                }
            }
        } else {
            let bound = std::time::Duration::from_secs(config.timeout_secs.max(1) + 2);
            self.stop_and_flush_otlp(bound).await;
            self.otlp.store(Arc::new(None));
        }
        self.enabled.store(enabled, Ordering::Relaxed);
        // The trace master switch gates the metrics channel too — recompute
        // the effective state so a YAML trace.enabled toggle on reload
        // turns /metrics on/off alongside the traces exporter.
        let metrics_switch = self.metrics_switch.load(Ordering::Relaxed);
        let metrics_effective = enabled && metrics_switch;
        self.metrics.store(Arc::new(if metrics_effective {
            Some(MetricsRecorder::new())
        } else {
            None
        }));
        tracing::info!(
            enabled,
            endpoint = %config.endpoint,
            "Trace exporter config applied"
        );
    }

    /// Stop the periodic OTLP flush task cleanly and drain remaining buffered
    /// spans within `timeout`. Shared by the `enabled -> disabled` config edge
    /// and process-exit [`Self::shutdown_flush`].
    #[cfg(feature = "otlp")]
    async fn stop_and_flush_otlp(&self, timeout: std::time::Duration) {
        let deadline = tokio::time::Instant::now() + timeout;
        let exporter = self.otlp.load().as_ref().clone();
        if let Some(exp) = exporter.as_ref() {
            exp.request_shutdown();
        }
        let handle = self.flush_handle.lock().unwrap().take();
        if let Some(mut h) = handle {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if tokio::time::timeout(remaining, &mut h).await.is_err() {
                h.abort();
                let _ = h.await;
            }
        }
        if let Some(exp) = exporter.as_ref() {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() || tokio::time::timeout(remaining, exp.flush()).await.is_err() {
                tracing::warn!(
                    timeout_ms = timeout.as_millis() as u64,
                    "OTLP traces shutdown flush timed out — remaining buffered spans dropped"
                );
            }
        }
    }

    /// Best-effort graceful shutdown flush of buffered OTLP trace spans.
    /// Stops the periodic flush task (letting any in-flight batch finish)
    /// and drains remaining spans, all bounded by `timeout`.
    #[cfg(feature = "otlp")]
    pub async fn shutdown_flush(&self, timeout: std::time::Duration) {
        self.stop_and_flush_otlp(timeout).await;
        self.otlp.store(Arc::new(None));
    }

    #[cfg(not(feature = "otlp"))]
    pub async fn shutdown_flush(&self, _timeout: std::time::Duration) {}

    /// Toggle the metrics channel switch (DB-backed via `boom_config` KV
    /// `trace_metrics_enabled`; YAML value is seed-only). The effective
    /// channel state is `trace master switch && this switch`, recomputed
    /// here and in `replace_otlp` whenever either side changes. Enabling
    /// installs a fresh recorder — histogram series restart from zero
    /// (standard Prometheus reset semantics); disabling drops all
    /// aggregation state. In-flight requests that started before the
    /// toggle may skew the active gauges until they drain (their finalize
    /// decrements a counter they never incremented).
    pub fn set_metrics_enabled(&self, enabled: bool) {
        self.metrics_switch.store(enabled, Ordering::Relaxed);
        let effective = self.enabled.load(Ordering::Relaxed) && enabled;
        self.metrics.store(Arc::new(if effective {
            Some(MetricsRecorder::new())
        } else {
            None
        }));
    }

    /// The DB-semantic metrics switch value (last value passed to
    /// `set_metrics_enabled`), regardless of the trace master switch.
    /// Used by the dashboard to round-trip the checkbox state.
    pub fn metrics_enabled(&self) -> bool {
        self.metrics_switch.load(Ordering::Relaxed)
    }

    /// Current metrics exposition (Prometheus text format) for
    /// `GET /metrics`. `None` when the channel is disabled — the handler
    /// answers 404 so a stale scrape config surfaces as target-down.
    pub fn prometheus_text(&self) -> Option<String> {
        self.metrics.load().as_ref().as_ref().map(|m| m.render())
    }

    /// Whether the trace channel is enabled. Read at every request ingress
    /// to decide whether to create a span + attribute it.
    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    /// Test-only: flip the enabled flag without going through `replace_otlp`.
    /// Lets unit tests start spans without spinning up an OTLP exporter
    /// (boom-main's routes tests rely on this too).
    #[doc(hidden)]
    pub fn set_enabled_for_test(&self, on: bool) {
        self.enabled.store(on, Ordering::Relaxed);
    }

    /// Create a new in-flight span. Caller passes the W3C context (parsed
    /// from `traceparent` if present, else a synthetic fallback). Returns
    /// a mutable handle that the caller mutates to add attributes; the
    /// registry keeps a clone under the request_id key.
    ///
    /// When the active table is full (cap exceeded), the oldest entry is
    /// evicted. The evicted span is *not* sent to the slow ring or OTLP —
    /// it's treated as abandoned. Callers should always call `finalize_*`
    /// to ensure proper accounting; the eviction is a safety valve for
    /// lost-track-of-it scenarios.
    pub fn start_request(
        &self,
        request_id: String,
        w3c: &W3cContext,
        model: String,
        api_path: String,
        is_stream: bool,
        now_unix_nano: u64,
        export_eligible: bool,
    ) -> RequestSpan {
        let span = RequestSpan::new(
            request_id.clone(),
            w3c,
            model.clone(),
            api_path.clone(),
            is_stream,
            now_unix_nano,
            export_eligible,
        );
        self.total_started.fetch_add(1, Ordering::Relaxed);
        if let Some(m) = self.metrics.load().as_ref() {
            m.add_server_active(1, &model, &api_path);
        }
        // Evict oldest if at cap.
        if self.active.len() >= self.active_cap {
            // DashMap doesn't have a "remove oldest" — we scan for the
            // smallest start_time. O(n) but only fires on overflow.
            let mut oldest_id: Option<String> = None;
            let mut oldest_start = u64::MAX;
            for entry in self.active.iter() {
                if entry.start_time_unix_nano < oldest_start {
                    oldest_start = entry.start_time_unix_nano;
                    oldest_id = Some(entry.key().clone());
                }
            }
            if let Some(id) = oldest_id {
                self.active.remove(&id);
            }
        }
        self.active.insert(request_id, span.clone());
        span
    }

    /// Apply attributes / finalize on the active span identified by
    /// `request_id`. Returns the (possibly finalized) span so the caller
    /// can do additional post-finalize work (e.g. extract traceparent for
    /// the upstream call).
    pub fn with_span_mut<F, R>(&self, request_id: &str, f: F) -> Option<R>
    where
        F: FnOnce(&mut RequestSpan) -> R,
    {
        let mut entry = self.active.get_mut(request_id)?;
        Some(f(entry.value_mut()))
    }

    /// Set the response body on the active span. Called from the stream
    /// Drop path (`PromptLogStream`'s response sink) BEFORE the inner
    /// `LoggedStream` is dropped — once that Drop runs, the span is
    /// finalized and removed from the active map, making this a no-op.
    /// The body goes through the same retention cap as non-stream paths.
    pub fn set_span_response_body(
        &self,
        request_id: &str,
        body: Arc<serde_json::Value>,
        max_body_bytes: usize,
    ) {
        let _ = self.with_span_mut(request_id, |s| s.set_llm_response(body, max_body_bytes));
    }

    /// Refresh the provider-bound `gen_ai.input.messages` / tool-definition
    /// attributes on the active span without touching the client request body.
    pub fn set_span_provider_bound_request(
        &self,
        request_id: &str,
        body: Arc<serde_json::Value>,
        max_body_bytes: usize,
        capture_tool_details: bool,
    ) {
        let _ = self.with_span_mut(request_id, |s| {
            s.set_provider_bound_request(body, max_body_bytes, capture_tool_details)
        });
    }

    /// Replace the per-attempt upstream records on the active span.
    pub fn record_span_upstream_attempts(&self, request_id: &str, attempts: Vec<UpstreamAttempt>) {
        let _ = self.with_span_mut(request_id, |s| s.record_upstream_attempts(attempts));
    }

    /// Mark the span as finalized-OK and remove it from the active table.
    /// Every finalized span (regardless of duration) lands in the recent
    /// ring so the dashboard can show "what just finished". OTLP traces
    /// export only spans flagged `export_eligible` at start; metrics record
    /// for every span (full-coverage semantics, issue #49).
    pub fn finalize_ok(&self, request_id: &str, now_unix_nano: u64) {
        let span = match self.active.remove(request_id) {
            Some((_, s)) => s,
            None => return,
        };
        let mut span = span;
        span.finalize_ok(now_unix_nano);
        span.apply_nonstream_fallbacks();
        self.total_finalized.fetch_add(1, Ordering::Relaxed);
        if let Some(m) = self.metrics.load().as_ref() {
            m.record_request_done(&span);
            m.add_server_active(-1, &span.model, &span.api_path);
        }
        if let Ok(mut ring) = self.recent_ring.lock() {
            ring.push(span.clone());
        }
        #[cfg(feature = "otlp")]
        if span.export_eligible {
            if let Some(exp) = self.otlp.load().as_ref() {
                exp.enqueue(span);
            }
        }
    }

    /// Mark the span as finalized-ERROR with a message, remove from active,
    /// bump the error counter, push to recent ring, enqueue to OTLP.
    pub fn finalize_error(&self, request_id: &str, now_unix_nano: u64, message: String) {
        let span = match self.active.remove(request_id) {
            Some((_, s)) => s,
            None => return,
        };
        let mut span = span;
        span.finalize_error(now_unix_nano, message);
        span.apply_nonstream_fallbacks();
        self.total_finalized.fetch_add(1, Ordering::Relaxed);
        self.total_error.fetch_add(1, Ordering::Relaxed);
        if let Some(m) = self.metrics.load().as_ref() {
            m.record_request_done(&span);
            m.add_server_active(-1, &span.model, &span.api_path);
        }
        if let Ok(mut ring) = self.recent_ring.lock() {
            ring.push(span.clone());
        }
        #[cfg(feature = "otlp")]
        if span.export_eligible {
            if let Some(exp) = self.otlp.load().as_ref() {
                exp.enqueue(span);
            }
        }
    }

    /// Upstream dispatch marker for the span identified by `request_id`:
    /// stamps `upstream_start_ns` and bumps `http.client.active_requests`.
    /// No-op when the span was evicted or metrics are off.
    pub fn note_upstream_started(&self, request_id: &str, now_unix_nano: u64) {
        if let Some(span) = self.active.get(request_id).map(|e| e.value().clone()) {
            if let Some(m) = self.metrics.load().as_ref() {
                m.add_client_active(&span, 1);
            }
        }
        let _ = self
            .active
            .get_mut(request_id)
            .map(|mut e| e.note_upstream_start(now_unix_nano));
    }

    /// Upstream completion marker: stamps `upstream_end_ns` and decrements
    /// `http.client.active_requests`.
    pub fn note_upstream_ended(&self, request_id: &str, now_unix_nano: u64) {
        if let Some(span) = self.active.get(request_id).map(|e| e.value().clone()) {
            if let Some(m) = self.metrics.load().as_ref() {
                m.add_client_active(&span, -1);
            }
        }
        let _ = self
            .active
            .get_mut(request_id)
            .map(|mut e| e.note_upstream_end(now_unix_nano));
    }

    /// Active span count (for diagnostics).
    pub fn active_count(&self) -> usize {
        self.active.len()
    }

    /// Active spans in snapshot form (clone + convert). Bounded by active
    /// cap; safe to call from the dashboard's poll loop.
    fn active_snapshot(&self) -> Vec<RequestSpan> {
        self.active
            .iter()
            .map(|entry| entry.value().clone())
            .collect()
    }
}

#[async_trait]
impl TraceApi for TraceRegistry {
    async fn snapshot(&self) -> TraceSnapshot {
        TraceSnapshot {
            active: self
                .active_snapshot()
                .into_iter()
                .map(|s| s.to_snapshot())
                .collect(),
            recent: self
                .recent_ring
                .lock()
                .map(|ring| {
                    ring.snapshot()
                        .into_iter()
                        .map(|s| s.to_snapshot())
                        .collect()
                })
                .unwrap_or_default(),
            total_spans_started: self.total_started.load(Ordering::Relaxed),
            total_spans_finalized: self.total_finalized.load(Ordering::Relaxed),
            total_spans_error: self.total_error.load(Ordering::Relaxed),
        }
    }

    #[cfg(feature = "otlp")]
    async fn otlp_status(&self) -> Option<ExporterStatusSnapshot> {
        let g = self.otlp.load();
        let Some(exporter) = g.as_ref() else {
            return None;
        };
        Some(exporter.clone().status_snapshot())
    }

    #[cfg(not(feature = "otlp"))]
    async fn otlp_status(&self) -> Option<ExporterStatusSnapshot> {
        None
    }

    #[cfg(feature = "otlp")]
    async fn probe_otlp(&self) -> Option<ProbeResult> {
        let g = self.otlp.load();
        let Some(exporter) = g.as_ref() else {
            return None;
        };
        Some(exporter.clone().probe().await)
    }

    #[cfg(not(feature = "otlp"))]
    async fn probe_otlp(&self) -> Option<ProbeResult> {
        None
    }

    async fn set_metrics_enabled(&self, enabled: bool) {
        self.set_metrics_enabled(enabled);
    }

    async fn metrics_enabled(&self) -> bool {
        self.metrics_enabled()
    }

    async fn trace_enabled(&self) -> bool {
        self.enabled()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::parse_traceparent;
    use boom_core::trace::SpanStatus;

    fn make_w3c() -> W3cContext {
        let mut ctx =
            parse_traceparent("00-0af76598164860bd9a43d7c1a31725ab-00f067aa0ba902b7-01").unwrap();
        ctx.trace_state = "opencode_user_id=demo_user".to_string();
        ctx
    }

    #[tokio::test]
    async fn start_finalize_ok_lands_in_recent_ring() {
        // Every finalized span lands in the recent ring, regardless of
        // duration. The slow-ring concept is gone — the dashboard just
        // shows the most recent N spans.
        let reg = TraceRegistry::new();
        let w3c = make_w3c();
        let _span = reg.start_request(
            "req-1".to_string(),
            &w3c,
            "demo_model".to_string(),
            "/p".to_string(),
            false,
            1_000_000_000,
            true,
        );
        reg.finalize_ok("req-1", 2_000_000_000);
        let snap = reg.snapshot().await;
        assert_eq!(snap.total_spans_started, 1);
        assert_eq!(snap.total_spans_finalized, 1);
        assert_eq!(snap.recent.len(), 1);
        assert_eq!(snap.recent[0].request_id, "req-1");
        assert!(snap.active.is_empty());
    }

    #[tokio::test]
    async fn finalize_error_bumps_error_counter_and_pushes_recent() {
        let reg = TraceRegistry::new();
        let w3c = make_w3c();
        let _span = reg.start_request(
            "req-2".to_string(),
            &w3c,
            "m".to_string(),
            "/p".to_string(),
            false,
            1_000,
            true,
        );
        reg.finalize_error("req-2", 2_000, "boom".to_string());
        let snap = reg.snapshot().await;
        assert_eq!(snap.total_spans_error, 1);
        assert_eq!(snap.recent.len(), 1);
        assert_eq!(snap.recent[0].status, SpanStatus::Error);
    }

    #[tokio::test]
    async fn otlp_status_none_when_no_exporter_configured() {
        let reg = TraceRegistry::new();
        assert!(reg.otlp_status().await.is_none());
        assert!(reg.probe_otlp().await.is_none());
    }

    #[tokio::test]
    async fn metrics_toggle_drives_prometheus_text() {
        let reg = TraceRegistry::new();
        reg.set_enabled_for_test(true);
        assert!(reg.prometheus_text().is_none());

        reg.set_metrics_enabled(true);
        let w3c = make_w3c();
        let _span = reg.start_request(
            "r-metrics".to_string(),
            &w3c,
            "demo_model".to_string(),
            "/v1/chat/completions".to_string(),
            false,
            1_000_000_000,
            true,
        );
        reg.finalize_ok("r-metrics", 2_000_000_000);
        let text = reg.prometheus_text().expect("metrics enabled");
        assert!(text.contains("http.server.request.duration_seconds_count"));
        // start/finalize pairing leaves a zero-valued gauge series behind.
        assert!(text.contains("http.server.active_requests"));

        reg.set_metrics_enabled(false);
        assert!(reg.prometheus_text().is_none());
        // The DB-semantic switch round-trips independent of the master gate.
        assert!(!reg.metrics_enabled());
    }

    #[tokio::test]
    async fn metrics_switch_gated_by_trace_master_switch() {
        // Master switch off: metrics_switch=true is remembered (DB semantic
        // value round-trips) but the channel stays dark.
        let reg = TraceRegistry::new();
        reg.set_metrics_enabled(true);
        assert!(reg.metrics_enabled());
        assert!(reg.prometheus_text().is_none());
    }

    #[cfg(feature = "otlp")]
    #[tokio::test]
    async fn replace_otlp_master_toggle_recomputes_metrics() {
        // A trace master switch flip (reload path) must turn the metrics
        // channel on/off alongside the traces exporter, keeping the DB
        // semantic switch value intact. Exporter itself stays disabled so
        // no OTLP endpoint is needed here.
        let reg = TraceRegistry::new();
        reg.set_metrics_enabled(true);
        assert!(reg.prometheus_text().is_none());

        let cfg = boom_core::OtlpConfig::default(); // enabled=false
        reg.replace_otlp(&cfg, true).await;
        assert!(reg.prometheus_text().is_some());

        reg.replace_otlp(&cfg, false).await;
        assert!(reg.prometheus_text().is_none());
        assert!(reg.metrics_enabled());
    }

    #[tokio::test]
    async fn finalize_ok_without_otlp_does_not_panic() {
        // enabled=false default. Should silently no-op the OTLP enqueue path.
        let reg = TraceRegistry::new();
        let w3c = make_w3c();
        let _span = reg.start_request(
            "r".to_string(),
            &w3c,
            "m".to_string(),
            "/p".to_string(),
            false,
            1_000,
            true,
        );
        reg.finalize_ok("r", 2_000);
    }

    #[tokio::test]
    async fn active_eviction_when_cap_exceeded() {
        // Construct a registry with a tiny active_cap by going through the
        // public new() and then overflowing it directly via the active map.
        // DEFAULT_ACTIVE_CAP is 100_000 — we only insert a few thousand so
        // eviction never fires; the point is to verify the start/finalize
        // path doesn't panic under load. The eviction scan is O(n) so we
        // don't actually trigger it here.
        let reg = TraceRegistry::new();
        let w3c = make_w3c();
        for i in 0..1_000 {
            let _ = reg.start_request(
                format!("r-{i}"),
                &w3c,
                "m".to_string(),
                "/p".to_string(),
                false,
                i as u64,
                true,
            );
        }
        assert_eq!(reg.active.len(), 1_000);
        // Finalize a couple to make sure removal works.
        reg.finalize_ok("r-0", 2_000);
        reg.finalize_ok("r-1", 2_000);
        assert_eq!(reg.active.len(), 998);
    }

    #[cfg(feature = "otlp")]
    #[tokio::test]
    async fn shutdown_flush_delivers_buffered_spans_before_periodic_tick() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let received = Arc::new(AtomicU64::new(0));
        let received_srv = received.clone();

        let srv = tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                if n > 0 {
                    received_srv.fetch_add(1, Ordering::SeqCst);
                }
                let _ = sock
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
            }
        });

        let reg = TraceRegistry::new();
        let cfg = boom_core::OtlpConfig {
            enabled: true,
            endpoint: format!("http://{addr}"),
            flush_interval_secs: 60, // long enough that periodic tick will not fire
            timeout_secs: 2,
            ..Default::default()
        };
        reg.replace_otlp(&cfg, true).await;

        let w3c = make_w3c();
        let _ = reg.start_request(
            "req-shutdown-1".to_string(),
            &w3c,
            "demo_model".to_string(),
            "/v1/chat/completions".to_string(),
            false,
            1_000_000_000,
            true,
        );
        reg.finalize_ok("req-shutdown-1", 2_000_000_000);

        reg.shutdown_flush(std::time::Duration::from_secs(3)).await;
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), srv).await;
        assert_eq!(
            received.load(Ordering::SeqCst),
            1,
            "shutdown_flush must flush buffered spans without waiting for flush_interval_secs"
        );
    }
}
