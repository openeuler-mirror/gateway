//! Cluster scheduling policy group (`boom_router_policy`, single row).
//!
//! CLAUDE.md §7 three-domain split: these six fields are cluster-visible
//! scheduling behavior — mixed values across instances dilute KVC hit rates
//! and make enforcement depend on which instance a request lands on — so
//! the DB row is authoritative and edits broadcast via
//! `boom_state::CATEGORY_ROUTER_POLICY`. `kvc_max_blocks` (the KVC trie's
//! LRU eviction watermark) belongs here too: it gates eviction behavior,
//! not real memory (a trie block is a hash + counter, ~bytes), so the old
//! "memory budget, per-instance heterogeneous" argument for keeping it in
//! YAML was retired — instances disagreeing on it just drift KVC hit
//! behavior.
//!
//! No in-memory mirror on purpose: the effective values live in the
//! caller's `RouterSettings` (boom-main overlays the adopted row onto the
//! config before building the scheduling policy, and swaps it into the
//! live inner config) — a second copy here would be a drift risk, not a
//! convenience.

use boom_db::{q, qa, DbError, DbPool};
use serde::{Deserialize, Serialize};

/// The DB-authoritative scheduling policy group. Field names mirror the
/// YAML `router_settings` counterparts (`kvc_router_ttl_secs` /
/// `kvc_max_blocks` ← `kvc_aware.router_ttl_secs` / `kvc_aware.max_blocks`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RouterPolicy {
    #[serde(default = "default_schedule_policy")]
    pub schedule_policy: String,
    #[serde(default)]
    pub key_affinity_context_threshold: u64,
    /// `None` (or 0) = key→deployment bindings never expire.
    #[serde(default)]
    pub key_affinity_ttl_secs: Option<u64>,
    #[serde(default = "default_rebalance_threshold")]
    pub rebalance_threshold: u8,
    /// 0 disables the TTL prune (LRU-only). Mirrors
    /// `kvc_aware.router_ttl_secs` YAML validation: finite and >= 0.
    #[serde(default = "default_router_ttl_secs")]
    pub kvc_router_ttl_secs: f64,
    /// KVC trie LRU capacity. Mirrors `kvc_aware.max_blocks` YAML
    /// validation: must be > 0.
    #[serde(default = "default_kvc_max_blocks")]
    pub kvc_max_blocks: usize,
    /// Maximum under-capacity cache-loss penalty in percentage points.
    /// Mirrors `kvc_aware.idle_cache_penalty_pct` (0 disables the penalty).
    #[serde(default = "default_kvc_idle_cache_penalty_pct")]
    pub kvc_idle_cache_penalty_pct: u64,
    /// Base dual-full cache-loss penalty in percentage points at 100% target
    /// utilization. Mirrors `kvc_aware.dual_full_base_penalty_pct`.
    #[serde(default = "default_kvc_dual_full_base_penalty_pct")]
    pub kvc_dual_full_base_penalty_pct: u64,
}

fn default_schedule_policy() -> String {
    "round_robin".to_string()
}

fn default_rebalance_threshold() -> u8 {
    20
}

fn default_router_ttl_secs() -> f64 {
    1200.0
}

fn default_kvc_max_blocks() -> usize {
    500_000
}

fn default_kvc_idle_cache_penalty_pct() -> u64 {
    boom_config::DEFAULT_KVC_IDLE_CACHE_PENALTY_PCT
}

fn default_kvc_dual_full_base_penalty_pct() -> u64 {
    boom_config::DEFAULT_KVC_DUAL_FULL_BASE_PENALTY_PCT
}

impl Default for RouterPolicy {
    fn default() -> Self {
        Self {
            schedule_policy: default_schedule_policy(),
            key_affinity_context_threshold: 0,
            key_affinity_ttl_secs: None,
            rebalance_threshold: default_rebalance_threshold(),
            kvc_router_ttl_secs: default_router_ttl_secs(),
            kvc_max_blocks: default_kvc_max_blocks(),
            kvc_idle_cache_penalty_pct: default_kvc_idle_cache_penalty_pct(),
            kvc_dual_full_base_penalty_pct: default_kvc_dual_full_base_penalty_pct(),
        }
    }
}

