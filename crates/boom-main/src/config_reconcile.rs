//! DB-authoritative config: seed + incremental reconcile.
//!
//! The DB is the single runtime authority for business config (model
//! deployments, aliases, plans, block rules, cost templates).
//! This module owns the two mechanisms that keep memory in step with the DB:
//!
//! - [`seed_if_empty`] — boot-time one-shot import of YAML runtime sections
//!   into an empty DB (fresh install), plus a one-time adopt pass for
//!   databases predating the authority flip. A marker row in `boom_config_meta`
//!   makes the seed idempotent: it never runs twice, so deleting all models
//!   and restarting must not resurrect them from YAML.
//! - [`reconcile_db_config`] — incremental diff of DB state into the live
//!   stores. Used at boot (empty memory → full build) and on every reload
//!   (diff, never clear — no routing gap). This is the future NOTIFY
//!   handler body for multi-instance config propagation.
//!
//! YAML remains authoritative for process/host-scoped sections (server,
//! general_settings, prompt_log, trace, hooks, router scheduling params).

use std::collections::HashSet;
use std::sync::Arc;

use boom_config::Config;
use boom_db::{q, qs, DbError, DbPool};
use boom_flowcontrol::FlowController;
use boom_gatekeeper::BlockRuleStore;
use boom_limiter::{PlanStore, RateLimitPlan};
use boom_routing::{
    AliasStore, CostTemplateStore, DeploymentInput, DeploymentStore, RequestRateTracker,
};

// ═══════════════════════════════════════════════════════════
// Seed (boot-time, one-shot, marker-guarded)
// ═══════════════════════════════════════════════════════════

/// Marker key in `boom_config_meta` recording that the seed/adopt pass has
/// run. Presence means "never import YAML runtime sections again".
const SEED_MARKER_KEY: &str = "seed";

/// Advisory lock serializing concurrent seeds (two instances booting against
/// the same fresh DB). The value is arbitrary but must be stable across
/// releases. GaussDB may not support advisory locks — the seed degrades to
/// running without the lock (single-instance boot is naturally serialized).
const SEED_ADVISORY_LOCK_KEY: i64 = 7_243_104_219;

/// Outcome of the boot-time seed check.
#[derive(Debug, Default)]
pub struct SeedOutcome {
    /// True when at least one table was imported from YAML (fresh DB). False
    /// means the DB already carried config (pre-flip database or previously
    /// seeded) — callers use this to decide whether YAML runtime sections
    /// should now be reported as inert.
    pub imported: bool,
}

