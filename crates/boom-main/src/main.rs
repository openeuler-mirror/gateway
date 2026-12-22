use boom_main::{
    admin_command, alert_reconciler, config_view, extractor, health_monitor, revision_watcher,
    routes, state, ws_transport,
};

use axum::routing::{delete, get, post, put};
use axum::Router;
use clap::Parser;
use state::AppState;
use std::sync::Arc;
use tower_http::cors::CorsLayer;

// jemalloc global allocator: the gateway's steady-state workload is millions
// of small, short-lived allocations (trie nodes, per-request prefix buffers,
// string clones). glibc's per-thread arenas fragment under this pattern and
// rarely return freed pages to the OS, so RSS only ever grows — observed as
// "memory freed (trie nodes → 1) but RSS unchanged". jemalloc's dirty-page
// decay (dirty_decay_ms, default 10s) actively returns freed pages, making
// RSS track live memory again. Background threads keep decay/purge off the
// request path.
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

#[derive(Parser, Debug)]
#[command(
    name = "boom-gateway",
    about = "BooMGateway — High-performance LLM API Gateway"
)]
struct Args {
    /// Path to config YAML file. When omitted (or when the file does not
    /// exist), the gateway bootstraps from environment: BOOM_MASTER_KEY +
    /// BOOM_DATABASE_URL are required and business config is loaded from
    /// the database. A conventional ./config.yaml in the working directory
    /// is still picked up when --config is not given.
    #[arg(short, long)]
    config: Option<String>,

    /// Bind host (overrides config file).
    #[arg(long)]
    host: Option<String>,

    /// Bind port (overrides config file).
    #[arg(long)]
    port: Option<u16>,

    /// Standalone single-node SQLite mode: use a local SQLite database file
    /// (defaults to ./data/boom.db when the flag is given without a path).
    /// Overrides general_settings.database_url / BOOM_DATABASE_URL.
    #[arg(long, num_args = 0..=1, default_missing_value = "./data/boom.db", value_name = "PATH")]
    sqlite: Option<String>,

    /// Gracefully stop any running boom-gateway instance before starting.
    /// Probes /health endpoint: if the old process is frozen (no response),
    /// force-kills it immediately instead of waiting for a fixed timeout.
    #[arg(long)]
    reboot: bool,
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();

    let _tracing_guard = init_tracing();
    tracing::info!("BooMGateway starting...");

    // Handle --reboot: gracefully stop any existing instance.
    if args.reboot {
        graceful_restart(args.port)?;
    }

    // Resolve the config source, sync, before the runtime is built —
    // `server.workers` is the single source of truth for the tokio worker
    // thread count. Precedence: explicit --config path → conventional
    // ./config.yaml → env-only bootstrap (no YAML file: BOOM_MASTER_KEY +
    // BOOM_DATABASE_URL, business config from the database).
    let config_path: Option<String> = match &args.config {
        Some(p) if std::path::Path::new(p).exists() => Some(p.clone()),
        Some(p) => {
            tracing::warn!(
                "Config file '{}' not found — falling back to environment bootstrap \
                 (BOOM_MASTER_KEY / BOOM_DATABASE_URL)",
                p
            );
            None
        }
        None => {
            if std::path::Path::new("config.yaml").exists() {
                Some("config.yaml".to_string())
            } else {
                None
            }
        }
    };

    let sqlite_url = args.sqlite.as_deref().map(|raw| {
        let trimmed = raw.trim();
        if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("sqlite:") {
            trimmed.to_string()
        } else {
            format!("sqlite://{trimmed}")
        }
    });

    let mut config = match &config_path {
        Some(p) => boom_config::load_config(p)?,
        None => boom_config::bootstrap_from_env_with_db(sqlite_url.as_deref())?,
    };
    if let Some(url) = sqlite_url {
        config.general_settings.database_url = Some(url);
    }
    let worker_count = config.server.workers.max(1);

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(worker_count)
        .enable_all()
        .build()
        .map_err(|e| anyhow::anyhow!("failed to build tokio runtime: {}", e))?;

    runtime.block_on(async_main(args, config, config_path))
}

