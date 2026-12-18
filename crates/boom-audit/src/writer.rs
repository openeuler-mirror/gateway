//! `boom_request_log` 的后台批量写入管道（表所有权归 boom-audit，§3：
//! 该表的全部 SQL 在本 crate）。
//!
//! 架构（自 boom-main/request_log.rs 迁入，行为不变）：
//!   - 发送侧（热路径）：`try_send` 进 mpsc channel（100K 容量），
//!     非阻塞立即返回。通道满时丢弃记录并递增 `dropped`——只有持续
//!     DB 故障 >2s（50K QPS 下）才会触发。
//!   - 接收侧（单任务）：排空 channel 进缓冲，每 100ms 或满 2000 行
//!     flush 一次。批量 INSERT（一条语句 2000 行）把 DB 往返从 N 摊到
//!     N/2000。
//!   - 重试：瞬时错误按批退避重试，超过预算后丢批并计数。
//!
//! 生命周期：启动 spawn 一次，进程级存活。AppState reload 时写入器
//! 保留（DB 池本身跨 reload 存活）。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use boom_core::LogDroppedCounter;
use boom_core::UserTags;
use boom_db::{DbError, DbPool};
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

/// Channel capacity — sized to absorb ~2s of DB outage at 50K QPS.
/// Single RequestLog ≈ 850 bytes → 100K slots × 850B ≈ 85 MB peak.
const LOG_CHANNEL_CAPACITY: usize = 100_000;
/// Max rows per batch INSERT. PG parameter limit (65535) / 31 columns ≈ 2114.
/// 2000 leaves headroom and aligns with flush interval at 50K QPS.
const LOG_BATCH_SIZE: usize = 2_000;
/// SQLite default SQLITE_MAX_VARIABLE_NUMBER is 32766 (32766 / 31 ≈ 1056).
/// Keep batches at 500 rows (15,500 params) for generous headroom and short write locks.
const LOG_BATCH_SIZE_SQLITE: usize = 500;
/// Flush window. At 50K QPS this batches ~5000 rows (3 INSERTs).
const LOG_FLUSH_INTERVAL: Duration = Duration::from_millis(100);
/// Per-batch INSERT timeout. 2000-row INSERT can take ~1s under load.
const LOG_INSERT_TIMEOUT: Duration = Duration::from_secs(10);
/// One in-flight batch plus the bounded channel. No extra replay queue.
/// Leave time for reconnection after a short DB failover.
const RETRY_BUDGET: Duration = Duration::from_secs(60);
/// Upper bound on waiting for the writer's final drain during shutdown.
/// Must stay well under the docker stop grace period (default 10s) — the
/// shutdown sequence still has the prompt-log flush and pool close after us.
const LOG_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);

/// A single request log record.
pub struct RequestLog {
    pub request_id: Option<String>,
    pub key_hash: String,
    pub key_name: Option<String>,
    pub key_alias: Option<String>,
    pub team_id: Option<String>,
    pub model: String,
    pub model_name: Option<String>,
    pub api_path: String,
    pub is_stream: bool,
    pub status_code: u16,
    pub error_type: Option<String>,
    pub error_message: Option<String>,
    pub input_tokens: Option<i32>,
    pub output_tokens: Option<i32>,
    pub duration_ms: Option<i32>,
    pub ttft_ms: Option<i32>,
    pub deployment_id: Option<String>,
    pub client_ip: Option<String>,
    /// vLLM-reported real KV-cache hit (HBM + external store), from the final
    /// usage chunk's prompt_tokens_details.cached_tokens.
    pub cached_tokens: Option<i64>,
    // DFX scheduling observability — columns on boom_request_log.
    pub schedule_policy: Option<String>,
    pub kv_hit_blocks: Option<i64>,
    pub kv_input_blocks: Option<i64>,
    pub trie_blocks: Option<i64>,
    pub trie_max_blocks: Option<i64>,
    pub request_tokens: Option<i64>,
    /// Wall-clock time spent waiting in the gateway's flow control queue
    /// (ms). NULL on pass-through deployments (no slot configured) and
    /// on error paths that fire before acquire() returns.
    pub queue_wait_ms: Option<i32>,
    /// Header values extracted from the configured user_tag_headers —
    /// written to the independent user_tag1/2/3 columns.
    pub user_tags: UserTags,
}

