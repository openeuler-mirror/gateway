use std::collections::HashMap;

use boom_db::{q, qa, DbError, DbPool};

/// Plan definitions changed (`boom_rate_limit_plan`).
pub const CATEGORY_PLAN: &str = "plan";
/// Key/team → plan assignments changed (`boom_key_plan_assignment`,
/// `boom_team_plan_assignment`).
pub const CATEGORY_ASSIGNMENT: &str = "assignment";
/// Client blocklist rules or the enabled switch changed
/// (`boom_client_block_rule`, `boom_client_blocklist_state`).
pub const CATEGORY_BLOCKLIST: &str = "blocklist";
/// Verification-token rows changed — other instances must drop their auth
/// cache (`boom_verification_token` writes).
pub const CATEGORY_AUTH: &str = "auth";
/// Quota decision-base switch flipped (`boom_config` KV
/// `decision_base_shared`). Covers only the shared/local enforcement view —
/// the counter deltas themselves need no broadcast (they converge through
/// the incremental push protocol).
pub const CATEGORY_QUOTA: &str = "quota";
/// Routing-plane config changed (`boom_model_deployment`, `boom_model_alias`,
/// `boom_cost_template`).
/// One category for all three stores: the reconcile is a cheap idempotent
/// diff, and ordering dependencies (cost templates feed deployment cost
/// derivation) make a combined reconcile the safe shape. Runtime health
/// writes (`auto_disable_db`/`auto_enable_db`) deliberately do NOT bump —
/// health is per-instance connectivity state, not config.
pub const CATEGORY_ROUTING: &str = "routing";
/// user_tag header list changed (`boom_user_tag_config` single row).
pub const CATEGORY_USER_TAG: &str = "user_tag";
/// Cluster scheduling policy group changed (`boom_router_policy` single
/// row: schedule_policy / key_affinity_* / rebalance_threshold /
/// kvc router_ttl_secs / kvc max_blocks). Distinct from CATEGORY_ROUTING
/// (model/alias/cost content): a policy flip also rebuilds the
/// scheduling policy object and — on schedule_policy changes — the KV
/// trie, so it gets its own reconcile arm. Non-flip changes (including
/// max_blocks) preserve the learned trie: the capacity live-resizes via
/// `KvIndexBackend::set_block_capacity`.
pub const CATEGORY_ROUTER_POLICY: &str = "router_policy";
/// Router behavior trio changed (`boom_config` KV `router_behavior`:
/// enable_priority_header / strip_claude_code_attribution /
/// forward_client_headers). Cluster forwarding semantics — instances
/// diverging on these would give clients different header treatment
/// depending on which instance served the request. Re-adopt is a plain
/// inner-config swap (the fields are read per-request); no policy/trie
/// rebuild involved, hence its own category distinct from
/// CATEGORY_ROUTER_POLICY.
pub const CATEGORY_ROUTER_BEHAVIOR: &str = "router_behavior";
/// Trace observability switches changed (`boom_config` KV
/// `trace_metrics_enabled`).
pub const CATEGORY_TRACE: &str = "trace";
/// Prompt-log retention policy changed (`boom_config` KV
/// `prompt_log_retention`). The aging policy is an operator business
/// decision that must be uniform fleet-wide, so all instances re-adopt it
/// and each enforces it against its own local segment directory. Re-adopt
/// is a plain retention overlay on the writer's live config; the rest of
/// prompt_log stays YAML-private (instance-local).
pub const CATEGORY_PROMPTLOG: &str = "promptlog";
/// Audit-log retention/partitioning policy changed (`boom_config` KV
/// `request_log_retention`). The policy is an operator business decision
/// that must be uniform fleet-wide: the reconciler on each instance probes
/// the shared schema and only one instance performs the one-shot migration /
/// aging (advisory locks), so peers just need to re-read the policy promptly.
pub const CATEGORY_REQUESTLOG_RETENTION: &str = "requestlog_retention";
/// Admin window reset (`boom_rate_limit_state` rows deleted). Unlike the
/// payload-free config categories, the deleted rows ARE the payload: each
/// instance re-reads the live row set and drops in-memory window counters
/// that lost their backing row.
pub const CATEGORY_WINDOW_RESET: &str = "window_reset";

/// Atomically increment a category's revision counter.
///
/// Call AFTER the business write completes (sequential await ordering:
/// readers that observe the new revision are guaranteed to see the
/// committed data). GaussDB-compatible upsert; `revision = revision + 1`
/// is atomic at row level so concurrent bumps never lose a count.
///
/// A crash between business write and bump only delays propagation until
/// the next bump of that category (or the next periodic full reconcile,
/// which re-asserts every category regardless of the counters) — the
/// local instance already applied the change in memory, only peers lag.
pub async fn bump(pool: &DbPool, category: &str) -> Result<(), DbError> {
    boom_db::gaussdb_upsert!(
        pool,
        || q(
            r#"UPDATE boom_config_revision
               SET revision = revision + 1, updated_at = NOW()
               WHERE category = $1"#,
        )
        .bind(category),
        || q(
            r#"INSERT INTO boom_config_revision (category, revision)
               VALUES ($1, 1)"#,
        )
        .bind(category)
    )
}

/// Current revision counters. Watchers diff this against their last-seen
/// snapshot; any category whose counter moved triggers a reconcile of
/// that category (idempotent — a redundant trigger is harmless).
pub async fn snapshot(pool: &DbPool) -> Result<HashMap<String, i64>, DbError> {
    let rows = qa::<(String, i64)>(r#"SELECT category, revision FROM boom_config_revision"#)
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().collect())
}

/// Bump after a successful business write; log-and-continue on failure.
/// The business write and local memory update already succeeded — a
/// failed bump only delays peer propagation until the next bump.
pub async fn bump_best_effort(pool: &DbPool, category: &str) {
    if let Err(e) = bump(pool, category).await {
        tracing::warn!(error = %e, category, "revision bump failed — peer propagation delayed");
    }
}
