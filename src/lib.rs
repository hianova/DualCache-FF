#![no_std]
#![forbid(unsafe_code)]
//! `dualcache-ff` — Hardware-affinity multi-tier concurrent cache (`TLS -> T0 -> T1 -> T2`).
//!
//! Built strictly with `#![forbid(unsafe_code)]`, delegating all QSBR epoch reclamation,
//! cache-line padding (`128B` on Apple Silicon / `64B` on x86_64), and ABA-tagged slab
//! storage exclusively to `no_std_tool`.

#[cfg(feature = "alloc")]
extern crate alloc;
#[cfg(feature = "std")]
extern crate std;

pub mod core;
pub mod kv_prefix;
pub mod tls;

#[cfg(feature = "daemon")]
pub mod daemon;

pub use crate::core::blackjack::PackedBlackjack;
pub use crate::core::config::{
    CachePolicy, DEFAULT_MAX_THREADS, DEFAULT_T0_CAP, DEFAULT_T1_CAP, DEFAULT_T2_CAP,
    DEFAULT_TLS_CAP, DEFAULT_TOTAL_CAP, DefaultExponentialPolicy,
};
pub use crate::core::engine::{CacheEntry, CacheStatsSnapshot, DualCacheCore, GlobalHitTier, PinSource};
pub use crate::core::policy::{DefaultEvictionPolicy, EvictionPolicy, RingClockLfuPolicy};
pub use crate::kv_prefix::{
    KvBlockKey, KvCacheStats, KvPageHandle, KvPageMeta, KvPhase, PrefixHasher,
};
pub use crate::tls::TlsCache;

#[cfg(feature = "alloc")]
pub use crate::kv_prefix::{DefaultPrefixKvCache, KvTlsHandle, PrefixKvCache};
#[cfg(feature = "alloc")]
pub use crate::tls::TlsHandle;

#[cfg(feature = "alloc")]
mod ff_alloc {
    use alloc::sync::Arc;
    use core::hash::Hash;
    use core::sync::atomic::{AtomicBool, Ordering};

    #[cfg(feature = "daemon")]
    use std::sync::Mutex;

    use no_std_tool::{LocalBatch, QsbrDomain};

    use crate::core::config::CachePolicy;
    use crate::core::engine::{CacheStatsSnapshot, DualCacheCore, GlobalHitTier};
    use crate::tls::{HandleHooks, SharedStats, TlsHandle};

    #[cfg(feature = "daemon")]
    use crate::daemon::CacheDaemon;

    struct CacheAnchor<
        K,
        V,
        P: CachePolicy,
        const T0_CAP: usize,
        const T1_CAP: usize,
        const T2_CAP: usize,
        const TOTAL_CAP: usize,
        const MAX_THREADS: usize,
    > {
        core: DualCacheCore<K, V, P, T0_CAP, T1_CAP, T2_CAP, TOTAL_CAP>,
        domain: Arc<QsbrDomain<MAX_THREADS>>,
    }

    impl<
        K,
        V,
        P: CachePolicy + Send + Sync + 'static,
        const T0_CAP: usize,
        const T1_CAP: usize,
        const T2_CAP: usize,
        const TOTAL_CAP: usize,
        const MAX_THREADS: usize,
    > HandleHooks<MAX_THREADS>
        for CacheAnchor<K, V, P, T0_CAP, T1_CAP, T2_CAP, TOTAL_CAP, MAX_THREADS>
    where
        K: Clone + Eq + Hash + Send + Sync + 'static,
        V: Clone + Send + Sync + 'static,
    {
        fn drain_batch(&self, batch: &mut LocalBatch<16>) {
            self.core.slab().drain_batch(batch);
        }

        fn domain(&self) -> &QsbrDomain<MAX_THREADS> {
            &self.domain
        }
    }

