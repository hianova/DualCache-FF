#![no_std]
#![forbid(unsafe_code)]
//! `dualcache-ff` v5 — Zero-heuristic deterministic single-copy concurrent cache.
//!
//! Built strictly with `#![forbid(unsafe_code)]`, delegating QSBR epoch reclamation,
//! `128B`/`64B` cache-line alignment, and ABA-tagged slab storage to `no_std_tool`.
//!
//! Eliminates all ad-hoc heuristics (multi-tier copy promotion, arbitrary thresholds,
//! decaying LFU counters, periodic TLS expiry masks, saturating filters) in favor of:
//! - **Single-Copy Set-Associative Table** (`SetTable<SETS, WAYS>`)
//! - **Read-Silent 1-bit Per-Set CLOCK/SIEVE** for unknown workloads (`0` steady-state write traffic)
//! - **Explicit Structural Control (`EntryControl`)**: hard non-evictable pin refcounts,
//!   priority-monotone admission guards, and exact Belady MIN lookahead (`next_use_dist`)
//! - **Per-Set Version-Validated L1 TLS** for zero-stale exact reads
//! - **v5 Structural Primitives**:
//!   - [`radix`]: Multi-tenant RadixAttention prefix tree with ancestor non-eviction pinning
//!   - [`timer_wheel`]: Bare-metal 2-level hierarchical hashed timer wheel & [`TtlDualCache`]
//!   - [`cold_tier`]: Zero-alloc lossless bit-packed / Gorilla float / symmetric INT4-INT8 cold-tier codecs

#[cfg(feature = "alloc")]
extern crate alloc;
#[cfg(feature = "std")]
extern crate std;

pub mod cold_tier;
pub mod core;
pub mod kv_prefix;
pub mod radix;
pub mod timer_wheel;
pub mod tls;

#[cfg(feature = "daemon")]
pub mod daemon;

pub use crate::cold_tier::{
    QuantBits, abs_f32, bit_packed_byte_len, dequantize_scalar_sym, frame_of_reference_width,
    minimal_bit_width, quantize_error_bound, quantize_scale, quantize_scalar_sym,
    slice_max_abs_f32, slice_min_max_u64, unpack_u64_from_bytes,
};
pub use crate::core::config::{
    DEFAULT_MAX_THREADS, DEFAULT_SETS, DEFAULT_TLS_CAP, DEFAULT_TOTAL_CAP, DEFAULT_WAYS,
    EntryControl, MAX_LOOKAHEAD_DIST, MAX_PRIORITY,
};
pub use crate::core::engine::{CacheEntry, CacheStatsSnapshot, DualCacheCore, PinSource};
pub use crate::core::policy::{VictimDecision, select_victim_in_set};
pub use crate::kv_prefix::{KvBlockKey, KvCacheStats, KvPageHandle, KvPageMeta, KvPhase, PrefixHasher};
pub use crate::radix::{
    RadixNode, RadixNodeId, attach_child_ref, attach_pin, can_evict_node, detach_child_ref,
    detach_pin,
};
pub use crate::timer_wheel::{
    DEFAULT_L0_BUCKETS, DEFAULT_L1_BUCKETS, FixedTimerWheel, TimerToken, is_deadline_eligible,
    is_token_generation_live,
};
pub use crate::tls::TlsCache;

#[cfg(feature = "alloc")]
pub use crate::cold_tier::{
    BitPackedU64Page, ColdPage, ColdTierStats, ColdTierStore, ColdValue, KvInt4PageData,
    KvInt8PageData, LosslessFloat32Page, LosslessFloatPage, QuantizedKvPage,
};
#[cfg(feature = "alloc")]
pub use crate::kv_prefix::{DefaultPrefixKvCache, KvTlsHandle, PrefixKvCache};
#[cfg(feature = "alloc")]
pub use crate::radix::{PrefixMatch, RadixPrefixTree};
#[cfg(feature = "alloc")]
pub use crate::timer_wheel::{TimerWheel, TtlDualCache, TtlTlsHandle, TtlValue, WheelToken};
#[cfg(feature = "alloc")]
pub use crate::tls::TlsHandle;

