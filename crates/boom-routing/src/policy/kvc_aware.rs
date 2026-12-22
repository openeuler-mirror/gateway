use boom_config::{DEFAULT_KVC_DUAL_FULL_BASE_PENALTY_PCT, DEFAULT_KVC_IDLE_CACHE_PENALTY_PCT};
use boom_core::kv_event::{KvIndexBackend, PreparedPrefix};
use boom_core::provider::{DeploymentQueueInfo, Provider};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use super::load_helpers::{
    deployment_load_snapshot, select_lowest_load_for_context, should_rebalance,
    DeploymentLoadSnapshot,
};
use super::{SchedulePolicy, Selection};
use crate::inflight::InFlightTracker;
use crate::rebalance::RebalanceMoveTracker;
use std::cmp::Reverse;

/// Net matched-prefix bytes lost at which the under-capacity cache-loss
/// penalty reaches its ceiling (32 KiB = 64 × 512B blocks).
const IDLE_PENALTY_FULL_BYTES: u64 = 32 * 1024;
/// Net matched-prefix bytes lost at which the dual-full base cache-loss
/// penalty reaches its ceiling (64 KiB = 128 × 512B blocks).
const DUAL_FULL_PENALTY_FULL_BYTES: u64 = 64 * 1024;

struct Scored {
    score: f64,
    provider: Arc<dyn Provider>,
    hit: f64,
    depth: u64,
    load: DeploymentLoadSnapshot,
}

enum RebalanceSelection<'a> {
    /// Hand off to the lowest-effective-cost eligible target.
    Handoff {
        target: &'a Scored,
        effective_cost: u64,
        effective_threshold: u64,
        lost_blocks: u64,
    },
    /// At least one candidate cleared `base_threshold` on raw `load_pct`, but
    /// none cleared its cache-loss-adjusted threshold.
    Suppressed {
        target: &'a Scored,
        reason: &'static str,
        effective_cost: u64,
        effective_threshold: u64,
        lost_blocks: u64,
    },
    /// No candidate had a raw load gap exceeding `base_threshold`.
    Stay,
}

/// Compute the cache-loss penalty (in load percentage points) for handing off
/// from `winner` to `target`, along with `lost_blocks` and a diagnostic tag.
fn rebalance_penalty_pct(
    winner: &Scored,
    target: &Scored,
    block_size: usize,
    idle_cache_penalty_pct: u64,
    dual_full_base_penalty_pct: u64,
) -> (u64, u64, &'static str) {
    let lost_blocks = winner.depth.saturating_sub(target.depth);
    let effective_block_size = if block_size > 0 {
        block_size as u64
    } else {
        512
    };
    let lost_bytes = lost_blocks.saturating_mul(effective_block_size);

    // Cold requests, zero-loss handoffs, or mixed/unlimited capacities (where
    // `load_pct` is not a common percentage scale) keep the base threshold.
    if lost_bytes == 0 || !winner.load.has_capacity() || !target.load.has_capacity() {
        return (0, lost_blocks, "none");
    }

    // Both instances saturated: scale base penalty by lost prefix fraction
    // (capped at 64 KiB) and by target's overload ratio so severe single-sided
    // bursts can still spill over while naturally throttling as the target queues.
    if winner.load.is_at_capacity() && target.load.is_at_capacity() {
        let clamped = lost_bytes.min(DUAL_FULL_PENALTY_FULL_BYTES);
        let base_penalty = dual_full_base_penalty_pct
            .saturating_mul(clamped)
            .saturating_add(DUAL_FULL_PENALTY_FULL_BYTES / 2)
            / DUAL_FULL_PENALTY_FULL_BYTES;
        let penalty = target.load.scale_dual_full_penalty(base_penalty);
        return (penalty, lost_blocks, "dual_full_load_weighted");
    }

    // Under-capacity target (or winner not yet saturated): smooth cache-loss
    // penalty up to `idle_cache_penalty_pct` (default +40 pct pts) to damp
    // near-saturation jitter without blocking genuine idle spillover.
    let clamped = lost_bytes.min(IDLE_PENALTY_FULL_BYTES);
    let penalty = idle_cache_penalty_pct
        .saturating_mul(clamped)
        .saturating_add(IDLE_PENALTY_FULL_BYTES / 2)
        / IDLE_PENALTY_FULL_BYTES;
    (penalty, lost_blocks, "cache_loss_penalty")
}

/// Evaluate every candidate other than `winner` independently and pick the
/// eligible handoff target with the lowest effective cost
/// (`target.load_pct + cache_penalty`, tie-breaking by higher `depth`, then
/// lower raw `load_pct`).
fn select_rebalance_decision<'a>(
    scored: &'a [Scored],
    winner: &Scored,
    block_size: usize,
    base_threshold: u64,
    idle_cache_penalty_pct: u64,
    dual_full_base_penalty_pct: u64,
) -> RebalanceSelection<'a> {
    let load_winner = winner.load.load_pct;
    let mut best_handoff: Option<(&'a Scored, u64, u64, u64)> = None;
    let mut best_suppressed: Option<(&'a Scored, &'static str, u64, u64, u64)> = None;

    for cand in scored {
        if std::ptr::eq(cand, winner) {
            continue;
        }
        let load_cand = cand.load.load_pct;
        if !should_rebalance(load_winner, load_cand, base_threshold) {
            continue;
        }

        let (penalty, lost_blocks, reason) = rebalance_penalty_pct(
            winner,
            cand,
            block_size,
            idle_cache_penalty_pct,
            dual_full_base_penalty_pct,
        );
        let effective_cost = load_cand.saturating_add(penalty);
        let effective_threshold = base_threshold.saturating_add(penalty);

        if should_rebalance(load_winner, effective_cost, base_threshold) {
            let key = (effective_cost, Reverse(cand.depth), load_cand);
            let replace = match best_handoff {
                Some((prev, prev_cost, _, _)) => {
                    key < (prev_cost, Reverse(prev.depth), prev.load.load_pct)
                }
                None => true,
            };
            if replace {
                best_handoff = Some((cand, effective_cost, effective_threshold, lost_blocks));
            }
        } else {
            let key = (effective_cost, Reverse(cand.depth), load_cand);
            let replace = match best_suppressed {
                Some((prev, _, prev_cost, _, _)) => {
                    key < (prev_cost, Reverse(prev.depth), prev.load.load_pct)
                }
                None => true,
            };
            if replace {
                best_suppressed =
                    Some((cand, reason, effective_cost, effective_threshold, lost_blocks));
            }
        }
    }

    if let Some((target, effective_cost, effective_threshold, lost_blocks)) = best_handoff {
        RebalanceSelection::Handoff {
            target,
            effective_cost,
            effective_threshold,
            lost_blocks,
        }
    } else if let Some((target, reason, effective_cost, effective_threshold, lost_blocks)) =
        best_suppressed
    {
        RebalanceSelection::Suppressed {
            target,
            reason,
            effective_cost,
            effective_threshold,
            lost_blocks,
        }
    } else {
        RebalanceSelection::Stay
    }
}

// ── Global scheduling counters (debug page) ───────────────────────────────