    /// Ergonomic multi-tier concurrent cache (`TLS -> T0 -> T1 -> T2`) with bounded-staleness
    /// L1 TLS fast path, wait-free atomic global tiers, and optional background QSBR daemon.
    pub struct DualCacheFF<
        K,
        V,
        P: CachePolicy + Send + Sync + 'static = crate::core::config::DefaultExponentialPolicy,
        const T0_CAP: usize = { crate::core::config::DEFAULT_T0_CAP },
        const T1_CAP: usize = { crate::core::config::DEFAULT_T1_CAP },
        const T2_CAP: usize = { crate::core::config::DEFAULT_T2_CAP },
        const TLS_CAP: usize = { crate::core::config::DEFAULT_TLS_CAP },
        const TOTAL_CAP: usize = { crate::core::config::DEFAULT_TOTAL_CAP },
        const MAX_THREADS: usize = { crate::core::config::DEFAULT_MAX_THREADS },
    > {
        anchor: Arc<CacheAnchor<K, V, P, T0_CAP, T1_CAP, T2_CAP, TOTAL_CAP, MAX_THREADS>>,
        stats: Arc<SharedStats<MAX_THREADS>>,
        reclaim_lock: AtomicBool,
        #[cfg(feature = "daemon")]
        daemon: Mutex<Option<CacheDaemon>>,
        #[cfg(feature = "daemon")]
        daemon_active: AtomicBool,
        #[cfg(feature = "daemon")]
        daemon_pending: Arc<AtomicBool>,
    }

    impl<
        K,
        V,
        P: CachePolicy + Send + Sync + 'static,
        const T0_CAP: usize,
        const T1_CAP: usize,
        const T2_CAP: usize,
        const TLS_CAP: usize,
        const TOTAL_CAP: usize,
        const MAX_THREADS: usize,
    > Default for DualCacheFF<K, V, P, T0_CAP, T1_CAP, T2_CAP, TLS_CAP, TOTAL_CAP, MAX_THREADS>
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
        P: CachePolicy + Send + Sync + 'static,
        const T0_CAP: usize,
        const T1_CAP: usize,
        const T2_CAP: usize,
        const TLS_CAP: usize,
        const TOTAL_CAP: usize,
        const MAX_THREADS: usize,
    > DualCacheFF<K, V, P, T0_CAP, T1_CAP, T2_CAP, TLS_CAP, TOTAL_CAP, MAX_THREADS>
    where
        K: Clone + Eq + Hash + Send + Sync + 'static,
        V: Clone + Send + Sync + 'static,
    {
        /// Creates a new `DualCacheFF` with inline periodic reclamation on write paths.
        pub fn new() -> Self {
            Self::with_eviction(P::Evict::default())
        }

        /// Creates a new `DualCacheFF` with a custom eviction policy instance.
        pub fn with_eviction(eviction: P::Evict) -> Self {
            Self {
                anchor: Arc::new(CacheAnchor {
                    core: DualCacheCore::new(eviction),
                    domain: Arc::new(QsbrDomain::new()),
                }),
                stats: Arc::new(SharedStats::new()),
                reclaim_lock: AtomicBool::new(false),
                #[cfg(feature = "daemon")]
                daemon: Mutex::new(None),
                #[cfg(feature = "daemon")]
                daemon_active: AtomicBool::new(false),
                #[cfg(feature = "daemon")]
                daemon_pending: Arc::new(AtomicBool::new(false)),
            }
        }

        /// Creates a new `DualCacheFF` with the background QSBR reclamation daemon enabled.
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
            let anchor = Arc::clone(&self.anchor);
            let daemon = CacheDaemon::spawn(Arc::clone(&self.daemon_pending), move || {
                let _ = anchor.domain.advance_epoch();
                let _ = anchor.core.reclaim_step(&anchor.domain, 512);
            });
            *guard = Some(daemon);
            self.daemon_active.store(true, Ordering::Release);
        }

        /// Number of event wakeups executed by the background daemon (0 when idle).
        #[cfg(feature = "daemon")]
        pub fn daemon_wakeups(&self) -> u64 {
            self.daemon
                .try_lock()
                .ok()
                .and_then(|g| g.as_ref().map(|d| d.wakeups()))
                .unwrap_or(0)
        }