#[cfg(feature = "std")]
pub use crate::radix::{DefaultRadixKvCache, RadixKvCache};

#[cfg(feature = "alloc")]
mod ff_alloc {
    use alloc::sync::Arc;
    use core::hash::Hash;
    use core::sync::atomic::{AtomicBool, Ordering};
    #[cfg(feature = "daemon")]
    use core::sync::atomic::AtomicU64;

    #[cfg(feature = "daemon")]
    use std::sync::Mutex;
    #[cfg(feature = "daemon")]
    use std::thread::Thread;

    #[cfg(feature = "daemon")]
    use no_std_tool::{SlotHandle, TaggedSlab};
    use no_std_tool::{LocalSlabPool, QsbrDomain};

    use crate::core::config::{
        DEFAULT_MAX_THREADS, DEFAULT_SETS, DEFAULT_TLS_CAP, DEFAULT_TOTAL_CAP, DEFAULT_WAYS,
        EntryControl,
    };
    use crate::core::engine::{CacheStatsSnapshot, DualCacheCore};
    use crate::tls::{HandleHooks, SharedStats, TlsHandle, TlsInner};

    #[cfg(feature = "daemon")]
    use crate::daemon::CacheDaemon;

    struct CacheAnchor<
        K,
        V,
        const SETS: usize,
        const WAYS: usize,
        const TOTAL_CAP: usize,
        const MAX_THREADS: usize,
    > {
        core: DualCacheCore<K, V, SETS, WAYS, TOTAL_CAP>,
        domain: Arc<QsbrDomain<MAX_THREADS>>,
    }

    impl<
        K,
        V,
        const SETS: usize,
        const WAYS: usize,
        const TOTAL_CAP: usize,
        const MAX_THREADS: usize,
    > HandleHooks<MAX_THREADS> for CacheAnchor<K, V, SETS, WAYS, TOTAL_CAP, MAX_THREADS>
    where
        K: Clone + Eq + Hash + Send + Sync + 'static,
        V: Clone + Send + Sync + 'static,
    {
        fn drain_pool_on_drop(&self, pool: &mut LocalSlabPool<256, 256>) {
            self.core.slab().drain_pool_on_drop(pool);
        }

        fn domain(&self) -> &QsbrDomain<MAX_THREADS> {
            &self.domain
        }
    }

    /// Ergonomic zero-heuristic single-copy concurrent cache with version-validated L1 TLS,
    /// wait-free read-silent global sets, explicit pin/priority/Belady controls, and optional
    /// background QSBR daemon.
    pub struct DualCacheFF<
        K,
        V,
        const SETS: usize = DEFAULT_SETS,
        const WAYS: usize = DEFAULT_WAYS,
        const TLS_CAP: usize = DEFAULT_TLS_CAP,
        const TOTAL_CAP: usize = DEFAULT_TOTAL_CAP,
        const MAX_THREADS: usize = DEFAULT_MAX_THREADS,
    > {
        anchor: Arc<CacheAnchor<K, V, SETS, WAYS, TOTAL_CAP, MAX_THREADS>>,
        stats: Arc<SharedStats<MAX_THREADS>>,
        reclaim_lock: AtomicBool,
        #[cfg(feature = "daemon")]
        daemon: Mutex<Option<CacheDaemon>>,
        #[cfg(feature = "daemon")]
        daemon_active: AtomicBool,
        #[cfg(feature = "daemon")]
        daemon_pending: Arc<AtomicBool>,
        #[cfg(feature = "daemon")]
        daemon_wakeups: Arc<AtomicU64>,
        #[cfg(feature = "daemon")]
        daemon_thread_slab: TaggedSlab<Thread, 32>,
        #[cfg(feature = "daemon")]
        daemon_thread_handle: AtomicU64,
    }

