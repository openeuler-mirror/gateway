//! Admin stats pages' `boom_request_log` aggregations (§3 repatriation:
//! the table's SQL lives in boom-audit; the dashboard handlers only shape
//! JSON). All queries are verbatim moves from boom-dashboard
//! handlers_admin.rs — behavior-preserving.
//!
//! Distinct from the sibling modules: those serve the TTL-cached analytics
//! detail pages via `AnalyticsHub`; these serve manual-refresh admin
//! endpoints, so they are plain per-call queries with no cache.

use boom_db::{qa, qs, DbError, DbPool, Dialect, FromRow};
use chrono::{DateTime, Utc};

// ═══════════════════════════════════════════════════════════
// Deployment 24h summary
// ═══════════════════════════════════════════════════════════

#[derive(Debug, FromRow)]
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
) -> Result<Vec<DeploymentSummaryRow>, DbError> {
    qa::<DeploymentSummaryRow>(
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
#[derive(Debug, FromRow)]
pub struct KvcCalibCell {
    pub pred_bin: i32,
    pub actual_bin: i32,
    pub n: i64,
}

/// Exact aggregates over the same population as the grid. Ratios are kept as
/// raw sums so the frontend gets precise averages (bin midpoints would lose
/// precision). over/under use the ±10pt threshold on the exact per-request
/// ratios; diag (|diff| ≤ 10pt) = n − over − under.
#[derive(Debug, FromRow)]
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
) -> Result<KvcCalibration, DbError> {
    let mut tx = boom_db::begin_with_timeout(pool).await?;

    // Joint 10×10 grid. kv_input_blocks > 0 selects exactly the requests
    // where the kvc policy made a real decision with at least one prefix
    // block (degraded/short-prefix requests have 0 and carry no
    // comparable prediction).
    let cells = qa::<KvcCalibCell>(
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
    .fetch_all(&mut tx)
    .await?;

    let agg = qa::<KvcCalibAgg>(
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
    .fetch_one(&mut tx)
    .await?;

    let excluded = qs::<i64>(
        r#"SELECT COUNT(*)::bigint AS excluded
           FROM boom_request_log
           WHERE created_at >= $1 AND created_at < $2
             AND kv_input_blocks > 0
             AND (input_tokens IS NULL OR input_tokens = 0 OR cached_tokens IS NULL)"#,
    )
    .bind(from)
    .bind(to)
    .fetch_one(&mut tx)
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

#[derive(Debug, FromRow)]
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
) -> Result<Vec<RateBucketRow>, DbError> {
    qa::<RateBucketRow>(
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

#[derive(Debug, FromRow)]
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
) -> Result<Vec<AgentBucketRow>, DbError> {
    qa::<AgentBucketRow>(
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

#[derive(Debug, FromRow)]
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
#[derive(Debug, FromRow)]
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
) -> Result<(CenterRow, Vec<GroupRow>), DbError> {
    let dim_col = dim.column();
    let mut tx = boom_db::begin_with_timeout(pool).await?;

    // SQL 1: population IQR. percentile_cont ignores NULL inputs,
    // so the CASE-wrapped hit-rate ratio skips rows without input_tokens.
    // MySQL arm：无 percentile_cont 聚合——ROW_NUMBER 锚点线性插值变体
    // （[`anomaly_center_sql_mysql`]）。
    let center_sql: std::borrow::Cow<'_, str> =
        if matches!(pool.dialect(), Dialect::MySql | Dialect::Sqlite) {
        anomaly_center_sql_mysql().into()
    } else {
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
           WHERE created_at >= $1 AND created_at < $2"#
            .into()
    };
    let center = qa::<CenterRow>(center_sql)
        .bind(from)
        .bind(to)
        .fetch_one(&mut tx)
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
    let groups = qa::<GroupRow>(&groups_sql)
        .bind(from)
        .bind(to)
        .fetch_all(&mut tx)
        .await?;

    tx.commit().await?;

    Ok((center, groups))
}

/// [`query_anomaly_scan`] SQL 1 的 MySQL 变体：`percentile_cont` 的
/// ROW_NUMBER 锚点线性插值（与 PG 连续百分位同义）。
///
/// 每个 metric 一个 NULL 过滤 CTE（percentile_cont 忽略 NULL 输入，
/// 各 metric 非空行数不同，无法共享行号）；k = q·(n−1)，
/// v_lo = `MAX(rn−1 ≤ k)` 位值、v_hi = `MIN(rn−1 ≥ k)` 位值、
/// frac = k−⌊k⌋，结果 = v_lo+(v_hi−v_lo)·frac——k 整数位退化为
/// 单锚点。空集聚合为 NULL 与 PG 一致。`$1`/`$2` 在 6 个 CTE 中
/// 重复引用，由翻译器按文本序摊平（绑定数与 PG arm 相同仍为 2）。
fn anomaly_center_sql_mysql() -> String {
    /// (CTE 别名, 值表达式, WHERE 过滤, 输出列前缀)
    const METRICS: &[(&str, &str, &str, &str)] = &[
        ("d", "duration_ms", "duration_ms IS NOT NULL", "duration"),
        ("t", "ttft_ms", "ttft_ms IS NOT NULL", "ttft"),
        ("w", "queue_wait_ms", "queue_wait_ms IS NOT NULL", "queue"),
        ("i", "input_tokens", "input_tokens IS NOT NULL", "input"),
        (
            "h",
            "cached_tokens * 1.0 / input_tokens",
            "cached_tokens IS NOT NULL AND input_tokens > 0",
            "hit_rate",
        ),
    ];

    let anchor = |q: &str| -> String {
        format!(
            "MAX(CASE WHEN rn - 1 <= {q} * (n - 1) THEN val END) \
             + (MIN(CASE WHEN rn - 1 >= {q} * (n - 1) THEN val END) \
                - MAX(CASE WHEN rn - 1 <= {q} * (n - 1) THEN val END)) \
             * ({q} * (MAX(n) - 1) - FLOOR({q} * (MAX(n) - 1)))",
        )
    };

    let mut ctes = String::new();
    let mut bodies: Vec<String> = Vec::new();
    for (alias, val, filter, prefix) in METRICS {
        ctes.push_str(&format!(
            "{alias} AS (\
               SELECT {val} AS val, \
                      ROW_NUMBER() OVER (ORDER BY {val}) AS rn, \
                      COUNT(*) OVER () AS n \
               FROM boom_request_log \
               WHERE created_at >= $1 AND created_at < $2 AND {filter}\
             ), "
        ));
        bodies.push(format!(
            "SELECT {} AS {prefix}_p25, {} AS {prefix}_p75 FROM {alias}",
            anchor("0.25"),
            anchor("0.75"),
        ));
    }

    let [d, t, w, i, h] = bodies.try_into().expect("exactly 5 metric bodies");
    format!(
        "WITH {ctes}, \
         e AS (\
           SELECT AVG(CASE WHEN status_code != 200 THEN 1.0 ELSE 0.0 END) AS err_rate_avg \
           FROM boom_request_log \
           WHERE created_at >= $1 AND created_at < $2\
         ) \
         SELECT pd.duration_p25, pd.duration_p75, pt.ttft_p25, pt.ttft_p75, \
                pw.queue_p25, pw.queue_p75, pi.input_p25, pi.input_p75, \
                ph.hit_rate_p25, ph.hit_rate_p75, e.err_rate_avg \
         FROM ({d}) pd \
         CROSS JOIN ({t}) pt \
         CROSS JOIN ({w}) pw \
         CROSS JOIN ({i}) pi \
         CROSS JOIN ({h}) ph \
         CROSS JOIN e",
        ctes = ctes.trim_end_matches(", "),
    )
}

#[cfg(test)]
mod tests {
    use super::anomaly_center_sql_mysql;

    /// MySQL 变体结构黄金对：5 个 metric CTE + err CTE + 派生表交叉积，
    /// $1/$2 重复引用 6 处（绑定数仍为 2），无 percentile_cont/:: PG 形状。
    #[test]
    fn anomaly_center_mysql_sql_shape() {
        let sql = anomaly_center_sql_mysql();
        assert!(sql.starts_with("WITH d AS ("));
        for (alias, prefix) in [
            ("d", "duration"),
            ("t", "ttft"),
            ("w", "queue"),
            ("i", "input"),
            ("h", "hit_rate"),
        ] {
            assert!(sql.contains(&format!("{alias} AS (")), "CTE {alias}");
            assert!(
                sql.contains(&format!("AS {prefix}_p25, ")),
                "output {prefix}_p25"
            );
            assert!(
                sql.contains(&format!("AS {prefix}_p75 FROM")),
                "output {prefix}_p75"
            );
        }
        assert!(sql.contains("e AS ("));
        assert!(sql.contains("AS err_rate_avg"));
        assert_eq!(
            sql.matches("created_at >= $1 AND created_at < $2").count(),
            6
        );
        assert_eq!(sql.matches("ROW_NUMBER() OVER (ORDER BY").count(), 5);
        assert_eq!(sql.matches("FLOOR(0.25 * (MAX(n) - 1))").count(), 5);
        // 线性插值锚点形状：v_lo 在锚点表达式里出现两次（本体 + hi−lo
        // 差值项），p25/p75 各 5 → 0.75 的 v_lo 共 10 处、0.25 的 v_hi 5 处。
        assert_eq!(
            sql.matches("MAX(CASE WHEN rn - 1 <= 0.75 * (n - 1)")
                .count(),
            10
        );
        assert_eq!(
            sql.matches("MIN(CASE WHEN rn - 1 >= 0.25 * (n - 1)")
                .count(),
            5
        );
        // 不允许残留 PG 专属语法
        assert!(!sql.contains("percentile_cont"));
        assert!(!sql.contains("::"));
        assert!(!sql.contains("WITHIN GROUP"));
        assert!(!sql.contains("RETURNING"));
        // hit_rate 的 CASE 谓词折叠为 WHERE 过滤（NULL 忽略语义不变）
        assert!(sql.contains("AND cached_tokens IS NOT NULL AND input_tokens > 0"));
    }
}
