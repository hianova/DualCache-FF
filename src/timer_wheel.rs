//! Bare-metal (`#![no_std]`) 2-level Hierarchical Hashed Timer Wheel, generation-tagged
//! cancellation tokens, and concurrent [`TtlDualCache`] integration.
//!
//! Built strictly with `#![forbid(unsafe_code)]` and `no_std_tool::CachePadded` to eliminate
//! cross-core false sharing on wheel metadata and bucket heads.
//!
//! # Timing Invariants (Matching Lean 4 Model)
//! - **Eligibility (`deadline <= now_tick`)**: No timer ever fires while `now_tick < deadline`.
//! - **Stale-generation inertness**: Every slot carries a monotonic non-zero `generation: u32`
//!   bumped on cancel, expiry, and clear; stale [`TimerToken`] / [`WheelToken`] values are inert
//!   on cancellation and never mis-evict a newer entry occupying the same slot.
//! - **Idle zero-wakeup invariant**: `next_deadline_tick()` returns `None` whenever `is_empty()`
//!   is `true`, allowing event-driven daemons to execute `0` wakeups/sec when idle.

#[cfg(feature = "alloc")]
use alloc::{collections::BTreeMap, vec::Vec};
#[cfg(feature = "alloc")]
use core::hash::Hash;
#[cfg(feature = "alloc")]
use core::sync::atomic::{AtomicU64, Ordering};

use no_std_tool::CachePadded;
#[cfg(feature = "alloc")]
use no_std_tool::sync::{SpinMutex, SpinMutexGuard};

#[cfg(feature = "alloc")]
use crate::core::config::{
    DEFAULT_MAX_THREADS, DEFAULT_SETS, DEFAULT_TLS_CAP, DEFAULT_TOTAL_CAP, DEFAULT_WAYS,
    EntryControl,
};
#[cfg(feature = "alloc")]
use crate::core::engine::CacheStatsSnapshot;
#[cfg(feature = "alloc")]
use crate::{DualCacheFF, TlsHandle};

/// Default L0 wheel bucket count (`64` ticks per L0 revolution).
pub const DEFAULT_L0_BUCKETS: usize = 64;
/// Default L1 wheel bucket count (`64` L0-epochs => `4096` ticks horizon without overflow).
pub const DEFAULT_L1_BUCKETS: usize = 64;

const NONE_IDX: u32 = u32::MAX;
#[cfg(feature = "alloc")]
const WRITE_STRIPES: usize = 64;

/// Pure timing eligibility predicate matching the Lean 4 model: a timer with `deadline_tick`
/// is eligible to fire at `now_tick` if and only if `deadline_tick <= now_tick`.
#[inline(always)]
pub const fn is_deadline_eligible(deadline_tick: u64, now_tick: u64) -> bool {
    deadline_tick <= now_tick
}

/// Pure generation liveness predicate: a token is live only when its slot is active and
/// its generation matches the slot's current generation.
#[inline(always)]
pub const fn is_token_generation_live(token_gen: u32, slot_gen: u32, active: bool) -> bool {
    active && token_gen == slot_gen
}

#[inline(always)]
const fn next_generation(generation: u32) -> u32 {
    let next = generation.wrapping_add(1);
    if next == 0 { 1 } else { next }
}

#[inline(always)]
const fn l0_range_mask(bitmap: u64, start_l0: usize, end_l0_inclusive: usize) -> u64 {
    let start_mask = !0u64 << start_l0;
    let end_mask = !0u64 >> (63 - end_l0_inclusive);
    bitmap & start_mask & end_mask
}

/// Returns the smallest `d in 1..=l1_len` whose L1 bucket `(cur_l1 + d) & (l1_len - 1)` is set.
#[inline(always)]
const fn l1_earliest_offset(bitmap: u64, cur_l1: usize, l1_len: usize) -> Option<usize> {
    if bitmap == 0 {
        return None;
    }
    let shift = (cur_l1 + 1) as u32;
    let hi = if shift < 64 { bitmap >> shift } else { 0 };
    if hi != 0 {
        Some(1 + hi.trailing_zeros() as usize)
    } else {
        Some((l1_len - cur_l1) + bitmap.trailing_zeros() as usize)
    }
}

#[inline(always)]
const fn validate_wheel_dims(l0: usize, l1: usize) {
    assert!(
        l0 > 0 && l0 <= 64 && l0.is_power_of_two(),
        "L0 must be a power of two in 1..=64"
    );
    assert!(
        l1 > 0 && l1 <= 64 && l1.is_power_of_two(),
        "L1 must be a power of two in 1..=64"
    );
}

/// Compact generation-tagged cancellation token for [`FixedTimerWheel`].
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct TimerToken {
    pub slot: u16,
    pub generation: u32,
}

impl TimerToken {
    /// Creates a [`TimerToken`] from raw `(slot, generation)` coordinates.
    #[inline(always)]
    pub const fn new(slot: u16, generation: u32) -> Self {
        Self { slot, generation }
    }
}

#[derive(Copy, Clone, Debug)]
struct L0Bucket {
    head: u32,
    tail: u32,
}

impl L0Bucket {
    const fn empty() -> Self {
        Self {
            head: NONE_IDX,
            tail: NONE_IDX,
        }
    }
}

#[derive(Copy, Clone, Debug)]
struct L1Bucket {
    head: u32,
    tail: u32,
    min_deadline: u64,
    min_dirty: bool,
}

impl L1Bucket {
    const fn empty() -> Self {
        Self {
            head: NONE_IDX,
            tail: NONE_IDX,
            min_deadline: u64::MAX,
            min_dirty: false,
        }
    }

    #[inline(always)]
    fn record_push(&mut self, deadline: u64, was_empty: bool) {
        if was_empty || deadline < self.min_deadline {
            self.min_deadline = deadline;
            self.min_dirty = false;
        }
    }