async fn async_main(
    args: Args,
    config: boom_config::Config,
    config_path: Option<String>,
) -> anyhow::Result<()> {
    // CLI overrides.
    let host = args.host.unwrap_or(config.server.host.clone());
    let port = args.port.unwrap_or(config.server.port);

    // Build state (connects DB, initializes providers).
    let mut state = AppState::from_config(config, config_path).await?;

    // Shutdown broadcast channel: send once to cancel all background tasks.
    let (shutdown_tx, _) = tokio::sync::broadcast::channel::<()>(1);

    // Spawn SIGHUP reload listener.
    spawn_sighup_listener(state.clone(), shutdown_tx.subscribe());

    // Spawn background sync task (persist rate limit state + cleanup memory).
    // The handle is the delta-sync half only — the in-memory cleanup sweep
    // below it needs no join.
    let quota_sync_handle = spawn_sync_task(
        state.clone(),
        shutdown_tx.subscribe(),
        shutdown_tx.subscribe(),
    );

    // Cross-instance mechanisms: liveness heartbeat + telemetry snapshot
    // (in-flight counters for peer dashboards) + config revision watcher
    // (multi-instance propagation; single-instance no-ops into a cheap
    // self-reconcile loop). The heartbeat/telemetry handles are joined at
    // shutdown before deregistering the instance row — an in-flight beat
    // would re-INSERT the row the deregister just deleted.
    let heartbeat_handle =
        revision_watcher::spawn_instance_heartbeat(state.clone(), shutdown_tx.subscribe());
    let telemetry_handle =
        revision_watcher::spawn_instance_telemetry(state.clone(), shutdown_tx.subscribe());
    revision_watcher::spawn_revision_watcher(state.clone(), shutdown_tx.subscribe());

    // Spawn request summary logger (every 60s).
    spawn_request_summary(state.request_count.clone(), shutdown_tx.subscribe());

    // Spawn key-affinity TTL sweeper (quarter-TTL cadence, no-op when TTL
    // is 0/unset — see `spawn_affinity_sweeper`).
    spawn_affinity_sweeper(state.clone(), shutdown_tx.subscribe());

    // Spawn periodic FC dispatch (every 1s — prevents idle capacity).
    spawn_periodic_fc_dispatch(state.flow_controller.clone(), shutdown_tx.subscribe());

    // Audit-log partition/retention reconciler (probe → migrate/ensure/drop;
    // policy from the shared KV, kicked by the revision watcher on peer PUTs).
    spawn_retention_task(state.clone(), shutdown_tx.subscribe());

    // Spawn the KV TTL prune task (if kvc_aware enabled).
    spawn_kv_prune(&state);

    // Spawn deployment health monitor (auto offline/recovery, DB deployments only).
    health_monitor::spawn_deployment_health_monitor(state.clone(), shutdown_tx.subscribe());

    // Spawn alert reconciler (rebuilds alert state from sources of truth —
    // in-memory alerts don't survive restarts, and this also repairs any
    // missed raise/clear within one cycle).
    alert_reconciler::spawn_alert_reconciler(state.clone(), shutdown_tx.subscribe());

    // Spawn the system pressure sampler (1 Hz — CPU, RSS, tokio worker queue
    // depth, blocking pool queue, inflight, flow-control queue depth —
    // folded into 10s MAX points and, with a DB, persisted to
    // boom_stress_sample). See `spawn_stressmon_sampler`.
    let stressmon_handle = Some(spawn_stressmon_sampler(
        state.stressmon.clone(),
        state.inflight.clone(),
        state.flow_controller.clone(),
        state.instance_id.clone(),
        state
            .dashboard_db_pool
            .clone()
            .or_else(|| state.db_pool.clone()),
        shutdown_tx.subscribe(),
    ));

    // Build router.

    // Build router.
    let app = build_router(state.clone());

    // Start server.
    let addr = format!("{}:{}", host, port);
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    tracing::info!("BooMGateway listening on {}", addr);

    let server = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    );

    // Ctrl+C: stop accepting → stop/join the shared-state writers →
    // deregister the instance row → final flushes → close DB pools → exit.
    //
    // tokio::select! drops the losing future: the server stops accepting and
    // its Router clone goes away, but connections already accepted run as
    // detached tasks until the process exits. They may still enqueue
    // audit/prompt-log records during the drain below — harmless: sends
    // after the channel close are counted as dropped, and their Drop-time
    // DB writes are bounded by the pool close at the end.
    tokio::select! {
        result = server => {
            if let Err(e) = result {
                tracing::error!("Server error: {}", e);
            }
        }
        _ = shutdown_signal() => {
            tracing::info!("Shutting down...");

            // 1. Signal all background tasks to stop.
            let _ = shutdown_tx.send(());

            // 2. Join the tasks that write `boom_instance_state` and the
            //    quota-delta namespace (concurrently — each is bounded to
            //    3s, normally sub-millisecond). A detached heartbeat or
            //    telemetry beat would re-INSERT the row deregister() is
            //    about to delete (0-row pid-guarded UPDATE → re-register);
            //    a detached sync cycle would race the final flush's delta
            //    collection and double-read the unpushed deltas. On
            //    timeout the task is ABORTED — a timeout only drops the
            //    JoinHandle, the task itself keeps running otherwise.
            //    Abort is safe at any await point: the watermark protocol
            //    recovers from arbitrary kill points, and a mid-transaction
            //    cancel rolls back.
            let ((), (), (), ()) = tokio::join!(
                join_or_abort(heartbeat_handle),
                join_or_abort(telemetry_handle),
                join_or_abort(quota_sync_handle),
                join_or_abort(stressmon_handle),
            );

            // 3. Remove our liveness row so a replacement process can claim
            //    this instance id immediately instead of waiting out the
            //    heartbeat TTL (the docker stop → container recreate path;
            //    the cross-container pid probe can't help there). Zero
            //    rows means the row was already taken over or manually
            //    deleted — both fine.
            if let Some(pool) = state.db_pool.as_ref() {
                let info = {
                    let server = &state.inner.load().config.server;
                    boom_state::registry::InstanceInfo::current(
                        &state.instance_id,
                        &server.host,
                        server.port,
                    )
                };
                match tokio::time::timeout(
                    std::time::Duration::from_secs(2),
                    boom_state::registry::deregister(pool, &info),
                )
                .await
                {
                    Ok(Ok(n)) if n > 0 => tracing::info!(
                        instance_id = %info.instance_id,
                        "instance deregistered — id reclaimable immediately"
                    ),
                    Ok(Ok(_)) => tracing::info!(
                        instance_id = %info.instance_id,
                        "instance row already gone or taken over — nothing deregistered"
                    ),
                    Ok(Err(e)) => tracing::warn!(
                        error = %e,
                        "instance deregister failed — row will expire via heartbeat TTL"
                    ),
                    Err(_) => tracing::warn!(
                        "instance deregister timed out — row will expire via heartbeat TTL"
                    ),
                }
            }

            // 4. Final quota delta push — the periodic task's last cycle may
            //    be a full interval away; without this the in-memory
            //    unpushed deltas (up to `quota_sync.interval_secs` of
            //    metering) die with the process. sync_delta_cycle is
            //    idempotent and self-checks identity fencing (sealed after
            //    a takeover, it returns immediately).
            if let Some(pool) = state.db_pool.as_ref() {
                match tokio::time::timeout(
                    std::time::Duration::from_secs(3),
                    state.limiter.sync_delta_cycle(pool),
                )
                .await
                {
                    Ok(Ok(_)) => tracing::debug!("final quota delta sync complete"),
                    Ok(Err(e)) => tracing::warn!(
                        error = %e,
                        "final quota delta sync failed — unpushed deltas lost"
                    ),
                    Err(_) => tracing::warn!(
                        "final quota delta sync timed out — unpushed deltas lost"
                    ),
                }
            }

            // 5. Audit writer: drain its channel and flush the tail batch
            //    (bounded inside the writer to LOG_SHUTDOWN_TIMEOUT).
            if let Some(writer) = state.log_writer.as_ref() {
                writer.shutdown_flush().await;
            }

            // 6. Best-effort flush of any pending prompt-log and trace OTLP
            //    batches concurrently — each bounded to 5s so a wedged
            //    collector never stalls process exit.
            let ((), ()) = tokio::join!(
                state.prompt_log_writer.shutdown_flush(),
                state.trace.shutdown_flush(std::time::Duration::from_secs(5)),
            );

            // 7. Close the pools AppState owns. close() marks the pool and
            //    waits for checked-out connections to return — it does NOT
            //    interrupt in-flight queries, so bound each wait: a wedged
            //    DB must not stall the exit past the container's grace
            //    period. The audit writer's log_pool belongs to its task
            //    and is intentionally not closed here — a flush still in
            //    progress may yet land its batch before the process exits.
            let ((), (), ()) = tokio::join!(
                close_pool_bounded(state.db_pool.take()),
                close_pool_bounded(state.dashboard_db_pool.take()),
                close_pool_bounded(state.logs_db_pool.take()),
            );
            tracing::info!("Database pools closed");

            tracing::info!("Shutdown complete");
        }
    }

    Ok(())
}

