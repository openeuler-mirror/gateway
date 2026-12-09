//! Two-hop retry orchestration (docs/rollback-design.md §4): stage1
//! (same-model best candidate) → stage2 (cross-model rollback target).
//! Each hop reuses the shipped attempt core — guard swap, verbatim re-call,
//! identity rebinding — and records its stats with the s1_/s2_ stage
//! prefix. Flat: at most two hops, no recursion, no re-dispatch of the
//! stage2 result (design U3).

use super::decision::{
    select_best, stage2_gate, stage_candidates, ErrorClass, ErrorDispatch, FallbackStage,
    RollbackRoute, Stage2Gate,
};

/// Everything the retry orchestration needs from the calling context.
/// Replaces a direct `&AppState` dependency so this crate stands alone —
/// boom-main constructs it from its state, tests construct it from fakes.
pub struct RollbackCtx<'a> {
    /// Router for the retry selects (full policy pipeline) + target pool
    /// lookup.
    pub router: &'a boom_routing::Router,
    /// Flow controller for the guard swap (release old slot, acquire new).
    pub flow_controller: &'a boom_flowcontrol::FlowController,
    /// Observability counters (s1_/s2_ chain vocabulary, design §6.1).
    pub stats: &'a boom_core::context_error::RollbackStats,
    /// Identification patterns (`router_settings.rollback.patterns`).
    pub patterns: &'a [String],
    /// Flow-control queue timeout in seconds.
    pub fc_queue_timeout_secs: u64,
    /// Cross-model permission gate (PR #184 review, S2): decides whether a
    /// stage2 target model is accessible for this key. Runs at CHAIN time —
    /// never on the request's success path. `None` = no gate (allow all;
    /// dt-test direct calls without an auth context).
    pub perm_gate: Option<&'a (dyn Fn(&str) -> bool + Send + Sync)>,
}

use boom_core::error::GatewayError;
use boom_core::provider::{Provider, ProviderCallContext};
use boom_core::types::{ChatCompletionRequest, ChatCompletionResponse, ChatStream};
use std::sync::Arc;

/// One executed hop of the retry chain — carried back to the handler for
/// per-hop trace/audit rendering (design §4.1: the A1→A2→B1 chain records
/// TWO hop lines, the middle hop must not be lost).
#[derive(Debug, Clone)]
pub struct RollbackHop {
    pub stage: FallbackStage,
    pub from: Option<String>,
    pub to: Option<String>,
    /// The hop's retry-call duration (ms).
    pub ms: u64,
}

/// Result of the rollback chain. `NoRetry` leaves everything untouched —
/// the handler runs its normal error path with the original error.
pub enum RollbackOutcome<T> {
    NoRetry,
    /// The chain retried (one or both hops; see `hops`). `result` is the
    /// LAST call's outcome; the identities are what the handler should use
    /// from here on (audit, trace, inflight, Ok-continuation). `stage` is
    /// the hop that produced `result` (drives the audit suffix).
    Retried {
        result: Result<T, GatewayError>,
        provider: Arc<dyn Provider>,
        deployment_id: Option<String>,
        /// Re-acquired flow-control guard for the serving deployment (the
        /// failed one's slot was released).
        fc_guard: Option<boom_flowcontrol::FlowControlGuard>,
        /// The ORIGINAL failed deployment (audit from→to marker).
        from_deployment_id: Option<String>,
        /// The hop whose call produced `result`.
        stage: FallbackStage,
        /// Every executed hop, in order (per-hop trace/audit rendering).
        hops: Vec<RollbackHop>,
        /// The model whose pool the serving provider belongs to — equals
        /// the requested model for stage1, the rollback target for
        /// stage2. The handler uses this for kvc trie recording: a
        /// cross-model success must learn under the TARGET model's trie
        /// (the prefix→worker affinity is only useful there), NOT under
        /// the source model's trie (a worker that will never appear in
        /// the source pool's candidate set = dead entry).
        serving_model: String,
    },
}