    impl<
        K,
        V,
        const SETS: usize,
        const WAYS: usize,
        const TLS_CAP: usize,
        const TOTAL_CAP: usize,
        const MAX_THREADS: usize,
    > Default for DualCacheFF<K, V, SETS, WAYS, TLS_CAP, TOTAL_CAP, MAX_THREADS>
    where
        K: Clone + Eq + Hash + Send + Sync + 'static,
        V: Clone + Send + Sync + 'static,
    {
        fn default() -> Self {
            Self::new()
        }
    }

    impl<
        K,
        V,
        const SETS: usize,
        const WAYS: usize,
        const TLS_CAP: usize,
        const TOTAL_CAP: usize,
        const MAX_THREADS: usize,
    > DualCacheFF<K, V, SETS, WAYS, TLS_CAP, TOTAL_CAP, MAX_THREADS>
    where
        K: Clone + Eq + Hash + Send + Sync + 'static,
        V: Clone + Send + Sync + 'static,
    {
        /// Creates a new `DualCacheFF` with inline periodic QSBR reclamation on write paths.
        pub fn new() -> Self {
            let core = DualCacheCore::new();
            let domain = Arc::new(QsbrDomain::new());
            let _ = core.slab().bind_domain(&domain);
            Self {
                anchor: Arc::new(CacheAnchor { core, domain }),
                stats: Arc::new(SharedStats::new()),
                reclaim_lock: AtomicBool::new(false),
                #[cfg(feature = "daemon")]
                daemon: Mutex::new(None),
                #[cfg(feature = "daemon")]
                daemon_active: AtomicBool::new(false),
                #[cfg(feature = "daemon")]
                daemon_pending: Arc::new(AtomicBool::new(false)),
                #[cfg(feature = "daemon")]
                daemon_wakeups: Arc::new(AtomicU64::new(0)),
                #[cfg(feature = "daemon")]
                daemon_thread_slab: TaggedSlab::new(),
                #[cfg(feature = "daemon")]
                daemon_thread_handle: AtomicU64::new(SlotHandle::EMPTY_RAW),
            }
        }

        /// Creates a new `DualCacheFF` with the event-driven QSBR reclamation daemon enabled.
        #[cfg(feature = "daemon")]
        pub fn new_with_daemon() -> Self {
            let cache = Self::new();
            cache.start_daemon();
            cache
        }

        /// Starts the event-driven QSBR reclamation daemon if not already running.
        #[cfg(feature = "daemon")]
        pub fn start_daemon(&self) {
            let mut guard = match self.daemon.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            if guard.is_some() {
                return;
            }
            self.daemon_pending.store(false, Ordering::Release);
            let _ = self
                .daemon_thread_slab
                .reclaim_scan(&self.anchor.domain, 0, 32);
            let anchor = Arc::clone(&self.anchor);
            let daemon = CacheDaemon::spawn_with_wakeups(
                Arc::clone(&self.daemon_pending),
                Arc::clone(&self.daemon_wakeups),
                move || {
                    let _ = anchor.domain.advance_epoch();
                    let _ = anchor.core.reclaim_step(&anchor.domain, 512);
                },
            );
            if let Some(sh) = self.daemon_thread_slab.alloc(daemon.thread().clone()) {
                self.daemon_thread_handle
                    .store(sh.to_u64(), Ordering::Release);
            }
            *guard = Some(daemon);
            self.daemon_active.store(true, Ordering::Release);
        }

        /// Number of event wakeups executed by the background daemon (0 when idle).
        #[cfg(feature = "daemon")]
        pub fn daemon_wakeups(&self) -> u64 {
            self.daemon_wakeups.load(Ordering::Acquire)
        }

        /// Stops and joins the background daemon thread cleanly.
        #[cfg(feature = "daemon")]
        pub fn stop_daemon(&self) {
            self.daemon_active.store(false, Ordering::Release);
            let old = self
                .daemon_thread_handle
                .swap(SlotHandle::EMPTY_RAW, Ordering::AcqRel);
            if let Some(sh) = SlotHandle::from_u64(old) {
                let _ = self.daemon_thread_slab.retire(sh, &self.anchor.domain);
            }
            let mut guard = match self.daemon.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            if let Some(mut d) = guard.take() {
                d.stop();
            }
            let _ = self
                .daemon_thread_slab
                .reclaim_scan(&self.anchor.domain, 0, 32);
        }

        /// Registers the calling thread with the cache's QSBR domain and returns its [`TlsHandle`].
        pub fn register_thread(&self) -> TlsHandle<K, V, TLS_CAP, MAX_THREADS> {
            self.try_register_thread()
                .expect("DualCacheFF MAX_THREADS worker slots exhausted")
        }

        /// Fallibly registers a worker thread, returning `None` if all `MAX_THREADS` slots are busy.
        pub fn try_register_thread(&self) -> Option<TlsHandle<K, V, TLS_CAP, MAX_THREADS>> {
            let participant = QsbrDomain::register_arc(Arc::clone(&self.anchor.domain))?;
            Some(TlsHandle::new(
                participant,
                Arc::clone(&self.stats),
                Arc::clone(&self.anchor) as Arc<dyn HandleHooks<MAX_THREADS>>,
            ))
        }

        /// Exact per-set version-validated lookup (`TLS -> Global`).
        ///
        /// Guarantees zero stale reads across concurrent writes, removals, and clears without any
        /// periodic expiry heuristics.
        #[inline]
        pub fn get(&self, key: &K, handle: &TlsHandle<K, V, TLS_CAP, MAX_THREADS>) -> Option<V> {
            let hash = self.anchor.core.hash_key(key);
            let inv_epoch = self.anchor.core.invalidate_epoch();
            let set_ver = self.anchor.core.set_version(hash);
            let shard = self.stats.shard(handle.shard_idx);
            let mut state = handle.inner.borrow_mut();
            state.op_count = state.op_count.wrapping_add(1);
            state.cache.sync_epoch(inv_epoch);

            if let Some(val) = state.cache.get_verified(hash, key, set_ver) {
                state.tls_hits += 1;
                state.maybe_flush_counters(shard);
                return Some(val);
            }

            let state_ref = &mut *state;
            let res = self.anchor.core.get_global_with(
                hash,
                key,
                &mut state_ref.participant,
                Some(set_ver),
                |v, was_visited| {
                    let cloned = v.clone();
                    let tls_val = if was_visited {
                        Some(cloned.clone())
                    } else {
                        None
                    };
                    (cloned, tls_val)
                },
            );
            if let Some(((val, tls_val), ver, _)) = res {
                state_ref.global_hits += 1;
                if let Some(tv) = tls_val {
                    state_ref.cache.put(hash, ver, key.clone(), tv);
                }
                state_ref.maybe_flush_counters(shard);
                Some(val)
            } else {
                state_ref.misses += 1;
                state_ref.maybe_flush_counters(shard);
                None
            }
        }

        /// Zero-clone exact per-set version-validated lookup invoking `f(&value)` in-place.
        #[inline]
        pub fn get_with<F, R>(
            &self,
            key: &K,
            handle: &TlsHandle<K, V, TLS_CAP, MAX_THREADS>,
            f: F,
        ) -> Option<R>
        where
            F: FnOnce(&V) -> R,
        {
            let hash = self.anchor.core.hash_key(key);
            let inv_epoch = self.anchor.core.invalidate_epoch();
            let set_ver = self.anchor.core.set_version(hash);
            let shard = self.stats.shard(handle.shard_idx);
            let mut state = handle.inner.borrow_mut();
            state.op_count = state.op_count.wrapping_add(1);
            state.cache.sync_epoch(inv_epoch);

            if let Some(val_ref) = state.cache.get_verified_ref(hash, key, set_ver) {
                let out = f(val_ref);
                state.tls_hits += 1;
                state.maybe_flush_counters(shard);
                return Some(out);
            }

            let state_ref = &mut *state;
            let res = self.anchor.core.get_global_with(
                hash,
                key,
                &mut state_ref.participant,
                Some(set_ver),
                |v, was_visited| {
                    let out = f(v);
                    let tls_val = if was_visited { Some(v.clone()) } else { None };
                    (out, tls_val)
                },
            );
            if let Some(((out, tls_val), ver, _)) = res {
                state_ref.global_hits += 1;
                if let Some(tv) = tls_val {
                    state_ref.cache.put(hash, ver, key.clone(), tv);
                }
                state_ref.maybe_flush_counters(shard);
                Some(out)
            } else {
                state_ref.misses += 1;
                state_ref.maybe_flush_counters(shard);
                None
            }
        }

        /// Explicit zero-set-touch snapshot lookup for immutable content-addressed keys,
        /// invalidated on `remove`/`clear` via `invalidate_epoch`.
        #[inline]
        pub fn get_snapshot(
            &self,
            key: &K,
            handle: &TlsHandle<K, V, TLS_CAP, MAX_THREADS>,
        ) -> Option<V> {
            let hash = self.anchor.core.hash_key(key);
            let inv_epoch = self.anchor.core.invalidate_epoch();
            let shard = self.stats.shard(handle.shard_idx);
            let mut state = handle.inner.borrow_mut();
            state.op_count = state.op_count.wrapping_add(1);
            state.cache.sync_epoch(inv_epoch);

            if let Some(val) = state.cache.get_snapshot(hash, key) {
                state.tls_hits += 1;
                state.maybe_flush_counters(shard);
                return Some(val);
            }

            let state_ref = &mut *state;
            let res = self.anchor.core.get_global_with(
                hash,
                key,
                &mut state_ref.participant,
                None,
                |v, was_visited| {
                    let cloned = v.clone();
                    let tls_val = if was_visited {
                        Some(cloned.clone())
                    } else {
                        None
                    };
                    (cloned, tls_val)
                },
            );
            if let Some(((val, tls_val), ver, _)) = res {
                state_ref.global_hits += 1;
                if let Some(tv) = tls_val {
                    state_ref.cache.put(hash, ver, key.clone(), tv);
                }
                state_ref.maybe_flush_counters(shard);
                Some(val)
            } else {
                state_ref.misses += 1;
                state_ref.maybe_flush_counters(shard);
                None
            }
        }

        /// Linearizable lookup bypassing thread-local L1 cache directly to global associative sets.
        #[inline]
        pub fn get_consistent(
            &self,
            key: &K,
            handle: &TlsHandle<K, V, TLS_CAP, MAX_THREADS>,
        ) -> Option<V> {
            let hash = self.anchor.core.hash_key(key);
            let shard = self.stats.shard(handle.shard_idx);
            let mut state = handle.inner.borrow_mut();
            state.op_count = state.op_count.wrapping_add(1);
            let state_ref = &mut *state;
            if let Some((val, _)) = self
                .anchor
                .core
                .get_global(hash, key, &mut state_ref.participant)
            {
                state_ref.global_hits += 1;
                state_ref.maybe_flush_counters(shard);
                Some(val)
            } else {
                state_ref.misses += 1;
                state_ref.maybe_flush_counters(shard);
                None
            }
        }

        /// Non-blocking bounded cooperative reclamation step driven by the caller/host engine.
        #[inline]
        pub fn reclaim_step(&self, budget: usize) -> usize {
            if self
                .reclaim_lock
                .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                let _ = self.anchor.domain.advance_epoch();
                let reclaimed = self.anchor.core.reclaim_step(&self.anchor.domain, budget);
                self.reclaim_lock.store(false, Ordering::Release);
                reclaimed
            } else {
                0
            }
        }

