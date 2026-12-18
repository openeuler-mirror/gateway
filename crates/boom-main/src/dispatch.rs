//! dispatch — the `attempt()` unified entry (refactor 2026-12-14).
//!
//! One function owns the provider-call lifecycle for EVERY hop: the
//! first attempt (hop 0, routed by the handler) and every retry hop
//! (stage1 = same-model, stage2 = cross-model target) are calls into
//! THIS recursive function. Per hop, in order:
//!
//!   1. flow-control slot — hop 0 acquires (the handler no longer does);
//!      hops ≥ 1 swap (release the failed hop's slot, acquire the next
//!      one's). Guard failures are terminal: no provider call was made,
//!      they never chain further (inv ②), and they are NOT reported to
//!      health (a queue timeout is a load property, not a deployment
//!      failure — `is_deployment_failure` would filter them anyway).
//!   2. call the provider — hop 0 verbatim (borrowed); hops ≥ 1 one
//!      clone for the upstream-header rebind (RB-002), error path only.
//!   3. HEALTH AT THE CALL-RESULT MOMENT — the refactor's core
//!      invariant: `Err → record_request_failure(hop deployment, e)`
//!      BEFORE any recovery decision (a rescued failure still counts;
//!      a mid-retry client disconnect still counts — the signal is
//!      banked before the retry future can be dropped), and
//!      `Ok → reset_request_failure(hop deployment)` protects the
//!      deployment that actually served. The old chain reported only
//!      terminal failures, so a rollback that rescued every request
//!      kept a dead instance in the pool forever (playbook 坑 3b,
//!      ruled 2026-12-14: every failed hop counts).
//!   4. stats terminals + hops timeline (the old s1_/s2_ vocabulary,
//!      recorded per hop outcome; selection counters after the select).
//!   5. on Err: ask the planner ([`boom_rollback::plan::decide`]) —
//!      a PURE decision library with no health / flow-control / provider
//!      calls. `Stop` → the error is final; `Next` → run the real
//!      selection over the planned candidates through the FULL policy
//!      pipeline (kvc / key affinity / rebalance — retry hops ride the
//!      identical scheduling semantics as the first attempt) and
//!      recurse. Depth is capped by the planner's construction (never
//!      plans past two hops) and asserted here.
//!
//! Outcome contract for the handler:
//!   `Ok`  → the SERVING hop's identity (provider, deployment_id,
//!      serving_model, stage, hops timeline, the still-held flow-control
//!      guard for stream wrapping, DFX: serving-hop trie hit numbers +
//!      first-hop queue wait).
//!   `Err` → the final error + hops timeline. ZERO health calls remain
//!      in the handler's error path — every failed hop was already
//!      reported at its call-result moment.
//!
//! Async recursion: each recursion level boxes its future (`Box::pin`)
//! — depth ≤ 3, one allocation per retry, negligible.

use crate::state::AppState;
use boom_core::error::GatewayError;
use boom_core::kv_event::PreparedPrefix;
use boom_core::provider::{Provider, ProviderCallContext};
use boom_core::types::ChatCompletionRequest;
use boom_rollback::plan::{decide, Hop, HopRoute, Plan, PlanCtx, PlanEvent};
use boom_rollback::FallbackStage;
use boom_routing::policy::Selection;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Instant;

/// Hard depth cap (design U3: first attempt + two retries). The planner
/// never plans a third hop; this is belt-and-suspenders.
const MAX_HOPS: usize = 3;

/// The provider invocation flavor (stream vs non-stream). A plain fn
/// pointer returning a boxed future — async closures are not stable
/// (same pattern the old rollback() core used).
pub type CallFn<T> = for<'r> fn(
    Arc<dyn Provider>,
    &'r ChatCompletionRequest,
    Option<ProviderCallContext>,
) -> Pin<Box<dyn Future<Output = Result<T, GatewayError>> + Send + 'r>>;

/// One executed hop in the outcome timeline (the executor — not the
/// planner — owns hop bookkeeping; same shape as the old RollbackHop).
#[derive(Debug, Clone)]
pub struct ExecutedHop {
    pub stage: FallbackStage,
    pub from: Option<String>,
    pub to: Option<String>,
    pub ms: u64,
    /// This hop's own failure text (code-grade classification + raw error
    /// string, 8 KiB cap) — `None` when the hop succeeded. Carried for the
    /// prompt-log rollback evidence; the audit row stays untouched (debug
    /// info belongs to the debug channel).
    pub error: Option<String>,
}

