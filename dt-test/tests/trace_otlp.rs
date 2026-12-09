//! DT 用例 — boom-trace::otlp_export：OTLP/HTTP traces 导出器（薄适配器）。
//!
//! 适配器架构（重构后）：HTTP wire / 重试 / Online-Offline 状态机 / 配置热更
//! 全部在 boom-otlp::OtlpTransport；本被测层只做信号语义：
//! - TraceExporter::new：初始 Online、status_snapshot 全字段（透传 transport）
//! - enqueue：同步入队，不查 Online/Offline（离线只延迟不丢）；队列满弹
//!   最旧（dropped_count）
//! - flush：按 batch_size 分块推空 / 空批早退 / 失败批 requeue_front 不丢弃
//!   （连续 3 次失败驱动 transport Offline）
//! - probe：成功 → Offline 回 Online（streak 归零、last_recovery_ts）/
//!   失败 → consecutive_probe_failures+1（不影响 Online 状态）
//! - spawn_flush_task：定时 tick，Online → flush；Offline → probe，
//!   探测成功回 Online 并补推积压（积压在队列里，不在计数器里）
//! - convert_span_to_resource_spans：trace/span/parent id 映射、
//!   status(Unset/Ok/Error) + message、deployment_id/trace_state 属性、
//!   attribute bag 四种类型、重复 key 覆盖、scope/version 元数据、
//!   每上游尝试一个 ai.gateway.upstream.attempt 事件（≤16，溢出计入
//!   dropped_events_count）
//! - boom_otlp::ping_endpoint：空 endpoint / 成功延迟 / HTTP 错误码 /
//!   连接失败

use std::sync::Arc;
use std::time::Duration;

use boom_core::trace::{ProbeResult, SpanAttributeValue};
use boom_core::OtlpConfig;
use boom_trace::otlp_export::convert_span_to_resource_spans;
use boom_trace::otlp_export::TraceExporter;
use boom_trace::{parse_traceparent, synthetic_context, RequestSpan, UpstreamAttempt};
use opentelemetry_proto::tonic::common::v1::any_value::Value as OtlpAnyValue;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Respond, ResponseTemplate};

// ───────────────────────── helpers ─────────────────────────

const TP: &str = "00-0af76598164860bd9a43d7c1a31725ab-00f067aa0ba902b7-01";
const TP_ZERO_PARENT: &str = "00-0af76598164860bd9a43d7c1a31725ab-0000000000000000-01";

/// 带自定义 header / 小批量参数的配置。
fn config(endpoint: &str) -> OtlpConfig {
    let mut headers = std::collections::HashMap::new();
    headers.insert("X-Otlp-Key".to_string(), "__YOUR_API_KEY__".to_string());
    OtlpConfig {
        endpoint: endpoint.to_string(),
        enabled: true,
        service_name: "boom-dt".to_string(),
        service_version: Some("v-dt".to_string()),
        timeout_secs: 2,
        batch_size: 64,
        flush_interval_secs: 1,
        max_queue_size: 1024,
        headers,
        ..OtlpConfig::default()
    }
}

fn make_exporter(endpoint: &str) -> Arc<TraceExporter> {
    TraceExporter::new(config(endpoint)).expect("transport builds")
}

