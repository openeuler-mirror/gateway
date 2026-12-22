//! DT 用例 — boom-routing：路由决策中枢纯内存逻辑。
//!
//! 覆盖（全部纯内存，跳过 *_db 方法——无 Postgres）：
//! - AliasStore：set_alias/remove/resolve/is_hidden/all_aliases/visible_names/clear/len
//! - DeploymentStore：set/add/exclusive/select(RR)/get_providers/contains/count/len/
//!   find_model_by_deployment_id/remove_deployment_by_deployment_id/quota_ratio/
//!   cost_rate/visibility/team_can_access/clear
//! - ModelCostRate：compute_cost（含 cached 折扣分支）/is_zero
//! - visibility_from_db / parse_allowed_teams / parse_visibility_str
//! - InFlightTracker + InFlightGuard（RAII，model + deployment 双层）
//! - RebalanceCounter（ring buffer 60 桶 + advance 清理）/ RebalanceMoveTracker
//! - RequestRateTracker（record/snapshot_all/remove + _total 聚合）
//! - Router：resolve_model_name/candidates_for/select_with_candidates/visible_model_names/
//!   team_can_access/is_*_model/policy_name/set_policy
//! - Policy：RoundRobinPolicy / ShufflePolicy / KeyAffinityPolicy / KvcAwarePolicy
//! - load_helpers：should_rebalance / deployment_load / min_load_candidate
//! - migrations：DDL 字符串包含关键列

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use boom_core::kv_event::PreparedPrefix;
use boom_core::kv_event::{GatewayKvEvent, KvIndexBackend, StorageTier};
use boom_core::provider::{DeploymentQueueInfo, Provider};
use boom_core::types::{ChatCompletionRequest, ChatCompletionResponse, ChatStream};
use boom_core::GatewayError;
use boom_kvindex::TokenPrefixIndex;
use boom_routing::deployment_store::{parse_allowed_teams, visibility_from_db};
use boom_routing::{
    AliasStore, DeploymentStore, InFlightGuard, InFlightTracker, KeyAffinityPolicy, KvcAwarePolicy,
    ModelCostRate, RebalanceCounter, RebalanceMoveTracker, RequestRateTracker, RoundRobinPolicy,
    Router, SchedulePolicy, ShufflePolicy, VisibilityState,
};
use rust_decimal::Decimal;

// ───────────────────────── mock provider ─────────────────────────

/// 可配置的 mock provider：name / deployment_id / kv_worker_id / models。
/// chat/chat_stream 不会被路由测试调用，返回 Err。
struct MockProvider {
    name: String,
    deployment_id: Option<String>,
    kv_worker_id: Option<String>,
    models: Vec<String>,
}

impl MockProvider {
    fn new(name: &str, deployment_id: &str) -> Self {
        Self {
            name: name.to_string(),
            deployment_id: Some(deployment_id.to_string()),
            kv_worker_id: Some(deployment_id.to_string()),
            models: vec![],
        }
    }
    fn no_kv(name: &str, deployment_id: &str) -> Self {
        Self {
            name: name.to_string(),
            deployment_id: Some(deployment_id.to_string()),
            kv_worker_id: None,
            models: vec![],
        }
    }
}

impl Provider for MockProvider {
    fn name(&self) -> &str {
        &self.name
    }
    fn models(&self) -> &[String] {
        &self.models
    }
    fn deployment_id(&self) -> Option<&str> {
        self.deployment_id.as_deref()
    }
    fn kv_worker_id(&self) -> Option<&str> {
        self.kv_worker_id.as_deref()
    }

    fn chat<'life0, 'life1, 'async_trait>(
        &'life0 self,
        _request: &'life1 ChatCompletionRequest,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<ChatCompletionResponse, GatewayError>> + Send + 'async_trait,
        >,
    >
    where
        Self: 'async_trait,
        'life0: 'async_trait,
        'life1: 'async_trait,
    {
        Box::pin(async { Err(GatewayError::ConfigError("mock".into())) })
    }
    fn chat_stream<'life0, 'life1, 'async_trait>(
        &'life0 self,
        _request: &'life1 ChatCompletionRequest,
    ) -> Pin<Box<dyn Future<Output = Result<ChatStream, GatewayError>> + Send + 'async_trait>>
    where
        Self: 'async_trait,
        'life0: 'async_trait,
        'life1: 'async_trait,
    {
        Box::pin(async { Err(GatewayError::ConfigError("mock".into())) })
    }
}

fn p(name: &str, did: &str) -> Arc<dyn Provider> {
    Arc::new(MockProvider::new(name, did))
}
fn p_no_kv(name: &str, did: &str) -> Arc<dyn Provider> {
    Arc::new(MockProvider::no_kv(name, did))
}