/// Release the failed deployment's slot, acquire one for the fallback.
/// A guard-acquisition failure becomes the retry's error (the handler's
/// uniform error path reports it). FlowControlError → GatewayError mirrors
/// acquire_fc_guard's mapping, minus the queue-wait DFX (the error payload
/// still carries deployment_id + waiter count).
async fn swap_fc_guard(
    ctx: &RollbackCtx<'_>,
    old_guard: Option<boom_flowcontrol::FlowControlGuard>,
    new_deployment_id: &str,
    input_chars: u64,
    is_vip: bool,
    key_alias: Option<String>,
    key_hash: Option<&str>,
    model: &str,
) -> (
    Option<boom_flowcontrol::FlowControlGuard>,
    Result<(), GatewayError>,
) {
    drop(old_guard); // release the failed deployment's slot first
    let timeout = std::time::Duration::from_secs(ctx.fc_queue_timeout_secs);
    match ctx
        .flow_controller
        .acquire(
            new_deployment_id,
            input_chars,
            timeout,
            is_vip,
            key_alias,
            key_hash.map(str::to_string),
            Some(model.to_string()),
        )
        .await
    {
        Ok(g) => (Some(g), Ok(())),
        Err(boom_flowcontrol::FlowControlError::Timeout { waiters, .. }) => (
            None,
            Err(GatewayError::FlowControlQueueTimeout {
                deployment_id: new_deployment_id.to_string(),
                waiters,
                message: format!(
                    "Deployment '{}' flow control queue timeout during rollback retry",
                    new_deployment_id
                ),
            }),
        ),
        // NoSlot mirrors acquire_fc_guard's semantics: the deployment has no
        // flow-control configuration (no max_inflight) → pass-through with no
        // guard, NOT an error. Treating it as one would wrongly reject every
        // rollback to an unconfigured deployment (e2e-caught).
        Err(boom_flowcontrol::FlowControlError::NoSlot) => (None, Ok(())),
        Err(boom_flowcontrol::FlowControlError::ContextExceeded {
            context_chars,
            max_context,
            ..
        }) => (
            None,
            Err(GatewayError::RateLimitExceeded {
                retry_after_secs: None,
                message: format!(
                    "Rollback retry context ({} chars) exceeds deployment max_context ({})",
                    context_chars, max_context
                ),
                limit_type: "flow_control_context",
                scope: None,
                scope_id: None,
                plan_name: None,
            }),
        ),
    }
}

/// Parts of a hop outcome the next hop (or the return) needs.
struct HopOutcome<T> {
    result: Result<T, GatewayError>,
    provider: Arc<dyn Provider>,
    deployment_id: Option<String>,
    fc_guard: Option<boom_flowcontrol::FlowControlGuard>,
    stage: FallbackStage,
}

/// Terminal-settlement guard (2026-12-01, invariant ③ closure): a client
/// disconnect drops the WHOLE request future; when that lands between the
/// selection counter and the terminal record, the terminal bucket is lost
/// forever — `s1_selected` stays ahead of its terminals and the invariant
/// never reconciles (production 触发4/失败3; stress runs produced
/// thousands under client-timeout overload). The guard arms at selection
/// and records a `*_cancelled` terminal on Drop unless the real terminal
/// was recorded first (`settled`).
struct TerminalGuard<'a> {
    stats: &'a boom_core::context_error::RollbackStats,
    model: &'a str,
    cross: bool,
    from: Option<&'a str>,
    to: Option<&'a str>,
    settled: bool,
}

impl Drop for TerminalGuard<'_> {
    fn drop(&mut self) {
        if !self.settled {
            if self.cross {
                self.stats
                    .record_s2_cancelled(self.model, self.from, self.to);
            } else {
                self.stats
                    .record_s1_cancelled(self.model, self.from, self.to);
            }
        }
    }
}

