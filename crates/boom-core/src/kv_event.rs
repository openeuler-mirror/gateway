use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// Storage tier for KV cache blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StorageTier {
    Gpu,
    Cpu,
    Ssd,
    Remote,
}

impl StorageTier {
    /// Priority score for tier-aware routing (higher = faster access).
    pub fn priority_score(&self) -> f64 {
        match self {
            Self::Gpu => 1.0,
            Self::Cpu => 0.7,
            Self::Ssd => 0.4,
            Self::Remote => 0.2,
        }
    }
}

/// A single KV-cache event reported by an inference engine worker.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum GatewayKvEvent {
    /// A KV-cache block was stored on a worker.
    #[serde(rename = "store")]
    Store {
        /// Model name this block belongs to.
        model: String,
        worker_id: String,
        /// Sequence-level hash (identifies the full request sequence).
        sequence_hash: String,
        /// Prefix hash (identifies the prefix shared across blocks).
        prefix_hash: String,
        /// Block hash from vLLM (used for EvictBlocks removal lookup).
        local_hash: u64,
        /// Parent block hash. `None` for root blocks (first block of a new sequence),
        /// `Some(hash)` for continuation blocks that chain to a parent.
        #[serde(default)]
        parent_hash: Option<u64>,
        /// Block index within the sequence (0-based).
        block_index: u64,
        /// Raw bytes of this block (gateway-side prefix serialization, chunked by
        /// block_size). Hashed via xxhash3-64 to form the trie edge key. Not
        /// vLLM token IDs — the trie is a gateway-internal affinity hint.
        block_bytes: Vec<u8>,
        /// Block size in bytes (chunk length the bytes were sliced at).
        block_size: u32,
        /// Storage tier where this block resides.
        storage_tier: StorageTier,
    },

    /// KV-cache blocks were removed from a worker.
    #[serde(rename = "remove")]
    Remove {
        worker_id: String,
        sequence_hash: String,
        /// If provided, only remove blocks from this tier.
        storage_tier: Option<StorageTier>,
    },

    /// Specific KV-cache blocks were evicted from a worker (per-block granularity).
    #[serde(rename = "evict_blocks")]
    EvictBlocks {
        model: String,
        worker_id: String,
        /// Block hashes that were evicted.
        block_hashes: Vec<u64>,
        /// The storage tier from which blocks were removed.
        /// When present, only removes the worker if the tier matches,
        /// preventing incorrect removal during GPU↔CPU swap.
        storage_tier: Option<StorageTier>,
    },

    /// A batch of chained blocks stored under one worker in one shot. Used by
    /// the gateway's self-contained record path: a routed request's prefix is
    /// chunked into blocks and recorded as ONE batch (one trie write lock,
    /// walked along the parent chain), avoiding per-block lock churn for long
    /// contexts. `blocks` MUST be in parent→child order (block[0] is root or
    /// chains to an existing parent; block[i>0] chains to block[i-1]).
    #[serde(rename = "store_batch")]
    StoreBatch {
        model: String,
        worker_id: String,
        blocks: Vec<BatchBlock>,
    },
}

/// One block in a `StoreBatch`. `local_hash=0` → the backend derives a
/// synthetic identity hash from `block_bytes` (xxhash3-64), same as `Store`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchBlock {
    pub local_hash: u64,
    pub parent_hash: Option<u64>,
    pub block_bytes: Vec<u8>,
    pub block_size: u32,
    pub storage_tier: StorageTier,
}

/// Result of a KV-cache prefix match lookup.
#[derive(Debug, Clone)]
pub struct KvMatchResult {
    /// Worker ID with the best match.
    pub worker_id: String,
    /// Number of consecutive prefix blocks matched (hit blocks).
    pub match_depth: u64,
    /// Total prefix blocks in the request (input blocks). hit_ratio =
    /// match_depth / total_blocks. Stored raw so the dashboard can derive
    /// the ratio without re-tokenizing.
    pub total_blocks: u64,
    /// Hit ratio: matched_blocks / total_blocks.
    pub hit_ratio: f64,
    /// Load score (0.0–1.0, higher means more available).
    pub load_score: f64,
    /// Combined score (weighted sum of hit + load, no tier — self-contained
    /// mode records all blocks as Gpu so tier carries no signal).
    pub combined_score: f64,
}

/// Load state tracked per worker. (LoadMetrics events removed; retained for
/// future load-based tie-breaking.)
#[derive(Debug, Clone, Default)]
pub struct LoadState {
    pub queue_depth: u64,
    pub kv_utilization: f64,
    pub running_requests: u64,
}

