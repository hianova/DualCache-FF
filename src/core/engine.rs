#[cfg(feature = "alloc")]
use alloc::boxed::Box;
use core::hash::Hash;
use core::marker::PhantomData;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use no_std_tool::sync::Backoff;
use no_std_tool::{CachePadded, LocalBatch, QsbrDomain, QsbrGuard, QsbrParticipant, SlotHandle, TaggedSlab};

#[cfg(feature = "alloc")]
use no_std_tool::OwnedQsbrParticipant;

use crate::core::blackjack::PackedBlackjack;
use crate::core::config::{
    CachePolicy, DEFAULT_T0_CAP, DEFAULT_T1_CAP, DEFAULT_T2_CAP, DEFAULT_TOTAL_CAP,
    DefaultExponentialPolicy, MAIN_WAYS,
};
use crate::core::policy::EvictionPolicy;
use crate::core::tiers::{HotTier, MainTier, WarmTier};

/// Fixed deterministic hash seeds so `#![no_std]` and `wasm32` targets operate without OS RNG.
const HASH_SEED_K0: u64 = 0x1234_5678_9ABC_DEF0;
const HASH_SEED_K1: u64 = 0xFEDC_BA98_7654_3210;
const HASH_SEED_K2: u64 = 0x243F_6A88_85A3_08D3;
const HASH_SEED_K3: u64 = 0x1319_8A2E_0370_7344;

/// Trait unifying `no_std` borrowed [`QsbrParticipant`] and `alloc` [`OwnedQsbrParticipant`].
pub trait PinSource<const M: usize> {
    fn pin(&mut self) -> QsbrGuard<'_, M>;
}

impl<const M: usize> PinSource<M> for QsbrParticipant<'_, M> {
    #[inline(always)]
    fn pin(&mut self) -> QsbrGuard<'_, M> {
        QsbrParticipant::pin(self)
    }
}

#[cfg(feature = "alloc")]
impl<const M: usize> PinSource<M> for OwnedQsbrParticipant<M> {
    #[inline(always)]
    fn pin(&mut self) -> QsbrGuard<'_, M> {
        OwnedQsbrParticipant::pin(self)
    }
}

/// Entry stored inside the QSBR-guarded [`TaggedSlab`].
#[derive(Clone, Debug)]
pub struct CacheEntry<K, V> {
    pub hash: u64,
    pub key: K,
    pub value: V,
}

/// Which global tier satisfied a `DualCacheCore` lookup.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum GlobalHitTier {
    T0,
    T1,
    T2,
}

/// Cumulative observability counters across cache tiers and slab reclamation.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct CacheStatsSnapshot {
    pub tls_hits: u64,
    pub t0_hits: u64,
    pub t1_hits: u64,
    pub t2_hits: u64,
    pub misses: u64,
    pub inserts: u64,
    pub promotions: u64,
    pub evictions: u64,
    pub reclaimed: u64,
}

impl CacheStatsSnapshot {
    /// Total read hits across all tiers (`TLS + T0 + T1 + T2`).
    pub const fn total_hits(&self) -> u64 {
        self.tls_hits + self.t0_hits + self.t1_hits + self.t2_hits
    }