/// Retry core (design §2.1): classify → stage1 (same-model best candidate)
/// → on failure, stage2 (cross-model target best candidate). One guard
/// swap + one verbatim re-call per hop; the caller passes the request it
/// saved (clone) and the identities of the failed attempt; on `Retried`
/// the caller rebinds provider/deployment_id/fc_guard to the returned
/// values and treats `result` as the call outcome.
///
/// The ONLY per-flavor difference is the provider invocation (stream vs
/// non-stream), passed as a boxed-future closure (async closures are not
/// stable). All decision recording and retry bookkeeping lives here ONCE
/// — the two flavors used to duplicate ~110 lines that drifted apart once
/// (an invariant-comment divergence silently broke a patch).
///
/// `target_models` is the model-level rollback target list in priority
/// order (empty = stage2 can never fire). The permission gate filters it
/// HERE, at chain time; a non-empty list whose every entry is gated out
/// records `s2_permission_denied` (invariant ② stays exact: the counter
/// only ever increments with a chain trigger on the LHS). The ORIGINAL
/// error class dispatches BOTH hops' candidate sets (design U3: no
/// mid-chain re-classification — a too-large request stays a too-large
/// request whichever instance reports it).
#[allow(clippy::too_many_arguments)]
async fn rollback<T, F>(
    ctx: &RollbackCtx<'_>,
    first_error: &GatewayError,
    req: &ChatCompletionRequest,
    call_ctx: Option<ProviderCallContext>,
    failed_provider: Arc<dyn Provider>,
    failed_deployment_id: Option<String>,
    fc_guard: Option<boom_flowcontrol::FlowControlGuard>,
    is_vip: bool,
    key_alias: Option<String>,
    route: &RollbackRoute<'_>,
    target_models: &[String],
    call: F,
) -> RollbackOutcome<T>
where
    F: for<'a> Fn(
        Arc<dyn Provider>,
        &'a ChatCompletionRequest,
        Option<ProviderCallContext>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<T, GatewayError>> + Send + 'a>,
    >,
{
    let dispatch = ErrorDispatch::of(first_error, ctx.patterns);
    // Chain entry — every capable-pool trigger counts exactly once (inv ①).
    ctx.stats
        .record_trigger(route.model, first_error, failed_deployment_id.as_deref());

    let mut hops: Vec<RollbackHop> = Vec::new();
    // The currently-held flow-control slot: the ORIGINAL failed
    // deployment's guard until a hop swaps it, then that hop's guard.
    let mut guard_owned = fc_guard;

    // ── stage1: same-model best candidate (design §2.1) ──
    // Stage1 context-class fallback (design §3, B-ruling extension
    // 2026-11-28 #2 — heterogeneous pools): when the declared-minus-failed
    // candidate set is empty (the sole declared instance IS the failed
    // one, or the pool declares nothing), fall back to ALL remaining
    // instances for one plain-ordered attempt. Same rationale as the
    // stage2 fallback: a pool that declares one instance is often
    // deliberately heterogeneous — the undeclared siblings' real ceilings
    // are unknown, not provably insufficient. Uniform chain rule:
    // declared preferred, undeclared = lowest-bucket last resort, always
    // one bounded try.
    let mut s1_cands = if dispatch.class == ErrorClass::Context {
        // Declared candidates, gated by the parsed request size (§4.2
        // mirror at stage1): a declared tier below the request is
        // PROVABLY futile — the error already told us the request exceeds
        // it, retrying on a same-or-smaller declared instance just burns
        // a seconds-level round trip.
        let declared = stage_candidates(
            route.candidates,
            Some(&failed_provider),
            ErrorClass::Context,
        );
        match dispatch.requested_tokens {
            Some(requested) => declared
                .into_iter()
                .filter(|c| c.max_context_tokens().is_none_or(|t| t >= requested))
                .collect(),
            None => declared,
        }
    } else {
        stage_candidates(route.candidates, Some(&failed_provider), dispatch.class)
    };
    // B-extension fallback (context only, undeclared siblings ONLY — the
    // declared ones just gated out must not come back): when no declared
    // candidate survives (sole declared IS the failed one, all declared
    // tiers gated out, or the pool declares nothing), undeclared siblings
    // are genuine unknown — one plain-ordered try.
    if s1_cands.is_empty() && dispatch.class == ErrorClass::Context {
        s1_cands = route
            .candidates
            .iter()
            .filter(|c| c.max_context_tokens().is_none())
            .filter(|c| !Arc::ptr_eq(c, &failed_provider))
            .cloned()
            .collect();
    }
    let s1_target = if s1_cands.is_empty() {
        ctx.stats.record_s1_no_candidate(
            route.model,
            Some(first_error),
            failed_deployment_id.as_deref(),
        );
        None
    } else {
        let picked = select_best(
            ctx.router,
            route.model,
            &s1_cands,
            route.key_hash,
            route.input_chars,
            route.prefix_bytes,
        );
        if picked.is_none() {
            // Non-empty candidates always yield a selection in practice;
            // defensive branch keeps invariant ① intact.
            ctx.stats.record_s1_no_candidate(
                route.model,
                Some(first_error),
                failed_deployment_id.as_deref(),
            );
        } else {
            ctx.stats.record_s1_selected(
                route.model,
                failed_deployment_id.as_deref(),
                picked.as_ref().and_then(|p| p.deployment_id()),
            );
        }
        picked
    };

    // Execute stage1 when a candidate exists.
    let mut last: Option<HopOutcome<T>> = None;
    if let Some(target) = s1_target {
        let new_id = target.deployment_id().map(str::to_string);
        // Cancellation backstop: armed from selection until the terminal
        // record below (see TerminalGuard). Covers the guard-swap await and
        // the retry call itself.
        let mut s1_terminal = TerminalGuard {
            stats: ctx.stats,
            model: route.model,
            cross: false,
            from: failed_deployment_id.as_deref(),
            to: new_id.as_deref(),
            settled: false,
        };
        let (new_guard, guard_err) = swap_fc_guard(
            ctx,
            guard_owned.take(),
            new_id.as_deref().unwrap_or(""),
            route.input_chars,
            is_vip,
            key_alias.clone(),
            route.key_hash,
            route.model,
        )
        .await;
        if let Some(ge) = guard_err.as_ref().err() {
            ctx.stats.record_s1_guard_error(
                route.model,
                ge,
                failed_deployment_id.as_deref(),
                new_id.as_deref(),
            );
        }
        let retry_start = std::time::Instant::now();
        let guard_failed = guard_err.is_err();
        let result = match guard_err {
            Err(e) => Err(e),
            Ok(()) => {
                // Error-path body copy: the retry needs rebound upstream
                // headers (RB-002), and the borrowed original must survive
                // for a possible stage2. The steady-state (success) path
                // never reaches this clone.
                let mut retry_req = req.clone();
                rebind_custom_headers(&mut retry_req, &failed_provider, &target);
                call(target.clone(), &retry_req, call_ctx.clone()).await
            }
        };
        let ms = retry_start.elapsed().as_millis() as u64;
        hops.push(RollbackHop {
            stage: FallbackStage::Same,
            from: failed_deployment_id.clone(),
            to: new_id.clone(),
            ms,
        });
        match &result {
            Ok(_) => {
                ctx.stats.record_s1_success(
                    route.model,
                    first_error,
                    ms,
                    failed_deployment_id.as_deref(),
                    new_id.as_deref(),
                );
            }
            // Guard-swap failure is terminal (no call was made) — counted
            // as guard_error, does NOT flow into stage2 (inv ②).
            Err(ref e) if !guard_failed => {
                ctx.stats.record_s1_error(
                    route.model,
                    e,
                    failed_deployment_id.as_deref(),
                    new_id.as_deref(),
                );
            }
            Err(_) => {}
        }
        // Real terminal recorded — disarm the cancellation backstop and
        // release its borrow before `new_id` moves into the outcome.
        s1_terminal.settled = true;
        drop(s1_terminal);
        last = Some(HopOutcome {
            result,
            provider: target,
            deployment_id: new_id,
            fc_guard: new_guard,
            stage: FallbackStage::Same,
        });
    }

    // ── stage2: cross-model rollback target — only when stage1 failed or
    // had no candidate (design §2.1). Guard failures are terminal. ──
    // Track the model whose pool is serving — starts as the requested
    // model, switches to the target model when stage2 fires. Used for
    // kvc trie recording (cross-model learning under the TARGET trie).
    let mut serving_model = route.model.to_string();
    let enter_stage2 = match &last {
        None => true, // stage1 never fired
        Some(h) => h.result.is_err() && !is_guard_failure(&h.result),
    };
    if !enter_stage2 {
        return finish(last, failed_deployment_id, hops, serving_model);
    }

    // Owned copies of the stage2 inputs — the immutable borrow of `last`
    // ends here so the guard take below can borrow it mutably. The
    // driving error for the tree codes is the ORIGIN error (the
    // "修复了什么错误" semantics — the error the client would have seen).
    let from_id: Option<String> = match &last {
        Some(h) => h.deployment_id.clone(),
        None => failed_deployment_id.clone(),
    };
    let from_id = from_id.as_deref();

    // Target configured? The permission gate (ctx.perm_gate) filters the
    // list HERE — at chain time, never on the request's success path
    // (PR #184 review: the eager per-request check paid N check_model_access
    // calls on every request and inflated s2_permission_denied without a
    // chain trigger, breaking invariant ②). Empty/invalid entries → unset;
    // a non-empty list whose every usable entry is gated out →
    // permission_denied (client still sees the stage1 error).
    let usable: Vec<&str> = target_models
        .iter()
        .map(String::as_str)
        .filter(|t| !t.is_empty() && *t != route.model)
        .collect();
    if usable.is_empty() {
        ctx.stats.record_s2_unset(route.model);
        return finish(last, failed_deployment_id, hops, serving_model);
    }
    let gate = |t: &str| ctx.perm_gate.map(|g| g(t)).unwrap_or(true);
    let Some(target_model) = usable.into_iter().find(|t| gate(t)) else {
        ctx.stats.record_s2_permission_denied(route.model);
        return finish(last, failed_deployment_id, hops, serving_model);
    };

    // Target pool candidates.
    let t_pool = ctx.router.candidates_for(target_model).unwrap_or_default();
    if t_pool.is_empty() {
        ctx.stats
            .record_s2_no_target(route.model, Some(first_error), from_id);
        return finish(last, failed_deployment_id, hops, serving_model);
    }

    // Context capability gate (design §4.2): provably futile target → skip.
    if let Stage2Gate::Skip { .. } = stage2_gate(&dispatch, &t_pool) {
        ctx.stats
            .record_s2_gate_skipped(route.model, first_error, from_id);
        return finish(last, failed_deployment_id, hops, serving_model);
    }

    // stage2 candidates: same per-class rule on the TARGET pool (U6), no
    // failed-instance exclusion (the failed instance is in the source pool).
    // Context-class fallback (design §4.2, ruling B 2026-11-28): an
    // ALL-undeclared TARGET pool still gets ONE plain-ordered attempt — a
    // cross-model undeclared instance is genuine unknown (a different
    // model's real ceiling may be far larger), unlike a same-pool
    // undeclared sibling (same deployment config ≈ same ceiling — which is
    // why stage1 keeps the declared-only rule for context errors).
    let mut s2_cands = stage_candidates(&t_pool, None, dispatch.class);
    if s2_cands.is_empty() && dispatch.class == ErrorClass::Context && !t_pool.is_empty() {
        s2_cands = t_pool.clone();
    }
    if s2_cands.is_empty() {
        ctx.stats
            .record_s2_no_target(route.model, Some(first_error), from_id);
        return finish(last, failed_deployment_id, hops, serving_model);
    }

    serving_model = target_model.to_string();
    // stage2 select: pass the ACTUAL prefix bytes (U7 revised 2026-11-28:
    // cross-model trie affinity IS meaningful — if stage2 to model B
    // succeeded with prefix P on worker B1, future stage2 attempts to B
    // with the same prefix should prefer B1, which has the KV cache) — no cache affinity across
    // models, and never poison the source model's trie.
    let Some(p2) = select_best(
        ctx.router,
        target_model,
        &s2_cands,
        route.key_hash,
        route.input_chars,
        route.prefix_bytes,
    ) else {
        ctx.stats
            .record_s2_no_target(route.model, Some(first_error), from_id);
        return finish(last, failed_deployment_id, hops, serving_model);
    };
    ctx.stats
        .record_s2_selected(route.model, from_id, p2.deployment_id());

    let new_id = p2.deployment_id().map(str::to_string);
    // Cancellation backstop for the stage2 hop (same rationale as stage1).
    let mut s2_terminal = TerminalGuard {
        stats: ctx.stats,
        model: route.model,
        cross: true,
        from: from_id,
        to: new_id.as_deref(),
        settled: false,
    };
    // Guard swap: release the currently-held slot — the ORIGINAL failed
    // deployment's (stage1 never fired) or stage1's retry deployment's.
    let carry_guard = guard_owned
        .take()
        .or_else(|| last.as_mut().and_then(|h| h.fc_guard.take()));
    let (new_guard, guard_err) = swap_fc_guard(
        ctx,
        carry_guard,
        new_id.as_deref().unwrap_or(""),
        route.input_chars,
        is_vip,
        key_alias.clone(),
        route.key_hash,
        target_model,
    )
    .await;
    if let Some(ge) = guard_err.as_ref().err() {
        ctx.stats
            .record_s2_guard_error(route.model, ge, from_id, new_id.as_deref());
    }
    let retry_start = std::time::Instant::now();
    let guard_failed = guard_err.is_err();
    let result = match guard_err {
        Err(e) => Err(e),
        Ok(()) => {
            let prev = last.as_ref().map(|h| h.provider.clone());
            let mut retry_req = req.clone();
            if let Some(prev_provider) = prev {
                rebind_custom_headers(&mut retry_req, &prev_provider, &p2);
            } else {
                rebind_custom_headers(&mut retry_req, &failed_provider, &p2);
            }
            call(p2.clone(), &retry_req, call_ctx).await
        }
    };
    let ms = retry_start.elapsed().as_millis() as u64;
    hops.push(RollbackHop {
        stage: FallbackStage::Cross,
        from: from_id.map(str::to_string),
        to: new_id.clone(),
        ms,
    });
    match &result {
        Ok(_) => {
            ctx.stats
                .record_s2_success(route.model, first_error, ms, from_id, new_id.as_deref());
        }
        Err(ref e) if !guard_failed => {
            ctx.stats
                .record_s2_error(route.model, e, from_id, new_id.as_deref());
        }
        Err(_) => {}
    }
    // Real terminal recorded — disarm the cancellation backstop and
    // release its borrow before `new_id` moves into the outcome.
    s2_terminal.settled = true;
    drop(s2_terminal);
    // The stage2 outcome replaces `last` — it is the chain's final word.
    last = Some(HopOutcome {
        result,
        provider: p2,
        deployment_id: new_id,
        fc_guard: new_guard,
        stage: FallbackStage::Cross,
    });

    finish(last, failed_deployment_id, hops, serving_model)
}

