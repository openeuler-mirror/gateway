//! kvc_aware 前缀亲和用例（黑盒：HTTP 面发请求 + boom_request_log 审计面归因）。
//!
//! 观察原理：trie 自学习发生在网关进程内（route 时哈希前缀 → provider Ok 后
//! 记录），黑盒侧唯一的归因输出是审计行 `deployment_id` —— 同前缀请求收敛到
//! 同一 deployment 即亲和生效；无学习时冷启动 round-robin 会在两部署间交替，
//! "最近 N 行 DISTINCT deployment_id = 1" 必然失败。前缀用 ≥2 块（2KB）的固定
//! 消息构造（512B = 1 个 trie 块，KV_BLOCK_SIZE 常量）。
//!
//! 用例间共享环境与 trie（KV-001 先跑、P1 已被记录），因此所有行数断言以
//! 用例起始时的基线行数为参照，互不污染。

use crate::{CaseEntry, EnvGroup};
use e2e_tools::HttpTestClient;
use futures::future::BoxFuture;

/// ≥2 块（2KB）的固定消息基串：同一基串 = 同一序列化前缀。
const P1: &str = "kv-affinity-prefix-alpha shared system preamble. ";
const P2: &str = "kv-affinity-prefix-bravo shared system preamble. ";

fn content(base: &str) -> String {
    base.repeat(48)
}

fn client(env: &e2e_envs::TestEnv) -> HttpTestClient {
    env.gateway("gw-a").client_with(e2e_envs::fixture::KEY_MAIN)
}

/// 当前 kvc-model 的 200 审计行总数（基线锚点）。
async fn row_count(env: &e2e_envs::TestEnv) -> anyhow::Result<i64> {
    let v = env
        .db
        .scalar_opt(
            "SELECT COUNT(*) FROM boom_request_log \
             WHERE model = 'kvc-model' AND status_code = 200",
            &[],
        )
        .await?;
    Ok(v.and_then(|x| x.as_i64()).unwrap_or(-1))
}

/// 轮询等审计行数达到基线 + delta（请求日志异步落库——poll 而非立即断言）。
/// 300ms 轮询粒度同时给 record_success 的 spawn_blocking 任务足够的落地窗口。
async fn wait_rows_since(
    env: &e2e_envs::TestEnv,
    baseline: i64,
    delta: i64,
) -> anyhow::Result<i64> {
    let want = baseline + delta;
    env.db
        .poll_scalar::<i64, _>(
            std::time::Duration::from_secs(15),
            std::time::Duration::from_millis(300),
            "SELECT COUNT(*) FROM boom_request_log WHERE model = 'kvc-model' AND status_code = 200",
            vec![],
            move |v| v.as_i64().filter(|n| *n >= want),
        )
        .await
}

/// 最近 last_n 行（kvc-model 200）的 DISTINCT deployment_id 数。
async fn recent_distinct_deployments(env: &e2e_envs::TestEnv, last_n: i64) -> anyhow::Result<i64> {
    let v = env
        .db
        .scalar_opt(
            "SELECT COUNT(DISTINCT deployment_id) FROM \
             (SELECT deployment_id FROM boom_request_log \
              WHERE model = 'kvc-model' AND status_code = 200 \
              ORDER BY created_at DESC LIMIT $1) recent",
            &[e2e_tools::Bind::I(last_n)],
        )
        .await?;
    Ok(v.and_then(|x| x.as_i64()).unwrap_or(-1))
}

/// 最近 1 行（kvc-model 200）的 deployment_id（收敛后的胜者）。
async fn latest_deployment(env: &e2e_envs::TestEnv) -> anyhow::Result<String> {
    let v = env
        .db
        .scalar_opt(
            "SELECT deployment_id FROM boom_request_log \
             WHERE model = 'kvc-model' AND status_code = 200 \
             ORDER BY created_at DESC LIMIT 1",
            &[],
        )
        .await?;
    Ok(v.and_then(|x| x.as_str().map(|s| s.to_string()))
        .unwrap_or_default())
}