/// Terminal-settlement guard (2026-12-01 semantics, ported from the old
/// chain): a client disconnect drops the WHOLE attempt future; when that
/// lands between a hop's selection and its terminal record, the terminal
/// bucket would be lost forever — `s1_selected` stays ahead of its
/// terminals and invariant ③ never reconciles. Armed at selection,
/// records a `*_cancelled` terminal on Drop unless the recursion
/// returned first. NOTE: health reporting is already banked at the
/// call-result moment BEFORE this guard can matter — cancellation can
/// no longer lose the health signal, only the stats terminal.
struct CancelGuard {
    stats: Arc<boom_core::context_error::RollbackStats>,
    model: String,
    cross: bool,
    from: Option<String>,
    to: Option<String>,
    settled: bool,
}

impl Drop for CancelGuard {
    fn drop(&mut self) {
        if !self.settled {
            let (model, from, to) = (
                self.model.as_str(),
                self.from.as_deref(),
                self.to.as_deref(),
            );
            if self.cross {
                self.stats.record_s2_cancelled(model, from, to);
            } else {
                self.stats.record_s1_cancelled(model, from, to);
            }
        }
    }
}

/// Per-request dispatch inputs, assembled once by the handler.
pub struct AttemptArgs<'a> {
    pub state: &'a AppState,
    /// Hop 0: the routed provider + its model domain. `kv_hit_blocks` /
    /// `kv_input_blocks` carry the handler's route-time DFX (kvc
    /// selection numbers, 0 when kvc is off).
    pub first: Hop,
    /// DFX from the handler's route: first-attempt trie numbers.
    pub first_kv_hit_blocks: u64,
    pub first_kv_input_blocks: u64,
    /// Full online candidate pool for the source model — the same list
    /// the handler's route() used (stage1 candidate source).
    pub candidates: &'a [Arc<dyn Provider>],
    /// Rollback identify patterns (`router_settings.rollback.patterns`).
    pub patterns: &'a [String],
    /// Model-level rollback target list, priority order.
    pub target_models: &'a [String],
    /// Cross-model permission gate (chain-time only; None = allow all).
    pub perm_gate: Option<&'a (dyn Fn(&str) -> bool + Send + Sync)>,
    /// kvc hash card — shared by every hop's policy-pipeline select.
    pub prepared: &'a PreparedPrefix,
    /// Flow-control parameters shared by acquire (hop 0) and swaps.
    pub fc_timeout: std::time::Duration,
    pub is_vip: bool,
    pub key_alias: Option<String>,
    pub key_hash: Option<String>,
    pub input_chars: u64,
    /// The provider invocation flavor.
    pub call: CallFn<AttemptValue>,
    /// Trace hook: invoked ONCE at hop 0, AFTER the flow-control acquire
    /// and BEFORE the provider call — stamps note_upstream_start so the
    /// upstream span duration excludes the FC queue wait (old handler
    /// placement was post-acquire; review nit #8).
    pub on_upstream_start: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
    /// The request, borrowed. The success path carries zero body copies;
    /// each fired retry hop pays one clone for the header rebind.
    pub req: &'a ChatCompletionRequest,
    pub call_ctx: Option<ProviderCallContext>,
}

/// The call's success value, type-erased so ONE entry signature serves
/// the stream and non-stream flavors. The handler's closure created the
/// value and downcasts it back (exactly one Box per request).
pub struct AttemptValue(pub Box<dyn std::any::Any + Send>);