    #[inline(always)]
    fn record_remove(&mut self, deadline: u64) {
        if self.head == NONE_IDX {
            self.min_deadline = u64::MAX;
            self.min_dirty = false;
        } else if deadline <= self.min_deadline {
            self.min_dirty = true;
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum FixedBucketLoc {
    Free,
    L0(u8),
    L1(u8),
}

struct FixedSlot<T> {
    payload: Option<T>,
    deadline: u64,
    generation: u32,
    prev: u32,
    next: u32,
    bucket: FixedBucketLoc,
}

impl<T> FixedSlot<T> {
    const fn empty() -> Self {
        Self {
            payload: None,
            deadline: 0,
            generation: 1,
            prev: NONE_IDX,
            next: NONE_IDX,
            bucket: FixedBucketLoc::Free,
        }
    }
}

trait LinkAccess {
    fn link_prev(&self) -> u32;
    fn link_next(&self) -> u32;
    fn set_link_prev(&mut self, prev: u32);
    fn set_link_next(&mut self, next: u32);
}

impl<T> LinkAccess for FixedSlot<T> {
    #[inline(always)]
    fn link_prev(&self) -> u32 {
        self.prev
    }
    #[inline(always)]
    fn link_next(&self) -> u32 {
        self.next
    }
    #[inline(always)]
    fn set_link_prev(&mut self, prev: u32) {
        self.prev = prev;
    }
    #[inline(always)]
    fn set_link_next(&mut self, next: u32) {
        self.next = next;
    }
}

#[inline]
fn list_push_back<S: LinkAccess>(slots: &mut [S], head: &mut u32, tail: &mut u32, idx: usize) {
    let old_tail = *tail;
    slots[idx].set_link_prev(old_tail);
    slots[idx].set_link_next(NONE_IDX);
    if old_tail != NONE_IDX {
        slots[old_tail as usize].set_link_next(idx as u32);
    } else {
        *head = idx as u32;
    }
    *tail = idx as u32;
}

#[inline]
fn list_unlink<S: LinkAccess>(slots: &mut [S], head: &mut u32, tail: &mut u32, idx: usize) {
    let prev = slots[idx].link_prev();
    let next = slots[idx].link_next();
    if prev != NONE_IDX {
        slots[prev as usize].set_link_next(next);
    } else {
        *head = next;
    }
    if next != NONE_IDX {
        slots[next as usize].set_link_prev(prev);
    } else {
        *tail = prev;
    }
    slots[idx].set_link_prev(NONE_IDX);
    slots[idx].set_link_next(NONE_IDX);
}

#[derive(Copy, Clone, Debug)]
struct WheelMeta {
    current_tick: u64,
    len: usize,
    next_uninit: usize,
    free_head: u32,
    l0_bitmap: u64,
    l1_bitmap: u64,
}

impl WheelMeta {
    const fn new() -> Self {
        Self {
            current_tick: 0,
            len: 0,
            next_uninit: 0,
            free_head: NONE_IDX,
            l0_bitmap: 0,
            l1_bitmap: 0,
        }
    }
}

/// Bare-metal (`#![no_std]`, zero `alloc`) fixed-capacity 2-level Hierarchical Hashed Timer Wheel
/// with O(1) bitmap dispatch, L1->L0 cascade across wraparound, and generation-tagged cancellation.
///
/// Default dimensions `L0 = 64, L1 = 64` provide a `4096`-tick horizon without overflow.
pub struct FixedTimerWheel<
    T,
    const SLOTS: usize,
    const L0: usize = DEFAULT_L0_BUCKETS,
    const L1: usize = DEFAULT_L1_BUCKETS,
> {
    meta: CachePadded<WheelMeta>,
    l0: CachePadded<[L0Bucket; L0]>,
    l1: CachePadded<[L1Bucket; L1]>,
    slots: [FixedSlot<T>; SLOTS],
}

impl<T, const SLOTS: usize, const L0: usize, const L1: usize> Default
    for FixedTimerWheel<T, SLOTS, L0, L1>
{
    fn default() -> Self {
        Self::new()
    }
}

impl<T, const SLOTS: usize, const L0: usize, const L1: usize> FixedTimerWheel<T, SLOTS, L0, L1> {
    const L0_BITS: u32 = L0.trailing_zeros();
    const L0_MASK: usize = L0 - 1;
    const L1_MASK: usize = L1 - 1;
    const HORIZON: u64 = (L0 as u64) * (L1 as u64);

    /// Creates an empty bare-metal timer wheel starting at tick `0`.
    pub const fn new() -> Self {
        assert!(
            SLOTS > 0 && SLOTS <= (u16::MAX as usize) + 1,
            "SLOTS must be in 1..=65536"
        );
        validate_wheel_dims(L0, L1);
        Self {
            meta: CachePadded::new(WheelMeta::new()),
            l0: CachePadded::new([L0Bucket::empty(); L0]),
            l1: CachePadded::new([L1Bucket::empty(); L1]),
            slots: [const { FixedSlot::empty() }; SLOTS],
        }
    }

    /// Number of currently active scheduled timers.
    #[inline(always)]
    pub fn len(&self) -> usize {
        self.meta.len
    }

    /// Returns `true` when zero timers are active.
    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.meta.len == 0
    }

    /// Fixed maximum slot capacity `SLOTS`.
    #[inline(always)]
    pub const fn capacity(&self) -> usize {
        SLOTS
    }

    /// Maximum relative TTL horizon (`L0 * L1` ticks) supported without overflow.
    #[inline(always)]
    pub const fn horizon_ticks(&self) -> u64 {
        Self::HORIZON
    }

    /// Current logical wheel clock tick.
    #[inline(always)]
    pub fn current_tick(&self) -> u64 {
        self.meta.current_tick
    }

    /// Returns `true` if `token` still refers to a live uncancelled, unexpired timer.
    #[inline]
    pub fn is_active(&self, token: TimerToken) -> bool {
        let idx = token.slot as usize;
        if idx >= SLOTS {
            return false;
        }
        let slot = &self.slots[idx];
        is_token_generation_live(
            token.generation,
            slot.generation,
            slot.bucket != FixedBucketLoc::Free,
        )
    }

    /// Returns the deadline tick of `token` if still live, or `None` if stale/cancelled/fired.
    #[inline]
    pub fn deadline_of(&self, token: TimerToken) -> Option<u64> {
        if self.is_active(token) {
            Some(self.slots[token.slot as usize].deadline)
        } else {
            None
        }
    }

    #[inline]
    fn alloc_slot(&mut self) -> Option<usize> {
        if self.meta.free_head != NONE_IDX {
            let idx = self.meta.free_head as usize;
            self.meta.free_head = self.slots[idx].next;
            self.slots[idx].next = NONE_IDX;
            self.slots[idx].prev = NONE_IDX;
            Some(idx)
        } else if self.meta.next_uninit < SLOTS {
            let idx = self.meta.next_uninit;
            self.meta.next_uninit += 1;
            Some(idx)
        } else {
            None
        }
    }

    #[inline]
    fn free_slot(&mut self, idx: usize) {
        self.slots[idx].generation = next_generation(self.slots[idx].generation);
        self.slots[idx].bucket = FixedBucketLoc::Free;
        self.slots[idx].prev = NONE_IDX;
        self.slots[idx].next = self.meta.free_head;
        self.meta.free_head = idx as u32;
    }

    #[inline]
    fn insert_slot_into_wheel(&mut self, idx: usize, deadline: u64) {
        let current_epoch = self.meta.current_tick >> Self::L0_BITS;
        let target_epoch = deadline >> Self::L0_BITS;
        if target_epoch == current_epoch {
            let b = (deadline as usize) & Self::L0_MASK;
            let bucket = &mut self.l0[b];
            list_push_back(&mut self.slots, &mut bucket.head, &mut bucket.tail, idx);
            self.slots[idx].bucket = FixedBucketLoc::L0(b as u8);
            self.meta.l0_bitmap |= 1u64 << b;
        } else {
            let b = (target_epoch as usize) & Self::L1_MASK;
            let bucket = &mut self.l1[b];
            let was_empty = bucket.head == NONE_IDX;
            list_push_back(&mut self.slots, &mut bucket.head, &mut bucket.tail, idx);
            bucket.record_push(deadline, was_empty);
            self.slots[idx].bucket = FixedBucketLoc::L1(b as u8);
            self.meta.l1_bitmap |= 1u64 << b;
        }
    }

    /// Schedules `payload` to fire after `ttl_ticks` relative to [`Self::current_tick`].
    ///
    /// Returns `None` if all `SLOTS` are occupied, `ttl_ticks > L0 * L1`, or `current_tick + ttl_ticks`
    /// overflows `u64`.
    pub fn schedule(&mut self, ttl_ticks: u64, payload: T) -> Option<TimerToken> {
        if ttl_ticks > Self::HORIZON {
            return None;
        }
        let deadline = self.meta.current_tick.checked_add(ttl_ticks)?;
        let idx = self.alloc_slot()?;
        self.slots[idx].deadline = deadline;
        self.slots[idx].payload = Some(payload);
        self.insert_slot_into_wheel(idx, deadline);
        self.meta.len += 1;
        Some(TimerToken::new(idx as u16, self.slots[idx].generation))
    }

    /// Cancels the timer identified by `token` in O(1) time.
    ///
    /// Returns `false` safely when `token` has an out-of-range slot, stale generation,
    /// was already cancelled, or already fired.
    pub fn cancel(&mut self, token: TimerToken) -> bool {
        let idx = token.slot as usize;
        if idx >= SLOTS {
            return false;
        }
        let loc = self.slots[idx].bucket;
        if !is_token_generation_live(
            token.generation,
            self.slots[idx].generation,
            loc != FixedBucketLoc::Free,
        ) {
            return false;
        }

        let deadline = self.slots[idx].deadline;
        match loc {
            FixedBucketLoc::Free => return false,
            FixedBucketLoc::L0(b) => {
                let bi = b as usize;
                let bucket = &mut self.l0[bi];
                list_unlink(&mut self.slots, &mut bucket.head, &mut bucket.tail, idx);
                if bucket.head == NONE_IDX {
                    self.meta.l0_bitmap &= !(1u64 << bi);
                }
            }
            FixedBucketLoc::L1(b) => {
                let bi = b as usize;
                let bucket = &mut self.l1[bi];
                list_unlink(&mut self.slots, &mut bucket.head, &mut bucket.tail, idx);
                bucket.record_remove(deadline);
                if bucket.head == NONE_IDX {
                    self.meta.l1_bitmap &= !(1u64 << bi);
                }
            }
        }

        let _ = self.slots[idx].payload.take();
        self.free_slot(idx);
        self.meta.len -= 1;
        true
    }

    /// Returns the exact earliest active deadline tick, or `None` when empty (`0` daemon wakeups).
    pub fn next_deadline_tick(&self) -> Option<u64> {
        if self.meta.len == 0 {
            return None;
        }
        let cur_l0 = (self.meta.current_tick as usize) & Self::L0_MASK;
        let l0_mask = self.meta.l0_bitmap & (!0u64 << cur_l0);
        let current_epoch = self.meta.current_tick >> Self::L0_BITS;
        if l0_mask != 0 {
            let b = l0_mask.trailing_zeros() as u64;
            return Some((current_epoch << Self::L0_BITS) | b);
        }

        let cur_l1 = (current_epoch as usize) & Self::L1_MASK;
        let d = l1_earliest_offset(self.meta.l1_bitmap, cur_l1, L1)?;
        let bi = (cur_l1 + d) & Self::L1_MASK;
        let bucket = &self.l1[bi];
        if !bucket.min_dirty {
            return Some(bucket.min_deadline);
        }
        let mut min_d = u64::MAX;
        let mut cursor = bucket.head;
        while cursor != NONE_IDX {
            let s = &self.slots[cursor as usize];
            if s.deadline < min_d {
                min_d = s.deadline;
            }
            cursor = s.next;
        }
        Some(min_d)
    }

    fn drain_l0_bucket<F>(&mut self, b: usize, now_tick: u64, on_expire: &mut F) -> usize
    where
        F: FnMut(TimerToken, T),
    {
        let mut cursor = self.l0[b].head;
        self.l0[b].head = NONE_IDX;
        self.l0[b].tail = NONE_IDX;
        self.meta.l0_bitmap &= !(1u64 << b);

        let mut fired = 0usize;
        while cursor != NONE_IDX {
            let idx = cursor as usize;
            cursor = self.slots[idx].next;
            debug_assert!(is_deadline_eligible(self.slots[idx].deadline, now_tick));
            let generation = self.slots[idx].generation;
            let payload = self.slots[idx].payload.take();
            self.free_slot(idx);
            self.meta.len -= 1;
            if let Some(p) = payload {
                on_expire(TimerToken::new(idx as u16, generation), p);
                fired += 1;
            }
        }
        fired
    }

    fn cascade_l1_bucket(&mut self, l1_b: usize) {
        let mut cursor = self.l1[l1_b].head;
        self.l1[l1_b] = L1Bucket::empty();
        self.meta.l1_bitmap &= !(1u64 << l1_b);

        while cursor != NONE_IDX {
            let idx = cursor as usize;
            cursor = self.slots[idx].next;
            let deadline = self.slots[idx].deadline;
            let l0_b = (deadline as usize) & Self::L0_MASK;
            let bucket = &mut self.l0[l0_b];
            list_push_back(&mut self.slots, &mut bucket.head, &mut bucket.tail, idx);
            self.slots[idx].bucket = FixedBucketLoc::L0(l0_b as u8);
            self.meta.l0_bitmap |= 1u64 << l0_b;
        }
    }

    /// Advances the wheel clock to `now_tick` and fires every timer with `deadline <= now_tick`.
    ///
    /// Guarantees zero early firing (`deadline > now_tick` never fires) and cascades L1 buckets
    /// into L0 across wraparound boundaries.
    pub fn advance_to<F>(&mut self, now_tick: u64, mut on_expire: F) -> usize
    where
        F: FnMut(TimerToken, T),
    {
        if now_tick < self.meta.current_tick {
            return 0;
        }
        if self.meta.len == 0 {
            self.meta.current_tick = now_tick;
            return 0;
        }

        let mut fired = 0usize;
        let start_epoch = self.meta.current_tick >> Self::L0_BITS;
        let start_l0 = (self.meta.current_tick as usize) & Self::L0_MASK;
        let now_epoch = now_tick >> Self::L0_BITS;
        let now_l0 = (now_tick as usize) & Self::L0_MASK;

        if now_epoch == start_epoch {
            let mut mask = l0_range_mask(self.meta.l0_bitmap, start_l0, now_l0);
            while mask != 0 {
                let b = mask.trailing_zeros() as usize;
                mask &= mask - 1;
                fired += self.drain_l0_bucket(b, now_tick, &mut on_expire);
            }
            self.meta.current_tick = now_tick;
            return fired;
        }

        // Drain remainder of start_epoch in L0.
        let mut mask = self.meta.l0_bitmap & (!0u64 << start_l0);
        while mask != 0 {
            let b = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            fired += self.drain_l0_bucket(b, now_tick, &mut on_expire);
        }

        // Jump over empty L1 epochs and cascade occupied buckets up to now_epoch.
        let mut cur_epoch = start_epoch;
        while cur_epoch < now_epoch {
            let cur_l1 = (cur_epoch as usize) & Self::L1_MASK;
            let Some(d) = l1_earliest_offset(self.meta.l1_bitmap, cur_l1, L1) else {
                break;
            };
            let epochs_rem = now_epoch - cur_epoch;
            if (d as u64) > epochs_rem {
                break;
            }
            let next_epoch = cur_epoch + d as u64;
            let l1_b = (next_epoch as usize) & Self::L1_MASK;
            self.cascade_l1_bucket(l1_b);
            cur_epoch = next_epoch;

            let end_l0 = if cur_epoch < now_epoch {
                Self::L0_MASK
            } else {
                now_l0
            };
            let mut l0_mask = l0_range_mask(self.meta.l0_bitmap, 0, end_l0);
            while l0_mask != 0 {
                let b = l0_mask.trailing_zeros() as usize;
                l0_mask &= l0_mask - 1;
                fired += self.drain_l0_bucket(b, now_tick, &mut on_expire);
            }
        }

        self.meta.current_tick = now_tick;
        fired
    }

    /// Cancels all active timers, bumping their slot generations so existing tokens remain inert.
    pub fn clear(&mut self) {
        if self.meta.len == 0 {
            return;
        }
        for b in 0..L0 {
            let mut cursor = self.l0[b].head;
            self.l0[b] = L0Bucket::empty();
            while cursor != NONE_IDX {
                let idx = cursor as usize;
                cursor = self.slots[idx].next;
                let _ = self.slots[idx].payload.take();
                self.free_slot(idx);
            }
        }
        for b in 0..L1 {
            let mut cursor = self.l1[b].head;
            self.l1[b] = L1Bucket::empty();
            while cursor != NONE_IDX {
                let idx = cursor as usize;
                cursor = self.slots[idx].next;
                let _ = self.slots[idx].payload.take();
                self.free_slot(idx);
            }
        }
        self.meta.l0_bitmap = 0;
        self.meta.l1_bitmap = 0;
        self.meta.len = 0;
    }
}

// ============================================================================
// Heap-backed TimerWheel + TtlDualCache (#[cfg(feature = "alloc")])
// ============================================================================

/// Generation-tagged cancellation token for the heap-backed [`TimerWheel`].
#[cfg(feature = "alloc")]
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct WheelToken {
    pub slot: u32,
    pub generation: u32,
}

#[cfg(feature = "alloc")]
impl WheelToken {
    /// Creates a [`WheelToken`] from `(slot, generation)`.
    #[inline(always)]
    pub const fn new(slot: u32, generation: u32) -> Self {
        Self { slot, generation }
    }
}

#[cfg(feature = "alloc")]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum WheelBucketLoc {
    Free,
    L0(u8),
    L1(u8),
    Overflow(u64),
}

#[cfg(feature = "alloc")]
struct WheelSlot<T> {
    payload: Option<T>,
    deadline: u64,
    generation: u32,
    prev: u32,
    next: u32,
    bucket: WheelBucketLoc,
}

#[cfg(feature = "alloc")]
impl<T> WheelSlot<T> {
    const fn new_active(payload: T, deadline: u64, generation: u32, bucket: WheelBucketLoc) -> Self {
        Self {
            payload: Some(payload),
            deadline,
            generation,
            prev: NONE_IDX,
            next: NONE_IDX,
            bucket,
        }
    }
}

#[cfg(feature = "alloc")]
impl<T> LinkAccess for WheelSlot<T> {
    #[inline(always)]
    fn link_prev(&self) -> u32 {
        self.prev
    }
    #[inline(always)]
    fn link_next(&self) -> u32 {
        self.next
    }
    #[inline(always)]
    fn set_link_prev(&mut self, prev: u32) {
        self.prev = prev;
    }
    #[inline(always)]
    fn set_link_next(&mut self, next: u32) {
        self.next = next;
    }
}

#[cfg(feature = "alloc")]
#[derive(Copy, Clone, Debug)]
struct OverflowBucket {
    head: u32,
    tail: u32,
}

#[cfg(feature = "alloc")]
impl OverflowBucket {
    const fn empty() -> Self {
        Self {
            head: NONE_IDX,
            tail: NONE_IDX,
        }
    }
}

/// Dynamic-capacity 2-level Hierarchical Hashed Timer Wheel with O(1) L0/L1 bitmaps and
/// a `BTreeMap` overflow tier for deadlines beyond `L0 * L1` ticks.
#[cfg(feature = "alloc")]
pub struct TimerWheel<
    T,
    const L0: usize = DEFAULT_L0_BUCKETS,
    const L1: usize = DEFAULT_L1_BUCKETS,
> {
    current_tick: u64,
    len: usize,
    free_head: u32,
    l0_bitmap: u64,
    l1_bitmap: u64,
    l0: [L0Bucket; L0],
    l1: [L1Bucket; L1],
    overflow: BTreeMap<u64, OverflowBucket>,
    slots: Vec<WheelSlot<T>>,
}

#[cfg(feature = "alloc")]
impl<T, const L0: usize, const L1: usize> Default for TimerWheel<T, L0, L1> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "alloc")]
impl<T, const L0: usize, const L1: usize> TimerWheel<T, L0, L1> {
    const L0_BITS: u32 = L0.trailing_zeros();
    const L0_MASK: usize = L0 - 1;
    const L1_MASK: usize = L1 - 1;
    const HORIZON: u64 = (L0 as u64) * (L1 as u64);