/// 最近 1 行（kvc-model 200）的 `(deployment_id, kv_hit_blocks)`。
/// kv_hit_blocks 是 trie 学习状态的黑盒可观察信号：路由时 trie 已学到该
/// 前缀 → 行携带命中块数 > 0；冷路由 → 0（非 kvc 行为 NULL，折算 0）。
async fn latest_row_hit(env: &e2e_envs::TestEnv) -> anyhow::Result<(String, i64)> {
    let v = env
        .db
        .scalar_opt(
            "SELECT deployment_id || '|' || COALESCE(kv_hit_blocks, 0) \
             FROM boom_request_log \
             WHERE model = 'kvc-model' AND status_code = 200 \
             ORDER BY created_at DESC LIMIT 1",
            &[],
        )
        .await?;
    let s = v
        .and_then(|x| x.as_str().map(|s| s.to_string()))
        .unwrap_or_default();
    match s.split_once('|') {
        Some((dep, hit)) => Ok((dep.to_string(), hit.parse().unwrap_or(0))),
        None => Ok((s, 0)),
    }
}

/// KV-001：同前缀收敛——warmup + trie-warm 探针 + 同一 2KB 消息 ×8，最近
/// 6 行单 deployment，且全部审计行带 'kvc' 策略标签。
fn kv001<'a>(env: &'a e2e_envs::TestEnv) -> BoxFuture<'a, anyhow::Result<Vec<String>>> {
    Box::pin(async move {
        let c = client(env);
        let msg = content(P1);
        let baseline = row_count(env).await?;
        // Warmup：先发 1 次同前缀请求并 poll 其审计行落库。
        let w = c
            .chat_with_content("kvc-model", &msg, "kv001-warmup")
            .await?;
        anyhow::ensure!(w.status == 200, "warmup must be 200, got {}", w.status);
        wait_rows_since(env, baseline, 1).await?;
        let (warmup_dep, _) = latest_row_hit(env).await?;
        // Trie-warm 探针：审计行落库 ≠ trie record 落地（record_success 是
        // 独立的 spawn_blocking best-effort 任务，与审计写库无因果顺序——
        // 旧版靠"轮询粒度足够"的时序假设，PR #204 检视指出这是竞态敏感）。
        // 探针把 record 落地转成可观察信号：record 已落地 → 探针命中已学
        // 前缀 → 其审计行 kv_hit_blocks > 0 且与 warmup 同 deployment。
        // 探针未命中即 record 晚于探针路由（异步任务延迟 > 审计落库+轮询
        // 窗口）——真实的产品时序缺陷暴露，按红断言（不掩盖、不盲等）。
        let probe = c
            .chat_with_content("kvc-model", &msg, "kv001-warm-probe")
            .await?;
        anyhow::ensure!(probe.status == 200, "probe must be 200, got {}", probe.status);
        wait_rows_since(env, baseline, 2).await?;
        let (probe_dep, probe_hit) = latest_row_hit(env).await?;
        anyhow::ensure!(
            probe_hit > 0 && probe_dep == warmup_dep,
            "trie not warm at probe: kv_hit_blocks={probe_hit}, probe dep {probe_dep} \
             vs warmup dep {warmup_dep} — record_success landed after the probe \
             routed (async record race, PR #204 review #1)"
        );
        for i in 0..8 {
            let out = c
                .chat_with_content("kvc-model", &msg, &format!("kv001-{i}"))
                .await?;
            anyhow::ensure!(
                out.status == 200,
                "request {i} must be 200, got {}",
                out.status
            );
        }
        let n = wait_rows_since(env, baseline, 10).await?;
        let d = recent_distinct_deployments(env, 6).await?;
        anyhow::ensure!(
            d == 1,
            "last 6 rows must converge to ONE deployment (got {d} distinct) — \
             without learning, cold round-robin would alternate a/b"
        );
        let labeled = env
            .db
            .scalar_opt(
                "SELECT COUNT(*) FROM boom_request_log \
                 WHERE model = 'kvc-model' AND status_code = 200 \
                 AND schedule_policy = 'kvc'",
                &[],
            )
            .await?
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        anyhow::ensure!(
            labeled >= 10,
            "all 10 rows must carry schedule_policy='kvc', got {labeled}"
        );
        let winner = latest_deployment(env).await?;
        Ok(vec![
            format!("warmup + probe + 8 same-prefix requests, {n} audit rows (baseline {baseline})"),
            format!("probe confirmed trie warm: kv_hit_blocks={probe_hit}, dep {warmup_dep}"),
            format!("last-6 DISTINCT deployment_id = {d} (converged to {winner})"),
            format!("rows with schedule_policy='kvc': {labeled}"),
        ])
    })
}

