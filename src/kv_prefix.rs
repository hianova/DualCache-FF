//! Unified-Memory LLM Paged KV-Cache & Prefix Eviction Engine (Zero-Heuristic Single-Copy).
//!
//! Built strictly with `#![no_std]` and `#![forbid(unsafe_code)]`, wrapping ONE single-copy
//! [`DualCacheFF`] table with deterministic phase semantics:
//! - [`KvPhase::SharedPrefix`]: pinned (`pin_count >= 1`, `priority = 2`), mathematically
//!   non-evictable until explicitly unpinned/removed. Zero saturating Bloom filters, zero copies.
//! - [`KvPhase::Decode`]: standard (`priority = 1`, `visited = true`), governed by read-silent
//!   1-bit per-set CLOCK/SIEVE or exact Belady MIN lookahead (`insert_with_lookahead`).
//! - [`KvPhase::PrefillBurst`]: ephemeral (`priority = 0`, `strict_priority = true`, `visited = false`),
//!   bypasses TLS L1 and mathematically cannot evict `Decode` or `SharedPrefix` blocks.

#[cfg(feature = "alloc")]
use alloc::vec::Vec;
use core::hash::Hash;
#[cfg(feature = "alloc")]
use core::sync::atomic::{AtomicU64, Ordering};

#[cfg(feature = "alloc")]
use no_std_tool::CachePadded;

#[cfg(feature = "alloc")]
use crate::core::config::{DEFAULT_MAX_THREADS, DEFAULT_TLS_CAP, DEFAULT_TOTAL_CAP, EntryControl};
#[cfg(feature = "alloc")]
use crate::{DualCacheFF, TlsHandle};

const SPLITMIX_GAMMA: u64 = 0x9E37_79B9_7F4A_7C15;
const SPLITMIX_M1: u64 = 0xBF58_476D_1CE4_E5B9;
const SPLITMIX_M2: u64 = 0x94D0_49BB_1331_11EB;

#[inline(always)]
const fn mix64(mut z: u64) -> u64 {
    z = z.wrapping_add(SPLITMIX_GAMMA);
    z = (z ^ (z >> 30)).wrapping_mul(SPLITMIX_M1);
    z = (z ^ (z >> 27)).wrapping_mul(SPLITMIX_M2);
    z ^ (z >> 31)
}

/// Exact prefix-tree key addressing a single KV-cache page for `(prefix_hash, layer_id, block_idx)`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct KvBlockKey {
    pub prefix_hash: u64,
    pub layer_id: u16,
    pub block_idx: u32,
}

impl KvBlockKey {
    #[inline(always)]
    pub const fn new(prefix_hash: u64, layer_id: u16, block_idx: u32) -> Self {
        Self {
            prefix_hash,
            layer_id,
            block_idx,
        }
    }

    /// Computes a deterministic tenant-isolated root prefix hash.
    #[inline(always)]
    pub const fn tenant_root_hash(tenant_id: u64) -> u64 {
        mix64(tenant_id ^ 0x517C_C1B7_2722_0A95)
    }

    /// Extends `parent_hash` deterministically with one block of token IDs.
    #[inline]
    pub const fn extend_prefix_hash(parent_hash: u64, tokens: &[u32]) -> u64 {
        let mut h = mix64(parent_hash ^ (tokens.len() as u64).wrapping_mul(SPLITMIX_M1));
        let mut i = 0;
        while i < tokens.len() {
            let tok = tokens[i] as u64;
            h = mix64(h ^ tok.wrapping_add((i as u64).wrapping_mul(SPLITMIX_GAMMA)));
            i += 1;
        }
        h
    }

    /// Computes a tenant-isolated prefix hash from `parent_hash` (or `0` for root) and `tokens`.
    #[inline]
    pub const fn chain_hash(parent_hash: u64, tenant_id: u64, tokens: &[u32]) -> u64 {
        let base = if parent_hash == 0 {
            Self::tenant_root_hash(tenant_id)
        } else {
            parent_hash
        };
        Self::extend_prefix_hash(base, tokens)
    }
}

/// Rolling prefix-tree hasher yielding exact `(prefix_hash, block_idx)` coordinates per token block.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct PrefixHasher {
    hash: u64,
    next_block_idx: u32,
}

