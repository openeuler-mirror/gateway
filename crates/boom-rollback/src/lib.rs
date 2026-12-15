//! Rollback — standalone crate (docs/rollback-design.md §4; refactored
//! 2026-12-14 "attempt unified entry").
//!
//! Submodules:
//! - [`decision`]: error-class dispatch, per-class candidate sets, unified
//!   best-first selection, stage2 context capability gate. Pure — no side
//!   effects. (Unchanged by the refactor.)
//! - [`plan`]: the PLANNER — pure "what next" decision after a failed hop
//!   (stage1 candidate construction, stage2 target/permission/capability
//!   gates). Emits observable events via callback; no async, no provider
//!   calls, no flow control, no health calls.
//! - [`finalize`]: 502→400 passthrough conversion.
//!
//! The retry LOOP (guard swap, header rebind, verbatim re-call, outcome
//! packaging) moved to boom-main's `dispatch::attempt()` — the single
//! execution entry that calls a provider, reports health at the
//! call-result moment (Err → report the hop's deployment, Ok → reset
//! the serving deployment), and asks [`plan::decide`] for the next hop.
//! stage1/stage2 are now data produced by the planner, not code paths
//! in this crate. This crate holds no `boom-flowcontrol` dependency.
//!
//! The identifier and the `RollbackStats` counters live in
//! `boom-core/src/context_error.rs` — the leaf crate, so boom-dashboard
//! can read them without depending on this crate or boom-main. The
//! handler glue stays in boom-main (`routes.rs` / `dispatch.rs`) where
//! it has access to handler-local state.
//!
//! Retry semantics (design U3, preserved by construction): at most TWO
//! sequential hops — `plan::decide` never answers Next at hop 2. Each
//! hop re-sends the request VERBATIM. Client-transparent (admission
//! errors precede any SSE byte).

pub mod decision;
pub mod finalize;
pub mod plan;

pub use decision::{
    chain_capable, select_best, stage2_gate, stage_candidates, ErrorClass, ErrorDispatch,
    FallbackStage, RollbackRoute, Stage2Gate,
};
pub use finalize::finalize_error;
pub use plan::{decide, Hop, HopRoute, Plan, PlanCtx, PlanEvent};