/// Join a background-task handle with a bounded wait. A plain timeout only
/// drops the JoinHandle — the task would detach and keep running (a beat
/// would re-INSERT the just-deregistered row; a sync cycle would race the
/// final flush) — so on timeout the task is aborted and the abort awaited.
/// Cancellation lands on an await point; the watermark protocol recovers
/// from any kill point, and a mid-transaction cancel rolls back.
async fn join_or_abort(handle: Option<tokio::task::JoinHandle<()>>) {
    let Some(mut handle) = handle else { return };
    if tokio::time::timeout(std::time::Duration::from_secs(3), &mut handle)
        .await
        .is_err()
    {
        handle.abort();
        let _ = handle.await;
    }
}

/// Close a pool, bounded — close() waits for checked-out connections to
/// return, which a hung DB could stall forever.
async fn close_pool_bounded(pool: Option<boom_db::DbPool>) {
    if let Some(pool) = pool {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), pool.close()).await;
    }
}

fn build_router(state: AppState) -> Router {
    // LLM endpoints — these routes use `CachedJson<T>` (a `FromRequest`)
    // as the body extractor, paired with `RequiredAuth` (a
    // `FromRequestParts`). `RequiredAuth` is FromRequestParts because
    // axum 0.8 forbids two `FromRequest` extractors in one handler
    // signature. To let `RequiredAuth` still see the request's `model`
    // field for the pre_auth hook, the `buffer_request_body` middleware
    // buffers the body once into `Request::extensions()` as
    // `CachedBodyBytes` *before* any extractor runs. Both `RequiredAuth`
    // (probe) and `CachedJson<T>` (deserialize) then read from extensions.
    let llm_routes = Router::new()
        // Primary routes (with /v1 prefix)
        .route("/v1/chat/completions", post(routes::chat_completions))
        .route("/v1/messages", post(routes::messages))
        .route("/v1/completions", post(routes::completions))
        .route(
            "/v1/responses",
            post(routes::responses).get(ws_transport::responses_ws),
        )
        // Alias routes (without /v1 prefix — OpenAI client compatibility)
        .route("/chat/completions", post(routes::chat_completions))
        .route("/completions", post(routes::completions))
        .route("/responses", post(routes::responses))
        // Body parking for the pre_auth hook + ingress size cap
        // (MAX_REQUEST_BODY_BYTES; oversize is rejected with the
        // backend-parity ContextLengthExceeded — see the middleware doc).
        .layer(axum::middleware::from_fn(extractor::buffer_request_body))
        // Slow-path parity for CachedJson's fallback (`Bytes::from_request`
        // is capped by axum's DefaultBodyLimit — default 2 MB). Dead path on
        // these routes (the middleware always parks bytes) but keeps the two
        // mechanisms consistent.
        .layer(axum::extract::DefaultBodyLimit::max(
            extractor::MAX_REQUEST_BODY_BYTES,
        ));

    let api_routes = Router::new()
        .route("/v1/models", get(routes::list_models))
        .route("/v1/models/{id}", get(routes::get_model))
        .route("/v1/responses/{id}", get(routes::get_response))
        .route("/responses/{id}", get(routes::get_response))
        .route("/models", get(routes::list_models))
        .route("/models/{id}", get(routes::get_model))
        // Unsupported endpoints (return proper errors)
        .route("/v1/embeddings", post(routes::embeddings))
        .route("/v1/audio/speech", post(routes::audio_speech))
        .route(
            "/v1/audio/transcriptions",
            post(routes::audio_transcriptions),
        )
        .route("/v1/moderations", post(routes::moderations));

    // Health check routes (no auth required). /metrics joins this group:
    // Prometheus pull endpoint, no auth (network-boundary trust, low-
    // cardinality labels — see prometheus_metrics doc).
    let health_routes = Router::new()
        .route("/health", get(routes::health_check))
        .route("/health/live", get(routes::liveness_check))
        .route("/health/ready", get(routes::readiness_check))
        .route("/metrics", get(routes::prometheus_metrics));

    // Admin routes (require master key).
    let admin_routes = Router::new()
        .route("/admin/config/reload", post(routes::admin_reload_config))
        // Plan management.
        .route(
            "/admin/plans",
            put(routes::admin_upsert_plan).get(routes::admin_list_plans),
        )
        .route("/admin/plans/{name}", delete(routes::admin_delete_plan))
        .route("/admin/plans/assign", post(routes::admin_assign_key))
        .route(
            "/admin/plans/assign/{key_hash}",
            delete(routes::admin_unassign_key),
        )
        .route(
            "/admin/plans/assignments",
            get(routes::admin_list_assignments),
        )
        // Cross-instance prompt-log fetch: serves this instance's local
        // segments to peer dashboards (master-key auth, see handler).
        .route(
            "/internal/prompt-log/entry/{request_id}",
            get(routes::internal_prompt_log_entry),
        );

    // Master-key deployment enable/disable knob (requires DB).
    let admin_routes = admin_routes.route(
        "/admin/deployments/{deployment_id}/enabled",
        put(routes::admin_set_deployment_enabled),
    );

    // Dashboard router (Web UI + dashboard API).
    // Returns Router<()> — state injected via Extension<Arc<DashboardState>>.
    let inner = state.inner.load();
    let master_key = inner.config.general_settings.master_key.clone();
    let dashboard_session_secret = inner
        .config
        .general_settings
        .dashboard_session_secret
        .clone();
    let key_alias_lookup = inner.key_alias_lookup.clone();
    drop(inner);

    // Admin command channel: dashboard sends write ops, boom-main handles them.
    let (admin_tx, admin_rx) = tokio::sync::mpsc::channel(64);
    tokio::spawn(admin_command::admin_command_handler(
        admin_rx,
        state.clone(),
    ));

    let dashboard_state = boom_dashboard::DashboardState::new(
        state.dashboard_db_pool.clone(),
        state.plan_store.clone(),
        state.limiter.clone(),
        state.deployment_store.clone(),
        state.alias_store.clone(),
        state.cost_template_store.clone(),
        state.inflight.clone(),
        state.flow_controller.clone(),
        state.instance_id.clone(),
        admin_tx,
        master_key,
        dashboard_session_secret,
        state.debug_store.clone(),
        state.prompt_log_query.clone(),
        state.rebalance_move_tracker.clone(),
        state.kvc_stats.clone(),
        state.kv_index.clone(),
        state.rollback_stats.clone(),
        state.rollback_patterns.clone(),
        state.request_rate.clone(),
        state.agent_stats.clone(),
        key_alias_lookup,
        state.block_rule_store.clone(),
        state.user_tag_store.clone(),
        state
            .log_writer
            .clone()
            .map(|w| w as Arc<dyn boom_core::LogDroppedCounter>),
        state.stressmon.clone(),
        state.trace.clone() as Arc<dyn boom_core::TraceApi>,
        state.alerts.clone() as Arc<dyn boom_core::AlertApi>,
        state.daily_stats.clone(),
        Arc::new(config_view::ConfigView::new(state.clone())),
    )
    .with_logs_db_pool(state.logs_db_pool.clone());
    let dashboard_router = boom_dashboard::build_router(dashboard_state);

    let request_count = state.request_count.clone();
    Router::new()
        .merge(llm_routes)
        .merge(api_routes)
        .merge(health_routes)
        .merge(admin_routes)
        .merge(dashboard_router)
        .with_state(state)
        .layer(CorsLayer::permissive())
        .layer(axum::middleware::from_fn(
            move |req: axum::http::Request<axum::body::Body>, next: axum::middleware::Next| {
                let count = request_count.clone();
                async move {
                    let path = req.uri().path();
                    if path.starts_with("/v1/")
                        || path.starts_with("/admin/")
                        || path.starts_with("/chat/")
                        || path.starts_with("/completions")
                        || path.starts_with("/responses")
                        || path.starts_with("/models")
                    {
                        count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    next.run(req).await
                }
            },
        ))
}

/// Listen for SIGHUP and trigger hot-reload.
///
/// Concurrency control lives in [`AppState::reload`] itself: every trigger
/// source (SIGHUP, HTTP `/admin/config/reload`, the config-section editor)
/// funnels through the same try-lock, so a reload already in progress
/// rejects further triggers with a log line instead of stacking on top.
fn spawn_sighup_listener(state: AppState, mut shutdown: tokio::sync::broadcast::Receiver<()>) {
    #[cfg(unix)]
    {
        let state_clone = state.clone();
        tokio::spawn(async move {
            let mut stream =
                match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()) {
                    Ok(s) => s,
                    Err(e) => {
                        tracing::error!("Failed to install SIGHUP handler: {}", e);
                        return;
                    }
                };

            loop {
                tokio::select! {
                    _ = stream.recv() => {
                        tracing::info!("Received SIGHUP — triggering hot-reload...");
                        // Rejections ("already in progress") and real failures
                        // are both already logged inside reload().
                        if let Ok(summary) = state_clone.reload().await {
                            tracing::info!("SIGHUP reload: {}", summary)
                        }
                    }
                    _ = shutdown.recv() => {
                        tracing::debug!("SIGHUP listener shutting down");
                        return;
                    }
                }
            }
        });
        tracing::info!("SIGHUP hot-reload listener installed");
    }

    #[cfg(not(unix))]
    {
        tracing::info!("SIGHUP not supported on this platform — use POST /admin/config/reload");
        let _ = state; // suppress unused warning
        let _ = shutdown;
    }
}

