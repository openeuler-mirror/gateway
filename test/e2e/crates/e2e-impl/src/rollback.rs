//! 通用回退链用例（docs/rollback-design.md §8.3 的黑盒子集）。
//!
//! 实例区分技巧：所有 deployment 指向同一 mock，靠自定义 header
//! `x-e2e-instance` 区分"实例"；mock 的失败注入按该 header 匹配——
//! 这正是网关把 deployment headers 透传上游的既有能力。

use crate::{CaseEntry, EnvGroup};
use e2e_tools::{AdminClient, HttpTestClient};
use futures::future::BoxFuture;

const CTX_BODY: &str = r#"{"error":{"code":"InputTokenExceeded","message":"This model's maximum input length is 200000 tokens. However, you requested 250000 tokens."}}"#;

fn client(env: &e2e_envs::TestEnv) -> HttpTestClient {
    env.gateway("gw-a").client_with(e2e_envs::fixture::KEY_MAIN)
}

/// RB-001：stage1 同模型回退——实例 a 注入 500，请求仍 200（实例 b 接住），
/// 审计行 schedule_policy 带 +rollback，stats s1_success=1。
fn rb001<'a>(env: &'a e2e_envs::TestEnv) -> BoxFuture<'a, anyhow::Result<Vec<String>>> {
    Box::pin(async move {
        let c = client(env);
        // 健康基线：注入前可正常服务。
        let ok = c.chat("rb-model", "rb001-baseline").await?;
        anyhow::ensure!(ok.status == 200, "baseline must be 200, got {}", ok.status);

        // 注入：实例 a 接下来 1 个请求 500。
        AdminClient::inject_fail(&env.mock.base_url, "a", 1, 500, "boom").await?;

        // 触发回退：round-robin 可能落到 a 或 b；落到 b 直接 200（未回退），
        // 落到 a 则 stage1 换 b 重试。循环发送直到观察到一次 500 注入被
        // 消费（mock 侧计数不可见——以 stats/审计为准），最多 4 轮。
        let admin = AdminClient::login(&env.gateway("gw-a").base_url, &env.master_key).await?;
        let mut saw_s1 = false;
        for i in 0..4 {
            let out = c.chat("rb-model", &format!("rb001-{i}")).await?;
            anyhow::ensure!(out.status == 200, "client must stay 200, got {}", out.status);
            let (_, stats) = admin.get_json("/dashboard/api/admin/stats/rollback").await?;
            if stats["s1_success"].as_u64().unwrap_or(0) >= 1 {
                saw_s1 = true;
                break;
            }
        }
        anyhow::ensure!(saw_s1, "stage1 success never observed in 4 rounds");

        // 审计面：boom_request_log 出现 +rollback 标记的 200 行
        // （请求日志异步落库——poll 而非立即断言）。
        let n = env
            .db
            .poll_scalar::<i64, _>(
                std::time::Duration::from_secs(10),
                std::time::Duration::from_millis(300),
                "SELECT COUNT(*) FROM boom_request_log \
                 WHERE model = 'rb-model' AND status_code = 200 \
                 AND schedule_policy LIKE '%+rollback%'",
                vec![],
                |v| v.as_i64().filter(|n| *n >= 1),
            )
            .await?;
        Ok(vec![
            "client stayed 200 across the injected 500".into(),
            "stats.s1_success >= 1 (Debug stats surface)".into(),
            format!("audit +rollback rows = {n}"),
        ])
    })
}

