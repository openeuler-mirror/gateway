use chrono::Timelike;
use dashmap::DashMap;
use futures::Stream;
use rust_decimal::prelude::FromPrimitive;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::pin::Pin;
use std::str::FromStr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};

use boom_db::{q, qa, qs, DbError, FromRow};

/// Convert Decimal USD → integer micros (1e-6 USD) for DB storage.
/// Local copy to avoid a cross-crate dependency on boom-quota.
fn decimal_to_micros(d: Decimal) -> i64 {
    use rust_decimal::prelude::ToPrimitive;
    (d * Decimal::from(1_000_000)).to_i64().unwrap_or(0)
}

/// Convert integer micros (1e-6 USD) back to Decimal USD.
fn micros_to_decimal(micros: i64) -> Decimal {
    Decimal::from(micros.max(0)) / Decimal::from(1_000_000)
}

/// Re-export of `boom_core::types::PlanType` — single source of truth.
pub use boom_core::types::PlanType;

/// Re-export of `boom_core::types::WindowLimit` — single source of truth.
pub use boom_core::types::WindowLimit;

/// A rate limit plan definition.
///
/// A plan is a **generic template** of limits — fields carry no `key_` /
/// `team_` prefix because the same plan can be assigned to either entity.
/// The `type` field only gates assignment: `type=team` plans can only be
/// assigned to teams (typically because they carry larger quotas that would
/// be dangerous to leak to a single key), `type=key` plans only to keys.
///
/// `window_limits` is multi-dimensional — see [`WindowLimit`]. The shorthand
/// `rpm_limit` / `tpm_limit` fields are 1-minute-window conveniences that
/// get merged into the effective `Vec<WindowLimit>` list by `effective_limits`
/// so callers only need to consult one place.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RateLimitPlan {
    pub name: String,
    #[serde(default)]
    pub r#type: PlanType,
    /// Only used when type=Team. Plan name applied to each member key.
    #[serde(default)]
    pub member_plan: Option<String>,

    #[serde(default)]
    pub concurrency_limit: Option<u32>,
    #[serde(default)]
    pub rpm_limit: Option<u64>,
    #[serde(default)]
    pub tpm_limit: Option<u64>,
    #[serde(
        default,
        deserialize_with = "boom_core::types::deserialize_window_limit_vec"
    )]
    pub window_limits: Vec<WindowLimit>,
    #[serde(default)]
    pub total_token_limit: Option<u64>,
    #[serde(default)]
    pub total_cost_limit: Option<Decimal>,

    /// Optional time-based schedule overrides.
    #[serde(default)]
    pub schedule: Vec<ScheduleSlot>,
}

impl RateLimitPlan {
    /// Return the effective limits for the current time.
    ///
    /// Returns `(concurrency, active_windows, stale_window_secs)`.
    ///
    /// `active_windows` already includes the convenience shorthand merged in:
    ///   - `rpm_limit`    → synthetic 60s `counts` entry
    ///   - `tpm_limit`    → synthetic 60s `tokens` entry
    ///
    /// RPM/TPM are NOT returned separately — they live only inside the merged
    /// `active_windows` as 60s entries. This is the normalization fix: before,
    /// callers received `rpm` AND a 60s counts window (from merge_shorthand)
    /// and passed both to the limiter, which double-counted the same cache_key.
    /// Now there's a single source of truth.
    ///
    /// `stale_window_secs` contains the `window_secs` values from the OTHER
    /// schedule period that should be cleared so the user starts fresh on
    /// every schedule switch.
    ///
    /// Whether the plan applies to a key or a team, the limits are the same —
    /// the caller is responsible for picking the right plan (and the right
    /// concurrency counter namespace) based on `self.r#type`.
    pub fn effective_limits(&self) -> (Option<u32>, Vec<WindowLimit>, Vec<u64>) {
        for slot in &self.schedule {
            if slot.is_active_now() {
                // Merge: slot fields override plan base, unset fields fall back to base.
                let concurrency = slot.concurrency_limit.or(self.concurrency_limit);
                let rpm = slot.rpm_limit.or(self.rpm_limit);
                let tpm = slot.tpm_limit.or(self.tpm_limit);
                let windows = if slot.window_limits.is_empty() {
                    self.window_limits.clone()
                } else {
                    slot.window_limits.clone()
                };
                let merged = Self::merge_shorthand(windows, rpm, tpm);
                // Clear base counters whose window_secs doesn't overlap with active.
                let active_secs: Vec<u64> = merged.iter().map(|w| w.window_secs).collect();
                let stale: Vec<u64> = self
                    .window_limits
                    .iter()
                    .map(|w| w.window_secs)
                    .filter(|s| !active_secs.contains(s))
                    .collect();
                return (concurrency, merged, stale);
            }
        }
        // No schedule active: clear all schedule slot counters that don't overlap with base.
        let base_secs: Vec<u64> = self.window_limits.iter().map(|w| w.window_secs).collect();
        let stale: Vec<u64> = self
            .schedule
            .iter()
            .flat_map(|s| s.window_limits.iter())
            .map(|w| w.window_secs)
            .filter(|s| !base_secs.contains(s))
            .collect();
        let merged =
            Self::merge_shorthand(self.window_limits.clone(), self.rpm_limit, self.tpm_limit);
        (self.concurrency_limit, merged, stale)
    }

    /// Merge the 1-min shorthand fields (rpm/tpm) into the window list.
    ///
    /// Each shorthand field, when set, becomes a synthetic 60s entry. If a
    /// user-configured 60s entry already covers that dimension, the
    /// user-configured entry wins (we don't overwrite it) — the shorthand is
    /// only a fallback for the 60s window when no explicit 60s entry exists
    /// for that dimension.
    fn merge_shorthand(
        mut windows: Vec<WindowLimit>,
        rpm: Option<u64>,
        tpm: Option<u64>,
    ) -> Vec<WindowLimit> {
        // Find whether there's a 60s entry that already covers each dimension.
        let has_60s_counts = windows
            .iter()
            .any(|w| w.window_secs == 60 && w.counts.is_some());
        let has_60s_tokens = windows
            .iter()
            .any(|w| w.window_secs == 60 && w.tokens.is_some());

        let need_new_60s = rpm.is_some() && !has_60s_counts || tpm.is_some() && !has_60s_tokens;
        if !need_new_60s {
            return windows;
        }

        // Find or create a 60s entry to host the missing shorthand dimensions.
        let mut entry_idx = windows.iter().position(|w| w.window_secs == 60);
        if entry_idx.is_none() {
            windows.push(WindowLimit {
                counts: None,
                tokens: None,
                costs: None,
                window_secs: 60,
            });
            entry_idx = Some(windows.len() - 1);
        }
        let idx = entry_idx.unwrap();
        if !has_60s_counts {
            windows[idx].counts = rpm;
        }
        if !has_60s_tokens {
            windows[idx].tokens = tpm;
        }
        windows
    }

    /// Validate that no two schedule slots overlap in time.
    ///
    /// Each slot's `hours` field is parsed into a minute-range within a 24h day.
    /// Cross-midnight slots (e.g. "21:00-9:00") are split into two ranges
    /// `[start, 1440) ∪ [0, end)`. Two slots conflict if any of their ranges
    /// overlap. Returns `Err(message)` on the first conflict found.
    ///
    /// This is the server-side guard: the dashboard frontend does the same
    /// check live, but a client could bypass it by calling `PUT /admin/plans`
    /// directly. Without this guard, `effective_limits` would silently pick
    /// the first matching slot and the user's intended second-slot limits would
    /// never take effect — a confusing failure mode.
    pub fn validate_schedule_overlap(&self) -> Result<(), String> {
        let ranges: Vec<(usize, u32, u32)> = self
            .schedule
            .iter()
            .enumerate()
            .filter_map(|(i, s)| parse_hours(&s.hours).map(|(start, end)| (i, start, end)))
            .collect();

        for a in 0..ranges.len() {
            for b in (a + 1)..ranges.len() {
                let (i, a_start, a_end) = ranges[a];
                let (j, b_start, b_end) = ranges[b];
                let a_ranges = expand_range(a_start, a_end);
                let b_ranges = expand_range(b_start, b_end);
                let overlap = a_ranges
                    .iter()
                    .any(|ra| b_ranges.iter().any(|rb| ra.0.max(rb.0) < ra.1.min(rb.1)));
                if overlap {
                    return Err(format!(
                        "schedule slots {} and {} overlap in time",
                        i + 1,
                        j + 1
                    ));
                }
            }
        }
        Ok(())
    }
}

/// Split a minute-range into 1-or-2 within-day intervals.
/// `(9:00, 21:00)` → `[(540, 1260)]`; `(21:00, 9:00)` → `[(1260, 1440), (0, 540)]`.
fn expand_range(start: u32, end: u32) -> Vec<(u32, u32)> {
    if start < end {
        vec![(start, end)]
    } else if start == end {
        // "9:00-9:00" is treated as a full-day range (no overlap with self
        // beyond the obvious — caller would have already rejected via index
        // pair check since we skip same-index pairs).
        vec![(0, 1440)]
    } else {
        vec![(start, 1440), (0, end)]
    }
}

/// A time-based schedule slot within a plan.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ScheduleSlot {
    /// Time range, e.g. "9:00-21:00" or "21:00-9:00" (cross-midnight).
    pub hours: String,
    #[serde(default)]
    pub concurrency_limit: Option<u32>,
    #[serde(default)]
    pub rpm_limit: Option<u64>,
    #[serde(default)]
    pub tpm_limit: Option<u64>,
    #[serde(
        default,
        deserialize_with = "boom_core::types::deserialize_window_limit_vec"
    )]
    pub window_limits: Vec<WindowLimit>,
}

