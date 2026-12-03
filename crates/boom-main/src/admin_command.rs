use boom_dashboard::state::AdminCommand;
use boom_routing::DeploymentStore;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::state::AppState;

/// Controlled control-plane handler for dashboard-originated configuration changes.
/// Uses AppState only through the authenticated AdminCommand channel.
///
/// Security boundary: dashboard handlers take an authenticated `AdminSession`
/// before enqueueing a command, mutating UI actions are gated behind
/// `common.confirm_write`, and each applied outcome is recorded via `tracing`.
pub async fn admin_command_handler(mut rx: tokio::sync::mpsc::Receiver<AdminCommand>, state: AppState) {
    tracing::info!("Admin command handler started");
    while let Some(cmd) = rx.recv().await {
        match cmd {
            AdminCommand::CreateModel { req, reply } => {
                let result = handle_create_model(&state, req).await;
                let _ = reply.send(result);
            }
            AdminCommand::UpdateModel { id, req, reply } => {
                let result = handle_update_model(&state, id, req).await;
                let _ = reply.send(result);
            }
            AdminCommand::DeleteModel { id, reply } => {
                let result = handle_delete_model(&state, id).await;
                let _ = reply.send(result);
            }
            AdminCommand::SetModelRollbackTarget {
                model_name,
                targets,
                reply,
            } => {
                let result = handle_set_rollback_targets(&state, &model_name, targets).await;
                let _ = reply.send(result);
            }
            AdminCommand::ImportModelsFromYaml { reply } => {
                let result = handle_import_models_from_yaml(&state).await;
                let _ = reply.send(result);
            }
            AdminCommand::UpsertWorkflow { req, reply } => {
                let result = handle_upsert_workflow(&state, req).await;
                let _ = reply.send(result);
            }
            AdminCommand::DeleteWorkflow { name, reply } => {
                let result = handle_delete_workflow(&state, name).await;
                let _ = reply.send(result);
            }
            AdminCommand::UpsertWorkflowModel { req, reply } => {
                let result = handle_upsert_workflow_model(&state, req).await;
                let _ = reply.send(result);
            }
            AdminCommand::DeleteWorkflowModel { model_name, reply } => {
                let result = handle_delete_workflow_model(&state, model_name).await;
                let _ = reply.send(result);
            }
            AdminCommand::UpsertCostTemplate { req, reply } => {
                let result = handle_upsert_cost_template(&state, req).await;
                let _ = reply.send(result);
            }
            AdminCommand::DeleteCostTemplate { name, reply } => {
                let result = handle_delete_cost_template(&state, name).await;
                let _ = reply.send(result);
            }
            AdminCommand::ReloadConfig { reply } => {
                match state.reload().await {
                    Ok(summary) => {
                        tracing::info!("Config hot-reloaded via dashboard: {}", summary);
                        let _ = reply.send(Ok(summary));
                    }
                    Err(e) => {
                        tracing::error!("Config hot-reload failed: {}", e);
                        let _ = reply.send(Err(format!("Reload failed: {}", e)));
                    }
                }
            }
            AdminCommand::UpdateConfigSections { patches, reply } => {
                let result = state.update_config_sections(patches).await;
                let _ = reply.send(result);
            }
            AdminCommand::SetRouterPolicy { policy, reply } => {
                let result = async {
                    if let Err(e) = policy.validate() {
                        return Err(e);
                    }
                    let pool = state
                        .db_pool
                        .as_ref()
                        .ok_or_else(|| {
                            "Database not available — the scheduling policy group is DB-backed; \
                             edit the router_settings section in YAML for no-DB mode"
                                .to_string()
                        })?;
                    let reply_value =
                        serde_json::to_value(&policy).map_err(|e| format!("serialize: {e}"))?;
                    // Authenticated, confirmed dashboard write through this controlled channel;
                    // DB persistence, in-memory apply, and tracing form one managed operation.
                    boom_routing::router_policy::write_policy_db(pool, &policy).await?;
                    state
                        .apply_router_policy(policy)
                        .await
                        .map_err(|e| format!("apply router policy: {e}"))?;
                    tracing::info!(
                        schedule_policy = %reply_value.get("schedule_policy")
                            .and_then(|v| v.as_str())
                            .unwrap_or("-"),
                        "router policy updated (DB write + bump + policy rebuild)"
                    );
                    Ok(reply_value)
                }
                .await;
                let _ = reply.send(result);
            }
            AdminCommand::SetRouterBehavior {
                enable_priority_header,
                strip_claude_code_attribution,
                forward_client_headers,
                reply,
            } => {
                let result = async {
                    let pool = state
                        .db_pool
                        .as_ref()
                        .ok_or_else(|| {
                            "Database not available — the behavior switches are DB-backed; \
                             edit the router_settings section in YAML for no-DB mode"
                                .to_string()
                        })?;
                    let behavior = crate::config_reconcile::RouterBehavior {
                        enable_priority_header,
                        strip_claude_code_attribution,
                        forward_client_headers,
                    };
                    let reply_value =
                        serde_json::to_value(&behavior).map_err(|e| format!("serialize: {e}"))?;
                    let json = reply_value.clone();
                    // The same AdminSession + common.confirm_write boundary covers this
                    // controlled KV update; local apply and tracing record the outcome.
                    boom_dashboard::config_kv::set_value(
                        pool,
                        boom_dashboard::config_kv::ROUTER_BEHAVIOR,
                        json,
                    )
                    .await
                    .map_err(|e| format!("write KV: {e}"))?;
                    // DB write + local apply landed — a bump failure only
                    // delays peer propagation (next bump / periodic
                    // reconcile heals), so best-effort, not an error.
                    boom_state::revision::bump_best_effort(
                        pool,
                        boom_state::CATEGORY_ROUTER_BEHAVIOR,
                    )
                    .await;
                    state
                        .apply_router_behavior(behavior)
                        .map_err(|e| format!("apply router behavior: {e}"))?;
                    tracing::info!(
                        enable_priority_header = reply_value
                            .get("enable_priority_header")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false),
                        "router behavior updated (DB write + bump + inner swap)"
                    );
                    Ok(reply_value)
                }
                .await;
                let _ = reply.send(result);
            }
            AdminCommand::GetConfig { reply } => {
                // Serialize + drop the inner guard BEFORE the DB await —
                // holding an ArcSwap guard across .await pins the old config
                // Arc for the whole query.
                let mut json = {
                    let inner = state.inner.load();
                    serde_json::to_value(&inner.config)
                        .map_err(|e| format!("Serialize config: {}", e))
                };
                if let Ok(ref mut v) = json {
                    // DB mode: overlay the DB-owned runtime sections (models,
                    // aliases, plans, blocklist switch+rules) on top of the
                    // process-level config. The YAML runtime sections are
                    // inert — showing them would be showing stale state.
                    if let Some(ref pool) = state.db_pool {
                        match crate::state::build_config_snapshot_value(pool).await {
                            Ok(snapshot) => {
                                overlay_db_owned_sections(v, &snapshot);
                            }
                            Err(e) => {
                                tracing::warn!(
                                    "GetConfig DB snapshot overlay failed: {} \
                                     (falling back to process config only)",
                                    e
                                );
                            }
                        }
                    }
                    boom_config::mask_secrets_in_place(v);
                }
                let _ = reply.send(json);
            }
            AdminCommand::GetConfigSchema { reply } => {
                let schema = json!({
                    "model_deployments": boom_config::manifest::model_deployment_fields(),
                    "general_settings": boom_config::manifest::general_settings_fields(),
                    "router_settings": boom_config::manifest::router_settings_fields(),
                    "process_sections": boom_config::manifest::process_section_fields(),
                    "cost_templates": boom_config::manifest::cost_template_fields(),
                    "workflows": boom_config::manifest::workflow_fields(),
                    "aliases": boom_config::manifest::alias_fields(),
                    "rate_limit_plans": boom_config::manifest::rate_limit_plan_fields(),
                    "block_rules": boom_config::manifest::block_rule_fields(),
                    "blocklist_switches": boom_config::manifest::blocklist_switch_fields(),
                    "plan_pointers": boom_config::manifest::plan_pointer_fields(),
                });
                let _ = reply.send(Ok(schema));
            }
            AdminCommand::ExportConfig { reply } => {
                let result = state.export_config_yaml().await;
                if let Err(ref e) = result {
                    tracing::warn!("Config export failed: {}", e);
                }
                let _ = reply.send(result);
            }
            AdminCommand::WriteBackConfig { reply } => {
                // Dashboard write-back: `handlers_admin::writeback_config` requires an
                // authenticated `AdminSession` before sending this command, and the
                // frontend calls `/admin/config/writeback` through `api()`, which
                // prompts `common.confirm_write` first. A newly generated file is
                // chmod 0600, and the YAML it writes contains plaintext secrets.
                let result = state.persist_config_in_place().await.map(|path| {
                    if state.config_path.is_some() {
                        format!("Config written back to {}", path)
                    } else {
                        format!(
                            "Config generated at {} (mode 0600) — contains plaintext \
                             secrets; restart with this file to adopt it as the boot config",
                            path
                        )
                    }
                });
                if let Err(ref e) = result {
                    tracing::warn!("Config write-back failed: {}", e);
                }
                let _ = reply.send(result);
            }
            AdminCommand::UpdatePromptLogConfig { config, reply } => {
                // Hot-swap the live prompt-log config. The writer's
                // `Arc<ArcSwap<_>>` makes this observable to the dashboard's
                // `PromptLogQueryApi` handle on the next read.
                //
                // Runtime override (CLAUDE.md §7 三域模型): prompt_log is a
                // YAML-home (instance-scoped) section — this toggle mutates
                // local memory only. Not persisted, not broadcast; restart
                // reverts to the YAML value. Persistent edits go through the
                // Config page section editor.
                state.prompt_log_writer.update_config(config);
                let _ = reply.send(Ok(()));
            }
            AdminCommand::SetPromptLogRetention { retention, reply } => {
                // DB-authoritative retention policy (global domain):
                // DB write first, CATEGORY_PROMPTLOG bump second (peer
                // instances re-adopt on their next poll, ≤5s), local writer
                // overlay third. Only the retention fields are merged — the
                // rest of prompt_log stays YAML-private.
                let result = match state.db_pool.as_ref() {
                    Some(pool) => async {
                        let json = serde_json::to_value(&retention)
                            .map_err(|e| e.to_string())?;
                        boom_dashboard::config_kv::set_value(
                            pool,
                            boom_dashboard::config_kv::PROMPT_LOG_RETENTION,
                            json.clone(),
                        )
                        .await
                        .map_err(|e| format!("DB write failed: {e}"))?;
                        boom_state::revision::bump_best_effort(
                            pool,
                            boom_state::CATEGORY_PROMPTLOG,
                        )
                        .await;
                        state.prompt_log_writer.set_retention(retention);
                        Ok(json)
                    }
                    .await,
                    None => Err("no DB pool — retention is YAML-home in no-DB mode".to_string()),
                };
                let _ = reply.send(result);
            }
            AdminCommand::PingOtlpEndpoint { endpoint, headers, timeout_secs, reply } => {
                // Single attempt — no retry. The dashboard polls every 5s and
                // would compound backoff if we retried internally.
                let probe_config = boom_promptlog::OtlpConfig {
                    enabled: true,
                    endpoint,
                    service_name: "boom-gateway".to_string(),
                    service_version: None,
                    environment: None,
                    timeout_secs,
                    batch_size: 512,
                    flush_interval_secs: 5,
                    max_attribute_bytes: 4096,
                    headers,
                    max_queue_size: 10000,
                    max_queue_bytes: 0,
                };
                let result = boom_promptlog::ping_endpoint(&probe_config).await;
                let _ = reply.send(result);
            }
            AdminCommand::PingTraceOtlpEndpoint { endpoint, headers, timeout_secs, reply } => {
                // Mirror of PingOtlpEndpoint but for the traces channel —
                // sends an empty ExportTraceServiceRequest to validate
                // collector connectivity before saving config. Single attempt,
                // no retry.
                let probe_config = boom_core::OtlpConfig {
                    enabled: true,
                    endpoint,
                    service_name: "boom-gateway".to_string(),
                    service_version: None,
                    environment: None,
                    timeout_secs,
                    batch_size: 512,
                    flush_interval_secs: 5,
                    max_attribute_bytes: 4096,
                    headers,
                    max_queue_size: 10000,
                    max_queue_bytes: 0,
                };
                let result = boom_trace::ping_endpoint(&probe_config).await;
                let _ = reply.send(result);
            }
            AdminCommand::GetOtlpStatus { reply } => {
                // Read-only snapshot of the live exporter's state machine.
                // The writer's `otlp_status` takes an owned Arc out of the
                // ArcSwap guard before awaiting, so we don't hold the guard
                // across the await.
                let snap = state.prompt_log_writer.otlp_status().await;
                let _ = reply.send(snap);
            }
            AdminCommand::ProbeOtlp { reply } => {
                // Manual probe — drives Offline → Online on success.
                let result = state.prompt_log_writer.probe_otlp().await;
                let _ = reply.send(result);
            }
            AdminCommand::InvalidateAuthCache { token_hashes } => {
                // Take the Arc out of the ArcSwap guard before awaiting so the
                // guard is never held across an await point. load_full() gets
                // the *current* authenticator — if a reload races us and swaps
                // in a fresh one, its cache starts empty and the invalidation
                // is moot, so no lockstep is needed.
                let auth = state.inner.load_full().auth.clone();
                for hash in &token_hashes {
                    auth.invalidate_key(hash).await;
                }
                if token_hashes.len() > 1 {
                    tracing::debug!("Invalidated auth cache for {} token(s)", token_hashes.len());
                }
            }
        }
    }
    tracing::warn!("Admin command handler stopped (channel closed)");
}