/// Successful attempt outcome — the serving hop's identity + evidence.
pub struct AttemptOk {
    /// The value the serving hop's `call` returned (stream handle or
    /// response). The handler's closure knows the concrete type.
    pub value: AttemptValue,
    /// Serving deployment identity (rebind targets for audit / inflight /
    /// request-rate / trace / kvc learning).
    pub provider: Arc<dyn Provider>,
    pub deployment_id: Option<String>,
    /// The model domain the serving hop belongs to — the requested model
    /// for a direct/stage1 success, the rollback target for stage2.
    /// Handler uses it for kvc trie recording (serving_model) and
    /// `model_name` in the audit row.
    pub serving_model: String,
    /// True when at least one retry fired (audit suffix condition —
    /// stage distinguishes +rollback / +rollback-cross).
    pub retried: bool,
    pub stage: FallbackStage,
    /// Every executed retry hop, in order (per-hop trace/audit
    /// rendering; middle hops are never lost).
    pub hops: Vec<ExecutedHop>,
    /// The flow-control guard still held for the serving deployment
    /// (stream wrapping); dropped on release otherwise.
    pub fc_guard: Option<boom_flowcontrol::FlowControlGuard>,
    /// First-hop queue wait (DFX: RequestLog.queue_wait_ms). None =
    /// deployment had no flow-control slot (pass-through).
    pub queue_wait_ms: Option<u32>,
    /// Serving hop's trie hit / input blocks (DFX). Hop 0 carries the
    /// route-time numbers; a stage2 serving hop carries the
    /// TARGET-domain trie hit the old code computed but dropped —
    /// with cross-model rollback the logged Trie-Hit now reflects the
    /// hop that actually served, instead of being frozen at 0.
    pub kv_hit_blocks: u64,
    pub kv_input_blocks: u64,
    /// The ORIGIN (first-attempt) provider error's text — present iff the
    /// chain entered (hop 0's provider call failed). Prompt-log rollback
    /// evidence; `None` on direct hits and on hop-0 guard failures (no
    /// provider call was made, the chain never entered).
    pub first_error: Option<String>,
    /// Prefix card computed LAZILY for a retry hop (single-candidate source
    /// pool → route() returned None, no card; a retry selecting over a
    /// multi-candidate pool — stage2 target pool >= 2 — needed one for trie
    /// affinity, so dispatch built it on demand). Some only when the serving
    /// hop's selection used a lazy card; the handler records with it under
    /// the serving model. None = use the handler's route-time `prepared`.
    pub lazy_prepared: Option<PreparedPrefix>,
}

/// Failed attempt outcome — the final error + hops timeline. Health was
/// reported per-hop inside; NO terminal reporting remains.
pub struct AttemptErr {
    pub error: GatewayError,
    pub hops: Vec<ExecutedHop>,
    /// First-hop queue wait captured before the failure (the audit error
    /// row uses it on the FC-timeout path).
    pub queue_wait_ms: Option<u32>,
    /// The ORIGIN (first-attempt) provider error's text — same semantics
    /// as [`AttemptOk::first_error`]: present iff the chain entered.
    pub first_error: Option<String>,
}

/// The unified entry (hop 0). Returns the serving hop's identity on Ok,
/// or the final error on Err — see the module docs for the contract.
pub async fn attempt(args: &AttemptArgs<'_>) -> Result<AttemptOk, AttemptErr> {
    let first = HopExec {
        hop: args.first.clone(),
        kv_hit_blocks: args.first_kv_hit_blocks,
        kv_input_blocks: args.first_kv_input_blocks,
    };
    attempt_hop(args, 0, first, None, None, None, None, args.first.provider.clone(), None).await
}

/// The running state of one hop.
struct HopExec {
    hop: Hop,
    kv_hit_blocks: u64,
    kv_input_blocks: u64,
}

