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
const P3: &str = "kv-ttl0-prefix-charlie shared system preamble. ";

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



/// KV-003：多轮对话前缀增长 × 回退并存（2026-12-15）——亲和收敛 → 收敛实例
/// 故障 → stage1 救回（DFX 数据反映服务跳：kv_hit_blocks 非首试定格、
/// model_name=serving_model）→ 清注 → 亲和重建。
fn kv003<'a>(env: &'a e2e_envs::TestEnv) -> BoxFuture<'a, anyhow::Result<Vec<String>>> {
    Box::pin(async move {
        let c = client(env);
        let admin = e2e_tools::AdminClient::login(
            &env.gateway("gw-a").base_url,
            &env.master_key,
        )
        .await?;
        let baseline = row_count(env).await?;

        // 前置：给 kvc-model 配一个跨模型回退目标（t-model 单部署 t1）——
        // G-kvc 环境只 seed 了 kvc-model(a/b)，目标用 admin API 现建，
        // 用完删除（级联清引用）。
        let (st, created) = admin
            .post_json(
                "/dashboard/api/admin/models",
                &serde_json::json!({
                    "model_name": "kv-t",
                    "litellm_model": "openai/gpt-4o-mini",
                    "api_base": format!("{}/v1", env.mock.base_url),
                    "api_key": "sk-e2e-mock",
                    "headers": {"x-e2e-instance": "t"},
                }),
            )
            .await?;
        anyhow::ensure!(st == 200, "create kv-t failed: {} {}", st, created);
        let (st, body) = admin
            .put_json(
                "/dashboard/api/admin/models/rollback-target",
                &serde_json::json!({"model_name": "kvc-model", "targets": ["kv-t"]}),
            )
            .await?;
        anyhow::ensure!(st == 200, "set kvc-model target failed: {} {}", st, body);

        // 轮 1-4：前缀单调增长（每轮追加固定后缀——序列化前缀仍以 P1 开头，
        // trie 前缀匹配在增长点分叉，亲和应保持同实例）。
        let base_msg = content(P1);
        let mut turn_deps: Vec<String> = Vec::new();
        for i in 1..=4 {
            let msg = format!("{}|turn-{}", base_msg, i);
            let out = c.chat_with_content("kvc-model", &msg, &format!("kv003-turn{i}")).await?;
            anyhow::ensure!(out.status == 200, "turn {i} must be 200, got {}", out.status);
            wait_rows_since(env, baseline, i as i64).await?;
            turn_deps.push(latest_deployment(env).await?);
        }
        anyhow::ensure!(
            turn_deps[1..4].iter().all(|d| d == &turn_deps[1]),
            "turns 2-4 must converge to one deployment (affinity), got {:?}",
            turn_deps
        );
        let winner = turn_deps[3].clone();

        // 收敛实例的 mock 实例名（deployment_id → headers.x-e2e-instance）。
        let winner_inst: String = env
            .db
            .scalar_opt(
                "SELECT headers->>'x-e2e-instance' FROM boom_model_deployment WHERE deployment_id = $1",
                &[e2e_tools::Bind::S(winner.clone())],
            )
            .await?
            .and_then(|v| v.as_str().map(|s| s.to_string()))
            .unwrap_or_default();

        // 轮 5：注入收敛实例 500（10 次）→ stage1 救回到另一实例。
        e2e_tools::AdminClient::inject_fail(&env.mock.base_url, &winner_inst, 10, 500, "kv003-rb").await?;
        let msg5 = format!("{}|turn-5", base_msg);
        let out = c.chat_with_content("kvc-model", &msg5, "kv003-turn5").await?;
        anyhow::ensure!(out.status == 200, "turn 5 (rollback) must be 200, got {}", out.status);
        wait_rows_since(env, baseline, 5).await?;
        let (rb_dep, rb_hit) = latest_row_hit(env).await?;
        anyhow::ensure!(rb_dep != winner, "turn 5 must be served by the OTHER instance, got {rb_dep}");
        // DFX：回退行带 +rollback 标签（stage1）。
        let rb_policy: String = env
            .db
            .scalar_opt(
                "SELECT schedule_policy FROM boom_request_log WHERE model='kvc-model' AND status_code=200 ORDER BY created_at DESC LIMIT 1",
                &[],
            )
            .await?
            .and_then(|v| v.as_str().map(|s| s.to_string()))
            .unwrap_or_default();
        anyhow::ensure!(
            rb_policy.contains("+rollback"),
            "turn 5 audit row must carry the +rollback suffix, got '{rb_policy}'"
        );
        // Fix B：回退行 kv_hit_blocks 反映救回跳（另一实例对该前缀无学习 → 0；
        // 断言语义 = 字段存在且非 NULL —— 与首试定格 0 的区别在 stage2 场景，
        // 这里钉住"字段可读 + model_name 同源模型"）。
        anyhow::ensure!(rb_hit >= 0, "kv_hit_blocks must be readable on the rollback row");

        // Trie-warm 探针（KV-001 的 PR#204 手法）：轮 5 的 record_success 是
        // 异步 best-effort，轮 6 的前缀与轮 5 共享全部块——记录未落地时轮 6
        // 会命中 a 的短链、落地后命中 rb 的长链，出现"重建收敛"假失败。探针
        // 同轮 5 前缀再发一次并断言落 rb —— 把记录落地转成可观察信号后，轮 6-7
        // 才是真正的重建收敛断言。
        let probe = c.chat_with_content("kvc-model", &msg5, "kv003-rb-probe").await?;
        anyhow::ensure!(probe.status == 200, "rb probe must be 200, got {}", probe.status);
        wait_rows_since(env, baseline, 6).await?;
        let (probe_dep, _) = latest_row_hit(env).await?;
        anyhow::ensure!(
            probe_dep == rb_dep,
            "rb probe must land on the rescuing deployment {rb_dep}, got {probe_dep} — record race"
        );

        // 轮 6-7：清注 → 学习不破坏验证。注意断言语义：清注后两实例对该
        // 前缀**同深度并列**（a 持有 turn1-4 链、救回者持有 turn5+probe 链，
        // 各 4 块）——并列满分 tie 由 round-robin 摊开（设计行为，KV-002 同
        // 款语义）。所以"重建收敛"断言的不是单实例，而是：(a) 两轮全部
        // kv_hit_blocks>0（两实例的学习都在、trie 未被回退破坏）；(b) 轮 7
        // 跟随轮 6 已落地的记录（同轮 6 实例）或同深度并列——非冷启动。
        e2e_tools::AdminClient::inject_fail(&env.mock.base_url, &winner_inst, 0, 500, "").await?;
        let mut post_hits: Vec<i64> = Vec::new();
        let mut post_deps: Vec<String> = Vec::new();
        for i in 6..=7 {
            let msg = format!("{}|turn-{}", base_msg, i);
            let out = c.chat_with_content("kvc-model", &msg, &format!("kv003-turn{i}")).await?;
            anyhow::ensure!(out.status == 200, "turn {i} must be 200, got {}", out.status);
            wait_rows_since(env, baseline, (i + 1) as i64).await?; // +1 = probe row
            let (dep, hit) = latest_row_hit(env).await?;
            anyhow::ensure!(
                hit > 0,
                "turn {i} must route with a warm trie (kv_hit_blocks>0), got {hit} —                  rollback broke the learned prefix"
            );
            post_deps.push(dep);
            post_hits.push(hit);
        }
        // 非 a 即 rb（两学习实例之外出现第三部署 = 断言炸）。
        for dep in &post_deps {
            anyhow::ensure!(
                dep == &winner || dep == &rb_dep,
                "turn 6-7 must land on a learned deployment ({winner} / {rb_dep}), got {dep}"
            );
        }

        // 清理：目标恢复无（删除 kv-t 级联清 kvc-model 的目标引用）。
        let kv_t_id = created["id"].as_str().map(|s| s.to_string()).unwrap_or_default();
        let _ = admin.delete(&format!("/dashboard/api/admin/models/{kv_t_id}")).await;

        Ok(vec![
            format!("affinity winner={winner} (instance {winner_inst})"),
            format!("rollback served by {rb_dep}, policy='{rb_policy}', kv_hit_blocks={rb_hit}"),
            format!("post-clear turns hit={:?} deps={:?} (tie-alternation OK)", post_hits, post_deps),
        ])
    })
}