impl PrefixHasher {
    #[inline(always)]
    pub const fn new(tenant_id: u64) -> Self {
        Self {
            hash: KvBlockKey::tenant_root_hash(tenant_id),
            next_block_idx: 0,
        }
    }

    #[inline(always)]
    pub const fn from_parent(parent_hash: u64, next_block_idx: u32) -> Self {
        Self {
            hash: parent_hash,
            next_block_idx,
        }
    }

    #[inline]
    pub fn push_block(&mut self, tokens: &[u32]) -> (u64, u32) {
        let idx = self.next_block_idx;
        self.hash = KvBlockKey::extend_prefix_hash(self.hash, tokens);
        self.next_block_idx = idx.saturating_add(1);
        (self.hash, idx)
    }

    #[inline(always)]
    pub const fn key_for_layer(&self, layer_id: u16, block_idx: u32) -> KvBlockKey {
        KvBlockKey::new(self.hash, layer_id, block_idx)
    }

    #[inline(always)]
    pub const fn current_hash(&self) -> u64 {
        self.hash
    }

    #[inline(always)]
    pub const fn block_count(&self) -> u32 {
        self.next_block_idx
    }
}

/// Inference phase controlling deterministic structural placement and eviction rights.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum KvPhase {
    /// Shared system prompt, tool-schema, or few-shot prefix block (hard pinned `pin_count >= 1`).
    SharedPrefix = 0,
    /// Cold one-shot prefill burst block (`priority = 0`, `strict_priority = true`; bypasses TLS).
    PrefillBurst = 1,
    /// Active streaming decode block (`priority = 1`, read-silent CLOCK/SIEVE or lookahead).
    Decode = 2,
}

/// Metadata describing a unified-memory paged KV-cache block.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct KvPageMeta {
    pub page_id: u32,
    pub generation: u32,
    pub tenant_id: u64,
    pub parent_hash: u64,
    pub unified_offset: u64,
    pub token_count: u16,
    pub phase: KvPhase,
    pub pinned: bool,
}

impl KvPageMeta {
    #[inline(always)]
    pub const fn new(
        page_id: u32,
        tenant_id: u64,
        unified_offset: u64,
        token_count: u16,
        phase: KvPhase,
    ) -> Self {
        Self {
            page_id,
            generation: 1,
            tenant_id,
            parent_hash: 0,
            unified_offset,
            token_count,
            phase,
            pinned: matches!(phase, KvPhase::SharedPrefix),
        }
    }

    #[inline(always)]
    pub const fn with_generation(mut self, generation: u32) -> Self {
        self.generation = generation;
        self
    }

    #[inline(always)]
    pub const fn with_parent_hash(mut self, parent_hash: u64) -> Self {
        self.parent_hash = parent_hash;
        self
    }

    #[inline(always)]
    pub const fn with_pinned(mut self, pinned: bool) -> Self {
        self.pinned = pinned;
        self
    }
}

/// Resolved KV-cache page handle returned on lookup.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct KvPageHandle {
    pub key: KvBlockKey,
    pub meta: KvPageMeta,
}

impl KvPageHandle {
    #[inline(always)]
    pub const fn page_id(&self) -> u32 {
        self.meta.page_id
    }

    #[inline(always)]
    pub const fn generation(&self) -> u32 {
        self.meta.generation
    }

    #[inline(always)]
    pub const fn tenant_id(&self) -> u64 {
        self.meta.tenant_id
    }

    #[inline(always)]
    pub const fn unified_offset(&self) -> u64 {
        self.meta.unified_offset
    }

    #[inline(always)]
    pub const fn token_count(&self) -> u16 {
        self.meta.token_count
    }

    #[inline(always)]
    pub const fn phase(&self) -> KvPhase {
        self.meta.phase
    }

    #[inline(always)]
    pub const fn is_pinned(&self) -> bool {
        self.meta.pinned
    }
}

/// Aggregated statistics across reads, phase-tagged admissions, evictions, and pin guards.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct KvCacheStats {
    pub tls_hits: u64,
    pub global_hits: u64,
    pub misses: u64,
    pub prefix_inserts: u64,
    pub decode_inserts: u64,
    pub burst_inserts: u64,
    pub evictions: u64,
    pub pin_rejects: u64,
    pub reclaimed: u64,
}

impl KvCacheStats {
    #[inline(always)]
    pub const fn total_hits(&self) -> u64 {
        self.tls_hits + self.global_hits
    }

