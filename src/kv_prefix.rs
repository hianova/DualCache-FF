//! Unified-Memory LLM Paged KV-Cache & Prefix Eviction Engine (`TLS -> T0 -> T1 -> T2`).
//!
//! Built strictly with `#![no_std]` and `#![forbid(unsafe_code)]`, wrapping [`DualCacheFF`]
//! with phase-aware admission and pinning:
//! - [`KvPhase::SharedPrefix`] blocks (system prompts, tool schemas, few-shot prefixes) are
//!   pinned into an isolated `TLS -> T0 -> T1 -> T2` prefix hierarchy with a lock-free
//!   64 KB Bloom doorkeeper (`PrefixBloom`) so cold prefill floods never evict hot prefixes.
//! - [`KvPhase::Decode`] blocks follow the standard `TLS -> T0 -> T1 -> T2` promotion path.
//! - [`KvPhase::PrefillBurst`] blocks bypass `TLS` and `T0`/`T1` and admit directly into `T2`
//!   at minimum LFU weight (`hits = 1`), preserving both `SharedPrefix` and hot `Decode` sets.

#[cfg(feature = "alloc")]
use alloc::boxed::Box;
#[cfg(feature = "alloc")]
use alloc::vec::Vec;
use core::hash::Hash;
#[cfg(feature = "alloc")]
use core::sync::atomic::{AtomicU64, Ordering};

#[cfg(feature = "alloc")]
use no_std_tool::CachePadded;

#[cfg(feature = "alloc")]
use crate::core::config::{
    CachePolicy, DEFAULT_MAX_THREADS, DEFAULT_T0_CAP, DEFAULT_T1_CAP, DEFAULT_T2_CAP,
    DEFAULT_TLS_CAP, DEFAULT_TOTAL_CAP, DefaultExponentialPolicy,
};
#[cfg(feature = "alloc")]
use crate::core::tiers::boxed_array_with;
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
///
/// `prefix_hash` chains all ancestor token blocks plus the tenant root seed so shared prefixes
/// across the same tenant collide intentionally onto the same key while distinct tenants remain
/// strictly isolated.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct KvBlockKey {
    pub prefix_hash: u64,
    pub layer_id: u16,
    pub block_idx: u32,
}

impl KvBlockKey {
    /// Constructs a [`KvBlockKey`] from a precomputed prefix hash, transformer layer, and block index.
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
    /// Initializes a prefix chain rooted at `tenant_id` for strict multi-tenant isolation.
    #[inline(always)]
    pub const fn new(tenant_id: u64) -> Self {
        Self {
            hash: KvBlockKey::tenant_root_hash(tenant_id),
            next_block_idx: 0,
        }
    }

    /// Resumes a prefix chain from an existing `parent_hash` and `next_block_idx`.
    #[inline(always)]
    pub const fn from_parent(parent_hash: u64, next_block_idx: u32) -> Self {
        Self {
            hash: parent_hash,
            next_block_idx,
        }
    }

    /// Appends one token block to the prefix chain and returns `(prefix_hash, block_idx)`.
    #[inline]
    pub fn push_block(&mut self, tokens: &[u32]) -> (u64, u32) {
        let idx = self.next_block_idx;
        self.hash = KvBlockKey::extend_prefix_hash(self.hash, tokens);
        self.next_block_idx = idx.saturating_add(1);
        (self.hash, idx)
    }

    /// Builds a [`KvBlockKey`] for the most recently pushed block at `layer_id`.
    #[inline(always)]
    pub const fn key_for_layer(&self, layer_id: u16, block_idx: u32) -> KvBlockKey {
        KvBlockKey::new(self.hash, layer_id, block_idx)
    }

    /// Returns the current rolling prefix hash.
    #[inline(always)]
    pub const fn current_hash(&self) -> u64 {
        self.hash
    }

    /// Returns the number of blocks pushed so far.
    #[inline(always)]
    pub const fn block_count(&self) -> u32 {
        self.next_block_idx
    }
}

