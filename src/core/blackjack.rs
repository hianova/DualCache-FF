use core::sync::atomic::{AtomicU64, Ordering};
use no_std_tool::CachePadded;

/// Single cache-line atomic register packing four 16-bit promotion/warmup thresholds:
/// `(t0_thresh, t1_thresh, t2_thresh, warmup_thresh)`.
pub struct PackedBlackjack {
    raw: CachePadded<AtomicU64>,
}

impl PackedBlackjack {
    /// Creates a new packed threshold register.
    pub const fn new(
        t0_thresh: u16,
        t1_thresh: u16,
        t2_thresh: u16,
        warmup_thresh: u16,
    ) -> Self {
        Self {
            raw: CachePadded::new(AtomicU64::new(Self::pack(
                t0_thresh,
                t1_thresh,
                t2_thresh,
                warmup_thresh,
            ))),
        }
    }

    #[inline(always)]
    const fn pack(t0: u16, t1: u16, t2: u16, warmup: u16) -> u64 {
        (t0 as u64)
            | ((t1 as u64) << 16)
            | ((t2 as u64) << 32)
            | ((warmup as u64) << 48)
    }

    #[inline(always)]
    const fn unpack(v: u64) -> (u16, u16, u16, u16) {
        (
            v as u16,
            (v >> 16) as u16,
            (v >> 32) as u16,
            (v >> 48) as u16,
        )
    }

    /// Reads `(t0_thresh, t1_thresh, t2_thresh, warmup_thresh)` in a single relaxed load.
    #[inline(always)]
    pub fn load_params(&self) -> (u16, u16, u16, u16) {
        Self::unpack(self.raw.load(Ordering::Relaxed))
    }

    /// Atomically replaces all four threshold parameters.
    #[inline]
    pub fn store_params(&self, t0: u16, t1: u16, t2: u16, warmup: u16) {
        self.raw
            .store(Self::pack(t0, t1, t2, warmup), Ordering::Release);
    }

    /// Atomically adjusts `t0_thresh` (clamped to `[1, u16::MAX]`) without dropping the other thresholds.
    pub fn adjust_t0(&self, t0: u16) {
        let _ = self
            .raw
            .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                let (_, t1, t2, warmup) = Self::unpack(cur);
                Some(Self::pack(t0.max(1), t1, t2, warmup))
            });
    }

    /// Atomically adjusts `t1_thresh` (clamped to `[1, u16::MAX]`).
    pub fn adjust_t1(&self, t1: u16) {
        let _ = self
            .raw
            .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                let (t0, _, t2, warmup) = Self::unpack(cur);
                Some(Self::pack(t0, t1.max(1), t2, warmup))
            });
    }
}
