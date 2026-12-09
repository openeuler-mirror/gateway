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

/// KV-001：同前缀收敛——warmup + 同一 2KB 消息 ×8，最近 6 行单 deployment，
/// 且全部审计行带 'kvc' 策略标签。
fn kv001<'a>(env: &'a e2e_envs::TestEnv) -> BoxFuture<'a, anyhow::Result<Vec<String>>> {
    Box::pin(async move {
        let c = client(env);
        let msg = content(P1);
        let baseline = row_count(env).await?;
        // Warmup：先发 1 次同前缀请求并 poll 其审计行落库。record_success 是
        // spawn_blocking 的 best-effort 任务——warmup 行出现意味着 record 已被
        // 调度，轮询粒度足以让它落地，随后 8 次测量请求必走命中路径（否则首
        // 两请求若发生"record 未落地"竞态，双部署都会被记录，tie 轮询会永久
        // 交替，断言变为竞态敏感）。
        let w = c
            .chat_with_content("kvc-model", &msg, "kv001-warmup")
            .await?;
        anyhow::ensure!(w.status == 200, "warmup must be 200, got {}", w.status);
        wait_rows_since(env, baseline, 1).await?;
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
        let n = wait_rows_since(env, baseline, 9).await?;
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
            labeled >= 9,
            "all 9 rows must carry schedule_policy='kvc', got {labeled}"
        );
        let winner = latest_deployment(env).await?;
        Ok(vec![
            format!("warmup + 8 same-prefix requests, {n} audit rows (baseline {baseline})"),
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