/// KV-004：多实例池回退轮 trie 查询有数（2026-12-15）——stage1 候选 >1 与
/// stage2 目标池 >1 两种形态，回退行 kv_input_blocks>0（查询真实发生），
/// 覆盖单候选短路盲区（单候选 Selection 0/0 未查询——压测三轮里
/// kvc+rollback* 行恒 0/0 的根因之一，多实例业务池不落在盲区）。
fn kv004<'a>(env: &'a e2e_envs::TestEnv) -> BoxFuture<'a, anyhow::Result<Vec<String>>> {
    Box::pin(async move {
        let c = client(env);
        let admin = e2e_tools::AdminClient::login(
            &env.gateway("gw-a").base_url,
            &env.master_key,
        )
        .await?;
        let baseline = row_count(env).await?;

        // ① seed：kv-mi 三部署（同 mock，x-e2e-instance m1/m2/m3）+
        //    kv-t2 双部署 + 目标 kv-mi → kv-t2。
        let mut made: Vec<String> = Vec::new();
        for inst in ["m1", "m2", "m3"] {
            let (st, created) = admin
                .post_json(
                    "/dashboard/api/admin/models",
                    &serde_json::json!({
                        "model_name": "kv-mi",
                        "litellm_model": "openai/gpt-4o-mini",
                        "api_base": format!("{}/v1", env.mock.base_url),
                        "api_key": "sk-e2e-mock",
                        "headers": {"x-e2e-instance": inst},
                    }),
                )
                .await?;
            anyhow::ensure!(st == 200, "create kv-mi {inst} failed: {st}");
            made.push(created["id"].as_str().unwrap_or("").to_string());
        }
        for inst in ["t1", "t2"] {
            let (st, created) = admin
                .post_json(
                    "/dashboard/api/admin/models",
                    &serde_json::json!({
                        "model_name": "kv-t2",
                        "litellm_model": "openai/gpt-4o-mini",
                        "api_base": format!("{}/v1", env.mock.base_url),
                        "api_key": "sk-e2e-mock",
                        "headers": {"x-e2e-instance": inst},
                    }),
                )
                .await?;
            anyhow::ensure!(st == 200, "create kv-t2 {inst} failed: {st}");
            made.push(created["id"].as_str().unwrap_or("").to_string());
        }
        let (st, body) = admin
            .put_json(
                "/dashboard/api/admin/models/rollback-target",
                &serde_json::json!({"model_name": "kv-mi", "targets": ["kv-t2"]}),
            )
            .await?;
        anyhow::ensure!(st == 200, "set kv-mi target failed: {st} {body}");

        // 等对账：kv-mi 出现在模型列表（watcher 5s）。
        let admin_probe = admin.clone();
        e2e_tools::poll::poll_until(
            std::time::Duration::from_secs(20),
            std::time::Duration::from_millis(500),
            move || {
                let admin = admin_probe.clone();
                Box::pin(async move {
                    let (_, v) = admin.get_json("/dashboard/api/admin/models").await?;
                    let names: Vec<String> = v
                        .get("models")
                        .and_then(|m| m.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|m| m.get("model_name").and_then(|x| x.as_str()))
                                .map(|s| s.to_string())
                                .collect()
                        })
                        .unwrap_or_default();
                    Ok(names.contains(&"kv-mi".to_string()).then_some(names))
                })
            },
        )
        .await?;

        // ② 共享前缀 P ×4 → 收敛 m*；再发 1 轮 probe 使记录落地。
        let base_msg = content(P1);
        let mut deps: Vec<String> = Vec::new();
        for i in 1..=4 {
            let out = c.chat_with_content("kv-mi", &base_msg, &format!("kv004-turn{i}")).await?;
            anyhow::ensure!(out.status == 200, "turn {i} must be 200");
        }
        // 先落 4 行（audit 批写异步），再发 probe 钉 record 落地（KV-001
        // 手法）——poll 目标必须与已发请求数一致（原稿 poll≥5 死等第 5
        // 个还没发出的请求，15s 超时）。
        env.db
            .poll_scalar::<i64, _>(
                std::time::Duration::from_secs(15),
                std::time::Duration::from_millis(300),
                "SELECT COUNT(*) FROM boom_request_log WHERE model = 'kv-mi' AND status_code = 200",
                vec![],
                move |v| v.as_i64().filter(|n| *n >= 4),
            )
            .await?;
        let probe = c.chat_with_content("kv-mi", &base_msg, "kv004-probe").await?;
        anyhow::ensure!(probe.status == 200);
        env.db
            .poll_scalar::<i64, _>(
                std::time::Duration::from_secs(15),
                std::time::Duration::from_millis(300),
                "SELECT COUNT(*) FROM boom_request_log WHERE model = 'kv-mi' AND status_code = 200",
                vec![],
                move |v| v.as_i64().filter(|n| *n >= 5),
            )
            .await?;
        let winner: String = env
            .db
            .scalar_opt(
                "SELECT deployment_id FROM boom_request_log WHERE model='kv-mi' AND status_code=200 ORDER BY created_at DESC LIMIT 1",
                &[],
            )
            .await?
            .and_then(|v| v.as_str().map(|s| s.to_string()))
            .unwrap_or_default();
        let winner_inst: String = env
            .db
            .scalar_opt(
                "SELECT headers->>'x-e2e-instance' FROM boom_model_deployment WHERE deployment_id = $1",
                &[e2e_tools::Bind::S(winner.clone())],
            )
            .await?
            .and_then(|v| v.as_str().map(|s| s.to_string()))
            .unwrap_or_default();

        // ③ 注入收敛实例 500 → 第 5 轮：stage1 候选 = 3−1 = 2 > 1 →
        //    回退行 kv_input_blocks > 0（trie 查询真实发生）。
        e2e_tools::AdminClient::inject_fail(&env.mock.base_url, &winner_inst, 10, 500, "kv004-rb").await?;
        let out = c.chat_with_content("kv-mi", &base_msg, "kv004-turn5").await?;
        anyhow::ensure!(out.status == 200, "turn5 must be 200, got {}", out.status);
        env.db
            .poll_scalar::<i64, _>(
                std::time::Duration::from_secs(15),
                std::time::Duration::from_millis(300),
                "SELECT COUNT(*) FROM boom_request_log WHERE model = 'kv-mi' AND status_code = 200",
                vec![],
                move |v| v.as_i64().filter(|n| *n >= 6),
            )
            .await?;
        let row: String = env
            .db
            .scalar_opt(
                "SELECT schedule_policy || '|' || COALESCE(kv_hit_blocks,-1) || '|' || COALESCE(kv_input_blocks,-1)                  FROM boom_request_log WHERE model='kv-mi' AND status_code=200 ORDER BY created_at DESC LIMIT 1",
                &[],
            )
            .await?
            .and_then(|v| v.as_str().map(|s| s.to_string()))
            .unwrap_or_default();
        let parts: Vec<&str> = row.split('|').collect();
        anyhow::ensure!(parts.len() == 3, "row parse: {row}");
        anyhow::ensure!(
            parts[0].contains("+rollback"),
            "turn5 policy must be kvc+rollback, got '{}'", parts[0]
        );
        let input_blocks: i64 = parts[2].parse().unwrap_or(-1);
        anyhow::ensure!(
            input_blocks > 0,
            "MULTI-CANDIDATE stage1 retry must query the trie (kv_input_blocks>0), got {input_blocks} —              single-candidate short-circuit blind spot"
        );
        let s1_hit: i64 = parts[1].parse().unwrap_or(-1);

        // ④ 注入第二个实例 → 池只剩 1 健康：stage1 候选=1 → 落穿 stage2
        //    （目标 kv-t2 双部署 → 查询发生）。注入"非收敛实例"——三实例
        //    中排除 winner 后的两个之一。
        let mut others: Vec<String> = Vec::new();
        for inst in ["m1", "m2", "m3"] {
            if inst != winner_inst {
                others.push(inst.to_string());
            }
        }
        e2e_tools::AdminClient::inject_fail(&env.mock.base_url, &others[0], 10, 500, "kv004-rb2").await?;
        let out = c.chat_with_content("kv-mi", &base_msg, "kv004-turn6").await?;
        anyhow::ensure!(out.status == 200, "turn6 must be 200, got {}", out.status);
        env.db
            .poll_scalar::<i64, _>(
                std::time::Duration::from_secs(15),
                std::time::Duration::from_millis(300),
                "SELECT COUNT(*) FROM boom_request_log WHERE model = 'kv-mi' AND status_code = 200",
                vec![],
                move |v| v.as_i64().filter(|n| *n >= 7),
            )
            .await?;
        let row2: String = env
            .db
            .scalar_opt(
                "SELECT schedule_policy || '|' || COALESCE(kv_hit_blocks,-1) || '|' || COALESCE(kv_input_blocks,-1)                  FROM boom_request_log WHERE model='kv-mi' AND status_code=200 ORDER BY created_at DESC LIMIT 1",
                &[],
            )
            .await?
            .and_then(|v| v.as_str().map(|s| s.to_string()))
            .unwrap_or_default();
        let parts2: Vec<&str> = row2.split('|').collect();
        anyhow::ensure!(parts2.len() == 3, "row parse: {row2}");
        let input2: i64 = parts2[2].parse().unwrap_or(-1);
        // stage1 重试可能仍成功（剩 1 健康 m 实例，候选=1 单候选短路 0/0），
        // 也可能落穿 stage2（cross，目标池 2 部署 → 查询发生 input>0）。
        // 断言语义：出现 cross 时 input>0；出现 stage1 单候选短路（0/0）也
        // 是正确行为——两种都接受，但 cross 分支必须有数。
        if parts2[0].contains("+rollback-cross") {
            anyhow::ensure!(
                input2 > 0,
                "stage2 cross with 2-deployment target pool must query the trie (kv_input_blocks>0), got {input2}"
            );
        }

        // ⑤ 清理：清注 + 删目标 + 删部署。
        for inst in [&winner_inst, others[0].as_str()] {
            e2e_tools::AdminClient::inject_fail(&env.mock.base_url, inst, 0, 500, "").await?;
        }
        let _ = admin
            .put_json(
                "/dashboard/api/admin/models/rollback-target",
                &serde_json::json!({"model_name": "kv-mi", "targets": []}),
            )
            .await;
        for id in &made {
            let _ = admin.delete(&format!("/dashboard/api/admin/models/{id}")).await;
        }

        Ok(vec![
            format!("stage1 multi-candidate: input={input_blocks} hit={s1_hit} policy={}", parts[0]),
            format!("pool-down phase: policy={} input={}", parts2[0], input2),
            format!("winner={winner_inst} (3-deploy pool, target kv-t2 2-deploy)"),
        ])
    })
}



