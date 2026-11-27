#[cfg(feature = "alloc")]
use alloc::boxed::Box;
use core::hash::Hash;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use no_std_tool::sync::Backoff;
use no_std_tool::{
    CachePadded, LocalBatch, QsbrDomain, QsbrGuard, QsbrParticipant, SlotHandle, TaggedSlab,
};

#[cfg(feature = "alloc")]
use no_std_tool::OwnedQsbrParticipant;

use crate::core::config::{DEFAULT_SETS, DEFAULT_TOTAL_CAP, DEFAULT_WAYS, EntryControl};
use crate::core::policy::{
    VISITED_BIT, meta_dist, meta_from_control, meta_pin_count, meta_tag, meta_visited,
    meta_with_dist, meta_with_pin, select_victim_in_set,
};
use crate::core::tiers::{INSTALLING_RAW, SetTable};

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

/// Cumulative observability counters across cache tiers and slab reclamation.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct CacheStatsSnapshot {
    pub tls_hits: u64,
    pub global_hits: u64,
    pub misses: u64,
    pub inserts: u64,
    pub evictions: u64,
    pub pin_rejects: u64,
    pub reclaimed: u64,
}

impl CacheStatsSnapshot {
    /// Total read hits across L1 TLS and global set-associative storage.
    pub const fn total_hits(&self) -> u64 {
        self.tls_hits + self.global_hits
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

/// Bare-metal (`#![no_std]`) zero-heuristic single-copy concurrent cache engine built strictly
/// with safe abstractions from `no_std_tool`.
pub struct DualCacheCore<
    K,
    V,
    const SETS: usize = DEFAULT_SETS,
    const WAYS: usize = DEFAULT_WAYS,
    const TOTAL_CAP: usize = DEFAULT_TOTAL_CAP,
> {
    #[cfg(feature = "alloc")]
    slab: Box<TaggedSlab<CacheEntry<K, V>, TOTAL_CAP>>,
    #[cfg(not(feature = "alloc"))]
    slab: TaggedSlab<CacheEntry<K, V>, TOTAL_CAP>,
    pub table: SetTable<SETS, WAYS>,
    hash_builder: ahash::RandomState,
    reclaim_cursor: CachePadded<AtomicUsize>,
    invalidate_epoch: CachePadded<AtomicU64>,
    inserts: CachePadded<AtomicU64>,
    evictions: CachePadded<AtomicU64>,
    pin_rejects: CachePadded<AtomicU64>,
    reclaimed: CachePadded<AtomicU64>,
}

impl<K, V, const SETS: usize, const WAYS: usize, const TOTAL_CAP: usize> Default
    for DualCacheCore<K, V, SETS, WAYS, TOTAL_CAP>
where
    K: Clone + Eq + Hash,
    V: Clone,
{
    fn default() -> Self {
        Self::new()
    }
}

impl<K, V, const SETS: usize, const WAYS: usize, const TOTAL_CAP: usize>
    DualCacheCore<K, V, SETS, WAYS, TOTAL_CAP>
where
    K: Clone + Eq + Hash,
    V: Clone,
{
    /// Constructs a single-copy cache core using heap allocation under `alloc`.
    #[cfg(feature = "alloc")]
    pub fn new() -> Self {
        Self {
            slab: TaggedSlab::new_boxed(),
            table: SetTable::new(),
            hash_builder: ahash::RandomState::with_seeds(
                HASH_SEED_K0,
                HASH_SEED_K1,
                HASH_SEED_K2,
                HASH_SEED_K3,
            ),
            reclaim_cursor: CachePadded::new(AtomicUsize::new(0)),
            invalidate_epoch: CachePadded::new(AtomicU64::new(1)),
            inserts: CachePadded::new(AtomicU64::new(0)),
            evictions: CachePadded::new(AtomicU64::new(0)),
            pin_rejects: CachePadded::new(AtomicU64::new(0)),
            reclaimed: CachePadded::new(AtomicU64::new(0)),
        }
    }

    /// Constructs a cache core inline for bare-metal `#![no_std]` without heap allocation.
    #[cfg(not(feature = "alloc"))]
    pub fn new() -> Self {
        Self {
            slab: TaggedSlab::new(),
            table: SetTable::new(),
            hash_builder: ahash::RandomState::with_seeds(
                HASH_SEED_K0,
                HASH_SEED_K1,
                HASH_SEED_K2,
                HASH_SEED_K3,
            ),
            reclaim_cursor: CachePadded::new(AtomicUsize::new(0)),
            invalidate_epoch: CachePadded::new(AtomicU64::new(1)),
            inserts: CachePadded::new(AtomicU64::new(0)),
            evictions: CachePadded::new(AtomicU64::new(0)),
            pin_rejects: CachePadded::new(AtomicU64::new(0)),
            reclaimed: CachePadded::new(AtomicU64::new(0)),
        }
    }

    /// Returns a reference to the backing [`TaggedSlab`].
    #[inline(always)]
    pub fn slab(&self) -> &TaggedSlab<CacheEntry<K, V>, TOTAL_CAP> {
        &self.slab
    }

    /// Computes the deterministic 64-bit hash used to address sets and tags.
    #[inline(always)]
    pub fn hash_key(&self, key: &K) -> u64 {
        self.hash_builder.hash_one(key)
    }

    /// Current global invalidation epoch bumped on `remove`/`clear` for O(1) snapshot invalidation.
    #[inline(always)]
    pub fn invalidate_epoch(&self) -> u64 {
        self.invalidate_epoch.load(Ordering::Acquire)
    }

    /// Current monotonicity version of the associative set owning `hash`.
    #[inline(always)]
    pub fn set_version(&self, hash: u64) -> u64 {
        self.table.set(hash).version.load(Ordering::Acquire)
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

    /// Wait-free read-silent lookup returning `(value, set_version)`.
    ///
    /// Performs zero atomic writes when the entry's `visited` bit is already `1`.
    pub fn get_global<const M: usize>(
        &self,
        hash: u64,
        key: &K,
        pin: &mut impl PinSource<M>,
    ) -> Option<(V, u64)> {
        let set = self.table.set(hash);
        let tag = SetTable::<SETS, WAYS>::hash_tag(hash);
        let guard = pin.pin();

        for _ in 0..4 {
            let ver = set.version.load(Ordering::Acquire);
            let mut saw_installing = false;
            for slot in &set.slots {
                let raw = slot.handle.load(Ordering::Acquire);
                if raw == INSTALLING_RAW {
                    saw_installing = true;
                    continue;
                }
                if SlotHandle::from_u64(raw).is_none() {
                    continue;
                }
                let meta = slot.meta.load(Ordering::Relaxed);
                if meta_tag(meta) != tag {
                    continue;
                }
                if let Some((_, entry)) = self.read_entry(raw, hash, key, &guard) {
                    if !meta_visited(meta) {
                        slot.meta.fetch_or(VISITED_BIT, Ordering::Relaxed);
                    }
                    return Some((entry.value.clone(), ver));
                }
            }
            let ver_after = set.version.load(Ordering::Acquire);
            if !saw_installing && ver == ver_after {
                return None;
            }
        }
        None
    }

    /// Inserts or updates `(key, value)` with standard zero-heuristic CLOCK/SIEVE control.
    #[inline]
    pub fn put<const M: usize, const B: usize>(
        &self,
        hash: u64,
        key: K,
        value: V,
        domain: &QsbrDomain<M>,
        pin: &mut impl PinSource<M>,
        batch: Option<&mut LocalBatch<B>>,
    ) -> bool {
        self.put_with_control(
            hash,
            key,
            value,
            EntryControl::standard(),
            domain,
            pin,
            batch,
        )
    }

    /// Inserts or updates `(key, value)` governed strictly by `control` (`EntryControl`).
    ///
    /// Returns `false` cleanly (without corrupting pinned slots) if all candidate victims are
    /// pinned or exceed `control.priority` when `control.strict_priority` is set.
    #[allow(clippy::too_many_arguments)]
    pub fn put_with_control<const M: usize, const B: usize>(
        &self,
        hash: u64,
        key: K,
        value: V,
        control: EntryControl,
        domain: &QsbrDomain<M>,
        pin: &mut impl PinSource<M>,
        batch: Option<&mut LocalBatch<B>>,
    ) -> bool {
        let Some(new_handle) = self.alloc_with_reclaim(hash, &key, &value, domain, batch) else {
            return false;
        };
        let new_raw = new_handle.to_u64();
        let set = self.table.set(hash);
        let tag = SetTable::<SETS, WAYS>::hash_tag(hash);
        let base_meta = meta_from_control(tag, control);
        let mut backoff = Backoff::new();

        for _ in 0..32 {
            let mut raws = [SlotHandle::EMPTY_RAW; WAYS];
            let mut metas = [0u64; WAYS];
            let mut match_way = None;
            let mut empty_way = None;
            let mut saw_installing = false;

            {
                let guard = pin.pin();
                for (w, slot) in set.slots.iter().enumerate() {
                    let raw = slot.handle.load(Ordering::Acquire);
                    raws[w] = raw;
                    if raw == INSTALLING_RAW {
                        saw_installing = true;
                        continue;
                    }
                    if SlotHandle::from_u64(raw).is_none() {
                        if empty_way.is_none() {
                            empty_way = Some(w);
                        }
                        continue;
                    }
                    let meta = slot.meta.load(Ordering::Acquire);
                    metas[w] = meta;
                    if meta_tag(meta) == tag && self.read_entry(raw, hash, &key, &guard).is_some()
                    {
                        match_way = Some(w);
                        break;
                    }
                }
            }

            if let Some(w) = match_way {
                let slot = &set.slots[w];
                let old_raw = raws[w];
                if slot
                    .handle
                    .compare_exchange(old_raw, INSTALLING_RAW, Ordering::SeqCst, Ordering::Relaxed)
                    .is_ok()
                {
                    let prev_meta = slot.meta.load(Ordering::SeqCst);
                    let prev_pins = meta_pin_count(prev_meta);
                    let min_pin = if control.pinned { 1 } else { 0 };
                    let keep_pin = if prev_pins > min_pin {
                        prev_pins
                    } else {
                        min_pin
                    };
                    let updated_meta = meta_with_pin(base_meta, keep_pin);
                    slot.meta.store(updated_meta, Ordering::Relaxed);
                    slot.handle.store(new_raw, Ordering::Release);
                    set.version.fetch_add(1, Ordering::Release);
                    if let Some(old) = SlotHandle::from_u64(old_raw) {
                        self.slab.retire(old, domain);
                    }
                    self.inserts.fetch_add(1, Ordering::Relaxed);
                    return true;
                }
                backoff.snooze();
                continue;
            }

            if saw_installing {
                backoff.snooze();
                continue;
            }

            if let Some(w) = empty_way {
                let slot = &set.slots[w];
                if slot
                    .handle
                    .compare_exchange(
                        SlotHandle::EMPTY_RAW,
                        INSTALLING_RAW,
                        Ordering::SeqCst,
                        Ordering::Relaxed,
                    )
                    .is_ok()
                {
                    slot.meta.store(base_meta, Ordering::Relaxed);
                    slot.handle.store(new_raw, Ordering::Release);
                    set.version.fetch_add(1, Ordering::Release);
                    self.inserts.fetch_add(1, Ordering::Relaxed);
                    return true;
                }
                backoff.snooze();
                continue;
            }

            let hand = set.hand.load(Ordering::Relaxed) as usize;
            let Some(dec) =
                select_victim_in_set(&metas, hand, control.priority, control.strict_priority)
            else {
                self.slab.retire(new_handle, domain);
                self.pin_rejects.fetch_add(1, Ordering::Relaxed);
                return false;
            };

            if dec.clear_visited_mask != 0 {
                for (w, slot) in set.slots.iter().enumerate() {
                    if (dec.clear_visited_mask & (1u16 << w)) != 0 {
                        slot.meta.fetch_and(!VISITED_BIT, Ordering::Relaxed);
                    }
                }
            }

            let victim_slot = &set.slots[dec.way];
            let victim_raw = raws[dec.way];
            if victim_slot
                .handle
                .compare_exchange(
                    victim_raw,
                    INSTALLING_RAW,
                    Ordering::SeqCst,
                    Ordering::Relaxed,
                )
                .is_err()
            {
                backoff.snooze();
                continue;
            }

            // Dekker-ordered check against concurrent `pin_key`: never evict a newly pinned slot.
            let fresh_meta = victim_slot.meta.load(Ordering::SeqCst);
            if meta_pin_count(fresh_meta) > 0 {
                victim_slot.handle.store(victim_raw, Ordering::Release);
                backoff.snooze();
                continue;
            }

            set.hand.store(dec.next_hand as u8, Ordering::Relaxed);
            victim_slot.meta.store(base_meta, Ordering::Relaxed);
            victim_slot.handle.store(new_raw, Ordering::Release);
            set.version.fetch_add(1, Ordering::Release);
            if let Some(old) = SlotHandle::from_u64(victim_raw) {
                self.slab.retire(old, domain);
                self.evictions.fetch_add(1, Ordering::Relaxed);
            }
            self.inserts.fetch_add(1, Ordering::Relaxed);
            return true;
        }

        self.slab.retire(new_handle, domain);
        false
    }

    fn mutate_slot_meta<const M: usize, F>(
        &self,
        hash: u64,
        key: &K,
        pin: &mut impl PinSource<M>,
        mut f: F,
    ) -> bool
    where
        F: FnMut(u64) -> Option<u64>,
    {
        let set = self.table.set(hash);
        let tag = SetTable::<SETS, WAYS>::hash_tag(hash);
        let mut backoff = Backoff::new();

        for _ in 0..16 {
            let guard = pin.pin();
            let mut found = None;
            let mut saw_installing = false;

            for slot in &set.slots {
                let raw = slot.handle.load(Ordering::Acquire);
                if raw == INSTALLING_RAW {
                    saw_installing = true;
                    continue;
                }
                if SlotHandle::from_u64(raw).is_none() {
                    continue;
                }
                let meta = slot.meta.load(Ordering::Acquire);
                if meta_tag(meta) == tag && self.read_entry(raw, hash, key, &guard).is_some() {
                    found = Some((slot, raw, meta));
                    break;
                }
            }
            drop(guard);

            let Some((slot, raw, cur_meta)) = found else {
                if saw_installing {
                    backoff.snooze();
                    continue;
                }
                return false;
            };

            let Some(next_meta) = f(cur_meta) else {
                return false;
            };
            if slot
                .meta
                .compare_exchange(cur_meta, next_meta, Ordering::SeqCst, Ordering::Relaxed)
                .is_ok()
            {
                if slot.handle.load(Ordering::SeqCst) == raw {
                    return true;
                }
                backoff.snooze();
                continue;
            }
            backoff.snooze();
        }
        false
    }

    /// Increments the explicit non-evictable pin reference count on `key` (saturating at `u16::MAX`).
    pub fn pin_key<const M: usize>(
        &self,
        hash: u64,
        key: &K,
        pin: &mut impl PinSource<M>,
    ) -> bool {
        self.mutate_slot_meta(hash, key, pin, |m| {
            let pins = meta_pin_count(m).saturating_add(1);
            Some(meta_with_pin(m, pins))
        })
    }

    /// Decrements the explicit pin reference count on `key` (returns `false` if absent or already `0`).
    pub fn unpin_key<const M: usize>(
        &self,
        hash: u64,
        key: &K,
        pin: &mut impl PinSource<M>,
    ) -> bool {
        self.mutate_slot_meta(hash, key, pin, |m| {
            let pins = meta_pin_count(m);
            if pins == 0 {
                None
            } else {
                Some(meta_with_pin(m, pins - 1))
            }
        })
    }

    /// Updates the explicit Belady MIN next-use lookahead distance for `key`.
    pub fn set_lookahead<const M: usize>(
        &self,
        hash: u64,
        key: &K,
        next_use_dist: u32,
        pin: &mut impl PinSource<M>,
    ) -> bool {
        self.mutate_slot_meta(hash, key, pin, |m| {
            if meta_dist(m) == next_use_dist {
                Some(m)
            } else {
                Some(meta_with_dist(m, next_use_dist))
            }
        })
    }

    /// Removes `key` from its associative set and bumps both `set.version` and `invalidate_epoch`.
    pub fn remove<const M: usize>(
        &self,
        hash: u64,
        key: &K,
        domain: &QsbrDomain<M>,
        pin: &mut impl PinSource<M>,
    ) -> bool {
        let set = self.table.set(hash);
        let tag = SetTable::<SETS, WAYS>::hash_tag(hash);
        let mut backoff = Backoff::new();

        for _ in 0..16 {
            let guard = pin.pin();
            let mut found = None;
            let mut saw_installing = false;

            for slot in &set.slots {
                let raw = slot.handle.load(Ordering::Acquire);
                if raw == INSTALLING_RAW {
                    saw_installing = true;
                    continue;
                }
                if SlotHandle::from_u64(raw).is_none() {
                    continue;
                }
                let meta = slot.meta.load(Ordering::Acquire);
                if meta_tag(meta) == tag && self.read_entry(raw, hash, key, &guard).is_some() {
                    found = Some((slot, raw));
                    break;
                }
            }
            drop(guard);

            let Some((slot, raw)) = found else {
                if saw_installing {
                    backoff.snooze();
                    continue;
                }
                return false;
            };

            if slot
                .handle
                .compare_exchange(raw, INSTALLING_RAW, Ordering::SeqCst, Ordering::Relaxed)
                .is_ok()
            {
                slot.meta.store(0, Ordering::Relaxed);
                slot.handle.store(SlotHandle::EMPTY_RAW, Ordering::Release);
                set.version.fetch_add(1, Ordering::Release);
                self.bump_invalidate_epoch();
                if let Some(old) = SlotHandle::from_u64(raw) {
                    self.slab.retire(old, domain);
                }
                return true;
            }
            backoff.snooze();
        }
        false
    }

    /// Atomically transforms an existing entry via CAS on its owning single-copy slot.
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
        let set = self.table.set(hash);
        let tag = SetTable::<SETS, WAYS>::hash_tag(hash);
        let mut backoff = Backoff::new();

        for attempt in 0..1024 {
            let mut found: Option<(usize, u64, V)> = None;
            let mut saw_installing = false;
            {
                let guard = pin.pin();
                for (w, slot) in set.slots.iter().enumerate() {
                    let raw = slot.handle.load(Ordering::Acquire);
                    if raw == INSTALLING_RAW {
                        saw_installing = true;
                        continue;
                    }
                    if SlotHandle::from_u64(raw).is_none() {
                        continue;
                    }
                    let meta = slot.meta.load(Ordering::Relaxed);
                    if meta_tag(meta) != tag {
                        continue;
                    }
                    if let Some((_, entry)) = self.read_entry(raw, hash, key, &guard) {
                        found = Some((w, raw, f(&entry.value)));
                        break;
                    } else if slot.handle.load(Ordering::Acquire) != raw {
                        saw_installing = true;
                        break;
                    }
                }
            }

            if let Some((w, old_raw, next_val)) = found {
                let new_handle =
                    self.alloc_with_reclaim(hash, key, &next_val, domain, batch.as_deref_mut())?;
                let slot = &set.slots[w];
                if slot
                    .handle
                    .compare_exchange(old_raw, INSTALLING_RAW, Ordering::SeqCst, Ordering::Relaxed)
                    .is_ok()
                {
                    let cur_meta = slot.meta.load(Ordering::SeqCst);
                    slot.meta.store(cur_meta | VISITED_BIT, Ordering::Relaxed);
                    slot.handle.store(new_handle.to_u64(), Ordering::Release);
                    set.version.fetch_add(1, Ordering::Release);
                    if let Some(old) = SlotHandle::from_u64(old_raw) {
                        self.slab.retire(old, domain);
                    }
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

            if saw_installing {
                backoff.snooze();
                #[cfg(feature = "std")]
                if attempt >= 64 {
                    std::thread::yield_now();
                }
                continue;
            }

            return None;
        }
        None
    }

    /// Clears all associative sets, retires live slab handles, and bumps invalidation epochs.
    pub fn clear<const M: usize>(&self, domain: &QsbrDomain<M>) {
        for set in self.table.sets_slice() {
            for slot in &set.slots {
                let mut backoff = Backoff::new();
                loop {
                    let cur = slot.handle.load(Ordering::Acquire);
                    if cur == INSTALLING_RAW {
                        backoff.snooze();
                        continue;
                    }
                    if cur == SlotHandle::EMPTY_RAW {
                        slot.meta.store(0, Ordering::Relaxed);
                        break;
                    }
                    if slot
                        .handle
                        .compare_exchange(cur, INSTALLING_RAW, Ordering::SeqCst, Ordering::Relaxed)
                        .is_ok()
                    {
                        slot.meta.store(0, Ordering::Relaxed);
                        slot.handle.store(SlotHandle::EMPTY_RAW, Ordering::Release);
                        if let Some(h) = SlotHandle::from_u64(cur) {
                            self.slab.retire(h, domain);
                        }
                        break;
                    }
                }
            }
            set.hand.store(0, Ordering::Relaxed);
            set.version.fetch_add(1, Ordering::Release);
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

    /// Global engine statistics snapshot (`tls_hits`, `global_hits`, `misses` filled by wrapper).
    pub fn core_stats(&self) -> CacheStatsSnapshot {
        CacheStatsSnapshot {
            tls_hits: 0,
            global_hits: 0,
            misses: 0,
            inserts: self.inserts.load(Ordering::Relaxed),
            evictions: self.evictions.load(Ordering::Relaxed),
            pin_rejects: self.pin_rejects.load(Ordering::Relaxed),
            reclaimed: self.reclaimed.load(Ordering::Relaxed),
        }
    }
}