/// One-shot YAML → DB seed. For each business-config table: if empty, import
/// the YAML section (rows tagged `source='yaml'`); when the plan table is
/// pre-populated (upgrade from the dual-source model), adopt the
/// `default_team_plan` pointer that the old sync never persisted.
///
/// Idempotency: the marker row is written last, inside the same transaction
/// as the imports. A crash mid-seed leaves the marker absent and partially
/// filled tables — the next boot re-runs the per-table empty checks and only
/// fills the gaps.
pub async fn seed_if_empty(pool: &DbPool, config: &Config) -> anyhow::Result<SeedOutcome> {
    let mut tx = pool
        .begin()
        .await
        .map_err(|e| anyhow::anyhow!("seed: begin transaction: {}", e))?;

    if pool.dialect() == boom_db::Dialect::Pg {
        if let Err(e) = boom_db::probe_savepoint_tx!(
            &mut tx,
            q("SELECT pg_advisory_xact_lock($1)")
                .bind(SEED_ADVISORY_LOCK_KEY)
                .execute(&mut tx)
                .await
        ) {
            tracing::warn!(
                "pg_advisory_xact_lock unavailable — seeding without lock (single-instance safe): {}",
                e
            );
        }
    }

    let marker: Option<serde_json::Value> = qs("SELECT value FROM boom_config_meta WHERE key = $1")
        .bind(SEED_MARKER_KEY)
        .fetch_optional(&mut tx)
        .await
        .map_err(|e| anyhow::anyhow!("seed: read marker: {}", e))?;
    if marker.is_some() {
        tx.commit()
            .await
            .map_err(|e| anyhow::anyhow!("seed: commit: {}", e))?;
        return Ok(SeedOutcome { imported: false });
    }

    let mut outcome = SeedOutcome::default();

    // ── Deployments ──
    let count: i64 = qs("SELECT COUNT(*) FROM boom_model_deployment")
        .fetch_one(&mut tx)
        .await
        .map_err(|e| anyhow::anyhow!("seed: count deployments: {}", e))?;
    if count == 0 {
        let inputs = deployment_inputs_from_config(config);
        let n = DeploymentStore::seed_rows_db(&mut tx, &inputs)
            .await
            .map_err(|e| anyhow::anyhow!("seed: deployments: {}", e))?;
        outcome.imported |= n > 0;
    }

    // ── Aliases ──
    let count: i64 = qs("SELECT COUNT(*) FROM boom_model_alias")
        .fetch_one(&mut tx)
        .await
        .map_err(|e| anyhow::anyhow!("seed: count aliases: {}", e))?;
    if count == 0 {
        let aliases: Vec<(String, String, bool)> = config
            .router_settings
            .model_group_alias
            .iter()
            .map(|(alias, cfg)| {
                (
                    alias.clone(),
                    cfg.target_model().to_string(),
                    cfg.is_hidden(),
                )
            })
            .collect();
        let n = AliasStore::seed_rows_db(&mut tx, &aliases)
            .await
            .map_err(|e| anyhow::anyhow!("seed: aliases: {}", e))?;
        outcome.imported |= n > 0;
    }

    // ── Rollback targets (rollback-design.md §3.2) ──
    // Same seed semantics as deployments/aliases: once-only on an empty
    // table, marker-gated. The YAML section comes from the export/write-back
    // (disaster-recovery artifact) or hand authoring.
    let count: i64 = qs("SELECT COUNT(*) FROM boom_model_rollback_target")
        .fetch_one(&mut tx)
        .await
        .map_err(|e| anyhow::anyhow!("seed: count rollback targets: {}", e))?;
    if count == 0 && !config.rollback_targets.is_empty() {
        let targets: Vec<(String, String)> = config
            .rollback_targets
            .iter()
            .flat_map(|(m, list)| {
                list.iter()
                    .map(move |t| (m.clone(), t.clone()))
                    .collect::<Vec<_>>()
            })
            .collect();
        let n = DeploymentStore::seed_rollback_targets_db(&mut tx, &targets)
            .await
            .map_err(|e| anyhow::anyhow!("seed: rollback targets: {}", e))?;
        outcome.imported |= n > 0;
    }

    // ── Block rules ──
    let count: i64 = qs("SELECT COUNT(*) FROM boom_client_block_rule")
        .fetch_one(&mut tx)
        .await
        .map_err(|e| anyhow::anyhow!("seed: count block rules: {}", e))?;
    if count == 0 {
        let rules = config
            .client_blocklist
            .as_ref()
            .map(|bl| bl.rules.clone())
            .unwrap_or_default();
        let n = BlockRuleStore::seed_rows_db(&mut tx, &rules)
            .await
            .map_err(|e| anyhow::anyhow!("seed: block rules: {}", e))?;
        outcome.imported |= n > 0;
    }

    // ── Plans (+ default pointers) ──
    let count: i64 = qs("SELECT COUNT(*) FROM boom_rate_limit_plan")
        .fetch_one(&mut tx)
        .await
        .map_err(|e| anyhow::anyhow!("seed: count plans: {}", e))?;
    if count == 0 {
        // Reuse the YAML → RateLimitPlan conversion via a scratch store.
        let scratch = Arc::new(PlanStore::new());
        crate::state::load_plans_from_config(&scratch, config);
        let plan_list = scratch.list_plans();
        let plans: Vec<(String, &RateLimitPlan)> =
            plan_list.iter().map(|p| (p.name.clone(), p)).collect();
        let n = PlanStore::seed_plans_db(
            &mut tx,
            &plans,
            config.plan_settings.default_plan.as_deref(),
            config.plan_settings.default_team_plan.as_deref(),
        )
        .await
        .map_err(|e| anyhow::anyhow!("seed: plans: {}", e))?;
        outcome.imported |= n > 0;
    } else if let Some(dtp) = config.plan_settings.default_team_plan.as_deref() {
        // Adopt pass for databases from the dual-source era: the old sync
        // persisted is_default (key plans) but default_team_plan lived only
        // in memory + YAML. Backfill the flag exactly once, before the
        // marker lands. is_default needs no adopt — the old sync maintained
        // it on every boot. SQL lives in boom-limiter (§3 table ownership).
        let adopted = PlanStore::adopt_default_team_plan_db(&mut tx, dtp)
            .await
            .map_err(|e| anyhow::anyhow!("seed: adopt default_team_plan: {}", e))?;
        if adopted == 0 {
            tracing::warn!(
                plan = %dtp,
                "default_team_plan not found in DB — team default will be unset"
            );
        }
    }

    // ── Cost templates ──
    let count: i64 = qs("SELECT COUNT(*) FROM boom_cost_template")
        .fetch_one(&mut tx)
        .await
        .map_err(|e| anyhow::anyhow!("seed: count cost templates: {}", e))?;
    if count == 0 {
        let n = CostTemplateStore::seed_rows_db(&mut tx, &config.cost_templates)
            .await
            .map_err(|e| anyhow::anyhow!("seed: cost templates: {}", e))?;
        outcome.imported |= n > 0;
    }

    // ── Model configs ──
    // Model-level semantics (visibility ACL / quota ratio / cost template
    // binding). Same once-only-on-empty-table semantics as the other
    // sections; existing databases get their rows via the one-time
    // legacy-column materialization instead (`model_config_migrated`).
    let count: i64 = qs("SELECT COUNT(*) FROM boom_model_config")
        .fetch_one(&mut tx)
        .await
        .map_err(|e| anyhow::anyhow!("seed: count model configs: {}", e))?;
    if count == 0 {
        let inputs = model_config_inputs_from_config(config);
        let n = boom_routing::seed_model_configs_db(&mut tx, &inputs)
            .await
            .map_err(|e| anyhow::anyhow!("seed: model configs: {}", e))?;
        outcome.imported |= n > 0;
    }

    // ── Marker (last, same transaction) ──
    q("INSERT INTO boom_config_meta (key, value) VALUES ($1, $2)")
        .bind(SEED_MARKER_KEY)
        .bind(serde_json::json!({ "seeded_by": env!("CARGO_PKG_VERSION") }))
        .execute(&mut tx)
        .await
        .map_err(|e| anyhow::anyhow!("seed: write marker: {}", e))?;

    tx.commit()
        .await
        .map_err(|e| anyhow::anyhow!("seed: commit: {}", e))?;

    if outcome.imported {
        tracing::info!("Seeded business config from YAML into fresh DB tables");
    } else {
        tracing::info!("DB already carries business config — seed skipped (marker set)");
    }
    Ok(outcome)
}

// ═══════════════════════════════════════════════════════════
// Legacy-column materialization (one-time, marker-guarded)
// ═══════════════════════════════════════════════════════════

/// Marker key in `boom_config_meta` for the one-time boom_model_config
/// materialization below.
const MODEL_CONFIG_MIGRATED_KEY: &str = "model_config_migrated";

/// One-time materialization of `boom_model_config` rows from the legacy
/// per-deployment columns, using the aggregation conventions the reconcile
/// path used before the table existed. Runs on every DB-mode boot after
/// seed_if_empty; the marker makes it exactly-once. The marker write is an
/// upsert: two instances booting concurrently against the same pre-migration
/// DB both derive identical rows (deterministic aggregation), and the loser
/// of the marker race must not fail its boot.
pub async fn migrate_model_config_if_needed(pool: &DbPool) -> anyhow::Result<()> {
    let marker: Option<serde_json::Value> = qs("SELECT value FROM boom_config_meta WHERE key = $1")
        .bind(MODEL_CONFIG_MIGRATED_KEY)
        .fetch_optional(pool)
        .await
        .map_err(|e| anyhow::anyhow!("model_config migrate: read marker: {}", e))?;
    if marker.is_some() {
        return Ok(());
    }

    let written = boom_routing::migrate_model_config_from_deployments(pool)
        .await
        .map_err(|e| anyhow::anyhow!("model_config migrate: materialize: {}", e))?;

    boom_db::gaussdb_upsert!(
        pool,
        || q("UPDATE boom_config_meta SET value = $2 WHERE key = $1")
            .bind(MODEL_CONFIG_MIGRATED_KEY)
            .bind(serde_json::json!({ "migrated_by": env!("CARGO_PKG_VERSION") })),
        || q("INSERT INTO boom_config_meta (key, value) VALUES ($1, $2)")
            .bind(MODEL_CONFIG_MIGRATED_KEY)
            .bind(serde_json::json!({ "migrated_by": env!("CARGO_PKG_VERSION") }))
    )?;

    tracing::info!(
        rows = written,
        "model_config materialization done (legacy visibility/quota/cost columns no longer consumed)"
    );
    Ok(())
}