/// Recursion core. `held_guard` = the previous hop's flow-control slot
/// (swapped at hops ≥ 1); `origin_error` = the first attempt's error
/// (stats vocabulary: `fixed_error`); `from_dep` = the previous failed
/// hop's deployment (timeline `from` + stats `from`).
#[allow(clippy::too_many_arguments)]
fn attempt_hop<'a, 'g>(
    args: &'a AttemptArgs<'a>,
    ordinal: usize,
    exec: HopExec,
    held_guard: Option<boom_flowcontrol::FlowControlGuard>,
    // origin_error: the ORIGIN (first-attempt) error, shared across
    // recursion levels (GatewayError is not Clone; Arc is the carrier).
    origin_error: Option<Arc<GatewayError>>,
    // origin_model: the SOURCE model (hop 0's) — the stats bookkeeping
    // domain. Old chain recorded every s1_/s2_ terminal under
    // route.model (source); the refactor had drifted to per-hop model,
    // which split one chain's counters across two model trees (review #3).
    origin_model: Option<String>,
    from_dep: Option<String>,
    // from_provider: the FAILED hop's provider (header-rebind source
    // for the next hop — its custom upstream headers must be removed,
    // RB-002).
    from_provider: Arc<dyn Provider>,
    // lazy_prepared: prefix card computed on demand (single-candidate
    // source pool — route() returned None; first retry selecting over a
    // multi-candidate pool computes it lazily and threads it down so the
    // serving hop can carry it back via AttemptOk.lazy_prepared).
    lazy_prepared: Option<Arc<PreparedPrefix>>,
) -> Pin<Box<dyn Future<Output = Result<AttemptOk, AttemptErr>> + Send + 'g>>
where
    'a: 'g,
{
    Box::pin(async move {
        debug_assert!(ordinal < MAX_HOPS, "hop depth capped at MAX_HOPS (planner guarantees; assert guards)");
        let state = args.state;
        let HopExec { hop, kv_hit_blocks, kv_input_blocks } = exec;
        let cross = hop.stage == FallbackStage::Cross;
        let did = hop.deployment_id.clone().unwrap_or_default();

        // ── 1. Flow-control slot ────────────────────────────────────
        // Hops ≥ 1 release the failed hop's slot FIRST (the old
        // swap_fc_guard order). Guard failures are terminal; hops ≥ 1
        // count s{1|2}_guard_error; hop 0's acquire failure mirrors the
        // old handler-path error (logged by the handler terminal).
        if ordinal >= 1 {
            drop(held_guard);
        }
        let (fc_guard, guard_err, timeout_waited_ms) = match state.flow_controller.acquire(
            &did,
            args.input_chars,
            args.fc_timeout,
            args.is_vip,
            args.key_alias.clone(),
            args.key_hash.clone(),
            Some(hop.model.clone()),
        ).await {
            Ok(g) => (Some(g), None, None),
            Err(boom_flowcontrol::FlowControlError::NoSlot) => (None, None, None),
            Err(e) => {
                // `waited` rides the Timeout variant — surface it as
                // queue_wait_ms on the terminal Err (review #5a: the old
                // log_error_with_queue_wait path logged exactly this on
                // FC-timeout rows; GatewayError carries no field for it).
                let waited_ms = match &e {
                    boom_flowcontrol::FlowControlError::Timeout { waited, .. } => {
                        Some(waited.as_millis().min(u32::MAX as u128) as u32)
                    }
                    _ => None,
                };
                let ge = fc_error_to_gateway(e, &did);
                (None, Some(ge), waited_ms)
            }
        };
        // First-hop queue-wait DFX (hop 0 only; None = pass-through). A
        // guard-acquire timeout overrides with its own waited (#5a).
        let queue_wait_ms: Option<u32> = if ordinal == 0 {
            timeout_waited_ms.or_else(|| {
                fc_guard
                    .as_ref()
                    .map(|g| g.wait_duration().as_millis().min(u32::MAX as u128) as u32)
            })
        } else {
            None
        };
        if let Some(e) = guard_err {
            let stats_model = origin_model.as_deref().unwrap_or(&hop.model);
            if ordinal >= 1 {
                if cross {
                    state.rollback_stats.record_s2_guard_error(
                        stats_model,
                        &e,
                        from_dep.as_deref(),
                        hop.deployment_id.as_deref(),
                    );
                } else {
                    state.rollback_stats.record_s1_guard_error(
                        stats_model,
                        &e,
                        from_dep.as_deref(),
                        hop.deployment_id.as_deref(),
                    );
                }
                let hops = vec![ExecutedHop {
                    stage: hop.stage,
                    from: from_dep,
                    to: hop.deployment_id,
                    ms: 0,
                    error: Some(hop_error_text(&e)),
                }];
                return Err(AttemptErr {
                    error: e,
                    hops,
                    queue_wait_ms,
                    first_error: origin_error.as_deref().map(hop_error_text),
                });
            }
            // Hop-0 guard failure: the chain never entered — no rollback
            // evidence to carry.
            return Err(AttemptErr {
                error: e,
                hops: Vec::new(),
                queue_wait_ms,
                first_error: None,
            });
        }

        // ── 2. Invoke the provider ──────────────────────────────────
        // Hop 0 verbatim (borrowed); hops ≥ 1 clone for the header
        // rebind (RB-002: the retry must not carry the failed
        // deployment's custom upstream headers).
        // Upstream-start trace stamp (hop 0 only, post-FC-acquire —
        // nit #8: the FC queue wait must not inflate upstream duration).
        if ordinal == 0 {
            if let Some(hook) = &args.on_upstream_start {
                hook();
            }
        }
        let call_start = Instant::now();
        let result = if ordinal == 0 {
            (args.call)(hop.provider.clone(), args.req, args.call_ctx.clone()).await
        } else {
            let mut retry_req = args.req.clone();
            // Rebind upstream headers FROM the failed hop's provider
            // (RB-002) — threaded through the recursion as from_provider.
            rebind_custom_headers(&mut retry_req, &from_provider, &hop.provider);
            (args.call)(hop.provider.clone(), &retry_req, args.call_ctx.clone()).await
        };
        let hop_ms = call_start.elapsed().as_millis() as u64;

        // ── 3. Health at the call-result moment ─────────────────────
        // BEFORE any recovery decision — the refactor's core invariant.
        match &result {
            Ok(_) => crate::health_monitor::reset_request_failure(state, &hop.deployment_id),
            Err(e) => {
                crate::health_monitor::record_request_failure(state, &hop.deployment_id, e)
            }
        }

        // ── 4. Terminals, timeline, and (on Err) the planner ────────
        match result {
            Ok(value) => {
                if ordinal >= 1 {
                    let fixed = origin_error.as_deref().expect("retry hops carry the origin error");
                    let stats_model = origin_model.as_deref().unwrap_or(&hop.model);
                    if cross {
                        state.rollback_stats.record_s2_success(
                            stats_model,
                            fixed,
                            hop_ms,
                            from_dep.as_deref(),
                            hop.deployment_id.as_deref(),
                        );
                    } else {
                        state.rollback_stats.record_s1_success(
                            stats_model,
                            fixed,
                            hop_ms,
                            from_dep.as_deref(),
                            hop.deployment_id.as_deref(),
                        );
                    }
                    return Ok(AttemptOk {
                        value,
                        provider: hop.provider,
                        deployment_id: hop.deployment_id.clone(),
                        serving_model: hop.model,
                        retried: true,
                        stage: hop.stage,
                        hops: vec![ExecutedHop {
                            stage: hop.stage,
                            from: from_dep,
                            to: hop.deployment_id,
                            ms: hop_ms,
                            // This hop succeeded — no error text.
                            error: None,
                        }],
                        fc_guard,
                        queue_wait_ms,
                        kv_hit_blocks,
                        kv_input_blocks,
                        first_error: origin_error.as_deref().map(hop_error_text),
                        lazy_prepared: lazy_prepared.map(|c| (*c).clone()),
                    });
                }
                return Ok(AttemptOk {
                    value,
                    provider: hop.provider,
                    deployment_id: hop.deployment_id,
                    serving_model: hop.model,
                    retried: false,
                    stage: hop.stage,
                    hops: Vec::new(),
                    fc_guard,
                    queue_wait_ms,
                    kv_hit_blocks,
                    kv_input_blocks,
                    first_error: None,
                    lazy_prepared: lazy_prepared.map(|c| (*c).clone()),
                });
            }
            Err(e) => {
                let stats_model = origin_model.as_deref().unwrap_or(&hop.model);
                if ordinal >= 1 {
                    if cross {
                        state.rollback_stats.record_s2_error(
                            stats_model,
                            &e,
                            from_dep.as_deref(),
                            hop.deployment_id.as_deref(),
                        );
                    } else {
                        state.rollback_stats.record_s1_error(
                            stats_model,
                            &e,
                            from_dep.as_deref(),
                            hop.deployment_id.as_deref(),
                        );
                    }
                }

                // Live target pool for the decision (fetched when stage2
                // could be planned — ordinal 0 fall-through and ordinal 1).
                let live_pool: Option<Vec<Arc<dyn Provider>>> =
                    if args.target_models.iter().any(|t| !t.is_empty()) {
                        // First usable target (the planner re-gates).
                        let first_target = args
                            .target_models
                            .iter()
                            .map(String::as_str)
                            .filter(|t| !t.is_empty() && *t != hop.model)
                            .find(|t| args.perm_gate.map(|g| g(t)).unwrap_or(true));
                        first_target
                            .and_then(|t| state.router.candidates_for(t))
                    } else {
                        None
                    };
                let route = HopRoute {
                    patterns: args.patterns,
                    candidates: args.candidates,
                    target_pool: live_pool.as_deref(),
                };
                let ctx = PlanCtx {
                    target_models: args.target_models,
                    perm_gate: args.perm_gate,
                    origin_error: origin_error.as_deref(),
                };
                // Planner events → stats counters (the s1_/s2_ decision
                // vocabulary; selection counters are recorded after the
                // real select below, when from/to is known).
                let model_for_stats = origin_model.clone().unwrap_or_else(|| hop.model.clone());
                let stats = state.rollback_stats.clone();
                let origin_for_events = origin_error.clone();
                let mut plan = decide(&e, ordinal, &hop, &route, &ctx, &mut |ev| {
                    emit_plan_event(&stats, &model_for_stats, &e, &origin_for_events, ev);
                });

                if let Plan::Next {
                    hop: mut next_hop,
                    candidates,
                } = plan
                {
                    // Lazy prefix card (2026-12-16 CPU fix): a single-
                    // candidate source pool returned None from route() (no
                    // card computed). A retry hopping over a multi-candidate
                    // pool (stage2 target pool >= 2) needs one for trie
                    // affinity — build it here, only when the retry actually
                    // fires. Threaded down so the serving hop returns it in
                    // AttemptOk.lazy_prepared for learning.
                    let lazy_card: Option<Arc<PreparedPrefix>> = lazy_prepared.or_else(|| {
                        if args.prepared.is_empty() && candidates.len() > 1 {
                            let card = state.kvc_orchestrator.prepare_card(args.req);
                            if card.is_empty() {
                                None
                            } else {
                                Some(Arc::new(card))
                            }
                        } else {
                            None
                        }
                    });
                    let select_prepared: &PreparedPrefix =
                        lazy_card.as_deref().unwrap_or(args.prepared);
                    // Run the REAL selection — best-first bucketing over
                    // the planned candidates through the full policy
                    // pipeline (kvc / key affinity / rebalance).
                    match select_best_selection(
                        &state.router,
                        &next_hop.model,
                        &candidates,
                        args.key_hash.as_deref(),
                        args.input_chars,
                        select_prepared,
                    ) {
                        Some(sel) => {
                            next_hop.provider = sel.provider.clone();
                            next_hop.deployment_id =
                                sel.provider.deployment_id().map(str::to_string);
                            // Selection counters with the real from/to pair.
                            let sel_stats_model = origin_model.as_deref().unwrap_or(&hop.model);
                            if next_hop.stage == FallbackStage::Cross {
                                stats.record_s2_selected(
                                    sel_stats_model,
                                    hop.deployment_id.as_deref(),
                                    next_hop.deployment_id.as_deref(),
                                );
                            } else {
                                stats.record_s1_selected(
                                    sel_stats_model,
                                    hop.deployment_id.as_deref(),
                                    next_hop.deployment_id.as_deref(),
                                );
                            }
                            let next = HopExec {
                                kv_hit_blocks: sel.kv_hit_blocks,
                                kv_input_blocks: sel.kv_input_blocks,
                                hop: next_hop,
                            };
                            // Cancellation backstop: armed from selection
                            // until the recursion records its real terminal
                            // (a client disconnect mid-retry drops the whole
                            // future — the cancelled bucket must still land).
                            let mut terminal = CancelGuard {
                                stats: state.rollback_stats.clone(),
                                model: hop.model.clone(),
                                cross: next.hop.stage == FallbackStage::Cross,
                                from: hop.deployment_id.clone(),
                                to: next.hop.deployment_id.clone(),
                                settled: false,
                            };
                            // Recurse (Box::pin — async recursion). The
                            // origin error and this hop's identity travel
                            // down for the stats vocabulary. Extract this
                            // hop's error text BEFORE the ordinal-0 move
                            // into the Arc carrier (timeline entry below).
                            let e_text = hop_error_text(&e);
                            let next_origin = if ordinal == 0 {
                                Some(Arc::new(e))
                            } else {
                                origin_error
                            };
                            // Stats domain: the SOURCE model — hop 0's model
                            // stays the bookkeeping key for the whole chain
                            // (old route.model semantics, review #3).
                            let next_origin_model =
                                Some(origin_model.clone().unwrap_or_else(|| hop.model.clone()));
                            let outcome = attempt_hop(
                                args,
                                ordinal + 1,
                                next,
                                fc_guard,
                                next_origin,
                                next_origin_model,
                                hop.deployment_id.clone(),
                                hop.provider.clone(),
                                lazy_card,
                            )
                            .await;
                            // Real terminal recorded inside the recursion —
                            // disarm the backstop before its Drop runs.
                            terminal.settled = true;
                            drop(terminal);
                            // Prepend this hop's timeline entry — hops ≥ 1
                            // only: the first attempt is not a retry hop
                            // and never appears in the timeline (old chain
                            // semantics; §4.1 middle hops are what must not
                            // be lost).
                            let this = if ordinal >= 1 {
                                Some(ExecutedHop {
                                    stage: hop.stage,
                                    from: from_dep,
                                    to: hop.deployment_id,
                                    ms: hop_ms,
                                    // This hop failed (we are in its Err
                                    // branch) — record its error text.
                                    error: Some(e_text),
                                })
                            } else {
                                None
                            };
                            return match outcome {
                                Ok(mut ok) => {
                                    if let Some(t) = this {
                                        ok.hops.insert(0, t);
                                    }
                                    // 5b Ok-side: a rescued request's audit
                                    // row must carry the hop-0 FC queue wait
                                    // (old chain recorded it; deeper levels
                                    // return None — fill from this level's
                                    // capture when present).
                                    if ok.queue_wait_ms.is_none() {
                                        ok.queue_wait_ms = queue_wait_ms;
                                    }
                                    Ok(ok)
                                }
                                Err(mut err) => {
                                    if let Some(t) = this {
                                        err.hops.insert(0, t);
                                    }
                                    // The recursion's terminal Err may carry
                                    // the hop-0 queue wait (FC timeout at the
                                    // first acquire). Deeper levels pass
                                    // `None` — keep the shallower capture
                                    // (#5b: queue_wait must survive recursion).
                                    if err.queue_wait_ms.is_none() {
                                        err.queue_wait_ms = queue_wait_ms;
                                    }
                                    Err(err)
                                }
                            };
                        }
                        None => {
                            // Defensive (non-empty candidates always
                            // select in practice). The planner's decision
                            // events already recorded the candidate side
                            // (ordinal 0 fall-through → s1_no_candidate in
                            // the planner; ordinal 1 → s2_no_target) — do
                            // NOT double count (review nit #9). Only the
                            // ordinal-1 s2_no_target needs landing here when
                            // the planner planned Next but the select failed.
                            if ordinal == 1 {
                                let stats_model = origin_model.as_deref().unwrap_or(&hop.model);
                                stats.record_s2_no_target(
                                    stats_model,
                                    Some(&e),
                                    hop.deployment_id.as_deref(),
                                );
                            }
                            plan = Plan::Stop;
                        }
                    }
                } else {
                    plan = Plan::Stop;
                }
                let _ = plan;
                // Stop path: the current error is final. hops ≥ 1 only —
                // the first attempt is not a retry hop and never appears
                // in the timeline (§4.1: middle hops are what must not be
                // lost; the first attempt is covered by audit's from marker).
                let hops = if ordinal >= 1 {
                    vec![ExecutedHop {
                        stage: hop.stage,
                        from: from_dep,
                        to: hop.deployment_id,
                        ms: hop_ms,
                        error: Some(hop_error_text(&e)),
                    }]
                } else {
                    Vec::new()
                };
                // Stop path: at ordinal 0 the current error IS the origin
                // error; deeper levels read it off the recursion carrier.
                let first_error = if ordinal == 0 {
                    Some(hop_error_text(&e))
                } else {
                    origin_error.as_deref().map(hop_error_text)
                };
                Err(AttemptErr {
                    error: e,
                    hops,
                    queue_wait_ms,
                    first_error,
                })
            }
        }
    })
}