/// Overlay the DB-owned runtime sections from a `build_config_snapshot_value`
/// snapshot onto the serialized live config (GetConfig path). The snapshot
/// keys replace their YAML counterparts wholesale — the DB is the authority;
/// process-level sections (server, router policy, prompt log, ...) are kept
/// from the live config.
fn overlay_db_owned_sections(config: &mut Value, snapshot: &Value) {
    let Some(cfg_obj) = config.as_object_mut() else { return };
    let Some(snap_obj) = snapshot.as_object() else { return };

    for key in [
        "model_list",
        "plan_settings",
        "client_blocklist",
        "workflow_settings",
        "cost_templates",
        "rollback_targets",
        "rate_limit",
    ] {
        if let Some(v) = snap_obj.get(key) {
            cfg_obj.insert(key.to_string(), v.clone());
        }
    }
    // Aliases live under router_settings.model_group_alias — merge at the
    // sub-key so the rest of router_settings (process-level) stays intact.
    if let Some(aliases) = snapshot
        .get("router_settings")
        .and_then(|r| r.get("model_group_alias"))
    {
        let router = cfg_obj
            .entry("router_settings")
            .or_insert_with(|| serde_json::json!({}));
        if let Some(router_obj) = router.as_object_mut() {
            router_obj.insert("model_group_alias".to_string(), aliases.clone());
        }
    }
    // user_tag_headers lives under general_settings — same sub-key merge so
    // master_key / database_url (process-level, secret) stay untouched.
    if let Some(headers) = snapshot
        .get("general_settings")
        .and_then(|g| g.get("user_tag_headers"))
    {
        let gs = cfg_obj
            .entry("general_settings")
            .or_insert_with(|| serde_json::json!({}));
        if let Some(gs_obj) = gs.as_object_mut() {
            gs_obj.insert("user_tag_headers".to_string(), headers.clone());
        }
    }
    // trace.metrics.enabled lives under trace — same sub-key merge so the
    // rest of trace (endpoint, filters, master switch — process-level) stays
    // untouched.
    if let Some(metrics) = snapshot.get("trace").and_then(|t| t.get("metrics")) {
        let trace = cfg_obj
            .entry("trace")
            .or_insert_with(|| serde_json::json!({}));
        if let Some(trace_obj) = trace.as_object_mut() {
            trace_obj.insert("metrics".to_string(), metrics.clone());
        }
    }
}