// ═══════════════════════════════════════════════════════════
// Reconcile (boot + reload + future NOTIFY handler body)
// ═══════════════════════════════════════════════════════════

/// Stores the reconciler needs. Cost templates reconcile FIRST because
/// deployment cost-rate derivation resolves through the CostTemplateStore.
pub struct ReconcileDeps<'a> {
    pub pool: &'a DbPool,
    pub deployment_store: &'a Arc<DeploymentStore>,
    pub alias_store: &'a Arc<AliasStore>,
    pub plan_store: &'a Arc<PlanStore>,
    pub block_rule_store: &'a Arc<BlockRuleStore>,
    pub flow_controller: &'a Arc<FlowController>,
    pub request_rate: &'a Arc<RequestRateTracker>,
    pub cost_template_store: &'a Arc<CostTemplateStore>,
    /// Permission-denied warn dedup (routes.rs). Cleared whenever rollback
    /// targets reconcile: a new target or grant must re-warn on the next
    /// denial instead of being silently swallowed by a stale dedup entry —
    /// and the map stays bounded (one entry per observed denial triple,
    /// reset on every routing config change).
    pub rb_perm_dedup: &'a dashmap::DashMap<String, ()>,
}

/// Incrementally reconcile the live stores with DB state. Never clears a
/// store: every section is a per-key upsert + removal diff, so routing
/// continues on the old state while the diff applies. On a boot (empty
/// stores) this is a full build; on reload it is a diff — the same code path
/// a future LISTEN/NOTIFY handler will run when another instance writes.
pub async fn reconcile_db_config(deps: &ReconcileDeps<'_>) -> anyhow::Result<()> {
    reconcile_cost_templates(deps).await?;
    reconcile_deployments(deps).await?;
    reconcile_aliases(deps).await?;
    reconcile_rollback_targets(deps).await?;
    reconcile_plans(deps).await?;
    reconcile_block_rules(deps).await?;
    Ok(())
}

/// Rollback targets: full-table reload (small — one row per model, design
/// §3.2). Replaces the in-memory map wholesale; the DB is the authority and
/// the table has no incremental-diff need.
async fn reconcile_rollback_targets(deps: &ReconcileDeps<'_>) -> anyhow::Result<()> {
    deps.deployment_store
        .reload_rollback_targets_db(deps.pool)
        .await?;
    // Clear permission dedup cache: a new target or grant should trigger
    // a fresh warn on the next denial instead of being silently swallowed.
    deps.rb_perm_dedup.clear();

    Ok(())
}

/// Routing-plane section of [`reconcile_db_config`] — the reaction to a
/// `CATEGORY_ROUTING` revision bump from a peer's model/alias/cost
/// write. Same order (cost templates first: deployment cost derivation
/// resolves through the CostTemplateStore), same functions, minus the
/// plan/blocklist sections that have their own categories.
pub(crate) async fn reconcile_routing_config(deps: &ReconcileDeps<'_>) -> anyhow::Result<()> {
    reconcile_cost_templates(deps).await?;
    reconcile_deployments(deps).await?;
    reconcile_aliases(deps).await?;
    reconcile_rollback_targets(deps).await?;
    Ok(())
}

async fn reconcile_deployments(deps: &ReconcileDeps<'_>) -> anyhow::Result<()> {
    // Distinct names across ALL rows (enabled and disabled): a model whose
    // rows are all disabled must keep an EMPTY provider list ("configured
    // but all down"), not be removed ("never configured" falls through to
    // the '*' catch-all).
    let desired = DeploymentStore::distinct_model_names(deps.pool).await?;
    let current = deps.deployment_store.model_names();

    // Apply each desired model (per-model reload — same primitive the CRUD
    // path uses, so both stay behaviourally identical).
    for name in &desired {
        apply_model_rows_from_db(
            deps.pool,
            name,
            deps.deployment_store,
            deps.flow_controller,
            deps.cost_template_store,
        )
        .await;
    }
    reload_wildcard_deployments(deps.pool, deps.deployment_store).await;

    // Removals: names in memory but gone from the DB. Skip '*' (rebuilt by
    // the wildcard reload above).
    let removals = keys_to_remove(&desired, &current);
    for name in removals {
        if name == "*" {
            continue;
        }
        if let Some(providers) = deps.deployment_store.get_providers(&name) {
            for p in providers.iter() {
                if let Some(did) = p.deployment_id() {
                    deps.flow_controller.remove_slot(did);
                    deps.request_rate.remove(did);
                }
            }
        }
        deps.deployment_store.remove_deployments(&name);
        tracing::info!(model = %name, "Removed model no longer present in DB");
    }
    Ok(())
}