/// mock DeploymentQueueInfo：total_load / max_capacity 用内部 DashMap 模拟。
struct MockQueueInfo {
    loads: std::sync::Mutex<std::collections::HashMap<String, (u64, u32)>>,
}
impl MockQueueInfo {
    fn new() -> Self {
        Self {
            loads: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }
    fn set(&self, dep_id: &str, load: u64, cap: u32) {
        self.loads
            .lock()
            .unwrap()
            .insert(dep_id.to_string(), (load, cap));
    }
}
impl DeploymentQueueInfo for MockQueueInfo {
    fn total_load(&self, deployment_id: &str) -> u64 {
        self.loads
            .lock()
            .unwrap()
            .get(deployment_id)
            .map(|(l, _)| *l)
            .unwrap_or(0)
    }
    fn max_capacity(&self, deployment_id: &str) -> u32 {
        self.loads
            .lock()
            .unwrap()
            .get(deployment_id)
            .map(|(_, c)| *c)
            .unwrap_or(0)
    }
}

// ───────────────────────── KV event helper ─────────────────────────

const BLOCK: usize = 4;

fn store_event(
    model: &str,
    worker: &str,
    parent_hash: Option<u64>,
    bytes: Vec<u8>,
) -> GatewayKvEvent {
    GatewayKvEvent::Store {
        model: model.to_string(),
        worker_id: worker.to_string(),
        sequence_hash: String::new(),
        prefix_hash: String::new(),
        local_hash: 0,
        parent_hash,
        block_index: 0,
        block_bytes: bytes,
        block_size: BLOCK as u32,
        storage_tier: StorageTier::Gpu,
    }
}

fn fresh_index() -> Arc<TokenPrefixIndex> {
    Arc::new(TokenPrefixIndex::new(BLOCK, 500_000))
}

// ═════════════════════════════════════════════════════════════════
// AliasStore
// ═════════════════════════════════════════════════════════════════

/// DT-RT-01：new/default 空存储；resolve 未知名返回 None。
#[test]
fn alias_store_new_empty() {
    let s = AliasStore::new();
    assert_eq!(s.len(), 0);
    assert_eq!(s.hidden_count(), 0);
    assert!(s.resolve("nope").is_none());
    assert!(s.all_aliases().is_empty());
    assert!(s.visible_names().is_empty());
    let def: AliasStore = AliasStore::default();
    assert_eq!(def.len(), 0);
}

/// DT-RT-02：set_alias 非 hidden → resolve 命中、visible_names 含之、is_hidden=false。
#[test]
fn alias_set_visible() {
    let s = AliasStore::new();
    s.set_alias("gpt4-mini".into(), "gpt-4o-mini".into(), false);
    assert_eq!(s.resolve("gpt4-mini").as_deref(), Some("gpt-4o-mini"));
    assert!(!s.is_hidden("gpt4-mini"));
    assert!(s.visible_names().contains(&"gpt4-mini".to_string()));
    assert_eq!(s.len(), 1);
}

/// DT-RT-03：set_alias hidden=true → is_hidden=true、visible_names 不含、但 resolve 仍命中。
#[test]
fn alias_set_hidden_excluded_from_visible() {
    let s = AliasStore::new();
    s.set_alias("secret".into(), "real-model".into(), true);
    assert!(s.is_hidden("secret"));
    assert_eq!(s.resolve("secret").as_deref(), Some("real-model"));
    assert!(!s.visible_names().contains(&"secret".to_string()));
    assert_eq!(s.hidden_count(), 1);
}

/// DT-RT-04：set_alias 把已 hidden 的别名重新设为 visible → hidden 集合移除。
#[test]
fn alias_unhide_via_set() {
    let s = AliasStore::new();
    s.set_alias("a".into(), "t".into(), true);
    assert_eq!(s.hidden_count(), 1);
    s.set_alias("a".into(), "t2".into(), false);
    assert_eq!(s.hidden_count(), 0);
    assert!(!s.is_hidden("a"));
    assert_eq!(s.resolve("a").as_deref(), Some("t2"));
}

/// DT-RT-05：remove_alias 返回 true 并清除；不存在返回 false。
#[test]
fn alias_remove() {
    let s = AliasStore::new();
    s.set_alias("a".into(), "t".into(), true);
    assert!(s.remove_alias("a"));
    assert!(s.resolve("a").is_none());
    assert!(!s.is_hidden("a"));
    assert!(!s.remove_alias("ghost"));
}

/// DT-RT-06：all_aliases 返回全部（含 hidden）；clear 清空全部。
#[test]
fn alias_all_and_clear() {
    let s = AliasStore::new();
    s.set_alias("a".into(), "t1".into(), false);
    s.set_alias("b".into(), "t2".into(), true);
    let all = s.all_aliases();
    assert_eq!(all.len(), 2);
    s.clear();
    assert_eq!(s.len(), 0);
    assert_eq!(s.hidden_count(), 0);
}

// ═════════════════════════════════════════════════════════════════
// DeploymentStore — 纯状态方法
// ═════════════════════════════════════════════════════════════════

/// DT-RT-07：new/default 空存储；contains/len/total_deployments 全 0。
#[test]
fn store_new_empty() {
    let s = DeploymentStore::new();
    assert_eq!(s.len(), 0);
    assert_eq!(s.total_deployments(), 0);
    assert!(!s.contains("m"));
    assert_eq!(s.deployment_count("m"), 0);
    assert!(s.model_names().is_empty());
    let def: DeploymentStore = DeploymentStore::default();
    assert_eq!(def.len(), 0);
}

/// DT-RT-08：set_deployments 替换整组，deployment_count/contains/total 反映。
#[test]
fn store_set_deployments() {
    let s = DeploymentStore::new();
    assert!(s.set_deployments("m".into(), vec![p("a", "d1"), p("a", "d2")]));
    assert!(s.contains("m"));
    assert_eq!(s.deployment_count("m"), 2);
    assert_eq!(s.total_deployments(), 2);
    assert_eq!(s.len(), 1);
    assert!(s.model_names().contains(&"m".to_string()));
    // 替换（覆盖）
    assert!(s.set_deployments("m".into(), vec![p("a", "d3")]));
    assert_eq!(s.deployment_count("m"), 1);
}

/// DT-RT-09：set_deployments 对空 provider 列表 → contains=true 但 count=0（空组保留以抑制通配回退）。
#[test]
fn store_set_empty_list_keeps_key() {
    let s = DeploymentStore::new();
    assert!(s.set_deployments("m".into(), vec![]));
    assert!(s.contains("m"));
    assert_eq!(s.deployment_count("m"), 0);
}

/// DT-RT-10：add_deployment 增量追加到现有组或新建组。
#[test]
fn store_add_deployment() {
    let s = DeploymentStore::new();
    assert!(s.add_deployment("m", p("a", "d1")));
    assert!(s.add_deployment("m", p("a", "d2")));
    assert_eq!(s.deployment_count("m"), 2);
    // 新组
    assert!(s.add_deployment("n", p("a", "d3")));
    assert_eq!(s.len(), 2);
}

/// DT-RT-12：remove_deployments 普通模型 → true 并清除；不存在 → false。
#[test]
fn store_remove_deployments() {
    let s = DeploymentStore::new();
    s.set_deployments("m".into(), vec![p("a", "d1")]);
    assert!(s.remove_deployments("m"));
    assert!(!s.contains("m"));
    assert!(!s.remove_deployments("ghost"));
}

/// DT-RT-13：find_model_by_deployment_id 反查；remove_deployment_by_deployment_id 跨组清除。
#[test]
fn store_find_and_remove_by_deployment_id() {
    let s = DeploymentStore::new();
    s.set_deployments("m1".into(), vec![p("a", "d1"), p("a", "d2")]);
    s.set_deployments("m2".into(), vec![p("a", "d2")]); // d2 同时在两组
    assert_eq!(s.find_model_by_deployment_id("d1").as_deref(), Some("m1"));
    // d2 在两组都出现，find 返回首个
    assert!(matches!(
        s.find_model_by_deployment_id("d2").as_deref(),
        Some("m1") | Some("m2")
    ));
    assert!(s.find_model_by_deployment_id("ghost").is_none());

    s.remove_deployment_by_deployment_id("d2");
    assert_eq!(s.deployment_count("m1"), 1); // d2 从 m1 移除
    assert_eq!(s.deployment_count("m2"), 0); // d2 从 m2 移除（空组保留）
}

/// DT-RT-14：select 空组返回 None；单 provider 直接返回；多 provider 轮询。
#[test]
fn store_select_round_robin() {
    let s = DeploymentStore::new();
    assert!(s.select("ghost").is_none());

    s.set_deployments("single".into(), vec![p("a", "d1")]);
    let r0 = s.select("single").unwrap();
    assert_eq!(r0.deployment_id(), Some("d1"));

    s.set_deployments(
        "multi".into(),
        vec![p("a", "d1"), p("a", "d2"), p("a", "d3")],
    );
    // 轮询：连续 select 应依次走 d1,d2,d3,d1...
    let ids: Vec<String> = (0..4)
        .filter_map(|_| {
            s.select("multi")
                .and_then(|x| x.deployment_id().map(|s| s.to_string()))
        })
        .collect();
    assert_eq!(ids, vec!["d1", "d2", "d3", "d1"]);
}

/// DT-RT-15：get_providers 返回克隆的 Vec；model_names 列出全部 key。
#[test]
fn store_get_providers_and_names() {
    let s = DeploymentStore::new();
    s.set_deployments("m".into(), vec![p("a", "d1")]);
    s.set_deployments("n".into(), vec![p("a", "d2")]);
    assert_eq!(s.get_providers("m").unwrap().len(), 1);
    assert!(s.get_providers("ghost").is_none());
    let names = s.model_names();
    assert_eq!(names.len(), 2);
}

// ═════════════════════════════════════════════════════════════════
// DeploymentStore — quota / cost / visibility
// ═════════════════════════════════════════════════════════════════

/// DT-RT-16：quota_ratio 默认 1；set_quota_ratio 覆盖。
#[test]
fn store_quota_ratio() {
    let s = DeploymentStore::new();
    assert_eq!(s.get_quota_ratio("m"), 1);
    s.set_quota_ratio("m", 5);
    assert_eq!(s.get_quota_ratio("m"), 5);
}

/// DT-RT-17：cost_rate 默认全零；set_cost_rate 存非零；set 零费率 → 移除条目。
#[test]
fn store_cost_rate() {
    let s = DeploymentStore::new();
    assert!(s.get_cost_rate("m").is_zero());
    s.set_cost_rate("m", ModelCostRate::new(Decimal::from(2), Decimal::from(6)));
    let r = s.get_cost_rate("m");
    assert!(!r.is_zero());
    assert_eq!(r.input_cost_per_token, Decimal::from(2));
    // set 零费率 → 移除
    s.set_cost_rate("m", ModelCostRate::default());
    assert!(s.get_cost_rate("m").is_zero());
}

/// DT-RT-18：set_visibility Normal 清除条目；Public/Private 设置；visibility 读取。
#[test]
fn store_visibility_states() {
    let s = DeploymentStore::new();
    // 默认 Normal
    assert_eq!(s.visibility("m"), VisibilityState::Normal);
    assert!(!s.is_public_model("m"));
    assert!(!s.is_private_model("m"));

    s.set_visibility("m", VisibilityState::Public);
    assert!(s.is_public_model("m"));
    assert!(!s.is_private_model("m"));

    s.set_visibility("m", VisibilityState::Private(vec!["team-a".into()]));
    assert!(s.is_private_model("m"));
    assert!(!s.is_public_model("m"));

    // Normal 清除
    s.set_visibility("m", VisibilityState::Normal);
    assert_eq!(s.visibility("m"), VisibilityState::Normal);
}

/// DT-RT-19：team_can_access：Public/Normal 恒 true；Private 看 ACL。
#[test]
fn store_team_can_access() {
    let s = DeploymentStore::new();
    s.set_visibility("pub", VisibilityState::Public);
    assert!(s.team_can_access("pub", None));
    assert!(s.team_can_access("pub", Some("any")));

    s.set_visibility(
        "priv",
        VisibilityState::Private(vec!["t1".into(), "t2".into()]),
    );
    assert!(!s.team_can_access("priv", None)); // 无 team → 拒
    assert!(s.team_can_access("priv", Some("t1")));
    assert!(!s.team_can_access("priv", Some("t3")));

    // Private 空列表 → 全锁
    s.set_visibility("locked", VisibilityState::Private(vec![]));
    assert!(!s.team_can_access("locked", Some("any")));

    // Normal → 恒 true
    assert!(s.team_can_access("normal", Some("any")));
}

/// DT-RT-20：remove_deployments 清除 visibility；clear 清全部状态。
#[test]
fn store_remove_clears_visibility() {
    let s = DeploymentStore::new();
    s.set_deployments("m".into(), vec![p("a", "d1")]);
    s.set_visibility("m", VisibilityState::Public);
    s.set_cost_rate("m", ModelCostRate::new(Decimal::from(1), Decimal::from(2)));
    s.set_quota_ratio("m", 3);
    s.remove_deployments("m");
    // visibility 随模型移除
    assert_eq!(s.visibility("m"), VisibilityState::Normal);
    assert!(!s.contains("m"));
}

/// DT-RT-21：clear 清空 deployments/quota/cost/exclusive/visibility（rr_counters 也清）。
#[test]
fn store_clear_all() {
    let s = DeploymentStore::new();
    s.set_deployments("m".into(), vec![p("a", "d1"), p("a", "d2")]);
    s.set_visibility("m", VisibilityState::Public);
    s.set_quota_ratio("m", 5);
    s.set_cost_rate("m", ModelCostRate::new(Decimal::from(1), Decimal::from(2)));
    let _ = s.select("m"); // 走一下 rr_counter
    s.clear();
    assert_eq!(s.len(), 0);
    assert_eq!(s.get_quota_ratio("m"), 1);
    assert!(s.get_cost_rate("m").is_zero());
    assert_eq!(s.visibility("m"), VisibilityState::Normal);
    // 清空后重新 set 同名 RR 计数器从 0 开始
    s.set_deployments("m".into(), vec![p("a", "d1"), p("a", "d2")]);
    let first = s
        .select("m")
        .and_then(|x| x.deployment_id().map(|s| s.to_string()))
        .unwrap();
    assert_eq!(first, "d1");
}

// ═════════════════════════════════════════════════════════════════
// ModelCostRate
// ═════════════════════════════════════════════════════════════════

/// DT-RT-22：compute_cost 无 cached 折扣 → 全部按 input 费率。
#[test]
fn cost_rate_no_cached_pricing() {
    let r = ModelCostRate::new(Decimal::from(2), Decimal::from(5));
    // 100 input, 0 cached, 20 output → 100*2 + 0 + 20*5 = 300
    assert_eq!(r.compute_cost(100, 0, 20), Decimal::from(300));
    // cached_tokens > 0 但 cached_input_cost 为零 → cached 按普通 input 价
    assert_eq!(r.compute_cost(100, 30, 20), Decimal::from(300)); // 70*2 + 30*2 + 20*5
}

/// DT-RT-23：compute_cost 有 cached 折扣 → cached 部分按折扣价。
#[test]
fn cost_rate_with_cached_pricing() {
    let r = ModelCostRate::with_cached(Decimal::from(2), Decimal::from(1), Decimal::from(5));
    // 100 input, 30 cached, 20 output → 70*2 + 30*1 + 20*5 = 140+30+100 = 270
    let (reg, cached, out) = r.compute_cost_breakdown(100, 30, 20);
    assert_eq!(reg, Decimal::from(140));
    assert_eq!(cached, Decimal::from(30));
    assert_eq!(out, Decimal::from(100));
    assert_eq!(r.compute_cost(100, 30, 20), Decimal::from(270));
}

/// DT-RT-24：cached_tokens 超过 input_tokens → 截断为 input_tokens。
#[test]
fn cost_rate_cached_saturates_to_input() {
    let r = ModelCostRate::with_cached(Decimal::from(2), Decimal::from(1), Decimal::from(5));
    // input=50, cached=100 (>50) → cached=50, non_cached=0 → 0 + 50*1 + 20*5 = 150
    assert_eq!(r.compute_cost(50, 100, 20), Decimal::from(150));
}

/// DT-RT-25：is_zero：default 全零 true；new(非零) false。
#[test]
fn cost_rate_is_zero() {
    assert!(ModelCostRate::default().is_zero());
    assert!(ModelCostRate::new(Decimal::ZERO, Decimal::ZERO).is_zero());
    assert!(!ModelCostRate::new(Decimal::from(1), Decimal::ZERO).is_zero());
    assert!(!ModelCostRate::with_cached(Decimal::ZERO, Decimal::from(1), Decimal::ZERO).is_zero());
}

// ═════════════════════════════════════════════════════════════════
// visibility_from_db / parse_allowed_teams
// ═════════════════════════════════════════════════════════════════

/// DT-RT-26：visibility_from_db 各组合（normal/public/private+ACL/private 无 ACL=全锁/垃圾值兜底 normal）。
#[test]
fn visibility_from_db_combinations() {
    assert_eq!(
        visibility_from_db(&Some("normal".into()), &None),
        VisibilityState::Normal
    );
    assert_eq!(
        visibility_from_db(&Some("public".into()), &None),
        VisibilityState::Public
    );
    assert_eq!(
        visibility_from_db(
            &Some("private".into()),
            &Some(serde_json::json!(["t1", "t2"]))
        ),
        VisibilityState::Private(vec!["t1".into(), "t2".into()])
    );
    // private 无 ACL → 全锁（空列表）
    assert_eq!(
        visibility_from_db(&Some("private".into()), &None),
        VisibilityState::Private(vec![])
    );
    // normal 上有残留 ACL → 不重新私有化
    assert_eq!(
        visibility_from_db(&Some("normal".into()), &Some(serde_json::json!(["t1"]))),
        VisibilityState::Normal
    );
    // 垃圾 visibility 值 → 兜底 normal
    assert_eq!(
        visibility_from_db(&Some("garbage".into()), &None),
        VisibilityState::Normal
    );
    assert_eq!(visibility_from_db(&None, &None), VisibilityState::Normal);
}

/// DT-RT-27：parse_allowed_teams 各形态（None/Null/Array/空数组/非数组垃圾→空列表=全锁）。
#[test]
fn parse_allowed_teams_forms() {
    assert_eq!(parse_allowed_teams(&None), None);
    assert_eq!(parse_allowed_teams(&Some(serde_json::Value::Null)), None);
    assert_eq!(
        parse_allowed_teams(&Some(serde_json::json!(["a", "b"]))),
        Some(vec!["a".into(), "b".into()])
    );
    assert_eq!(
        parse_allowed_teams(&Some(serde_json::json!([]))),
        Some(vec![])
    );
    // 非数组垃圾 → Some(空) = 私有但全锁
    assert_eq!(
        parse_allowed_teams(&Some(serde_json::json!("oops"))),
        Some(vec![])
    );
    assert_eq!(
        parse_allowed_teams(&Some(serde_json::json!(42))),
        Some(vec![])
    );
}

// ═════════════════════════════════════════════════════════════════
// InFlightTracker + InFlightGuard
// ═════════════════════════════════════════════════════════════════

/// DT-RT-28：new 默认空；get_stats 过滤 request_count=0 的项。
#[test]
fn inflight_new_empty() {
    let t = Arc::new(InFlightTracker::new());
    assert!(t.get_stats().is_empty());
    assert!(t.get_deployment_stats().is_empty());
    assert_eq!(t.get_model_input_chars("m"), 0);
    assert_eq!(t.get_deployment_count("m", "d1"), 0);
    let def: InFlightTracker = InFlightTracker::default();
    assert!(def.get_stats().is_empty());
}

/// DT-RT-29：InFlightGuard model-level：acquire 后计数+chars 增加；Drop 后回落。
#[test]
fn inflight_guard_model_level() {
    let t = Arc::new(InFlightTracker::new());
    {
        let _g = InFlightGuard::new(t.clone(), "m", 500);
        assert_eq!(t.get_model_input_chars("m"), 500);
        let stats = t.get_stats();
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].model, "m");
        assert_eq!(stats[0].inflight_requests, 1);
        assert_eq!(stats[0].inflight_input_chars, 500);
    }
    // Drop 后计数清零 → get_stats 过滤掉
    assert!(t.get_stats().is_empty());
    assert_eq!(t.get_model_input_chars("m"), 0);
}