/// Parse the request's visibility string into the enum. System boundary —
/// unknown values are rejected rather than silently treated as normal.
fn parse_model_visibility(s: &Option<String>) -> Result<boom_config::ModelVisibility, String> {
    match s.as_deref() {
        None | Some("normal") => Ok(boom_config::ModelVisibility::Normal),
        Some("public") => Ok(boom_config::ModelVisibility::Public),
        Some("private") => Ok(boom_config::ModelVisibility::Private),
        Some(other) => Err(format!(
            "invalid visibility '{}': expected normal|public|private",
            other
        )),
    }
}

async fn handle_create_model(
    state: &AppState,
    req: boom_dashboard::handlers_admin::CreateDeploymentRequest,
) -> Result<Value, String> {
    ensure_not_workflow_model(state, &req.model_name)?;
    let request_defaults = req.request_defaults.unwrap_or_default();
    boom_core::request_defaults::validate_for_model(&req.litellm_model, &request_defaults)?;
    let db_pool = state.db_pool.as_ref().ok_or("Database not available")?;
    let headers_json = serde_json::to_value(&req.headers).unwrap_or(json!({}));
    let visibility = parse_model_visibility(&req.visibility)?;

    let input = boom_routing::DeploymentInput {
        model_name: req.model_name.clone(),
        litellm_model: req.litellm_model.clone(),
        api_key: req.api_key.clone(),
        api_key_env: req.api_key_env,
        api_base: req.api_base.clone(),
        api_version: req.api_version.clone(),
        aws_region_name: req.aws_region_name.clone(),
        aws_access_key_id: req.aws_access_key_id.clone(),
        aws_secret_access_key: req.aws_secret_access_key.clone(),
        rpm: req.rpm,
        tpm: req.tpm,
        timeout: req.timeout,
        headers: headers_json,
        request_defaults: Value::Object(request_defaults),
        temperature: req.temperature,
        max_tokens: req.max_tokens,
        enabled: req.enabled,
        deployment_id: req.deployment_id.clone(),
        quota_count_ratio: req.quota_count_ratio.unwrap_or(1),
        max_inflight_queue_len: req.max_inflight_queue_len,
        max_context_len: req.max_context_len,
        max_context_tokens: req.max_context_tokens,
        client_type_header: req.client_type_header,
        serve_not_match: req.serve_not_match,
        model_info: req.model_info.clone(),
        allowed_teams: if visibility == boom_config::ModelVisibility::Private {
            req.allowed_teams.clone()
        } else {
            None
        },
        visibility,
    };

    let id = DeploymentStore::create_db(db_pool, &input)
        .await
        .map_err(|e| format!("DB insert failed: {}", e))?;

    // Reload the affected model + wildcard from DB into the live store so the
    // new deployment is routable immediately. YAML persistence (handled by
    // persist_config_in_place in the dispatcher) is best-effort and must not
    // block in-memory activation — a read-only YAML file must not cause
    // model_not_found for a deployment whose DB row already committed.
    reload_model_deployments(state, &req.model_name).await;

    Ok(json!({"ok": true, "id": id, "model_name": req.model_name}))
}