/// Full per-hop error text for the prompt-log rollback evidence:
/// code-grade classification prefix + the raw error string (upstream
/// bodies included), capped at 8 KiB so pathological bodies stay out of
/// the log. Byte-cap truncation lands on a char boundary.
fn hop_error_text(e: &GatewayError) -> String {
    const CAP: usize = 8 * 1024;
    let mut s = format!(
        "{}: {}",
        boom_core::context_error::error_code_of(e),
        e
    );
    if s.len() > CAP {
        let cut = s
            .char_indices()
            .nth(CAP)
            .map(|(i, _)| i)
            .unwrap_or(s.len());
        s.truncate(cut);
    }
    s
}




/// Re-target the request's upstream custom headers to the retry
/// deployment (moved verbatim from the old boom-rollback attempt.rs;
/// RB-002: a verbatim retry would carry the OLD deployment's customs to
/// the NEW one — wrong upstream identity).
fn rebind_custom_headers(
    req: &mut ChatCompletionRequest,
    from: &Arc<dyn Provider>,
    to: &Arc<dyn Provider>,
) {
    {
        let gh = &mut req.gateway_headers;
        for (k, _) in from.custom_headers() {
            gh.remove(k);
        }
        for (k, v) in to.custom_headers() {
            gh.entry(k.clone()).or_insert_with(|| v.clone());
        }
    }
}