    /// Creates an empty [`TimerWheel`] starting at tick `0`.
    pub fn new() -> Self {
        validate_wheel_dims(L0, L1);
        Self {
            current_tick: 0,
            len: 0,
            free_head: NONE_IDX,
            l0_bitmap: 0,
            l1_bitmap: 0,
            l0: [L0Bucket::empty(); L0],
            l1: [L1Bucket::empty(); L1],
            overflow: BTreeMap::new(),
            slots: Vec::new(),
        }
    }

    /// Number of currently active timers across L0, L1, and overflow tiers.
    #[inline(always)]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` when zero timers are active.
    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Current logical clock tick.
    #[inline(always)]
    pub fn current_tick(&self) -> u64 {
        self.current_tick
    }

    /// Returns `true` if `token` still refers to a live uncancelled, unexpired timer.
    #[inline]
    pub fn is_active(&self, token: WheelToken) -> bool {
        let idx = token.slot as usize;
        if idx >= self.slots.len() {
            return false;
        }
        let slot = &self.slots[idx];
        is_token_generation_live(
            token.generation,
            slot.generation,
            slot.bucket != WheelBucketLoc::Free,
        )
    }

    /// Returns the deadline tick of `token` if live, or `None` if stale/cancelled/fired.
    #[inline]
    pub fn deadline_of(&self, token: WheelToken) -> Option<u64> {
        if self.is_active(token) {
            Some(self.slots[token.slot as usize].deadline)
        } else {
            None
        }
    }