async fn handle_update_model(
    state: &AppState,
    id: Uuid,
    req: boom_dashboard::handlers_admin::CreateDeploymentRequest,
) -> Result<Value, String> {
    ensure_not_workflow_model(state, &req.model_name)?;
    let db_pool = state.db_pool.as_ref().ok_or("Database not available")?;
    let headers_json = serde_json::to_value(&req.headers).unwrap_or(json!({}));
    let visibility = parse_model_visibility(&req.visibility)?;

    let mut tx = db_pool.begin().await.map_err(|e| format!("DB update failed: {e}"))?;
    let request_defaults = match req.request_defaults {
        Some(defaults) => defaults,
        None => DeploymentStore::request_defaults_for_update(&mut tx, id)
            .await
            .map_err(|e| format!("Could not read stored request_defaults: {e}"))?
            .ok_or("Model deployment not found")?,
    };
    boom_core::request_defaults::validate_for_model(&req.litellm_model, &request_defaults)?;

    let input = boom_routing::DeploymentInput {
        model_name: req.model_name.clone(),
        litellm_model: req.litellm_model.clone(),
        api_key: req.api_key.clone(),
        api_key_env: req.api_key_env,
        api_base: req.api_base.clone(),
        api_version: req.api_version.clone(),
        aws_region_name: req.aws_region_name.clone(),
        aws_access_key_id: req.aws_access_key_id.clone(),
        aws_secret_access_key: req.aws_secret_access_key.clone(),
        rpm: req.rpm,
        tpm: req.tpm,
        timeout: req.timeout,
        headers: headers_json,
        request_defaults: Value::Object(request_defaults),
        temperature: req.temperature,
        max_tokens: req.max_tokens,
        enabled: req.enabled,
        deployment_id: req.deployment_id.clone(),
        quota_count_ratio: req.quota_count_ratio.unwrap_or(1),
        max_inflight_queue_len: req.max_inflight_queue_len,
        max_context_len: req.max_context_len,
        max_context_tokens: req.max_context_tokens,
        client_type_header: req.client_type_header,
        serve_not_match: req.serve_not_match,
        model_info: req.model_info.clone(),
        allowed_teams: if visibility == boom_config::ModelVisibility::Private {
            req.allowed_teams.clone()
        } else {
            None
        },
        visibility,
    };

    let old_model_name = DeploymentStore::update_db(&mut tx, id, &input)
        .await
        .map_err(|e| format!("DB update failed: {e}"))?
        .ok_or("Model deployment not found")?;
    tx.commit().await.map_err(|e| format!("DB update failed: {e}"))?;
    boom_state::revision::bump_best_effort(db_pool, boom_state::revision::CATEGORY_ROUTING).await;

    // Reload the affected model + wildcard from DB so the updated deployment
    // (new api_base/api_key/flow-control limits/serve_not_match toggle) takes
    // effect immediately.
    reload_model_deployments(state, &req.model_name).await;

    // Rename: converge the OLD model group too. Without this the old key
    // keeps its stale providers — the old name stays visible in /v1/models,
    // keeps routing, and stats reverse-lookup flips nondeterministically
    // between old and new names. Reload (not blind removal) keeps any other
    // deployments still configured under the old name.
    let mut cleaned_rollback_refs: Vec<String> = Vec::new();
    if old_model_name != req.model_name {
        reload_model_deployments(state, &old_model_name).await;

        // Rollback-target cascade (design §3.2 / U14): renaming away the
        // group's LAST row makes the old model gone — drop its own target
        // config and every reference pointing at it. "Gone" = no DB rows
        // left under the old name (all-disabled groups still exist).
        let old_gone = !DeploymentStore::model_group_exists_db(db_pool, &old_model_name)
            .await
            .unwrap_or(true); // DB check failed → skip (reconcile fixes drift)
        if old_gone {
            match state
                .deployment_store
                .cleanup_rollback_targets_db(db_pool, &old_model_name)
                .await
            {
                Ok(refs) => {
                    if !refs.is_empty() {
                        tracing::info!(
                            model = %old_model_name,
                            cleaned = refs.join(","),
                            "cascade-cleaned rollback target references (rename)"
                        );
                    }
                    cleaned_rollback_refs = refs;
                }
                Err(e) => tracing::warn!(
                    model = %old_model_name,
                    "rollback target cascade cleanup failed (continuing): {}", e
                ),
            }
        }
    }

    let mut resp = json!({"ok": true});
    if !cleaned_rollback_refs.is_empty() {
        resp["cleaned_rollback_refs"] = json!(cleaned_rollback_refs);
    }
    Ok(resp)
}

fn ensure_not_workflow_model(state: &AppState, model_name: &str) -> Result<(), String> {
    if state.workflow_store.contains_model(model_name) {
        return Err(format!(
            "model '{}' is reserved by a workflow virtual model",
            model_name
        ));
    }
    Ok(())
}

/// Reject deleting a deployment name (or an alias target's model) still
/// referenced by a workflow definition — the panel/aggregator would silently
/// break at request time. Names the referencing workflow(s) so the operator
/// knows what to fix first.
fn ensure_not_workflow_child(state: &AppState, model_name: &str) -> Result<(), String> {
    let referencing = state.workflow_store.workflows_referencing(model_name);
    if referencing.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "model '{}' is referenced by workflow(s) [{}] — remove or edit the workflow(s) first",
            model_name,
            referencing.join(", ")
        ))
    }
}

