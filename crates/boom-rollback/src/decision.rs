//! L1+L2 decision (docs/rollback-design.md §2-§4): error-class dispatch,
//! per-class candidate sets, unified best-first selection, and the stage2
//! context capability gate. Pure — no AppState, no side effects; every
//! exit is a named reason the stats can count.

use boom_core::error::GatewayError;
use boom_core::kv_event::PreparedPrefix;
use boom_core::provider::Provider;
use boom_routing::Router;
use std::sync::Arc;

/// Which hop a retry executed on — recorded on stats edges (the s1_/s2_
/// event prefix), the audit schedule_policy suffix (+rollback /
/// +rollback-cross) and trace hop lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FallbackStage {
    /// stage1 — same-model retry.
    Same,
    /// stage2 — cross-model retry on the rollback target.
    Cross,
}

impl FallbackStage {
    /// Short label for trace/audit rendering.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Same => "same",
            Self::Cross => "cross",
        }
    }

    /// Audit schedule_policy suffix (rollback-design.md §4.1): stage1 keeps
    /// the legacy `+rollback`; stage2 uses `+rollback-cross` which contains
    /// the `+rollback` substring — existing ILIKE filters match both.
    pub fn audit_suffix(&self) -> &'static str {
        match self {
            Self::Same => "+rollback",
            Self::Cross => "+rollback-cross",
        }
    }
}

/// Error class for candidate dispatch (design §2 / U6): a context error's
/// candidates are the DECLARED instances (declaration = capability proof);
/// every other error ("availability") retries on ALL instances (undeclared
/// = lowest bucket — "instance broke, swap instance" needs no declaration).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorClass {
    Context,
    Availability,
}

/// Classify the origin error and carry the identification match (parsed
/// `requested_tokens` feeds the stage2 gate, design §4.2).
pub struct ErrorDispatch {
    pub class: ErrorClass,
    pub requested_tokens: Option<u64>,
}

impl ErrorDispatch {
    pub fn of(error: &GatewayError, patterns: &[String]) -> Self {
        let m = error.context_error_match(patterns);
        Self {
            class: if m.matched {
                ErrorClass::Context
            } else {
                ErrorClass::Availability
            },
            requested_tokens: m.requested_tokens,
        }
    }
}

/// Routing context for a retry's second select — everything the first
/// select used, so the retry rides the identical policy pipeline.
pub struct RollbackRoute<'a> {
    pub model: &'a str,
    pub key_hash: Option<&'a str>,
    pub input_chars: u64,
    pub prepared: &'a PreparedPrefix,
    /// Full online candidate pool for the model (the same list the first
    /// select used) — the stage1 candidate source.
    pub candidates: &'a [Arc<dyn Provider>],
}

/// The stage-N candidate set (design §2 / U6, applied identically at both
/// hops):
/// - Context error: DECLARED instances only — an undeclared instance is not
///   a context rollback target (no capability proof). The failed instance's
///   own context errors are still rescued by the declared subset (the
///   "救" scheme, unchanged from the shipped implementation).
/// - Availability error (everything else): ALL instances, undeclared ones
///   included — config only affects PRIORITY, never participation.
///
/// `failed` (ptr-eq) is excluded — never retry the instance that just
/// failed. Cross-model (stage2) passes `failed = None`: the failed
/// instance lives in the source pool, not the target pool.
pub fn stage_candidates(
    pool: &[Arc<dyn Provider>],
    failed: Option<&Arc<dyn Provider>>,
    class: ErrorClass,
) -> Vec<Arc<dyn Provider>> {
    pool.iter()
        .filter(|c| match class {
            ErrorClass::Context => c.max_context_tokens().is_some(),
            ErrorClass::Availability => true,
        })
        .filter(|c| match failed {
            Some(f) => !Arc::ptr_eq(c, f),
            None => true,
        })
        .cloned()
        .collect()
}

/// Unified best-first selection (design §3 / U2): bucket the candidates by
/// declared `max_context_tokens` DESCENDING (undeclared = lowest bucket),
/// then run the FULL policy pipeline (rr / key_affinity / kvc + rebalance)
/// on the best non-empty bucket. Replaces the old "smallest capable tier"
/// rule — one selection rule for every error class. Returns None only when
/// `candidates` is empty (the policy pipeline always produces a winner on
/// a non-empty list).
pub fn select_best(
    router: &Router,
    model: &str,
    candidates: &[Arc<dyn Provider>],
    key_hash: Option<&str>,
    input_chars: u64,
    prepared: &PreparedPrefix,
) -> Option<Arc<dyn Provider>> {
    if candidates.is_empty() {
        return None;
    }
    // Distinct declared tiers, descending; undeclared bucket last.
    let mut tiers: Vec<u64> = candidates
        .iter()
        .filter_map(|c| c.max_context_tokens())
        .collect();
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
            return Some(sel.provider);
        }
    }
    // Undeclared bucket (only reached when every declared bucket failed to
    // select — practically unreachable, defensive).
    let undeclared: Vec<Arc<dyn Provider>> = candidates
        .iter()
        .filter(|c| c.max_context_tokens().is_none())
        .cloned()
        .collect();
    if undeclared.is_empty() {
        return None;
    }
    router
        .select_with_candidates(model, &undeclared, key_hash, input_chars, prepared)
        .map(|sel| sel.provider)
}

