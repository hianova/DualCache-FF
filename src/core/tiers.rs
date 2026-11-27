#[cfg(feature = "alloc")]
use alloc::{boxed::Box, vec::Vec};
use core::sync::atomic::{AtomicU8, AtomicU64};
use no_std_tool::{CachePadded, SlotHandle};

/// Transient exclusive lock bit-pattern for a slot's `handle` during atomic install/evict/update.
///
/// Since low 32 bits == `u32::MAX` (`SENTINEL_IDX` in `no_std_tool`), `SlotHandle::from_u64`
/// returns `None` for readers while `INSTALLING_RAW != SlotHandle::EMPTY_RAW`.
pub const INSTALLING_RAW: u64 = 0x0000_0000_FFFF_FFFFu64;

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

/// Single way slot inside an associative [`CacheSet`].
pub struct CacheSlot {
    pub handle: AtomicU64,
    pub meta: AtomicU64,
}

impl CacheSlot {
    #[inline(always)]
    pub const fn new() -> Self {
        Self {
            handle: AtomicU64::new(SlotHandle::EMPTY_RAW),
            meta: AtomicU64::new(0),
        }
    }
}

impl Default for CacheSlot {
    fn default() -> Self {
        Self::new()
    }
}

/// Cache-line-aligned associative set owning per-set CLOCK hand and monotonicity version counter.
///
/// With `WAYS = 4`, `CacheSet<4>` occupies `4 * 16 + 1 + 8 = 73` bytes (`<= 128B`), keeping all
/// ways, clock hand, and invalidation version in a single Apple Silicon cache line via [`CachePadded`].
pub struct CacheSet<const WAYS: usize> {
    pub slots: [CacheSlot; WAYS],
    pub hand: AtomicU8,
    pub version: AtomicU64,
}

impl<const WAYS: usize> CacheSet<WAYS> {
    pub const fn new() -> Self {
        Self {
            slots: [const { CacheSlot::new() }; WAYS],
            hand: AtomicU8::new(0),
            version: AtomicU64::new(1),
        }
    }
}

impl<const WAYS: usize> Default for CacheSet<WAYS> {
    fn default() -> Self {
        Self::new()
    }
}

/// Single-copy global associative table eliminating multi-tier duplicate slabs and promotion churn.
pub struct SetTable<const SETS: usize, const WAYS: usize> {
    #[cfg(feature = "alloc")]
    sets: Box<[CachePadded<CacheSet<WAYS>>; SETS]>,
    #[cfg(not(feature = "alloc"))]
    sets: [CachePadded<CacheSet<WAYS>>; SETS],
}

impl<const SETS: usize, const WAYS: usize> Default for SetTable<SETS, WAYS> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const SETS: usize, const WAYS: usize> SetTable<SETS, WAYS> {
    #[cfg(not(feature = "alloc"))]
    pub const fn new() -> Self {
        assert!(SETS > 0 && SETS.is_power_of_two(), "SETS must be a power of two");
        assert!(
            WAYS > 0 && WAYS <= 16 && WAYS.is_power_of_two(),
            "WAYS must be a power of two in 1..=16"
        );
        Self {
            sets: [const { CachePadded::new(CacheSet::new()) }; SETS],
        }
    }

    #[cfg(feature = "alloc")]
    pub fn new() -> Self {
        assert!(SETS > 0 && SETS.is_power_of_two(), "SETS must be a power of two");
        assert!(
            WAYS > 0 && WAYS <= 16 && WAYS.is_power_of_two(),
            "WAYS must be a power of two in 1..=16"
        );
        Self {
            sets: boxed_array_with(|| CachePadded::new(CacheSet::new())),
        }
    }

    #[inline(always)]
    pub const fn set_index(&self, hash: u64) -> usize {
        ((hash >> 16) as usize) & (SETS - 1)
    }

    #[inline(always)]
    pub fn set(&self, hash: u64) -> &CacheSet<WAYS> {
        &self.sets[self.set_index(hash)]
    }

    #[inline(always)]
    pub const fn hash_tag(hash: u64) -> u16 {
        (hash >> 48) as u16
    }

    #[inline(always)]
    pub fn sets_slice(&self) -> &[CachePadded<CacheSet<WAYS>>] {
        self.sets.as_slice()
    }
}
