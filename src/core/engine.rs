#[cfg(feature = "alloc")]
use alloc::boxed::Box;
use core::hash::Hash;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use no_std_tool::sync::Backoff;
use no_std_tool::{
    CachePadded, LocalBatch, LocalSlabPool, QsbrDomain, QsbrGuard, QsbrParticipant, SlotHandle,
    TaggedSlab,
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

/// Non-atomic per-thread engine counters accumulated in [`crate::tls::TlsHandle`] and flushed
/// periodically to cache-padded shards.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct LocalOpCounters {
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

/// Internal allocation/retirement backend unifying `no_std` `LocalBatch` and pooled `LocalSlabPool`.
enum AllocSink<'a, const B: usize, const R: usize> {
    Batch(Option<&'a mut LocalBatch<B>>),
    Pool(&'a mut LocalSlabPool<B, R>),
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

    fn alloc_sink_with_reclaim<const M: usize, const B: usize, const R: usize>(
        &self,
        hash: u64,
        key: &K,
        value: &V,
        domain: &QsbrDomain<M>,
        sink: &mut AllocSink<'_, B, R>,
        mut local_stats: Option<&mut LocalOpCounters>,
    ) -> Option<SlotHandle> {
        if let AllocSink::Pool(pool) = sink
            && pool.free_len() == 0
            && pool.retired_len() > 0
        {
            let drained = self.slab.drain_retired_pooled(domain, pool);
            if let Some(st) = local_stats.as_deref_mut() {
                st.reclaimed += drained as u64;
            }
        }
        let entry = CacheEntry {
            hash,
            key: key.clone(),
            value: value.clone(),
        };
        let allocated = match sink {
            AllocSink::Batch(Some(b)) => self.slab.alloc_batched(entry, b),
            AllocSink::Batch(None) => self.slab.alloc(entry),
            AllocSink::Pool(pool) => self.slab.alloc_pooled(entry, domain, pool),
        };
        if allocated.is_some() {
            return allocated;
        }
        let mut backoff = Backoff::new();
        let max_tries = if cfg!(feature = "std") { 128 } else { 16 };
        for attempt in 0..max_tries {
            let _ = domain.advance_epoch();
            let drained = if let AllocSink::Pool(pool) = sink {
                let d = self.slab.drain_retired_pooled(domain, pool);
                if let Some(st) = local_stats.as_deref_mut() {
                    st.reclaimed += d as u64;
                }
                d
            } else {
                0
            };
            let freed = self.reclaim_step(domain, 256);
            if drained > 0 || freed > 0 {
                let retry_entry = CacheEntry {
                    hash,
                    key: key.clone(),
                    value: value.clone(),
                };
                let retried = match sink {
                    AllocSink::Batch(Some(b)) => self.slab.alloc_batched(retry_entry, b),
                    AllocSink::Batch(None) => self.slab.alloc(retry_entry),
                    AllocSink::Pool(pool) => self.slab.alloc_pooled(retry_entry, domain, pool),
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
    fn ensure_pending_handle_sink<const M: usize, const B: usize, const R: usize>(
        &self,
        hash: u64,
        key_val: &mut Option<(K, V)>,
        pending_handle: &mut Option<SlotHandle>,
        domain: &QsbrDomain<M>,
        sink: &mut AllocSink<'_, B, R>,
        local_stats: Option<&mut LocalOpCounters>,
    ) -> Option<SlotHandle> {
        if let Some(sh) = *pending_handle {
            return Some(sh);
        }
        let (k, v) = key_val.take()?;
        let has_local_free = match sink {
            AllocSink::Batch(Some(b)) => !b.is_empty(),
            AllocSink::Batch(None) => false,
            AllocSink::Pool(p) => p.free_len() > 0,
        };
        let sh = if has_local_free {
            let entry = CacheEntry {
                hash,
                key: k,
                value: v,
            };
            match sink {
                AllocSink::Batch(Some(b)) => self.slab.alloc_batched(entry, b)?,
                AllocSink::Pool(p) => self.slab.alloc_pooled(entry, domain, p)?,
                AllocSink::Batch(None) => unreachable!(),
            }
        } else {
            self.alloc_sink_with_reclaim(hash, &k, &v, domain, sink, local_stats)?
        };
        *pending_handle = Some(sh);
        Some(sh)
    }

    #[inline(always)]
    fn retire_with_sink<const M: usize, const B: usize, const R: usize>(
        &self,
        handle: SlotHandle,
        domain: &QsbrDomain<M>,
        sink: &mut AllocSink<'_, B, R>,
        local_stats: Option<&mut LocalOpCounters>,
    ) {
        if let AllocSink::Pool(pool) = sink {
            if pool.retired_len() >= pool.retired_capacity() {
                let drained = self.slab.drain_retired_pooled(domain, pool);
                if let Some(st) = local_stats {
                    st.reclaimed += drained as u64;
                }
            }
            let _ = self.slab.retire_pooled(handle, domain, pool);
        } else {
            self.slab.retire(handle, domain);
        }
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
        let (val, ver, _) = self.get_global_with(hash, key, pin, None, |v, _| v.clone())?;
        Some((val, ver))
    }

    /// Wait-free read-silent zero-clone lookup invoking `f(&value, was_visited)` on hit.
    ///
    /// Uses packed SWAR tags on [`CacheSet`] to skip non-matching ways without reading slab
    /// entries, and reuses `known_set_ver` on attempt 0 to avoid duplicate `set.version` loads.
    #[inline]
    pub fn get_global_with<const M: usize, F, R>(
        &self,
        hash: u64,
        key: &K,
        pin: &mut impl PinSource<M>,
        known_set_ver: Option<u64>,
        f: F,
    ) -> Option<(R, u64, bool)>
    where
        F: FnOnce(&V, bool) -> R,
    {
        let set = self.table.set(hash);
        let tag = SetTable::<SETS, WAYS>::hash_tag(hash);
        let guard = pin.pin();

        for attempt in 0..8 {
            let ver = match (attempt, known_set_ver) {
                (0, Some(v)) => v,
                _ => set.version.load(Ordering::Acquire),
            };
            let (mut mask, shift) = set.swar_match_mask(hash);
            let mut saw_installing = false;
            while mask != 0 {
                let w = (mask.trailing_zeros() >> shift) as usize;
                mask &= mask - 1;
                let slot = &set.slots[w];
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
                    let was_visited = meta_visited(meta);
                    if !was_visited {
                        slot.meta.fetch_or(VISITED_BIT, Ordering::Relaxed);
                    }
                    return Some((f(&entry.value, was_visited), ver, was_visited));
                } else if slot.handle.load(Ordering::Acquire) != raw {
                    saw_installing = true;
                }
            }
            let ver_after = set.version.load(Ordering::Acquire);
            if !saw_installing && ver == ver_after {
                return None;
            }
        }
        None
    }

    /// Inserts or updates `(key, value)` with standard zero-heuristic SIEVE/CLOCK control.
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
        let mut sink: AllocSink<'_, B, 1> = AllocSink::Batch(batch);
        self.put_with_control_sink(hash, key, value, control, domain, pin, &mut sink, None)
    }

    /// Pooled `put_with_control` using O(1) per-thread `LocalSlabPool` direct recycling and
    /// non-atomic `LocalOpCounters`.
    #[allow(clippy::too_many_arguments)]
    pub fn put_with_control_pooled<const M: usize, const B: usize, const R: usize>(
        &self,
        hash: u64,
        key: K,
        value: V,
        control: EntryControl,
        domain: &QsbrDomain<M>,
        pin: &mut impl PinSource<M>,
        pool: &mut LocalSlabPool<B, R>,
        local_stats: &mut LocalOpCounters,
    ) -> bool {
        let mut sink = AllocSink::Pool(pool);
        self.put_with_control_sink(
            hash,
            key,
            value,
            control,
            domain,
            pin,
            &mut sink,
            Some(local_stats),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn put_with_control_sink<const M: usize, const B: usize, const R: usize>(
        &self,
        hash: u64,
        key: K,
        value: V,
        control: EntryControl,
        domain: &QsbrDomain<M>,
        pin: &mut impl PinSource<M>,
        sink: &mut AllocSink<'_, B, R>,
        mut local_stats: Option<&mut LocalOpCounters>,
    ) -> bool {
        let set = self.table.set(hash);
        let tag = SetTable::<SETS, WAYS>::hash_tag(hash);
        let base_meta = meta_from_control(tag, control);
        let mut backoff = Backoff::new();
        let mut pending_handle: Option<SlotHandle> = None;
        let mut key_val = Some((key, value));

        for _ in 0..32 {
            let mut raws = [SlotHandle::EMPTY_RAW; WAYS];
            let mut metas = [0u64; WAYS];
            let mut match_way = None;
            let mut empty_way = None;
            let mut saw_installing = false;

            {
                let guard = pin.pin();
                let key_ref: &K = if let Some((ref k, _)) = key_val {
                    k
                } else if let Some(sh) = pending_handle {
                    let Some(entry) = self.slab.get(sh, &guard) else {
                        break;
                    };
                    &entry.key
                } else {
                    break;
                };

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
                    if meta_tag(meta) == tag && self.read_entry(raw, hash, key_ref, &guard).is_some()
                    {
                        match_way = Some(w);
                        break;
                    }
                }
            }

            if let Some(w) = match_way {
                let Some(new_handle) = self.ensure_pending_handle_sink(
                    hash,
                    &mut key_val,
                    &mut pending_handle,
                    domain,
                    sink,
                    local_stats.as_deref_mut(),
                ) else {
                    return false;
                };
                let new_raw = new_handle.to_u64();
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
                        self.retire_with_sink(old, domain, sink, local_stats.as_deref_mut());
                    }
                    if let Some(st) = local_stats.as_deref_mut() {
                        st.inserts += 1;
                    } else {
                        self.inserts.fetch_add(1, Ordering::Relaxed);
                    }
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
                let Some(new_handle) = self.ensure_pending_handle_sink(
                    hash,
                    &mut key_val,
                    &mut pending_handle,
                    domain,
                    sink,
                    local_stats.as_deref_mut(),
                ) else {
                    return false;
                };
                let new_raw = new_handle.to_u64();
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
                    set.set_lane_tag(w, hash);
                    slot.handle.store(new_raw, Ordering::Release);
                    set.version.fetch_add(1, Ordering::Release);
                    if let Some(st) = local_stats.as_deref_mut() {
                        st.inserts += 1;
                    } else {
                        self.inserts.fetch_add(1, Ordering::Relaxed);
                    }
                    return true;
                }
                backoff.snooze();
                continue;
            }

            // Pre-check strict_priority / full-pinned rejection BEFORE allocating a slab slot.
            let hand = set.hand.load(Ordering::Relaxed) as usize;
            let Some(dec) =
                select_victim_in_set(&metas, hand, control.priority, control.strict_priority)
            else {
                if let Some(leftover) = pending_handle.take() {
                    self.retire_with_sink(leftover, domain, sink, local_stats.as_deref_mut());
                }
                if let Some(st) = local_stats.as_deref_mut() {
                    st.pin_rejects += 1;
                } else {
                    self.pin_rejects.fetch_add(1, Ordering::Relaxed);
                }
                return false;
            };

            let Some(new_handle) = self.ensure_pending_handle_sink(
                hash,
                &mut key_val,
                &mut pending_handle,
                domain,
                sink,
                local_stats.as_deref_mut(),
            ) else {
                return false;
            };
            let new_raw = new_handle.to_u64();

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
            set.set_lane_tag(dec.way, hash);
            victim_slot.handle.store(new_raw, Ordering::Release);
            set.version.fetch_add(1, Ordering::Release);
            if let Some(old) = SlotHandle::from_u64(victim_raw) {
                self.retire_with_sink(old, domain, sink, local_stats.as_deref_mut());
                if let Some(st) = local_stats.as_deref_mut() {
                    st.evictions += 1;
                } else {
                    self.evictions.fetch_add(1, Ordering::Relaxed);
                }
            }
            if let Some(st) = local_stats.as_deref_mut() {
                st.inserts += 1;
            } else {
                self.inserts.fetch_add(1, Ordering::Relaxed);
            }
            return true;
        }

        if let Some(leftover) = pending_handle {
            self.retire_with_sink(leftover, domain, sink, local_stats);
        }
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
            let (mut mask, shift) = set.swar_match_mask(hash);

            while mask != 0 {
                let w = (mask.trailing_zeros() >> shift) as usize;
                mask &= mask - 1;
                let slot = &set.slots[w];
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
                } else if slot.handle.load(Ordering::Acquire) != raw {
                    saw_installing = true;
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
        self.remove_impl::<M, 1, 1>(hash, key, domain, pin, None, None)
    }

    /// Removes `key` from its associative set, retiring the old slab entry into `pool`.
    pub fn remove_pooled<const M: usize, const B: usize, const R: usize>(
        &self,
        hash: u64,
        key: &K,
        domain: &QsbrDomain<M>,
        pin: &mut impl PinSource<M>,
        pool: &mut LocalSlabPool<B, R>,
        local_stats: &mut LocalOpCounters,
    ) -> bool {
        self.remove_impl(hash, key, domain, pin, Some(pool), Some(local_stats))
    }

    fn remove_impl<const M: usize, const B: usize, const R: usize>(
        &self,
        hash: u64,
        key: &K,
        domain: &QsbrDomain<M>,
        pin: &mut impl PinSource<M>,
        pool: Option<&mut LocalSlabPool<B, R>>,
        local_stats: Option<&mut LocalOpCounters>,
    ) -> bool {
        let set = self.table.set(hash);
        let tag = SetTable::<SETS, WAYS>::hash_tag(hash);
        let mut backoff = Backoff::new();

        for _ in 0..16 {
            let guard = pin.pin();
            let mut found = None;
            let mut saw_installing = false;
            let (mut mask, shift) = set.swar_match_mask(hash);

            while mask != 0 {
                let w = (mask.trailing_zeros() >> shift) as usize;
                mask &= mask - 1;
                let slot = &set.slots[w];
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
                    found = Some((w, slot, raw));
                    break;
                } else if slot.handle.load(Ordering::Acquire) != raw {
                    saw_installing = true;
                }
            }
            drop(guard);

            let Some((w, slot, raw)) = found else {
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
                set.clear_lane_tag(w);
                slot.handle.store(SlotHandle::EMPTY_RAW, Ordering::Release);
                set.version.fetch_add(1, Ordering::Release);
                self.bump_invalidate_epoch();
                if let Some(old) = SlotHandle::from_u64(raw) {
                    let mut sink = match pool {
                        Some(p) => AllocSink::Pool(p),
                        None => AllocSink::Batch(None),
                    };
                    self.retire_with_sink(old, domain, &mut sink, local_stats);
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
        batch: Option<&mut LocalBatch<B>>,
        f: F,
    ) -> Option<V>
    where
        F: FnMut(&V) -> V,
    {
        let mut sink: AllocSink<'_, B, 1> = AllocSink::Batch(batch);
        self.fetch_update_sink(hash, key, domain, pin, &mut sink, None, f)
    }

    /// Pooled variant of `fetch_update` using per-thread `LocalSlabPool` direct recycling.
    #[allow(clippy::too_many_arguments)]
    pub fn fetch_update_pooled<const M: usize, const B: usize, const R: usize, F>(
        &self,
        hash: u64,
        key: &K,
        domain: &QsbrDomain<M>,
        pin: &mut impl PinSource<M>,
        pool: &mut LocalSlabPool<B, R>,
        local_stats: &mut LocalOpCounters,
        f: F,
    ) -> Option<V>
    where
        F: FnMut(&V) -> V,
    {
        let mut sink = AllocSink::Pool(pool);
        self.fetch_update_sink(hash, key, domain, pin, &mut sink, Some(local_stats), f)
    }

    #[allow(clippy::too_many_arguments)]
    fn fetch_update_sink<const M: usize, const B: usize, const R: usize, F>(
        &self,
        hash: u64,
        key: &K,
        domain: &QsbrDomain<M>,
        pin: &mut impl PinSource<M>,
        sink: &mut AllocSink<'_, B, R>,
        mut local_stats: Option<&mut LocalOpCounters>,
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
                let (mut mask, shift) = set.swar_match_mask(hash);
                while mask != 0 {
                    let w = (mask.trailing_zeros() >> shift) as usize;
                    mask &= mask - 1;
                    let slot = &set.slots[w];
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
                let new_handle = self.alloc_sink_with_reclaim(
                    hash,
                    key,
                    &next_val,
                    domain,
                    sink,
                    local_stats.as_deref_mut(),
                )?;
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
                        self.retire_with_sink(old, domain, sink, local_stats.as_deref_mut());
                    }
                    return Some(next_val);
                }
                self.retire_with_sink(new_handle, domain, sink, local_stats.as_deref_mut());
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
            set.tags.store(0, Ordering::Release);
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