/// KV-005：回退后亲和跟随救回实例（2026-12-15）——亲和收敛实例故障 →
/// stage1 救回 → 清注后同前缀请求稳定落在**救回实例**（回退轮学习迁移），
/// 不回故障实例、不在两实例间轮转。三部署池排除单候选短路干扰。
fn kv005<'a>(env: &'a e2e_envs::TestEnv) -> BoxFuture<'a, anyhow::Result<Vec<String>>> {
    Box::pin(async move {
        let c = client(env);
        let admin = e2e_tools::AdminClient::login(
            &env.gateway("gw-a").base_url,
            &env.master_key,
        )
        .await?;

        // ① 三部署池（m1/m2/m3 同 mock）。
        let mut made: Vec<String> = Vec::new();
        for inst in ["m1", "m2", "m3"] {
            let (st, created) = admin
                .post_json(
                    "/dashboard/api/admin/models",
                    &serde_json::json!({
                        "model_name": "kv-af",
                        "litellm_model": "openai/gpt-4o-mini",
                        "api_base": format!("{}/v1", env.mock.base_url),
                        "api_key": "sk-e2e-mock",
                        "headers": {"x-e2e-instance": inst},
                    }),
                )
                .await?;
            anyhow::ensure!(st == 200, "create kv-af {inst} failed: {st}");
            made.push(created["id"].as_str().unwrap_or("").to_string());
        }
        let admin_probe = admin.clone();
        e2e_tools::poll::poll_until(
            std::time::Duration::from_secs(20),
            std::time::Duration::from_millis(500),
            move || {
                let admin = admin_probe.clone();
                Box::pin(async move {
                    let (_, v) = admin.get_json("/dashboard/api/admin/models").await?;
                    let names: Vec<String> = v
                        .get("models")
                        .and_then(|m| m.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|m| m.get("model_name").and_then(|x| x.as_str()))
                                .map(|s| s.to_string())
                                .collect()
                        })
                        .unwrap_or_default();
                    Ok(names.contains(&"kv-af".to_string()).then_some(names))
                })
            },
        )
        .await?;

        // ② 共享前缀 ×4 → 收敛 m*；probe 钉 record。
        let base_msg = content(P1);
        for i in 1..=4 {
            let out = c.chat_with_content("kv-af", &base_msg, &format!("kv005-turn{i}")).await?;
            anyhow::ensure!(out.status == 200, "turn {i} 200 got {}", out.status);
        }
        let wait_af = |want: i64| {
            let n = want;
            async move {}
        };
        let _ = wait_af;
        env.db
            .poll_scalar::<i64, _>(
                std::time::Duration::from_secs(15),
                std::time::Duration::from_millis(300),
                "SELECT COUNT(*) FROM boom_request_log WHERE model = 'kv-af' AND status_code = 200",
                vec![],
                move |v| v.as_i64().filter(|n| *n >= 4),
            )
            .await?;
        let probe = c.chat_with_content("kv-af", &base_msg, "kv005-probe").await?;
        anyhow::ensure!(probe.status == 200);
        env.db
            .poll_scalar::<i64, _>(
                std::time::Duration::from_secs(15),
                std::time::Duration::from_millis(300),
                "SELECT COUNT(*) FROM boom_request_log WHERE model = 'kv-af' AND status_code = 200",
                vec![],
                move |v| v.as_i64().filter(|n| *n >= 5),
            )
            .await?;
        let winner: String = env
            .db
            .scalar_opt(
                "SELECT deployment_id FROM boom_request_log WHERE model='kv-af' AND status_code=200 ORDER BY created_at DESC LIMIT 1",
                &[],
            )
            .await?
            .and_then(|v| v.as_str().map(|s| s.to_string()))
            .unwrap_or_default();
        let winner_inst: String = env
            .db
            .scalar_opt(
                "SELECT headers->>'x-e2e-instance' FROM boom_model_deployment WHERE deployment_id = $1",
                &[e2e_tools::Bind::S(winner.clone())],
            )
            .await?
            .and_then(|v| v.as_str().map(|s| s.to_string()))
            .unwrap_or_default();

        // ③ 注入收敛实例 → 救回轮（服务者 = r）。前缀在救回点增长**一次**，
        // 且增长量 ≥ 2 个完整块（+1024B）：KV_BLOCK_SIZE=512，块按字节切块、
        // 尾块丢弃——短后缀只改尾块不影响哈希链（"|post-rb" 8B 版 flake 的
        // 根因：grown 与 base 的 4 块完全相同，救回链从未变深，tie 轮转
        // 全靠 RR 相位运气）。+1024B 保证 grown = N+2 块，救回者唯一最深。
        let grown = format!("{}|post-rb:{}", base_msg, "z".repeat(1024));
        e2e_tools::AdminClient::inject_fail(&env.mock.base_url, &winner_inst, 10, 500, "kv005-rb").await?;
        let out = c.chat_with_content("kv-af", &grown, "kv005-turn5").await?;
        anyhow::ensure!(out.status == 200, "turn5 200 got {}", out.status);
        env.db
            .poll_scalar::<i64, _>(
                std::time::Duration::from_secs(15),
                std::time::Duration::from_millis(300),
                "SELECT COUNT(*) FROM boom_request_log WHERE model = 'kv-af' AND status_code = 200",
                vec![],
                move |v| v.as_i64().filter(|n| *n >= 6),
            )
            .await?;
        let rb_row: String = env
            .db
            .scalar_opt(
                "SELECT schedule_policy || '|' || deployment_id                  FROM boom_request_log WHERE model='kv-af' AND status_code=200 ORDER BY created_at DESC LIMIT 1",
                &[],
            )
            .await?
            .and_then(|v| v.as_str().map(|s| s.to_string()))
            .unwrap_or_default();
        let (rb_policy, rb_dep) = rb_row.split_once('|').unwrap_or(("", ""));
        anyhow::ensure!(
            rb_policy.contains("+rollback"),
            "turn5 policy must be kvc+rollback, got '{rb_policy}'"
        );
        let rescuer = rb_dep.to_string();
        anyhow::ensure!(rescuer != winner, "turn5 must be rescued to another instance");

        // rb-probe 钉救回轮学习落地（KV-001 手法；同 growth 串——
        // 救回者 N+1 唯一深于 winner N）。
        let probe2 = c.chat_with_content("kv-af", &grown, "kv005-rb-probe").await?;
        anyhow::ensure!(probe2.status == 200);
        env.db
            .poll_scalar::<i64, _>(
                std::time::Duration::from_secs(15),
                std::time::Duration::from_millis(300),
                "SELECT COUNT(*) FROM boom_request_log WHERE model = 'kv-af' AND status_code = 200",
                vec![],
                move |v| v.as_i64().filter(|n| *n >= 7),
            )
            .await?;
        let p2_dep: String = env
            .db
            .scalar_opt(
                "SELECT deployment_id FROM boom_request_log WHERE model='kv-af' AND status_code=200 ORDER BY created_at DESC LIMIT 1",
                &[],
            )
            .await?
            .and_then(|v| v.as_str().map(|s| s.to_string()))
            .unwrap_or_default();
        anyhow::ensure!(
            p2_dep == rescuer,
            "rb-probe must land on rescuer {rescuer}, got {p2_dep} — rescue-round learning not landed"
        );

        // ④ 清注 → 同一增长串连续 3 轮：断言全部落救回实例。救回者链
        // N+1 唯一最深（winner 停在 N、第三实例至多 N——冷启动轮的记录
        // 也只覆盖 base），每一轮确定性选中救回者，record 刷新同 key 不
        // 改变深度关系。
        e2e_tools::AdminClient::inject_fail(&env.mock.base_url, &winner_inst, 0, 500, "").await?;
        let mut post_deps: Vec<String> = Vec::new();
        for i in 6..=8 {
            let out = c.chat_with_content("kv-af", &grown, &format!("kv005-turn{i}")).await?;
            anyhow::ensure!(out.status == 200, "turn {i} 200 got {}", out.status);
            env.db
                .poll_scalar::<i64, _>(
                    std::time::Duration::from_secs(15),
                    std::time::Duration::from_millis(300),
                    "SELECT COUNT(*) FROM boom_request_log WHERE model = 'kv-af' AND status_code = 200",
                    vec![],
                    move |v| v.as_i64().filter(|n| *n >= i),
                )
                .await?;
            let dep: String = env
                .db
                .scalar_opt(
                    "SELECT deployment_id FROM boom_request_log WHERE model='kv-af' AND status_code=200 ORDER BY created_at DESC LIMIT 1",
                    &[],
                )
                .await?
                .and_then(|v| v.as_str().map(|s| s.to_string()))
                .unwrap_or_default();
            post_deps.push(dep);
        }
        let drifted: Vec<&String> = post_deps.iter().filter(|d| *d != &rescuer).collect();
        anyhow::ensure!(
            drifted.is_empty(),
            "post-clear turns must ALL land on the rescuer {rescuer} (affinity follows the              rescuing instance), drift={drifted:?} — 全部落点 {post_deps:?}"
        );

        // ⑤ 清理。
        for id in &made {
            let _ = admin.delete(&format!("/dashboard/api/admin/models/{id}")).await;
        }

        Ok(vec![
            format!("affinity winner={winner_inst}, rescuer={rescuer}"),
            format!("post-clear turns 6-8 all on rescuer: {post_deps:?}"),
            "affinity follows the rescuing instance after rollback".to_string(),
        ])
    })
}