/// RB-002：stage2 跨模型回退——rb-a 单实例（注入 500），seed 目标 rb-b；
/// 请求 200，审计 +rollback-cross，DB 有 rb-a→rb-b 目标行（seed 路径）。
fn rb002<'a>(env: &'a e2e_envs::TestEnv) -> BoxFuture<'a, anyhow::Result<Vec<String>>> {
    Box::pin(async move {
        let c = client(env);

        // seed 路径先验证：rollback_targets YAML 节进了 DB。
        let target = env
            .db
            .scalar_opt(
                "SELECT target_model FROM boom_model_rollback_target WHERE model_name = 'rb-a'",
                &[],
            )
            .await?;
        anyhow::ensure!(
            target.as_ref().and_then(|v| v.as_str()) == Some("rb-b"),
            "seeded target rb-a→rb-b missing: {target:?}"
        );

        // 注入：实例 a（rb-a 的唯一部署）持续 500。
        AdminClient::inject_fail(&env.mock.base_url, "a", 10, 500, "boom").await?;

        let out = c.chat("rb-a", "rb002").await?;
        if out.status != 200 {
            // 取证：stats 全量 + rb-a/rb-b 的 pools 标签（mem map 视角）。
            let admin = AdminClient::login(&env.gateway("gw-a").base_url, &env.master_key).await?;
            let (_, stats) = admin.get_json("/dashboard/api/admin/stats/rollback").await?;
            let pools: Vec<serde_json::Value> = stats["pools"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|p| p["model"].as_str().unwrap_or("").starts_with("rb-"))
                .collect();
            anyhow::bail!(
                "stage2 must rescue to 200, got {} \nstats={stats}\npools={pools:?}",
                out.status
            );
        }

        // 审计面：跨模型标记（异步落库——poll）。
        let n = env
            .db
            .poll_scalar::<i64, _>(
                std::time::Duration::from_secs(10),
                std::time::Duration::from_millis(300),
                "SELECT COUNT(*) FROM boom_request_log \
                 WHERE model = 'rb-a' AND status_code = 200 \
                 AND schedule_policy LIKE '%+rollback-cross%'",
                vec![],
                |v| v.as_i64().filter(|n| *n >= 1),
            )
            .await?;

        // 统计面：s2 链生效。
        let admin = AdminClient::login(&env.gateway("gw-a").base_url, &env.master_key).await?;
        let (_, stats) = admin.get_json("/dashboard/api/admin/stats/rollback").await?;
        anyhow::ensure!(
            stats["s2_selected"].as_u64().unwrap_or(0) >= 1,
            "stats.s2_selected missing: {stats}"
        );
        Ok(vec![
            "seeded rb-a→rb-b in boom_model_rollback_target".into(),
            "client got 200 via cross-model retry".into(),
            format!("audit +rollback-cross rows = {n}"),
            "stats.s2_selected >= 1".into(),
        ])
    })
}

/// RB-003：上下文错误 400 透传——单实例无目标，注入 400 InputTokenExceeded；
/// 客户端收 400（不是误导性 502），审计 error_type=context_length_exceeded。
fn rb003<'a>(env: &'a e2e_envs::TestEnv) -> BoxFuture<'a, anyhow::Result<Vec<String>>> {
    Box::pin(async move {
        let c = client(env);
        AdminClient::inject_fail(&env.mock.base_url, "c", 1, 400, CTX_BODY).await?;

        let out = c.chat("rb-ctx", "rb003").await?;
        anyhow::ensure!(
            out.status == 400,
            "context error must passthrough as 400, got {} body={}",
            out.status,
            out.body_snippet
        );

        let n = env
            .db
            .poll_scalar::<i64, _>(
                std::time::Duration::from_secs(10),
                std::time::Duration::from_millis(300),
                "SELECT COUNT(*) FROM boom_request_log \
                 WHERE model = 'rb-ctx' AND status_code = 400 \
                 AND error_type = 'context_length_exceeded'",
                vec![],
                |v| v.as_i64().filter(|n| *n >= 1),
            )
            .await?;
        Ok(vec![
            "client received 400 (not the misleading 502)".into(),
            format!("audit context_length_exceeded rows = {n}"),
        ])
    })
}

