use core::sync::atomic::{AtomicU32, Ordering};

/// Safe victim-selection strategy invoked when an associative cache set in `T2` is full.
pub trait EvictionPolicy {
    /// Selects a victim way index in `0..WAYS` from per-way hit frequencies and a shared clock hand.
    fn select_victim<const WAYS: usize>(&self, hits: &[u16; WAYS], clock_hand: &AtomicU32) -> usize;
}

/// Approximate-LFU ring-clock eviction policy with zero unsafe code.
///
/// Advances `clock_hand` to spread ties across ways evenly while evicting the coldest way.
#[derive(Copy, Clone, Debug, Default)]
pub struct RingClockLfuPolicy;

pub type DefaultEvictionPolicy = RingClockLfuPolicy;

impl EvictionPolicy for RingClockLfuPolicy {
    #[inline]
    fn select_victim<const WAYS: usize>(
        &self,
        hits: &[u16; WAYS],
        clock_hand: &AtomicU32,
    ) -> usize {
        if WAYS <= 1 {
            return 0;
        }
        let start = (clock_hand.fetch_add(1, Ordering::Relaxed) as usize) % WAYS;
        let mut best_way = start;
        let mut best_hits = u16::MAX;
        for step in 0..WAYS {
            let w = (start + step) % WAYS;
            let h = hits[w];
            if h == 0 {
                return w;
            }
            if h < best_hits {
                best_hits = h;
                best_way = w;
            }
        }
        best_way
    }
}