impl RouterPolicy {
    /// Extract the group from the YAML-side settings (used as the first-boot
    /// seed and to compare "effective old" vs "adopted new").
    pub fn from_settings(rs: &boom_config::RouterSettings) -> Self {
        Self {
            schedule_policy: rs.schedule_policy.clone(),
            key_affinity_context_threshold: rs.key_affinity_context_threshold,
            key_affinity_ttl_secs: rs.key_affinity_ttl_secs,
            rebalance_threshold: rs.rebalance_threshold,
            kvc_router_ttl_secs: rs.kvc_aware.router_ttl_secs,
            kvc_max_blocks: rs.kvc_aware.max_blocks,
            kvc_idle_cache_penalty_pct: rs.kvc_aware.idle_cache_penalty_pct,
            kvc_dual_full_base_penalty_pct: rs.kvc_aware.dual_full_base_penalty_pct,
        }
    }

    /// Overlay the group onto YAML-side settings (only these eight fields —
    /// the rest of `RouterSettings` stays instance-owned).
    pub fn apply_to(&self, rs: &mut boom_config::RouterSettings) {
        rs.schedule_policy = self.schedule_policy.clone();
        rs.key_affinity_context_threshold = self.key_affinity_context_threshold;
        rs.key_affinity_ttl_secs = self.key_affinity_ttl_secs;
        rs.rebalance_threshold = self.rebalance_threshold;
        rs.kvc_aware.router_ttl_secs = self.kvc_router_ttl_secs;
        rs.kvc_aware.max_blocks = self.kvc_max_blocks;
        rs.kvc_aware.idle_cache_penalty_pct = self.kvc_idle_cache_penalty_pct;
        rs.kvc_aware.dual_full_base_penalty_pct = self.kvc_dual_full_base_penalty_pct;
    }

    /// API-boundary validation, stricter than the YAML path (which warns and
    /// falls back to round_robin on an unknown policy): reject the write so
    /// the bad value never becomes the cluster-wide authority.
    pub fn validate(&self) -> Result<(), String> {
        const KNOWN: [&str; 5] = ["", "round_robin", "shuffle", "key_affinity", "kvc_aware"];
        if !KNOWN.contains(&self.schedule_policy.as_str()) {
            return Err(format!(
                "schedule_policy must be one of round_robin / shuffle / key_affinity / kvc_aware, got '{}'",
                self.schedule_policy
            ));
        }
        if self.rebalance_threshold == 0 || self.rebalance_threshold > 100 {
            return Err(format!(
                "rebalance_threshold must be 1..=100 (percentage), got {}",
                self.rebalance_threshold
            ));
        }
        if !self.kvc_router_ttl_secs.is_finite() || self.kvc_router_ttl_secs < 0.0 {
            return Err(format!(
                "kvc_router_ttl_secs must be finite and >= 0 (0 disables TTL prune), got {}",
                self.kvc_router_ttl_secs
            ));
        }
        if self.kvc_max_blocks == 0 {
            return Err(format!(
                "kvc_max_blocks must be > 0, got {}",
                self.kvc_max_blocks
            ));
        }
        let max_penalty = boom_config::MAX_KVC_CACHE_PENALTY_PCT;
        if self.kvc_idle_cache_penalty_pct > max_penalty {
            return Err(format!(
                "kvc_idle_cache_penalty_pct must be 0..={max_penalty}, got {}",
                self.kvc_idle_cache_penalty_pct
            ));
        }
        if self.kvc_dual_full_base_penalty_pct > max_penalty {
            return Err(format!(
                "kvc_dual_full_base_penalty_pct must be 0..={max_penalty}, got {}",
                self.kvc_dual_full_base_penalty_pct
            ));
        }
        Ok(())
    }
}

/// Resolve a nullable positive/bounded column: keep valid values, backfill
/// `None` from the YAML seed once, and heal out-of-range dirty rows to default.
fn resolve_nullable_u64_col(
    name: &str,
    raw: Option<i64>,
    seed: u64,
    default: u64,
    min: u64,
    max: u64,
) -> (u64, bool) {
    match raw {
        Some(v) if v >= 0 && (v as u64) >= min && (v as u64) <= max => (v as u64, false),
        None => {
            tracing::info!(
                column = name,
                value = seed,
                "Backfilled boom_router_policy column from pre-migration value"
            );
            (seed, true)
        }
        Some(bad) => {
            tracing::warn!(
                column = name,
                dirty_value = bad,
                default_value = default,
                "Healed dirty boom_router_policy column to default"
            );
            (default, true)
        }
    }
}

