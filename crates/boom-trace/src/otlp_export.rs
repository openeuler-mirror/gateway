//! OTLP traces exporter — a thin adapter over the shared `boom_otlp`
//! transport.
//!
//! The transport (boom-otlp) owns the wire (POST `{endpoint}/v1/traces`,
//! 3 attempts with backoff), the Online/Offline state machine and the
//! hot-swappable config. This module owns the signal semantics:
//!
//! - Converts finalized `RequestSpan`s into OTel `Span`s (dual-written
//!   legacy `boom-gateway.*` + semconv `gen_ai.*` / `http.*` /
//!   `ai.gateway.*` attributes, per-attempt events, wire caps).
//! - Queues spans in a bounded batch (count + byte caps — the ONLY loss
//!   point on this channel; evictions are accounted to the transport's
//!   `dropped_count`).
//! - On send failure the drained batch is re-queued at the front —
//!   offline never drops, it only delays.
//!
//! `enqueue` is sync (std Mutex): the finalize path calls it directly,
//! no per-finalize task spawn.

use crate::metrics::operation_name;
use crate::span::{truncate_at_byte_boundary, RequestSpan};
use arc_swap::ArcSwap;
use boom_core::trace::{ExporterStatusSnapshot, ProbeResult};
use boom_core::OtlpConfig;
use opentelemetry_proto::tonic::common::v1::{
    any_value::Value as OtlpAnyValue, AnyValue, ArrayValue, InstrumentationScope,
    KeyValue as OtlpKeyValue, KeyValueList,
};
use opentelemetry_proto::tonic::resource::v1::Resource;
use opentelemetry_proto::tonic::trace::v1::span::Event as OtlpEvent;
use opentelemetry_proto::tonic::trace::v1::{
    ResourceSpans, ScopeSpans, Span as OtlpSpan, Status as OtlpStatus,
};
use boom_core::trace::SpanAttributeValue;
use boom_otlp::{OtlpTransport, SignalPath};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// Status code values per OTLP trace spec.
/// 0 = Unset, 1 = Ok, 2 = Error.
const STATUS_CODE_UNSET: i32 = 0;
const STATUS_CODE_OK: i32 = 1;
const STATUS_CODE_ERROR: i32 = 2;
// GenAI messages intentionally use the generic Json arm below: downstream
// OTLP consumers parse their JSON text from StringValue, not nested AnyValues.
// Their documents also skip the wire cap — see WIRE_CAP_EXEMPT_JSON_KEYS.
const STRUCTURED_JSON_KEYS: &[&str] = &["gen_ai.response.finish_reasons"];

/// Json attributes under these keys serialize as full JSON text and skip the
/// per-attribute wire cap: a byte cap can only cut a message document
/// mid-JSON, leaving a StringValue downstream GenAI consumers cannot parse.
const WIRE_CAP_EXEMPT_JSON_KEYS: &[&str] = &["gen_ai.input.messages", "gen_ai.output.messages"];

/// Hard cap on the per-attempt span events a single span can carry. Keeps
/// the exported payload bounded when an upstream is retried in a loop; the
/// excess is reported in the span's `dropped_events_count`.
const MAX_UPSTREAM_ATTEMPT_EVENTS: usize = 16;

/// OTLP traces exporter: shared transport + bounded span queue + the
/// consumer-side knobs (batch size, queue caps, wire cap) read off the
/// live config handle so reloads hot-apply.
pub struct TraceExporter {
    transport: Arc<OtlpTransport>,
    config: Arc<ArcSwap<OtlpConfig>>,
    batch: std::sync::Mutex<BatchQueue>,
    shutdown_requested: AtomicBool,
    shutdown_notify: tokio::sync::Notify,
    flush_notify: tokio::sync::Notify,
}

/// Pending spans with byte accounting. Push evicts from the front while
/// either cap (count or bytes) would be exceeded — oldest-first drop,
/// accounted to the transport's `dropped_count`.
#[derive(Default)]
struct BatchQueue {
    spans: VecDeque<RequestSpan>,
    bytes: usize,
}

impl BatchQueue {
    /// Returns the number of spans evicted to make room.
    fn push(&mut self, span: RequestSpan, max_size: usize, max_bytes: usize) -> usize {
        let incoming = span.estimated_bytes();
        let mut evicted = 0;
        while !self.spans.is_empty()
            && (self.spans.len() >= max_size
                || (max_bytes > 0 && self.bytes + incoming > max_bytes))
        {
            match self.spans.pop_front() {
                Some(old) => {
                    self.bytes -= old.estimated_bytes();
                    evicted += 1;
                }
                None => break,
            }
        }
        self.bytes += incoming;
        self.spans.push_back(span);
        evicted
    }

    /// Pop up to `max_items` spans from the front while respecting
    /// `max_bytes` (`0` = unlimited). Always takes at least one span when
    /// non-empty so a single oversized span cannot wedge the queue (the
    /// transport's 413 guard handles an individual poison span).
    fn drain_up_to(&mut self, max_items: usize, max_bytes: usize) -> VecDeque<RequestSpan> {
        let limit = max_items.max(1);
        let mut drained = VecDeque::new();
        let mut taken_bytes: usize = 0;
        while drained.len() < limit {
            let Some(front) = self.spans.front() else {
                break;
            };
            let span_bytes = front.estimated_bytes();
            if max_bytes > 0 && !drained.is_empty() && taken_bytes + span_bytes > max_bytes {
                break;
            }
            if let Some(span) = self.spans.pop_front() {
                taken_bytes += span_bytes;
                drained.push_back(span);
            }
        }
        self.bytes = self.bytes.saturating_sub(taken_bytes);
        drained
    }

    /// Restore a failed-send batch at the FRONT (oldest-first order must
    /// survive), then enforce the caps by evicting from the BACK — the
    /// newest arrivals give way to spans that have already waited. Returns
    /// the number evicted.
    fn requeue_front(
        &mut self,
        drained: VecDeque<RequestSpan>,
        max_size: usize,
        max_bytes: usize,
    ) -> usize {
        let mut evicted = 0;
        self.bytes += drained.iter().map(|s| s.estimated_bytes()).sum::<usize>();
        for span in drained.into_iter().rev() {
            self.spans.push_front(span);
        }
        while self.spans.len() > max_size
            || (max_bytes > 0 && self.bytes > max_bytes)
        {
            match self.spans.pop_back() {
                Some(newest) => {
                    self.bytes -= newest.estimated_bytes();
                    evicted += 1;
                }
                None => break,
            }
        }
        evicted
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.spans.len()
    }
}