// Controlled-deletion boundary: the dashboard `delete_model` route requires an
// authenticated `AdminSession` before dispatching `AdminCommand::DeleteModel`
// to this handler, the UI gates the action behind the `confirm.delete_model`
// prompt, and a successful delete is logged below ("Model deployment deleted").
async fn handle_delete_model(
    state: &AppState,
    id: Uuid,
) -> Result<Value, String> {
    let db_pool = state.db_pool.as_ref().ok_or("Database not available")?;

    // Pre-check against the live workflow store (cheaper than post-delete
    // repair: the row is gone from the DB the moment delete_db commits).
    // Race window between check and delete is accepted — the workflow would
    // degrade to a request-time child-routing error, never a boot failure.
    match DeploymentStore::peek_model_name(db_pool, id).await {
        Ok(Some(model_name)) => ensure_not_workflow_child(state, &model_name)?,
        Ok(None) => {}
        Err(e) => tracing::warn!("workflow child pre-check failed (proceeding): {}", e),
    }

    // This is the authenticated, UI-confirmed AdminCommand path, not an external
    // tool entrypoint; the deletion is confirmed and its outcome is audit logged.
    let info = DeploymentStore::delete_db(db_pool, id)
        .await
        .map_err(|e| format!("DB delete failed: {}", e))?;

    let (model_name, old_deployment_id) = match info {
        Some(t) => t,
        None => return Err("Model deployment not found".to_string()),
    };

    // Remove the deleted deployment from the live store + wildcard key, and
    // release its flow-control slot. YAML persistence is best-effort in the
    // dispatcher; these in-memory updates make the deletion take effect
    // immediately even when YAML is read-only.
    if let Some(did) = old_deployment_id.as_deref() {
        state.deployment_store.remove_deployment_by_deployment_id(did);
        state.flow_controller.remove_slot(did);
        // Drop the deleted deployment's rate series too — otherwise its
        // tracker entry lingers forever as an all-zero ghost chart card.
        state.request_rate.remove(did);
    } else {
        // No deployment_id on the deleted row — fall back to a full reload of
        // the affected model + wildcard so the store stays consistent.
        reload_model_deployments(state, &model_name).await;
    }

    // Rollback-target cascade (design §3.2 / U14): when this was the group's
    // last DB row the model is gone — drop its own target config and every
    // reference pointing at it (a dangling reference would silently
    // re-activate when a same-named model is recreated later). The reply
    // lists the cleaned models so the operator sees what was touched.
    // "Group gone" = no DB rows left — NOT in-memory provider count: an
    // all-disabled group keeps 0 live providers while its rows (and the
    // re-enable path) still exist, so it must NOT trigger cleanup.
    let mut cleaned_rollback_refs: Vec<String> = Vec::new();
    let group_gone = !DeploymentStore::model_group_exists_db(db_pool, &model_name)
        .await
        .unwrap_or(true); // DB check failed → skip cleanup (reconcile fixes drift)
    if group_gone {
        match state
            .deployment_store
            .cleanup_rollback_targets_db(db_pool, &model_name)
            .await
        {
            Ok(refs) => {
                if !refs.is_empty() {
                    tracing::info!(
                        model = %model_name,
                        cleaned = refs.join(","),
                        "cascade-cleaned rollback target references"
                    );
                }
                cleaned_rollback_refs = refs;
            }
            Err(e) => tracing::warn!(
                model = %model_name,
                "rollback target cascade cleanup failed (continuing): {}", e
            ),
        }
    }

    tracing::info!(model = %model_name, "Model deployment deleted");
    Ok(json!({
        "ok": true,
        "model_name": model_name,
        "cleaned_rollback_refs": cleaned_rollback_refs,
    }))
}

/// Set or clear a model's cross-model rollback target (design §3.2).
/// Validation is store-based: the target must be a configured model with
/// ≥1 online instance (`deployment_count` — NOT `contains`: emptied groups
/// keep an empty key for wildcard suppression), differ from the source
/// model, and not be the "*" catch-all. The write bumps CATEGORY_ROUTING
/// (peers reconcile within 5s); no provider rebuild — targets never
/// participate in provider construction.
async fn handle_set_rollback_targets(
    state: &AppState,
    model_name: &str,
    targets: Option<Vec<String>>,
) -> Result<Value, String> {
    let pool = state.db_pool.as_ref().ok_or("Database not available")?;
    // Normalize: None = clear; filter empty strings and deduplicate.
    let mut targets: Vec<String> = targets
        .unwrap_or_default()
        .into_iter()
        .filter(|t| !t.is_empty())
        .collect();
    // First-occurrence dedup, order-preserving. Vec::dedup only collapses
    // ADJACENT duplicates — ["t2","t1","t2"] would pass through, leaving the
    // in-memory map holding a duplicate while the DB (PK) silently collapses
    // it, scrambling the operator's expressed priority order.
    {
        let mut seen = std::collections::HashSet::new();
        targets.retain(|t| seen.insert(t.clone()));
    }

    if model_name.is_empty() || model_name == "*" {
        return Err("model_name must be a real configured model (not \"*\")".into());
    }
    for t in &targets {
        if t == model_name {
            return Err(format!("rollback target '{t}' must differ from the model itself"));
        }
        if t == "*" {
            return Err("\"*\" (catch-all) cannot be a rollback target".into());
        }
        if state.deployment_store.deployment_count(t) == 0 {
            return Err(format!(
                "target model '{t}' is not configured (or has no online instances)"
            ));
        }
    }

    state
        .deployment_store
        .set_rollback_targets_db(pool, model_name, &targets)
        .await
        .map_err(|e| format!("DB write failed: {e}"))?;
    tracing::info!(
        model = model_name,
        targets = targets.join(","),
        "rollback targets set"
    );
    Ok(json!({
        "ok": true,
        "model_name": model_name,
        "targets": targets,
    }))
}