/// Background task: sweep expired key-affinity bindings.
///
/// Bindings whose key has been idle longer than
/// `router_settings.key_affinity_ttl_secs` are dropped (and re-spread by
/// bindings/capacity ratio on the key's next request). The sleep interval
/// adapts to config reloads: quarter-TTL, bounded to at least 30s. TTL 0
/// (disabled) re-checks the config every 60s and sweeps nothing, so an
/// empty sweep costs one atomic load.
fn spawn_affinity_sweeper(state: AppState, mut shutdown: tokio::sync::broadcast::Receiver<()>) {
    tokio::spawn(async move {
        tracing::debug!("key_affinity TTL sweeper spawned");
        loop {
            let ttl_secs = state
                .inner
                .load()
                .config
                .router_settings
                .key_affinity_ttl_secs
                .unwrap_or(0);
            let sleep_for = if ttl_secs > 0 {
                std::cmp::max(
                    std::time::Duration::from_secs(ttl_secs / 4),
                    std::time::Duration::from_secs(30),
                )
            } else {
                std::time::Duration::from_secs(60)
            };
            tokio::select! {
                _ = tokio::time::sleep(sleep_for) => {}
                _ = shutdown.recv() => {
                    tracing::debug!("key_affinity TTL sweeper shutting down");
                    return;
                }
            }
            if ttl_secs == 0 {
                continue;
            }
            let removed = state.router.sweep_affinity(std::time::Instant::now());
            if removed > 0 {
                tracing::info!(
                    removed,
                    bindings = ?state.router.affinity_binding_counts(),
                    "key_affinity TTL sweep: dropped idle bindings"
                );
            }
        }
    });
}

/// Background task: every 60s, log a summary of requests processed in the last minute.
fn spawn_request_summary(
    request_count: std::sync::Arc<std::sync::atomic::AtomicU64>,
    mut shutdown: tokio::sync::broadcast::Receiver<()>,
) {
    use std::sync::atomic::Ordering;

    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = tokio::time::sleep(std::time::Duration::from_secs(60)) => {}
                _ = shutdown.recv() => {
                    tracing::debug!("Request summary task shutting down");
                    return;
                }
            }

            let count = request_count.swap(0, Ordering::Relaxed);
            if count > 0 {
                tracing::info!("Requests in last minute: {}", count);
            }
        }
    });
    tracing::info!("Request summary logger spawned (every 60s)");
}