        /// Stops and joins the background daemon thread cleanly.
        #[cfg(feature = "daemon")]
        pub fn stop_daemon(&self) {
            self.daemon_active.store(false, Ordering::Release);
            let mut guard = match self.daemon.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            if let Some(mut d) = guard.take() {
                d.stop();
            }
        }

        /// Registers the calling thread with the cache's QSBR domain and returns its [`TlsHandle`].
        ///
        /// Panics if more than `MAX_THREADS` handles are simultaneously alive.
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

        /// Fast-path lookup (`TLS -> T0 -> T1 -> T2`) with L1 thread-local caching.
        #[inline]
        pub fn get(&self, key: &K, handle: &TlsHandle<K, V, TLS_CAP, MAX_THREADS>) -> Option<V> {
            let hash = self.anchor.core.hash_key(key);
            let inv_epoch = self.anchor.core.invalidate_epoch();
            let shard = self.stats.shard(handle.shard_idx);
            let mut state = handle.inner.borrow_mut();
            let op_count = state.op_count.wrapping_add(1);
            state.op_count = op_count;
            state.cache.sync_epoch(inv_epoch);

            if let Some(val) = state.cache.get(hash, key, op_count) {
                shard.tls_hits.fetch_add(1, Ordering::Relaxed);
                return Some(val);
            }

            let state_ref = &mut *state;
            if let Some((val, tier)) = self.anchor.core.get_global(
                hash,
                key,
                &self.anchor.domain,
                &mut state_ref.participant,
                Some(&mut state_ref.batch),
            ) {
                match tier {
                    GlobalHitTier::T0 => shard.t0_hits.fetch_add(1, Ordering::Relaxed),
                    GlobalHitTier::T1 => shard.t1_hits.fetch_add(1, Ordering::Relaxed),
                    GlobalHitTier::T2 => shard.t2_hits.fetch_add(1, Ordering::Relaxed),
                };
                state_ref.cache.put(hash, key.clone(), val.clone());
                Some(val)
            } else {
                shard.misses.fetch_add(1, Ordering::Relaxed);
                None
            }
        }