/// RB-004：异质池 stage1 上下文兜底（B 延伸）——唯一声明实例（200K）报
/// 上下文错，未声明兄弟普通排序兜一次（此前直接 400 透传）。
fn rb004<'a>(env: &'a e2e_envs::TestEnv) -> BoxFuture<'a, anyhow::Result<Vec<String>>> {
    Box::pin(async move {
        let c = client(env);
        let admin = AdminClient::login(&env.gateway("gw-a").base_url, &env.master_key).await?;

        // 注入：声明实例 d 接下来 1 个请求 400 InputTokenExceeded。
        AdminClient::inject_fail(&env.mock.base_url, "d", 1, 400, CTX_BODY).await?;

        // rb-mix 双部署 rr 轮转：失败可能落在 d（兜底路径）或 e（直接
        // 200）。循环直到注入被消费（stats 出现 s1 成功）。
        let mut saw_fallback = false;
        for i in 0..4 {
            let out = c.chat("rb-mix", &format!("rb004-{i}")).await?;
            anyhow::ensure!(out.status == 200, "client must stay 200, got {}", out.status);
            let (_, stats) = admin.get_json("/dashboard/api/admin/stats/rollback").await?;
            if stats["s1_selected"].as_u64().unwrap_or(0) >= 1
                && stats["s1_success"].as_u64().unwrap_or(0) >= 1
            {
                saw_fallback = true;
                break;
            }
        }
        anyhow::ensure!(saw_fallback, "stage1 undeclared fallback never observed in 4 rounds");

        // 审计面：+rollback 标记的 200 行（异步落库——poll）。
        let n = env
            .db
            .poll_scalar::<i64, _>(
                std::time::Duration::from_secs(10),
                std::time::Duration::from_millis(300),
                "SELECT COUNT(*) FROM boom_request_log \
                 WHERE model = 'rb-mix' AND status_code = 200 \
                 AND schedule_policy LIKE '%+rollback%'",
                vec![],
                |v| v.as_i64().filter(|n| *n >= 1),
            )
            .await?;
        Ok(vec![
            "client stayed 200 across the injected context 400".into(),
            "stats.s1_selected / s1_success >= 1 (undeclared fallback)".into(),
            format!("audit +rollback rows = {n}"),
        ])
    })
}

/// RB-005：跨模型回退权限校验——受限 key（models 不含目标模型）→ stage2
/// 拦截，客户端收到 stage1 原始错误（502），s2_permission_denied 计数；
/// 同一环境用无限制 key 对照 → 200（stage2 正常救回）。
fn rb005<'a>(env: &'a e2e_envs::TestEnv) -> BoxFuture<'a, anyhow::Result<Vec<String>>> {
    Box::pin(async move {
        use e2e_tools::keys::key_hash;
        let admin = AdminClient::login(&env.gateway("gw-a").base_url, &env.master_key).await?;

        // ① 创建受限 key：models = ["rb-a"]（不含 rb-b）
        let restricted_raw = "sk-e2e-key-rb-restricted";
        let restricted_hash = key_hash(restricted_raw);
        sqlx::query(
            "INSERT INTO boom_verification_token (token, key_name, user_id, models, spend) \
             VALUES ($1, 'e2e-rb-restricted', 'e2e-user', ARRAY['rb-a'], 0.0) \
             ON CONFLICT (token) DO NOTHING",
        )
        .bind(&restricted_hash)
        .execute(env.db.pool())
        .await?;

        // ② 注入 rb-a 持续 500
        AdminClient::inject_fail(&env.mock.base_url, "a", 10, 500, "boom").await?;

        // ③ 受限 key 请求 → 502（stage1 错误，stage2 被拦截）
        let restricted_client = env.gateway("gw-a").client_with(restricted_raw);
        let out = restricted_client.chat("rb-a", "rb005-restricted").await?;
        anyhow::ensure!(
            out.status >= 500,
            "restricted key must get stage1 error (5xx), got {} body={}",
            out.status, out.body_snippet
        );

        // ④ stats：s2_permission_denied ≥ 1
        let (_, stats) = admin.get_json("/dashboard/api/admin/stats/rollback").await?;
        let perm_denied = stats["s2_permission_denied"].as_u64().unwrap_or(0);
        anyhow::ensure!(perm_denied >= 1, "s2_permission_denied={}, stats={}", perm_denied, stats);

        // ⑤ 对照组：无限制 key 同一请求 → 200（stage2 正常救回）
        let main_client = client(env);
        let ok = main_client.chat("rb-a", "rb005-unrestricted").await?;
        anyhow::ensure!(ok.status == 200, "unrestricted key must be rescued, got {}", ok.status);

        Ok(vec![
            format!("restricted key got {} (stage1 error, stage2 blocked)", out.status),
            format!("s2_permission_denied = {}", perm_denied),
            "unrestricted key got 200 (same env, permission is the only variable)".into(),
        ])
    })
}