    #[inline]
    fn alloc_slot(&mut self, payload: T, deadline: u64) -> usize {
        if self.free_head != NONE_IDX {
            let idx = self.free_head as usize;
            self.free_head = self.slots[idx].next;
            self.slots[idx].payload = Some(payload);
            self.slots[idx].deadline = deadline;
            self.slots[idx].prev = NONE_IDX;
            self.slots[idx].next = NONE_IDX;
            idx
        } else {
            let idx = self.slots.len();
            self.slots.push(WheelSlot::new_active(
                payload,
                deadline,
                1,
                WheelBucketLoc::Free,
            ));
            idx
        }
    }

    #[inline]
    fn free_slot(&mut self, idx: usize) {
        self.slots[idx].generation = next_generation(self.slots[idx].generation);
        self.slots[idx].bucket = WheelBucketLoc::Free;
        self.slots[idx].prev = NONE_IDX;
        self.slots[idx].next = self.free_head;
        self.free_head = idx as u32;
    }

    fn insert_slot_into_tier(&mut self, idx: usize, deadline: u64) {
        let current_epoch = self.current_tick >> Self::L0_BITS;
        let target_epoch = deadline >> Self::L0_BITS;
        let delta = deadline.saturating_sub(self.current_tick);

        if deadline >= self.current_tick && delta <= Self::HORIZON {
            let epoch_diff = target_epoch - current_epoch;
            if epoch_diff == 0 {
                let b = (deadline as usize) & Self::L0_MASK;
                let bucket = &mut self.l0[b];
                list_push_back(&mut self.slots, &mut bucket.head, &mut bucket.tail, idx);
                self.slots[idx].bucket = WheelBucketLoc::L0(b as u8);
                self.l0_bitmap |= 1u64 << b;
                return;
            } else if epoch_diff <= L1 as u64 {
                let b = (target_epoch as usize) & Self::L1_MASK;
                let bucket = &mut self.l1[b];
                let was_empty = bucket.head == NONE_IDX;
                list_push_back(&mut self.slots, &mut bucket.head, &mut bucket.tail, idx);
                bucket.record_push(deadline, was_empty);
                self.slots[idx].bucket = WheelBucketLoc::L1(b as u8);
                self.l1_bitmap |= 1u64 << b;
                return;
            }
        }

        let bucket = self
            .overflow
            .entry(deadline)
            .or_insert_with(OverflowBucket::empty);
        list_push_back(&mut self.slots, &mut bucket.head, &mut bucket.tail, idx);
        self.slots[idx].bucket = WheelBucketLoc::Overflow(deadline);
    }