/// Inference phase controlling admission tier and eviction/scan-resistance behavior.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum KvPhase {
    /// Shared system prompt, tool-schema, or few-shot prefix block (pinned against burst eviction).
    SharedPrefix = 0,
    /// Cold one-shot prefill burst block (T2-only scan-resistant admission; bypasses TLS).
    PrefillBurst = 1,
    /// Active streaming decode block (`TLS -> T0 -> T1 -> T2` promotion).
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
    /// Creates metadata for a unified-memory KV page.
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

    /// Sets the page reuse generation tag.
    #[inline(always)]
    pub const fn with_generation(mut self, generation: u32) -> Self {
        self.generation = generation;
        self
    }

    /// Sets the parent prefix hash in the radix/prefix tree.
    #[inline(always)]
    pub const fn with_parent_hash(mut self, parent_hash: u64) -> Self {
        self.parent_hash = parent_hash;
        self
    }

    /// Explicitly sets whether this page is phase-pinned.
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
    /// Returns the physical page ID in the unified-memory KV pool.
    #[inline(always)]
    pub const fn page_id(&self) -> u32 {
        self.meta.page_id
    }

    /// Returns the page generation tag.
    #[inline(always)]
    pub const fn generation(&self) -> u32 {
        self.meta.generation
    }

    /// Returns the owning tenant identifier.
    #[inline(always)]
    pub const fn tenant_id(&self) -> u64 {
        self.meta.tenant_id
    }

    /// Returns the byte offset inside the unified-memory buffer.
    #[inline(always)]
    pub const fn unified_offset(&self) -> u64 {
        self.meta.unified_offset
    }

    /// Returns the number of valid tokens stored on this page.
    #[inline(always)]
    pub const fn token_count(&self) -> u16 {
        self.meta.token_count
    }

    /// Returns the page's admission phase.
    #[inline(always)]
    pub const fn phase(&self) -> KvPhase {
        self.meta.phase
    }

    /// Returns `true` if this page is pinned in the shared-prefix tier.
    #[inline(always)]
    pub const fn is_pinned(&self) -> bool {
        self.meta.pinned
    }
}

/// Aggregated statistics across the shared-prefix tier, streaming tier, and phase counters.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct KvCacheStats {
    pub tls_hits: u64,
    pub t0_hits: u64,
    pub t1_hits: u64,
    pub t2_hits: u64,
    pub prefix_hits: u64,
    pub stream_hits: u64,
    pub misses: u64,
    pub prefix_inserts: u64,
    pub decode_inserts: u64,
    pub burst_inserts: u64,
    pub promotions: u64,
    pub evictions: u64,
    pub reclaimed: u64,
}

impl KvCacheStats {
    /// Total read hits across all tiers (`TLS + T0 + T1 + T2`).
    #[inline(always)]
    pub const fn total_hits(&self) -> u64 {
        self.tls_hits + self.t0_hits + self.t1_hits + self.t2_hits
    }

    /// Overall read hit rate in `[0.0, 1.0]`.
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

    const PREFIX_BLOOM_WORDS: usize = 8192;

    #[inline(always)]
    const fn bloom_word_and_mask(key: &KvBlockKey) -> (usize, u64) {
        let h = mix64(
            key.prefix_hash
                ^ (key.layer_id as u64).wrapping_mul(SPLITMIX_GAMMA)
                ^ (key.block_idx as u64).wrapping_mul(SPLITMIX_M1),
        );
        let word = (h as usize) & (PREFIX_BLOOM_WORDS - 1);
        let b0 = (h >> 13) & 63;
        let b1 = (h >> 19) & 63;
        (word, (1u64 << b0) | (1u64 << b1))
    }

    struct PrefixBloom {
        words: Box<[AtomicU64; PREFIX_BLOOM_WORDS]>,
    }

    impl PrefixBloom {
        fn new() -> Self {
            Self {
                words: boxed_array_with(|| AtomicU64::new(0)),
            }
        }

        #[inline(always)]
        fn mark(&self, key: &KvBlockKey) {
            let (word, mask) = bloom_word_and_mask(key);
            self.words[word].fetch_or(mask, Ordering::Release);
        }

        #[inline(always)]
        fn might_contain(&self, key: &KvBlockKey) -> bool {
            let (word, mask) = bloom_word_and_mask(key);
            (self.words[word].load(Ordering::Acquire) & mask) == mask
        }

        fn clear(&self) {
            for w in self.words.iter() {
                w.store(0, Ordering::Release);
            }
        }
    }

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

    /// Per-thread RAII handle for [`PrefixKvCache`] holding isolated L1 TLS caches and QSBR slots.
    pub struct KvTlsHandle<
        const TLS_CAP: usize = DEFAULT_TLS_CAP,
        const MAX_THREADS: usize = DEFAULT_MAX_THREADS,
    > {
        prefix: TlsHandle<KvBlockKey, KvPageMeta, TLS_CAP, MAX_THREADS>,
        stream: TlsHandle<KvBlockKey, KvPageMeta, TLS_CAP, MAX_THREADS>,
    }