impl ScheduleSlot {
    /// Check whether this slot is currently active (UTC+8 Beijing time).
    pub fn is_active_now(&self) -> bool {
        let (start_min, end_min) = match parse_hours(&self.hours) {
            Some(pair) => pair,
            None => return false,
        };
        let now =
            chrono::Utc::now().with_timezone(&chrono::FixedOffset::east_opt(8 * 3600).unwrap());
        let current_min = now.hour() * 60 + now.minute();
        if start_min <= end_min {
            // Same day: e.g. 9:00-21:00
            current_min >= start_min && current_min < end_min
        } else {
            // Cross-midnight: e.g. 21:00-9:00 → [21:00, 24:00) ∪ [0:00, 9:00)
            current_min >= start_min || current_min < end_min
        }
    }
}

/// Parse a time range string like "9:00-21:00" into (start_minutes, end_minutes).
fn parse_hours(s: &str) -> Option<(u32, u32)> {
    let (start, end) = s.split_once('-')?;
    Some((parse_hm(start.trim())?, parse_hm(end.trim())?))
}

/// Parse "H:MM" or "HH:MM" into minutes since midnight.
fn parse_hm(s: &str) -> Option<u32> {
    let (h, m) = s.split_once(':')?;
    Some(h.parse::<u32>().ok()? * 60 + m.parse::<u32>().ok()?)
}

/// Fallback rate-limit settings for keys with no plan and no DB-set
/// rpm/tpm_limit — the unconfigured-key safety net.
///
/// DB-authoritative (boom_config KV `rate_limit_fallback`, CATEGORY_PLAN
/// broadcast): rate-limit counters are cluster-shared, so per-instance
/// thresholds would make the same key enforce differently depending on which
/// instance serves it. The YAML `rate_limit` section is seed-only. Mirrors
/// the YAML field names/defaults so the stored JSON round-trips the
/// `boom-config` section shape.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RateLimitFallback {
    #[serde(default = "fallback_default_enabled")]
    pub enabled: bool,
    #[serde(default = "fallback_default_rpm")]
    pub default_rpm: u64,
    #[serde(default)]
    pub default_tpm: Option<u64>,
    /// `[[count, window_seconds], ...]` — same shape as the YAML section.
    #[serde(default)]
    pub window_limits: Vec<Vec<u64>>,
}

fn fallback_default_enabled() -> bool {
    true
}
fn fallback_default_rpm() -> u64 {
    60
}

impl Default for RateLimitFallback {
    fn default() -> Self {
        Self {
            enabled: true,
            default_rpm: 60,
            default_tpm: None,
            window_limits: Vec::new(),
        }
    }
}

impl RateLimitFallback {
    /// Effective legacy `(rpm, tpm)` for a key's own columns. Shared by the
    /// request path and dashboard display so both derive identical limits.
    pub fn effective_rpm_tpm(
        &self,
        rpm_limit: Option<u64>,
        tpm_limit: Option<u64>,
    ) -> (Option<u64>, Option<u64>) {
        if !self.enabled {
            return (rpm_limit.filter(|v| *v > 0), tpm_limit.filter(|v| *v > 0));
        }
        let rpm = rpm_limit.or(Some(self.default_rpm)).filter(|v| *v > 0);
        let tpm = tpm_limit.or(self.default_tpm).filter(|v| *v > 0);
        (rpm, tpm)
    }

    /// Materialize the fallback `window_limits` list. Empty when the fallback
    /// switch is off — operator opted out, so custom windows are inert.
    pub fn effective_window_limits(&self) -> Vec<WindowLimit> {
        if !self.enabled {
            return Vec::new();
        }
        self.window_limits
            .iter()
            .filter_map(|w| {
                if w.len() >= 2 {
                    Some(WindowLimit {
                        counts: Some(w[0]),
                        tokens: None,
                        costs: None,
                        window_secs: w[1],
                    })
                } else {
                    None
                }
            })
            .collect()
    }

    /// Complete legacy window list for a plan-less key: fallback windows plus
    /// the key's rpm/tpm shorthand folded into the 60s slot. Exact list the
    /// request path charges for legacy (no-plan / team-only) keys.
    pub fn legacy_windows(
        &self,
        rpm_limit: Option<u64>,
        tpm_limit: Option<u64>,
    ) -> Vec<WindowLimit> {
        let mut windows = self.effective_window_limits();
        let (rpm, tpm) = self.effective_rpm_tpm(rpm_limit, tpm_limit);
        fold_rpm_tpm_into_60s(&mut windows, rpm, tpm);
        windows
    }
}

/// Fold rpm/tpm shorthand into the 60s slot of an existing window list.
///
/// Rules:
/// - If a 60s counts window already exists, leave its `counts` alone (explicit
///   config wins) but attach `tpm` to its `tokens` dimension when unset.
/// - Otherwise push a new 60s window carrying whichever of rpm/tpm is set.
/// - No-op when both are None.
pub fn fold_rpm_tpm_into_60s(
    windows: &mut Vec<WindowLimit>,
    rpm: Option<u64>,
    tpm: Option<u64>,
) {
    if rpm.is_none() && tpm.is_none() {
        return;
    }
    let has_60s_counts = windows
        .iter()
        .any(|w| w.window_secs == 60 && w.counts.is_some());
    if !has_60s_counts {
        windows.push(WindowLimit {
            counts: rpm,
            tokens: tpm,
            costs: None,
            window_secs: 60,
        });
    } else if tpm.is_some() {
        if let Some(slot) = windows
            .iter_mut()
            .find(|w| w.window_secs == 60 && w.counts.is_some() && w.tokens.is_none())
        {
            slot.tokens = tpm;
        }
    }
}

/// In-memory store for rate limit plans and key/team assignments.
/// Survives config reloads.
#[derive(Debug)]
pub struct PlanStore {
    plans: DashMap<String, RateLimitPlan>,
    /// key_hash → explicit plan choice. Outer Option:
    /// - `None`              → key has no assignment row (follows default_plan at runtime)
    /// - `Some(None)`        → user explicitly chose "no plan" (does NOT follow default)
    /// - `Some(Some(name))`  → user explicitly assigned plan `name`
    key_assignments: DashMap<String, Option<String>>,
    team_assignments: DashMap<String, String>,
    key_concurrency_counters: DashMap<String, Arc<AtomicU32>>,
    team_concurrency_counters: DashMap<String, Arc<AtomicU32>>,
    default_plan_name: std::sync::Mutex<Option<String>>,
    default_team_plan_name: std::sync::Mutex<Option<String>>,
    /// Fallback limits for plan-less keys — DB-authoritative in DB mode
    /// (re-adopted on reload / revision bump), YAML-seeded in no-DB mode.
    fallback: std::sync::RwLock<RateLimitFallback>,
}

impl PlanStore {
    pub fn new() -> Self {
        Self {
            plans: DashMap::new(),
            key_assignments: DashMap::new(),
            team_assignments: DashMap::new(),
            key_concurrency_counters: DashMap::new(),
            team_concurrency_counters: DashMap::new(),
            default_plan_name: std::sync::Mutex::new(None),
            default_team_plan_name: std::sync::Mutex::new(None),
            fallback: std::sync::RwLock::new(RateLimitFallback::default()),
        }
    }

    /// Current fallback limits (cloned — small struct, read once per request
    /// on the legacy rate-limit path).
    pub fn fallback(&self) -> RateLimitFallback {
        self.fallback.read().unwrap().clone()
    }

    /// Swap the fallback limits (boot adopt, reload adopt, revision-bump
    /// reconcile, or the dashboard PUT's immediate-apply step).
    pub fn set_fallback(&self, f: RateLimitFallback) {
        *self.fallback.write().unwrap() = f;
    }

    /// Set the default plan name (called during config load / reload).
    pub fn set_default_plan(&self, name: Option<String>) {
        let mut guard = self.default_plan_name.lock().unwrap();
        *guard = name;
    }

    /// Get the default plan name (raw string, for comparison purposes).
    pub fn get_default_plan_name(&self) -> Option<String> {
        self.default_plan_name.lock().unwrap().clone()
    }

    /// Get the default plan (if configured and the plan actually exists).
    /// Mutex is released before reading the plans DashMap to prevent ABBA
    /// with `clear_plans` (which writes plans then takes Mutex).
    pub fn get_default_plan(&self) -> Option<RateLimitPlan> {
        let name = {
            let guard = self.default_plan_name.lock().unwrap();
            guard.clone()
        }?;
        self.plans.get(&name).map(|r| r.value().clone())
    }

    /// Set the default team plan name (called during config load / reload).
    pub fn set_default_team_plan(&self, name: Option<String>) {
        let mut guard = self.default_team_plan_name.lock().unwrap();
        *guard = name;
    }

    /// Get the default team plan name (raw string).
    pub fn get_default_team_plan_name(&self) -> Option<String> {
        self.default_team_plan_name.lock().unwrap().clone()
    }

    /// Get the default team plan (if configured and the plan actually exists).
    pub fn get_default_team_plan(&self) -> Option<RateLimitPlan> {
        let name = {
            let guard = self.default_team_plan_name.lock().unwrap();
            guard.clone()
        }?;
        self.plans.get(&name).map(|r| r.value().clone())
    }