/// KV-002：前缀隔离——A/B 两前缀各自独立收敛；A 的亲和在 B 的流量冲刷后保持。
fn kv002<'a>(env: &'a e2e_envs::TestEnv) -> BoxFuture<'a, anyhow::Result<Vec<String>>> {
    Box::pin(async move {
        let c = client(env);
        let baseline = row_count(env).await?;

        // 阶段 1：前缀 A ×6 → 收敛，记 dA（A 可能已被 KV-001 记录——直接命中，
        // 断言同样成立）。
        let msg_a = content(P1);
        for i in 0..6 {
            let out = c
                .chat_with_content("kvc-model", &msg_a, &format!("kv002-A-{i}"))
                .await?;
            anyhow::ensure!(
                out.status == 200,
                "A request {i} must be 200, got {}",
                out.status
            );
        }
        wait_rows_since(env, baseline, 6).await?;
        let d_recent = recent_distinct_deployments(env, 4).await?;
        anyhow::ensure!(
            d_recent == 1,
            "prefix A must converge (got {d_recent} distinct)"
        );
        let da = latest_deployment(env).await?;

        // 阶段 2：前缀 B ×6 → 独立收敛（B 冷启动：首个请求 tie 轮询任意选，
        // record 后后续请求全部命中该部署）。
        let msg_b = content(P2);
        for i in 0..6 {
            let out = c
                .chat_with_content("kvc-model", &msg_b, &format!("kv002-B-{i}"))
                .await?;
            anyhow::ensure!(
                out.status == 200,
                "B request {i} must be 200, got {}",
                out.status
            );
        }
        wait_rows_since(env, baseline, 12).await?;
        let d_recent_b = recent_distinct_deployments(env, 4).await?;
        anyhow::ensure!(
            d_recent_b == 1,
            "prefix B must converge (got {d_recent_b} distinct)"
        );
        let db = latest_deployment(env).await?;

        // 阶段 3：前缀 A 再发 2 次 → 仍回 dA（亲和按前缀隔离，未被 B 冲掉）。
        for i in 0..2 {
            let out = c
                .chat_with_content("kvc-model", &msg_a, &format!("kv002-A2-{i}"))
                .await?;
            anyhow::ensure!(
                out.status == 200,
                "A2 request {i} must be 200, got {}",
                out.status
            );
        }
        wait_rows_since(env, baseline, 14).await?;
        let d_back = latest_deployment(env).await?;
        anyhow::ensure!(
            d_back == da,
            "prefix A must return to its deployment {da} after prefix B's burst (got {d_back})"
        );

        Ok(vec![
            format!("prefix A converged to {da}; prefix B converged to {db}"),
            format!("after B's 6-request burst, A's 2 new requests still hit {d_back}"),
        ])
    })
}

pub const ALL: &[CaseEntry] = &[
    CaseEntry {
        id: "KV-001",
        title: "kvc 同前缀亲和收敛：route→record→find 闭环自学习",
        env_group: EnvGroup::GKvc,
        severity: "P1",
        decision_base_shared: false,
        run: kv001,
    },
    CaseEntry {
        id: "KV-002",
        title: "kvc 前缀隔离：双前缀独立收敛且互不冲刷",
        env_group: EnvGroup::GKvc,
        severity: "P1",
        decision_base_shared: false,
        run: kv002,
    },
];
