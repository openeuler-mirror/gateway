//! OTLP logs channel — a disk-cursor consumer of the segment store.
//!
//! The exporter does NOT sit in the write path. Entries flow into the
//! segment store exactly as before (channel → spill → segments); this
//! module runs a background task that walks the store **oldest → newest
//! from a persistent cursor**, converts each entry to an OTLP
//! `LogRecord`, and pushes batches through the shared `boom-otlp`
//! transport.
//!
//! # Why a disk cursor
//!
//! The previous design forked every entry into an in-memory queue
//! (bounded at `max_queue_bytes`, 64MB default) at enqueue time and
//! **dropped** entries whenever the collector was slow or offline —
//! "能推则推，不能推则丢弃", with the local segments as the only durable
//! record. That bounded memory by shedding data.
//!
//! The local segments ARE the buffer. Reading from disk after the write
//! means:
//!
//! - **No-loss by construction**: a slow or offline collector pauses the
//!   cursor instead of discarding data. Nothing is held in memory ahead
//!   of export — the loss bounds are the retention policy aging a
//!   segment before the cursor reached it (retention-outran-export,
//!   logged as a cursor jump) and the backfill window below (a policy
//!   drop, also logged).
//! - **Constant memory**: peak = one decoded entry + one converted
//!   batch (entry counts bounded by `batch_size`, attribute bytes by
//!   `max_attribute_bytes`). No 64MB queue; nothing proportional to the
//!   backlog.
//! - **Shutdown is free**: exported position == cursor file; a restart
//!   resumes where it left off. No final flush, no drain-on-exit.
//!
//! # Ordering & durability
//!
//! The cursor advances (and is persisted) only after a successful push —
//! at-least-once: a crash between push and cursor persist re-exports a
//! batch, which OTLP collectors tolerate. Data not yet fsynced by the
//! writer follows the segment store's own group-commit window (≤1s).
//! Entries become cursor-visible when the writer flushes them into a
//! block (≤250ms tick), so export lag behind capture is bounded by the
//! flush cadence plus the flush interval.
//!
//! # First boot
//!
//! No cursor file → initialize at the tail of all known data ("export
//! everything from now on"). Pre-existing history is not replayed on
//! first enable — the deleted `replay.rs` tool did explicit backfills;
//! resuming from the persisted cursor is the steady-state contract.
//!
//! # Backfill window
//!
//! The cursor never trails more than `BUILTIN_BACKFILL_WINDOW_SECS` (1h)
//! behind live time. One rule bounds every gap shape — switch-off,
//! transport-offline, process downtime: on resume the cursor is clamped
//! forward to the window edge (whole sealed segments skipped via
//! registry time ranges, the boundary/active segment's old prefix
//! frame-filtered), so a re-enable after days of disconnection exports
//! at most the last hour instead of flooding the collector with the full
//! backlog. Gaps shorter than the window backfill completely — that is
//! the point of the window: flap-tolerance without an unbounded replay.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use chrono::DateTime;
use opentelemetry_proto::tonic::common::v1::{
    any_value::Value as OtlpAnyValue, AnyValue, InstrumentationScope,
    KeyValue as OtlpKeyValue, KeyValueList,
};
use opentelemetry_proto::tonic::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
use opentelemetry_proto::tonic::resource::v1::Resource;
use sha2::{Digest, Sha256};

use boom_core::trace::{trace_id_from_traceparent, synthetic_trace_id, ProbeResult};
use boom_otlp::OtlpTransport;

use crate::config::{OtlpConfig, PromptLogConfig, BUILTIN_BACKFILL_WINDOW_SECS};
use crate::entry::{LogPhase, PromptLogEntry};
use crate::store::{ExportCursor, ExportWalk, SegmentStore};