/// Background task: every 1s, sample system pressure (CPU, RSS, tokio
/// worker queue depth, blocking pool queue, inflight, flow-control queue
/// depth) and fold it into the
/// collector's open 10s MAX bucket. Each closed bucket is persisted to
/// `boom_stress_sample` (one row per instance per bucket, wall-clock
/// aligned — see boom-stressmon) and the retention window is pruned
/// hourly. Without a DB the ring buffer alone serves the local dashboard.
///
/// Sampling lives here (not inside boom-stressmon) so boom-stressmon stays
/// a leaf crate with no dep on boom-routing's `InFlightTracker`
/// (CLAUDE.md §1 — boom-core is the only leaf dep).
fn spawn_stressmon_sampler(
    collector: std::sync::Arc<boom_stressmon::StressmonCollector>,
    inflight: std::sync::Arc<boom_routing::InFlightTracker>,
    flow_controller: std::sync::Arc<boom_flowcontrol::FlowController>,
    instance_id: std::sync::Arc<str>,
    pool: Option<boom_db::DbPool>,
    mut shutdown: tokio::sync::broadcast::Receiver<()>,
) -> tokio::task::JoinHandle<()> {
    let handle = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(1));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // 360 closed buckets ≈ 1h — the prune cadence.
        let mut buckets_since_prune: u32 = 0;
        // Single-flight semaphore: decouples 10s DB persist/prune from the 1 Hz
        // sampling loop so a slow DB never stalls sampling ticks, while preventing
        // unbounded task pile-up when DB is down.
        let persist_gate = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    let sample = sample_pressure_once(&inflight, &flow_controller);
                    if let Some(point) = collector.observe(sample) {
                        let Some(pool) = pool.clone() else { continue };
                        buckets_since_prune += 1;
                        let do_prune = if buckets_since_prune >= 360 {
                            buckets_since_prune = 0;
                            true
                        } else {
                            false
                        };
                        let Ok(permit) = persist_gate.clone().try_acquire_owned() else {
                            tracing::warn!(
                                ts = point.ts,
                                "previous stress sample DB persist still in flight; skipping bucket persist"
                            );
                            continue;
                        };
                        let instance_id = instance_id.clone();
                        tokio::spawn(async move {
                            let _permit = permit;
                            if let Err(first_err) =
                                boom_stressmon::write_sample(&pool, &instance_id, &point).await
                            {
                                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                                if let Err(retry_err) =
                                    boom_stressmon::write_sample(&pool, &instance_id, &point).await
                                {
                                    tracing::warn!(
                                        first_error = %first_err,
                                        retry_error = %retry_err,
                                        "stress sample persist failed after retry"
                                    );
                                }
                            }
                            if do_prune {
                                match boom_stressmon::prune(&pool).await {
                                    Ok(n) if n > 0 => {
                                        tracing::debug!(deleted = n, "stress samples pruned");
                                    }
                                    Ok(_) => {}
                                    Err(e) => {
                                        tracing::warn!(error = %e, "stress sample prune failed");
                                    }
                                }
                            }
                        });
                    }
                }
                _ = shutdown.recv() => {
                    tracing::debug!(
                        "Stressmon sampler shutting down — draining in-flight persist and flushing open bucket"
                    );
                    // Wait briefly for any in-flight async 10s persist to finish
                    // before flushing the trailing open bucket onto the same pool;
                    // combined bound (1s + 1.5s = 2.5s) fits inside join_or_abort's 3s cap.
                    if tokio::time::timeout(
                        std::time::Duration::from_secs(1),
                        persist_gate.acquire(),
                    )
                    .await
                    .is_err()
                    {
                        tracing::warn!(
                            "in-flight stress sample persist did not finish before shutdown flush"
                        );
                    }
                    if let (Some(point), Some(pool)) = (collector.flush_open(), pool.as_ref()) {
                        match tokio::time::timeout(
                            std::time::Duration::from_millis(1500),
                            boom_stressmon::write_sample(pool, &instance_id, &point),
                        )
                        .await
                        {
                            Ok(Ok(())) => {
                                tracing::debug!(ts = point.ts, "final stress sample flushed");
                            }
                            Ok(Err(e)) => {
                                tracing::warn!(error = %e, "final stress sample flush failed");
                            }
                            Err(_) => {
                                tracing::warn!("final stress sample flush timed out");
                            }
                        }
                    }
                    return;
                }
            }
        }
    });
    tracing::info!("System pressure sampler spawned (1 Hz → 10s points)");
    handle
}

/// Take one pressure sample. CPU is process-level: sum of utime+stime
/// from `/proc/self/stat`, diffed against the previous sample and divided
/// by elapsed wall time ×100. **Not normalized against worker count** —
/// tokio's blocking pool (prompt-log gzip, DB migrations, file I/O) runs
/// outside the worker pool and contributes CPU, so a loaded 8-worker
/// runtime can legitimately report 1300% on a 16-core box. The Y axis
/// auto-scales to whatever the peak is.
fn sample_pressure_once(
    inflight: &std::sync::Arc<boom_routing::InFlightTracker>,
    flow_controller: &std::sync::Arc<boom_flowcontrol::FlowController>,
) -> boom_core::StressmonSample {
    use std::sync::Mutex;

    let now_ts = chrono::Utc::now().timestamp();
    let now_instant = std::time::Instant::now();

    let metrics = tokio::runtime::Handle::current().metrics();
    #[allow(unused_variables)]
    let num_workers = metrics.num_workers().max(1);

    // Process CPU since the previous sample. (cpu_jiffies_prev, instant_prev).
    // First sample has no baseline → emit 0.
    static PREV: Mutex<Option<(u64, std::time::Instant)>> = Mutex::new(None);
    let mut prev_guard = PREV.lock().unwrap();
    let (cpu_jiffies, rss_bytes) = read_proc_cpu_rss();
    let cpu_pct = match *prev_guard {
        Some((prev_jiffies, prev_instant)) => {
            let dt_jiffies = cpu_jiffies.saturating_sub(prev_jiffies);
            let dt_secs = now_instant
                .saturating_duration_since(prev_instant)
                .as_secs_f64();
            // /proc reports jiffies at 100 Hz regardless of CONFIG_HZ on x86/ARM
            // Linux. So % = dt_jiffies / (dt_secs * 100) * 100 == dt_jiffies/dt_secs.
            if dt_secs > 0.0 {
                (dt_jiffies as f64 / dt_secs) as f32
            } else {
                0.0
            }
        }
        None => 0.0,
    };
    *prev_guard = Some((cpu_jiffies, now_instant));
    drop(prev_guard);

    // Sum of per-worker local queues + the global injection queue — gives a
    // a single "tasks waiting to be polled" number. Spikes here = workers
    // can't keep up.
    //
    // `global_queue_depth()` is a stable tokio API and always available.
    // `worker_local_queue_depth(i)` and `blocking_queue_depth()` are gated
    // behind `#[cfg(tokio_unstable)]` in tokio's source — they only compile
    // when the `--cfg tokio_unstable` rustflag is passed (see
    // `.cargo/config.toml`). When the flag is missing (e.g. a build env that
    // didn't pick up the project config), we skip those calls and degrade
    // to global-queue-only depth, so the build doesn't fail with
    // "no method named 'worker_local_queue_depth' found".
    let mut worker_queue_depth = metrics.global_queue_depth();
    #[cfg(tokio_unstable)]
    {
        for i in 0..num_workers {
            worker_queue_depth += metrics.worker_local_queue_depth(i);
        }
    }
    // Tasks queued on the blocking pool (gzip compression, DB migrations,
    // etc) — a proxy for "spawn_blocking is being over-used". Same
    // `tokio_unstable` gate as above.
    #[cfg(tokio_unstable)]
    let blocking_tasks_queued = metrics.blocking_queue_depth();
    #[cfg(not(tokio_unstable))]
    let blocking_tasks_queued = 0;

    // Inflight: sum across all models with active requests.
    let inflight_count = inflight
        .get_stats()
        .iter()
        .map(|s| s.inflight_requests)
        .sum::<u64>();

    // Flow-control queue depth: waiting requests (normal + VIP) across all
    // deployment slots, instance-local. Dispatched requests are excluded —
    // they are the inflight number above; together the two give total
    // flow-control occupancy.
    let fc_queue = flow_controller.total_waiting() as u64;

    boom_core::StressmonSample {
        ts: now_ts,
        cpu_pct,
        rss_bytes,
        worker_queue_depth,
        blocking_tasks_queued,
        inflight: inflight_count,
        fc_queue,
    }
}

