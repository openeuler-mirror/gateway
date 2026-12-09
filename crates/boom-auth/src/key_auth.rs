use crate::models::{TeamRow, VerificationToken};
use async_trait::async_trait;
use boom_core::provider::{Authenticator, KeyAliasLookup};
use boom_core::types::AuthIdentity;
use boom_core::GatewayError;
use boom_db::DbPool;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::time::Duration;

/// Cache entry: the token row plus its resolved team info, so a cache hit
/// serves the whole authentication without touching the DB. Team data is
/// cached per-key (not per-team) so `invalidate_key` evicts it together with
/// the token on any key/team edit, with no separate invalidation path.
#[derive(Clone)]
struct CachedToken {
    token: VerificationToken,
    /// Team's model list, with litellm special names already collapsed.
    team_models: Vec<String>,
    team_alias: Option<String>,
}

/// Database-backed authenticator compatible with litellm's schema.
///
/// Flow:
/// 1. Extract raw API key from request
/// 2. SHA-256 hash it (for sk- prefixed keys)
/// 3. Check in-memory cache first (moka) — hit returns token + team info
/// 4. Fall back to PostgreSQL queries on `boom_verification_token` +
///    `boom_team_table`, then cache the combined result
/// 5. Validate: not blocked, not expired, budget OK
pub struct DbAuthenticator {
    db: Option<DbPool>,
    /// Master key for admin access (plain text, compared with constant-time comparison).
    master_key: Option<String>,
    /// Cache: hashed_token → CachedToken (token row + resolved team).
    cache: moka::future::Cache<String, CachedToken>,
}

impl DbAuthenticator {
    pub fn new(db: Option<DbPool>, master_key: Option<String>) -> Self {
        Self {
            db,
            master_key,
            cache: moka::future::Cache::builder()
                .max_capacity(10_000)
                // TTL (not TTI!) bounds staleness: entries expire 60s after
                // write regardless of access frequency. TTI never evicted
                // busy keys, so dashboard edits (team change, block, delete)
                // stayed invisible for as long as the key kept receiving
                // traffic. In-process edits additionally invalidate entries
                // immediately via `invalidate_key`; this TTL is the fallback
                // for other instances in a multi-instance deployment.
                .time_to_live(Duration::from_secs(60))
                .build(),
        }
    }

    /// SHA-256 hash a raw API key, matching litellm's hash_token function.
    pub fn hash_token(token: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(token.as_bytes());
        hex::encode(hasher.finalize())
    }

    /// Check if a raw key matches the master key using constant-time comparison.
    fn is_master_key(&self, raw_key: &str) -> bool {
        match &self.master_key {
            Some(master) => {
                // Constant-time comparison to prevent timing attacks.
                let equal = raw_key.len() == master.len()
                    && raw_key
                        .as_bytes()
                        .iter()
                        .zip(master.as_bytes().iter())
                        .fold(0, |acc, (a, b)| acc | (a ^ b))
                        == 0;
                equal
            }
            None => false,
        }
    }

    /// Look up a token by its hash, checking cache first then DB.
    /// On a DB miss-path the team row is resolved too, so the cached entry
    /// serves subsequent requests without any DB round-trip.
    async fn lookup_token(&self, hashed: &str) -> Result<Option<CachedToken>, GatewayError> {
        // 1. Check cache
        if let Some(cached) = self.cache.get(hashed).await {
            tracing::debug!("Token cache hit: {}", &hashed[..8]);
            return Ok(Some(cached));
        }

        // 2. No database configured — can only use master key.
        let db = match &self.db {
            Some(pool) => pool,
            None => return Ok(None),
        };

        // 3. Query database
        tracing::debug!("Token cache miss, querying DB: {}", &hashed[..8]);
        let result = sqlx::query_as::<_, VerificationToken>(
            r#"SELECT token, key_name, key_alias, key_prefix, tag, spend, expires, models,
                      aliases, config, user_id, team_id,
                      max_parallel_requests, metadata, blocked,
                      tpm_limit, rpm_limit, max_budget, budget_duration,
                      budget_reset_at, allowed_cache_controls, allowed_routes,
                      model_spend, model_max_budget, budget_id, organization_id,
                      created_at, created_by, updated_at
               FROM "boom_verification_token"
               WHERE token = $1"#,
        )
        .bind(hashed)
        .fetch_optional(db)
        .await
        .map_err(|e| {
            tracing::error!("DB query failed for token lookup: {}", e);
            GatewayError::InternalError(format!("Database error: {}", e))
        })?;

        // 4. Resolve the team (models + alias) and cache the combined entry.
        match result {
            Some(token) => {
                let (team_models, team_alias) = match &token.team_id {
                    Some(team_id) => self.lookup_team(db, team_id).await.unwrap_or_else(|e| {
                        tracing::warn!("Failed to resolve team: {}", e);
                        (vec![], None)
                    }),
                    None => (vec![], None),
                };
                let cached = CachedToken {
                    team_models: Self::resolve_team_models(team_models),
                    team_alias,
                    token,
                };
                self.cache.insert(hashed.to_string(), cached.clone()).await;
                Ok(Some(cached))
            }
            None => Ok(None),
        }
    }