/// Re-target the request's upstream custom headers to the retry
/// deployment. The merged `gateway_headers` map was composed for the
/// FAILED deployment (routes.rs compose_gateway_headers: gateway-injected
/// > deployment custom > client whitelist); a verbatim retry would carry
/// > the OLD deployment's customs to the NEW one — wrong upstream identity
/// > (e2e RB-002: instance-tagging headers made the retry hit the same
/// > injected failure). Gateway-injected and whitelist entries survive; the
/// > new deployment's customs fill their place (compose-order preserved:
/// > whitelist wins name collisions, matching the original precedence's
/// > intent for surviving entries).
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

/// A hop result that is a guard-swap failure (no provider call was made —
/// terminal; guard failures do not chain into stage2). Only swap_fc_guard
/// produces these two variants; a provider call never does.
fn is_guard_failure<T>(result: &Result<T, GatewayError>) -> bool {
    matches!(
        result,
        Err(GatewayError::FlowControlQueueTimeout { .. })
            | Err(GatewayError::RateLimitExceeded {
                limit_type: "flow_control_context",
                ..
            })
    )
}

fn finish<T>(
    last: Option<HopOutcome<T>>,
    failed_deployment_id: Option<String>,
    hops: Vec<RollbackHop>,
    serving_model: String,
) -> RollbackOutcome<T> {
    match last {
        Some(h) => RollbackOutcome::Retried {
            result: h.result,
            provider: h.provider,
            deployment_id: h.deployment_id,
            fc_guard: h.fc_guard,
            from_deployment_id: failed_deployment_id,
            stage: h.stage,
            hops,
            serving_model,
        },
        None => RollbackOutcome::NoRetry,
    }
}