        #[inline]
        fn maybe_reclaim_on_write(&self, state_ref: &mut TlsInner<K, V, TLS_CAP, MAX_THREADS>) {
            let headroom = TOTAL_CAP.saturating_sub(SETS * WAYS);
            let mask = if headroom < 4096 { 7 } else { 63 };
            if (state_ref.op_count & mask) != 0 {
                return;
            }
            let _ = self.anchor.domain.advance_epoch();
            let drained = self
                .anchor
                .core
                .slab()
                .drain_retired_pooled(&self.anchor.domain, &mut state_ref.pool);
            state_ref.engine_ops.reclaimed += drained as u64;
            #[cfg(feature = "daemon")]
            if self.daemon_active.load(Ordering::Acquire)
                && ((state_ref.op_count & 255) == 0 || state_ref.pool.retired_len() >= 192)
                && !self.daemon_pending.swap(true, Ordering::AcqRel)
            {
                let raw = self.daemon_thread_handle.load(Ordering::Acquire);
                if let Some(sh) = SlotHandle::from_u64(raw) {
                    let guard = state_ref.participant.pin();
                    if let Some(th) = self.daemon_thread_slab.get(sh, &guard) {
                        th.unpark();
                    }
                }
            }
        }

        /// Inserts or updates `(key, value)` with standard zero-heuristic SIEVE/CLOCK control.
        #[inline]
        pub fn insert(&self, key: K, value: V, handle: &TlsHandle<K, V, TLS_CAP, MAX_THREADS>) {
            let _ = self.insert_with_control(key, value, EntryControl::standard(), handle);
        }