/// DT-RT-30：InFlightGuard deployment-level：双层计数；get_deployment_count / get_deployment_stats。
#[test]
fn inflight_guard_deployment_level() {
    let t = Arc::new(InFlightTracker::new());
    {
        let _g = InFlightGuard::new_for_deployment(t.clone(), "m", "d1", 300);
        assert_eq!(t.get_deployment_count("m", "d1"), 1);
        assert_eq!(t.get_model_input_chars("m"), 300);
        let dstats = t.get_deployment_stats();
        assert_eq!(dstats.len(), 1);
        assert_eq!(dstats[0].model, "m");
        assert_eq!(dstats[0].deployment_id, "d1");
        assert_eq!(dstats[0].inflight_requests, 1);
        assert_eq!(dstats[0].inflight_input_chars, 300);
    }
    assert_eq!(t.get_deployment_count("m", "d1"), 0);
    assert!(t.get_deployment_stats().is_empty());
}

/// DT-RT-31：多个并发 guard 累加；逐个 Drop 递减。
#[test]
fn inflight_multiple_guards_accumulate() {
    let t = Arc::new(InFlightTracker::new());
    let g1 = InFlightGuard::new_for_deployment(t.clone(), "m", "d1", 100);
    let g2 = InFlightGuard::new_for_deployment(t.clone(), "m", "d1", 200);
    let g3 = InFlightGuard::new_for_deployment(t.clone(), "m", "d2", 50);
    assert_eq!(t.get_deployment_count("m", "d1"), 2);
    assert_eq!(t.get_deployment_count("m", "d2"), 1);
    assert_eq!(t.get_model_input_chars("m"), 350);
    drop(g1);
    assert_eq!(t.get_deployment_count("m", "d1"), 1);
    drop(g2);
    drop(g3);
    assert_eq!(t.get_model_input_chars("m"), 0);
}

// ═════════════════════════════════════════════════════════════════
// RebalanceCounter + RebalanceMoveTracker
// ═════════════════════════════════════════════════════════════════

/// DT-RT-32：RebalanceCounter record 累加；snapshot 60 桶，最后一桶=now。
#[test]
fn rebalance_counter_record_snapshot() {
    let c = RebalanceCounter::new();
    c.record();
    c.record();
    c.record();
    let snap = c.snapshot();
    assert_eq!(snap.len(), 60);
    assert_eq!(snap[0].0, "-59m");
    assert_eq!(snap[59].0, "now");
    assert_eq!(snap[59].1, 3);
}

/// DT-RT-33：RebalanceMoveTracker record_move(from,to)；None/空 id 跳过；snapshot 排序。
#[test]
fn rebalance_move_tracker_basic() {
    let t = RebalanceMoveTracker::new();
    t.record_move(Some("a"), Some("b"));
    t.record_move(Some("a"), Some("b"));
    t.record_move(Some("c"), Some("a"));
    let s = t.snapshot();
    let names: Vec<&str> = s.iter().map(|m| m.deployment_id.as_str()).collect();
    assert_eq!(names, vec!["a", "b", "c"]);
    let a = s.iter().find(|m| m.deployment_id == "a").unwrap();
    assert_eq!(a.in_count, 1); // c→a
    assert_eq!(a.out_count, 2); // a→b ×2
    let b = s.iter().find(|m| m.deployment_id == "b").unwrap();
    assert_eq!(b.in_count, 2);
    assert_eq!(b.out_count, 0);
}

/// DT-RT-34：RebalanceMoveTracker None/空 id 各方向跳过；both None → 空。
#[test]
fn rebalance_move_tracker_none_and_empty() {
    let t = RebalanceMoveTracker::new();
    t.record_move(Some("a"), None); // 只记 out
    t.record_move(None, Some("b")); // 只记 in
    t.record_move(None, None); // 全跳
    t.record_move(Some(""), Some("")); // 空 id 跳
    let s = t.snapshot();
    assert_eq!(s.len(), 2);
    let a = s.iter().find(|m| m.deployment_id == "a").unwrap();
    assert_eq!((a.in_count, a.out_count), (0, 1));
    let b = s.iter().find(|m| m.deployment_id == "b").unwrap();
    assert_eq!((b.in_count, b.out_count), (1, 0));
}

