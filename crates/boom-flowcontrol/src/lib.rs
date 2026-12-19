use boom_core::{DeploymentQueueInfo, QueueSlotSnapshot};
pub use boom_core::InflightScope;
use dashmap::DashMap;
use futures::Stream;
use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

// ═══════════════════════════════════════════════════════════
// Public types
// ═══════════════════════════════════════════════════════════

/// Per-deployment flow control configuration.
#[derive(Debug, Clone, Default)]
pub struct FlowControlConfig {
    /// Configured max concurrent in-flight requests. 0 = unlimited.
    /// Interpreted according to `inflight_scope`.
    pub max_inflight: u32,
    /// Max total input context chars across all in-flight requests. 0 = unlimited.
    pub max_context: u64,
    /// Whether `max_inflight` applies per gateway node or as a cluster-wide total.
    pub inflight_scope: InflightScope,
}

/// Snapshot of a single deployment's flow control state.
#[derive(Debug, Clone)]
pub struct FlowControlStat {
    pub deployment_id: String,
    pub current_inflight: u32,
    pub current_context: u64,
    pub waiters: usize,
    pub vip_waiters: usize,
    /// Effective local max concurrent in-flight requests on this instance.
    pub max_inflight: u32,
    /// Configured max_inflight before cluster splitting.
    pub configured_max_inflight: u32,
    /// Scope used to derive `max_inflight` from `configured_max_inflight`.
    pub inflight_scope: InflightScope,
    pub max_context: u64,
}

/// Compute the effective local `max_inflight` limit for this gateway instance.
///
/// - `PerNode`, `configured == 0` (unlimited), or `total_nodes <= 1`: returns
///   `configured` unchanged.
/// - `Cluster` with `configured > 0` and `total_nodes > 1`: splits `configured`
///   deterministically across `total_nodes`, giving `+1` to the lowest-ranked
///   instances (`self_rank < configured % total_nodes`). Always clamps to at
///   least `1` so a positive configured cap never degrades to `0` (unlimited)
///   and never starves traffic hashed to higher-ranked instances when
///   `configured < total_nodes`.
pub fn compute_local_inflight(
    configured: u32,
    scope: InflightScope,
    total_nodes: usize,
    self_rank: usize,
) -> u32 {
    if scope == InflightScope::PerNode || configured == 0 || total_nodes <= 1 {
        return configured;
    }
    let n = total_nodes as u64;
    let g = configured as u64;
    let base = g / n;
    let rem = g % n;
    let extra = if (self_rank as u64) < rem { 1 } else { 0 };
    (base + extra).max(1).min(u32::MAX as u64) as u32
}

/// Derive `(total_nodes, self_rank)` deterministically from the set of live
/// instance IDs reported by `boom_state::registry::live_instances`.
///
/// Guarantees `self_id` is included, deduplicates, and sorts lexicographically
/// so every node in the cluster computes the same partition independently.
pub fn resolve_cluster_topology(
    live_instance_ids: &[String],
    self_id: &str,
) -> (usize, usize) {
    let mut ids: Vec<&str> = live_instance_ids
        .iter()
        .map(|s| s.as_str())
        .filter(|s| !s.is_empty())
        .collect();
    if !self_id.is_empty() {
        ids.push(self_id);
    }
    ids.sort_unstable();
    ids.dedup();
    if ids.is_empty() {
        return (1, 0);
    }
    let total = ids.len();
    let rank = ids.binary_search(&self_id).unwrap_or(0);
    (total, rank)
}

/// Error returned when flow control acquire fails.
#[derive(Debug)]
pub enum FlowControlError {
    /// Timed out waiting in the queue.
    Timeout {
        deployment_id: String,
        waiters: usize,
        /// Wall-clock time this request spent in the queue before timing
        /// out. Surfaced to audit logs as `queue_wait_ms` so operators can
        /// distinguish "timed out after a long wait" from "timed out
        /// immediately under burst load".
        waited: Duration,
    },
    /// No slot configured for this deployment (pass-through).
    NoSlot,
    /// Request context alone exceeds max_context — can never be dispatched.
    ContextExceeded {
        deployment_id: String,
        context_chars: u64,
        max_context: u64,
    },
}

/// Per-deployment queued waiter info for dashboard visibility.
#[derive(Debug, Clone)]
pub struct QueuedWaiterStat {
    pub deployment_id: String,
    pub waiters: Vec<QueuedWaiterEntry>,
}

/// A single queued waiter's info.
#[derive(Debug, Clone)]
pub struct QueuedWaiterEntry {
    pub key_alias: Option<String>,
    pub is_vip: bool,
}

/// Per-deployment dispatched key breakdown for dashboard visibility.
#[derive(Debug, Clone)]
pub struct DispatchedKeyStat {
    pub deployment_id: String,
    pub keys: Vec<DispatchedKeyEntry>,
}

/// A single dispatched request's key info.
#[derive(Debug, Clone)]
pub struct DispatchedKeyEntry {
    pub key_alias: String,
    pub is_vip: bool,
}

/// Internal: reverse-index entry for O(K) per-key lookup.
#[derive(Debug, Clone)]
struct KeyRequestRef {
    deployment_id: String,
    request_id: u64,
}

fn remove_key_ref(
    index: &DashMap<String, Vec<KeyRequestRef>>,
    key_hash: &str,
    deployment_id: &str,
    request_id: u64,
) {
    if let Some(mut refs) = index.get_mut(key_hash) {
        let before = refs.len();
        refs.retain(|r| !(r.deployment_id == deployment_id && r.request_id == request_id));
        if refs.len() == before {
            return;
        }
        if refs.is_empty() {
            drop(refs);
            index.remove(key_hash);
        }
    }
}

// ═══════════════════════════════════════════════════════════
// Per-user request status (for personal dashboard)
// ═══════════════════════════════════════════════════════════

/// Snapshot of a single request's status from a user's perspective.
#[derive(Debug, Clone)]
pub struct UserRequestStatus {
    pub model: String,
    pub deployment_id: String,
    pub status: UserRequestStage,
    pub wait_time_secs: f64,
    pub is_vip: bool,
}

/// Whether a request is waiting or already processing.
#[derive(Debug, Clone)]
pub enum UserRequestStage {
    /// Waiting in flow control queue; `ahead` is the precise count of
    /// requests that will be dispatched before this one.
    Waiting { ahead: usize },
    /// Dispatched to upstream.
    Processing {
        /// Deployment's current in-flight request count.
        parallel_count: u32,
        /// Seconds since this request was dispatched to upstream.
        processing_secs: f64,
    },
}

// ═══════════════════════════════════════════════════════════
// Internal types
// ═══════════════════════════════════════════════════════════