/// Process-lifetime counters for kvc_aware scheduling decisions.
///
/// Held at AppState top level (survives config reloads — the policy itself is
/// recreated on every reload, so per-policy fields would reset). The policy
/// holds a clone of the Arc; `None` in unit tests.
///
/// Counted at every `select_with_context` exit that produces a real routing
/// decision, so `total == affinity + cold + lowest_load + rebalance` always
/// holds. Exits that make no decision are NOT counted: the single-candidate
/// short-circuit and `select()` (no prefix context).
#[derive(Default)]
pub struct KvcSchedulerStats {
    total: AtomicU64,
    /// Final pick by prefix affinity score (hit > 0, no rebalance handoff).
    affinity: AtomicU64,
    /// All candidates cold (hit == 0) — spread by round-robin tie-break.
    cold: AtomicU64,
    /// Degraded: empty prefix or candidates without kv_worker_id →
    /// lowest-load pick.
    lowest_load: AtomicU64,
    /// Winner handed off to the least-loaded candidate (rebalance_threshold
    /// exceeded).
    rebalance: AtomicU64,
}

/// Serializable point-in-time snapshot. Field names are the dashboard API
/// contract (`GET /admin/stats/kvc-scheduler`).
#[derive(Debug, Clone, Copy, Default, serde::Serialize)]
pub struct KvcSchedulerStatsSnapshot {
    pub total: u64,
    pub affinity: u64,
    pub cold: u64,
    pub lowest_load: u64,
    pub rebalance: u64,
}