/// Severity numbers (OTel spec): INFO=9, WARN=13, ERROR=17. The producer maps
/// HTTP status → severity; missing status defaults to INFO.
fn severity_for(status: Option<i32>, phase: LogPhase) -> i32 {
    match phase {
        LogPhase::Request => 9, // INFO — ingress is always informational
        LogPhase::Response => match status {
            Some(s) if (200..300).contains(&s) => 9,  // INFO
            Some(s) if (400..500).contains(&s) => 13, // WARN
            Some(_) => 17, // ERROR (5xx)
            None => 9, // unknown status — assume OK
        },
    }
}

fn severity_text(status: Option<i32>, phase: LogPhase) -> &'static str {
    match severity_for(status, phase) {
        s if s <= 9 => "INFO",
        s if s <= 13 => "WARN",
        _ => "ERROR",
    }
}

/// Hash a request_id + phase into a deterministic 8-byte span id. The phase
/// discriminates request vs response records so they're not identical.
/// (The trace id half of this pair is shared with the traces channel —
/// `boom_core::trace::synthetic_trace_id` — so backend JOINs work.)
fn synthetic_span_id(request_id: &str, phase: LogPhase) -> [u8; 8] {
    let mut hasher = Sha256::new();
    hasher.update(request_id.as_bytes());
    match phase {
        LogPhase::Request => hasher.update(b"request"),
        LogPhase::Response => hasher.update(b"response"),
    }
    let digest = hasher.finalize();
    let mut out = [0u8; 8];
    out.copy_from_slice(&digest[..8]);
    out
}

