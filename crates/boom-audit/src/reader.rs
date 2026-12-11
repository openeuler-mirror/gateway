//! boom_request_log 读取 API —— DDL 所有权(§3):本 crate 独占
//! boom_request_log 的全部 SQL。Dashboard 的日志/DFX 页通过本模块查询,
//! 不再手写他人表的 SQL。

use boom_db::{q, qa, qs, BiExec, Dialect, DbError, DbPool, DbTransaction, FromRow};
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// 上限:有界精确计数的截断值。计数子查询取到该值即止(成本 O(cap)),
/// 总数达到上限时返回 total_capped,UI 显示"1000+ pages"。
pub const LOGS_COUNT_CAP: i64 = 50_000;

/// 单次日志列表请求的总语句超时预算（主查询 + 可选计数查询共享）。
const LOGS_TOTAL_BUDGET: Duration = Duration::from_secs(10);
/// 计数查询单次最大允许耗时，避免在列表已拿到结果后被全窗计数拖慢。
const LOGS_COUNT_MAX_TIMEOUT: Duration = Duration::from_secs(3);
/// 剩余预算低于该阈值时直接跳过计数查询，降级返回下界总数。
const LOGS_COUNT_MIN_REMAINING: Duration = Duration::from_millis(500);
/// 递归 Loose Index Scan 最多枚举的不同模型数；超过该值说明基数异常高，直接回退原 ILIKE。
const MAX_LOOSE_SCAN_MODELS: usize = 500;
/// 模型子串反查下推 `rl.model = ANY($N)` 的上限；超出时回退原 ILIKE。
const MAX_MODEL_PUSHDOWN: usize = 50;

/// 探测失败后是否在后续请求中继续尝试 Loose Index Scan。
/// statement_timeout 是暂时性负载现象（下次预算可能恢复），不持久禁用；
/// 其余错误（语法/兼容性，如递归引用在标量子查询中的方言限制）每次必然
/// 再败，进程级记录一次后永久跳过，直接走 ILIKE 回退。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeFailurePolicy {
    TransientRetry,
    DisablePermanently,
}

fn probe_failure_policy(err: &DbError) -> ProbeFailurePolicy {
    if is_statement_timeout(err) {
        ProbeFailurePolicy::TransientRetry
    } else {
        ProbeFailurePolicy::DisablePermanently
    }
}

/// Loose Index Scan 探测被永久禁用后的进程级标记（warn-once 配套）。
static LOOSE_SCAN_DISABLED: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, Default)]
pub struct LogsQuery {
    pub page: i64,
    pub per_page: i64,
    pub range_from: Option<chrono::DateTime<chrono::Utc>>,
    pub key_hash: Option<String>,
    pub model: Option<String>,
    pub status: Option<String>,
    pub request_id: Option<String>,
    pub key_alias: Option<String>,
    pub api_path: Option<String>,
    pub status_code: Option<i16>,
    pub stream: Option<String>,
    pub error: Option<String>,
    pub team_alias: Option<String>,
    pub policy: Option<String>,
    pub instance_id: Option<String>,
    pub client_ip: Option<String>,
    /// 为 true 时跳过第二条 COUNT(*) 查询，仅依赖 per_page+1 探测 has_next
    /// （适用于不展示总页数的表格，如 KVC DFX 调试页）。
    pub skip_count: bool,
}

pub struct LogsPage {
    pub logs: Vec<LogRow>,
    pub page: i64,
    pub per_page: i64,
    pub total: i64,
    pub total_capped: bool,
}

/// 全量行(日志/DFX 展示所需的全部列)。公开字段,消费方直接读。
#[derive(Debug, FromRow)]
pub struct LogRow {
    pub request_id: Option<String>,
    pub key_hash: String,
    pub key_name: Option<String>,
    pub key_alias: Option<String>,
    pub team_id: Option<String>,
    pub team_alias: Option<String>,
    pub model: String,
    pub api_path: String,
    pub is_stream: bool,
    pub status_code: i16,
    pub error_type: Option<String>,
    pub error_message: Option<String>,
    pub input_tokens: Option<i32>,
    pub output_tokens: Option<i32>,
    pub duration_ms: Option<i32>,
    pub ttft_ms: Option<i32>,
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
    pub deployment_id: Option<String>,
    pub client_ip: Option<String>,
    pub cached_tokens: Option<i64>,
    pub schedule_policy: Option<String>,
    pub kv_hit_blocks: Option<i64>,
    pub kv_input_blocks: Option<i64>,
    pub trie_blocks: Option<i64>,
    pub trie_max_blocks: Option<i64>,
    pub request_tokens: Option<i64>,
    pub queue_wait_ms: Option<i32>,
    /// Instance that served (and prompt-logged) this request. The prompt-log
    /// segments are instance-local, so the dashboard uses this to decide
    /// whether to serve the entry locally or proxy to the owning instance.
    pub instance_id: Option<String>,
    pub user_tag1: Option<String>,
    pub user_tag2: Option<String>,
    pub user_tag3: Option<String>,
}

fn normalize_pagination(page: i64, per_page: i64) -> (i64, i64) {
    (page.max(1), per_page.clamp(1, 1000))
}

/// Escape LIKE/ILIKE metacharacters so a literal "%" or "_" in a filter
/// value can't widen the match to unrelated rows.
fn escape_like(v: &str) -> String {
    v.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")
}