/// A request prefix, pre-hashed into per-block keys ONCE per request.
///
/// The request's serialized prefix bytes are only ever consumed to derive
/// block hashes (find walks the trie on `content_hashes`; record inserts
/// `(content, chain)` pairs) and two numbers (`total_bytes` for DFX,
/// block count). Carrying the raw bytes through the whole request lifetime
/// — routing → flow-control queue → upstream call → record — cost one full
/// prompt copy per in-flight request plus a second copy and a second full
/// hash pass at record time. `PreparedPrefix` replaces the byte payload:
/// 16 bytes per 512-byte block (~3% of the payload), computed once in the
/// kvc orchestrator, then shared (by reference) by the policy query and the
/// rollback re-select, and finally moved (zero-copy) into the record task.
///
/// All walks that consume it are ITERATIVE (no recursion anywhere in the
/// trie's insert/query/drop paths — see TokenPrefixIndex).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PreparedPrefix {
    /// Content hash per full block (xxhash3-64, position-blind — the trie
    /// edge key). `find_matches_prepared` walks on these.
    pub content_hashes: Vec<u64>,
    /// Position-chained effective hash per block: eff(0) = content(0),
    /// eff(i) = chain(eff(i-1), content(i)). The block_lookup / LRU key —
    /// `record_prepared` inserts these as the eviction keys.
    pub chain_hashes: Vec<u64>,
    /// Total serialized prefix byte length. Non-zero with zero hashes means
    /// "prefix shorter than one block" (find returns no match, record
    /// no-ops — identical to the old byte-path behavior).
    pub total_bytes: usize,
    /// Block size the hashes were chunked with. Defensive only: all
    /// production tries use the same `KV_BLOCK_SIZE` constant, so a
    /// mismatch (possible only if the trie was rebuilt mid-request with a
    /// different size — currently impossible) makes find return no match
    /// and record skip, matching the old best-effort semantics.
    pub block_size: usize,
}

impl PreparedPrefix {
    /// Nothing to match or learn (kvc disabled / single candidate / empty
    /// request). Equivalent of the old empty `prefix_bytes` slice.
    pub fn is_empty(&self) -> bool {
        self.total_bytes == 0
    }

    /// Number of full blocks in the prefix (= the old
    /// `prefix_block_count`). DFX `kv_input_blocks`.
    pub fn total_blocks(&self) -> u64 {
        self.content_hashes.len() as u64
    }
}

/// Per-model entry of [`KvIndexStatsSnapshot`]: claim blocks held by that
/// model's trie (worker-claim count, LRU-capped — same unit as the global
/// `blocks` counter, so per-model values sum to it).
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
pub struct KvModelIndexStats {
    pub model: String,
    pub blocks: usize,
}

/// Point-in-time memory-state snapshot of the prefix index. Backs
/// `GET /admin/stats/kvc-index` (dashboard Debug page "KVC Index" block).
/// All fields are O(1)/O(models) reads — no hot-path cost, on-demand only.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
pub struct KvIndexStatsSnapshot {
    /// Bytes per trie block (the chunking constant, e.g. 512).
    pub block_size: usize,
    /// Claim blocks held (LRU-capped by `max_blocks`).
    pub blocks: usize,
    /// LRU capacity.
    pub max_blocks: usize,
    /// Live trie nodes (roots + interior + leaves) — NOT capped by config.
    pub nodes: usize,
    /// `nodes - blocks` (saturating): shell nodes whose claims were evicted
    /// but whose skeleton still links the tree.
    pub shells: usize,
    /// Blocks whose TTL timer is still pending.
    pub ttl_pending: usize,
    /// Per-model claim-block counts, sorted by `blocks` descending.
    pub models: Vec<KvModelIndexStats>,
    /// Full-tree stale sweeps that actually ran (gate passed).
    pub sweep_attempts: u64,
    /// A shell-producing eviction happened after the last completed sweep.
    pub sweep_pending: bool,
    /// Whether a sweep ever ran (`since_last_ms` is meaningful only then).
    pub sweep_ever_ran: bool,
    /// Milliseconds since the last completed sweep.
    pub sweep_since_last_ms: u64,
}

/// Backend interface for the KV-cache prefix index.
///
/// Implemented by TokenPrefixIndex (in boom-kvindex) and consumed by KvcAwarePolicy
/// (in boom-routing). Defined in boom-core so both crates can access it
/// without creating a circular dependency.
pub trait KvIndexBackend: Send + Sync {
    /// Apply a single KV event to the index.
    fn apply_event(&self, event: &GatewayKvEvent);

    /// Find workers with the best KV-cache prefix match for the given prefix bytes.
    fn find_matches(
        &self,
        model: &str,
        prefix_bytes: &[u8],
        candidate_worker_ids: &[String],
    ) -> Vec<KvMatchResult>;

    /// Remove all index entries for a worker.
    fn remove_worker(&self, worker_id: &str);

    /// Total number of indexed blocks.
    fn block_count(&self) -> usize;

    /// Number of prefix blocks the request's prefix bytes hash into (the input
    /// block count for DFX). Same as request_hashes.len() inside find_matches;
    /// exposed so callers can record it even when no worker matched (empty
    /// find_matches result). Default 0 for backends without a block notion.
    fn prefix_block_count(&self, _prefix_bytes: &[u8]) -> u64 {
        0
    }