/// Read (cpu_jiffies, rss_bytes) from `/proc`. Returns (0, 0) on non-Linux.
/// `cpu_jiffies` = utime + stime from `/proc/self/stat` field 14 + field 15
/// (the 14th and 15th whitespace-separated tokens, 1-indexed in `man proc`).
#[cfg(target_os = "linux")]
fn read_proc_cpu_rss() -> (u64, u64) {
    let stat = match std::fs::read_to_string("/proc/self/stat") {
        Ok(s) => s,
        Err(_) => return (0, read_proc_rss_only()),
    };
    // Field 14 = utime, field 15 = stime, both in clock ticks (100 Hz on
    // standard Linux x86/ARM). The `comm` field (field 2) is wrapped in
    // parens and may contain spaces, so we start parsing after the *last*
    // ')' to be safe.
    let after_comm = match stat.rfind(')') {
        Some(i) => &stat[i + 1..],
        None => return (0, read_proc_rss_only()),
    };
    let mut it = after_comm.split_whitespace();
    // After `comm` (field 2), skip state (field 3) through cmajflt (field 13)
    // = 11 tokens, then field 14 = utime, field 15 = stime. Both in clock
    // ticks (100 Hz on standard Linux x86/ARM).
    for _ in 0..11 {
        it.next();
    }
    match (it.next(), it.next()) {
        (Some(utime), Some(stime)) => match (utime.parse::<u64>(), stime.parse::<u64>()) {
            (Ok(u), Ok(s)) => (u.saturating_add(s), read_proc_rss_only()),
            _ => (0, read_proc_rss_only()),
        },
        _ => (0, read_proc_rss_only()),
    }
}

#[cfg(target_os = "linux")]
fn read_proc_rss_only() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    status
        .lines()
        .find_map(|line| {
            let trimmed = line.trim();
            let rest = trimmed.strip_prefix("VmRSS:")?;
            // "VmRSS:      1234 kB" — value is in kB.
            let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
            Some(kb * 1024)
        })
        .unwrap_or(0)
}

/// Non-Linux fallback (macOS dev/bench boxes): `/proc` doesn't exist, so
/// shell out to `ps` for the same two numbers. `ps -o time=` reports
/// cumulative CPU as [H:]MM:SS.cc — centiseconds are exactly the 100 Hz
/// jiffy unit the Linux path produces, so the downstream diffing math is
/// unchanged. Production deployments are Linux (`/proc` path); this exists
/// so the system-pressure page has CPU/RSS curves on local test machines
/// too. One short-lived `ps` per 1s sample tick.
#[cfg(not(target_os = "linux"))]
fn read_proc_cpu_rss() -> (u64, u64) {
    use std::process::Command;
    let pid = std::process::id();
    let out = Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "time=,rss="])
        .output();
    let Ok(out) = out else { return (0, 0) };
    let text = String::from_utf8_lossy(&out.stdout);
    // Two whitespace-separated columns: "MM:SS.cc  RSS_KB" (or H:MM:SS.cc).
    let mut it = text.split_whitespace();
    let (jiffies, rss_kb) = match (it.next(), it.next()) {
        (Some(t), Some(r)) => (t, r),
        _ => return (0, 0),
    };
    // [H:]MM:SS.cc → total seconds → centiseconds (== 100 Hz jiffies).
    let secs: f64 = jiffies
        .split(':')
        .map(|p| p.parse::<f64>().unwrap_or(0.0))
        .fold(0.0, |acc, part| acc * 60.0 + part);
    let jiffies: u64 = (secs * 100.0) as u64;
    let rss = rss_kb.parse::<u64>().unwrap_or(0).saturating_mul(1024);
    (jiffies, rss)
}

/// Background task: every 1s, trigger dispatch on all flow control slots.
/// Ensures queued requests are dispatched promptly even if no guard drops occur.
fn spawn_periodic_fc_dispatch(
    flow_controller: std::sync::Arc<boom_flowcontrol::FlowController>,
    mut shutdown: tokio::sync::broadcast::Receiver<()>,
) {
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = tokio::time::sleep(std::time::Duration::from_secs(1)) => {
                    flow_controller.periodic_dispatch();
                }
                _ = shutdown.recv() => {
                    tracing::debug!("Periodic FC dispatch task shutting down");
                    return;
                }
            }
        }
    });
    tracing::info!("Periodic FC dispatch task spawned (every 1s)");
}