/// All state for a single deployment's flow control slot.
///
/// The queue remains the source of truth; `waiting_count` and
/// `total_context_chars` are maintained exclusively through `SlotInner`'s
/// mutation primitives (`push_waiting`, `mark_dispatched`, `remove_at`,
/// `remove_by_id`) so hot-path scheduling reads stay O(1) without counter drift.
struct SlotInner {
    /// Effective local max concurrent in-flight requests. 0 = unlimited.
    max_inflight: u32,
    /// Configured max_inflight before cluster splitting.
    configured_max_inflight: u32,
    /// Scope governing whether `configured_max_inflight` is split across nodes.
    inflight_scope: InflightScope,
    max_context: u64,
    vip_queue: VecDeque<QueuedRequest>,
    normal_queue: VecDeque<QueuedRequest>,
    /// O(1) count of entries with `dispatched == false` across both queues.
    waiting_count: u64,
    /// O(1) sum of `context_chars` across all entries (dispatched + waiting).
    total_context_chars: u64,
    next_id: u64,
}

impl SlotInner {
    fn queue_mut(&mut self, is_vip: bool) -> &mut VecDeque<QueuedRequest> {
        if is_vip {
            &mut self.vip_queue
        } else {
            &mut self.normal_queue
        }
    }

    fn push_waiting(&mut self, is_vip: bool, req: QueuedRequest) {
        debug_assert!(!req.dispatched);
        self.waiting_count += 1;
        self.total_context_chars = self.total_context_chars.saturating_add(req.context_chars);
        self.queue_mut(is_vip).push_back(req);
        self.debug_assert_counters();
    }

    /// Transition an undispatched entry at `idx` to dispatched and return its
    /// grant sender. Callers that observe a closed receiver should remove the
    /// entry via `remove_at`.
    fn mark_dispatched(
        &mut self,
        is_vip: bool,
        idx: usize,
    ) -> tokio::sync::oneshot::Sender<()> {
        let sender = {
            let entry = &mut self.queue_mut(is_vip)[idx];
            debug_assert!(!entry.dispatched);
            entry.dispatched = true;
            entry.dispatched_at = Some(Instant::now());
            entry.grant.take().unwrap()
        };
        self.waiting_count -= 1;
        self.debug_assert_counters();
        sender
    }

    fn remove_at(&mut self, is_vip: bool, idx: usize) -> QueuedRequest {
        let removed = self.queue_mut(is_vip).remove(idx).unwrap();
        if !removed.dispatched {
            self.waiting_count -= 1;
        }
        self.total_context_chars = self
            .total_context_chars
            .saturating_sub(removed.context_chars);
        self.debug_assert_counters();
        removed
    }

    fn remove_by_id(&mut self, is_vip: bool, request_id: u64) -> bool {
        let idx = {
            let q = if is_vip {
                &self.vip_queue
            } else {
                &self.normal_queue
            };
            q.iter().position(|r| r.id == request_id)
        };
        if let Some(idx) = idx {
            self.remove_at(is_vip, idx);
            true
        } else {
            false
        }
    }

    fn debug_assert_counters(&self) {
        debug_assert_eq!(
            self.waiting_count,
            self.vip_queue
                .iter()
                .chain(self.normal_queue.iter())
                .filter(|r| !r.dispatched)
                .count() as u64
        );
        debug_assert_eq!(
            self.total_context_chars,
            self.vip_queue
                .iter()
                .chain(self.normal_queue.iter())
                .fold(0u64, |acc, r| acc.saturating_add(r.context_chars))
        );
    }
}

/// A request in the flow control queue.
struct QueuedRequest {
    id: u64,
    context_chars: u64,
    key_alias: Option<String>,
    /// Resolved model name for display.
    model: Option<String>,
    /// When this request entered the flow control queue.
    enqueued_at: Instant,
    /// When this request was dispatched to upstream (set on dispatch).
    dispatched_at: Option<Instant>,
    /// `false` = waiting in queue, `true` = dispatched (in-flight).
    dispatched: bool,
    /// Oneshot sender — taken and fired when dispatched.
    grant: Option<tokio::sync::oneshot::Sender<()>>,
}

// ═══════════════════════════════════════════════════════════
// AcquireCleanup — RAII guard for cancellation safety
// ═══════════════════════════════════════════════════════════

/// When the acquire future is cancelled (client disconnect), this Drop
/// removes the request from the queue. If it was already dispatched,
/// removal frees the slot — dispatch is re-triggered to fill it.
/// No counter to leak — removing from the queue IS the rollback.
struct AcquireCleanup {
    request_id: u64,
    deployment_id: String,
    is_vip: bool,
    key_hash: Option<String>,
    slots: Arc<DashMap<String, FlowControlSlot>>,
    key_index: Arc<DashMap<String, Vec<KeyRequestRef>>>,
    consumed: bool,
}

impl Drop for AcquireCleanup {
    fn drop(&mut self) {
        if self.consumed {
            return;
        }
        let slot = match self.slots.get(&self.deployment_id) {
            Some(s) => s,
            None => return,
        };
        let mut inner = slot.inner.lock().unwrap();
        if inner.remove_by_id(self.is_vip, self.request_id) {
            FlowControlSlot::dispatch(&mut inner);
        }
        if let Some(ref kh) = self.key_hash {
            remove_key_ref(&self.key_index, kh, &self.deployment_id, self.request_id);
        }
    }
}

// ═══════════════════════════════════════════════════════════
// FlowControlSlot
// ═══════════════════════════════════════════════════════════

struct FlowControlSlot {
    inner: std::sync::Mutex<SlotInner>,
}

impl FlowControlSlot {
    /// Count in-flight requests and sum their context.
    fn inflight_stats(inner: &SlotInner) -> (u32, u64) {
        inner
            .vip_queue
            .iter()
            .chain(inner.normal_queue.iter())
            .filter(|r| r.dispatched)
            .fold((0u32, 0u64), |(cnt, ctx), r| {
                (cnt + 1, ctx + r.context_chars)
            })
    }

    /// Greedily dispatch waiting requests to fill available capacity.
    ///
    /// Scans each queue for the first non-dispatched request that fits,
    /// skipping entries that temporarily don't fit (current load too high).
    /// Since oversized requests (context > max_context) are rejected at
    /// enqueue time, every queued request WILL eventually fit when load drops.
    /// VIP queue always tried first.
    fn dispatch(inner: &mut SlotInner) {
        loop {
            let (inflight, used_ctx) = Self::inflight_stats(inner);
            if inner.max_inflight > 0 && inflight >= inner.max_inflight {
                break;
            }

            if Self::try_dispatch_fitting(inner, used_ctx, true) {
                continue;
            }
            if Self::try_dispatch_fitting(inner, used_ctx, false) {
                continue;
            }
            break;
        }
    }