/// Background audit-log writer.
pub struct LogWriter {
    tx: mpsc::Sender<RequestLog>,
    shutdown_tx: mpsc::Sender<oneshot::Sender<()>>,
    dropped: Arc<AtomicU64>,
}

impl LogWriter {
    /// Enqueue a log record. Non-blocking; on full channel the record is
    /// dropped and `dropped` counter incremented.
    ///
    /// Public API: `log_request(writer, log)` should be preferred over this
    /// to keep call sites readable.
    pub fn try_enqueue(&self, log: RequestLog) {
        match self.tx.try_send(log) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                // Channel closed = writer task exited (shutdown drain finished,
                // or the task died). debug, not error: during shutdown the tail
                // of in-flight requests all land here, and the dropped counter
                // already makes the loss visible.
                tracing::debug!("LogWriter channel closed — log_writer task not running");
            }
        }
    }

    /// Ask the writer task to drain its channel and flush one final batch,
    /// bounded by [`LOG_SHUTDOWN_TIMEOUT`]. Unlike the prompt-log writer
    /// there is no caller-side fallback flush: the pool is owned by the
    /// task, so if the task is already gone (or misses the deadline) the
    /// tail batch is lost and only warned about.
    pub async fn shutdown_flush(&self) {
        let (ack_tx, ack_rx) = oneshot::channel();
        if self.shutdown_tx.send(ack_tx).await.is_ok() {
            if tokio::time::timeout(LOG_SHUTDOWN_TIMEOUT, ack_rx).await.is_err() {
                tracing::warn!(
                    timeout_secs = LOG_SHUTDOWN_TIMEOUT.as_secs(),
                    "audit log final flush still in progress — tail batch may be lost"
                );
            }
        } else {
            tracing::warn!("audit log writer task already gone — unflushed batch (if any) lost");
        }
    }
}

