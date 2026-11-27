#[cfg(feature = "alloc")]
use alloc::{boxed::Box, vec::Vec};
use core::sync::atomic::{AtomicU16, AtomicU32, AtomicU64, Ordering};
use no_std_tool::{CachePadded, SlotHandle};

/// Allocates a fixed-size array directly on the heap via `Vec` without touching the call stack.
#[cfg(feature = "alloc")]
pub(crate) fn boxed_array_with<T, const N: usize>(mut f: impl FnMut() -> T) -> Box<[T; N]> {
    let mut vec = Vec::with_capacity(N);
    for _ in 0..N {
        vec.push(f());
    }
    match vec.into_boxed_slice().try_into() {
        Ok(arr) => arr,
        Err(_) => unreachable!("Vec initialized with exact length N"),
    }
}

/// Wait-free direct-mapped hot tier (`T0`), packing `SlotHandle` into a single atomic `u64`.
pub struct HotTier<const CAP: usize> {
    #[cfg(feature = "alloc")]
    slots: Box<[AtomicU64; CAP]>,
    #[cfg(not(feature = "alloc"))]
    slots: [AtomicU64; CAP],
}

impl<const CAP: usize> Default for HotTier<CAP> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const CAP: usize> HotTier<CAP> {
    #[cfg(not(feature = "alloc"))]
    pub const fn new() -> Self {
        assert!(
            CAP > 0 && CAP.is_power_of_two(),
            "HotTier capacity must be a non-zero power of two"
        );
        Self {
            slots: [const { AtomicU64::new(SlotHandle::EMPTY_RAW) }; CAP],
        }
    }

    #[cfg(feature = "alloc")]
    pub fn new() -> Self {
        assert!(
            CAP > 0 && CAP.is_power_of_two(),
            "HotTier capacity must be a non-zero power of two"
        );
        Self {
            slots: boxed_array_with(|| AtomicU64::new(SlotHandle::EMPTY_RAW)),
        }
    }

    #[inline(always)]
    pub const fn index(&self, hash: u64) -> usize {
        (hash as usize) & (CAP - 1)
    }

    #[inline(always)]
    pub fn load_raw(&self, hash: u64) -> u64 {
        self.slots[self.index(hash)].load(Ordering::Acquire)
    }

    #[inline(always)]
    pub fn swap_handle(&self, hash: u64, handle: SlotHandle) -> Option<SlotHandle> {
        let prev = self.slots[self.index(hash)].swap(handle.to_u64(), Ordering::AcqRel);
        SlotHandle::from_u64(prev)
    }

    #[inline(always)]
    pub fn compare_clear(&self, hash: u64, expected_raw: u64) -> Option<SlotHandle> {
        if self.slots[self.index(hash)]
            .compare_exchange(
                expected_raw,
                SlotHandle::EMPTY_RAW,
                Ordering::AcqRel,
                Ordering::Relaxed,
            )
            .is_ok()
        {
            SlotHandle::from_u64(expected_raw)
        } else {
            None
        }
    }

    #[inline(always)]
    pub fn slot_slice(&self) -> &[AtomicU64] {
        self.slots.as_slice()
    }
}

/// Slot in the warm tier (`T1`), pairing an atomic packed handle with a relaxed hit counter.
pub struct WarmSlot {
    pub handle: AtomicU64,
    pub hits: AtomicU16,
}

impl WarmSlot {
    pub const fn new() -> Self {
        Self {
            handle: AtomicU64::new(SlotHandle::EMPTY_RAW),
            hits: AtomicU16::new(0),
        }
    }
}

impl Default for WarmSlot {
    fn default() -> Self {
        Self::new()
    }
}

/// Direct-mapped warm tier (`T1`) accumulating hits toward `T0` promotion.
pub struct WarmTier<const CAP: usize> {
    #[cfg(feature = "alloc")]
    slots: Box<[WarmSlot; CAP]>,
    #[cfg(not(feature = "alloc"))]
    slots: [WarmSlot; CAP],
}

impl<const CAP: usize> Default for WarmTier<CAP> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const CAP: usize> WarmTier<CAP> {
    #[cfg(not(feature = "alloc"))]
    pub const fn new() -> Self {
        assert!(
            CAP > 0 && CAP.is_power_of_two(),
            "WarmTier capacity must be a non-zero power of two"
        );
        Self {
            slots: [const { WarmSlot::new() }; CAP],
        }
    }