    /// Convert a DB token row into an AuthIdentity.
    fn token_to_identity(&self, token: VerificationToken) -> AuthIdentity {
        AuthIdentity {
            key_hash: token.token.clone(),
            key_name: token.key_name.clone(),
            key_alias: token.key_alias,
            user_id: token.user_id,
            team_id: token.team_id,
            team_alias: None, // resolved later in authenticate()
            models: token.models,
            team_models: vec![], // resolved later in authenticate()
            // Legacy rows may hold negative values from before write-time
            // validation existed; treat them as "no limit" instead of casting
            // to a huge u64 (which silently disabled the limit).
            rpm_limit: token.rpm_limit.filter(|v| *v >= 0).map(|v| v as u64),
            tpm_limit: token.tpm_limit.filter(|v| *v >= 0).map(|v| v as u64),
            // 0 / negative mean "unlimited" for the key-level in-flight cap.
            max_parallel_requests: token
                .max_parallel_requests
                .and_then(|v| u32::try_from(v).ok())
                .filter(|v| *v > 0),
            max_budget: token.max_budget.filter(|b| b.is_finite() && *b >= 0.0),
            budget_period_secs: token
                .budget_duration
                .as_deref()
                .and_then(boom_core::types::parse_budget_duration_secs),
            spend: token.spend,
            blocked: token.blocked.unwrap_or(false),
            expires_at: token.expires,
            metadata: token.metadata.unwrap_or(serde_json::Value::Null),
        }
    }

    /// Resolve litellm special model names in `team.models`.
    ///
    /// litellm stores special identifiers in `team.models`:
    /// - `"all-team-models"` → all of this team's keys have full access
    /// - `"all-proxy-models"` → all models on this proxy
    ///
    /// Both collapse to an empty Vec here, so the downstream `is_empty()`
    /// check in routes treats the key/team as unrestricted. Without this
    /// second-pass resolution, a key with `models=["all-team-models"]`
    /// whose team *also* has `models=["all-team-models"]` would end up
    /// with `identity.models=["all-team-models"]` (literal string), and
    /// `check_model_access` would reject every real model.
    fn resolve_team_models(team_models: Vec<String>) -> Vec<String> {
        if team_models
            .iter()
            .any(|m| m == "all-team-models" || m == "all-proxy-models")
        {
            vec![]
        } else {
            team_models
        }
    }

    /// Query team's allowed models and alias from boom_team_table.
    /// Called only on token-cache misses (results live in the CachedToken).
    async fn lookup_team(
        &self,
        db: &DbPool,
        team_id: &str,
    ) -> Result<(Vec<String>, Option<String>), GatewayError> {
        let result = sqlx::query_as::<_, TeamRow>(
            r#"SELECT models, team_alias FROM "boom_team_table" WHERE team_id = $1"#,
        )
        .bind(team_id)
        .fetch_optional(db)
        .await
        .map_err(|e| {
            tracing::warn!("Failed to query team for team {}: {}", team_id, e);
            GatewayError::InternalError(format!("Database error: {}", e))
        })?;

        Ok(match result {
            Some(r) => (r.models, r.team_alias),
            None => (vec![], None),
        })
    }
}