impl TraceExporter {
    /// Build the exporter on the shared traces transport. `None` (warned)
    /// only when the HTTP client cannot be built — an empty endpoint still
    /// constructs; the flush task idles until the config changes.
    pub fn new(config: OtlpConfig) -> Option<Arc<Self>> {
        match OtlpTransport::new(config.clone(), SignalPath::Traces) {
            Ok(transport) => Some(Arc::new(Self {
                transport,
                config: Arc::new(ArcSwap::from_pointee(config)),
                batch: std::sync::Mutex::new(BatchQueue::default()),
                shutdown_requested: AtomicBool::new(false),
                shutdown_notify: tokio::sync::Notify::new(),
                flush_notify: tokio::sync::Notify::new(),
            })),
            Err(e) => {
                tracing::warn!(error = %e, "OTLP traces transport unavailable; export off until restart");
                None
            }
        }
    }

    /// Hot-apply a new config. The transport picks up endpoint / headers /
    /// timeout at the next send; the queue caps and wire cap apply at the
    /// next enqueue / flush. No task restart, no queued-data loss.
    pub fn update_config(&self, config: OtlpConfig) {
        self.transport.update_config(config.clone());
        self.config.store(Arc::new(config));
    }

    /// Sync enqueue — called directly on the finalize path. Never checks
    /// Online/Offline: offline delays (the flush task probes and drains
    /// on recovery), only queue eviction loses, and that is accounted.
    /// Wakes the periodic flush task immediately when queued count or bytes
    /// reach a batch threshold so bursts drain without waiting for the full
    /// `flush_interval_secs` sleep.
    pub fn enqueue(&self, span: RequestSpan) {
        let cfg = self.config.load();
        let (evicted, should_wake) = {
            let mut batch = self.batch.lock().unwrap();
            let evicted = batch.push(span, cfg.max_queue_size, cfg.max_queue_bytes);
            let should_wake = batch.spans.len() >= cfg.batch_size.max(1)
                || (cfg.max_batch_bytes > 0 && batch.bytes >= cfg.max_batch_bytes);
            (evicted, should_wake)
        };
        if evicted > 0 {
            self.transport.record_dropped(evicted as u64);
        }
        if should_wake && !self.transport.is_offline() {
            self.flush_notify.notify_one();
        }
    }

    /// Flush in `(batch_size, max_batch_bytes)` chunks until the queue is
    /// empty. Packs each chunk into a single merged `ResourceSpans` envelope
    /// via `send_trace_spans` (which handles 413 splitting / single poison
    /// drops without going Offline). On transport unavailability the drained
    /// chunk re-queues at the front and the loop stops until recovery.
    pub async fn flush(&self) {
        loop {
            let cfg = self.config.load();
            let mut drained: VecDeque<RequestSpan> = {
                let mut batch = self.batch.lock().unwrap();
                if batch.spans.is_empty() {
                    return;
                }
                batch.drain_up_to(cfg.batch_size.max(1), cfg.max_batch_bytes)
            };
            let spans: Vec<OtlpSpan> = drained
                .iter()
                .map(|s| convert_span_to_otlp_span(s, cfg.max_attribute_bytes))
                .collect();
            match self
                .transport
                .send_trace_spans("boom-trace", env!("CARGO_PKG_VERSION"), spans)
                .await
            {
                Ok(()) => {}
                Err(err) => {
                    drained.drain(..err.processed());
                    let evicted = {
                        let mut batch = self.batch.lock().unwrap();
                        batch.requeue_front(drained, cfg.max_queue_size, cfg.max_queue_bytes)
                    };
                    if evicted > 0 {
                        self.transport.record_dropped(evicted as u64);
                    }
                    return;
                }
            }
        }
    }

    pub fn status_snapshot(&self) -> ExporterStatusSnapshot {
        self.transport.status_snapshot()
    }

    /// Manual probe via the transport's own client and live config.
    pub async fn probe(&self) -> ProbeResult {
        self.transport.probe().await
    }

    /// Signal the periodic flush task to exit cleanly after finishing any
    /// in-flight batch push (instead of aborting mid-POST and losing a
    /// drained batch).
    pub(crate) fn request_shutdown(&self) {
        self.shutdown_requested.store(true, Ordering::Release);
        self.shutdown_notify.notify_waiters();
    }

    /// Periodic flush loop. The interval is re-read from the live config
    /// every iteration — a `flush_interval_secs` change hot-applies without
    /// a task restart. While Offline, the tick probes instead of flushing;
    /// a successful probe transitions Online and drains the backlog.
    pub fn spawn_flush_task(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let me = self.clone();
        tokio::spawn(async move {
            loop {
                if me.shutdown_requested.load(Ordering::Acquire) {
                    break;
                }
                let secs = me.config.load().flush_interval_secs.max(1);
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(secs)) => {}
                    _ = me.flush_notify.notified(), if !me.transport.is_offline() => {}
                    _ = me.shutdown_notify.notified() => break,
                }
                if me.shutdown_requested.load(Ordering::Acquire) {
                    break;
                }
                if me.transport.is_offline() {
                    match me.transport.probe().await {
                        ProbeResult::Ok { latency_ms } => {
                            tracing::info!(latency_ms, "OTLP traces probe succeeded — back online");
                            me.flush().await;
                        }
                        ProbeResult::Fail { error } => {
                            tracing::debug!(error, "OTLP traces probe still failing");
                        }
                    }
                } else {
                    me.flush().await;
                }
            }
        })
    }
}

fn otlp_kv_string(key: &str, value: &str) -> OtlpKeyValue {
    OtlpKeyValue {
        key: key.to_string(),
        value: Some(AnyValue {
            value: Some(OtlpAnyValue::StringValue(value.to_string())),
        }),
        ..Default::default()
    }
}

fn otlp_kv_int(key: &str, value: i64) -> OtlpKeyValue {
    OtlpKeyValue {
        key: key.to_string(),
        value: Some(AnyValue {
            value: Some(OtlpAnyValue::IntValue(value)),
        }),
        ..Default::default()
    }
}

fn otlp_kv_double(key: &str, value: f64) -> OtlpKeyValue {
    OtlpKeyValue {
        key: key.to_string(),
        value: Some(AnyValue {
            value: Some(OtlpAnyValue::DoubleValue(value)),
        }),
        ..Default::default()
    }
}

fn otlp_kv_bool(key: &str, value: bool) -> OtlpKeyValue {
    OtlpKeyValue {
        key: key.to_string(),
        value: Some(AnyValue {
            value: Some(OtlpAnyValue::BoolValue(value)),
        }),
        ..Default::default()
    }
}