    #[inline]
    pub fn hit_rate(&self) -> f64 {
        let hits = self.total_hits();
        let total = hits + self.misses;
        if total == 0 {
            0.0
        } else {
            hits as f64 / total as f64
        }
    }
}

#[cfg(feature = "alloc")]
mod kv_alloc {
    use super::*;

    struct PhaseShard {
        prefix_inserts: AtomicU64,
        decode_inserts: AtomicU64,
        burst_inserts: AtomicU64,
    }

    impl PhaseShard {
        const fn new() -> Self {
            Self {
                prefix_inserts: AtomicU64::new(0),
                decode_inserts: AtomicU64::new(0),
                burst_inserts: AtomicU64::new(0),
            }
        }
    }

    /// Per-thread RAII handle for [`PrefixKvCache`] owning one L1 TLS cache and QSBR slot.
    pub struct KvTlsHandle<
        const TLS_CAP: usize = DEFAULT_TLS_CAP,
        const MAX_THREADS: usize = DEFAULT_MAX_THREADS,
    > {
        inner: TlsHandle<KvBlockKey, KvPageMeta, TLS_CAP, MAX_THREADS>,
    }

    impl<const TLS_CAP: usize, const MAX_THREADS: usize> KvTlsHandle<TLS_CAP, MAX_THREADS> {
        /// Total thread-local L1 cache hits observed by this handle.
        pub fn tls_hits(&self) -> u64 {
            self.inner.tls_hits()
        }

        /// Clears this thread's L1 cache.
        pub fn clear_local(&self) {
            self.inner.clear_local();
        }
    }

    /// Default number of associative sets (`16,384 * 8 = 131,072` KV page slots).
    pub const DEFAULT_KV_SETS: usize = 16_384;
    /// Default associativity per set (`8`-way reduces prefix conflict rejects without extra tables).
    pub const DEFAULT_KV_WAYS: usize = 8;

    #[inline(always)]
    const fn control_for_phase(meta: KvPageMeta, next_use_dist: u32) -> EntryControl {
        match meta.phase {
            KvPhase::SharedPrefix => EntryControl::pinned(2),
            KvPhase::PrefillBurst => EntryControl::ephemeral(),
            KvPhase::Decode => {
                if meta.pinned {
                    EntryControl::pinned(1)
                } else {
                    EntryControl::with_lookahead(1, next_use_dist)
                }
            }
        }
    }

    /// Zero-heuristic single-copy unified-memory LLM paged KV-cache wrapping [`DualCacheFF`].
    pub struct PrefixKvCache<
        const SETS: usize = DEFAULT_KV_SETS,
        const WAYS: usize = DEFAULT_KV_WAYS,
        const TLS_CAP: usize = DEFAULT_TLS_CAP,
        const TOTAL_CAP: usize = DEFAULT_TOTAL_CAP,
        const MAX_THREADS: usize = DEFAULT_MAX_THREADS,
    > {
        cache: DualCacheFF<KvBlockKey, KvPageMeta, SETS, WAYS, TLS_CAP, TOTAL_CAP, MAX_THREADS>,
        phase_shards: [CachePadded<PhaseShard>; MAX_THREADS],
    }

    /// Convenience alias for [`PrefixKvCache`] using default capacities.
    pub type DefaultPrefixKvCache = PrefixKvCache;

    impl<
        const SETS: usize,
        const WAYS: usize,
        const TLS_CAP: usize,
        const TOTAL_CAP: usize,
        const MAX_THREADS: usize,
    > Default for PrefixKvCache<SETS, WAYS, TLS_CAP, TOTAL_CAP, MAX_THREADS>
    {
        fn default() -> Self {
            Self::new()
        }
    }

