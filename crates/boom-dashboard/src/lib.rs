pub mod auth;
pub mod config_kv;
pub mod handlers_admin;
pub mod handlers_static;
pub mod handlers_user;
pub mod migrations;
pub mod state;
pub mod stats_timeseries;

use axum::routing::{delete, get, post, put};
use axum::Router;
use std::sync::Arc;

pub use state::DashboardState;

/// Build the dashboard router.
///
/// Returns `Router<S>` — state is injected via `Extension<Arc<DashboardState>>`,
/// so S can be any state type (including the gateway's AppState).
/// No handlers extract `State<S>`, so this works with any S.
pub fn build_router<S: Clone + Send + Sync + 'static>(state: DashboardState) -> Router<S> {
    let state_arc = Arc::new(state);

    let main_router: Router<S> = Router::new()
        // Root redirect → /dashboard
        .route("/", get(handlers_static::redirect_root))
        // Static files (SPA).
        .route("/dashboard", get(handlers_static::index))
        .route("/dashboard/", get(handlers_static::index))
        .route("/dashboard/style.css", get(handlers_static::style_css))
        .route("/dashboard/app.js", get(handlers_static::app_js))
        .route("/dashboard/i18n.js", get(handlers_static::i18n_js))
        // Vendor logos (GLM/MiniMax/Qwen) — replace the placeholder SVGs
        // at frontend/assets/vendor-*.svg to swap in real logos.
        .route(
            "/dashboard/assets/vendor/{name}",
            get(handlers_static::vendor_logo),
        )
        // Login hero illustration (split-layout left column).
        .route(
            "/dashboard/assets/login.png",
            get(handlers_static::login_image),
        )
        // Auth endpoints.
        .route("/dashboard/api/auth/login", post(auth::login))
        .route("/dashboard/api/auth/logout", post(auth::logout))
        .route("/dashboard/api/auth/me", get(auth::me))
        // User endpoints.
        .route("/dashboard/api/user/plan", get(handlers_user::get_plan))
        .route("/dashboard/api/user/usage", get(handlers_user::get_usage))
        .route(
            "/dashboard/api/user/key-info",
            get(handlers_user::get_key_info),
        )
        .route(
            "/dashboard/api/user/logs",
            get(handlers_user::get_user_logs),
        )
        .route(
            "/dashboard/api/user/request-status",
            get(handlers_user::get_request_status),
        )
        // Admin — Plan management.
        .route(
            "/dashboard/api/admin/plans",
            get(handlers_admin::list_plans).put(handlers_admin::upsert_plan),
        )
        .route(
            "/dashboard/api/admin/plans/{name}",
            delete(handlers_admin::delete_plan),
        )
        .route(
            "/dashboard/api/admin/plans/default",
            put(handlers_admin::set_default_plan),
        )
        // Admin — Key management.
        .route(
            "/dashboard/api/admin/keys",
            get(handlers_admin::list_keys).post(handlers_admin::create_key),
        )
        // Admin — Instance roster (topbar identity strip).
        .route(
            "/dashboard/api/admin/instances",
            get(handlers_admin::list_instances),
        )
        .route(
            "/dashboard/api/admin/keys/batch",
            post(handlers_admin::batch_create_keys),
        )
        .route(
            "/dashboard/api/admin/keys/import",
            post(handlers_admin::import_keys),
        )
        .route(
            "/dashboard/api/admin/keys/{token_hash}",
            put(handlers_admin::update_key).delete(handlers_admin::delete_key),
        )
        .route(
            "/dashboard/api/admin/keys/{token_hash}/block",
            post(handlers_admin::block_key),
        )
        .route(
            "/dashboard/api/admin/keys/{token_hash}/unblock",
            post(handlers_admin::unblock_key),
        )
        // Admin — Assignment management.
        .route(
            "/dashboard/api/admin/assignments",
            get(handlers_admin::list_assignments).post(handlers_admin::assign_key),
        )
        .route(
            "/dashboard/api/admin/assignments/{key_hash}",
            delete(handlers_admin::unassign_key),
        )
        // Admin — Usage query.
        .route(
            "/dashboard/api/admin/usage/{key_hash}",
            get(handlers_admin::get_key_usage),
        )
        // Admin — Model deployment CRUD (new).
        .route(
            "/dashboard/api/admin/models",
            get(handlers_admin::list_models).post(handlers_admin::create_model),
        )
        .route(
            "/dashboard/api/admin/models/{id}",
            put(handlers_admin::update_model).delete(handlers_admin::delete_model),
        )
        .route(
            "/dashboard/api/admin/models/import-from-yaml",
            post(handlers_admin::import_models_from_yaml),
        )
        .route(
            "/dashboard/api/admin/models/batch-commit",
            post(handlers_admin::batch_commit_models),
        )
        // Admin — Model alias CRUD (new).
        .route(
            "/dashboard/api/admin/aliases",
            get(handlers_admin::list_aliases).post(handlers_admin::create_alias),
        )
        .route(
            "/dashboard/api/admin/aliases/{alias_name}",
            put(handlers_admin::update_alias).delete(handlers_admin::delete_alias),
        )
        // Admin — Cost template CRUD (DB-authoritative).
        .route(
            "/dashboard/api/admin/cost-templates",
            get(handlers_admin::list_cost_templates).post(handlers_admin::upsert_cost_template),
        )
        .route(
            "/dashboard/api/admin/cost-templates/{name}",
            delete(handlers_admin::delete_cost_template),
        )
        // Admin — Client blocklist rule CRUD.
        .route(
            "/dashboard/api/admin/client-block-rules",
            get(handlers_admin::list_client_block_rules).post(handlers_admin::create_client_block_rule),
        )
        .route(
            "/dashboard/api/admin/client-block-rules/{rule_name}",
            put(handlers_admin::update_client_block_rule).delete(handlers_admin::delete_client_block_rule),
        )
        .route(
            "/dashboard/api/admin/blocklist/enabled",
            put(handlers_admin::set_blocklist_enabled),
        )
        // Admin — User tag attribution headers (DB-authoritative list).
        .route(
            "/dashboard/api/admin/user-tag-headers",
            put(handlers_admin::set_user_tag_headers),
        )
        // Admin — Request Logs.
        .route(
            "/dashboard/api/admin/logs",
            get(handlers_admin::list_logs),
        )
        // Admin — In-Flight Request Stats (real-time, includes flow control).
        .route(
            "/dashboard/api/admin/stats/inflight",
            get(handlers_admin::get_inflight_stats),
        )
        // Admin — Daily Business Volume (analytics board overview; lazy TTL
        // snapshot cache, ?force=1 triggers an extra refresh).
        .route(
            "/dashboard/api/admin/stats/daily",
            get(handlers_admin::get_daily_stats),
        )
        // Admin — Analytics model drill-down (single model, lazy TTL cache
        // keyed "{model}|{range}").
        .route(
            "/dashboard/api/admin/stats/model/{model}",
            get(handlers_admin::get_model_detail),
        )
        // Admin — Analytics consumption overview (lazy TTL cache keyed
        // "{range}") and single-key drill-down (direct, uncached).
        .route(
            "/dashboard/api/admin/stats/consumption",
            get(handlers_admin::get_consumption_stats),
        )
        .route(
            "/dashboard/api/admin/stats/consumption/key/{key_hash}",
            get(handlers_admin::get_consumption_key_detail),
        )
        // Admin — Analytics schedule & cache history (lazy TTL cache keyed
        // "{range}").
        .route(
            "/dashboard/api/admin/stats/schedule",
            get(handlers_admin::get_schedule_stats),
        )
        // Admin — Per-Instance usage breakdown (stable instance ids,
        // lazy TTL snapshots like the schedule report).
        .route(
            "/dashboard/api/admin/stats/instances",
            get(handlers_admin::get_instance_stats),
        )
        // Admin — System Pressure history (10s points × 24h, all instances
        // from boom_stress_sample; `since` param for incremental polls).
        .route(
            "/dashboard/api/admin/stress/history",
            get(handlers_admin::get_stress_history),
        )
        // Admin — Deployment 24h Summary (on-demand, off auto-refresh).
        .route(
            "/dashboard/api/admin/stats/deployments/summary",
            get(handlers_admin::get_deployment_summary_24h),
        )
        // Admin — Rebalance Move Stats (per deployment, in/out counts, lifetime).
        .route(
            "/dashboard/api/admin/stats/rebalance-moves",
            get(handlers_admin::get_rebalance_moves),
        )
        // Admin — KVC Scheduler Stats (global counters, process lifetime).
        .route(
            "/dashboard/api/admin/stats/rollback",
            get(handlers_admin::get_rollback_stats),
        )
        .route(
            "/dashboard/api/admin/stats/rollback/self-test",
            post(handlers_admin::rollback_self_test),
        )
        .route(
            "/dashboard/api/admin/stats/kvc-scheduler",
            get(handlers_admin::get_kvc_scheduler_stats),
        )
        // Admin — KVC Hit Calibration (predicted trie hit vs actual cached_tokens).
        .route(
            "/dashboard/api/admin/stats/kvc-calibration",
            get(handlers_admin::get_kvc_calibration),
        )
        // Admin — Audit Log Drop Counter (channel full / batch failures).
        .route(
            "/dashboard/api/admin/stats/audit-log",
            get(handlers_admin::get_audit_log_stats),
        )
        // Admin — Request Rate Stats per deployment (last 60 minutes).
        .route(
            "/dashboard/api/admin/stats/request_rate",
            get(handlers_admin::get_request_rate_stats),
        )
        // Admin — Agent Stats (client-type breakdown, last 60 minutes).
        .route(
            "/dashboard/api/admin/stats/agents",
            get(handlers_admin::get_agent_stats),
        )
        // Admin — Anomaly Detection (IQR-based outlier scan per dim; manual refresh).
        .route(
            "/dashboard/api/admin/debug/anomalies",
            get(handlers_admin::get_anomalies),
        )
        // Admin — Rate Limit Window Reset.
        .route(
            "/dashboard/api/admin/limits/reset/{key_hash}",
            post(handlers_admin::reset_limits_for_key),
        )
        .route(
            "/dashboard/api/admin/limits/reset",
            post(handlers_admin::reset_limits_all),
        )
        .route(
            "/dashboard/api/admin/limits/limited",
            get(handlers_admin::get_limited_keys),
        )
        .route(
            "/dashboard/api/admin/limits/reset-limited",
            post(handlers_admin::reset_limited_keys),
        )
        // Admin — Teams (POST only; listing is via quota_overview).
        .route(
            "/dashboard/api/admin/teams",
            post(handlers_admin::create_team),
        )
        .route(
            "/dashboard/api/admin/teams/{team_id}",
            put(handlers_admin::update_team).delete(handlers_admin::delete_team),
        )
        // Admin — Team plan assignments (explicit per-team plan).
        .route(
            "/dashboard/api/admin/team-assignments",
            post(handlers_admin::assign_team_plan),
        )
        .route(
            "/dashboard/api/admin/team-assignments/{team_id}",
            delete(handlers_admin::unassign_team_plan),
        )
        // Admin — Quota management (team-organized).
        .route(
            "/dashboard/api/admin/quota/overview",
            get(handlers_admin::quota_overview),
        )
        .route(
            "/dashboard/api/admin/quota/team/{team_id}",
            get(handlers_admin::quota_team_keys),
        )
        .route(
            "/dashboard/api/admin/quota/unassigned",
            get(handlers_admin::quota_unassigned_keys),
        )
        .route(
            "/dashboard/api/admin/quota/key/{key_hash}/windows",
            get(handlers_admin::quota_key_windows),
        )
        .route(
            "/dashboard/api/admin/quota/reset/key/{key_hash}",
            post(handlers_admin::quota_reset_key),
        )
        .route(
            "/dashboard/api/admin/quota/reset/team/{team_id}",
            post(handlers_admin::quota_reset_team),
        )
        .route(
            "/dashboard/api/admin/quota/reset/key/{key_hash}/cumulative",
            post(handlers_admin::quota_reset_key_cumulative),
        )
        .route(
            "/dashboard/api/admin/quota/reset/key/{key_hash}/windows",
            post(handlers_admin::quota_reset_key_windows),
        )
        .route(
            "/dashboard/api/admin/quota/reset/team/{team_id}/cumulative",
            post(handlers_admin::quota_reset_team_cumulative),
        )
        .route(
            "/dashboard/api/admin/quota/reset/team/{team_id}/windows",
            post(handlers_admin::quota_reset_team_windows),
        )
        // Admin — Debug error recording (conditional on `debug-tools` feature).
        // Routes are merged via `debug_router()` below — only compiled in when
        // the feature is on.
        // Admin — Prompt log controls.
        .route(
            "/dashboard/api/admin/prompt-log/status",
            get(handlers_admin::get_prompt_log_status),
        )
        .route(
            "/dashboard/api/admin/prompt-log/toggle",
            post(handlers_admin::toggle_prompt_log),
        )
        .route(
            "/dashboard/api/admin/prompt-log/team",
            post(handlers_admin::toggle_team_prompt_log),
        )
        .route(
            "/dashboard/api/admin/prompt-log/key",
            post(handlers_admin::toggle_key_prompt_log),
        )
        .route(
            "/dashboard/api/admin/prompt-log/entry/{request_id}",
            get(handlers_admin::get_prompt_log_entry),
        )
        .route(
            "/dashboard/api/admin/prompt-log/retention",
            put(handlers_admin::set_prompt_log_retention),
        )
        .route(
            "/dashboard/api/admin/request-log/retention",
            get(handlers_admin::get_request_log_retention)
                .put(handlers_admin::set_request_log_retention),
        )
        .route(
            "/dashboard/api/admin/prompt-log/otlp-ping",
            post(handlers_admin::ping_otlp_endpoint),
        )
        .route(
            "/dashboard/api/admin/prompt-log/otlp-status",
            get(handlers_admin::otlp_status),
        )
        .route(
            "/dashboard/api/admin/prompt-log/otlp-probe",
            post(handlers_admin::probe_otlp),
        )
        // Admin — OTel Traces (active span table + slow ring + exporter).
        // Read-only through `Arc<dyn TraceApi>` (boom-core trait) — no
        // dependency on boom-trace from this crate.
        .route(
            "/dashboard/api/admin/trace/snapshot",
            get(handlers_admin::trace_snapshot),
        )
        .route(
            "/dashboard/api/admin/alerts",
            get(handlers_admin::alerts_snapshot),
        )
        .route(
            "/dashboard/api/admin/trace/otlp-status",
            get(handlers_admin::trace_otlp_status),
        )
        .route(
            "/dashboard/api/admin/trace/otlp-probe",
            post(handlers_admin::trace_otlp_probe),
        )
        .route(
            "/dashboard/api/admin/trace/otlp-ping",
            post(handlers_admin::ping_trace_otlp_endpoint),
        )
        // Admin — Trace metrics switch (DB-backed via boom_config KV).
        .route(
            "/dashboard/api/admin/trace/metrics-enabled",
            get(handlers_admin::get_trace_metrics_enabled)
                .put(handlers_admin::set_trace_metrics_enabled),
        )
        // Admin — Quota decision base (shared vs local enforcement view).
        .route(
            "/dashboard/api/admin/decision-base",
            get(handlers_admin::get_decision_base).put(handlers_admin::set_decision_base),
        )
        // Admin — Rate-limit fallback for plan-less keys (DB-backed via
        // boom_config KV; values projected into GET /admin/config).
        .route(
            "/dashboard/api/admin/rate-limit-fallback",
            put(handlers_admin::set_rate_limit_fallback),
        )
        // Admin — Model-level cross-model rollback target (single value per
        // model, boom_model_rollback_target PK; validated + written by
        // boom-main through the AdminCommand channel — needs the live store).
        .route(
            "/dashboard/api/admin/models/rollback-target",
            put(handlers_admin::set_model_rollback_target),
        )
        // Admin — Model-level config (visibility ACL / quota ratio / cost
        // template binding, boom_model_config; validated + written by
        // boom-main through the AdminCommand channel).
        .route(
            "/dashboard/api/admin/model-config",
            put(handlers_admin::set_model_config),
        )
        // Admin — Cluster scheduling policy group (DB-backed via the
        // boom_router_policy single row; applied by boom-main through the
        // AdminCommand channel — policy/trie rebuild lives there).
        .route(
            "/dashboard/api/admin/router-policy",
            put(handlers_admin::set_router_policy),
        )
        // Admin — Cluster router behavior trio (boom_config KV
        // router_behavior; boom-main writes + bumps + swaps the inner
        // config through the AdminCommand channel).
        .route(
            "/dashboard/api/admin/router-behavior",
            put(handlers_admin::set_router_behavior),
        )
        // Admin — Hot-reload config.
        .route(
            "/dashboard/api/admin/config/reload",
            post(handlers_admin::reload_config),
        )
        // Admin — Config page (read full config + surgical section update).
        .route(
            "/dashboard/api/admin/config",
            get(handlers_admin::get_config).put(handlers_admin::update_config),
        )
        // Admin — Config field manifest (declarative UI schema).
        // See CLAUDE.md §9.
        .route(
            "/dashboard/api/admin/config/schema",
            get(handlers_admin::get_config_schema),
        )
        // Admin — Full-config export (download) + manual write-back to the
        // startup YAML (recovery snapshot, NOT a sync mechanism).
        .route(
            "/dashboard/api/admin/config/export",
            get(handlers_admin::export_config),
        )
        .route(
            "/dashboard/api/admin/config/writeback",
            post(handlers_admin::writeback_config),
        )
        // SPA fallback — must be last.
        .route("/dashboard/{*path}", get(handlers_static::spa_fallback))
        // Inject state via Extension layer.
        .layer(axum::Extension(state_arc.clone()))
        // Merge debug-only routes (compiled out unless `debug-tools` feature is on).
        .merge(debug_router(state_arc));

    main_router
}