/// Apply all DB rows for one model_name into the live stores — providers,
/// flow-control slots, and the model-level config row (visibility ACL /
/// quota ratio / cost rate from `boom_model_config`).
/// This is the single apply point shared by the CRUD path
/// (`reload_model_deployments`) and the reconciler; the two must stay
/// behaviourally identical or web edits and reloads diverge.
///
/// No wildcard reload — callers batching several models (reconcile) reload
/// the wildcard once at the end instead of per model.
pub async fn apply_model_rows_from_db(
    pool: &DbPool,
    model_name: &str,
    deployment_store: &Arc<DeploymentStore>,
    flow_controller: &Arc<FlowController>,
    cost_template_store: &Arc<CostTemplateStore>,
) {
    use std::collections::HashSet as StdHashSet;

    let rows = match DeploymentStore::load_model_rows(pool, model_name).await {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("Failed to reload deployments for '{}': {}", model_name, e);
            return;
        }
    };

    // Snapshot live deployment_ids before the swap so flow-control slots of
    // removed deployments (auto-disable, deployment_id change) get released.
    let old_ids: StdHashSet<String> = deployment_store
        .get_providers(model_name)
        .unwrap_or_default()
        .iter()
        .filter_map(|p| p.deployment_id().map(str::to_string))
        .collect();

    let mut providers: Vec<Arc<dyn boom_core::Provider>> = Vec::new();
    for row in &rows {
        if let Some(p) = build_provider_from_row(row) {
            providers.push(p);
        }
    }

    // Always set (even empty) so resolve_candidates can distinguish
    // "configured but all down" from "never configured". An empty provider
    // list prevents silent fallthrough to the wildcard catch-all.
    if !deployment_store.set_deployments(model_name.to_string(), providers) {
        tracing::error!(
            model = model_name,
            "refused to reload deployments for an exclusive model"
        );
    }

    // FlowController slots: update-or-create for rows still present;
    // ensure_slot removes the slot when both limits are 0, so clearing the
    // limits via the web UI is honoured here too.
    let mut new_ids: StdHashSet<String> = StdHashSet::new();
    for row in &rows {
        if let Some(did) = row.deployment_id.as_deref() {
            flow_controller.ensure_slot(
                did,
                &boom_flowcontrol::FlowControlConfig {
                    max_inflight: row.max_inflight_queue_len.unwrap_or(0).max(0) as u32,
                    max_context: row.max_context_len.unwrap_or(0).max(0) as u64,
                    inflight_scope: boom_core::InflightScope::from_db_str(
                        row.inflight_scope.as_deref(),
                    ),
                },
            );
            new_ids.insert(did.to_string());
        }
    }
    for gone in old_ids.difference(&new_ids) {
        flow_controller.remove_slot(gone);
    }

    // Model-level config (visibility ACL / quota ratio / cost template
    // binding) lives in boom_model_config — one authoritative row per
    // model, applied directly. Absent row = defaults (Normal / ratio 1 /
    // no rate). On a DB error the in-memory values are left untouched
    // rather than reset to defaults.
    match boom_routing::get_model_config_db(pool, model_name).await {
        Ok(row) => boom_routing::apply_model_config(
            deployment_store,
            cost_template_store,
            model_name,
            row.as_ref(),
        ),
        Err(e) => {
            tracing::error!("Failed to load model config for '{}': {}", model_name, e);
        }
    }
}

/// Rebuild the "*" wildcard key from every enabled serve_not_match deployment
/// in DB. Called after per-model applies so the wildcard stays in sync
/// without a full store clear+rebuild.
pub async fn reload_wildcard_deployments(pool: &DbPool, deployment_store: &Arc<DeploymentStore>) {
    let rows = match DeploymentStore::load_wildcard_rows(pool).await {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("Failed to reload wildcard deployments: {}", e);
            return;
        }
    };
    let mut providers: Vec<Arc<dyn boom_core::Provider>> = Vec::new();
    for row in &rows {
        if let Some(p) = build_provider_from_row(row) {
            providers.push(p);
        }
    }
    if !deployment_store.set_deployments("*".to_string(), providers) {
        tracing::error!("refused to reload wildcard '*' deployments (exclusive model conflict)");
    }
}

async fn reconcile_aliases(deps: &ReconcileDeps<'_>) -> anyhow::Result<()> {
    let rows = AliasStore::list_all_db(deps.pool).await?;
    let desired: Vec<String> = rows.iter().map(|r| r.alias_name.clone()).collect();

    for row in &rows {
        deps.alias_store.set_alias(
            row.alias_name.clone(),
            row.target_model.clone(),
            row.hidden.unwrap_or(false),
        );
    }

    let current: Vec<String> = deps
        .alias_store
        .all_aliases()
        .into_iter()
        .map(|(a, _)| a)
        .collect();
    for name in keys_to_remove(&desired, &current) {
        deps.alias_store.remove_alias(&name);
        tracing::info!(alias = %name, "Removed alias no longer present in DB");
    }
    Ok(())
}

pub(crate) async fn reconcile_plans(deps: &ReconcileDeps<'_>) -> anyhow::Result<()> {
    let rows = PlanStore::snapshot_plans_db(deps.pool).await?;
    let desired: Vec<String> = rows.iter().map(|r| r.name.clone()).collect();

    for row in &rows {
        deps.plan_store.upsert_plan(boom_limiter::row_to_plan(row));
    }

    // Default-plan pointers are DB flags now (seeded from YAML on first
    // boot; maintained by dashboard CRUD once endpoints land). First row
    // carrying each flag wins; no row = no default.
    let default_key = rows
        .iter()
        .find(|r| r.is_default.unwrap_or(false))
        .map(|r| r.name.clone());
    deps.plan_store.set_default_plan(default_key);
    let default_team = rows
        .iter()
        .find(|r| r.is_default_team.unwrap_or(false))
        .map(|r| r.name.clone());
    deps.plan_store.set_default_team_plan(default_team);

    let current: Vec<String> = deps
        .plan_store
        .list_plans()
        .into_iter()
        .map(|p| p.name)
        .collect();
    for name in keys_to_remove(&desired, &current) {
        deps.plan_store.delete_plan(&name);
        tracing::info!(plan = %name, "Removed plan no longer present in DB");
    }
    Ok(())
}

pub(crate) async fn reconcile_block_rules(deps: &ReconcileDeps<'_>) -> anyhow::Result<()> {
    let rows = BlockRuleStore::list_all_db(deps.pool).await?;
    let desired: Vec<String> = rows.iter().map(|r| r.rule_name.clone()).collect();

    // Broken rows are skipped with a warn — a corrupt row must not take down
    // rule loading.
    let mut loaded = 0usize;
    let mut skipped = 0usize;
    for row in &rows {
        let rule = match row.to_rule() {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("Skip DB block rule: {}", e);
                skipped += 1;
                continue;
            }
        };
        match deps.block_rule_store.insert_rule(&rule) {
            Ok(()) => loaded += 1,
            Err(e) => {
                tracing::warn!("Skip DB block rule '{}': {}", row.rule_name, e);
                skipped += 1;
            }
        }
    }

    let current = deps.block_rule_store.rule_names();
    for name in keys_to_remove(&desired, &current) {
        deps.block_rule_store.remove(&name);
        tracing::info!(rule = %name, "Removed block rule no longer present in DB");
    }

    tracing::info!(
        "Reconciled {} block rule(s){}",
        loaded,
        if skipped > 0 {
            format!(", skipped {}", skipped)
        } else {
            String::new()
        }
    );
    Ok(())
}