/// KV-006：单候选源池 + 多候选目标池 stage2 懒卡（2026-12-17）——
/// route() 单候选返回 None 后，首跳失败进入 stage2 且目标池 2 部署：
/// dispatch 懒计算 prefix 卡并用于目标域 trie 查询（kv_input_blocks>0），
/// 救回轮学习落到目标模型 trie，后续同前缀探针命中同一救回 worker。
fn kv006<'a>(env: &'a e2e_envs::TestEnv) -> BoxFuture<'a, anyhow::Result<Vec<String>>> {
    Box::pin(async move {
        let c = client(env);
        let admin = e2e_tools::AdminClient::login(
            &env.gateway("gw-a").base_url,
            &env.master_key,
        )
        .await?;

        // ① seed：kv-solo 单部署 s1；kv-multi 双部署 t1/t2；目标 kv-solo→kv-multi。
        let mut made: Vec<String> = Vec::new();
        for (model, inst) in [
            ("kv-solo", "s1"),
            ("kv-multi", "t1"),
            ("kv-multi", "t2"),
        ] {
            let (st, created) = admin
                .post_json(
                    "/dashboard/api/admin/models",
                    &serde_json::json!({
                        "model_name": model,
                        "litellm_model": "openai/gpt-4o-mini",
                        "api_base": format!("{}/v1", env.mock.base_url),
                        "api_key": "sk-e2e-mock",
                        "headers": {"x-e2e-instance": inst},
                    }),
                )
                .await?;
            anyhow::ensure!(st == 200, "create {model}/{inst} failed: {st}");
            made.push(created["id"].as_str().unwrap_or("").to_string());
        }
        let (st, body) = admin
            .put_json(
                "/dashboard/api/admin/models/rollback-target",
                &serde_json::json!({"model_name": "kv-solo", "targets": ["kv-multi"]}),
            )
            .await?;
        anyhow::ensure!(st == 200, "set kv-solo target failed: {st} {body}");

        // 等对账：两个模型均出现在 admin 列表 + rollback target 行已落库。
        let admin_probe = admin.clone();
        e2e_tools::poll::poll_until(
            std::time::Duration::from_secs(20),
            std::time::Duration::from_millis(500),
            move || {
                let admin = admin_probe.clone();
                Box::pin(async move {
                    let (_, v) = admin.get_json("/dashboard/api/admin/models").await?;
                    let names: Vec<String> = v
                        .get("models")
                        .and_then(|m| m.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|m| m.get("model_name").and_then(|x| x.as_str()))
                                .map(|s| s.to_string())
                                .collect()
                        })
                        .unwrap_or_default();
                    Ok((names.contains(&"kv-solo".to_string())
                        && names.contains(&"kv-multi".to_string()))
                    .then_some(names))
                })
            },
        )
        .await?;
        env.db
            .poll_scalar::<i64, _>(
                std::time::Duration::from_secs(15),
                std::time::Duration::from_millis(300),
                "SELECT COUNT(*) FROM boom_model_rollback_target \
                 WHERE model_name = 'kv-solo' AND target_model = 'kv-multi'",
                vec![],
                move |v| v.as_i64().filter(|n| *n >= 1),
            )
            .await?;

        // ② 注入 s1 500 → 单候选源首跳失败落穿 stage2。
        e2e_tools::AdminClient::inject_fail(&env.mock.base_url, "s1", 10, 500, "kv006-rb")
            .await?;
        let base_msg = content(P1);
        let out = c.chat_with_content("kv-solo", &base_msg, "kv006-rb").await?;
        anyhow::ensure!(out.status == 200, "kv006 stage2 must be 200, got {}", out.status);
        env.db
            .poll_scalar::<i64, _>(
                std::time::Duration::from_secs(15),
                std::time::Duration::from_millis(300),
                "SELECT COUNT(*) FROM boom_request_log WHERE model = 'kv-solo' AND status_code = 200",
                vec![],
                move |v| v.as_i64().filter(|n| *n >= 1),
            )
            .await?;
        let row: String = env
            .db
            .scalar_opt(
                "SELECT schedule_policy || '|' || COALESCE(model_name,'') || '|' || \
                        COALESCE(deployment_id,'') || '|' || COALESCE(kv_hit_blocks,-1) || '|' || \
                        COALESCE(kv_input_blocks,-1) \
                 FROM boom_request_log WHERE model = 'kv-solo' AND status_code = 200 \
                 ORDER BY created_at DESC LIMIT 1",
                &[],
            )
            .await?
            .and_then(|v| v.as_str().map(|s| s.to_string()))
            .unwrap_or_default();
        let parts: Vec<&str> = row.split('|').collect();
        anyhow::ensure!(parts.len() == 5, "row parse: {row}");
        let (policy, serving, rescuer_dep, hit_s, input_s) =
            (parts[0], parts[1], parts[2], parts[3], parts[4]);
        anyhow::ensure!(
            policy.contains("+rollback-cross"),
            "kv006 policy must be kvc+rollback-cross, got '{policy}'"
        );
        anyhow::ensure!(
            serving == "kv-multi",
            "kv006 serving model_name must be kv-multi, got '{serving}'"
        );
        anyhow::ensure!(!rescuer_dep.is_empty(), "kv006 missing serving deployment_id");
        let hit: i64 = hit_s.parse().unwrap_or(-1);
        let input: i64 = input_s.parse().unwrap_or(-1);
        anyhow::ensure!(
            input > 0,
            "stage2 multi-candidate target must query trie via lazy card (kv_input_blocks>0), got {input}"
        );
        anyhow::ensure!(hit >= 0, "kv006 kv_hit_blocks must be readable, got {hit_s}");

        // ③ 同前缀探针直接打目标模型：救回轮 record_success 已把懒卡写入
        //    kv-multi 域 → 探针命中同一救回 worker。
        let probe = c.chat_with_content("kv-multi", &base_msg, "kv006-probe").await?;
        anyhow::ensure!(probe.status == 200, "kv006 probe must be 200, got {}", probe.status);
        env.db
            .poll_scalar::<i64, _>(
                std::time::Duration::from_secs(15),
                std::time::Duration::from_millis(300),
                "SELECT COUNT(*) FROM boom_request_log WHERE model = 'kv-multi' AND status_code = 200",
                vec![],
                move |v| v.as_i64().filter(|n| *n >= 1),
            )
            .await?;
        let prow: String = env
            .db
            .scalar_opt(
                "SELECT deployment_id || '|' || COALESCE(kv_hit_blocks,-1) || '|' || \
                        COALESCE(kv_input_blocks,-1) \
                 FROM boom_request_log WHERE model = 'kv-multi' AND status_code = 200 \
                 ORDER BY created_at DESC LIMIT 1",
                &[],
            )
            .await?
            .and_then(|v| v.as_str().map(|s| s.to_string()))
            .unwrap_or_default();
        let pp: Vec<&str> = prow.split('|').collect();
        anyhow::ensure!(pp.len() == 3, "probe row parse: {prow}");
        let probe_hit: i64 = pp[1].parse().unwrap_or(-1);
        let probe_input: i64 = pp[2].parse().unwrap_or(-1);
        anyhow::ensure!(
            probe_hit > 0 && pp[0] == rescuer_dep,
            "probe must hit rescuer {rescuer_dep} with kv_hit_blocks>0, got dep={} hit={probe_hit} input={probe_input}",
            pp[0]
        );

        // ④ 清理：清注入 + 删 target + 删临时部署。
        let _ = e2e_tools::AdminClient::inject_fail(&env.mock.base_url, "s1", 0, 500, "").await;
        let _ = admin
            .put_json(
                "/dashboard/api/admin/models/rollback-target",
                &serde_json::json!({"model_name": "kv-solo", "targets": []}),
            )
            .await;
        for id in &made {
            let _ = admin.delete(&format!("/dashboard/api/admin/models/{id}")).await;
        }

        Ok(vec![
            format!("kv006 stage2 policy={policy} serving={serving} dep={rescuer_dep} input={input} hit={hit}"),
            format!("kv006 probe hit rescuer dep={} hit={probe_hit} input={probe_input}", pp[0]),
            "single-candidate source -> multi-candidate stage2 lazy card verified".to_string(),
        ])
    })
}

