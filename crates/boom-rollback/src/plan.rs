//! Rollback planner — PURE decision (docs/rollback-design.md §4, refactor
//! 2026-12-14 "attempt unified entry").
//!
//! The retry LOOP no longer lives here. boom-main's `dispatch::attempt()`
//! is the single execution entry: it calls a provider, reports health on
//! the result, and asks this planner "what next?". stage1/stage2 are now
//! DATA — the hop ticket and candidate set this module produces — not
//! code paths. Consequently this crate:
//!   - has NO async, NO provider calls, NO flow-control, NO health calls;
//!   - keeps every pure decision: pool-capability gate, error-class
//!     dispatch, per-class candidate sets, stage1 requested-tokens mirror
//!     gate, B-extension fallback, stage1→stage2 FALL-THROUGH (a chain
//!     with no stage1 candidate still tries stage2 — the old chain's
//!     `enter_stage2 = None → true`), stage2 target/permission/
//!     capability gates;
//!   - emits observable events via the [`PlanEvent`] callback so counters
//!     (trigger / s1_* / s2_* vocabulary) stay exact without the planner
//!     holding a stats handle. Selection counters (s1_selected /
//!     s2_selected) are NOT emitted here — the executor records them
//!     after running the real selection, when the from/to pair is known.
//!
//! Contract with dispatch (the recursive entry). `decide` receives the
//! error of the hop that JUST FAILED, identified by its ordinal and stage:
//!   ordinal 0 (first attempt, stage Same) → plan stage1; when stage1 has
//!     no candidate (empty pool, sole instance failed, all tiers gated)
//!     FALL THROUGH to stage2 planning in the same call (the returned
//!     hop carries stage Cross; the executor runs it as its ordinal-1
//!     hop). An incapable pool (single instance AND no target) answers
//!     Stop with no events — matching the old inert path that never
//!     entered the chain, so `trigger` stays zero.
//!   ordinal 1, stage Same (a stage1 retry failed) → plan stage2.
//!   ordinal 1, stage Cross (a fall-through stage2 hop failed) → Stop.
//!   ordinal ≥ 2 → Stop (design U3: two hops max, by construction).

use crate::decision::{
    chain_capable, stage2_gate, stage_candidates, ErrorClass, ErrorDispatch, FallbackStage,
    Stage2Gate,
};
use boom_core::error::GatewayError;
use boom_core::provider::Provider;
use std::sync::Arc;

/// One hop's execution ticket. dispatch() turns this into a real call.
/// The hop that produces Ok defines `serving_model` (its model domain).
#[derive(Clone)]
pub struct Hop {
    /// PLACEHOLDER identity: the executor runs the real selection over
    /// `candidates` (full policy pipeline) and overwrites provider /
    /// deployment_id. Kept so the executor can size its structures and
    /// so tests can inspect the planned stage/model.
    pub provider: Arc<dyn Provider>,
    pub deployment_id: Option<String>,
    /// The model domain this hop's pool belongs to: kvc trie query domain
    /// for the hop's select, and (for the hop that produces Ok) the
    /// learning/binding domain (serving_model).
    pub model: String,
    /// Stage label the hop carries into audit/trace/stats.
    pub stage: FallbackStage,
}

/// The planner's answer.
pub enum Plan {
    /// Chain ends. The caller's current error is the final one.
    Stop,
    /// Execute this hop next. `candidates` is the per-class, gated
    /// candidate set for the hop's select — the executor runs
    /// best-first bucketing + the full policy pipeline (kvc / key
    /// affinity / rebalance) over it, so retry hops ride the identical
    /// scheduling semantics as the first attempt.
    Next {
        hop: Hop,
        candidates: Vec<Arc<dyn Provider>>,
    },
}

/// Immutable planning context, assembled by the executor per decision.
pub struct PlanCtx<'a> {
    /// Model-level rollback target list, priority order (DB store or
    /// mem-map in no-DB mode). Empty → stage2 can never fire.
    pub target_models: &'a [String],
    /// Cross-model permission gate (key's model whitelist). Runs at chain
    /// time only — never on the success path (PR #184 / U18).
    pub perm_gate: Option<&'a (dyn Fn(&str) -> bool + Send + Sync)>,
    /// The ORIGIN (first-attempt) error. Doubles as the classification
    /// anchor (design U3: one ErrorDispatch for the whole chain) and the
    /// `first_error` the old chain fed to s2_no_target / s2_gate_skipped.
    /// None at the ordinal-0 decision (current error IS the origin there).
    pub origin_error: Option<&'a GatewayError>,
}