    /// Hit ratio in `[0.0, 1.0]` over all `get` operations.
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

/// Bare-metal (`#![no_std]`) multi-tier global cache engine built strictly with safe abstractions
/// from `no_std_tool` (`TaggedSlab`, `QsbrDomain`, `CachePadded`).
pub struct DualCacheCore<
    K,
    V,
    P: CachePolicy = DefaultExponentialPolicy,
    const T0_CAP: usize = DEFAULT_T0_CAP,
    const T1_CAP: usize = DEFAULT_T1_CAP,
    const T2_CAP: usize = DEFAULT_T2_CAP,
    const TOTAL_CAP: usize = DEFAULT_TOTAL_CAP,
> {
    #[cfg(feature = "alloc")]
    slab: Box<TaggedSlab<CacheEntry<K, V>, TOTAL_CAP>>,
    #[cfg(not(feature = "alloc"))]
    slab: TaggedSlab<CacheEntry<K, V>, TOTAL_CAP>,
    pub t0: HotTier<T0_CAP>,
    pub t1: WarmTier<T1_CAP>,
    pub t2: MainTier<T2_CAP, MAIN_WAYS>,
    eviction: P::Evict,
    pub blackjack: PackedBlackjack,
    hash_builder: ahash::RandomState,
    reclaim_cursor: CachePadded<AtomicUsize>,
    invalidate_epoch: CachePadded<AtomicU64>,
    inserts: CachePadded<AtomicU64>,
    promotions: CachePadded<AtomicU64>,
    evictions: CachePadded<AtomicU64>,
    reclaimed: CachePadded<AtomicU64>,
    _policy: PhantomData<P>,
}

impl<
    K,
    V,
    P: CachePolicy,
    const T0_CAP: usize,
    const T1_CAP: usize,
    const T2_CAP: usize,
    const TOTAL_CAP: usize,
> DualCacheCore<K, V, P, T0_CAP, T1_CAP, T2_CAP, TOTAL_CAP>
where
    K: Clone + Eq + Hash,
    V: Clone,
{
    /// Constructs a cache core using heap allocation under `alloc` (zero stack blowup).
    #[cfg(feature = "alloc")]
    pub fn new(eviction: P::Evict) -> Self {
        Self {
            slab: TaggedSlab::new_boxed(),
            t0: HotTier::new(),
            t1: WarmTier::new(),
            t2: MainTier::new(),
            eviction,
            blackjack: PackedBlackjack::new(
                P::T0_THRESHOLD,
                P::T1_THRESHOLD,
                P::T2_THRESHOLD,
                256,
            ),
            hash_builder: ahash::RandomState::with_seeds(
                HASH_SEED_K0,
                HASH_SEED_K1,
                HASH_SEED_K2,
                HASH_SEED_K3,
            ),
            reclaim_cursor: CachePadded::new(AtomicUsize::new(0)),
            invalidate_epoch: CachePadded::new(AtomicU64::new(1)),
            inserts: CachePadded::new(AtomicU64::new(0)),
            promotions: CachePadded::new(AtomicU64::new(0)),
            evictions: CachePadded::new(AtomicU64::new(0)),
            reclaimed: CachePadded::new(AtomicU64::new(0)),
            _policy: PhantomData,
        }
    }

    /// Constructs a cache core inline for bare-metal `#![no_std]` without heap allocation.
    #[cfg(not(feature = "alloc"))]
    pub fn new(eviction: P::Evict) -> Self {
        Self {
            slab: TaggedSlab::new(),
            t0: HotTier::new(),
            t1: WarmTier::new(),
            t2: MainTier::new(),
            eviction,
            blackjack: PackedBlackjack::new(
                P::T0_THRESHOLD,
                P::T1_THRESHOLD,
                P::T2_THRESHOLD,
                256,
            ),
            hash_builder: ahash::RandomState::with_seeds(
                HASH_SEED_K0,
                HASH_SEED_K1,
                HASH_SEED_K2,
                HASH_SEED_K3,
            ),
            reclaim_cursor: CachePadded::new(AtomicUsize::new(0)),
            invalidate_epoch: CachePadded::new(AtomicU64::new(1)),
            inserts: CachePadded::new(AtomicU64::new(0)),
            promotions: CachePadded::new(AtomicU64::new(0)),
            evictions: CachePadded::new(AtomicU64::new(0)),
            reclaimed: CachePadded::new(AtomicU64::new(0)),
            _policy: PhantomData,
        }
    }

    /// Returns a reference to the backing [`TaggedSlab`].
    #[inline(always)]
    pub fn slab(&self) -> &TaggedSlab<CacheEntry<K, V>, TOTAL_CAP> {
        &self.slab
    }

    /// Computes the 64-bit hash used across all tiers.
    #[inline(always)]
    pub fn hash_key(&self, key: &K) -> u64 {
        self.hash_builder.hash_one(key)
    }

    /// Current global invalidation epoch checked by thread-local L1 caches on `remove`/`clear`.
    #[inline(always)]
    pub fn invalidate_epoch(&self) -> u64 {
        self.invalidate_epoch.load(Ordering::Acquire)
    }

    #[inline(always)]
    fn bump_invalidate_epoch(&self) {
        self.invalidate_epoch.fetch_add(1, Ordering::Release);
    }

    #[inline(always)]
    fn read_entry<'g, const M: usize>(
        &'g self,
        raw: u64,
        hash: u64,
        key: &K,
        guard: &'g QsbrGuard<'_, M>,
    ) -> Option<(SlotHandle, &'g CacheEntry<K, V>)> {
        let handle = SlotHandle::from_u64(raw)?;
        let entry = self.slab.get(handle, guard)?;
        if entry.hash == hash && entry.key == *key {
            Some((handle, entry))
        } else {
            None
        }
    }