fn make_span(req_id: &str) -> RequestSpan {
    let w3c = parse_traceparent(TP).unwrap();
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

fn traces_ok() -> Mock {
    Mock::given(method("POST"))
        .and(path("/v1/traces"))
        .respond_with(ResponseTemplate::new(200))
}

fn traces_500() -> Mock {
    Mock::given(method("POST"))
        .and(path("/v1/traces"))
        .respond_with(ResponseTemplate::new(500))
}

/// 轮询直到 server 收到 ≥ n 个请求（超时 false）。
async fn wait_for_requests(server: &MockServer, n: usize, timeout_ms: u64) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_millis(timeout_ms);
    while std::time::Instant::now() < deadline {
        if server.received_requests().await.unwrap().len() >= n {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    server.received_requests().await.unwrap().len() >= n
}

fn has_header(req: &wiremock::Request, name: &str) -> bool {
    req.headers
        .keys()
        .any(|k| k.as_str().eq_ignore_ascii_case(name))
}

/// 可切换状态的响应器：fail=true → 500，false → 200 并计数成功响应
/// （模拟端点故障/恢复，规避 wiremock 多 mock 优先级问题）。
struct ToggleRespond {
    fail: Arc<std::sync::atomic::AtomicBool>,
    successes: Arc<std::sync::atomic::AtomicU64>,
}

impl Respond for ToggleRespond {
    fn respond(&self, _request: &wiremock::Request) -> ResponseTemplate {
        if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
            ResponseTemplate::new(500)
        } else {
            self.successes
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            ResponseTemplate::new(200)
        }
    }
}

// ═════════════════════════════════════════════════════════════════
// 初始状态 / status_snapshot
// ═════════════════════════════════════════════════════════════════

/// DT-OTLP-01：new 初始 Online；snapshot 全字段（endpoint/None 时间戳/0 计数）。
#[test]
fn exporter_starts_online() {
    let exp = make_exporter("http://otlp.example");
    let snap = exp.status_snapshot();
    assert_eq!(snap.status, "online");
    assert_eq!(snap.endpoint, "http://otlp.example");
    assert_eq!(snap.last_failure_ts, None);
    assert_eq!(snap.last_recovery_ts, None);
    assert_eq!(snap.consecutive_probe_failures, 0);
    assert_eq!(snap.total_offline_episodes, 0);
    assert_eq!(snap.total_dropped_during_offline, 0);
    assert_eq!(snap.dropped_count, 0);
}

// ═════════════════════════════════════════════════════════════════
// flush：成功推送 / 空批早退 / header / batch_size 分块
// ═════════════════════════════════════════════════════════════════

/// DT-OTLP-02：enqueue 2 条 + flush → 一次 POST（自定义 header、protobuf body）；
/// 再 flush 空批 → 早退不多发。
#[tokio::test]
async fn flush_pushes_batch_with_headers() {
    let server = MockServer::start().await;
    traces_ok().mount(&server).await;
    let exp = make_exporter(&server.uri());

    exp.enqueue(make_span("r-1"));
    exp.enqueue(make_span("r-2"));
    exp.flush().await;
    assert_eq!(exp.status_snapshot().status, "online");

    let reqs = server.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 1, "one POST carries the whole batch");
    assert!(
        has_header(&reqs[0], "x-otlp-key"),
        "custom OTLP header attached"
    );
    assert!(has_header(&reqs[0], "content-type"));
    assert!(!reqs[0].body.is_empty(), "protobuf body non-empty");

    // 空批 flush 早退（不产生新请求）
    exp.flush().await;
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

/// DT-OTLP-03：flush 连续失败（HTTP 500 ×3 重试）→ transport Offline；
/// 失败批 requeue 不丢（dropped_count=0），离线 enqueue 照常入队；
/// 端点恢复 + probe 成功 → 回 Online → flush 把积压全部推空。
#[tokio::test]
async fn flush_failure_requeues_and_offline_only_delays() {
    let server = MockServer::start().await;
    let fail = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let successes = Arc::new(std::sync::atomic::AtomicU64::new(0));
    Mock::given(method("POST"))
        .and(path("/v1/traces"))
        .respond_with(ToggleRespond {
            fail: fail.clone(),
            successes: successes.clone(),
        })
        .mount(&server)
        .await;
    let exp = make_exporter(&server.uri());

    exp.enqueue(make_span("r-1"));
    exp.flush().await;
    let snap = exp.status_snapshot();
    assert_eq!(
        snap.status, "offline",
        "3 failed attempts must flip offline"
    );
    assert_eq!(snap.total_offline_episodes, 1);
    assert_eq!(
        snap.dropped_count, 0,
        "failed batch is re-queued, not dropped"
    );
    assert!(snap.last_failure_ts.is_some());
    assert_eq!(snap.last_recovery_ts, None);

    // Offline 期间 enqueue → 照常入队（离线只延迟不丢）
    exp.enqueue(make_span("r-2"));
    exp.enqueue(make_span("r-3"));
    assert_eq!(exp.status_snapshot().dropped_count, 0);

    // 端点恢复 → probe 成功 → 回 Online
    fail.store(false, std::sync::atomic::Ordering::SeqCst);
    match exp.probe().await {
        ProbeResult::Ok { latency_ms } => assert!(latency_ms < 5_000),
        ProbeResult::Fail { error } => panic!("probe should succeed: {error}"),
    }
    let snap = exp.status_snapshot();
    assert_eq!(snap.status, "online");
    assert_eq!(snap.total_offline_episodes, 1, "episode count is sticky");
    assert!(snap.last_recovery_ts.is_some());
    assert_eq!(
        snap.consecutive_probe_failures, 0,
        "recovery resets the streak"
    );

    // 积压（r-1 + r-2 + r-3）一次性推空；成功计数 ≥ 2（probe + flush POST）
    exp.flush().await;
    let pushed = successes.load(std::sync::atomic::Ordering::SeqCst);
    assert!(
        pushed >= 2,
        "probe plus at least one flush POST succeeded, got {pushed}"
    );
    // 队列已空：再 flush 早退，成功数不再增长
    exp.flush().await;
    assert_eq!(successes.load(std::sync::atomic::Ordering::SeqCst), pushed);
    assert_eq!(
        exp.status_snapshot().dropped_count,
        0,
        "nothing was ever dropped"
    );
}

// ═════════════════════════════════════════════════════════════════
// probe：失败计数（不影响 Online）
// ═════════════════════════════════════════════════════════════════

/// DT-OTLP-04：probe 失败（连接拒绝）→ consecutive_probe_failures+1，
/// 但 Online 状态不变（probe 失败不触发 offline 转移）。
#[tokio::test]
async fn probe_failure_counts_streak_without_offline() {
    // 端口 1 无监听 → 立即 connection refused
    let exp = make_exporter("http://127.0.0.1:1");
    match exp.probe().await {
        ProbeResult::Fail { error } => assert!(!error.is_empty()),
        ProbeResult::Ok { .. } => panic!("dead endpoint must fail"),
    }
    assert_eq!(
        exp.status_snapshot().status,
        "online",
        "probe failure alone stays online"
    );
    let snap = exp.status_snapshot();
    assert_eq!(snap.consecutive_probe_failures, 1);
    assert!(snap.last_failure_ts.is_some());
}

// ═════════════════════════════════════════════════════════════════
// enqueue：队列满弹最旧 / flush 按 batch_size 分块
// ═════════════════════════════════════════════════════════════════

/// DT-OTLP-05：max_queue_size=3、enqueue 5 条 → 弹掉最旧 2 条（dropped=2），
/// flush 只推一批。
#[tokio::test]
async fn queue_overflow_drops_oldest() {
    let server = MockServer::start().await;
    traces_ok().mount(&server).await;
    let cfg = OtlpConfig {
        batch_size: 1000, // 一批推空
        max_queue_size: 3,
        ..config(&server.uri())
    };
    let exp = TraceExporter::new(cfg).expect("transport builds");
    for i in 0..5 {
        exp.enqueue(make_span(&format!("r-{i}")));
    }
    assert_eq!(exp.status_snapshot().dropped_count, 2);
    assert_eq!(exp.status_snapshot().status, "online");

    exp.flush().await;
    let reqs = server.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 1, "surviving 3 spans go out in one batch");
    assert!(!reqs[0].body.is_empty());
}