fn json_to_any_value(value: &serde_json::Value) -> AnyValue {
    let value = match value {
        serde_json::Value::Null => None,
        serde_json::Value::Bool(value) => Some(OtlpAnyValue::BoolValue(*value)),
        serde_json::Value::Number(value) => {
            if let Some(value) = value.as_i64() {
                Some(OtlpAnyValue::IntValue(value))
            } else {
                value.as_f64().map(OtlpAnyValue::DoubleValue)
            }
        }
        serde_json::Value::String(value) => Some(OtlpAnyValue::StringValue(value.clone())),
        serde_json::Value::Array(values) => Some(OtlpAnyValue::ArrayValue(ArrayValue {
            values: values.iter().map(json_to_any_value).collect(),
        })),
        serde_json::Value::Object(values) => Some(OtlpAnyValue::KvlistValue(KeyValueList {
            values: values
                .iter()
                .map(|(key, value)| OtlpKeyValue {
                    key: key.clone(),
                    value: Some(json_to_any_value(value)),
                    ..Default::default()
                })
                .collect(),
        })),
    };
    AnyValue { value }
}

/// Apply the OTLP per-attribute wire cap. Increments `dropped` when
/// truncation fires so the span's `dropped_attributes_count` reflects the
/// data loss (same semantics as promptlog's logs channel).
fn bound_attr_bytes(s: String, max_attribute_bytes: usize, dropped: &mut u32) -> String {
    if max_attribute_bytes == 0 || s.len() <= max_attribute_bytes {
        return s;
    }
    *dropped += 1;
    truncate_at_byte_boundary(s, max_attribute_bytes)
}

/// Convert a finalized `RequestSpan` into an OTLP `ResourceSpans` envelope.
/// Each gateway span is its own `ScopeSpans` so the InstrumentationScope
/// fields carry the gateway's name + version.
///
/// Attributes are dual-written (issue #49): the legacy `boom-gateway.*`
/// keys are kept, and the semconv-standard `gen_ai.*` / `http.*` /
/// `ai.gateway.*` names are added alongside from the span's structured
/// fields. Request params (`gen_ai.request.temperature` / `top_p` /
/// `top_k` / `max_tokens`) and usage (`gen_ai.usage.*`) arrive as regular
/// attributes stamped by the route layer (issue #57) and pass through
/// the bag loop unchanged. Span events: `ai.gateway.request.id`,
/// `ai.gateway.request.body` (latter only when body capture was on), one
/// `ai.gateway.upstream.attempt` per recorded attempt (capped at
/// `MAX_UPSTREAM_ATTEMPT_EVENTS`, excess in `dropped_events_count`), plus
/// the standard `exception` event on error spans.
///
/// `max_attribute_bytes` is the OTLP wire cap (OtlpConfig, 0 = unlimited):
/// string attributes longer than the cap are truncated and the span's
/// `dropped_attributes_count` is incremented. This is on top of the
/// capture-time `max_body_bytes` retention cap — wire payloads stay small
/// even when retention allows more.
pub fn convert_span_to_resource_spans(
    span: &RequestSpan,
    resource: &Resource,
    max_attribute_bytes: usize,
) -> ResourceSpans {
    let otlp_span = convert_span_to_otlp_span(span, max_attribute_bytes);
    ResourceSpans {
        resource: Some(resource.clone()),
        scope_spans: vec![ScopeSpans {
            scope: Some(InstrumentationScope {
                name: "boom-trace".to_string(),
                version: env!("CARGO_PKG_VERSION").to_string(),
                ..Default::default()
            }),
            spans: vec![otlp_span],
            ..Default::default()
        }],
        ..Default::default()
    }
}