    /// Swap the `is_default` flag in DB + memory in one transaction: clear the
    /// current flag holder, set the new one. The partial unique index
    /// (`WHERE is_default`) makes the clear-then-set order mandatory — setting
    /// first would collide. `None` clears the default without setting a new
    /// one. Returns Ok(false) when the target plan does not exist.
    pub async fn set_default_db(
        pool: &boom_db::DbPool,
        plan_store: &PlanStore,
        name: Option<&str>,
    ) -> Result<bool, DbError> {
        Self::set_default_flag_db(pool, plan_store, name, false).await
    }

    /// Team-plan variant — swaps `is_default_team` the same way.
    pub async fn set_default_team_db(
        pool: &boom_db::DbPool,
        plan_store: &PlanStore,
        name: Option<&str>,
    ) -> Result<bool, DbError> {
        Self::set_default_flag_db(pool, plan_store, name, true).await
    }

    async fn set_default_flag_db(
        pool: &boom_db::DbPool,
        plan_store: &PlanStore,
        name: Option<&str>,
        team: bool,
    ) -> Result<bool, DbError> {
        let flag_col = if team {
            "is_default_team"
        } else {
            "is_default"
        };
        let mut tx = pool.begin().await?;
        if let Some(name) = name {
            let exists: bool = qs::<bool>(
                r#"SELECT EXISTS(SELECT 1 FROM boom_rate_limit_plan WHERE name = $1)"#,
            )
            .bind(name)
            .fetch_one(&mut tx)
            .await?;
            if !exists {
                tx.rollback().await?;
                return Ok(false);
            }
        }
        let clear = format!("UPDATE boom_rate_limit_plan SET {flag_col} = false WHERE {flag_col}");
        q(clear.as_str()).execute(&mut tx).await?;
        if let Some(name) = name {
            let set = format!(
                "UPDATE boom_rate_limit_plan SET {flag_col} = true, updated_at = NOW() WHERE name = $1"
            );
            q(set.as_str()).bind(name).execute(&mut tx).await?;
        }
        tx.commit().await?;

        if team {
            plan_store.set_default_team_plan(name.map(|s| s.to_string()));
        } else {
            plan_store.set_default_plan(name.map(|s| s.to_string()));
        }
        // The default pointers are DB flags — peers re-adopt them through
        // reconcile_plans on the next poll.
        boom_state::revision::bump_best_effort(pool, boom_state::revision::CATEGORY_PLAN).await;
        Ok(true)
    }

    /// Resolve the **explicitly assigned** plan for a key.
    ///
    /// Returns `Some(plan)` only when the key has an explicit assignment *and*
    /// that assignment names a non-null plan that still exists. Returns
    /// `None` for both "no row" and "explicit no-plan" — callers that need to
    /// distinguish those (e.g. to decide whether to fall back to default_plan)
    /// must call `get_plan_name_explicit` first.
    pub fn resolve_plan(&self, key_hash: &str) -> Option<RateLimitPlan> {
        let plan_name = self.key_assignments.get(key_hash)?.clone()?;
        let plan = self.plans.get(&plan_name)?;
        Some(plan.value().clone())
    }

    /// Resolve the plan assigned to a team.
    /// Falls back to default_team_plan when the team has no explicit assignment.
    pub fn resolve_team_plan(&self, team_id: &str) -> Option<RateLimitPlan> {
        if let Some(plan_name) = self.team_assignments.get(team_id) {
            if let Some(plan) = self.plans.get(plan_name.value()) {
                return Some(plan.value().clone());
            }
        }
        self.get_default_team_plan()
    }

    /// Get the **explicit** plan choice for a key (does NOT fold in default_plan).
    ///
    /// Returns a nested Option to distinguish three states:
    /// - `None`              → key has no assignment row (follows default_plan)
    /// - `Some(None)`        → user explicitly chose "no plan" (does NOT follow default)
    /// - `Some(Some(name))`  → user explicitly assigned plan `name`
    ///
    /// Callers that want the *effective* plan (with default fallback) should
    /// use `resolve_plan` / `get_default_plan` themselves.
    pub fn get_plan_name_explicit(&self, key_hash: &str) -> Option<Option<String>> {
        self.key_assignments
            .get(key_hash)
            .map(|n| n.value().clone())
    }