/// DT-OTLP-06：batch_size=2、enqueue 5 条 → 一次 flush 分 3 块推空
/// （2+2+1，三个 POST）。
#[tokio::test]
async fn flush_chunks_by_batch_size() {
    let server = MockServer::start().await;
    traces_ok().mount(&server).await;
    let cfg = OtlpConfig {
        batch_size: 2,
        max_queue_size: 1024,
        ..config(&server.uri())
    };
    let exp = TraceExporter::new(cfg).expect("transport builds");
    for i in 0..5 {
        exp.enqueue(make_span(&format!("r-{i}")));
    }
    assert!(
        server.received_requests().await.unwrap().is_empty(),
        "enqueue alone never pushes — flush is tick-driven"
    );
    exp.flush().await;
    let reqs = server.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 3, "5 spans at batch_size=2 → 3 POSTs (2+2+1)");
    assert!(reqs.iter().all(|r| !r.body.is_empty()));
}

// ═════════════════════════════════════════════════════════════════
// 后台 tick 任务
// ═════════════════════════════════════════════════════════════════

/// DT-OTLP-07：spawn_flush_task 定时 flush 队列内容。
#[tokio::test]
async fn spawn_flush_task_flushes_on_tick() {
    let server = MockServer::start().await;
    traces_ok().mount(&server).await;
    let exp = make_exporter(&server.uri());
    exp.enqueue(make_span("r-1"));

    let task = exp.spawn_flush_task();
    assert!(
        wait_for_requests(&server, 1, 3_500).await,
        "ticker must flush the queue"
    );
    task.abort();
}