/// Background task: audit-log partition/retention reconciler. Each cycle
/// re-reads the shared KV policy and reconciles schema state on
/// `boom_request_log` (probe → one-shot migration / ensure future partitions /
/// drop expired — see `boom_audit::retention`). Multi-instance safety is
/// advisory-lock + idempotent-DDL inside boom-audit; this task only needs to
/// wake promptly (watcher notify) and retry (60s tick).
fn spawn_retention_task(state: AppState, mut shutdown: tokio::sync::broadcast::Receiver<()>) {
    let Some(pool) = state.db_pool.clone() else {
        return; // no DB → no audit table to reconcile
    };
    let notify = state.retention_notify.clone();
    tokio::spawn(async move {
        // Initial delay: let startup migrations settle before probing.
        tokio::select! {
            _ = tokio::time::sleep(std::time::Duration::from_secs(30)) => {}
            _ = shutdown.recv() => return,
        }
        loop {
            let config = boom_audit::RetentionConfig::from_kv(
                boom_dashboard::config_kv::get_value(
                    &pool,
                    boom_dashboard::config_kv::REQUEST_LOG_RETENTION,
                )
                .await
                .unwrap_or_else(|e| {
                    tracing::warn!("retention policy KV read failed: {e}");
                    None
                }),
            );
            // reconcile 走 spawn_blocking + block_on：其内部经由 run_ddl
            // （raw_sql simple-query，future 生命周期参数繁多）落在 spawn
            // generator 里会触发 rustc auto-trait 推断误报（"Send is not
            // general enough"，rust#102211 一族）；block_on 对 future 无
            // Send 要求，彻底绕开。阻塞线程占用可接受——对账本身低频
            // （60s tick / 广播唤醒）。语句超时轮廓：迁移连接显式
            // SET statement_timeout=0（大表 VALIDATE 分钟级，主池 15s
            // 会话守卫会杀掉它）+ lock_timeout 10s；回收事务 SET LOCAL
            // statement_timeout 10s。
            let rt = tokio::runtime::Handle::current();
            let (cycle_pool, cycle_config) = (pool.clone(), config.clone());
            let outcome = tokio::task::spawn_blocking(move || {
                rt.block_on(boom_audit::retention::reconcile(cycle_pool, cycle_config))
            })
            .await;
            match outcome {
                Ok(Ok(out)) => match out {
                    boom_audit::ReconcileOutcome::Migrated => {
                        tracing::info!("{}", out.describe());
                    }
                    boom_audit::ReconcileOutcome::Maintained { dropped } if dropped > 0 => {
                        tracing::info!("{}", out.describe());
                    }
                    boom_audit::ReconcileOutcome::Unsupported if config.enabled => {
                        tracing::warn!(
                            "{} — enable request ignored until the backend supports it",
                            out.describe()
                        );
                    }
                    _ => {
                        tracing::debug!(outcome = %out.describe(), "retention reconcile cycle");
                    }
                },
                Ok(Err(e)) => {
                    tracing::warn!("retention reconcile failed (will retry): {}", e);
                }
                Err(e) => {
                    tracing::warn!("retention reconcile task panicked/cancelled: {}", e);
                }
            }
            tokio::select! {
                _ = tokio::time::sleep(std::time::Duration::from_secs(60)) => {}
                _ = notify.notified() => {}
                _ = shutdown.recv() => {
                    tracing::debug!("Retention reconciler task shutting down");
                    return;
                }
            }
        }
    });
}

/// Background task: run the limiter's incremental delta sync cycle
/// (default 60s, `quota_sync.interval_secs` 30–600s) and clean up memory.
/// Quota convergence + in-memory housekeeping, as two independent tasks:
///
/// - the delta sync needs the shared DB — without one there is nothing to
///   push or pull (counters are per-boot in-memory);
/// - the cleanup sweep is pure memory work and must run in EVERY mode:
///   bundling it with the DB sync (the old shape) let no-DB deployments
///   accumulate expired windows and idle concurrency counters forever.
fn spawn_sync_task(
    state: AppState,
    mut shutdown: tokio::sync::broadcast::Receiver<()>,
    mut cleanup_shutdown: tokio::sync::broadcast::Receiver<()>,
) -> Option<tokio::task::JoinHandle<()>> {
    // The delta-sync handle is needed at shutdown: the final
    // `sync_delta_cycle` in the SIGTERM path must not race an in-flight
    // cycle (delta collection is non-atomic — the push clears the slot only
    // after commit — so two overlapping cycles double-read the same
    // unpushed deltas). The cleanup sweep below writes no shared state and
    // needs no join.
    let delta_handle = state.db_pool.clone().map(|pool| {
        let limiter = state.limiter.clone();
        let inner = state.inner.clone();
        tokio::spawn(async move {
            // Initial delay to let startup traffic settle.
            tokio::select! {
                _ = tokio::time::sleep(std::time::Duration::from_secs(60)) => {}
                _ = shutdown.recv() => {
                    tracing::debug!("Sync task shutting down during initial delay");
                    return;
                }
            }

            loop {
                // Interval is re-read each cycle so a reload (SIGHUP / config
                // section write) adjusts the cadence without a restart. Clamped
                // to 30–600s by the config getter.
                let interval_secs = {
                    let inner = inner.load();
                    inner.config.quota_sync.effective_interval_secs()
                };
                tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_secs(interval_secs)) => {}
                    _ = shutdown.recv() => {
                        tracing::debug!("Sync task shutting down");
                        return;
                    }
                }

                // Incremental delta cycle: purge expired rows, push local
                // deltas (watermarked, idempotent), pull peer globals when
                // decisions are shared. The watchdog timeout below is safe at
                // ANY kill point: dirty keys are only snapshotted (retired
                // after commit), so an aborted cycle leaves the batch
                // scheduled; the watermark row makes the retry skip an
                // already-committed batch instead of double-applying it.
                let cycle_result = tokio::time::timeout(
                    std::time::Duration::from_secs(30),
                    limiter.sync_delta_cycle(&pool),
                )
                .await;
                match cycle_result {
                    Ok(Ok(stats)) => {
                        if stats.window_deltas > 0
                            || stats.cumulative_deltas > 0
                            || stats.recovered_from_watermark
                        {
                            tracing::debug!(
                                window_deltas = stats.window_deltas,
                                cumulative_deltas = stats.cumulative_deltas,
                                pulled_windows = stats.pulled_windows,
                                pulled_cumulative = stats.pulled_cumulative,
                                recovered = stats.recovered_from_watermark,
                                "Quota delta sync cycle"
                            );
                        }
                    }
                    Ok(Err(e)) => {
                        tracing::warn!("Quota delta sync failed (will retry): {}", e);
                    }
                    Err(_) => {
                        tracing::warn!(
                            "Quota delta sync timed out after 30s — next cycle checks the \
                             watermark and recovers a committed-but-unmirrored push"
                        );
                    }
                }
            }
        })
    });
    if delta_handle.is_some() {
        tracing::info!(
            "Background quota delta sync task spawned (default 60s, 30-600s configurable)"
        );
    }

    // In-memory housekeeping sweep — every deployment mode.
    let limiter = state.limiter.clone();
    let plan_store = state.plan_store.clone();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = tokio::time::sleep(std::time::Duration::from_secs(60)) => {}
                _ = cleanup_shutdown.recv() => {
                    tracing::debug!("Cleanup task shutting down");
                    return;
                }
            }
            let expired = limiter.cleanup_expired();
            let concurrency_freed = plan_store.cleanup_concurrency();
            if expired > 0 || concurrency_freed > 0 {
                tracing::info!(
                    "Cleanup: removed {} expired window(s), {} idle concurrency counter(s)",
                    expired,
                    concurrency_freed
                );
            }
        }
    });

    delta_handle
}

