use boom_core::provider::{DeploymentQueueInfo, Provider};
use std::sync::Arc;

use crate::inflight::InFlightTracker;

/// Select the candidate with the fewest total load (in-flight + queued).
pub fn select_lowest_load(
    tracker: &InFlightTracker,
    queue_info: &Option<Arc<dyn DeploymentQueueInfo>>,
    model: &str,
    candidates: &[Arc<dyn Provider>],
) -> Option<Arc<dyn Provider>> {
    let (_min_load, provider) = min_load_candidate(tracker, queue_info, model, candidates);
    Some(provider)
}

/// Find the candidate with the lowest total load (O(1) per candidate).
pub fn min_load_candidate(
    tracker: &InFlightTracker,
    queue_info: &Option<Arc<dyn DeploymentQueueInfo>>,
    model: &str,
    candidates: &[Arc<dyn Provider>],
) -> (u64, Arc<dyn Provider>) {
    let mut best = candidates[0].clone();
    let mut best_load = u64::MAX;

    for candidate in candidates {
        let load = deployment_load(tracker, queue_info, model, candidate.as_ref());

        if load < best_load {
            best_load = load;
            best = candidate.clone();
        }
    }

    (best_load, best)
}

/// Rebalance decision: should the preferred candidate hand off to the
/// least-loaded one? True when the preferred's load_pct exceeds the minimum
/// by more than `threshold` (all in 0..100 percentage points). Shared by
/// kvc_aware (per-request, at scoring stage) and key_affinity (per-key
/// migration) so both use identical rebalance semantics.
pub fn should_rebalance(preferred_load: u64, min_load: u64, threshold: u64) -> bool {
    preferred_load > min_load.saturating_add(threshold)
}

/// Select the candidate with the lowest effective load (`load_pct`) among
/// candidates whose `max_context` can fit `input_chars`. If every candidate's
/// `max_context` is smaller than `input_chars`, falls back to the lowest
/// `load_pct` overall so flow control returns an explicit `ContextExceeded`.
pub fn select_lowest_load_for_context(
    tracker: &InFlightTracker,
    queue_info: &Option<Arc<dyn DeploymentQueueInfo>>,
    model: &str,
    candidates: &[Arc<dyn Provider>],
    input_chars: u64,
) -> Option<Arc<dyn Provider>> {
    if candidates.is_empty() {
        return None;
    }
    let mut best_fit: Option<(u64, &Arc<dyn Provider>)> = None;
    let mut best_any: Option<(u64, &Arc<dyn Provider>)> = None;

    for candidate in candidates {
        let snap = deployment_load_snapshot(tracker, queue_info, model, candidate.as_ref());
        let load = snap.load_pct;
        if best_any.is_none_or(|(best_load, _)| load < best_load) {
            best_any = Some((load, candidate));
        }
        if snap.can_fit_context(input_chars)
            && best_fit.is_none_or(|(best_load, _)| load < best_load)
        {
            best_fit = Some((load, candidate));
        }
    }

    best_fit.or(best_any).map(|(_, p)| p.clone())
}

/// Point-in-time load snapshot for a single deployment.
///
/// Captures concurrency load, configured capacity, exact or estimated waiters,
/// and optional `max_context` limits/utilization alongside both
/// `inflight_load_pct` (legacy `deployment_load()` definition for
/// `key_affinity`) and combined `load_pct` (for `kvc_aware`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DeploymentLoadSnapshot {
    pub raw_load: u64,
    pub capacity: u32,
    pub waiting: u64,
    pub max_context: u64,
    pub context_load_pct: Option<u64>,
    pub inflight_load_pct: u64,
    pub load_pct: u64,
}

impl DeploymentLoadSnapshot {
    /// True when the deployment has a normalized capacity bound (either
    /// `max_inflight > 0` or `max_context > 0`).
    pub fn has_capacity(self) -> bool {
        self.capacity > 0 || self.context_load_pct.is_some()
    }

    /// True when the deployment's configured `max_context` can accommodate a
    /// request of `input_chars` (independent of currently occupied context,
    /// which may queue rather than reject).
    pub fn can_fit_context(self, input_chars: u64) -> bool {
        self.max_context == 0 || input_chars <= self.max_context
    }

    /// True when the deployment is saturated — all inflight slots occupied,
    /// `max_context` utilization at/above 100%, or requests already waiting
    /// in the flow-control queue.
    pub fn is_at_capacity(self) -> bool {
        (self.capacity > 0 && self.raw_load >= self.capacity as u64)
            || self.waiting > 0
            || self.context_load_pct.is_some_and(|pct| pct >= 100)
    }

    /// Queued requests waiting for dispatch (0 when not waiting).
    pub fn waiting(self) -> u64 {
        self.waiting
    }