/// DT-OTLP-08：Offline 态 tick 走探测：探测仍 500 → 记 failure 保持
/// Offline；端点恢复后下一 tick 探测成功 → 回 Online 并补推积压
/// （积压的 span 真实送达，而非仅清计数）。
#[tokio::test]
async fn flush_task_probes_and_drains_backlog_on_recovery() {
    let server = MockServer::start().await;
    let fail = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let successes = Arc::new(std::sync::atomic::AtomicU64::new(0));
    Mock::given(method("POST"))
        .and(path("/v1/traces"))
        .respond_with(ToggleRespond {
            fail: fail.clone(),
            successes: successes.clone(),
        })
        .mount(&server)
        .await;
    let exp = make_exporter(&server.uri());

    // 先转 Offline（失败批 requeue 留在队列里）
    exp.enqueue(make_span("r-1"));
    exp.flush().await;
    assert_eq!(exp.status_snapshot().status, "offline");

    let task = exp.spawn_flush_task();

    // 首 tick 立即探测 → 仍 500 → consecutive_probe_failures ≥ 1 且保持 Offline
    let deadline = std::time::Instant::now() + Duration::from_millis(2_500);
    while std::time::Instant::now() < deadline
        && exp.status_snapshot().consecutive_probe_failures == 0
    {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        exp.status_snapshot().consecutive_probe_failures >= 1,
        "failed probe counted"
    );
    assert_eq!(exp.status_snapshot().status, "offline");

    // 端点恢复 → 下一 tick 探测成功回 Online，积压真实送达
    // （成功计数 ≥ 2：探测 + 至少一次携带 span 的 flush POST）
    fail.store(false, std::sync::atomic::Ordering::SeqCst);
    let deadline = std::time::Instant::now() + Duration::from_millis(3_500);
    while std::time::Instant::now() < deadline
        && successes.load(std::sync::atomic::Ordering::SeqCst) < 2
    {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    task.abort();
    let snap = exp.status_snapshot();
    assert_eq!(
        snap.status, "online",
        "probe cycle must bring the exporter back"
    );
    assert_eq!(snap.consecutive_probe_failures, 0);
    assert_eq!(snap.total_offline_episodes, 1);
    assert!(snap.last_recovery_ts.is_some());
    assert!(snap.dropped_count == 0, "the offline episode lost nothing");
    assert!(
        successes.load(std::sync::atomic::Ordering::SeqCst) >= 2,
        "backlog actually delivered: probe + flush POST"
    );
}

// ═════════════════════════════════════════════════════════════════
// convert_span_to_resource_spans — 纯映射函数
// ═════════════════════════════════════════════════════════════════

fn attr<'a>(
    rs: &'a opentelemetry_proto::tonic::trace::v1::ResourceSpans,
    key: &str,
) -> Option<&'a OtlpAnyValue> {
    rs.scope_spans[0].spans[0]
        .attributes
        .iter()
        .find(|a| a.key == key)
        .and_then(|a| a.value.as_ref())
        .and_then(|v| v.value.as_ref())
}