async fn reconcile_cost_templates(deps: &ReconcileDeps<'_>) -> anyhow::Result<()> {
    let rows = CostTemplateStore::list_all_db(deps.pool).await?;
    let desired: Vec<String> = rows.iter().map(|r| r.name.clone()).collect();

    for row in rows {
        deps.cost_template_store.upsert(row.into());
    }

    let current: Vec<String> = deps
        .cost_template_store
        .list()
        .into_iter()
        .map(|t| t.name)
        .collect();
    for name in keys_to_remove(&desired, &current) {
        deps.cost_template_store.remove(&name);
        tracing::info!(template = %name, "Removed cost template no longer present in DB");
    }
    Ok(())
}

// ═══════════════════════════════════════════════════════════
// YAML ingestion helpers (seed + no-DB build share these)
// ═══════════════════════════════════════════════════════════

/// Effective visibility for a YAML model entry after legacy inference:
/// `general_settings.public_models` membership forces Public; a NON-EMPTY
/// `allowed_teams` list without an explicit visibility infers Private
/// (pre-visibility YAML format). An EMPTY list (`[]`) is treated as config
/// residue — it must not privatize the model, or a stale marker left in
/// YAML by an older export silently locks every model on the next seed.
pub(crate) fn effective_yaml_visibility(
    entry: &boom_config::ModelEntry,
    legacy_public: &std::collections::HashSet<&str>,
) -> boom_config::ModelVisibility {
    if legacy_public.contains(entry.model_name.as_str()) {
        boom_config::ModelVisibility::Public
    } else if entry.visibility == boom_config::ModelVisibility::Normal
        && entry
            .allowed_teams
            .as_ref()
            .is_some_and(|teams| !teams.is_empty())
    {
        boom_config::ModelVisibility::Private
    } else {
        entry.visibility
    }
}

/// Build deployment DB inputs from YAML model_list (seed source). Entries
/// flagged `serve_not_match` additionally produce a `"*"` copy so the
/// wildcard key has rows to load from — matching what the pre-flip sync
/// wrote.
pub(crate) fn deployment_inputs_from_config(config: &Config) -> Vec<DeploymentInput> {
    let has_explicit_wildcard = config.model_list.iter().any(|e| e.model_name == "*");

    let mut inputs: Vec<DeploymentInput> = Vec::new();
    for entry in &config.model_list {
        let p = &entry.litellm_params;
        let d = DeploymentInput {
            model_name: entry.model_name.clone(),
            litellm_model: p.model.clone(),
            api_key: p.api_key.clone(),
            // YAML path resolves env vars before this point — value is literal.
            api_key_env: Some(false),
            api_base: p.api_base.clone(),
            api_version: p.api_version.clone(),
            aws_region_name: p.aws_region_name.clone(),
            aws_access_key_id: p.aws_access_key_id.clone(),
            aws_secret_access_key: p.aws_secret_access_key.clone(),
            rpm: p.rpm.map(|v| v as i64),
            tpm: p.tpm.map(|v| v as i64),
            timeout: p.timeout as i64,
            headers: serde_json::to_value(&p.headers).unwrap_or(serde_json::json!({})),
            request_defaults: serde_json::Value::Object(p.request_defaults.clone()),
            temperature: p.temperature,
            max_tokens: p.max_tokens.map(|v| v as i32),
            deployment_id: entry.model_info.as_ref().and_then(|mi| mi.id.clone()),
            max_inflight_queue_len: entry
                .flow_control
                .as_ref()
                .and_then(|fc| fc.model_queue_limit)
                .map(|v| v as i32),
            inflight_scope: Some(
                entry
                    .flow_control
                    .as_ref()
                    .map(|fc| fc.inflight_scope)
                    .unwrap_or_default(),
            ),
            max_context_len: entry
                .flow_control
                .as_ref()
                .and_then(|fc| fc.model_context_limit)
                .map(|v| v as i64),
            max_context_tokens: p.max_context_tokens.map(|v| v as i64),
            enabled: entry.enabled,
            client_type_header: entry.client_type_header,
            serve_not_match: entry.serve_not_match,
            model_info: entry
                .model_info
                .as_ref()
                .map(|mi| serde_json::to_value(mi).unwrap_or(serde_json::Value::Null)),
        };
        let serve_not_match = entry.serve_not_match;
        inputs.push(d);

        // serve_not_match: also write a wildcard "*" record to DB.
        if serve_not_match && !has_explicit_wildcard {
            let mut wildcard = inputs.last().unwrap().clone();
            wildcard.model_name = "*".to_string();
            inputs.push(wildcard);
        }
    }
    inputs
}

/// Build model-level config DB inputs from YAML model_list (seed source).
/// Carries only the semantics of the LOGICAL model — visibility ACL /
/// quota ratio / cost template binding. Rows are written only when some
/// field is non-default, matching the legacy-column materializer's
/// convention (absent row = Normal / ratio 1 / no rate). Auto-generated
/// `"*"` wildcard copies are skipped: the wildcard is a deployment mirror,
/// not a logical model.
pub(crate) fn model_config_inputs_from_config(
    config: &Config,
) -> Vec<boom_routing::ModelConfigInput> {
    let legacy_public: std::collections::HashSet<&str> = config
        .general_settings
        .public_models
        .iter()
        .map(|m| m.as_str())
        .collect();

    let mut inputs = Vec::new();
    // boom_model_config 主键是 model_name，而 model_list 按 deployment 排布
    // （同一模型多个 deployment 是常态）——同名只取首条，否则新库首启 seed
    // 会撞 PK 唯一约束。
    let mut seen = std::collections::HashSet::new();
    for entry in &config.model_list {
        // Effective visibility once — the ACL is persisted only when it is
        // actually in force (a leftover `allowed_teams` on a normal entry is
        // config residue, not a policy).
        let vis = effective_yaml_visibility(entry, &legacy_public);
        let (vis_str, teams) = match vis {
            boom_config::ModelVisibility::Normal => ("normal".to_string(), None),
            boom_config::ModelVisibility::Public => ("public".to_string(), None),
            boom_config::ModelVisibility::Private => {
                ("private".to_string(), entry.allowed_teams.clone())
            }
        };
        let ratio = entry
            .model_info
            .as_ref()
            .and_then(|mi| mi.quota_count_ratio)
            .map(|v| v as i64);
        let template = entry
            .model_info
            .as_ref()
            .and_then(|mi| mi.cost_template.clone());

        let any = vis_str != "normal"
            || teams.is_some()
            || ratio.map(|r| r != 1).unwrap_or(false)
            || template.is_some();
        if !any || !seen.insert(entry.model_name.as_str()) {
            continue;
        }
        inputs.push(boom_routing::ModelConfigInput {
            model_name: entry.model_name.clone(),
            visibility: vis_str,
            allowed_teams: teams,
            quota_count_ratio: ratio,
            cost_template: template,
        });
    }
    inputs
}