    /// Scale `base_penalty` by this deployment's effective overload factor
    /// (at least 1.0 when saturated).
    ///
    /// - When `max_inflight` dominates, uses exact `raw_load / capacity`
    ///   (rounded half-up) so small capacities do not lose precision to
    ///   `load_pct` integer truncation.
    /// - When `max_context` dominates, scales by `load_pct / 100`.
    pub fn scale_dual_full_penalty(self, base_penalty: u64) -> u64 {
        if base_penalty == 0 {
            return 0;
        }
        let base = base_penalty as u128;
        let inflight_scaled = if self.capacity > 0 {
            let cap = self.capacity as u128;
            let num = self.raw_load.max(self.capacity as u64) as u128;
            (base * num + cap / 2) / cap
        } else {
            0
        };
        let pct_scaled = {
            let pct = self.load_pct.max(100) as u128;
            (base * pct + 50) / 100
        };
        inflight_scaled.max(pct_scaled).min(u64::MAX as u128) as u64
    }
}

/// Get raw load, capacity, waiters, context utilization, and normalized
/// utilization for a deployment in a single queue lock acquisition.
///
/// - `waiting` uses the exact count from `slot_snapshot().waiting` whenever
///   provided (including `Some(0)` during dynamic quota shrink), and only
///   estimates `raw_load - capacity` when `waiting` is `None`.
/// - `inflight_load_pct`: `raw_load * 100 / max_inflight` when `max_inflight > 0`,
///   else `raw_load`.
/// - `load_pct`: `max(inflight_load_pct, context_load_pct)` when both limits
///   are set, `context_load_pct` when only `max_context` is set, otherwise
///   `inflight_load_pct`.
pub fn deployment_load_snapshot(
    tracker: &InFlightTracker,
    queue_info: &Option<Arc<dyn DeploymentQueueInfo>>,
    model: &str,
    provider: &dyn Provider,
) -> DeploymentLoadSnapshot {
    match provider.deployment_id() {
        Some(id) => {
            let inflight = tracker.get_deployment_count(model, id);
            let snap = queue_info
                .as_ref()
                .map(|q| q.slot_snapshot(id))
                .unwrap_or_default();
            // total_load already includes current_inflight from FlowControl,
            // which ≈ inflight. Use max to avoid double-counting.
            let raw_load = std::cmp::max(inflight, snap.total_load);

            let capacity = snap.max_inflight;
            let waiting = snap.waiting.unwrap_or_else(|| {
                if capacity > 0 {
                    raw_load.saturating_sub(capacity as u64)
                } else {
                    0
                }
            });
            let context_load_pct = if snap.max_context > 0 {
                let pct = (snap.total_context_chars as u128 * 100) / (snap.max_context as u128);
                Some(pct.min(u64::MAX as u128) as u64)
            } else {
                None
            };
            let inflight_load_pct = if capacity > 0 {
                raw_load.saturating_mul(100) / (capacity as u64)
            } else {
                raw_load
            };
            let load_pct = match (capacity > 0, context_load_pct) {
                (true, Some(ctx_pct)) => inflight_load_pct.max(ctx_pct),
                (true, None) => inflight_load_pct,
                (false, Some(ctx_pct)) => ctx_pct,
                (false, None) => raw_load,
            };

            DeploymentLoadSnapshot {
                raw_load,
                capacity,
                waiting,
                max_context: snap.max_context,
                context_load_pct,
                inflight_load_pct,
                load_pct,
            }
        }
        None => DeploymentLoadSnapshot::default(),
    }
}

