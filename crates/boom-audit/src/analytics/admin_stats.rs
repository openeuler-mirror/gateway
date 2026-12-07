//! Admin stats pages' `boom_request_log` aggregations (§3 repatriation:
//! the table's SQL lives in boom-audit; the dashboard handlers only shape
//! JSON). All queries are verbatim moves from boom-dashboard
//! handlers_admin.rs — behavior-preserving.
//!
//! Distinct from the sibling modules: those serve the TTL-cached analytics
//! detail pages via `AnalyticsHub`; these serve manual-refresh admin
//! endpoints, so they are plain per-call queries with no cache.

use chrono::{DateTime, Utc};
use boom_db::DbPool;

// ═══════════════════════════════════════════════════════════
// Deployment 24h summary
// ═══════════════════════════════════════════════════════════

#[derive(Debug, sqlx::FromRow)]
pub struct DeploymentSummaryRow {
    pub deployment_id: String,
    pub total_requests: i64,
    pub input_count: i64,
    pub sum_input_tokens: i64,
    pub output_count: i64,
    pub sum_output_tokens: i64,
    pub ttft_count: i64,
    pub sum_ttft_ms: i64,
    pub sum_cached_tokens: i64,
    pub sum_cache_input_tokens: i64,
}

/// 24h per-deployment aggregates (2xx only, deployment_id NOT NULL).
pub async fn query_deployment_summary_24h(
    pool: &DbPool,
) -> Result<Vec<DeploymentSummaryRow>, sqlx::Error> {
    sqlx::query_as::<_, DeploymentSummaryRow>(
        r#"SELECT
             deployment_id,
             COUNT(*)::bigint AS total_requests,
             COUNT(input_tokens)::bigint AS input_count,
             COALESCE(SUM(input_tokens), 0)::bigint AS sum_input_tokens,
             COUNT(output_tokens)::bigint AS output_count,
             COALESCE(SUM(output_tokens), 0)::bigint AS sum_output_tokens,
             COUNT(ttft_ms)::bigint AS ttft_count,
             COALESCE(SUM(ttft_ms), 0)::bigint AS sum_ttft_ms,
             COALESCE(SUM(CASE WHEN cached_tokens IS NOT NULL AND COALESCE(input_tokens, 0) > 0 THEN cached_tokens END), 0)::bigint AS sum_cached_tokens,
             COALESCE(SUM(CASE WHEN cached_tokens IS NOT NULL AND COALESCE(input_tokens, 0) > 0 THEN input_tokens END), 0)::bigint AS sum_cache_input_tokens
           FROM boom_request_log
           WHERE created_at >= NOW() - INTERVAL '24 hours'
             AND deployment_id IS NOT NULL
             AND status_code >= 200 AND status_code < 300
           GROUP BY deployment_id"#,
    )
    .fetch_all(pool)
    .await
}

// ═══════════════════════════════════════════════════════════
// KVC hit calibration (predicted trie hit vs actual cached_tokens)
// ═══════════════════════════════════════════════════════════

/// One cell of the 10×10 joint distribution: requests whose predicted
/// (trie) hit ratio fell into `pred_bin` and actual (backend cached_tokens)
/// ratio into `actual_bin`. Bins are deciles — bin 0 = [0%,10%), bin 9 =
/// [90%,100%].
#[derive(Debug, sqlx::FromRow)]
pub struct KvcCalibCell {
    pub pred_bin: i32,
    pub actual_bin: i32,
    pub n: i64,
}

/// Exact aggregates over the same population as the grid. Ratios are kept as
/// raw sums so the frontend gets precise averages (bin midpoints would lose
/// precision). over/under use the ±10pt threshold on the exact per-request
/// ratios; diag (|diff| ≤ 10pt) = n − over − under.
#[derive(Debug, sqlx::FromRow)]
pub struct KvcCalibAgg {
    pub n: i64,
    pub sum_pred_hit: Option<i64>,
    pub sum_pred_input: Option<i64>,
    pub sum_actual_hit: Option<i64>,
    pub sum_actual_input: Option<i64>,
    pub over_n: Option<i64>,
    pub under_n: Option<i64>,
}

/// Result bundle: grid + exact aggregates + the excluded-request count.
#[derive(Debug)]
pub struct KvcCalibration {
    pub cells: Vec<KvcCalibCell>,
    pub agg: KvcCalibAgg,
    /// kvc-decision requests excluded from the calibration (no usable
    /// backend token numbers — no response, or the backend reported no
    /// usage). Surfaced as a footnote so "n" is never silently smaller
    /// than expected.
    pub excluded: i64,
}