    fn alloc_with_reclaim<const M: usize, const B: usize>(
        &self,
        hash: u64,
        key: &K,
        value: &V,
        domain: &QsbrDomain<M>,
        mut batch: Option<&mut LocalBatch<B>>,
    ) -> Option<SlotHandle> {
        let entry = CacheEntry {
            hash,
            key: key.clone(),
            value: value.clone(),
        };
        let allocated = match batch.as_deref_mut() {
            Some(b) => self.slab.alloc_batched(entry, b),
            None => self.slab.alloc(entry),
        };
        if allocated.is_some() {
            return allocated;
        }
        // Note: caller must NOT hold a QsbrGuard here so this thread does not pin the epoch.
        let mut backoff = Backoff::new();
        let max_tries = if cfg!(feature = "std") { 128 } else { 16 };
        for attempt in 0..max_tries {
            let _ = domain.advance_epoch();
            let freed = self.reclaim_step(domain, 512);
            if freed > 0 {
                let retry_entry = CacheEntry {
                    hash,
                    key: key.clone(),
                    value: value.clone(),
                };
                let retried = match batch.as_deref_mut() {
                    Some(b) => self.slab.alloc_batched(retry_entry, b),
                    None => self.slab.alloc(retry_entry),
                };
                if retried.is_some() {
                    return retried;
                }
            }
            backoff.snooze();
            #[cfg(feature = "std")]
            if attempt >= 8 {
                std::thread::yield_now();
            }
            #[cfg(not(feature = "std"))]
            let _ = attempt;
        }
        None
    }

    #[inline]
    fn invalidate_t0<const M: usize>(
        &self,
        hash: u64,
        key: &K,
        domain: &QsbrDomain<M>,
        pin: &mut impl PinSource<M>,
    ) {
        let raw = self.t0.load_raw(hash);
        if SlotHandle::from_u64(raw).is_none() {
            return;
        }
        let matches = {
            let guard = pin.pin();
            self.read_entry(raw, hash, key, &guard).is_some()
        };
        if matches && let Some(old) = self.t0.compare_clear(hash, raw) {
            self.slab.retire(old, domain);
        }
    }

    #[inline]
    fn invalidate_t1<const M: usize>(
        &self,
        hash: u64,
        key: &K,
        domain: &QsbrDomain<M>,
        pin: &mut impl PinSource<M>,
    ) {
        let idx = self.t1.index(hash);
        let raw = self.t1.slot(idx).handle.load(Ordering::Acquire);
        if SlotHandle::from_u64(raw).is_none() {
            return;
        }
        let matches = {
            let guard = pin.pin();
            self.read_entry(raw, hash, key, &guard).is_some()
        };
        if matches && let Some(old) = self.t1.compare_clear(hash, raw) {
            self.slab.retire(old, domain);
        }
    }

    fn invalidate_t2<const M: usize>(
        &self,
        hash: u64,
        key: &K,
        domain: &QsbrDomain<M>,
        pin: &mut impl PinSource<M>,
    ) -> bool {
        let base = self.t2.set_base(hash);
        let tag = MainTier::<T2_CAP, MAIN_WAYS>::hash_tag(hash);
        let mut removed = false;
        for slot in self.t2.set_slots(base) {
            let raw = slot.handle.load(Ordering::Acquire);
            if SlotHandle::from_u64(raw).is_none() || slot.tag.load(Ordering::Relaxed) != tag {
                continue;
            }
            let matches = {
                let guard = pin.pin();
                self.read_entry(raw, hash, key, &guard).is_some()
            };
            if matches
                && slot
                    .handle
                    .compare_exchange(
                        raw,
                        SlotHandle::EMPTY_RAW,
                        Ordering::AcqRel,
                        Ordering::Relaxed,
                    )
                    .is_ok()
            {
                if let Some(old) = SlotHandle::from_u64(raw) {
                    self.slab.retire(old, domain);
                }
                removed = true;
            }
        }
        removed
    }