/// Read the single `boom_router_policy` row, seeding it from the YAML-side
/// group on first contact (fresh DB). After that the row is authoritative —
/// the YAML values are seed-only. No `ON CONFLICT` (GaussDB): a lost insert
/// race with a concurrently-booting instance is resolved by re-reading the
/// winner's row, same tolerance as `boom_db::gaussdb_upsert!`.
///
/// Columns added after the initial table creation (`kvc_max_blocks`,
/// `kvc_idle_cache_penalty_pct`, `kvc_dual_full_base_penalty_pct`) are
/// nullable: `NULL` rows backfill once from the YAML seed, and dirty
/// out-of-range values heal to defaults in a single UPDATE.
pub async fn read_or_seed(pool: &DbPool, seed: &RouterPolicy) -> Result<RouterPolicy, DbError> {
    if let Some((row, raw)) = read_row_with_raw_nullable_kvc(pool).await? {
        let (kvc_max_blocks, dirty_max) = resolve_nullable_u64_col(
            "kvc_max_blocks",
            raw.max_blocks,
            seed.kvc_max_blocks as u64,
            default_kvc_max_blocks() as u64,
            1,
            u64::MAX,
        );
        let (kvc_idle_cache_penalty_pct, dirty_idle) = resolve_nullable_u64_col(
            "kvc_idle_cache_penalty_pct",
            raw.idle_cache_penalty_pct,
            seed.kvc_idle_cache_penalty_pct,
            default_kvc_idle_cache_penalty_pct(),
            0,
            boom_config::MAX_KVC_CACHE_PENALTY_PCT,
        );
        let (kvc_dual_full_base_penalty_pct, dirty_dual) = resolve_nullable_u64_col(
            "kvc_dual_full_base_penalty_pct",
            raw.dual_full_base_penalty_pct,
            seed.kvc_dual_full_base_penalty_pct,
            default_kvc_dual_full_base_penalty_pct(),
            0,
            boom_config::MAX_KVC_CACHE_PENALTY_PCT,
        );
        let resolved = RouterPolicy {
            kvc_max_blocks: kvc_max_blocks as usize,
            kvc_idle_cache_penalty_pct,
            kvc_dual_full_base_penalty_pct,
            ..row
        };
        if dirty_max || dirty_idle || dirty_dual {
            backfill_nullable_kvc_db(
                pool,
                resolved.kvc_max_blocks,
                resolved.kvc_idle_cache_penalty_pct,
                resolved.kvc_dual_full_base_penalty_pct,
            )
            .await?;
        }
        return Ok(resolved);
    }
    match insert_row(pool, seed).await {
        Ok(()) => {
            tracing::info!(
                schedule_policy = %seed.schedule_policy,
                "Initialized router policy row from YAML defaults"
            );
            Ok(seed.clone())
        }
        // Lost the race — adopt whatever the winner wrote.
        Err(_) => read_row_with_raw_nullable_kvc(pool)
            .await?
            .map(|(row, raw)| {
                let kvc_max_blocks = raw
                    .max_blocks
                    .filter(|v| *v > 0)
                    .map(|v| v as usize)
                    .unwrap_or(seed.kvc_max_blocks);
                let max_penalty = boom_config::MAX_KVC_CACHE_PENALTY_PCT;
                let kvc_idle_cache_penalty_pct = raw
                    .idle_cache_penalty_pct
                    .filter(|v| *v >= 0 && (*v as u64) <= max_penalty)
                    .map(|v| v as u64)
                    .unwrap_or(seed.kvc_idle_cache_penalty_pct);
                let kvc_dual_full_base_penalty_pct = raw
                    .dual_full_base_penalty_pct
                    .filter(|v| *v >= 0 && (*v as u64) <= max_penalty)
                    .map(|v| v as u64)
                    .unwrap_or(seed.kvc_dual_full_base_penalty_pct);
                RouterPolicy {
                    kvc_max_blocks,
                    kvc_idle_cache_penalty_pct,
                    kvc_dual_full_base_penalty_pct,
                    ..row
                }
            })
            .ok_or_else(|| DbError::RowNotFound),
    }
}