/// DT-RT-35：RebalanceMoveTracker same id → in/out 各+1。
#[test]
fn rebalance_move_tracker_same_id() {
    let t = RebalanceMoveTracker::new();
    t.record_move(Some("a"), Some("a"));
    let s = t.snapshot();
    let a = &s[0];
    assert_eq!((a.in_count, a.out_count), (1, 1));
}

// ═════════════════════════════════════════════════════════════════
// RequestRateTracker
// ═════════════════════════════════════════════════════════════════

/// DT-RT-36：new 默认只有 _total（count=0）；record 后 _total + 该 deployment 各+1；snapshot_all 首项 _total。
#[test]
fn request_rate_record_and_snapshot() {
    let t = RequestRateTracker::new();
    t.record("dep-1", "model-a");
    t.record("dep-1", "model-a");
    t.record("dep-2", "model-b");
    let all = t.snapshot_all();
    assert_eq!(all.len(), 3);
    assert_eq!(all[0].0, "_total");
    // 其余按 deployment_id 排序
    assert_eq!(all[1].0, "dep-1");
    assert_eq!(all[1].1, "model-a");
    assert_eq!(all[2].0, "dep-2");
    assert_eq!(all[2].1, "model-b");
}

/// DT-RT-37：rename：同名 deployment 再次 record 新 model → 标签更新。
#[test]
fn request_rate_rename_updates_label() {
    let t = RequestRateTracker::new();
    t.record("dep-1", "old");
    t.record("dep-1", "new");
    let all = t.snapshot_all();
    assert_eq!(all[1].1, "new");
}

/// DT-RT-38：remove 删除 deployment 系列；_total 保留。
#[test]
fn request_rate_remove() {
    let t = RequestRateTracker::new();
    t.record("dep-1", "m");
    t.remove("dep-1");
    let all = t.snapshot_all();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].0, "_total");
}
// ═════════════════════════════════════════════════════════════════
// RoundRobinPolicy / ShufflePolicy
// ═════════════════════════════════════════════════════════════════

/// DT-RT-48：RoundRobinPolicy 空候选→None；单候选直返；多候选轮询。
#[test]
fn round_robin_policy() {
    let pol = RoundRobinPolicy::new();
    assert_eq!(pol.name(), "round_robin");
    assert!(pol.select("m", &[], None, 0).is_none());
    let single = vec![p("a", "d1")];
    assert!(pol.select("m", &single, None, 0).is_some());
    let cands = vec![p("a", "d1"), p("a", "d2"), p("a", "d3")];
    let ids: Vec<String> = (0..4)
        .filter_map(|_| {
            pol.select("m", &cands, None, 0)
                .and_then(|x| x.deployment_id().map(|s| s.to_string()))
        })
        .collect();
    assert_eq!(ids, vec!["d1", "d2", "d3", "d1"]);
    // select_with_context 默认委托 select，kv_hit_ratio=0
    let sel = pol
        .select_with_context("m", &cands, None, 0, &PreparedPrefix::default())
        .unwrap();
    assert_eq!(sel.kv_hit_ratio, 0.0);
    assert!(!sel.kv_match_attempted);
}

/// DT-RT-49：ShufflePolicy 空候选→None；单候选直返；多候选均匀分布（统计容忍）。
#[test]
fn shuffle_policy_distribution() {
    let pol = ShufflePolicy::new();
    assert_eq!(pol.name(), "shuffle");
    assert!(pol.select("m", &[], None, 0).is_none());
    let single = vec![p("a", "d1")];
    assert!(pol.select("m", &single, None, 0).is_some());
    let cands = vec![p("a", "d1"), p("a", "d2"), p("a", "d3")];
    let mut counts = [0u32; 3];
    for _ in 0..3000 {
        let picked = pol.select("m", &cands, None, 0).unwrap();
        let idx = cands.iter().position(|c| Arc::ptr_eq(c, &picked)).unwrap();
        counts[idx] += 1;
    }
    // 3 × 3000 → ~1000 each；容忍 ±15%
    for c in counts.iter() {
        assert!((850..=1150).contains(c), "shuffle skewed: {c}");
    }
}

// ═════════════════════════════════════════════════════════════════
// KeyAffinityPolicy
// ═════════════════════════════════════════════════════════════════

/// DT-RT-50：KeyAffinityPolicy 空候选→None；单候选直返。
#[test]
fn key_affinity_empty_and_single() {
    let tracker = Arc::new(InFlightTracker::new());
    let pol = KeyAffinityPolicy::new(tracker, 0, 100, None, std::time::Duration::ZERO);
    assert_eq!(pol.name(), "key_affinity");
    assert!(pol.select("m", &[], None, 0).is_none());
    let single = vec![p("a", "d1")];
    assert_eq!(
        pol.select("m", &single, Some("k1"), 0)
            .unwrap()
            .deployment_id(),
        Some("d1")
    );
}

/// DT-RT-51：无 key_hash → 回退 lowest-load（首候选，所有 load 相同时）。
#[test]
fn key_affinity_no_key_falls_back_to_lowest_load() {
    let tracker = Arc::new(InFlightTracker::new());
    let pol = KeyAffinityPolicy::new(tracker.clone(), 0, 100, None, std::time::Duration::ZERO);
    let cands = vec![p("a", "d1"), p("a", "d2")];
    let r = pol.select("m", &cands, None, 0).unwrap();
    // 所有 load=0 → min_load_candidate 返回首候选
    assert_eq!(r.deployment_id(), Some("d1"));
}

/// DT-RT-52：首次带 key → 最低负载派发并记录 affinity；同 key 再来 → 命中 affinity。
#[test]
fn key_affinity_initial_assignment_and_hit() {
    let tracker = Arc::new(InFlightTracker::new());
    let pol = KeyAffinityPolicy::new(tracker, 0, 100, None, std::time::Duration::ZERO);
    let cands = vec![p("a", "d1"), p("a", "d2")];
    // 首次：最低负载 → d1，记录 affinity k1→d1
    let r1 = pol.select("m", &cands, Some("k1"), 0).unwrap();
    assert_eq!(r1.deployment_id(), Some("d1"));
    // 第二次同 key：affinity 命中 d1（load 相同不触发 rebalance）
    let r2 = pol.select("m", &cands, Some("k1"), 0).unwrap();
    assert_eq!(r2.deployment_id(), Some("d1"));
}

/// DT-RT-53：warm-up：context_threshold>0 且 total_input < threshold → 最低负载（不走 affinity）。
#[test]
fn key_affinity_warmup_below_threshold() {
    let tracker = Arc::new(InFlightTracker::new());
    let pol = KeyAffinityPolicy::new(tracker, 10_000, 100, None, std::time::Duration::ZERO);
    let cands = vec![p("a", "d1"), p("a", "d2")];
    // tracker 无 inflight → total_input=0 < 10000 → warm-up 走最低负载
    let r = pol.select("m", &cands, Some("k1"), 0).unwrap();
    assert_eq!(r.deployment_id(), Some("d1")); // 首候选
}

/// DT-RT-54：rebalance：preferred 过载超阈值 → 迁移到 least_loaded；move_tracker 记录。
#[test]
fn key_affinity_rebalance_migrates() {
    let tracker = Arc::new(InFlightTracker::new());
    let move_t = Arc::new(RebalanceMoveTracker::new());
    let mut pol = KeyAffinityPolicy::new(
        tracker.clone(),
        0,
        10,
        Some(move_t.clone()),
        std::time::Duration::ZERO,
    );
    let qi = Arc::new(MockQueueInfo::new());
    pol.set_queue_info(qi.clone());
    let cands = vec![p("a", "d1"), p("a", "d2")];
    // 先建立 affinity k1→d1（此时无 queue 负载，d1 为最低负载首候选）
    let first = pol.select("m", &cands, Some("k1"), 0).unwrap();
    assert_eq!(first.deployment_id(), Some("d1"));
    // 注入 d1 load=80% cap=100, d2 load=0% → 80 > 0 + threshold=10 → rebalance 到 d2
    qi.set("d1", 80, 100);
    qi.set("d2", 0, 100);
    let r = pol.select("m", &cands, Some("k1"), 0).unwrap();
    assert_eq!(r.deployment_id(), Some("d2"));
    // move_tracker 应记录 d1→d2
    let moves = move_t.snapshot();
    assert!(moves
        .iter()
        .any(|m| m.deployment_id == "d1" && m.out_count > 0));
    assert!(moves
        .iter()
        .any(|m| m.deployment_id == "d2" && m.in_count > 0));
}

// ═════════════════════════════════════════════════════════════════
// KvcAwarePolicy
// ═════════════════════════════════════════════════════════════════

/// DT-RT-55：KvcAwarePolicy 空候选→None；单候选→直返（skip KV lookup）。
#[test]
fn kvc_aware_empty_and_single() {
    let idx = fresh_index();
    let pp = idx.prepare_prefix(&[1, 2]);
    let tracker = Arc::new(InFlightTracker::new());
    let pol = KvcAwarePolicy::new(idx, tracker, None, None);
    assert_eq!(pol.name(), "kvc_aware");
    assert!(pol.select_with_context("m", &[], None, 0, &pp).is_none());
    let single = vec![p("a", "d1")];
    let sel = pol.select_with_context("m", &single, None, 0, &pp).unwrap();
    assert!(!sel.kv_match_attempted);
    assert_eq!(sel.kv_hit_ratio, 0.0);
}

/// DT-RT-56：空 prefix → 最低负载（degraded=true）。
#[test]
fn kvc_aware_empty_prefix_degraded() {
    let idx = fresh_index();
    let tracker = Arc::new(InFlightTracker::new());
    let pol = KvcAwarePolicy::new(idx, tracker, None, None);
    let cands = vec![p("a", "d1"), p("a", "d2")];
    let sel = pol
        .select_with_context("m", &cands, None, 0, &PreparedPrefix::default())
        .unwrap();
    assert!(sel.degraded);
    assert!(!sel.kv_match_attempted);
}

