#[cfg(feature = "alloc")]
use alloc::boxed::Box;
#[cfg(feature = "alloc")]
use alloc::sync::Arc;
#[cfg(feature = "alloc")]
use core::cell::RefCell;
use core::hash::Hash;
#[cfg(feature = "alloc")]
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

#[cfg(feature = "alloc")]
use no_std_tool::{CachePadded, LocalBatch, OwnedQsbrParticipant, QsbrDomain};

#[cfg(feature = "alloc")]
use crate::core::engine::CacheStatsSnapshot;
#[cfg(feature = "alloc")]
use crate::core::tiers::boxed_array_with;

#[derive(Clone)]
pub(crate) struct TlsEntry<K, V> {
    pub hash: u64,
    pub epoch: u64,
    pub set_version: u64,
    pub key: K,
    pub value: V,
}

/// Direct-mapped thread-local L1 cache with zero atomic operations and O(1) epoch invalidation.
///
/// Replaces periodic heuristic expiry masks with exact `(epoch, set_version)` coherency
/// validation for deterministic single-copy correctness.
pub struct TlsCache<K, V, const TLS_CAP: usize> {
    #[cfg(feature = "alloc")]
    slots: Box<[Option<TlsEntry<K, V>>; TLS_CAP]>,
    #[cfg(not(feature = "alloc"))]
    slots: [Option<TlsEntry<K, V>>; TLS_CAP],
    current_epoch: u64,
}

impl<K, V, const TLS_CAP: usize> Default for TlsCache<K, V, TLS_CAP>
where
    K: Clone + Eq + Hash,
    V: Clone,
{
    fn default() -> Self {
        Self::new()
    }
}

impl<K, V, const TLS_CAP: usize> TlsCache<K, V, TLS_CAP>
where
    K: Clone + Eq + Hash,
    V: Clone,
{
    /// Creates an empty thread-local L1 cache (`TLS_CAP` must be a power of two).
    #[cfg(not(feature = "alloc"))]
    pub const fn new() -> Self {
        assert!(
            TLS_CAP > 0 && TLS_CAP.is_power_of_two(),
            "TlsCache capacity must be a non-zero power of two"
        );
        Self {
            slots: [const { None }; TLS_CAP],
            current_epoch: 0,
        }
    }

    /// Creates an empty heap-backed thread-local L1 cache (`TLS_CAP` must be a power of two).
    #[cfg(feature = "alloc")]
    pub fn new() -> Self {
        assert!(
            TLS_CAP > 0 && TLS_CAP.is_power_of_two(),
            "TlsCache capacity must be a non-zero power of two"
        );
        Self {
            slots: boxed_array_with(|| None),
            current_epoch: 0,
        }
    }

    #[inline(always)]
    const fn index(hash: u64) -> usize {
        (hash as usize) & (TLS_CAP - 1)
    }

    /// Synchronizes the active invalidation epoch in O(1) with zero full-table clearing.
    #[inline(always)]
    pub fn sync_epoch(&mut self, current_epoch: u64) {
        self.current_epoch = current_epoch;
    }

    /// Exact L1 lookup requiring matching `(current_epoch, current_set_version, hash, key)`.
    ///
    /// Any cross-thread `insert`, `fetch_update`, eviction, `remove`, or `clear` touching this
    /// associative set immediately invalidates the stale TLS slot cleanly.
    #[inline(always)]
    pub fn get_verified(&self, hash: u64, key: &K, current_set_version: u64) -> Option<V> {
        let slot = &self.slots[Self::index(hash)];
        if let Some(entry) = slot.as_ref()
            && entry.epoch == self.current_epoch
            && entry.set_version == current_set_version
            && entry.hash == hash
            && entry.key == *key
        {
            return Some(entry.value.clone());
        }
        None
    }

    /// Zero-set-touch snapshot L1 lookup validated against `remove`/`clear` `current_epoch`.
    #[inline(always)]
    pub fn get_snapshot(&self, hash: u64, key: &K) -> Option<V> {
        let slot = &self.slots[Self::index(hash)];
        if let Some(entry) = slot.as_ref()
            && entry.epoch == self.current_epoch
            && entry.hash == hash
            && entry.key == *key
        {
            return Some(entry.value.clone());
        }
        None
    }

    /// Writes `(hash, set_version, key, value)` into the direct-mapped L1 slot.
    #[inline(always)]
    pub fn put(&mut self, hash: u64, set_version: u64, key: K, value: V) {
        self.slots[Self::index(hash)] = Some(TlsEntry {
            hash,
            epoch: self.current_epoch,
            set_version,
            key,
            value,
        });
    }

    /// Removes `key` from this thread's L1 slot if present.
    #[inline(always)]
    pub fn remove(&mut self, hash: u64, key: &K) {
        let slot = &mut self.slots[Self::index(hash)];
        if let Some(entry) = slot.as_ref()
            && entry.hash == hash
            && entry.key == *key
        {
            *slot = None;
        }
    }

    /// Clears all entries in this thread's L1 cache.
    #[inline]
    pub fn clear(&mut self) {
        for slot in self.slots.iter_mut() {
            *slot = None;
        }
    }
}