fn resource_attr(
    rs: &opentelemetry_proto::tonic::trace::v1::ResourceSpans,
    key: &str,
) -> Option<String> {
    rs.resource
        .as_ref()?
        .attributes
        .iter()
        .find(|a| a.key == key)
        .and_then(|a| a.value.as_ref())
        .and_then(|v| v.value.as_ref())
        .map(|v| match v {
            OtlpAnyValue::StringValue(s) => s.clone(),
            _ => String::new(),
        })
}

fn empty_resource() -> opentelemetry_proto::tonic::resource::v1::Resource {
    Default::default()
}

/// DT-OTLP-09：Ok span → id/时间/属性全映射；Unset/Error 状态码；
/// 零 parent → 空 parent_span_id。
#[test]
fn convert_span_maps_ids_status_and_attributes() {
    let w3c = parse_traceparent(TP).unwrap();
    let mut span = RequestSpan::new(
        "r-1".into(),
        &w3c,
        "demo_model".into(),
        "/v1/chat/completions".into(),
        true,
        1_000_000_000,
        true,
    );
    span.set_deployment_id("dep-7".into());
    span.trace_state = "vendor=1".to_string();
    span.set_ttft_ms(250);
    span.set_provider_type("demo_provider".to_string());
    span.set_attribute("k.str", SpanAttributeValue::String("v".into()));
    span.set_attribute("k.int", SpanAttributeValue::Int(7));
    span.set_attribute("k.bool", SpanAttributeValue::Bool(true));
    span.set_attribute("k.dup", SpanAttributeValue::Int(1));
    span.set_attribute("k.dup", SpanAttributeValue::Int(2)); // 覆盖旧值
    span.set_llm_request(
        Arc::new(serde_json::json!({"messages": [{"role": "user", "content": "hello"}]})),
        0,
        false,
    );
    span.finalize_ok(2_000_000_000);

    let rs = convert_span_to_resource_spans(&span, &empty_resource(), 0);
    let scope = &rs.scope_spans[0];
    assert_eq!(scope.scope.as_ref().unwrap().name, "boom-trace");
    let s = &scope.spans[0];
    assert_eq!(s.name, "boom-gateway.request");
    assert_eq!(s.kind, 2); // SERVER
    assert_eq!(s.flags, 1); // sampled
    assert_eq!(s.trace_id.len(), 16);
    assert_eq!(s.trace_id[0], 0x0a);
    assert_eq!(s.span_id.len(), 8);
    assert_eq!(s.parent_span_id.len(), 8);
    assert_eq!(s.trace_state, "vendor=1");
    assert_eq!(s.start_time_unix_nano, 1_000_000_000);
    assert_eq!(s.end_time_unix_nano, 2_000_000_000);
    assert_eq!(s.status.as_ref().unwrap().code, 1); // Ok

    // 标准属性
    match attr(&rs, "url.path") {
        Some(OtlpAnyValue::StringValue(v)) => assert_eq!(v, "/v1/chat/completions"),
        other => panic!("url.path wrong: {other:?}"),
    }
    match attr(&rs, "boom-gateway.request.id") {
        Some(OtlpAnyValue::StringValue(v)) => assert_eq!(v, "r-1"),
        other => panic!("request.id wrong: {other:?}"),
    }
    match attr(&rs, "boom-gateway.model") {
        Some(OtlpAnyValue::StringValue(v)) => assert_eq!(v, "demo_model"),
        other => panic!("model wrong: {other:?}"),
    }
    assert!(matches!(
        attr(&rs, "boom-gateway.is_stream"),
        Some(OtlpAnyValue::BoolValue(true))
    ));
    assert!(matches!(
        attr(&rs, "gen_ai.request.stream"),
        Some(OtlpAnyValue::BoolValue(true))
    ));
    assert!(
        matches!(attr(&rs, "gen_ai.response.time_to_first_chunk"), Some(OtlpAnyValue::DoubleValue(v)) if (*v - 0.25).abs() < f64::EPSILON)
    );
    assert!(
        matches!(attr(&rs, "gen_ai.provider.name"), Some(OtlpAnyValue::StringValue(v)) if v == "demo_provider")
    );
    match attr(&rs, "gen_ai.input.messages") {
        Some(OtlpAnyValue::StringValue(v)) => {
            let messages: serde_json::Value =
                serde_json::from_str(v).expect("messages must be JSON text");
            assert_eq!(messages[0]["role"], "user", "messages json: {v}");
        }
        other => panic!("gen_ai.input.messages wrong: {other:?}"),
    }
    assert!(matches!(attr(&rs, "boom-gateway.deployment_id"),
        Some(OtlpAnyValue::StringValue(v)) if v == "dep-7"));
    assert!(matches!(attr(&rs, "boom-gateway.trace_state"),
        Some(OtlpAnyValue::StringValue(v)) if v == "vendor=1"));

    // attribute bag 四类 + 覆盖语义
    assert!(matches!(attr(&rs, "k.str"), Some(OtlpAnyValue::StringValue(v)) if v == "v"));
    assert!(matches!(
        attr(&rs, "k.int"),
        Some(OtlpAnyValue::IntValue(7))
    ));
    assert!(matches!(
        attr(&rs, "k.bool"),
        Some(OtlpAnyValue::BoolValue(true))
    ));
    assert!(matches!(
        attr(&rs, "k.dup"),
        Some(OtlpAnyValue::IntValue(2))
    ));
    match attr(&rs, "boom-gateway.llm_request") {
        Some(OtlpAnyValue::StringValue(v)) => {
            assert!(v.contains("messages"), "json body as string: {v}")
        }
        other => panic!("llm_request wrong: {other:?}"),
    }

    // 零 parent → 空 parent_span_id
    let w3c_zero = parse_traceparent(TP_ZERO_PARENT).unwrap();
    let span_zero = RequestSpan::new(
        "r-z".into(),
        &w3c_zero,
        "m".into(),
        "/p".into(),
        false,
        0,
        true,
    );
    let rs_zero = convert_span_to_resource_spans(&span_zero, &empty_resource(), 0);
    assert!(rs_zero.scope_spans[0].spans[0].parent_span_id.is_empty());
    // Unset 状态 + 无 deployment/trace_state 属性
    assert_eq!(
        rs_zero.scope_spans[0].spans[0]
            .status
            .as_ref()
            .unwrap()
            .code,
        0
    );
    assert!(attr(&rs_zero, "boom-gateway.deployment_id").is_none());
    assert!(attr(&rs_zero, "boom-gateway.trace_state").is_none());

    // Error 状态 → code 2 + message
    let mut span_err =
        RequestSpan::new("r-e".into(), &w3c, "m".into(), "/p".into(), false, 0, true);
    span_err.finalize_error(9, "boom".into());
    let rs_err = convert_span_to_resource_spans(&span_err, &empty_resource(), 0);
    let st = rs_err.scope_spans[0].spans[0].status.as_ref().unwrap();
    assert_eq!(st.code, 2);
    assert_eq!(st.message, "boom");
    assert!(
        matches!(attr(&rs_err, "error.type"), Some(OtlpAnyValue::StringValue(v)) if v == "_OTHER")
    );
}