    impl<const TLS_CAP: usize, const MAX_THREADS: usize> KvTlsHandle<TLS_CAP, MAX_THREADS> {
        /// Total thread-local L1 cache hits observed by this handle.
        pub fn tls_hits(&self) -> u64 {
            self.prefix.tls_hits() + self.stream.tls_hits()
        }

        /// Clears both the prefix and streaming thread-local L1 caches for this thread.
        pub fn clear_local(&self) {
            self.prefix.clear_local();
            self.stream.clear_local();
        }
    }

    /// Default prefix tier T0 capacity.
    pub const DEFAULT_PREFIX_T0_CAP: usize = 4_096;
    /// Default prefix tier T1 capacity.
    pub const DEFAULT_PREFIX_T1_CAP: usize = 8_192;
    /// Default prefix tier T2 capacity.
    pub const DEFAULT_PREFIX_T2_CAP: usize = 32_768;
    /// Default prefix slab backing capacity.
    pub const DEFAULT_PREFIX_TOTAL_CAP: usize = 65_536;

    /// Phase-aware unified-memory LLM paged KV-cache wrapping [`DualCacheFF`] (`TLS -> T0 -> T1 -> T2`).
    pub struct PrefixKvCache<
        P: CachePolicy + Send + Sync + 'static = DefaultExponentialPolicy,
        const PREFIX_T0_CAP: usize = DEFAULT_PREFIX_T0_CAP,
        const PREFIX_T1_CAP: usize = DEFAULT_PREFIX_T1_CAP,
        const PREFIX_T2_CAP: usize = DEFAULT_PREFIX_T2_CAP,
        const STREAM_T0_CAP: usize = DEFAULT_T0_CAP,
        const STREAM_T1_CAP: usize = DEFAULT_T1_CAP,
        const STREAM_T2_CAP: usize = DEFAULT_T2_CAP,
        const TLS_CAP: usize = DEFAULT_TLS_CAP,
        const PREFIX_TOTAL_CAP: usize = DEFAULT_PREFIX_TOTAL_CAP,
        const STREAM_TOTAL_CAP: usize = DEFAULT_TOTAL_CAP,
        const MAX_THREADS: usize = DEFAULT_MAX_THREADS,
    > {
        prefix_cache: DualCacheFF<
            KvBlockKey,
            KvPageMeta,
            P,
            PREFIX_T0_CAP,
            PREFIX_T1_CAP,
            PREFIX_T2_CAP,
            TLS_CAP,
            PREFIX_TOTAL_CAP,
            MAX_THREADS,
        >,
        stream_cache: DualCacheFF<
            KvBlockKey,
            KvPageMeta,
            P,
            STREAM_T0_CAP,
            STREAM_T1_CAP,
            STREAM_T2_CAP,
            TLS_CAP,
            STREAM_TOTAL_CAP,
            MAX_THREADS,
        >,
        prefix_bloom: PrefixBloom,
        phase_shards: [CachePadded<PhaseShard>; MAX_THREADS],
    }

    /// Convenience alias for [`PrefixKvCache`] using default capacities and [`DefaultExponentialPolicy`].
    pub type DefaultPrefixKvCache = PrefixKvCache;

    impl<
        P: CachePolicy + Send + Sync + 'static,
        const PREFIX_T0_CAP: usize,
        const PREFIX_T1_CAP: usize,
        const PREFIX_T2_CAP: usize,
        const STREAM_T0_CAP: usize,
        const STREAM_T1_CAP: usize,
        const STREAM_T2_CAP: usize,
        const TLS_CAP: usize,
        const PREFIX_TOTAL_CAP: usize,
        const STREAM_TOTAL_CAP: usize,
        const MAX_THREADS: usize,
    > Default
        for PrefixKvCache<
            P,
            PREFIX_T0_CAP,
            PREFIX_T1_CAP,
            PREFIX_T2_CAP,
            STREAM_T0_CAP,
            STREAM_T1_CAP,
            STREAM_T2_CAP,
            TLS_CAP,
            PREFIX_TOTAL_CAP,
            STREAM_TOTAL_CAP,
            MAX_THREADS,
        >
    {
        fn default() -> Self {
            Self::new()
        }
    }