/// stage2 context capability gate (design §4.2 — the only context-specific
/// logic left in the chain). Evaluated BEFORE selecting stage2 candidates:
/// with the origin error classified Context and `requested_tokens` parsed,
/// a target whose best declared tier is below the request is provably
/// futile — skip the hop (seconds-level round trip saved). A target pool
/// with no declared instances needs no gate here: the Context candidate
/// set is empty and the caller counts it as no_target.
pub enum Stage2Gate {
    /// Proceed with stage2 (no proof of futility).
    Proceed,
    /// Skip stage2 — the target cannot possibly fit the request.
    /// `requested` / `best` are carried for the stats event.
    Skip { requested: u64, best: u64 },
}

pub fn stage2_gate(dispatch: &ErrorDispatch, target_pool: &[Arc<dyn Provider>]) -> Stage2Gate {
    if dispatch.class != ErrorClass::Context {
        return Stage2Gate::Proceed;
    }
    let Some(requested) = dispatch.requested_tokens else {
        return Stage2Gate::Proceed; // unparsed → no numeric comparison, try
    };
    let best = target_pool
        .iter()
        .filter_map(|c| c.max_context_tokens())
        .max();
    match best {
        Some(b) if b < requested => Stage2Gate::Skip { requested, best: b },
        _ => Stage2Gate::Proceed, // undeclared target (best=None) → 未知≠不可能，放行尝试一次
    }
}

/// Clone-cost gate (design §3.3): the handler keeps a request clone only
/// when the chain could fire on this pool. stage1 needs ≥2 online
/// instances; stage2 needs a configured rollback target. Declarations
/// alone never warrant a clone (they only matter when there is a second
/// instance to retry, or a target — both covered).
pub fn chain_capable(pool_len: usize, target_configured: bool) -> bool {
    pool_len >= 2 || target_configured
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage_candidates_by_class() {
        use async_trait::async_trait;
        use boom_core::types::{ChatCompletionRequest, ChatCompletionResponse, ChatStream};
        struct Fake {
            dep: &'static str,
            declared: Option<u64>,
        }
        #[async_trait]
        impl Provider for Fake {
            async fn chat(
                &self,
                _r: &ChatCompletionRequest,
            ) -> Result<ChatCompletionResponse, GatewayError> {
                unimplemented!()
            }
            async fn chat_stream(
                &self,
                _r: &ChatCompletionRequest,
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
                self.declared
            }
        }
        let a1: Arc<dyn Provider> = Arc::new(Fake {
            dep: "a1",
            declared: Some(200_000),
        });
        let a2: Arc<dyn Provider> = Arc::new(Fake {
            dep: "a2",
            declared: Some(1_000_000),
        });
        let u1: Arc<dyn Provider> = Arc::new(Fake {
            dep: "u1",
            declared: None,
        });
        let pool = vec![a1.clone(), a2.clone(), u1.clone()];

        // Availability error: all instances minus the failed one.
        let cands = stage_candidates(&pool, Some(&a1), ErrorClass::Availability);
        assert_eq!(cands.len(), 2);
        assert!(cands.iter().all(|c| c.deployment_id() != Some("a1")));

        // Context error: declared only, minus the failed one.
        let cands = stage_candidates(&pool, Some(&a2), ErrorClass::Context);
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].deployment_id(), Some("a1"));

        // Context error on an undeclared instance: rescued by the declared
        // subset (the "救" scheme).
        let cands = stage_candidates(&pool, Some(&u1), ErrorClass::Context);
        assert_eq!(cands.len(), 2);

        // Cross-model hop: no failed-instance exclusion in the target pool.
        let cands = stage_candidates(&pool, None, ErrorClass::Availability);
        assert_eq!(cands.len(), 3);
    }

    #[test]
    fn gate_only_for_context_with_proof() {
        use async_trait::async_trait;
        use boom_core::types::{ChatCompletionRequest, ChatCompletionResponse, ChatStream};
        struct Fake {
            dep: &'static str,
            declared: Option<u64>,
        }
        #[async_trait]
        impl Provider for Fake {
            async fn chat(
                &self,
                _r: &ChatCompletionRequest,
            ) -> Result<ChatCompletionResponse, GatewayError> {
                unimplemented!()
            }
            async fn chat_stream(
                &self,
                _r: &ChatCompletionRequest,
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
                self.declared
            }
        }
        let small: Arc<dyn Provider> = Arc::new(Fake {
            dep: "t1",
            declared: Some(200_000),
        });
        let big: Arc<dyn Provider> = Arc::new(Fake {
            dep: "t2",
            declared: Some(1_000_000),
        });
        let undeclared: Arc<dyn Provider> = Arc::new(Fake {
            dep: "t3",
            declared: None,
        });

        let ctx = |req: Option<u64>| ErrorDispatch {
            class: ErrorClass::Context,
            requested_tokens: req,
        };
        let avail = ErrorDispatch {
            class: ErrorClass::Availability,
            requested_tokens: None,
        };

        // Context, requested parsed, target too small → skip.
        assert!(matches!(
            stage2_gate(&ctx(Some(210_000)), std::slice::from_ref(&small)),
            Stage2Gate::Skip { .. }
        ));
        // Context, target fits → proceed.
        assert!(matches!(
            stage2_gate(&ctx(Some(210_000)), std::slice::from_ref(&big)),
            Stage2Gate::Proceed
        ));
        // Context, target undeclared (best=None) → proceed (unknown ≠ impossible).
        assert!(matches!(
            stage2_gate(&ctx(Some(210_000)), std::slice::from_ref(&undeclared)),
            Stage2Gate::Proceed
        ));
        // Context, requested unparsed → proceed.
        assert!(matches!(
            stage2_gate(&ctx(None), std::slice::from_ref(&small)),
            Stage2Gate::Proceed
        ));
        // Availability → never gated.
        assert!(matches!(
            stage2_gate(&avail, std::slice::from_ref(&small)),
            Stage2Gate::Proceed
        ));
    }
}