    /// Scan a queue and dispatch the first waiting request that fits.
    /// Also cleans up cancelled requests (grant sender already dropped).
    fn try_dispatch_fitting(inner: &mut SlotInner, used_ctx: u64, vip: bool) -> bool {
        let mut idx = 0;
        loop {
            let (dispatched, has_grant, context_chars) = {
                let queue = if vip {
                    &inner.vip_queue
                } else {
                    &inner.normal_queue
                };
                if idx >= queue.len() {
                    break;
                }
                let req = &queue[idx];
                (req.dispatched, req.grant.is_some(), req.context_chars)
            };

            if dispatched {
                idx += 1;
                continue;
            }

            // Check if grant sender is still alive (client connected).
            if !has_grant {
                inner.remove_at(vip, idx);
                continue;
            }

            // Context check: skip if current load + this request exceeds budget.
            // Safe to skip because enqueue-time check guarantees context <= max_context,
            // so this request WILL fit when load drops.
            if inner.max_context > 0 && used_ctx + context_chars > inner.max_context {
                idx += 1;
                continue;
            }

            // Dispatch: mark in-flight and notify waiter.
            let sender = inner.mark_dispatched(vip, idx);
            if sender.send(()).is_err() {
                inner.remove_at(vip, idx);
                continue;
            }
            return true;
        }

        false
    }

    /// Calculate the precise number of requests ahead of `request_id`.
    ///
    /// For VIP requests: counts non-dispatched VIP entries before it.
    /// For Normal requests: counts ALL VIP waiting (they dispatch first)
    /// plus non-dispatched normal entries before it.
    fn position_for(inner: &SlotInner, request_id: u64, is_vip: bool) -> usize {
        if is_vip {
            let mut ahead = 0;
            for req in &inner.vip_queue {
                if req.id == request_id {
                    break;
                }
                if !req.dispatched {
                    ahead += 1;
                }
            }
            ahead
        } else {
            // All VIP waiting always go first.
            let vip_waiting = inner.vip_queue.iter().filter(|r| !r.dispatched).count();
            let mut ahead = vip_waiting;
            for req in &inner.normal_queue {
                if req.id == request_id {
                    break;
                }
                if !req.dispatched {
                    ahead += 1;
                }
            }
            ahead
        }
    }
}

// ═══════════════════════════════════════════════════════════
// FlowController
// ═══════════════════════════════════════════════════════════

pub struct FlowController {
    slots: Arc<DashMap<String, FlowControlSlot>>,
    /// Reverse index: key_hash → list of (deployment_id, request_id).
    /// Enables O(K) lookup in get_key_request_status.
    key_index: Arc<DashMap<String, Vec<KeyRequestRef>>>,
    /// Active cluster membership `(total_nodes, self_rank)`, updated by the
    /// instance registry watcher in `boom-main`. Defaults to `(1, 0)`.
    topology: std::sync::RwLock<(usize, usize)>,
}

impl FlowController {
    pub fn new() -> Self {
        Self {
            slots: Arc::new(DashMap::new()),
            key_index: Arc::new(DashMap::new()),
            topology: std::sync::RwLock::new((1, 0)),
        }
    }

    /// Current `(total_nodes, self_rank)` view used for `InflightScope::Cluster`
    /// local quota computation.
    pub fn cluster_topology(&self) -> (usize, usize) {
        *self.topology.read().unwrap()
    }

    /// Update the active cluster topology and recompute effective local limits
    /// for every `InflightScope::Cluster` slot.
    ///
    /// Returns `true` if `(total_nodes, self_rank)` changed. When a slot's
    /// effective limit increases (e.g. after a peer instance scales down),
    /// queued waiters are dispatched immediately.
    pub fn update_cluster_topology(&self, live_instance_ids: &[String], self_id: &str) -> bool {
        let new_topo = resolve_cluster_topology(live_instance_ids, self_id);
        // Hold the write lock across the slot sweep (lock order: topology ->
        // slots -> slot.inner; hot-path acquire/drop never touch topology).
        // This serializes topology updates against concurrent `ensure_slot`
        // calls so a stale topology snapshot can never be written back after
        // a topology change.
        let mut topo = self.topology.write().unwrap();
        if *topo == new_topo {
            return false;
        }
        *topo = new_topo;
        let (total_nodes, self_rank) = new_topo;
        for entry in self.slots.iter() {
            let mut inner = entry.value().inner.lock().unwrap();
            if inner.inflight_scope != InflightScope::Cluster {
                continue;
            }
            let effective = compute_local_inflight(
                inner.configured_max_inflight,
                inner.inflight_scope,
                total_nodes,
                self_rank,
            );
            let prev = inner.max_inflight;
            if effective != prev {
                inner.max_inflight = effective;
                if effective == 0 || effective > prev {
                    FlowControlSlot::dispatch(&mut inner);
                }
            }
        }
        true
    }

    pub fn ensure_slot(&self, deployment_id: &str, config: &FlowControlConfig) {
        if config.max_inflight == 0 && config.max_context == 0 {
            self.slots.remove(deployment_id);
            return;
        }

        // Hold the topology read lock across slot creation/update so
        // `update_cluster_topology` (which holds the write lock) cannot
        // interleave and get overwritten with a stale-topology quota.
        let topo = self.topology.read().unwrap();
        let (total_nodes, self_rank) = *topo;
        let effective_inflight = compute_local_inflight(
            config.max_inflight,
            config.inflight_scope,
            total_nodes,
            self_rank,
        );

        let mut created = false;
        let slot = self
            .slots
            .entry(deployment_id.to_string())
            .or_insert_with(|| {
                created = true;
                FlowControlSlot {
                    inner: std::sync::Mutex::new(SlotInner {
                        max_inflight: effective_inflight,
                        configured_max_inflight: config.max_inflight,
                        inflight_scope: config.inflight_scope,
                        max_context: config.max_context,
                        vip_queue: VecDeque::new(),
                        normal_queue: VecDeque::new(),
                        waiting_count: 0,
                        total_context_chars: 0,
                        next_id: 0,
                    }),
                }
            });

        if !created {
            let mut inner = slot.inner.lock().unwrap();
            let prev_inflight = inner.max_inflight;
            let prev_context = inner.max_context;
            inner.configured_max_inflight = config.max_inflight;
            inner.inflight_scope = config.inflight_scope;
            inner.max_inflight = effective_inflight;
            inner.max_context = config.max_context;
            let inflight_raised = (effective_inflight == 0 && prev_inflight > 0)
                || effective_inflight > prev_inflight;
            let context_raised = (config.max_context == 0 && prev_context > 0)
                || config.max_context > prev_context;
            if inflight_raised || context_raised {
                FlowControlSlot::dispatch(&mut inner);
            }
        }
        drop(slot);
        drop(topo);
    }

    pub fn remove_slot(&self, deployment_id: &str) {
        self.slots.remove(deployment_id);
    }