/// Map a flow-control acquire error to its GatewayError (same bodies as
/// the old `acquire_fc_guard` / `swap_fc_guard` — the handler terminal
/// logs them with identical fields).
fn fc_error_to_gateway(e: boom_flowcontrol::FlowControlError, did: &str) -> GatewayError {
    match e {
        boom_flowcontrol::FlowControlError::Timeout { waiters, .. } => {
            GatewayError::FlowControlQueueTimeout {
                deployment_id: did.to_string(),
                waiters,
                message: format!(
                    "Deployment '{}' flow control queue timeout — too many concurrent requests",
                    did
                ),
            }
        }
        boom_flowcontrol::FlowControlError::ContextExceeded {
            context_chars,
            max_context,
            ..
        } => GatewayError::RateLimitExceeded {
            retry_after_secs: None,
            message: format!(
                "Request context ({} chars) exceeds deployment max_context limit ({} chars)",
                context_chars, max_context
            ),
            limit_type: "flow_control_context",
            scope: None,
            scope_id: None,
            plan_name: None,
        },
        boom_flowcontrol::FlowControlError::NoSlot => {
            unreachable!("NoSlot is handled by the caller (pass-through)")
        }
    }
}

/// Planner events → RollbackStats counters — the decision vocabulary the
/// old chain recorded inline. `from` fields come from the planner (the
/// failed hop's deployment id); the fixed-error preference (origin vs
/// current) was already resolved by the planner when it built the event.
fn emit_plan_event(
    stats: &boom_core::context_error::RollbackStats,
    _model: &str,
    _current: &GatewayError,
    _origin: &Option<Arc<GatewayError>>,
    ev: PlanEvent<'_>,
) {
    match ev {
        PlanEvent::Trigger { model, error, from } => {
            stats.record_trigger(model, error, from);
        }
        PlanEvent::S1NoCandidate { model, error, from } => {
            stats.record_s1_no_candidate(model, Some(error), from);
        }
        PlanEvent::S2Unset { model } => {
            stats.record_s2_unset(model);
        }
        PlanEvent::S2PermissionDenied { model } => {
            stats.record_s2_permission_denied(model);
        }
        PlanEvent::S2NoTarget { model, error, from } => {
            stats.record_s2_no_target(model, Some(error), from);
        }
        PlanEvent::S2GateSkipped { model, error, from } => {
            stats.record_s2_gate_skipped(model, error, from);
        }
    }
}

