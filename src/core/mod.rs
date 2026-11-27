pub mod config;
pub mod engine;
pub mod policy;
pub mod tiers;

pub use config::{
    DEFAULT_MAX_THREADS, DEFAULT_SETS, DEFAULT_TLS_CAP, DEFAULT_TOTAL_CAP, DEFAULT_WAYS,
    EntryControl, MAX_LOOKAHEAD_DIST, MAX_PRIORITY,
};
pub use engine::{CacheEntry, CacheStatsSnapshot, DualCacheCore};
pub use policy::{
    DIST_MASK, DIST_SHIFT, PIN_MASK, PIN_SHIFT, PRIORITY_MASK, PRIORITY_SHIFT, TAG_MASK,
    VISITED_BIT, VictimDecision, meta_dist, meta_from_control, meta_pin_count, meta_priority,
    meta_tag, meta_visited, meta_with_dist, meta_with_pin, pack_meta, select_victim_in_set,
};
pub use tiers::{CacheSet, CacheSlot, INSTALLING_RAW, SetTable};
