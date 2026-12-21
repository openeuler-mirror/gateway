use arc_swap::ArcSwap;
use boom_core::provider::KeyAliasLookup;
use boom_core::{DebugErrorStore, KvIndexBackend};
use boom_flowcontrol::FlowController;
use boom_limiter::{PlanStore, SlidingWindowLimiter};
use boom_promptlog::PromptLogConfig;
use boom_promptlog::PromptLogQueryApi;
use boom_routing::{AliasStore, CostTemplateStore, DeploymentStore, InFlightTracker, KvcSchedulerStats, RebalanceMoveTracker, RequestRateTracker};
use boom_ctxaware::AgentStatsTracker;
use dashmap::DashMap;
use serde_json::Value;
use boom_db::DbPool;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

use crate::handlers_admin::CreateDeploymentRequest;

/// Tracks login failure state per IP for brute-force protection.
#[derive(Debug)]
pub struct LoginAttempt {
    pub fail_count: u32,
    pub locked_until: Option<Instant>,
}

// ═══════════════════════════════════════════════════════════
// Admin Command channel (write operations → boom-main)
// ═══════════════════════════════════════════════════════════

/// Commands sent from dashboard to boom-main for state-mutating operations.
/// Model CRUD requires boom-provider + boom-config, which dashboard must not depend on.
pub enum AdminCommand {
    CreateModel {
        req: CreateDeploymentRequest,
        reply: oneshot::Sender<Result<Value, String>>,
    },
    UpdateModel {
        id: Uuid,
        req: CreateDeploymentRequest,
        reply: oneshot::Sender<Result<Value, String>>,
    },
    DeleteModel {
        id: Uuid,
        reply: oneshot::Sender<Result<Value, String>>,
    },
    /// Atomic batch commit for the model-manage editor (two-phase submit):
    /// updates / creates / deletes land in ONE transaction with an
    /// optimistic-lock check against each row's `base_updated_at`. Boom-main
    /// owns validation, the transaction, the in-memory activation, and the
    /// single revision bump. Conflict replies use the "CONFLICT:" + JSON
    /// string encoding so the dashboard layer can surface 409.
    BatchCommitDeployments {
        req: crate::handlers_admin::BatchCommitRequest,
        reply: oneshot::Sender<Result<Value, String>>,
    },
    /// Set or clear a model's cross-model rollback target
    /// (`boom_model_rollback_target`, one row per model — design §3.2).
    /// Validation and the write are owned by boom-main: the target must be a
    /// configured model with ≥1 online instance (deployment_count — NOT
    /// contains: emptied groups keep an empty key for wildcard suppression),
    /// differ from the source model, and not be the "*" catch-all.
    SetModelRollbackTarget {
        model_name: String,
        /// Full target list (empty = clear all). Backward compat: a single
        /// target is a Vec of one; None is normalized to empty.
        targets: Option<Vec<String>>,
        reply: oneshot::Sender<Result<Value, String>>,
    },
    /// Set a model's LOGICAL-model config (`boom_model_config`: visibility
    /// ACL / quota ratio / cost template binding — full-replace semantics).
    /// Validation, DB write, CATEGORY_ROUTING bump, and local apply are
    /// owned by boom-main.
    SetModelConfig {
        req: crate::handlers_admin::ModelConfigRequest,
        reply: oneshot::Sender<Result<Value, String>>,
    },
    /// Explicit "import from YAML" pass: import model deployments present in
    /// the YAML model_list but missing from the DB (matched by model_name;
    /// existing models are never overwritten). Boom-main owns the YAML
    /// parsing; the reply reports imported / skipped / failed model names.
    ImportModelsFromYaml {
        reply: oneshot::Sender<Result<Value, String>>,
    },
    /// Save a cost template and re-derive the cost rate of every model
    /// bound to it (`model_info.cost_template = name`).
    UpsertCostTemplate {
        req: crate::handlers_admin::UpsertCostTemplateRequest,
        reply: oneshot::Sender<Result<Value, String>>,
    },
    /// Delete a cost template. Affected models keep their
    /// `model_info.cost_template` reference; their rates are re-derived
    /// (lookup stops resolving → rate clears).
    DeleteCostTemplate {
        name: String,
        reply: oneshot::Sender<Result<Value, String>>,
    },
    /// Hot-reload config.yaml. Reply contains summary message.
    ReloadConfig {
        reply: oneshot::Sender<Result<String, String>>,
    },
    /// Compose the full current config as a YAML document (runtime sections
    /// from the DB snapshot, everything else verbatim from the raw YAML on
    /// disk — `${VAR}` references preserved). Reply carries the YAML text.
    /// Backs the config page's export/download button.
    ExportConfig {
        reply: oneshot::Sender<Result<String, String>>,
    },
    /// Write the full current config to the startup YAML file (rolls a
    /// `.bak` first). Manual recovery-snapshot refresh — a rollback seed for
    /// older binaries and a disaster-recovery artifact, NOT a sync mechanism:
    /// the file starts going stale the moment this returns. Backs the config
    /// page's write-back button.
    WriteBackConfig {
        reply: oneshot::Sender<Result<String, String>>,
    },
    /// Merge one or more dotted config paths into the live `config.yaml` in a
    /// single atomic write + pre-validated hot-reload pass. Preserves unexposed
    /// sibling fields, env-var references, and masked secrets.
    UpdateConfigSections {
        patches: Vec<(String, Value)>,
        reply: oneshot::Sender<Result<String, String>>,
    },
    /// Replace the DB-authoritative scheduling policy group
    /// (`boom_router_policy` single row: schedule_policy /
    /// key_affinity_* / rebalance_threshold / kvc router_ttl_secs).
    /// Boom-main validates, writes the row + bumps
    /// CATEGORY_ROUTER_POLICY, then rebuilds the scheduling policy —
    /// and the KV trie when schedule_policy flipped. That rebuild needs
    /// AppState machinery the dashboard must not touch (CLAUDE.md §5).
    SetRouterPolicy {
        policy: boom_routing::RouterPolicy,
        reply: oneshot::Sender<Result<Value, String>>,
    },
    /// Replace the DB-authoritative router behavior trio (`boom_config` KV
    /// `router_behavior`: enable_priority_header /
    /// strip_claude_code_attribution / forward_client_headers). Boom-main
    /// writes the KV row + bumps CATEGORY_ROUTER_BEHAVIOR, then swaps the
    /// live inner config (the fields are read per-request). Inline fields —
    /// no cross-crate payload type needed.
    SetRouterBehavior {
        enable_priority_header: bool,
        strip_claude_code_attribution: bool,
        forward_client_headers: Vec<String>,
        reply: oneshot::Sender<Result<Value, String>>,
    },
    /// Hot-swap the prompt-log config at runtime (toggle on/off, change
    /// exclusion lists, flip the otlp sub-config). Boom-main owns the
    /// `PromptLogWriter`; dashboard must not touch the writer handle directly
    /// (see CLAUDE.md §5 AdminCommand pattern).
    UpdatePromptLogConfig {
        config: PromptLogConfig,
        reply: oneshot::Sender<Result<(), String>>,
    },
    /// Replace the DB-authoritative prompt-log retention policy
    /// (`boom_config` KV `prompt_log_retention`; the YAML `retention`
    /// section is seed-only). Boom-main writes the KV row + bumps
    /// CATEGORY_PROMPTLOG, then overlays the policy onto the live writer
    /// config — the writer's aging task picks it up on its next scan. The
    /// rest of prompt_log stays YAML-private, so only the retention fields
    /// are merged (CLAUDE.md §7 global domain).
    SetPromptLogRetention {
        retention: boom_promptlog::RetentionConfig,
        reply: oneshot::Sender<Result<Value, String>>,
    },
    /// Probe a remote OTLP/HTTP collector. The dashboard passes the live
    /// endpoint/headers/timeout (read from the prompt-log card form — not the
    /// committed YAML, so the operator can type a new endpoint and test it
    /// before saving). Reply carries the round-trip latency in ms on success
    /// or a one-line error string on failure.
    PingOtlpEndpoint {
        endpoint: String,
        headers: std::collections::HashMap<String, String>,
        timeout_secs: u64,
        reply: oneshot::Sender<Result<u64, String>>,
    },
    /// Manually trigger a probe on the live exporter. On success transitions
    /// Offline → Online; on failure records a probe failure (but does NOT
    /// drive Online → Offline — only repeated flush failures do that). Used
    /// by the dashboard's "Probe now" action when the operator wants to
    /// attempt recovery before the next periodic tick. Returns `None` when
    /// OTLP is not configured.
    ProbeOtlp {
        reply: oneshot::Sender<Option<boom_promptlog::ProbeResult>>,
    },
    /// Probe a remote OTLP/HTTP collector for traces. Same shape as
    /// `PingOtlpEndpoint` but sends an `ExportTraceServiceRequest` instead
    /// of an `ExportLogsServiceRequest`. The dashboard's trace card Test
    /// button calls this so the operator can type a new endpoint and test
    /// it before saving.
    PingTraceOtlpEndpoint {
        endpoint: String,
        headers: std::collections::HashMap<String, String>,
        timeout_secs: u64,
        reply: oneshot::Sender<Result<u64, String>>,
    },
    /// Invalidate the authenticator's cached token rows after a dashboard
    /// write to `boom_verification_token` (update/block/unblock/delete),
    /// so team reassignment, block, budget or model-list changes take effect
    /// on the next request instead of waiting out the cache TTL. Fire-and-
    /// forget: the DB write already succeeded, so a dead channel (boom-main
    /// shutting down) needs no error surface.
    InvalidateAuthCache {
        token_hashes: Vec<String>,
    },
}