    pub fn retain_slots(&self, active_ids: &[String]) {
        self.slots.retain(|id, _| active_ids.contains(id));
    }

    pub async fn acquire(
        &self,
        deployment_id: &str,
        context_chars: u64,
        timeout: Duration,
        is_vip: bool,
        key_alias: Option<String>,
        key_hash: Option<String>,
        model: Option<String>,
    ) -> Result<FlowControlGuard, FlowControlError> {
        let slot = match self.slots.get(deployment_id) {
            Some(s) => s,
            None => return Err(FlowControlError::NoSlot),
        };

        let (grant_tx, grant_rx) = tokio::sync::oneshot::channel();
        let request_id: u64;
        // Recorded before entering the slot lock so it's visible across
        // all return paths (success / race-dispatched / timeout) — the
        // audit log needs the true wait even when the grant fires via a
        // timeout race path.
        let enqueued_at = Instant::now();

        {
            let mut inner = slot.inner.lock().unwrap();

            // Reject immediately if request alone exceeds max_context (can never fit).
            if inner.max_context > 0 && context_chars > inner.max_context {
                return Err(FlowControlError::ContextExceeded {
                    deployment_id: deployment_id.to_string(),
                    context_chars,
                    max_context: inner.max_context,
                });
            }

            request_id = inner.next_id;
            inner.next_id += 1;

            let req = QueuedRequest {
                id: request_id,
                context_chars,
                key_alias,
                model,
                enqueued_at,
                dispatched_at: None,
                dispatched: false,
                grant: Some(grant_tx),
            };

            inner.push_waiting(is_vip, req);

            FlowControlSlot::dispatch(&mut inner);
        }
        drop(slot);

        // Populate reverse index if key_hash is available.
        if let Some(ref kh) = key_hash {
            self.key_index
                .entry(kh.clone())
                .or_default()
                .push(KeyRequestRef {
                    deployment_id: deployment_id.to_string(),
                    request_id,
                });
        }

        let mut cleanup = AcquireCleanup {
            request_id,
            deployment_id: deployment_id.to_string(),
            is_vip,
            key_hash: key_hash.clone(),
            slots: self.slots.clone(),
            key_index: self.key_index.clone(),
            consumed: false,
        };

        match tokio::time::timeout(timeout, grant_rx).await {
            Ok(Ok(())) => {
                cleanup.consumed = true;
                // Read dispatched_at back from the queue — `dispatch()` set
                // it just before firing the grant. We snapshot under the slot
                // lock so the value is consistent with the queue mutation
                // that released us.
                let dispatched_at = self.slots.get(deployment_id).and_then(|slot| {
                    let inner = slot.inner.lock().unwrap();
                    let queue = if is_vip {
                        &inner.vip_queue
                    } else {
                        &inner.normal_queue
                    };
                    queue
                        .iter()
                        .find(|r| r.id == request_id)
                        .and_then(|r| r.dispatched_at)
                });
                Ok(FlowControlGuard {
                    slots: self.slots.clone(),
                    deployment_id: deployment_id.to_string(),
                    request_id,
                    is_vip,
                    key_hash,
                    key_index: self.key_index.clone(),
                    enqueued_at,
                    dispatched_at,
                })
            }
            Ok(Err(_)) => {
                cleanup.consumed = true;
                Err(FlowControlError::NoSlot)
            }
            Err(_) => {
                // Timeout — check if already dispatched (race: dispatch fired
                // as the timeout expired). Snapshot dispatched_at in the same
                // critical section so we have a consistent view.
                let (already_dispatched, snapshot_dispatched_at) = {
                    let slot = self.slots.get(deployment_id);
                    match slot {
                        Some(slot) => {
                            let mut inner = slot.inner.lock().unwrap();
                            let found = {
                                let queue = if is_vip {
                                    &inner.vip_queue
                                } else {
                                    &inner.normal_queue
                                };
                                queue
                                    .iter()
                                    .position(|r| r.id == request_id)
                                    .map(|idx| (idx, queue[idx].dispatched, queue[idx].dispatched_at))
                            };
                            match found {
                                Some((idx, dispatched, dispatched_at)) => {
                                    if dispatched {
                                        (true, dispatched_at)
                                    } else {
                                        inner.remove_at(is_vip, idx);
                                        (false, None)
                                    }
                                }
                                None => (true, None),
                            }
                        }
                        None => (false, None),
                    }
                };

                if already_dispatched {
                    cleanup.consumed = true;
                    Ok(FlowControlGuard {
                        slots: self.slots.clone(),
                        deployment_id: deployment_id.to_string(),
                        request_id,
                        is_vip,
                        key_hash,
                        key_index: self.key_index.clone(),
                        enqueued_at,
                        dispatched_at: snapshot_dispatched_at,
                    })
                } else {
                    cleanup.consumed = true;
                    if let Some(ref kh) = key_hash {
                        remove_key_ref(&self.key_index, kh, deployment_id, request_id);
                    }
                    // For a timed-out request that never dispatched,
                    // `waited` is the time from enqueue to timeout. The
                    // caller's deadline equals `timeout`, but `enqueued_at`
                    // is when the request actually entered the queue (after
                    // lock acquisition), so the gap is the true wait.
                    let waited = enqueued_at.elapsed();
                    Err(FlowControlError::Timeout {
                        deployment_id: deployment_id.to_string(),
                        waiters: self.total_waiters_for(deployment_id),
                        waited,
                    })
                }
            }
        }
    }

    fn total_waiters_for(&self, deployment_id: &str) -> usize {
        match self.slots.get(deployment_id) {
            Some(slot) => slot.inner.lock().unwrap().waiting_count as usize,
            None => 0,
        }
    }

    pub fn periodic_dispatch(&self) {
        for r in self.slots.iter() {
            let mut inner = r.value().inner.lock().unwrap();
            FlowControlSlot::dispatch(&mut inner);
        }
    }

    /// Total waiting requests (normal + VIP) across all deployment slots.
    /// Zero-allocation O(1)-per-slot alternative to [`Self::get_stats`] for 1 Hz
    /// pressure sampling.
    pub fn total_waiting(&self) -> usize {
        self.slots
            .iter()
            .map(|r| r.value().inner.lock().unwrap().waiting_count as usize)
            .sum()
    }

    pub fn get_stats(&self) -> Vec<FlowControlStat> {
        self.slots
            .iter()
            .map(|r| {
                let inner = r.value().inner.lock().unwrap();
                let (inflight, context) = FlowControlSlot::inflight_stats(&inner);
                let vip_waiting = inner.vip_queue.iter().filter(|r| !r.dispatched).count();
                let normal_waiting = inner.normal_queue.iter().filter(|r| !r.dispatched).count();
                FlowControlStat {
                    deployment_id: r.key().clone(),
                    current_inflight: inflight,
                    current_context: context,
                    waiters: normal_waiting,
                    vip_waiters: vip_waiting,
                    max_inflight: inner.max_inflight,
                    configured_max_inflight: inner.configured_max_inflight,
                    inflight_scope: inner.inflight_scope,
                    max_context: inner.max_context,
                }
            })
            .collect()
    }