/// Best-first bucketed selection returning the FULL `Selection` (the
/// old decision.rs select_best returned only the provider — the trie
/// hit numbers it computed were dropped, which froze the DFX Trie-Hit
/// at 0 on cross-model rollback; this refactor carries them out).
/// Bucket logic identical: declared `max_context_tokens` descending,
/// undeclared last; the full policy pipeline runs on the best
/// non-empty bucket.
fn select_best_selection(
    router: &boom_routing::Router,
    model: &str,
    candidates: &[Arc<dyn Provider>],
    key_hash: Option<&str>,
    input_chars: u64,
    prepared: &PreparedPrefix,
) -> Option<Selection> {
    if candidates.is_empty() {
        return None;
    }
    let mut tiers: Vec<u64> = candidates.iter().filter_map(|c| c.max_context_tokens()).collect();
    tiers.sort_unstable_by(|a, b| b.cmp(a));
    tiers.dedup();
    for tier in tiers {
        let bucket: Vec<Arc<dyn Provider>> = candidates
            .iter()
            .filter(|c| c.max_context_tokens() == Some(tier))
            .cloned()
            .collect();
        if bucket.is_empty() {
            continue;
        }
        if let Some(sel) =
            router.select_with_candidates(model, &bucket, key_hash, input_chars, prepared)
        {
            return Some(sel);
        }
    }
    let undeclared: Vec<Arc<dyn Provider>> = candidates
        .iter()
        .filter(|c| c.max_context_tokens().is_none())
        .cloned()
        .collect();
    if undeclared.is_empty() {
        return None;
    }
    router.select_with_candidates(model, &undeclared, key_hash, input_chars, prepared)
}