    /// Effective key plan with the SAME fallback semantics the request path
    /// (`check_plan_limits`) applies:
    /// - no assignment row → default plan
    /// - explicit "no plan" → None (no default fallback)
    /// - explicit name → that plan, EXCEPT type=team plans (cannot be assigned
    ///   to individual keys) and deleted rows, which fall back to the default.
    ///
    /// This is what the runtime actually charges against; display surfaces
    /// (dashboard window-usage column) must resolve through it to stay
    /// consistent with enforcement.
    pub fn resolve_effective_key_plan(&self, key_hash: &str) -> Option<RateLimitPlan> {
        match self.get_plan_name_explicit(key_hash) {
            None => self.get_default_plan(),
            Some(None) => None,
            Some(Some(plan_name)) => match self.plans.get(&plan_name) {
                Some(p) if p.value().r#type == boom_core::types::PlanType::Team => {
                    tracing::warn!(
                        key_hash = %key_hash,
                        plan = %plan_name,
                        "Key is assigned a type=team plan — falling back to default_plan. \
                         Team plans cannot be assigned to individual keys."
                    );
                    self.get_default_plan()
                }
                Some(p) => Some(p.value().clone()),
                // Plan row was deleted out from under us — graceful fallback.
                None => self.get_default_plan(),
            },
        }
    }

    /// Back-comat shim: returns the explicit plan name when the user assigned
    /// one, otherwise None. Loses the "explicit no-plan" distinction — prefer
    /// `get_plan_name_explicit` for new code.
    pub fn get_plan_name(&self, key_hash: &str) -> Option<String> {
        match self.get_plan_name_explicit(key_hash) {
            Some(Some(name)) => Some(name),
            _ => None,
        }
    }

    /// Get the plan name assigned to a team (for display purposes).
    pub fn get_team_plan_name(&self, team_id: &str) -> Option<String> {
        self.team_assignments
            .get(team_id)
            .map(|n| n.value().clone())
    }

    /// Get the effective plan name for a team — explicit assignment if any,
    /// otherwise the default_team_plan. Returns None when neither is set.
    pub fn get_team_plan_name_effective(&self, team_id: &str) -> Option<String> {
        self.get_team_plan_name(team_id)
            .or_else(|| self.get_default_team_plan_name())
    }

    /// Try to acquire a concurrency slot for a key.
    /// Returns a guard that decrements on drop, or None if limit exceeded.
    pub fn try_acquire(&self, key_hash: &str, limit: u32) -> Option<ConcurrencyGuard> {
        Self::try_acquire_inner(&self.key_concurrency_counters, key_hash, limit)
    }

    /// Try to acquire a concurrency slot for a team.
    pub fn try_acquire_team(&self, team_id: &str, limit: u32) -> Option<ConcurrencyGuard> {
        Self::try_acquire_inner(&self.team_concurrency_counters, team_id, limit)
    }

    fn try_acquire_inner(
        counters: &DashMap<String, Arc<AtomicU32>>,
        id: &str,
        limit: u32,
    ) -> Option<ConcurrencyGuard> {
        let counter_ref = counters
            .entry(id.to_string())
            .or_insert_with(|| Arc::new(AtomicU32::new(0)));
        let counter = counter_ref.value().clone();
        let prev = counter.fetch_add(1, Ordering::Relaxed);
        if prev >= limit {
            counter.fetch_sub(1, Ordering::Relaxed);
            None
        } else {
            Some(ConcurrencyGuard { counter })
        }
    }

    // ── Plan CRUD ──────────────────────────────────────────────

    pub fn upsert_plan(&self, plan: RateLimitPlan) {
        let name = plan.name.clone();
        self.plans.insert(name, plan);
    }

    pub fn get_plan(&self, name: &str) -> Option<RateLimitPlan> {
        self.plans.get(name).map(|r| r.value().clone())
    }

    pub fn list_plans(&self) -> Vec<RateLimitPlan> {
        self.plans.iter().map(|r| r.value().clone()).collect()
    }

    /// Delete a plan and remove all key/team assignments referencing it.
    /// In-flight concurrency counters are untouched — they drain naturally
    /// as guards are dropped. Explicit "no plan" assignments (Some(None)) are
    /// preserved — they don't reference any plan name.
    pub fn delete_plan(&self, name: &str) -> bool {
        self.key_assignments.retain(|_, explicit| match explicit {
            None => true,
            Some(p) => p != name,
        });
        self.team_assignments
            .retain(|_, plan_name| plan_name != name);
        self.plans.remove(name).is_some()
    }

    // ── Key assignment CRUD ────────────────────────────────────

    /// Assign a key to a plan. Rejects if the plan's type=Team — team plans
    /// cannot be assigned to individual keys. The caller (dashboard) should
    /// catch this and fall back to default_plan with a warning.
    pub fn assign_key(&self, key_hash: &str, plan_name: &str) -> Result<(), String> {
        self.validate_plan_for_key(plan_name, key_hash)?;
        self.apply_key_assignment(key_hash, plan_name);
        Ok(())
    }

    /// Apply a key→plan assignment to memory without re-validating. Used by
    /// `assign_key_db` after the type check has already passed and the DB
    /// row is committed — avoids running the same check twice.
    fn apply_key_assignment(&self, key_hash: &str, plan_name: &str) {
        self.key_assignments
            .insert(key_hash.to_string(), Some(plan_name.to_string()));
    }

    /// Validate that `plan_name` may be assigned to a key: the plan must
    /// exist and must not be type=Team. Shared by `assign_key` /
    /// `assign_key_db` and by the dashboard's pre-INSERT validation so the
    /// two can never drift apart. `key_hash` is only used in error messages
    /// (callers that have not generated the key yet may pass a placeholder).
    pub fn validate_plan_for_key(&self, plan_name: &str, key_hash: &str) -> Result<(), String> {
        let plan = self
            .plans
            .get(plan_name)
            .map(|r| r.value().clone())
            .ok_or_else(|| format!("Plan '{}' not found", plan_name))?;
        if plan.r#type == PlanType::Team {
            return Err(format!(
                "Plan '{}' is type=team, cannot be assigned to key '{}'. \
                 Use a type=key plan or default_plan.",
                plan_name, key_hash
            ));
        }
        Ok(())
    }

    /// Mark a key as explicitly having no plan. Distinct from `unassign_key`
    /// (which removes the row entirely): this writes `Some(None)` so the key
    /// does NOT fall back to default_plan at runtime. The user has actively
    /// opted out of plan-based limits.
    pub fn assign_key_no_plan(&self, key_hash: &str) {
        self.key_assignments.insert(key_hash.to_string(), None);
    }

    pub fn unassign_key(&self, key_hash: &str) -> bool {
        self.key_assignments.remove(key_hash).is_some()
    }

    pub fn list_assignments(&self) -> Vec<(String, Option<String>)> {
        self.key_assignments
            .iter()
            .map(|r| (r.key().clone(), r.value().clone()))
            .collect()
    }

    /// Read the current concurrency count for a key.
    pub fn get_concurrency(&self, key_hash: &str) -> u32 {
        self.key_concurrency_counters
            .get(key_hash)
            .map(|c| c.value().load(Ordering::Relaxed))
            .unwrap_or(0)
    }

    /// Read the current concurrency count for a team.
    pub fn get_team_concurrency(&self, team_id: &str) -> u32 {
        self.team_concurrency_counters
            .get(team_id)
            .map(|c| c.value().load(Ordering::Relaxed))
            .unwrap_or(0)
    }

    // ── Team assignment CRUD ───────────────────────────────────

    /// Assign a team to a plan. Rejects if the plan's type=Key.
    pub fn assign_team(&self, team_id: &str, plan_name: &str) -> Result<(), String> {
        self.validate_plan_for_team(plan_name, team_id)?;
        self.apply_team_assignment(team_id, plan_name);
        Ok(())
    }

    /// Apply a team→plan assignment to memory without re-validating. Used by
    /// `assign_team_db` after the type check has already passed.
    fn apply_team_assignment(&self, team_id: &str, plan_name: &str) {
        self.team_assignments
            .insert(team_id.to_string(), plan_name.to_string());
    }

    /// Type-only check used by `assign_team_db` to fail fast before any DB
    /// write. Same rule as `assign_team`: type=key plans cannot be assigned
    /// to teams.
    fn validate_plan_for_team(&self, plan_name: &str, team_id: &str) -> Result<(), String> {
        let plan = self
            .plans
            .get(plan_name)
            .map(|r| r.value().clone())
            .ok_or_else(|| format!("Plan '{}' not found", plan_name))?;
        if plan.r#type == PlanType::Key {
            return Err(format!(
                "Plan '{}' is type=key, cannot be assigned to team '{}'. \
                 Use a type=team plan.",
                plan_name, team_id
            ));
        }
        Ok(())
    }

    pub fn unassign_team(&self, team_id: &str) -> bool {
        self.team_assignments.remove(team_id).is_some()
    }

    pub fn list_team_assignments(&self) -> Vec<(String, String)> {
        self.team_assignments
            .iter()
            .map(|r| (r.key().clone(), r.value().clone()))
            .collect()
    }

    // ── Persistence helpers ───────────────────────────────────

    /// Snapshot all key→plan assignments (read-only inspection).
    /// Returns the explicit choice (outer Option) per key — `None` (explicit
    /// no-plan) is distinct from a missing row (fall back to default plan).
    pub fn snapshot_assignments(&self) -> Vec<(String, Option<String>)> {
        self.key_assignments
            .iter()
            .map(|r| (r.key().clone(), r.value().clone()))
            .collect()
    }

    /// Snapshot all team→plan assignments (read-only inspection).
    pub fn snapshot_team_assignments(&self) -> Vec<(String, String)> {
        self.team_assignments
            .iter()
            .map(|r| (r.key().clone(), r.value().clone()))
            .collect()
    }

    /// Restore a single key→plan assignment from DB into memory.
    /// Called at startup. Does NOT validate plan existence (plan may be loaded later).
    /// `plan_name = None` means the user explicitly chose "no plan" — record
    /// it as `Some(None)` so runtime does NOT fall back to default_plan.
    pub fn restore_assignment(&self, key_hash: &str, plan_name: Option<&str>) {
        self.key_assignments
            .insert(key_hash.to_string(), plan_name.map(|s| s.to_string()));
    }

    /// Restore a single team→plan assignment from DB into memory.
    pub fn restore_team_assignment(&self, team_id: &str, plan_name: &str) {
        self.team_assignments
            .insert(team_id.to_string(), plan_name.to_string());
    }

    /// Remove an assignment from memory only (DB deletion handled separately).
    /// Returns true if the assignment existed.
    pub fn remove_assignment_persisted(&self, key_hash: &str) -> bool {
        self.key_assignments.remove(key_hash).is_some()
    }

    /// Remove a team assignment from memory only (DB deletion handled separately).
    pub fn remove_team_assignment_persisted(&self, team_id: &str) -> bool {
        self.team_assignments.remove(team_id).is_some()
    }

    /// Clear all plan definitions and default_plan/default_team_plan, but keep
    /// key/team assignments and concurrency counters intact. Used during hot-reload.
    pub fn clear_plans(&self) {
        self.plans.clear();
        let mut guard = self.default_plan_name.lock().unwrap();
        *guard = None;
        let mut team_guard = self.default_team_plan_name.lock().unwrap();
        *team_guard = None;
    }

    /// Remove assignments pointing to plans that no longer exist.
    /// Call after reloading plans to clean up orphaned entries. Explicit
    /// "no plan" assignments (Some(None)) are preserved — the user opted out
    /// of plan-based limits and that intent survives reloads.
    pub fn cleanup_assignments(&self) {
        self.key_assignments.retain(|_, explicit| match explicit {
            None => true, // explicit "no plan" — keep
            Some(name) => self.plans.contains_key(name),
        });
        self.team_assignments
            .retain(|_, plan_name| self.plans.contains_key(plan_name));
    }

    /// Remove concurrency entries with count==0 to free memory.
    /// Returns the count of removed entries.
    pub fn cleanup_concurrency(&self) -> usize {
        let before = self.key_concurrency_counters.len() + self.team_concurrency_counters.len();
        self.key_concurrency_counters
            .retain(|_, counter| counter.load(Ordering::Relaxed) > 0);
        self.team_concurrency_counters
            .retain(|_, counter| counter.load(Ordering::Relaxed) > 0);
        let after = self.key_concurrency_counters.len() + self.team_concurrency_counters.len();
        before - after
    }
}

impl Default for PlanStore {
    fn default() -> Self {
        Self::new()
    }
}

// ═══════════════════════════════════════════════════════════
// DB operations (boom_limiter owns plan + assignment tables)
// ═══════════════════════════════════════════════════════════

/// Row for plan snapshot queries.
///
/// Schema assumption: `boom_rate_limit_plan` has a single unprefixed set of
/// limit columns (a plan is a generic template — `type` only gates which
/// entity it can be assigned to). The old `key_*` / `team_*` columns were
/// dropped/renamed by `plan_alter_ddl`.
#[derive(Debug, FromRow)]
pub struct PlanRow {
    pub name: String,
    pub r#type: Option<String>,
    pub member_plan: Option<String>,
    pub concurrency_limit: Option<i32>,
    pub rpm_limit: Option<i64>,
    pub tpm_limit: Option<i64>,
    pub window_limits: serde_json::Value,
    pub total_token_limit: Option<i64>,
    pub total_cost_limit_micros: Option<i64>,
    pub schedule: serde_json::Value,
    pub is_default: Option<bool>,
    pub is_default_team: Option<bool>,
}

/// Column list shared by the seed INSERT and the snapshot SELECT. Kept as a
/// named const so the guard test (tests::plan_seed_and_snapshot_sql_cover_
/// flag_columns) checks the SAME strings production code executes — a column
/// dropped here fails the test instead of silently lossing the DB round-trip.
pub(crate) const PLAN_SEED_INSERT_SQL: &str = r#"INSERT INTO boom_rate_limit_plan
                   (name, type, member_plan,
                    concurrency_limit, rpm_limit, tpm_limit,
                    window_limits, total_token_limit, total_cost_limit_micros,
                    schedule, is_default, is_default_team, source)
                   VALUES ($1, $2, $3,
                           $4, $5, $6,
                           $7, $8, $9,
                           $10, $11, $12, 'yaml')"#;

pub(crate) const PLAN_SNAPSHOT_SELECT_SQL: &str = r#"SELECT name, type, member_plan,
                      concurrency_limit, rpm_limit, tpm_limit,
                      window_limits, total_token_limit, total_cost_limit_micros,
                      schedule, is_default, is_default_team
               FROM boom_rate_limit_plan ORDER BY name"#;

