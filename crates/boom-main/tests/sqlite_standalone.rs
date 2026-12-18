use std::path::PathBuf;

use boom_audit::{LogsQuery, RequestLog};
use boom_config::Config;
use boom_core::UserTags;
use boom_main::state::AppState;
use boom_routing::DeploymentInput;
use uuid::Uuid;

fn make_temp_sqlite_path(tag: &str) -> (PathBuf, String) {
    let dir = std::env::temp_dir().join(format!("boom_sqlite_test_{tag}_{}", Uuid::new_v4()));
    let file = dir.join("boom.db");
    let url = format!("sqlite://{}", file.display());
    (dir, url)
}

fn minimal_config(database_url: &str) -> Config {
    let yaml = format!(
        r#"
server:
  host: "127.0.0.1"
  port: 0
general_settings:
  master_key: "sk-sqlite-test-master"
  database_url: "{database_url}"
model_list:
  - model_name: "demo-gpt"
    litellm_params:
      model: "openai/gpt-4o-mini"
      api_base: "http://127.0.0.1:9999/v1"
      api_key: "sk-upstream-demo"
plan_settings:
  default_plan: "starter"
  plans:
    starter:
      rpm_limit: 60
      concurrency_limit: 5
"#
    );
    serde_yaml::from_str(&yaml).expect("parse minimal config")
}