// Re-export for callers that reference the stats via this crate.
pub use boom_core::context_error::RollbackStats;

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use async_trait::async_trait;
    use boom_core::error::GatewayError;
    use boom_core::kv_event::PreparedPrefix;
    use boom_core::provider::Provider;
    use boom_core::types::{ChatCompletionRequest, ChatCompletionResponse, ChatStream};
    use boom_routing::Router;
    use std::sync::Arc;

    /// Identity-only provider with rollback surface fields. pub(crate) so
    /// submodule tests (plan.rs) can build planner inputs.
    pub(crate) struct FakeProvider {
        pub dep: &'static str,
        pub max_ctx: Option<u64>,
    }

    #[async_trait]
    impl Provider for FakeProvider {
        async fn chat(
            &self,
            _request: &ChatCompletionRequest,
        ) -> Result<ChatCompletionResponse, GatewayError> {
            unimplemented!("rollback tests only inspect identity/selection")
        }
        async fn chat_stream(
            &self,
            _request: &ChatCompletionRequest,
        ) -> Result<ChatStream, GatewayError> {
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
        fn max_context_tokens(&self) -> Option<u64> {
            self.max_ctx
        }
    }

    fn declared(dep: &'static str, ctx: u64) -> Arc<dyn Provider> {
        Arc::new(FakeProvider {
            dep,
            max_ctx: Some(ctx),
        })
    }

    fn undeclared(dep: &'static str) -> Arc<dyn Provider> {
        Arc::new(FakeProvider { dep, max_ctx: None })
    }

    fn patterns() -> Vec<String> {
        boom_core::context_error::DEFAULT_CONTEXT_ERROR_PATTERNS
            .iter()
            .map(|p| p.to_string())
            .collect()
    }

    fn ctx_error(requested: Option<u64>) -> GatewayError {
        let msg = match requested {
            Some(r) => format!(
                "{{\"error\":{{\"code\":\"InputTokenExceeded\",\"message\":\"This model's maximum input length is 200000 tokens. However, you requested {} tokens.\"}}}}",
                r
            ),
            None => r#"{"error":{"code":"InputTokenExceeded","message":"too long"}}"#.to_string(),
        };
        GatewayError::UpstreamError {
            status: 400,
            message: msg,
        }
    }

    fn router(model: &str, cands: Vec<Arc<dyn Provider>>) -> Arc<Router> {
        let store = Arc::new(boom_routing::DeploymentStore::new());
        for p in cands {
            store.add_deployment(model, p);
        }
        Arc::new(Router::new(
            store,
            Arc::new(boom_routing::AliasStore::new()),
            Arc::new(boom_routing::RoundRobinPolicy::new()),
        ))
    }

    // ── select_best: unified best-first bucketing (design §3 / U2) ──

    #[test]
    fn select_best_picks_highest_declared_tier() {
        // 2×200K + 1×500K + 1×1M → best bucket = 1M (NOT the old
        // "smallest satisfying 500K" — that rule was deliberately retired).
        let cands = vec![
            declared("d200a", 200_000),
            declared("d200b", 200_000),
            declared("d500", 500_000),
            declared("d1m", 1_000_000),
        ];
        let r = router("m", cands.clone());
        let picked = select_best(&r, "m", &cands, Some("k1"), 100, &PreparedPrefix::default())
            .expect("selection exists");
        assert_eq!(picked.deployment_id(), Some("d1m"));
    }

    #[test]
    fn select_best_excludes_failed_and_undeclared_last() {
        // Availability class over a mixed pool minus the failed instance:
        // best bucket = 1M; undeclared instances are the LAST resort.
        let cands = vec![
            declared("d200a", 200_000),
            declared("d1m", 1_000_000),
            undeclared("dx"),
        ];
        let failed = cands[0].clone();
        let cands = stage_candidates(&cands, Some(&failed), ErrorClass::Availability);
        let r = router("m", cands.clone());
        let picked = select_best(&r, "m", &cands, None, 0, &PreparedPrefix::default())
            .expect("selection exists");
        assert_eq!(picked.deployment_id(), Some("d1m"));
    }

    #[test]
    fn select_best_all_undeclared_falls_to_plain_pipeline() {
        // All-undeclared pool: single bucket, the policy pipeline decides.
        let cands = vec![undeclared("u1"), undeclared("u2")];
        let r = router("m", cands.clone());
        let picked = select_best(&r, "m", &cands, None, 0, &PreparedPrefix::default())
            .expect("selection exists");
        assert!(picked.deployment_id() == Some("u1") || picked.deployment_id() == Some("u2"));
    }

    // ── chain_capable: the handler's clone gate (design §3.3) ──

    #[test]
    fn chain_capable_gate() {
        // stage1 needs ≥2 instances; stage2 needs a target. Declarations
        // alone never warrant a clone.
        assert!(chain_capable(2, false));
        assert!(!chain_capable(1, false));
        assert!(chain_capable(1, true));
        assert!(!chain_capable(0, false));
    }

    // ── stage2 gate end-to-end with the dispatch (design §4.2) ──

    #[test]
    fn stage2_gate_end_to_end() {
        // requested 250K vs target pool best 200K → provably futile → skip.
        let dispatch = ErrorDispatch::of(&ctx_error(Some(250_000)), &patterns());
        assert_eq!(dispatch.class, ErrorClass::Context);
        assert_eq!(dispatch.requested_tokens, Some(250_000));
        let target_pool = vec![declared("t200", 200_000)];
        assert!(matches!(
            stage2_gate(&dispatch, &target_pool),
            Stage2Gate::Skip { .. }
        ));

        // requested unparsed → proceed (try once, conservative).
        let dispatch = ErrorDispatch::of(&ctx_error(None), &patterns());
        assert!(matches!(
            stage2_gate(&dispatch, &target_pool),
            Stage2Gate::Proceed
        ));

        // Non-context error → never gated.
        let e500 = GatewayError::UpstreamError {
            status: 500,
            message: "boom".into(),
        };
        let dispatch = ErrorDispatch::of(&e500, &patterns());
        assert_eq!(dispatch.class, ErrorClass::Availability);
        assert!(matches!(
            stage2_gate(&dispatch, &target_pool),
            Stage2Gate::Proceed
        ));
    }

    // ── finalize: 400 passthrough on the FINAL error (design U10) ──

    #[test]
    fn finalize_converts_identified_context_error() {
        let e = ctx_error(Some(250_000));
        assert_eq!(
            finalize_error(e, &patterns(), None, None, None, false).status_code(),
            400
        );
    }

    #[test]
    fn finalize_passthrough_non_context() {
        let e3 = GatewayError::UpstreamError {
            status: 400,
            message: "other".into(),
        };
        assert_eq!(
            finalize_error(e3, &patterns(), None, None, None, false).status_code(),
            502
        );
    }
}