    /// Schedules `payload` to fire after `ttl_ticks` relative to [`Self::current_tick`].
    ///
    /// Deadlines beyond `L0 * L1` ticks are stored in the overflow bucket and automatically
    /// cascaded into L1/L0 as time advances.
    pub fn schedule(&mut self, ttl_ticks: u64, payload: T) -> WheelToken {
        let deadline = self.current_tick.saturating_add(ttl_ticks);
        self.schedule_at(deadline, payload)
    }

    /// Schedules `payload` at an absolute `deadline_tick`.
    pub fn schedule_at(&mut self, deadline_tick: u64, payload: T) -> WheelToken {
        let idx = self.alloc_slot(payload, deadline_tick);
        self.insert_slot_into_tier(idx, deadline_tick);
        self.len += 1;
        WheelToken::new(idx as u32, self.slots[idx].generation)
    }

    /// Cancels the timer identified by `token` in O(1) for L0/L1 (or O(log K) for overflow).
    ///
    /// Returns `false` safely when `token` is stale, already cancelled, or already fired.
    pub fn cancel(&mut self, token: WheelToken) -> bool {
        let idx = token.slot as usize;
        if idx >= self.slots.len() {
            return false;
        }
        let loc = self.slots[idx].bucket;
        if !is_token_generation_live(
            token.generation,
            self.slots[idx].generation,
            loc != WheelBucketLoc::Free,
        ) {
            return false;
        }

        let deadline = self.slots[idx].deadline;
        match loc {
            WheelBucketLoc::Free => return false,
            WheelBucketLoc::L0(b) => {
                let bi = b as usize;
                let bucket = &mut self.l0[bi];
                list_unlink(&mut self.slots, &mut bucket.head, &mut bucket.tail, idx);
                if bucket.head == NONE_IDX {
                    self.l0_bitmap &= !(1u64 << bi);
                }
            }
            WheelBucketLoc::L1(b) => {
                let bi = b as usize;
                let bucket = &mut self.l1[bi];
                list_unlink(&mut self.slots, &mut bucket.head, &mut bucket.tail, idx);
                bucket.record_remove(deadline);
                if bucket.head == NONE_IDX {
                    self.l1_bitmap &= !(1u64 << bi);
                }
            }
            WheelBucketLoc::Overflow(key) => {
                if let Some(bucket) = self.overflow.get_mut(&key) {
                    list_unlink(&mut self.slots, &mut bucket.head, &mut bucket.tail, idx);
                    if bucket.head == NONE_IDX {
                        self.overflow.remove(&key);
                    }
                }
            }
        }

        let _ = self.slots[idx].payload.take();
        self.free_slot(idx);
        self.len -= 1;
        true
    }

