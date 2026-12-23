use boom_core::kv_event::{
    GatewayKvEvent, KvIndexStatsSnapshot, KvMatchResult, KvModelIndexStats, PreparedPrefix,
    StorageTier,
};
use dashmap::DashMap;
use lru::LruCache;
use parking_lot::{Mutex, RwLock};
use std::collections::{HashMap, HashSet};
use std::hash::BuildHasher;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

use super::KvIndexBackend;

// ── Hashing (Fx-style: zero-sized build state, cheap for numeric IDs) ─────

const FX_SEED: u64 = 0x517c_c1b7_2722_0a95;

#[derive(Default)]
struct FxHasher {
    hash: u64,
}

impl FxHasher {
    #[inline]
    fn add_word(&mut self, word: u64) {
        self.hash = (self.hash.rotate_left(5) ^ word).wrapping_mul(FX_SEED);
    }
}

impl std::hash::Hasher for FxHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.hash
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut chunks = bytes.chunks_exact(8);
        for c in &mut chunks {
            let mut b = [0u8; 8];
            b.copy_from_slice(c);
            self.add_word(u64::from_le_bytes(b));
        }
        let rest = chunks.remainder();
        if !rest.is_empty() {
            let mut b = [0u8; 8];
            b[..rest.len()].copy_from_slice(rest);
            self.add_word(u64::from_le_bytes(b));
        }
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.add_word(i as u64);
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.add_word(i);
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.add_word(i as u64);
    }
}

#[derive(Clone, Copy, Default)]
struct FxBuildHasher;

impl BuildHasher for FxBuildHasher {
    type Hasher = FxHasher;

    #[inline]
    fn build_hasher(&self) -> FxHasher {
        FxHasher::default()
    }
}

// ── Compact ID key: 16 bytes, Copy (zero allocations) ────────────────────

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct BlockKey {
    model: u32,
    worker: u32,
    hash: u64,
}

/// Dense name → small-integer registry. Model/worker names are a tiny closed
/// set (config-scale), so storing one `u32` id per block instead of copying
/// 1–3B strings into every map eliminates the small-allocation overhead that
/// dominated per-block RSS. IDs are never reused (stale lookups return None).
#[derive(Default)]
struct NameRegistry {
    by_name: HashMap<String, u32>,
    by_id: Vec<String>,
}

impl NameRegistry {
    fn intern(&mut self, name: &str) -> u32 {
        if let Some(&id) = self.by_name.get(name) {
            return id;
        }
        let id = self.by_id.len() as u32;
        self.by_id.push(name.to_owned());
        self.by_name.insert(name.to_owned(), id);
        id
    }

    #[inline]
    fn id_of(&self, name: &str) -> Option<u32> {
        self.by_name.get(name).copied()
    }

    #[inline]
    fn name_of(&self, id: u32) -> Option<&str> {
        self.by_id.get(id as usize).map(|s| s.as_str())
    }
}

// ── Trie node (per-node Arc<RwLock>) ──────────────────────────────────────

type SharedBlock = Arc<RwLock<Block>>;

/// Children inline the overwhelmingly common single-child chain node
/// (16B inline) and only allocate a hash map on the second child. Boxed so
/// the enum stays 24B; the HashMap header is 32B (ZST FxBuildHasher) once
/// promoted.
#[allow(clippy::box_collection)] // Boxed to keep the enum small (24B); see doc above.
#[derive(Default)]
enum Children {
    #[default]
    Empty,
    One(u64, SharedBlock),
    Many(Box<HashMap<u64, SharedBlock, FxBuildHasher>>),
}

impl Children {
    #[inline]
    fn is_empty(&self) -> bool {
        match self {
            Children::Empty => true,
            Children::One(..) => false,
            Children::Many(map) => map.is_empty(),
        }
    }

    #[inline]
    fn get_cloned(&self, key: u64) -> Option<SharedBlock> {
        match self {
            Children::Empty => None,
            Children::One(k, v) => {
                if *k == key {
                    Some(v.clone())
                } else {
                    None
                }
            }
            Children::Many(m) => m.get(&key).cloned(),
        }
    }

    /// Returns `(child, created)`; `create` runs only when the edge is new.
    fn get_or_create(&mut self, key: u64, create: impl FnOnce() -> SharedBlock) -> (SharedBlock, bool) {
        match self {
            Children::Empty => {
                let child = create();
                *self = Children::One(key, child.clone());
                (child, true)
            }
            Children::One(k, v) => {
                if *k == key {
                    return (v.clone(), false);
                }
                let mut map: HashMap<u64, SharedBlock, FxBuildHasher> =
                    HashMap::with_hasher(FxBuildHasher);
                map.insert(*k, v.clone());
                let child = create();
                map.insert(key, child.clone());
                *self = Children::Many(Box::new(map));
                (child, true)
            }
            Children::Many(map) => {
                if let Some(existing) = map.get(&key) {
                    return (existing.clone(), false);
                }
                let child = create();
                map.insert(key, child.clone());
                (child, true)
            }
        }
    }

    fn remove(&mut self, key: &u64) -> Option<SharedBlock> {
        match self {
            Children::Empty => None,
            Children::One(k, v) => {
                if k == key {
                    let old = v.clone();
                    *self = Children::Empty;
                    Some(old)
                } else {
                    None
                }
            }
            Children::Many(map) => {
                let removed = map.remove(key);
                if map.is_empty() {
                    *self = Children::Empty;
                } else if map.len() == 1 {
                    // Shrink back to the inline representation once fanout
                    // drops to one (keeps the memory win for nodes that
                    // briefly branched).
                    let (k, v) = {
                        let (&k, v) = map.iter().next().unwrap();
                        (k, v.clone())
                    };
                    *self = Children::One(k, v);
                }
                removed
            }
        }
    }

    /// Snapshot all edges as `(key, child)` pairs (sweep / debug walks).
    fn iter_collect(&self) -> Vec<(u64, SharedBlock)> {
        match self {
            Children::Empty => Vec::new(),
            Children::One(k, v) => vec![(*k, v.clone())],
            Children::Many(map) => map.iter().map(|(&k, v)| (k, v.clone())).collect(),
        }
    }

    /// Drain all children (iterative Drop).
    fn drain_all(&mut self) -> Vec<SharedBlock> {
        match std::mem::take(self) {
            Children::Empty => Vec::new(),
            Children::One(_, v) => vec![v],
            Children::Many(map) => map.into_values().collect(),
        }
    }
}

/// Worker claims inline the single-worker case (8B) and promote to a boxed
/// Vec only when a node is shared by multiple workers (deployment count,
/// single digits).
#[allow(clippy::box_collection)] // Boxed to keep the enum small (16B) on every node.
#[derive(Default)]
enum Workers {
    #[default]
    Empty,
    One(u32, StorageTier),
    Many(Box<Vec<(u32, StorageTier)>>),
}

impl Workers {
    #[inline]
    fn is_empty(&self) -> bool {
        matches!(self, Workers::Empty)
    }

    fn insert(&mut self, worker: u32, tier: StorageTier) {
        match self {
            Workers::Empty => *self = Workers::One(worker, tier),
            Workers::One(w, t) => {
                if *w == worker {
                    *t = tier;
                } else {
                    let old = (*w, *t);
                    *self = Workers::Many(Box::new(vec![old, (worker, tier)]));
                }
            }
            Workers::Many(v) => {
                if let Some(entry) = v.iter_mut().find(|(w, _)| *w == worker) {
                    entry.1 = tier;
                } else {
                    v.push((worker, tier));
                }
            }
        }
    }

    fn remove(&mut self, worker: u32) -> bool {
        match self {
            Workers::Empty => false,
            Workers::One(w, _) => {
                if *w == worker {
                    *self = Workers::Empty;
                    true
                } else {
                    false
                }
            }
            Workers::Many(v) => {
                let Some(pos) = v.iter().position(|(w, _)| *w == worker) else {
                    return false;
                };
                v.swap_remove(pos);
                if v.len() == 1 {
                    let (w, t) = v[0];
                    *self = Workers::One(w, t);
                }
                true
            }
        }
    }

    #[inline]
    fn iter(&self) -> WorkersIter<'_> {
        match self {
            Workers::Empty => WorkersIter::Empty,
            Workers::One(w, t) => WorkersIter::One(Some((*w, *t))),
            Workers::Many(v) => WorkersIter::Many(v.iter()),
        }
    }

    fn max_tier(&self) -> Option<StorageTier> {
        match self {
            Workers::Empty => None,
            Workers::One(_, t) => Some(*t),
            Workers::Many(v) => v
                .iter()
                .map(|&(_, t)| t)
                .max_by(|a, b| {
                    a.priority_score()
                        .partial_cmp(&b.priority_score())
                        .unwrap_or(std::cmp::Ordering::Equal)
                }),
        }
    }
}

enum WorkersIter<'a> {
    Empty,
    One(Option<(u32, StorageTier)>),
    Many(std::slice::Iter<'a, (u32, StorageTier)>),
}

impl Iterator for WorkersIter<'_> {
    type Item = (u32, StorageTier);

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            WorkersIter::Empty => None,
            WorkersIter::One(slot) => slot.take(),
            WorkersIter::Many(it) => it.next().copied(),
        }
    }
}

#[derive(Default)]
struct Block {
    children: Children,
    workers: Workers,
}

// ── TokenPrefixIndex ──────────────────────────────────────────────────────

pub struct TokenPrefixIndex {
    /// Per-model trie root (keyed by interned model id). Each root is an
    /// Arc<RwLock<Block>> — per-node locking, not per-model. find_matches on
    /// model A doesn't block StoreBatch on model A's sibling branches.
    tries: DashMap<u32, SharedBlock>,
    /// Per-block reverse lookup: interned key → SharedBlock. O(1) eviction —
    /// no BFS needed. Mirrors dynamo's WorkerLookup.
    block_lookup: DashMap<BlockKey, SharedBlock, FxBuildHasher>,
    /// LRU capacity management + TTL timestamp. Value = last-record time in
    /// ms since `epoch`. LRU order == timestamp order (both only refreshed
    /// under this lock), so TTL pruning is "pop from the LRU tail while
    /// expired" — no separate timer map/heap (which used to grow one stale
    /// entry per record until expiry).
    lru_queue: Mutex<LruCache<BlockKey, u64, FxBuildHasher>>,
    /// Interned model names ↔ ids.
    models: RwLock<NameRegistry>,
    /// Interned worker ids ↔ names.
    workers: RwLock<NameRegistry>,
    /// Origin for LRU/TTL timestamps (monotonic, u64 millis).
    epoch: std::time::Instant,
    /// O(1) mirror of block_lookup.len() — read on every routing selection,
    /// so iterating a 300k-entry DashMap per request is not acceptable.
    blocks: AtomicUsize,
    /// Live trie NODE count (roots + interior + leaves). Diagnostic: unlike
    /// `blocks` (claims, capped by max_blocks LRU), node count is NOT capped
    /// by configuration — shells reclaimed by sweep_stale decrement it. The
    /// gap `nodes - blocks` is the shell population, the memory signal hidden
    /// from Trie Fill.
    nodes: AtomicUsize,
    /// Stale-sweep throttle state (millis since construction).
    sweep_clock: std::time::Instant,
    last_sweep_ms: AtomicU64,
    /// Set by every shell-producing path (evict_claim / remove_worker).
    /// sweep_stale consumes it as an O(1) gate: with no eviction since the
    /// last completed sweep there is provably nothing to reclaim, so the
    /// full-tree BFS is skipped entirely (steady-state tries used to pay a
    /// whole-tree walk every tick).
    sweep_pending: AtomicBool,
    /// How many full-tree sweeps actually ran (gate passed). Diagnostic:
    /// with the gate this stays flat in steady state and only moves after
    /// eviction bursts.
    sweep_attempts: AtomicU64,
    block_size: usize,
}