/// DT-RT-57：候选无 kv_worker_id → 最低负载（degraded=false, match_attempted=false）。
#[test]
fn kvc_aware_no_kv_worker_id_falls_back() {
    let idx = fresh_index();
    let pp = idx.prepare_prefix(&[1, 2, 3, 4]);
    let tracker = Arc::new(InFlightTracker::new());
    let pol = KvcAwarePolicy::new(idx, tracker, None, None);
    let cands = vec![p_no_kv("a", "d1"), p_no_kv("a", "d2")];
    let sel = pol.select_with_context("m", &cands, None, 0, &pp).unwrap();
    assert!(!sel.kv_match_attempted);
    assert!(!sel.degraded);
    assert_eq!(sel.kv_hit_ratio, 0.0);
}

/// DT-RT-58：冷启动（trie 无命中）→ 全候选 score=0 平手 → round-robin；match_attempted=true。
#[test]
fn kvc_aware_cold_round_robin() {
    let idx = fresh_index();
    let pp = idx.prepare_prefix(&[1, 2, 3, 4]);
    let tracker = Arc::new(InFlightTracker::new());
    let pol = KvcAwarePolicy::new(idx, tracker, None, None);
    let cands = vec![p("a", "d1"), p("a", "d2")];
    // trie 为空 → 全 0 分 → round-robin 在 d1/d2 间轮换
    let s1 = pol.select_with_context("m", &cands, None, 0, &pp).unwrap();
    let s2 = pol.select_with_context("m", &cands, None, 0, &pp).unwrap();
    assert!(s1.kv_match_attempted);
    assert_eq!(s1.kv_hit_ratio, 0.0);
    assert_ne!(
        s1.provider.deployment_id(),
        s2.provider.deployment_id(),
        "cold round-robin should alternate"
    );
}

/// DT-RT-59：trie 命中前缀 → affinity 派发到命中的 worker；hit_ratio>0。
#[test]
fn kvc_aware_affinity_hit() {
    let idx = fresh_index();
    // 在 d1 的 trie 下记录前缀 [1,2,3,4]
    idx.apply_event(&store_event("m", "d1", None, vec![1, 2, 3, 4]));
    let pp = idx.prepare_prefix(&[1, 2, 3, 4]);
    let tracker = Arc::new(InFlightTracker::new());
    let pol = KvcAwarePolicy::new(idx, tracker, None, None);
    let cands = vec![p("a", "d1"), p("a", "d2")];
    let sel = pol.select_with_context("m", &cands, None, 0, &pp).unwrap();
    assert!(sel.kv_match_attempted);
    assert!(sel.kv_hit_ratio > 0.0);
    assert_eq!(sel.provider.deployment_id(), Some("d1"));
    assert_eq!(sel.kv_hit_blocks, 1);
}

/// DT-RT-60：rebalance_threshold<100 + winner 过载 → 迁移到 least_loaded。
#[test]
fn kvc_aware_rebalance_when_winner_overloaded() {
    let idx = fresh_index();
    idx.apply_event(&store_event("m", "d1", None, vec![1, 2, 3, 4])); // d1 有命中
    let pp = idx.prepare_prefix(&[1, 2, 3, 4]);
    let tracker = Arc::new(InFlightTracker::new());
    let move_t = Arc::new(RebalanceMoveTracker::new());
    let mut pol = KvcAwarePolicy::new(idx, tracker, Some(move_t.clone()), None);
    pol.set_rebalance_threshold(10);
    let qi = Arc::new(MockQueueInfo::new());
    qi.set("d1", 80, 100); // winner d1 load=80%
    qi.set("d2", 0, 100);
    pol.set_queue_info(qi);
    let cands = vec![p("a", "d1"), p("a", "d2")];
    // d1 命中（winner）但 load=80% >> d2 load=0% + 10 → 迁移到 d2
    let sel = pol.select_with_context("m", &cands, None, 0, &pp).unwrap();
    assert_eq!(sel.provider.deployment_id(), Some("d2"));
    assert!(move_t
        .snapshot()
        .iter()
        .any(|m| m.deployment_id == "d1" && m.out_count > 0));
}

/// Issue #110 / 突发仿真辅助结果。
struct KvcSimMetrics {
    burst_moved: usize,
    tail_ab: usize,
    tail_ba: usize,
    tail_hit_pct: f64,
    burst_queue_p95_secs: f64,
    burst_comp_p95_secs: f64,
    waiting_at_end: usize,
    total_requests: usize,
    stats_total: u64,
}

