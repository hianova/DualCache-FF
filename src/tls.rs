#[cfg(feature = "alloc")]
use alloc::boxed::Box;
#[cfg(feature = "alloc")]
use alloc::sync::Arc;
#[cfg(feature = "alloc")]
use core::cell::RefCell;
use core::hash::Hash;
#[cfg(feature = "alloc")]
use core::sync::atomic::{AtomicBool, Ordering};

#[cfg(feature = "alloc")]
use no_std_tool::{CachePadded, LocalBatch, OwnedQsbrParticipant, QsbrDomain};
#[cfg(feature = "alloc")]
use core::sync::atomic::AtomicU64;

#[cfg(feature = "alloc")]
use crate::core::engine::CacheStatsSnapshot;
#[cfg(feature = "alloc")]
use crate::core::tiers::boxed_array_with;

/// Periodic refresh mask forcing stale thread-local copies to refresh from global tiers under write skew.
const TLS_REFRESH_MASK: u64 = 255;

#[derive(Clone)]
pub(crate) struct TlsEntry<K, V> {
    pub hash: u64,
    pub key: K,
    pub value: V,
    pub hits: u16,
}

/// Direct-mapped thread-local L1 cache with zero atomic operations.
pub struct TlsCache<K, V, const TLS_CAP: usize> {
    #[cfg(feature = "alloc")]
    slots: Box<[Option<TlsEntry<K, V>>; TLS_CAP]>,
    #[cfg(not(feature = "alloc"))]
    slots: [Option<TlsEntry<K, V>>; TLS_CAP],
    seen_invalidate_epoch: u64,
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
            seen_invalidate_epoch: 0,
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
            seen_invalidate_epoch: 0,
        }
    }

    #[inline(always)]
    const fn index(hash: u64) -> usize {
        (hash as usize) & (TLS_CAP - 1)
    }

    /// Synchronizes against `invalidate_epoch` (triggered on `remove`/`clear`) without clearing on every read.
    #[inline(always)]
    pub fn sync_epoch(&mut self, current_epoch: u64) {
        if self.seen_invalidate_epoch != current_epoch {
            if self.seen_invalidate_epoch != 0 {
                for slot in self.slots.iter_mut() {
                    *slot = None;
                }
            }
            self.seen_invalidate_epoch = current_epoch;
        }
    }

    /// Looks up `(hash, key)` locally without atomics. Periodically forces refresh every `TLS_REFRESH_MASK + 1` ops.
    #[inline(always)]
    pub fn get(&mut self, hash: u64, key: &K, op_count: u64) -> Option<V> {
        let slot = &mut self.slots[Self::index(hash)];
        if (op_count & TLS_REFRESH_MASK) == 0 {
            *slot = None;
            return None;
        }
        if let Some(entry) = slot.as_mut()
            && entry.hash == hash
            && entry.key == *key
        {
            entry.hits = entry.hits.saturating_add(1);
            return Some(entry.value.clone());
        }
        None
    }

    /// Writes `(hash, key, value)` into the direct-mapped L1 slot.
    #[inline(always)]
    pub fn put(&mut self, hash: u64, key: K, value: V) {
        self.slots[Self::index(hash)] = Some(TlsEntry {
            hash,
            key,
            value,
            hits: 1,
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
    pub t0_hits: AtomicU64,
    pub t1_hits: AtomicU64,
    pub t2_hits: AtomicU64,
    pub misses: AtomicU64,
}

#[cfg(feature = "alloc")]
impl StatsShard {
    pub const fn new() -> Self {
        Self {
            tls_hits: AtomicU64::new(0),
            t0_hits: AtomicU64::new(0),
            t1_hits: AtomicU64::new(0),
            t2_hits: AtomicU64::new(0),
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
            out.t0_hits += shard.t0_hits.load(Ordering::Relaxed);
            out.t1_hits += shard.t1_hits.load(Ordering::Relaxed);
            out.t2_hits += shard.t2_hits.load(Ordering::Relaxed);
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

/// Safe RAII per-thread handle owning a QSBR registration, `LocalBatch<64>`, and L1 [`TlsCache`].
///
/// `!Sync` by construction (`RefCell`); dropping automatically returns unused slab indices and
/// marks the thread's QSBR slot offline so reclamation can never stall.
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
