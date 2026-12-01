/// Default thread-local L1 cache capacity (entries), sized for Apple Silicon M1 128 KB L1D.
pub const DEFAULT_TLS_CAP: usize = 512;
/// Default number of associative sets in the global single-copy table (`SETS * WAYS = 131,072`).
pub const DEFAULT_SETS: usize = 32_768;
/// Default associativity (ways per set). Four ways pack into one 128-byte Apple Silicon cache line.
pub const DEFAULT_WAYS: usize = 4;
/// Default total backing `TaggedSlab` capacity (`SETS * WAYS` plus `1.25×` concurrency headroom
/// enabled by thread-local `LocalSlabPool` direct recycling).
pub const DEFAULT_TOTAL_CAP: usize = 163_840;
/// Default maximum concurrent registered worker slots in the QSBR domain.
pub const DEFAULT_MAX_THREADS: usize = 64;

/// Maximum structural priority level representable in `SlotMeta` (7 bits: `0..=127`).
pub const MAX_PRIORITY: u8 = 127;
/// Maximum explicit Belady MIN lookahead distance representable in `SlotMeta` (24 bits).
pub const MAX_LOOKAHEAD_DIST: u32 = 0x00FF_FFFF;

/// Explicit zero-heuristic admission, pinning, priority, and Belady-lookahead control.
///
/// Replaces all ad-hoc heuristic promotion thresholds with caller- or scheduler-supplied
/// deterministic invariants:
/// - `priority`: explicit class ordering (`0` ephemeral/scan, `1` standard, `2+` shared/prefix).
/// - `pinned`: hard non-evictable reference (`pin_count >= 1` until explicitly unpinned/removed).
/// - `next_use_dist`: `0` selects deterministic per-set 1-bit CLOCK/SIEVE; `1..=MAX_LOOKAHEAD_DIST`
///   enables exact Belady MIN (evicts furthest known next-use distance first).
/// - `initial_visited`: whether a newly inserted entry starts with `visited = 1`.
/// - `strict_priority`: when `true`, never evicts an entry with `priority > self.priority`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct EntryControl {
    pub priority: u8,
    pub pinned: bool,
    pub next_use_dist: u32,
    pub initial_visited: bool,
    pub strict_priority: bool,
}

impl EntryControl {
    /// Standard SIEVE cache entry (`priority = 1`, `initial_visited = false`, per-set 1-bit SIEVE/CLOCK).
    #[inline(always)]
    pub const fn standard() -> Self {
        Self {
            priority: 1,
            pinned: false,
            next_use_dist: 0,
            initial_visited: false,
            strict_priority: false,
        }
    }

    /// Cold ephemeral streaming entry (`priority = 0`, `visited = false`, `strict_priority = true`).
    ///
    /// Mathematically cannot evict any entry with `priority >= 1`.
    #[inline(always)]
    pub const fn ephemeral() -> Self {
        Self {
            priority: 0,
            pinned: false,
            next_use_dist: 0,
            initial_visited: false,
            strict_priority: true,
        }
    }

    /// Explicitly pinned non-evictable entry at `priority` (clamped to [`MAX_PRIORITY`]).
    #[inline(always)]
    pub const fn pinned(priority: u8) -> Self {
        let clamped = if priority > MAX_PRIORITY {
            MAX_PRIORITY
        } else {
            priority
        };
        Self {
            priority: clamped,
            pinned: true,
            next_use_dist: 0,
            initial_visited: true,
            strict_priority: false,
        }
    }

    /// Deterministic Belady MIN lookahead entry with known next-use distance `next_use_dist`.
    ///
    /// If `next_use_dist == 0`, falls back cleanly to 1-bit CLOCK/SIEVE.
    #[inline(always)]
    pub const fn with_lookahead(priority: u8, next_use_dist: u32) -> Self {
        let clamped_p = if priority > MAX_PRIORITY {
            MAX_PRIORITY
        } else {
            priority
        };
        let clamped_d = if next_use_dist > MAX_LOOKAHEAD_DIST {
            MAX_LOOKAHEAD_DIST
        } else {
            next_use_dist
        };
        Self {
            priority: clamped_p,
            pinned: false,
            next_use_dist: clamped_d,
            initial_visited: true,
            strict_priority: false,
        }
    }

    /// Sets `strict_priority` admission guard.
    #[inline(always)]
    pub const fn with_strict_priority(mut self, strict: bool) -> Self {
        self.strict_priority = strict;
        self
    }

    /// Explicitly configures the initial `visited` bit.
    #[inline(always)]
    pub const fn with_initial_visited(mut self, visited: bool) -> Self {
        self.initial_visited = visited;
        self
    }
}

impl Default for EntryControl {
    #[inline(always)]
    fn default() -> Self {
        Self::standard()
    }
}