        /// Linearizable lookup bypassing the thread-local L1 cache (`T0 -> T1 -> T2` directly).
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
            if let Some((val, tier)) = self.anchor.core.get_global(
                hash,
                key,
                &self.anchor.domain,
                &mut state_ref.participant,
                Some(&mut state_ref.batch),
            ) {
                match tier {
                    GlobalHitTier::T0 => shard.t0_hits.fetch_add(1, Ordering::Relaxed),
                    GlobalHitTier::T1 => shard.t1_hits.fetch_add(1, Ordering::Relaxed),
                    GlobalHitTier::T2 => shard.t2_hits.fetch_add(1, Ordering::Relaxed),
                };
                state_ref.cache.put(hash, key.clone(), val.clone());
                Some(val)
            } else {
                shard.misses.fetch_add(1, Ordering::Relaxed);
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
        fn maybe_reclaim_on_write(&self, op_count: u64) {
            if (op_count & 63) != 0 {
                return;
            }
            #[cfg(feature = "daemon")]
            if self.daemon_active.load(Ordering::Acquire) {
                if !self.daemon_pending.swap(true, Ordering::AcqRel)
                    && let Ok(guard) = self.daemon.try_lock()
                    && let Some(ref d) = *guard
                {
                    d.unpark();
                }
                return;
            }
            let _ = self.reclaim_step(256);
        }

        /// Inserts or updates `(key, value)` in both the caller's TLS L1 cache and global `T2`.
        #[inline]
        pub fn insert(&self, key: K, value: V, handle: &TlsHandle<K, V, TLS_CAP, MAX_THREADS>) {
            let hash = self.anchor.core.hash_key(&key);
            let op_count = {
                let mut state = handle.inner.borrow_mut();
                state.op_count = state.op_count.wrapping_add(1);
                let state_ref = &mut *state;
                state_ref.cache.put(hash, key.clone(), value.clone());
                let _ = self.anchor.core.put(
                    hash,
                    key,
                    value,
                    &self.anchor.domain,
                    &mut state_ref.participant,
                    Some(&mut state_ref.batch),
                );
                state_ref.op_count
            };
            self.maybe_reclaim_on_write(op_count);
        }

        /// Pins a high-priority entry directly into hot tier `T0` and caller's L1 TLS cache.
        pub fn warmup(&self, key: K, value: V, handle: &TlsHandle<K, V, TLS_CAP, MAX_THREADS>) {
            let hash = self.anchor.core.hash_key(&key);
            let op_count = {
                let mut state = handle.inner.borrow_mut();
                state.op_count = state.op_count.wrapping_add(1);
                let state_ref = &mut *state;
                state_ref.cache.put(hash, key.clone(), value.clone());
                let _ = self.anchor.core.put_t0(
                    hash,
                    key,
                    value,
                    &self.anchor.domain,
                    &mut state_ref.participant,
                    Some(&mut state_ref.batch),
                );
                state_ref.op_count
            };
            self.maybe_reclaim_on_write(op_count);
        }

        /// Removes `key` from all tiers globally and invalidates all threads' L1 caches.
        pub fn remove(&self, key: &K, handle: &TlsHandle<K, V, TLS_CAP, MAX_THREADS>) -> bool {
            let hash = self.anchor.core.hash_key(key);
            let mut state = handle.inner.borrow_mut();
            state.op_count = state.op_count.wrapping_add(1);
            let state_ref = &mut *state;
            state_ref.cache.remove(hash, key);
            self.anchor
                .core
                .remove(hash, key, &self.anchor.domain, &mut state_ref.participant)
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
            let (updated, op_count) = {
                let mut state = handle.inner.borrow_mut();
                state.op_count = state.op_count.wrapping_add(1);
                let state_ref = &mut *state;
                let updated = self.anchor.core.fetch_update(
                    hash,
                    key,
                    &self.anchor.domain,
                    &mut state_ref.participant,
                    Some(&mut state_ref.batch),
                    f,
                );
                if let Some(ref v) = updated {
                    state_ref.cache.put(hash, key.clone(), v.clone());
                }
                (updated, state_ref.op_count)
            };
            self.maybe_reclaim_on_write(op_count);
            updated
        }

        /// Clears all tiers and invalidates all registered TLS L1 caches.
        pub fn clear(&self) {
            self.anchor.core.clear(&self.anchor.domain);
        }

        /// Advances the global epoch and reclaims all retired slab entries whose grace period elapsed.
        pub fn reclaim(&self) -> usize {
            self.anchor.core.reclaim_all(&self.anchor.domain)
        }

        /// Returns a snapshot aggregating sharded per-thread hits and global core counters.
        pub fn stats(&self) -> CacheStatsSnapshot {
            let mut snap = self.anchor.core.core_stats();
            self.stats.aggregate_reads(&mut snap);
            snap
        }

        /// Exposes the packed dynamic threshold register.
        pub fn blackjack(&self) -> &crate::core::blackjack::PackedBlackjack {
            &self.anchor.core.blackjack
        }

        /// Exposes the underlying [`DualCacheCore`].
        pub fn core(&self) -> &DualCacheCore<K, V, P, T0_CAP, T1_CAP, T2_CAP, TOTAL_CAP> {
            &self.anchor.core
        }
    }

    #[cfg(feature = "daemon")]
    impl<
        K,
        V,
        P: CachePolicy + Send + Sync + 'static,
        const T0_CAP: usize,
        const T1_CAP: usize,
        const T2_CAP: usize,
        const TLS_CAP: usize,
        const TOTAL_CAP: usize,
        const MAX_THREADS: usize,
    > Drop for DualCacheFF<K, V, P, T0_CAP, T1_CAP, T2_CAP, TLS_CAP, TOTAL_CAP, MAX_THREADS>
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