/// DB-backed blocklist switch: read `boom_client_blocklist_state`, seeding
/// the row from the YAML value on first contact (fresh DB). After that the
/// row is authoritative — the YAML section only provides the initial value.
/// An absent YAML section seeds ENABLED: with rules living in DB, "no YAML
/// section" must not silently switch blocking off.
pub async fn adopt_blocklist_enabled_db(
    pool: &DbPool,
    store: &BlockRuleStore,
    config: &Config,
) -> Result<(), DbError> {
    let yaml_default = config
        .client_blocklist
        .as_ref()
        .map(|bl| bl.enabled)
        .unwrap_or(true);
    store.adopt_enabled_db(pool, yaml_default).await?;
    Ok(())
}

/// DB-backed user_tag header list: read `boom_user_tag_config`, seeding the
/// row from the YAML `general_settings.user_tag_headers` value on first
/// contact (fresh DB). After that the row is authoritative — the YAML value
/// only provides the initial seed.
pub async fn adopt_user_tag_headers_db(
    pool: &DbPool,
    store: &boom_audit::UserTagStore,
    config: &Config,
) -> Result<(), DbError> {
    store
        .adopt_headers_db(pool, config.general_settings.user_tag_headers.clone())
        .await?;
    Ok(())
}

/// DB-backed rate-limit fallback: read the `boom_config` KV row, seeding it
/// from the YAML `rate_limit` section on first contact (fresh DB). After
/// that the row is authoritative — the YAML section is seed-only. A
/// malformed row falls back to the seed value (the next dashboard PUT
/// heals the row).
pub async fn adopt_rate_limit_fallback_db(
    pool: &DbPool,
    plan_store: &boom_limiter::PlanStore,
    config: &Config,
) -> Result<(), DbError> {
    let seed = fallback_from_config(&config.rate_limit);
    let seed_json = serde_json::to_value(&seed).unwrap_or(serde_json::json!({}));
    let value = boom_dashboard::config_kv::adopt_value(
        pool,
        boom_dashboard::config_kv::RATE_LIMIT_FALLBACK,
        seed_json,
    )
    .await?;
    let adopted =
        serde_json::from_value::<boom_limiter::RateLimitFallback>(value).unwrap_or_else(|e| {
            tracing::warn!(
                error = %e,
                "malformed rate_limit_fallback KV row — using the YAML seed value"
            );
            seed
        });
    plan_store.set_fallback(adopted);
    Ok(())
}

/// Convert the YAML section struct (boom-config) into the limiter's runtime
/// fallback struct. Separate crates by module rule, so a plain fn here.
pub(crate) fn fallback_from_config(
    cfg: &boom_config::RateLimitSettings,
) -> boom_limiter::RateLimitFallback {
    boom_limiter::RateLimitFallback {
        enabled: cfg.enabled,
        default_rpm: cfg.default_rpm,
        default_tpm: cfg.default_tpm,
        window_limits: cfg.window_limits.clone(),
    }
}

/// DB-authoritative router behavior trio — the payload of the
/// `boom_config` KV row `router_behavior` (CATEGORY_ROUTER_BEHAVIOR).
/// Cluster forwarding semantics: per-instance divergence would give the
/// same client request different header treatment depending on which
/// instance served it. The `router_settings` YAML counterparts are
/// seed-only.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RouterBehavior {
    pub enable_priority_header: bool,
    pub strip_claude_code_attribution: bool,
    pub forward_client_headers: Vec<String>,
}

impl RouterBehavior {
    /// Extract the trio from the (already DB-adopted) effective settings —
    /// the export/write-back path serializes this into the YAML document.
    pub fn from_settings(rs: &boom_config::RouterSettings) -> Self {
        Self {
            enable_priority_header: rs.enable_priority_header,
            strip_claude_code_attribution: rs.strip_claude_code_attribution,
            forward_client_headers: rs.forward_client_headers.clone(),
        }
    }
}

/// DB-backed router behavior trio: read the `boom_config` KV row, seeding it
/// from the YAML fields on first contact (fresh DB). After that the row is
/// authoritative — the YAML fields are seed-only. A malformed row falls back
/// to the seed value wholesale (the next dashboard PUT heals the row).
pub async fn adopt_router_behavior_db(pool: &DbPool, config: &mut Config) -> Result<(), DbError> {
    let seed = RouterBehavior::from_settings(&config.router_settings);
    let seed_json = serde_json::to_value(&seed).unwrap_or(serde_json::json!({}));
    let value = boom_dashboard::config_kv::adopt_value(
        pool,
        boom_dashboard::config_kv::ROUTER_BEHAVIOR,
        seed_json,
    )
    .await?;
    let adopted = serde_json::from_value::<RouterBehavior>(value).unwrap_or_else(|e| {
        tracing::warn!(
            error = %e,
            "malformed router_behavior KV row — using the YAML seed values"
        );
        seed
    });
    config.router_settings.enable_priority_header = adopted.enable_priority_header;
    config.router_settings.strip_claude_code_attribution = adopted.strip_claude_code_attribution;
    config.router_settings.forward_client_headers = adopted.forward_client_headers;
    Ok(())
}

