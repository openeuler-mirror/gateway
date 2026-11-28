//! 通用回退链集成用例（docs/rollback-design.md §8.3）。
//!
//! 覆盖链编排层（boom-rollback::attempt_rollback_*）的行为契约：
//! 候选集按错误类别（U6）、统一最优档选择（U2）、两跳平铺（U3）、
//! stage2 上下文能力门（§4.2）、stats 链词表不变式（§6.1）。
//!
//! 无 DB 形态：回退目标经 `set_rollback_target_mem` 注入内存 map
//! （DB 是权威、reload 全量替换——mem 值不越过对账）。

use async_trait::async_trait;
use boom_core::context_error::RollbackStats;
use boom_core::error::GatewayError;
use boom_core::provider::Provider;
use boom_core::types::{ChatCompletionRequest, ChatCompletionResponse, ChatStream};
use boom_flowcontrol::FlowController;
use boom_rollback::{
    attempt_rollback_call, FallbackStage, RollbackCtx, RollbackOutcome, RollbackRoute,
};
use boom_routing::{DeploymentStore, Router};
use std::sync::Arc;

// ───────────────────────── fake provider ─────────────────────────

/// 可配置 mock：档位声明 + 响应行为（Ok / Err(status, body)）+ 自定义
/// 上游 headers（e2e RB-002 发现的重放 header 重绑 bug 的回归面）。
struct RbProvider {
    dep: &'static str,
    max_ctx: Option<u64>,
    ok: bool,
    err: Option<(u16, &'static str)>,
    custom: Vec<(String, String)>,
    /// 收到的请求 gateway_headers（仅同步快照，断言用）。
    seen: std::sync::Mutex<Vec<std::collections::HashMap<String, String>>>,
}

impl RbProvider {
    fn new(dep: &'static str, max_ctx: Option<u64>) -> Self {
        Self {
            dep,
            max_ctx,
            ok: true,
            err: None,
            custom: Vec::new(),
            seen: std::sync::Mutex::new(Vec::new()),
        }
    }
    fn failing(dep: &'static str, max_ctx: Option<u64>, status: u16, body: &'static str) -> Self {
        Self {
            dep,
            max_ctx,
            ok: false,
            err: Some((status, body)),
            custom: Vec::new(),
            seen: std::sync::Mutex::new(Vec::new()),
        }
    }
    fn with_custom_header(mut self, k: &str, v: &str) -> Self {
        self.custom.push((k.to_string(), v.to_string()));
        self
    }
    fn seen_headers(&self) -> Vec<std::collections::HashMap<String, String>> {
        self.seen.lock().unwrap().clone()
    }
}

fn ok_response() -> ChatCompletionResponse {
    // Lenient serde defaults make an empty object a valid all-default
    // response — the same parse path production uses for terse upstreams.
    serde_json::from_str("{}").unwrap()
}

#[async_trait]
impl Provider for RbProvider {
    fn name(&self) -> &str {
        "rb-fake"
    }
    fn models(&self) -> &[String] {
        &[]
    }
    fn deployment_id(&self) -> Option<&str> {
        Some(self.dep)
    }
    fn max_context_tokens(&self) -> Option<u64> {
        self.max_ctx
    }
    fn custom_headers(&self) -> &[(String, String)] {
        &self.custom
    }
    async fn chat(
        &self,
        request: ChatCompletionRequest,
    ) -> Result<ChatCompletionResponse, GatewayError> {
        self.seen.lock().unwrap().push(request.gateway_headers.clone());
        if self.ok {
            Ok(ok_response())
        } else {
            let (status, body) = self.err.unwrap();
            Err(GatewayError::UpstreamError {
                status,
                message: body.to_string(),
            })
        }
    }
    async fn chat_stream(
        &self,
        _request: ChatCompletionRequest,
    ) -> Result<ChatStream, GatewayError> {
        Err(GatewayError::ConfigError("stream not used in chain tests".into()))
    }
}

// ───────────────────────── fixtures ─────────────────────────

const CTX_250K: &str = r#"{"error":{"code":"InputTokenExceeded","message":"This model's maximum input length is 200000 tokens. However, you requested 250000 tokens."}}"#;

fn patterns() -> Vec<String> {
    boom_core::context_error::DEFAULT_CONTEXT_ERROR_PATTERNS
        .iter()
        .map(|p| p.to_string())
        .collect()
}

fn ctx_error() -> GatewayError {
    GatewayError::UpstreamError {
        status: 400,
        message: CTX_250K.to_string(),
    }
}

fn e500() -> GatewayError {
    GatewayError::UpstreamError {
        status: 500,
        message: "internal".into(),
    }
}

struct Rig {
    store: Arc<DeploymentStore>,
    router: Arc<Router>,
    fc: Arc<FlowController>,
    stats: Arc<RollbackStats>,
    pat: Vec<String>,
}

impl Rig {
    fn rb_ctx(&self) -> RollbackCtx<'_> {
        RollbackCtx {
            router: &self.router,
            flow_controller: &self.fc,
            stats: &self.stats,
            patterns: &self.pat,
            fc_queue_timeout_secs: 1,
        }
    }
}