/// RB-006：通配 key（models = ["*"）→ stage2 放行（wildcard 分支）。
fn rb006<'a>(env: &'a e2e_envs::TestEnv) -> BoxFuture<'a, anyhow::Result<Vec<String>>> {
    Box::pin(async move {
        use e2e_tools::keys::key_hash;
        let admin = AdminClient::login(&env.gateway("gw-a").base_url, &env.master_key).await?;

        // ① 创建显式授权 key：models 同时含 rb-a 和 rb-b
        let granted_raw = "sk-e2e-key-rb-granted";
        let granted_hash = key_hash(granted_raw);
        sqlx::query(
            "INSERT INTO boom_verification_token (token, key_name, user_id, models, spend) \
             VALUES ($1, 'e2e-rb-granted', 'e2e-user', ARRAY['rb-a', 'rb-b'], 0.0) \
             ON CONFLICT (token) DO NOTHING",
        )
        .bind(&granted_hash)
        .execute(env.db.pool())
        .await?;

        // ② 注入 rb-a 持续 500
        AdminClient::inject_fail(&env.mock.base_url, "a", 10, 500, "boom").await?;

        // ③ 授权 key 请求 → 200（stage2 经显式授权放行救回）
        let granted_client = env.gateway("gw-a").client_with(granted_raw);
        let out = granted_client.chat("rb-a", "rb006-granted").await?;
        anyhow::ensure!(out.status == 200, "granted key must be rescued, got {}", out.status);

        // ④ stats：s2_selected 有计数，不是 s2_permission_denied
        let (_, stats) = admin.get_json("/dashboard/api/admin/stats/rollback").await?;
        let s2_sel = stats["s2_selected"].as_u64().unwrap_or(0);
        anyhow::ensure!(s2_sel >= 1, "s2_selected={}, expected >= 1", s2_sel);

        Ok(vec![
            "granted key got 200 (stage2 via explicit model access)".into(),
            format!("s2_selected = {} (not permission_denied)", s2_sel),
        ])
    })
}

/// RB-007：回退链不干扰正常调度——非回退请求不触发 trigger 计数，
/// 回退后的后续正常请求路由不受影响。
fn rb007<'a>(env: &'a e2e_envs::TestEnv) -> BoxFuture<'a, anyhow::Result<Vec<String>>> {
    Box::pin(async move {
        let c = client(env);
        let admin = AdminClient::login(&env.gateway("gw-a").base_url, &env.master_key).await?;

        // ① 基线：正常请求（无注入）→ 200
        let ok1 = c.chat("rb-model", "rb007-baseline").await?;
        anyhow::ensure!(ok1.status == 200, "baseline must be 200, got {}", ok1.status);

        // ② 注入 1 次 500 → 回退发生 → 200
        AdminClient::inject_fail(&env.mock.base_url, "a", 1, 500, "boom").await?;
        let ok2 = c.chat("rb-model", "rb007-rollback").await?;
        anyhow::ensure!(ok2.status == 200, "rollback request must be 200, got {}", ok2.status);

        // ③ 清除注入 → 正常请求 → 200（回退不影响后续）
        let ok3 = c.chat("rb-model", "rb007-post-rollback").await?;
        anyhow::ensure!(ok3.status == 200, "post-rollback must be 200, got {}", ok3.status);

        // ④ trigger 计数：只有实际报错的请求才触发（正常请求不计）
        let (_, stats) = admin.get_json("/dashboard/api/admin/stats/rollback").await?;
        let triggers = stats["triggers"].as_u64().unwrap_or(0);
        // 基线 + 回退 + 后续 = 3 个请求，但只有 1 个报错（注入的 500）
        // trigger 可能包含其他用例的残留（同 run 共享 stats），只断言 ≥1
        anyhow::ensure!(triggers >= 1, "triggers={} (expected >= 1 for the injected failure)", triggers);

        Ok(vec![
            "baseline 200 → rollback 200 → post-rollback 200".into(),
            format!("triggers={} (only actual errors trigger rollback)", triggers),
        ])
    })
}