        /// Inserts or updates `(key, value)` under explicit [`EntryControl`].
        #[inline]
        pub fn insert_with_control(
            &self,
            key: K,
            value: V,
            control: EntryControl,
            handle: &TlsHandle<K, V, TLS_CAP, MAX_THREADS>,
        ) -> bool {
            let hash = self.anchor.core.hash_key(&key);
            let inv_epoch = self.anchor.core.invalidate_epoch();
            let shard = self.stats.shard(handle.shard_idx);
            let populate_tls = control.initial_visited && !control.strict_priority;
            let mut state = handle.inner.borrow_mut();
            state.op_count = state.op_count.wrapping_add(1);
            state.cache.sync_epoch(inv_epoch);
            let state_ref = &mut *state;
            let ok = if populate_tls {
                let ok = self.anchor.core.put_with_control_pooled(
                    hash,
                    key.clone(),
                    value.clone(),
                    control,
                    &self.anchor.domain,
                    &mut state_ref.participant,
                    &mut state_ref.pool,
                    &mut state_ref.engine_ops,
                );
                if ok {
                    let set_ver = self.anchor.core.set_version(hash);
                    state_ref.cache.put(hash, set_ver, key, value);
                } else {
                    state_ref.cache.remove(hash, &key);
                }
                ok
            } else {
                state_ref.cache.remove(hash, &key);
                self.anchor.core.put_with_control_pooled(
                    hash,
                    key,
                    value,
                    control,
                    &self.anchor.domain,
                    &mut state_ref.participant,
                    &mut state_ref.pool,
                    &mut state_ref.engine_ops,
                )
            };
            if ok {
                self.maybe_reclaim_on_write(state_ref);
            }
            state_ref.maybe_flush_counters(shard);
            ok
        }