/// Truncate a small string value to `max_bytes` (UTF-8 boundary aware).
/// Used for header values; the large bodies go through
/// `boom_otlp::bounded_json_string` instead (O(cap), not O(document)).
fn truncate_to_bytes(s: String, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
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

fn otlp_kv_bool(key: &str, value: bool) -> OtlpKeyValue {
    OtlpKeyValue {
        key: key.to_string(),
        value: Some(AnyValue {
            value: Some(OtlpAnyValue::BoolValue(value)),
        }),
        ..Default::default()
    }
}

fn otlp_kv_kvlist(key: &str, pairs: Vec<OtlpKeyValue>) -> OtlpKeyValue {
    OtlpKeyValue {
        key: key.to_string(),
        value: Some(AnyValue {
            value: Some(OtlpAnyValue::KvlistValue(KeyValueList { values: pairs })),
        }),
        ..Default::default()
    }
}

/// Convert one prompt log entry into a single OTLP LogRecord wrapped in the
/// outer ResourceLogs/ScopeLogs envelopes so the cursor task packs many of
/// them into one `ExportLogsServiceRequest`.
///
/// Pure: no I/O, no time-dependent side effects (timestamps come from the
/// entry's RFC3339 field). Large bodies are serialized directly into the
/// attribute byte cap — a multi-MB captured body costs O(cap), never a
/// full-size intermediate string. The `Resource` comes from the shared
/// transport (uniform service identity across both channels).
#[allow(clippy::too_many_lines)]
pub fn convert_entry_to_log_records(
    entry: &PromptLogEntry,
    resource: &Resource,
    max_attribute_bytes: usize,
) -> ResourceLogs {
    let record = convert_entry_to_log_record(entry, max_attribute_bytes);
    ResourceLogs {
        resource: Some(resource.clone()),
        scope_logs: vec![ScopeLogs {
            scope: Some(InstrumentationScope {
                name: "boom-promptlog".to_string(),
                version: env!("CARGO_PKG_VERSION").to_string(),
                ..Default::default()
            }),
            log_records: vec![record],
            ..Default::default()
        }],
        ..Default::default()
    }
}

/// Convert one prompt log entry into a single OTLP `LogRecord` without
/// duplicating the outer `ResourceLogs` / `ScopeLogs` envelope.
#[allow(clippy::too_many_lines)]
pub fn convert_entry_to_log_record(
    entry: &PromptLogEntry,
    max_attribute_bytes: usize,
) -> LogRecord {
    let trace_id = entry
        .trace_id
        .as_deref()
        .and_then(trace_id_from_traceparent)
        .unwrap_or_else(|| synthetic_trace_id(&entry.request_id));
    let span_id = synthetic_span_id(&entry.request_id, entry.phase);

    // Body — one-line summary. Easy to skim in a log viewer.
    let body_summary = match entry.phase {
        LogPhase::Request => format!(
            "REQ {} {} model={}",
            entry.api_path, entry.request_id, entry.model
        ),
        LogPhase::Response => {
            let sc = entry
                .status_code
                .map(|s| s.to_string())
                .unwrap_or_else(|| "?".into());
            format!(
                "RESP {} {} model={} ({}ms, {})",
                entry.api_path,
                entry.request_id,
                entry.model,
                entry.duration_ms.unwrap_or(0),
                sc,
            )
        }
    };

    // Convert timestamp RFC3339 → unix nanos.
    let time_unix_nano = entry
        .timestamp
        .parse::<DateTime<chrono::Utc>>()
        .ok()
        .and_then(|dt| dt.timestamp_nanos_opt())
        .map(|n| n as u64)
        .unwrap_or(0);

    // Build attributes. Some are large (request/response/raw_upstream);
    // serialize them straight into the byte cap and count drops.
    let mut attrs: Vec<OtlpKeyValue> = Vec::new();
    let mut dropped_attributes_count: u32 = 0;

    // Standard semantic-convention HTTP fields.
    attrs.push(otlp_kv_string("url.path", &entry.api_path));
    attrs.push(otlp_kv_string("http.request.method", "POST"));
    if let Some(sc) = entry.status_code {
        attrs.push(otlp_kv_int("http.response.status_code", sc as i64));
    }
    if let Some(ip) = &entry.client_ip {
        attrs.push(otlp_kv_string("client.address", ip));
    }
    if let Some(d) = &entry.duration_ms {
        attrs.push(otlp_kv_int("duration_ms", *d as i64));
    }

    // Custom prompt_log.* fields.
    attrs.push(otlp_kv_string(
        "prompt_log.phase",
        match entry.phase {
            LogPhase::Request => "request",
            LogPhase::Response => "response",
        },
    ));
    attrs.push(otlp_kv_string("prompt_log.request_id", &entry.request_id));
    attrs.push(otlp_kv_string("prompt_log.key_hash", &entry.key_hash));
    if let Some(t) = &entry.team_alias {
        attrs.push(otlp_kv_string("prompt_log.team_alias", t));
    }
    if let Some(alias) = &entry.key_alias {
        attrs.push(otlp_kv_string("prompt_log.key_alias", alias));
    }
    attrs.push(otlp_kv_string("prompt_log.model", &entry.model));
    attrs.push(otlp_kv_bool("prompt_log.is_stream", entry.is_stream));
    if let Some(c) = &entry.error_code {
        attrs.push(otlp_kv_string("prompt_log.error_code", c));
    }
    if let Some(m) = &entry.error_message {
        attrs.push(otlp_kv_string("prompt_log.error_message", m));
    }

    // Large bodies — serialize directly into the cap (O(cap)).
    if let Some(req) = &entry.request {
        let (s, truncated) = boom_otlp::bounded_json_string(req, max_attribute_bytes);
        if truncated {
            dropped_attributes_count += 1;
        }
        attrs.push(otlp_kv_string("prompt_log.request", &s));
    }
    if let Some(resp) = &entry.response {
        let (s, truncated) = boom_otlp::bounded_json_string(resp, max_attribute_bytes);
        if truncated {
            dropped_attributes_count += 1;
        }
        attrs.push(otlp_kv_string("prompt_log.response", &s));
    }
    if let Some(raw) = &entry.raw_upstream_response {
        let (s, truncated) = boom_otlp::bounded_json_string(raw, max_attribute_bytes);
        if truncated {
            dropped_attributes_count += 1;
        }
        attrs.push(otlp_kv_string("prompt_log.raw_upstream_response", &s));
    }
    // Note: bg_request / raw_response are deliberately NOT exported over
    // OTLP — they are forensic fields that only make sense at full size in
    // the local segment sink.

    // Headers — emit as a nested kvlist attribute. Each header value is also
    // subject to truncation.
    if let Some(headers) = &entry.headers {
        let mut pairs: Vec<OtlpKeyValue> = Vec::with_capacity(headers.len());
        for (k, v) in headers.iter() {
            let v = truncate_to_bytes(v.clone(), max_attribute_bytes);
            pairs.push(otlp_kv_string(k, &v));
        }
        attrs.push(otlp_kv_kvlist("prompt_log.headers", pairs));
    }

    LogRecord {
        time_unix_nano,
        observed_time_unix_nano: time_unix_nano,
        severity_number: severity_for(entry.status_code, entry.phase),
        severity_text: severity_text(entry.status_code, entry.phase).to_string(),
        body: Some(AnyValue {
            value: Some(OtlpAnyValue::StringValue(body_summary)),
        }),
        attributes: attrs,
        dropped_attributes_count,
        flags: 1, // trace flags: sampled
        trace_id: trace_id.to_vec(),
        span_id: span_id.to_vec(),
        ..Default::default()
    }
}

// ─────────────────────────────────────────────────────────────────
// Cursor task
// ─────────────────────────────────────────────────────────────────

/// Spawn the OTLP logs cursor task. Runs until the process exits —
/// the segment store is the buffer, so shutdown never needs to flush
/// anything; the persisted cursor IS the resume point.
pub fn spawn_otlp_cursor(
    store: Arc<SegmentStore>,
    config: Arc<ArcSwap<PromptLogConfig>>,
    transport: Arc<OtlpTransport>,
) -> tokio::task::JoinHandle<()> {
    // Cursor file pinned to the store's directory at spawn: a mid-flight
    // `dir` config change keeps the walk covering segments from both
    // directories (they stay in the registry) while the cursor file
    // stays where it started.
    let cursor_path = {
        let dir = store.current_dir();
        dir.join("otlp_cursor.json")
    };
    tokio::spawn(async move {
        cursor_loop(store, config, transport, cursor_path).await;
    })
}

async fn cursor_loop(
    store: Arc<SegmentStore>,
    config: Arc<ArcSwap<PromptLogConfig>>,
    transport: Arc<OtlpTransport>,
    cursor_path: PathBuf,
) {
    let mut cursor = load_cursor(&cursor_path).unwrap_or_else(|| store.export_origin());
    tracing::info!(
        segment = %cursor.stem,
        offset = cursor.offset,
        endpoint = %transport.config().endpoint,
        "OTLP logs cursor task started"
    );

    loop {
        let otlp: OtlpConfig = config.load().otlp.clone();

        // Per-signal toggle (hot): off pauses the cursor — entries stay
        // eligible, export resumes from the same position on re-enable.
        if !otlp.enabled {
            tokio::time::sleep(Duration::from_secs(1)).await;
            continue;
        }

        // Offline: probe (bounded, single attempt) instead of pushing.
        // Recovery falls through to a push on the same iteration.
        if transport.is_offline() {
            match transport.probe().await {
                ProbeResult::Ok { .. } => {}
                ProbeResult::Fail { .. } => {
                    tokio::time::sleep(Duration::from_secs(otlp.flush_interval_secs.max(1))).await;
                    continue;
                }
            }
        }

        // Backfill window: the cursor never trails more than the window
        // behind live time. One rule bounds every gap shape — switch-off,
        // transport-offline, process downtime — so a re-enable after days
        // of disconnection exports at most the last window of data instead
        // of flooding the collector with the full backlog. Whole sealed
        // segments are skipped via registry time ranges (no decoding); the
        // boundary/active segment's old prefix is frame-filtered by the
        // walk below.
        let cutoff_ms =
            chrono::Utc::now().timestamp_millis() - (BUILTIN_BACKFILL_WINDOW_SECS as i64) * 1000;
        if let Some((jumped_to, skipped_records)) =
            store.clamp_cursor_to_window_with_count(&cursor, cutoff_ms)
        {
            transport.record_dropped(skipped_records);
            tracing::warn!(
                from_segment = %cursor.stem,
                to_segment = %jumped_to.stem,
                skipped_records,
                window_secs = BUILTIN_BACKFILL_WINDOW_SECS,
                "OTLP logs backfill window clamp — skipping backlog older than the window"
            );
            cursor = jumped_to;
            persist_cursor(&cursor_path, &cursor);
        }

        // Read + convert off the async runtime. Peak memory = one decoded
        // entry (walk decodes frame-by-frame and drops each entry after
        // conversion) + the bounded converted batch (bounded by both
        // `batch_size` and `max_batch_bytes`).
        let read = {
            let store = store.clone();
            let cursor = cursor.clone();
            let batch_size = otlp.batch_size.max(1);
            let max_batch_bytes = otlp.max_batch_bytes;
            let max_attribute_bytes = otlp.max_attribute_bytes;
            tokio::task::spawn_blocking(move || {
                let mut records = Vec::new();
                let mut positions = Vec::new();
                let mut batch_bytes: usize = 0;
                let mut hit_byte_limit = false;
                let walk: ExportWalk =
                    store.walk_with_positions(&cursor, batch_size, Some(cutoff_ms), |entry, pos| {
                        let rec = convert_entry_to_log_record(entry, max_attribute_bytes);
                        let rec_bytes = boom_otlp::log_record_encoded_len(&rec);
                        if max_batch_bytes > 0
                            && !records.is_empty()
                            && batch_bytes + rec_bytes > max_batch_bytes
                        {
                            hit_byte_limit = true;
                            return false;
                        }
                        batch_bytes += rec_bytes;
                        positions.push(pos.clone());
                        records.push(rec);
                        true
                    });
                (records, positions, walk, hit_byte_limit)
            })
            .await
        };
        let (records, positions, walk, hit_byte_limit) = match read {
            Ok(tuple) => tuple,
            Err(e) => {
                tracing::warn!(error = %e, "OTLP logs read task panicked; retrying");
                tokio::time::sleep(Duration::from_secs(otlp.flush_interval_secs.max(1))).await;
                continue;
            }
        };

        if walk.skipped_old > 0 {
            transport.record_dropped(walk.skipped_old as u64);
            tracing::info!(
                skipped = walk.skipped_old,
                window_secs = BUILTIN_BACKFILL_WINDOW_SECS,
                "OTLP logs backfill window: skipped records older than the window"
            );
        }

        if let Some(from) = &walk.jumped_from {
            // Retention deleted the cursor's segment (and possibly older
            // ones) before export reached them — account at least one drop
            // so `dropped_count` surfaces the retention gap to operators.
            transport.record_dropped(1);
            let _ = from;
        }

        if records.is_empty() {
            // The window filter may still have advanced the cursor past
            // skipped-old frames — persist it or every iteration would
            // re-decode the same old prefix.
            if walk.cursor != cursor {
                cursor = walk.cursor;
                persist_cursor(&cursor_path, &cursor);
            }
            // Caught up — hold position and wait for the writer's next
            // flush. Export lag behind capture is bounded by the writer's
            // 250ms flush tick plus this interval.
            tokio::time::sleep(Duration::from_secs(otlp.flush_interval_secs.max(1))).await;
            continue;
        }

        match transport
            .send_log_records("boom-promptlog", env!("CARGO_PKG_VERSION"), records)
            .await
        {
            Ok(()) => {
                cursor = walk.cursor;
                persist_cursor(&cursor_path, &cursor);
                if !hit_byte_limit && walk.consumed < otlp.batch_size.max(1) {
                    // Drained the available backlog — fall through to the
                    // empty-batch pacing next iteration.
                    tokio::time::sleep(Duration::from_secs(otlp.flush_interval_secs.max(1))).await;
                }
                // Full batch (by count or byte cap) consumed: loop immediately
                // and keep draining at push throughput until caught up.
            }
            Err(err) => {
                if err.processed() > 0 {
                    cursor = positions[err.processed()].clone();
                    persist_cursor(&cursor_path, &cursor);
                }
                // Sleep one flush interval before probing so a probe-200 /
                // send-error mismatch can never spin in a zero-backoff loop.
                tokio::time::sleep(Duration::from_secs(otlp.flush_interval_secs.max(1))).await;
            }
        }
    }
}

/// Load the persisted cursor. Absent/invalid → `None` → caller initializes
/// at the export origin.
fn load_cursor(path: &std::path::Path) -> Option<ExportCursor> {
    let s = std::fs::read_to_string(path).ok()?;
    let v: serde_json::Value = serde_json::from_str(&s).ok()?;
    Some(ExportCursor {
        stem: v.get("segment")?.as_str()?.to_string(),
        offset: v.get("offset")?.as_u64()?,
    })
}

/// Persist the cursor atomically (tmp + rename). A torn write never
/// corrupts the previous position; a lost file costs a re-export of one
/// batch (at-least-once), never data loss.
fn persist_cursor(path: &std::path::Path, cursor: &ExportCursor) {
    let tmp = path.with_extension("json.tmp");
    let body = serde_json::json!({"segment": cursor.stem, "offset": cursor.offset});
    let write = || -> std::io::Result<()> {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(body.to_string().as_bytes())?;
        f.write_all(b"\n")?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    };
    if let Err(e) = write() {
        tracing::warn!(path = ?path, error = %e, "OTLP cursor persist failed (resume will re-export the last batch)");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entry::error_code;
    use std::collections::HashMap;

    fn make_request_entry(id: &str, trace_id: Option<String>) -> PromptLogEntry {
        PromptLogEntry::new_request(
            id,
            trace_id,
            "kh",
            Some("acct bob"),
            Some("team-a"),
            "gpt-4",
            "/v1/chat/completions",
            true,
            Arc::new(serde_json::json!({"messages": [{"role": "user", "content": "hi"}]})),
            Some("127.0.0.1"),
            Some(HashMap::from([
                ("x-trace-id".to_string(), "trace-1".to_string()),
            ])),
        )
    }

    fn test_resource() -> Resource {
        Resource {
            attributes: vec![otlp_kv_string("service.name", "boom-gateway")],
            ..Default::default()
        }
    }

    #[test]
    fn convert_exports_key_alias_in_both_phases() {
        let req = make_request_entry("req-acct", None);
        assert_eq!(req.key_alias.as_deref(), Some("acct bob"));

        let resource = test_resource();
        for (phase, entry) in [
            ("request", req.clone()),
            ("response", PromptLogEntry::new_response_from(&req)),
        ] {
            let rl = convert_entry_to_log_records(&entry, &resource, 4096);
            let rec = &rl.scope_logs[0].log_records[0];
            let attr = rec
                .attributes
                .iter()
                .find(|a| a.key == "prompt_log.key_alias")
                .and_then(|a| a.value.as_ref())
                .and_then(|v| v.value.as_ref())
                .unwrap_or_else(|| panic!("{phase} entry must export prompt_log.key_alias"));
            let OtlpAnyValue::StringValue(s) = attr else {
                panic!("{phase} key_alias must be a string attribute");
            };
            assert_eq!(s, "acct bob", "{phase} entry carries the key alias");
        }
    }

    #[test]
    fn convert_omits_key_alias_when_absent() {
        let mut entry = make_request_entry("req-noalias", None);
        entry.key_alias = None;
        let rl = convert_entry_to_log_records(&entry, &test_resource(), 4096);
        let rec = &rl.scope_logs[0].log_records[0];
        assert!(
            rec.attributes
                .iter()
                .all(|a| a.key != "prompt_log.key_alias"),
            "absent key_alias must not emit an empty attribute"
        );
    }

    #[test]
    fn convert_request_entry_emits_info_severity_with_trace_id_and_span_id() {
        let entry = make_request_entry("req-1", None);
        let rl = convert_entry_to_log_records(&entry, &test_resource(), 4096);
        let scope = &rl.scope_logs[0];
        let rec = &scope.log_records[0];

        assert_eq!(rec.severity_number, 9);
        assert_eq!(rec.severity_text, "INFO");
        let body = rec.body.as_ref().unwrap();
        let OtlpAnyValue::StringValue(s) = body.value.as_ref().unwrap() else {
            panic!("body should be a string");
        };
        assert!(s.contains("REQ"));
        assert!(s.contains("req-1"));

        // Synthetic trace_id: 16 bytes, same derivation the traces channel
        // uses for the same request id.
        assert_eq!(rec.trace_id, synthetic_trace_id("req-1").to_vec());
        assert_eq!(rec.span_id.len(), 8);

        let keys: Vec<&str> = rec.attributes.iter().map(|a| a.key.as_str()).collect();
        assert!(keys.contains(&"prompt_log.phase"));
        assert!(keys.contains(&"prompt_log.request_id"));
        assert!(keys.contains(&"url.path"));
        assert!(keys.contains(&"prompt_log.headers"));
        assert_eq!(rec.dropped_attributes_count, 0);
    }

    #[test]
    fn convert_response_entry_uses_severity_from_status() {
        let req = make_request_entry("req-2", None);
        let mut resp = PromptLogEntry::new_response_from(&req);
        resp.set_status(500, 1500);
        resp.set_response(Arc::new(serde_json::json!({"choices": []})));
        resp.set_error(error_code::UPSTREAM_ERROR, "boom".to_string());

        let resource = test_resource();
        let rl = convert_entry_to_log_records(&resp, &resource, 4096);
        let rec = &rl.scope_logs[0].log_records[0];

        // 5xx → ERROR=17
        assert_eq!(rec.severity_number, 17);
        assert_eq!(rec.severity_text, "ERROR");
        // Trace id matches between request and response (same request_id).
        let req_rl = convert_entry_to_log_records(&req, &resource, 4096);
        let req_rec = &req_rl.scope_logs[0].log_records[0];
        assert_eq!(req_rec.trace_id, rec.trace_id);
        // Span ids differ (phase-scoped).
        assert_ne!(req_rec.span_id, rec.span_id);
    }

    #[test]
    fn traceparent_parsed_into_native_trace_id() {
        let tp = "00-0af76598164860bd9a43d7c1a31725ab-00f067aa0ba902b7-01";
        let entry = make_request_entry("req-3", Some(tp.to_string()));
        let rl = convert_entry_to_log_records(&entry, &test_resource(), 4096);
        let rec = &rl.scope_logs[0].log_records[0];
        assert_eq!(rec.trace_id[0], 0x0a);
        assert_eq!(rec.trace_id[15], 0xab);
    }

    #[test]
    fn large_body_is_bounded_with_dropped_count() {
        let mut entry = make_request_entry("req-4", None);
        entry.request = Some(Arc::new(
            serde_json::json!({"messages": [{"role": "user", "content": "x".repeat(512 * 1024)}]}),
        ));
        let rl = convert_entry_to_log_records(&entry, &test_resource(), 2048);
        let rec = &rl.scope_logs[0].log_records[0];
        let req_attr = rec
            .attributes
            .iter()
            .find(|a| a.key == "prompt_log.request")
            .and_then(|a| a.value.as_ref())
            .and_then(|v| v.value.as_ref())
            .unwrap();
        let OtlpAnyValue::StringValue(s) = req_attr else {
            panic!("request attr should be a string");
        };
        assert!(s.len() <= 2048, "bounded serialization must respect the cap");
        assert_eq!(rec.dropped_attributes_count, 1);
    }

    #[test]
    fn cursor_roundtrip_and_default_origin() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("otlp_cursor.json");
        let c = ExportCursor {
            stem: "gw-1-1730000000-000001".to_string(),
            offset: 1234,
        };
        persist_cursor(&path, &c);
        assert_eq!(load_cursor(&path), Some(c));
        // Invalid JSON → None (caller re-inits at origin).
        std::fs::write(&path, b"not json").unwrap();
        assert_eq!(load_cursor(&path), None);
    }

    #[tokio::test]
    async fn cursor_loop_advances_after_http_400() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let req_count = Arc::new(AtomicUsize::new(0));
        let req_count_srv = req_count.clone();

        // Empty probe returns 200 OK; non-empty batch returns 400 Bad Request
        // (previously triggered a zero-backoff CPU spin loop).
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    continue;
                }
                req_count_srv.fetch_add(1, Ordering::SeqCst);
                let head = String::from_utf8_lossy(&buf[..n]);
                let is_empty = head.lines().any(|l| {
                    l.split_once(':').is_some_and(|(k, v)| {
                        k.eq_ignore_ascii_case("content-length") && v.trim() == "0"
                    })
                });
                let resp = if is_empty {
                    b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".as_slice()
                } else {
                    b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .as_slice()
                };
                let _ = sock.write_all(resp).await;
            }
        });

        let cfg = Arc::new(ArcSwap::from_pointee(PromptLogConfig {
            dir: dir.path().to_string_lossy().into_owned(),
            otlp: OtlpConfig {
                enabled: true,
                endpoint: format!("http://{addr}"),
                flush_interval_secs: 1,
                timeout_secs: 2,
                compression: "none".into(),
                ..Default::default()
            },
            ..Default::default()
        }));
        let store = SegmentStore::open_sync(cfg.clone(), "gw-spin").unwrap();
        let origin = store.export_origin();
        persist_cursor(&store.current_dir().join("otlp_cursor.json"), &origin);
        store.append_entry(&make_request_entry("spin-1", None)).unwrap();
        store.flush_active_block().await.unwrap();

        let transport =
            OtlpTransport::new(cfg.load().otlp.clone(), boom_otlp::SignalPath::Logs).unwrap();
        let handle = spawn_otlp_cursor(store, cfg, transport.clone());

        tokio::time::sleep(Duration::from_millis(1200)).await;
        handle.abort();
        srv.abort();

        let total = req_count.load(Ordering::SeqCst);
        assert_eq!(total, 1, "invalid payload must not be replayed");
        assert_eq!(transport.status_snapshot().dropped_count, 1);
        assert!(!transport.is_offline());
    }

    #[tokio::test]
    async fn cursor_loop_splits_batches_by_max_batch_bytes() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let posts = Arc::new(AtomicUsize::new(0));
        let posts_srv = posts.clone();

        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 16384];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                if n > 0 {
                    posts_srv.fetch_add(1, Ordering::SeqCst);
                }
                let _ = sock
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
                if posts_srv.load(Ordering::SeqCst) >= 3 {
                    break;
                }
            }
        });

        let cfg = Arc::new(ArcSwap::from_pointee(PromptLogConfig {
            dir: dir.path().to_string_lossy().into_owned(),
            otlp: OtlpConfig {
                enabled: true,
                endpoint: format!("http://{addr}"),
                batch_size: 512,
                max_batch_bytes: 500, // small enough to force 1 record per POST
                flush_interval_secs: 1,
                timeout_secs: 2,
                compression: "none".into(),
                ..Default::default()
            },
            ..Default::default()
        }));
        let store = SegmentStore::open_sync(cfg.clone(), "gw-bytes").unwrap();
        let origin = store.export_origin();
        persist_cursor(&store.current_dir().join("otlp_cursor.json"), &origin);
        for i in 0..3 {
            let mut e = make_request_entry(&format!("b-{i}"), None);
            e.request = Some(Arc::new(serde_json::json!({"msg": "x".repeat(400)})));
            store.append_entry(&e).unwrap();
        }
        store.flush_active_block().await.unwrap();

        let transport =
            OtlpTransport::new(cfg.load().otlp.clone(), boom_otlp::SignalPath::Logs).unwrap();
        let handle = spawn_otlp_cursor(store, cfg, transport);

        tokio::time::timeout(Duration::from_secs(4), srv)
            .await
            .expect("all 3 byte-capped batches must be delivered")
            .unwrap();
        handle.abort();
        assert_eq!(posts.load(Ordering::SeqCst), 3);
    }
}