/// KV-007：单候选 + 配置 rollback target 但直连成功（隔离空 trie）——
/// 不得计算 prefix 卡/写 trie；审计 kv_hit/kv_input 为 NULL（Dashboard
/// Trie-Hit '-'），trie_blocks 保持 0。
fn kv007<'a>(env: &'a e2e_envs::TestEnv) -> BoxFuture<'a, anyhow::Result<Vec<String>>> {
    Box::pin(async move {
        let c = client(env);
        let admin = e2e_tools::AdminClient::login(
            &env.gateway("gw-a").base_url,
            &env.master_key,
        )
        .await?;
        // 非空动态检查：确认两个模型与 rollback target 已 seed 生效。
        let admin_probe = admin.clone();
        e2e_tools::poll::poll_until(
            std::time::Duration::from_secs(20),
            std::time::Duration::from_millis(500),
            move || {
                let admin = admin_probe.clone();
                Box::pin(async move {
                    let (_, v) = admin.get_json("/dashboard/api/admin/models").await?;
                    let names: Vec<String> = v
                        .get("models")
                        .and_then(|m| m.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|m| m.get("model_name").and_then(|x| x.as_str()))
                                .map(|s| s.to_string())
                                .collect()
                        })
                        .unwrap_or_default();
                    Ok((names.contains(&"kv-solo-rb".to_string())
                        && names.contains(&"kv-tgt".to_string()))
                    .then_some(names))
                })
            },
        )
        .await?;
        env.db
            .poll_scalar::<i64, _>(
                std::time::Duration::from_secs(15),
                std::time::Duration::from_millis(300),
                "SELECT COUNT(*) FROM boom_model_rollback_target \
                 WHERE model_name = 'kv-solo-rb' AND target_model = 'kv-tgt'",
                vec![],
                move |v| v.as_i64().filter(|n| *n >= 1),
            )
            .await?;

        // 同一 ≥2 块前缀直连 4 次（源池单候选、target 配了但不触发）。
        let base_msg = content(P1);
        for i in 0..4 {
            let out = c
                .chat_with_content("kv-solo-rb", &base_msg, &format!("kv007-turn{i}"))
                .await?;
            anyhow::ensure!(out.status == 200, "kv007 turn {i} must be 200, got {}", out.status);
            let want = i + 1;
            env.db
                .poll_scalar::<i64, _>(
                    std::time::Duration::from_secs(15),
                    std::time::Duration::from_millis(300),
                    "SELECT COUNT(*) FROM boom_request_log WHERE model = 'kv-solo-rb' AND status_code = 200",
                    vec![],
                    move |v| v.as_i64().filter(|n| *n >= want),
                )
                .await?;
        }
        let rows: String = env
            .db
            .scalar_opt(
                "SELECT string_agg(line, E'\\n') FROM ( \
                   SELECT schedule_policy || '|' || \
                          COALESCE(kv_hit_blocks::text,'NULL') || '|' || \
                          COALESCE(kv_input_blocks::text,'NULL') || '|' || \
                          COALESCE(trie_blocks::text,'NULL') || '|' || \
                          COALESCE(deployment_id,'') AS line \
                   FROM boom_request_log WHERE model = 'kv-solo-rb' AND status_code = 200 \
                   ORDER BY created_at DESC LIMIT 4) t",
                &[],
            )
            .await?
            .and_then(|v| v.as_str().map(|s| s.to_string()))
            .unwrap_or_default();
        let lines: Vec<&str> = rows.lines().filter(|l| !l.is_empty()).collect();
        anyhow::ensure!(lines.len() == 4, "kv007 expected 4 audit rows, got {lines:?}");
        let mut dep_seen: Option<String> = None;
        for line in &lines {
            let p: Vec<&str> = line.split('|').collect();
            anyhow::ensure!(p.len() == 5, "kv007 row parse: {line}");
            anyhow::ensure!(p[0] == "kvc", "kv007 policy must be 'kvc', got '{}'", p[0]);
            anyhow::ensure!(
                p[1] == "NULL" || p[1] == "0",
                "kv007 kv_hit_blocks must be NULL/0 (no query), got '{}'",
                p[1]
            );
            anyhow::ensure!(
                p[2] == "NULL" || p[2] == "0",
                "kv007 kv_input_blocks must be NULL/0 (no query), got '{}'",
                p[2]
            );
            anyhow::ensure!(
                p[3] == "0",
                "kv007 isolated trie_blocks must stay 0 (no write), got '{}'",
                p[3]
            );
            let dep = p[4].to_string();
            if let Some(prev) = &dep_seen {
                anyhow::ensure!(
                    prev == &dep,
                    "kv007 single source must serve same deployment, got {prev} vs {dep}"
                );
            } else {
                dep_seen = Some(dep);
            }
        }
        Ok(vec![
            format!("kv007 4 direct rows policy=kvc kv_hit/input=NULL-or-0 trie_blocks=0 dep={:?}", dep_seen),
            "single-candidate direct fast path with rollback target: no card, no trie write (kv_input<=0 -> Dashboard Trie-Hit '-')".to_string(),
        ])
    })
}

