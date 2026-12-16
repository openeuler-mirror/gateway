//! boom-main — assembly root, lib target (2026-12-14).
//!
//! The crate grew a LIB target alongside the `boom-gateway` bin so the
//! dt-test workspace can drive the dispatch unified entry (and other
//! handler-level machinery) under llvm-cov instrumentation — bin-only
//! crates are outside the coverage tool's reach. The lib owns every
//! module; main.rs is a thin bin that consumes it. Nothing about the
//! module dependency graph (CLAUDE.md §1) changed.

pub mod admin_command;
pub mod alert_reconciler;
pub mod config_reconcile;
pub mod config_view;
pub mod dispatch;
pub mod extractor;
pub mod health_monitor;
pub mod hooks;
pub mod kvc;
pub mod migrations;
pub mod request_log;
pub mod revision_watcher;
pub mod rewrite;
pub mod routes;
pub mod state;
pub mod ws_transport;