impl PlanStore {
    /// Seed plans from YAML into an EMPTY boom_rate_limit_plan table (DB
    /// first-boot import). Rows carry source='yaml' provenance; default-plan
    /// pointers are materialized into the is_default / is_default_team flag
    /// columns. Runs on a transaction connection held by the caller
    /// (`seed_if_empty`) — the caller guarantees the table is empty and the
    /// seed is serialized by an advisory lock.
    pub async fn seed_plans_db<E: boom_db::BiExec>(
        mut conn: E,
        plans: &[(String, &RateLimitPlan)],
        default_plan_name: Option<&str>,
        default_team_plan_name: Option<&str>,
    ) -> Result<usize, DbError> {
        for (name, pc) in plans {
            let wl = serde_json::to_value(&pc.window_limits).unwrap_or(serde_json::json!([]));
            let schedule_json = serde_json::to_value(
                pc.schedule
                    .iter()
                    .map(|s| {
                        serde_json::json!({
                            "hours": s.hours,
                            "concurrency_limit": s.concurrency_limit,
                            "rpm_limit": s.rpm_limit,
                            "tpm_limit": s.tpm_limit,
                            "window_limits": s.window_limits,
                        })
                    })
                    .collect::<Vec<_>>(),
            )
            .unwrap_or(serde_json::json!([]));
            let is_default = default_plan_name == Some(name.as_str());
            let is_default_team = default_team_plan_name == Some(name.as_str());
            let type_str = match pc.r#type {
                PlanType::Key => "key",
                PlanType::Team => "team",
            };

            q(PLAN_SEED_INSERT_SQL)
                .bind(name)
                .bind(type_str)
                .bind(&pc.member_plan)
                .bind(pc.concurrency_limit.map(|v| v as i32))
                .bind(pc.rpm_limit.map(|v| v as i64))
                .bind(pc.tpm_limit.map(|v| v as i64))
                .bind(&wl)
                .bind(pc.total_token_limit.map(|v| v as i64))
                .bind(pc.total_cost_limit.map(decimal_to_micros))
                .bind(&schedule_json)
                .bind(is_default)
                .bind(is_default_team)
                .execute(&mut conn)
                .await?;
        }