/// Calibration for one window. Three queries in one transaction so the
/// grid, the aggregates and the excluded count describe the same snapshot.
pub async fn query_kvc_calibration(
    pool: &DbPool,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> Result<KvcCalibration, sqlx::Error> {
    let mut tx = boom_db::begin_with_timeout(pool).await?;

    // Joint 10×10 grid. kv_input_blocks > 0 selects exactly the requests
    // where the kvc policy made a real decision with at least one prefix
    // block (degraded/short-prefix requests have 0 and carry no
    // comparable prediction).
    let cells = sqlx::query_as::<_, KvcCalibCell>(
        r#"SELECT
             LEAST(FLOOR(kv_hit_blocks::float * 10 / kv_input_blocks), 9)::int AS pred_bin,
             LEAST(FLOOR(cached_tokens::float * 10 / input_tokens), 9)::int AS actual_bin,
             COUNT(*)::bigint AS n
           FROM boom_request_log
           WHERE created_at >= $1 AND created_at < $2
             AND kv_input_blocks > 0
             AND input_tokens > 0
             AND cached_tokens IS NOT NULL
           GROUP BY 1, 2"#,
    )
    .bind(from)
    .bind(to)
    .fetch_all(&mut *tx)
    .await?;

    let agg = sqlx::query_as::<_, KvcCalibAgg>(
        r#"SELECT
             COUNT(*)::bigint AS n,
             SUM(kv_hit_blocks)::bigint AS sum_pred_hit,
             SUM(kv_input_blocks)::bigint AS sum_pred_input,
             SUM(cached_tokens)::bigint AS sum_actual_hit,
             SUM(input_tokens)::bigint AS sum_actual_input,
             SUM(CASE WHEN kv_hit_blocks::float / kv_input_blocks
                        - cached_tokens::float / input_tokens > 0.10
                      THEN 1 ELSE 0 END)::bigint AS over_n,
             SUM(CASE WHEN cached_tokens::float / input_tokens
                        - kv_hit_blocks::float / kv_input_blocks > 0.10
                      THEN 1 ELSE 0 END)::bigint AS under_n
           FROM boom_request_log
           WHERE created_at >= $1 AND created_at < $2
             AND kv_input_blocks > 0
             AND input_tokens > 0
             AND cached_tokens IS NOT NULL"#,
    )
    .bind(from)
    .bind(to)
    .fetch_one(&mut *tx)
    .await?;

    let excluded = sqlx::query_scalar::<_, i64>(
        r#"SELECT COUNT(*)::bigint AS excluded
           FROM boom_request_log
           WHERE created_at >= $1 AND created_at < $2
             AND kv_input_blocks > 0
             AND (input_tokens IS NULL OR input_tokens = 0 OR cached_tokens IS NULL)"#,
    )
    .bind(from)
    .bind(to)
    .fetch_one(&mut *tx)
    .await?;

    tx.commit().await?;

    Ok(KvcCalibration {
        cells,
        agg,
        excluded,
    })
}

// ═══════════════════════════════════════════════════════════
// Time-windowed buckets (request rate + agent stats)
// ═══════════════════════════════════════════════════════════

#[derive(Debug, sqlx::FromRow)]
pub struct RateBucketRow {
    pub bucket_epoch: i64,
    pub model_name: String,
    pub deployment_id: String,
    pub total: i64,
}

/// Per (bucket, model, deployment) request counts for 2xx-free-window
/// charts (status_code = 200 only, matching the original query).
pub async fn query_request_rate_buckets(
    pool: &DbPool,
    from_epoch: i64,
    bucket_secs: i64,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> Result<Vec<RateBucketRow>, sqlx::Error> {
    sqlx::query_as::<_, RateBucketRow>(
        r#"SELECT
             (FLOOR((EXTRACT(EPOCH FROM created_at) - $1) / $2) * $2 + $1)::bigint AS bucket_epoch,
             COALESCE(model_name, '-') AS model_name,
             COALESCE(deployment_id, '_unknown') AS deployment_id,
             COUNT(*)::bigint AS total
           FROM boom_request_log
           WHERE created_at >= $3 AND created_at < $4
             AND status_code = 200
           GROUP BY 1, 2, 3
           ORDER BY 2, 3, 1"#,
    )
    .bind(from_epoch)
    .bind(bucket_secs)
    .bind(from)
    .bind(to)
    .fetch_all(pool)
    .await
}

#[derive(Debug, sqlx::FromRow)]
pub struct AgentBucketRow {
    pub bucket_epoch: i64,
    pub total: i64,
    pub anthropic: i64,
    pub input_tokens_total: i64,
    pub input_tokens_anthropic: i64,
    pub output_tokens_total: i64,
    pub output_tokens_anthropic: i64,
}

/// Per-bucket client-type breakdown (anthropic = /v1/messages% paths).
pub async fn query_agent_buckets(
    pool: &DbPool,
    from_epoch: i64,
    bucket_secs: i64,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> Result<Vec<AgentBucketRow>, sqlx::Error> {
    sqlx::query_as::<_, AgentBucketRow>(
        r#"SELECT
             (FLOOR((EXTRACT(EPOCH FROM created_at) - $1) / $2) * $2 + $1)::bigint AS bucket_epoch,
             COUNT(*)::bigint AS total,
             COUNT(CASE WHEN api_path LIKE '/v1/messages%' THEN 1 END)::bigint AS anthropic,
             COALESCE(SUM(input_tokens), 0)::bigint AS input_tokens_total,
             COALESCE(SUM(CASE WHEN api_path LIKE '/v1/messages%' THEN input_tokens END), 0)::bigint AS input_tokens_anthropic,
             COALESCE(SUM(output_tokens), 0)::bigint AS output_tokens_total,
             COALESCE(SUM(CASE WHEN api_path LIKE '/v1/messages%' THEN output_tokens END), 0)::bigint AS output_tokens_anthropic
           FROM boom_request_log
           WHERE created_at >= $3 AND created_at < $4
             AND status_code = 200
           GROUP BY 1
           ORDER BY 1"#,
    )
    .bind(from_epoch)
    .bind(bucket_secs)
    .bind(from)
    .bind(to)
    .fetch_all(pool)
    .await
}

// ═══════════════════════════════════════════════════════════
// Anomaly scan (IQR outlier detection)
// ═══════════════════════════════════════════════════════════

/// Whitelisted dimension column. The string is used directly as a SQL
/// identifier after matching against this enum, so any caller-supplied
/// value MUST pass through `parse` before interpolation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnomalyDim {
    KeyHash,
    Model,
    DeploymentId,
    TeamId,
}

impl AnomalyDim {
    /// The column name to GROUP BY. Lives in `boom_request_log` directly —
    /// no JOIN needed for any of the four dimensions.
    pub fn column(&self) -> &'static str {
        match self {
            AnomalyDim::KeyHash => "key_hash",
            AnomalyDim::Model => "model",
            AnomalyDim::DeploymentId => "deployment_id",
            AnomalyDim::TeamId => "team_id",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "key_hash" => Some(AnomalyDim::KeyHash),
            "model" => Some(AnomalyDim::Model),
            "deployment_id" => Some(AnomalyDim::DeploymentId),
            "team_id" => Some(AnomalyDim::TeamId),
            _ => None,
        }
    }
}

#[derive(Debug, sqlx::FromRow)]
pub struct CenterRow {
    pub duration_p25: Option<f64>,
    pub duration_p75: Option<f64>,
    pub ttft_p25: Option<f64>,
    pub ttft_p75: Option<f64>,
    pub queue_p25: Option<f64>,
    pub queue_p75: Option<f64>,
    pub input_p25: Option<f64>,
    pub input_p75: Option<f64>,
    pub hit_rate_p25: Option<f64>,
    pub hit_rate_p75: Option<f64>,
    pub err_rate_avg: Option<f64>,
}

/// Per-group averages. `group_key` is the raw dimension value; display-name
/// resolution (key alias / team alias) is the dashboard's concern — the
/// alias tables' DDL is homed there, so this query stays on boom_request_log
/// alone (§3).
#[derive(Debug, sqlx::FromRow)]
pub struct GroupRow {
    pub group_key: Option<String>,
    pub req_count: i64,
    pub duration_avg: Option<f64>,
    pub ttft_avg: Option<f64>,
    pub queue_avg: Option<f64>,
    pub input_avg: Option<f64>,
    pub hit_rate_avg: Option<f64>,
    pub err_rate: Option<f64>,
}

/// Two SQL passes inside one transaction: population percentiles (P25/P75
/// per metric + err-rate avg), then per-group averages with a ≥10-request
/// floor so a one-off request can't single-handedly flag a key. The IQR
/// fencing itself lives in the dashboard (presentation logic).
/// `statement_timeout=10s` (boom_db::begin_with_timeout) bounds worst-case
/// cost on big tables.
pub async fn query_anomaly_scan(
    pool: &DbPool,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    dim: AnomalyDim,
) -> Result<(CenterRow, Vec<GroupRow>), sqlx::Error> {
    let dim_col = dim.column();
    let mut tx = boom_db::begin_with_timeout(pool).await?;

    // SQL 1: population IQR. percentile_cont ignores NULL inputs,
    // so the CASE-wrapped hit-rate ratio skips rows without input_tokens.
    let center = sqlx::query_as::<_, CenterRow>(
        r#"SELECT
             percentile_cont(0.25) WITHIN GROUP (ORDER BY duration_ms)::float8   AS duration_p25,
             percentile_cont(0.75) WITHIN GROUP (ORDER BY duration_ms)::float8   AS duration_p75,
             percentile_cont(0.25) WITHIN GROUP (ORDER BY ttft_ms)::float8       AS ttft_p25,
             percentile_cont(0.75) WITHIN GROUP (ORDER BY ttft_ms)::float8       AS ttft_p75,
             percentile_cont(0.25) WITHIN GROUP (ORDER BY queue_wait_ms)::float8 AS queue_p25,
             percentile_cont(0.75) WITHIN GROUP (ORDER BY queue_wait_ms)::float8 AS queue_p75,
             percentile_cont(0.25) WITHIN GROUP (ORDER BY input_tokens)::float8 AS input_p25,
             percentile_cont(0.75) WITHIN GROUP (ORDER BY input_tokens)::float8 AS input_p75,
             percentile_cont(0.25) WITHIN GROUP (
               ORDER BY CASE WHEN cached_tokens IS NOT NULL AND input_tokens > 0
                             THEN cached_tokens::float8 / input_tokens
                             ELSE NULL END
             )::float8 AS hit_rate_p25,
             percentile_cont(0.75) WITHIN GROUP (
               ORDER BY CASE WHEN cached_tokens IS NOT NULL AND input_tokens > 0
                             THEN cached_tokens::float8 / input_tokens
                             ELSE NULL END
             )::float8 AS hit_rate_p75,
             avg(CASE WHEN status_code != 200 THEN 1.0::float8 ELSE 0.0::float8 END)::float8 AS err_rate_avg
           FROM boom_request_log
           WHERE created_at >= $1 AND created_at < $2"#,
    )
    .bind(from)
    .bind(to)
    .fetch_one(&mut *tx)
    .await?;

    // SQL 2: per-group averages. `dim_col` is whitelisted via AnomalyDim.
    // HAVING COUNT(*) >= 10 filters out low-volume groups so a one-shot
    // slow request can't produce a misleading outlier.
    let groups_sql = format!(
        r#"SELECT
             rlog.{dim_col} AS group_key,
             COUNT(*)::bigint AS req_count,
             avg(rlog.duration_ms)::float8 AS duration_avg,
             avg(rlog.ttft_ms)::float8     AS ttft_avg,
             avg(rlog.queue_wait_ms)::float8 AS queue_avg,
             avg(rlog.input_tokens)::float8 AS input_avg,
             avg(CASE WHEN rlog.cached_tokens IS NOT NULL AND rlog.input_tokens > 0
                      THEN rlog.cached_tokens::float8 / rlog.input_tokens
                      ELSE NULL END)::float8 AS hit_rate_avg,
             avg(CASE WHEN rlog.status_code != 200 THEN 1.0::float8 ELSE 0.0::float8 END)::float8 AS err_rate
           FROM boom_request_log rlog
           WHERE rlog.created_at >= $1 AND rlog.created_at < $2
             AND rlog.{dim_col} IS NOT NULL
           GROUP BY rlog.{dim_col}
           HAVING COUNT(*) >= 10"#
    );
    let groups = sqlx::query_as::<_, GroupRow>(&groups_sql)
        .bind(from)
        .bind(to)
        .fetch_all(&mut *tx)
        .await?;

    tx.commit().await?;

    Ok((center, groups))
}