/// Per-shard cache-padded atomic counters eliminating cross-core counter ping-pong on hot reads.
#[cfg(feature = "alloc")]
pub(crate) struct StatsShard {
    pub tls_hits: AtomicU64,
    pub global_hits: AtomicU64,
    pub misses: AtomicU64,
}

#[cfg(feature = "alloc")]
impl StatsShard {
    pub const fn new() -> Self {
        Self {
            tls_hits: AtomicU64::new(0),
            global_hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        }
    }
}

#[cfg(feature = "alloc")]
pub(crate) struct SharedStats<const MAX_THREADS: usize> {
    shards: [CachePadded<StatsShard>; MAX_THREADS],
    in_use: [AtomicBool; MAX_THREADS],
    fallback_idx: AtomicU64,
}

#[cfg(feature = "alloc")]
impl<const MAX_THREADS: usize> SharedStats<MAX_THREADS> {
    pub fn new() -> Self {
        Self {
            shards: [const { CachePadded::new(StatsShard::new()) }; MAX_THREADS],
            in_use: [const { AtomicBool::new(false) }; MAX_THREADS],
            fallback_idx: AtomicU64::new(0),
        }
    }

    pub fn claim_shard(&self) -> (usize, bool) {
        for (idx, flag) in self.in_use.iter().enumerate() {
            if flag
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                return (idx, true);
            }
        }
        let fb = (self.fallback_idx.fetch_add(1, Ordering::Relaxed) as usize) % MAX_THREADS;
        (fb, false)
    }

    #[inline(always)]
    pub fn shard(&self, idx: usize) -> &StatsShard {
        &self.shards[idx]
    }

    pub fn aggregate_reads(&self, out: &mut CacheStatsSnapshot) {
        for shard in &self.shards {
            out.tls_hits += shard.tls_hits.load(Ordering::Relaxed);
            out.global_hits += shard.global_hits.load(Ordering::Relaxed);
            out.misses += shard.misses.load(Ordering::Relaxed);
        }
    }
}

/// Trait implemented internally by `DualCacheCore` holder so `TlsHandle` needs zero `unsafe`.
#[cfg(feature = "alloc")]
pub(crate) trait HandleHooks<const M: usize>: Send + Sync {
    fn drain_batch(&self, batch: &mut LocalBatch<16>);
    fn domain(&self) -> &QsbrDomain<M>;
}

#[cfg(feature = "alloc")]
pub(crate) struct TlsInner<K, V, const TLS_CAP: usize, const MAX_THREADS: usize> {
    pub participant: OwnedQsbrParticipant<MAX_THREADS>,
    pub batch: LocalBatch<16>,
    pub cache: TlsCache<K, V, TLS_CAP>,
    pub op_count: u64,
}

/// Safe RAII per-thread handle owning a QSBR registration, `LocalBatch<16>`, and L1 [`TlsCache`].
#[cfg(feature = "alloc")]
pub struct TlsHandle<K, V, const TLS_CAP: usize, const MAX_THREADS: usize>
where
    K: Clone + Eq + Hash + Send + Sync + 'static,
    V: Clone + Send + Sync + 'static,
{
    pub(crate) inner: RefCell<TlsInner<K, V, TLS_CAP, MAX_THREADS>>,
    pub(crate) stats: Arc<SharedStats<MAX_THREADS>>,
    pub(crate) shard_idx: usize,
    pub(crate) shard_owned: bool,
    pub(crate) hooks: Arc<dyn HandleHooks<MAX_THREADS>>,
}

#[cfg(feature = "alloc")]
impl<K, V, const TLS_CAP: usize, const MAX_THREADS: usize> TlsHandle<K, V, TLS_CAP, MAX_THREADS>
where
    K: Clone + Eq + Hash + Send + Sync + 'static,
    V: Clone + Send + Sync + 'static,
{
    pub(crate) fn new(
        participant: OwnedQsbrParticipant<MAX_THREADS>,
        stats: Arc<SharedStats<MAX_THREADS>>,
        hooks: Arc<dyn HandleHooks<MAX_THREADS>>,
    ) -> Self {
        let (shard_idx, shard_owned) = stats.claim_shard();
        Self {
            inner: RefCell::new(TlsInner {
                participant,
                batch: LocalBatch::new(),
                cache: TlsCache::new(),
                op_count: 0,
            }),
            stats,
            shard_idx,
            shard_owned,
            hooks,
        }
    }

    /// Number of L1 thread-local hits recorded by this handle's shard.
    pub fn tls_hits(&self) -> u64 {
        self.stats.shard(self.shard_idx).tls_hits.load(Ordering::Relaxed)
    }

    /// Forces this handle's L1 cache to drop all locally cached entries.
    pub fn clear_local(&self) {
        self.inner.borrow_mut().cache.clear();
    }
}

#[cfg(feature = "alloc")]
impl<K, V, const TLS_CAP: usize, const MAX_THREADS: usize> Drop
    for TlsHandle<K, V, TLS_CAP, MAX_THREADS>
where
    K: Clone + Eq + Hash + Send + Sync + 'static,
    V: Clone + Send + Sync + 'static,
{
    fn drop(&mut self) {
        let state = self.inner.get_mut();
        self.hooks.drain_batch(&mut state.batch);
        if self.shard_owned {
            self.stats.in_use[self.shard_idx].store(false, Ordering::Release);
        }
        let _ = self.hooks.domain().current_epoch();
    }
}