    /// Returns the exact earliest active deadline tick across L0, L1, and overflow,
    /// or `None` when empty.
    pub fn next_deadline_tick(&self) -> Option<u64> {
        if self.len == 0 {
            return None;
        }
        let overflow_min = self.overflow.keys().next().copied();
        let current_epoch = self.current_tick >> Self::L0_BITS;
        let cur_l0 = (self.current_tick as usize) & Self::L0_MASK;
        let l0_mask = self.l0_bitmap & (!0u64 << cur_l0);
        let wheel_min = if l0_mask != 0 {
            let b = l0_mask.trailing_zeros() as u64;
            Some((current_epoch << Self::L0_BITS) | b)
        } else {
            let cur_l1 = (current_epoch as usize) & Self::L1_MASK;
            l1_earliest_offset(self.l1_bitmap, cur_l1, L1).map(|d| {
                let bi = (cur_l1 + d) & Self::L1_MASK;
                let bucket = &self.l1[bi];
                if !bucket.min_dirty {
                    bucket.min_deadline
                } else {
                    let mut min_d = u64::MAX;
                    let mut cursor = bucket.head;
                    while cursor != NONE_IDX {
                        let s = &self.slots[cursor as usize];
                        if s.deadline < min_d {
                            min_d = s.deadline;
                        }
                        cursor = s.next;
                    }
                    min_d
                }
            })
        };

        match (wheel_min, overflow_min) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    fn drain_l0_bucket<F>(&mut self, b: usize, now_tick: u64, on_expire: &mut F) -> usize
    where
        F: FnMut(WheelToken, T),
    {
        let mut cursor = self.l0[b].head;
        self.l0[b].head = NONE_IDX;
        self.l0[b].tail = NONE_IDX;
        self.l0_bitmap &= !(1u64 << b);

        let mut fired = 0usize;
        while cursor != NONE_IDX {
            let idx = cursor as usize;
            cursor = self.slots[idx].next;
            debug_assert!(is_deadline_eligible(self.slots[idx].deadline, now_tick));
            let generation = self.slots[idx].generation;
            let payload = self.slots[idx].payload.take();
            self.free_slot(idx);
            self.len -= 1;
            if let Some(p) = payload {
                on_expire(WheelToken::new(idx as u32, generation), p);
                fired += 1;
            }
        }
        fired
    }

    fn cascade_l1_bucket(&mut self, l1_b: usize) {
        let mut cursor = self.l1[l1_b].head;
        self.l1[l1_b] = L1Bucket::empty();
        self.l1_bitmap &= !(1u64 << l1_b);

        while cursor != NONE_IDX {
            let idx = cursor as usize;
            cursor = self.slots[idx].next;
            let deadline = self.slots[idx].deadline;
            let l0_b = (deadline as usize) & Self::L0_MASK;
            let bucket = &mut self.l0[l0_b];
            list_push_back(&mut self.slots, &mut bucket.head, &mut bucket.tail, idx);
            self.slots[idx].bucket = WheelBucketLoc::L0(l0_b as u8);
            self.l0_bitmap |= 1u64 << l0_b;
        }
    }

    fn drain_overflow_until<F>(&mut self, max_deadline: u64, on_expire: &mut F) -> usize
    where
        F: FnMut(WheelToken, T),
    {
        let mut fired = 0usize;
        while let Some((&deadline, _)) = self.overflow.first_key_value() {
            if deadline > max_deadline {
                break;
            }
            if let Some(bucket) = self.overflow.remove(&deadline) {
                let mut cursor = bucket.head;
                while cursor != NONE_IDX {
                    let idx = cursor as usize;
                    cursor = self.slots[idx].next;
                    let generation = self.slots[idx].generation;
                    let payload = self.slots[idx].payload.take();
                    self.free_slot(idx);
                    self.len -= 1;
                    if let Some(p) = payload {
                        on_expire(WheelToken::new(idx as u32, generation), p);
                        fired += 1;
                    }
                }
            }
        }
        fired
    }

    fn cascade_overflow_into_wheel(&mut self) {
        let now_tick = self.current_tick;
        let now_epoch = now_tick >> Self::L0_BITS;
        while let Some((&deadline, _)) = self.overflow.first_key_value() {
            let delta = deadline.saturating_sub(now_tick);
            let target_epoch = deadline >> Self::L0_BITS;
            if deadline < now_tick
                || delta > Self::HORIZON
                || target_epoch.saturating_sub(now_epoch) > L1 as u64
            {
                break;
            }
            if let Some(bucket) = self.overflow.remove(&deadline) {
                let mut cursor = bucket.head;
                while cursor != NONE_IDX {
                    let idx = cursor as usize;
                    cursor = self.slots[idx].next;
                    self.insert_slot_into_tier(idx, deadline);
                }
            }
        }
    }

    /// Advances the wheel clock to `now_tick`, firing all timers with `deadline <= now_tick`
    /// across L0, L1, and overflow, and cascading newly in-horizon overflow timers into L1/L0.
    pub fn advance_to<F>(&mut self, now_tick: u64, mut on_expire: F) -> usize
    where
        F: FnMut(WheelToken, T),
    {
        if now_tick < self.current_tick {
            return 0;
        }
        if self.len == 0 {
            self.current_tick = now_tick;
            return 0;
        }

        let mut fired = 0usize;
        let start_epoch = self.current_tick >> Self::L0_BITS;
        let start_l0 = (self.current_tick as usize) & Self::L0_MASK;
        let now_epoch = now_tick >> Self::L0_BITS;
        let now_l0 = (now_tick as usize) & Self::L0_MASK;

        if now_epoch == start_epoch {
            let mut mask = l0_range_mask(self.l0_bitmap, start_l0, now_l0);
            while mask != 0 {
                let b = mask.trailing_zeros() as usize;
                mask &= mask - 1;
                let tick = (start_epoch << Self::L0_BITS) | (b as u64);
                fired += self.drain_overflow_until(tick, &mut on_expire);
                fired += self.drain_l0_bucket(b, now_tick, &mut on_expire);
            }
            fired += self.drain_overflow_until(now_tick, &mut on_expire);
            self.current_tick = now_tick;
            return fired;
        }

        // Drain any overdue overflow items and remainder of start_epoch L0 in exact tick order.
        let mut mask = self.l0_bitmap & (!0u64 << start_l0);
        while mask != 0 {
            let b = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            let tick = (start_epoch << Self::L0_BITS) | (b as u64);
            fired += self.drain_overflow_until(tick, &mut on_expire);
            fired += self.drain_l0_bucket(b, now_tick, &mut on_expire);
        }
        let start_epoch_end = (start_epoch << Self::L0_BITS) | (Self::L0_MASK as u64);
        fired += self.drain_overflow_until(start_epoch_end, &mut on_expire);

        let mut cur_epoch = start_epoch;
        while cur_epoch < now_epoch {
            let cur_l1 = (cur_epoch as usize) & Self::L1_MASK;
            let Some(d) = l1_earliest_offset(self.l1_bitmap, cur_l1, L1) else {
                break;
            };
            let epochs_rem = now_epoch - cur_epoch;
            if (d as u64) > epochs_rem {
                break;
            }
            let next_epoch = cur_epoch + d as u64;
            let l1_b = (next_epoch as usize) & Self::L1_MASK;
            self.cascade_l1_bucket(l1_b);
            cur_epoch = next_epoch;

            let end_l0 = if cur_epoch < now_epoch {
                Self::L0_MASK
            } else {
                now_l0
            };
            let mut l0_mask = l0_range_mask(self.l0_bitmap, 0, end_l0);
            while l0_mask != 0 {
                let b = l0_mask.trailing_zeros() as usize;
                l0_mask &= l0_mask - 1;
                let tick = (cur_epoch << Self::L0_BITS) | (b as u64);
                fired += self.drain_overflow_until(tick, &mut on_expire);
                fired += self.drain_l0_bucket(b, now_tick, &mut on_expire);
            }
        }

        fired += self.drain_overflow_until(now_tick, &mut on_expire);
        self.current_tick = now_tick;
        self.cascade_overflow_into_wheel();
        fired
    }

    /// Cancels all active timers across L0, L1, and overflow, bumping slot generations.
    pub fn clear(&mut self) {
        if self.len == 0 {
            return;
        }
        for b in 0..L0 {
            let mut cursor = self.l0[b].head;
            self.l0[b] = L0Bucket::empty();
            while cursor != NONE_IDX {
                let idx = cursor as usize;
                cursor = self.slots[idx].next;
                let _ = self.slots[idx].payload.take();
                self.free_slot(idx);
            }
        }
        for b in 0..L1 {
            let mut cursor = self.l1[b].head;
            self.l1[b] = L1Bucket::empty();
            while cursor != NONE_IDX {
                let idx = cursor as usize;
                cursor = self.slots[idx].next;
                let _ = self.slots[idx].payload.take();
                self.free_slot(idx);
            }
        }
        let overflow_buckets = core::mem::take(&mut self.overflow);
        for (_, bucket) in overflow_buckets {
            let mut cursor = bucket.head;
            while cursor != NONE_IDX {
                let idx = cursor as usize;
                cursor = self.slots[idx].next;
                let _ = self.slots[idx].payload.take();
                self.free_slot(idx);
            }
        }
        self.l0_bitmap = 0;
        self.l1_bitmap = 0;
        self.len = 0;
    }
}

/// Value wrapper stored inside [`TtlDualCache`] pairing cached payloads with exact deadline
/// ticks, monotonic entry generation, and the scheduled [`WheelToken`].
#[cfg(feature = "alloc")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TtlValue<V> {
    pub value: V,
    pub deadline_tick: u64,
    pub generation: u64,
    pub token: WheelToken,
}