#[tokio::test]
async fn sqlite_full_boot_crud_audit_analytics_and_warm_restart() {
    let (dir, db_url) = make_temp_sqlite_path("full");

    // ── Boot #1: cold start (creates parent dir + .db + 17 migrations + YAML seed) ──
    let cfg1 = minimal_config(&db_url);
    let state1 = AppState::from_config(cfg1, None)
        .await
        .expect("cold boot AppState on SQLite");

    let pool = state1.db_pool.as_ref().expect("db_pool present");
    assert_eq!(pool.dialect(), boom_db::Dialect::Sqlite);

    // 1. Seeded deployment & plan should be loaded into memory + DB
    let seeded_rows = boom_routing::DeploymentStore::list_all_db(pool)
        .await
        .expect("list seeded deployments");
    assert_eq!(seeded_rows.len(), 1);
    assert_eq!(seeded_rows[0].model_name, "demo-gpt");

    // 2. Deployment CRUD: create → update → auto_disable → auto_enable → set_enabled → delete
    let created_id = boom_routing::DeploymentStore::create_db(
        pool,
        &DeploymentInput {
            model_name: "sqlite-claude".into(),
            litellm_model: "anthropic/claude-3-5-sonnet".into(),
            api_key: Some("sk-test".into()),
            api_key_env: Some(false),
            api_base: Some("http://127.0.0.1:9998".into()),
            api_version: None,
            aws_region_name: None,
            aws_access_key_id: None,
            aws_secret_access_key: None,
            rpm: Some(100),
            tpm: Some(100_000),
            timeout: 120,
            headers: serde_json::json!({}),
            temperature: Some(0.7),
            max_tokens: Some(4096),
            enabled: true,
            deployment_id: Some("dep-sqlite-1".into()),
            max_inflight_queue_len: None,
            max_context_len: None,
            client_type_header: false,
            serve_not_match: false,
            model_info: Some(serde_json::json!({"cost_template": "default"})),
            max_context_tokens: Some(128_000),
            request_defaults: serde_json::json!({}),
            inflight_scope: None,
        },
    )
    .await
    .expect("create deployment on SQLite");

    let mut tx = pool.begin().await.unwrap();
    let old_name = boom_routing::DeploymentStore::update_db(
        &mut tx,
        created_id,
        &DeploymentInput {
            model_name: "sqlite-claude-v2".into(),
            litellm_model: "anthropic/claude-3-5-sonnet".into(),
            api_key: Some("sk-test-2".into()),
            api_key_env: Some(false),
            api_base: Some("http://127.0.0.1:9998".into()),
            api_version: None,
            aws_region_name: None,
            aws_access_key_id: None,
            aws_secret_access_key: None,
            rpm: Some(200),
            tpm: Some(200_000),
            timeout: 120,
            headers: serde_json::json!({}),
            temperature: Some(0.5),
            max_tokens: Some(4096),
            enabled: true,
            deployment_id: Some("dep-sqlite-1".into()),
            max_inflight_queue_len: None,
            max_context_len: None,
            client_type_header: false,
            serve_not_match: false,
            model_info: Some(serde_json::json!({"cost_template": "default"})),
            max_context_tokens: Some(128_000),
            request_defaults: serde_json::json!({}),
            inflight_scope: None,
        },
    )
    .await
    .expect("update deployment on SQLite");
    tx.commit().await.unwrap();
    assert_eq!(old_name.as_deref(), Some("sqlite-claude"));

    let disabled_model = boom_routing::DeploymentStore::auto_disable_db(pool, "dep-sqlite-1")
        .await
        .expect("auto_disable_db on SQLite");
    assert_eq!(disabled_model.as_deref(), Some("sqlite-claude-v2"));

    let enabled_model = boom_routing::DeploymentStore::auto_enable_db(pool, "dep-sqlite-1")
        .await
        .expect("auto_enable_db on SQLite");
    assert_eq!(enabled_model.as_deref(), Some("sqlite-claude-v2"));

    let toggled = boom_routing::DeploymentStore::set_enabled_db(pool, "dep-sqlite-1", false)
        .await
        .expect("set_enabled_db on SQLite");
    assert_eq!(toggled, vec!["sqlite-claude-v2".to_string()]);

    // 3. Audit LogWriter batch write + reader list_logs (ILIKE) + analytics (percentiles/FLOOR/LEAST)
    let log_writer = state1.log_writer.as_ref().expect("log_writer present");
    for i in 0..5 {
        log_writer.try_enqueue(RequestLog {
            request_id: Some(format!("req-{i}")),
            key_hash: "hash-sqlite-user".into(),
            key_name: Some("sqlite-key".into()),
            key_alias: Some("sqlite-alias".into()),
            team_id: Some("team-1".into()),
            model: "demo-gpt".into(),
            model_name: Some("demo-gpt".into()),
            api_path: "/v1/chat/completions".into(),
            is_stream: i % 2 == 0,
            status_code: if i == 4 { 500 } else { 200 },
            error_type: if i == 4 { Some("upstream_error".into()) } else { None },
            error_message: None,
            input_tokens: Some(100 + i * 20),
            output_tokens: Some(50 + i * 10),
            duration_ms: Some(120 + i * 30),
            ttft_ms: Some(40 + i * 5),
            deployment_id: Some("dep-sqlite-1".into()),
            client_ip: Some("127.0.0.1".into()),
            cached_tokens: Some(25),
            schedule_policy: Some("round_robin".into()),
            kv_hit_blocks: Some(3),
            kv_input_blocks: Some(10),
            trie_blocks: Some(100),
            trie_max_blocks: Some(1000),
            request_tokens: Some(100),
            queue_wait_ms: Some(2),
            user_tags: UserTags::default(),
        });
    }
    log_writer.shutdown_flush().await;

    let logs_page = boom_audit::list_logs(
        pool,
        LogsQuery {
            model: Some("demo".into()),
            page: 1,
            per_page: 20,
            ..Default::default()
        },
    )
    .await
    .expect("list_logs on SQLite");
    assert_eq!(logs_page.total, 5);
    assert_eq!(logs_page.logs.len(), 5);

    let now = chrono::Utc::now();
    let (center, _groups) = boom_audit::analytics::query_anomaly_scan(
        pool,
        now - chrono::Duration::hours(1),
        now + chrono::Duration::hours(1),
        boom_audit::analytics::AnomalyDim::Model,
    )
    .await
    .expect("query_anomaly_scan on SQLite");
    assert!(center.duration_p25.is_some());
    assert!(center.duration_p75.is_some());

    // 4. Retention check on SQLite must cleanly report Unsupported (not error)
    let pstatus = boom_audit::retention::partition_status(pool)
        .await
        .expect("partition_status on SQLite");
    assert!(!pstatus.supported);
    assert!(!pstatus.partitioned);

    // 5. Stressmon sample write & read
    boom_stressmon::write_sample(
        pool,
        &state1.instance_id,
        &boom_core::StressmonSample {
            ts: now.timestamp() - (now.timestamp() % 10),
            cpu_pct: 12.5,
            rss_bytes: 64_000_000,
            worker_queue_depth: 0,
            blocking_tasks_queued: 0,
            inflight: 3,
            fc_queue: 0,
        },
    )
    .await
    .expect("stressmon write_sample on SQLite");

    // 6. Graceful shutdown deregister (mirrors main.rs shutdown sequence)
    let info1 = boom_state::registry::InstanceInfo::current(&state1.instance_id, "127.0.0.1", 0);
    boom_state::registry::deregister(pool, &info1)
        .await
        .expect("deregister instance on SQLite");

    // Close pools from Boot #1
    if let Some(p) = &state1.db_pool {
        p.close().await;
    }
    if let Some(p) = &state1.dashboard_db_pool {
        p.close().await;
    }
    if let Some(p) = &state1.logs_db_pool {
        p.close().await;
    }

    // ── Boot #2: warm restart against the exact same SQLite file ──
    let cfg2 = minimal_config(&db_url);
    let state2 = AppState::from_config(cfg2, None)
        .await
        .expect("warm restart AppState on SQLite");
    let pool2 = state2.db_pool.as_ref().expect("db_pool2 present");

    let persisted = boom_routing::DeploymentStore::list_all_db(pool2)
        .await
        .expect("list persisted deployments after warm restart");
    assert_eq!(persisted.len(), 2, "both seeded + created deployments must survive restart");
    assert!(persisted.iter().any(|r| r.model_name == "sqlite-claude-v2"));

    // Clean up temp directory
    let info2 = boom_state::registry::InstanceInfo::current(&state2.instance_id, "127.0.0.1", 0);
    boom_state::registry::deregister(pool2, &info2)
        .await
        .expect("deregister boot #2 on SQLite");
    if let Some(p) = &state2.db_pool {
        p.close().await;
    }
    if let Some(p) = &state2.dashboard_db_pool {
        p.close().await;
    }
    if let Some(p) = &state2.logs_db_pool {
        p.close().await;
    }
    let _ = std::fs::remove_dir_all(&dir);
}