async fn backfill_nullable_kvc_db(
    pool: &DbPool,
    kvc_max_blocks: usize,
    kvc_idle_cache_penalty_pct: u64,
    kvc_dual_full_base_penalty_pct: u64,
) -> Result<(), DbError> {
    q(
        r#"UPDATE boom_router_policy
           SET kvc_max_blocks = $1,
               kvc_idle_cache_penalty_pct = $2,
               kvc_dual_full_base_penalty_pct = $3
           WHERE id = 1"#,
    )
    .bind(kvc_max_blocks as i64)
    .bind(kvc_idle_cache_penalty_pct as i64)
    .bind(kvc_dual_full_base_penalty_pct as i64)
    .execute(pool)
    .await?;
    Ok(())
}

/// Validate + persist + broadcast. The bump lives here (store write-method
/// pattern, CLAUDE.md §12): callers cannot forget it. Memory application
/// (policy/trie rebuild) is the caller's job — it needs boom-main state.
pub async fn write_policy_db(pool: &DbPool, policy: &RouterPolicy) -> Result<(), String> {
    policy
        .validate()
        .map_err(|e| format!("invalid router policy: {e}"))?;
    let upsert = async {
        boom_db::gaussdb_upsert!(
            pool,
            || {
                q(
                    r#"UPDATE boom_router_policy
                       SET schedule_policy = $1,
                           key_affinity_context_threshold = $2,
                           key_affinity_ttl_secs = $3,
                           rebalance_threshold = $4,
                           kvc_router_ttl_secs = $5,
                           kvc_max_blocks = $6,
                           kvc_idle_cache_penalty_pct = $7,
                           kvc_dual_full_base_penalty_pct = $8,
                           updated_at = NOW()
                       WHERE id = 1"#,
                )
                .bind(&policy.schedule_policy)
                .bind(policy.key_affinity_context_threshold as i64)
                .bind(policy.key_affinity_ttl_secs.map(|v| v as i64))
                .bind(policy.rebalance_threshold as i16)
                .bind(policy.kvc_router_ttl_secs)
                .bind(policy.kvc_max_blocks as i64)
                .bind(policy.kvc_idle_cache_penalty_pct as i64)
                .bind(policy.kvc_dual_full_base_penalty_pct as i64)
            },
            || {
                q(
                    r#"INSERT INTO boom_router_policy
                       (id, schedule_policy, key_affinity_context_threshold,
                        key_affinity_ttl_secs, rebalance_threshold, kvc_router_ttl_secs,
                        kvc_max_blocks, kvc_idle_cache_penalty_pct,
                        kvc_dual_full_base_penalty_pct)
                       VALUES (1, $1, $2, $3, $4, $5, $6, $7, $8)"#,
                )
                .bind(&policy.schedule_policy)
                .bind(policy.key_affinity_context_threshold as i64)
                .bind(policy.key_affinity_ttl_secs.map(|v| v as i64))
                .bind(policy.rebalance_threshold as i16)
                .bind(policy.kvc_router_ttl_secs)
                .bind(policy.kvc_max_blocks as i64)
                .bind(policy.kvc_idle_cache_penalty_pct as i64)
                .bind(policy.kvc_dual_full_base_penalty_pct as i64)
            }
        )?;
        boom_state::revision::bump_best_effort(pool, boom_state::revision::CATEGORY_ROUTER_POLICY)
            .await;
        Ok::<(), DbError>(())
    };
    upsert
        .await
        .map_err(|e| format!("write boom_router_policy: {e}"))
}

struct RawNullableKvcCols {
    max_blocks: Option<i64>,
    idle_cache_penalty_pct: Option<i64>,
    dual_full_base_penalty_pct: Option<i64>,
}