/// 用真实 KvcAwarePolicy + TokenPrefixIndex + FlowController + InFlightTracker
/// 驱动确定性虚拟时间事件模拟（复用在防振荡、不同突发规模与异构配额回归用例中）。
async fn run_kvc_feedback_sim(
    cold_secs: usize,
    tail_rate: usize,
    burst: usize,
    tail_duration_secs: usize,
    caps: [u32; 2],
) -> KvcSimMetrics {
    use boom_flowcontrol::{FlowControlConfig, FlowControlError, FlowControlGuard, FlowController};
    use boom_routing::KvcSchedulerStats;
    use futures::FutureExt;
    use std::collections::{BTreeMap, VecDeque};
    use std::time::Duration;

    let tick_rate = tail_rate.max(20);
    let sec = 40 * tick_rate;
    let names = ["A", "B"];
    let providers: Vec<Arc<dyn Provider>> = names.iter().map(|w| p(w, w)).collect();

    let fc = Arc::new(FlowController::new());
    for (idx, w) in names.iter().enumerate() {
        fc.ensure_slot(
            w,
            &FlowControlConfig {
                max_inflight: caps[idx],
                ..Default::default()
            },
        );
    }

    let kv = Arc::new(TokenPrefixIndex::new(512, 500_000));
    let tracker = Arc::new(InFlightTracker::new());
    let stats = Arc::new(KvcSchedulerStats::new());
    let mut policy = KvcAwarePolicy::new(kv.clone(), tracker.clone(), None, Some(stats.clone()));
    policy.set_queue_info(fc.clone());
    policy.set_rebalance_threshold(20);

    // Warm up both instances to full capacity over (0, sec], interleaved so
    // equal-cap [20, 20] matches Issue #110's exact alternating warmup ticks.
    let mut arrivals: Vec<(usize, usize)> = Vec::new();
    for (d, &cap) in caps.iter().enumerate() {
        for s in 0..cap as usize {
            let t = ((2 * s + 1 + d) * sec / (2 * cap as usize)).max(1);
            arrivals.push((t, d));
        }
    }
    arrivals.sort_by_key(|&(t, d)| (t, d));
    let warmup_len = arrivals.len();
    for _ in 0..burst {
        arrivals.push((sec, 0));
    }
    if tail_rate > 0 && tail_duration_secs > 0 {
        for i in 0..tail_duration_secs * tail_rate {
            arrivals.push((sec + (i + 1) * (sec / tail_rate), i % 2));
        }
    }

    let mut bytes = vec![b'x'; 128 * 512];
    let mut cards = Vec::with_capacity(arrivals.len());
    for (i, &(_, home)) in arrivals.iter().enumerate() {
        bytes[..8].copy_from_slice(&(i as u64).to_le_bytes());
        kv.record_request_prefix("m", names[home], &bytes[..126 * 512], StorageTier::Gpu);
        cards.push(kv.prepare_prefix(&bytes));
    }

    let mut active: BTreeMap<(usize, usize), (usize, FlowControlGuard, InFlightGuard)> =
        BTreeMap::new();
    type Waiter<'a> = futures::future::LocalBoxFuture<'a, Result<FlowControlGuard, FlowControlError>>;
    let mut pending: [VecDeque<(usize, Waiter<'_>)>; 2] = [VecDeque::new(), VecDeque::new()];
    let mut rows = vec![[0usize; 6]; arrivals.len()]; // [arrival, home, dest, hit, start, end]
    let mut i = 0;

    while i < arrivals.len() || !active.is_empty() {
        let next = arrivals.get(i).map_or(usize::MAX, |a| a.0);
        let mut now = next;
        let (d, id, permit) = if active.first_key_value().is_some_and(|(&(t, _), _)| t <= next) {
            let ((end, done), (d, guard, inflight)) = active.pop_first().unwrap();
            now = end;
            kv.record_prepared("m", names[d], &cards[done], StorageTier::Gpu);
            drop((guard, inflight));
            let Some((id, waiter)) = pending[d].pop_front() else {
                continue;
            };
            (
                d,
                id,
                FutureExt::now_or_never(waiter)
                    .expect("next FIFO permit")
                    .unwrap(),
            )
        } else {
            let id = i;
            i += 1;
            let home = arrivals[id].1;
            let sel = policy
                .select_with_context("m", &providers, None, 65536, &cards[id])
                .unwrap();
            let d = usize::from(sel.provider.deployment_id() == Some("B"));
            rows[id] = [now, home, d, sel.kv_hit_blocks as usize, 0, 0];
            let mut fut = Box::pin(tokio::task::unconstrained(fc.acquire(
                names[d],
                65536,
                Duration::from_secs(1200),
                false,
                None,
                None,
                None,
            )));
            if let Some(result) = fut.as_mut().now_or_never() {
                (d, id, result.unwrap())
            } else {
                pending[d].push_back((id, fut));
                continue;
            }
        };
        let end = now + sec * if rows[id][3] == 0 { cold_secs } else { 1 };
        rows[id][4] = now;
        rows[id][5] = end;
        let inflight = InFlightGuard::new_for_deployment(tracker.clone(), "m", names[d], 65536);
        active.insert((end, id), (d, permit, inflight));
    }

    let burst_rows = &rows[warmup_len..warmup_len + burst];
    let burst_moved = burst_rows.iter().filter(|r| r[1] != r[2]).count();
    let (burst_queue_p95_secs, burst_comp_p95_secs) = if burst_rows.is_empty() {
        (0.0, 0.0)
    } else {
        let mut q_waits: Vec<usize> = burst_rows.iter().map(|r| r[4] - r[0]).collect();
        let mut comps: Vec<usize> = burst_rows.iter().map(|r| r[5] - r[0]).collect();
        q_waits.sort_unstable();
        comps.sort_unstable();
        let p95_idx = (burst_rows.len() * 95).div_ceil(100) - 1;
        (
            q_waits[p95_idx] as f64 / sec as f64,
            comps[p95_idx] as f64 / sec as f64,
        )
    };

    let tail = &rows[warmup_len + burst..];
    let tail_ab = tail.iter().filter(|r| r[1] == 0 && r[2] == 1).count();
    let tail_ba = tail.iter().filter(|r| r[1] == 1 && r[2] == 0).count();
    let tail_hit_pct = if tail.is_empty() {
        100.0
    } else {
        tail.iter().map(|r| r[3]).sum::<usize>() as f64 * 100.0 / (128 * tail.len()) as f64
    };
    let end_time = (1 + tail_duration_secs) * sec;
    let waiting_at_end = rows.iter().filter(|r| r[4] > end_time).count();

    KvcSimMetrics {
        burst_moved,
        tail_ab,
        tail_ba,
        tail_hit_pct,
        burst_queue_p95_secs,
        burst_comp_p95_secs,
        waiting_at_end,
        total_requests: rows.len(),
        stats_total: stats.snapshot().total,
    }
}

/// 回归（issue #110）：双满载高并发 + 偏向 A 突发 + 后续 A/B 对称到达（冷 5s、热 1s、
/// 阈值 20）不得形成“跨实例改派 → KV 命中下降 → 双向乒乓 → 队列持续发散”的恶性循环。
#[tokio::test(flavor = "current_thread")]
async fn kvc_aware_dual_full_prevents_ping_pong_feedback_loop() {
    let m = run_kvc_feedback_sim(5, 36, 20, 60, [20, 20]).await;
    assert_eq!(m.tail_ba, 0, "must not bounce B→A after A-only burst");
    assert!(m.tail_ab <= 4, "excessive A→B rebalance: {}", m.tail_ab);
    assert_eq!(m.waiting_at_end, 0, "queue must drain to 0 at 60s");
    assert!(
        m.tail_hit_pct >= 98.0,
        "warm hit ratio degraded: {:.2}%",
        m.tail_hit_pct
    );
    assert_eq!(m.stats_total as usize, m.total_requests);
}

/// 回归（三实例场景）：A(20+20, 126/128)、B(20+0, 0/128)、C(20+1, 125/128) 下
/// 必须全候选独立评估，选中仅损 1 块且仅排 1 条的 C，而非卡死在 A 或改派到冷 B。
#[test]
fn kvc_aware_three_instances_selects_low_loss_peer() {
    let kv = Arc::new(TokenPrefixIndex::new(512, 100_000));
    let mut prefix = vec![b'a'; 128 * 512];
    prefix[..8].copy_from_slice(&42u64.to_le_bytes());
    kv.record_request_prefix("m", "A", &prefix[..126 * 512], StorageTier::Gpu);
    kv.record_request_prefix("m", "C", &prefix[..125 * 512], StorageTier::Gpu);
    let card = kv.prepare_prefix(&prefix);

    let tracker = Arc::new(InFlightTracker::new());
    let qi = Arc::new(MockQueueInfo::new());
    qi.set("A", 40, 20);
    qi.set("B", 20, 20);
    qi.set("C", 21, 20);

    let mut pol = KvcAwarePolicy::new(kv, tracker, None, None);
    pol.set_queue_info(qi);
    pol.set_rebalance_threshold(20);

    let cands = vec![p("A", "A"), p("B", "B"), p("C", "C")];
    let sel = pol
        .select_with_context("m", &cands, None, 65536, &card)
        .unwrap();
    assert_eq!(sel.provider.deployment_id(), Some("C"));
    assert_eq!(sel.kv_hit_blocks, 125);
}

/// 回归（严重单侧突发 + 不同冷耗时 + 异构配额）：
/// - 240 条突发冷 1s：退出保护分流，排队/完成 P95 优于硬禁止（11.4s / 12.4s）；
/// - 240/480 条突发冷 5s：负载加权自动节流，避免把满载目标灌爆（完成 P95 均优于硬禁止与固定阈值）；
/// - 异构配额 20/100 突发：小槽向大槽按比例溢出，不饿死也不灌爆。
#[tokio::test(flavor = "current_thread")]
async fn kvc_aware_severe_burst_exits_and_throttles_across_cold_costs() {
    let b240_c1 = run_kvc_feedback_sim(1, 0, 240, 0, [20, 20]).await;
    assert!(
        b240_c1.burst_moved >= 30,
        "240-burst cold=1s should spill over, moved={}",
        b240_c1.burst_moved
    );
    assert!(
        b240_c1.burst_queue_p95_secs < 10.5 && b240_c1.burst_comp_p95_secs < 11.5,
        "240-burst cold=1s latency regressed: q_p95={:.3}s comp_p95={:.3}s",
        b240_c1.burst_queue_p95_secs,
        b240_c1.burst_comp_p95_secs
    );

    let b240_c5 = run_kvc_feedback_sim(5, 0, 240, 0, [20, 20]).await;
    assert!(
        b240_c5.burst_moved > 0 && b240_c5.burst_moved <= 50,
        "240-burst cold=5s should throttle spillover, moved={}",
        b240_c5.burst_moved
    );
    assert!(
        b240_c5.burst_comp_p95_secs <= 11.5,
        "240-burst cold=5s completion P95 regressed: {:.3}s",
        b240_c5.burst_comp_p95_secs
    );

    let b480_c5 = run_kvc_feedback_sim(5, 0, 480, 0, [20, 20]).await;
    assert!(
        b480_c5.burst_moved > 0 && b480_c5.burst_moved <= 110,
        "480-burst cold=5s should throttle spillover, moved={}",
        b480_c5.burst_moved
    );
    assert!(
        b480_c5.burst_comp_p95_secs <= 21.5,
        "480-burst cold=5s completion P95 regressed: {:.3}s",
        b480_c5.burst_comp_p95_secs
    );

    let hetero = run_kvc_feedback_sim(5, 0, 120, 0, [20, 100]).await;
    assert!(hetero.burst_moved > 0, "heterogeneous 20/100 should spill over");
    assert!(
        hetero.burst_comp_p95_secs <= 6.0,
        "heterogeneous 20/100 completion P95 regressed: {:.3}s",
        hetero.burst_comp_p95_secs
    );
}

/// 回归（max_context 限流满载）：并发数远低于 max_inflight，但双方均因 max_context
/// 达到上限并进入排队时，FlowController 通过 slot_snapshot 暴露饱和状态，
/// KvcAwarePolicy 触发双满载保护，不把长前缀热请求踢给同样因上下文排队的实例。
#[tokio::test(flavor = "current_thread")]
async fn kvc_aware_respects_flowcontrol_max_context_saturation() {
    use boom_flowcontrol::{FlowControlConfig, FlowController};
    use futures::FutureExt;
    use std::time::Duration;

    let fc = Arc::new(FlowController::new());
    for w in ["A", "B"] {
        fc.ensure_slot(
            w,
            &FlowControlConfig {
                max_inflight: 20,
                max_context: 100_000,
                ..Default::default()
            },
        );
    }

    // Fill A with 100k in-flight + 60k queued (160% context, only 3/20 inflight)
    // and B with 100k in-flight + 20k queued (120% context, only 2/20 inflight).
    let _ga1 = fc
        .acquire("A", 100_000, Duration::from_secs(60), false, None, None, None)
        .await
        .unwrap();
    let mut qa1 = Box::pin(tokio::task::unconstrained(fc.acquire(
        "A",
        30_000,
        Duration::from_secs(60),
        false,
        None,
        None,
        None,
    )));
    assert!(qa1.as_mut().now_or_never().is_none());
    let mut qa2 = Box::pin(tokio::task::unconstrained(fc.acquire(
        "A",
        30_000,
        Duration::from_secs(60),
        false,
        None,
        None,
        None,
    )));
    assert!(qa2.as_mut().now_or_never().is_none());

    let _gb1 = fc
        .acquire("B", 100_000, Duration::from_secs(60), false, None, None, None)
        .await
        .unwrap();
    let mut qb1 = Box::pin(tokio::task::unconstrained(fc.acquire(
        "B",
        20_000,
        Duration::from_secs(60),
        false,
        None,
        None,
        None,
    )));
    assert!(qb1.as_mut().now_or_never().is_none());

    let snap_a = fc.slot_snapshot("A");
    let snap_b = fc.slot_snapshot("B");
    assert_eq!(snap_a.waiting, Some(2));
    assert_eq!(snap_a.total_context_chars, 160_000);
    assert_eq!(snap_b.waiting, Some(1));
    assert_eq!(snap_b.total_context_chars, 120_000);

    let kv = Arc::new(TokenPrefixIndex::new(512, 100_000));
    let prefix = vec![b'z'; 128 * 512];
    kv.record_request_prefix("m", "A", &prefix[..126 * 512], StorageTier::Gpu);
    let card = kv.prepare_prefix(&prefix);

    let tracker = Arc::new(InFlightTracker::new());
    let mut pol = KvcAwarePolicy::new(kv, tracker, None, None);
    pol.set_queue_info(fc.clone());
    pol.set_rebalance_threshold(20);

    // Raw context gap is 160% - 120% = 40% (> base 20%), but both are context-
    // saturated; load-weighted protection keeps the 126-block warm prefix on A.
    let cands = vec![p("A", "A"), p("B", "B")];
    let sel = pol
        .select_with_context("m", &cands, None, 65536, &card)
        .unwrap();
    assert_eq!(sel.provider.deployment_id(), Some("A"));
}

/// 回归（P1）：不得将请求改派到 max_context < input_chars 的不可容纳实例。
#[tokio::test(flavor = "current_thread")]
async fn kvc_aware_does_not_rebalance_to_insufficient_max_context_peer() {
    use boom_flowcontrol::{FlowControlConfig, FlowController};
    use std::time::Duration;

    let fc = Arc::new(FlowController::new());
    fc.ensure_slot(
        "A",
        &FlowControlConfig {
            max_inflight: 20,
            max_context: 200_000,
            ..Default::default()
        },
    );
    fc.ensure_slot(
        "B",
        &FlowControlConfig {
            max_inflight: 20,
            max_context: 50_000,
            ..Default::default()
        },
    );

    // Occupy 130k chars on A (65% context utilization, 1/20 inflight).
    let _ga = fc
        .acquire("A", 130_000, Duration::from_secs(60), false, None, None, None)
        .await
        .unwrap();

    let kv = Arc::new(TokenPrefixIndex::new(512, 100_000));
    let prefix = vec![b'p'; 128 * 512];
    kv.record_request_prefix("m", "A", &prefix[..126 * 512], StorageTier::Gpu);
    let card = kv.prepare_prefix(&prefix);

    let tracker = Arc::new(InFlightTracker::new());
    let mut pol = KvcAwarePolicy::new(kv, tracker, None, None);
    pol.set_queue_info(fc.clone());
    pol.set_rebalance_threshold(20);

    let cands = vec![p("A", "A"), p("B", "B")];
    let sel = pol
        .select_with_context("m", &cands, None, 65_536, &card)
        .unwrap();
    assert_eq!(sel.provider.deployment_id(), Some("A"));
    // Chosen instance must actually accept the request under FlowController.
    let _gb_ok = fc
        .acquire(
            sel.provider.deployment_id().unwrap(),
            65_536,
            Duration::from_secs(60),
            false,
            None,
            None,
            None,
        )
        .await
        .expect("selected instance must fit 65,536 chars");
}

/// 回归（P2）：配额动态缩减时，在途许可数超过新上限但实际无等待者，
/// deployment_load_snapshot().waiting() 必须如实报告 0，不能虚报 raw_load - capacity。
#[tokio::test(flavor = "current_thread")]
async fn flowcontrol_dynamic_shrink_reports_zero_waiting_in_load_snapshot() {
    use boom_flowcontrol::{FlowControlConfig, FlowController};
    use boom_routing::load_helpers::{deployment_load, deployment_load_snapshot};
    use std::time::Duration;

    let fc = Arc::new(FlowController::new());
    fc.ensure_slot(
        "A",
        &FlowControlConfig {
            max_inflight: 20,
            ..Default::default()
        },
    );
    let mut guards = Vec::with_capacity(20);
    for _ in 0..20 {
        guards.push(
            fc.acquire("A", 0, Duration::from_secs(60), false, None, None, None)
                .await
                .unwrap(),
        );
    }

    let tracker = Arc::new(InFlightTracker::new());
    let qi: Option<Arc<dyn DeploymentQueueInfo>> = Some(fc.clone());
    let provider = p("A", "A");

    for (new_cap, expected_pct) in [(10u32, 200u64), (5, 400), (30, 66)] {
        fc.ensure_slot(
            "A",
            &FlowControlConfig {
                max_inflight: new_cap,
                ..Default::default()
            },
        );
        let snap = deployment_load_snapshot(&tracker, &qi, "m", provider.as_ref());
        assert_eq!(snap.raw_load, 20);
        assert_eq!(snap.waiting(), 0, "cap={new_cap} must report 0 actual waiters");
        assert_eq!(deployment_load(&tracker, &qi, "m", provider.as_ref()), expected_pct);
    }

    drop(guards);
}

/// DT-RT-60f：kvc_aware 惩罚参数可配置（idle / dual_full）按设定值改变调度决策。
#[tokio::test]
async fn kvc_aware_configurable_penalties_affect_routing_decisions() {
    use boom_flowcontrol::{FlowControlConfig, FlowController};
    use boom_kvindex::TokenPrefixIndex;
    use std::time::Duration;

    let fc = Arc::new(FlowController::new());
    for id in ["A", "B"] {
        fc.ensure_slot(
            id,
            &FlowControlConfig {
                max_inflight: 20,
                ..Default::default()
            },
        );
    }
    let idx = Arc::new(TokenPrefixIndex::new(512, 10_000));
    let prefix = idx.prepare_prefix(&vec![b'p'; 128 * 512]);
    idx.record_prepared("m", "A", &prefix, boom_core::kv_event::StorageTier::Gpu);

    let tracker = Arc::new(InFlightTracker::new());
    let cands = vec![p("A", "A"), p("B", "B")];

    // 1. Under-capacity target: A=20/20 (100%), B=0/20 (0%), rebalance_threshold=20.
    let mut guards_a = Vec::new();
    for _ in 0..20 {
        guards_a.push(
            fc.acquire("A", 0, Duration::from_secs(60), false, None, None, None)
                .await
                .unwrap(),
        );
    }
    let mut pol_idle_zero = KvcAwarePolicy::new(idx.clone(), tracker.clone(), None, None);
    pol_idle_zero.set_queue_info(fc.clone());
    pol_idle_zero.set_rebalance_threshold(20);
    pol_idle_zero.set_idle_cache_penalty_pct(0);
    assert_eq!(
        pol_idle_zero
            .select_with_context("m", &cands, None, 1000, &prefix)
            .unwrap()
            .provider
            .deployment_id(),
        Some("B"),
        "idle penalty 0 must allow spillover to idle B"
    );

    let mut pol_idle_high = KvcAwarePolicy::new(idx.clone(), tracker.clone(), None, None);
    pol_idle_high.set_queue_info(fc.clone());
    pol_idle_high.set_rebalance_threshold(20);
    pol_idle_high.set_idle_cache_penalty_pct(120);
    assert_eq!(
        pol_idle_high
            .select_with_context("m", &cands, None, 1000, &prefix)
            .unwrap()
            .provider
            .deployment_id(),
        Some("A"),
        "idle penalty 120 must keep 100%-loaded warm A without waiting"
    );

    // 2. Dual-full: B=20/20 (100%), A=20/20 + 40 waiting (300%).
    let mut guards_b = Vec::new();
    for _ in 0..20 {
        guards_b.push(
            fc.acquire("B", 0, Duration::from_secs(60), false, None, None, None)
                .await
                .unwrap(),
        );
    }
    let mut waiters_a = Vec::new();
    for _ in 0..40 {
        let fc_c = fc.clone();
        waiters_a.push(tokio::spawn(async move {
            let _ = fc_c
                .acquire("A", 0, Duration::from_secs(60), false, None, None, None)
                .await;
        }));
    }
    // Wait until all 40 waiters enqueue on A.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while fc.total_waiting() < 40 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(fc.total_waiting(), 40);

    let mut pol_dual_zero = KvcAwarePolicy::new(idx.clone(), tracker.clone(), None, None);
    pol_dual_zero.set_queue_info(fc.clone());
    pol_dual_zero.set_rebalance_threshold(20);
    pol_dual_zero.set_dual_full_base_penalty_pct(0);
    assert_eq!(
        pol_dual_zero
            .select_with_context("m", &cands, None, 1000, &prefix)
            .unwrap()
            .provider
            .deployment_id(),
        Some("B"),
        "dual-full penalty 0 must allow handoff at 300% vs 100%"
    );

    let mut pol_dual_high = KvcAwarePolicy::new(idx, tracker, None, None);
    pol_dual_high.set_queue_info(fc);
    pol_dual_high.set_rebalance_threshold(20);
    pol_dual_high.set_dual_full_base_penalty_pct(600);
    assert_eq!(
        pol_dual_high
            .select_with_context("m", &cands, None, 1000, &prefix)
            .unwrap()
            .provider
            .deployment_id(),
        Some("A"),
        "dual-full penalty 600 must keep warm A at 300% vs 100%"
    );

    for w in waiters_a {
        w.abort();
    }
    drop(guards_a);
    drop(guards_b);
}

// ═════════════════════════════════════════════════════════════════
// load_helpers
// ═════════════════════════════════════════════════════════════════

/// DT-RT-61：should_rebalance：preferred > min + threshold → true；否则 false。
#[test]
fn load_helpers_should_rebalance() {
    use boom_routing::load_helpers::should_rebalance;
    assert!(should_rebalance(80, 10, 50)); // 80 > 10+50
    assert!(!should_rebalance(50, 10, 50)); // 50 == 60? no, 50 > 60 false
    assert!(!should_rebalance(10, 10, 50)); // 10 > 60 false
    assert!(should_rebalance(100, 0, 99));
}

/// DT-RT-62：deployment_load 无 queue_info → raw inflight；无 deployment_id → 0。
#[test]
fn load_helpers_deployment_load() {
    use boom_routing::load_helpers::deployment_load;
    let tracker = Arc::new(InFlightTracker::new());
    let qi: Option<Arc<dyn DeploymentQueueInfo>> = None;
    // 无 deployment_id 的 provider → 0
    struct NoId;
    impl Provider for NoId {
        fn name(&self) -> &str {
            "n"
        }
        fn models(&self) -> &[String] {
            &[]
        }
        fn chat<'l, 'r, 'a>(
            &'l self,
            _r: &'r ChatCompletionRequest,
        ) -> Pin<Box<dyn Future<Output = Result<ChatCompletionResponse, GatewayError>> + Send + 'a>>
        where
            Self: 'a,
            'l: 'a,
            'r: 'a,
        {
            Box::pin(async { Err(GatewayError::ConfigError("x".into())) })
        }
        fn chat_stream<'l, 'r, 'a>(
            &'l self,
            _r: &'r ChatCompletionRequest,
        ) -> Pin<Box<dyn Future<Output = Result<ChatStream, GatewayError>> + Send + 'a>>
        where
            Self: 'a,
            'l: 'a,
            'r: 'a,
        {
            Box::pin(async { Err(GatewayError::ConfigError("x".into())) })
        }
    }
    assert_eq!(deployment_load(&tracker, &qi, "m", &NoId), 0);
    // 有 deployment_id 但无 inflight → 0
    let prov = p("a", "d1");
    assert_eq!(deployment_load(&tracker, &qi, "m", prov.as_ref()), 0);
    // 有 inflight（1 请求）→ raw_load=1
    let _g = InFlightGuard::new_for_deployment(tracker.clone(), "m", "d1", 100);
    assert_eq!(deployment_load(&tracker, &qi, "m", prov.as_ref()), 1);
}