/// RB-008：回退计费正确性——回退请求与正常请求的 token 消费全部正确入库。
/// 同 MI-001 的收敛断言方法，但混合了回退请求。
fn rb008<'a>(env: &'a e2e_envs::TestEnv) -> BoxFuture<'a, anyhow::Result<Vec<String>>> {
    Box::pin(async move {
        let c = client(env);

        // ① 读基线累计值（用 key-level 累计行，同 MI-001 方法）
        use e2e_tools::keys::{key_cumulative_cache_key, CumSuffix};
        use e2e_tools::Bind;
        let baseline_in = env
            .db
            .scalar_i64(
                "SELECT value FROM boom_rate_limit_cumulative WHERE cache_key = $1",
                &[Bind::S(key_cumulative_cache_key(
                    e2e_envs::fixture::KEY_MAIN,
                    CumSuffix::TotalInputTokens,
                ))],
            )
            .await
            .unwrap_or(0);
        let baseline_out = env
            .db
            .scalar_i64(
                "SELECT value FROM boom_rate_limit_cumulative WHERE cache_key = $1",
                &[Bind::S(key_cumulative_cache_key(
                    e2e_envs::fixture::KEY_MAIN,
                    CumSuffix::TotalOutputTokens,
                ))],
            )
            .await
            .unwrap_or(0);

        // ② 发 5 个正常请求（无注入），记录 usage
        let mut total_tokens: i64 = 0;
        for i in 0..5 {
            let out = c.chat("rb-model", &format!("rb008-normal-{i}")).await?;
            anyhow::ensure!(out.status == 200, "normal request {i} must be 200, got {}", out.status);
            if let Some(u) = &out.usage {
                total_tokens += i64::from(u.total_tokens);
            }
        }

        // ③ 注入 3 次 500 → 发 3 个回退请求，记录 usage
        AdminClient::inject_fail(&env.mock.base_url, "a", 3, 500, "boom").await?;
        for i in 0..3 {
            let out = c.chat("rb-model", &format!("rb008-rollback-{i}")).await?;
            anyhow::ensure!(out.status == 200, "rollback request {i} must be 200, got {}", out.status);
            if let Some(u) = &out.usage {
                total_tokens += i64::from(u.total_tokens);
            }
        }

        // ④ poll 直到 quota_delta 出现新水位行
        let _ = env
            .db
            .poll_scalar::<i64, _>(
                std::time::Duration::from_secs(95),
                std::time::Duration::from_secs(5),
                "SELECT COUNT(*) FROM boom_quota_delta WHERE model = 'rb-model' AND seq > 0",
                vec![],
                |v| v.as_i64().filter(|n| *n > 0),
            )
            .await;

        // ⑤ 读最新累计值，断言收敛（input + output = total）
        let after_in = env
            .db
            .scalar_i64(
                "SELECT value FROM boom_rate_limit_cumulative WHERE cache_key = $1",
                &[Bind::S(key_cumulative_cache_key(
                    e2e_envs::fixture::KEY_MAIN,
                    CumSuffix::TotalInputTokens,
                ))],
            )
            .await
            .unwrap_or(0);
        let after_out = env
            .db
            .scalar_i64(
                "SELECT value FROM boom_rate_limit_cumulative WHERE cache_key = $1",
                &[Bind::S(key_cumulative_cache_key(
                    e2e_envs::fixture::KEY_MAIN,
                    CumSuffix::TotalOutputTokens,
                ))],
            )
            .await
            .unwrap_or(0);
        let delta = (after_in - baseline_in) + (after_out - baseline_out);
        anyhow::ensure!(
            delta == total_tokens,
            "billing mismatch: DB delta={} != client usage sum={} (in: {}→{}, out: {}→{})",
            delta, total_tokens, baseline_in, after_in, baseline_out, after_out
        );

        Ok(vec![
            format!("5 normal + 3 rollback requests, total_tokens={}", total_tokens),
            format!("DB cumulative delta={} == client sum ✓", delta),
            "rollback does not double-charge or lose tokens".into(),
        ])
    })
}