/// Read the row plus the raw (possibly NULL/dirty) nullable KVC columns,
/// so the caller can distinguish pre-migration NULLs from explicit values.
async fn read_row_with_raw_nullable_kvc(
    pool: &DbPool,
) -> Result<Option<(RouterPolicy, RawNullableKvcCols)>, DbError> {
    let row = qa::<(
        String,
        i64,
        Option<i64>,
        i16,
        f64,
        Option<i64>,
        Option<i64>,
        Option<i64>,
    )>(
        r#"SELECT schedule_policy, key_affinity_context_threshold,
                  key_affinity_ttl_secs, rebalance_threshold, kvc_router_ttl_secs,
                  kvc_max_blocks, kvc_idle_cache_penalty_pct,
                  kvc_dual_full_base_penalty_pct
           FROM boom_router_policy WHERE id = 1"#,
    )
    .fetch_optional(pool)
    .await?;
    Ok(row.map(
        |(
            schedule_policy,
            ctx,
            ttl,
            rebalance,
            kvc_ttl,
            max_blocks_raw,
            idle_penalty_raw,
            dual_penalty_raw,
        )| {
            let max_penalty = boom_config::MAX_KVC_CACHE_PENALTY_PCT;
            let kvc_max_blocks = max_blocks_raw
                .filter(|v| *v > 0)
                .map(|v| v as usize)
                .unwrap_or_else(default_kvc_max_blocks);
            let kvc_idle_cache_penalty_pct = idle_penalty_raw
                .filter(|v| *v >= 0 && (*v as u64) <= max_penalty)
                .map(|v| v as u64)
                .unwrap_or_else(default_kvc_idle_cache_penalty_pct);
            let kvc_dual_full_base_penalty_pct = dual_penalty_raw
                .filter(|v| *v >= 0 && (*v as u64) <= max_penalty)
                .map(|v| v as u64)
                .unwrap_or_else(default_kvc_dual_full_base_penalty_pct);
            (
                RouterPolicy {
                    schedule_policy,
                    key_affinity_context_threshold: ctx.max(0) as u64,
                    key_affinity_ttl_secs: ttl.filter(|v| *v > 0).map(|v| v as u64),
                    rebalance_threshold: rebalance.clamp(0, 100) as u8,
                    kvc_router_ttl_secs: if kvc_ttl.is_finite() && kvc_ttl >= 0.0 {
                        kvc_ttl
                    } else {
                        default_router_ttl_secs()
                    },
                    kvc_max_blocks,
                    kvc_idle_cache_penalty_pct,
                    kvc_dual_full_base_penalty_pct,
                },
                RawNullableKvcCols {
                    max_blocks: max_blocks_raw,
                    idle_cache_penalty_pct: idle_penalty_raw,
                    dual_full_base_penalty_pct: dual_penalty_raw,
                },
            )
        },
    ))
}