#[test]
fn convert_synthetic_root_includes_genai_bodies() {
    let w3c = synthetic_context("req-no-header-root");
    let mut span = RequestSpan::new(
        "req-no-header-root".into(),
        &w3c,
        "demo_model".into(),
        "/v1/chat/completions".into(),
        false,
        1_000_000_000,
        true,
    );
    span.set_llm_request(
        Arc::new(serde_json::json!({"messages": [{"role": "user", "content": "hello"}]})),
        0,
        false,
    );
    span.set_llm_response(
        Arc::new(serde_json::json!({
            "choices": [{"message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}]
        })),
        0,
    );
    span.finalize_ok(2_000_000_000);

    let rs = convert_span_to_resource_spans(&span, &empty_resource(), 0);
    let converted = &rs.scope_spans[0].spans[0];
    assert_eq!(converted.trace_id, w3c.trace_id.to_vec());
    assert!(!converted.span_id.iter().all(|byte| *byte == 0));
    assert!(
        converted.parent_span_id.is_empty(),
        "synthetic span must be a root"
    );
    match attr(&rs, "gen_ai.input.messages") {
        Some(OtlpAnyValue::StringValue(value)) => {
            let messages: serde_json::Value =
                serde_json::from_str(value).expect("input messages JSON");
            assert_eq!(messages[0]["role"], "user");
        }
        other => panic!("missing gen_ai.input.messages: {other:?}"),
    }
    match attr(&rs, "gen_ai.output.messages") {
        Some(OtlpAnyValue::StringValue(value)) => {
            let messages: serde_json::Value =
                serde_json::from_str(value).expect("output messages JSON");
            assert_eq!(messages[0]["role"], "assistant");
        }
        other => panic!("missing gen_ai.output.messages: {other:?}"),
    }
}

/// DT-OTLP-10：resource 挂载 service.name / service.version（Some/None 两态）。
#[test]
fn convert_span_carries_resource_metadata() {
    let w3c = parse_traceparent(TP).unwrap();
    let span = RequestSpan::new("r".into(), &w3c, "m".into(), "/p".into(), false, 0, true);

    let mut res = empty_resource();
    res.attributes
        .push(opentelemetry_proto::tonic::common::v1::KeyValue {
            key: "service.name".into(),
            value: Some(opentelemetry_proto::tonic::common::v1::AnyValue {
                value: Some(OtlpAnyValue::StringValue("boom-dt".into())),
            }),
            ..Default::default()
        });
    let rs = convert_span_to_resource_spans(&span, &res, 0);
    assert_eq!(
        resource_attr(&rs, "service.name").as_deref(),
        Some("boom-dt")
    );
    assert!(rs.resource.is_some());
}

/// DT-OTLP-11：record_upstream_attempts → 每个尝试一个 ai.gateway.upstream.attempt
/// 事件（number/provider/body、span 起始时间）；17 次封顶 16 个事件，
/// 溢出记入 dropped_events_count。
#[test]
fn convert_span_emits_one_event_per_upstream_attempt() {
    let mut span = make_span("r-attempts");
    span.record_upstream_attempts(
        (1..=17)
            .map(|attempt| UpstreamAttempt {
                attempt,
                provider: "demo_provider".to_string(),
                request_body: Some(format!("req-{attempt}")),
                response_body: None,
            })
            .collect(),
    );
    let rs = convert_span_to_resource_spans(&span, &empty_resource(), 0);
    let s = &rs.scope_spans[0].spans[0];
    let attempts: Vec<_> = s
        .events
        .iter()
        .filter(|event| event.name == "ai.gateway.upstream.attempt")
        .collect();
    assert_eq!(attempts.len(), 16);
    assert_eq!(s.dropped_events_count, 1);
    for (index, event) in attempts.iter().enumerate() {
        assert_eq!(event.time_unix_nano, s.start_time_unix_nano);
        let number = event
            .attributes
            .iter()
            .find(|attribute| attribute.key == "ai.gateway.upstream.attempt.number")
            .and_then(|attribute| attribute.value.as_ref())
            .and_then(|value| value.value.as_ref());
        assert!(matches!(number, Some(OtlpAnyValue::IntValue(n)) if *n == index as i64 + 1));
        let body = event
            .attributes
            .iter()
            .find(|attribute| attribute.key == "ai.gateway.upstream.attempt.request_body")
            .and_then(|attribute| attribute.value.as_ref())
            .and_then(|value| value.value.as_ref());
        assert!(
            matches!(body, Some(OtlpAnyValue::StringValue(b)) if b == &format!("req-{}", index + 1))
        );
    }
}

// ═════════════════════════════════════════════════════════════════
// boom_otlp::ping_endpoint（共享传输层的独立探测）
// ═════════════════════════════════════════════════════════════════

/// DT-OTLP-12：ping_endpoint —— 空 endpoint / 成功 / HTTP 500 / 连接失败。
#[tokio::test]
async fn ping_endpoint_matrix() {
    use boom_otlp::SignalPath;

    // 空 endpoint
    let err = boom_otlp::ping_endpoint(&config(""), SignalPath::Traces)
        .await
        .expect_err("empty endpoint");
    assert!(err.contains("endpoint not configured"), "{err}");

    // 成功 → 延迟毫秒
    let server = MockServer::start().await;
    traces_ok().mount(&server).await;
    let ms = boom_otlp::ping_endpoint(&config(&server.uri()), SignalPath::Traces)
        .await
        .expect("ping ok");
    assert!(ms < 5_000);

    // HTTP 500
    let bad = MockServer::start().await;
    traces_500().mount(&bad).await;
    let err = boom_otlp::ping_endpoint(&config(&bad.uri()), SignalPath::Traces)
        .await
        .expect_err("500 fails");
    assert!(err.contains("HTTP 500"), "{err}");

    // 连接失败
    let err = boom_otlp::ping_endpoint(&config("http://127.0.0.1:1"), SignalPath::Traces)
        .await
        .expect_err("refused");
    assert!(!err.is_empty());
}

/// DT-OTLP-13：无有效 traceparent 的 synthetic root 导出为非零 trace/span id、
/// 空 parent，并携带 GenAI 输入/输出（issue #78 根 span 形态）。
#[test]
fn synthetic_root_without_traceparent_exports_input_output() {
    let w3c = synthetic_context("req-synthetic-root");
    let mut span = RequestSpan::new(
        "req-synthetic-root".into(),
        &w3c,
        "demo_model".into(),
        "/v1/chat/completions".into(),
        false,
        1_000_000_000,
        true,
    );
    span.set_llm_request(
        Arc::new(serde_json::json!({
            "messages": [{"role": "user", "content": "hello root"}]
        })),
        0,
        false,
    );
    span.set_llm_response(
        Arc::new(serde_json::json!({
            "choices": [{"message": {"role": "assistant", "content": "hi back"}}]
        })),
        0,
    );
    span.finalize_ok(2_000_000_000);

    let rs = convert_span_to_resource_spans(&span, &empty_resource(), 0);
    let s = &rs.scope_spans[0].spans[0];
    assert!(s.parent_span_id.is_empty(), "synthetic root has no parent");
    assert_eq!(s.trace_id, w3c.trace_id.to_vec());
    assert!(s.trace_id.iter().any(|b| *b != 0), "trace id is non-zero");
    assert!(s.span_id.iter().any(|b| *b != 0), "span id is non-zero");
    assert!(
        matches!(attr(&rs, "gen_ai.input.messages"), Some(OtlpAnyValue::StringValue(v)) if v.contains("hello root"))
    );
    assert!(
        matches!(attr(&rs, "gen_ai.output.messages"), Some(OtlpAnyValue::StringValue(v)) if v.contains("hi back"))
    );
}

/// DT-OTLP-14：capture_body=false 的 synthetic root 仍导出根元数据，
/// 但不含输入/输出消息，也没有 upstream attempt 事件。
#[test]
fn capture_body_false_root_has_metadata_but_no_messages_or_attempts() {
    let w3c = synthetic_context("req-synthetic-no-body");
    let mut span = RequestSpan::new(
        "req-synthetic-no-body".into(),
        &w3c,
        "demo_model".into(),
        "/v1/chat/completions".into(),
        false,
        1_000_000_000,
        true,
    );
    span.set_provider_type("demo_provider".to_string());
    span.finalize_ok(2_000_000_000);

    let rs = convert_span_to_resource_spans(&span, &empty_resource(), 0);
    let s = &rs.scope_spans[0].spans[0];
    assert!(s.parent_span_id.is_empty(), "synthetic root has no parent");
    assert!(
        matches!(attr(&rs, "boom-gateway.model"), Some(OtlpAnyValue::StringValue(v)) if v == "demo_model")
    );
    assert_eq!(s.status.as_ref().unwrap().code, 1);
    assert!(attr(&rs, "gen_ai.input.messages").is_none());
    assert!(attr(&rs, "gen_ai.output.messages").is_none());
    assert!(
        s.events
            .iter()
            .all(|event| event.name != "ai.gateway.upstream.attempt"),
        "capture_body=false records no upstream attempts"
    );
}