    /// Record a routed request's prefix under `worker_id` so future requests
    /// with a matching prefix route there (self-contained affinity learning).
    /// Chunks `prefix_bytes` by the backend's block_size, chains parents, and
    /// inserts via the Store path. Default no-op for backends that don't learn.
    fn record_request_prefix(
        &self,
        _model: &str,
        _worker_id: &str,
        _prefix_bytes: &[u8],
        _storage_tier: StorageTier,
    ) {
    }

    /// Prepare a request prefix ONCE: chunk by this backend's block_size and
    /// hash both key families. The returned [`PreparedPrefix`] replaces the
    /// raw byte payload for the rest of the request lifetime (policy query,
    /// rollback re-select, deferred record) — 16 bytes per block instead of
    /// the full prompt. Default: an empty prepared (backends without a block
    /// notion).
    fn prepare_prefix(&self, _prefix_bytes: &[u8]) -> PreparedPrefix {
        PreparedPrefix::default()
    }

    /// `find_matches` on a pre-hashed prefix (the hash pass runs once per
    /// request in the orchestrator, not once per consumer). Semantically
    /// identical to `find_matches(model, bytes, ids)` for the bytes the
    /// prefix was prepared from. Default: no match.
    fn find_matches_prepared(
        &self,
        _model: &str,
        _prepared: &PreparedPrefix,
        _candidate_worker_ids: &[String],
    ) -> Vec<KvMatchResult> {
        Vec::new()
    }

    /// `record_request_prefix` on a prepared prefix — takes the hash card by
    /// reference (the caller MOVES the owned card in; no byte copy, no second
    /// hash pass). Default no-op.
    fn record_prepared(
        &self,
        _model: &str,
        _worker_id: &str,
        _prepared: &PreparedPrefix,
        _storage_tier: StorageTier,
    ) {
    }

    /// Prune approximate-mode blocks older than `ttl` (TTL eviction, complements
    /// LRU). Default no-op.
    fn prune_expired(&self, _ttl: std::time::Duration) {}

    /// Sweep stale empty nodes left behind by non-cascading eviction
    /// (nodes with no workers and no children). Throttled internally;
    /// safe to call from a periodic task. Default no-op.
    fn sweep_stale(&self) {}

    /// Enable/disable TTL metadata maintenance (timers map + expiration
    /// heap). When disabled (`router_ttl_secs <= 0`), the backend must not
    /// allocate or record TTL bookkeeping that no prune task will ever
    /// drain. LRU eviction remains fully functional. Disabling releases
    /// any accumulated TTL metadata; enabling resumes recording for NEW
    /// blocks only (no backfill of old ones). Default no-op for backends
    /// that do not keep TTL metadata.
    fn set_ttl_enabled(&self, _enabled: bool) {}

    /// Return all model names currently tracked.
    fn model_names(&self) -> HashSet<String>;

    /// Dump index state for debugging: (model, trie_key, workers, tier, depth).
    fn debug_dump(&self) -> Vec<(String, u64, Vec<String>, StorageTier, u64)>;

    /// Latest reported scheduling queue depth for a worker (from LoadMetrics
    /// events). Used to load-balance auxiliary calls (e.g. `/tokenize`) across
    /// vLLM endpoints. Returns None when no metrics have arrived yet.
    fn queue_depth_for(&self, _worker_id: &str) -> Option<u64> {
        None
    }

    /// Maximum number of blocks the index can hold (LRU capacity). 0 if the
    /// backend doesn't enforce a limit. Reported in the selection log so
    /// `block_count / block_capacity` shows how close the trie is to evicting.
    fn block_capacity(&self) -> usize {
        0
    }

    /// Live-resize the LRU capacity WITHOUT wiping the learned trie (a
    /// rebuild is only required when the scheduling policy itself flips).
    /// Shrinking evicts least-recently-used blocks through the same cleanup
    /// path as insert-time eviction. Default no-op for backends without a
    /// capacity notion.
    fn set_block_capacity(&self, _max_blocks: usize) {}

    /// Live trie NODE count (roots + interior + leaves). Unlike
    /// `block_count` (claims, LRU-capped), node count is not capped by
    /// configuration: `nodes - blocks` is the shell population — the memory
    /// signal hidden from the fill ratio. Default 0 (backends without a
    /// node-based structure).
    fn node_count(&self) -> usize {
        0
    }

    /// Global memory-state snapshot for the debug dashboard
    /// (`GET /admin/stats/kvc-index`). On-demand only — never called on the
    /// routing path. Default: all-zero snapshot for backends without a trie
    /// structure.
    fn stats_snapshot(&self) -> KvIndexStatsSnapshot {
        KvIndexStatsSnapshot::default()
    }
}