/// Observable events the planner emits while deciding. The executor maps
/// these to `RollbackStats` counters — the planner never holds a stats
/// handle (keeps it a pure library; counters land exactly where they
/// were: counted per decision, not per outcome).
pub enum PlanEvent<'e> {
    /// Chain trigger (inv ①: once per request, capable pools only —
    /// the capability gate below answers Stop BEFORE this fires).
    Trigger { model: &'e str, error: &'e GatewayError, from: Option<&'e str> },
    /// stage1 found no candidate — the chain falls through to stage2
    /// (this event does NOT end the chain).
    S1NoCandidate { model: &'e str, error: &'e GatewayError, from: Option<&'e str> },
    /// stage2: no usable target configured.
    S2Unset { model: &'e str },
    /// stage2: every usable target gated out by permissions.
    S2PermissionDenied { model: &'e str },
    /// stage2: target pool empty / candidates empty.
    S2NoTarget { model: &'e str, error: &'e GatewayError, from: Option<&'e str> },
    /// stage2: capability gate proved futility.
    S2GateSkipped { model: &'e str, error: &'e GatewayError, from: Option<&'e str> },
}

/// Decide the next hop after the hop described by (`ordinal`, `failed`)
/// returned `error`. Pure apart from the `events` callback.
///
/// `route.candidates` is the SOURCE-model route snapshot (stage1
/// candidate source); `route.target_pool` is the live target-model pool,
/// fetched by the executor at the hop-1 decision point (unused at
/// ordinal-0 decisions that yield a stage1 hop — but note the ordinal-0
/// FALL-THROUGH reads it too, so the executor must supply it whenever
/// the chain could reach stage2).
pub fn decide(
    error: &GatewayError,
    ordinal: usize,
    failed: &Hop,
    route: &HopRoute<'_>,
    ctx: &PlanCtx<'_>,
    events: &mut dyn FnMut(PlanEvent<'_>),
) -> Plan {
    // Ordinal ≥ 2 or a failed Cross hop: two hops max (U3).
    if ordinal >= 2 || failed.stage == FallbackStage::Cross {
        return Plan::Stop;
    }

    // Guard-swap failures are terminal (no provider call was made; they
    // are a load property, not a capability datapoint) — inv ②.
    if is_guard_failure(error) {
        return Plan::Stop;
    }

    // Classification runs ONCE on the ORIGIN error and persists through
    // both hops (old chain semantics — design U3: "no mid-chain
    // re-classification"; review #4: re-classifying the hop's own error
    // let origin-400 + stage1-500 flip the stage2 candidate set to
    // Availability, burning futile round trips). At ordinal 0 the current
    // error IS the origin; at ordinal ≥ 1 the ctx carries it.
    let classification_error: &GatewayError = ctx.origin_error.unwrap_or(error);
    let dispatch = ErrorDispatch::of(classification_error, route.patterns);

    // ── stage1 planning (ordinal 0 only) ─────────────────────────────
    let mut planned_stage1: Option<(Hop, Vec<Arc<dyn Provider>>)> = None;
    if ordinal == 0 {
        // Pool capability (old inert gate): single instance AND no target
        // configured → the old chain was never entered; answer Stop with
        // ZERO events so `trigger` (and every other counter) stays flat.
        if !chain_capable(route.candidates.len(), usable_targets(ctx).next().is_some()) {
            return Plan::Stop;
        }
        events(PlanEvent::Trigger {
            model: &failed.model,
            error,
            from: failed.deployment_id.as_deref(),
        });
        // Stage1 candidate set (§2 / U6 + §4.2 mirror + B-extension).
        let mut s1_cands = if dispatch.class == ErrorClass::Context {
            let declared =
                stage_candidates(route.candidates, Some(&failed.provider), ErrorClass::Context);
            match dispatch.requested_tokens {
                Some(requested) => declared
                    .into_iter()
                    .filter(|c| c.max_context_tokens().is_none_or(|t| t >= requested))
                    .collect::<Vec<_>>(),
                None => declared,
            }
        } else {
            stage_candidates(route.candidates, Some(&failed.provider), dispatch.class)
        };
        // B-extension fallback (context only, undeclared siblings ONLY —
        // the declared ones just gated out must not come back).
        if s1_cands.is_empty() && dispatch.class == ErrorClass::Context {
            s1_cands = route
                .candidates
                .iter()
                .filter(|c| c.max_context_tokens().is_none())
                .filter(|c| !Arc::ptr_eq(c, &failed.provider))
                .cloned()
                .collect();
        }
        if s1_cands.is_empty() {
            // Fall-through (old `enter_stage2 = None → true`): stage1
            // never fires; the chain goes straight to stage2.
            events(PlanEvent::S1NoCandidate {
                model: &failed.model,
                error,
                from: failed.deployment_id.as_deref(),
            });
        } else {
            planned_stage1 = Some((
                Hop {
                    provider: s1_cands[0].clone(), // placeholder — executor's select overwrites
                    deployment_id: s1_cands[0].deployment_id().map(str::to_string),
                    model: failed.model.clone(),
                    stage: FallbackStage::Same,
                },
                s1_cands,
            ));
        }
    }

    if let Some((hop, cands)) = planned_stage1 {
        return Plan::Next { hop, candidates: cands };
    }

    // ── stage2 planning (ordinal 1, or the ordinal-0 fall-through) ────
    // Target configured? Empty/invalid entries → unset. The permission
    // gate filters HERE (chain time, never the success path — PR #184).
    let usable: Vec<&str> = usable_targets(ctx)
        .filter(|t| *t != failed.model)
        .collect();
    if usable.is_empty() {
        events(PlanEvent::S2Unset { model: &failed.model });
        return Plan::Stop;
    }
    let gate = |t: &str| ctx.perm_gate.map(|g| g(t)).unwrap_or(true);
    let Some(target_model) = usable.into_iter().find(|t| gate(t)) else {
        events(PlanEvent::S2PermissionDenied { model: &failed.model });
        return Plan::Stop;
    };

    // Target pool candidates — supplied live by the executor.
    let t_pool: Vec<Arc<dyn Provider>> = route.target_pool.unwrap_or(&[]).to_vec();
    if t_pool.is_empty() {
        events(PlanEvent::S2NoTarget {
            model: &failed.model,
            error: ctx.origin_error.unwrap_or(error),
            from: failed.deployment_id.as_deref(),
        });
        return Plan::Stop;
    }

    // Context capability gate (§4.2): provably futile target → skip.
    if let Stage2Gate::Skip { .. } = stage2_gate(&dispatch, &t_pool) {
        events(PlanEvent::S2GateSkipped {
            model: &failed.model,
            error: ctx.origin_error.unwrap_or(error),
            from: failed.deployment_id.as_deref(),
        });
        return Plan::Stop;
    }

    // stage2 candidates: per-class rule on the TARGET pool, no
    // failed-instance exclusion (the failed instance is in the source
    // pool). Context-class fallback (ruling B 2026-11-28): an
    // ALL-undeclared target pool still gets one plain try.
    let mut s2_cands = stage_candidates(&t_pool, None, dispatch.class);
    if s2_cands.is_empty() && dispatch.class == ErrorClass::Context && !t_pool.is_empty() {
        s2_cands = t_pool.clone();
    }
    if s2_cands.is_empty() {
        events(PlanEvent::S2NoTarget {
            model: &failed.model,
            error: ctx.origin_error.unwrap_or(error),
            from: failed.deployment_id.as_deref(),
        });
        return Plan::Stop;
    }
    Plan::Next {
        hop: Hop {
            provider: s2_cands[0].clone(), // placeholder — executor's select overwrites
            deployment_id: s2_cands[0].deployment_id().map(str::to_string),
            model: target_model.to_string(),
            stage: FallbackStage::Cross,
        },
        candidates: s2_cands,
    }
}

/// Iterate usable (non-empty) target model names.
fn usable_targets<'a>(ctx: &'a PlanCtx<'_>) -> impl Iterator<Item = &'a str> {
    ctx.target_models.iter().map(String::as_str).filter(|t| !t.is_empty())
}

/// Per-hop routing inputs for the planner: identify patterns, the source
/// pool snapshot, and (when stage2 could be planned) the live target pool.
pub struct HopRoute<'a> {
    pub patterns: &'a [String],
    /// Full online candidate pool for the SOURCE model (route snapshot).
    pub candidates: &'a [Arc<dyn Provider>],
    /// Live target-model pool, fetched by the executor at the decision
    /// point. `None`/empty when no target is configured or the pool is
    /// unknown — stage2 planning then reports S2NoTarget.
    pub target_pool: Option<&'a [Arc<dyn Provider>]>,
}

/// A hop result that is a guard-swap failure (no provider call was made —
/// terminal; guard failures do not chain into stage2). Only the guard
/// acquire/swap path produces these two variants; a provider call never
/// does. Moved from the old attempt.rs unchanged.
pub fn is_guard_failure(error: &GatewayError) -> bool {
    matches!(
        error,
        GatewayError::FlowControlQueueTimeout { .. }
            | GatewayError::RateLimitExceeded {
                limit_type: "flow_control_context",
                ..
            }
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hop_with(model: &str, provider: Arc<dyn Provider>, dep: &str, stage: FallbackStage) -> Hop {
        Hop { provider, deployment_id: Some(dep.to_string()), model: model.to_string(), stage }
    }

    fn hop(model: &str, dep: &str, stage: FallbackStage) -> Hop {
        hop_with(model, prov("fake"), dep, stage)
    }

    fn ctx<'a>(
        targets: &'a [String],
        gate: Option<&'a (dyn Fn(&str) -> bool + Send + Sync)>,
        origin: Option<&'a GatewayError>,
    ) -> PlanCtx<'a> {
        PlanCtx { target_models: targets, perm_gate: gate, origin_error: origin }
    }

    fn route<'a>(
        candidates: &'a [Arc<dyn Provider>],
        target_pool: Option<&'a [Arc<dyn Provider>]>,
    ) -> HopRoute<'a> {
        HopRoute { patterns: &[], candidates, target_pool }
    }

    fn prov(dep: &'static str) -> Arc<dyn Provider> {
        Arc::new(crate::tests::FakeProvider { dep, max_ctx: None })
    }

    fn names(events: &[&'static str]) -> Vec<&'static str> {
        events.to_vec()
    }

    fn run(
        error: &GatewayError,
        ordinal: usize,
        failed: &Hop,
        r: &HopRoute<'_>,
        c: &PlanCtx<'_>,
    ) -> (Plan, Vec<&'static str>) {
        let mut ev: Vec<&'static str> = Vec::new();
        let plan = decide(error, ordinal, failed, r, c, &mut |e| {
            ev.push(match e {
                PlanEvent::Trigger { .. } => "trigger",
                PlanEvent::S1NoCandidate { .. } => "s1_no_candidate",
                PlanEvent::S2Unset { .. } => "s2_unset",
                PlanEvent::S2PermissionDenied { .. } => "s2_permission_denied",
                PlanEvent::S2NoTarget { .. } => "s2_no_target",
                PlanEvent::S2GateSkipped { .. } => "s2_gate_skipped",
            });
        });
        (plan, ev)
    }

    const UPSTREAM: fn() -> GatewayError = || GatewayError::UpstreamTimeout;

    #[test]
    fn inert_pool_stops_silently() {
        // Single instance, no target: zero events (old chain never entered).
        let p = prov("d1");
        let pool = [p.clone()];
        let (plan, ev) = run(&UPSTREAM(), 0, &hop("m", "d1", FallbackStage::Same), &route(&pool, None), &ctx(&[], None, None));
        assert!(matches!(plan, Plan::Stop));
        assert!(ev.is_empty(), "inert pool must not count a trigger: {ev:?}");
    }

    #[test]
    fn hop2_always_stops() {
        // U3 by construction.
        let (plan, ev) = run(&UPSTREAM(), 2, &hop("m", "d1", FallbackStage::Cross), &route(&[], None), &ctx(&[], None, None));
        assert!(matches!(plan, Plan::Stop));
        assert!(ev.is_empty());
    }

    #[test]
    fn failed_cross_hop_stops() {
        // A fall-through stage2 hop that fails never plans another hop.
        let (plan, ev) = run(&UPSTREAM(), 1, &hop("m", "d1", FallbackStage::Cross), &route(&[], None), &ctx(&[], None, None));
        assert!(matches!(plan, Plan::Stop));
        assert!(ev.is_empty());
    }

    #[test]
    fn guard_failure_is_terminal() {
        // inv ②: guard-swap failure never chains into stage2.
        let e = GatewayError::FlowControlQueueTimeout {
            deployment_id: "d1".into(),
            waiters: 1,
            message: "queue timeout".into(),
        };
        let (plan, ev) = run(&e, 1, &hop("m", "d1", FallbackStage::Same), &route(&[], None), &ctx(&["t".to_string()], None, None));
        assert!(matches!(plan, Plan::Stop));
        assert!(ev.is_empty());
    }

    #[test]
    fn hop0_availability_yields_stage1() {
        let p1 = prov("d1");
        let p2 = prov("d2");
        let pool = [p1.clone(), p2];
        let (plan, ev) = run(&UPSTREAM(), 0, &hop_with("m", p1, "d1", FallbackStage::Same), &route(&pool, None), &ctx(&[], None, None));
        assert_eq!(ev, names(&["trigger"]));
        match plan {
            Plan::Next { hop: h, candidates } => {
                assert_eq!(h.stage, FallbackStage::Same);
                assert_eq!(h.model, "m");
                assert_eq!(candidates.len(), 1);
                assert_eq!(candidates[0].deployment_id(), Some("d2"));
            }
            Plan::Stop => panic!("expected stage1 Next"),
        }
    }

    #[test]
    fn hop0_no_stage1_candidate_falls_through_to_stage2() {
        // THE fall-through regression: sole instance failed + target
        // configured → stage1 no candidate, chain goes straight to
        // stage2 (old `enter_stage2 = None → true`).
        let p1 = prov("d1");
        let t1: Arc<dyn Provider> = Arc::new(crate::tests::FakeProvider { dep: "t1", max_ctx: None });
        let pool = [p1.clone()];
        let tpool = [t1];
        let (plan, ev) = run(
            &UPSTREAM(),
            0,
            &hop_with("m", p1, "d1", FallbackStage::Same),
            &route(&pool, Some(&tpool)),
            &ctx(&["t".to_string()], None, None),
        );
        assert_eq!(ev, names(&["trigger", "s1_no_candidate"]));
        match plan {
            Plan::Next { hop: h, candidates } => {
                assert_eq!(h.stage, FallbackStage::Cross, "fall-through must plan a stage2 hop");
                assert_eq!(h.model, "t");
                assert_eq!(candidates.len(), 1);
            }
            Plan::Stop => panic!("expected stage2 fall-through Next"),
        }
    }

    #[test]
    fn hop0_no_candidate_no_target_stops() {
        // Sole instance failed, no target → s1_no_candidate then s2_unset.
        let p1 = prov("d1");
        let pool = [p1.clone()];
        // Wait: single instance + no target = inert → silent stop (no trigger).
        // To reach s1_no_candidate + s2_unset we need a capable pool whose
        // stage1 candidates are empty but targets configured-but-empty…
        // chain_capable(len, target) = len>=2 || target. len=1, no target
        // → inert. Use len=2 with the failed one ptr-eq'd out? No —
        // stage_candidates removes only the failed provider, leaving d2.
        // The real path: len=1 + target configured → capable via target.
        let tpool: Vec<Arc<dyn Provider>> = vec![];
        let (plan, ev) = run(
            &UPSTREAM(),
            0,
            &hop_with("m", p1, "d1", FallbackStage::Same),
            &route(&pool, Some(&tpool)),
            &ctx(&["t".to_string()], None, None),
        );
        assert!(matches!(plan, Plan::Stop));
        assert_eq!(ev, names(&["trigger", "s1_no_candidate", "s2_no_target"]));
    }

    #[test]
    fn hop1_permission_denied_stops() {
        let gate = |t: &str| t != "t";
        let tpool: Vec<Arc<dyn Provider>> = vec![prov("t1")];
        let (plan, ev) = run(
            &UPSTREAM(),
            1,
            &hop("m", "d1", FallbackStage::Same),
            &route(&[], Some(&tpool)),
            &ctx(&["t".to_string()], Some(&gate), None),
        );
        assert!(matches!(plan, Plan::Stop));
        assert_eq!(ev, names(&["s2_permission_denied"]));
    }

    #[test]
    fn hop1_stage2_planned_with_target_pool() {
        let tpool = [prov("t1"), prov("t2")];
        let (plan, ev) = run(
            &UPSTREAM(),
            1,
            &hop("m", "d1", FallbackStage::Same),
            &route(&[], Some(&tpool)),
            &ctx(&["t".to_string()], None, None),
        );
        assert!(ev.is_empty(), "hop1 stage2 planning emits no event on success: {ev:?}");
        match plan {
            Plan::Next { hop: h, candidates } => {
                assert_eq!(h.stage, FallbackStage::Cross);
                assert_eq!(h.model, "t");
                assert_eq!(candidates.len(), 2);
            }
            Plan::Stop => panic!("expected stage2 Next"),
        }
    }
}