    impl<
        P: CachePolicy + Send + Sync + 'static,
        const PREFIX_T0_CAP: usize,
        const PREFIX_T1_CAP: usize,
        const PREFIX_T2_CAP: usize,
        const STREAM_T0_CAP: usize,
        const STREAM_T1_CAP: usize,
        const STREAM_T2_CAP: usize,
        const TLS_CAP: usize,
        const PREFIX_TOTAL_CAP: usize,
        const STREAM_TOTAL_CAP: usize,
        const MAX_THREADS: usize,
    >
        PrefixKvCache<
            P,
            PREFIX_T0_CAP,
            PREFIX_T1_CAP,
            PREFIX_T2_CAP,
            STREAM_T0_CAP,
            STREAM_T1_CAP,
            STREAM_T2_CAP,
            TLS_CAP,
            PREFIX_TOTAL_CAP,
            STREAM_TOTAL_CAP,
            MAX_THREADS,
        >
    {
        /// Creates a new phase-aware [`PrefixKvCache`] with inline bounded QSBR reclamation.
        pub fn new() -> Self {
            Self {
                prefix_cache: DualCacheFF::new(),
                stream_cache: DualCacheFF::new(),
                prefix_bloom: PrefixBloom::new(),
                phase_shards: [const { CachePadded::new(PhaseShard::new()) }; MAX_THREADS],
            }
        }

        /// Creates a new [`PrefixKvCache`] with background QSBR reclamation daemons enabled.
        #[cfg(feature = "daemon")]
        pub fn new_with_daemon() -> Self {
            Self {
                prefix_cache: DualCacheFF::new_with_daemon(),
                stream_cache: DualCacheFF::new_with_daemon(),
                prefix_bloom: PrefixBloom::new(),
                phase_shards: [const { CachePadded::new(PhaseShard::new()) }; MAX_THREADS],
            }
        }

        /// Starts background QSBR reclamation daemons on both tiers if not already running.
        #[cfg(feature = "daemon")]
        pub fn start_daemon(&self) {
            self.prefix_cache.start_daemon();
            self.stream_cache.start_daemon();
        }

        /// Stops background QSBR reclamation daemons cleanly.
        #[cfg(feature = "daemon")]
        pub fn stop_daemon(&self) {
            self.prefix_cache.stop_daemon();
            self.stream_cache.stop_daemon();
        }

        /// Registers the calling thread and returns a [`KvTlsHandle`].
        ///
        /// Panics if more than `MAX_THREADS` handles are simultaneously alive.
        pub fn register_thread(&self) -> KvTlsHandle<TLS_CAP, MAX_THREADS> {
            self.try_register_thread()
                .expect("PrefixKvCache MAX_THREADS worker slots exhausted")
        }

        /// Fallibly registers a worker thread, returning `None` if all `MAX_THREADS` slots are busy.
        pub fn try_register_thread(&self) -> Option<KvTlsHandle<TLS_CAP, MAX_THREADS>> {
            let prefix = self.prefix_cache.try_register_thread()?;
            let stream = self.stream_cache.try_register_thread()?;
            Some(KvTlsHandle { prefix, stream })
        }

        /// Inserts or updates a KV page using phase-aware admission (`SharedPrefix`, `Decode`, or `PrefillBurst`).
        #[inline]
        pub fn insert(
            &self,
            key: KvBlockKey,
            mut meta: KvPageMeta,
            handle: &KvTlsHandle<TLS_CAP, MAX_THREADS>,
        ) {
            let shard = &self.phase_shards[handle.stream.shard_idx];
            match meta.phase {
                KvPhase::SharedPrefix => {
                    meta.pinned = true;
                    self.prefix_cache.insert(key, meta, &handle.prefix);
                    self.prefix_bloom.mark(&key);
                    shard.prefix_inserts.fetch_add(1, Ordering::Relaxed);
                }
                KvPhase::Decode => {
                    self.stream_cache.insert(key, meta, &handle.stream);
                    shard.decode_inserts.fetch_add(1, Ordering::Relaxed);
                }
                KvPhase::PrefillBurst => {
                    // Cold prefill bursts admit directly into T2 with LFU weight=1 and bypass
                    // TLS L1 + prefix_cache so hot shared prefixes and active decode blocks survive.
                    let hash = self.stream_cache.core().hash_key(&key);
                    let op_count = {
                        let mut state = handle.stream.inner.borrow_mut();
                        state.op_count = state.op_count.wrapping_add(1);
                        let state_ref = &mut *state;
                        state_ref.cache.remove(hash, &key);
                        let _ = self.stream_cache.core().put(
                            hash,
                            key,
                            meta,
                            handle.stream.hooks.domain(),
                            &mut state_ref.participant,
                            Some(&mut state_ref.batch),
                        );
                        state_ref.op_count
                    };
                    if (op_count & 63) == 0 {
                        let _ = self.stream_cache.reclaim_step(256);
                    }
                    shard.burst_inserts.fetch_add(1, Ordering::Relaxed);
                }
            }
        }

        /// Pins a shared system-prompt or tool-schema prefix page into the isolated prefix tier.
        #[inline]
        pub fn pin_prefix(
            &self,
            key: KvBlockKey,
            mut meta: KvPageMeta,
            handle: &KvTlsHandle<TLS_CAP, MAX_THREADS>,
        ) {
            meta.phase = KvPhase::SharedPrefix;
            meta.pinned = true;
            self.insert(key, meta, handle);
        }

        /// Looks up a KV block across the shared-prefix tier and streaming tier (`TLS -> T0 -> T1 -> T2`).
        #[inline]
        pub fn get(
            &self,
            key: &KvBlockKey,
            handle: &KvTlsHandle<TLS_CAP, MAX_THREADS>,
        ) -> Option<KvPageHandle> {
            if self.prefix_bloom.might_contain(key)
                && let Some(meta) = self.prefix_cache.get(key, &handle.prefix)
            {
                return Some(KvPageHandle { key: *key, meta });
            }
            self.stream_cache
                .get(key, &handle.stream)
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

        /// Linearizable lookup bypassing thread-local L1 caches (`T0 -> T1 -> T2` directly).
        #[inline]
        pub fn get_consistent(
            &self,
            key: &KvBlockKey,
            handle: &KvTlsHandle<TLS_CAP, MAX_THREADS>,
        ) -> Option<KvPageHandle> {
            if self.prefix_bloom.might_contain(key)
                && let Some(meta) = self.prefix_cache.get_consistent(key, &handle.prefix)
            {
                return Some(KvPageHandle { key: *key, meta });
            }
            self.stream_cache
                .get_consistent(key, &handle.stream)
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

        /// Removes `key` from both the shared-prefix and streaming tiers and invalidates TLS caches.
        pub fn remove(&self, key: &KvBlockKey, handle: &KvTlsHandle<TLS_CAP, MAX_THREADS>) -> bool {
            let r_prefix = if self.prefix_bloom.might_contain(key) {
                self.prefix_cache.remove(key, &handle.prefix)
            } else {
                false
            };
            let r_stream = self.stream_cache.remove(key, &handle.stream);
            r_prefix || r_stream
        }

        /// Clears all cached KV pages and invalidates all thread-local L1 caches.
        pub fn clear(&self) {
            self.prefix_cache.clear();
            self.stream_cache.clear();
            self.prefix_bloom.clear();
            for shard in &self.phase_shards {
                shard.prefix_inserts.store(0, Ordering::Relaxed);
                shard.decode_inserts.store(0, Ordering::Relaxed);
                shard.burst_inserts.store(0, Ordering::Relaxed);
            }
        }

        /// Performs a bounded cooperative QSBR reclamation step across both tiers.
        #[inline]
        pub fn reclaim_step(&self, budget: usize) -> usize {
            self.prefix_cache.reclaim_step(budget) + self.stream_cache.reclaim_step(budget)
        }

        /// Advances epochs and reclaims all retired slab entries across both tiers.
        pub fn reclaim(&self) -> usize {
            self.prefix_cache.reclaim() + self.stream_cache.reclaim()
        }

        /// Returns aggregated hit, phase-admission, promotion, eviction, and reclamation statistics.
        pub fn stats(&self) -> KvCacheStats {
            let p = self.prefix_cache.stats();
            let s = self.stream_cache.stats();
            let mut prefix_inserts = 0u64;
            let mut decode_inserts = 0u64;
            let mut burst_inserts = 0u64;
            for shard in &self.phase_shards {
                prefix_inserts += shard.prefix_inserts.load(Ordering::Relaxed);
                decode_inserts += shard.decode_inserts.load(Ordering::Relaxed);
                burst_inserts += shard.burst_inserts.load(Ordering::Relaxed);
            }
            KvCacheStats {
                tls_hits: p.tls_hits + s.tls_hits,
                t0_hits: p.t0_hits + s.t0_hits,
                t1_hits: p.t1_hits + s.t1_hits,
                t2_hits: p.t2_hits + s.t2_hits,
                prefix_hits: p.total_hits(),
                stream_hits: s.total_hits(),
                misses: s.misses,
                prefix_inserts,
                decode_inserts,
                burst_inserts,
                promotions: p.promotions + s.promotions,
                evictions: p.evictions + s.evictions,
                reclaimed: p.reclaimed + s.reclaimed,
            }
        }
    }
}

#[cfg(feature = "alloc")]
pub use kv_alloc::{
    DEFAULT_PREFIX_T0_CAP, DEFAULT_PREFIX_T1_CAP, DEFAULT_PREFIX_T2_CAP, DEFAULT_PREFIX_TOTAL_CAP,
    DefaultPrefixKvCache, KvTlsHandle, PrefixKvCache,
};