        /// Explicitly inserts and pins `(key, value)` as non-evictable at `priority`.
        pub fn insert_pinned(
            &self,
            key: K,
            value: V,
            priority: u8,
            handle: &TlsHandle<K, V, TLS_CAP, MAX_THREADS>,
        ) -> bool {
            self.insert_with_control(key, value, EntryControl::pinned(priority), handle)
        }

        /// Increments the explicit non-evictable pin reference count of `key`.
        pub fn pin(&self, key: &K, handle: &TlsHandle<K, V, TLS_CAP, MAX_THREADS>) -> bool {
            let hash = self.anchor.core.hash_key(key);
            let mut state = handle.inner.borrow_mut();
            self.anchor.core.pin_key(hash, key, &mut state.participant)
        }

        /// Decrements the explicit pin reference count of `key`.
        pub fn unpin(&self, key: &K, handle: &TlsHandle<K, V, TLS_CAP, MAX_THREADS>) -> bool {
            let hash = self.anchor.core.hash_key(key);
            let mut state = handle.inner.borrow_mut();
            self.anchor.core.unpin_key(hash, key, &mut state.participant)
        }

        /// Updates the explicit Belady MIN lookahead `next_use_dist` for `key`.
        pub fn set_lookahead(
            &self,
            key: &K,
            next_use_dist: u32,
            handle: &TlsHandle<K, V, TLS_CAP, MAX_THREADS>,
        ) -> bool {
            let hash = self.anchor.core.hash_key(key);
            let mut state = handle.inner.borrow_mut();
            self.anchor
                .core
                .set_lookahead(hash, key, next_use_dist, &mut state.participant)
        }