    pub fn get_queued_waiters(&self) -> Vec<QueuedWaiterStat> {
        self.slots
            .iter()
            .map(|r| {
                let inner = r.value().inner.lock().unwrap();
                let mut entries: Vec<QueuedWaiterEntry> = inner
                    .vip_queue
                    .iter()
                    .filter(|r| !r.dispatched)
                    .map(|r| QueuedWaiterEntry {
                        key_alias: r.key_alias.clone(),
                        is_vip: true,
                    })
                    .collect();
                entries.extend(
                    inner
                        .normal_queue
                        .iter()
                        .filter(|r| !r.dispatched)
                        .map(|r| QueuedWaiterEntry {
                            key_alias: r.key_alias.clone(),
                            is_vip: false,
                        }),
                );
                QueuedWaiterStat {
                    deployment_id: r.key().clone(),
                    waiters: entries,
                }
            })
            .collect()
    }

    /// Per-deployment key breakdown for dispatched (in-flight) requests.
    pub fn get_dispatched_keys(&self) -> Vec<DispatchedKeyStat> {
        self.slots
            .iter()
            .map(|r| {
                let inner = r.value().inner.lock().unwrap();
                let vip_keys: Vec<DispatchedKeyEntry> = inner
                    .vip_queue
                    .iter()
                    .filter(|r| r.dispatched)
                    .filter_map(|r| {
                        r.key_alias.as_ref().map(|alias| DispatchedKeyEntry {
                            key_alias: alias.clone(),
                            is_vip: true,
                        })
                    })
                    .collect();
                let normal_keys: Vec<DispatchedKeyEntry> = inner
                    .normal_queue
                    .iter()
                    .filter(|r| r.dispatched)
                    .filter_map(|r| {
                        r.key_alias.as_ref().map(|alias| DispatchedKeyEntry {
                            key_alias: alias.clone(),
                            is_vip: false,
                        })
                    })
                    .collect();
                let mut keys = vip_keys;
                keys.extend(normal_keys);
                DispatchedKeyStat {
                    deployment_id: r.key().clone(),
                    keys,
                }
            })
            .collect()
    }

    /// Query all active (queued + processing) requests for a specific key.
    ///
    /// Uses the reverse index for O(K) lookup where K is the number of
    /// active requests for this key, instead of scanning all deployment slots.
    pub fn get_key_request_status(&self, key_hash: &str) -> Vec<UserRequestStatus> {
        // Snapshot the index entries to avoid holding the index lock while accessing slots.
        let refs: Vec<KeyRequestRef> = match self.key_index.get(key_hash) {
            Some(r) => r.value().clone(),
            None => return Vec::new(),
        };

        let mut results = Vec::new();
        let mut stale_refs = Vec::new();

        for kr in &refs {
            let slot = match self.slots.get(&kr.deployment_id) {
                Some(s) => s,
                None => {
                    stale_refs.push(kr.clone());
                    continue;
                }
            };
            let inner = slot.inner.lock().unwrap();
            let (inflight, _ctx) = FlowControlSlot::inflight_stats(&inner);

            // Find the request by ID in either queue.
            let found = inner
                .vip_queue
                .iter()
                .chain(inner.normal_queue.iter())
                .find(|r| r.id == kr.request_id);

            match found {
                Some(req) => {
                    let is_vip = inner.vip_queue.iter().any(|r| r.id == kr.request_id);
                    results.push(Self::build_user_status(
                        req,
                        &kr.deployment_id,
                        is_vip,
                        inflight,
                        &inner,
                    ));
                }
                None => stale_refs.push(kr.clone()),
            }
        }

        // Lazily clean up stale index entries.
        if !stale_refs.is_empty() {
            if let Some(mut entries) = self.key_index.get_mut(key_hash) {
                for kr in &stale_refs {
                    entries.retain(|r| {
                        !(r.deployment_id == kr.deployment_id && r.request_id == kr.request_id)
                    });
                }
                if entries.is_empty() {
                    drop(entries);
                    self.key_index.remove(key_hash);
                }
            }
        }

        results
    }

    fn build_user_status(
        req: &QueuedRequest,
        deployment_id: &str,
        is_vip: bool,
        inflight: u32,
        inner: &SlotInner,
    ) -> UserRequestStatus {
        let wait_time = req.enqueued_at.elapsed().as_secs_f64();
        let stage = if req.dispatched {
            let processing_secs = req
                .dispatched_at
                .map(|t| t.elapsed().as_secs_f64())
                .unwrap_or(0.0);
            UserRequestStage::Processing {
                parallel_count: inflight,
                processing_secs,
            }
        } else {
            let ahead = FlowControlSlot::position_for(inner, req.id, is_vip);
            UserRequestStage::Waiting { ahead }
        };

        UserRequestStatus {
            model: req.model.clone().unwrap_or_default(),
            deployment_id: deployment_id.to_string(),
            status: stage,
            wait_time_secs: wait_time,
            is_vip,
        }
    }
}

impl Default for FlowController {
    fn default() -> Self {
        Self::new()
    }
}

impl DeploymentQueueInfo for FlowController {
    fn total_load(&self, deployment_id: &str) -> u64 {
        match self.slots.get(deployment_id) {
            Some(slot) => {
                let inner = slot.inner.lock().unwrap();
                inner.vip_queue.len() as u64 + inner.normal_queue.len() as u64
            }
            None => 0,
        }
    }

    fn max_capacity(&self, deployment_id: &str) -> u32 {
        self.slots
            .get(deployment_id)
            .map(|s| s.inner.lock().unwrap().max_inflight)
            .unwrap_or(0)
    }

    fn slot_snapshot(&self, deployment_id: &str) -> QueueSlotSnapshot {
        match self.slots.get(deployment_id) {
            Some(slot) => {
                let inner = slot.inner.lock().unwrap();
                QueueSlotSnapshot {
                    total_load: inner.vip_queue.len() as u64 + inner.normal_queue.len() as u64,
                    max_inflight: inner.max_inflight,
                    waiting: Some(inner.waiting_count),
                    max_context: inner.max_context,
                    total_context_chars: inner.total_context_chars,
                }
            }
            None => QueueSlotSnapshot::default(),
        }
    }
}

// ═══════════════════════════════════════════════════════════
// FlowControlGuard — RAII
// ═══════════════════════════════════════════════════════════