pub type AdminTx = mpsc::Sender<AdminCommand>;

// ═══════════════════════════════════════════════════════════
// Dashboard state
// ═══════════════════════════════════════════════════════════

/// Dashboard-specific state, injected via Extension layer.
/// Independent from boom-gateway's AppState to avoid type coupling.
#[derive(Clone)]
pub struct DashboardState {
    /// Dashboard-only DB pool (max=4), isolated from the forwarding path's
    /// pool (max=30). Heavy stats aggregations cannot starve request forwarding.
    pub db_pool: Option<DbPool>,
    /// Dedicated DB pool for interactive request-log queries (`GET /admin/logs`
    /// and `/user/logs`), isolated from slow 60s analytics aggregations on
    /// `db_pool`. Falls back to `db_pool` when unset (e.g. unit tests).
    pub logs_db_pool: Option<DbPool>,
    pub plan_store: Arc<PlanStore>,
    pub limiter: Arc<SlidingWindowLimiter>,
    /// Deployment store for model reads.
    pub deployment_store: Arc<DeploymentStore>,
    /// Alias store for alias reads.
    pub alias_store: Arc<AliasStore>,
    /// Cost template store — list reads. Writes go through `AdminCommand`
    /// (re-rating affected models needs boom-main).
    pub cost_template_store: Arc<CostTemplateStore>,
    /// In-flight request tracker for real-time stats.
    pub inflight: Arc<InFlightTracker>,
    /// Per-deployment flow controller for real-time stats.
    pub flow_controller: Arc<FlowController>,
    /// This instance's stable id — splits the stats view into "self (live
    /// memory)" vs "peers (snapshot from boom_instance_state)".
    pub instance_id: Arc<str>,
    /// Channel for model write operations (handled by boom-main).
    pub admin_tx: AdminTx,
    /// Session JWT signing key — independent of `master_key` (configured
    /// `dashboard_session_secret` or a random per-process key; see
    /// `resolve_jwt_secret`).
    pub jwt_secret: String,
    /// Login rate-limit state per client IP.
    pub login_attempts: Arc<DashMap<String, LoginAttempt>>,
    /// Debug error store — shared with boom-main for recording upstream errors.
    pub debug_store: Arc<DebugErrorStore>,
    /// Read-only prompt-log query API — entry lookup + config snapshot.
    /// Boom-main owns the writer; writes go through `AdminCommand::UpdatePromptLogConfig`.
    pub prompt_log_query: Arc<dyn PromptLogQueryApi>,
    /// Per-deployment rebalance move tracker (in/out) for dashboard debug page.
    pub rebalance_move_tracker: Arc<RebalanceMoveTracker>,
    /// Global kvc_aware scheduling counters (total / affinity / cold /
    /// lowest-load fallback / rebalance) for dashboard debug page.
    pub kvc_stats: Arc<KvcSchedulerStats>,
    /// KV prefix-index handle (AppState top-level ArcSwap — survives reloads;
    /// None = kvc_aware disabled). Read-only here: backs the debug page's
    /// "KVC Index (trie memory)" snapshot endpoint. The trie itself lives in
    /// boom-kvindex behind the boom-core trait — no dependency needed.
    pub kv_index: Arc<ArcSwap<Option<Arc<dyn KvIndexBackend>>>>,
    /// Rollback observability counters (debug page `GET /admin/stats/rollback`).
    pub rollback_stats: Arc<boom_core::context_error::RollbackStats>,
    /// Current context-rollback identification patterns (YAML home —
    /// injected by boom-main at assembly and refreshed on reload; the
    /// dashboard itself must not depend on boom-config). Feeds the
    /// rollback self-test endpoint.
    pub rollback_patterns: Arc<std::sync::RwLock<Vec<String>>>,
    /// Per-deployment request rate tracker for dashboard stats.
    pub request_rate: Arc<RequestRateTracker>,
    /// Agent (client-type) statistics tracker for dashboard stats.
    pub agent_stats: Arc<AgentStatsTracker>,
    /// Authenticator — used for key alias lookups (reads boom_verification_token).
    pub auth: Arc<dyn KeyAliasLookup>,
    /// Client blocklist store (boom-gatekeeper) — rule CRUD + hot-path check
    /// share the same compiled rules.
    pub block_rule_store: Arc<boom_gatekeeper::BlockRuleStore>,
    /// User tag header list (boom-audit) — DB-authoritative; the PUT endpoint
    /// writes DB + memory in one step, the request path reads the same list.
    pub user_tag_store: Arc<boom_audit::UserTagStore>,
    /// Audit-log drop counter (channel full or batch INSERT failures).
    /// None when DB not configured (no LogWriter). Surfaced on the debug page.
    pub log_dropped: Option<Arc<dyn boom_core::LogDroppedCounter>>,
    /// Real-time pressure metrics (CPU, RSS, tokio worker queue depth,
    /// blocking pool queue, inflight). Polled every 1.5s by the admin
    /// stats page's top sparkline chart.
    pub stressmon: Arc<dyn boom_core::StressmonApi>,
    /// Trace channel — active span table + slow ring + OTLP traces exporter
    /// status. Erased to `Arc<dyn TraceApi>` so boom-dashboard stays leaf-of-
    /// boom-core (no dep on boom-trace). Polled by the admin trace page.
    pub trace: Arc<dyn boom_core::TraceApi>,
    /// Live-config view (config page rendering + field manifest). Read-only,
    /// deliberately OFF the AdminCommand channel — the channel serializes
    /// commands, so routing these reads through it let any stuck write wedge
    /// every config-page load. Erased to `Arc<dyn ConfigViewApi>` per the §5
    /// trait-over-concrete-type pattern; boom-main implements it over
    /// AppState (§5 boundary preserved: no boom-config/boom-provider dep).
    pub config_view: Arc<dyn boom_core::ConfigViewApi>,
    /// Alert state — active alerts + history ring, maintained by boom-main's
    /// alert reconciler. Erased to `Arc<dyn boom_core::AlertApi>` so
    /// boom-dashboard doesn't depend on boom-alert. Read by the status page.
    pub alerts: Arc<dyn boom_core::AlertApi>,
    /// Daily business-volume snapshot for the analytics board (overview
    /// page). Lazy TTL snapshots — refreshed only while someone is viewing
    /// the page; no background task.
    pub daily_stats: Arc<boom_audit::DailyStatsTracker>,
    /// Snapshot caches for the analytics detail pages (model / consumption
    /// / schedule). Self-contained: built once here, lazily refreshed on
    /// dashboard requests only — nothing outside the dashboard touches
    /// these, so (unlike daily_stats) there is no AppState wiring.
    pub analytics: Arc<boom_audit::AnalyticsHub>,
}

