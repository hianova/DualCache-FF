use crate::core::config::{EntryControl, MAX_LOOKAHEAD_DIST, MAX_PRIORITY};

/// Low 16 bits: hash verification tag (`(hash >> 48) as u16`).
pub const TAG_MASK: u64 = 0xFFFF;
/// Bit 16: single-bit CLOCK/SIEVE visited flag (`fetch_or` only on `0 -> 1`, zero write on hot reads).
pub const VISITED_BIT: u64 = 1u64 << 16;
/// Bits 17..24: 7-bit explicit priority (`0..=127`).
pub const PRIORITY_SHIFT: u32 = 17;
pub const PRIORITY_MASK: u64 = 0x7Fu64 << PRIORITY_SHIFT;
/// Bits 24..40: 16-bit saturating explicit pin reference count (`> 0` => non-evictable).
pub const PIN_SHIFT: u32 = 24;
pub const PIN_MASK: u64 = 0xFFFFu64 << PIN_SHIFT;
/// Bits 40..64: 24-bit explicit Belady MIN lookahead distance (`0` = unknown, larger = further away).
pub const DIST_SHIFT: u32 = 40;
pub const DIST_MASK: u64 = 0x00FF_FFFFu64 << DIST_SHIFT;

/// Packs all slot metadata fields into one atomic `u64` matching `DualCache/Theory.lean`.
#[inline(always)]
pub const fn pack_meta(
    tag: u16,
    visited: bool,
    priority: u8,
    pin_count: u16,
    next_use_dist: u32,
) -> u64 {
    let p = if priority > MAX_PRIORITY {
        MAX_PRIORITY
    } else {
        priority
    };
    let d = if next_use_dist > MAX_LOOKAHEAD_DIST {
        MAX_LOOKAHEAD_DIST
    } else {
        next_use_dist
    };
    let v = if visited { VISITED_BIT } else { 0 };
    (tag as u64)
        | v
        | ((p as u64) << PRIORITY_SHIFT)
        | ((pin_count as u64) << PIN_SHIFT)
        | ((d as u64) << DIST_SHIFT)
}

#[inline(always)]
pub const fn meta_tag(meta: u64) -> u16 {
    (meta & TAG_MASK) as u16
}

#[inline(always)]
pub const fn meta_visited(meta: u64) -> bool {
    (meta & VISITED_BIT) != 0
}

#[inline(always)]
pub const fn meta_priority(meta: u64) -> u8 {
    ((meta >> PRIORITY_SHIFT) & 0x7F) as u8
}

#[inline(always)]
pub const fn meta_pin_count(meta: u64) -> u16 {
    ((meta >> PIN_SHIFT) & 0xFFFF) as u16
}

#[inline(always)]
pub const fn meta_dist(meta: u64) -> u32 {
    ((meta >> DIST_SHIFT) & 0x00FF_FFFF) as u32
}

#[inline(always)]
pub const fn meta_with_pin(meta: u64, pin_count: u16) -> u64 {
    (meta & !PIN_MASK) | ((pin_count as u64) << PIN_SHIFT)
}

#[inline(always)]
pub const fn meta_with_dist(meta: u64, next_use_dist: u32) -> u64 {
    let d = if next_use_dist > MAX_LOOKAHEAD_DIST {
        MAX_LOOKAHEAD_DIST
    } else {
        next_use_dist
    };
    (meta & !DIST_MASK) | ((d as u64) << DIST_SHIFT)
}

#[inline(always)]
pub const fn meta_from_control(tag: u16, control: EntryControl) -> u64 {
    pack_meta(
        tag,
        control.initial_visited,
        control.priority,
        if control.pinned { 1 } else { 0 },
        control.next_use_dist,
    )
}

/// Deterministic victim-selection decision for one associative set.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct VictimDecision {
    pub way: usize,
    pub next_hand: usize,
    pub clear_visited_mask: u16,
}

/// Pure zero-heuristic victim selection within an associative set (`0..WAYS`).
///
/// Guaranteed invariants (formally proved in `DualCache/Theory.lean`):
/// 1. **Hard Pin Safety**: Never selects a way with `meta_pin_count(metas[w]) > 0`. Returns `None`
///    if all ways are pinned.
/// 2. **Priority Monotonicity**: Only considers unpinned ways attaining the minimum priority
///    in the set. If `strict_priority && min_prio > incoming_priority`, returns `None`.
/// 3. **Exact Belady MIN**: When any candidate way carries `meta_dist > 0`, selects the candidate
///    with maximal `meta_dist` (tie-broken deterministically in scan order from `hand`).
/// 4. **Per-Set 1-bit CLOCK/SIEVE**: Otherwise clears `visited` on passed candidates until hitting
///    the first unvisited candidate, or evicts the first candidate in wrap-around order (`<= 2*WAYS`).
pub fn select_victim_in_set<const WAYS: usize>(
    metas: &[u64; WAYS],
    hand: usize,
    incoming_priority: u8,
    strict_priority: bool,
) -> Option<VictimDecision> {
    assert!(WAYS > 0 && WAYS <= 16, "WAYS must satisfy 1..=16");

    let start = hand % WAYS;
    let mut min_prio = u8::MAX;
    let mut any_unpinned = false;
    let mut has_lookahead = false;

    for m in metas.iter() {
        if meta_pin_count(*m) == 0 {
            any_unpinned = true;
            let p = meta_priority(*m);
            if p < min_prio {
                min_prio = p;
            }
        }
    }

    if !any_unpinned {
        return None;
    }
    if strict_priority && min_prio > incoming_priority {
        return None;
    }

    for m in metas.iter() {
        if meta_pin_count(*m) == 0 && meta_priority(*m) == min_prio && meta_dist(*m) > 0 {
            has_lookahead = true;
            break;
        }
    }

    if has_lookahead {
        let mut best_way = WAYS;
        let mut best_dist = 0u32;
        for step in 0..WAYS {
            let w = (start + step) % WAYS;
            let m = metas[w];
            if meta_pin_count(m) == 0 && meta_priority(m) == min_prio {
                let d = meta_dist(m);
                if best_way == WAYS || d > best_dist {
                    best_dist = d;
                    best_way = w;
                }
            }
        }
        return Some(VictimDecision {
            way: best_way,
            next_hand: (best_way + 1) % WAYS,
            clear_visited_mask: 0,
        });
    }

    let mut clear_mask = 0u16;
    for step in 0..WAYS {
        let w = (start + step) % WAYS;
        let m = metas[w];
        if meta_pin_count(m) == 0 && meta_priority(m) == min_prio {
            if !meta_visited(m) {
                return Some(VictimDecision {
                    way: w,
                    next_hand: (w + 1) % WAYS,
                    clear_visited_mask: clear_mask,
                });
            }
            clear_mask |= 1u16 << w;
        }
    }

    for step in 0..WAYS {
        let w = (start + step) % WAYS;
        let m = metas[w];
        if meta_pin_count(m) == 0 && meta_priority(m) == min_prio {
            return Some(VictimDecision {
                way: w,
                next_hand: (w + 1) % WAYS,
                clear_visited_mask: clear_mask,
            });
        }
    }

    None
}