impl LogDroppedCounter for LogWriter {
    fn dropped_count(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

/// Spawn the background writer task and return a handle for enqueueing logs.
///
/// `pool` should be a *dedicated* DbPool (not the shared main pool) — log
/// writes must not compete with auth/routing for connections
/// (`boom_db::connect_log_pool`).
/// `instance_id` is stamped onto every row at flush time — the single
/// injection point, so every RequestLog construction site (route handlers
/// and error helpers) is automatically covered.
pub fn start_log_writer(pool: DbPool, instance_id: Arc<str>) -> Arc<LogWriter> {
    let (tx, rx) = mpsc::channel(LOG_CHANNEL_CAPACITY);
    let (shutdown_tx, shutdown_rx) = mpsc::channel(1);
    let dropped = Arc::new(AtomicU64::new(0));
    let writer = Arc::new(LogWriter {
        tx,
        shutdown_tx,
        dropped: dropped.clone(),
    });
    tokio::spawn(log_writer_task(rx, shutdown_rx, pool, dropped, instance_id));
    writer
}

async fn log_writer_task(
    mut rx: mpsc::Receiver<RequestLog>,
    mut shutdown_rx: mpsc::Receiver<oneshot::Sender<()>>,
    pool: DbPool,
    dropped: Arc<AtomicU64>,
    instance_id: Arc<str>,
) {
    let batch_size = if pool.dialect() == boom_db::Dialect::Sqlite {
        LOG_BATCH_SIZE_SQLITE
    } else {
        LOG_BATCH_SIZE
    };
    tracing::info!(
        channel_capacity = LOG_CHANNEL_CAPACITY,
        batch_size = batch_size,
        flush_ms = LOG_FLUSH_INTERVAL.as_millis() as u64,
        "log_writer task started"
    );

    let mut buffer: Vec<RequestLog> = Vec::with_capacity(batch_size);
    // Skip missed ticks — under load the channel arm fires more often than
    // the timer; default tokio interval would "catch up" with rapid flushes
    // we don't need.
    let mut flush_timer = tokio::time::interval(LOG_FLUSH_INTERVAL);
    flush_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // Discard the immediate first tick (interval fires at t=0).
    flush_timer.tick().await;

    // Periodic stats logger — surfaces drop rate so operators can size the
    // channel vs. actual DB throughput. Every 60s.
    let mut stats_timer = tokio::time::interval(Duration::from_secs(60));
    stats_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    stats_timer.tick().await;
    let mut last_dropped: u64 = 0;

    loop {
        tokio::select! {
            // recv() returns None when all senders dropped — only happens at shutdown.
            Some(log) = rx.recv() => {
                buffer.push(log);
                if buffer.len() >= batch_size {
                    flush_batch(&pool, &mut buffer, &dropped, &instance_id).await;
                }
            }
            _ = flush_timer.tick() => {
                if !buffer.is_empty() {
                    flush_batch(&pool, &mut buffer, &dropped, &instance_id).await;
                }
            }
            _ = stats_timer.tick() => {
                let total = dropped.load(Ordering::Relaxed);
                if total != last_dropped {
                    tracing::warn!(
                        total_dropped = total,
                        delta = total - last_dropped,
                        "audit log drops in past 60s (channel full or batch failures)",
                    );
                    last_dropped = total;
                }
            }
            done = shutdown_rx.recv() => {
                // Graceful shutdown: close the channel (sends after this fail
                // with Closed → counted as dropped), drain what's already
                // queued, flush in LOG_BATCH_SIZE chunks — a single
                // mega-INSERT would blow PG's 65535 placeholder limit — then
                // ack so the caller knows the tail is durable.
                rx.close();
                while let Some(log) = rx.recv().await {
                    buffer.push(log);
                    if buffer.len() >= batch_size {
                        flush_batch(&pool, &mut buffer, &dropped, &instance_id).await;
                    }
                }
                if !buffer.is_empty() {
                    flush_batch(&pool, &mut buffer, &dropped, &instance_id).await;
                }
                tracing::info!("audit log writer drained and exiting");
                if let Some(done) = done {
                    let _ = done.send(());
                }
                return;
            }
        }
    }
}

fn transient(err: &DbError) -> bool {
    match err {
        DbError::Io(_) | DbError::PoolTimedOut | DbError::WorkerCrashed => true,
        DbError::Database(db) => db.code().is_some_and(|code| {
            code.starts_with("08")
                || matches!(
                    code.as_ref(),
                    "40001" | "40P01" | "55P03" | "57014" | "57P01" | "57P02" | "57P03" | "53300" | "5" | "6"
                )
        }),
        _ => false,
    }
}

/// A timeout may mean a committed INSERT whose response was lost. Reuse
/// the same primary keys across retries and verify *all* rows on conflict.
async fn already_committed(pool: &DbPool, ids: &[Uuid]) -> Result<bool, DbError> {
    let slots = (1..=ids.len())
        .map(|i| format!("${i}"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut query = boom_db::qs::<i64>(format!(
        "SELECT COUNT(*) FROM boom_request_log WHERE id IN ({slots})"
    ));
    for id in ids {
        query = query.bind(*id);
    }
    Ok(query.fetch_one(pool).await? == ids.len() as i64)
}

async fn flush_batch(
    pool: &DbPool,
    buffer: &mut Vec<RequestLog>,
    dropped: &AtomicU64,
    instance_id: &str,
) {
    let batch_len = buffer.len();
    let ids: Vec<_> = (0..batch_len).map(|_| Uuid::new_v4()).collect();
    let deadline = tokio::time::Instant::now() + RETRY_BUDGET;
    let mut delay = Duration::from_millis(250);
    let mut attempt = 0;
    loop {
        attempt += 1;
        let write = async {
            match batch_insert(pool, buffer, instance_id, &ids).await {
                Err(err) if attempt > 1
                    && err.as_database_error().is_some_and(|e| e.is_unique_violation()) =>
                {
                    if already_committed(pool, &ids).await? {
                        Ok(batch_len as u64)
                    } else {
                        Err(err)
                    }
                }
                result => result,
            }
        };
        let limit = deadline.min(tokio::time::Instant::now() + LOG_INSERT_TIMEOUT);
        let retry = match tokio::time::timeout_at(limit, write).await {
            Ok(Ok(rows)) => {
                let missing = batch_len.saturating_sub(rows as usize);
                if missing > 0 {
                    dropped.fetch_add(missing as u64, Ordering::Relaxed);
                    tracing::warn!(batch_len, missing, "Partial audit INSERT");
                }
                if attempt > 1 {
                    tracing::info!(attempt, batch_len, "Audit batch recovered");
                }
                break;
            }
            Ok(Err(err)) => {
                tracing::warn!(attempt, batch_len, error = %err, "Audit INSERT failed");
                transient(&err)
            }
            Err(_) => {
                tracing::warn!(attempt, batch_len, "Audit INSERT timed out");
                true
            }
        };
        if !retry || tokio::time::Instant::now() + delay >= deadline {
            tracing::error!(attempt, batch_len, "Dropping unconfirmed audit batch");
            dropped.fetch_add(batch_len as u64, Ordering::Relaxed);
            break;
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(Duration::from_secs(3));
    }
    buffer.clear();
}

/// Build and execute a multi-row INSERT via `boom_db::BiQueryBuilder`.
///
/// Uses `push_values` to construct `VALUES ($1,$2,...), ($31,...), ...` with
/// 31 placeholders per row. At LOG_BATCH_SIZE=2000, this is 62000 placeholders
/// — under PG's 65535 protocol limit and MySQL's 65535 statement-placeholder
/// cap (translated to positional `?`).
async fn batch_insert(
    pool: &DbPool,
    batch: &[RequestLog],
    instance_id: &str,
    ids: &[Uuid],
) -> Result<u64, DbError> {
    let mut qb = boom_db::BiQueryBuilder::new(
        "INSERT INTO boom_request_log \
         (id, request_id, key_hash, key_name, key_alias, team_id, model, model_name, api_path, \
          is_stream, status_code, error_type, error_message, \
          input_tokens, output_tokens, duration_ms, deployment_id, client_ip, ttft_ms, \
          cached_tokens, schedule_policy, kv_hit_blocks, kv_input_blocks, \
          trie_blocks, trie_max_blocks, request_tokens, queue_wait_ms, \
          user_tag1, user_tag2, user_tag3, instance_id) ",
    );
    qb.push_values(batch.iter().zip(ids), |b, (log, id)| {
        b.push_bind(*id)
            .push_bind(log.request_id.clone())
            .push_bind(&log.key_hash)
            .push_bind(log.key_name.clone())
            .push_bind(log.key_alias.clone())
            .push_bind(log.team_id.clone())
            .push_bind(&log.model)
            .push_bind(log.model_name.clone())
            .push_bind(&log.api_path)
            .push_bind(log.is_stream)
            .push_bind(log.status_code as i16)
            .push_bind(log.error_type.clone())
            .push_bind(log.error_message.clone())
            .push_bind(log.input_tokens)
            .push_bind(log.output_tokens)
            .push_bind(log.duration_ms)
            .push_bind(log.deployment_id.clone())
            .push_bind(log.client_ip.clone())
            .push_bind(log.ttft_ms)
            .push_bind(log.cached_tokens)
            .push_bind(log.schedule_policy.clone())
            .push_bind(log.kv_hit_blocks)
            .push_bind(log.kv_input_blocks)
            .push_bind(log.trie_blocks)
            .push_bind(log.trie_max_blocks)
            .push_bind(log.request_tokens)
            .push_bind(log.queue_wait_ms)
            .push_bind(log.user_tags[0].clone())
            .push_bind(log.user_tags[1].clone())
            .push_bind(log.user_tags[2].clone())
            .push_bind(instance_id);
    });

    let result = qb.build().execute(pool).await?;
    Ok(result.rows_affected())
}

/// Enqueue a log record through the writer. Public API.
///
/// The hot path does one mpsc `try_send` (sub-microsecond) and returns.
///
/// `None` writer (no DB configured) is a no-op, matching the prior behavior
/// of `if let Some(pool) = pool { ... }`.
pub fn log_request(writer: Option<&LogWriter>, log: RequestLog) {
    if let Some(w) = writer {
        w.try_enqueue(log);
    }
}

#[cfg(test)]
mod retry_tests {
    use super::*;

    #[test]
    fn retry_only_transient_failures() {
        assert!(transient(&DbError::PoolTimedOut));
        assert!(transient(&DbError::Io(std::io::ErrorKind::ConnectionReset.into())));
        assert!(!transient(&DbError::PoolClosed));
        assert!(!transient(&DbError::RowNotFound));
        assert!(!transient(&DbError::Protocol("bad query".into())));
        assert!(LOG_BATCH_SIZE * 31 <= 65535);
    }
}