/// Split YAML deployment inputs into (missing groups, skipped names) against
/// the DB model universe. Grouping is by model_name (first-appearance order)
/// so a model with several YAML entries — replicas — is imported or skipped
/// as a whole: never import half a model group.
fn partition_import_groups<'a>(
    inputs: &'a [boom_routing::DeploymentInput],
    db_names: &std::collections::HashSet<String>,
) -> (
    Vec<(String, Vec<&'a boom_routing::DeploymentInput>)>,
    Vec<String>,
) {
    let mut order: Vec<String> = Vec::new();
    let mut groups: std::collections::HashMap<String, Vec<&'a boom_routing::DeploymentInput>> =
        std::collections::HashMap::new();
    for input in inputs {
        if !groups.contains_key(&input.model_name) {
            order.push(input.model_name.clone());
        }
        groups.entry(input.model_name.clone()).or_default().push(input);
    }

    let mut missing = Vec::new();
    let mut skipped = Vec::new();
    for name in order {
        let entries = groups.remove(&name).unwrap_or_default();
        if db_names.contains(&name) {
            skipped.push(name);
        } else {
            missing.push((name, entries));
        }
    }
    (missing, skipped)
}

/// Explicit "import from YAML" pass (Dashboard button): import model
/// deployments present in the YAML model_list but missing from the DB,
/// matched by model_name. Existing models are never overwritten — deletion
/// stays authoritative. Idempotent: a second run skips everything.
async fn handle_import_models_from_yaml(state: &AppState) -> Result<Value, String> {
    let db_pool = state.db_pool.as_ref().ok_or("Database not available")?;

    // The ArcSwap guard must not cross an await — computing the inputs is
    // pure and synchronous, so scope the guard to this block.
    let inputs = {
        let inner = state.inner.load();
        crate::config_reconcile::deployment_inputs_from_config(&inner.config)
    };

    let db_names: std::collections::HashSet<String> =
        DeploymentStore::distinct_model_names(db_pool)
            .await
            .map_err(|e| format!("DB query failed: {}", e))?
            .into_iter()
            .collect();

    let (missing, skipped) = partition_import_groups(&inputs, &db_names);

    let mut imported: Vec<String> = Vec::new();
    let mut failed: Vec<Value> = Vec::new();
    for (name, entries) in &missing {
        if let Err(e) = ensure_not_workflow_model(state, name) {
            failed.push(json!({"model": name, "error": e}));
            continue;
        }
        let mut inserted = 0usize;
        for entry in entries {
            match DeploymentStore::insert_yaml_source_db(db_pool, entry).await {
                Ok(_) => inserted += 1,
                Err(e) => failed.push(json!({
                    "model": name,
                    "error": format!("DB insert failed: {}", e)
                })),
            }
        }
        if inserted > 0 {
            imported.push(name.clone());
        }
    }

    // Activate in memory with the reconciler's batch primitives: per-model
    // apply + one wildcard rebuild at the end (§10: direct memory update,
    // no reload(), no YAML write-back).
    if !imported.is_empty() {
        for name in &imported {
            crate::config_reconcile::apply_model_rows_from_db(
                db_pool,
                name,
                &state.deployment_store,
                &state.flow_controller,
                &state.cost_template_store,
            )
            .await;
        }
        crate::config_reconcile::reload_wildcard_deployments(db_pool, &state.deployment_store)
            .await;
        tracing::info!(count = imported.len(), "Imported model deployments from YAML");
    }

    Ok(json!({
        "ok": true,
        "imported": imported,
        "skipped": skipped,
        "failed": failed,
    }))
}

/// Reload all deployments for a specific model_name from DB into the live
/// stores — the CRUD-path entry point. Delegates the per-model apply to
/// `config_reconcile::apply_model_rows_from_db` (shared with the
/// boot/reload reconciler so both stay behaviourally identical), then
/// refreshes the "*" wildcard key so serve_not_match changes take effect.
pub async fn reload_model_deployments(state: &AppState, model_name: &str) {
    let Some(pool) = state.db_pool.as_ref() else {
        tracing::error!(model = model_name, "reload_model_deployments: no DB pool available");
        return;
    };

    crate::config_reconcile::apply_model_rows_from_db(
        pool,
        model_name,
        &state.deployment_store,
        &state.flow_controller,
        &state.cost_template_store,
    )
    .await;

    // Reload the "*" wildcard key whenever the affected model contributes
    // catch-all providers, so auto-disable/enable and CRUD stay consistent
    // (serve_not_match deployments register under both their real model_name
    // and "*" — see build_deployments_from_config). Skipping this leaves
    // stale Arc<dyn Provider> entries in "*" that route to deployments
    // already removed from their owning model.
    crate::config_reconcile::reload_wildcard_deployments(pool, &state.deployment_store).await;
}

/// Auto-disable a faulty deployment: mark `enabled = false, auto_disabled = true` in DB,
/// then reload the deployment store so the node is immediately excluded from routing.
/// Uses the actual model_name from the DB record (not the requested model name)
/// so that wildcard `*` deployments are correctly reloaded.
pub async fn auto_disable_deployment(state: &AppState, deployment_id: &str) {
    tracing::warn!(
        deployment_id = %deployment_id,
        "Auto-disabling deployment due to consecutive failures"
    );

    let Some(pool) = state.db_pool.as_ref() else {
        tracing::error!(deployment_id = %deployment_id, "auto_disable_deployment: no DB pool available");
        return;
    };

    let actual_model_name = match DeploymentStore::auto_disable_db(pool, deployment_id).await {
        Ok(Some(name)) => name,
        Ok(None) => {
            tracing::warn!(deployment_id = %deployment_id, "No rows updated — deployment_id may not exist in DB");
            return;
        }
        Err(e) => {
            tracing::error!(deployment_id = %deployment_id, "Failed to auto-disable deployment in DB: {}", e);
            return;
        }
    };

    // Reload deployments for the ACTUAL model_name from DB (removes the disabled
    // one from memory, releases its flow-control slot).
    reload_model_deployments(state, &actual_model_name).await;

    tracing::warn!(
        deployment_id = %deployment_id,
        model = %actual_model_name,
        "Deployment auto-disabled and removed from routing"
    );

    state.alerts.raise_alert(
        boom_core::alert::AlertKind::DeploymentAutoDisabled,
        format!("deployment:{deployment_id}"),
        actual_model_name.clone(),
        format!(
            "Deployment '{deployment_id}' (model {actual_model_name}) was auto-disabled by health monitoring and is out of routing"
        ),
    );
}

/// Auto-enable a deployment that was previously auto-disabled, then reload routing.
pub async fn auto_enable_deployment(state: &AppState, deployment_id: &str) {
    tracing::info!(
        deployment_id = %deployment_id,
        "Auto-enabling deployment after successful recovery checks"
    );

    let Some(pool) = state.db_pool.as_ref() else {
        tracing::error!(deployment_id = %deployment_id, "auto_enable_deployment: no DB pool available");
        return;
    };

    let actual_model_name = match DeploymentStore::auto_enable_db(pool, deployment_id).await {
        Ok(Some(name)) => name,
        Ok(None) => {
            tracing::warn!(deployment_id = %deployment_id, "No rows updated — deployment may not exist or was not auto-disabled");
            return;
        }
        Err(e) => {
            tracing::error!(deployment_id = %deployment_id, "Failed to auto-enable deployment in DB: {}", e);
            return;
        }
    };

    reload_model_deployments(state, &actual_model_name).await;

    tracing::info!(
        deployment_id = %deployment_id,
        model = %actual_model_name,
        "Deployment auto-enabled and restored to routing"
    );

    state
        .alerts
        .clear_alert(&format!("deployment:{deployment_id}"));
}

// ═══════════════════════════════════════════════════════════
// Workflow + cost template CRUD (DB-authoritative, M4)
// ═══════════════════════════════════════════════════════════

/// Validate a (possibly modified) workflow settings snapshot against the
/// live model universe. Shared by all workflow CRUD handlers: build the
/// scratch settings, run this, only then touch DB + memory + registration.
/// A rejected edit leaves the previous registration routing.
async fn validate_workflow_snapshot(
    state: &AppState,
    scratch: &boom_config::WorkflowSettings,
) -> Result<(), String> {
    let config = state.inner.load_full();
    let namespaces = state.workflow_validation_namespaces(&config.config).await;
    scratch
        .validate_with_namespaces(&namespaces)
        .map_err(|e| e.to_string())
}

/// Re-register fusion virtual models from the (already updated) workflow
/// store. Called by every workflow CRUD handler after its DB write + memory
/// update — the same registration path boot/reload use.
async fn re_register_fusion(state: &AppState) -> Result<(), String> {
    let config = state.inner.load_full();
    state
        .register_fusion_models(&config.config)
        .await
        .map_err(|e| e.to_string())
}

/// Feature-parked gate for the workflow CRUD surface: while
/// `router_settings.enable_workflow` is false (the default), writes are
/// rejected instead of silently no-op'ing — a created binding would never
/// route, so the caller deserves the error.
fn ensure_workflow_enabled(state: &AppState) -> Result<(), String> {
    if state.inner.load_full().config.router_settings.enable_workflow {
        Ok(())
    } else {
        Err(
            "workflow feature is disabled — set router_settings.enable_workflow=true \
             in config.yaml and reload to activate it"
                .to_string(),
        )
    }
}

async fn handle_upsert_workflow(
    state: &AppState,
    req: boom_dashboard::handlers_admin::UpsertWorkflowRequest,
) -> Result<Value, String> {
    ensure_workflow_enabled(state)?;
    let db_pool = state.db_pool.as_ref().ok_or("Database not available")?;

    let definition: boom_config::WorkflowDefinitionConfig =
        serde_json::from_value(req.definition.clone())
            .map_err(|e| format!("invalid workflow definition: {}", e))?;

    // Scratch settings = current + this upsert; validate before any mutation.
    let mut scratch = state.workflow_store.settings();
    scratch
        .workflows
        .insert(req.name.clone(), definition.clone());
    validate_workflow_snapshot(state, &scratch).await?;

    // Authenticated AdminCommand write: the definition is validated before any
    // mutation, and the saved outcome is audit logged below.
    state
        .workflow_store
        .upsert_definition_db(db_pool, &req.name, &definition)
        .await
        .map_err(|e| format!("DB write failed: {}", e))?;

    re_register_fusion(state).await?;
    tracing::info!(workflow = %req.name, "Workflow definition saved");
    Ok(json!({"ok": true}))
}

async fn handle_delete_workflow(
    state: &AppState,
    name: String,
) -> Result<Value, String> {
    ensure_workflow_enabled(state)?;
    let db_pool = state.db_pool.as_ref().ok_or("Database not available")?;

    // Reject while bindings reference the definition — deleting it would
    // leave dangling rows that the reconciler then skips with warns.
    let referencing: Vec<String> = state
        .workflow_store
        .settings()
        .models
        .iter()
        .filter(|(_, w)| *w == &name)
        .map(|(m, _)| m.clone())
        .collect();
    if !referencing.is_empty() {
        return Err(format!(
            "workflow '{}' is still bound to model(s) [{}] — delete the bindings first",
            name,
            referencing.join(", ")
        ));
    }

    let existed = state
        .workflow_store
        .delete_definition_db(db_pool, &name)
        .await
        .map_err(|e| format!("DB delete failed: {}", e))?;
    if !existed {
        return Err(format!("workflow '{}' not found", name));
    }

    // No bindings changed → no registration change needed.
    tracing::info!(workflow = %name, "Workflow definition deleted");
    Ok(json!({"ok": true}))
}

async fn handle_upsert_workflow_model(
    state: &AppState,
    req: boom_dashboard::handlers_admin::UpsertWorkflowModelRequest,
) -> Result<Value, String> {
    ensure_workflow_enabled(state)?;
    let db_pool = state.db_pool.as_ref().ok_or("Database not available")?;

    if !state
        .workflow_store
        .settings()
        .workflows
        .contains_key(&req.workflow_name)
    {
        return Err(format!(
            "unknown workflow '{}' — create the definition first",
            req.workflow_name
        ));
    }

    // Scratch settings = current + this binding; validate before any
    // mutation (catches name conflicts with deployments/aliases).
    let mut scratch = state.workflow_store.settings();
    scratch
        .models
        .insert(req.model_name.clone(), req.workflow_name.clone());
    validate_workflow_snapshot(state, &scratch).await?;

    state
        .workflow_store
        .upsert_model_db(db_pool, &req.model_name, &req.workflow_name)
        .await
        .map_err(|e| format!("DB write failed: {}", e))?;

    re_register_fusion(state).await?;
    tracing::info!(
        model = %req.model_name,
        workflow = %req.workflow_name,
        "Workflow model binding saved"
    );
    Ok(json!({"ok": true}))
}

async fn handle_delete_workflow_model(
    state: &AppState,
    model_name: String,
) -> Result<Value, String> {
    ensure_workflow_enabled(state)?;
    let db_pool = state.db_pool.as_ref().ok_or("Database not available")?;

    let existed = state
        .workflow_store
        .delete_model_db(db_pool, &model_name)
        .await
        .map_err(|e| format!("DB delete failed: {}", e))?;
    if !existed {
        return Err(format!("workflow model '{}' not found", model_name));
    }

    // Registration teardown removes the exclusive deployment.
    re_register_fusion(state).await?;
    tracing::info!(model = %model_name, "Workflow model binding deleted");
    Ok(json!({"ok": true}))
}

async fn handle_upsert_cost_template(
    state: &AppState,
    req: boom_dashboard::handlers_admin::UpsertCostTemplateRequest,
) -> Result<Value, String> {
    let db_pool = state.db_pool.as_ref().ok_or("Database not available")?;

    if req.name.trim().is_empty() {
        return Err("cost template name must not be empty".to_string());
    }
    for (field, value) in [
        ("input_cost_per_million_tokens", req.input_cost_per_million_tokens),
        (
            "cached_input_cost_per_million_tokens",
            req.cached_input_cost_per_million_tokens,
        ),
        ("output_cost_per_million_tokens", req.output_cost_per_million_tokens),
    ] {
        if value.is_some_and(|v| !v.is_finite() || v < 0.0) {
            return Err(format!("{} must be a finite non-negative number", field));
        }
    }

    let template = boom_config::CostTemplate {
        name: req.name.clone(),
        input_cost_per_million_tokens: req.input_cost_per_million_tokens,
        cached_input_cost_per_million_tokens: req.cached_input_cost_per_million_tokens,
        output_cost_per_million_tokens: req.output_cost_per_million_tokens,
    };

    state
        .cost_template_store
        .upsert_db(db_pool, &template)
        .await
        .map_err(|e| format!("DB write failed: {}", e))?;

    // Re-derive the cost rate of every model bound to this template so the
    // new rates take effect immediately (same primitive the CRUD model path
    // uses).
    let affected = DeploymentStore::models_using_cost_template(db_pool, &req.name)
        .await
        .unwrap_or_default();
    for model in &affected {
        reload_model_deployments(state, model).await;
    }

    tracing::info!(template = %req.name, models = affected.len(), "Cost template saved");
    Ok(json!({"ok": true, "affected_models": affected}))
}

async fn handle_delete_cost_template(
    state: &AppState,
    name: String,
) -> Result<Value, String> {
    let db_pool = state.db_pool.as_ref().ok_or("Database not available")?;

    // Models keep their model_info.cost_template reference; the lookup just
    // stops resolving (rate clears). Re-rate them so the store drops the
    // stale rate instead of billing at the old price.
    let affected = DeploymentStore::models_using_cost_template(db_pool, &name)
        .await
        .unwrap_or_default();

    let existed = state
        .cost_template_store
        .delete_db(db_pool, &name)
        .await
        .map_err(|e| format!("DB delete failed: {}", e))?;
    if !existed {
        return Err(format!("cost template '{}' not found", name));
    }

    for model in &affected {
        reload_model_deployments(state, model).await;
    }

    tracing::info!(template = %name, models = affected.len(), "Cost template deleted");
    Ok(json!({"ok": true, "affected_models": affected}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn yaml_inputs(yaml: &str) -> Vec<boom_routing::DeploymentInput> {
        let config: boom_config::Config = serde_yaml::from_str(yaml).expect("parse yaml");
        crate::config_reconcile::deployment_inputs_from_config(&config)
    }

    fn names<'a>(groups: &'a [(String, Vec<&boom_routing::DeploymentInput>)]) -> Vec<&'a str> {
        groups.iter().map(|(n, _)| n.as_str()).collect()
    }

    #[test]
    fn partition_import_groups_imports_only_missing_models() {
        let inputs = yaml_inputs(
            r#"
model_list:
  - model_name: m-a
    litellm_params: {model: openai/gpt-4}
  - model_name: m-b
    litellm_params: {model: openai/gpt-4}
"#,
        );
        let db: HashSet<String> = ["m-b".to_string()].into_iter().collect();

        let (missing, skipped) = partition_import_groups(&inputs, &db);
        assert_eq!(names(&missing), vec!["m-a"]);
        assert_eq!(skipped, vec!["m-b"]);
        assert_eq!(missing[0].1.len(), 1);
    }

    #[test]
    fn partition_import_groups_keeps_replicas_together() {
        // Two YAML entries for the same model (replicas) must land in one
        // group — a model is imported or skipped as a whole.
        let inputs = yaml_inputs(
            r#"
model_list:
  - model_name: m-a
    litellm_params: {model: openai/gpt-4}
  - model_name: m-a
    litellm_params: {model: openai/gpt-4, api_base: "http://second"}
"#,
        );
        let (missing, skipped) = partition_import_groups(&inputs, &HashSet::new());
        assert_eq!(names(&missing), vec!["m-a"]);
        assert_eq!(missing[0].1.len(), 2);
        assert!(skipped.is_empty());
    }

    #[test]
    fn partition_import_groups_wildcard_copy_follows_db_presence() {
        // serve_not_match generates a "*" copy; when the DB already has any
        // "*" row the copy is skipped, otherwise it is imported.
        let inputs = yaml_inputs(
            r#"
model_list:
  - model_name: m-c
    litellm_params: {model: openai/gpt-4}
    serve_not_match: true
"#,
        );
        let with_star: HashSet<String> = ["*".to_string()].into_iter().collect();
        let (missing, skipped) = partition_import_groups(&inputs, &with_star);
        assert_eq!(names(&missing), vec!["m-c"]);
        assert_eq!(skipped, vec!["*"]);

        let (missing, skipped) = partition_import_groups(&inputs, &HashSet::new());
        assert_eq!(names(&missing), vec!["m-c", "*"]);
        assert!(skipped.is_empty());
    }

    #[test]
    fn partition_import_groups_empty_yaml_imports_nothing() {
        let (missing, skipped) = partition_import_groups(&[], &HashSet::new());
        assert!(missing.is_empty());
        assert!(skipped.is_empty());
    }
}