/// DB-backed prompt-log retention policy: read the `boom_config` KV row,
/// seeding it from the YAML `prompt_log.retention` section on first contact
/// (fresh DB). After that the row is authoritative — the YAML section is
/// seed-only (CATEGORY_PROMPTLOG broadcast; every instance enforces the
/// shared policy against its own local segment directory). A malformed row
/// falls back to the seed value wholesale (the next dashboard PUT heals it).
pub async fn adopt_prompt_log_retention_db(
    pool: &DbPool,
    prompt_log: &mut boom_promptlog::PromptLogConfig,
) -> Result<(), DbError> {
    let seed = prompt_log.retention.clone();
    let seed_json = serde_json::to_value(&seed).unwrap_or(serde_json::json!({}));
    let value = boom_dashboard::config_kv::adopt_value(
        pool,
        boom_dashboard::config_kv::PROMPT_LOG_RETENTION,
        seed_json,
    )
    .await?;
    let adopted =
        serde_json::from_value::<boom_promptlog::RetentionConfig>(value).unwrap_or_else(|e| {
            tracing::warn!(
                error = %e,
                "malformed prompt_log_retention KV row — using the YAML seed values"
            );
            seed
        });
    prompt_log.retention = adopted;
    Ok(())
}

/// 防呆 companion for the prompt-log retention policy, same pristine-timing
/// contract as `warn_inert_router_policy_group`: call at the load sites
/// BEFORE the adopt overlays the DB value. Warn condition = any value that
/// differs from the built-in default (a non-default YAML value would be
/// silently ignored after the first boot).
pub fn warn_inert_prompt_log_retention(prompt_log: &boom_promptlog::PromptLogConfig) {
    if prompt_log.retention != boom_promptlog::RetentionConfig::default() {
        tracing::warn!(
            "prompt_log.retention in YAML is inert (seed-only) — the retention policy is \
             managed in the DB via the Dashboard (Config page, Prompt Log card) or \
             PUT /dashboard/api/admin/prompt-log/retention"
        );
    }
}

/// 防呆: warn when YAML still carries runtime-section content that is now
/// inert (DB is the authority). Called on boot (when the DB already carried
/// config) and on every reload in DB mode.
pub fn warn_inert_yaml_runtime_sections(config: &Config) {
    if !config.model_list.is_empty() {
        tracing::warn!(
            count = config.model_list.len(),
            "model_list in YAML is inert — models are managed in the DB via the Dashboard; use the config export/write-back buttons to refresh the file"
        );
    }
    if !config.plan_settings.plans.is_empty() {
        tracing::warn!(
            count = config.plan_settings.plans.len(),
            "plan_settings.plans in YAML is inert — plans are managed in the DB via the Dashboard"
        );
    }
    if let Some(bl) = &config.client_blocklist {
        if !bl.rules.is_empty() {
            tracing::warn!(
                count = bl.rules.len(),
                "client_blocklist.rules in YAML is inert — rules are managed in the DB via the Dashboard"
            );
        }
    }
    if !config.router_settings.model_group_alias.is_empty() {
        tracing::warn!(
            count = config.router_settings.model_group_alias.len(),
            "router_settings.model_group_alias in YAML is inert — aliases are managed in the DB via the Dashboard"
        );
    }
    if let Some(headers) = &config.general_settings.user_tag_headers {
        if !headers.is_empty() {
            tracing::warn!(
                count = headers.len(),
                "general_settings.user_tag_headers in YAML is inert — the header list is managed in the DB via the Dashboard"
            );
        }
    }
    if let Some(trace) = &config.trace {
        if trace.metrics.enabled {
            tracing::warn!(
                "trace.metrics.enabled in YAML is inert (seed-only) — the metrics switch is \
                 managed in the DB via the Dashboard (Trace card) \
                 or PUT /dashboard/api/admin/trace/metrics-enabled"
            );
        }
    }
    if config.rate_limit != boom_config::RateLimitSettings::default() {
        tracing::warn!(
            "rate_limit in YAML is inert (seed-only) — fallback limits are managed in the \
             DB via the Dashboard (Config page) or \
             PUT /dashboard/api/admin/rate-limit-fallback"
        );
    }
}

/// 防呆 companion for the router policy group, separate from
/// [`warn_inert_yaml_runtime_sections`] because it must see the PRISTINE
/// YAML values: the adopt path overlays the DB row onto
/// `config.router_settings` before the policy build, so calling it after
/// the adopt would warn about adopted (effective) values, not YAML
/// residue. Call at the load sites before the adopt.
pub fn warn_inert_router_policy_group(rs: &boom_config::RouterSettings) {
    if boom_routing::RouterPolicy::from_settings(rs) != boom_routing::RouterPolicy::default() {
        tracing::warn!(
            "router_settings scheduling group (schedule_policy / key_affinity_* / \
             rebalance_threshold / kvc_aware.router_ttl_secs / kvc_aware.max_blocks / \
             kvc_aware.idle_cache_penalty_pct / kvc_aware.dual_full_base_penalty_pct) in \
             YAML is inert (seed-only) — the cluster policy group is managed in the DB \
             via the Dashboard (Config page) or PUT /dashboard/api/admin/router-policy"
        );
    }
}

/// 防呆 companion for the router behavior trio, same pristine-timing
/// contract as [`warn_inert_router_policy_group`]: call at the load sites
/// BEFORE the adopt overlays the DB values onto `config.router_settings`.
/// Warn condition = any non-default value (the trio's defaults are
/// false / false / empty).
pub fn warn_inert_router_behavior(rs: &boom_config::RouterSettings) {
    if rs.enable_priority_header
        || rs.strip_claude_code_attribution
        || !rs.forward_client_headers.is_empty()
    {
        tracing::warn!(
            "router_settings behavior trio (enable_priority_header / \
             strip_claude_code_attribution / forward_client_headers) in YAML is inert \
             (seed-only) — the cluster behavior switches are managed in the DB via the \
             Dashboard (Config page) or PUT /dashboard/api/admin/router-behavior"
        );
    }
}

// ═══════════════════════════════════════════════════════════
// Pure diff
// ═══════════════════════════════════════════════════════════