/// DT-RT-63：min_load_candidate 返回最低 load 的候选（无 inflight 时首候选）。
#[test]
fn load_helpers_min_load_candidate() {
    use boom_routing::load_helpers::min_load_candidate;
    let tracker = Arc::new(InFlightTracker::new());
    let qi: Option<Arc<dyn DeploymentQueueInfo>> = None;
    let cands = vec![p("a", "d1"), p("a", "d2"), p("a", "d3")];
    let (load, prov) = min_load_candidate(&tracker, &qi, "m", &cands);
    assert_eq!(load, 0);
    assert_eq!(prov.deployment_id(), Some("d1"));
    // d2 有 inflight → d1/d3 load=0 仍最低，首候选 d1
    let _g = InFlightGuard::new_for_deployment(tracker.clone(), "m", "d2", 100);
    let (load2, _) = min_load_candidate(&tracker, &qi, "m", &cands);
    assert_eq!(load2, 0);
}

// ═════════════════════════════════════════════════════════════════
// Router
// ═════════════════════════════════════════════════════════════════

fn router_with(store: Arc<DeploymentStore>, aliases: Arc<AliasStore>) -> Router {
    Router::new(store, aliases, Arc::new(RoundRobinPolicy::new()))
}

/// DT-RT-64：resolve_model_name：直接 deployment → 原名；alias → target；都不是 → 原名。
#[test]
fn router_resolve_model_name() {
    let store = Arc::new(DeploymentStore::new());
    store.set_deployments("gpt-4o".into(), vec![p("a", "d1")]);
    let aliases = Arc::new(AliasStore::new());
    aliases.set_alias("gpt4".into(), "gpt-4o".into(), false);
    let r = router_with(store, aliases);
    // 直接 deployment
    assert_eq!(r.resolve_model_name("gpt-4o"), "gpt-4o");
    // alias
    assert_eq!(r.resolve_model_name("gpt4"), "gpt-4o");
    // 都不是 → 原名
    assert_eq!(r.resolve_model_name("unknown"), "unknown");
}