// ── Call flavors ────────────────────────────────────────────────────────
// Non-capturing fn pointers coercible to CallFn<AttemptValue>. The value
// is boxed once per request; the handler's match site downcasts it back
// (the flavor that created it is known statically by the branch).

/// Streaming flavor: returns the ChatStream boxed as AttemptValue.
pub fn call_stream(
    p: Arc<dyn Provider>,
    r: &ChatCompletionRequest,
    cc: Option<ProviderCallContext>,
) -> Pin<Box<dyn Future<Output = Result<AttemptValue, GatewayError>> + Send + '_>> {
    Box::pin(async move {
        match cc {
            Some(c) => p.chat_stream_with_context(r, c).await,
            None => p.chat_stream(r).await,
        }
        .map(|s| AttemptValue(Box::new(s)))
    })
}

/// Non-streaming flavor: returns the ChatCompletionResponse boxed.
pub fn call_chat(
    p: Arc<dyn Provider>,
    r: &ChatCompletionRequest,
    cc: Option<ProviderCallContext>,
) -> Pin<Box<dyn Future<Output = Result<AttemptValue, GatewayError>> + Send + '_>> {
    Box::pin(async move {
        match cc {
            Some(c) => p.chat_with_context(r, c).await,
            None => p.chat(r).await,
        }
        .map(|resp| AttemptValue(Box::new(resp)))
    })
}