    /// Reads directly from the hottest tier (`T0`) under an active QSBR guard.
    #[inline]
    pub fn get_t0<'g, const M: usize>(
        &'g self,
        hash: u64,
        key: &K,
        guard: &'g QsbrGuard<'_, M>,
    ) -> Option<&'g V> {
        let raw = self.t0.load_raw(hash);
        self.read_entry(raw, hash, key, guard)
            .map(|(_, e)| &e.value)
    }

    /// Reads from `T0 -> T1 -> T2` using `pin`, promoting hot entries bottom-up (`T2 -> T1 -> T0`).
    /// Note that promotions allocate fresh slab handles without holding a guard across reclamation.
    pub fn get_global<const M: usize, const B: usize>(
        &self,
        hash: u64,
        key: &K,
        domain: &QsbrDomain<M>,
        pin: &mut impl PinSource<M>,
        batch: Option<&mut LocalBatch<B>>,
    ) -> Option<(V, GlobalHitTier)> {
        let (t0_thresh, t1_thresh, _, _) = self.blackjack.load_params();

        enum PendingAction<V> {
            Hit(V, GlobalHitTier),
            PromoteT0(V),
            PromoteT1(V),
            Miss,
        }

        let action = {
            let guard = pin.pin();
            if let Some(val) = self.get_t0(hash, key, &guard) {
                PendingAction::Hit(val.clone(), GlobalHitTier::T0)
            } else {
                let t1_slot = self.t1.slot(self.t1.index(hash));
                let t1_raw = t1_slot.handle.load(Ordering::Acquire);
                if let Some((_, entry)) = self.read_entry(t1_raw, hash, key, &guard) {
                    let prev_hits = t1_slot.hits.fetch_add(1, Ordering::Relaxed);
                    let val = entry.value.clone();
                    if prev_hits.saturating_add(1) == t0_thresh {
                        PendingAction::PromoteT0(val)
                    } else {
                        PendingAction::Hit(val, GlobalHitTier::T1)
                    }
                } else {
                    let base = self.t2.set_base(hash);
                    let tag = MainTier::<T2_CAP, MAIN_WAYS>::hash_tag(hash);
                    let mut found = PendingAction::Miss;
                    for _ in 0..4 {
                        let mut saw_race = false;
                        for slot in self.t2.set_slots(base) {
                            let raw = slot.handle.load(Ordering::Acquire);
                            if SlotHandle::from_u64(raw).is_none()
                                || slot.tag.load(Ordering::Relaxed) != tag
                            {
                                continue;
                            }
                            if let Some((_, entry)) = self.read_entry(raw, hash, key, &guard) {
                                let prev_hits = slot.hits.fetch_add(1, Ordering::Relaxed);
                                let val = entry.value.clone();
                                if prev_hits.saturating_add(1) == t1_thresh {
                                    found = PendingAction::PromoteT1(val);
                                } else {
                                    found = PendingAction::Hit(val, GlobalHitTier::T2);
                                }
                                break;
                            } else if slot.handle.load(Ordering::Acquire) != raw {
                                saw_race = true;
                            }
                        }
                        if !matches!(found, PendingAction::Miss) || !saw_race {
                            break;
                        }
                    }
                    found
                }
            }
        };

        match action {
            PendingAction::Hit(v, tier) => Some((v, tier)),
            PendingAction::PromoteT0(v) => {
                if let Some(h) = self.alloc_with_reclaim(hash, key, &v, domain, batch) {
                    if let Some(displaced) = self.t0.swap_handle(hash, h) {
                        self.slab.retire(displaced, domain);
                    }
                    self.promotions.fetch_add(1, Ordering::Relaxed);
                }
                Some((v, GlobalHitTier::T1))
            }
            PendingAction::PromoteT1(v) => {
                if let Some(h) = self.alloc_with_reclaim(hash, key, &v, domain, batch) {
                    if let Some(displaced) = self.t1.install(hash, h) {
                        self.slab.retire(displaced, domain);
                    }
                    self.promotions.fetch_add(1, Ordering::Relaxed);
                }
                Some((v, GlobalHitTier::T2))
            }
            PendingAction::Miss => None,
        }
    }

    /// Pins a high-priority entry directly into `T0`, retiring any displaced slot handle.
    pub fn put_t0<const M: usize, const B: usize>(
        &self,
        hash: u64,
        key: K,
        value: V,
        domain: &QsbrDomain<M>,
        pin: &mut impl PinSource<M>,
        batch: Option<&mut LocalBatch<B>>,
    ) -> bool {
        let Some(handle) = self.alloc_with_reclaim(hash, &key, &value, domain, batch) else {
            return false;
        };
        if let Some(displaced) = self.t0.swap_handle(hash, handle) {
            self.slab.retire(displaced, domain);
        }
        self.invalidate_t1(hash, &key, domain, pin);
        let _ = self.invalidate_t2(hash, &key, domain, pin);
        self.inserts.fetch_add(1, Ordering::Relaxed);
        true
    }

    /// Inserts or overwrites `(key, value)` in the 4-way `T2` tier and invalidates stale `T0`/`T1` entries.
    pub fn put<const M: usize, const B: usize>(
        &self,
        hash: u64,
        key: K,
        value: V,
        domain: &QsbrDomain<M>,
        pin: &mut impl PinSource<M>,
        batch: Option<&mut LocalBatch<B>>,
    ) -> bool {
        let Some(new_handle) = self.alloc_with_reclaim(hash, &key, &value, domain, batch) else {
            return false;
        };
        let new_raw = new_handle.to_u64();
        let base = self.t2.set_base(hash);
        let tag = MainTier::<T2_CAP, MAIN_WAYS>::hash_tag(hash);
        let ways = self.t2.set_slots(base);

        // First invalidate stale promoted copies in T0 / T1 so global reads stay coherent.
        self.invalidate_t0(hash, &key, domain, pin);
        self.invalidate_t1(hash, &key, domain, pin);

        for attempt in 0..8 {
            let mut match_way = None;
            let mut match_raw = SlotHandle::EMPTY_RAW;
            let mut empty_way = None;
            let mut hit_snapshot = [0u16; MAIN_WAYS];

            {
                let guard = pin.pin();
                for (w, slot) in ways.iter().enumerate() {
                    hit_snapshot[w] = slot.hits.load(Ordering::Relaxed);
                    let raw = slot.handle.load(Ordering::Acquire);
                    if SlotHandle::from_u64(raw).is_none() {
                        if empty_way.is_none() {
                            empty_way = Some(w);
                        }
                        continue;
                    }
                    if slot.tag.load(Ordering::Relaxed) == tag
                        && self.read_entry(raw, hash, &key, &guard).is_some()
                    {
                        match_way = Some(w);
                        match_raw = raw;
                        break;
                    }
                }
            }

            if let Some(w) = match_way {
                let slot = &ways[w];
                slot.tag.store(tag, Ordering::Relaxed);
                if slot
                    .handle
                    .compare_exchange(match_raw, new_raw, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    if let Some(old) = SlotHandle::from_u64(match_raw) {
                        self.slab.retire(old, domain);
                    }
                    self.inserts.fetch_add(1, Ordering::Relaxed);
                    return true;
                }
                continue;
            }

            if let Some(w) = empty_way {
                let slot = &ways[w];
                slot.tag.store(tag, Ordering::Relaxed);
                slot.hits.store(1, Ordering::Relaxed);
                if slot
                    .handle
                    .compare_exchange(
                        SlotHandle::EMPTY_RAW,
                        new_raw,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_ok()
                {
                    self.inserts.fetch_add(1, Ordering::Relaxed);
                    return true;
                }
                continue;
            }

            let victim_way = self
                .eviction
                .select_victim(&hit_snapshot, &self.t2.clock_hand);
            let slot = &ways[victim_way];
            slot.tag.store(tag, Ordering::Relaxed);
            slot.hits.store(1, Ordering::Relaxed);
            let prev = slot.handle.swap(new_raw, Ordering::AcqRel);
            if let Some(old) = SlotHandle::from_u64(prev) {
                self.slab.retire(old, domain);
                self.evictions.fetch_add(1, Ordering::Relaxed);
            }
            self.inserts.fetch_add(1, Ordering::Relaxed);
            let _ = attempt;
            return true;
        }

        // Fallback if contended across all retries: swap victim unconditionally.
        let victim_way = self
            .eviction
            .select_victim(&[1u16; MAIN_WAYS], &self.t2.clock_hand);
        let slot = &ways[victim_way];
        slot.tag.store(tag, Ordering::Relaxed);
        slot.hits.store(1, Ordering::Relaxed);
        let prev = slot.handle.swap(new_raw, Ordering::AcqRel);
        if let Some(old) = SlotHandle::from_u64(prev) {
            self.slab.retire(old, domain);
            self.evictions.fetch_add(1, Ordering::Relaxed);
        }
        self.inserts.fetch_add(1, Ordering::Relaxed);
        true
    }

    /// Removes `key` from all global tiers (`T0`, `T1`, `T2`) and bumps `invalidate_epoch`.
    pub fn remove<const M: usize>(
        &self,
        hash: u64,
        key: &K,
        domain: &QsbrDomain<M>,
        pin: &mut impl PinSource<M>,
    ) -> bool {
        let mut removed = false;
        let t0_raw = self.t0.load_raw(hash);
        if SlotHandle::from_u64(t0_raw).is_some() {
            let matches = {
                let guard = pin.pin();
                self.read_entry(t0_raw, hash, key, &guard).is_some()
            };
            if matches && let Some(old) = self.t0.compare_clear(hash, t0_raw) {
                self.slab.retire(old, domain);
                removed = true;
            }
        }

        let t1_raw = self.t1.slot(self.t1.index(hash)).handle.load(Ordering::Acquire);
        if SlotHandle::from_u64(t1_raw).is_some() {
            let matches = {
                let guard = pin.pin();
                self.read_entry(t1_raw, hash, key, &guard).is_some()
            };
            if matches && let Some(old) = self.t1.compare_clear(hash, t1_raw) {
                self.slab.retire(old, domain);
                removed = true;
            }
        }

        if self.invalidate_t2(hash, key, domain, pin) {
            removed = true;
        }
        if removed {
            self.bump_invalidate_epoch();
        }
        removed
    }

    /// Atomically transforms an existing entry via lock-free CAS on the owning `T2` slot.
    pub fn fetch_update<const M: usize, const B: usize, F>(
        &self,
        hash: u64,
        key: &K,
        domain: &QsbrDomain<M>,
        pin: &mut impl PinSource<M>,
        mut batch: Option<&mut LocalBatch<B>>,
        mut f: F,
    ) -> Option<V>
    where
        F: FnMut(&V) -> V,
    {
        let base = self.t2.set_base(hash);
        let tag = MainTier::<T2_CAP, MAIN_WAYS>::hash_tag(hash);
        let ways = self.t2.set_slots(base);
        let mut backoff = Backoff::new();

        for attempt in 0..1024 {
            let mut found_in_t2: Option<(usize, u64, V)> = None;
            let mut saw_concurrent_swap = false;
            {
                let guard = pin.pin();
                for (w, slot) in ways.iter().enumerate() {
                    let raw = slot.handle.load(Ordering::Acquire);
                    if SlotHandle::from_u64(raw).is_none()
                        || slot.tag.load(Ordering::Relaxed) != tag
                    {
                        continue;
                    }
                    if let Some((_, entry)) = self.read_entry(raw, hash, key, &guard) {
                        found_in_t2 = Some((w, raw, f(&entry.value)));
                        break;
                    } else if slot.handle.load(Ordering::Acquire) != raw {
                        saw_concurrent_swap = true;
                        break;
                    }
                }
            }

            if let Some((w, old_raw, next_val)) = found_in_t2 {
                let new_handle =
                    self.alloc_with_reclaim(hash, key, &next_val, domain, batch.as_deref_mut())?;
                let slot = &ways[w];
                slot.tag.store(tag, Ordering::Relaxed);
                if slot
                    .handle
                    .compare_exchange(
                        old_raw,
                        new_handle.to_u64(),
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_ok()
                {
                    if let Some(old) = SlotHandle::from_u64(old_raw) {
                        self.slab.retire(old, domain);
                    }
                    self.invalidate_t0(hash, key, domain, pin);
                    self.invalidate_t1(hash, key, domain, pin);
                    return Some(next_val);
                }
                self.slab.retire(new_handle, domain);
                backoff.snooze();
                #[cfg(feature = "std")]
                if attempt >= 64 {
                    std::thread::yield_now();
                }
                #[cfg(not(feature = "std"))]
                let _ = attempt;
                continue;
            }

            if saw_concurrent_swap {
                backoff.snooze();
                #[cfg(feature = "std")]
                if attempt >= 64 {
                    std::thread::yield_now();
                }
                continue;
            }

            // If key only existed in T0 or T1 (e.g. via `warmup`), migrate it cleanly to T2 via CAS.
            let t0_raw = self.t0.load_raw(hash);
            if SlotHandle::from_u64(t0_raw).is_some() {
                let next_val = {
                    let guard = pin.pin();
                    self.read_entry(t0_raw, hash, key, &guard)
                        .map(|(_, e)| f(&e.value))
                };
                if let Some(val) = next_val
                    && let Some(old) = self.t0.compare_clear(hash, t0_raw)
                {
                    self.slab.retire(old, domain);
                    let _ = self.put(hash, key.clone(), val.clone(), domain, pin, batch);
                    return Some(val);
                }
            }

            let t1_raw = self.t1.slot(self.t1.index(hash)).handle.load(Ordering::Acquire);
            if SlotHandle::from_u64(t1_raw).is_some() {
                let next_val = {
                    let guard = pin.pin();
                    self.read_entry(t1_raw, hash, key, &guard)
                        .map(|(_, e)| f(&e.value))
                };
                if let Some(val) = next_val
                    && let Some(old) = self.t1.compare_clear(hash, t1_raw)
                {
                    self.slab.retire(old, domain);
                    let _ = self.put(hash, key.clone(), val.clone(), domain, pin, batch);
                    return Some(val);
                }
            }

            return None;
        }
        None
    }

    /// Clears all entries across `T0`, `T1`, and `T2`, retiring every live slab handle and invalidating TLS caches.
    pub fn clear<const M: usize>(&self, domain: &QsbrDomain<M>) {
        for slot in self.t0.slot_slice() {
            let prev = slot.swap(SlotHandle::EMPTY_RAW, Ordering::AcqRel);
            if let Some(h) = SlotHandle::from_u64(prev) {
                self.slab.retire(h, domain);
            }
        }
        for slot in self.t1.slot_slice() {
            slot.hits.store(0, Ordering::Relaxed);
            let prev = slot.handle.swap(SlotHandle::EMPTY_RAW, Ordering::AcqRel);
            if let Some(h) = SlotHandle::from_u64(prev) {
                self.slab.retire(h, domain);
            }
        }
        for slot in self.t2.slot_slice() {
            slot.hits.store(0, Ordering::Relaxed);
            let prev = slot.handle.swap(SlotHandle::EMPTY_RAW, Ordering::AcqRel);
            if let Some(h) = SlotHandle::from_u64(prev) {
                self.slab.retire(h, domain);
            }
        }
        self.bump_invalidate_epoch();
    }

    /// Scans up to `budget` slab slots and reclaims entries past the QSBR grace period.
    pub fn reclaim_step<const M: usize>(&self, domain: &QsbrDomain<M>, budget: usize) -> usize {
        let start = self.reclaim_cursor.load(Ordering::Relaxed);
        let (count, next) = self.slab.reclaim_scan(domain, start, budget);
        self.reclaim_cursor.store(next, Ordering::Relaxed);
        if count > 0 {
            self.reclaimed.fetch_add(count as u64, Ordering::Relaxed);
        }
        count
    }

    /// Advances the global epoch and sweeps the entire allocated slab region.
    pub fn reclaim_all<const M: usize>(&self, domain: &QsbrDomain<M>) -> usize {
        let _ = domain.advance_epoch();
        let limit = self.slab.allocated_high_water().max(1);
        self.reclaim_step(domain, limit)
    }

    /// Returns global write/eviction/reclaim counters; read-tier counters are populated by `DualCacheFF`.
    pub fn core_stats(&self) -> CacheStatsSnapshot {
        CacheStatsSnapshot {
            tls_hits: 0,
            t0_hits: 0,
            t1_hits: 0,
            t2_hits: 0,
            misses: 0,
            inserts: self.inserts.load(Ordering::Relaxed),
            promotions: self.promotions.load(Ordering::Relaxed),
            evictions: self.evictions.load(Ordering::Relaxed),
            reclaimed: self.reclaimed.load(Ordering::Relaxed),
        }
    }
}
