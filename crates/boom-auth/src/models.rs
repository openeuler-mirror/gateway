use chrono::NaiveDateTime;
use serde::Deserialize;
use boom_db::FromRow;

/// Maps to `boom_verification_token` table (formerly litellm's `LiteLLM_VerificationToken`).
/// Only includes fields needed for key authentication.
#[derive(Debug, Clone, FromRow, Deserialize)]
pub struct VerificationToken {
    /// SHA-256 hash of the API key (primary key).
    pub token: String,
    pub key_name: Option<String>,
    pub key_alias: Option<String>,
    /// Optional prefix shown to user (e.g. "prod" in sk-prod-<secret>).
    /// NULL for legacy/unprefixed keys.
    #[sqlx(default)]
    pub key_prefix: Option<String>,
    /// Optional user-supplied classification tag. Free text, ≤64 chars.
    /// Not part of the raw key. Forward-compatible: NULL on old rows.
    #[sqlx(default)]
    pub tag: Option<String>,
    /// Total spend on this key.
    pub spend: f64,
    /// Expiration time (null = never expires).
    pub expires: Option<NaiveDateTime>,
    /// Allowed models. May contain model names or model group names (e.g. "all-team-models").
    pub models: boom_db::StrVec,
    pub aliases: Option<serde_json::Value>,
    pub config: Option<serde_json::Value>,
    pub user_id: Option<String>,
    pub team_id: Option<String>,
    pub max_parallel_requests: Option<i32>,
    pub metadata: Option<serde_json::Value>,
    /// Whether the key is blocked.
    pub blocked: Option<bool>,
    pub tpm_limit: Option<i64>,
    pub rpm_limit: Option<i64>,
    pub max_budget: Option<f64>,
    /// Budget period duration string (e.g. "1d", "7d", "30d").
    pub budget_duration: Option<String>,
    pub budget_reset_at: Option<NaiveDateTime>,
    pub allowed_cache_controls: Option<boom_db::StrVec>,
    pub allowed_routes: Option<boom_db::StrVec>,
    pub model_spend: Option<serde_json::Value>,
    pub model_max_budget: Option<serde_json::Value>,
    pub budget_id: Option<String>,
    pub organization_id: Option<String>,
    pub created_at: Option<NaiveDateTime>,
    pub created_by: Option<String>,
    pub updated_at: Option<NaiveDateTime>,
}

/// Maps to `boom_team_table` (formerly litellm's `LiteLLM_TeamTable`) — only the fields we need.
#[derive(Debug, Clone, FromRow)]
pub struct TeamRow {
    pub models: boom_db::StrVec,
    pub team_alias: Option<String>,
}