/// Per-thread TLS handle type for [`TtlDualCache`].
#[cfg(feature = "alloc")]
pub type TtlTlsHandle<
    K,
    V,
    const TLS_CAP: usize = DEFAULT_TLS_CAP,
    const MAX_THREADS: usize = DEFAULT_MAX_THREADS,
> = TlsHandle<K, TtlValue<V>, TLS_CAP, MAX_THREADS>;

#[cfg(feature = "alloc")]
#[inline]
fn lock_spin<T>(m: &SpinMutex<T>) -> SpinMutexGuard<'_, T> {
    loop {
        if let Ok(guard) = m.lock() {
            return guard;
        }
        #[cfg(feature = "std")]
        std::thread::yield_now();
    }
}

/// Concurrent TTL-aware wrapper around [`DualCacheFF`] pairing zero-atomic TLS/global reads
/// with a 2-level [`TimerWheel`].
///
/// - **Lazy read expiry**: [`TtlDualCache::get`] checks `deadline_tick <= now_tick` on every
///   TLS/global lookup without touching the timer wheel, never returning expired entries even
///   before [`TtlDualCache::sweep_expired`] runs.
/// - **Generation-safe batch eviction**: [`TtlDualCache::sweep_expired`] advances the wheel
///   and evicts only entries whose `(generation, token)` still match the active entry in
///   `DualCacheFF`, making concurrent overwrites immune to stale timer firings.
#[cfg(feature = "alloc")]
pub struct TtlDualCache<
    K,
    V,
    const SETS: usize = DEFAULT_SETS,
    const WAYS: usize = DEFAULT_WAYS,
    const TLS_CAP: usize = DEFAULT_TLS_CAP,
    const TOTAL_CAP: usize = DEFAULT_TOTAL_CAP,
    const MAX_THREADS: usize = DEFAULT_MAX_THREADS,
> {
    inner: DualCacheFF<K, TtlValue<V>, SETS, WAYS, TLS_CAP, TOTAL_CAP, MAX_THREADS>,
    wheel: CachePadded<SpinMutex<TimerWheel<(K, u64)>>>,
    stripes: [CachePadded<SpinMutex<()>>; WRITE_STRIPES],
    next_gen: CachePadded<AtomicU64>,
    current_tick: CachePadded<AtomicU64>,
}

#[cfg(feature = "alloc")]
impl<
    K,
    V,
    const SETS: usize,
    const WAYS: usize,
    const TLS_CAP: usize,
    const TOTAL_CAP: usize,
    const MAX_THREADS: usize,
> Default for TtlDualCache<K, V, SETS, WAYS, TLS_CAP, TOTAL_CAP, MAX_THREADS>
where
    K: Clone + Eq + Hash + Send + Sync + 'static,
    V: Clone + Send + Sync + 'static,
{
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "alloc")]
impl<
    K,
    V,
    const SETS: usize,
    const WAYS: usize,
    const TLS_CAP: usize,
    const TOTAL_CAP: usize,
    const MAX_THREADS: usize,