    impl<
        const SETS: usize,
        const WAYS: usize,
        const TLS_CAP: usize,
        const TOTAL_CAP: usize,
        const MAX_THREADS: usize,
    > PrefixKvCache<SETS, WAYS, TLS_CAP, TOTAL_CAP, MAX_THREADS>
    {
        /// Creates a new zero-heuristic [`PrefixKvCache`] with inline bounded QSBR reclamation.
        pub fn new() -> Self {
            Self {
                cache: DualCacheFF::new(),
                phase_shards: [const { CachePadded::new(PhaseShard::new()) }; MAX_THREADS],
            }
        }

        /// Creates a new [`PrefixKvCache`] with the background QSBR reclamation daemon enabled.
        #[cfg(feature = "daemon")]
        pub fn new_with_daemon() -> Self {
            Self {
                cache: DualCacheFF::new_with_daemon(),
                phase_shards: [const { CachePadded::new(PhaseShard::new()) }; MAX_THREADS],
            }
        }

        #[cfg(feature = "daemon")]
        pub fn start_daemon(&self) {
            self.cache.start_daemon();
        }

        #[cfg(feature = "daemon")]
        pub fn stop_daemon(&self) {
            self.cache.stop_daemon();
        }

        pub fn register_thread(&self) -> KvTlsHandle<TLS_CAP, MAX_THREADS> {
            self.try_register_thread()
                .expect("PrefixKvCache MAX_THREADS worker slots exhausted")
        }

        pub fn try_register_thread(&self) -> Option<KvTlsHandle<TLS_CAP, MAX_THREADS>> {
            let inner = self.cache.try_register_thread()?;
            Some(KvTlsHandle { inner })
        }

        /// Inserts or updates a KV page using deterministic zero-heuristic phase control.
        #[inline]
        pub fn insert(
            &self,
            key: KvBlockKey,
            meta: KvPageMeta,
            handle: &KvTlsHandle<TLS_CAP, MAX_THREADS>,
        ) -> bool {
            self.insert_with_lookahead(key, meta, 0, handle)
        }

        /// Inserts a KV page with explicit Belady MIN `next_use_dist` lookahead from the scheduler.
        #[inline]
        pub fn insert_with_lookahead(
            &self,
            key: KvBlockKey,
            mut meta: KvPageMeta,
            next_use_dist: u32,
            handle: &KvTlsHandle<TLS_CAP, MAX_THREADS>,
        ) -> bool {
            if matches!(meta.phase, KvPhase::SharedPrefix) {
                meta.pinned = true;
            }
            let control = control_for_phase(meta, next_use_dist);
            let inserted = self.cache.insert_with_control(key, meta, control, &handle.inner);
            if inserted {
                let shard = &self.phase_shards[handle.inner.shard_idx];
                match meta.phase {
                    KvPhase::SharedPrefix => {
                        shard.prefix_inserts.fetch_add(1, Ordering::Relaxed);
                    }
                    KvPhase::Decode => {
                        shard.decode_inserts.fetch_add(1, Ordering::Relaxed);
                    }
                    KvPhase::PrefillBurst => {
                        shard.burst_inserts.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            inserted
        }

        /// Explicitly pins a shared prefix page (`pin_count >= 1`, non-evictable).
        #[inline]
        pub fn pin_prefix(
            &self,
            key: KvBlockKey,
            mut meta: KvPageMeta,
            handle: &KvTlsHandle<TLS_CAP, MAX_THREADS>,
        ) -> bool {
            meta.phase = KvPhase::SharedPrefix;
            meta.pinned = true;
            self.insert(key, meta, handle)
        }

        /// Increments the non-evictable pin reference count of an active KV page.
        #[inline]
        pub fn pin_page(
            &self,
            key: &KvBlockKey,
            handle: &KvTlsHandle<TLS_CAP, MAX_THREADS>,
        ) -> bool {
            self.cache.pin(key, &handle.inner)
        }

        /// Decrements the pin reference count of a KV page, allowing eviction once `pin_count == 0`.
        #[inline]
        pub fn unpin_page(
            &self,
            key: &KvBlockKey,
            handle: &KvTlsHandle<TLS_CAP, MAX_THREADS>,
        ) -> bool {
            self.cache.unpin(key, &handle.inner)
        }

        /// Updates the Belady MIN next-use lookahead distance for a live KV page.
        #[inline]
        pub fn set_lookahead(
            &self,
            key: &KvBlockKey,
            next_use_dist: u32,
            handle: &KvTlsHandle<TLS_CAP, MAX_THREADS>,
        ) -> bool {
            self.cache.set_lookahead(key, next_use_dist, &handle.inner)
        }

        /// Exact per-set version-validated lookup (`TLS -> Single-Copy Global Set`).
        #[inline]
        pub fn get(
            &self,
            key: &KvBlockKey,
            handle: &KvTlsHandle<TLS_CAP, MAX_THREADS>,
        ) -> Option<KvPageHandle> {
            self.cache
                .get(key, &handle.inner)
                .map(|meta| KvPageHandle { key: *key, meta })
        }

        /// Zero-set-touch L1 snapshot lookup for immutable content-addressed KV blocks,
        /// invalidated in O(1) on `remove`/`clear`.
        #[inline]
        pub fn get_snapshot(
            &self,
            key: &KvBlockKey,
            handle: &KvTlsHandle<TLS_CAP, MAX_THREADS>,
        ) -> Option<KvPageHandle> {
            self.cache
                .get_snapshot(key, &handle.inner)
                .map(|meta| KvPageHandle { key: *key, meta })
        }

        /// Looks up a KV block and verifies strict ownership by `tenant_id`.
        #[inline]
        pub fn get_for_tenant(
            &self,
            tenant_id: u64,
            key: &KvBlockKey,
            handle: &KvTlsHandle<TLS_CAP, MAX_THREADS>,
        ) -> Option<KvPageHandle> {
            let page = self.get(key, handle)?;
            if page.meta.tenant_id == tenant_id {
                Some(page)
            } else {
                None
            }
        }

        /// Linearizable lookup bypassing thread-local L1 cache.
        #[inline]
        pub fn get_consistent(
            &self,
            key: &KvBlockKey,
            handle: &KvTlsHandle<TLS_CAP, MAX_THREADS>,
        ) -> Option<KvPageHandle> {
            self.cache
                .get_consistent(key, &handle.inner)
                .map(|meta| KvPageHandle { key: *key, meta })
        }

        /// Walks a sequence of token blocks for `tenant_id` and `layer_id`, returning the longest
        /// contiguous cached prefix in the prefix tree.
        pub fn match_prefix_chain(
            &self,
            tenant_id: u64,
            token_blocks: &[&[u32]],
            layer_id: u16,
            handle: &KvTlsHandle<TLS_CAP, MAX_THREADS>,
        ) -> Vec<KvPageHandle> {
            let mut matched = Vec::new();
            let mut hasher = PrefixHasher::new(tenant_id);
            for block in token_blocks {
                let (prefix_hash, block_idx) = hasher.push_block(block);
                let key = KvBlockKey::new(prefix_hash, layer_id, block_idx);
                if let Some(page) = self.get_for_tenant(tenant_id, &key, handle) {
                    matched.push(page);
                } else {
                    break;
                }
            }
            matched
        }

        /// Removes `key` globally and invalidates all TLS L1 caches in O(1).
        pub fn remove(&self, key: &KvBlockKey, handle: &KvTlsHandle<TLS_CAP, MAX_THREADS>) -> bool {
            self.cache.remove(key, &handle.inner)
        }

        /// Clears all cached KV pages and invalidates all thread-local L1 caches in O(1).
        pub fn clear(&self) {
            self.cache.clear();
            for shard in &self.phase_shards {
                shard.prefix_inserts.store(0, Ordering::Relaxed);
                shard.decode_inserts.store(0, Ordering::Relaxed);
                shard.burst_inserts.store(0, Ordering::Relaxed);
            }
        }

        #[inline]
        pub fn reclaim_step(&self, budget: usize) -> usize {
            self.cache.reclaim_step(budget)
        }

        pub fn reclaim(&self) -> usize {
            self.cache.reclaim()
        }

        /// Returns aggregated hit, phase-admission, eviction, pin-reject, and reclamation stats.
        pub fn stats(&self) -> KvCacheStats {
            let s = self.cache.stats();
            let mut prefix_inserts = 0u64;
            let mut decode_inserts = 0u64;
            let mut burst_inserts = 0u64;
            for shard in &self.phase_shards {
                prefix_inserts += shard.prefix_inserts.load(Ordering::Relaxed);
                decode_inserts += shard.decode_inserts.load(Ordering::Relaxed);
                burst_inserts += shard.burst_inserts.load(Ordering::Relaxed);
            }
            KvCacheStats {
                tls_hits: s.tls_hits,
                global_hits: s.global_hits,
                misses: s.misses,
                prefix_inserts,
                decode_inserts,
                burst_inserts,
                evictions: s.evictions,
                pin_rejects: s.pin_rejects,
                reclaimed: s.reclaimed,
            }
        }
    }
}

#[cfg(feature = "alloc")]
pub use kv_alloc::{
    DEFAULT_KV_SETS, DEFAULT_KV_WAYS, DefaultPrefixKvCache, KvTlsHandle, PrefixKvCache,
};