#[async_trait]
impl Authenticator for DbAuthenticator {
    async fn authenticate(&self, raw_key: &str) -> Result<AuthIdentity, GatewayError> {
        // 1. Check master key
        if self.is_master_key(raw_key) {
            tracing::debug!("Master key authenticated");
            return Ok(AuthIdentity {
                key_hash: "master".to_string(),
                key_name: Some("master".to_string()),
                key_alias: Some("master".to_string()),
                user_id: None,
                team_id: None,
                team_alias: None,
                models: vec![], // master can access all models
                team_models: vec![],
                rpm_limit: None,
                tpm_limit: None,
                max_parallel_requests: None,
                max_budget: None,
                budget_period_secs: None,
                spend: 0.0,
                blocked: false,
                expires_at: None,
                metadata: serde_json::Value::Null,
            });
        }

        // 2. Hash the entire raw key. Prefix (if any) participates in the hash,
        //    so any tampering with the prefix portion changes the digest and the
        //    DB lookup naturally fails — no separate prefix-string check needed.
        //    This matches litellm's `hash_token` byte-for-byte, so legacy rows
        //    (including litellm-generated keys with embedded `-`) keep working.
        let hashed = Self::hash_token(raw_key);

        // 3. Look up in cache / DB (cache entry carries the resolved team too)
        let cached = self
            .lookup_token(&hashed)
            .await?
            .ok_or_else(|| GatewayError::AuthError("Invalid API key".to_string()))?;

        // 4. Validate the token
        let mut identity = self.token_to_identity(cached.token);

        // 5. Team info comes from the cache entry — no DB round-trip here.
        identity.team_models = cached.team_models;
        identity.team_alias = cached.team_alias;

        // Resolve special model names: replace key.models with the expanded list.
        if identity.models.contains(&"all-team-models".to_string()) {
            tracing::debug!(
                "Key {:?}: resolving 'all-team-models' → {:?}",
                identity.key_name,
                identity.team_models
            );
            identity.models = identity.team_models.clone();
        }
        if identity.models.contains(&"all-proxy-models".to_string()) {
            tracing::debug!(
                "Key {:?}: resolving 'all-proxy-models' → all models allowed",
                identity.key_name
            );
            identity.models = vec![];
        }

        // Fallback: if key.models is empty but team has models, use team's list.
        // Matches litellm: key.models > team_models > proxy_model_list
        if identity.models.is_empty() && !identity.team_models.is_empty() {
            tracing::info!(
                "Key {:?}: key.models empty, falling back to team_models → {:?}",
                identity.key_name,
                identity.team_models
            );
            identity.models = identity.team_models.clone();
        }

        if identity.blocked {
            return Err(GatewayError::KeyBlocked);
        }

        if identity.is_expired() {
            return Err(GatewayError::KeyExpired);
        }

        if identity.is_budget_exceeded() {
            return Err(GatewayError::BudgetExceeded);
        }

        tracing::debug!(
            "Key authenticated: {:?}, team={:?}",
            identity.key_name,
            identity.team_id
        );

        Ok(identity)
    }

    fn check_model_access(&self, identity: &AuthIdentity, model: &str) -> Result<(), GatewayError> {
        tracing::debug!(
            "check_model_access: key={:?}, requested={}, key_models={:?}, team_models={:?}",
            identity.key_name,
            model,
            identity.models,
            identity.team_models
        );
        if identity.can_call_model(model) {
            Ok(())
        } else {
            tracing::debug!(
                "Model not allowed: key={:?}, requested={}, key_models={:?}, team_models={:?}",
                identity.key_name,
                model,
                identity.models,
                identity.team_models
            );
            Err(GatewayError::ModelNotAllowed(model.to_string()))
        }
    }

    async fn invalidate_key(&self, key_hash: &str) {
        self.cache.invalidate(key_hash).await;
        tracing::debug!("Invalidated auth cache for token {}", &key_hash[..8]);
    }

    async fn invalidate_all(&self) {
        self.cache.invalidate_all();
        tracing::debug!("Invalidated entire auth cache");
    }
}