/// Names present in `current` but absent from `desired` — the removal set of
/// an incremental reconcile. Pure so the diff logic is unit-testable without
/// a DB.
pub(crate) fn keys_to_remove(desired: &[String], current: &[String]) -> Vec<String> {
    let desired_set: HashSet<&str> = desired.iter().map(String::as_str).collect();
    current
        .iter()
        .filter(|n| !desired_set.contains(n.as_str()))
        .cloned()
        .collect()
}

/// Build a Provider from a DB deployment row (from DeploymentStore loaders).
pub(crate) fn build_provider_from_row(
    row: &boom_routing::DeploymentProviderRow,
) -> Option<Arc<dyn boom_core::Provider>> {
    use std::collections::HashMap;

    let mut custom_headers = HashMap::new();
    if let Some(obj) = row.headers.as_object() {
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                custom_headers.insert(k.clone(), s.to_string());
            }
        }
    }
    let mut extra = HashMap::new();
    if let Some(ref v) = row.api_version {
        extra.insert("api_version".to_string(), v.clone());
    }
    if let Some(ref r) = row.aws_region_name {
        extra.insert("aws_region_name".to_string(), r.clone());
    }

    let api_key = row.api_key.as_ref().map(|k| {
        if row.api_key_env.unwrap_or(false) {
            boom_config::resolve_env_value(k)
        } else {
            k.clone()
        }
    });

    let Some(request_defaults) = row.request_defaults.as_object() else {
        tracing::error!(
            model = %row.model_name,
            deployment_id = ?row.deployment_id,
            "Failed to create provider: stored request_defaults must be a JSON object"
        );
        return None;
    };
    match boom_provider::create_provider_with_request_defaults(
        &row.litellm_model,
        api_key,
        row.api_base.clone(),
        row.timeout as u64,
        &extra,
        &custom_headers,
        row.deployment_id.clone(),
        row.client_type_header.unwrap_or(false),
        row.max_context_tokens.map(|v| v as u64),
        request_defaults,
    ) {
        Ok(provider) => Some(provider),
        Err(e) => {
            tracing::error!(
                "Failed to create provider for model '{}': {}",
                row.model_name,
                e
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use boom_config::ModelVisibility;

    fn entry(
        allowed_teams: Option<Vec<String>>,
        visibility: ModelVisibility,
    ) -> boom_config::ModelEntry {
        let mut e: boom_config::ModelEntry =
            serde_yaml::from_str("model_name: m\nlitellm_params:\n  model: openai/gpt-4")
                .expect("parse entry");
        e.allowed_teams = allowed_teams;
        e.visibility = visibility;
        e
    }

    #[test]
    fn effective_yaml_visibility_empty_acl_is_residue_not_private() {
        let no_legacy = std::collections::HashSet::new();
        // Empty ACL list without an explicit visibility: config residue from
        // older exports — must stay Normal, not privatize the model.
        assert_eq!(
            effective_yaml_visibility(
                &entry(Some(Vec::new()), ModelVisibility::Normal),
                &no_legacy
            ),
            ModelVisibility::Normal
        );
    }

    #[test]
    fn effective_yaml_visibility_nonempty_acl_infers_private() {
        let no_legacy = std::collections::HashSet::new();
        assert_eq!(
            effective_yaml_visibility(
                &entry(Some(vec!["t1".to_string()]), ModelVisibility::Normal),
                &no_legacy
            ),
            ModelVisibility::Private
        );
        // An explicit private stays private even with an empty list.
        assert_eq!(
            effective_yaml_visibility(
                &entry(Some(Vec::new()), ModelVisibility::Private),
                &no_legacy
            ),
            ModelVisibility::Private
        );
        // Explicit public wins over a stale ACL.
        assert_eq!(
            effective_yaml_visibility(
                &entry(Some(vec!["t1".to_string()]), ModelVisibility::Public),
                &no_legacy
            ),
            ModelVisibility::Public
        );
    }

    #[test]
    fn seed_inputs_drop_acl_on_non_private_entries() {
        let yaml = r#"
model_list:
  - model_name: m-empty-acl
    litellm_params:
      model: openai/gpt-4
    allowed_teams: []
  - model_name: m-real-acl
    litellm_params:
      model: openai/gpt-4
    allowed_teams: [team-1]
    model_info:
      quota_count_ratio: 3
      cost_template: t-default
  - model_name: m-clean
    litellm_params:
      model: openai/gpt-4
"#;
        let config: Config = serde_yaml::from_str(yaml).expect("parse yaml");
        let inputs = model_config_inputs_from_config(&config);
        let by_name = |n: &str| {
            inputs
                .iter()
                .find(|d| d.model_name == n)
                .unwrap_or_else(|| panic!("missing {}", n))
        };

        // Empty ACL without explicit visibility is residue — no row at all
        // (defaults), it must not privatize the model.
        assert!(
            inputs.iter().all(|d| d.model_name != "m-empty-acl"),
            "empty ACL must not be persisted — it re-privatizes the model"
        );

        let real_acl = by_name("m-real-acl");
        assert_eq!(real_acl.visibility, "private");
        assert_eq!(real_acl.allowed_teams, Some(vec!["team-1".to_string()]));
        assert_eq!(real_acl.quota_count_ratio, Some(3));
        assert_eq!(real_acl.cost_template.as_deref(), Some("t-default"));

        // m-clean is all-default — no row.
        assert!(inputs.iter().all(|d| d.model_name != "m-clean"));
    }

    #[test]
    fn keys_to_remove_returns_disjoint_current() {
        let desired = vec!["a".to_string(), "b".to_string()];
        let current = vec!["a".to_string(), "c".to_string(), "d".to_string()];
        assert_eq!(keys_to_remove(&desired, &current), vec!["c", "d"]);
    }

    #[test]
    fn keys_to_remove_empty_desired_removes_all() {
        let current = vec!["x".to_string(), "y".to_string()];
        assert_eq!(keys_to_remove(&[], &current), vec!["x", "y"]);
    }

    #[test]
    fn keys_to_remove_empty_current_removes_nothing() {
        let desired = vec!["x".to_string()];
        assert!(keys_to_remove(&desired, &[]).is_empty());
    }

    #[test]
    fn keys_to_remove_handles_duplicates_and_overlap() {
        let desired = vec!["a".to_string(), "a".to_string(), "b".to_string()];
        let current = vec!["b".to_string(), "b".to_string()];
        assert!(keys_to_remove(&desired, &current).is_empty());
    }
}