/// DT-RT-65：resolve_model / resolve_candidates：精确匹配 → alias → "*" fallback。
#[test]
fn router_resolve_candidates_cascade() {
    let store = Arc::new(DeploymentStore::new());
    store.set_deployments("real".into(), vec![p("a", "d1")]);
    store.set_deployments("*".into(), vec![p("a", "wild")]); // 兜底
    let aliases = Arc::new(AliasStore::new());
    aliases.set_alias("alias".into(), "real".into(), false);
    let r = router_with(store, aliases);
    // 精确
    assert_eq!(r.candidates_for("real").unwrap().len(), 1);
    // alias → real
    assert_eq!(r.candidates_for("alias").unwrap().len(), 1);
    // 未知 → "*" fallback
    assert_eq!(r.candidates_for("ghost-model").unwrap().len(), 1);
    // resolve_model 返回 alias target
    assert_eq!(r.resolve_model("alias").as_deref(), Some("real"));
    assert!(r.resolve_model("real").is_none()); // 非 alias → None
}

/// DT-RT-66：resolve_candidates 空组（configured 但无 provider）→ None（抑制 fallback）。
#[test]
fn router_empty_group_suppresses_fallback() {
    let store = Arc::new(DeploymentStore::new());
    store.set_deployments("m".into(), vec![]); // 空组
    store.set_deployments("*".into(), vec![p("a", "w")]);
    let r = router_with(store, Arc::new(AliasStore::new()));
    // 空组 → None（不 fallback 到 *）
    assert!(r.candidates_for("m").is_none());
}

/// DT-RT-67：select_with_candidates 空列表→None；非空→委托 policy。
#[test]
fn router_select_with_candidates() {
    let store = Arc::new(DeploymentStore::new());
    let r = router_with(store, Arc::new(AliasStore::new()));
    let cands = vec![p("a", "d1"), p("a", "d2")];
    assert!(r
        .select_with_candidates("m", &[], None, 0, &PreparedPrefix::default())
        .is_none());
    let sel = r
        .select_with_candidates("m", &cands, None, 0, &PreparedPrefix::default())
        .unwrap();
    // RoundRobinPolicy select_with_context 默认 kv_hit_ratio=0
    assert_eq!(sel.kv_hit_ratio, 0.0);
}

/// DT-RT-68：select_provider_with_prefix：有候选→Selection；无候选→None。
#[test]
fn router_select_provider_with_prefix() {
    let store = Arc::new(DeploymentStore::new());
    store.set_deployments("m".into(), vec![p("a", "d1"), p("a", "d2")]);
    let r = router_with(store, Arc::new(AliasStore::new()));
    let sel = r
        .select_provider_with_prefix("m", None, 0, &PreparedPrefix::default())
        .unwrap();
    assert_eq!(sel.kv_hit_ratio, 0.0); // RR policy 无 KV 上下文
    assert!(r
        .select_provider_with_prefix("ghost", None, 0, &PreparedPrefix::default())
        .is_none());
}

/// DT-RT-69：is_model_configured / is_public_model / is_private_model / team_can_access 透传 store。
#[test]
fn router_access_checks() {
    let store = Arc::new(DeploymentStore::new());
    store.set_deployments("m".into(), vec![p("a", "d1")]);
    store.set_visibility("m", VisibilityState::Private(vec!["t1".into()]));
    let r = router_with(store, Arc::new(AliasStore::new()));
    assert!(r.is_model_configured("m"));
    assert!(!r.is_model_configured("ghost"));
    assert!(r.is_private_model("m"));
    assert!(!r.is_public_model("m"));
    assert!(r.team_can_access("m", Some("t1")));
    assert!(!r.team_can_access("m", Some("t2")));
}

/// DT-RT-70：visible_model_names 过滤空组 + "*" + 追加可见 alias。
#[test]
fn router_visible_model_names() {
    let store = Arc::new(DeploymentStore::new());
    store.set_deployments("a".into(), vec![p("p", "d1")]);
    store.set_deployments("b".into(), vec![]); // 空组 → 过滤
    store.set_deployments("*".into(), vec![p("p", "w")]); // 通配 → 过滤
    let aliases = Arc::new(AliasStore::new());
    aliases.set_alias("alias-x".into(), "a".into(), false);
    aliases.set_alias("hidden-y".into(), "a".into(), true); // hidden → 过滤
    let r = router_with(store, aliases);
    let names = r.visible_model_names();
    assert!(names.contains(&"a".to_string()));
    assert!(!names.contains(&"b".to_string())); // 空组
    assert!(!names.contains(&"*".to_string())); // 通配
    assert!(names.contains(&"alias-x".to_string())); // 可见 alias
    assert!(!names.contains(&"hidden-y".to_string())); // hidden alias
}

/// DT-RT-71：policy_name / set_policy 热替换。
#[test]
fn router_policy_name_and_swap() {
    let store = Arc::new(DeploymentStore::new());
    let r = router_with(store, Arc::new(AliasStore::new()));
    assert_eq!(r.policy_name(), "round_robin");
    r.set_policy(Arc::new(ShufflePolicy::new()));
    assert_eq!(r.policy_name(), "shuffle");
}

// ═════════════════════════════════════════════════════════════════
// migrations — DDL 字符串包含关键列/表
// ═════════════════════════════════════════════════════════════════

/// DT-RT-73：deployment_ddl 含关键列；migration_add_* 各加对应列；alias_ddl 含表名。
#[test]
fn migrations_ddl_content() {
    use boom_db::Dialect;
    use boom_routing::migrations::*;
    let ddl = deployment_ddl(Dialect::Pg);
    assert!(ddl.contains("boom_model_deployment"));
    assert!(ddl.contains("model_name"));
    assert!(ddl.contains("litellm_model"));
    assert!(ddl.contains("deployment_id"));

    let ad = migration_add_auto_disabled(Dialect::Pg);
    assert!(ad.contains("auto_disabled"));

    let at = migration_add_allowed_teams(Dialect::Pg);
    assert!(at.contains("allowed_teams"));

    let av = migration_add_visibility(Dialect::Pg);
    assert!(av.contains("visibility"));
    assert!(av.contains("DEFAULT 'normal'"));
    // 有意无回填 UPDATE：旧回填永不命中且会每次重启静默重新私有化（见 migrations.rs 注释）
    assert!(!av.to_uppercase().contains("UPDATE"));

    // 存量 NULL/'' deployment_id 行回填 UUID（幂等：填后不再命中；区别于被移除的
    // visibility 回填——那个 WHERE 永不命中真实行）。
    let bf = migration_backfill_deployment_id();
    assert!(bf.contains("gen_random_uuid"));
    assert!(bf.contains("IS NULL"));

    let al = alias_ddl(Dialect::Pg);
    assert!(al.contains("boom_model_alias"));
    assert!(al.contains("alias_name"));
    assert!(al.contains("target_model"));
}