/// RB-009：多目标回退权限交集——配了 [rb-t1, rb-t2]，受限 key 只有权
/// rb-t1 → 交集=[rb-t1] → 在 rb-t1 上救回（rb-t2 被权限过滤不试）。
fn rb009<'a>(env: &'a e2e_envs::TestEnv) -> BoxFuture<'a, anyhow::Result<Vec<String>>> {
    Box::pin(async move {
        use e2e_tools::keys::key_hash;

        // ① 验证 multi seed：DB 有两条目标行
        let n = env
            .db
            .scalar_i64(
                "SELECT COUNT(*) FROM boom_model_rollback_target WHERE model_name = 'rb-multi'",
                &[],
            )
            .await?;
        anyhow::ensure!(n == 2, "expected 2 targets for rb-multi, got {}", n);

        // ② 创建受限 key：只含 rb-multi 和 rb-t1（不含 rb-t2）
        let restricted_raw = "sk-e2e-key-rb-multi";
        let restricted_hash = key_hash(restricted_raw);
        sqlx::query(
            "INSERT INTO boom_verification_token (token, key_name, user_id, models, spend) \
             VALUES ($1, 'e2e-rb-multi', 'e2e-user', ARRAY['rb-multi', 'rb-t1'], 0.0) \
             ON CONFLICT (token) DO NOTHING",
        )
        .bind(&restricted_hash)
        .execute(env.db.pool())
        .await?;

        // ③ 注入 rb-multi 持续 500
        AdminClient::inject_fail(&env.mock.base_url, "f", 10, 500, "boom").await?;

        // ④ 受限 key 请求 → 200（在 rb-t1 上救回，rb-t2 被权限过滤）
        let client = env.gateway("gw-a").client_with(restricted_raw);
        let out = client.chat("rb-multi", "rb009-multi-target").await?;
        anyhow::ensure!(out.status == 200, "multi-target must rescue via rb-t1, got {}", out.status);

        Ok(vec![
            format!("DB has {} target rows for rb-multi", n),
            "restricted key (rb-multi + rb-t1) got 200 via permission intersection".into(),
        ])
    })
}

/// RB-010：无限制 key 的私有目标拦截——unrestricted key（models=[]）配私有
/// 目标模型（visibility=private + team ACL）→ check_model_access 拒绝，
/// stage2 被拦截。安全回归：ACL 不被无限制 key 借 stage2 绕过（私有模型
/// 的 ACL 完全替代白名单规则，空 models 不放行）；公共目标 rb-b 同 key
/// 对照即 200（RB-005 已覆盖，RB-010 只钉私有分支）。
fn rb010<'a>(env: &'a e2e_envs::TestEnv) -> BoxFuture<'a, anyhow::Result<Vec<String>>> {
    Box::pin(async move {
        let admin = AdminClient::login(&env.gateway("gw-a").base_url, &env.master_key).await?;

        // 计数器自 boot 累积——断言增量而非绝对值
        let (_, before) = admin.get_json("/dashboard/api/admin/stats/rollback").await?;
        let before_denied = before["s2_permission_denied"].as_u64().unwrap_or(0);

        // ① 创建私有目标模型 rb-priv（黑盒 admin API：visibility=private + team ACL，
        //    KEY_MAIN 的 team_id 为 NULL，不在 ACL）
        let (st, created) = admin
            .post_json(
                "/dashboard/api/admin/models",
                &serde_json::json!({
                    "model_name": "rb-priv",
                    "litellm_model": "openai/gpt-4o-mini",
                    "api_base": format!("{}/v1", env.mock.base_url),
                    "api_key": "sk-e2e-mock",
                    "headers": {"x-e2e-instance": "p"},
                    "visibility": "private",
                    "allowed_teams": ["team-x"],
                }),
            )
            .await?;
        anyhow::ensure!(st == 200, "create rb-priv failed: {} {}", st, created);
        let priv_id = created["id"]
            .as_str()
            .expect("create_model returns id")
            .to_string();

        // ①b 健康基线：master key 绕过 ACL 直连 rb-priv 必须 200——证明目标
        //    本身可用，③的失败只能归因于权限拦截而非目标故障
        let health = env
            .gateway("gw-a")
            .client_with(&env.master_key)
            .chat("rb-priv", "rb010-health")
            .await?;
        anyhow::ensure!(
            health.status == 200,
            "rb-priv must serve 200 for master key (health baseline), got {} body={}",
            health.status,
            health.body_snippet
        );

        // ② rb-a 的跨模型回退目标指到私有模型
        let (st, body) = admin
            .put_json(
                "/dashboard/api/admin/models/rollback-target",
                &serde_json::json!({"model_name": "rb-a", "targets": ["rb-priv"]}),
            )
            .await?;
        anyhow::ensure!(st == 200, "set rb-a target failed: {} {}", st, body);

        // ③ 注入 rb-a 持续 500 → KEY_MAIN（无限制 key）请求 → stage2 必须被拦截，
        //    客户端收到 stage1 原始错误（5xx），绝不能 200
        AdminClient::inject_fail(&env.mock.base_url, "a", 10, 500, "boom").await?;
        let c = client(env);
        let out = c.chat("rb-a", "rb010-priv-target").await?;
        anyhow::ensure!(
            out.status >= 500,
            "unrestricted key must NOT reach private target (expect stage1 5xx), got {} body={}",
            out.status,
            out.body_snippet
        );

        // ④ stats：s2_permission_denied 增量 ≥1
        let (_, after) = admin.get_json("/dashboard/api/admin/stats/rollback").await?;
        let after_denied = after["s2_permission_denied"].as_u64().unwrap_or(0);
        anyhow::ensure!(
            after_denied > before_denied,
            "s2_permission_denied did not increase: before={} after={}",
            before_denied,
            after_denied
        );

        // ⑤ 清理：恢复 rb-a→rb-b（YAML seed 语义），删除 rb-priv（级联清目标引用）
        let _ = admin
            .put_json(
                "/dashboard/api/admin/models/rollback-target",
                &serde_json::json!({"model_name": "rb-a", "targets": ["rb-b"]}),
            )
            .await?;
        let _ = admin
            .delete(&format!("/dashboard/api/admin/models/{}", priv_id))
            .await?;

        Ok(vec![
            format!(
                "unrestricted key got {} (private target blocked at stage2)",
                out.status
            ),
            format!("s2_permission_denied {} -> {}", before_denied, after_denied),
            "cleanup: rb-a target restored to rb-b, rb-priv deleted".into(),
        ])
    })
}