/// Tiny helper: build a Router over the given per-model pools.
fn router_with(pools: &[(&str, Vec<Arc<dyn Provider>>)]) -> (Arc<DeploymentStore>, Arc<Router>) {
    let store = Arc::new(DeploymentStore::new());
    for (model, providers) in pools {
        for p in providers {
            store.add_deployment(model, p.clone());
        }
    }
    let router = Arc::new(Router::new(
        store.clone(),
        Arc::new(boom_routing::AliasStore::new()),
        Arc::new(boom_routing::RoundRobinPolicy::new()),
    ));
    (store, router)
}

/// Run the chain for `model` whose first call failed on `failed` with
/// `first_error`. Returns (outcome parts): stage, serving dep, hops, result
/// (as ok/fail).
struct Ran {
    stage: Option<FallbackStage>,
    serving: Option<String>,
    hops: usize,
    ok: bool,
    retried: bool,
}

#[allow(clippy::too_many_arguments)]
async fn run_chain(
    rig: &Rig,
    model: &str,
    pool: Vec<Arc<dyn Provider>>,
    failed: Arc<dyn Provider>,
    first_error: &GatewayError,
    target: Option<&str>,
) -> Ran {
    let route = RollbackRoute {
        model,
        key_hash: Some("k1"),
        input_chars: 100,
        prefix_bytes: b"",
        candidates: &pool,
    };
    let failed_id = failed.deployment_id().unwrap().to_string();
    let req: ChatCompletionRequest = serde_json::from_str(r#"{"model":"m","messages":[]}"#).unwrap();
    let out = attempt_rollback_call(
        &rig.rb_ctx(),
        first_error,
        req,
        None,
        failed,
        Some(failed_id),
        None,
        false,
        None,
        &route,
        target,
    )
    .await;
    match out {
        RollbackOutcome::NoRetry => Ran {
            stage: None,
            serving: None,
            hops: 0,
            ok: false,
            retried: false,
        },
        RollbackOutcome::Retried {
            result,
            deployment_id,
            stage,
            hops,
            ..
        } => Ran {
            stage: Some(stage),
            serving: deployment_id,
            hops: hops.len(),
            ok: result.is_ok(),
            retried: true,
        },
    }
}

fn prov(p: RbProvider) -> Arc<dyn Provider> {
    Arc::new(p)
}

// ───────────────────────── 用例（§8.3）─────────────────────────

/// A1(200K) 报上下文错 → stage1 落最优档 A2(1M)（U2：最优档，不是最小可容层）。
#[tokio::test]
async fn stage1_context_error_picks_best_declared_tier() {
    let a1 = prov(RbProvider::failing("a1", Some(200_000), 400, CTX_250K));
    let a2 = prov(RbProvider::new("a2", Some(1_000_000)));
    let (store, router) = router_with(&[("m", vec![a1.clone(), a2.clone()])]);
    let rig = Rig {
        store,
        router,
        fc: Arc::new(FlowController::new()),
        stats: Arc::new(RollbackStats::new()),
        pat: patterns(),
    };

    let ran = run_chain(
        &rig,
        "m",
        vec![a1.clone(), a2.clone()],
        a1.clone(),
        &ctx_error(),
        None,
    )
    .await;

    assert!(ran.retried);
    assert!(ran.ok);
    assert_eq!(ran.stage, Some(FallbackStage::Same));
    assert_eq!(ran.serving.as_deref(), Some("a2"));
    assert_eq!(ran.hops, 1);

    let s = rig.stats.snapshot();
    assert_eq!(s.triggers, 1);
    assert_eq!(s.s1_selected, 1);
    assert_eq!(s.s1_success, 1);
}

/// stage1 也失败 → stage2 跨模型（U3 两跳平铺；hops 逐跳记录）。
#[tokio::test]
async fn stage1_failure_falls_through_to_stage2_cross_model() {
    let a1 = prov(RbProvider::failing("a1", Some(200_000), 500, "internal"));
    let a2 = prov(RbProvider::failing("a2", Some(1_000_000), 500, "internal"));
    let b1 = prov(RbProvider::new("b1", Some(1_000_000)));
    let (store, router) = router_with(&[
        ("a", vec![a1.clone(), a2.clone()]),
        ("b", vec![b1.clone()]),
    ]);
    store.set_rollback_target_mem("a", Some("b"));
    let rig = Rig {
        store,
        router,
        fc: Arc::new(FlowController::new()),
        stats: Arc::new(RollbackStats::new()),
        pat: patterns(),
    };

    let ran = run_chain(
        &rig,
        "a",
        vec![a1.clone(), a2.clone()],
        a1.clone(),
        &e500(),
        Some("b"),
    )
    .await;

    assert!(ran.retried);
    assert!(ran.ok);
    assert_eq!(ran.stage, Some(FallbackStage::Cross));
    assert_eq!(ran.serving.as_deref(), Some("b1"));
    // 逐跳记录：stage1 + stage2 两条，中间跳不丢（§4.1）。
    assert_eq!(ran.hops, 2);

    let s = rig.stats.snapshot();
    assert_eq!((s.triggers, s.s1_selected, s.s1_error), (1, 1, 1));
    assert_eq!((s.s2_selected, s.s2_success), (1, 1));
    // 不变式 ②：s1_error + s1_no_candidate = stage2 侧全部。
    assert_eq!(
        s.s1_error + s.s1_no_candidate,
        s.s2_selected + s.s2_unset + s.s2_no_target + s.s2_gate_skipped
    );
}

/// 全未声明池的可用性错误照常回退（U16：配置只影响优先级）。
#[tokio::test]
async fn availability_error_all_undeclared_pool_still_rolls_back() {
    let u1 = prov(RbProvider::failing("u1", None, 500, "internal"));
    let u2 = prov(RbProvider::new("u2", None));
    let (store, router) = router_with(&[("m", vec![u1.clone(), u2.clone()])]);
    let rig = Rig {
        store,
        router,
        fc: Arc::new(FlowController::new()),
        stats: Arc::new(RollbackStats::new()),
        pat: patterns(),
    };

    let ran = run_chain(
        &rig,
        "m",
        vec![u1.clone(), u2.clone()],
        u1.clone(),
        &e500(),
        None,
    )
    .await;

    assert!(ran.retried && ran.ok);
    assert_eq!(ran.stage, Some(FallbackStage::Same));
    assert_eq!(ran.serving.as_deref(), Some("u2"));
}

/// stage1 B 延伸（2026-11-28 二次拍板，异质池）：唯一声明实例报上下文错
/// → 声明候选为空 → 回退全实例普通排序兜一次，未声明兄弟接住。
/// 此前直接 400 透传（"救"方案只救未声明 origin，不救声明者自身）。
#[tokio::test]
async fn context_error_on_sole_declared_rescued_by_undeclared_fallback() {
    let a1 = prov(RbProvider::failing("a1", Some(200_000), 400, CTX_250K));
    let u1 = prov(RbProvider::new("u1", None)); // 未声明兄弟，健康
    let u2 = prov(RbProvider::new("u2", None));
    let (store, router) = router_with(&[("m", vec![a1.clone(), u1.clone(), u2.clone()])]);
    let rig = Rig {
        store,
        router,
        fc: Arc::new(FlowController::new()),
        stats: Arc::new(RollbackStats::new()),
        pat: patterns(),
    };

    let ran = run_chain(
        &rig,
        "m",
        vec![a1.clone(), u1.clone(), u2.clone()],
        a1.clone(),
        &ctx_error(),
        None,
    )
    .await;

    assert!(ran.retried && ran.ok, "undeclared fallback must rescue");
    assert_eq!(ran.stage, Some(FallbackStage::Same));
    assert!(ran.serving.as_deref() == Some("u1") || ran.serving.as_deref() == Some("u2"));
    let s = rig.stats.snapshot();
    assert_eq!((s.s1_selected, s.s1_success, s.s1_no_candidate), (1, 1, 0));
}

/// stage1 上下文能力门（§4.2 镜像，2026-11-28 三次拍板）：全部声明 1M
/// 的池，请求 > 1M → 同档重试可证必败 → 不试，直达 stage2 / 400。
#[tokio::test]
async fn same_tier_context_error_skips_futile_retry() {
    let a1 = prov(RbProvider::failing("a1", Some(1_000_000), 400, CTX_250K));
    let a2 = prov(RbProvider::new("a2", Some(1_000_000)));
    let (store, router) = router_with(&[("m", vec![a1.clone(), a2.clone()])]);
    let rig = Rig {
        store,
        router,
        fc: Arc::new(FlowController::new()),
        stats: Arc::new(RollbackStats::new()),
        pat: patterns(),
    };

    // CTX_250K 请求 250K，两个实例都是 1M 声明 → 门不拦（1M ≥ 250K）
    // → 正常在 a2 重试成功。
    let ran = run_chain(
        &rig,
        "m",
        vec![a1.clone(), a2.clone()],
        a1.clone(),
        &ctx_error(),
        None,
    )
    .await;
    assert!(ran.retried && ran.ok, "1M tier fits 250K — must retry");
    assert_eq!(ran.serving.as_deref(), Some("a2"));

    // 请求 1.5M（> 两个 1M 声明）→ 门拦掉全部声明候选 → 无兜底（无未声明）
    // → 不试 stage1，无 stage2 → NoRetry（400 透传）。
    let ctx_1_5m = GatewayError::UpstreamError {
        status: 400,
        message: r#"{"error":{"code":"InputTokenExceeded","message":"This model's maximum input length is 1000000 tokens. However, you requested 1500000 tokens."}}"#.to_string(),
    };
    let (store2, router2) = router_with(&[("m", vec![a1.clone(), a2.clone()])]);
    let rig2 = Rig {
        store: store2,
        router: router2,
        fc: Arc::new(FlowController::new()),
        stats: Arc::new(RollbackStats::new()),
        pat: patterns(),
    };
    let ran2 = run_chain(
        &rig2,
        "m",
        vec![a1.clone(), a2.clone()],
        a1.clone(),
        &ctx_1_5m,
        None,
    )
    .await;
    assert!(!ran2.retried, "1.5M > both 1M declarations — provably futile, must NOT retry");
    let s = rig2.stats.snapshot();
    assert_eq!((s.s1_no_candidate, s.s2_unset), (1, 1), "gate → no_candidate → unset");
}

/// 门 + 兜底交互：声明全被门拦 + 有未声明兄弟 → 兜底救（未声明=未知）。
#[tokio::test]
async fn gate_filters_declared_but_undeclared_fallback_rescues() {
    let a1 = prov(RbProvider::failing("a1", Some(1_000_000), 400,
        r#"{"error":{"code":"InputTokenExceeded","message":"This model's maximum input length is 1000000 tokens. However, you requested 1500000 tokens."}}"#));
    let a2 = prov(RbProvider::new("a2", Some(1_000_000)));
    let u1 = prov(RbProvider::new("u1", None)); // 未声明，实际可能 2M
    let (store, router) = router_with(&[("m", vec![a1.clone(), a2.clone(), u1.clone()])]);
    let rig = Rig {
        store,
        router,
        fc: Arc::new(FlowController::new()),
        stats: Arc::new(RollbackStats::new()),
        pat: patterns(),
    };

    let ran = run_chain(
        &rig,
        "m",
        vec![a1.clone(), a2.clone(), u1.clone()],
        a1.clone(),
        &ctx_error(), // CTX_250K — actually this is 250K which fits 1M... need a bigger one
        None,
    )
    .await;
    // CTX_250K 的 requested 是 250K，1M ≥ 250K 所以门不拦。
    // 需要用 1.5M 的错误才能触发门。
    let _ = ran; // 这个测试用下面的错误重跑

    let ctx_1_5m = GatewayError::UpstreamError {
        status: 400,
        message: r#"{"error":{"code":"InputTokenExceeded","message":"This model's maximum input length is 1000000 tokens. However, you requested 1500000 tokens."}}"#.to_string(),
    };
    let (store2, router2) = router_with(&[("m", vec![a1.clone(), a2.clone(), u1.clone()])]);
    let rig2 = Rig {
        store: store2,
        router: router2,
        fc: Arc::new(FlowController::new()),
        stats: Arc::new(RollbackStats::new()),
        pat: patterns(),
    };
    let ran2 = run_chain(
        &rig2,
        "m",
        vec![a1.clone(), a2.clone(), u1.clone()],
        a1.clone(),
        &ctx_1_5m,
        None,
    )
    .await;
    assert!(ran2.retried && ran2.ok, "undeclared fallback must rescue (unknown real ceiling)");
    assert_eq!(ran2.serving.as_deref(), Some("u1"));
    assert_eq!(ran2.stage, Some(FallbackStage::Same));
}

/// stage1 B 延伸第二面：全未声明多实例池的上下文错误也走 stage1 兜底
/// （此前 s1_no_candidate 直达 stage2；无目标时直接 400）。
#[tokio::test]
async fn context_error_all_undeclared_pool_stage1_fallback() {
    let u1 = prov(RbProvider::failing("u1", None, 400, CTX_250K));
    let u2 = prov(RbProvider::new("u2", None));
    let (store, router) = router_with(&[("m", vec![u1.clone(), u2.clone()])]);
    let rig = Rig {
        store,
        router,
        fc: Arc::new(FlowController::new()),
        stats: Arc::new(RollbackStats::new()),
        pat: patterns(),
    };

    let ran = run_chain(
        &rig,
        "m",
        vec![u1.clone(), u2.clone()],
        u1.clone(),
        &ctx_error(),
        None,
    )
    .await;

    assert!(ran.retried && ran.ok);
    assert_eq!(ran.stage, Some(FallbackStage::Same));
    assert_eq!(ran.serving.as_deref(), Some("u2"));
    let s = rig.stats.snapshot();
    assert_eq!((s.s1_selected, s.s1_success, s.s1_no_candidate), (1, 1, 0));
}

/// B 案回归（2026-11-28 拍板）：上下文错误 + 目标池全未声明 → 仍
/// 普通排序尝试一次（跨模型未声明 = 真实能力未知，不同模型的实际上限
/// 可能远大于源池；同池未声明 ≈ 同配置 ≈ 同样装不下，stage1 才保持
/// 仅声明规则）。成功即救回，s2_no_target 不计数。
#[tokio::test]
async fn context_error_all_undeclared_target_tries_once() {
    let u1 = prov(RbProvider::failing("u1", None, 400, CTX_250K));
    let t1 = prov(RbProvider::new("t1", None)); // 全未声明目标，健康
    let (store, router) = router_with(&[("m", vec![u1.clone()]), ("t", vec![t1.clone()])]);
    store.set_rollback_target_mem("m", Some("t"));
    let rig = Rig {
        store,
        router,
        fc: Arc::new(FlowController::new()),
        stats: Arc::new(RollbackStats::new()),
        pat: patterns(),
    };

    let ran = run_chain(&rig, "m", vec![u1.clone()], u1.clone(), &ctx_error(), Some("t")).await;

    assert!(ran.retried && ran.ok, "cross-model plain-order retry must rescue");
    assert_eq!(ran.stage, Some(FallbackStage::Cross));
    assert_eq!(ran.serving.as_deref(), Some("t1"));
    assert_eq!(ran.hops, 1); // stage1 从未发火（源池全未声明）

    let s = rig.stats.snapshot();
    assert_eq!((s.s1_no_candidate, s.s2_selected, s.s2_success), (1, 1, 1));
    assert_eq!(s.s2_no_target, 0, "all-undeclared target must NOT count as no_target");
}

/// 上下文错误 + 全未声明池 → stage1 无候选（声明=能力证明），由
/// 目标池的声明实例救（§2 候选集按错误类别；直达 stage2）。
#[tokio::test]
async fn context_error_undeclared_pool_rescued_by_declared_target() {
    let u1 = prov(RbProvider::failing("u1", None, 400, CTX_250K));
    let b1 = prov(RbProvider::new("b1", Some(1_000_000)));
    let (store, router) = router_with(&[("m", vec![u1.clone()]), ("b", vec![b1.clone()])]);
    store.set_rollback_target_mem("m", Some("b"));
    let rig = Rig {
        store,
        router,
        fc: Arc::new(FlowController::new()),
        stats: Arc::new(RollbackStats::new()),
        pat: patterns(),
    };

    let ran = run_chain(&rig, "m", vec![u1.clone()], u1.clone(), &ctx_error(), Some("b")).await;

    assert!(ran.retried && ran.ok);
    assert_eq!(ran.stage, Some(FallbackStage::Cross));
    assert_eq!(ran.serving.as_deref(), Some("b1"));
    // stage1 从未发火：只有一条 cross 跳。
    assert_eq!(ran.hops, 1);

    let s = rig.stats.snapshot();
    assert_eq!((s.s1_no_candidate, s.s2_selected, s.s2_success), (1, 1, 1));
}

/// 单实例 + 无目标 → NoRetry（链不启动计数 s2_unset 后原错误直返）。
#[tokio::test]
async fn single_instance_no_target_is_no_retry() {
    let u1 = prov(RbProvider::failing("u1", None, 500, "internal"));
    let (store, router) = router_with(&[("m", vec![u1.clone()])]);
    let rig = Rig {
        store,
        router,
        fc: Arc::new(FlowController::new()),
        stats: Arc::new(RollbackStats::new()),
        pat: patterns(),
    };

    let ran = run_chain(&rig, "m", vec![u1.clone()], u1.clone(), &e500(), None).await;

    assert!(!ran.retried);
    let s = rig.stats.snapshot();
    assert_eq!((s.triggers, s.s1_no_candidate, s.s2_unset), (1, 1, 1));
}

/// 目标档不足 → 门拦（§4.2：requested 250K vs 目标最大 200K，秒级空跑免掉）。
#[tokio::test]
async fn gate_skips_stage2_when_target_cannot_fit() {
    let a1 = prov(RbProvider::failing("a1", Some(500_000), 400, CTX_250K));
    let a2 = prov(RbProvider::failing("a2", Some(500_000), 400, CTX_250K));
    let t1 = prov(RbProvider::new("t1", Some(200_000)));
    let (store, router) = router_with(&[
        ("m", vec![a1.clone(), a2.clone()]),
        ("t", vec![t1.clone()]),
    ]);
    store.set_rollback_target_mem("m", Some("t"));
    let rig = Rig {
        store,
        router,
        fc: Arc::new(FlowController::new()),
        stats: Arc::new(RollbackStats::new()),
        pat: patterns(),
    };

    let ran = run_chain(
        &rig,
        "m",
        vec![a1.clone(), a2.clone()],
        a1.clone(),
        &ctx_error(),
        Some("t"),
    )
    .await;

    // stage1 重试过（落在 A2）并再次失败；门拦掉 stage2 → 返回 stage1 的错误。
    assert!(ran.retried);
    assert!(!ran.ok);
    assert_eq!(ran.stage, Some(FallbackStage::Same));
    assert_eq!(ran.serving.as_deref(), Some("a2"));
    let s = rig.stats.snapshot();
    assert_eq!(
        (s.s1_selected, s.s1_error, s.s2_gate_skipped, s.s2_selected),
        (1, 1, 1, 0)
    );
}

/// 目标未配但池 ≥2 实例：stage1 重试失败 → s2_unset，返回 stage1 错误。
#[tokio::test]
async fn stage1_error_without_target_returns_stage1_error() {
    let a1 = prov(RbProvider::failing("a1", Some(200_000), 500, "internal"));
    let a2 = prov(RbProvider::failing("a2", Some(1_000_000), 502, "bad gateway"));
    let (store, router) = router_with(&[("m", vec![a1.clone(), a2.clone()])]);
    let rig = Rig {
        store,
        router,
        fc: Arc::new(FlowController::new()),
        stats: Arc::new(RollbackStats::new()),
        pat: patterns(),
    };

    let ran = run_chain(
        &rig,
        "m",
        vec![a1.clone(), a2.clone()],
        a1.clone(),
        &e500(),
        None,
    )
    .await;

    assert!(ran.retried && !ran.ok);
    assert_eq!(ran.stage, Some(FallbackStage::Same));
    assert_eq!(ran.serving.as_deref(), Some("a2"));
    let s = rig.stats.snapshot();
    assert_eq!((s.s1_selected, s.s1_error, s.s2_unset), (1, 1, 1));
}

/// 混合声明池：未声明实例为可用性错误候选（§2 表）；上下文错误取声明子集。
#[tokio::test]
async fn mixed_pool_availability_uses_undeclared_as_lowest_bucket() {
    // 200K 声明实例失败 → 未声明实例是合法候选（最低档）。
    let a1 = prov(RbProvider::failing("a1", Some(200_000), 500, "internal"));
    let u1 = prov(RbProvider::new("u1", None));
    let (store, router) = router_with(&[("m", vec![a1.clone(), u1.clone()])]);
    let rig = Rig {
        store,
        router,
        fc: Arc::new(FlowController::new()),
        stats: Arc::new(RollbackStats::new()),
        pat: patterns(),
    };

    let ran = run_chain(
        &rig,
        "m",
        vec![a1.clone(), u1.clone()],
        a1.clone(),
        &e500(),
        None,
    )
    .await;
    assert!(ran.retried && ran.ok);
    assert_eq!(ran.serving.as_deref(), Some("u1"));
}

/// 重放 header 重绑（e2e RB-002 发现的 bug 回归）：stage1 重试必须把
/// 失败实例的自定义 header 换成重试实例的——否则带实例标记的 header
/// 把重试打到同一个注入故障上。
#[tokio::test]
async fn stage1_retry_rebinds_custom_headers() {
    let a = prov(
        RbProvider::failing("a1", Some(200_000), 500, "internal")
            .with_custom_header("x-e2e-instance", "a"),
    );
    let b_conc = std::sync::Arc::new(
        RbProvider::new("a2", Some(1_000_000))
            .with_custom_header("x-e2e-instance", "b"),
    );
    let b: Arc<dyn Provider> = b_conc.clone();
    let (store, router) = router_with(&[("m", vec![a.clone(), b.clone()])]);
    let rig = Rig {
        store,
        router,
        fc: Arc::new(FlowController::new()),
        stats: Arc::new(RollbackStats::new()),
        pat: patterns(),
    };

    let ran = run_chain(
        &rig,
        "m",
        vec![a.clone(), b.clone()],
        a.clone(),
        &e500(),
        None,
    )
    .await;
    assert!(ran.retried && ran.ok);

    // 健康实例收到的请求 headers 必须是它自己的标记（b），不是失败
    // 实例的（a）。
    let seen = b_conc.seen_headers();
    assert!(!seen.is_empty(), "retry must have reached instance b");
    for gh in &seen {
        assert_eq!(
            gh.get("x-e2e-instance").map(String::as_str),
            Some("b"),
            "retry headers must be re-targeted to the serving deployment"
        );
    }
}

/// 不变式 ①②③④ 在混合场景后仍成立（dump_snapshot 同源口径）。
#[tokio::test]
async fn stats_invariants_after_mixed_runs() {
    let a1 = prov(RbProvider::failing("a1", Some(200_000), 500, "internal"));
    let a2 = prov(RbProvider::failing("a2", Some(1_000_000), 500, "internal"));
    let b1 = prov(RbProvider::new("b1", Some(1_000_000)));
    let (store, router) = router_with(&[
        ("m", vec![a1.clone(), a2.clone()]),
        ("b", vec![b1.clone()]),
    ]);
    store.set_rollback_target_mem("m", Some("b"));
    let store_handle = store.clone();
    let rig = Rig {
        store,
        router,
        fc: Arc::new(FlowController::new()),
        stats: Arc::new(RollbackStats::new()),
        pat: patterns(),
    };

    // 三次链运行：两跳成功 / stage1 失败目标未配（先移除目标）/ 上下文门拦。
    let pool = vec![a1.clone(), a2.clone()];
    let r1 = run_chain(&rig, "m", pool.clone(), a1.clone(), &e500(), Some("b")).await;
    assert!(r1.ok);

    store_handle.set_rollback_target_mem("m", None);
    let _r2 = run_chain(&rig, "m", pool.clone(), a1.clone(), &e500(), None).await;

    store_handle.set_rollback_target_mem("m", Some("t")); // 目标池 t 不存在
    let _r3 = run_chain(&rig, "m", pool.clone(), a1.clone(), &e500(), Some("t")).await;

    let s = rig.stats.snapshot();
    assert_eq!(
        s.triggers,
        s.s1_selected + s.s1_no_candidate,
        "inv1: triggers = s1_selected + s1_no_candidate"
    );
    assert_eq!(
        s.s1_error + s.s1_no_candidate,
        s.s2_selected + s.s2_unset + s.s2_no_target + s.s2_gate_skipped,
        "inv2: stage2 entries = s1_error + s1_no_candidate"
    );
    assert_eq!(
        s.s1_selected,
        s.s1_success + s.s1_error + s.s1_guard_error,
        "inv3a"
    );
    assert_eq!(
        s.s2_selected,
        s.s2_success + s.s2_error + s.s2_guard_error,
        "inv3b"
    );
}