/// Minimum spacing between stale sweeps. Sweeps only unlink leaf nodes, so
/// they are cheap; the throttle keeps a giant burst of evictions from
/// turning into a continuous full-tree walk.
const SWEEP_INTERVAL_MS: u64 = 60 * 1000;

/// Compute xxhash3-64 of a block's raw bytes (trie edge key).
#[inline]
fn hash_block_bytes(bytes: &[u8]) -> u64 {
    twox_hash::xxhash3_64::Hasher::oneshot(bytes)
}

/// Chain-dependent block key: hash(parent_effective ‖ content_hash). The SAME
/// block content at two trie positions (repeated chunks are common in long
/// contexts) must map to DIFFERENT block_lookup keys — otherwise the second
/// insert overwrites the first's lookup entry and the first node's claim
/// becomes unreachable by eviction, leaving an immortal shell (sweep's
/// workers-empty gate never passes). Mirrors vLLM's chain-scoped block hash.
#[inline]
fn chain_block_hash(parent_effective: u64, content_hash: u64) -> u64 {
    let mut buf = [0u8; 16];
    buf[..8].copy_from_slice(&parent_effective.to_le_bytes());
    buf[8..].copy_from_slice(&content_hash.to_le_bytes());
    hash_block_bytes(&buf)
}

impl TokenPrefixIndex {
    pub fn new(block_size: usize, max_blocks: usize) -> Self {
        let cap = NonZeroUsize::new(max_blocks).unwrap_or(NonZeroUsize::new(500_000).unwrap());
        Self {
            tries: DashMap::new(),
            block_lookup: DashMap::with_hasher(FxBuildHasher),
            lru_queue: Mutex::new(LruCache::with_hasher(cap, FxBuildHasher)),
            models: RwLock::new(NameRegistry::default()),
            workers: RwLock::new(NameRegistry::default()),
            epoch: std::time::Instant::now(),
            blocks: AtomicUsize::new(0),
            nodes: AtomicUsize::new(0),
            sweep_clock: std::time::Instant::now(),
            // u64::MAX = "never swept" sentinel: the FIRST sweep runs
            // immediately (the gate skips the interval check for the
            // sentinel); after that, throttled to SWEEP_INTERVAL_MS.
            // NOTE: the gate must compare against the sentinel explicitly —
            // `now_ms.saturating_sub(u64::MAX)` saturates to 0, which would
            // make every call return early (sweep never runs).
            last_sweep_ms: AtomicU64::new(u64::MAX),
            sweep_pending: AtomicBool::new(false),
            sweep_attempts: AtomicU64::new(0),
            block_size,
        }
    }

    #[inline]
    fn now_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }

    fn intern_model(&self, name: &str) -> u32 {
        if let Some(id) = self.models.read().id_of(name) {
            return id;
        }
        self.models.write().intern(name)
    }

    fn intern_worker(&self, name: &str) -> u32 {
        if let Some(id) = self.workers.read().id_of(name) {
            return id;
        }
        self.workers.write().intern(name)
    }

    /// Lookup-only resolution (never interns): tests use it to build a key
    /// by name; production eviction paths resolve ids once per event.
    #[cfg(test)]
    fn resolve_key(&self, model: &str, worker: &str, hash: u64) -> Option<BlockKey> {
        let model_id = self.models.read().id_of(model)?;
        let worker_id = self.workers.read().id_of(worker)?;
        Some(BlockKey {
            model: model_id,
            worker: worker_id,
            hash,
        })
    }

    // ── Eviction: O(1) via block_lookup, NON-CASCADING ─────────────────────
    //
    // Eviction never touches children. Removing the worker from a node may
    // leave an empty shell linked in the trie; `sweep_stale` reclaims shells
    // later, one leaf at a time (drop depth is always 1). This mirrors
    // dynamo's `apply_removed` ("does NOT cascade to descendants") — the old
    // `children.clear()` cascaded into a recursive Drop whose depth equals
    // the prefix-chain length (thousands of blocks for long contexts) and
    // overflowed the 2 MiB tokio worker stack.

    /// Remove one claim (block_lookup entry + worker on the node). The LRU /
    /// caller owns dropping the LRU entry itself.
    fn evict_claim(&self, key: BlockKey) {
        let node = match self.block_lookup.remove(&key) {
            Some((_, n)) => n,
            None => return, // already evicted or never recorded
        };
        // Claim removed → a shell may be left behind. Arm the sweep gate.
        self.sweep_pending.store(true, Ordering::Release);
        // Blocking write is safe here: node locks are only ever held briefly
        // and always parent-before-child, and this path holds no other lock
        // while acquiring the node, so no lock-order cycle is possible.
        {
            let mut guard = node.write();
            guard.workers.remove(key.worker);
        }
        self.blocks.fetch_sub(1, Ordering::Relaxed);
    }
}

// ── Iterative Drop — avoid recursive Arc drop stack overflow ──────────────

impl Drop for TokenPrefixIndex {
    fn drop(&mut self) {
        // STEP 1: release every secondary reference FIRST. block_lookup holds
        // an Arc to every interior node; while those exist, the try_unwrap
        // below always fails and the "iterative" drain is a no-op — the real
        // release then happens during field drops as a recursive chain
        // cascade (stack overflow on deep prefix chains). Clearing the lookup
        // drops each entry's Arc one at a time (the trie edge still holds a
        // reference, so no node actually drops here — depth stays 1).
        self.block_lookup.clear();
        self.lru_queue.lock().clear();
        // STEP 2: now the trie edges are the only owners, so try_unwrap
        // succeeds and the drain is genuinely iterative.
        let mut skipped = 0usize;
        for entry in self.tries.iter() {
            let root = entry.value().clone();
            let mut stack: Vec<SharedBlock> = {
                let mut guard = root.write();
                guard.children.drain_all()
            };
            while let Some(block) = stack.pop() {
                match Arc::try_unwrap(block) {
                    Ok(rwlock) => {
                        let mut inner = rwlock.into_inner();
                        stack.extend(inner.children.drain_all());
                    }
                    Err(_) => {
                        // Still externally referenced — cannot take ownership.
                        // This should be unreachable for a normal index teardown
                        // (block_lookup/LRU cleared above, no live readers), and
                        // it means the node's subtree may later drop recursively
                        // on the last holder's stack. Surface it as an error.
                        skipped += 1;
                    }
                }
            }
        }
        if skipped > 0 {
            tracing::error!(
                skipped,
                "TokenPrefixIndex::drop: nodes still externally referenced; iterative drain skipped them"
            );
        }
    }
}

// ── KvIndexBackend impl ───────────────────────────────────────────────────

impl KvIndexBackend for TokenPrefixIndex {
    fn apply_event(&self, event: &GatewayKvEvent) {
        match event {
            GatewayKvEvent::Store {
                model,
                worker_id,
                local_hash,
                block_bytes,
                parent_hash,
                storage_tier,
                block_size: _,
                ..
            } => {
                if block_bytes.is_empty() {
                    return;
                }
                let trie_key = hash_block_bytes(block_bytes);
                let effective_hash = if *local_hash == 0 {
                    trie_key
                } else {
                    *local_hash
                };
                let model_id = self.intern_model(model);
                let worker_id_num = self.intern_worker(worker_id);
                // Get root Arc — scope-limit the DashMap RefMut to avoid holding
                // the shard write lock during LRU eviction (which calls tries.get).
                let root_arc = {
                    let entry = self.tries.entry(model_id).or_insert_with(|| {
                        self.nodes.fetch_add(1, Ordering::Relaxed);
                        Arc::new(RwLock::new(Block::default()))
                    });
                    entry.clone()
                }; // RefMut dropped — shard lock released
                   // Find parent via block_lookup (O(1)) or fall back to root
                let parent = match parent_hash {
                    None => root_arc.clone(),
                    Some(ph) => {
                        let pkey = BlockKey {
                            model: model_id,
                            worker: worker_id_num,
                            hash: *ph,
                        };
                        self.block_lookup
                            .get(&pkey)
                            .map(|r| r.clone())
                            .unwrap_or_else(|| root_arc.clone())
                    }
                };
                let child = {
                    let mut guard = parent.write();
                    let (child, created) = guard.children.get_or_create(trie_key, || {
                        Arc::new(RwLock::new(Block::default()))
                    });
                    if created {
                        self.nodes.fetch_add(1, Ordering::Relaxed);
                    }
                    child
                };
                {
                    let mut cguard = child.write();
                    cguard.workers.insert(worker_id_num, *storage_tier);
                }
                let key = BlockKey {
                    model: model_id,
                    worker: worker_id_num,
                    hash: effective_hash,
                };
                // Register in block_lookup for O(1) eviction
                if self.block_lookup.insert(key, child.clone()).is_none() {
                    self.blocks.fetch_add(1, Ordering::Relaxed);
                }
                // LRU touch + timestamp. Timestamp is taken UNDER the lock so
                // LRU order and timestamp order stay monotonic.
                let mut lru_evicted_key: Option<BlockKey> = None;
                {
                    let mut lru = self.lru_queue.lock();
                    let now = self.now_ms();
                    match lru.get_mut(&key) {
                        Some(ts) => *ts = now,
                        None => {
                            if let Some((evicted, _)) = lru.push(key, now) {
                                lru_evicted_key = Some(evicted);
                            }
                        }
                    }
                }
                if let Some(evicted) = lru_evicted_key {
                    self.evict_claim(evicted);
                }
            }

            GatewayKvEvent::Remove { worker_id, .. } => {
                self.remove_worker(worker_id);
            }

            GatewayKvEvent::EvictBlocks {
                model,
                worker_id,
                block_hashes,
                ..
            } => {
                // Lookup-only resolution: unknown model/worker → nothing to do.
                let model_id = self.models.read().id_of(model);
                let worker_id_num = self.workers.read().id_of(worker_id);
                let (Some(model_id), Some(worker_id_num)) = (model_id, worker_id_num) else {
                    return;
                };
                let mut keys = Vec::with_capacity(block_hashes.len());
                for &hash in block_hashes {
                    if hash == 0 {
                        continue;
                    }
                    let key = BlockKey {
                        model: model_id,
                        worker: worker_id_num,
                        hash,
                    };
                    self.evict_claim(key);
                    keys.push(key);
                }
                let mut lru = self.lru_queue.lock();
                for key in keys {
                    lru.pop(&key);
                }
            }

            GatewayKvEvent::StoreBatch {
                model,
                worker_id,
                blocks,
            } => {
                self.apply_store_batch(model, worker_id, blocks.clone());
            }
        }
    }

    fn find_matches(
        &self,
        model: &str,
        prefix_bytes: &[u8],
        candidate_worker_ids: &[String],
    ) -> Vec<KvMatchResult> {
        if prefix_bytes.is_empty() || candidate_worker_ids.is_empty() || self.block_size == 0 {
            return Vec::new();
        }
        let n_full = prefix_bytes.len() / self.block_size;
        if n_full == 0 {
            return Vec::new();
        }
        let request_hashes: Vec<u64> = (0..n_full)
            .map(|i| {
                hash_block_bytes(&prefix_bytes[i * self.block_size..(i + 1) * self.block_size])
            })
            .collect();
        self.walk_matches(model, &request_hashes, candidate_worker_ids)
    }

    fn find_matches_prepared(
        &self,
        model: &str,
        prepared: &PreparedPrefix,
        candidate_worker_ids: &[String],
    ) -> Vec<KvMatchResult> {
        if candidate_worker_ids.is_empty() || prepared.is_empty() {
            return Vec::new();
        }
        // Defensive: hashes chunked with a different block size would walk a
        // different key sequence — report no match rather than a spurious
        // one. Unreachable in production (single KV_BLOCK_SIZE constant).
        if prepared.block_size != self.block_size {
            return Vec::new();
        }
        self.walk_matches(model, &prepared.content_hashes, candidate_worker_ids)
    }