/// Get the normalized inflight utilization for a deployment (percentage;
/// exceeds 100 when queued).
///
/// Preserves the original `max_inflight`-only definition so `key_affinity`
/// behavior is unchanged, while benefiting from the single-lock snapshot read.
pub fn deployment_load(
    tracker: &InFlightTracker,
    queue_info: &Option<Arc<dyn DeploymentQueueInfo>>,
    model: &str,
    provider: &dyn Provider,
) -> u64 {
    deployment_load_snapshot(tracker, queue_info, model, provider).inflight_load_pct
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use boom_core::provider::QueueSlotSnapshot;
    use boom_core::types::{ChatCompletionRequest, ChatCompletionResponse, ChatStream};
    use boom_core::GatewayError;

    struct DummyProvider(&'static str);

    #[async_trait]
    impl Provider for DummyProvider {
        async fn chat(
            &self,
            _req: &ChatCompletionRequest,
        ) -> Result<ChatCompletionResponse, GatewayError> {
            unreachable!()
        }
        async fn chat_stream(&self, _req: &ChatCompletionRequest) -> Result<ChatStream, GatewayError> {
            unreachable!()
        }
        fn name(&self) -> &str {
            self.0
        }
        fn models(&self) -> &[String] {
            &[]
        }
        fn deployment_id(&self) -> Option<&str> {
            Some(self.0)
        }
    }

    struct SnapshotQueue(QueueSlotSnapshot);

    impl DeploymentQueueInfo for SnapshotQueue {
        fn total_load(&self, _deployment_id: &str) -> u64 {
            self.0.total_load
        }
        fn max_capacity(&self, _deployment_id: &str) -> u32 {
            self.0.max_inflight
        }
        fn slot_snapshot(&self, _deployment_id: &str) -> QueueSlotSnapshot {
            self.0
        }
    }

    #[test]
    fn test_snapshot_at_capacity_and_waiting() {
        let unlimited = DeploymentLoadSnapshot {
            raw_load: 150,
            capacity: 0,
            waiting: 0,
            max_context: 0,
            context_load_pct: None,
            inflight_load_pct: 150,
            load_pct: 150,
        };
        assert!(!unlimited.has_capacity());
        assert!(!unlimited.is_at_capacity());
        assert!(unlimited.can_fit_context(1_000_000));
        assert_eq!(unlimited.waiting(), 0);

        let below = DeploymentLoadSnapshot {
            raw_load: 19,
            capacity: 20,
            waiting: 0,
            max_context: 50_000,
            context_load_pct: None,
            inflight_load_pct: 95,
            load_pct: 95,
        };
        assert!(below.has_capacity());
        assert!(!below.is_at_capacity());
        assert!(below.can_fit_context(50_000));
        assert!(!below.can_fit_context(50_001));
        assert_eq!(below.waiting(), 0);

        let full = DeploymentLoadSnapshot {
            raw_load: 20,
            capacity: 20,
            waiting: 0,
            max_context: 0,
            context_load_pct: None,
            inflight_load_pct: 100,
            load_pct: 100,
        };
        assert!(full.is_at_capacity());
        assert_eq!(full.waiting(), 0);
        assert_eq!(full.scale_dual_full_penalty(300), 300);

        let queued = DeploymentLoadSnapshot {
            raw_load: 30,
            capacity: 20,
            waiting: 10,
            max_context: 0,
            context_load_pct: None,
            inflight_load_pct: 150,
            load_pct: 150,
        };
        assert!(queued.is_at_capacity());
        assert_eq!(queued.waiting(), 10);
        assert_eq!(queued.scale_dual_full_penalty(300), 450);

        // Saturated via max_context even though inflight < max_inflight.
        let ctx_saturated = DeploymentLoadSnapshot {
            raw_load: 8,
            capacity: 20,
            waiting: 3,
            max_context: 100_000,
            context_load_pct: Some(150),
            inflight_load_pct: 40,
            load_pct: 150,
        };
        assert!(ctx_saturated.has_capacity());
        assert!(ctx_saturated.is_at_capacity());
        assert_eq!(ctx_saturated.waiting(), 3);
        assert_eq!(ctx_saturated.scale_dual_full_penalty(300), 450);

        // Context-only flow control (max_inflight == 0, max_context > 0).
        let ctx_only = DeploymentLoadSnapshot {
            raw_load: 5,
            capacity: 0,
            waiting: 1,
            max_context: 100_000,
            context_load_pct: Some(120),
            inflight_load_pct: 5,
            load_pct: 120,
        };
        assert!(ctx_only.has_capacity());
        assert!(ctx_only.is_at_capacity());
        assert_eq!(ctx_only.scale_dual_full_penalty(300), 360);
    }

    #[test]
    fn test_exact_waiting_zero_and_deployment_load_isolation() {
        let tracker = Arc::new(InFlightTracker::new());
        let qi: Option<Arc<dyn DeploymentQueueInfo>> = Some(Arc::new(SnapshotQueue(
            QueueSlotSnapshot {
                total_load: 20,
                max_inflight: 10, // dynamically shrunk below in-flight
                waiting: Some(0), // exact 0 must NOT be overwritten by 20 - 10 = 10
                max_context: 100_000,
                total_context_chars: 250_000, // 250% context
            },
        )));
        let provider = DummyProvider("d1");
        let snap = deployment_load_snapshot(&tracker, &qi, "m", &provider);
        assert_eq!(snap.waiting(), 0);
        assert_eq!(snap.inflight_load_pct, 200);
        assert_eq!(snap.context_load_pct, Some(250));
        assert_eq!(snap.load_pct, 250);
        // deployment_load() stays isolated to inflight_load_pct (key_affinity unchanged).
        assert_eq!(deployment_load(&tracker, &qi, "m", &provider), 200);
    }
}