async fn insert_row(pool: &DbPool, policy: &RouterPolicy) -> Result<(), DbError> {
    q(
        r#"INSERT INTO boom_router_policy
           (id, schedule_policy, key_affinity_context_threshold,
            key_affinity_ttl_secs, rebalance_threshold, kvc_router_ttl_secs,
            kvc_max_blocks, kvc_idle_cache_penalty_pct,
            kvc_dual_full_base_penalty_pct)
           VALUES (1, $1, $2, $3, $4, $5, $6, $7, $8)"#,
    )
    .bind(&policy.schedule_policy)
    .bind(policy.key_affinity_context_threshold as i64)
    .bind(policy.key_affinity_ttl_secs.map(|v| v as i64))
    .bind(policy.rebalance_threshold as i16)
    .bind(policy.kvc_router_ttl_secs)
    .bind(policy.kvc_max_blocks as i64)
    .bind(policy.kvc_idle_cache_penalty_pct as i64)
    .bind(policy.kvc_dual_full_base_penalty_pct as i64)
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The DB columns and the manifest must describe the same eight-field
    /// group (CLAUDE.md §9 single-source-of-truth, cross-crate half).
    #[test]
    fn router_policy_group_matches_manifest_db_homes() {
        let manifest = boom_config::manifest::router_settings_fields();
        let expect_db = [
            "schedule_policy",
            "key_affinity_context_threshold",
            "key_affinity_ttl_secs",
            "rebalance_threshold",
            "kvc_aware.router_ttl_secs",
            "kvc_aware.max_blocks",
            "kvc_aware.idle_cache_penalty_pct",
            "kvc_aware.dual_full_base_penalty_pct",
        ];
        for f in &expect_db {
            let m = manifest
                .iter()
                .find(|m| m.field == *f)
                .unwrap_or_else(|| panic!("manifest missing router field {f}"));
            assert!(
                matches!(m.home, boom_config::manifest::ConfigHome::Db),
                "{f} should be home: Db"
            );
        }
    }

    /// The serde defaults here must mirror the YAML defaults in boom-config.
    #[test]
    fn kvc_defaults_match_config_defaults() {
        let cfg = boom_config::KvcAwareSettings::default();
        assert_eq!(default_kvc_max_blocks(), cfg.max_blocks);
        assert_eq!(
            default_kvc_idle_cache_penalty_pct(),
            cfg.idle_cache_penalty_pct
        );
        assert_eq!(
            default_kvc_dual_full_base_penalty_pct(),
            cfg.dual_full_base_penalty_pct
        );
    }

    #[test]
    fn validate_rejects_unknown_policy_and_bad_ranges() {
        let mut p = RouterPolicy::default();
        assert!(p.validate().is_ok());
        p.schedule_policy = "least_request".into();
        assert!(p.validate().is_err());
        p = RouterPolicy::default();
        p.rebalance_threshold = 0;
        assert!(p.validate().is_err());
        p = RouterPolicy::default();
        p.rebalance_threshold = 101;
        assert!(p.validate().is_err());
        p = RouterPolicy::default();
        p.kvc_router_ttl_secs = -1.0;
        assert!(p.validate().is_err());
        p.kvc_router_ttl_secs = 0.0; // 0 = TTL disabled, valid
        assert!(p.validate().is_ok());
        p = RouterPolicy::default();
        p.kvc_max_blocks = 0;
        assert!(p.validate().is_err());
        p = RouterPolicy::default();
        p.kvc_idle_cache_penalty_pct = 0;
        p.kvc_dual_full_base_penalty_pct = 0;
        assert!(p.validate().is_ok());
        p.kvc_idle_cache_penalty_pct = boom_config::MAX_KVC_CACHE_PENALTY_PCT;
        p.kvc_dual_full_base_penalty_pct = boom_config::MAX_KVC_CACHE_PENALTY_PCT;
        assert!(p.validate().is_ok());
        p.kvc_idle_cache_penalty_pct = boom_config::MAX_KVC_CACHE_PENALTY_PCT + 1;
        assert!(p.validate().is_err());
        p = RouterPolicy::default();
        p.kvc_dual_full_base_penalty_pct = boom_config::MAX_KVC_CACHE_PENALTY_PCT + 1;
        assert!(p.validate().is_err());
    }

    #[test]
    fn from_settings_then_apply_to_round_trips() {
        let rs = boom_config::RouterSettings {
            schedule_policy: "kvc_aware".into(),
            key_affinity_context_threshold: 1200,
            key_affinity_ttl_secs: Some(3600),
            rebalance_threshold: 35,
            kvc_aware: boom_config::KvcAwareSettings {
                router_ttl_secs: 600.0,
                max_blocks: 123_456,
                idle_cache_penalty_pct: 80,
                dual_full_base_penalty_pct: 450,
            },
            // Unrelated fields must survive the overlay untouched.
            flow_control_queue_timeout_secs: Some(900),
            ..Default::default()
        };

        let p = RouterPolicy::from_settings(&rs);
        let mut out = boom_config::RouterSettings::default();
        p.apply_to(&mut out);
        assert_eq!(out.schedule_policy, "kvc_aware");
        assert_eq!(out.key_affinity_context_threshold, 1200);
        assert_eq!(out.key_affinity_ttl_secs, Some(3600));
        assert_eq!(out.rebalance_threshold, 35);
        assert_eq!(out.kvc_aware.router_ttl_secs, 600.0);
        assert_eq!(out.kvc_aware.max_blocks, 123_456);
        assert_eq!(out.kvc_aware.idle_cache_penalty_pct, 80);
        assert_eq!(out.kvc_aware.dual_full_base_penalty_pct, 450);
        assert_eq!(out.flow_control_queue_timeout_secs, None);
    }
}