> TtlDualCache<K, V, SETS, WAYS, TLS_CAP, TOTAL_CAP, MAX_THREADS>
where
    K: Clone + Eq + Hash + Send + Sync + 'static,
    V: Clone + Send + Sync + 'static,
{
    /// Creates a new [`TtlDualCache`] starting at logical tick `0`.
    pub fn new() -> Self {
        Self {
            inner: DualCacheFF::new(),
            wheel: CachePadded::new(SpinMutex::new(TimerWheel::new())),
            stripes: [const { CachePadded::new(SpinMutex::new(())) }; WRITE_STRIPES],
            next_gen: CachePadded::new(AtomicU64::new(1)),
            current_tick: CachePadded::new(AtomicU64::new(0)),
        }
    }

    /// Creates a new [`TtlDualCache`] with the background QSBR reclamation daemon enabled.
    #[cfg(feature = "daemon")]
    pub fn new_with_daemon() -> Self {
        Self {
            inner: DualCacheFF::new_with_daemon(),
            wheel: CachePadded::new(SpinMutex::new(TimerWheel::new())),
            stripes: [const { CachePadded::new(SpinMutex::new(())) }; WRITE_STRIPES],
            next_gen: CachePadded::new(AtomicU64::new(1)),
            current_tick: CachePadded::new(AtomicU64::new(0)),
        }
    }

    /// Registers the calling thread with the underlying QSBR domain and returns a TLS handle.
    pub fn register_thread(&self) -> TtlTlsHandle<K, V, TLS_CAP, MAX_THREADS> {
        self.inner.register_thread()
    }

    /// Fallibly registers the calling thread, returning `None` if `MAX_THREADS` slots are busy.
    pub fn try_register_thread(&self) -> Option<TtlTlsHandle<K, V, TLS_CAP, MAX_THREADS>> {
        self.inner.try_register_thread()
    }

    #[inline(always)]
    fn stripe_idx(&self, key: &K) -> usize {
        (self.inner.core().hash_key(key) as usize) & (WRITE_STRIPES - 1)
    }

    #[inline(always)]
    fn advance_clock(&self, now_tick: u64) {
        self.current_tick.fetch_max(now_tick, Ordering::AcqRel);
    }

    /// Current logical clock tick observed by this cache.
    #[inline(always)]
    pub fn current_tick(&self) -> u64 {
        self.current_tick.load(Ordering::Acquire)
    }

    /// Monotonically advances the logical clock tick to at least `now_tick` without sweeping.
    #[inline(always)]
    pub fn advance_tick(&self, now_tick: u64) {
        self.advance_clock(now_tick);
    }

    /// Inserts `(key, value)` with `ttl_ticks` relative to [`Self::current_tick`].
    #[inline]
    pub fn insert(
        &self,
        key: K,
        value: V,
        ttl_ticks: u64,
        handle: &TtlTlsHandle<K, V, TLS_CAP, MAX_THREADS>,
    ) -> bool {
        let now_tick = self.current_tick.load(Ordering::Acquire);
        self.insert_at_with_control(key, value, ttl_ticks, now_tick, EntryControl::standard(), handle)
    }

    /// Inserts `(key, value)` with `ttl_ticks` relative to caller-supplied `now_tick`.
    #[inline]
    pub fn insert_at(
        &self,
        key: K,
        value: V,
        ttl_ticks: u64,
        now_tick: u64,
        handle: &TtlTlsHandle<K, V, TLS_CAP, MAX_THREADS>,
    ) -> bool {
        self.insert_at_with_control(key, value, ttl_ticks, now_tick, EntryControl::standard(), handle)
    }

    /// Inserts `(key, value)` with explicit [`EntryControl`] and `ttl_ticks` relative to `now_tick`.
    pub fn insert_at_with_control(
        &self,
        key: K,
        value: V,
        ttl_ticks: u64,
        now_tick: u64,
        control: EntryControl,
        handle: &TtlTlsHandle<K, V, TLS_CAP, MAX_THREADS>,
    ) -> bool {
        let deadline_tick = now_tick.saturating_add(ttl_ticks);
        let stripe = self.stripe_idx(&key);
        let _guard = lock_spin(&self.stripes[stripe]);

        let old_token = self.inner.get_consistent(&key, handle).map(|e| e.token);
        let entry_gen = self.next_gen.fetch_add(1, Ordering::Relaxed);

        let token = {
            let mut w = lock_spin(&self.wheel);
            if let Some(old) = old_token {
                w.cancel(old);
            }
            w.schedule_at(deadline_tick, (key.clone(), entry_gen))
        };

        let entry = TtlValue {
            value,
            deadline_tick,
            generation: entry_gen,
            token,
        };
        let ok = self.inner.insert_with_control(key, entry, control, handle);
        if !ok {
            let mut w = lock_spin(&self.wheel);
            w.cancel(token);
        }
        ok
    }

    /// Zero-atomic TLS/global read with lazy expiry check (`deadline_tick <= now_tick`).
    ///
    /// Never returns expired values even before [`Self::sweep_expired`] runs.
    #[inline]
    pub fn get(
        &self,
        key: &K,
        handle: &TtlTlsHandle<K, V, TLS_CAP, MAX_THREADS>,
        now_tick: u64,
    ) -> Option<V> {
        let entry = self.inner.get(key, handle)?;
        if is_deadline_eligible(entry.deadline_tick, now_tick) {
            return None;
        }
        Some(entry.value)
    }

    /// Read using the cache's atomic [`Self::current_tick`] for lazy expiry.
    #[inline]
    pub fn get_live(
        &self,
        key: &K,
        handle: &TtlTlsHandle<K, V, TLS_CAP, MAX_THREADS>,
    ) -> Option<V> {
        self.get(key, handle, self.current_tick.load(Ordering::Acquire))
    }

    /// Linearizable lookup bypassing TLS L1 with lazy expiry check at `now_tick`.
    #[inline]
    pub fn get_consistent(
        &self,
        key: &K,
        handle: &TtlTlsHandle<K, V, TLS_CAP, MAX_THREADS>,
        now_tick: u64,
    ) -> Option<V> {
        let entry = self.inner.get_consistent(key, handle)?;
        if is_deadline_eligible(entry.deadline_tick, now_tick) {
            return None;
        }
        Some(entry.value)
    }

    /// Zero-set-touch snapshot lookup with lazy expiry check at `now_tick`.
    #[inline]
    pub fn get_snapshot(
        &self,
        key: &K,
        handle: &TtlTlsHandle<K, V, TLS_CAP, MAX_THREADS>,
        now_tick: u64,
    ) -> Option<V> {
        let entry = self.inner.get_snapshot(key, handle)?;
        if is_deadline_eligible(entry.deadline_tick, now_tick) {
            return None;
        }
        Some(entry.value)
    }

    /// Removes `key` from `DualCacheFF` and cancels its scheduled TTL token.
    pub fn remove(
        &self,
        key: &K,
        handle: &TtlTlsHandle<K, V, TLS_CAP, MAX_THREADS>,
    ) -> bool {
        let stripe = self.stripe_idx(key);
        let _guard = lock_spin(&self.stripes[stripe]);
        let old_token = self.inner.get_consistent(key, handle).map(|e| e.token);
        let removed = self.inner.remove(key, handle);
        if let Some(tok) = old_token {
            let mut w = lock_spin(&self.wheel);
            w.cancel(tok);
        }
        removed
    }

    /// Advances the timer wheel to `now_tick` and batch-evicts expired keys whose
    /// `(generation, token)` still match the live entry in [`DualCacheFF`].
    pub fn sweep_expired(
        &self,
        now_tick: u64,
        handle: &TtlTlsHandle<K, V, TLS_CAP, MAX_THREADS>,
    ) -> usize {
        self.advance_clock(now_tick);
        let mut expired: Vec<(WheelToken, K, u64)> = Vec::new();
        {
            let mut w = lock_spin(&self.wheel);
            w.advance_to(now_tick, |token, (key, entry_gen)| {
                expired.push((token, key, entry_gen));
            });
        }

        let mut evicted = 0usize;
        for (token, key, entry_gen) in expired {
            let stripe = self.stripe_idx(&key);
            let _guard = lock_spin(&self.stripes[stripe]);
            if let Some(cur) = self.inner.get_consistent(&key, handle)
                && cur.generation == entry_gen
                && cur.token == token
                && is_deadline_eligible(cur.deadline_tick, now_tick)
                && self.inner.remove(&key, handle)
            {
                evicted += 1;
            }
        }
        evicted
    }

    /// Returns the next pending expiration tick, or `None` when no timers are active.
    pub fn next_deadline_tick(&self) -> Option<u64> {
        lock_spin(&self.wheel).next_deadline_tick()
    }

    /// Number of currently scheduled timers in the wheel.
    pub fn active_timers(&self) -> usize {
        lock_spin(&self.wheel).len()
    }

    /// Clears all cache entries and cancels all pending timers.
    pub fn clear(&self) {
        lock_spin(&self.wheel).clear();
        self.inner.clear();
    }

    /// Advances QSBR epochs and reclaims retired slab slots.
    pub fn reclaim(&self) -> usize {
        self.inner.reclaim()
    }

    /// Returns aggregated cache statistics.
    pub fn stats(&self) -> CacheStatsSnapshot {
        self.inner.stats()
    }

    /// Exposes the underlying [`DualCacheFF`].
    pub fn inner(
        &self,
    ) -> &DualCacheFF<K, TtlValue<V>, SETS, WAYS, TLS_CAP, TOTAL_CAP, MAX_THREADS> {
        &self.inner
    }

    /// Increments the non-evictable pin refcount on `key`.
    pub fn pin(&self, key: &K, handle: &TtlTlsHandle<K, V, TLS_CAP, MAX_THREADS>) -> bool {
        self.inner.pin(key, handle)
    }

    /// Decrements the non-evictable pin refcount on `key`.
    pub fn unpin(&self, key: &K, handle: &TtlTlsHandle<K, V, TLS_CAP, MAX_THREADS>) -> bool {
        self.inner.unpin(key, handle)
    }

    /// Starts the background QSBR reclamation daemon if not already active.
    #[cfg(feature = "daemon")]
    pub fn start_daemon(&self) {
        self.inner.start_daemon();
    }

    /// Stops and joins the background QSBR reclamation daemon.
    #[cfg(feature = "daemon")]
    pub fn stop_daemon(&self) {
        self.inner.stop_daemon();
    }

    /// Number of wakeups executed by the background daemon (`0` when idle).
    #[cfg(feature = "daemon")]
    pub fn daemon_wakeups(&self) -> u64 {
        self.inner.daemon_wakeups()
    }
}
