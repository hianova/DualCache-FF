use crate::core::policy::{DefaultEvictionPolicy, EvictionPolicy};

/// Default thread-local L1 cache capacity (entries), sized for Apple Silicon M1 128 KB L1D.
pub const DEFAULT_TLS_CAP: usize = 512;
/// Default global hot tier (T0) direct-mapped slots, sized inside M1 2 MB L2 working set.
pub const DEFAULT_T0_CAP: usize = 16_384;
/// Default global warm tier (T1) direct-mapped slots.
pub const DEFAULT_T1_CAP: usize = 32_768;
/// Default global main tier (T2) 4-way set-associative slots, anchored below the 8 MB L2/SLC cliff.
pub const DEFAULT_T2_CAP: usize = 131_072;
/// Default total backing `TaggedSlab` slots covering T0 + T1 + T2 plus transient promotion headroom.
pub const DEFAULT_TOTAL_CAP: usize = 262_144;
/// Default maximum concurrent registered worker slots in the QSBR domain.
pub const DEFAULT_MAX_THREADS: usize = 64;

/// Number of ways per set in the main associative tier (`T2`).
pub const MAIN_WAYS: usize = 4;

/// Static configuration policy controlling tier promotion thresholds and eviction behavior.
pub trait CachePolicy {
    type Evict: EvictionPolicy + Default + Send + Sync + 'static;
    const T0_THRESHOLD: u16;
    const T1_THRESHOLD: u16;
    const T2_THRESHOLD: u16;
}

/// Default exponential promotion thresholds (`T2 -> T1` at 4 hits, `T1 -> T0` at 16 hits).
#[derive(Copy, Clone, Debug, Default)]
pub struct DefaultExponentialPolicy;

impl CachePolicy for DefaultExponentialPolicy {
    type Evict = DefaultEvictionPolicy;
    const T0_THRESHOLD: u16 = 16;
    const T1_THRESHOLD: u16 = 4;
    const T2_THRESHOLD: u16 = 1;
}

/// Conservative promotion policy suited to scan-heavy or uniform-key churn workloads.
#[derive(Copy, Clone, Debug, Default)]
pub struct HighChurnPolicy;

impl CachePolicy for HighChurnPolicy {
    type Evict = DefaultEvictionPolicy;
    const T0_THRESHOLD: u16 = 32;
    const T1_THRESHOLD: u16 = 8;
    const T2_THRESHOLD: u16 = 1;
}