    /// Remove a worker's claims by walking its block_lookup entries — no trie
    /// traversal, no children.clear() (aligned with dynamo's
    /// remove_worker_blocks). Empty shells left behind are reclaimed by
    /// `sweep_stale`.
    fn remove_worker(&self, worker_id: &str) {
        // Lookup-only: an unknown worker has no claims (and never interned).
        let Some(worker_id_num) = self.workers.read().id_of(worker_id) else {
            return;
        };
        // Collect the worker's lookup entries first (pin the nodes), then
        // remove each claim under the node's write lock. Only ever a single
        // node lock held at a time — no lock-order hazard. The counter tracks
        // actual lookup removals (the same node can be filed under two keys,
        // so nodes.len() would over-subtract).
        let (nodes, removed): (Vec<SharedBlock>, usize) = {
            let mut nodes = Vec::new();
            let mut to_remove = Vec::new();
            for entry in self.block_lookup.iter() {
                if entry.key().worker == worker_id_num {
                    nodes.push(entry.value().clone());
                    to_remove.push(*entry.key());
                }
            }
            let mut removed = 0usize;
            for key in to_remove {
                if self.block_lookup.remove(&key).is_some() {
                    removed += 1;
                }
            }
            (nodes, removed)
        };
        for node in nodes {
            let mut guard = node.write();
            guard.workers.remove(worker_id_num);
        }
        self.blocks.fetch_sub(removed, Ordering::Relaxed);
        if removed > 0 {
            // Claims removed → shells may remain under every touched node.
            // Arm the sweep gate (remove_worker doesn't go through
            // evict_claim, so it must set the flag itself).
            self.sweep_pending.store(true, Ordering::Release);
        }
        // Clean LRU for this worker
        {
            let mut lru = self.lru_queue.lock();
            let keys_to_remove: Vec<BlockKey> = lru
                .iter()
                .filter(|(k, _)| k.worker == worker_id_num)
                .map(|(k, _)| *k)
                .collect();
            for key in keys_to_remove {
                lru.pop(&key);
            }
        }
    }

    fn node_count(&self) -> usize {
        self.nodes.load(Ordering::Relaxed)
    }

    fn block_count(&self) -> usize {
        self.blocks.load(Ordering::Relaxed)
    }

    fn stats_snapshot(&self) -> KvIndexStatsSnapshot {
        let blocks = self.blocks.load(Ordering::Relaxed);
        let nodes = self.nodes.load(Ordering::Relaxed);
        let last_sweep_ms = self.last_sweep_ms.load(Ordering::Relaxed);
        // Per-model claim counts from block_lookup (key = model id, worker
        // id, hash); tries keys seed zero rows so models whose claims were all
        // evicted still show up. Debug-only path — O(claims) iteration is
        // fine here but not on the routing hot path.
        let registry = self.models.read();
        let mut per_model: HashMap<u32, usize> =
            self.tries.iter().map(|e| (*e.key(), 0)).collect();
        for e in self.block_lookup.iter() {
            *per_model.entry(e.key().model).or_insert(0) += 1;
        }
        let mut models: Vec<KvModelIndexStats> = per_model
            .into_iter()
            .filter_map(|(id, blocks)| {
                registry.name_of(id).map(|name| KvModelIndexStats {
                    model: name.to_owned(),
                    blocks,
                })
            })
            .collect();
        drop(registry);
        models.sort_by(|a, b| b.blocks.cmp(&a.blocks).then(a.model.cmp(&b.model)));
        let sweep_ever_ran = last_sweep_ms != u64::MAX;
        KvIndexStatsSnapshot {
            block_size: self.block_size,
            blocks,
            max_blocks: self.block_capacity(),
            nodes,
            shells: nodes.saturating_sub(blocks),
            ttl_pending: self.lru_queue.lock().len(),
            models,
            sweep_attempts: self.sweep_attempts.load(Ordering::Relaxed),
            sweep_pending: self.sweep_pending.load(Ordering::Relaxed),
            sweep_ever_ran,
            sweep_since_last_ms: if sweep_ever_ran {
                (self.sweep_clock.elapsed().as_millis() as u64).saturating_sub(last_sweep_ms)
            } else {
                0
            },
        }
    }

    fn prefix_block_count(&self, prefix_bytes: &[u8]) -> u64 {
        if prefix_bytes.is_empty() || self.block_size == 0 {
            return 0;
        }
        (prefix_bytes.len() / self.block_size) as u64
    }

    fn record_request_prefix(
        &self,
        model: &str,
        worker_id: &str,
        prefix_bytes: &[u8],
        storage_tier: StorageTier,
    ) {
        let prepared = self.prepare_prefix(prefix_bytes);
        self.record_prepared(model, worker_id, &prepared, storage_tier);
    }

    /// Chunk + double-hash a prefix ONCE (see PreparedPrefix). The raw bytes
    /// are dropped by the caller right after this — only the 16B/block hash
    /// card travels on. Iterative: one flat loop over full blocks.
    fn prepare_prefix(&self, prefix_bytes: &[u8]) -> PreparedPrefix {
        if self.block_size == 0 {
            return PreparedPrefix {
                total_bytes: prefix_bytes.len(),
                ..PreparedPrefix::default()
            };
        }
        let n_full = prefix_bytes.len() / self.block_size;
        let mut content_hashes = Vec::with_capacity(n_full);
        let mut chain_hashes = Vec::with_capacity(n_full);
        // Chain-scoped effective hash: eff(0) = content_hash(0),
        // eff(i) = chain_block_hash(eff(i-1), content_hash(i)). Identical
        // content at different positions gets different lookup keys, so
        // block_lookup stays 1:1 with trie nodes and eviction (TTL/LRU) is
        // exact. The trie edge key stays the CONTENT hash (position-blind,
        // shapes the tree); the lookup/LRU key is the position-scoped eff.
        let mut parent_eff: Option<u64> = None;
        for i in 0..n_full {
            let chunk = &prefix_bytes[i * self.block_size..(i + 1) * self.block_size];
            let content = hash_block_bytes(chunk);
            let eff = match parent_eff {
                None => content,
                Some(p) => chain_block_hash(p, content),
            };
            content_hashes.push(content);
            chain_hashes.push(eff);
            parent_eff = Some(eff);
        }
        PreparedPrefix {
            content_hashes,
            chain_hashes,
            total_bytes: prefix_bytes.len(),
            block_size: self.block_size,
        }
    }

    /// Record from a prepared hash card — no byte copy, no second hash pass
    /// (the orchestrator hashed once at route time; this just zips the two
    /// key families into apply_prepared's tuple shape).
    fn record_prepared(
        &self,
        model: &str,
        worker_id: &str,
        prepared: &PreparedPrefix,
        storage_tier: StorageTier,
    ) {
        if self.block_size == 0 || prepared.is_empty() {
            return;
        }
        // Defensive: a card chunked with a different block size would insert
        // a different key sequence — skip (best-effort record semantics).
        // Unreachable in production (single KV_BLOCK_SIZE constant).
        if prepared.block_size != self.block_size {
            return;
        }
        let tuples: Vec<(u64, u64, StorageTier)> = prepared
            .content_hashes
            .iter()
            .zip(&prepared.chain_hashes)
            .map(|(&content, &chain)| (content, chain, storage_tier))
            .collect();
        self.apply_prepared(model, worker_id, tuples);
    }

    fn prune_expired(&self, ttl: std::time::Duration) {
        let ttl_ms: u64 = u64::try_from(ttl.as_millis()).unwrap_or(u64::MAX);
        let mut expired: Vec<BlockKey> = Vec::new();
        {
            let mut lru = self.lru_queue.lock();
            let now = self.now_ms();
            // LRU tail = oldest last-record timestamp. Timestamps are taken
            // under this same lock, so order and time are monotonic together:
            // pop from the tail until the first non-expired entry.
            while let Some((key, ts)) = lru.peek_lru() {
                let key = *key;
                let ts = *ts;
                if now.saturating_sub(ts) < ttl_ms {
                    break;
                }
                lru.pop_lru();
                expired.push(key);
            }
        }
        for key in expired {
            self.evict_claim(key);
        }
    }

    /// Reclaim stale shells left by non-cascading eviction: nodes with no
    /// workers and no children, unlinked from their parent one at a time so
    /// a node's Drop never cascades (port of dynamo kv-router's
    /// sweep_stale_children; simplified to Arc pinning instead of Weaks).
    ///
    /// Concurrency: parent write lock → child try_write, always
    /// ancestor-before-descendant (same order as apply/find). The
    /// strong_count == 2 gate (parent edge + our pinned ref) skips any node a
    /// concurrent find_matches is traversing; skipped edges are retried on a
    /// later sweep. No global lock (DashMap/Mutex) is held while a node lock
    /// is held.
    fn sweep_stale(&self) {
        // O(1) gate: shells can ONLY be created by eviction or TTL prune
        // (both funnel through evict_claim) or by remove_worker — every
        // such path sets sweep_pending. If no such event happened since the
        // last completed sweep, there is provably nothing to reclaim: skip
        // the full-tree BFS entirely instead of walking a steady-state trie
        // (dynamo arms its cleanup the same way — from removal paths only).
        // Load-only check FIRST: consuming the flag before the throttle below
        // would lose it on an early throttle return (shells would then wait
        // for the NEXT eviction to be seen). The flag is consumed only after
        // this thread wins the throttle — a new eviction arriving after that
        // swap re-arms it for the next tick, so nothing is lost.
        if !self.sweep_pending.load(Ordering::Acquire) {
            return;
        }
        // Throttle: at most one sweep per SWEEP_INTERVAL_MS.
        let now_ms = self.sweep_clock.elapsed().as_millis() as u64;
        let last = self.last_sweep_ms.load(Ordering::Relaxed);
        // `last == u64::MAX` is the "never swept" sentinel — run immediately.
        // For any real timestamp, throttle to one sweep per SWEEP_INTERVAL_MS.
        if last != u64::MAX && now_ms.saturating_sub(last) < SWEEP_INTERVAL_MS {
            return;
        }
        if self
            .last_sweep_ms
            .compare_exchange(last, now_ms, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            return; // another thread is sweeping
        }
        // This thread owns the sweep slot — NOW consume the gate. Evictions
        // arriving after this swap re-arm the flag for the next tick.
        self.sweep_pending.store(false, Ordering::Release);
        self.sweep_attempts.fetch_add(1, Ordering::Relaxed);

        // Collect model roots FIRST and release the DashMap shard read lock
        // before walking: holding `tries.iter()`'s Ref across the BFS/sort/
        // lock phases below would block `tries.entry()` (model-root creation
        // on the record path) on the same shard for the whole sweep.
        let roots: Vec<SharedBlock> = self.tries.iter().map(|e| e.value().clone()).collect();
        for root in roots {
            // Phase 1: BFS under read locks, pinning (parent, key, child)
            // edges with depth. Pinning Arcs is intentional: it makes the
            // strong_count gate below exact.
            let mut edges: Vec<(SharedBlock, u64, SharedBlock, u64)> = Vec::new();
            let mut queue: Vec<(SharedBlock, u64)> = vec![(root, 0)];
            while let Some((node, depth)) = queue.pop() {
                let children: Vec<(u64, SharedBlock)> = {
                    let guard = node.read();
                    guard.children.iter_collect()
                };
                for (k, child) in children {
                    queue.push((child.clone(), depth + 1));
                    edges.push((node.clone(), k, child, depth + 1));
                }
            }
            // Phase 2: deepest-first, so a chain of shells unwinds bottom-up
            // within a single sweep.
            edges.sort_by_key(|e| std::cmp::Reverse(e.3));
            for (parent, key, child, _) in edges {
                let mut pguard = parent.write();
                let still_child = pguard
                    .children
                    .get_cloned(key)
                    .is_some_and(|c| Arc::ptr_eq(&c, &child));
                if !still_child {
                    continue; // edge already gone / replaced
                }
                let Some(cguard) = child.try_write() else {
                    continue; // contended — retry next sweep
                };
                if !cguard.workers.is_empty() || !cguard.children.is_empty() {
                    continue;
                }
                if Arc::strong_count(&child) != 2 {
                    continue; // parent edge + our pinned ref only — else in use
                }
                pguard.children.remove(&key);
                self.nodes.fetch_sub(1, Ordering::Relaxed);
                drop(cguard);
                drop(pguard);
                // `child` (our pinned ref) drops at the end of this
                // iteration: it is a leaf, so its Drop releases exactly one
                // node — no cascade.
            }
        }
    }