/// Convert a finalized `RequestSpan` into a single OTLP `Span` without
/// duplicating the outer `ResourceSpans` / `ScopeSpans` envelope.
pub fn convert_span_to_otlp_span(
    span: &RequestSpan,
    max_attribute_bytes: usize,
) -> OtlpSpan {
    let mut otlp_attrs: Vec<OtlpKeyValue> = Vec::with_capacity(span.attributes.len() + 12);
    // Standard semantic-convention fields (legacy key + dual-write).
    otlp_attrs.push(otlp_kv_string("url.path", &span.api_path));
    otlp_attrs.push(otlp_kv_string("http.route", &span.api_path));
    otlp_attrs.push(otlp_kv_string("http.request.method", "POST"));
    otlp_attrs.push(otlp_kv_string(
        "gen_ai.operation.name",
        &operation_name(&span.api_path),
    ));
    otlp_attrs.push(otlp_kv_string("boom-gateway.request.id", &span.request_id));
    otlp_attrs.push(otlp_kv_string("boom-gateway.model", &span.model));
    otlp_attrs.push(otlp_kv_string("gen_ai.request.model", &span.model));
    if let Some(rm) = &span.response_model {
        otlp_attrs.push(otlp_kv_string("gen_ai.response.model", rm));
    }
    if let Some(provider) = &span.provider_type {
        otlp_attrs.push(otlp_kv_string("gen_ai.provider.name", provider));
    }
    otlp_attrs.push(otlp_kv_bool("boom-gateway.is_stream", span.is_stream));
    if span.is_stream {
        otlp_attrs.push(otlp_kv_bool("gen_ai.request.stream", true));
    }
    if let Some(did) = &span.deployment_id {
        otlp_attrs.push(otlp_kv_string("boom-gateway.deployment_id", did));
        otlp_attrs.push(otlp_kv_string("ai.gateway.target.deployment.id", did));
    }
    if span.is_stream {
        if let Some(ttft) = span.ttft_ms {
            otlp_attrs.push(otlp_kv_double(
                "gen_ai.response.time_to_first_chunk",
                ttft as f64 / 1000.0,
            ));
        }
    }
    if !span.trace_state.is_empty() {
        otlp_attrs.push(otlp_kv_string("boom-gateway.trace_state", &span.trace_state));
    }

    // Custom attributes from the span's attribute bag. Body attributes are
    // serialized as JSON string (the Arc<serde_json::Value> derefs) or, when
    // capture-time truncation fired, an already-truncated String. Both get
    // the wire cap applied here. Skip keys already added above (request.id /
    // model / is_stream etc.).
    let mut request_body_json: Option<String> = None;
    let mut dropped_attrs: u32 = 0;
    for (k, v) in &span.attributes {
        match v {
            SpanAttributeValue::String(s) => {
                let bounded = bound_attr_bytes(s.clone(), max_attribute_bytes, &mut dropped_attrs);
                otlp_attrs.push(otlp_kv_string(k, &bounded));
                if k == "boom-gateway.user.id" {
                    otlp_attrs.push(otlp_kv_string("user.id", &bounded));
                }
                if k == "boom-gateway.llm_request" {
                    request_body_json = Some(bounded);
                }
            }
            SpanAttributeValue::Int(n) => otlp_attrs.push(otlp_kv_int(k, *n)),
            SpanAttributeValue::Double(d) => otlp_attrs.push(otlp_kv_double(k, *d)),
            SpanAttributeValue::Bool(b) => otlp_attrs.push(otlp_kv_bool(k, *b)),
            SpanAttributeValue::Json(v) if STRUCTURED_JSON_KEYS.contains(&k.as_str()) => {
                otlp_attrs.push(OtlpKeyValue {
                    key: k.clone(),
                    value: Some(json_to_any_value(v)),
                    ..Default::default()
                });
            }
            SpanAttributeValue::Json(v) => {
                let s = serde_json::to_string(v).unwrap_or_default();
                if WIRE_CAP_EXEMPT_JSON_KEYS.contains(&k.as_str()) {
                    otlp_attrs.push(otlp_kv_string(k, &s));
                    continue;
                }
                let bounded = bound_attr_bytes(s, max_attribute_bytes, &mut dropped_attrs);
                otlp_attrs.push(otlp_kv_string(k, &bounded));
                if k == "boom-gateway.llm_request" {
                    // Move, don't clone — the KV above already owns its copy.
                    request_body_json = Some(bounded);
                }
            }
        }
    }

    let status_code = match span.status {
        boom_core::trace::SpanStatus::Unset => STATUS_CODE_UNSET,
        boom_core::trace::SpanStatus::Ok => STATUS_CODE_OK,
        boom_core::trace::SpanStatus::Error => STATUS_CODE_ERROR,
    };
    let status_msg = span.error_message.clone().unwrap_or_default();

    // Span events (issue #49): request identity + body at request time,
    // plus the standard `exception` event when the span errored.
    let mut events: Vec<OtlpEvent> = vec![OtlpEvent {
        time_unix_nano: span.start_time_unix_nano,
        name: "ai.gateway.request.id".to_string(),
        attributes: vec![otlp_kv_string("ai.gateway.request.id", &span.request_id)],
        dropped_attributes_count: 0,
    }];
    if let Some(body) = request_body_json {
        events.push(OtlpEvent {
            time_unix_nano: span.start_time_unix_nano,
            name: "ai.gateway.request.body".to_string(),
            attributes: vec![otlp_kv_string("ai.gateway.request.body", &body)],
            dropped_attributes_count: 0,
        });
    }
    // One event per provider attempt, stamped at span start so consumers can
    // order attempts against the request. Attempt bodies are NOT wire-cap
    // exempt: only the gen_ai message documents are.
    let dropped_events = span
        .upstream_attempts
        .len()
        .saturating_sub(MAX_UPSTREAM_ATTEMPT_EVENTS) as u32;
    for attempt in span.upstream_attempts.iter().take(MAX_UPSTREAM_ATTEMPT_EVENTS) {
        let mut event_attrs: Vec<OtlpKeyValue> = Vec::with_capacity(4);
        let mut event_dropped: u32 = 0;
        event_attrs.push(otlp_kv_int(
            "ai.gateway.upstream.attempt.number",
            i64::from(attempt.attempt),
        ));
        event_attrs.push(otlp_kv_string(
            "ai.gateway.upstream.attempt.provider",
            &attempt.provider,
        ));
        if let Some(body) = &attempt.request_body {
            let bounded = bound_attr_bytes(body.clone(), max_attribute_bytes, &mut event_dropped);
            event_attrs.push(otlp_kv_string(
                "ai.gateway.upstream.attempt.request_body",
                &bounded,
            ));
        }
        if let Some(body) = &attempt.response_body {
            let bounded = bound_attr_bytes(body.clone(), max_attribute_bytes, &mut event_dropped);
            event_attrs.push(otlp_kv_string(
                "ai.gateway.upstream.attempt.response_body",
                &bounded,
            ));
        }
        events.push(OtlpEvent {
            time_unix_nano: span.start_time_unix_nano,
            name: "ai.gateway.upstream.attempt".to_string(),
            attributes: event_attrs,
            dropped_attributes_count: event_dropped,
        });
    }
    if status_code == STATUS_CODE_ERROR {
        let error_type = span
            .error_type
            .as_deref()
            .filter(|error_type| !error_type.trim().is_empty())
            .unwrap_or("_OTHER");
        otlp_attrs.push(otlp_kv_string("error.type", error_type));
        if !status_msg.is_empty() {
            events.push(OtlpEvent {
                time_unix_nano: span.end_time_unix_nano,
                name: "exception".to_string(),
                attributes: vec![otlp_kv_string("exception.message", &status_msg)],
                dropped_attributes_count: 0,
            });
        }
    }

    OtlpSpan {
        trace_id: span.trace_id.to_vec(),
        span_id: span.span_id.to_vec(),
        trace_state: span.trace_state.clone(),
        parent_span_id: if span.parent_span_id.iter().any(|b| *b != 0) {
            span.parent_span_id.to_vec()
        } else {
            Vec::new()
        },
        flags: 1, // sampled
        name: "boom-gateway.request".to_string(),
        kind: 2, // SERVER
        start_time_unix_nano: span.start_time_unix_nano,
        end_time_unix_nano: span.end_time_unix_nano,
        attributes: otlp_attrs,
        dropped_attributes_count: dropped_attrs,
        events,
        dropped_events_count: dropped_events,
        links: Vec::new(),
        dropped_links_count: 0,
        status: Some(OtlpStatus {
            code: status_code,
            message: status_msg,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::parse_traceparent;
    use crate::span::UpstreamAttempt;

    fn make_span(req_id: &str) -> RequestSpan {
        let w3c = parse_traceparent(
            "00-0af76598164860bd9a43d7c1a31725ab-00f067aa0ba902b7-01",
        )
        .unwrap();
        let mut span = RequestSpan::new(
            req_id.to_string(),
            &w3c,
            "demo_model".to_string(),
            "/v1/chat/completions".to_string(),
            false,
            1_000_000_000,
            true,
        );
        span.finalize_ok(2_000_000_000);
        span
    }

    #[test]
    fn convert_span_emits_correct_trace_and_span_ids() {
        let span = make_span("r-1");
        let rs = convert_span_to_resource_spans(&span, &Resource::default(), 0);
        let scope = &rs.scope_spans[0];
        let otlp_span = &scope.spans[0];
        assert_eq!(otlp_span.trace_id.len(), 16);
        assert_eq!(otlp_span.trace_id[0], 0x0a);
        assert_eq!(otlp_span.span_id.len(), 8);
        assert!(!otlp_span.parent_span_id.is_empty());
        assert_eq!(otlp_span.start_time_unix_nano, 1_000_000_000);
        assert_eq!(otlp_span.end_time_unix_nano, 2_000_000_000);
        assert_eq!(otlp_span.status.as_ref().unwrap().code, STATUS_CODE_OK);
    }

    #[test]
    fn error_span_carries_status_message() {
        let w3c = parse_traceparent(
            "00-0af76598164860bd9a43d7c1a31725ab-00f067aa0ba902b7-01",
        )
        .unwrap();
        let mut span = RequestSpan::new(
            "r-2".to_string(),
            &w3c,
            "m".to_string(),
            "/p".to_string(),
            false,
            1_000,
            true,
        );
        span.finalize_error(2_000, "boom".to_string());
        let rs = convert_span_to_resource_spans(&span, &Resource::default(), 0);
        let otlp_span = &rs.scope_spans[0].spans[0];
        assert_eq!(otlp_span.status.as_ref().unwrap().code, STATUS_CODE_ERROR);
        assert_eq!(otlp_span.status.as_ref().unwrap().message, "boom");
    }

    #[test]
    fn body_attribute_serialized_as_json_string() {
        let w3c = parse_traceparent(
            "00-0af76598164860bd9a43d7c1a31725ab-00f067aa0ba902b7-01",
        )
        .unwrap();
        let mut span = RequestSpan::new(
            "r-3".to_string(),
            &w3c,
            "m".to_string(),
            "/p".to_string(),
            false,
            0,
            true,
        );
        span.set_llm_request(Arc::new(serde_json::json!({"messages": []})), 0, false);
        span.finalize_ok(1);
        let rs = convert_span_to_resource_spans(&span, &Resource::default(), 0);
        let otlp_span = &rs.scope_spans[0].spans[0];
        let req_attr = otlp_span
            .attributes
            .iter()
            .find(|a| a.key == "boom-gateway.llm_request")
            .expect("llm_request attribute present");
        let OtlpAnyValue::StringValue(s) =
            req_attr.value.as_ref().unwrap().value.as_ref().unwrap()
        else {
            panic!("body attribute should be string");
        };
        assert!(s.contains("messages"));
    }

    #[test]
    fn gen_ai_dual_write_attributes_present() {
        let mut span = make_span("r-dual");
        span.is_stream = true;
        span.set_deployment_id("dep-1".to_string());
        span.set_response_model("demo_model_actual".to_string());
        span.set_provider_type("demo_provider".to_string());
        span.set_ttft_ms(120);
        span.set_attribute(
            "boom-gateway.user.id",
            SpanAttributeValue::String("demo_user".to_string()),
        );
        // Request params + usage are stamped by the route layer (issue #57)
        // as regular attributes — the exporter passes them through.
        span.set_attribute("gen_ai.request.max_tokens", SpanAttributeValue::Int(4096));
        span.set_attribute("gen_ai.request.temperature", SpanAttributeValue::Double(0.7));
        span.set_attribute("gen_ai.request.top_p", SpanAttributeValue::Double(0.9));
        span.set_attribute("gen_ai.request.top_k", SpanAttributeValue::Int(40));
        span.set_attribute("gen_ai.usage.input_tokens", SpanAttributeValue::Int(120));
        span.set_attribute("gen_ai.usage.output_tokens", SpanAttributeValue::Int(80));
        span.set_attribute("gen_ai.usage.cache_read.input_tokens", SpanAttributeValue::Int(64));
        span.set_attribute("gen_ai.usage.cache_write.input_tokens", SpanAttributeValue::Int(32));
        span.set_attribute("gen_ai.usage.reasoning.output_tokens", SpanAttributeValue::Int(12));
        span.set_llm_request(Arc::new(serde_json::json!({"messages": [], "max_tokens": 4096})), 0, false);
        span.finalize_ok(3_000_000_000);
        let exp = TraceExporter::new(OtlpConfig::default()).unwrap();
        let rs = convert_span_to_resource_spans(&span, &exp.transport.resource(), 0);
        let otlp_span = &rs.scope_spans[0].spans[0];
        let keys: Vec<&str> = otlp_span.attributes.iter().map(|a| a.key.as_str()).collect();
        for expected in [
            "gen_ai.operation.name",
            "gen_ai.request.model",
            "gen_ai.response.model",
            "gen_ai.request.stream",
            "gen_ai.response.time_to_first_chunk",
            "ai.gateway.target.deployment.id",
            "gen_ai.request.max_tokens",
            "gen_ai.request.temperature",
            "gen_ai.request.top_p",
            "gen_ai.request.top_k",
            "gen_ai.usage.input_tokens",
            "gen_ai.usage.output_tokens",
            "gen_ai.usage.cache_read.input_tokens",
            "gen_ai.usage.cache_write.input_tokens",
            "gen_ai.provider.name",
            "gen_ai.usage.reasoning.output_tokens",
            "user.id",
            "http.route",
        ] {
            assert!(keys.contains(&expected), "missing dual-write key {expected}");
        }
        assert!(!keys.contains(&"gen_ai.usage.cache_creation.input_tokens"));
        // Doubles survive as OTLP DoubleValue (not stringified).
        let temp = otlp_span
            .attributes
            .iter()
            .find(|a| a.key == "gen_ai.request.temperature")
            .unwrap();
        assert!(matches!(
            temp.value.as_ref().unwrap().value.as_ref().unwrap(),
            OtlpAnyValue::DoubleValue(d) if (*d - 0.7).abs() < f64::EPSILON
        ));
        // Resource carries the shared transport identity (service.instance.id).
        let res_keys: Vec<&str> = rs
            .resource
            .as_ref()
            .unwrap()
            .attributes
            .iter()
            .map(|a| a.key.as_str())
            .collect();
        assert!(res_keys.contains(&"service.instance.id"));
        // Events: request.id (always) + request.body (capture_body was on).
        let event_names: Vec<&str> = otlp_span.events.iter().map(|e| e.name.as_str()).collect();
        assert!(event_names.contains(&"ai.gateway.request.id"));
        assert!(event_names.contains(&"ai.gateway.request.body"));
        assert!(!event_names.contains(&"exception"));
    }

    #[test]
    fn error_span_emits_exception_event_and_stable_error_type() {
        let w3c = parse_traceparent(
            "00-0af76598164860bd9a43d7c1a31725ab-00f067aa0ba902b7-01",
        )
        .unwrap();
        let mut span = RequestSpan::new(
            "r-err".to_string(),
            &w3c,
            "m".to_string(),
            "/p".to_string(),
            false,
            1_000,
            true,
        );
        span.set_error_type("upstream_error".to_string());
        span.finalize_error(2_000, "x".repeat(64));
        let rs = convert_span_to_resource_spans(&span, &Resource::default(), 0);
        let otlp_span = &rs.scope_spans[0].spans[0];
        let error_type = otlp_span
            .attributes
            .iter()
            .find(|a| a.key == "error.type")
            .expect("error.type present");
        let OtlpAnyValue::StringValue(s) =
            error_type.value.as_ref().unwrap().value.as_ref().unwrap()
        else {
            panic!("error.type should be string");
        };
        assert_eq!(s, "upstream_error");
        let exception = otlp_span
            .events
            .iter()
            .find(|e| e.name == "exception")
            .expect("exception event present");
        let msg = exception
            .attributes
            .iter()
            .find(|a| a.key == "exception.message")
            .unwrap();
        let OtlpAnyValue::StringValue(full) = msg.value.as_ref().unwrap().value.as_ref().unwrap()
        else {
            panic!("exception.message should be string");
        };
        assert_eq!(full.chars().count(), 64);
    }

    #[test]
    fn new_exporter_starts_online() {
        let exp = TraceExporter::new(OtlpConfig::default()).unwrap();
        let snap = exp.status_snapshot();
        assert_eq!(snap.status, "online");
    }

    #[test]
    fn enqueue_never_drops_while_queue_has_room() {
        // Structural no-loss check: enqueue doesn't consult the Online/
        // Offline state at all — offline only delays (re-queue on send
        // failure), so a fresh exporter with queue room keeps every span.
        let exp = TraceExporter::new(OtlpConfig::default()).unwrap();
        for i in 0..3 {
            exp.enqueue(make_span(&format!("r-{i}")));
        }
        let len = exp.batch.lock().unwrap().len();
        assert_eq!(len, 3);
        assert_eq!(exp.status_snapshot().dropped_count, 0);
    }

    #[test]
    fn wire_cap_truncates_body_and_sets_dropped_count() {
        let mut span = make_span("r-wire");
        // Retention cap 0 = unlimited, so the span holds the full Arc;
        // the wire cap must still bound what goes into the OTLP payload.
        span.set_llm_request(
            Arc::new(serde_json::json!({"prompt": "x".repeat(500)})),
            0,
            false,
        );
        let rs = convert_span_to_resource_spans(&span, &Resource::default(), 64);
        let otlp_span = &rs.scope_spans[0].spans[0];
        let req_attr = otlp_span
            .attributes
            .iter()
            .find(|a| a.key == "boom-gateway.llm_request")
            .expect("llm_request attribute present");
        let OtlpAnyValue::StringValue(s) =
            req_attr.value.as_ref().unwrap().value.as_ref().unwrap()
        else {
            panic!("body attribute should be string");
        };
        assert!(s.len() <= 64, "wire-capped body is {} bytes", s.len());
        assert!(otlp_span.dropped_attributes_count >= 1);
        // The request.body event reuses the bounded string — bounded too.
        let body_event = otlp_span
            .events
            .iter()
            .find(|e| e.name == "ai.gateway.request.body")
            .expect("request.body event present");
        let ev_attr = &body_event.attributes[0];
        let OtlpAnyValue::StringValue(ev) =
            ev_attr.value.as_ref().unwrap().value.as_ref().unwrap()
        else {
            panic!("event body should be string");
        };
        assert!(ev.len() <= 64);
    }

    fn event_attr<'a>(event: &'a OtlpEvent, key: &str) -> Option<&'a OtlpAnyValue> {
        event
            .attributes
            .iter()
            .find(|attribute| attribute.key == key)
            .and_then(|attribute| attribute.value.as_ref())
            .and_then(|value| value.value.as_ref())
    }

    #[test]
    fn attempt_events_emitted_one_per_upstream_attempt() {
        let mut span = make_span("r-attempts");
        span.record_upstream_attempts(vec![
            UpstreamAttempt {
                attempt: 1,
                provider: "demo_provider".to_string(),
                request_body: Some("req-a".to_string()),
                response_body: Some("err-a".to_string()),
            },
            UpstreamAttempt {
                attempt: 2,
                provider: "demo_provider".to_string(),
                request_body: Some("req-b".to_string()),
                response_body: Some("ok-b".to_string()),
            },
        ]);
        let rs = convert_span_to_resource_spans(&span, &Resource::default(), 0);
        let otlp_span = &rs.scope_spans[0].spans[0];
        let attempts: Vec<&OtlpEvent> = otlp_span
            .events
            .iter()
            .filter(|event| event.name == "ai.gateway.upstream.attempt")
            .collect();
        assert_eq!(attempts.len(), 2);
        assert_eq!(otlp_span.dropped_events_count, 0);
        for (event, (number, request, response)) in attempts.iter().zip([
            (1, "req-a", "err-a"),
            (2, "req-b", "ok-b"),
        ]) {
            assert_eq!(event.time_unix_nano, span.start_time_unix_nano);
            assert!(matches!(
                event_attr(event, "ai.gateway.upstream.attempt.number"),
                Some(OtlpAnyValue::IntValue(n)) if *n == number
            ));
            assert!(matches!(
                event_attr(event, "ai.gateway.upstream.attempt.provider"),
                Some(OtlpAnyValue::StringValue(p)) if p == "demo_provider"
            ));
            assert!(matches!(
                event_attr(event, "ai.gateway.upstream.attempt.request_body"),
                Some(OtlpAnyValue::StringValue(b)) if b == request
            ));
            assert!(matches!(
                event_attr(event, "ai.gateway.upstream.attempt.response_body"),
                Some(OtlpAnyValue::StringValue(b)) if b == response
            ));
            assert_eq!(event.dropped_attributes_count, 0);
        }
    }

    #[test]
    fn attempt_event_bodies_respect_wire_cap() {
        let mut span = make_span("r-attempt-cap");
        span.record_upstream_attempts(vec![UpstreamAttempt {
            attempt: 1,
            provider: "demo_provider".to_string(),
            request_body: Some("x".repeat(500)),
            response_body: None,
        }]);
        let rs = convert_span_to_resource_spans(&span, &Resource::default(), 64);
        let otlp_span = &rs.scope_spans[0].spans[0];
        let event = otlp_span
            .events
            .iter()
            .find(|event| event.name == "ai.gateway.upstream.attempt")
            .expect("attempt event present");
        let OtlpAnyValue::StringValue(body) =
            event_attr(event, "ai.gateway.upstream.attempt.request_body")
                .expect("request body present")
        else {
            panic!("attempt request body should be string");
        };
        assert!(body.len() <= 64, "attempt body is {} bytes", body.len());
        assert!(event.dropped_attributes_count >= 1);
        assert!(event_attr(event, "ai.gateway.upstream.attempt.response_body").is_none());
        // Attempt bodies are NOT wire-cap exempt: the span ingress cap only
        // covers the two gen_ai message keys.
        assert_eq!(otlp_span.dropped_attributes_count, 0);
    }

    #[test]
    fn attempt_events_overflow_sets_dropped_events_count() {
        let mut span = make_span("r-attempt-overflow");
        span.record_upstream_attempts(
            (1..=17)
                .map(|number| UpstreamAttempt {
                    attempt: number,
                    provider: "demo_provider".to_string(),
                    request_body: None,
                    response_body: None,
                })
                .collect(),
        );
        let rs = convert_span_to_resource_spans(&span, &Resource::default(), 0);
        let otlp_span = &rs.scope_spans[0].spans[0];
        assert_eq!(
            otlp_span
                .events
                .iter()
                .filter(|event| event.name == "ai.gateway.upstream.attempt")
                .count(),
            16
        );
        assert_eq!(otlp_span.dropped_events_count, 1);
    }

    #[test]
    fn batch_queue_byte_budget_drops_oldest() {
        let mut q = BatchQueue::default();
        // Each span ≈ 950 estimated bytes; budget 1000 → the second push
        // must evict the first.
        for i in 0..2 {
            let mut s = make_span(&format!("r-{i}"));
            s.set_llm_request(
                Arc::new(serde_json::json!({"prompt": "y".repeat(400)})),
                0,
                false,
            );
            let evicted = q.push(s, 10_000, 1_000);
            assert_eq!(evicted, usize::from(i > 0));
        }
        assert_eq!(q.len(), 1);
        assert!(q.bytes <= 1_000);
        // Count cap still enforced independently of the byte cap.
        let mut q2 = BatchQueue::default();
        let mut total = 0;
        for i in 0..3 {
            total += q2.push(make_span(&format!("c-{i}")), 2, 0);
        }
        assert_eq!(q2.len(), 2);
        assert_eq!(total, 1);
    }

    #[test]
    fn batch_queue_drain_up_to_chunks_and_keeps_bytes_consistent() {
        let mut q = BatchQueue::default();
        for i in 0..5 {
            q.push(make_span(&format!("r-{i}")), 100, 0);
        }
        let first = q.drain_up_to(2, 0);
        assert_eq!(first.len(), 2);
        assert_eq!(q.len(), 3);
        assert_eq!(
            q.bytes,
            q.spans.iter().map(|s| s.estimated_bytes()).sum::<usize>()
        );
        // Draining more than what remains takes exactly what's left.
        let rest = q.drain_up_to(10, 0);
        assert_eq!(rest.len(), 3);
        assert_eq!(q.bytes, 0);
        assert!(q.spans.is_empty());
    }

    #[test]
    fn batch_queue_requeue_front_preserves_order_and_evicts_newest() {
        // Failed-send batch re-queues at the FRONT; with caps over-run, the
        // NEWEST arrivals (back) give way, oldest-first order survives.
        let mut q = BatchQueue::default();
        for i in 0..3 {
            q.push(make_span(&format!("new-{i}")), 100, 0);
        }
        let drained: VecDeque<RequestSpan> =
            (0..3).map(|i| make_span(&format!("old-{i}"))).collect();
        let evicted = q.requeue_front(drained, 4, 0);
        assert_eq!(evicted, 2); // cap 4 → the 2 newest arrivals evicted
        let ids: Vec<&str> = q.spans.iter().map(|s| s.request_id.as_str()).collect();
        assert_eq!(ids, vec!["old-0", "old-1", "old-2", "new-0"]);
        assert_eq!(
            q.bytes,
            q.spans.iter().map(|s| s.estimated_bytes()).sum::<usize>()
        );
    }

    #[test]
    fn exporter_config_hot_swap_updates_transport() {
        let exp = TraceExporter::new(OtlpConfig {
            endpoint: "http://first".into(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(exp.status_snapshot().endpoint, "http://first");
        exp.update_config(OtlpConfig {
            endpoint: "http://second".into(),
            max_queue_size: 5,
            ..Default::default()
        });
        assert_eq!(exp.status_snapshot().endpoint, "http://second");
        assert_eq!(exp.config.load().max_queue_size, 5);
    }
}

#[cfg(test)]
mod genai_export_tests {
    use super::*;
    use crate::context::parse_traceparent;

    fn make_span(api_path: &str, is_stream: bool) -> RequestSpan {
        let w3c = parse_traceparent(
            "00-0af76598164860bd9a43d7c1a31725ab-00f067aa0ba902b7-01",
        )
        .unwrap();
        RequestSpan::new(
            "r-genai".to_string(),
            &w3c,
            "demo_model".to_string(),
            api_path.to_string(),
            is_stream,
            1_000,
            true,
        )
    }

    fn attr<'a>(rs: &'a ResourceSpans, key: &str) -> Option<&'a OtlpAnyValue> {
        rs.scope_spans[0].spans[0]
            .attributes
            .iter()
            .find(|attribute| attribute.key == key)
            .and_then(|attribute| attribute.value.as_ref())
            .and_then(|value| value.value.as_ref())
    }

    #[test]
    fn stream_flag_and_ttft_follow_actual_streaming() {
        let mut nonstream = make_span("/v1/chat/completions", false);
        nonstream.set_ttft_ms(250);
        let rs = convert_span_to_resource_spans(&nonstream, &Resource::default(), 0);
        assert!(attr(&rs, "gen_ai.request.stream").is_none());
        assert!(attr(&rs, "gen_ai.response.time_to_first_chunk").is_none());
        assert!(matches!(attr(&rs, "boom-gateway.is_stream"), Some(OtlpAnyValue::BoolValue(false))));

        let mut stream = make_span("/v1/chat/completions", true);
        stream.set_ttft_ms(250);
        let rs = convert_span_to_resource_spans(&stream, &Resource::default(), 0);
        assert!(matches!(attr(&rs, "gen_ai.request.stream"), Some(OtlpAnyValue::BoolValue(true))));
        assert!(matches!(attr(&rs, "gen_ai.response.time_to_first_chunk"), Some(OtlpAnyValue::DoubleValue(seconds)) if (*seconds - 0.25).abs() < f64::EPSILON));
    }

    #[test]
    fn provider_is_exported_only_when_present() {
        let mut span = make_span("/v1/chat/completions", false);
        span.set_provider_type("demo_provider".to_string());
        let rs = convert_span_to_resource_spans(&span, &Resource::default(), 0);
        assert!(matches!(attr(&rs, "gen_ai.provider.name"), Some(OtlpAnyValue::StringValue(provider)) if provider == "demo_provider"));

        let span = make_span("/v1/chat/completions", false);
        let rs = convert_span_to_resource_spans(&span, &Resource::default(), 0);
        assert!(attr(&rs, "gen_ai.provider.name").is_none());
    }

    #[test]
    fn error_type_defaults_to_other_even_without_message() {
        let mut span = make_span("/v1/chat/completions", false);
        span.finalize_error(2_000, String::new());
        let rs = convert_span_to_resource_spans(&span, &Resource::default(), 0);
        assert!(matches!(attr(&rs, "error.type"), Some(OtlpAnyValue::StringValue(error_type)) if error_type == "_OTHER"));
    }

    #[test]
    fn resource_environment_is_trimmed_and_optional() {
        for environment in [None, Some("".to_string()), Some(" \t\n".to_string())] {
            let exp = TraceExporter::new(OtlpConfig {
                environment,
                ..OtlpConfig::default()
            })
            .unwrap();
            let resource = exp.transport.resource();
            assert!(!resource.attributes.iter().any(|attribute| attribute.key == "deployment.environment.name"));
        }
        let exp = TraceExporter::new(OtlpConfig {
            environment: Some(" test ".to_string()),
            ..OtlpConfig::default()
        })
        .unwrap();
        let resource = exp.transport.resource();
        let environment = resource
            .attributes
            .iter()
            .find(|attribute| attribute.key == "deployment.environment.name")
            .and_then(|attribute| attribute.value.as_ref())
            .and_then(|value| value.value.as_ref());
        assert!(matches!(environment, Some(OtlpAnyValue::StringValue(value)) if value == "test"));
    }

    #[test]
    fn json_to_any_value_recursively_preserves_all_json_types() {
        let value = json_to_any_value(&serde_json::json!({
            "null": null,
            "bool": true,
            "int": 7,
            "double": 0.5,
            "string": "x",
            "array": [1, "two"],
            "object": {"nested": false}
        }));
        let Some(OtlpAnyValue::KvlistValue(object)) = value.value else {
            panic!("root must be a key-value list");
        };
        let fields: std::collections::HashMap<_, _> = object
            .values
            .iter()
            .map(|entry| (entry.key.as_str(), entry.value.as_ref().unwrap()))
            .collect();
        assert!(fields["null"].value.is_none());
        assert!(matches!(fields["bool"].value, Some(OtlpAnyValue::BoolValue(true))));
        assert!(matches!(fields["int"].value, Some(OtlpAnyValue::IntValue(7))));
        assert!(matches!(fields["double"].value, Some(OtlpAnyValue::DoubleValue(v)) if (v - 0.5).abs() < f64::EPSILON));
        assert!(matches!(fields["string"].value, Some(OtlpAnyValue::StringValue(ref v)) if v == "x"));
        assert!(matches!(fields["array"].value, Some(OtlpAnyValue::ArrayValue(_))));
        assert!(matches!(fields["object"].value, Some(OtlpAnyValue::KvlistValue(_))));
    }

    #[test]
    fn genai_messages_export_as_json_strings() {
        let mut span = make_span("/v1/chat/completions", false);
        span.set_structured_attribute("gen_ai.input.messages", serde_json::json!([{"role": "user", "parts": []}]));
        span.set_structured_attribute("gen_ai.output.messages", serde_json::json!([{"role": "assistant", "parts": []}]));
        span.set_response_finish_reasons(&["stop".to_string()]);
        let rs = convert_span_to_resource_spans(&span, &Resource::default(), 0);
        for (key, expected_role) in [("gen_ai.input.messages", "user"), ("gen_ai.output.messages", "assistant")] {
            match attr(&rs, key) {
                Some(OtlpAnyValue::StringValue(json)) => {
                    let messages: serde_json::Value = serde_json::from_str(json)
                        .unwrap_or_else(|error| panic!("{key} must contain JSON text: {error}"));
                    assert_eq!(messages[0]["role"], expected_role, "{key} JSON: {json}");
                }
                other => panic!("{key} must be an OTLP StringValue, got {other:?}"),
            }
        }
        assert!(matches!(attr(&rs, "gen_ai.response.finish_reasons"), Some(OtlpAnyValue::ArrayValue(_))), "gen_ai.response.finish_reasons must stay an OTLP array");
    }

    #[test]
    fn genai_messages_exempt_from_wire_cap_and_stay_valid_json() {
        let mut span = make_span("/v1/chat/completions", false);
        let big = serde_json::json!([{"role": "user", "parts": [
            {"type": "text", "content": "x".repeat(5000)}]}]);
        span.set_structured_attribute("gen_ai.input.messages", big.clone());
        // convert_message only reads "content", so the 5000-char text must arrive there.
        span.set_llm_request(
            Arc::new(serde_json::json!({"messages": [
                {"role": "user", "content": "x".repeat(5000)}]})),
            0,
            false,
        );
        let rs = convert_span_to_resource_spans(&span, &Resource::default(), 64);
        match attr(&rs, "gen_ai.input.messages") {
            Some(OtlpAnyValue::StringValue(json)) => {
                let parsed: serde_json::Value = serde_json::from_str(json)
                    .expect("messages must stay parseable JSON past the wire cap");
                assert_eq!(parsed[0]["parts"][0]["content"].as_str().unwrap().len(), 5000);
            }
            other => panic!("must be StringValue, got {other:?}"),
        }
        // legacy raw body keeps the cap
        let raw = match attr(&rs, "boom-gateway.llm_request") {
            Some(OtlpAnyValue::StringValue(s)) => s.clone(),
            other => panic!("raw body must stay capped StringValue: {other:?}"),
        };
        assert!(raw.len() <= 64);
    }

    #[test]
    fn batch_queue_drain_respects_max_batch_bytes_and_always_makes_progress() {
        let mut q = BatchQueue::default();
        for i in 0..4 {
            let mut s = make_span("/v1/chat/completions", false);
            s.request_id = format!("r-{i}");
            s.set_llm_request(
                Arc::new(serde_json::json!({"msg": "x".repeat(1000)})),
                0,
                false,
            );
            q.push(s, 100, 10 * 1024 * 1024);
        }
        let one_span_bytes = q.spans.front().unwrap().estimated_bytes();
        // Cap allows 2 spans per batch.
        let b1 = q.drain_up_to(512, one_span_bytes * 2);
        assert_eq!(b1.len(), 2);
        let b2 = q.drain_up_to(512, one_span_bytes * 2);
        assert_eq!(b2.len(), 2);
        assert!(q.spans.is_empty());
        assert_eq!(q.bytes, 0);

        // Even when a single span exceeds max_batch_bytes, drain takes 1 to prevent deadlock.
        let mut big = make_span("/v1/chat/completions", false);
        big.set_llm_request(
            Arc::new(serde_json::json!({"msg": "x".repeat(4000)})),
            0,
            false,
        );
        q.push(big, 100, 10 * 1024 * 1024);
        let b3 = q.drain_up_to(512, 100);
        assert_eq!(b3.len(), 1);
        assert_eq!(q.bytes, 0);
    }

    #[tokio::test]
    async fn flush_task_wakes_immediately_when_batch_threshold_reached() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = hits.clone();
        let srv = tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                hits_srv.fetch_add(1, Ordering::SeqCst);
                let _ = sock
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
            }
        });

        let exp = TraceExporter::new(OtlpConfig {
            enabled: true,
            endpoint: format!("http://{addr}"),
            batch_size: 2,
            flush_interval_secs: 60, // long sleep — must wake via Notify!
            ..Default::default()
        })
        .unwrap();
        let handle = exp.spawn_flush_task();

        let started = std::time::Instant::now();
        exp.enqueue(make_span("/v1/chat/completions", false));
        exp.enqueue(make_span("/v1/chat/completions", false));

        tokio::time::timeout(Duration::from_secs(2), srv)
            .await
            .expect("flush task must wake immediately on batch_size threshold")
            .unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert!(started.elapsed() < Duration::from_secs(2));
        handle.abort();
    }
}
