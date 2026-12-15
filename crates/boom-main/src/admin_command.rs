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
/// Ceiling on any single command's execution — the poison-command guard
/// (MQ dead-letter analogue). The lane is serialized, so ONE wedged command
/// would queue every later command behind it forever. Generous by design:
/// the per-statement/lock DB timeouts (state.rs pool guards) bound each
/// query; this catches non-DB wedges (fsync on a dead disk, network probes
/// gone rogue) and multi-query worst cases.
///
/// Cancellation safety (verified per write path): writes are DB-first +
/// memory-apply-after (CLAUDE.md §10) — a drop between the two is healed
/// by the revision watcher's own bump (≤5s self-reconcile); reload keeps
/// the old inner routing until the new one fully builds (§7); config file
/// writes go through temp+rename (atomic, `.bak` rolled first). On expiry
/// the future is dropped — its oneshot reply sender drops with it and the
/// dashboard handler surfaces "Admin command handler dropped reply" (500).
const COMMAND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

pub async fn admin_command_handler(
    mut rx: tokio::sync::mpsc::Receiver<AdminCommand>,
    state: AppState,
) {
    tracing::info!("Admin command handler started");
    while let Some(cmd) = rx.recv().await {
        if tokio::time::timeout(COMMAND_TIMEOUT, process_command(&state, cmd))
            .await
            .is_err()
        {
            tracing::error!(
                timeout_secs = COMMAND_TIMEOUT.as_secs(),
                "admin command timed out — command dropped (reply dropped with it, \
                 dashboard sees a 500); lane continues with the next command"
            );
        }
    }
    tracing::warn!("Admin command handler stopped (channel closed)");
}

