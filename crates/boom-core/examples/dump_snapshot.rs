//! One-off: drive RollbackStats through its composite event methods (the
//! ONLY public recording surface) for a coherent set of chain runs, then
//! dump the snapshot JSON. All invariants must hold (rollback-design.md
//! §6.1):
//!   ① triggers = s1_selected + s1_no_candidate
//!   ② s1_error + s1_no_candidate = s2_selected + s2_unset
//!      + s2_permission_denied + s2_no_target + s2_gate_skipped
//!   ③ s1_selected = s1_success + s1_error + s1_guard_error + s1_cancelled
//!     s2_selected = s2_success + s2_error + s2_guard_error + s2_cancelled
//! Output is the fixture for scripts/smoke_frontend.js — regenerate there
//! after any change:
//!   cargo run -p boom-core --example dump_snapshot
fn main() {
    use boom_core::GatewayError;
    let stats = boom_core::context_error::RollbackStats::new();
    let m = "glm-5.3";

    let e_ctx = GatewayError::UpstreamError {
        status: 400,
        message: r#"{"error":{"code":"InputTokenExceeded","message":"too long"}}"#.into(),
    };
    let e_500 = GatewayError::UpstreamError {
        status: 500,
        message: "internal".into(),
    };
    let e_guard = GatewayError::FlowControlQueueTimeout {
        deployment_id: "d1".into(),
        waiters: 3,
        message: "queue full".into(),
    };

    // run1: stage1 retry succeeded (fixed the e_ctx error).
    stats.record_trigger(m, &e_ctx, Some("d-small"));
    stats.record_s1_selected(m, Some("d-small"), Some("d-big"));
    stats.record_s1_success(m, &e_ctx, 42, Some("d-small"), Some("d-big"));

    // run2: stage1 retry call itself failed, stage2 target unset → e2.
    stats.record_trigger(m, &e_500, Some("d-small"));
    stats.record_s1_selected(m, Some("d-small"), Some("d-bad"));
    stats.record_s1_error(m, &e_500, Some("d-small"), Some("d-bad"));
    stats.record_s2_unset(m);

    // run3: stage1 guard swap failed (terminal — no call, no stage2).
    stats.record_trigger(m, &e_500, Some("d-small"));
    stats.record_s1_selected(m, Some("d-small"), Some("d-queue"));
    stats.record_s1_guard_error(m, &e_guard, Some("d-small"), Some("d-queue"));

    // run4: single-instance pool → no stage1 candidate, stage2 succeeded
    // cross-model (fixed the original error).
    stats.record_trigger(m, &e_500, Some("d-small"));
    stats.record_s1_no_candidate(m, Some(&e_500), Some("d-small"));
    stats.record_s2_selected(m, Some("d-small"), Some("d-big2"));
    stats.record_s2_success(m, &e_500, 63, Some("d-small"), Some("d-big2"));

    // run5: single-instance pool, no stage1 candidate, target pool empty.
    stats.record_trigger(m, &e_500, Some("d-small"));
    stats.record_s1_no_candidate(m, Some(&e_500), Some("d-small"));
    stats.record_s2_no_target(m, Some(&e_500), Some("d-small"));

    // run6: context gate skipped stage2 (target tier below requested).
    stats.record_trigger(m, &e_ctx, Some("d-small"));
    stats.record_s1_selected(m, Some("d-small"), Some("d-mid"));
    stats.record_s1_error(m, &e_ctx, Some("d-small"), Some("d-mid"));
    stats.record_s2_gate_skipped(m, &e_ctx, Some("d-mid"));

    // run7: 502→400 passthrough (finalize.rs; outside all invariants).
    stats.record_passthrough_400(Some(m), &e_ctx, Some("d-small"));

    // first-try direct hit (success metric, outside all invariants)
    stats.record_affinity_direct(m);

    println!(
        "{}",
        serde_json::to_string_pretty(&stats.snapshot()).unwrap()
    );
}