/// Spawn the TTL prune task if kvc_aware is enabled. Delegates to
/// `AppState::spawn_kv_prune_task`, which records the handle so a later SIGHUP
/// reload can abort it before spawning a fresh one against the rebuilt index.
fn spawn_kv_prune(state: &AppState) {
    let config = state.inner.load().config.clone();
    state.spawn_kv_prune_task(&config);
}

/// Initialize tracing with a non-blocking writer.
///
/// `tracing_appender::non_blocking` offloads log I/O to a dedicated thread,
/// so stdout writes never block the tokio runtime (critical for Docker where
/// the log driver may introduce back-pressure).
fn init_tracing() -> tracing_appender::non_blocking::WorkerGuard {
    use tracing_subscriber::EnvFilter;

    let (non_blocking, guard) = tracing_appender::non_blocking(std::io::stdout());

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .json()
        .with_target(false)
        .with_writer(non_blocking)
        .init();

    guard
}

async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("Failed to install Ctrl+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("Failed to install signal handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {
            tracing::info!("Received Ctrl+C");
        },
        _ = terminate => {
            tracing::info!("Received SIGTERM");
        },
    }
}

/// Find running boom-gateway processes, send SIGTERM, then use HTTP health probing
/// to determine if the old process is still responsive:
///   - /health responds   → runtime alive, graceful shutdown in progress, keep waiting
///   - Connection refused → listener closed, shutting down, keep waiting
///   - Timeout (no response) → runtime frozen, SIGKILL immediately
fn graceful_restart(port_hint: Option<u16>) -> anyhow::Result<()> {
    use std::process::Command;
    use std::time::{Duration, Instant};

    let self_pid = std::process::id();

    // Find boom-gateway processes via pgrep (exact name match).
    let output = match Command::new("pgrep").args(["-x", "boom-gateway"]).output() {
        Ok(o) => o,
        Err(_) => {
            tracing::warn!("pgrep not available, skipping graceful restart");
            return Ok(());
        }
    };

    let pids: Vec<u32> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.trim().parse::<u32>().ok())
        .filter(|&pid| pid != self_pid)
        .collect();

    if pids.is_empty() {
        tracing::info!("No existing boom-gateway process found");
        return Ok(());
    }

    tracing::info!(
        "Found {} running boom-gateway process(es): {:?}",
        pids.len(),
        pids
    );

    // Determine port for health probing: --port arg → old process cmdline.
    let port = port_hint.or_else(|| pids.first().and_then(|&pid| parse_port_from_pid(pid)));

    // Send SIGTERM for graceful shutdown.
    for &pid in &pids {
        let _ = Command::new("kill")
            .args(["-s", "TERM", &pid.to_string()])
            .output();
    }
    tracing::info!("Sent SIGTERM, waiting for graceful shutdown...");

    // Hard limit: 30 seconds maximum (should never hit this in practice).
    let deadline = Instant::now() + Duration::from_secs(30);

    loop {
        if Instant::now() > deadline {
            tracing::warn!("Hard timeout (30s), force killing remaining process(es)");
            force_kill_alive(&pids);
            return Ok(());
        }

        let alive: Vec<u32> = pids
            .iter()
            .filter(|&&pid| is_process_alive(pid))
            .copied()
            .collect();

        if alive.is_empty() {
            tracing::info!("Old process(es) exited gracefully");
            return Ok(());
        }

        // Probe health endpoint to detect frozen process.
        if let Some(p) = port {
            match probe_health(p) {
                HealthProbe::Responsive | HealthProbe::ConnectionRefused => {
                    // Process is alive — either still serving or closing listener.
                    // Normal graceful shutdown in progress, keep waiting.
                }
                HealthProbe::Timeout => {
                    // Process alive but not responding → frozen.
                    tracing::warn!(
                        "Health check timed out — old process frozen, force killing: {:?}",
                        alive
                    );
                    force_kill_alive(&alive);
                    return Ok(());
                }
            }
        }

        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Check if a process is still alive (signal 0 = existence check, no signal delivered).
fn is_process_alive(pid: u32) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Force kill (SIGKILL) all alive processes in the list.
fn force_kill_alive(pids: &[u32]) {
    for &pid in pids {
        if is_process_alive(pid) {
            let _ = std::process::Command::new("kill")
                .args(["-9", &pid.to_string()])
                .output();
        }
    }
    std::thread::sleep(std::time::Duration::from_millis(500));
}

/// Parse --port from a running process's command line via /proc.
fn parse_port_from_pid(pid: u32) -> Option<u16> {
    let cmdline = std::fs::read_to_string(format!("/proc/{}/cmdline", pid)).ok()?;
    let args: Vec<&str> = cmdline.split('\0').filter(|s| !s.is_empty()).collect();
    for i in 0..args.len() {
        if args[i] == "--port" && i + 1 < args.len() {
            return args[i + 1].parse().ok();
        }
    }
    None
}

/// Result of an HTTP health probe against the gateway.
enum HealthProbe {
    /// Gateway returned an HTTP response — runtime is functional.
    Responsive,
    /// TCP connection refused — listener closed (shutting down or exited).
    ConnectionRefused,
    /// Connection or response timed out — gateway is frozen.
    Timeout,
}

/// Probe the gateway's /health endpoint to determine if it's responsive.
/// Uses raw TCP + HTTP to avoid pulling in an HTTP client dependency.
fn probe_health(port: u16) -> HealthProbe {
    use std::io::{Read, Write};
    use std::net::TcpStream;

    let addr = format!("127.0.0.1:{}", port);
    let addr: std::net::SocketAddr = match addr.parse() {
        Ok(a) => a,
        Err(_) => return HealthProbe::ConnectionRefused,
    };

    let mut stream = match TcpStream::connect_timeout(&addr, std::time::Duration::from_secs(2)) {
        Ok(s) => s,
        Err(e) => {
            return if e.kind() == std::io::ErrorKind::TimedOut {
                HealthProbe::Timeout
            } else {
                HealthProbe::ConnectionRefused
            };
        }
    };

    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(1)));

    if stream
        .write_all(b"GET /health HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n")
        .is_err()
    {
        return HealthProbe::ConnectionRefused;
    }

    let mut buf = [0u8; 128];
    match stream.read(&mut buf) {
        Ok(n) if n > 0 => HealthProbe::Responsive,
        _ => HealthProbe::Timeout,
    }
}
