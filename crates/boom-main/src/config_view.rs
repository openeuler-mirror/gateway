use async_trait::async_trait;
use boom_core::ConfigViewApi;
use serde_json::{json, Value};

use crate::state::AppState;

/// `ConfigViewApi` producer: renders the live config for the dashboard
/// WITHOUT going through the AdminCommand channel. The channel serializes
/// commands one at a time, so putting these reads there let any stuck write
/// wedge every config-page load and status poll (the "config page loading
/// forever" incident class). Reads have no ordering requirement against
/// writes — the write commands only reply after DB commit + memory apply,
/// so a page read that follows a save response already sees the new state.
pub struct ConfigView {
    state: AppState,
}

impl ConfigView {
    pub fn new(state: AppState) -> Self {
        Self { state }
    }
}

#[async_trait]
impl ConfigViewApi for ConfigView {
    async fn config_json(&self) -> Result<Value, String> {
        // Serialize + drop the inner guard BEFORE the DB await —
        // holding an ArcSwap guard across .await pins the old config
        // Arc for the whole query.
        let mut json = {
            let inner = self.state.inner.load();
            serde_json::to_value(&inner.config).map_err(|e| format!("Serialize config: {}", e))
        };
        if let Ok(ref mut v) = json {
            // DB mode: overlay the DB-owned runtime sections (models,
            // aliases, plans, blocklist switch+rules) on top of the
            // process-level config. The YAML runtime sections are
            // inert — showing them would be showing stale state.
            if let Some(ref pool) = self.state.db_pool {
                match crate::state::build_config_snapshot_value(pool).await {
                    Ok(snapshot) => {
                        overlay_db_owned_sections(v, &snapshot);
                    }
                    Err(e) => {
                        tracing::warn!(
                            "config_json DB snapshot overlay failed: {} \
                             (falling back to process config only)",
                            e
                        );
                    }
                }
            }
            boom_config::mask_secrets_in_place(v);
        }
        json
    }

    fn master_key(&self) -> Option<String> {
        // Read from the ArcSwap-backed live config on every call so a
        // hot-reload master_key rotation is visible to the dashboard without
        // rebuilding DashboardState.
        self.state
            .inner
            .load()
            .config
            .general_settings
            .master_key
            .clone()
    }

    fn config_schema_json(&self) -> Value {
        json!({
            "model_deployments": boom_config::manifest::model_deployment_fields(),
            "model_config": boom_config::manifest::model_config_fields(),
            "general_settings": boom_config::manifest::general_settings_fields(),
            "router_settings": boom_config::manifest::router_settings_fields(),
            "process_sections": boom_config::manifest::process_section_fields(),
            "cost_templates": boom_config::manifest::cost_template_fields(),
            "aliases": boom_config::manifest::alias_fields(),
            "rate_limit_plans": boom_config::manifest::rate_limit_plan_fields(),
            "block_rules": boom_config::manifest::block_rule_fields(),
            "blocklist_switches": boom_config::manifest::blocklist_switch_fields(),
            "plan_pointers": boom_config::manifest::plan_pointer_fields(),
        })
    }
}

/// Overlay the DB-owned runtime sections from a `build_config_snapshot_value`
/// snapshot onto the serialized live config (config_json path). The snapshot
/// keys replace their YAML counterparts wholesale — the DB is the authority;
/// process-level sections (server, router policy, prompt log, ...) are kept
/// from the live config.
fn overlay_db_owned_sections(config: &mut Value, snapshot: &Value) {
    let Some(cfg_obj) = config.as_object_mut() else {
        return;
    };
    let Some(snap_obj) = snapshot.as_object() else {
        return;
    };

    for key in [
        "model_list",
        "plan_settings",
        "client_blocklist",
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