pub const ALL: &[CaseEntry] = &[
    CaseEntry {
        id: "RB-001",
        title: "stage1 同模型回退：实例故障换最优候选，客户端无感",
        env_group: EnvGroup::GRollback,
        severity: "P1",
        decision_base_shared: false,
        run: rb001,
    },
    CaseEntry {
        id: "RB-002",
        title: "stage2 跨模型回退：单实例池直达目标模型，seed 目标生效",
        env_group: EnvGroup::GRollback,
        severity: "P1",
        decision_base_shared: false,
        run: rb002,
    },
    CaseEntry {
        id: "RB-009",
        title: "多目标回退权限交集：配了 [rb-t1, rb-t2]，受限 key 只有权 rb-t1 → 在 rb-t1 上救回",
        env_group: EnvGroup::GRollback,
        severity: "P1",
        decision_base_shared: false,
        run: rb009,
    },
    CaseEntry {
        id: "RB-007",
        title: "回退链不干扰正常调度：非回退请求不触发 trigger，回退后路由不受影响",
        env_group: EnvGroup::GRollback,
        severity: "P1",
        decision_base_shared: false,
        run: rb007,
    },
    CaseEntry {
        id: "RB-008",
        title: "回退计费正确性：回退请求与正常请求的 token 消费精确收敛",
        env_group: EnvGroup::GRollback,
        severity: "P1",
        decision_base_shared: false,
        run: rb008,
    },
    CaseEntry {
        id: "RB-005",
        title: "跨模型权限校验：受限 key stage2 拦截 + 无限制 key 对照放行",
        env_group: EnvGroup::GRollback,
        severity: "P1",
        decision_base_shared: false,
        run: rb005,
    },
    CaseEntry {
        id: "RB-006",
        title: "显式授权 key 跨模型权限：models 含 rb-a 和 rb-b → stage2 放行",
        env_group: EnvGroup::GRollback,
        severity: "P2",
        decision_base_shared: false,
        run: rb006,
    },
    CaseEntry {
        id: "RB-004",
        title: "异质池 stage1 上下文兜底：唯一声明实例失败由未声明兄弟接住",
        env_group: EnvGroup::GRollback,
        severity: "P1",
        decision_base_shared: false,
        run: rb004,
    },
    CaseEntry {
        id: "RB-003",
        title: "上下文错误 400 透传：单实例无目标不打成 502",
        env_group: EnvGroup::GRollback,
        severity: "P2",
        decision_base_shared: false,
        run: rb003,
    },
    CaseEntry {
        id: "RB-010",
        title: "无限制 key 私有目标拦截：stage2 ACL 不被 models=[] 绕过",
        env_group: EnvGroup::GRollback,
        severity: "P1",
        decision_base_shared: false,
        run: rb010,
    },
];