        tracing::info!("Seeded {} plan(s) from YAML into DB", plans.len());
        Ok(plans.len())
    }

    /// Adopt-pass backfill of the default_team_plan pointer for databases
    /// from the dual-source era: the old sync persisted is_default (key
    /// plans) but default_team_plan lived only in memory + YAML. Clears
    /// any existing flag rows, then sets the named plan; returns rows
    /// affected by the set (0 = plan name not in DB — caller warns).
    /// Runs on the caller's transaction connection (`seed_if_empty`),
    /// before the seed marker lands (exactly-once).
    pub async fn adopt_default_team_plan_db<E: boom_db::BiExec>(
        mut conn: E,
        plan_name: &str,
    ) -> Result<u64, DbError> {
        q(
            "UPDATE boom_rate_limit_plan SET is_default_team = false WHERE is_default_team",
        )
        .execute(&mut conn)
        .await?;
        let adopted = q(
            "UPDATE boom_rate_limit_plan SET is_default_team = true, updated_at = NOW() WHERE name = $1",
        )
        .bind(plan_name)
        .execute(&mut conn)
        .await?;
        Ok(adopted.rows_affected())
    }

    /// Restore key→plan assignments from DB.
    pub async fn restore_assignments_from_db(&self, pool: &boom_db::DbPool) {
        match qa::<(String, Option<String>)>(
            r#"SELECT key_hash, plan_name FROM boom_key_plan_assignment"#,
        )
        .fetch_all(pool)
        .await
        {
            Ok(rows) => {
                let count = rows.len();
                for (key_hash, plan_name) in rows {
                    self.restore_assignment(&key_hash, plan_name.as_deref());
                }
                tracing::info!("Restored {} key→plan assignment(s) from DB", count);
            }
            Err(e) => {
                tracing::error!("Failed to restore assignments: {}", e);
            }
        }
    }

    /// Restore team→plan assignments from DB.
    pub async fn restore_team_assignments_from_db(&self, pool: &boom_db::DbPool) {
        match qa::<(String, String)>(
            r#"SELECT team_id, plan_name FROM boom_team_plan_assignment"#,
        )
        .fetch_all(pool)
        .await
        {
            Ok(rows) => {
                let count = rows.len();
                for (team_id, plan_name) in rows {
                    self.restore_team_assignment(&team_id, &plan_name);
                }
                tracing::info!("Restored {} team→plan assignment(s) from DB", count);
            }
            Err(e) => {
                tracing::error!("Failed to restore team assignments: {}", e);
            }
        }
    }

    /// Diff-reconcile key and team assignments from DB — the revision-
    /// broadcast reaction for CATEGORY_ASSIGNMENT. Unlike the boot-time
    /// restores (which run on an empty map), this never clears the maps:
    /// rows absent from DB are removed one-by-one while traffic keeps
    /// reading the survivors, so admission decisions continue on the old
    /// state while the diff applies. Explicit no-plan rows
    /// (plan_name NULL → Some(None)) keep their three-state meaning.
    pub async fn reconcile_assignments_from_db(
        &self,
        pool: &boom_db::DbPool,
    ) -> Result<(), DbError> {
        let rows = qa::<(String, Option<String>)>(
            r#"SELECT key_hash, plan_name FROM boom_key_plan_assignment"#,
        )
        .fetch_all(pool)
        .await?;
        let desired: std::collections::HashMap<String, Option<String>> = rows.into_iter().collect();
        let stale: Vec<String> = self
            .key_assignments
            .iter()
            .map(|e| e.key().clone())
            .filter(|k| !desired.contains_key(k))
            .collect();
        for key_hash in &stale {
            self.key_assignments.remove(key_hash);
        }
        for (key_hash, plan_name) in &desired {
            self.restore_assignment(key_hash, plan_name.as_deref());
        }
        tracing::info!(
            applied = desired.len(),
            removed = stale.len(),
            "Reconciled key→plan assignments from DB"
        );

        let rows = qa::<(String, String)>(
            r#"SELECT team_id, plan_name FROM boom_team_plan_assignment"#,
        )
        .fetch_all(pool)
        .await?;
        let desired: std::collections::HashMap<String, String> = rows.into_iter().collect();
        let stale: Vec<String> = self
            .team_assignments
            .iter()
            .map(|e| e.key().clone())
            .filter(|k| !desired.contains_key(k))
            .collect();
        for team_id in &stale {
            self.team_assignments.remove(team_id);
        }
        for (team_id, plan_name) in &desired {
            self.restore_team_assignment(team_id, plan_name);
        }
        tracing::info!(
            applied = desired.len(),
            removed = stale.len(),
            "Reconciled team→plan assignments from DB"
        );

        // Deliberately NO trailing cleanup_assignments() here. The stale-diff
        // above already removes rows that vanished from the DB (delete_plan_db
        // cascades assignment rows AND bumps both categories, so the plan
        // reconcile on peers removes the plan itself). A retain-pass against
        // the CURRENT plans map would instead wipe freshly restored bindings
        // whenever the assignment category dispatches before the plan
        // category (HashMap iteration order in the revision watcher — first
        // dispatch after boot on an empty PlanStore) or when a plan bump
        // signal is lost: the plan arrives one reconcile later, and a binding
        // removed here stays missing until the NEXT assignment bump, leaving
        // the key unlimited (MI-018). A binding that names a plan not yet in
        // the map is inert (resolve_plan → None → default plan) and self-
        // heals the moment the plan reconcile lands.
        Ok(())
    }

    /// Upsert a plan in DB (source='db') and update memory.
    pub async fn upsert_plan_db(
        &self,
        pool: &boom_db::DbPool,
        plan: &RateLimitPlan,
    ) -> Result<(), DbError> {
        let wl = serde_json::to_value(&plan.window_limits).unwrap_or(serde_json::json!([]));
        let schedule_json = serde_json::to_value(
            plan.schedule
                .iter()
                .map(|s| {
                    serde_json::json!({
                        "hours": s.hours,
                        "concurrency_limit": s.concurrency_limit,
                        "rpm_limit": s.rpm_limit,
                        "tpm_limit": s.tpm_limit,
                        "window_limits": s.window_limits,
                    })
                })
                .collect::<Vec<_>>(),
        )
        .unwrap_or(serde_json::json!([]));

        let name = &plan.name;
        let type_str = match plan.r#type {
            PlanType::Key => "key",
            PlanType::Team => "team",
        };

        boom_db::gaussdb_upsert!(
            pool,
            || q(
                r#"UPDATE boom_rate_limit_plan
                   SET type = $2, member_plan = $3,
                       concurrency_limit = $4, rpm_limit = $5,
                       tpm_limit = $6,
                       window_limits = $7,
                       total_token_limit = $8, total_cost_limit_micros = $9,
                       schedule = $10, source = 'db', updated_at = NOW()
                   WHERE name = $1"#,
            )
            .bind(name)
            .bind(type_str)
            .bind(&plan.member_plan)
            .bind(plan.concurrency_limit.map(|v| v as i32))
            .bind(plan.rpm_limit.map(|v| v as i64))
            .bind(plan.tpm_limit.map(|v| v as i64))
            .bind(&wl)
            .bind(plan.total_token_limit.map(|v| v as i64))
            .bind(plan.total_cost_limit.map(decimal_to_micros))
            .bind(&schedule_json),
            || q(
                r#"INSERT INTO boom_rate_limit_plan
                   (name, type, member_plan,
                    concurrency_limit, rpm_limit, tpm_limit,
                    window_limits, total_token_limit, total_cost_limit_micros,
                    schedule, is_default, source)
                   VALUES ($1, $2, $3,
                           $4, $5, $6,
                           $7, $8, $9,
                           $10, false, 'db')"#,
            )
            .bind(name)
            .bind(type_str)
            .bind(&plan.member_plan)
            .bind(plan.concurrency_limit.map(|v| v as i32))
            .bind(plan.rpm_limit.map(|v| v as i64))
            .bind(plan.tpm_limit.map(|v| v as i64))
            .bind(&wl)
            .bind(plan.total_token_limit.map(|v| v as i64))
            .bind(plan.total_cost_limit.map(decimal_to_micros))
            .bind(&schedule_json)
        )?;

        self.upsert_plan(plan.clone());
        boom_state::revision::bump_best_effort(pool, boom_state::revision::CATEGORY_PLAN).await;
        Ok(())
    }

    /// Delete a plan from DB and memory. Assignment rows (key + team)
    /// referencing the plan are removed in the same call — orphaned
    /// assignments must not survive the delete (they would resurrect as
    /// silent default-plan followers on the next restore).
    pub async fn delete_plan_db(
        &self,
        pool: &boom_db::DbPool,
        name: &str,
    ) -> Result<bool, DbError> {
        let result = q(r#"DELETE FROM boom_rate_limit_plan WHERE name = $1"#)
            .bind(name)
            .execute(pool)
            .await?;

        if result.rows_affected() > 0 {
            q(r#"DELETE FROM boom_key_plan_assignment WHERE plan_name = $1"#)
                .bind(name)
                .execute(pool)
                .await?;
            q(r#"DELETE FROM boom_team_plan_assignment WHERE plan_name = $1"#)
                .bind(name)
                .execute(pool)
                .await?;
            self.delete_plan(name);
            // Plan deletion also removes assignment rows — both categories
            // changed for peers.
            boom_state::revision::bump_best_effort(pool, boom_state::revision::CATEGORY_PLAN).await;
            boom_state::revision::bump_best_effort(pool, boom_state::revision::CATEGORY_ASSIGNMENT)
                .await;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Assign a key to a plan in DB and memory.
    ///
    /// Type check runs first — before any DB write — so a type=team plan
    /// cannot dirty the `boom_key_plan_assignment` table. The in-memory
    /// `assign_key` call after the DB write is a no-op type-wise (already
    /// validated); it just applies the assignment to memory.
    pub async fn assign_key_db(
        &self,
        pool: &boom_db::DbPool,
        key_hash: &str,
        plan_name: &str,
    ) -> Result<(), String> {
        self.validate_plan_for_key(plan_name, key_hash)?;
        upsert_plan_assignment(
            pool,
            "boom_key_plan_assignment",
            "key_hash",
            key_hash,
            Some(plan_name),
        )
        .await
        .map_err(|e| match e {
            UpsertAssignmentError::Db(err) => format!("DB error: {}", err),
            UpsertAssignmentError::NotLanded(insert_err) => format!(
                "Failed to persist plan assignment '{}' (INSERT error: {})",
                plan_name, insert_err
            ),
        })?;

        // DB succeeded — now safe to update memory.
        self.apply_key_assignment(key_hash, plan_name);
        boom_state::revision::bump_best_effort(pool, boom_state::revision::CATEGORY_ASSIGNMENT)
            .await;
        Ok(())
    }

    /// Mark a key as explicitly having no plan (DB + memory). Distinct from
    /// `unassign_key_db`: this writes a row with `plan_name IS NULL` so the
    /// runtime knows the user actively opted out of plan-based limits, and
    /// must NOT fall back to default_plan.
    ///
    /// Returns Err if neither UPDATE nor INSERT could persist the NULL row —
    /// e.g. when `assignment_alter_ddl` failed silently (some GaussDB/openGauss
    /// versions reject DROP NOT NULL on distributed tables) and the column is
    /// still NOT NULL. Catching this here surfaces the migration gap to the
    /// dashboard (400 response) instead of silently writing memory-only state
    /// that disappears on restart.
    pub async fn assign_key_no_plan_db(
        &self,
        pool: &boom_db::DbPool,
        key_hash: &str,
    ) -> Result<(), String> {
        upsert_plan_assignment(
            pool,
            "boom_key_plan_assignment",
            "key_hash",
            key_hash,
            None,
        )
        .await
        .map_err(|e| match e {
            UpsertAssignmentError::Db(err) => format!("DB error: {}", err),
            UpsertAssignmentError::NotLanded(insert_err) => format!(
                "Failed to persist 'no plan' assignment (INSERT error: {}). \
                 The boom_key_plan_assignment.plan_name column may still be NOT NULL — \
                 check that assignment_alter_ddl ran successfully on this DB.",
                insert_err
            ),
        })?;

        self.assign_key_no_plan(key_hash);
        boom_state::revision::bump_best_effort(pool, boom_state::revision::CATEGORY_ASSIGNMENT)
            .await;
        Ok(())
    }

    /// Unassign a key from its plan in DB and memory.
    pub async fn unassign_key_db(
        &self,
        pool: &boom_db::DbPool,
        key_hash: &str,
    ) -> Result<bool, String> {
        let result = q(r#"DELETE FROM boom_key_plan_assignment WHERE key_hash = $1"#)
            .bind(key_hash)
            .execute(pool)
            .await
            .map_err(|e| format!("DB error: {}", e))?;

        if result.rows_affected() > 0 {
            self.unassign_key(key_hash);
            boom_state::revision::bump_best_effort(pool, boom_state::revision::CATEGORY_ASSIGNMENT)
                .await;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Assign a team to a plan in DB and memory.
    ///
    /// Type check runs first — before any DB write — so a type=key plan
    /// cannot dirty the `boom_team_plan_assignment` table.
    pub async fn assign_team_db(
        &self,
        pool: &boom_db::DbPool,
        team_id: &str,
        plan_name: &str,
    ) -> Result<(), String> {
        self.validate_plan_for_team(plan_name, team_id)?;
        upsert_plan_assignment(
            pool,
            "boom_team_plan_assignment",
            "team_id",
            team_id,
            Some(plan_name),
        )
        .await
        .map_err(|e| match e {
            UpsertAssignmentError::Db(err) => format!("DB error: {}", err),
            UpsertAssignmentError::NotLanded(insert_err) => format!(
                "Failed to persist team plan assignment '{}' (INSERT error: {})",
                plan_name, insert_err
            ),
        })?;
        self.apply_team_assignment(team_id, plan_name);
        boom_state::revision::bump_best_effort(pool, boom_state::revision::CATEGORY_ASSIGNMENT)
            .await;
        Ok(())
    }

    /// Unassign a team from its plan in DB and memory.
    pub async fn unassign_team_db(
        &self,
        pool: &boom_db::DbPool,
        team_id: &str,
    ) -> Result<bool, String> {
        let result = q(r#"DELETE FROM boom_team_plan_assignment WHERE team_id = $1"#)
            .bind(team_id)
            .execute(pool)
            .await
            .map_err(|e| format!("DB error: {}", e))?;
        if result.rows_affected() > 0 {
            self.unassign_team(team_id);
            boom_state::revision::bump_best_effort(pool, boom_state::revision::CATEGORY_ASSIGNMENT)
                .await;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Snapshot all plans from DB (for config export).
    pub async fn snapshot_plans_db(pool: &boom_db::DbPool) -> Result<Vec<PlanRow>, DbError> {
        qa::<PlanRow>(PLAN_SNAPSHOT_SELECT_SQL)
            .fetch_all(pool)
            .await
    }
}

/// Failure modes of [`upsert_plan_assignment`].
enum UpsertAssignmentError {
    /// A statement hit a DB error (first UPDATE, INSERT, or retry UPDATE).
    Db(DbError),
    /// The INSERT failed AND the retry UPDATE affected 0 rows — the row never
    /// landed, so callers must not apply memory state on top of it.
    NotLanded(DbError),
}

/// Persist a plan-assignment row with the GaussDB-compatible upsert
/// (no ON CONFLICT support): UPDATE → 0 rows → INSERT → on failure → UPDATE
/// again. `plan_name = None` writes the explicit "no plan" NULL row.
///
/// The retry is verified: 0 affected rows means the row never reached the DB,
/// and returning Ok would leave memory-only state that disappears on restart.
/// `table` / `key_col` are fixed constants from this file, not user input.
async fn upsert_plan_assignment(
    pool: &boom_db::DbPool,
    table: &str,
    key_col: &str,
    key_val: &str,
    plan_name: Option<&str>,
) -> Result<(), UpsertAssignmentError> {
    let update_sql = format!(r#"UPDATE {table} SET plan_name = $2 WHERE {key_col} = $1"#);
    let insert_sql = format!(
        r#"INSERT INTO {table} ({key_col}, plan_name, assigned_at) VALUES ($1, $2, NOW())"#
    );
    let updated = q(update_sql.as_str())
        .bind(key_val)
        .bind(plan_name)
        .execute(pool)
        .await
        .map_err(UpsertAssignmentError::Db)?;
    if updated.rows_affected() == 0 {
        if let Err(insert_err) = q(insert_sql.as_str())
            .bind(key_val)
            .bind(plan_name)
            .execute(pool)
            .await
        {
            let retry = q(update_sql.as_str())
                .bind(key_val)
                .bind(plan_name)
                .execute(pool)
                .await
                .map_err(UpsertAssignmentError::Db)?;
            if retry.rows_affected() == 0 {
                return Err(UpsertAssignmentError::NotLanded(insert_err));
            }
        }
    }
    Ok(())
}

/// Convert a DB plan row to a RateLimitPlan.
///
/// Backward compat: if `type` column is NULL (pre-migration DB), defaults to `Key`.
pub fn row_to_plan(row: &PlanRow) -> RateLimitPlan {
    let plan_type = match row.r#type.as_deref() {
        Some("team") => PlanType::Team,
        _ => PlanType::Key,
    };
    RateLimitPlan {
        name: row.name.clone(),
        r#type: plan_type,
        member_plan: row.member_plan.clone(),
        concurrency_limit: row.concurrency_limit.map(|v| v as u32),
        rpm_limit: row.rpm_limit.map(|v| v as u64),
        tpm_limit: row.tpm_limit.map(|v| v as u64),
        window_limits: parse_window_limits(&row.window_limits),
        total_token_limit: row.total_token_limit.map(|v| v as u64),
        total_cost_limit: row.total_cost_limit_micros.map(micros_to_decimal),
        schedule: parse_schedule(&row.schedule),
    }
}

fn parse_window_limits(value: &serde_json::Value) -> Vec<WindowLimit> {
    // The DB column stores the serde-serialized form of `Vec<WindowLimit>`.
    // We round-trip via the same custom deserializer the YAML path uses, so
    // both compact-array and verbose-object forms survive a write-then-read.
    // Old rows written as `[[count, window_secs]]` (legacy 2-element form)
    // won't fit the 4-element array helper; fall back to interpreting them
    // as `(counts=count, window_secs)` entries with the other dims None.
    let arr = match value.as_array() {
        Some(a) => a,
        None => return Vec::new(),
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        if let Some(a) = item.as_array() {
            // Compact array form.
            match a.len() {
                4 => {
                    // [counts, tokens, costs, window_secs] — null for unused dims.
                    let counts = a[0].as_u64();
                    let tokens = a[1].as_u64();
                    let costs = a[2]
                        .as_str()
                        .and_then(|s| Decimal::from_str(s).ok())
                        .or_else(|| a[2].as_f64().and_then(Decimal::from_f64));
                    let window_secs = a[3].as_u64().unwrap_or(60);
                    out.push(WindowLimit {
                        counts,
                        tokens,
                        costs,
                        window_secs,
                    });
                }
                2 => {
                    // Legacy 2-element form: [count, window_secs].
                    if let (Some(c), Some(s)) = (a[0].as_u64(), a[1].as_u64()) {
                        out.push(WindowLimit {
                            counts: Some(c),
                            tokens: None,
                            costs: None,
                            window_secs: s,
                        });
                    }
                }
                _ => continue,
            }
        } else if let Some(obj) = item.as_object() {
            // Verbose object form.
            let counts = obj.get("counts").and_then(|v| v.as_u64());
            let tokens = obj.get("tokens").and_then(|v| v.as_u64());
            let costs = obj
                .get("costs")
                .and_then(|v| v.as_str())
                .and_then(|s| Decimal::from_str(s).ok())
                .or_else(|| {
                    obj.get("costs")
                        .and_then(|v| v.as_f64())
                        .and_then(Decimal::from_f64)
                });
            let window_secs = obj
                .get("window_secs")
                .and_then(|v| v.as_u64())
                .unwrap_or(60);
            out.push(WindowLimit {
                counts,
                tokens,
                costs,
                window_secs,
            });
        }
    }
    out
}

fn parse_schedule(value: &serde_json::Value) -> Vec<ScheduleSlot> {
    value
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let obj = item.as_object()?;
                    let empty_arr = serde_json::Value::Array(vec![]);
                    let conc = obj
                        .get("concurrency_limit")
                        .and_then(|v| v.as_u64())
                        .map(|v| v as u32);
                    let rpm = obj.get("rpm_limit").and_then(|v| v.as_u64());
                    let tpm = obj.get("tpm_limit").and_then(|v| v.as_u64());
                    let wl = parse_window_limits(obj.get("window_limits").unwrap_or(&empty_arr));
                    Some(ScheduleSlot {
                        hours: obj.get("hours")?.as_str()?.to_string(),
                        concurrency_limit: conc,
                        rpm_limit: rpm,
                        tpm_limit: tpm,
                        window_limits: wl,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

// ────────────────────────────────────────────────────────────
// ConcurrencyGuard — RAII auto-decrement
// ────────────────────────────────────────────────────────────

/// RAII guard that decrements the concurrency counter on drop.
pub struct ConcurrencyGuard {
    counter: Arc<AtomicU32>,
}

impl Drop for ConcurrencyGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::Relaxed);
    }
}

// ────────────────────────────────────────────────────────────
// GuardedStream — drops guard when stream ends
// ────────────────────────────────────────────────────────────

/// Stream wrapper that holds a concurrency guard.
/// When the stream ends (returns `None`) or is dropped (client disconnect),
/// the guard is released automatically.
pub struct GuardedStream<S> {
    inner: S,
    guard: Option<ConcurrencyGuard>,
}

impl<S> GuardedStream<S> {
    pub fn new(inner: S, guard: Option<ConcurrencyGuard>) -> Self {
        Self { inner, guard }
    }
}

impl<S: Stream + Unpin> Stream for GuardedStream<S> {
    type Item = S::Item;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        // Safety: GuardedStream<S> is Unpin when S: Unpin (all fields are Unpin).
        let this = self.get_mut();

        // Safety: S: Unpin.
        let result = Pin::new(&mut this.inner).poll_next(cx);

        if matches!(result, Poll::Ready(None)) {
            // Stream finished — release the guard.
            this.guard.take();
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use boom_core::types::{PlanType, WindowLimit};

    /// Guard: every plan SQL write/read surface must carry the full column set
    /// the PlanRow struct exposes (deployment_store.rs guard-test pattern).
    /// A column present in the struct but missing from the seed INSERT or the
    /// snapshot SELECT silently drops data on the DB round-trip — e.g. a
    /// forgotten is_default_team turns every export/reconcile into a lossy one.
    #[test]
    fn plan_seed_and_snapshot_sql_cover_flag_columns() {
        let flag_columns = ["is_default", "is_default_team"];
        for sql in [PLAN_SEED_INSERT_SQL, PLAN_SNAPSHOT_SELECT_SQL] {
            for col in flag_columns {
                assert!(
                    sql.contains(&format!(" {}", col))
                        || sql.contains(&format!("({col}"))
                        || sql.contains(&format!("({col},"))
                        || sql.contains(&format!(", {col}")),
                    "plan SQL is missing column `{col}` — keep seed INSERT and \
                     snapshot SELECT in sync with the boom_rate_limit_plan DDL",
                );
            }
        }
    }

    /// Cross-crate half of the CLAUDE.md §9 single-source-of-truth contract:
    /// the operator-facing `boom_rate_limit_plan` columns and
    /// `boom_config::manifest::rate_limit_plan_fields()` must describe the
    /// same field set, with the single name mapping
    /// `total_cost_limit` (struct/manifest, Decimal) ↔
    /// `total_cost_limit_micros` (DB column, i64). Bookkeeping columns
    /// (`is_default`, `is_default_team`, `source`, `updated_at`) are
    /// store-managed and intentionally unregistered. Bidirectional:
    /// - manifest field missing from SQL → dashboard edits a column that
    ///   never persists;
    /// - SQL column missing from manifest → dead config, invisible on the
    ///   dashboard.
    #[test]
    fn plan_sql_columns_match_manifest_fields() {
        fn sql_tokens(sql: &str) -> std::collections::HashSet<&str> {
            sql.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .collect()
        }

        let manifest_fields: Vec<&str> = boom_config::manifest::rate_limit_plan_fields()
            .iter()
            .map(|m| m.field)
            .collect();
        fn to_column(f: &str) -> &str {
            if f == "total_cost_limit" {
                "total_cost_limit_micros"
            } else {
                f
            }
        }

        for sql in [PLAN_SEED_INSERT_SQL, PLAN_SNAPSHOT_SELECT_SQL] {
            let tokens = sql_tokens(sql);
            for f in &manifest_fields {
                let col = to_column(f);
                assert!(
                    tokens.contains(col),
                    "manifest plan field `{}` (column `{col}`) is missing from \
                     the plan SQL — either the manifest is wrong or the store \
                     SQL lost a column. See CLAUDE.md §9.",
                    f
                );
            }
        }

        let operator_columns = [
            "name",
            "type",
            "member_plan",
            "concurrency_limit",
            "rpm_limit",
            "tpm_limit",
            "window_limits",
            "total_token_limit",
            "total_cost_limit_micros",
            "schedule",
        ];
        for col in operator_columns {
            let field = if col == "total_cost_limit_micros" {
                "total_cost_limit"
            } else {
                col
            };
            assert!(
                manifest_fields.contains(&field),
                "boom_rate_limit_plan column `{}` is missing from \
                 manifest::rate_limit_plan_fields() — it is dead config \
                 (invisible on the dashboard). See CLAUDE.md §9.",
                col
            );
        }
    }

    /// Two YAML forms — `rpm_limit: 2` vs `window_limits: [[2, null, null, 60]]`
    /// — must produce equivalent effective_limits. This is the regression guard
    /// for the boss-reported bug where commit counts were doubled when both
    /// forms were set (and effective_limits transparently passed rpm through
    /// alongside windows, leading the limiter to write twice to the same cache
    /// key). After normalization, the rpm form folds into the 60s window, so
    /// both forms map to the same single 60s counts entry.
    #[test]
    fn test_rpm_field_form_equals_window_limits_form() {
        let mut form_a = RateLimitPlan::default_for_test();
        form_a.name = "form_a".to_string();
        form_a.r#type = PlanType::Key;
        form_a.rpm_limit = Some(2);

        let mut form_b = RateLimitPlan::default_for_test();
        form_b.name = "form_b".to_string();
        form_b.r#type = PlanType::Key;
        form_b.window_limits = vec![WindowLimit {
            counts: Some(2),
            tokens: None,
            costs: None,
            window_secs: 60,
        }];

        let (_, windows_a, _) = form_a.effective_limits();
        let (_, windows_b, _) = form_b.effective_limits();

        // Both forms produce exactly one 60s window with counts=2.
        assert_eq!(windows_a.len(), 1, "form_a should produce one 60s entry");
        assert_eq!(windows_b.len(), 1, "form_b should produce one 60s entry");
        assert_eq!(windows_a[0].window_secs, 60);
        assert_eq!(windows_b[0].window_secs, 60);
        assert_eq!(windows_a[0].counts, Some(2));
        assert_eq!(windows_b[0].counts, Some(2));

        // No duplication: a single 60s counts entry, not two. This is the
        // core invariant — if the limiter wrote counts twice (once for rpm
        // field, once for 60s window), the effective allowance would be 1
        // instead of 2 (each commit subtracts 2 instead of 1).
        let counts_60s = windows_a
            .iter()
            .filter(|w| w.window_secs == 60 && w.counts.is_some())
            .count();
        assert_eq!(
            counts_60s, 1,
            "rpm_limit must fold into a single 60s counts entry, not duplicate"
        );
    }

    /// Explicit 60s window_limits wins over rpm_limit shorthand. This is the
    /// documented behavior in merge_shorthand: user config wins over shorthand.
    #[test]
    fn test_explicit_window_overrides_rpm_shorthand() {
        let mut plan = RateLimitPlan::default_for_test();
        plan.name = "mixed".to_string();
        plan.r#type = PlanType::Key;
        plan.rpm_limit = Some(2); // would default to counts=2 if no explicit 60s
        plan.window_limits = vec![WindowLimit {
            counts: Some(10),
            tokens: None,
            costs: None,
            window_secs: 60,
        }];

        let (_, windows, _) = plan.effective_limits();
        assert_eq!(windows.len(), 1);
        // The explicit counts=10 wins, not the rpm_limit shorthand of 2.
        assert_eq!(windows[0].counts, Some(10));
    }

    /// End-to-end regression test for the boss-reported bug:
    /// "key plan 配 `rpm_limit: 2`，但实际只允许 1 个请求".
    ///
    /// Pre-normalization root cause: effective_limits() returned BOTH a
    /// separate `rpm` field AND a `windows` vec containing the folded 60s
    /// counts entry. Callers passed both to commit_record, which wrote the
    /// same cache_key twice — doubling the per-commit weight.
    ///
    /// This test drives the FULL post-normalization pipeline:
    ///   plan config → effective_limits → peek_only → commit_counts → peek_only
    /// and asserts that rpm_limit=2 actually admits 2 requests.
    #[tokio::test]
    async fn test_rpm_limit_2_actually_allows_2_requests_e2e() {
        use crate::sliding_window::{QuotaScope, SlidingWindowLimiter};
        use boom_core::types::RateLimitKey;

        let mut plan = RateLimitPlan::default_for_test();
        plan.name = "rpm_only".to_string();
        plan.r#type = PlanType::Key;
        plan.rpm_limit = Some(2);

        let limiter = SlidingWindowLimiter::new();
        let key = RateLimitKey {
            key_hash: "rpm_e2e".to_string(),
            model: "gpt-4".to_string(),
        };
        let scope = QuotaScope::Key {
            key_hash: "rpm_e2e".to_string(),
        };

        // The post-normalization contract: caller ONLY passes windows (no
        // separate rpm field), exactly like check_plan_limits does.
        let (_, windows, _) = plan.effective_limits();
        assert_eq!(windows.len(), 1, "rpm_limit folds to one 60s entry");

        // Two requests pass.
        for i in 0..2 {
            let d = limiter.peek_only(&key, &windows, 1).await;
            assert!(d.allowed, "request {} must pass under rpm_limit=2", i + 1);
            // PlanCharge::commit drives this single call per layer:
            limiter.commit_counts(&key, &windows, 1);
            // PlanCharge::settle drives this single call per layer (zero
            // tokens for a pure-rpm plan, but exercises the path):
            limiter.settle_usage(&key, &scope, &windows, 0, 0, 0, 0, 0);
        }

        // Third request must be rejected. If commit_counts were double-writing
        // (the old bug), the counter would already be at 2 after the FIRST
        // request, and the second would have been rejected — never reaching
        // this third-request check.
        let d3 = limiter.peek_only(&key, &windows, 1).await;
        assert!(
            !d3.allowed,
            "third request must be rejected — if this fails, commit is double-writing"
        );
    }

    /// End-to-end test for the symmetric tpm_limit case. Same shape: tpm_limit
    /// folds into a 60s tokens entry, settle_usage must not double-count.
    /// Tokens dimension uses historical-cumulative semantics: peek rejects
    /// when `current >= limit` — the request that pushes the counter TO the
    /// limit was already allowed (at peek time, current was below), but the
    /// NEXT request after that is rejected.
    #[tokio::test]
    async fn test_tpm_limit_tokens_window_no_double_settle() {
        use crate::sliding_window::{QuotaScope, SlidingWindowLimiter};
        use boom_core::types::RateLimitKey;

        let mut plan = RateLimitPlan::default_for_test();
        plan.name = "tpm_only".to_string();
        plan.r#type = PlanType::Key;
        plan.tpm_limit = Some(100);

        let (_, windows, _) = plan.effective_limits();
        assert_eq!(windows.len(), 1, "tpm_limit folds to one 60s entry");
        assert_eq!(windows[0].tokens, Some(100), "folded into 60s tokens dim");

        let limiter = SlidingWindowLimiter::new();
        let key = RateLimitKey {
            key_hash: "tpm_e2e".to_string(),
            model: "gpt-4".to_string(),
        };
        let scope = QuotaScope::Key {
            key_hash: "tpm_e2e".to_string(),
        };

        // Settle 50 tokens. Counter=50, peek sees 50<100 → allowed.
        limiter.settle_usage(&key, &scope, &windows, 50, 0, 0, 0, 0);
        let d1 = limiter.peek_only(&key, &windows, 1).await;
        assert!(d1.allowed, "50 tokens against 100 limit must pass");
        // If settle were double-writing (the old bug), counter would already
        // be 100 here and d1 would have been rejected.

        // Settle another 49 (total=99). Peek sees 99<100 → allowed.
        // This is the "request that pushes the counter near the limit".
        limiter.settle_usage(&key, &scope, &windows, 49, 0, 0, 0, 0);
        let d2 = limiter.peek_only(&key, &windows, 1).await;
        assert!(d2.allowed, "99 tokens against 100 limit still allowed");

        // Settle 1 more (total=100). Peek sees 100>=100 → rejected.
        limiter.settle_usage(&key, &scope, &windows, 1, 0, 0, 0, 0);
        let d3 = limiter.peek_only(&key, &windows, 1).await;
        assert!(!d3.allowed, "100 tokens at the limit must reject (>=)");
    }

    impl RateLimitPlan {
        fn default_for_test() -> Self {
            RateLimitPlan {
                name: String::new(),
                r#type: PlanType::Key,
                member_plan: None,
                concurrency_limit: None,
                rpm_limit: None,
                tpm_limit: None,
                window_limits: Vec::new(),
                total_token_limit: None,
                total_cost_limit: None,
                schedule: Vec::new(),
            }
        }
    }

    /// Non-overlapping slots must pass — covers the cross-midnight case:
    /// "9:00-21:00" and "21:00-9:00" partition the full day with no gap and
    /// no overlap. This is the canonical "day/night split" config.
    #[test]
    fn test_schedule_overlap_ok_for_complementary_slots() {
        let mut plan = RateLimitPlan::default_for_test();
        plan.schedule = vec![
            ScheduleSlot {
                hours: "9:00-21:00".to_string(),
                ..Default::default()
            },
            ScheduleSlot {
                hours: "21:00-9:00".to_string(),
                ..Default::default()
            },
        ];
        assert!(plan.validate_schedule_overlap().is_ok());
    }

    /// Overlapping slots must be rejected — "9:00-21:00" and "10:00-11:00"
    /// share [600, 660). This is the bug the boss asked to prevent.
    #[test]
    fn test_schedule_overlap_rejects_nested_range() {
        let mut plan = RateLimitPlan::default_for_test();
        plan.schedule = vec![
            ScheduleSlot {
                hours: "9:00-21:00".to_string(),
                ..Default::default()
            },
            ScheduleSlot {
                hours: "10:00-11:00".to_string(),
                ..Default::default()
            },
        ];
        let err = plan.validate_schedule_overlap().unwrap_err();
        assert!(
            err.contains("overlap"),
            "error must mention overlap: {}",
            err
        );
        // Slot numbers are 1-indexed for user-facing display.
        assert!(err.contains("1") && err.contains("2"));
    }

    /// Slots 1 and 3 are both "21:00-9:00" — both cover [1260,1440)∪[0,540),
    /// so they overlap everywhere. Must reject. Slot 2 (9:00-21:00) doesn't
    /// matter — the pair (1,3) is enough to fail.
    #[test]
    fn test_schedule_overlap_rejects_identical_cross_midnight_pair() {
        let mut plan = RateLimitPlan::default_for_test();
        plan.schedule = vec![
            ScheduleSlot {
                hours: "21:00-9:00".to_string(),
                ..Default::default()
            },
            ScheduleSlot {
                hours: "9:00-21:00".to_string(),
                ..Default::default()
            },
            ScheduleSlot {
                hours: "21:00-9:00".to_string(),
                ..Default::default()
            },
        ];
        assert!(plan.validate_schedule_overlap().is_err());
    }
}