/// 标准 36 字符 UUID 形态判断（8-4-4-4-12 十六进制），避免引入额外 crate 依赖。
fn is_uuid_str(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (i, &b) in bytes.iter().enumerate() {
        let is_dash = matches!(i, 8 | 13 | 18 | 23);
        if is_dash {
            if b != b'-' {
                return false;
            }
        } else if !b.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

/// 文本筛选的默认匹配策略。
///
/// 无论默认策略是什么，均支持用户输入显式覆盖：
/// - `=value`：强制精确等值匹配（`=`）
/// - `*value` / `value*` / `*value*` / `%value%`：强制子串模糊匹配（`ILIKE '%...%'`）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TextMatchDefault {
    /// 满足精确形态时走 `=`，否则走区分大小写前缀 `LIKE 'val%'`（命中 text_pattern_ops 索引）。
    ExactOrPrefix,
    /// 默认走区分大小写前缀 `LIKE 'val%'`。
    Prefix,
    /// 以 `/` 开头时走前缀 `LIKE '/...%'`，否则走子串 `ILIKE '%...%'`。
    PathPrefixOrContains,
    /// 默认走不区分大小写子串 `ILIKE '%...%'`。
    Contains,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ResolvedTextMatch {
    Exact(String),
    Prefix(String),
    Contains(String),
}

fn resolve_text_match(
    raw: &str,
    default_mode: TextMatchDefault,
    is_exact_value: fn(&str) -> bool,
) -> Option<ResolvedTextMatch> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(exact) = trimmed.strip_prefix('=') {
        let exact = exact.trim();
        if exact.is_empty() {
            return None;
        }
        return Some(ResolvedTextMatch::Exact(exact.to_string()));
    }
    if trimmed.starts_with('*')
        || trimmed.ends_with('*')
        || trimmed.starts_with('%')
        || trimmed.ends_with('%')
    {
        let inner = trimmed.trim_matches(|c| c == '*' || c == '%');
        if inner.is_empty() {
            return None;
        }
        return Some(ResolvedTextMatch::Contains(format!("%{}%", escape_like(inner))));
    }
    match default_mode {
        TextMatchDefault::ExactOrPrefix => {
            if is_exact_value(trimmed) {
                Some(ResolvedTextMatch::Exact(trimmed.to_string()))
            } else {
                Some(ResolvedTextMatch::Prefix(format!("{}%", escape_like(trimmed))))
            }
        }
        TextMatchDefault::Prefix => Some(ResolvedTextMatch::Prefix(format!(
            "{}%",
            escape_like(trimmed)
        ))),
        TextMatchDefault::PathPrefixOrContains => {
            if trimmed.starts_with('/') {
                Some(ResolvedTextMatch::Prefix(format!("{}%", escape_like(trimmed))))
            } else {
                Some(ResolvedTextMatch::Contains(format!("%{}%", escape_like(trimmed))))
            }
        }
        TextMatchDefault::Contains => {
            Some(ResolvedTextMatch::Contains(format!("%{}%", escape_like(trimmed))))
        }
    }
}

fn never_exact(_: &str) -> bool {
    false
}

fn is_ip_addr(s: &str) -> bool {
    s.parse::<IpAddr>().is_ok()
}

impl ResolvedTextMatch {
    fn format_predicate(&self, col: &str, idx: u32) -> String {
        match self {
            Self::Exact(_) => format!("{col} = ${idx}"),
            Self::Prefix(_) => format!("{col} LIKE ${idx}"),
            Self::Contains(_) => format!("{col} ILIKE ${idx}"),
        }
    }

    fn into_value(self) -> String {
        match self {
            Self::Exact(v) | Self::Prefix(v) | Self::Contains(v) => v,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum FilterBind {
    Timestamp(chrono::DateTime<chrono::Utc>),
    Text(String),
    TextArray(Vec<String>),
    SmallInt(i16),
}

/// 统一的日志查询 WHERE 计划，主查询与计数查询共用同一份子句与绑定参数，
/// 避免参数下标漂移或重复拼接。
#[derive(Debug, Clone)]
struct LogsFilterPlan {
    where_sql: String,
    binds: Vec<FilterBind>,
    next_param: u32,
}

fn push_text_clause(
    clauses: &mut Vec<String>,
    binds: &mut Vec<FilterBind>,
    col: &str,
    m: ResolvedTextMatch,
) {
    let idx = (binds.len() as u32) + 1;
    let pred = m.format_predicate(col, idx);
    binds.push(FilterBind::Text(m.into_value()));
    clauses.push(pred);
}

/// 通过 Loose Index Scan 对 `boom_request_log.model` 存量索引去重反查后的决策。
#[derive(Debug, Clone, PartialEq, Eq)]
enum ModelIndexResolution {
    /// 全表去重模型均不匹配该关键字：可直接短路返回空页，无需扫表。
    NoMatch,
    /// 命中 1..=MAX_MODEL_PUSHDOWN 个精确模型名（同时包含在线与已下线历史模型）。
    Exact(Vec<String>),
    /// 无需或无法走反查（如 `=exact`、基数过高、命中过多或数据库不支持），回退原条件。
    Fallback,
}

/// 将 `model` 筛选词与索引去重得到的全量模型列表比对，语义与 `rl.model ILIKE '%...%'` 保持一致。
fn match_models_against_filter(
    distinct_models: &[String],
    raw: &str,
    exhaustive: bool,
) -> ModelIndexResolution {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('=') {
        return ModelIndexResolution::Fallback;
    }
    let inner = trimmed.trim_matches(|c| c == '*' || c == '%');
    if inner.is_empty() {
        return ModelIndexResolution::Fallback;
    }
    let needle = inner.to_lowercase();
    let matched: Vec<String> = distinct_models
        .iter()
        .filter(|m| m.to_lowercase().contains(&needle))
        .cloned()
        .collect();
    if matched.is_empty() {
        if exhaustive {
            ModelIndexResolution::NoMatch
        } else {
            ModelIndexResolution::Fallback
        }
    } else if !exhaustive || matched.len() > MAX_MODEL_PUSHDOWN {
        ModelIndexResolution::Fallback
    } else {
        ModelIndexResolution::Exact(matched)
    }
}

/// 利用存量索引 `idx_request_log_model` / `idx_request_log_model_created` 执行递归
/// Loose Index Scan（每次迭代仅做一次 Index Only Scan），以毫秒级取出全表（含已下线模型）的
/// 去重 `model` 列表，避免遗漏历史模型，也无需新增任何索引。
///
/// 探测失败纪律：探测语句包在 SAVEPOINT 内（`probe_savepoint_tx!`）——语句失败
/// 回滚到 savepoint 恢复事务后返回原错误，调用方决定吞掉并回退 ILIKE；事务本身
/// 不被污染，主查询照常执行。方言门控与失败降级见 `ProbeFailurePolicy`。
async fn resolve_models_via_loose_index_scan(
    tx: &mut DbTransaction<'static>,
    raw_model: &str,
) -> ModelIndexResolution {
    let trimmed = raw_model.trim();
    if trimmed.is_empty() || trimmed.starts_with('=') {
        return ModelIndexResolution::Fallback;
    }
    // MySQL 模式：递归引用在标量子查询内会被 MySQL 8 运行期拒绝（ER 3577），
    // 方言翻译器对 WITH RECURSIVE 仅词法透传，探测必然白跑——直接跳过。
    // 已被失败标记永久禁用时同理。
    if LOOSE_SCAN_DISABLED.load(Ordering::Relaxed) || tx.dialect() == Dialect::MySql {
        return ModelIndexResolution::Fallback;
    }
    let fetch_limit = (MAX_LOOSE_SCAN_MODELS + 1) as i64;
    let res: Result<Vec<String>, DbError> = boom_db::probe_savepoint_tx!(
        tx,
        qs::<String>(
            r#"WITH RECURSIVE dm AS (
                   (SELECT model FROM boom_request_log ORDER BY model ASC LIMIT 1)
                   UNION ALL
                   SELECT (
                       SELECT rl.model
                       FROM boom_request_log rl
                       WHERE rl.model > dm.model
                       ORDER BY rl.model ASC
                       LIMIT 1
                   )
                   FROM dm
                   WHERE dm.model IS NOT NULL
               )
               SELECT model FROM dm WHERE model IS NOT NULL LIMIT $1"#,
        )
        .bind(fetch_limit)
        .fetch_all(&mut *tx)
        .await
    );

    match res {
        Ok(models) => {
            let exhaustive = models.len() <= MAX_LOOSE_SCAN_MODELS;
            match_models_against_filter(&models, trimmed, exhaustive)
        }
        Err(e) => {
            match probe_failure_policy(&e) {
                ProbeFailurePolicy::TransientRetry => {
                    // 超时属暂时负载，不持久禁用——每次发生都要可见。
                    tracing::warn!(
                        "boom_audit::list_logs loose index scan timed out (transient, \
                         retrying on next request — falling back): {}",
                        e
                    );
                }
                ProbeFailurePolicy::DisablePermanently => {
                    // 兼容性失败（如 GaussDB 对递归 CTE 标量子查询的限制）必然
                    // 每次再败：进程级置位跳过后续往返，warn-once 暴露首错。
                    if !LOOSE_SCAN_DISABLED.swap(true, Ordering::Relaxed) {
                        tracing::warn!(
                            "boom_audit::list_logs loose index scan unsupported by this \
                             database — permanently falling back to ILIKE window scan: {}",
                            e
                        );
                    }
                }
            }
            ModelIndexResolution::Fallback
        }
    }
}

impl LogsFilterPlan {
    fn build(query: &LogsQuery, resolved_models: Option<&[String]>) -> Self {
        let mut clauses: Vec<String> = Vec::new();
        let mut binds: Vec<FilterBind> = Vec::new();

        if let Some(from) = query.range_from {
            binds.push(FilterBind::Timestamp(from));
            let i = binds.len() as u32;
            clauses.push(format!("rl.created_at >= ${i}"));
        }
        if let Some(ref v) = query.key_hash {
            if !v.trim().is_empty() {
                binds.push(FilterBind::Text(v.clone()));
                let i = binds.len() as u32;
                clauses.push(format!("rl.key_hash = ${i}"));
            }
        }
        if let Some(models) = resolved_models {
            if models.len() == 1 {
                binds.push(FilterBind::Text(models[0].clone()));
                let i = binds.len() as u32;
                clauses.push(format!("rl.model = ${i}"));
            } else if !models.is_empty() {
                binds.push(FilterBind::TextArray(models.to_vec()));
                let i = binds.len() as u32;
                clauses.push(format!("rl.model = ANY(${i})"));
            }
        } else if let Some(ref v) = query.model {
            if let Some(m) = resolve_text_match(v, TextMatchDefault::Contains, never_exact) {
                push_text_clause(&mut clauses, &mut binds, "rl.model", m);
            }
        }
        if query.status.as_deref() == Some("error") {
            // 常量 200 写进 SQL 文本，确保优化器可证明命中部分索引
            // idx_request_log_non200_created (WHERE status_code != 200)。
            clauses.push("rl.status_code != 200".to_string());
        }
        if let Some(ref v) = query.request_id {
            if let Some(m) = resolve_text_match(v, TextMatchDefault::ExactOrPrefix, is_uuid_str) {
                push_text_clause(&mut clauses, &mut binds, "rl.request_id", m);
            }
        }
        if let Some(ref v) = query.key_alias {
            if let Some(m) = resolve_text_match(v, TextMatchDefault::Contains, never_exact) {
                let idx = (binds.len() as u32) + 1;
                let left = m.format_predicate("rl.key_alias", idx);
                let right = m.format_predicate("rl.key_name", idx);
                binds.push(FilterBind::Text(m.into_value()));
                clauses.push(format!("({left} OR {right})"));
            }
        }
        if let Some(ref v) = query.api_path {
            if let Some(m) =
                resolve_text_match(v, TextMatchDefault::PathPrefixOrContains, never_exact)
            {
                push_text_clause(&mut clauses, &mut binds, "rl.api_path", m);
            }
        }
        if let Some(code) = query.status_code {
            binds.push(FilterBind::SmallInt(code));
            let i = binds.len() as u32;
            if code != 200 {
                // 显式带出 status_code != 200，帮助参数化查询命中非 200 部分索引。
                clauses.push(format!("rl.status_code != 200 AND rl.status_code = ${i}"));
            } else {
                clauses.push(format!("rl.status_code = ${i}"));
            }
        }
        if let Some(ref raw_stream) = query.stream {
            let s = raw_stream.trim().to_lowercase();
            if s == "yes" || s == "true" || s == "1" {
                clauses.push("rl.is_stream = true".to_string());
            } else if s == "no" || s == "false" || s == "0" {
                clauses.push("rl.is_stream = false".to_string());
            }
        }
        if let Some(ref v) = query.error {
            if let Some(m) = resolve_text_match(v, TextMatchDefault::Contains, never_exact) {
                // 显式带出 rl.error_type IS NOT NULL，使查询可命中仅占 ~1% 数据的部分索引
                // idx_request_log_error_created，同时保留子串匹配能力。
                let idx = (binds.len() as u32) + 1;
                let pred = m.format_predicate("rl.error_type", idx);
                binds.push(FilterBind::Text(m.into_value()));
                clauses.push(format!("rl.error_type IS NOT NULL AND {pred}"));
            }
        }
        if let Some(ref v) = query.team_alias {
            if let Some(m) = resolve_text_match(v, TextMatchDefault::Contains, never_exact) {
                // 先在小表 boom_team_table 过滤出 team_id 集合，避免大表无条件 LEFT JOIN；
                // 无匹配团队时 PG 可直接短路返回空结果，且 COUNT(*) 彻底无需 JOIN。
                let idx = (binds.len() as u32) + 1;
                let pred = m.format_predicate("team_alias", idx);
                binds.push(FilterBind::Text(m.into_value()));
                clauses.push(format!(
                    "rl.team_id IN (SELECT team_id FROM boom_team_table WHERE {pred})"
                ));
            }
        }
        if let Some(ref v) = query.policy {
            if let Some(m) = resolve_text_match(v, TextMatchDefault::Contains, never_exact) {
                push_text_clause(&mut clauses, &mut binds, "rl.schedule_policy", m);
            }
        }
        if let Some(ref v) = query.instance_id {
            if let Some(m) = resolve_text_match(v, TextMatchDefault::Prefix, never_exact) {
                push_text_clause(&mut clauses, &mut binds, "rl.instance_id", m);
            }
        }
        if let Some(ref v) = query.client_ip {
            if let Some(m) = resolve_text_match(v, TextMatchDefault::ExactOrPrefix, is_ip_addr) {
                push_text_clause(&mut clauses, &mut binds, "rl.client_ip", m);
            }
        }

        let where_sql = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", clauses.join(" AND "))
        };
        let next_param = (binds.len() as u32) + 1;

        Self {
            where_sql,
            binds,
            next_param,
        }
    }

    fn build_list_sql(&self) -> String {
        let limit_idx = self.next_param;
        let offset_idx = self.next_param + 1;
        let where_sql = &self.where_sql;
        // 先在 boom_request_log 上完成筛选 + 排序 + LIMIT/OFFSET（最多取 per_page+1 行），
        // 再对最终结果集回联 boom_team_table，避免大表扫描阶段带入额外 JOIN。
        format!(
            r#"SELECT rl.request_id, rl.key_hash, rl.key_name, rl.key_alias, rl.team_id,
                      bt.team_alias,
                      rl.model, rl.api_path,
                      rl.is_stream, rl.status_code, rl.error_type, rl.error_message,
                      rl.input_tokens, rl.output_tokens, rl.duration_ms, rl.ttft_ms, rl.created_at,
                      rl.deployment_id, rl.client_ip, rl.cached_tokens,
                      rl.schedule_policy, rl.kv_hit_blocks, rl.kv_input_blocks,
                      rl.trie_blocks, rl.trie_max_blocks, rl.request_tokens,
                      rl.queue_wait_ms, rl.instance_id, rl.user_tag1, rl.user_tag2, rl.user_tag3
               FROM (
                   SELECT rl.request_id, rl.key_hash, rl.key_name, rl.key_alias, rl.team_id,
                          rl.model, rl.api_path,
                          rl.is_stream, rl.status_code, rl.error_type, rl.error_message,
                          rl.input_tokens, rl.output_tokens, rl.duration_ms, rl.ttft_ms, rl.created_at,
                          rl.deployment_id, rl.client_ip, rl.cached_tokens,
                          rl.schedule_policy, rl.kv_hit_blocks, rl.kv_input_blocks,
                          rl.trie_blocks, rl.trie_max_blocks, rl.request_tokens,
                          rl.queue_wait_ms, rl.instance_id, rl.user_tag1, rl.user_tag2, rl.user_tag3
                   FROM boom_request_log rl
                   {where_sql}
                   ORDER BY rl.created_at DESC
                   LIMIT ${limit_idx} OFFSET ${offset_idx}
               ) rl
               LEFT JOIN boom_team_table bt ON rl.team_id = bt.team_id
               ORDER BY rl.created_at DESC"#,
        )
    }

    fn build_count_sql(&self) -> String {
        let limit_idx = self.next_param;
        let where_sql = &self.where_sql;
        // team_alias 已通过 IN (SELECT ...) 放进 where_sql，计数查询无需 LEFT JOIN。
        format!(
            r#"SELECT COUNT(*) FROM (
                   SELECT 1 FROM boom_request_log rl
                   {where_sql}
                   LIMIT ${limit_idx}
               ) t"#,
        )
    }
}

macro_rules! bind_filters {
    ($q:expr, $binds:expr) => {{
        let mut q = $q;
        for b in $binds {
            q = match b {
                FilterBind::Timestamp(ts) => q.bind(*ts),
                FilterBind::Text(s) => q.bind(s.as_str()),
                FilterBind::TextArray(arr) => q.bind(arr.as_slice()),
                FilterBind::SmallInt(v) => q.bind(*v),
            };
        }
        q
    }};
}

/// 当客户端中止 HTTP 请求（如前端 AbortController.abort()）导致 handler Future 被 drop 时，
/// 尽力向 PostgreSQL 发送 `pg_cancel_backend(pid)` 中断正在执行的慢 SQL，避免后端继续占用 I/O 和连接。
///
/// pid 仅在 PG 池上非零（[`boom_db::begin_with_budget`] 的 MySql 臂无跨连接取消原语，
/// 返回 0），因此 MySql 模式下本守卫不武装——慢查询由会话级
/// `max_execution_time` 在服务端限时兜底。
struct PgCancelGuard {
    pool: DbPool,
    pid: i32,
    armed: bool,
}

impl PgCancelGuard {
    fn new(pool: DbPool, pid: i32) -> Self {
        Self {
            pool,
            pid,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PgCancelGuard {
    fn drop(&mut self) {
        if !self.armed || self.pid == 0 {
            return;
        }
        let pool = self.pool.clone();
        let pid = self.pid;
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = tokio::time::timeout(
                    Duration::from_secs(2),
                    q("SELECT pg_cancel_backend($1)")
                        .bind(pid)
                        .execute(&pool),
                )
                .await;
            });
        }
    }
}

/// 开启读事务并武装取消守卫。事务终结纪律：每条退出路径都必须显式
/// commit/rollback——MySql 臂的会话级语句超时靠 commit/rollback 恢复
/// 池默认值，直接 drop 会把收紧值泄漏给下一个连接使用者。
async fn begin_log_tx(pool: &DbPool) -> Result<(DbTransaction<'static>, PgCancelGuard), DbError> {
    let (tx, pid) = boom_db::begin_with_budget(pool, LOGS_TOTAL_BUDGET).await?;
    Ok((tx, PgCancelGuard::new(pool.clone(), pid)))
}

fn is_statement_timeout(err: &DbError) -> bool {
    let msg = err.to_string();
    msg.contains("statement timeout") || msg.contains("canceling statement")
}

/// 能否直接由主查询行数推导精确 total，从而完全跳过第二条 COUNT(*) 查询。
///
/// - 当主查询（LIMIT per_page + 1）返回行数 `<= per_page` 时，说明已到达结果集末尾；
/// - 只要不是“跳页越界返回空结果（offset > 0 && row_count == 0）”，精确总数就是 `offset + row_count`。
fn exact_total_without_count(offset: i64, per_page: i64, row_count: usize) -> Option<i64> {
    let row_count_i64 = row_count as i64;
    if row_count_i64 <= per_page && (row_count_i64 > 0 || offset == 0) {
        Some(offset + row_count_i64)
    } else {
        None
    }
}

/// 跳过或计数超时降级时，基于已取到的行数返回安全的下界总数（配合 `total_capped = true`）。
fn lower_bound_total(offset: i64, row_count: usize) -> i64 {
    offset + row_count as i64
}

/// 跳过或计数超时降级时，基于已取到的行数返回安全的下界分页结果（`total_capped = true`），
/// 避免直接返回 50,000 导致前端显示虚高的 `1000+ 页`。
fn lower_bound_page(logs: Vec<LogRow>, page: i64, per_page: i64, offset: i64) -> LogsPage {
    let total = lower_bound_total(offset, logs.len());
    LogsPage {
        logs,
        page,
        per_page,
        total,
        total_capped: true,
    }
}

/// 日志查询(带列筛选 + 分页 + 有界计数)。
///
/// 优化要点：
/// - `model` 模糊筛选通过 Loose Index Scan 反查全表（含已下线模型）精确模型名，复用 `idx_request_log_model_created`
/// - 高频标识符列按精确/前缀生成谓词，支持 `=` / `*` 显式覆盖
/// - 主查询已无下一页或 `skip_count=true` 时跳过第二条 `COUNT(*)`
/// - 主/计数查询共享 10s 总预算，计数查询上限 3s，超时则降级返回下界总数而非整请求失败
/// - 客户端中止请求时通过 `PgCancelGuard` 异步发送 `pg_cancel_backend`
pub async fn list_logs(pool: &DbPool, query: LogsQuery) -> Result<LogsPage, DbError> {
    let (page, per_page) = normalize_pagination(query.page, query.per_page);
    let offset = (page - 1) * per_page;

    let started = Instant::now();
    let (mut tx, mut cancel_guard) = begin_log_tx(pool).await?;

    let resolved_models = if let Some(ref raw_model) = query.model {
        match resolve_models_via_loose_index_scan(&mut tx, raw_model).await {
            ModelIndexResolution::NoMatch => {
                cancel_guard.disarm();
                let _ = tx.commit().await;
                return Ok(LogsPage {
                    logs: Vec::new(),
                    page,
                    per_page,
                    total: 0,
                    total_capped: false,
                });
            }
            ModelIndexResolution::Exact(models) => Some(models),
            ModelIndexResolution::Fallback => None,
        }
    } else {
        None
    };

    let plan = LogsFilterPlan::build(&query, resolved_models.as_deref());
    let list_sql = plan.build_list_sql();
    let count_sql = plan.build_count_sql();

    let q = bind_filters!(qa::<LogRow>(&list_sql), &plan.binds)
        .bind(per_page + 1)
        .bind(offset);
    let rows = q.fetch_all(&mut tx).await;
    let rows = match rows {
        Ok(r) => r,
        Err(e) => {
            cancel_guard.disarm();
            // MySql 会话超时恢复纪律：错误退出前显式终结事务。
            let _ = tx.rollback().await;
            return Err(e);
        }
    };

    // 1. 主查询已到末尾：直接得出精确总数，彻底省去第二条全窗 COUNT(*)。
    if let Some(exact_total) = exact_total_without_count(offset, per_page, rows.len()) {
        cancel_guard.disarm();
        let _ = tx.commit().await;
        return Ok(LogsPage {
            logs: rows,
            page,
            per_page,
            total: exact_total,
            total_capped: false,
        });
    }

    // 2. 调用方显式跳过计数（如仅需 has_next 的表格）。
    if query.skip_count {
        cancel_guard.disarm();
        let _ = tx.commit().await;
        return Ok(lower_bound_page(rows, page, per_page, offset));
    }

    // 3. 共享总超时预算：若剩余时间不足，降级返回下界总数，避免两条慢查询叠加至 20s。
    let remaining = LOGS_TOTAL_BUDGET.saturating_sub(started.elapsed());
    if remaining < LOGS_COUNT_MIN_REMAINING {
        cancel_guard.disarm();
        let _ = tx.commit().await;
        return Ok(lower_bound_page(rows, page, per_page, offset));
    }

    let count_timeout = remaining.min(LOGS_COUNT_MAX_TIMEOUT);
    if let Err(e) = boom_db::set_tx_statement_timeout(&mut tx, count_timeout).await {
        cancel_guard.disarm();
        let _ = tx.rollback().await;
        return Err(e);
    }

    let cq = bind_filters!(qs::<i64>(&count_sql), &plan.binds).bind(LOGS_COUNT_CAP);
    let count_res = cq.fetch_one(&mut tx).await;
    cancel_guard.disarm();

    let (total, total_capped) = match count_res {
        Ok(t) => {
            tx.commit().await?;
            (t, t >= LOGS_COUNT_CAP)
        }
        Err(e) if is_statement_timeout(&e) => {
            // 主查询已成功拿到当前页数据，计数超时仅降级为下界总数并回滚事务。
            tracing::debug!(
                "boom_audit::list_logs count query timed out after {:?}; falling back to lower bound",
                count_timeout
            );
            let _ = tx.rollback().await;
            return Ok(lower_bound_page(rows, page, per_page, offset));
        }
        Err(e) => {
            let _ = tx.rollback().await;
            return Err(e);
        }
    };

    Ok(LogsPage {
        logs: rows,
        page,
        per_page,
        total,
        total_capped,
    })
}

/// has_next 判定:主查询取 per_page+1 探测;计数达到截断值时,
/// total >= offset+per_page+1 同样视为有下一页。
pub fn has_next(page: &LogsPage) -> bool {
    let offset = (page.page - 1) * page.per_page;
    page.logs.len() > page.per_page as usize || page.total > offset + page.per_page
}

/// 用户密钥日志(用户面板"我的请求"页):单 key 分页 + 有界计数。
/// 返回统一的 `LogsPage`；计数超时或预算不足时返回基于已探测行数的下界总数
/// (`offset + rows.len()`, `total_capped = true`)，避免虚高显示 `1000+ 页`。
pub async fn list_logs_for_key(
    pool: &DbPool,
    key_hash: &str,
    page: i64,
    per_page: i64,
) -> Result<LogsPage, DbError> {
    let (page, per_page) = normalize_pagination(page, per_page);
    let offset = (page - 1) * per_page;
    let started = Instant::now();
    let (mut tx, mut cancel_guard) = begin_log_tx(pool).await?;

    let rows: Vec<LogRow> = match qa::<LogRow>(
        r#"SELECT request_id, key_hash, key_name, model, api_path,
                  is_stream, status_code, error_type, error_message,
                  input_tokens, output_tokens, duration_ms, created_at,
                  client_ip, cached_tokens, queue_wait_ms,
                  NULL::text AS key_alias, NULL::text AS team_id,
                  NULL::text AS team_alias, 0 AS ttft_ms,
                  NULL::text AS deployment_id, NULL::text AS schedule_policy,
                  NULL::bigint AS kv_hit_blocks, NULL::bigint AS kv_input_blocks,
                  NULL::bigint AS trie_blocks, NULL::bigint AS trie_max_blocks,
                  NULL::bigint AS request_tokens, NULL::text AS instance_id,
                  NULL::text AS user_tag1, NULL::text AS user_tag2, NULL::text AS user_tag3
           FROM boom_request_log
           WHERE key_hash = $1
           ORDER BY created_at DESC
           LIMIT $2 OFFSET $3"#,
    )
    .bind(key_hash)
    .bind(per_page + 1)
    .bind(offset)
    .fetch_all(&mut tx)
    .await
    {
        Ok(r) => r,
        Err(e) => {
            cancel_guard.disarm();
            // MySql 会话超时恢复纪律：错误退出前显式终结事务。
            let _ = tx.rollback().await;
            return Err(e);
        }
    };

    if let Some(exact_total) = exact_total_without_count(offset, per_page, rows.len()) {
        cancel_guard.disarm();
        let _ = tx.commit().await;
        return Ok(LogsPage {
            logs: rows,
            page,
            per_page,
            total: exact_total,
            total_capped: false,
        });
    }

    let remaining = LOGS_TOTAL_BUDGET.saturating_sub(started.elapsed());
    if remaining < LOGS_COUNT_MIN_REMAINING {
        cancel_guard.disarm();
        let _ = tx.commit().await;
        return Ok(lower_bound_page(rows, page, per_page, offset));
    }
    let count_timeout = remaining.min(LOGS_COUNT_MAX_TIMEOUT);
    if let Err(e) = boom_db::set_tx_statement_timeout(&mut tx, count_timeout).await {
        cancel_guard.disarm();
        let _ = tx.rollback().await;
        return Err(e);
    }

    let count_res: Result<i64, DbError> = qs::<i64>(
        r#"SELECT COUNT(*) FROM (
               SELECT 1 FROM boom_request_log WHERE key_hash = $1 LIMIT $2
           ) t"#,
    )
    .bind(key_hash)
    .bind(LOGS_COUNT_CAP)
    .fetch_one(&mut tx)
    .await;
    cancel_guard.disarm();

    match count_res {
        Ok(t) => {
            tx.commit().await?;
            Ok(LogsPage {
                logs: rows,
                page,
                per_page,
                total: t,
                total_capped: t >= LOGS_COUNT_CAP,
            })
        }
        Err(e) if is_statement_timeout(&e) => {
            tracing::debug!(
                "boom_audit::list_logs_for_key count query timed out after {:?}; falling back to lower bound",
                count_timeout
            );
            let _ = tx.rollback().await;
            Ok(lower_bound_page(rows, page, per_page, offset))
        }
        Err(e) => {
            let _ = tx.rollback().await;
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_query() -> LogsQuery {
        LogsQuery {
            page: 1,
            per_page: 50,
            ..Default::default()
        }
    }

    #[test]
    fn uuid_and_ip_detection_drive_exact_vs_prefix_match() {
        assert!(is_uuid_str("550e8400-e29b-41d4-a716-446655440000"));
        assert!(!is_uuid_str("550e8400-e29b"));
        assert!(!is_uuid_str("550e8400-e29b-41d4-a716-44665544000g"));
        assert!(is_ip_addr("122.242.232.185"));
        assert!(is_ip_addr("::1"));
        assert!(!is_ip_addr("122.242.232."));
    }

    #[test]
    fn request_id_and_client_ip_use_exact_or_prefix_index_predicates() {
        let mut q = empty_query();
        q.request_id = Some("550e8400-e29b-41d4-a716-446655440000".into());
        q.client_ip = Some("122.242.232.185".into());
        let plan = LogsFilterPlan::build(&q, None);
        assert!(plan.where_sql.contains("rl.request_id = $1"));
        assert!(plan.where_sql.contains("rl.client_ip = $2"));
        assert_eq!(
            plan.binds,
            vec![
                FilterBind::Text("550e8400-e29b-41d4-a716-446655440000".into()),
                FilterBind::Text("122.242.232.185".into()),
            ]
        );

        let mut prefix_q = empty_query();
        prefix_q.request_id = Some("req_abc".into());
        prefix_q.client_ip = Some("122.242.".into());
        let plan = LogsFilterPlan::build(&prefix_q, None);
        assert!(plan.where_sql.contains("rl.request_id LIKE $1"));
        assert!(plan.where_sql.contains("rl.client_ip LIKE $2"));
        assert_eq!(
            plan.binds,
            vec![
                FilterBind::Text("req\\_abc%".into()),
                FilterBind::Text("122.242.%".into()),
            ]
        );
    }

    #[test]
    fn resolved_models_pushdown_uses_equality_or_any_and_includes_retired_models() {
        let distinct = vec![
            "deepseek-v1-retired".to_string(),
            "deepseek-v2-online".to_string(),
            "qwen-3".to_string(),
        ];
        assert_eq!(
            match_models_against_filter(&distinct, "deepseek", true),
            ModelIndexResolution::Exact(vec![
                "deepseek-v1-retired".to_string(),
                "deepseek-v2-online".to_string(),
            ])
        );
        assert_eq!(
            match_models_against_filter(&distinct, "nonexistent", true),
            ModelIndexResolution::NoMatch
        );
        // Non-exhaustive scan must never short-circuit to NoMatch or partial Exact.
        assert_eq!(
            match_models_against_filter(&distinct, "nonexistent", false),
            ModelIndexResolution::Fallback
        );
        assert_eq!(
            match_models_against_filter(&distinct, "deepseek", false),
            ModelIndexResolution::Fallback
        );
        // Explicit `=exact` skips loose scan and goes straight to rl.model = $N.
        assert_eq!(
            match_models_against_filter(&distinct, "=deepseek-v2-online", true),
            ModelIndexResolution::Fallback
        );

        let single_models = vec!["deepseek-v2-online".to_string()];
        let plan = LogsFilterPlan::build(&empty_query(), Some(&single_models));
        assert!(plan.where_sql.contains("rl.model = $1"));
        assert_eq!(
            plan.binds,
            vec![FilterBind::Text("deepseek-v2-online".into())]
        );

        let multi_models = vec![
            "deepseek-v1-retired".to_string(),
            "deepseek-v2-online".to_string(),
        ];
        let plan = LogsFilterPlan::build(&empty_query(), Some(&multi_models));
        assert!(plan.where_sql.contains("rl.model = ANY($1)"));
        assert_eq!(
            plan.binds,
            vec![FilterBind::TextArray(multi_models)]
        );
    }

    #[test]
    fn key_alias_strictly_filters_log_row_while_key_hash_uses_exact_equality() {
        let mut by_alias = empty_query();
        by_alias.key_alias = Some("001".into());
        let plan = LogsFilterPlan::build(&by_alias, None);
        assert!(plan
            .where_sql
            .contains("(rl.key_alias ILIKE $1 OR rl.key_name ILIKE $1)"));
        assert!(!plan.where_sql.contains("key_hash"));

        let mut by_hash = empty_query();
        by_hash.key_hash = Some("hash-exact".into());
        let plan = LogsFilterPlan::build(&by_hash, None);
        assert!(plan.where_sql.contains("rl.key_hash = $1"));
        assert_eq!(plan.binds, vec![FilterBind::Text("hash-exact".into())]);
    }

    #[test]
    fn model_fallback_supports_substring_default_and_exact_override() {
        let mut q = empty_query();
        q.model = Some("DeepSeek-V4".into());
        let plan = LogsFilterPlan::build(&q, None);
        assert!(plan.where_sql.contains("rl.model ILIKE $1"));
        assert_eq!(plan.binds, vec![FilterBind::Text("%DeepSeek-V4%".into())]);

        let mut exact_q = empty_query();
        exact_q.model = Some("=DeepSeek-V4-Flash".into());
        let plan = LogsFilterPlan::build(&exact_q, None);
        assert!(plan.where_sql.contains("rl.model = $1"));
        assert_eq!(
            plan.binds,
            vec![FilterBind::Text("DeepSeek-V4-Flash".into())]
        );

        let mut wild_q = empty_query();
        wild_q.model = Some("*Flash*".into());
        let plan = LogsFilterPlan::build(&wild_q, None);
        assert!(plan.where_sql.contains("rl.model ILIKE $1"));
        assert_eq!(plan.binds, vec![FilterBind::Text("%Flash%".into())]);
    }

    #[test]
    fn error_and_non200_status_include_partial_index_guards() {
        let mut q = empty_query();
        q.status = Some("error".into());
        q.status_code = Some(502);
        q.error = Some("timeout".into());
        let plan = LogsFilterPlan::build(&q, None);
        assert!(plan.where_sql.contains("rl.status_code != 200"));
        assert!(plan
            .where_sql
            .contains("rl.status_code != 200 AND rl.status_code = $1"));
        assert!(plan
            .where_sql
            .contains("rl.error_type IS NOT NULL AND rl.error_type ILIKE $2"));
        assert_eq!(
            plan.binds,
            vec![
                FilterBind::SmallInt(502),
                FilterBind::Text("%timeout%".into()),
            ]
        );
    }

    #[test]
    fn count_sql_never_joins_team_table_and_team_alias_uses_subquery() {
        let mut q = empty_query();
        q.model = Some("Qwen".into());
        let plan = LogsFilterPlan::build(&q, None);
        let count_sql = plan.build_count_sql();
        assert!(!count_sql.contains("boom_team_table"));

        let mut team_q = empty_query();
        team_q.team_alias = Some("platform".into());
        let team_plan = LogsFilterPlan::build(&team_q, None);
        assert!(team_plan
            .where_sql
            .contains("rl.team_id IN (SELECT team_id FROM boom_team_table WHERE team_alias ILIKE $1)"));
        let team_count_sql = team_plan.build_count_sql();
        assert!(!team_count_sql.contains("LEFT JOIN"));
        let list_sql = team_plan.build_list_sql();
        assert!(list_sql.contains("LIMIT $2 OFFSET $3"));
        assert!(list_sql.contains("LEFT JOIN boom_team_table bt ON rl.team_id = bt.team_id"));
    }

    #[test]
    fn api_path_uses_prefix_when_rooted_and_contains_otherwise() {
        let mut rooted = empty_query();
        rooted.api_path = Some("/v1/chat".into());
        let plan = LogsFilterPlan::build(&rooted, None);
        assert!(plan.where_sql.contains("rl.api_path LIKE $1"));
        assert_eq!(plan.binds, vec![FilterBind::Text("/v1/chat%".into())]);

        let mut partial = empty_query();
        partial.api_path = Some("completions".into());
        let plan = LogsFilterPlan::build(&partial, None);
        assert!(plan.where_sql.contains("rl.api_path ILIKE $1"));
        assert_eq!(plan.binds, vec![FilterBind::Text("%completions%".into())]);
    }

    #[test]
    fn exact_total_without_count_skips_count_when_page_not_full() {
        // Page 1, 0 rows -> exact total 0
        assert_eq!(exact_total_without_count(0, 50, 0), Some(0));
        // Page 1, 17 rows -> exact total 17
        assert_eq!(exact_total_without_count(0, 50, 17), Some(17));
        // Page 1, 50 rows (probe returned 50, no 51st row) -> exact total 50
        assert_eq!(exact_total_without_count(0, 50, 50), Some(50));
        // Page 1, 51 rows (has_next = true) -> need count
        assert_eq!(exact_total_without_count(0, 50, 51), None);
        // Page 3 (offset 100), 12 rows -> exact total 112
        assert_eq!(exact_total_without_count(100, 50, 12), Some(112));
        // Page 3 (offset 100), 0 rows (jumped past last page) -> don't guess 100
        assert_eq!(exact_total_without_count(100, 50, 0), None);
    }

    #[test]
    fn probe_failure_policy_times_out_transiently_and_disables_on_other_errors() {
        assert_eq!(
            probe_failure_policy(&DbError::Protocol(
                "canceling statement due to statement timeout".into()
            )),
            ProbeFailurePolicy::TransientRetry
        );
        assert_eq!(
            probe_failure_policy(&DbError::Protocol(
                "syntax error at or near \"dm\"".into()
            )),
            ProbeFailurePolicy::DisablePermanently
        );
        assert_eq!(
            probe_failure_policy(&DbError::Protocol(
                "current transaction is aborted, commands ignored until end of transaction block"
                    .into()
            )),
            ProbeFailurePolicy::DisablePermanently
        );
    }

    #[test]
    fn lower_bound_page_does_not_inflate_total_to_count_cap() {
        let page = lower_bound_page(Vec::new(), 1, 50, 0);
        assert_eq!(page.total, 0);
        assert!(page.total_capped);
        assert!(page.total < LOGS_COUNT_CAP);

        // Simulate page 1 (offset 0) with 51 probed rows -> lower bound is 51 (2+ pages), never 50,000.
        assert_eq!(lower_bound_total(0, 51), 51);
        assert_eq!(lower_bound_total(100, 51), 151);
    }
}