    #[cfg(feature = "alloc")]
    pub fn new() -> Self {
        assert!(
            CAP > 0 && CAP.is_power_of_two(),
            "WarmTier capacity must be a non-zero power of two"
        );
        Self {
            slots: boxed_array_with(WarmSlot::new),
        }
    }

    #[inline(always)]
    pub const fn index(&self, hash: u64) -> usize {
        ((hash.rotate_right(17)) as usize) & (CAP - 1)
    }

    #[inline(always)]
    pub fn slot(&self, idx: usize) -> &WarmSlot {
        &self.slots[idx]
    }

    #[inline(always)]
    pub fn slot_slice(&self) -> &[WarmSlot] {
        self.slots.as_slice()
    }

    #[inline(always)]
    pub fn install(&self, hash: u64, handle: SlotHandle) -> Option<SlotHandle> {
        let slot = &self.slots[self.index(hash)];
        slot.hits.store(1, Ordering::Relaxed);
        let prev = slot.handle.swap(handle.to_u64(), Ordering::AcqRel);
        SlotHandle::from_u64(prev)
    }

    #[inline(always)]
    pub fn compare_clear(&self, hash: u64, expected_raw: u64) -> Option<SlotHandle> {
        let slot = &self.slots[self.index(hash)];
        if slot
            .handle
            .compare_exchange(
                expected_raw,
                SlotHandle::EMPTY_RAW,
                Ordering::AcqRel,
                Ordering::Relaxed,
            )
            .is_ok()
        {
            SlotHandle::from_u64(expected_raw)
        } else {
            None
        }
    }
}

/// Way entry inside the 4-way set-associative main tier (`T2`).
pub struct MainSlot {
    pub handle: AtomicU64,
    pub tag: AtomicU16,
    pub hits: AtomicU16,
}

impl MainSlot {
    pub const fn new() -> Self {
        Self {
            handle: AtomicU64::new(SlotHandle::EMPTY_RAW),
            tag: AtomicU16::new(0),
            hits: AtomicU16::new(0),
        }
    }
}

impl Default for MainSlot {
    fn default() -> Self {
        Self::new()
    }
}

/// Set-associative main tier (`T2`) backing cold/warm working sets with 16-bit hash tags.
pub struct MainTier<const CAP: usize, const WAYS: usize> {
    #[cfg(feature = "alloc")]
    slots: Box<[MainSlot; CAP]>,
    #[cfg(not(feature = "alloc"))]
    slots: [MainSlot; CAP],
    pub clock_hand: CachePadded<AtomicU32>,
}

impl<const CAP: usize, const WAYS: usize> Default for MainTier<CAP, WAYS> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const CAP: usize, const WAYS: usize> MainTier<CAP, WAYS> {
    #[cfg(not(feature = "alloc"))]
    pub const fn new() -> Self {
        assert!(
            WAYS > 0 && WAYS.is_power_of_two(),
            "MainTier WAYS must be a non-zero power of two"
        );
        assert!(
            CAP >= WAYS && CAP.is_power_of_two(),
            "MainTier capacity must be a power of two >= WAYS"
        );
        Self {
            slots: [const { MainSlot::new() }; CAP],
            clock_hand: CachePadded::new(AtomicU32::new(0)),
        }
    }

    #[cfg(feature = "alloc")]
    pub fn new() -> Self {
        assert!(
            WAYS > 0 && WAYS.is_power_of_two(),
            "MainTier WAYS must be a non-zero power of two"
        );
        assert!(
            CAP >= WAYS && CAP.is_power_of_two(),
            "MainTier capacity must be a power of two >= WAYS"
        );
        Self {
            slots: boxed_array_with(MainSlot::new),
            clock_hand: CachePadded::new(AtomicU32::new(0)),
        }
    }

    #[inline(always)]
    pub const fn num_sets() -> usize {
        CAP / WAYS
    }

    #[inline(always)]
    pub const fn hash_tag(hash: u64) -> u16 {
        (hash >> 48) as u16
    }

    #[inline(always)]
    pub const fn set_base(&self, hash: u64) -> usize {
        let set_idx = ((hash >> 16) as usize) & (Self::num_sets() - 1);
        set_idx * WAYS
    }

    #[inline(always)]
    pub fn set_slots(&self, base: usize) -> &[MainSlot] {
        &self.slots[base..(base + WAYS)]
    }

    #[inline(always)]
    pub fn slot_slice(&self) -> &[MainSlot] {
        self.slots.as_slice()
    }
}
