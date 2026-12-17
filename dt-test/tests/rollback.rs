//! 通用回退链集成用例（docs/rollback-design.md §8.3）。
//!
//! 2026-12-14 重构后：执行编排移入 boom-main `dispatch::attempt`（统一
//! 入口），本套件改为驱动该入口——场景与断言与旧 boom-rollback 链版本
//! 一一对应（决策等价性的验收基线），并新增健康信号不变量：
//! **每次调用失败即入账**（被救回/中途断连的失败不再被吸收）。
//!
//! 覆盖：候选集按错误类别（U6）、统一最优档选择（U2）、两跳平铺（U3）、
//! stage1 无候选落穿 stage2、stage2 上下文能力门（§4.2）、stats 链词表
//! 不变式（§6.1）、重试 header 重绑（RB-002）、取消记账、逐跳健康上报。
//!
//! 无 DB 形态：AppState::from_config(无 DB)；回退目标直接以
//! `target_models` 参数注入（生产路径来自 store）。

use async_trait::async_trait;
use boom_core::error::GatewayError;
use boom_core::kv_event::PreparedPrefix;
use boom_core::provider::Provider;
use boom_core::types::{ChatCompletionRequest, ChatCompletionResponse, ChatStream};
use boom_main::dispatch::{self, AttemptArgs, ExecutedHop};
use boom_main::state::AppState;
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
    fn kv_worker_id(&self) -> Option<&str> {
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
        request: &ChatCompletionRequest,
    ) -> Result<ChatCompletionResponse, GatewayError> {
        self.seen
            .lock()
            .unwrap()
            .push(request.gateway_headers.clone());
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
        _request: &ChatCompletionRequest,
    ) -> Result<ChatStream, GatewayError> {
        Err(GatewayError::ConfigError(
            "stream not used in chain tests".into(),
        ))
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

/// 401 — 实例类失败（is_deployment_failure 为真），健康上报不变量的
/// 断言载体（500/超时按产品语义不上报健康）。
fn e401() -> GatewayError {
    GatewayError::UpstreamError {
        status: 401,
        message: "auth broken".into(),
    }
}

/// Minimal no-DB AppState with fake-pool router swapped in.
async fn state_with(
    pools: &[(&str, Vec<Arc<dyn Provider>>)],
    health_auto_offline: bool,
) -> AppState {
    let yaml = if health_auto_offline {
        "server:\n  port: 4000\ndeployment_health_check:\n  request_failure_auto_offline_enabled: true\n  request_failure_threshold: 3\n"
    } else {
        "server:\n  port: 4000\n"
    };
    let config: boom_config::Config = serde_yaml::from_str(yaml).expect("parse config yaml");
    let mut state = AppState::from_config(config, None).await.expect("build AppState");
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
    state.router = router;
    state.deployment_store = store;
    state
}

/// Run the unified entry for `model` whose first call (on `failed`) would
/// fail with `first_error` semantics… — NOTE: with the unified entry the
/// FIRST call is executed by dispatch itself, so the fixture marks the
/// failed provider as failing (its chat returns the error) and `attempt`
/// discovers it by calling. `targets` is the model-level rollback target
/// list (None → empty).
struct Ran {
    stage: Option<boom_rollback::FallbackStage>,
    serving: Option<String>,
    hops: usize,
    ok: bool,
    retried: bool,
}

#[allow(clippy::too_many_arguments)]
async fn run_attempt(
    state: &AppState,
    model: &str,
    pool: Vec<Arc<dyn Provider>>,
    failed: Arc<dyn Provider>,
    target: Option<&str>,
) -> Ran {
    let pat = patterns();
    let prepared = PreparedPrefix::default();
    let req: ChatCompletionRequest =
        serde_json::from_str(r#"{"model":"m","messages":[]}"#).unwrap();
    let args = AttemptArgs {
        state,
        first: boom_rollback::Hop {
            provider: failed.clone(),
            deployment_id: failed.deployment_id().map(str::to_string),
            model: model.to_string(),
            stage: boom_rollback::FallbackStage::Same,
        },
        first_kv_hit_blocks: 0,
        first_kv_input_blocks: 0,
        candidates: &pool,
        patterns: &pat,
        target_models: &target.map(|t| vec![t.to_string()]).unwrap_or_default(),
        perm_gate: None,
        prepared: &prepared,
        fc_timeout: std::time::Duration::from_secs(1),
        is_vip: false,
        key_alias: None,
        key_hash: None,
        input_chars: 100,
        call: dispatch::call_chat,
        req: &req,
        call_ctx: None,
        on_upstream_start: None,
    };
    match dispatch::attempt(&args).await {
        Err(err) => Ran {
            // An Err with hops means retries fired and the LAST hop failed
            // (old Retried{Err} arm); empty hops = the chain never retried
            // (old NoRetry arm).
            stage: None,
            serving: None,
            hops: err.hops.len(),
            ok: false,
            retried: !err.hops.is_empty(),
        },
        Ok(ok) => Ran {
            stage: if ok.retried { Some(ok.stage) } else { None },
            serving: ok.deployment_id,
            hops: ok.hops.len(),
            ok: true,
            retried: ok.retried,
        },
    }
}

fn hops_of(ok: &dispatch::AttemptOk) -> &[ExecutedHop] {
    &ok.hops
}

fn prov(p: RbProvider) -> Arc<dyn Provider> {
    Arc::new(p)
}

fn failure_count(state: &AppState, dep: &str) -> u32 {
    state
        .request_failure_counter
        .get(dep)
        .map(|c| c.load(std::sync::atomic::Ordering::Relaxed))
        .unwrap_or(0)
}

// ───────────────────────── 用例（§8.3）─────────────────────────

/// A1(200K) 报上下文错 → stage1 落最优档 A2(1M)（U2：最优档，不是最小可容层）。
#[tokio::test]
async fn stage1_context_error_picks_best_declared_tier() {
    let a1 = prov(RbProvider::failing("a1", Some(200_000), 400, CTX_250K));
    let a2 = prov(RbProvider::new("a2", Some(1_000_000)));
    let state = state_with(&[("m", vec![a1.clone(), a2.clone()])], false).await;

    let ran = run_attempt(&state, "m", vec![a1.clone(), a2.clone()], a1.clone(), None).await;

    assert!(ran.retried);
    assert!(ran.ok);
    assert_eq!(ran.stage, Some(boom_rollback::FallbackStage::Same));
    assert_eq!(ran.serving.as_deref(), Some("a2"));
    assert_eq!(ran.hops, 1);

    let s = state.rollback_stats.snapshot();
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
    let state = state_with(
        &[("a", vec![a1.clone(), a2.clone()]), ("b", vec![b1.clone()])],
        false,
    )
    .await;

    let ran = run_attempt(
        &state,
        "a",
        vec![a1.clone(), a2.clone()],
        a1.clone(),
        Some("b"),
    )
    .await;

    assert!(ran.retried);
    assert!(ran.ok);
    assert_eq!(ran.stage, Some(boom_rollback::FallbackStage::Cross));
    assert_eq!(ran.serving.as_deref(), Some("b1"));
    // 逐跳记录：stage1 + stage2 两条，中间跳不丢（§4.1）。
    assert_eq!(ran.hops, 2);

    let s = state.rollback_stats.snapshot();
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
    let state = state_with(&[("m", vec![u1.clone(), u2.clone()])], false).await;

    let ran = run_attempt(&state, "m", vec![u1.clone(), u2.clone()], u1.clone(), None).await;

    assert!(ran.retried && ran.ok);
    assert_eq!(ran.stage, Some(boom_rollback::FallbackStage::Same));
    assert_eq!(ran.serving.as_deref(), Some("u2"));
}

/// stage1 B 延伸（2026-11-28 二次拍板，异质池）：唯一声明实例报上下文错
/// → 声明候选为空 → 回退全实例普通排序兜一次，未声明兄弟接住。
#[tokio::test]
async fn context_error_on_sole_declared_rescued_by_undeclared_fallback() {
    let a1 = prov(RbProvider::failing("a1", Some(200_000), 400, CTX_250K));
    let u1 = prov(RbProvider::new("u1", None)); // 未声明兄弟，健康
    let u2 = prov(RbProvider::new("u2", None));
    let state = state_with(&[("m", vec![a1.clone(), u1.clone(), u2.clone()])], false).await;

    let ran = run_attempt(
        &state,
        "m",
        vec![a1.clone(), u1.clone(), u2.clone()],
        a1.clone(),
        None,
    )
    .await;

    assert!(ran.retried && ran.ok, "undeclared fallback must rescue");
    assert_eq!(ran.stage, Some(boom_rollback::FallbackStage::Same));
    assert!(ran.serving.as_deref() == Some("u1") || ran.serving.as_deref() == Some("u2"));
    let s = state.rollback_stats.snapshot();
    assert_eq!((s.s1_selected, s.s1_success, s.s1_no_candidate), (1, 1, 0));
}

/// stage1 B 延伸第二面：全未声明多实例池的上下文错误也走 stage1 兜底。
#[tokio::test]
async fn context_error_all_undeclared_pool_stage1_fallback() {
    let u1 = prov(RbProvider::failing("u1", None, 400, CTX_250K));
    let u2 = prov(RbProvider::new("u2", None));
    let state = state_with(&[("m", vec![u1.clone(), u2.clone()])], false).await;

    let ran = run_attempt(&state, "m", vec![u1.clone(), u2.clone()], u1.clone(), None).await;

    assert!(ran.retried && ran.ok);
    assert_eq!(ran.stage, Some(boom_rollback::FallbackStage::Same));
    assert_eq!(ran.serving.as_deref(), Some("u2"));
    let s = state.rollback_stats.snapshot();
    assert_eq!((s.s1_selected, s.s1_success, s.s1_no_candidate), (1, 1, 0));
}

/// stage2 B 案（2026-11-28）：全未声明 TARGET 池也试一次（跨模型未声明 =
/// 真实能力未知）。stage1 从未发火（源池全未声明 + 唯一声明失败语义）。
#[tokio::test]
async fn context_error_all_undeclared_target_tries_once() {
    let a1 = prov(RbProvider::failing("a1", Some(200_000), 400, CTX_250K));
    let t1 = prov(RbProvider::new("t1", None));
    let state = state_with(
        &[("m", vec![a1.clone()]), ("t", vec![t1.clone()])],
        false,
    )
    .await;

    let ran = run_attempt(&state, "m", vec![a1.clone()], a1.clone(), Some("t")).await;

    assert!(ran.retried && ran.ok, "undeclared target must get one try");
    assert_eq!(ran.stage, Some(boom_rollback::FallbackStage::Cross));
    assert_eq!(ran.serving.as_deref(), Some("t1"));
    assert_eq!(ran.hops, 1); // stage1 从未发火（源池单实例）
    let s = state.rollback_stats.snapshot();
    assert_eq!((s.s1_no_candidate, s.s2_selected, s.s2_success), (1, 1, 1));
}

/// 源池全未声明 + 声明目标：stage1 不生效（上下文错误无声明候选），
/// 直达 stage2 的声明档。
#[tokio::test]
async fn context_error_undeclared_pool_rescued_by_declared_target() {
    let u1 = prov(RbProvider::failing("u1", None, 400, CTX_250K));
    let b1 = prov(RbProvider::new("b1", Some(1_000_000)));
    let state = state_with(
        &[("m", vec![u1.clone()]), ("b", vec![b1.clone()])],
        false,
    )
    .await;

    let ran = run_attempt(&state, "m", vec![u1.clone()], u1.clone(), Some("b")).await;

    assert!(ran.retried && ran.ok);
    assert_eq!(ran.stage, Some(boom_rollback::FallbackStage::Cross));
    assert_eq!(ran.serving.as_deref(), Some("b1"));
    // 单实例源池：stage1 无候选（唯一实例失败），链直达 stage2。
    assert_eq!(ran.hops, 1);
    let s = state.rollback_stats.snapshot();
    assert_eq!((s.s1_no_candidate, s.s2_selected, s.s2_success), (1, 1, 1));
}

/// 单实例 + 无目标：inert——链从未进入（trigger 零计数）。
#[tokio::test]
async fn single_instance_no_target_is_no_retry() {
    let a1 = prov(RbProvider::failing("a1", Some(200_000), 500, "internal"));
    let state = state_with(&[("m", vec![a1.clone()])], false).await;

    let ran = run_attempt(&state, "m", vec![a1.clone()], a1.clone(), None).await;

    assert!(!ran.retried);
    let s = state.rollback_stats.snapshot();
    // Inert 池静默：链从未进入（重构后由 planner 能力门保证——
    // 旧行为是 handler rb_capable 分支不进链，trigger 同样为零）。
    assert_eq!(s.triggers, 0);
}

/// 目标池最大声明档 < requested → stage2 门拦，返回 stage1 的错误。
#[tokio::test]
async fn gate_skips_stage2_when_target_cannot_fit() {
    let a1 = prov(RbProvider::failing("a1", Some(500_000), 400, CTX_250K));
    let a2 = prov(RbProvider::failing("a2", Some(500_000), 400, CTX_250K));
    let t1 = prov(RbProvider::new("t1", Some(200_000)));
    let state = state_with(
        &[("m", vec![a1.clone(), a2.clone()]), ("t", vec![t1.clone()])],
        false,
    )
    .await;

    let outcome = {
        // 需要保留 Err 终态细节：直接跑 attempt 拿 AttemptErr。
        let pat = patterns();
        let prepared = PreparedPrefix::default();
        let req: ChatCompletionRequest =
            serde_json::from_str(r#"{"model":"m","messages":[]}"#).unwrap();
        let pool = vec![a1.clone(), a2.clone()];
        let args = AttemptArgs {
            state: &state,
            first: boom_rollback::Hop {
                provider: a1.clone(),
                deployment_id: Some("a1".into()),
                model: "m".into(),
                stage: boom_rollback::FallbackStage::Same,
            },
            first_kv_hit_blocks: 0,
            first_kv_input_blocks: 0,
            candidates: &pool,
            patterns: &pat,
            target_models: &["t".to_string()],
            perm_gate: None,
            prepared: &prepared,
            fc_timeout: std::time::Duration::from_secs(1),
            is_vip: false,
            key_alias: None,
            key_hash: None,
            input_chars: 100,
            call: dispatch::call_chat,
            req: &req,
            call_ctx: None,
            on_upstream_start: None,
        };
        dispatch::attempt(&args).await
    };

    let ran = match &outcome {
        Ok(ok) => Ran {
            stage: if ok.retried { Some(ok.stage) } else { None },
            serving: ok.deployment_id.clone(),
            hops: ok.hops.len(),
            ok: true,
            retried: ok.retried,
        },
        Err(err) => Ran {
            stage: None,
            serving: None,
            hops: err.hops.len(),
            ok: false,
            retried: !err.hops.is_empty(),
        },
    };

    // stage1 重试过（落在 A2）并再次失败；门拦掉 stage2 → 返回 stage1 的错误。
    assert!(ran.retried);
    assert!(!ran.ok);
    assert_eq!(ran.hops, 1);
    let s = state.rollback_stats.snapshot();
    assert_eq!(
        (s.s1_selected, s.s1_error, s.s2_gate_skipped, s.s2_selected),
        (1, 1, 1, 0)
    );
}

/// 目标未配但池 ≥2 实例：stage1 重试失败 → s2_unset，返回 stage1 错误。
#[tokio::test]
async fn stage1_error_without_target_returns_stage1_error() {
    let a1 = prov(RbProvider::failing("a1", Some(200_000), 500, "internal"));
    let a2 = prov(RbProvider::failing(
        "a2",
        Some(1_000_000),
        502,
        "bad gateway",
    ));
    let state = state_with(&[("m", vec![a1.clone(), a2.clone()])], false).await;

    let ran = run_attempt(&state, "m", vec![a1.clone(), a2.clone()], a1.clone(), None).await;

    assert!(ran.retried && !ran.ok);
    assert_eq!(ran.hops, 1);
    let s = state.rollback_stats.snapshot();
    assert_eq!((s.s1_selected, s.s1_error, s.s2_unset), (1, 1, 1));
}

/// 混合声明池：未声明实例为可用性错误候选（§2 表）。
#[tokio::test]
async fn mixed_pool_availability_uses_undeclared_as_lowest_bucket() {
    // 200K 声明实例失败 → 未声明实例是合法候选（最低档）。
    let a1 = prov(RbProvider::failing("a1", Some(200_000), 500, "internal"));
    let u1 = prov(RbProvider::new("u1", None));
    let state = state_with(&[("m", vec![a1.clone(), u1.clone()])], false).await;

    let ran = run_attempt(&state, "m", vec![a1.clone(), u1.clone()], a1.clone(), None).await;

    assert!(ran.retried && ran.ok);
    assert_eq!(ran.serving.as_deref(), Some("u1"));
}

/// RB-002 回归：重试的 gateway_headers 必须重绑到新实例的自定义头。
#[tokio::test]
async fn stage1_retry_rebinds_custom_headers() {
    let a = prov(
        RbProvider::failing("a1", Some(200_000), 500, "internal")
            .with_custom_header("x-e2e-instance", "a"),
    );
    let b_conc = std::sync::Arc::new(
        RbProvider::new("a2", Some(1_000_000)).with_custom_header("x-e2e-instance", "b"),
    );
    let b: Arc<dyn Provider> = b_conc.clone();
    let state = state_with(&[("m", vec![a.clone(), b.clone()])], false).await;

    let ran = run_attempt(&state, "m", vec![a.clone(), b.clone()], a.clone(), None).await;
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
    let state = state_with(
        &[("m", vec![a1.clone(), a2.clone()]), ("b", vec![b1.clone()])],
        false,
    )
    .await;

    // 三次链运行：两跳成功 / 目标未配 / 目标池不存在。
    let pool = vec![a1.clone(), a2.clone()];
    let r1 = run_attempt(&state, "m", pool.clone(), a1.clone(), Some("b")).await;
    assert!(r1.ok);

    let _r2 = run_attempt(&state, "m", pool.clone(), a1.clone(), None).await;
    let _r3 = run_attempt(&state, "m", pool.clone(), a1.clone(), Some("t")).await;

    let s = state.rollback_stats.snapshot();
    assert_eq!(
        s.triggers,
        s.s1_selected + s.s1_no_candidate,
        "inv1: triggers = s1_selected + s.s1_no_candidate"
    );
    assert_eq!(
        s.s1_error + s.s1_no_candidate,
        s.s2_selected + s.s2_unset + s.s2_no_target + s.s2_gate_skipped,
        "inv2: stage2 entries = s1_error + s1_no_candidate"
    );
    assert_eq!(
        s.s1_selected,
        s.s1_success + s.s1_error + s.s1_guard_error + s.s1_cancelled,
        "inv3a"
    );
    assert_eq!(
        s.s2_selected,
        s.s2_success + s.s2_error + s.s2_guard_error + s.s2_cancelled,
        "inv3b"
    );
}

// ── 健康信号不变量（2026-12-14 重构的核心新增）──────────────────

/// 被救回的首试失败也入账（旧语义：回退成功 → 失败被吸收 → 坏实例
/// 永远进不了摘除计数——playbook 坑 3b 的拍板落地）。
#[tokio::test]
async fn rescued_failure_still_reports_health() {
    // 401 = 实例类失败（is_deployment_failure 为真）。
    let a1 = prov(RbProvider::failing("a1", Some(200_000), 401, "auth broken"));
    let a2 = prov(RbProvider::new("a2", Some(1_000_000)));
    let state = state_with(&[("m", vec![a1.clone(), a2.clone()])], true).await;

    let ran = run_attempt(&state, "m", vec![a1.clone(), a2.clone()], a1.clone(), None).await;
    assert!(ran.retried && ran.ok, "stage1 rescue");
    assert_eq!(
        failure_count(&state, "a1"),
        1,
        "rescued failure must count toward the failed deployment's health"
    );
    assert_eq!(
        failure_count(&state, "a2"),
        0,
        "serving deployment counter stays clean"
    );
}

/// 每跳失败独立入账：a1 失败 → stage1 的 a2 也失败 → stage2 的 b1 救回
/// ——a1 与 a2 各自计数，互不清零（reset 只作用于成功跳）。
#[tokio::test]
async fn every_failed_hop_reports_health_independently() {
    let a1 = prov(RbProvider::failing("a1", Some(200_000), 401, "auth broken"));
    let a2 = prov(RbProvider::failing("a2", Some(1_000_000), 403, "forbidden"));
    let b1 = prov(RbProvider::new("b1", Some(1_000_000)));
    let state = state_with(
        &[("a", vec![a1.clone(), a2.clone()]), ("b", vec![b1.clone()])],
        true,
    )
    .await;

    let ran = run_attempt(
        &state,
        "a",
        vec![a1.clone(), a2.clone()],
        a1.clone(),
        Some("b"),
    )
    .await;
    assert!(ran.retried && ran.ok, "stage2 rescue");
    assert_eq!(failure_count(&state, "a1"), 1);
    assert_eq!(failure_count(&state, "a2"), 1, "middle hop counts too");
    assert_eq!(failure_count(&state, "b1"), 0);
}

/// 非实例类失败（5xx）不进健康计数（is_deployment_failure 过滤——
/// 摘除语义保持：瞬态 5xx 不摘实例）。
#[tokio::test]
async fn transient_5xx_does_not_report_health() {
    let a1 = prov(RbProvider::failing("a1", Some(200_000), 500, "internal"));
    let a2 = prov(RbProvider::new("a2", Some(1_000_000)));
    let state = state_with(&[("m", vec![a1.clone(), a2.clone()])], true).await;

    let ran = run_attempt(&state, "m", vec![a1.clone(), a2.clone()], a1.clone(), None).await;
    assert!(ran.retried && ran.ok);
    assert_eq!(failure_count(&state, "a1"), 0, "5xx is not a deployment failure");
}

// ── 取消记账（2026-12-01 修复回归，移植到统一入口）─────────────

/// 永不返回的 provider：把 stage1 重试吊在 await 点上。
struct HangingProvider {
    dep: &'static str,
}

#[async_trait]
impl Provider for HangingProvider {
    fn name(&self) -> &str {
        "hang"
    }
    fn models(&self) -> &[String] {
        &[]
    }
    fn deployment_id(&self) -> Option<&str> {
        Some(self.dep)
    }
    async fn chat(
        &self,
        _request: &ChatCompletionRequest,
    ) -> Result<ChatCompletionResponse, GatewayError> {
        std::future::pending::<()>().await;
        unreachable!()
    }
    async fn chat_stream(
        &self,
        _request: &ChatCompletionRequest,
    ) -> Result<ChatStream, GatewayError> {
        unreachable!()
    }
}

/// 客户端断连（drop 整条 attempt future）在 stage1 重试挂起时发生：
/// cancelled 终态必须落账（不变式 ③ 收口），且健康信号已在调用前
/// 入账（本场景首跳 401 失败——即便断连，a1 的计数已在）。
#[tokio::test]
async fn dropped_mid_retry_records_cancelled_terminal_and_keeps_health() {
    let failed = prov(RbProvider::failing("d1", Some(200_000), 401, "auth broken"));
    let hang: Arc<dyn Provider> = Arc::new(HangingProvider { dep: "d2" });
    let state = state_with(&[("m", vec![failed.clone(), hang.clone()])], true).await;

    let pat = patterns();
    let prepared = PreparedPrefix::default();
    let req: ChatCompletionRequest =
        serde_json::from_str(r#"{"model":"m","messages":[]}"#).unwrap();
    let pool = vec![failed.clone(), hang.clone()];
    let args = AttemptArgs {
        state: &state,
        first: boom_rollback::Hop {
            provider: failed.clone(),
            deployment_id: Some("d1".into()),
            model: "m".into(),
            stage: boom_rollback::FallbackStage::Same,
        },
        first_kv_hit_blocks: 0,
        first_kv_input_blocks: 0,
        candidates: &pool,
        patterns: &pat,
        target_models: &[],
        perm_gate: None,
        prepared: &prepared,
        fc_timeout: std::time::Duration::from_secs(1),
        is_vip: false,
        key_alias: None,
        key_hash: None,
        input_chars: 10,
        call: dispatch::call_chat,
        req: &req,
        call_ctx: None,
        on_upstream_start: None,
    };
    let fut = dispatch::attempt(&args);
    // 外部超时 ≈ 客户端断开：drop 整条 future（挂起的重试被中止）。
    let out = tokio::time::timeout(std::time::Duration::from_millis(100), fut).await;
    assert!(
        out.is_err(),
        "hanging retry must not resolve within the window"
    );

    let s = state.rollback_stats.snapshot();
    assert_eq!(s.s1_selected, 1, "selection happened before the hang");
    assert_eq!(
        s.s1_cancelled, 1,
        "dropped mid-retry must record a cancelled terminal"
    );
    assert_eq!(s.s1_success + s.s1_error + s.s1_guard_error, 0);
    assert_eq!(
        s.s1_selected,
        s.s1_success + s.s1_error + s.s1_guard_error + s.s1_cancelled,
        "invariant ③ closes with the cancelled bucket"
    );
    // 健康信号在调用结果时刻入账——断连丢不了它（首跳 401 已计数）。
    assert_eq!(failure_count(&state, "d1"), 1);
}

// ───────────────────────── dispatch lazy-card integration ─────────────────

/// Build a real kvc_aware AppState (real TokenPrefixIndex + KvcAwarePolicy
/// router, built by from_config) and register the fake pools in its store.
/// Unlike `state_with`, the router is NOT replaced — dispatch's lazy-card
/// selection and the kvc orchestrator must share the real policy + trie.
async fn state_kvc_with(pools: &[(&str, Vec<Arc<dyn Provider>>)]) -> AppState {
    let yaml = "server:\n  port: 4000\nrouter_settings:\n  schedule_policy: kvc_aware\n";
    let config: boom_config::Config = serde_yaml::from_str(yaml).expect("parse config yaml");
    let state = AppState::from_config(config, None)
        .await
        .expect("build kvc AppState");
    for (model, providers) in pools {
        for p in providers {
            state.deployment_store.add_deployment(model, p.clone());
        }
    }
    state
}

fn big_req(marker: &str) -> ChatCompletionRequest {
    serde_json::from_value(serde_json::json!({
        "model": "a",
        "messages": [
            {"role": "user", "content": format!("{}-{}", marker, "x".repeat(1024))}
        ]
    }))
    .unwrap()
}

fn kvc_blocks(state: &AppState) -> usize {
    let g = state.kv_index.load();
    (**g).as_ref().map(|i| i.block_count()).unwrap_or(0)
}

/// Review follow-up #2: full chain for the lazy prefix card.
/// single-candidate source pool fails → stage2 multi-candidate target pool:
/// dispatch lazily computes the card, threads it into select and returns it
/// via AttemptOk.lazy_prepared; handler records it under the serving model
/// and the next same-prefix request affinitizes to the rescued worker.
#[tokio::test]
async fn lazy_card_stage2_single_source_multi_target_full_chain() {
    let a1 = prov(RbProvider::failing("a1", Some(200_000), 400, CTX_250K));
    let b1 = prov(RbProvider::new("b1", Some(1_000_000)));
    let b2 = prov(RbProvider::new("b2", Some(1_000_000)));
    let state = state_kvc_with(&[("a", vec![a1.clone()]), ("b", vec![b1.clone(), b2.clone()])]).await;

    let req = big_req("lazy-chain");
    let pat = patterns();
    let prepared = PreparedPrefix::default();
    let args = AttemptArgs {
        state: &state,
        first: boom_rollback::Hop {
            provider: a1.clone(),
            deployment_id: a1.deployment_id().map(str::to_string),
            model: "a".to_string(),
            stage: boom_rollback::FallbackStage::Same,
        },
        first_kv_hit_blocks: 0,
        first_kv_input_blocks: 0,
        candidates: std::slice::from_ref(&a1),
        patterns: &pat,
        target_models: &["b".to_string()],
        perm_gate: None,
        prepared: &prepared,
        fc_timeout: std::time::Duration::from_secs(1),
        is_vip: false,
        key_alias: None,
        key_hash: Some("k1".to_string()),
        input_chars: 100,
        call: dispatch::call_chat,
        req: &req,
        call_ctx: None,
        on_upstream_start: None,
    };
    let ok = match dispatch::attempt(&args).await {
        Ok(ok) => ok,
        Err(err) => panic!("stage2 must rescue, got error: {}", err.error),
    };
    assert!(ok.retried);
    assert_eq!(ok.stage, boom_rollback::FallbackStage::Cross);
    assert_eq!(ok.serving_model, "b");
    let card = ok
        .lazy_prepared
        .clone()
        .expect("dispatch must lazily build a card for a 2-candidate target pool");
    assert!(
        card.total_blocks() > 0,
        "lazy card must contain full 512B blocks (got total_bytes={})",
        card.total_bytes
    );

    // Handler-equivalent Ok path: record under the serving (target) model
    // with the lazy card.
    state.kvc_orchestrator.record_success(
        &ok.serving_model,
        ok.provider.kv_worker_id(),
        card,
    );
    for _ in 0..400 {
        if kvc_blocks(&state) > 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(kvc_blocks(&state) > 0, "lazy card must be recorded in trie");

    // Next same-prefix request over the target pool affinitizes to the
    // rescuing worker and reports a hit.
    let cfg: boom_config::Config = serde_yaml::from_str(
        "server:\n  port: 4000\nrouter_settings:\n  schedule_policy: kvc_aware\n",
    )
    .unwrap();
    let target_cands = state.router.candidates_for("b").expect("b candidates");
    assert_eq!(target_cands.len(), 2);
    let rr = state
        .kvc_orchestrator
        .route(&cfg, "b", "k1", 100, &req, &target_cands)
        .await
        .expect("multi-candidate route returns Some");
    assert!(
        rr.kv_hit_blocks.unwrap_or(0) > 0,
        "same-prefix request must hit the learned target trie"
    );
    assert_eq!(
        rr.provider.kv_worker_id(),
        ok.provider.kv_worker_id(),
        "affinity must return the rescuing worker"
    );
}

/// Review follow-up #2 second half: single-candidate direct success never
/// computes a card and never writes the trie (zero-cost fast path).
#[tokio::test]
async fn single_candidate_direct_success_no_card_no_trie_write() {
    let c1 = prov(RbProvider::new("c1", Some(1_000_000)));
    let state = state_kvc_with(&[("c", vec![c1.clone()])]).await;
    assert_eq!(kvc_blocks(&state), 0);

    let req = big_req("direct");
    let pat = patterns();
    let prepared = PreparedPrefix::default();
    let args = AttemptArgs {
        state: &state,
        first: boom_rollback::Hop {
            provider: c1.clone(),
            deployment_id: c1.deployment_id().map(str::to_string),
            model: "c".to_string(),
            stage: boom_rollback::FallbackStage::Same,
        },
        first_kv_hit_blocks: 0,
        first_kv_input_blocks: 0,
        candidates: std::slice::from_ref(&c1),
        patterns: &pat,
        target_models: &[],
        perm_gate: None,
        prepared: &prepared,
        fc_timeout: std::time::Duration::from_secs(1),
        is_vip: false,
        key_alias: None,
        key_hash: Some("k1".to_string()),
        input_chars: 100,
        call: dispatch::call_chat,
        req: &req,
        call_ctx: None,
        on_upstream_start: None,
    };
    let ok = match dispatch::attempt(&args).await {
        Ok(ok) => ok,
        Err(err) => panic!("direct success expected, got error: {}", err.error),
    };
    assert!(!ok.retried);
    assert!(
        ok.lazy_prepared.is_none(),
        "single-candidate direct success must not compute a prefix card"
    );
    // Handler-equivalent Ok path: empty card → record_success no-ops.
    state.kvc_orchestrator.record_success(
        &ok.serving_model,
        ok.provider.kv_worker_id(),
        ok.lazy_prepared.unwrap_or_default(),
    );
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(
        kvc_blocks(&state),
        0,
        "single-candidate direct success must never write the trie"
    );
    // And single-candidate route() stays None (no kvc query).
    let cfg: boom_config::Config = serde_yaml::from_str(
        "server:\n  port: 4000\nrouter_settings:\n  schedule_policy: kvc_aware\n",
    )
    .unwrap();
    let cands = state.router.candidates_for("c").expect("c candidates");
    assert!(state
        .kvc_orchestrator
        .route(&cfg, "c", "k1", 100, &req, &cands)
        .await
        .is_none());
}

/// Single-candidate source with a configured rollback target (target pool
/// multi-deployment) but the first hop succeeds directly: must stay on the
/// zero-cost fast path — no lazy card, no trie write, no kvc route query.
#[tokio::test]
async fn single_candidate_with_rollback_target_direct_success_no_card_no_trie() {
    let c1 = prov(RbProvider::new("c1", Some(1_000_000)));
    let b1 = prov(RbProvider::new("b1", Some(1_000_000)));
    let b2 = prov(RbProvider::new("b2", Some(1_000_000)));
    let state = state_kvc_with(&[("c", vec![c1.clone()]), ("b", vec![b1.clone(), b2.clone()])]).await;
    assert_eq!(kvc_blocks(&state), 0);

    let req = big_req("direct-with-target");
    let pat = patterns();
    let prepared = PreparedPrefix::default();
    let targets = vec!["b".to_string()];
    let args = AttemptArgs {
        state: &state,
        first: boom_rollback::Hop {
            provider: c1.clone(),
            deployment_id: c1.deployment_id().map(str::to_string),
            model: "c".to_string(),
            stage: boom_rollback::FallbackStage::Same,
        },
        first_kv_hit_blocks: 0,
        first_kv_input_blocks: 0,
        candidates: std::slice::from_ref(&c1),
        patterns: &pat,
        target_models: &targets,
        perm_gate: None,
        prepared: &prepared,
        fc_timeout: std::time::Duration::from_secs(1),
        is_vip: false,
        key_alias: None,
        key_hash: Some("k1".to_string()),
        input_chars: 100,
        call: dispatch::call_chat,
        req: &req,
        call_ctx: None,
        on_upstream_start: None,
    };
    let ok = match dispatch::attempt(&args).await {
        Ok(ok) => ok,
        Err(err) => panic!("direct success expected, got error: {}", err.error),
    };
    assert!(!ok.retried);
    assert_eq!(ok.serving_model, "c");
    assert!(
        ok.lazy_prepared.is_none(),
        "direct success with rollback target must not compute a lazy card"
    );
    // Handler-equivalent Ok path: empty card → record_success no-ops.
    state.kvc_orchestrator.record_success(
        &ok.serving_model,
        ok.provider.kv_worker_id(),
        ok.lazy_prepared.unwrap_or_default(),
    );
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(kvc_blocks(&state), 0, "no trie write on direct success");

    // Single-candidate route() stays None even with rollback target present.
    let cfg: boom_config::Config = serde_yaml::from_str(
        "server:\n  port: 4000\nrouter_settings:\n  schedule_policy: kvc_aware\n",
    )
    .unwrap();
    let cands = state.router.candidates_for("c").expect("c candidates");
    assert_eq!(cands.len(), 1);
    assert!(state
        .kvc_orchestrator
        .route(&cfg, "c", "k1", 100, &req, &cands)
        .await
        .is_none());
}

/// Optional concurrency coverage for the slim branch's synchronous lazy
/// prepare_card inside dispatch: 64 concurrent stage2 attempts all rescue
/// with non-empty lazy cards and record into the target trie.
#[tokio::test]
async fn concurrent_lazy_card_stage2_64() {
    let a1 = prov(RbProvider::failing("a1", Some(200_000), 400, CTX_250K));
    let b1 = prov(RbProvider::new("b1", Some(1_000_000)));
    let b2 = prov(RbProvider::new("b2", Some(1_000_000)));
    let state = state_kvc_with(&[("a", vec![a1.clone()]), ("b", vec![b1.clone(), b2.clone()])]).await;
    let req = big_req("lazy-concurrent");
    let pat = patterns();
    let targets = vec!["b".to_string()];
    let state_ref = &state;
    let req_ref = &req;
    let pat_ref = &pat;
    let targets_ref = &targets;
    let a1_ref = &a1;
    let cands = std::slice::from_ref(&a1);

    let futs = (0..64).map(|_| async move {
        let prepared = PreparedPrefix::default();
        let args = AttemptArgs {
            state: state_ref,
            first: boom_rollback::Hop {
                provider: a1_ref.clone(),
                deployment_id: a1_ref.deployment_id().map(str::to_string),
                model: "a".to_string(),
                stage: boom_rollback::FallbackStage::Same,
            },
            first_kv_hit_blocks: 0,
            first_kv_input_blocks: 0,
            candidates: &cands[..],
            patterns: pat_ref,
            target_models: targets_ref,
            perm_gate: None,
            prepared: &prepared,
            fc_timeout: std::time::Duration::from_secs(1),
            is_vip: false,
            key_alias: None,
            key_hash: Some("k1".to_string()),
            input_chars: 100,
            call: dispatch::call_chat,
            req: req_ref,
            call_ctx: None,
            on_upstream_start: None,
        };
        let ok = match dispatch::attempt(&args).await {
            Ok(ok) => ok,
            Err(e) => panic!("concurrent stage2 failed: {}", e.error),
        };
        assert!(ok.retried);
        assert_eq!(ok.serving_model, "b");
        let card = ok.lazy_prepared.clone().expect("lazy card must be present");
        assert!(card.total_blocks() > 0);
        state_ref.kvc_orchestrator.record_success(
            &ok.serving_model,
            ok.provider.kv_worker_id(),
            card,
        );
    });
    futures::future::join_all(futs).await;
    for _ in 0..400 {
        if kvc_blocks(&state) > 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(kvc_blocks(&state) > 0, "concurrent lazy cards must record");
}