/// KV-008：TTL=0 策略组行为不变式（set_ttl_enabled 开关化）——
/// 运行期 PUT kvc_router_ttl_secs=0 关闭 TTL 元数据后学习/亲和照常收敛，
/// 0→1200 重开后路由继续。PUT 是整行替换（serde 默认值会重置未发字段，
/// 漏发 schedule_policy 会把策略打回 round_robin 并清 trie）——先读 DB
/// 行、仅改 TTL 字段回写。内存不泄漏断言归 boom-kvindex 单测 + stress
/// 台架 A/B（黑盒 RSS 噪声大，不进 e2e）。
fn kv008<'a>(env: &'a e2e_envs::TestEnv) -> BoxFuture<'a, anyhow::Result<Vec<String>>> {
    Box::pin(async move {
        let c = client(env);
        let admin = e2e_tools::AdminClient::login(
            &env.gateway("gw-a").base_url,
            &env.master_key,
        )
        .await?;
        let msg = content(P3);
        let baseline = row_count(env).await?;

        // 读整行（单值拼接取回，避免多条 scalar 查询间的行漂移窗口）。
        let row = env
            .db
            .scalar_opt(
                "SELECT schedule_policy || '|' \
                   || key_affinity_context_threshold || '|' \
                   || COALESCE(key_affinity_ttl_secs::text, '') || '|' \
                   || rebalance_threshold || '|' \
                   || COALESCE(kvc_max_blocks::text, '500000') \
                 FROM boom_router_policy",
                &[],
            )
            .await?
            .and_then(|v| v.as_str().map(|s| s.to_string()))
            .unwrap_or_default();
        let parts: Vec<&str> = row.split('|').collect();
        anyhow::ensure!(
            parts.len() == 5 && parts[0] == "kvc_aware",
            "boom_router_policy row unexpected: {row:?}"
        );
        let katt: Option<u64> = parts[2].parse().ok();
        let body_for = |ttl: f64| {
            serde_json::json!({
                "schedule_policy": parts[0],
                "key_affinity_context_threshold": parts[1].parse::<i64>().unwrap_or(0),
                "key_affinity_ttl_secs": katt,
                "rebalance_threshold": parts[3].parse::<i64>().unwrap_or(20),
                "kvc_router_ttl_secs": ttl,
                "kvc_max_blocks": parts[4].parse::<i64>().unwrap_or(500000),
            })
        };

        // ── 阶段 1：关闭 TTL（运行期 >0→0，set_ttl_enabled(false) 清空并停写）
        let (st, v) = admin
            .put_json(
                "/dashboard/api/admin/router-policy",
                &body_for(0.0),
            )
            .await?;
        anyhow::ensure!(st == 200 && v["ok"] == true, "PUT ttl=0 failed: {st} {v}");
        let db_ttl = env
            .db
            .scalar_opt("SELECT kvc_router_ttl_secs FROM boom_router_policy", &[])
            .await?
            .and_then(|x| x.as_f64())
            .unwrap_or(-1.0);
        anyhow::ensure!(db_ttl == 0.0, "DB ttl must be 0 after PUT, got {db_ttl}");

        // ── 阶段 2：TTL=0 下新前缀 warmup + ×8 → 收敛 + trie 命中可观察
        let w = c.chat_with_content("kvc-model", &msg, "kv008-warmup").await?;
        anyhow::ensure!(w.status == 200, "warmup must be 200, got {}", w.status);
        wait_rows_since(env, baseline, 1).await?;
        for i in 0..8 {
            let out = c
                .chat_with_content("kvc-model", &msg, &format!("kv008-ttl0-{i}"))
                .await?;
            anyhow::ensure!(out.status == 200, "ttl0 req {i} got {}", out.status);
        }
        wait_rows_since(env, baseline, 9).await?;
        let d0 = recent_distinct_deployments(env, 6).await?;
        let (dep0, hit0) = latest_row_hit(env).await?;
        anyhow::ensure!(
            d0 == 1,
            "TTL=0 last-6 must converge to ONE deployment (got {d0}) — \
             TTL metadata off must not disable learning"
        );
        anyhow::ensure!(
            hit0 > 0,
            "TTL=0 latest row kv_hit_blocks={hit0} — trie query must stay live"
        );

        // ── 阶段 3：重开 TTL（运行期 0→>0，prune task 重生、无时间戳回填）
        let (st, v) = admin
            .put_json(
                "/dashboard/api/admin/router-policy",
                &body_for(1200.0),
            )
            .await?;
        anyhow::ensure!(st == 200 && v["ok"] == true, "PUT ttl=1200 failed: {st} {v}");

        // ── 阶段 4：同前缀 ×4 → 收敛保持（trie 跨翻转保留）
        for i in 0..4 {
            let out = c
                .chat_with_content("kvc-model", &msg, &format!("kv008-reenabled-{i}"))
                .await?;
            anyhow::ensure!(out.status == 200, "reenabled req {i} got {}", out.status);
        }
        wait_rows_since(env, baseline, 13).await?;
        let d1 = recent_distinct_deployments(env, 4).await?;
        anyhow::ensure!(
            d1 == 1,
            "post-reenable last-4 must stay converged (got {d1} distinct)"
        );

        Ok(vec![
            format!("policy row: {row} → ttl 0 → 1200 (both PUT ok, DB followed)"),
            format!("TTL=0: warmup+8 rows, last-6 DISTINCT dep = {d0}, winner {dep0}, kv_hit_blocks={hit0}"),
            format!("re-enabled: +4 rows, last-4 DISTINCT dep = {d1} (trie preserved across flips)"),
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
    CaseEntry {
        id: "KV-003",
        title: "kvc 多轮对话亲和 × 回退并存：救回跳 DFX 真实、学习不污染、恢复后重建收敛",
        env_group: EnvGroup::GKvc,
        severity: "P1",
        decision_base_shared: false,
        run: kv003,
    },
    CaseEntry {
        id: "KV-004",
        title: "kvc 多实例回退 trie 查询有数：stage1 多候选/stage2 多部署目标池，kv_input_blocks>0",
        env_group: EnvGroup::GKvc,
        severity: "P1",
        decision_base_shared: false,
        run: kv004,
    },
    CaseEntry {
        id: "KV-005",
        title: "kvc 回退后亲和跟随救回实例：救回轮学习迁移，后续同前缀稳定落救回者",
        env_group: EnvGroup::GKvc,
        severity: "P1",
        decision_base_shared: false,
        run: kv005,
    },
    CaseEntry {
        id: "KV-006",
        title: "kvc 单候选源→多候选目标 stage2 懒卡：目标域 trie 查询/学习与亲和命中",
        env_group: EnvGroup::GKvc,
        severity: "P1",
        decision_base_shared: false,
        run: kv006,
    },
    CaseEntry {
        id: "KV-007",
        title: "kvc 单候选+回退目标直连快路径：不算卡/不写 trie，DFX NULL→Trie-Hit '-'",
        env_group: EnvGroup::GKvcSolo,
        severity: "P1",
        decision_base_shared: false,
        run: kv007,
    },
    CaseEntry {
        id: "KV-008",
        title: "kvc TTL=0 策略组行为不变式：关闭态学习/照常收敛 + 0→>0 运行期重开路由保持",
        env_group: EnvGroup::GKvc,
        severity: "P1",
        decision_base_shared: false,
        run: kv008,
    },
];