impl KvcSchedulerStats {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_affinity(&self) {
        self.total.fetch_add(1, Ordering::Relaxed);
        self.affinity.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_cold(&self) {
        self.total.fetch_add(1, Ordering::Relaxed);
        self.cold.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_lowest_load(&self) {
        self.total.fetch_add(1, Ordering::Relaxed);
        self.lowest_load.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_rebalance(&self) {
        self.total.fetch_add(1, Ordering::Relaxed);
        self.rebalance.fetch_add(1, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> KvcSchedulerStatsSnapshot {
        KvcSchedulerStatsSnapshot {
            total: self.total.load(Ordering::Relaxed),
            affinity: self.affinity.load(Ordering::Relaxed),
            cold: self.cold.load(Ordering::Relaxed),
            lowest_load: self.lowest_load.load(Ordering::Relaxed),
            rebalance: self.rebalance.load(Ordering::Relaxed),
        }
    }
}

/// KV-cache aware scheduling policy (self-contained, no vLLM event dependency).
///
/// Scores every candidate on ONE axis — prefix affinity:
///   score = hit_ratio
/// Higher is better. Ties on the top score (including the all-cold case,
/// where every candidate scores 0) are broken by round-robin, so cold
/// traffic spreads evenly without a load term. Load balancing is delegated
/// to the router-level rebalance_threshold: when the affinity winner is
/// markedly more loaded than the least-loaded candidate, the request is
/// handed off (same policy as key_affinity). There is NO overload gate —
/// a warm worker keeps winning regardless of load, and only the rebalance
/// threshold can move traffic away.
///
/// The trie is self-learned: the orchestrator records each routed request's
/// prefix under the chosen worker, so a miss (hit=0) just round-robins —
/// no key_affinity fallback. The orchestrator then records the new worker
/// (add-only, no migration of old entries — aligned with dynamo).
pub struct KvcAwarePolicy {
    /// Reference to the KV-cache prefix index.
    kv_index: Arc<dyn KvIndexBackend>,
    /// In-flight tracker for load-based fallback.
    tracker: Arc<InFlightTracker>,
    /// Optional flow control queue info for total load (in-flight + queued).
    queue_info: Option<Arc<dyn DeploymentQueueInfo>>,
    /// Load-balance threshold: when the winner's load_pct exceeds the lowest
    /// candidate's load_pct by more than this, hand off to the least-loaded
    /// candidate. 100 = disabled.
    rebalance_threshold: u64,
    /// Maximum extra load-gap percentage points required before handing off a
    /// warm prefix to an under-capacity target.
    idle_cache_penalty_pct: u64,
    /// Base dual-full penalty (percentage points at 100% target utilization),
    /// scaled by lost prefix fraction and target overload ratio.
    dual_full_base_penalty_pct: u64,
    /// Round-robin counter for tie-breaking among equal top scores (LB).
    tie_counter: AtomicU64,
    /// Optional tracker for rebalance-move counters (Debug page "Rebalance Moves").
    /// Records (from, to) deployment ids on each capacity rebalance handoff.
    rebalance_move_tracker: Option<Arc<RebalanceMoveTracker>>,
    /// Global scheduling counters (Debug page "KVC Scheduler Stats").
    /// AppState-owned Arc — survives reloads, unlike the policy itself.
    stats: Option<Arc<KvcSchedulerStats>>,
}

impl KvcAwarePolicy {
    pub fn new(
        kv_index: Arc<dyn KvIndexBackend>,
        tracker: Arc<InFlightTracker>,
        rebalance_move_tracker: Option<Arc<RebalanceMoveTracker>>,
        stats: Option<Arc<KvcSchedulerStats>>,
    ) -> Self {
        Self {
            kv_index,
            tracker,
            queue_info: None,
            rebalance_threshold: 100,
            idle_cache_penalty_pct: DEFAULT_KVC_IDLE_CACHE_PENALTY_PCT,
            dual_full_base_penalty_pct: DEFAULT_KVC_DUAL_FULL_BASE_PENALTY_PCT,
            tie_counter: AtomicU64::new(0),
            rebalance_move_tracker,
            stats,
        }
    }

    /// Configure the load-balance hand-off threshold (router-level setting
    /// shared with key_affinity; 100 = disabled).
    pub fn set_rebalance_threshold(&mut self, rebalance_threshold: u64) {
        self.rebalance_threshold = rebalance_threshold;
    }

    /// Configure the maximum cache-loss penalty for handing off to an
    /// under-capacity target (0 disables the penalty).
    pub fn set_idle_cache_penalty_pct(&mut self, penalty_pct: u64) {
        self.idle_cache_penalty_pct = penalty_pct;
    }

    /// Configure the base dual-full cache-loss penalty at 100% target
    /// utilization (0 disables the penalty).
    pub fn set_dual_full_base_penalty_pct(&mut self, penalty_pct: u64) {
        self.dual_full_base_penalty_pct = penalty_pct;
    }

    /// Inject flow control queue info for total load queries.
    pub fn set_queue_info(&mut self, info: Arc<dyn DeploymentQueueInfo>) {
        self.queue_info = Some(info);
    }

    /// Workers to query for a candidate. No KV-sharing groups (PD topology
    /// removed) — each candidate is queried alone.
    fn query_workers_for(&self, worker_id: &str) -> Vec<String> {
        vec![worker_id.to_string()]
    }
}

impl SchedulePolicy for KvcAwarePolicy {
    fn select(
        &self,
        model: &str,
        candidates: &[Arc<dyn Provider>],
        _key_hash: Option<&str>,
        input_chars: u64,
    ) -> Option<Arc<dyn Provider>> {
        // Without prefix context, fall back to lowest-load among eligible candidates.
        select_lowest_load_for_context(
            &self.tracker,
            &self.queue_info,
            model,
            candidates,
            input_chars,
        )
    }

    fn select_with_context(
        &self,
        model: &str,
        candidates: &[Arc<dyn Provider>],
        _key_hash: Option<&str>,
        input_chars: u64,
        prepared: &PreparedPrefix,
    ) -> Option<Selection> {
        if candidates.is_empty() {
            return None;
        }

        // Single candidate — no routing decision to make; skip the KV lookup.
        // DFX stays 0/0 → the dashboard renders `-` (no query happened):
        // a 0.0% would read as "queried and missed", which is misleading.
        // The affinity climb after a rescue shows up on the NEXT request's
        // multi-candidate select, not on this short-circuited hop.
        if candidates.len() == 1 {
            tracing::trace!(model, "single candidate, skip KVC lookup");
            return Some(Selection {
                provider: candidates[0].clone(),
                kv_hit_ratio: 0.0,
                kv_hit_blocks: 0,
                kv_input_blocks: 0,
                kv_match_attempted: false,
                degraded: false,
            });
        }

        // Empty prefix (e.g. empty request) — nothing to hash/match. Route by
        // lowest load. No key_affinity fallback: self-contained mode relies on
        // the trie being learned from prior requests; an empty prefix can't
        // learn or match, so load-balanced pick is the right call.
        if prepared.is_empty() {
            if let Some(ref stats) = self.stats {
                stats.record_lowest_load();
            }
            let provider = select_lowest_load_for_context(
                &self.tracker,
                &self.queue_info,
                model,
                candidates,
                input_chars,
            );
            tracing::info!(
                model,
                routed_worker = ?provider.as_ref().and_then(|p| p.kv_worker_id().map(|s| s.to_string())),
                "KVC empty prefix, fallback to lowest_load"
            );
            return provider.map(|provider| Selection {
                provider,
                kv_hit_ratio: 0.0,
                kv_hit_blocks: 0,
                kv_input_blocks: 0,
                kv_match_attempted: false,
                degraded: true,
            });
        }

        // Collect worker IDs (derived from each deployment's api_base host)
        // for KV index lookup. The trie is keyed by worker_id (upstream host).
        let cand_worker_ids: Vec<String> = candidates
            .iter()
            .filter_map(|c| c.kv_worker_id().map(|id| id.to_string()))
            .collect();

        if cand_worker_ids.is_empty() {
            if let Some(ref stats) = self.stats {
                stats.record_lowest_load();
            }
            tracing::debug!(
                model,
                "no kv_worker_id on candidates, fallback to lowest-load"
            );
            return select_lowest_load_for_context(
                &self.tracker,
                &self.queue_info,
                model,
                candidates,
                input_chars,
            )
            .map(|provider| Selection {
                    provider,
                    kv_hit_ratio: 0.0,
                    kv_hit_blocks: 0,
                    kv_input_blocks: 0,
                    kv_match_attempted: false,
                    degraded: false,
                },
            );
        }

        // Expand each candidate to its KV-sharing group (peers whose cache is
        // shared with it). The trie query then covers shared caches too, so a
        // peer's cached prefix counts as a hit for routing to this candidate.
        // Dedup preserves insertion order so candidate workers come first.
        let mut query_worker_ids: Vec<String> = Vec::new();
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        for wid in &cand_worker_ids {
            for peer in self.query_workers_for(wid) {
                if seen.insert(peer.clone()) {
                    query_worker_ids.push(peer);
                }
            }
        }

        // Query KV index for prefix matches across the candidate workers AND
        // their shared-cache peers. Used only to read per-worker affinity
        // (hit_ratio / depth); scoring is done below on the unified axis.
        // Prepared path: the orchestrator hashed this prefix once at route
        // time — no re-hash here.
        let matches = self
            .kv_index
            .find_matches_prepared(model, prepared, &query_worker_ids);

        // worker_id → best hit_ratio / matched depth reported for it (matched
        // workers only). Depth (matched block layers) is surfaced in the
        // selection log so affinity strength is visible at a glance.
        let mut hit_by_worker: HashMap<&str, f64> = HashMap::new();
        let mut depth_by_worker: HashMap<&str, u64> = HashMap::new();
        for m in &matches {
            hit_by_worker.insert(m.worker_id.as_str(), m.hit_ratio);
            depth_by_worker.insert(m.worker_id.as_str(), m.match_depth);
        }
        // Total prefix blocks in the request — constant across all workers
        // (it's the pre-hashed card's block count). Stored raw so the DFX log
        // can keep hit_blocks / input_blocks instead of just the ratio.
        let request_total_blocks: u64 = prepared.total_blocks();

        // Score EVERY candidate on the affinity axis. Unmatched candidates
        // get hit = 0 — all-cold requests tie at 0 and are spread by the
        // round-robin below. Load is not part of the score; the rebalance
        // stage below is the only load-based intervention.
        // Score one candidate: pure prefix hit_ratio.
        let score_cand = |cand: &Arc<dyn Provider>| -> Scored {
            // Effective hit/depth = max across the candidate's own worker and
            // its KV-sharing peers (a peer's cached prefix is reusable via the
            // shared pool).
            let (hit, depth) = cand
                .kv_worker_id()
                .map(|w| {
                    let mut best_hit = hit_by_worker.get(w).copied().unwrap_or(0.0);
                    let mut best_depth = depth_by_worker.get(w).copied().unwrap_or(0);
                    for peer in self.query_workers_for(w) {
                        best_hit =
                            best_hit.max(hit_by_worker.get(peer.as_str()).copied().unwrap_or(0.0));
                        best_depth = best_depth
                            .max(depth_by_worker.get(peer.as_str()).copied().unwrap_or(0));
                    }
                    (best_hit, best_depth)
                })
                .unwrap_or((0.0, 0));
            let load = deployment_load_snapshot(&self.tracker, &self.queue_info, model, cand.as_ref());
            Scored {
                score: hit,
                provider: cand.clone(),
                hit,
                depth,
                load,
            }
        };

        let mut scored: Vec<Scored> = candidates.iter().map(score_cand).collect();

        // Exclude candidates whose total `max_context` cannot ever accommodate
        // `input_chars` (candidates that only exceed *remaining* context stay
        // eligible and may queue). If every candidate is too small, keep the
        // full list so flow control returns an explicit ContextExceeded error
        // rather than silently dropping the request here.
        if scored.iter().any(|s| s.load.can_fit_context(input_chars)) {
            scored.retain(|s| s.load.can_fit_context(input_chars));
        }

        // Pick the top score; round-robin among exact ties so equal-score
        // candidates (e.g. both cold + equally idle) split traffic evenly.
        let max_score = scored
            .iter()
            .map(|s| s.score)
            .fold(f64::NEG_INFINITY, f64::max);
        let ties: Vec<&Scored> = scored.iter().filter(|s| s.score == max_score).collect();
        let idx = if ties.len() > 1 {
            (self.tie_counter.fetch_add(1, Ordering::Relaxed) % ties.len() as u64) as usize
        } else {
            0
        };
        let winner = ties[idx];

        // No candidate had any KV-cache hit for this request (winner.hit == 0):
        // the trie hasn't learned this prefix yet (cold). The orchestrator
        // records the chosen winner after routing, so the next request with the
        // same prefix will hit. No key_affinity fallback — all-cold candidates
        // tie at score 0 and the round-robin above spreads them; the record
        // step then makes subsequent requests sticky to the winner.

        // Trie fill for diagnostics. `trie_nodes` (live trie nodes) vs
        // `trie_blocks` (claims): the gap is the shell population — nodes
        // left by non-cascading eviction, awaiting sweep_stale reclaim.
        // Watch `trie_nodes` across pressure rounds: plateau = sweep keeps
        // up; linear growth = node accumulation.
        let trie_blocks = self.kv_index.block_count();
        let trie_capacity = self.kv_index.block_capacity();
        let trie_nodes = self.kv_index.node_count();

        // Rebalance: evaluate every other candidate on combined load + cache-loss
        // penalty (`effective_cost`) and hand off to the lowest-cost eligible
        // target when `winner.load_pct > effective_cost + rebalance_threshold`.
        // Disabled when rebalance_threshold >= 100. Only runs on the
        // non-degraded path (degraded = empty prefix → lowest_load, returns
        // early before this stage).
        let mut rebalanced = false;
        let winner = if self.rebalance_threshold < 100 {
            match select_rebalance_decision(
                &scored,
                winner,
                prepared.block_size,
                self.rebalance_threshold,
                self.idle_cache_penalty_pct,
                self.dual_full_base_penalty_pct,
            ) {
                RebalanceSelection::Handoff {
                    target,
                    effective_cost,
                    effective_threshold,
                    lost_blocks,
                } => {
                    rebalanced = true;
                    if let Some(ref tracker) = self.rebalance_move_tracker {
                        tracker.record_move(
                            winner.provider.deployment_id(),
                            target.provider.deployment_id(),
                        );
                    }
                    tracing::info!(
                        model,
                        from_worker = ?winner.provider.kv_worker_id(),
                        to_worker = ?target.provider.kv_worker_id(),
                        load_winner = winner.load.load_pct,
                        load_min = target.load.load_pct,
                        effective_cost,
                        from_raw_load = winner.load.raw_load,
                        to_raw_load = target.load.raw_load,
                        from_waiting = winner.load.waiting(),
                        to_waiting = target.load.waiting(),
                        from_hit_blocks = winner.depth,
                        to_hit_blocks = target.depth,
                        input_blocks = request_total_blocks,
                        lost_blocks,
                        threshold = self.rebalance_threshold,
                        effective_threshold,
                        "KVC rebalance: winner too loaded, routing to best low-cost target"
                    );
                    target
                }
                RebalanceSelection::Suppressed {
                    target,
                    reason,
                    effective_cost,
                    effective_threshold,
                    lost_blocks,
                } => {
                    tracing::debug!(
                        model,
                        reason,
                        from_worker = ?winner.provider.kv_worker_id(),
                        to_worker = ?target.provider.kv_worker_id(),
                        load_winner = winner.load.load_pct,
                        load_min = target.load.load_pct,
                        effective_cost,
                        from_waiting = winner.load.waiting(),
                        to_waiting = target.load.waiting(),
                        from_hit_blocks = winner.depth,
                        to_hit_blocks = target.depth,
                        input_blocks = request_total_blocks,
                        lost_blocks,
                        threshold = self.rebalance_threshold,
                        effective_threshold,
                        "KVC rebalance suppressed to protect warm prefix"
                    );
                    winner
                }
                RebalanceSelection::Stay => winner,
            }
        } else {
            winner
        };

        // For the selection log only (does not affect scoring/routing): which
        // worker reported the matched prefix for the FINAL routed winner?
        // Computed after rebalance so a handoff to a cold target never carries
        // the pre-rebalance worker in `reported_by`.
        let reported_by = if winner.hit > 0.0 {
            winner
                .provider
                .kv_worker_id()
                .map(|w| {
                    let mut best_hit = hit_by_worker.get(w).copied().unwrap_or(0.0);
                    let mut best = w.to_string();
                    for peer in self.query_workers_for(w) {
                        let peer_hit = hit_by_worker.get(peer.as_str()).copied().unwrap_or(0.0);
                        if peer_hit > best_hit {
                            best_hit = peer_hit;
                            best = peer.clone();
                        }
                    }
                    best
                })
                .unwrap_or_default()
        } else {
            String::new()
        };

        // Global counters (debug page): classify the final pick. The invariant
        // total == affinity + cold + lowest_load + rebalance holds because the
        // two lowest-load exits above return early and each count exactly one
        // category here.
        if let Some(ref stats) = self.stats {
            if rebalanced {
                stats.record_rebalance();
            } else if winner.hit > 0.0 {
                stats.record_affinity();
            } else {
                stats.record_cold();
            }
        }

        // Distinguish rebalance handoff, affinity pick, and cold round-robin
        // pick in logs so operators can separate beneficial balancing from
        // cache-losing handoffs.
        let selection_label = if rebalanced {
            "KVC selected (rebalanced)"
        } else if winner.hit > 0.0 {
            "KVC selected (affinity)"
        } else {
            "KVC selected (cold, round-robin)"
        };
        tracing::info!(
            model,
            routed_worker = ?winner.provider.kv_worker_id(),
            reported_by = %reported_by,
            match_depth = winner.depth,
            hit_ratio = format!("{:.2}", winner.hit),
            load_pct = winner.load.load_pct,
            score = format!("{:.3}", winner.score),
            candidates = candidates.len(),
            ties = ties.len(),
            trie_blocks,
            trie_capacity,
            trie_nodes,
            request_bytes = prepared.total_bytes,
            "{}",
            selection_label
        );
        Some(Selection {
            provider: winner.provider.clone(),
            kv_hit_ratio: winner.hit,
            kv_hit_blocks: winner.depth,
            kv_input_blocks: request_total_blocks,
            kv_match_attempted: true,
            degraded: false,
        })
    }

    fn name(&self) -> &str {
        "kvc_aware"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inflight::{InFlightGuard, InFlightTracker};
    use crate::rebalance::RebalanceMoveTracker;
    use async_trait::async_trait;
    use boom_core::kv_event::{GatewayKvEvent, KvMatchResult};
    use boom_core::provider::QueueSlotSnapshot;
    use boom_core::types::{ChatCompletionRequest, ChatCompletionResponse};
    use boom_core::GatewayError;
    use std::collections::HashMap;

    /// Minimal Provider fake — only the identity surface the policy reads.
    struct FakeProvider {
        dep: &'static str,
        worker: &'static str,
    }

    #[async_trait]
    impl Provider for FakeProvider {
        async fn chat(
            &self,
            _request: &ChatCompletionRequest,
        ) -> Result<ChatCompletionResponse, GatewayError> {
            unimplemented!("stats test only inspects counters")
        }
        async fn chat_stream(
            &self,
            _request: &ChatCompletionRequest,
        ) -> Result<boom_core::types::ChatStream, GatewayError> {
            unimplemented!()
        }
        fn name(&self) -> &str {
            "fake"
        }
        fn models(&self) -> &[String] {
            &[]
        }
        fn deployment_id(&self) -> Option<&str> {
            Some(self.dep)
        }
        fn kv_worker_id(&self) -> Option<&str> {
            Some(self.worker)
        }
    }

    /// Canned KV index: worker → (hit_ratio, match_depth) regardless of the
    /// queried prefix. Only `find_matches_prepared` carries signal for these
    /// tests (the production query path).
    struct FakeIndex {
        hits: HashMap<String, (f64, u64)>,
    }

    impl KvIndexBackend for FakeIndex {
        fn apply_event(&self, _event: &GatewayKvEvent) {}
        fn find_matches(
            &self,
            _model: &str,
            _prefix_bytes: &[u8],
            candidate_worker_ids: &[String],
        ) -> Vec<KvMatchResult> {
            candidate_worker_ids
                .iter()
                .filter_map(|w| {
                    self.hits.get(w).map(|(hr, d)| KvMatchResult {
                        worker_id: w.clone(),
                        match_depth: *d,
                        total_blocks: 4,
                        hit_ratio: *hr,
                        load_score: 0.0,
                        combined_score: *hr,
                    })
                })
                .collect()
        }
        fn find_matches_prepared(
            &self,
            _model: &str,
            prepared: &PreparedPrefix,
            candidate_worker_ids: &[String],
        ) -> Vec<KvMatchResult> {
            // Mirror the real backend: an empty prefix never queries.
            if prepared.is_empty() {
                return Vec::new();
            }
            candidate_worker_ids
                .iter()
                .filter_map(|w| {
                    self.hits.get(w).map(|(hr, d)| KvMatchResult {
                        worker_id: w.clone(),
                        match_depth: *d,
                        total_blocks: prepared.total_blocks(),
                        hit_ratio: *hr,
                        load_score: 0.0,
                        combined_score: *hr,
                    })
                })
                .collect()
        }
        fn remove_worker(&self, _worker_id: &str) {}
        fn block_count(&self) -> usize {
            0
        }
        fn model_names(&self) -> std::collections::HashSet<String> {
            std::collections::HashSet::new()
        }
        fn debug_dump(
            &self,
        ) -> Vec<(
            String,
            u64,
            Vec<String>,
            boom_core::kv_event::StorageTier,
            u64,
        )> {
            Vec::new()
        }
    }

    fn two_candidates() -> Vec<Arc<dyn Provider>> {
        vec![
            Arc::new(FakeProvider {
                dep: "d1",
                worker: "w1",
            }) as Arc<dyn Provider>,
            Arc::new(FakeProvider {
                dep: "d2",
                worker: "w2",
            }) as Arc<dyn Provider>,
        ]
    }

    fn make_policy(
        hits: HashMap<String, (f64, u64)>,
        threshold: u64,
    ) -> (KvcAwarePolicy, Arc<InFlightTracker>, Arc<KvcSchedulerStats>) {
        let stats = Arc::new(KvcSchedulerStats::new());
        let tracker = Arc::new(InFlightTracker::new());
        let mut policy = KvcAwarePolicy::new(
            Arc::new(FakeIndex { hits }),
            tracker.clone(),
            Some(Arc::new(RebalanceMoveTracker::new())),
            Some(stats.clone()),
        );
        policy.set_rebalance_threshold(threshold);
        (policy, tracker, stats)
    }

    /// A non-empty prepared card (what the orchestrator hands the policy for
    /// any request whose serialized prefix spans ≥1 block).
    fn prefix() -> PreparedPrefix {
        PreparedPrefix {
            content_hashes: vec![11, 22, 33, 44],
            chain_hashes: vec![11, 22, 33, 44],
            total_bytes: 4 * 512,
            block_size: 512,
        }
    }

    #[test]
    fn test_stats_affinity_pick() {
        let (policy, _tracker, stats) = make_policy(HashMap::from([("w1".into(), (0.5, 2))]), 100);
        let sel = policy
            .select_with_context("m", &two_candidates(), None, 0, &prefix())
            .expect("selection");
        assert_eq!(sel.kv_hit_ratio, 0.5);
        assert_eq!(sel.kv_hit_blocks, 2);
        let s = stats.snapshot();
        assert_eq!(
            (s.total, s.affinity, s.cold, s.lowest_load, s.rebalance),
            (1, 1, 0, 0, 0)
        );
    }

    #[test]
    fn test_stats_cold_pick() {
        let (policy, _tracker, stats) = make_policy(HashMap::new(), 100);
        let sel = policy
            .select_with_context("m", &two_candidates(), None, 0, &prefix())
            .expect("selection");
        assert_eq!(sel.kv_hit_ratio, 0.0);
        assert!(sel.kv_match_attempted);
        let s = stats.snapshot();
        assert_eq!(
            (s.total, s.affinity, s.cold, s.lowest_load, s.rebalance),
            (1, 0, 1, 0, 0)
        );
    }

    #[test]
    fn test_stats_empty_prefix_lowest_load() {
        let (policy, _tracker, stats) = make_policy(HashMap::new(), 100);
        let sel = policy
            .select_with_context("m", &two_candidates(), None, 0, &PreparedPrefix::default())
            .expect("selection");
        assert!(sel.degraded);
        let s = stats.snapshot();
        assert_eq!(
            (s.total, s.affinity, s.cold, s.lowest_load, s.rebalance),
            (1, 0, 0, 1, 0)
        );
    }

    #[test]
    fn test_stats_rebalance_handoff() {
        // w1 owns the prefix (affinity winner) but is loaded 30 vs w2's 0;
        // threshold 20 → hand off to w2.
        let (policy, tracker, stats) = make_policy(HashMap::from([("w1".into(), (0.5, 2))]), 20);
        let _guards: Vec<_> = (0..30)
            .map(|_| InFlightGuard::new_for_deployment(tracker.clone(), "m", "d1", 0))
            .collect();
        let sel = policy
            .select_with_context("m", &two_candidates(), None, 0, &prefix())
            .expect("selection");
        assert_eq!(sel.provider.deployment_id(), Some("d2"));
        let s = stats.snapshot();
        assert_eq!(
            (s.total, s.affinity, s.cold, s.lowest_load, s.rebalance),
            (1, 0, 0, 0, 1)
        );
    }

    #[test]
    fn test_stats_single_candidate_not_counted() {
        let (policy, _tracker, stats) = make_policy(HashMap::from([("w1".into(), (1.0, 4))]), 100);
        let one = vec![Arc::new(FakeProvider {
            dep: "d1",
            worker: "w1",
        }) as Arc<dyn Provider>];
        let sel = policy
            .select_with_context("m", &one, None, 0, &prefix())
            .expect("selection");
        assert!(!sel.kv_match_attempted);
        assert_eq!(stats.snapshot().total, 0, "no decision made — not counted");
        // 83c92b3 semantics: single-candidate short-circuit reports 0/0
        // blocks → dashboard Trie-Hit renders '-' (never queried), not 0.0%.
        assert_eq!(sel.kv_input_blocks, 0, "single candidate: no KV query");
        assert_eq!(sel.kv_hit_blocks, 0, "single candidate: no KV query");
        assert_eq!(sel.kv_hit_ratio, 0.0);
    }

    struct FakeQueueInfo(HashMap<String, (u64, u32)>);

    impl DeploymentQueueInfo for FakeQueueInfo {
        fn total_load(&self, deployment_id: &str) -> u64 {
            self.0.get(deployment_id).map(|(l, _)| *l).unwrap_or(0)
        }
        fn max_capacity(&self, deployment_id: &str) -> u32 {
            self.0.get(deployment_id).map(|(_, c)| *c).unwrap_or(0)
        }
    }

    fn three_candidates() -> Vec<Arc<dyn Provider>> {
        vec![
            Arc::new(FakeProvider {
                dep: "d1",
                worker: "w1",
            }) as Arc<dyn Provider>,
            Arc::new(FakeProvider {
                dep: "d2",
                worker: "w2",
            }) as Arc<dyn Provider>,
            Arc::new(FakeProvider {
                dep: "d3",
                worker: "w3",
            }) as Arc<dyn Provider>,
        ]
    }

    fn prefix_blocks(n: usize) -> PreparedPrefix {
        let hashes: Vec<u64> = (1..=n as u64).collect();
        PreparedPrefix {
            content_hashes: hashes.clone(),
            chain_hashes: hashes,
            total_bytes: n * 512,
            block_size: 512,
        }
    }

    fn make_policy_with_queue(
        hits: HashMap<String, (f64, u64)>,
        queue: HashMap<String, (u64, u32)>,
        threshold: u64,
    ) -> (KvcAwarePolicy, Arc<KvcSchedulerStats>) {
        let (mut policy, _tracker, stats) = make_policy(hits, threshold);
        policy.set_queue_info(Arc::new(FakeQueueInfo(queue)));
        (policy, stats)
    }

    #[test]
    fn test_dual_full_blocks_long_prefix_rebalance() {
        // Both instances are full (d1: 25/20 = 125%, d2: 20/20 = 100%).
        // d1 holds 126/128 blocks (63 KiB >= 16 KiB). Must stay on d1 instead
        // of handing off to saturated d2.
        let (policy, stats) = make_policy_with_queue(
            HashMap::from([("w1".into(), (126.0 / 128.0, 126))]),
            HashMap::from([("d1".into(), (25, 20)), ("d2".into(), (20, 20))]),
            20,
        );
        let sel = policy
            .select_with_context("m", &two_candidates(), None, 0, &prefix_blocks(128))
            .expect("selection");
        assert_eq!(sel.provider.deployment_id(), Some("d1"));
        assert_eq!(sel.kv_hit_blocks, 126);
        let s = stats.snapshot();
        assert_eq!((s.affinity, s.rebalance), (1, 0));
    }

    #[test]
    fn test_dual_full_still_rebalances_cold_and_short_prefix() {
        // Cold request (hit == 0 on both) under dual-full 130% vs 100%:
        // round-robin picks d1 first, rebalance hands off to d2 (lost_blocks == 0).
        let (policy, stats) = make_policy_with_queue(
            HashMap::new(),
            HashMap::from([("d1".into(), (26, 20)), ("d2".into(), (20, 20))]),
            20,
        );
        let sel = policy
            .select_with_context("m", &two_candidates(), None, 0, &prefix_blocks(128))
            .expect("selection");
        assert_eq!(sel.provider.deployment_id(), Some("d2"));
        assert_eq!(stats.snapshot().rebalance, 1);

        // Short prefix (4 blocks = 2 KiB < 16 KiB) under dual-full 130% vs 100%:
        // small penalty (+3 -> eff 23), 130 > 100 + 23 → still rebalances.
        let (policy_short, stats_short) = make_policy_with_queue(
            HashMap::from([("w1".into(), (0.5, 4))]),
            HashMap::from([("d1".into(), (26, 20)), ("d2".into(), (20, 20))]),
            20,
        );
        let sel_short = policy_short
            .select_with_context("m", &two_candidates(), None, 0, &prefix_blocks(8))
            .expect("selection");
        assert_eq!(sel_short.provider.deployment_id(), Some("d2"));
        assert_eq!(stats_short.snapshot().rebalance, 1);
    }

    #[test]
    fn test_idle_target_applies_cache_loss_penalty() {
        // Near-saturation edge jitter: d1 24/20 (120%) vs d2 19/20 (95%),
        // gap = 25 > base 20, but long prefix (126 blocks) adds +40 penalty
        // (eff = 60) → stay on d1.
        let (policy_edge, stats_edge) = make_policy_with_queue(
            HashMap::from([("w1".into(), (126.0 / 128.0, 126))]),
            HashMap::from([("d1".into(), (24, 20)), ("d2".into(), (19, 20))]),
            20,
        );
        let sel_edge = policy_edge
            .select_with_context("m", &two_candidates(), None, 0, &prefix_blocks(128))
            .expect("selection");
        assert_eq!(sel_edge.provider.deployment_id(), Some("d1"));
        assert_eq!(stats_edge.snapshot().rebalance, 0);

        // Genuine idle peer: d1 18/20 (90%) vs d2 4/20 (20%), gap = 70 > eff 60
        // → hand off to idle d2.
        let (policy_idle, stats_idle) = make_policy_with_queue(
            HashMap::from([("w1".into(), (126.0 / 128.0, 126))]),
            HashMap::from([("d1".into(), (18, 20)), ("d2".into(), (4, 20))]),
            20,
        );
        let sel_idle = policy_idle
            .select_with_context("m", &two_candidates(), None, 0, &prefix_blocks(128))
            .expect("selection");
        assert_eq!(sel_idle.provider.deployment_id(), Some("d2"));
        assert_eq!(stats_idle.snapshot().rebalance, 1);
    }

    #[test]
    fn test_rebalance_prefers_partial_hit_among_equal_min_load() {
        // d1 has 126/128 blocks and is overloaded (100%); d2 (0 blocks) and
        // d3 (96 blocks) share the same low load (20%). Target selection must
        // pick d3 (partial hit, lost_blocks = 30) instead of d2 (cold).
        let (policy, stats) = make_policy_with_queue(
            HashMap::from([
                ("w1".into(), (126.0 / 128.0, 126)),
                ("w3".into(), (96.0 / 128.0, 96)),
            ]),
            HashMap::from([
                ("d1".into(), (20, 20)),
                ("d2".into(), (4, 20)),
                ("d3".into(), (4, 20)),
            ]),
            20,
        );
        let sel = policy
            .select_with_context("m", &three_candidates(), None, 0, &prefix_blocks(128))
            .expect("selection");
        assert_eq!(sel.provider.deployment_id(), Some("d3"));
        assert_eq!(sel.kv_hit_blocks, 96);
        assert_eq!(stats.snapshot().rebalance, 1);
    }

    #[test]
    fn test_rebalance_zero_loss_keeps_base_threshold_even_when_dual_full() {
        // Both d1 and d2 hold the same 126 blocks (lost_blocks == 0). Even when
        // dual-full (125% vs 100%), handing off loses zero KV cache so base
        // threshold (20) still applies.
        let (policy, stats) = make_policy_with_queue(
            HashMap::from([
                ("w1".into(), (126.0 / 128.0, 126)),
                ("w2".into(), (126.0 / 128.0, 126)),
            ]),
            HashMap::from([("d1".into(), (25, 20)), ("d2".into(), (20, 20))]),
            20,
        );
        let sel = policy
            .select_with_context("m", &two_candidates(), None, 0, &prefix_blocks(128))
            .expect("selection");
        assert_eq!(sel.provider.deployment_id(), Some("d2"));
        assert_eq!(stats.snapshot().rebalance, 1);
    }

    #[test]
    fn test_unlimited_capacity_keeps_legacy_threshold() {
        // Without flow-control capacity (capacity == 0), load_pct is raw
        // inflight count. Even above 100 raw inflight and with a long prefix,
        // percentage-based dual-full protection must not misfire.
        let (policy, tracker, stats) = make_policy(
            HashMap::from([("w1".into(), (126.0 / 128.0, 126))]),
            20,
        );
        let _d1: Vec<_> = (0..130)
            .map(|_| InFlightGuard::new_for_deployment(tracker.clone(), "m", "d1", 0))
            .collect();
        let _d2: Vec<_> = (0..105)
            .map(|_| InFlightGuard::new_for_deployment(tracker.clone(), "m", "d2", 0))
            .collect();
        let sel = policy
            .select_with_context("m", &two_candidates(), None, 0, &prefix_blocks(128))
            .expect("selection");
        assert_eq!(sel.provider.deployment_id(), Some("d2"));
        assert_eq!(stats.snapshot().rebalance, 1);
    }

    #[test]
    fn test_three_instances_picks_near_hit_over_cold_lowest_load() {
        // Counterexample #1:
        //   d1: 20 inflight + 20 waiting (40/20 = 200%), 126/128 blocks
        //   d2: 20 inflight +  0 waiting (20/20 = 100%),   0/128 blocks (cold)
        //   d3: 20 inflight +  1 waiting (21/20 = 105%), 125/128 blocks
        // d2 loses 126 blocks (effective_cost = 100 + 295 = 395, blocked),
        // while d3 loses only 1 block (effective_cost = 105 + 2 = 107).
        // Evaluating every candidate independently must select d3.
        let (policy, stats) = make_policy_with_queue(
            HashMap::from([
                ("w1".into(), (126.0 / 128.0, 126)),
                ("w3".into(), (125.0 / 128.0, 125)),
            ]),
            HashMap::from([
                ("d1".into(), (40, 20)),
                ("d2".into(), (20, 20)),
                ("d3".into(), (21, 20)),
            ]),
            20,
        );
        let sel = policy
            .select_with_context("m", &three_candidates(), None, 0, &prefix_blocks(128))
            .expect("selection");
        assert_eq!(sel.provider.deployment_id(), Some("d3"));
        assert_eq!(sel.kv_hit_blocks, 125);
        assert_eq!(stats.snapshot().rebalance, 1);
    }

    #[test]
    fn test_dual_full_exits_on_severe_skew_and_throttles_as_target_queues() {
        // Severe single-sided burst: d1 has 180 waiting (200/20 = 1000%),
        // d2 is just full (20/20 = 100%). Effective cost of d2 is ~395, so
        // 1000 > 395 + 20 → protection exits and spills over to d2.
        let (policy_exit, stats_exit) = make_policy_with_queue(
            HashMap::from([("w1".into(), (126.0 / 128.0, 126))]),
            HashMap::from([("d1".into(), (200, 20)), ("d2".into(), (20, 20))]),
            20,
        );
        let sel_exit = policy_exit
            .select_with_context("m", &two_candidates(), None, 0, &prefix_blocks(128))
            .expect("selection");
        assert_eq!(sel_exit.provider.deployment_id(), Some("d2"));
        assert_eq!(stats_exit.snapshot().rebalance, 1);

        // Once d2 itself builds up 40 waiters (60/20 = 300%), load-weighted
        // penalty scales 3x (~885 → effective_cost = 1185 > 1000), throttling
        // further cold spillover into the already-queued peer.
        let (policy_throttle, stats_throttle) = make_policy_with_queue(
            HashMap::from([("w1".into(), (126.0 / 128.0, 126))]),
            HashMap::from([("d1".into(), (200, 20)), ("d2".into(), (60, 20))]),
            20,
        );
        let sel_throttle = policy_throttle
            .select_with_context("m", &two_candidates(), None, 0, &prefix_blocks(128))
            .expect("selection");
        assert_eq!(sel_throttle.provider.deployment_id(), Some("d1"));
        assert_eq!(stats_throttle.snapshot().rebalance, 0);
    }

    #[test]
    fn test_mixed_unlimited_and_bounded_capacity_uses_base_threshold() {
        // d1 has unlimited capacity (capacity == 0, raw load = 150) while d2
        // is bounded and full (20/20 = 100%). Since the two load values are
        // not on a shared percentage scale, fall back to base_threshold (20).
        let (policy, stats) = make_policy_with_queue(
            HashMap::from([("w1".into(), (126.0 / 128.0, 126))]),
            HashMap::from([("d1".into(), (150, 0)), ("d2".into(), (20, 20))]),
            20,
        );
        let sel = policy
            .select_with_context("m", &two_candidates(), None, 0, &prefix_blocks(128))
            .expect("selection");
        assert_eq!(sel.provider.deployment_id(), Some("d2"));
        assert_eq!(stats.snapshot().rebalance, 1);
    }

    struct FakeContextQueueInfo(HashMap<String, QueueSlotSnapshot>);

    impl DeploymentQueueInfo for FakeContextQueueInfo {
        fn total_load(&self, deployment_id: &str) -> u64 {
            self.0.get(deployment_id).map(|v| v.total_load).unwrap_or(0)
        }
        fn max_capacity(&self, deployment_id: &str) -> u32 {
            self.0
                .get(deployment_id)
                .map(|v| v.max_inflight)
                .unwrap_or(0)
        }
        fn slot_snapshot(&self, deployment_id: &str) -> QueueSlotSnapshot {
            self.0.get(deployment_id).copied().unwrap_or_default()
        }
    }

    #[test]
    fn test_context_limit_saturation_triggers_dual_full_protection() {
        // Both instances are well below max_inflight (8/20 and 6/20), but both
        // are saturated by max_context (180% vs 150%) and actively queuing.
        // Dual-full load-weighted protection must recognize context saturation
        // and keep the 126-block warm request on d1.
        let (mut policy, _tracker, stats) =
            make_policy(HashMap::from([("w1".into(), (126.0 / 128.0, 126))]), 20);
        policy.set_queue_info(Arc::new(FakeContextQueueInfo(HashMap::from([
            (
                "d1".into(),
                QueueSlotSnapshot {
                    total_load: 8,
                    max_inflight: 20,
                    waiting: Some(3),
                    max_context: 100_000,
                    total_context_chars: 180_000,
                },
            ),
            (
                "d2".into(),
                QueueSlotSnapshot {
                    total_load: 6,
                    max_inflight: 20,
                    waiting: Some(2),
                    max_context: 100_000,
                    total_context_chars: 150_000,
                },
            ),
        ]))));
        let sel = policy
            .select_with_context("m", &two_candidates(), None, 65_536, &prefix_blocks(128))
            .expect("selection");
        assert_eq!(sel.provider.deployment_id(), Some("d1"));
        assert_eq!(stats.snapshot().rebalance, 0);
    }

    #[test]
    fn test_excludes_candidate_whose_max_context_cannot_fit_request() {
        // P1 counterexample:
        //   d1: max_inflight=20, load=1, max_context=200k, used=130k (65%), hit=126
        //   d2: max_inflight=20, load=0, max_context=50k,  used=0    (0%),  hit=0
        // Request has 65,536 chars (> d2.max_context=50k, <= d1.max_context=200k).
        // Even though d1 load_pct (65%) > d2 (0%) + eff_threshold (60%), d2
        // must be excluded so the request stays on d1.
        let (mut policy, _tracker, stats) =
            make_policy(HashMap::from([("w1".into(), (126.0 / 128.0, 126))]), 20);
        policy.set_queue_info(Arc::new(FakeContextQueueInfo(HashMap::from([
            (
                "d1".into(),
                QueueSlotSnapshot {
                    total_load: 1,
                    max_inflight: 20,
                    waiting: Some(0),
                    max_context: 200_000,
                    total_context_chars: 130_000,
                },
            ),
            (
                "d2".into(),
                QueueSlotSnapshot {
                    total_load: 0,
                    max_inflight: 20,
                    waiting: Some(0),
                    max_context: 50_000,
                    total_context_chars: 0,
                },
            ),
        ]))));
        let sel = policy
            .select_with_context("m", &two_candidates(), None, 65_536, &prefix_blocks(128))
            .expect("selection");
        assert_eq!(sel.provider.deployment_id(), Some("d1"));
        assert_eq!(sel.kv_hit_blocks, 126);
        assert_eq!(stats.snapshot().rebalance, 0);

        // Exceeding *remaining* context (only 10k free out of 200k) must NOT
        // exclude d1: it can queue until context drops.
        let (mut policy_queue, _tracker_q, stats_q) =
            make_policy(HashMap::from([("w1".into(), (126.0 / 128.0, 126))]), 20);
        policy_queue.set_queue_info(Arc::new(FakeContextQueueInfo(HashMap::from([
            (
                "d1".into(),
                QueueSlotSnapshot {
                    total_load: 1,
                    max_inflight: 20,
                    waiting: Some(0),
                    max_context: 200_000,
                    total_context_chars: 190_000,
                },
            ),
            (
                "d2".into(),
                QueueSlotSnapshot {
                    total_load: 0,
                    max_inflight: 20,
                    waiting: Some(0),
                    max_context: 50_000,
                    total_context_chars: 0,
                },
            ),
        ]))));
        let sel_queue = policy_queue
            .select_with_context("m", &two_candidates(), None, 65_536, &prefix_blocks(128))
            .expect("selection");
        assert_eq!(sel_queue.provider.deployment_id(), Some("d1"));
        assert_eq!(stats_q.snapshot().rebalance, 0);
    }

    #[test]
    fn test_all_candidates_exceed_max_context_still_returns_selection() {
        let (mut policy, _tracker, _stats) =
            make_policy(HashMap::from([("w1".into(), (126.0 / 128.0, 126))]), 20);
        policy.set_queue_info(Arc::new(FakeContextQueueInfo(HashMap::from([
            (
                "d1".into(),
                QueueSlotSnapshot {
                    total_load: 0,
                    max_inflight: 20,
                    waiting: Some(0),
                    max_context: 40_000,
                    total_context_chars: 0,
                },
            ),
            (
                "d2".into(),
                QueueSlotSnapshot {
                    total_load: 0,
                    max_inflight: 20,
                    waiting: Some(0),
                    max_context: 50_000,
                    total_context_chars: 0,
                },
            ),
        ]))));
        let sel = policy.select_with_context("m", &two_candidates(), None, 65_536, &prefix_blocks(128));
        assert!(sel.is_some(), "must not return None when all candidates exceed max_context");
    }

    #[test]
    fn test_configurable_idle_cache_penalty_pct() {
        let queue_info = Arc::new(FakeContextQueueInfo(HashMap::from([
            (
                "d1".into(),
                QueueSlotSnapshot {
                    total_load: 20,
                    max_inflight: 20,
                    waiting: Some(0),
                    max_context: 0,
                    total_context_chars: 0,
                },
            ),
            (
                "d2".into(),
                QueueSlotSnapshot {
                    total_load: 0,
                    max_inflight: 20,
                    waiting: Some(0),
                    max_context: 0,
                    total_context_chars: 0,
                },
            ),
        ])));

        // With idle penalty disabled (0): 100 > 0 + 20 → hands off to d2.
        let (mut p_zero, _t0, s0) =
            make_policy(HashMap::from([("w1".into(), (1.0, 128))]), 20);
        p_zero.set_queue_info(queue_info.clone());
        p_zero.set_idle_cache_penalty_pct(0);
        let sel_zero = p_zero
            .select_with_context("m", &two_candidates(), None, 65_536, &prefix_blocks(128))
            .expect("selection");
        assert_eq!(sel_zero.provider.deployment_id(), Some("d2"));
        assert_eq!(s0.snapshot().rebalance, 1);

        // With default idle penalty (40): 100 > 0 + 40 + 20 (60) → hands off to d2.
        let (mut p_def, _t1, s1) =
            make_policy(HashMap::from([("w1".into(), (1.0, 128))]), 20);
        p_def.set_queue_info(queue_info.clone());
        let sel_def = p_def
            .select_with_context("m", &two_candidates(), None, 65_536, &prefix_blocks(128))
            .expect("selection");
        assert_eq!(sel_def.provider.deployment_id(), Some("d2"));
        assert_eq!(s1.snapshot().rebalance, 1);

        // With idle penalty raised to 120: 100 <= 0 + 120 + 20 (140) → stays on d1.
        let (mut p_high, _t2, s2) =
            make_policy(HashMap::from([("w1".into(), (1.0, 128))]), 20);
        p_high.set_queue_info(queue_info);
        p_high.set_idle_cache_penalty_pct(120);
        let sel_high = p_high
            .select_with_context("m", &two_candidates(), None, 65_536, &prefix_blocks(128))
            .expect("selection");
        assert_eq!(sel_high.provider.deployment_id(), Some("d1"));
        assert_eq!(s2.snapshot().rebalance, 0);
    }

    #[test]
    fn test_configurable_dual_full_base_penalty_pct() {
        // Both instances at capacity: d1 = 20/20 + 40 waiting (300%), d2 = 20/20 + 0 waiting (100%).
        let queue_info = Arc::new(FakeContextQueueInfo(HashMap::from([
            (
                "d1".into(),
                QueueSlotSnapshot {
                    total_load: 60,
                    max_inflight: 20,
                    waiting: Some(40),
                    max_context: 0,
                    total_context_chars: 0,
                },
            ),
            (
                "d2".into(),
                QueueSlotSnapshot {
                    total_load: 20,
                    max_inflight: 20,
                    waiting: Some(0),
                    max_context: 0,
                    total_context_chars: 0,
                },
            ),
        ])));

        // Base penalty 0: 300 > 100 + 20 → hands off to d2.
        let (mut p_zero, _t0, s0) =
            make_policy(HashMap::from([("w1".into(), (1.0, 128))]), 20);
        p_zero.set_queue_info(queue_info.clone());
        p_zero.set_dual_full_base_penalty_pct(0);
        let sel_zero = p_zero
            .select_with_context("m", &two_candidates(), None, 65_536, &prefix_blocks(128))
            .expect("selection");
        assert_eq!(sel_zero.provider.deployment_id(), Some("d2"));
        assert_eq!(s0.snapshot().rebalance, 1);

        // Base penalty 100: 300 > 100 + 100 + 20 (220) → hands off to d2.
        let (mut p_low, _t1, s1) =
            make_policy(HashMap::from([("w1".into(), (1.0, 128))]), 20);
        p_low.set_queue_info(queue_info.clone());
        p_low.set_dual_full_base_penalty_pct(100);
        let sel_low = p_low
            .select_with_context("m", &two_candidates(), None, 65_536, &prefix_blocks(128))
            .expect("selection");
        assert_eq!(sel_low.provider.deployment_id(), Some("d2"));
        assert_eq!(s1.snapshot().rebalance, 1);

        // Base penalty 300 (default): 300 <= 100 + 300 + 20 (420) → stays on d1.
        let (mut p_def, _t2, s2) =
            make_policy(HashMap::from([("w1".into(), (1.0, 128))]), 20);
        p_def.set_queue_info(queue_info.clone());
        let sel_def = p_def
            .select_with_context("m", &two_candidates(), None, 65_536, &prefix_blocks(128))
            .expect("selection");
        assert_eq!(sel_def.provider.deployment_id(), Some("d1"));
        assert_eq!(s2.snapshot().rebalance, 0);

        // Base penalty 600: 300 <= 100 + 600 + 20 (720) → stays on d1.
        let (mut p_high, _t3, s3) =
            make_policy(HashMap::from([("w1".into(), (1.0, 128))]), 20);
        p_high.set_queue_info(queue_info);
        p_high.set_dual_full_base_penalty_pct(600);
        let sel_high = p_high
            .select_with_context("m", &two_candidates(), None, 65_536, &prefix_blocks(128))
            .expect("selection");
        assert_eq!(sel_high.provider.deployment_id(), Some("d1"));
        assert_eq!(s3.snapshot().rebalance, 0);
    }
}