impl DashboardState {
    pub fn new(
        db_pool: Option<DbPool>,
        plan_store: Arc<PlanStore>,
        limiter: Arc<SlidingWindowLimiter>,
        deployment_store: Arc<DeploymentStore>,
        alias_store: Arc<AliasStore>,
        cost_template_store: Arc<CostTemplateStore>,
        inflight: Arc<InFlightTracker>,
        flow_controller: Arc<FlowController>,
        instance_id: Arc<str>,
        admin_tx: AdminTx,
        master_key: Option<String>,
        session_secret: Option<String>,
        debug_store: Arc<DebugErrorStore>,
        prompt_log_query: Arc<dyn PromptLogQueryApi>,
        rebalance_move_tracker: Arc<RebalanceMoveTracker>,
        kvc_stats: Arc<KvcSchedulerStats>,
        kv_index: Arc<ArcSwap<Option<Arc<dyn KvIndexBackend>>>>,
        rollback_stats: Arc<boom_core::context_error::RollbackStats>,
        rollback_patterns: Arc<std::sync::RwLock<Vec<String>>>,
        request_rate: Arc<RequestRateTracker>,
        agent_stats: Arc<AgentStatsTracker>,
        auth: Arc<dyn KeyAliasLookup>,
        block_rule_store: Arc<boom_gatekeeper::BlockRuleStore>,
        user_tag_store: Arc<boom_audit::UserTagStore>,
        log_dropped: Option<Arc<dyn boom_core::LogDroppedCounter>>,
        stressmon: Arc<dyn boom_core::StressmonApi>,
        trace: Arc<dyn boom_core::TraceApi>,
        alerts: Arc<dyn boom_core::AlertApi>,
        daily_stats: Arc<boom_audit::DailyStatsTracker>,
        config_view: Arc<dyn boom_core::ConfigViewApi>,
    ) -> Self {
        // The session signing key must NOT be derived from the master key:
        // anyone who knows the master key (API clients, a leaked config file)
        // could otherwise forge arbitrary admin-role session JWTs offline.
        // Operators may pin an independent secret for stable sessions across
        // restarts / replicas; otherwise generate a random per-process key.
        let jwt_secret = resolve_jwt_secret(session_secret, master_key.as_deref());
        Self {
            db_pool,
            logs_db_pool: None,
            plan_store,
            limiter,
            deployment_store,
            alias_store,
            cost_template_store,
            inflight,
            flow_controller,
            instance_id,
            admin_tx,
            jwt_secret,
            login_attempts: Arc::new(DashMap::new()),
            debug_store,
            prompt_log_query,
            rebalance_move_tracker,
            kvc_stats,
            kv_index,
            rollback_stats,
            rollback_patterns,
            request_rate,
            agent_stats,
            auth,
            block_rule_store,
            user_tag_store,
            log_dropped,
            stressmon,
            trace,
            alerts,
            daily_stats,
            config_view,
            analytics: Arc::new(boom_audit::AnalyticsHub::new()),
        }
    }