    fn model_names(&self) -> HashSet<String> {
        let registry = self.models.read();
        self.tries
            .iter()
            .filter_map(|e| registry.name_of(*e.key()).map(str::to_owned))
            .collect()
    }

    fn debug_dump(&self) -> Vec<(String, u64, Vec<String>, StorageTier, u64)> {
        let mut result = Vec::new();
        // Collect roots first so the DashMap shard read lock is NOT held
        // during the tree walk (same pattern as sweep_stale).
        let roots: Vec<(u32, SharedBlock)> = self
            .tries
            .iter()
            .map(|e| (*e.key(), e.value().clone()))
            .collect();
        let model_names: Vec<String> = self.models.read().by_id.clone();
        let worker_names: Vec<String> = self.workers.read().by_id.clone();
        for (model_id, root) in roots {
            let Some(model_name) = model_names.get(model_id as usize) else {
                continue;
            };
            // Iterative DFS with per-node read locks. EVERY node is popped and
            // reported uniformly (root excluded — it carries no trie edge).
            // The previous shape only reported the direct children of stack
            // nodes and pushed grandchildren at depth+2, silently skipping
            // every even-depth level.
            let mut stack: Vec<(SharedBlock, u64, Option<u64>)> = vec![(root, 0, None)];
            while let Some((node, depth, trie_key)) = stack.pop() {
                let (workers_list, tier, children): (
                    Vec<String>,
                    StorageTier,
                    Vec<(u64, SharedBlock)>,
                ) = {
                    let guard = node.read();
                    let workers: Vec<String> = guard
                        .workers
                        .iter()
                        .filter_map(|(wid, _)| worker_names.get(wid as usize).cloned())
                        .collect();
                    let tier = guard.workers.max_tier().unwrap_or(StorageTier::Gpu);
                    let cs: Vec<(u64, SharedBlock)> = guard.children.iter_collect();
                    (workers, tier, cs)
                };
                if let Some(tk) = trie_key {
                    if !workers_list.is_empty() {
                        result.push((model_name.clone(), tk, workers_list, tier, depth));
                    }
                }
                for (child_key, child) in children {
                    stack.push((child, depth + 1, Some(child_key)));
                }
            }
        }
        result
    }

    fn block_capacity(&self) -> usize {
        self.lru_queue.lock().cap().get()
    }

    fn set_block_capacity(&self, max_blocks: usize) {
        // Mirror `new`'s fallback for 0 (callers validate > 0, this is
        // defense in depth).
        let cap = NonZeroUsize::new(max_blocks).unwrap_or(NonZeroUsize::new(500_000).unwrap());
        // Pop the excess LRU entries ourselves BEFORE resizing: `resize`
        // silently drops overflow entries without letting us run the trie
        // cleanup, which would leave claims the LRU no longer backs.
        // Lock discipline mirrors the insert path: collect under the lock,
        // drop it, then evict.
        let mut evicted: Vec<BlockKey> = Vec::new();
        {
            let mut lru = self.lru_queue.lock();
            while lru.len() > cap.get() {
                match lru.pop_lru() {
                    Some((key, _)) => evicted.push(key),
                    None => break,
                }
            }
            lru.resize(cap);
        }
        for key in evicted {
            self.evict_claim(key);
        }
    }
}

// ── apply_store_batch (private, hand-over-hand write) ─────────────────────