/// Streaming retry — same contract as [`rollback`]. The request is
/// borrowed: the caller (handler) keeps ownership, so the success path
/// carries zero body copies; each fired hop pays one body copy for the
/// upstream-header rebind (RB-002) on the error path only.
pub async fn attempt_rollback_stream(
    ctx: &RollbackCtx<'_>,
    first_error: &GatewayError,
    req: &ChatCompletionRequest,
    call_ctx: Option<ProviderCallContext>,
    failed_provider: Arc<dyn Provider>,
    failed_deployment_id: Option<String>,
    fc_guard: Option<boom_flowcontrol::FlowControlGuard>,
    is_vip: bool,
    key_alias: Option<String>,
    route: &RollbackRoute<'_>,
    target_models: &[String],
) -> RollbackOutcome<ChatStream> {
    rollback(
        ctx,
        first_error,
        req,
        call_ctx,
        failed_provider,
        failed_deployment_id,
        fc_guard,
        is_vip,
        key_alias,
        route,
        target_models,
        |p, r, cc| {
            Box::pin(async move {
                match cc {
                    Some(c) => p.chat_stream_with_context(r, c).await,
                    None => p.chat_stream(r).await,
                }
            })
        },
    )
    .await
}

/// Non-streaming retry — same contract as [`rollback`].
pub async fn attempt_rollback_call(
    ctx: &RollbackCtx<'_>,
    first_error: &GatewayError,
    req: &ChatCompletionRequest,
    call_ctx: Option<ProviderCallContext>,
    failed_provider: Arc<dyn Provider>,
    failed_deployment_id: Option<String>,
    fc_guard: Option<boom_flowcontrol::FlowControlGuard>,
    is_vip: bool,
    key_alias: Option<String>,
    route: &RollbackRoute<'_>,
    target_models: &[String],
) -> RollbackOutcome<ChatCompletionResponse> {
    rollback(
        ctx,
        first_error,
        req,
        call_ctx,
        failed_provider,
        failed_deployment_id,
        fc_guard,
        is_vip,
        key_alias,
        route,
        target_models,
        |p, r, cc| {
            Box::pin(async move {
                match cc {
                    Some(c) => p.chat_with_context(r, c).await,
                    None => p.chat(r).await,
                }
            })
        },
    )
    .await
}