pub struct FlowControlGuard {
    slots: Arc<DashMap<String, FlowControlSlot>>,
    deployment_id: String,
    request_id: u64,
    is_vip: bool,
    key_hash: Option<String>,
    key_index: Arc<DashMap<String, Vec<KeyRequestRef>>>,
    /// When this request entered the flow control queue. Recorded so the
    /// caller can read [`wait_duration`] before moving the guard into a
    /// stream wrapper.
    enqueued_at: Instant,
    /// When this request was dispatched to upstream. Recorded by `acquire`
    /// before the grant fires. `None` only if dispatch happened via a
    /// path that bypassed the standard recording (e.g. timeout race where
    /// the request was dispatched just as the timeout fired).
    dispatched_at: Option<Instant>,
}

impl FlowControlGuard {
    /// Wall-clock time this request spent waiting in the flow control
    /// queue before being dispatched. Callers should read this **before**
    /// moving the guard into a stream wrapper (the guard gets consumed
    /// there).
    ///
    /// Returns `Duration::ZERO` for the rare race where `dispatched_at`
    /// was not recorded (e.g. timeout-then-dispatch race). The 0 is
    /// semantically honest: in that race the request was dispatched at
    /// roughly the same instant it was enqueued.
    pub fn wait_duration(&self) -> Duration {
        match self.dispatched_at {
            Some(d) => d.saturating_duration_since(self.enqueued_at),
            None => Duration::ZERO,
        }
    }
}

impl Drop for FlowControlGuard {
    fn drop(&mut self) {
        if let Some(slot) = self.slots.get(&self.deployment_id) {
            let mut inner = slot.inner.lock().unwrap();
            if inner.remove_by_id(self.is_vip, self.request_id) {
                FlowControlSlot::dispatch(&mut inner);
            }
        }
        if let Some(ref kh) = self.key_hash {
            remove_key_ref(&self.key_index, kh, &self.deployment_id, self.request_id);
        }
    }
}

// ═══════════════════════════════════════════════════════════
// FlowControlledStream — releases guard when stream ends
// ═══════════════════════════════════════════════════════════

pub struct FlowControlledStream<S> {
    inner: S,
    guard: Option<FlowControlGuard>,
}

impl<S> FlowControlledStream<S> {
    pub fn new(inner: S, guard: FlowControlGuard) -> Self {
        Self {
            inner,
            guard: Some(guard),
        }
    }

    pub fn passthrough(inner: S) -> Self {
        Self { inner, guard: None }
    }
}

impl<S: Stream + Unpin> Stream for FlowControlledStream<S> {
    type Item = S::Item;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let result = Pin::new(&mut self.inner).poll_next(cx);