/// Debug routes for the log page's "debug toggle" + "view error detail"
/// workflow. Always registered — these endpoints must work without the
/// `debug-tools` feature. The standalone Debug page (nav link + entry) is
/// the only thing still gated by the feature (see handlers_static.rs).
///
/// State is injected via the same Extension layer used by the main router.
fn debug_router<S: Clone + Send + Sync + 'static>(
    state: Arc<DashboardState>,
) -> Router<S> {
    // debug_router is merged AFTER the main router's Extension layer (see
    // build_router), so that layer does not cover these routes. Attach the
    // state Extension here, otherwise handlers extracting
    // Extension<Arc<DashboardState>> fail with "DashboardState not found".
    Router::new()
        .route(
            "/dashboard/api/admin/debug/status",
            get(handlers_admin::get_debug_status),
        )
        .route(
            "/dashboard/api/admin/debug/toggle",
            post(handlers_admin::toggle_debug),
        )
        .route(
            "/dashboard/api/admin/debug/errors/{request_id}",
            get(handlers_admin::get_debug_error),
        )
        .layer(axum::Extension(state))
}

#[cfg(test)]
mod i18n_guard_tests {
    /// CLAUDE.md §9 guard, frontend half: every `label_key` / non-empty
    /// `tip_key` registered in `boom-config/src/manifest.rs` must exist in
    /// `frontend/i18n.js` exactly twice (en + zh sections). A manifest field
    /// without a translation is a half-built registration — the dashboard
    /// would render the raw key. A key defined more than twice is a
    /// shadowed duplicate (later definition silently wins), which is how
    /// tip.model.rpm drifted before this guard existed.
    ///
    /// This test reads source files instead of adding a boom-config crate
    /// dependency (forbidden: dashboard must not depend on boom-config).
    #[test]
    fn manifest_i18n_keys_exist_in_both_languages() {
        let manifest_src = include_str!("../../boom-config/src/manifest.rs");
        let i18n_src = include_str!("frontend/i18n.js");

        let mut keys: Vec<&str> = Vec::new();
        for marker in ["label_key: \"", "tip_key: \""] {
            let mut from = 0;
            while let Some(pos) = manifest_src[from..].find(marker) {
                let start = from + pos + marker.len();
                let rest = &manifest_src[start..];
                if let Some(end) = rest.find('"') {
                    let key = &rest[..end];
                    if !key.is_empty() {
                        keys.push(key);
                    }
                }
                from = start;
            }
        }
        assert!(
            keys.len() >= 100,
            "expected the full manifest registry, extracted only {} keys — \
             parsing drifted from the FieldMeta literal format",
            keys.len()
        );
        keys.sort_unstable();
        keys.dedup();

        for key in keys {
            let needle = format!("\"{}\":", key);
            let count = i18n_src.matches(&needle).count();
            assert_eq!(
                count, 2,
                "manifest key `{key}` appears {count}x in i18n.js (expected exactly 2: \
                 en + zh). 0 = missing translation (dashboard renders the raw key); \
                 1 = one language missing; >2 = shadowed duplicate. See CLAUDE.md §9."
            );
        }
    }
}
