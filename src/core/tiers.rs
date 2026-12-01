#[cfg(feature = "alloc")]
use alloc::{boxed::Box, vec::Vec};
use core::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use no_std_tool::{CachePadded, SlotHandle};

const SWAR_LO16: u64 = 0x7FFF_7FFF_7FFF_7FFF;
const SWAR_HI16: u64 = 0x8000_8000_8000_8000;
const SWAR_LO8: u64 = 0x7F7F_7F7F_7F7F_7F7F;
const SWAR_HI8: u64 = 0x8080_8080_8080_8080;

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

/// Cache-line-aligned associative set owning packed SWAR tags, per-set CLOCK hand,
/// and monotonicity version counter.
///
/// With `WAYS = 4`, `CacheSet<4>` occupies `4 * 16 + 8 + 1 + 8 = 81` bytes (`<= 128B`), keeping all
/// ways, packed 16-bit SWAR tags, clock hand, and invalidation version in a single Apple Silicon
/// cache line via [`CachePadded`]. With `WAYS = 8`, `tags` packs 8×8-bit SWAR tags.
pub struct CacheSet<const WAYS: usize> {
    pub tags: AtomicU64,
    pub slots: [CacheSlot; WAYS],
    pub hand: AtomicU8,
    pub version: AtomicU64,
}

impl<const WAYS: usize> CacheSet<WAYS> {
    pub const fn new() -> Self {
        Self {
            tags: AtomicU64::new(0),
            slots: [const { CacheSlot::new() }; WAYS],
            hand: AtomicU8::new(0),
            version: AtomicU64::new(1),
        }
    }

    /// Computes a safe bit-parallel SWAR candidate `(mask, bit_shift)` over `self.tags`.
    ///
    /// - `WAYS <= 4`: 16-bit SWAR lanes (`shift = 4`, `0` false positives against empty lanes).
    /// - `WAYS == 8`: 8-bit SWAR lanes (`shift = 3`, `0` false positives against empty lanes).
    /// - `WAYS == 16`: linear fallback mask `0xFFFF` (`shift = 0`).
    #[inline(always)]
    pub fn swar_match_mask(&self, hash: u64) -> (u64, u32) {
        if WAYS <= 4 {
            let t16 = (((hash >> 48) as u16).max(1)) as u64;
            let pat = 0x0001_0001_0001_0001u64 * t16;
            let tags = self.tags.load(Ordering::Acquire);
            let x = tags ^ pat;
            let mask = !(((x & SWAR_LO16).wrapping_add(SWAR_LO16)) | x) & SWAR_HI16;
            (mask, 4)
        } else if WAYS == 8 {
            let t8 = (((hash >> 56) as u8).max(1)) as u64;
            let pat = 0x0101_0101_0101_0101u64 * t8;
            let tags = self.tags.load(Ordering::Acquire);
            let x = tags ^ pat;
            let mask = !(((x & SWAR_LO8).wrapping_add(SWAR_LO8)) | x) & SWAR_HI8;
            (mask, 3)
        } else {
            ((1u64 << WAYS) - 1, 0)
        }
    }

    /// Atomically updates the packed SWAR tag lane for `way`.
    #[inline(always)]
    pub fn set_lane_tag(&self, way: usize, hash: u64) {
        if WAYS <= 4 {
            let t16 = (((hash >> 48) as u16).max(1)) as u64;
            let off = way * 16;
            let mask = 0xFFFFu64 << off;
            let _ = self.tags.try_update(Ordering::AcqRel, Ordering::Acquire, |t| {
                Some((t & !mask) | (t16 << off))
            });
        } else if WAYS == 8 {
            let t8 = (((hash >> 56) as u8).max(1)) as u64;
            let off = way * 8;
            let mask = 0xFFu64 << off;
            let _ = self.tags.try_update(Ordering::AcqRel, Ordering::Acquire, |t| {
                Some((t & !mask) | (t8 << off))
            });
        }
    }

    /// Atomically clears the packed SWAR tag lane for `way` (`0` = empty).
    #[inline(always)]
    pub fn clear_lane_tag(&self, way: usize) {
        if WAYS <= 4 {
            let off = way * 16;
            let mask = 0xFFFFu64 << off;
            let _ = self.tags.try_update(Ordering::AcqRel, Ordering::Acquire, |t| {
                Some(t & !mask)
            });
        } else if WAYS == 8 {
            let off = way * 8;
            let mask = 0xFFu64 << off;
            let _ = self.tags.try_update(Ordering::AcqRel, Ordering::Acquire, |t| {
                Some(t & !mask)
            });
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
        let raw = (hash >> 48) as u16;
        if raw == 0 { 1 } else { raw }
    }

    #[inline(always)]
    pub fn sets_slice(&self) -> &[CachePadded<CacheSet<WAYS>>] {
        self.sets.as_slice()
    }
}