async fn process_command(state: &AppState, cmd: AdminCommand) {
    match cmd {
        AdminCommand::CreateModel { req, reply } => {
            let result = handle_create_model(state, req).await;
            let _ = reply.send(result);
        }
        AdminCommand::UpdateModel { id, req, reply } => {
            let result = handle_update_model(state, id, req).await;
            let _ = reply.send(result);
        }
        AdminCommand::DeleteModel { id, reply } => {
            let result = handle_delete_model(state, id).await;
            let _ = reply.send(result);
        }
        AdminCommand::BatchCommitDeployments { req, reply } => {
            let result = handle_batch_commit_models(state, req).await;
            let _ = reply.send(result);
        }
        AdminCommand::SetModelRollbackTarget {
            model_name,
            targets,
            reply,
        } => {
            let result = handle_set_rollback_targets(state, &model_name, targets).await;
            let _ = reply.send(result);
        }
        AdminCommand::SetModelConfig { req, reply } => {
            let result = handle_set_model_config(state, req).await;
            let _ = reply.send(result);
        }
        AdminCommand::ImportModelsFromYaml { reply } => {
            let result = handle_import_models_from_yaml(state).await;
            let _ = reply.send(result);
        }
        AdminCommand::UpsertCostTemplate { req, reply } => {
            let result = handle_upsert_cost_template(state, req).await;
            let _ = reply.send(result);
        }
        AdminCommand::DeleteCostTemplate { name, reply } => {
            let result = handle_delete_cost_template(state, name).await;
            let _ = reply.send(result);
        }
        AdminCommand::ReloadConfig { reply } => match state.reload().await {
            Ok(summary) => {
                tracing::info!("Config hot-reloaded via dashboard: {}", summary);
                let _ = reply.send(Ok(summary));
            }
            Err(e) => {
                tracing::error!("Config hot-reload failed: {}", e);
                let _ = reply.send(Err(format!("Reload failed: {}", e)));
            }
        },
        AdminCommand::UpdateConfigSections { patches, reply } => {
            let result = state.update_config_sections(patches).await;
            let _ = reply.send(result);
        }
        AdminCommand::SetRouterPolicy { policy, reply } => {
            let result = async {
                policy.validate()?;
                let pool = state.db_pool.as_ref().ok_or_else(|| {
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
                let pool = state.db_pool.as_ref().ok_or_else(|| {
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
                boom_state::revision::bump_best_effort(pool, boom_state::CATEGORY_ROUTER_BEHAVIOR)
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
                Some(pool) => {
                    async {
                        let json = serde_json::to_value(&retention).map_err(|e| e.to_string())?;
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
                    .await
                }
                None => Err("no DB pool — retention is YAML-home in no-DB mode".to_string()),
            };
            let _ = reply.send(result);
        }
        AdminCommand::PingOtlpEndpoint {
            endpoint,
            headers,
            timeout_secs,
            reply,
        } => {
            // Single attempt — no retry. The dashboard polls every 5s and
            // would compound backoff if we retried internally.
            #[cfg(feature = "otlp")]
            {
                let probe_config = boom_core::OtlpConfig {
                    enabled: true,
                    endpoint,
                    timeout_secs,
                    headers,
                    max_queue_bytes: 0,
                    ..Default::default()
                };
                let result =
                    boom_otlp::ping_endpoint(&probe_config, boom_otlp::SignalPath::Logs).await;
                let _ = reply.send(result);
            }
            #[cfg(not(feature = "otlp"))]
            {
                let _ = (endpoint, headers, timeout_secs);
                let _ = reply.send(Err("OTLP support not compiled in this build".to_string()));
            }
        }
        AdminCommand::PingTraceOtlpEndpoint {
            endpoint,
            headers,
            timeout_secs,
            reply,
        } => {
            // Mirror of PingOtlpEndpoint but for the traces channel —
            // sends an empty ExportTraceServiceRequest to validate
            // collector connectivity before saving config. Single attempt,
            // no retry.
            #[cfg(feature = "otlp")]
            {
                let probe_config = boom_core::OtlpConfig {
                    enabled: true,
                    endpoint,
                    timeout_secs,
                    headers,
                    max_queue_bytes: 0,
                    ..Default::default()
                };
                let result =
                    boom_otlp::ping_endpoint(&probe_config, boom_otlp::SignalPath::Traces).await;
                let _ = reply.send(result);
            }
            #[cfg(not(feature = "otlp"))]
            {
                let _ = (endpoint, headers, timeout_secs);
                let _ = reply.send(Err("OTLP support not compiled in this build".to_string()));
            }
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

/// Parse the request's inflight_scope string into an optional enum.
/// `None` / empty string returns `Ok(None)` so updates preserve the stored DB
/// scope via `COALESCE` (legacy PUT clients omitting the field won't reset
/// `cluster` back to `per_node`), while inserts default to `per_node`.
/// Unknown non-empty values are rejected at the boundary.
fn parse_inflight_scope(s: &Option<String>) -> Result<Option<boom_core::InflightScope>, String> {
    match s.as_deref() {
        None | Some("") => Ok(None),
        Some(raw) => boom_core::InflightScope::parse_strict(raw)
            .map(Some)
            .ok_or_else(|| {
                format!(
                    "invalid inflight_scope '{}': expected per_node|cluster",
                    raw
                )
            }),
    }
}

async fn handle_create_model(
    state: &AppState,
    req: boom_dashboard::handlers_admin::CreateDeploymentRequest,
) -> Result<Value, String> {
    let request_defaults = req.request_defaults.clone().unwrap_or_default();
    boom_core::request_defaults::validate_for_model(&req.litellm_model, &request_defaults)?;
    let db_pool = state.db_pool.as_ref().ok_or("Database not available")?;
    let headers_json = serde_json::to_value(&req.headers).unwrap_or(json!({}));
    let inflight_scope = parse_inflight_scope(&req.inflight_scope)?;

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
        max_inflight_queue_len: req.max_inflight_queue_len,
        inflight_scope,
        max_context_len: req.max_context_len,
        max_context_tokens: req.max_context_tokens,
        client_type_header: req.client_type_header,
        serve_not_match: req.serve_not_match,
        model_info: req.model_info.clone(),
    };

    // RB-010 fix (2026-12-15) + review #6: the create form's
    // visibility/allowed_teams used to be dropped (serde: unknown
    // fields) — a model created as private was actually Normal. Persist
    // the model-level config row BEFORE the deployment INSERT: the config
    // path validates first (private requires a non-empty ACL), so an
    // invalid request fails before any row lands; if the deployment
    // INSERT then fails, roll the config row back (best-effort delete —
    // Normal/no-config models never wrote one, so the orphan window is
    // exactly this path).
    persist_create_model_config(state, db_pool, &req).await?;

    let id = match DeploymentStore::create_db(db_pool, &input).await {
        Ok(id) => id,
        Err(e) => {
            if let Err(rb_err) = rollback_create_model_config(db_pool, &req.model_name).await {
                tracing::warn!(
                    model = %req.model_name,
                    error = %rb_err,
                    "config-row rollback after failed deployment insert failed — manual cleanup needed"
                );
            }
            return Err(format!("DB insert failed: {}", e));
        }
    };

    // Reload the affected model + wildcard from DB into the live store so the
    // new deployment is routable immediately. YAML persistence (handled by
    // persist_config_in_place in the dispatcher) is best-effort and must not
    // block in-memory activation — a read-only YAML file must not cause
    // model_not_found for a deployment whose DB row already committed.
    reload_model_deployments(state, &req.model_name).await;

    Ok(json!({"ok": true, "id": id, "model_name": req.model_name}))
}

/// Persist the create-request's model-level config (visibility ACL) when
/// the request actually carries one. Absent / "normal" writes NOTHING —
/// the "no boom_model_config row = default Normal" contract for existing
/// models stays intact (creating a model without visibility prefs must
/// not mint config rows).
/// Best-effort rollback of the config row written by a create whose
/// deployment INSERT failed (review #6: no orphan config rows). Only
/// deletes when the create actually wrote one (non-normal visibility).
async fn rollback_create_model_config(
    pool: &boom_db::DbPool,
    model_name: &str,
) -> Result<(), String> {
    boom_routing::delete_model_config_db(pool, model_name)
        .await
        .map(|_| ())
        .map_err(|e| format!("DB delete failed: {e}"))
}

async fn persist_create_model_config(
    state: &AppState,
    pool: &boom_db::DbPool,
    req: &boom_dashboard::handlers_admin::CreateDeploymentRequest,
) -> Result<(), String> {
    let Some(visibility_raw) = req.visibility.as_deref() else {
        return Ok(());
    };
    if visibility_raw == "normal" {
        return Ok(());
    }
    let visibility = parse_model_visibility(&Some(visibility_raw.to_string()))?;
    let teams = match visibility {
        boom_config::ModelVisibility::Private => {
            let mut t: Vec<String> = req
                .allowed_teams
                .clone()
                .unwrap_or_default()
                .into_iter()
                .filter(|s| !s.trim().is_empty())
                .collect();
            if t.is_empty() {
                return Err(
                    "visibility 'private' requires at least one allowed team".into()
                );
            }
            t.sort();
            t.dedup();
            Some(t)
        }
        _ => None,
    };
    let input = boom_routing::ModelConfigInput {
        model_name: req.model_name.clone(),
        visibility: match visibility {
            boom_config::ModelVisibility::Normal => "normal",
            boom_config::ModelVisibility::Public => "public",
            boom_config::ModelVisibility::Private => "private",
        }
        .to_string(),
        allowed_teams: teams,
        quota_count_ratio: None,
        cost_template: None,
    };
    boom_routing::upsert_model_config_db(pool, &input)
        .await
        .map_err(|e| format!("DB write failed: {e}"))?;
    boom_state::revision::bump_best_effort(pool, boom_state::revision::CATEGORY_ROUTING).await;
    // Immediate local apply (same as handle_set_model_config): push the
    // derived visibility into the live store. reload_model_deployments
    // (called right after) also re-reads the row, but applying here keeps
    // the create path correct even when the reload is refused (exclusive
    // model edge).
    let row = boom_routing::get_model_config_db(pool, &req.model_name)
        .await
        .map_err(|e| format!("DB read failed: {e}"))?;
    boom_routing::apply_model_config(
        &state.deployment_store,
        &state.cost_template_store,
        &req.model_name,
        row.as_ref(),
    );
    tracing::info!(
        model = %req.model_name,
        visibility = %input.visibility,
        "model config persisted on create"
    );
    Ok(())
}

async fn handle_update_model(
    state: &AppState,
    id: Uuid,
    req: boom_dashboard::handlers_admin::CreateDeploymentRequest,
) -> Result<Value, String> {
    let db_pool = state.db_pool.as_ref().ok_or("Database not available")?;
    let headers_json = serde_json::to_value(&req.headers).unwrap_or(json!({}));
    let inflight_scope = parse_inflight_scope(&req.inflight_scope)?;

    let mut tx = db_pool
        .begin()
        .await
        .map_err(|e| format!("DB update failed: {e}"))?;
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
        max_inflight_queue_len: req.max_inflight_queue_len,
        inflight_scope,
        max_context_len: req.max_context_len,
        max_context_tokens: req.max_context_tokens,
        client_type_header: req.client_type_header,
        serve_not_match: req.serve_not_match,
        model_info: req.model_info.clone(),
    };

    let old_model_name = DeploymentStore::update_db(&mut tx, id, &input)
        .await
        .map_err(|e| format!("DB update failed: {e}"))?
        .ok_or("Model deployment not found")?;
    tx.commit()
        .await
        .map_err(|e| format!("DB update failed: {e}"))?;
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

// Controlled-deletion boundary: the dashboard `delete_model` route requires an
// authenticated `AdminSession` before dispatching `AdminCommand::DeleteModel`
// to this handler, the UI gates the action behind the `confirm.delete_model`
// prompt, and a successful delete is logged below ("Model deployment deleted").
async fn handle_delete_model(state: &AppState, id: Uuid) -> Result<Value, String> {
    let db_pool = state.db_pool.as_ref().ok_or("Database not available")?;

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
        state
            .deployment_store
            .remove_deployment_by_deployment_id(did);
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
        // Model-config cascade, same rationale: a dangling boom_model_config
        // row would silently re-privatize / re-price a same-named model
        // recreated later.
        if let Err(e) = boom_routing::delete_model_config_db(db_pool, &model_name).await {
            tracing::warn!(
                model = %model_name,
                "model config cascade delete failed (continuing): {}",
                e
            );
        }
    }

    tracing::info!(model = %model_name, "Model deployment deleted");
    Ok(json!({
        "ok": true,
        "model_name": model_name,
        "cleaned_rollback_refs": cleaned_rollback_refs,
    }))
}

/// Atomic batch commit for the model-manage editor. Three guarantees:
///
/// 1. **All-or-nothing** — every update/create/delete in the request lands
///    in ONE transaction. A deployment moved from model A to B can never
///    half-apply (removed from A, missing from B).
/// 2. **Optimistic lock, whole-batch reject** — before any write, every
///    touched row is locked (FOR UPDATE) and its `updated_at` compared
///    against the baseline the editor captured. Any stale row rejects the
///    entire batch with a structured CONFLICT payload; no partial writes.
/// 3. **Same activation path as single CRUD** — post-commit, the affected
///    model groups are reloaded from DB (per-group apply + one wildcard
///    rebuild), the routing revision is bumped once for peers, and groups
///    emptied by deletes get the rollback-target cascade.
async fn handle_batch_commit_models(
    state: &AppState,
    req: boom_dashboard::handlers_admin::BatchCommitRequest,
) -> Result<Value, String> {
    use std::collections::HashSet;

    let db_pool = state.db_pool.as_ref().ok_or("Database not available")?;

    // ── Phase 0: shape validation, zero DB access ──
    let mut touched: HashSet<Uuid> = HashSet::new();
    for u in &req.updates {
        if !touched.insert(u.id) {
            return Err(format!("deployment {} listed twice in updates", u.id));
        }
    }
    for d in &req.deletes {
        if !touched.insert(d.id) {
            return Err(format!(
                "deployment {} appears in both updates and deletes",
                d.id
            ));
        }
    }
    if req.updates.is_empty() && req.creates.is_empty() && req.deletes.is_empty() {
        return Ok(json!({
            "ok": true, "updated": 0, "created": 0, "deleted": 0,
            "affected_models": [], "cleaned_rollback_refs": [],
        }));
    }
    for u in &req.updates {
        if u.base_updated_at.is_none() {
            return Err(format!(
                "update for deployment {} is missing base_updated_at",
                u.id
            ));
        }
        if u.req.model_name.trim().is_empty() {
            return Err(format!(
                "update for deployment {}: model_name is empty",
                u.id
            ));
        }
        parse_inflight_scope(&u.req.inflight_scope)
            .map_err(|e| format!("deployment {} ({}): {}", u.id, u.req.model_name, e))?;
    }
    for d in &req.deletes {
        if d.base_updated_at.is_none() {
            return Err(format!(
                "delete for deployment {} is missing base_updated_at",
                d.id
            ));
        }
    }
    for c in &req.creates {
        if c.model_name.trim().is_empty() {
            return Err("create entry with empty model_name".into());
        }
        parse_inflight_scope(&c.inflight_scope)
            .map_err(|e| format!("create for {}: {}", c.model_name, e))?;
        let defaults = c.request_defaults.clone().unwrap_or_default();
        boom_core::request_defaults::validate_for_model(&c.litellm_model, &defaults)
            .map_err(|e| format!("create for {}: {}", c.model_name, e))?;
    }

    // ── Phase 1: one transaction — lock, verify baselines, write ──
    let mut tx = db_pool
        .begin()
        .await
        .map_err(|e| format!("DB transaction failed: {e}"))?;

    // Lock + verify every touched row BEFORE writing anything, so a stale
    // row fails the whole batch with zero writes issued.
    let mut stale: Vec<Value> = Vec::new();
    for u in &req.updates {
        let row = DeploymentStore::lock_row_for_batch(&mut tx, u.id)
            .await
            .map_err(|e| format!("DB lock failed for deployment {}: {e}", u.id))?;
        let (model_name, _deployment_id, server_ts) = match row {
            Some(t) => t,
            None => return Err(format!("deployment {} not found", u.id)),
        };
        if server_ts.as_deref() != u.base_updated_at.as_deref() {
            stale.push(json!({
                "id": u.id, "model_name": model_name,
                "server_updated_at": server_ts, "base_updated_at": u.base_updated_at,
            }));
        }
    }
    for d in &req.deletes {
        let row = DeploymentStore::lock_row_for_batch(&mut tx, d.id)
            .await
            .map_err(|e| format!("DB lock failed for deployment {}: {e}", d.id))?;
        let (model_name, _deployment_id, server_ts) = match row {
            Some(t) => t,
            None => return Err(format!("deployment {} not found", d.id)),
        };
        if server_ts.as_deref() != d.base_updated_at.as_deref() {
            stale.push(json!({
                "id": d.id, "model_name": model_name,
                "server_updated_at": server_ts, "base_updated_at": d.base_updated_at,
            }));
        }
    }
    if !stale.is_empty() {
        return Err(format!(
            "CONFLICT:{}",
            serde_json::to_string(&stale).unwrap_or_else(|_| "[]".into())
        ));
    }

    // Writes. Affected model groups are collected for the post-commit
    // activation; secrets normalized ("****"/empty → None) so the COALESCE
    // columns keep their stored values.
    let mut affected: Vec<String> = Vec::new();
    let push_affected = |name: &str, affected: &mut Vec<String>| {
        if !name.is_empty() && !affected.iter().any(|n| n == name) {
            affected.push(name.to_string());
        }
    };

    let mut updated_count = 0usize;
    for u in &req.updates {
        let inflight_scope = parse_inflight_scope(&u.req.inflight_scope)
            .map_err(|e| format!("deployment {} ({}): {}", u.id, u.req.model_name, e))?;
        let request_defaults = match u.req.request_defaults.clone() {
            Some(defaults) => Value::Object(defaults),
            None => {
                let stored = DeploymentStore::request_defaults_for_update(&mut tx, u.id)
                    .await
                    .map_err(|e| format!("Could not read stored request_defaults: {e}"))?
                    .ok_or("Model deployment not found")?;
                Value::Object(stored)
            }
        };
        boom_core::request_defaults::validate_for_model(
            &u.req.litellm_model,
            request_defaults
                .as_object()
                .ok_or("request_defaults must be an object")?,
        )
        .map_err(|e| format!("deployment {} ({}): {}", u.id, u.req.model_name, e))?;
        let headers_json = serde_json::to_value(&u.req.headers).unwrap_or(json!({}));
        let input = boom_routing::DeploymentInput {
            model_name: u.req.model_name.clone(),
            litellm_model: u.req.litellm_model.clone(),
            api_key: sanitize_secret(&u.req.api_key),
            api_key_env: u.req.api_key_env,
            api_base: u.req.api_base.clone(),
            api_version: u.req.api_version.clone(),
            aws_region_name: u.req.aws_region_name.clone(),
            aws_access_key_id: sanitize_secret(&u.req.aws_access_key_id),
            aws_secret_access_key: sanitize_secret(&u.req.aws_secret_access_key),
            rpm: u.req.rpm,
            tpm: u.req.tpm,
            timeout: u.req.timeout,
            headers: headers_json,
            request_defaults,
            temperature: u.req.temperature,
            max_tokens: u.req.max_tokens,
            enabled: u.req.enabled,
            deployment_id: u.req.deployment_id.clone(),
            max_inflight_queue_len: u.req.max_inflight_queue_len,
            inflight_scope,
            max_context_len: u.req.max_context_len,
            max_context_tokens: u.req.max_context_tokens,
            client_type_header: u.req.client_type_header,
            serve_not_match: u.req.serve_not_match,
            model_info: u.req.model_info.clone(),
        };
        let old_model_name = DeploymentStore::update_db(&mut tx, u.id, &input)
            .await
            .map_err(|e| format!("DB update failed for deployment {}: {e}", u.id))?
            .ok_or(format!("deployment {} not found", u.id))?;
        push_affected(&u.req.model_name, &mut affected);
        if old_model_name != u.req.model_name {
            push_affected(&old_model_name, &mut affected);
        }
        updated_count += 1;
    }

    let mut deleted_infos: Vec<(String, Option<String>)> = Vec::new();
    for d in &req.deletes {
        let info = DeploymentStore::delete_db_tx(&mut tx, d.id)
            .await
            .map_err(|e| format!("DB delete failed for deployment {}: {e}", d.id))?
            .ok_or(format!("deployment {} not found", d.id))?;
        push_affected(&info.0, &mut affected);
        deleted_infos.push(info);
    }

    let mut created_ids: Vec<Uuid> = Vec::new();
    for c in &req.creates {
        let inflight_scope = parse_inflight_scope(&c.inflight_scope).map_err(|e| e.to_string())?;
        let headers_json = serde_json::to_value(&c.headers).unwrap_or(json!({}));
        let input = boom_routing::DeploymentInput {
            model_name: c.model_name.clone(),
            litellm_model: c.litellm_model.clone(),
            api_key: sanitize_secret(&c.api_key),
            api_key_env: c.api_key_env,
            api_base: c.api_base.clone(),
            api_version: c.api_version.clone(),
            aws_region_name: c.aws_region_name.clone(),
            aws_access_key_id: sanitize_secret(&c.aws_access_key_id),
            aws_secret_access_key: sanitize_secret(&c.aws_secret_access_key),
            rpm: c.rpm,
            tpm: c.tpm,
            timeout: c.timeout,
            headers: headers_json,
            request_defaults: Value::Object(c.request_defaults.clone().unwrap_or_default()),
            temperature: c.temperature,
            max_tokens: c.max_tokens,
            enabled: c.enabled,
            deployment_id: c.deployment_id.clone(),
            max_inflight_queue_len: c.max_inflight_queue_len,
            inflight_scope,
            max_context_len: c.max_context_len,
            max_context_tokens: c.max_context_tokens,
            client_type_header: c.client_type_header,
            serve_not_match: c.serve_not_match,
            model_info: c.model_info.clone(),
        };
        let id = DeploymentStore::create_db_tx(&mut tx, &input)
            .await
            .map_err(|e| format!("DB insert failed for {}: {e}", c.model_name))?;
        push_affected(&c.model_name, &mut affected);
        created_ids.push(id);
    }

    tx.commit()
        .await
        .map_err(|e| format!("DB commit failed: {e}"))?;
    boom_state::revision::bump_best_effort(db_pool, boom_state::revision::CATEGORY_ROUTING).await;

    // ── Phase 2: activation (same primitives as single CRUD + reconciler) ──
    for name in &affected {
        crate::config_reconcile::apply_model_rows_from_db(
            db_pool,
            name,
            &state.deployment_store,
            &state.flow_controller,
            &state.cost_template_store,
        )
        .await;
    }
    crate::config_reconcile::reload_wildcard_deployments(db_pool, &state.deployment_store).await;

    // Deleted deployments: drop their rate series (ghost-chart prevention,
    // same as the single-delete path). Groups emptied by the batch get the
    // rollback-target cascade.
    let mut cleaned_rollback_refs: Vec<String> = Vec::new();
    for (model_name, deployment_id) in &deleted_infos {
        if let Some(did) = deployment_id.as_deref() {
            state.request_rate.remove(did);
        }
        let group_gone = !DeploymentStore::model_group_exists_db(db_pool, model_name)
            .await
            .unwrap_or(true);
        if group_gone {
            match state
                .deployment_store
                .cleanup_rollback_targets_db(db_pool, model_name)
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
                    cleaned_rollback_refs.extend(refs);
                }
                Err(e) => tracing::warn!(
                    model = %model_name,
                    "rollback target cascade cleanup failed (continuing): {}",
                    e
                ),
            }
            // Model-config cascade — same dangling-reference rationale as
            // the rollback cleanup above.
            if let Err(e) = boom_routing::delete_model_config_db(db_pool, model_name).await {
                tracing::warn!(
                    model = %model_name,
                    "model config cascade delete failed (continuing): {}",
                    e
                );
            }
        }
    }

    tracing::info!(
        updated = updated_count,
        created = created_ids.len(),
        deleted = deleted_infos.len(),
        models = affected.join(","),
        "Batch model deployment commit applied"
    );
    Ok(json!({
        "ok": true,
        "updated": updated_count,
        "created": created_ids.len(),
        "deleted": deleted_infos.len(),
        "affected_models": affected,
        "cleaned_rollback_refs": cleaned_rollback_refs,
    }))
}

/// list_models masks long-lived credentials as "****"; the batch editor
/// echoes them back unchanged. Normalize to None so the COALESCE columns
/// preserve the stored secret (and empty input also means "keep").
fn sanitize_secret(v: &Option<String>) -> Option<String> {
    match v {
        None => None,
        Some(s) if s.is_empty() || s == "****" => None,
        other => other.clone(),
    }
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
            return Err(format!(
                "rollback target '{t}' must differ from the model itself"
            ));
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

/// Set a model's LOGICAL-model config (visibility ACL / quota ratio / cost
/// template binding) in `boom_model_config` — full-replace semantics: the
/// request carries all four fields, absent/null clears. The model is an
/// independent entity (its config may exist before any deployment row), so
/// only the name shape is validated here. The write bumps CATEGORY_ROUTING
/// (peers reconcile within 5s); the local store applies immediately.
async fn handle_set_model_config(
    state: &AppState,
    req: boom_dashboard::handlers_admin::ModelConfigRequest,
) -> Result<Value, String> {
    let pool = state.db_pool.as_ref().ok_or("Database not available")?;
    let visibility = parse_model_visibility(&Some(req.visibility.clone()))?;
    if req.model_name.trim().is_empty() || req.model_name == "*" {
        return Err("model_name must be a real model name (not \"*\")".into());
    }
    if let Some(r) = req.quota_count_ratio {
        if r < 0 {
            return Err("quota_count_ratio must be >= 0".into());
        }
    }
    if let Some(ref tn) = req.cost_template {
        if !tn.is_empty() && state.cost_template_store.lookup(tn).is_none() {
            return Err(format!("cost template '{}' not found", tn));
        }
    }
    // ACL persisted only when private is actually in force; an empty private
    // ACL hides the model from everyone — reject instead of storing a trap.
    let teams = match visibility {
        boom_config::ModelVisibility::Private => {
            let mut t: Vec<String> = req
                .allowed_teams
                .clone()
                .unwrap_or_default()
                .into_iter()
                .filter(|s| !s.trim().is_empty())
                .collect();
            if t.is_empty() {
                return Err("visibility 'private' requires at least one allowed team".into());
            }
            t.sort();
            t.dedup();
            Some(t)
        }
        _ => None,
    };

    let input = boom_routing::ModelConfigInput {
        model_name: req.model_name.clone(),
        visibility: match visibility {
            boom_config::ModelVisibility::Normal => "normal",
            boom_config::ModelVisibility::Public => "public",
            boom_config::ModelVisibility::Private => "private",
        }
        .to_string(),
        allowed_teams: teams,
        quota_count_ratio: req.quota_count_ratio,
        cost_template: req
            .cost_template
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string),
    };
    boom_routing::upsert_model_config_db(pool, &input)
        .await
        .map_err(|e| format!("DB write failed: {e}"))?;
    boom_state::revision::bump_best_effort(pool, boom_state::revision::CATEGORY_ROUTING).await;

    // Immediate local apply: read back the row and push the derived state
    // (visibility / quota ratio / cost rate) into the live store.
    let row = boom_routing::get_model_config_db(pool, &req.model_name)
        .await
        .map_err(|e| format!("DB read failed: {e}"))?;
    boom_routing::apply_model_config(
        &state.deployment_store,
        &state.cost_template_store,
        &req.model_name,
        row.as_ref(),
    );

    tracing::info!(
        model = %req.model_name,
        visibility = %input.visibility,
        quota_count_ratio = ?input.quota_count_ratio,
        cost_template = ?input.cost_template,
        "model config set"
    );
    Ok(json!({"ok": true, "model_name": req.model_name}))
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
        groups
            .entry(input.model_name.clone())
            .or_default()
            .push(input);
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

    // Model-level config travels with the import: without this, a model
    // imported after the one-time materialization would lose its YAML
    // visibility/quota/cost semantics (deployment rows no longer carry them).
    let config_inputs: std::collections::HashMap<String, boom_routing::ModelConfigInput> = {
        let inner = state.inner.load();
        crate::config_reconcile::model_config_inputs_from_config(&inner.config)
            .into_iter()
            .map(|i| (i.model_name.clone(), i))
            .collect()
    };

    let mut imported: Vec<String> = Vec::new();
    let mut failed: Vec<Value> = Vec::new();
    for (name, entries) in &missing {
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
            if let Some(cfg) = config_inputs.get(name) {
                if let Err(e) = boom_routing::upsert_model_config_db(db_pool, cfg).await {
                    tracing::warn!(
                        model = %name,
                        "model config import failed (continuing): {}",
                        e
                    );
                }
            }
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
        tracing::info!(
            count = imported.len(),
            "Imported model deployments from YAML"
        );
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
        tracing::error!(
            model = model_name,
            "reload_model_deployments: no DB pool available"
        );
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
// Cost template CRUD (DB-authoritative, M4)
// ═══════════════════════════════════════════════════════════

async fn handle_upsert_cost_template(
    state: &AppState,
    req: boom_dashboard::handlers_admin::UpsertCostTemplateRequest,
) -> Result<Value, String> {
    let db_pool = state.db_pool.as_ref().ok_or("Database not available")?;

    if req.name.trim().is_empty() {
        return Err("cost template name must not be empty".to_string());
    }
    for (field, value) in [
        (
            "input_cost_per_million_tokens",
            req.input_cost_per_million_tokens,
        ),
        (
            "cached_input_cost_per_million_tokens",
            req.cached_input_cost_per_million_tokens,
        ),
        (
            "output_cost_per_million_tokens",
            req.output_cost_per_million_tokens,
        ),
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
    let affected = boom_routing::model_configs_using_cost_template(db_pool, &req.name)
        .await
        .unwrap_or_default();
    for model in &affected {
        reload_model_deployments(state, model).await;
    }

    tracing::info!(template = %req.name, models = affected.len(), "Cost template saved");
    Ok(json!({"ok": true, "affected_models": affected}))
}

async fn handle_delete_cost_template(state: &AppState, name: String) -> Result<Value, String> {
    let db_pool = state.db_pool.as_ref().ok_or("Database not available")?;

    // Models keep their boom_model_config.cost_template reference; the
    // lookup just stops resolving (rate clears). Re-rate them so the store
    // drops the stale rate instead of billing at the old price.
    let affected = boom_routing::model_configs_using_cost_template(db_pool, &name)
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

    #[test]
    fn parse_inflight_scope_preserves_missing_and_validates_known() {
        assert_eq!(parse_inflight_scope(&None), Ok(None));
        assert_eq!(parse_inflight_scope(&Some(String::new())), Ok(None));
        assert_eq!(
            parse_inflight_scope(&Some("per_node".to_string())),
            Ok(Some(boom_core::InflightScope::PerNode))
        );
        assert_eq!(
            parse_inflight_scope(&Some("cluster".to_string())),
            Ok(Some(boom_core::InflightScope::Cluster))
        );
        assert!(parse_inflight_scope(&Some("bogus".to_string())).is_err());
    }
}