        if matches!(result, Poll::Ready(None)) {
            self.guard.take();
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_fc(max_inflight: u32) -> FlowController {
        let fc = FlowController::new();
        fc.ensure_slot(
            "dep1",
            &FlowControlConfig {
                max_inflight,
                max_context: 0,
                inflight_scope: InflightScope::PerNode,
            },
        );
        fc
    }

    #[tokio::test]
    async fn test_acquire_basic() {
        // Single request: enqueues, dispatches immediately (max_inflight >= 1),
        // grant fires, guard drops cleanly.
        let fc = make_fc(1);
        let g = fc
            .acquire("dep1", 100, Duration::from_secs(5), false, None, None, None)
            .await;
        assert!(g.is_ok(), "first acquire should succeed immediately");
        drop(g.unwrap());

        // After drop, slot is free again — second acquire works.
        let g2 = fc
            .acquire("dep1", 100, Duration::from_secs(5), false, None, None, None)
            .await;
        assert!(g2.is_ok());
    }

    #[tokio::test]
    async fn test_acquire_timeout() {
        // max_inflight=1, first request holds the slot, second times out.
        let fc = make_fc(1);
        let _g1 = fc
            .acquire(
                "dep1",
                100,
                Duration::from_secs(60),
                false,
                None,
                None,
                None,
            )
            .await
            .unwrap();

        // Second request — very short timeout, should fail.
        let r = fc
            .acquire(
                "dep1",
                100,
                Duration::from_millis(50),
                false,
                None,
                None,
                None,
            )
            .await;
        assert!(matches!(r, Err(FlowControlError::Timeout { .. })));

        // Queue should be empty after timeout (request was removed).
        let stats = fc.get_stats();
        assert_eq!(
            stats[0].waiters, 0,
            "timed-out request must be removed from queue"
        );
    }

    #[tokio::test]
    async fn test_acquire_future_dropped_removes_from_queue() {
        // CORE TEST for principle 2: if the client disconnects (handler future
        // dropped) while waiting in the queue, the queued request MUST be
        // removed by AcquireCleanup::drop.
        //
        // We own the acquire future in an Option, poll it once to enqueue the
        // request, then take()+drop it — exactly what axum does when a handler
        // future is dropped on client disconnect.
        let fc = make_fc(1);
        // Hold the slot with a long-lived guard.
        let _g1 = fc
            .acquire(
                "dep1",
                100,
                Duration::from_secs(60),
                false,
                None,
                None,
                None,
            )
            .await
            .unwrap();

        // Create the acquire future, owned in an Option, pinned on the heap.
        let mut acquire_fut = Some(Box::pin(fc.acquire(
            "dep1",
            100,
            Duration::from_secs(60),
            false,
            None,
            None,
            None,
        )));

        // Poll once to ensure the request is enqueued.
        {
            let waker = futures::task::noop_waker();
            let mut cx = std::task::Context::from_waker(&waker);
            use std::future::Future;
            let fut = acquire_fut.as_mut().unwrap();
            let _ = fut.as_mut().poll(&mut cx);
        }

        // Verify the request is queued.
        let stats = fc.get_stats();
        assert_eq!(stats[0].waiters, 1, "request should be queued before drop");

        // Take the future out of the Option and drop it — simulates client
        // disconnect dropping the handler future.
        drop(acquire_fut.take().unwrap());

        // The queued request must be gone.
        let stats = fc.get_stats();
        assert_eq!(
            stats[0].waiters, 0,
            "dropped future must remove queued request (principle 2)"
        );
    }

    #[tokio::test]
    async fn test_vip_inserts_before_normal() {
        // VIP queue is dispatched entirely before normal queue.
        let fc = FlowController::new();
        fc.ensure_slot(
            "dep1",
            &FlowControlConfig {
                max_inflight: 1,
                max_context: 0,
                inflight_scope: InflightScope::PerNode,
            },
        );

        // Hold the slot.
        let g1 = fc
            .acquire(
                "dep1",
                100,
                Duration::from_secs(60),
                false,
                None,
                None,
                None,
            )
            .await
            .unwrap();

        // Enqueue a normal request first, then a VIP request.
        let normal_fut = fc.acquire(
            "dep1",
            100,
            Duration::from_secs(60),
            false,
            None,
            None,
            None,
        );
        let vip_fut = fc.acquire("dep1", 100, Duration::from_secs(60), true, None, None, None);
        tokio::pin!(normal_fut);
        tokio::pin!(vip_fut);

        // Poll both to enqueue.
        {
            let waker = futures::task::noop_waker();
            let mut cx = std::task::Context::from_waker(&waker);
            use std::future::Future;
            let _ = std::pin::Pin::new(&mut normal_fut).poll(&mut cx);
            let _ = std::pin::Pin::new(&mut vip_fut).poll(&mut cx);
        }

        let stats = fc.get_stats();
        assert_eq!(stats[0].waiters, 1, "1 normal waiting");
        assert_eq!(stats[0].vip_waiters, 1, "1 vip waiting");

        // Release the slot — dispatch should pick VIP first.
        drop(g1);
        fc.periodic_dispatch();

        let stats = fc.get_stats();
        assert_eq!(stats[0].vip_waiters, 0, "VIP should be dispatched first");
        assert_eq!(stats[0].waiters, 1, "normal still waiting");

        // Drain the VIP future to retrieve its guard and release the slot.
        {
            let waker = futures::task::noop_waker();
            let mut cx = std::task::Context::from_waker(&waker);
            use std::future::Future;
            let _ = std::pin::Pin::new(&mut vip_fut).poll(&mut cx);
        }
    }

    #[test]
    fn test_compute_local_inflight_splits_and_guards() {
        // PerNode ignores topology.
        assert_eq!(compute_local_inflight(60, InflightScope::PerNode, 3, 0), 60);
        assert_eq!(compute_local_inflight(60, InflightScope::PerNode, 3, 2), 60);

        // 0 means unlimited in both scopes.
        assert_eq!(compute_local_inflight(0, InflightScope::Cluster, 3, 0), 0);
        assert_eq!(compute_local_inflight(0, InflightScope::PerNode, 3, 0), 0);

        // Single node keeps full configured limit.
        assert_eq!(compute_local_inflight(60, InflightScope::Cluster, 1, 0), 60);

        // Even split: 60 / 3 = 20 on every node.
        for rank in 0..3 {
            assert_eq!(compute_local_inflight(60, InflightScope::Cluster, 3, rank), 20);
        }

        // Remainder split: 35 / 3 = 12, 12, 11 (sums to 35).
        assert_eq!(compute_local_inflight(35, InflightScope::Cluster, 3, 0), 12);
        assert_eq!(compute_local_inflight(35, InflightScope::Cluster, 3, 1), 12);
        assert_eq!(compute_local_inflight(35, InflightScope::Cluster, 3, 2), 11);

        // Degenerate case (configured < total_nodes): floor of 1 prevents collapsing to 0 (unlimited)
        // and prevents starving requests routed to higher-ranked nodes.
        assert_eq!(compute_local_inflight(2, InflightScope::Cluster, 3, 0), 1);
        assert_eq!(compute_local_inflight(2, InflightScope::Cluster, 3, 1), 1);
        assert_eq!(compute_local_inflight(2, InflightScope::Cluster, 3, 2), 1);
    }

    #[test]
    fn test_resolve_cluster_topology_deterministic() {
        let peers = vec![
            "node-c".to_string(),
            "node-a".to_string(),
            "node-b".to_string(),
            "node-a".to_string(),
        ];
        assert_eq!(resolve_cluster_topology(&peers, "node-a"), (3, 0));
        assert_eq!(resolve_cluster_topology(&peers, "node-b"), (3, 1));
        assert_eq!(resolve_cluster_topology(&peers, "node-c"), (3, 2));
        // Self missing from heartbeat table is still included deterministically.
        assert_eq!(resolve_cluster_topology(&peers, "node-0"), (4, 0));
        assert_eq!(resolve_cluster_topology(&[], "node-a"), (1, 0));
    }

    #[tokio::test]
    async fn test_cluster_topology_rescale_and_wake_waiters() {
        let fc = FlowController::new();
        fc.ensure_slot("dep-cluster", &FlowControlConfig {
            max_inflight: 3,
            max_context: 0,
            inflight_scope: InflightScope::Cluster,
        });
        fc.ensure_slot("dep-per-node", &FlowControlConfig {
            max_inflight: 3,
            max_context: 0,
            inflight_scope: InflightScope::PerNode,
        });

        // Scale up to 3 nodes -> cluster slot drops from 3 to 1, per_node stays 3.
        let three_nodes = vec!["n1".to_string(), "n2".to_string(), "n3".to_string()];
        assert!(fc.update_cluster_topology(&three_nodes, "n2"));
        // Calling again with identical topology is a no-op.
        assert!(!fc.update_cluster_topology(&three_nodes, "n2"));

        assert_eq!(fc.max_capacity("dep-cluster"), 1);
        assert_eq!(fc.max_capacity("dep-per-node"), 3);

        // Hold the 1 available local slot on dep-cluster, and queue a second request.
        let _g1 = fc
            .acquire("dep-cluster", 100, Duration::from_secs(5), false, None, None, None)
            .await
            .unwrap();

        let waiter_fut = fc.acquire("dep-cluster", 100, Duration::from_secs(5), false, None, None, None);
        tokio::pin!(waiter_fut);
        {
            let waker = futures::task::noop_waker();
            let mut cx = std::task::Context::from_waker(&waker);
            use std::future::Future;
            assert!(std::pin::Pin::new(&mut waiter_fut).poll(&mut cx).is_pending());
        }

        // Verify 1 waiter is queued.
        let stat = fc
            .get_stats()
            .into_iter()
            .find(|s| s.deployment_id == "dep-cluster")
            .unwrap();
        assert_eq!(stat.max_inflight, 1);
        assert_eq!(stat.configured_max_inflight, 3);
        assert_eq!(stat.inflight_scope, InflightScope::Cluster);
        assert_eq!(stat.waiters, 1);

        // Scale down to 1 node -> effective limit jumps from 1 to 3 and wakes the waiter immediately!
        assert!(fc.update_cluster_topology(&["n2".to_string()], "n2"));
        assert_eq!(fc.max_capacity("dep-cluster"), 3);

        let g2 = tokio::time::timeout(Duration::from_millis(200), waiter_fut)
            .await
            .expect("waiter should wake immediately on scale-down")
            .expect("waiter should acquire slot");
        drop(g2);
    }

    #[test]
    fn test_ensure_slot_and_topology_update_no_stale_overwrite() {
        let fc = Arc::new(FlowController::new());
        let fc_writer = fc.clone();
        let fc_topo = fc.clone();

        let t1 = std::thread::spawn(move || {
            for i in 0..500u32 {
                let cap = if i % 2 == 0 { 60 } else { 30 };
                fc_writer.ensure_slot(
                    "dep-race",
                    &FlowControlConfig {
                        max_inflight: cap,
                        max_context: 0,
                        inflight_scope: InflightScope::Cluster,
                    },
                );
            }
        });
        let t2 = std::thread::spawn(move || {
            let one = vec!["n1".to_string()];
            let three = vec!["n1".to_string(), "n2".to_string(), "n3".to_string()];
            for i in 0..500u32 {
                if i % 2 == 0 {
                    fc_topo.update_cluster_topology(&three, "n1");
                } else {
                    fc_topo.update_cluster_topology(&one, "n1");
                }
            }
        });

        t1.join().unwrap();
        t2.join().unwrap();

        let (total_nodes, self_rank) = fc.cluster_topology();
        let stat = fc
            .get_stats()
            .into_iter()
            .find(|s| s.deployment_id == "dep-race")
            .unwrap();
        let expected = compute_local_inflight(
            stat.configured_max_inflight,
            stat.inflight_scope,
            total_nodes,
            self_rank,
        );
        assert_eq!(
            stat.max_inflight, expected,
            "slot effective max_inflight must always agree with current topology"
        );
    }

    #[tokio::test]
    async fn test_total_waiting_counts_only_undispatched_across_slots() {
        let fc = Arc::new(FlowController::new());
        assert_eq!(fc.total_waiting(), 0);

        let cfg = FlowControlConfig {
            max_inflight: 1,
            max_context: 0,
            inflight_scope: InflightScope::PerNode,
        };
        fc.ensure_slot("dep-a", &cfg);
        fc.ensure_slot("dep-b", &cfg);

        // Occupy both slots (dispatched, not waiting).
        let guard_a = fc
            .acquire("dep-a", 0, Duration::from_secs(5), false, None, None, None)
            .await
            .unwrap();
        let guard_b = fc
            .acquire("dep-b", 0, Duration::from_secs(5), false, None, None, None)
            .await
            .unwrap();
        assert_eq!(fc.total_waiting(), 0);

        // Spawn 2 waiters on dep-a (1 normal + 1 VIP) and 1 normal waiter on dep-b.
        let fc1 = fc.clone();
        let w1 = tokio::spawn(async move {
            fc1.acquire("dep-a", 0, Duration::from_secs(5), false, None, None, None)
                .await
        });
        let fc2 = fc.clone();
        let w2 = tokio::spawn(async move {
            fc2.acquire("dep-a", 0, Duration::from_secs(5), true, None, None, None)
                .await
        });
        let fc3 = fc.clone();
        let w3 = tokio::spawn(async move {
            fc3.acquire("dep-b", 0, Duration::from_secs(5), false, None, None, None)
                .await
        });

        // Wait until all 3 waiters have entered the queues.
        for _ in 0..100 {
            if fc.total_waiting() == 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(fc.total_waiting(), 3);
        let stats_sum: usize = fc
            .get_stats()
            .iter()
            .map(|s| s.waiters + s.vip_waiters)
            .sum();
        assert_eq!(fc.total_waiting(), stats_sum);

        // Release both in-flight slots; VIP on dep-a and normal on dep-b dispatch,
        // leaving 1 waiter on dep-a.
        drop(guard_a);
        drop(guard_b);
        let g2 = w2.await.unwrap().unwrap();
        let g3 = w3.await.unwrap().unwrap();
        assert_eq!(fc.total_waiting(), 1);

        drop(g2);
        drop(g3);
        let g1 = w1.await.unwrap().unwrap();
        assert_eq!(fc.total_waiting(), 0);
        drop(g1);
    }

    #[tokio::test]
    async fn test_slot_snapshot_o1_counters_across_lifecycle() {
        let fc = Arc::new(FlowController::new());
        fc.ensure_slot(
            "dep-a",
            &FlowControlConfig {
                max_inflight: 2,
                max_context: 100_000,
                ..Default::default()
            },
        );

        // 1. Two dispatched permits (30k + 40k context) → waiting = Some(0).
        let g1 = fc
            .acquire("dep-a", 30_000, Duration::from_secs(5), false, None, None, None)
            .await
            .unwrap();
        let g2 = fc
            .acquire("dep-a", 40_000, Duration::from_secs(5), false, None, None, None)
            .await
            .unwrap();
        let snap = fc.slot_snapshot("dep-a");
        assert_eq!(snap.total_load, 2);
        assert_eq!(snap.max_inflight, 2);
        assert_eq!(snap.waiting, Some(0));
        assert_eq!(snap.max_context, 100_000);
        assert_eq!(snap.total_context_chars, 70_000);

        // 2. Dynamic quota shrink (max_inflight 2 -> 1): 2 remain in-flight,
        //    real waiting MUST stay Some(0) (never fabricated as 1).
        fc.ensure_slot(
            "dep-a",
            &FlowControlConfig {
                max_inflight: 1,
                max_context: 100_000,
                ..Default::default()
            },
        );
        let snap_shrunk = fc.slot_snapshot("dep-a");
        assert_eq!(snap_shrunk.total_load, 2);
        assert_eq!(snap_shrunk.max_inflight, 1);
        assert_eq!(snap_shrunk.waiting, Some(0));

        // 3. Enqueue a waiter that times out and another waiter that gets cancelled.
        let fc_to = fc.clone();
        let timeout_task = tokio::spawn(async move {
            fc_to
                .acquire(
                    "dep-a",
                    10_000,
                    Duration::from_millis(40),
                    false,
                    None,
                    None,
                    None,
                )
                .await
        });
        let fc_cancel = fc.clone();
        let cancel_task = tokio::spawn(async move {
            fc_cancel
                .acquire("dep-a", 20_000, Duration::from_secs(5), true, None, None, None)
                .await
        });
        for _ in 0..50 {
            if fc.slot_snapshot("dep-a").waiting == Some(2) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        let snap_q = fc.slot_snapshot("dep-a");
        assert_eq!(snap_q.waiting, Some(2));
        assert_eq!(snap_q.total_context_chars, 100_000);

        // Cancel VIP waiter and wait for normal waiter to time out.
        cancel_task.abort();
        let _ = cancel_task.await;
        let timeout_res = timeout_task.await.unwrap();
        assert!(matches!(timeout_res, Err(FlowControlError::Timeout { .. })));

        // Both removed cleanly: counters return to exact in-flight state.
        let snap_after = fc.slot_snapshot("dep-a");
        assert_eq!(snap_after.total_load, 2);
        assert_eq!(snap_after.waiting, Some(0));
        assert_eq!(snap_after.total_context_chars, 70_000);

        // Release both guards → everything drains to 0.
        drop(g1);
        drop(g2);
        let snap_empty = fc.slot_snapshot("dep-a");
        assert_eq!(snap_empty.total_load, 0);
        assert_eq!(snap_empty.waiting, Some(0));
        assert_eq!(snap_empty.total_context_chars, 0);
    }
}