        /// Removes `key` globally and invalidates all threads' L1 caches in O(1).
        pub fn remove(&self, key: &K, handle: &TlsHandle<K, V, TLS_CAP, MAX_THREADS>) -> bool {
            let hash = self.anchor.core.hash_key(key);
            let shard = self.stats.shard(handle.shard_idx);
            let mut state = handle.inner.borrow_mut();
            state.op_count = state.op_count.wrapping_add(1);
            let state_ref = &mut *state;
            state_ref.cache.remove(hash, key);
            let removed = self.anchor.core.remove_pooled(
                hash,
                key,
                &self.anchor.domain,
                &mut state_ref.participant,
                &mut state_ref.pool,
                &mut state_ref.engine_ops,
            );
            state_ref.maybe_flush_counters(shard);
            removed
        }

        /// Atomically reads and updates an existing key via linearizable lock-free CAS.
        pub fn fetch_update<F>(
            &self,
            key: &K,
            handle: &TlsHandle<K, V, TLS_CAP, MAX_THREADS>,
            f: F,
        ) -> Option<V>
        where
            F: FnMut(&V) -> V,
        {
            let hash = self.anchor.core.hash_key(key);
            let inv_epoch = self.anchor.core.invalidate_epoch();
            let shard = self.stats.shard(handle.shard_idx);
            let mut state = handle.inner.borrow_mut();
            state.op_count = state.op_count.wrapping_add(1);
            state.cache.sync_epoch(inv_epoch);
            let state_ref = &mut *state;
            let updated = self.anchor.core.fetch_update_pooled(
                hash,
                key,
                &self.anchor.domain,
                &mut state_ref.participant,
                &mut state_ref.pool,
                &mut state_ref.engine_ops,
                f,
            );
            if let Some(ref v) = updated {
                let set_ver = self.anchor.core.set_version(hash);
                state_ref.cache.put(hash, set_ver, key.clone(), v.clone());
            } else {
                state_ref.cache.remove(hash, key);
            }
            self.maybe_reclaim_on_write(state_ref);
            state_ref.maybe_flush_counters(shard);
            updated
        }

        /// Clears all entries and invalidates all registered TLS L1 caches in O(1).
        pub fn clear(&self) {
            self.anchor.core.clear(&self.anchor.domain);
        }

        /// Advances the global epoch and sweeps all retired slab entries.
        pub fn reclaim(&self) -> usize {
            self.anchor.core.reclaim_all(&self.anchor.domain)
        }

        /// Returns aggregated per-thread read counters and global engine statistics.
        pub fn stats(&self) -> CacheStatsSnapshot {
            let mut snap = self.anchor.core.core_stats();
            self.stats.aggregate_all(&mut snap);
            snap
        }

        /// Exposes the underlying [`DualCacheCore`].
        pub fn core(&self) -> &DualCacheCore<K, V, SETS, WAYS, TOTAL_CAP> {
            &self.anchor.core
        }
    }

    #[cfg(feature = "daemon")]
    impl<
        K,
        V,
        const SETS: usize,
        const WAYS: usize,
        const TLS_CAP: usize,
        const TOTAL_CAP: usize,
        const MAX_THREADS: usize,
    > Drop for DualCacheFF<K, V, SETS, WAYS, TLS_CAP, TOTAL_CAP, MAX_THREADS>
    {
        fn drop(&mut self) {
            self.daemon_active.store(false, Ordering::Release);
            if let Ok(mut guard) = self.daemon.lock()
                && let Some(mut d) = guard.take()
            {
                d.stop();
            }
        }
    }
}

#[cfg(feature = "alloc")]
pub use ff_alloc::DualCacheFF;