    /// Current master key for admin login (constant-time comparison) and
    /// cross-instance peer auth. Reads through `ConfigViewApi` so hot-reload
    /// rotations are visible without restarting.
    pub fn master_key(&self) -> Option<String> {
        self.config_view.master_key()
    }

    /// Attach a dedicated DB pool for interactive log queries, isolating them
    /// from slow analytics aggregations on `db_pool`.
    pub fn with_logs_db_pool(mut self, pool: Option<DbPool>) -> Self {
        self.logs_db_pool = pool;
        self
    }

    /// Pool used by request-log listing endpoints: prefers the dedicated
    /// `logs_db_pool` and falls back to `db_pool` when absent.
    pub fn logs_pool(&self) -> Option<&DbPool> {
        self.logs_db_pool.as_ref().or(self.db_pool.as_ref())
    }
}

/// Minimum length (characters) for an operator-supplied session signing key.
const MIN_SESSION_SECRET_CHARS: usize = 32;

/// Resolve the dashboard session JWT signing key.
///
/// Deliberately independent of the master key: dashboard sessions must stay
/// unforgeable for anyone who merely knows the master key. When the operator
/// does not pin a dedicated secret, a random 256-bit key is generated for this
/// process — sessions then end on restart and are not shared across replicas.
fn resolve_jwt_secret(configured: Option<String>, master_key: Option<&str>) -> String {
    match configured.filter(|s| !s.trim().is_empty()) {
        Some(secret) => {
            if master_key.is_some_and(|mk| !mk.is_empty() && mk == secret) {
                tracing::warn!(
                    "general_settings.dashboard_session_secret is identical to \
                     general_settings.master_key: anyone holding the master key can forge \
                     admin session JWTs — set dashboard_session_secret to an independent \
                     random value of at least {} characters",
                    MIN_SESSION_SECRET_CHARS
                );
            }
            let len = secret.chars().count();
            if len < MIN_SESSION_SECRET_CHARS {
                tracing::warn!(
                    len,
                    min = MIN_SESSION_SECRET_CHARS,
                    "general_settings.dashboard_session_secret is shorter than {} characters: \
                     weak HMAC key — use an independent random value of at least {} characters",
                    MIN_SESSION_SECRET_CHARS,
                    MIN_SESSION_SECRET_CHARS
                );
            }
            secret
        }
        None => {
            tracing::warn!(
                "general_settings.dashboard_session_secret is not set: using a random \
                 per-process session signing key — dashboard sessions are dropped on \
                 restart and not shared across replicas"
            );
            random_session_secret()
        }
    }
}

/// 256-bit random key (two UUIDv4 values, 122 random bits each).
fn random_session_secret() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configured_session_secret_is_used_verbatim() {
        let secret = "0123456789abcdef0123456789abcdef";
        assert_eq!(
            resolve_jwt_secret(Some(secret.to_string()), None),
            secret
        );
    }

    #[test]
    fn session_secret_equal_to_master_key_is_kept() {
        // Equality only produces a warn — the configured value is still used.
        let master = "sk-master-shared-value";
        assert_eq!(
            resolve_jwt_secret(Some(master.to_string()), Some(master)),
            master
        );
    }

    #[test]
    fn short_session_secret_is_kept_but_warned() {
        // Too-short secrets only produce a warn — they are not rejected.
        assert_eq!(
            resolve_jwt_secret(Some("short-secret".to_string()), None),
            "short-secret"
        );
    }

    #[test]
    fn missing_session_secret_yields_independent_random_key() {
        let from_none = resolve_jwt_secret(None, None);
        let from_blank = resolve_jwt_secret(Some("   ".to_string()), None);
        assert_eq!(from_none.len(), 64);
        assert_eq!(from_blank.len(), 64);
        assert_ne!(from_none, from_blank);
    }
}