#[async_trait]
impl KeyAliasLookup for DbAuthenticator {
    async fn lookup_key_aliases(&self, key_hashes: &[&str]) -> HashMap<String, Option<String>> {
        let db = match &self.db {
            Some(pool) => pool,
            None => return HashMap::new(),
        };
        if key_hashes.is_empty() {
            return HashMap::new();
        }
        // Note: the `token` column in boom_verification_token stores the SHA-256 hash
        // of the API key (not the raw key), which matches the key_hashes parameter.
        match sqlx::query_as::<_, (String, Option<String>)>(
            r#"SELECT token, key_alias FROM "boom_verification_token" WHERE token = ANY($1)"#,
        )
        .bind(key_hashes)
        .fetch_all(db)
        .await
        {
            Ok(rows) => rows.into_iter().collect(),
            Err(e) => {
                tracing::error!("Failed to lookup key aliases: {}", e);
                HashMap::new()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The hash input is always the entire raw key, byte-for-byte. This is the
    /// litellm-compatible contract — if it ever breaks, every existing DB row
    /// (boom-issued keys, litellm-issued keys, anything with embedded `-`)
    /// stops matching.
    #[test]
    fn hash_covers_entire_raw_key() {
        let raw = "sk-deadbeefdeadbeefdeadbeefdeadbeef";
        let digest = DbAuthenticator::hash_token(raw);
        let mut h = Sha256::new();
        h.update(raw.as_bytes());
        let expected = hex::encode(h.finalize());
        assert_eq!(digest, expected);
    }

    /// The prefix portion participates in the hash — that's what makes prefix
    /// tamper detection implicit. Flip one character of the prefix and the
    /// digest must change.
    #[test]
    fn prefix_participates_in_hash() {
        let a = "sk-prod-deadbeefdeadbeefdeadbeefdeadbeef";
        let b = "sk-test-deadbeefdeadbeefdeadbeefdeadbeef";
        assert_ne!(
            DbAuthenticator::hash_token(a),
            DbAuthenticator::hash_token(b)
        );
    }

    /// A litellm-issued key with an embedded `-` (e.g. token_urlsafe output)
    /// must hash identically to litellm's own hash_token. This is the
    /// regression that motivated switching away from raw_key shape parsing.
    #[test]
    fn litellm_style_key_with_dash_hashes_as_whole_string() {
        let raw = "sk-a-beEoPxxx";
        let digest = DbAuthenticator::hash_token(raw);
        let mut h = Sha256::new();
        h.update(raw.as_bytes());
        let expected = hex::encode(h.finalize());
        assert_eq!(digest, expected);
    }

    /// Regression: a team whose `models` column itself contains the special
    /// name `"all-team-models"` (litellm semantic = full access) must be
    /// collapsed to an empty Vec before being assigned to
    /// `identity.team_models`. Otherwise the parent key's `all-team-models`
    /// resolution copies the literal string forward and `check_model_access`
    /// rejects every real model.
    #[test]
    fn resolve_team_models_collapses_all_team_models() {
        assert_eq!(
            DbAuthenticator::resolve_team_models(vec!["all-team-models".to_string()]),
            Vec::<String>::new()
        );
        assert_eq!(
            DbAuthenticator::resolve_team_models(vec!["all-proxy-models".to_string()]),
            Vec::<String>::new()
        );
        // Mixed: one special name ⇒ collapse the whole list.
        assert_eq!(
            DbAuthenticator::resolve_team_models(vec![
                "all-team-models".to_string(),
                "gpt-4".to_string(),
            ]),
            Vec::<String>::new()
        );
    }

    /// Real model names pass through unchanged.
    #[test]
    fn resolve_team_models_passes_through_real_models() {
        let input = vec!["gpt-4".to_string(), "claude-3".to_string()];
        assert_eq!(DbAuthenticator::resolve_team_models(input.clone()), input);
        assert_eq!(
            DbAuthenticator::resolve_team_models(vec![]),
            Vec::<String>::new()
        );
    }

    fn sample_cached(token: &str, team_id: Option<&str>) -> CachedToken {
        CachedToken {
            token: serde_json::from_value(serde_json::json!({
                "token": token, "key_name": null, "key_alias": null, "key_prefix": null,
                "tag": null, "spend": 0.0, "expires": null, "models": [], "aliases": null,
                "config": null, "user_id": null, "team_id": team_id,
                "max_parallel_requests": null, "metadata": null, "blocked": false,
                "tpm_limit": null, "rpm_limit": null, "max_budget": null,
                "budget_duration": null, "budget_reset_at": null,
                "allowed_cache_controls": null, "allowed_routes": null,
                "model_spend": null, "model_max_budget": null, "budget_id": null,
                "organization_id": null, "created_at": null, "created_by": null,
                "updated_at": null
            }))
            .unwrap(),
            team_models: vec![],
            team_alias: None,
        }
    }

    /// The cached entry (token + resolved team) must be evictable by key
    /// hash — this is the hook the dashboard's update/block/unblock/delete
    /// handlers exercise via AdminCommand::InvalidateAuthCache so edits take
    /// effect on the next request instead of waiting out the TTL.
    #[tokio::test]
    async fn invalidate_key_evicts_single_cached_entry() {
        let auth = DbAuthenticator::new(None, None);
        auth.cache
            .insert(
                "hash-a".to_string(),
                sample_cached("hash-a", Some("team-old")),
            )
            .await;
        auth.cache
            .insert(
                "hash-b".to_string(),
                sample_cached("hash-b", Some("team-x")),
            )
            .await;
        assert!(auth.cache.get("hash-a").await.is_some());

        auth.invalidate_key("hash-a").await;

        assert!(
            auth.cache.get("hash-a").await.is_none(),
            "invalidated entry must be gone"
        );
        assert!(
            auth.cache.get("hash-b").await.is_some(),
            "other entries must survive"
        );
    }

    #[tokio::test]
    async fn invalidate_all_clears_cache() {
        let auth = DbAuthenticator::new(None, None);
        auth.cache
            .insert("hash-a".to_string(), sample_cached("hash-a", Some("t1")))
            .await;
        auth.cache
            .insert("hash-b".to_string(), sample_cached("hash-b", Some("t2")))
            .await;

        auth.invalidate_all().await;

        assert!(auth.cache.get("hash-a").await.is_none());
        assert!(auth.cache.get("hash-b").await.is_none());
    }
}