impl TokenPrefixIndex {
    /// Shared iterative walk core for both find entry points (byte-hashed
    /// and pre-prepared). Hand-over-hand per-node read locks; the loop is
    /// FLAT — work per call is bounded by the request's block count, and no
    /// path here recurses.
    fn walk_matches(
        &self,
        model: &str,
        request_hashes: &[u64],
        candidate_worker_ids: &[String],
    ) -> Vec<KvMatchResult> {
        // Lookup-only resolution: unknown model/workers can never match.
        let model_id = match self.models.read().id_of(model) {
            Some(id) => id,
            None => return Vec::new(),
        };
        let mut matched_workers: Vec<u32> = {
            let registry = self.workers.read();
            candidate_worker_ids
                .iter()
                .filter_map(|id| registry.id_of(id))
                .collect()
        };
        matched_workers.sort_unstable();
        matched_workers.dedup();
        if matched_workers.is_empty() {
            return Vec::new();
        }

        let root = match self.tries.get(&model_id) {
            Some(r) => r.clone(),
            None => return Vec::new(),
        };

        let mut current = root;
        let mut worker_depth: Vec<(u32, u64)> = Vec::new();

        for (depth, &hash_key) in request_hashes.iter().enumerate() {
            // Hand-over-hand read: lock current → clone child Arc → release
            let next = {
                let guard = current.read();
                guard.children.get_cloned(hash_key)
            };
            let Some(child) = next else { break };

            let mut still_matched: Vec<u32> = Vec::new();
            {
                let child_guard = child.read();
                for (wid, _tier) in child_guard.workers.iter() {
                    if matched_workers.binary_search(&wid).is_ok() {
                        still_matched.push(wid);
                        match worker_depth.iter_mut().find(|(w, _)| *w == wid) {
                            Some((_, d)) => *d = (depth + 1) as u64,
                            None => worker_depth.push((wid, (depth + 1) as u64)),
                        }
                    }
                }
            }
            if still_matched.is_empty() {
                break;
            }
            still_matched.sort_unstable();
            matched_workers = still_matched;
            current = child;
        }

        let total_blocks = request_hashes.len() as f64;
        let mut results: Vec<KvMatchResult> = Vec::new();
        if !worker_depth.is_empty() {
            let registry = self.workers.read();
            for &(wid, depth) in &worker_depth {
                if depth == 0 {
                    continue;
                }
                let Some(worker_id) = registry.name_of(wid) else {
                    continue;
                };
                let hit_ratio = depth as f64 / total_blocks;
                results.push(KvMatchResult {
                    worker_id: worker_id.to_owned(),
                    match_depth: depth,
                    total_blocks: total_blocks as u64,
                    hit_ratio,
                    load_score: 0.0,
                    // Pure affinity signal: the policy scores on hit_ratio alone
                    // (load balancing is handled outside the index).
                    combined_score: hit_ratio,
                });
            }
        }
        results.sort_by(|a, b| {
            b.combined_score
                .partial_cmp(&a.combined_score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        results
    }

    fn apply_store_batch(
        &self,
        model: &str,
        worker_id: &str,
        blocks: Vec<boom_core::kv_event::BatchBlock>,
    ) {
        if blocks.is_empty() {
            return;
        }
        // Event path: ZMQ StoreBatch carries raw block bytes (no precomputed
        // hashes), so hash each block ONCE here and delegate. Blocks with
        // local_hash == 0 fall back to the content hash as the lookup key.
        let prepared: Vec<(u64, u64, StorageTier)> = blocks
            .iter()
            .map(|b| {
                let trie_key = hash_block_bytes(&b.block_bytes);
                let effective_hash = if b.local_hash == 0 {
                    trie_key
                } else {
                    b.local_hash
                };
                (trie_key, effective_hash, b.storage_tier)
            })
            .collect();
        self.apply_prepared(model, worker_id, prepared);
    }

    /// Shared insert core for both entry paths. `prepared` carries
    /// `(trie_edge_key, effective/lookup hash, tier)` per block — the record
    /// path computes both hashes inline (single pass, zero copies); the event
    /// path re-derives them from raw block bytes in apply_store_batch.
    ///
    /// Trie walk FIRST: insert ALL blocks into the trie structure.
    fn apply_prepared(&self, model: &str, worker_id: &str, prepared: Vec<(u64, u64, StorageTier)>) {
        if prepared.is_empty() {
            return;
        }
        // Names are resolved once per call (not per block); keys below are
        // 16-byte Copy BlockKeys — zero allocations.
        let model_id = self.intern_model(model);
        let worker_id_num = self.intern_worker(worker_id);
        // Trie walk FIRST: insert ALL blocks into the trie structure.
        // Then LRU push + eviction — so evict_claim can find the nodes in
        // the trie (they exist by this point). If eviction ran before the
        // trie walk, the nodes wouldn't exist yet and eviction would
        // silently no-op (trie grows unbounded).
        //
        // CRITICAL: scope-limit the DashMap entry RefMut — clone the Arc
        // out and drop the guard BEFORE the trie walk. Otherwise the shard
        // write lock is held for the entire walk + LRU eviction, blocking
        // find_matches (tries.get → shard read lock) on the same model →
        // gateway freeze.
        let root_arc = {
            let entry = self.tries.entry(model_id).or_insert_with(|| {
                self.nodes.fetch_add(1, Ordering::Relaxed);
                Arc::new(RwLock::new(Block::default()))
            });
            entry.clone()
        }; // RefMut dropped — shard write lock released
        let mut current = root_arc;

        for &(trie_key, effective_hash, storage_tier) in &prepared {
            // Phase A: lock current, find-or-create child, clone Arc
            let child = {
                let mut guard = current.write();
                let (child, created) = guard.children.get_or_create(trie_key, || {
                    Arc::new(RwLock::new(Block::default()))
                });
                if created {
                    self.nodes.fetch_add(1, Ordering::Relaxed);
                }
                child
            }; // current write released

            // Phase B: lock child, insert worker claim + block_lookup
            {
                let mut child_guard = child.write();
                child_guard.workers.insert(worker_id_num, storage_tier);
            } // child write released

            // Phase C: register in block_lookup for O(1) eviction
            let key = BlockKey {
                model: model_id,
                worker: worker_id_num,
                hash: effective_hash,
            };
            if self.block_lookup.insert(key, child.clone()).is_none() {
                self.blocks.fetch_add(1, Ordering::Relaxed);
            }

            current = child;
        }

        // LRU touch + timestamp — AFTER trie walk so evict_claim can find
        // nodes in the trie when processing evictions.
        let mut lru_evicted: Vec<BlockKey> = Vec::new();
        {
            let mut lru = self.lru_queue.lock();
            // Timestamp taken UNDER the lock: LRU order == timestamp order.
            let now = self.now_ms();
            for &(_trie_key, effective_hash, _) in &prepared {
                let key = BlockKey {
                    model: model_id,
                    worker: worker_id_num,
                    hash: effective_hash,
                };
                match lru.get_mut(&key) {
                    Some(ts) => *ts = now,
                    None => {
                        if let Some((evicted, _)) = lru.push(key, now) {
                            lru_evicted.push(evicted);
                        }
                    }
                }
            }
        }
        // Process LRU evictions (trie nodes exist now → evict_claim works)
        for key in lru_evicted {
            self.evict_claim(key);
        }
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn store_event(
        model: &str,
        worker: &str,
        _hash: u64,
        parent_hash: Option<u64>,
        bytes: Vec<u8>,
    ) -> GatewayKvEvent {
        // local_hash=0 → effective_hash = trie_key = hash_block_bytes(bytes)
        // This makes parent_hash refer to the parent's trie_key consistently.
        GatewayKvEvent::Store {
            model: model.to_string(),
            worker_id: worker.to_string(),
            sequence_hash: String::new(),
            prefix_hash: String::new(),
            local_hash: 0,
            parent_hash,
            block_index: 0,
            block_bytes: bytes,
            block_size: 4,
            storage_tier: StorageTier::Gpu,
        }
    }

    #[test]
    fn test_single_root_block_match() {
        let idx = TokenPrefixIndex::new(4, 500_000);
        idx.apply_event(&store_event("m", "w0", 0, None, vec![1, 2, 3, 4]));
        let matches = idx.find_matches("m", &[1, 2, 3, 4], &["w0".to_string()]);
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].match_depth, 1);
        assert!((matches[0].hit_ratio - 1.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_chained_blocks_with_parent() {
        let idx = TokenPrefixIndex::new(4, 500_000);
        let b1 = vec![1, 2, 3, 4];
        let b2 = vec![5, 6, 7, 8];
        let b3 = vec![9, 10, 11, 12];
        let h1 = hash_block_bytes(&b1);
        let h2 = hash_block_bytes(&b2);
        idx.apply_event(&store_event("m", "w0", 0, None, b1.clone()));
        idx.apply_event(&store_event("m", "w0", 0, Some(h1), b2.clone()));
        idx.apply_event(&store_event("m", "w0", 0, Some(h2), b3.clone()));
        let matches = idx.find_matches(
            "m",
            &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12],
            &["w0".to_string()],
        );
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].match_depth, 3);
    }

    #[test]
    fn test_multi_worker_prefix_reuse() {
        let idx = TokenPrefixIndex::new(4, 500_000);
        idx.apply_event(&store_event("m", "w0", 0, None, vec![1, 2, 3, 4]));
        idx.apply_event(&store_event("m", "w1", 0, None, vec![1, 2, 3, 4]));
        let m0 = idx.find_matches("m", &[1, 2, 3, 4], &["w0".to_string()]);
        let m1 = idx.find_matches("m", &[1, 2, 3, 4], &["w1".to_string()]);
        assert_eq!(m0.len(), 1);
        assert_eq!(m0[0].worker_id, "w0");
        assert_eq!(m1.len(), 1);
        assert_eq!(m1[0].worker_id, "w1");
    }

    #[test]
    fn test_evict_single_block() {
        let idx = TokenPrefixIndex::new(4, 500_000);
        // Use record_request_prefix for chain (reliable chain building)
        idx.record_request_prefix(
            "m",
            "w0",
            &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12],
            StorageTier::Gpu,
        );
        // Lookup key of block 2 is chain-scoped: chain(eff₁, content₂).
        let h2 = chain_block_hash(
            hash_block_bytes(&[1, 2, 3, 4]),
            hash_block_bytes(&[5, 6, 7, 8]),
        );
        idx.apply_event(&GatewayKvEvent::EvictBlocks {
            model: "m".to_string(),
            worker_id: "w0".to_string(),
            block_hashes: vec![h2],
            storage_tier: None,
        });
        let matches = idx.find_matches(
            "m",
            &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12],
            &["w0".to_string()],
        );
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].match_depth, 1);
    }

    #[test]
    fn test_remove_worker() {
        let idx = TokenPrefixIndex::new(4, 500_000);
        idx.apply_event(&store_event("m", "w0", 0, None, vec![1, 2, 3, 4]));
        idx.apply_event(&store_event("m2", "w0", 0, None, vec![10, 20, 30, 40]));
        idx.apply_event(&GatewayKvEvent::Remove {
            worker_id: "w0".to_string(),
            sequence_hash: String::new(),
            storage_tier: None,
        });
        assert_eq!(idx.block_count(), 0);
        assert!(idx
            .find_matches("m", &[1, 2, 3, 4], &["w0".to_string()])
            .is_empty());
        assert!(idx
            .find_matches("m2", &[10, 20, 30, 40], &["w0".to_string()])
            .is_empty());
    }

    #[test]
    fn test_record_request_prefix_self_learning() {
        let idx = TokenPrefixIndex::new(4, 500_000);
        let prefix: &[u8] = &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
        idx.record_request_prefix("m", "w0", prefix, StorageTier::Gpu);
        let matches = idx.find_matches("m", prefix, &["w0".to_string()]);
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].worker_id, "w0");
        assert_eq!(matches[0].match_depth, 3);
        assert!((matches[0].hit_ratio - 1.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_prune_expired_removes_old_blocks() {
        let idx = TokenPrefixIndex::new(4, 500_000);
        idx.record_request_prefix("m", "w0", &[1, 2, 3, 4], StorageTier::Gpu);
        assert!(idx.block_count() > 0);
        idx.prune_expired(std::time::Duration::ZERO);
        assert_eq!(idx.block_count(), 0);
    }

    #[test]
    fn test_lru_capacity_limits_trie() {
        // max_blocks=4: inserting 8 blocks should evict the oldest 4
        let idx = TokenPrefixIndex::new(4, 4);
        for i in 0..8u64 {
            let chunk: Vec<u8> = vec![i as u8, i as u8, i as u8, i as u8];
            idx.apply_event(&store_event("m", "w0", 0, None, chunk));
        }
        // Only the last 4 blocks should survive (LRU capacity)
        assert!(idx.block_count() <= 4);
    }

    #[test]
    fn test_ttl_timestamps_live_in_lru_and_prune_whole_index() {
        let idx = TokenPrefixIndex::new(4, 100);
        // Repeated records must not grow any auxiliary timer structure: the
        // only TTL bookkeeping is the timestamp inside each LRU entry.
        for _ in 0..3 {
            idx.record_request_prefix("m", "w0", &[1, 2, 3, 4, 5, 6, 7, 8], StorageTier::Gpu);
            idx.record_request_prefix("m", "w0", &[9, 10, 11, 12], StorageTier::Gpu);
        }
        assert_eq!(idx.block_count(), 3);
        assert_eq!(idx.lru_queue.lock().len(), 3);
        assert_eq!(idx.stats_snapshot().ttl_pending, 3);
        // TTL=0 → everything expired (tail pop loop drains the LRU).
        idx.prune_expired(std::time::Duration::ZERO);
        assert_eq!(idx.block_count(), 0);
        assert_eq!(idx.lru_queue.lock().len(), 0);
        idx.sweep_stale();
        assert_eq!(idx.node_count(), 1);
    }

    #[test]
    fn test_lru_capacity_binds_independently_of_ttl() {
        // max_blocks=3: 10 distinct single blocks must cycle the LRU out.
        let idx = TokenPrefixIndex::new(4, 3);
        for i in 0..10u64 {
            let chunk: Vec<u8> = vec![i as u8, (i + 1) as u8, (i + 2) as u8, (i + 3) as u8];
            idx.apply_event(&store_event("m", "w0", 0, None, chunk));
        }
        assert_eq!(idx.block_count(), 3, "LRU capacity must bind");
        assert_eq!(idx.lru_queue.lock().len(), 3);
        // Shells left by LRU eviction are reclaimed as usual: first
        // sweep_stale runs immediately (never-swept sentinel).
        idx.sweep_stale();
        // 3 surviving blocks + 1 model root.
        assert_eq!(idx.node_count(), 4);
    }

    /// Core invariant: recording an EXISTING key goes through `get_mut`,
    /// which both promotes it to MRU and refreshes its timestamp. A→B→A must
    /// leave A at the head (MRU) with a refreshed timestamp and B at the tail
    /// (LRU), so B is the first to expire — not A.
    #[test]
    fn test_lru_refresh_promotes_existing_key_and_updates_timestamp() {
        let idx = TokenPrefixIndex::new(4, 100);
        let a_bytes = [1u8, 2, 3, 4];
        let b_bytes = [5u8, 6, 7, 8];
        idx.record_request_prefix("m", "w0", &a_bytes, StorageTier::Gpu);
        idx.record_request_prefix("m", "w0", &b_bytes, StorageTier::Gpu);
        let key_a = idx
            .resolve_key("m", "w0", hash_block_bytes(&a_bytes))
            .unwrap();
        let key_b = idx
            .resolve_key("m", "w0", hash_block_bytes(&b_bytes))
            .unwrap();

        // Age both timestamps with a sentinel without changing LRU order.
        const SENTINEL: u64 = 0xdead_beef_dead_beef;
        {
            let mut lru = idx.lru_queue.lock();
            for (k, ts) in lru.iter_mut() {
                if *k == key_a || *k == key_b {
                    *ts = SENTINEL;
                }
            }
        }

        // Re-record A: existing key → get_mut refresh path (not push).
        idx.record_request_prefix("m", "w0", &a_bytes, StorageTier::Gpu);

        let lru = idx.lru_queue.lock();
        let entries: Vec<(BlockKey, u64)> = lru.iter().map(|(k, v)| (*k, *v)).collect();
        assert_eq!(entries.len(), 2, "refresh must not add a duplicate entry");
        assert_eq!(entries[0].0, key_a, "A must be promoted to MRU");
        assert_eq!(entries[1].0, key_b, "B must fall to LRU tail");
        let ts_a = entries.iter().find(|(k, _)| *k == key_a).unwrap().1;
        let ts_b = entries.iter().find(|(k, _)| *k == key_b).unwrap().1;
        assert_ne!(ts_a, SENTINEL, "A timestamp must be refreshed");
        assert_eq!(ts_b, SENTINEL, "B timestamp must be untouched");
        assert_ne!(ts_b, ts_a, "timestamps must be independently tracked");
    }

    #[test]
    fn test_ttl_prune_evicts_expired_tail_keeps_fresh() {
        // Deterministic clock control (no sleep-race): stamp A as old (0) and
        // B as far-future, then verify tail pruning drops only A.
        let idx = TokenPrefixIndex::new(4, 100);
        let a_bytes = [1u8, 2, 3, 4];
        let b_bytes = [5u8, 6, 7, 8];
        idx.record_request_prefix("m", "w0", &a_bytes, StorageTier::Gpu);
        idx.record_request_prefix("m", "w0", &b_bytes, StorageTier::Gpu);
        let key_a = idx
            .resolve_key("m", "w0", hash_block_bytes(&a_bytes))
            .unwrap();
        let key_b = idx
            .resolve_key("m", "w0", hash_block_bytes(&b_bytes))
            .unwrap();
        {
            let mut lru = idx.lru_queue.lock();
            for (k, ts) in lru.iter_mut() {
                if *k == key_a {
                    *ts = 0;
                } else if *k == key_b {
                    *ts = u64::MAX;
                }
            }
        }
        // Guarantee now_ms >= 1 so ttl=1ms expires the ts=0 entry; the
        // u64::MAX entry saturates to age 0 and can never expire.
        std::thread::sleep(std::time::Duration::from_millis(5));
        idx.prune_expired(std::time::Duration::from_millis(1));
        assert_eq!(idx.block_count(), 1, "only the expired LRU-tail block goes");
        assert!(idx
            .find_matches("m", &a_bytes, &["w0".to_string()])
            .is_empty());
        assert_eq!(
            idx.find_matches("m", &b_bytes, &["w0".to_string()])[0].match_depth,
            1
        );
        // Recording A again refreshes its timestamp and moves it to MRU.
        idx.record_request_prefix("m", "w0", &a_bytes, StorageTier::Gpu);
        assert_eq!(idx.block_count(), 2, "re-recorded block must survive");
        {
            let lru = idx.lru_queue.lock();
            let first = lru.iter().next().map(|(k, _)| *k);
            assert_eq!(first, Some(key_a), "re-recorded A becomes MRU");
        }
        idx.prune_expired(std::time::Duration::from_millis(1));
        assert_eq!(idx.block_count(), 2, "A refreshed, B never expires");
        // Whole-index prune (ttl=0) clears everything including the future
        // timestamp (now - ts saturates to 0, which is not < 0).
        idx.prune_expired(std::time::Duration::ZERO);
        assert_eq!(idx.block_count(), 0);
        assert_eq!(idx.lru_queue.lock().len(), 0);
    }

    #[test]
    fn test_concurrent_record_and_prune_consistent() {
        // Smoke: recorders hammer both record paths while a pruner cycles
        // tail expiry. Completion = no deadlock; final wholesale prune must
        // leave claims, LRU and lookups all empty (no leaked timestamp entry).
        let idx = std::sync::Arc::new(TokenPrefixIndex::new(4, 1000));
        let mut handles = Vec::new();
        for t in 0..4u64 {
            let idx = idx.clone();
            handles.push(std::thread::spawn(move || {
                for i in 0..200u64 {
                    // Distinct single blocks via the event path ...
                    let chunk: Vec<u8> = vec![t as u8, i as u8, (i >> 8) as u8, (t + i) as u8];
                    idx.apply_event(&store_event("m", &format!("w{t}"), 0, None, chunk));
                    // ... and the prepared/record path with a shared prefix.
                    idx.record_request_prefix(
                        "m",
                        &format!("w{t}"),
                        &[1, 2, 3, 4, t as u8, i as u8, 0, 0],
                        StorageTier::Gpu,
                    );
                }
            }));
        }
        let prune_idx = idx.clone();
        handles.push(std::thread::spawn(move || {
            for _ in 0..100 {
                prune_idx.prune_expired(std::time::Duration::from_millis(1));
                std::thread::sleep(std::time::Duration::from_micros(50));
            }
        }));
        for h in handles {
            h.join().unwrap();
        }
        idx.prune_expired(std::time::Duration::ZERO);
        assert_eq!(idx.block_count(), 0);
        assert_eq!(idx.lru_queue.lock().len(), 0);
        idx.sweep_stale();
        assert_eq!(idx.node_count(), 1, "blocks={} dump={:?}", idx.block_count(), idx.debug_dump());
    }

    #[test]
    fn test_set_block_capacity_grow_keeps_entries() {
        let idx = TokenPrefixIndex::new(4, 4);
        for i in 0..4u64 {
            let chunk: Vec<u8> = vec![i as u8, i as u8, i as u8, i as u8];
            idx.apply_event(&store_event("m", "w0", 0, None, chunk));
        }
        assert_eq!(idx.block_count(), 4);
        idx.set_block_capacity(100);
        assert_eq!(idx.block_capacity(), 100);
        // Growing must not evict anything.
        assert_eq!(idx.block_count(), 4);
    }

    #[test]
    fn test_set_block_capacity_shrink_evicts_lru_and_cleans_trie() {
        let idx = TokenPrefixIndex::new(4, 8);
        for i in 0..8u64 {
            let chunk: Vec<u8> = vec![i as u8, i as u8, i as u8, i as u8];
            idx.apply_event(&store_event("m", "w0", 0, None, chunk));
        }
        assert_eq!(idx.block_count(), 8);
        idx.set_block_capacity(3);
        assert_eq!(idx.block_capacity(), 3);
        // Shrunk to 3: LRU eviction must also remove the trie claims, not
        // just the LRU entries (blocks counter drops in lockstep).
        assert!(idx.block_count() <= 3);
        // Insert-time eviction still works at the new capacity.
        idx.apply_event(&store_event("m", "w0", 0, None, vec![9u8; 4]));
        assert!(idx.block_count() <= 3);
    }

    #[test]
    fn test_stats_snapshot_counts_and_per_model_blocks() {
        let idx = TokenPrefixIndex::new(4, 1_000_000);
        // Model "a": three distinct first blocks, one claim each.
        idx.record_request_prefix("a", "w0", &[1, 1, 1, 1], StorageTier::Gpu);
        idx.record_request_prefix("a", "w1", &[2, 2, 2, 2], StorageTier::Gpu);
        idx.record_request_prefix("a", "w2", &[3, 3, 3, 3], StorageTier::Gpu);
        // Model "b": two workers claiming the SAME block → 2 claims, 1 node.
        idx.record_request_prefix("b", "w0", &[9, 9, 9, 9], StorageTier::Gpu);
        idx.record_request_prefix("b", "w1", &[9, 9, 9, 9], StorageTier::Gpu);

        let snap = idx.stats_snapshot();
        assert_eq!(snap.block_size, 4);
        assert_eq!(snap.max_blocks, 1_000_000);
        assert_eq!(snap.blocks, 5, "per-claim count, not per-node");
        // 4 block nodes + 2 roots; roots are always claim-less shells.
        assert_eq!(snap.nodes, 6);
        assert_eq!(snap.shells, snap.nodes.saturating_sub(snap.blocks));
        assert_eq!(snap.shells, 1, "the two roots (b's shared node has 2 claims)");
        // Models sorted by blocks descending; claims, so b counts 2 not 1.
        assert_eq!(snap.models.len(), 2);
        assert_eq!(snap.models[0], KvModelIndexStats { model: "a".into(), blocks: 3 });
        assert_eq!(snap.models[1], KvModelIndexStats { model: "b".into(), blocks: 2 });
        assert_eq!(snap.models.iter().map(|m| m.blocks).sum::<usize>(), snap.blocks);
        // Fresh index: sweep never ran, nothing pending.
        assert!(!snap.sweep_ever_ran);
        assert_eq!(snap.sweep_attempts, 0);
        assert!(!snap.sweep_pending);
        assert_eq!(snap.sweep_since_last_ms, 0);
        // One timer per claim still under TTL.
        assert_eq!(snap.ttl_pending, 5);
    }

    #[test]
    fn test_stats_snapshot_shells_after_lru_eviction() {
        // Capacity 1 with a 2-block chained prefix: the evicted head leaves
        // a shell behind — nodes stays, blocks drops.
        let idx = TokenPrefixIndex::new(4, 1);
        idx.record_request_prefix("m", "w0", &[1, 2, 3, 4, 5, 6, 7, 8], StorageTier::Gpu);
        assert_eq!(idx.block_count(), 1);
        let snap = idx.stats_snapshot();
        assert_eq!(snap.nodes, 3, "root + both block nodes survive eviction");
        assert_eq!(snap.blocks, 1);
        assert_eq!(snap.shells, 2);
        assert!(snap.sweep_pending, "eviction must set the sweep gate");
    }

    #[test]
    fn test_set_block_capacity_zero_falls_back_to_default() {
        let idx = TokenPrefixIndex::new(4, 4);
        idx.set_block_capacity(0);
        assert_eq!(idx.block_capacity(), 500_000);
    }

    // ── Regression: stack overflow via recursive chain Drop ──────────────
    //
    // Before the non-cascading eviction fix, TTL-pruning a long chain
    // (batch removal of lookup entries followed by the first real Drop)
    // recursed once per chain depth and overflowed a 2 MiB worker stack at
    // a few thousand blocks. This test builds a 50_000-deep chain (1M-token
    // context scale), expires it wholesale, sweeps, and drops the index —
    // all three previously-recursive paths.

    #[test]
    fn test_deep_chain_prune_and_drop_no_stack_overflow() {
        let block_size = 64;
        // 50k blocks × 64B = 3.2MB prefix ≈ long-context chain
        let depth = 50_000;
        // Deterministic unique blocks: block i = i.to_le_bytes() padded to
        // block_size, so every block hashes differently (a real chain).
        let mut prefix: Vec<u8> = Vec::with_capacity(depth * block_size);
        for i in 0..depth as u32 {
            let b = i.to_le_bytes();
            prefix.extend_from_slice(&b);
            prefix.resize(prefix.len() + block_size - b.len(), 0);
        }
        let idx = TokenPrefixIndex::new(block_size, 1_000_000);
        idx.record_request_prefix("m", "w0", &prefix, StorageTier::Gpu);
        assert_eq!(idx.block_count(), depth);

        // Wholesale TTL expiry: every lookup entry removed in one batch,
        // then the first node drop must not cascade down the chain.
        idx.prune_expired(std::time::Duration::ZERO);
        assert_eq!(idx.block_count(), 0);

        // Sweep reclaims the empty shells one leaf at a time.
        idx.sweep_stale();

        // Whole-index drop (hot-reload path) exercises the iterative Drop.
        drop(idx);
    }

    #[test]
    fn test_deep_chain_remove_worker_no_stack_overflow() {
        let block_size = 64;
        let depth = 50_000;
        // Deterministic unique blocks: block i = i.to_le_bytes() padded to
        // block_size, so every block hashes differently (a real chain).
        let mut prefix: Vec<u8> = Vec::with_capacity(depth * block_size);
        for i in 0..depth as u32 {
            let b = i.to_le_bytes();
            prefix.extend_from_slice(&b);
            prefix.resize(prefix.len() + block_size - b.len(), 0);
        }
        let idx = TokenPrefixIndex::new(block_size, 1_000_000);
        idx.record_request_prefix("m", "w0", &prefix, StorageTier::Gpu);
        // Worker removal previously BFS'd the tree with write locks and
        // cascaded children.clear() — must now be lookup-driven, no cascade.
        idx.remove_worker("w0");
        assert_eq!(idx.block_count(), 0);
        idx.sweep_stale();
        drop(idx);
    }

    #[test]
    fn test_sweep_reclaims_empty_shells() {
        let idx = TokenPrefixIndex::new(4, 1_000_000);
        idx.record_request_prefix("m", "w0", &[1, 2, 3, 4, 5, 6, 7, 8], StorageTier::Gpu);
        assert_eq!(idx.block_count(), 2);
        // root + 2 block nodes.
        assert_eq!(idx.node_count(), 3);
        // Evict only the FIRST block of the chain — non-cascading eviction
        // leaves the deeper block as a shell still linked in the trie.
        let h1 = hash_block_bytes(&[1, 2, 3, 4]);
        idx.apply_event(&GatewayKvEvent::EvictBlocks {
            model: "m".to_string(),
            worker_id: "w0".to_string(),
            block_hashes: vec![h1],
            storage_tier: None,
        });
        assert_eq!(idx.block_count(), 1);
        // find_matches must no longer report a hit: the walk breaks at the
        // evicted head block (no worker claims it anymore).
        let m = idx.find_matches("m", &[1, 2, 3, 4, 5, 6, 7, 8], &["w0".to_string()]);
        assert!(m.is_empty(), "evicted head must break the chain: {m:?}");
        // Before sweeping, the level-2 node (still holding w0's claim) must be
        // visible in debug_dump — this also guards the dump's level coverage
        // (the old dump shape skipped every even-depth level, which made an
        // earlier version of this test vacuously pass).
        let dump = idx.debug_dump();
        assert_eq!(dump.len(), 1, "level-2 claim must be dumped: {dump:?}");
        assert_eq!(dump[0].4, 2, "surviving block sits at depth 2: {dump:?}");
        // Evict the second block too — now BOTH nodes are empty shells, and
        // the deeper one is a leaf, so a single deepest-first sweep reclaims
        // the whole chain (bottom-up). (With only the head evicted, level-2
        // still holds w0's claim and level-1 still has a child — correctly
        // retained; sweep only unlinks EMPTY leaves.) Second block's lookup
        // key is chain-scoped: chain(eff₁, content₂), eff₁ = content₁.
        let h2 = chain_block_hash(h1, hash_block_bytes(&[5, 6, 7, 8]));
        idx.apply_event(&GatewayKvEvent::EvictBlocks {
            model: "m".to_string(),
            worker_id: "w0".to_string(),
            block_hashes: vec![h2],
            storage_tier: None,
        });
        assert_eq!(idx.block_count(), 0);
        // Assert on the trie structure directly (private field, same module):
        // the root must have no children left after the sweep.
        // (The pre-fix sweep gate made sweep_stale a no-op; this assertion
        // would have caught it, unlike the old dump-only check.)
        idx.sweep_stale();
        let mid = idx.models.read().id_of("m").expect("model registered");
        let root = idx.tries.get(&mid).expect("model root").value().clone();
        assert!(root.read().children.is_empty(), "shells should be swept");
        assert!(idx.debug_dump().is_empty());
        // Only the root survives the sweep.
        assert_eq!(idx.node_count(), 1);
    }

    #[test]
    fn test_sweep_gate_skips_steady_state() {
        let idx = TokenPrefixIndex::new(4, 1_000_000);
        idx.record_request_prefix("m", "w0", &[1, 2, 3, 4, 5, 6, 7, 8], StorageTier::Gpu);
        assert_eq!(idx.block_count(), 2);
        // Recording alone creates no shells — the gate must skip the BFS.
        idx.sweep_stale();
        assert_eq!(
            idx.sweep_attempts.load(Ordering::Relaxed),
            0,
            "no eviction since construction → sweep must be skipped"
        );
        // Eviction arms the gate; the next sweep runs once and reclaims.
        let h1 = hash_block_bytes(&[1, 2, 3, 4]);
        let h2 = chain_block_hash(h1, hash_block_bytes(&[5, 6, 7, 8]));
        let k1 = idx.resolve_key("m", "w0", h1).unwrap();
        idx.evict_claim(k1);
        let k2 = idx.resolve_key("m", "w0", h2).unwrap();
        idx.evict_claim(k2);
        idx.sweep_stale();
        assert_eq!(idx.sweep_attempts.load(Ordering::Relaxed), 1);
        assert_eq!(idx.node_count(), 1, "both shells reclaimed");
        // Gate was consumed → back to O(1) skip.
        idx.sweep_stale();
        assert_eq!(idx.sweep_attempts.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn test_sweep_gate_armed_by_remove_worker() {
        let idx = TokenPrefixIndex::new(4, 1_000_000);
        idx.record_request_prefix("m", "w0", &[1, 2, 3, 4], StorageTier::Gpu);
        idx.sweep_stale();
        assert_eq!(idx.sweep_attempts.load(Ordering::Relaxed), 0);
        // remove_worker strips claims without going through
        // evict_claim — it must arm the gate itself.
        idx.remove_worker("w0");
        idx.sweep_stale();
        assert_eq!(idx.sweep_attempts.load(Ordering::Relaxed), 1);
        assert_eq!(idx.node_count(), 1, "shell reclaimed after worker removal");
    }

    #[test]
    fn test_deep_chain_sweep_gate_ttl_reclaim_no_stack_overflow() {
        let block_size = 64;
        // Same shape as test_deep_chain_prune_and_drop_no_stack_overflow, but
        // asserting the GATE: skip before TTL prune, one full iterative sweep
        // after. 50k-deep shell chain must unwind without recursion.
        let depth = 50_000;
        let mut prefix: Vec<u8> = Vec::with_capacity(depth * block_size);
        for i in 0..depth as u32 {
            let b = i.to_le_bytes();
            prefix.extend_from_slice(&b);
            prefix.resize(prefix.len() + block_size - b.len(), 0);
        }
        let idx = TokenPrefixIndex::new(block_size, 1_000_000);
        idx.record_request_prefix("m", "w0", &prefix, StorageTier::Gpu);
        assert_eq!(idx.block_count(), depth);

        // Steady state: no eviction yet → gate skips, no BFS.
        idx.sweep_stale();
        assert_eq!(idx.sweep_attempts.load(Ordering::Relaxed), 0);

        // Wholesale TTL expiry arms the gate (prune funnels through
        // evict_claim). The next sweep must run and unwind the whole
        // 50k-shell chain iteratively (deepest-first edge list, drop depth 1).
        idx.prune_expired(std::time::Duration::ZERO);
        assert_eq!(idx.block_count(), 0);
        idx.sweep_stale();
        assert_eq!(idx.sweep_attempts.load(Ordering::Relaxed), 1);
        assert_eq!(
            idx.node_count(),
            1,
            "all 50k shells reclaimed in one gated sweep"
        );
    }

    #[test]
    fn test_repeated_block_content_never_leaks_nodes() {
        // Reproduces the immortal-shell leak: the SAME block content at two
        // trie positions (any repeated 512B chunk in a long context) maps to
        // ONE block_lookup key (model, worker, content_hash). The second
        // insert overwrites the lookup entry, so TTL/LRU eviction can only
        // remove the claim from the LAST node — the first keeps workers={w}
        // forever and sweep_stale can never unlink it (gate requires empty
        // workers). Observed in production as trie_blocks=0 with 561k nodes
        // stuck after TTL expiry.
        let idx = TokenPrefixIndex::new(4, 1_000_000);
        // Prefix: A, B, A — block A content appears at depth 1 AND depth 3.
        idx.record_request_prefix(
            "m",
            "w0",
            &[1, 2, 3, 4, 5, 6, 7, 8, 1, 2, 3, 4],
            StorageTier::Gpu,
        );
        // root + A1 + B + A2 = 4 nodes; with chain-scoped lookup keys all
        // three block positions are separately counted (previously the
        // duplicate A overwrote the first lookup entry).
        assert_eq!(idx.node_count(), 4);
        assert_eq!(idx.block_count(), 3);
        // Full TTL expiry (what prune_expired does) must reach EVERY claim,
        // including the duplicated content at both positions.
        idx.prune_expired(std::time::Duration::ZERO);
        assert_eq!(idx.block_count(), 0);
        idx.sweep_stale();
        // Pre-fix: the first A node kept w0's claim (lookup pointed at the
        // second A) → sweep couldn't unlink → node_count stayed > 1.
        assert_eq!(
            idx.node_count(),
            1,
            "all shells must be reclaimed after full eviction"
        );
    }

    #[test]
    fn test_block_count_tracks_insert_and_evict() {
        let idx = TokenPrefixIndex::new(4, 1_000_000);
        idx.record_request_prefix("m", "w0", &[1, 2, 3, 4, 5, 6, 7, 8], StorageTier::Gpu);
        assert_eq!(idx.block_count(), 2);
        // Re-recording the same prefix must not double-count.
        idx.record_request_prefix("m", "w0", &[1, 2, 3, 4, 5, 6, 7, 8], StorageTier::Gpu);
        assert_eq!(idx.block_count(), 2);
        let h1 = hash_block_bytes(&[1, 2, 3, 4]);
        idx.apply_event(&GatewayKvEvent::EvictBlocks {
            model: "m".to_string(),
            worker_id: "w0".to_string(),
            block_hashes: vec![h1],
            storage_tier: None,
        });
        assert_eq!(idx.block_count(), 1);
        idx.remove_worker("w0");
        assert_eq!(idx.block_count(), 0);
    }

    // ── Record-path perf refactor guards ─────────────────────────────────
    //
    // record_request_prefix now feeds apply_prepared directly (precomputed
    // (content_hash, eff, tier) tuples) instead of staging BatchBlocks with
    // per-block byte copies that apply_store_batch re-hashed. The event path
    // (StoreBatch) maps through the same core. These tests pin the two paths
    // to identical observable state.

    #[test]
    fn test_record_path_equivalence_with_event_batch() {
        // Prefix with repeated content (A,B,A) so both the trie edge key
        // (content, position-blind) and the lookup key (eff, position-scoped)
        // are exercised with non-trivial divergence.
        let prefix: &[u8] = &[1, 2, 3, 4, 5, 6, 7, 8, 1, 2, 3, 4];

        // Path A: self-learning record (direct hash-passing core).
        let idx_record = TokenPrefixIndex::new(4, 1_000_000);
        idx_record.record_request_prefix("m", "w0", prefix, StorageTier::Gpu);

        // Path B: event replay — same eff chain the record path computes,
        // carried in BatchBlocks with raw bytes (apply_store_batch re-hashes).
        let mut blocks: Vec<boom_core::kv_event::BatchBlock> = Vec::new();
        let mut parent_eff: Option<u64> = None;
        for chunk in prefix.chunks(4) {
            let content = hash_block_bytes(chunk);
            let eff = parent_eff.map_or(content, |p| chain_block_hash(p, content));
            blocks.push(boom_core::kv_event::BatchBlock {
                local_hash: eff,
                parent_hash: parent_eff,
                block_bytes: chunk.to_vec(),
                block_size: 4,
                storage_tier: StorageTier::Gpu,
            });
            parent_eff = Some(eff);
        }
        let idx_event = TokenPrefixIndex::new(4, 1_000_000);
        idx_event.apply_store_batch("m", "w0", blocks);

        // Identical observable state on every surface.
        assert_eq!(idx_record.block_count(), idx_event.block_count());
        assert_eq!(idx_record.node_count(), idx_event.node_count());
        assert_eq!(idx_record.debug_dump(), idx_event.debug_dump());
        let m_rec = idx_record.find_matches("m", prefix, &["w0".to_string()]);
        let m_evt = idx_event.find_matches("m", prefix, &["w0".to_string()]);
        assert_eq!(m_rec.len(), m_evt.len());
        assert_eq!(
            m_rec.first().map(|m| m.match_depth),
            m_evt.first().map(|m| m.match_depth)
        );
        // And eviction sees the same chain-scoped lookup keys on both paths.
        idx_record.prune_expired(std::time::Duration::ZERO);
        idx_event.prune_expired(std::time::Duration::ZERO);
        idx_record.sweep_stale();
        idx_event.sweep_stale();
        assert_eq!(idx_record.node_count(), idx_event.node_count());
        assert_eq!(idx_record.node_count(), 1);
    }

    #[test]
    fn test_deep_chain_record_and_match_100k_no_stack_overflow() {
        let block_size = 64;
        // 100k blocks × 64B = 6.4MB prefix — beyond any realistic context,
        // stressing record (new direct path), find_matches (query walk),
        // wholesale TTL prune, gated sweep, and whole-index drop in sequence.
        let depth = 100_000;
        let mut prefix: Vec<u8> = Vec::with_capacity(depth * block_size);
        for i in 0..depth as u32 {
            let b = i.to_le_bytes();
            prefix.extend_from_slice(&b);
            prefix.resize(prefix.len() + block_size - b.len(), 0);
        }
        let idx = TokenPrefixIndex::new(block_size, 10_000_000);
        idx.record_request_prefix("m", "w0", &prefix, StorageTier::Gpu);
        assert_eq!(idx.block_count(), depth);
        assert_eq!(idx.node_count(), depth + 1);

        // Query walk over the full chain: exact hit at max depth.
        let m = idx.find_matches("m", &prefix, &["w0".to_string()]);
        let best = m.first().expect("full-chain match");
        assert_eq!(best.match_depth, depth as u64);
        assert_eq!(best.total_blocks, depth as u64);
        assert!((best.hit_ratio - 1.0).abs() < 1e-9);

        idx.prune_expired(std::time::Duration::ZERO);
        assert_eq!(idx.block_count(), 0);
        idx.sweep_stale();
        assert_eq!(idx.node_count(), 1);
        drop(idx);
    }

    #[test]
    fn test_deep_chain_duplicate_content_no_stack_overflow() {
        let block_size = 64;
        // 50k-deep chain whose block contents cycle through only 256 distinct
        // values: every content hash repeats ~195 times, so the trie is a
        // 50k-deep chain over 256 edge values while the lookup keys (eff) are
        // all position-distinct. Deep-direction dedup of chain-scoped keys +
        // full reclaim, all iterative.
        let depth = 50_000;
        let mut prefix: Vec<u8> = Vec::with_capacity(depth * block_size);
        for i in 0..depth {
            prefix.extend(std::iter::repeat_n((i % 256) as u8, block_size));
        }
        let idx = TokenPrefixIndex::new(block_size, 10_000_000);
        idx.record_request_prefix("m", "w0", &prefix, StorageTier::Gpu);
        // All positions claimable → lookup stayed 1:1 with chain positions.
        assert_eq!(idx.block_count(), depth);
        assert_eq!(idx.node_count(), depth + 1);

        idx.prune_expired(std::time::Duration::ZERO);
        assert_eq!(
            idx.block_count(),
            0,
            "repeated content must be fully evictable at depth"
        );
        idx.sweep_stale();
        assert_eq!(
            idx.node_count(),
            1,
            "no immortal shells from repeated content"
        );
        drop(idx);
    }

    #[test]
    fn test_concurrent_record_and_find_no_deadlock() {
        // spawn_blocking raises real cross-thread concurrency on the record
        // path: hand-over-hand write locks (record) must interleave safely
        // with read traversals (find_matches) with no deadlock and no
        // counter drift. 8 writers × distinct workers over the SAME prefix +
        // 4 readers hammering find_matches concurrently.
        let block_size = 4;
        let n_blocks = 256;
        let mut prefix: Vec<u8> = Vec::with_capacity(n_blocks * block_size);
        for i in 0..n_blocks as u32 {
            let b = i.to_le_bytes();
            prefix.extend_from_slice(&b);
            prefix.resize(prefix.len() + block_size - b.len(), 0);
        }
        let idx = std::sync::Arc::new(TokenPrefixIndex::new(block_size, 1_000_000));
        let workers: Vec<String> = (0..8).map(|i| format!("w{i}")).collect();

        std::thread::scope(|s| {
            for w in &workers {
                let idx = idx.clone();
                let prefix = prefix.as_slice();
                let w = w.clone();
                s.spawn(move || {
                    // Re-record the same prefix: idempotent inserts under
                    // concurrent writers must not double-count.
                    for _ in 0..10 {
                        idx.record_request_prefix("m", &w, prefix, StorageTier::Gpu);
                    }
                });
            }
            let worker_ids = workers.clone();
            for _ in 0..4 {
                let idx = idx.clone();
                let prefix = prefix.as_slice();
                let worker_ids = worker_ids.clone();
                s.spawn(move || {
                    for _ in 0..1_000 {
                        let m = idx.find_matches("m", prefix, &worker_ids);
                        assert!(!m.is_empty());
                    }
                });
            }
        });

        // Shared trie shape: one chain of n_blocks nodes; every worker claims
        // each node, and each (worker, position) pair is one lookup entry.
        assert_eq!(
            idx.block_count(),
            workers.len() * n_blocks,
            "exact claim count, no drift"
        );
        assert_eq!(idx.node_count(), n_blocks + 1);
        for w in &workers {
            let m = idx.find_matches("m", &prefix, std::slice::from_ref(w));
            assert_eq!(m[0].match_depth, n_blocks as u64);
        }
        // Reclaim under per-worker removal also stays exact.
        for w in &workers {
            idx.remove_worker(w);
        }
        assert_eq!(idx.block_count(), 0);
        idx.sweep_stale();
        assert_eq!(idx.node_count(), 1);
    }

    #[test]
    fn test_eviction_storm_gated_sweep_reclaims_all_shells() {
        // Sustained LRU-eviction storm: 100 sequential prefix recordings into
        // a tiny max_blocks=8 trie, so every record evicts older chains and
        // keeps the sweep gate armed throughout. One gated sweep afterwards
        // must reclaim every empty chain (deepest-first, single pass) leaving
        // exactly the live blocks.
        let block_size = 4;
        let cap = 8;
        let idx = TokenPrefixIndex::new(block_size, cap);
        let mut prefix_counter: u32 = 0;
        for _ in 0..100 {
            // Each prefix: 4 globally-unique block contents (own chain, no
            // sharing with other prefixes).
            let mut prefix: Vec<u8> = Vec::with_capacity(4 * block_size);
            for _ in 0..4 {
                let b = prefix_counter.to_le_bytes();
                prefix.extend_from_slice(&b);
                prefix_counter += 1;
            }
            idx.record_request_prefix("m", "w0", &prefix, StorageTier::Gpu);
        }
        let live = idx.block_count();
        assert_eq!(live, cap, "steady-state capacity: last 2 prefixes survive");
        assert!(
            idx.sweep_pending.load(Ordering::Acquire),
            "eviction storm must keep the gate armed"
        );

        idx.sweep_stale();
        assert_eq!(idx.sweep_attempts.load(Ordering::Relaxed), 1);
        assert_eq!(
            idx.node_count(),
            live + 1,
            "one deepest-first pass reclaims all evicted chains, leaving root + live blocks"
        );
        // Gate consumed and no further evictions → back to O(1) skip.
        idx.sweep_stale();
        assert_eq!(idx.sweep_attempts.load(Ordering::Relaxed), 1);
    }
    #[test]
    fn test_zero_block_size_is_inert_not_panic() {
        let idx = TokenPrefixIndex::new(0, 100);
        assert!(idx.find_matches("m", &[1, 2, 3], &["w0".to_string()]).is_empty());
        let prepared = idx.prepare_prefix(&[1, 2, 3, 4]);
        assert!(idx
            .find_matches_prepared("m", &prepared, &["w0".to_string()])
            .is_empty());
        idx.record_request_prefix("m", "w0", &[1, 2, 3, 4], StorageTier::Gpu);
        assert_eq!(idx.block_count(), 0);
    }

    #[test]
    fn test_children_remove_downgrades_many_to_one_and_empty() {
        let mut children = Children::Empty;
        let a: SharedBlock = Arc::new(RwLock::new(Block::default()));
        let b: SharedBlock = Arc::new(RwLock::new(Block::default()));
        let _ = children.get_or_create(1, || a.clone());
        let _ = children.get_or_create(2, || b.clone());
        assert!(matches!(children, Children::Many(_)));
        let removed = children.remove(&1);
        assert!(removed.is_some());
        match &children {
            Children::One(k, v) => {
                assert_eq!(*k, 2);
                assert!(Arc::ptr_eq(v, &b));
            }
            _ => panic!("Many with one remaining child must downgrade to One"),
        }
        let removed = children.remove(&2);
        assert!(removed.is_some());
        assert!(children.is_empty());
    }
}

#[cfg(test)]
mod prepared_tests {
    use super::*;

    /// Equivalence: byte-path record == prepare + record_prepared. The two
    /// entry points must build byte-identical tries (same edge keys, same
    /// lookup keys, same depths) — the request flow switches to the prepared
    /// path, so any divergence here would change routing affinity.
    #[test]
    fn prepared_record_matches_byte_record() {
        let block_size = 512;
        let bytes: Vec<u8> = (0..5 * block_size).map(|i| (i % 251) as u8).collect();

        let idx_bytes = TokenPrefixIndex::new(block_size, 1000);
        idx_bytes.record_request_prefix("m", "w0", &bytes, StorageTier::Gpu);

        let idx_prep = TokenPrefixIndex::new(block_size, 1000);
        let prepared = idx_prep.prepare_prefix(&bytes);
        assert_eq!(prepared.total_bytes, bytes.len());
        assert_eq!(prepared.total_blocks(), 5);
        assert_eq!(prepared.block_size, block_size);
        idx_prep.record_prepared("m", "w0", &prepared, StorageTier::Gpu);

        let cands = vec!["w0".to_string()];
        let m_bytes = idx_bytes.find_matches("m", &bytes, &cands);
        let m_prep = idx_prep.find_matches_prepared("m", &prepared, &cands);
        assert_eq!(m_bytes.len(), 1);
        assert_eq!(m_prep.len(), 1);
        assert_eq!(m_bytes[0].match_depth, m_prep[0].match_depth);
        assert_eq!(m_bytes[0].hit_ratio, m_prep[0].hit_ratio);
        assert_eq!(idx_bytes.block_count(), idx_prep.block_count());
        // Byte-path query on the prepared-built trie (and vice versa): the
        // tries are interchangeable.
        let m_cross = idx_prep.find_matches("m", &bytes, &cands);
        assert_eq!(m_cross[0].match_depth, m_bytes[0].match_depth);
    }

    /// Sub-block prefix: non-empty total_bytes, zero hashes — same behavior
    /// as the old byte path (no match, no record).
    #[test]
    fn prepared_sub_block_prefix_is_inert() {
        let idx = TokenPrefixIndex::new(512, 1000);
        let prepared = idx.prepare_prefix(b"short");
        assert_eq!(prepared.total_bytes, 5);
        assert!(prepared.total_blocks() == 0);
        let m = idx.find_matches_prepared("m", &prepared, &["w0".to_string()]);
        assert!(m.is_empty());
        idx.record_prepared("m", "w0", &prepared, StorageTier::Gpu);
        assert_eq!(idx.block_count(), 0);
    }

    /// Block-size mismatch guard: a card chunked with a foreign size must
    /// not query or insert (defensive branch — unreachable in production).
    #[test]
    fn prepared_block_size_mismatch_is_inert() {
        let idx = TokenPrefixIndex::new(512, 1000);
        let foreign = PreparedPrefix {
            content_hashes: vec![1, 2, 3],
            chain_hashes: vec![1, 2, 3],
            total_bytes: 3 * 256,
            block_size: 256,
        };
        assert!(idx
            .find_matches_prepared("m", &foreign, &["w0".to_string()])
            .is_empty());
        idx.record_prepared("m", "w0", &foreign, StorageTier::Gpu);
        assert_eq!(idx.block_count(), 0);
    }

    /// Deep-chain stack safety: 300k-block chain (300k × 512B = 150MB of
    /// prompt bytes — materialized here as ~4.8MB of hash card ONLY, which
    /// is exactly the point of PreparedPrefix). Record, query, and DROP all
    /// run inside a thread with a 1 MiB stack holding the SOLE Arc — any
    /// recursive walk/drop (frame ≈ 100B+) would overflow around depth ~10k;
    /// the iterative implementations must complete silently.
    #[test]
    fn deep_prepared_chain_no_stack_overflow() {
        const DEPTH: usize = 300_000;
        // The thread owns the ONLY Arc: the trie's Drop runs at thread end,
        // on the 1 MiB stack — that's the assertion.
        let h = std::thread::Builder::new()
            .name("deep-chain-1mib".into())
            .stack_size(1024 * 1024)
            .spawn(move || {
                let idx = TokenPrefixIndex::new(512, DEPTH + 10);
                // Synthesize the chain without any raw bytes: unique content
                // per block, chained eff keys — identical shape to what
                // prepare_prefix would emit for 150MB of unique content.
                let mut content_hashes = Vec::with_capacity(DEPTH);
                let mut chain_hashes = Vec::with_capacity(DEPTH);
                let mut parent_eff: Option<u64> = None;
                for i in 0..DEPTH as u64 {
                    let content = hash_block_bytes(&i.to_le_bytes());
                    let eff = match parent_eff {
                        None => content,
                        Some(p) => chain_block_hash(p, content),
                    };
                    content_hashes.push(content);
                    chain_hashes.push(eff);
                    parent_eff = Some(eff);
                }
                let prepared = PreparedPrefix {
                    content_hashes,
                    chain_hashes,
                    total_bytes: DEPTH * 512,
                    block_size: 512,
                };
                idx.record_prepared("m", "w0", &prepared, StorageTier::Gpu);
                // Full-depth query on the same thread/stack.
                let m = idx.find_matches_prepared("m", &prepared, &["w0".to_string()]);
                assert_eq!(m.len(), 1);
                assert_eq!(m[0].match_depth, DEPTH as u64);
                // idx (and its 300k-deep trie) drops HERE, at scope end, on
                // the 1 MiB stack.
            })
            .expect("spawn deep-chain thread");
        h.join().expect("deep-chain thread must not overflow/panic");
    }
}
