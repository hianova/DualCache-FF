//! Multi-Tenant Prefix-Tree (RadixAttention) KV-Cache & Tree-Aware Pinning Engine.
//!
//! Built strictly with `#![no_std]` (plus `#[cfg(feature = "alloc")]` collections and
//! `#[cfg(feature = "std")]` synchronization) and `#![forbid(unsafe_code)]`.
//!
//! Models prefix-tree residency, parent-child refcounting, and leaf-to-root release
//! matching the Lean 4 formal invariants in `DualCache/V5Theorems.lean`:
//! - A node is evictable if and only if `pin_count == 0 && child_refs == 0`.
//! - Any active child branch holds a refcount (`child_refs >= 1`) on its parent,
//!   mathematically preventing ancestor eviction while descendants remain resident.
//! - Releasing a branch propagates unpinning strictly from leaf back toward root;
//!   evicting unpinned leaves detaches child refcounts so parents become evictable.

#[cfg(feature = "alloc")]
use alloc::collections::BTreeMap;
#[cfg(feature = "alloc")]
use alloc::vec::Vec;
#[cfg(feature = "std")]
use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
#[cfg(feature = "std")]
use no_std_tool::CachePadded;
#[cfg(feature = "std")]
use std::sync::RwLock;

#[cfg(feature = "std")]
use crate::core::config::{DEFAULT_MAX_THREADS, DEFAULT_TLS_CAP, DEFAULT_TOTAL_CAP};
use crate::kv_prefix::KvBlockKey;
#[cfg(feature = "std")]
use crate::kv_prefix::{
    DEFAULT_KV_SETS, DEFAULT_KV_WAYS, KvCacheStats, KvPageHandle, KvPageMeta, KvPhase, KvTlsHandle,
    PrefixKvCache,
};

/// Returns `true` iff a radix prefix node is both unpinned (`pin_count == 0`) and a leaf
/// (`child_refs == 0`), matching `DualCache.V5.canEvictNode`.
#[inline(always)]
pub const fn can_evict_node(pin_count: u16, child_refs: u32) -> bool {
    pin_count == 0 && child_refs == 0
}

/// Increments a parent node's active child refcount, returning `None` on `u32::MAX` overflow.
#[inline(always)]
pub const fn attach_child_ref(child_refs: u32) -> Option<u32> {
    child_refs.checked_add(1)
}

/// Decrements a parent node's active child refcount, returning `None` if already `0`.
#[inline(always)]
pub const fn detach_child_ref(child_refs: u32) -> Option<u32> {
    child_refs.checked_sub(1)
}

/// Increments a node's active pin refcount, returning `None` on `u16::MAX` overflow.
#[inline(always)]
pub const fn attach_pin(pin_count: u16) -> Option<u16> {
    pin_count.checked_add(1)
}

/// Decrements a node's active pin refcount, returning `None` if already `0`.
#[inline(always)]
pub const fn detach_pin(pin_count: u16) -> Option<u16> {
    pin_count.checked_sub(1)
}

/// Tenant-isolated identifier for a node in [`RadixPrefixTree`].
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RadixNodeId {
    pub tenant_id: u64,
    pub prefix_hash: u64,
}

impl RadixNodeId {
    /// Creates a new `(tenant_id, prefix_hash)` node identifier.
    #[inline(always)]
    pub const fn new(tenant_id: u64, prefix_hash: u64) -> Self {
        Self {
            tenant_id,
            prefix_hash,
        }
    }
}

/// Tracked prefix-tree node storing structural links, pinning state, child refcounts, and residency.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct RadixNode {
    pub tenant_id: u64,
    pub prefix_hash: u64,
    pub key: KvBlockKey,
    pub parent: Option<RadixNodeId>,
    /// Zero-based block depth (`0` for the first block of a prefix chain).
    pub depth: u32,
    pub pin_count: u16,
    pub child_refs: u32,
    pub resident: bool,
}

impl RadixNode {
    /// Returns this node's [`RadixNodeId`].
    #[inline(always)]
    pub const fn id(&self) -> RadixNodeId {
        RadixNodeId::new(self.tenant_id, self.prefix_hash)
    }

    /// Returns `true` iff `pin_count == 0 && child_refs == 0`.
    #[inline(always)]
    pub const fn can_evict(&self) -> bool {
        can_evict_node(self.pin_count, self.child_refs)
    }

    /// Returns `true` iff this node is currently resident, unpinned, and has zero active children.
    #[inline(always)]
    pub const fn is_evictable_leaf(&self) -> bool {
        self.resident && can_evict_node(self.pin_count, self.child_refs)
    }
}

#[cfg(feature = "alloc")]
mod radix_alloc {
    use super::*;

    /// Result of a longest-prefix match against [`RadixPrefixTree`] or [`RadixKvCache`].
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct PrefixMatch {
        /// Number of contiguous prefix blocks matched from the root.
        pub matched_blocks: usize,
        /// Exact [`KvBlockKey`] coordinates for each matched block in root-to-leaf order.
        pub matched_keys: Vec<KvBlockKey>,
        /// Index in the caller's `blocks` slice where the uncached tail begins (`== matched_blocks`).
        pub uncached_tail_start: usize,
    }

    /// Multi-tenant prefix tree tracking deterministic hash chains, parent links, pin counts,
    /// child refcounts, and block residency.
    #[derive(Clone, Debug, Default)]
    pub struct RadixPrefixTree {
        nodes: BTreeMap<RadixNodeId, RadixNode>,
    }

    impl RadixPrefixTree {
        /// Creates an empty [`RadixPrefixTree`].
        pub fn new() -> Self {
            Self {
                nodes: BTreeMap::new(),
            }
        }

        /// Number of currently resident nodes across all tenants.
        pub fn resident_len(&self) -> usize {
            self.nodes.values().filter(|n| n.resident).count()
        }

        /// Total tracked nodes (including evicted non-resident tombstones).
        pub fn total_len(&self) -> usize {
            self.nodes.len()
        }

        /// Returns `true` when there are no resident nodes in the tree.
        pub fn is_empty(&self) -> bool {
            !self.nodes.values().any(|n| n.resident)
        }

        /// Looks up a node by `(tenant_id, prefix_hash)`.
        pub fn node(&self, tenant_id: u64, prefix_hash: u64) -> Option<&RadixNode> {
            self.nodes.get(&RadixNodeId::new(tenant_id, prefix_hash))
        }

        pub(crate) fn insert_step(
            &mut self,
            tenant_id: u64,
            parent: Option<RadixNodeId>,
            prefix_hash: u64,
            depth: u32,
        ) -> bool {
            let id = RadixNodeId::new(tenant_id, prefix_hash);
            if let Some(existing) = self.nodes.get(&id) {
                let Some(next_pins) = attach_pin(existing.pin_count) else {
                    return false;
                };
                let was_resident = existing.resident;
                if !was_resident
                    && let Some(parent_id) = parent
                    && !self.attach_parent_child_ref(parent_id)
                {
                    return false;
                }
                if let Some(node) = self.nodes.get_mut(&id) {
                    node.pin_count = next_pins;
                    if !was_resident {
                        node.resident = true;
                        node.child_refs = 0;
                        node.parent = parent;
                        node.depth = depth;
                        node.key = KvBlockKey::new(prefix_hash, 0, depth);
                    }
                }
                return true;
            }

            if let Some(parent_id) = parent
                && !self.attach_parent_child_ref(parent_id)
            {
                return false;
            }

            self.nodes.insert(
                id,
                RadixNode {
                    tenant_id,
                    prefix_hash,
                    key: KvBlockKey::new(prefix_hash, 0, depth),
                    parent,
                    depth,
                    pin_count: 1,
                    child_refs: 0,
                    resident: true,
                },
            );
            true
        }

        fn attach_parent_child_ref(&mut self, parent_id: RadixNodeId) -> bool {
            let Some(parent_node) = self.nodes.get_mut(&parent_id) else {
                return false;
            };
            let Some(next_refs) = attach_child_ref(parent_node.child_refs) else {
                return false;
            };
            parent_node.child_refs = next_refs;
            true
        }

        /// Inserts and pins a chain of token blocks for `tenant_id`, linking each block to its
        /// parent and attaching child refcounts so ancestors cannot be evicted while descendants
        /// are resident.
        pub fn insert_prefix_chain(&mut self, tenant_id: u64, blocks: &[&[u32]]) -> Vec<KvBlockKey> {
            let mut keys = Vec::with_capacity(blocks.len());
            let mut cur_hash = KvBlockKey::tenant_root_hash(tenant_id);
            let mut parent: Option<RadixNodeId> = None;

            for (idx, block) in blocks.iter().enumerate() {
                cur_hash = KvBlockKey::extend_prefix_hash(cur_hash, block);
                let depth = idx as u32;
                if !self.insert_step(tenant_id, parent, cur_hash, depth) {
                    break;
                }
                keys.push(KvBlockKey::new(cur_hash, 0, depth));
                parent = Some(RadixNodeId::new(tenant_id, cur_hash));
            }
            keys
        }

        /// Computes the longest contiguous resident prefix match for `(tenant_id, blocks)`.
        pub fn longest_prefix_match(&self, tenant_id: u64, blocks: &[&[u32]]) -> PrefixMatch {
            let mut matched_keys = Vec::new();
            let matched_blocks = self.longest_prefix_match_into(tenant_id, blocks, &mut matched_keys);
            PrefixMatch {
                matched_blocks,
                matched_keys,
                uncached_tail_start: matched_blocks,
            }
        }

        /// Writes the longest contiguous resident prefix match into caller-owned `out_keys`,
        /// avoiding allocations on empty matches or buffer reuse.
        pub fn longest_prefix_match_into(
            &self,
            tenant_id: u64,
            blocks: &[&[u32]],
            out_keys: &mut Vec<KvBlockKey>,
        ) -> usize {
            out_keys.clear();
            let mut cur_hash = KvBlockKey::tenant_root_hash(tenant_id);

            for (idx, block) in blocks.iter().enumerate() {
                cur_hash = KvBlockKey::extend_prefix_hash(cur_hash, block);
                let id = RadixNodeId::new(tenant_id, cur_hash);
                let Some(node) = self.nodes.get(&id) else {
                    break;
                };
                if !node.resident {
                    break;
                }
                if out_keys.is_empty() && blocks.len() > out_keys.capacity() {
                    out_keys.reserve(blocks.len() - out_keys.capacity());
                }
                out_keys.push(KvBlockKey::new(cur_hash, 0, idx as u32));
            }

            out_keys.len()
        }

        /// Increments `pin_count` on a resident node, returning `false` if missing, non-resident,
        /// or saturated.
        pub fn pin_node(&mut self, tenant_id: u64, prefix_hash: u64) -> bool {
            let Some(node) = self.nodes.get_mut(&RadixNodeId::new(tenant_id, prefix_hash)) else {
                return false;
            };
            if !node.resident {
                return false;
            }
            let Some(next_pins) = attach_pin(node.pin_count) else {
                return false;
            };
            node.pin_count = next_pins;
            true
        }

        /// Decrements `pin_count` on a resident node, returning `false` if missing, non-resident,
        /// or already at `0`.
        pub fn unpin_node(&mut self, tenant_id: u64, prefix_hash: u64) -> bool {
            let Some(node) = self.nodes.get_mut(&RadixNodeId::new(tenant_id, prefix_hash)) else {
                return false;
            };
            if !node.resident {
                return false;
            }
            let Some(next_pins) = detach_pin(node.pin_count) else {
                return false;
            };
            node.pin_count = next_pins;
            true
        }

        /// Propagates branch release/unpin strictly from `(tenant_id, leaf_prefix_hash)` back
        /// toward the tenant root along `parent` links, returning the number of nodes unpinned.
        pub fn release_branch_leaf_to_root(
            &mut self,
            tenant_id: u64,
            leaf_prefix_hash: u64,
        ) -> usize {
            let mut released = 0usize;
            let mut cursor = Some(RadixNodeId::new(tenant_id, leaf_prefix_hash));
            while let Some(node_id) = cursor {
                let Some(node) = self.nodes.get_mut(&node_id) else {
                    break;
                };
                if !node.resident {
                    break;
                }
                if let Some(next_pins) = detach_pin(node.pin_count) {
                    node.pin_count = next_pins;
                    released += 1;
                }
                cursor = node.parent;
            }
            released
        }

        /// Returns ONLY resident unpinned leaf nodes (`resident && child_refs == 0 && pin_count == 0`).
        pub fn evictable_leaves(&self) -> Vec<RadixNode> {
            self.nodes
                .values()
                .filter(|node| node.is_evictable_leaf())
                .copied()
                .collect()
        }

        /// Returns ONLY resident unpinned leaf nodes belonging to `tenant_id`.
        pub fn evictable_leaves_for_tenant(&self, tenant_id: u64) -> Vec<RadixNode> {
            self.nodes
                .values()
                .filter(|node| node.tenant_id == tenant_id && node.is_evictable_leaf())
                .copied()
                .collect()
        }

        /// Evicts `(tenant_id, prefix_hash)` iff it is resident and `can_evict_node(pin_count, child_refs)`.
        ///
        /// Marks the node non-resident and decrements its parent's `child_refs` via
        /// [`detach_child_ref`], restoring parent evictability once `child_refs` reaches `0`.
        pub fn evict_leaf(&mut self, tenant_id: u64, prefix_hash: u64) -> Option<RadixNode> {
            let id = RadixNodeId::new(tenant_id, prefix_hash);
            let parent_id = {
                let node = self.nodes.get_mut(&id)?;
                if !node.is_evictable_leaf() {
                    return None;
                }
                node.resident = false;
                node.parent
            };

            if let Some(pid) = parent_id
                && let Some(parent_node) = self.nodes.get_mut(&pid)
                && let Some(next_refs) = detach_child_ref(parent_node.child_refs)
            {
                parent_node.child_refs = next_refs;
            }

            self.nodes.get(&id).copied()
        }

        /// Iteratively evicts up to `max_evict` unpinned leaf nodes (deepest leaves first so
        /// parents whose last child was evicted become eligible on subsequent steps).
        pub fn evict_unpinned_leaves(&mut self, max_evict: usize) -> Vec<RadixNode> {
            let mut evicted = Vec::new();
            for _ in 0..max_evict {
                let next_target = self
                    .nodes
                    .values()
                    .filter(|n| n.is_evictable_leaf())
                    .max_by_key(|n| (n.depth, n.tenant_id, n.prefix_hash))
                    .map(RadixNode::id);

                let Some(id) = next_target else {
                    break;
                };
                if let Some(node) = self.evict_leaf(id.tenant_id, id.prefix_hash) {
                    evicted.push(node);
                } else {
                    break;
                }
            }
            evicted
        }

        /// Removes non-resident tombstones from internal storage and returns the count purged.
        pub fn purge_non_resident(&mut self) -> usize {
            let before = self.nodes.len();
            self.nodes.retain(|_, node| node.resident);
            before - self.nodes.len()
        }

        /// Clears all nodes from the prefix tree.
        pub fn clear(&mut self) {
            self.nodes.clear();
        }
    }
}

#[cfg(feature = "alloc")]
pub use radix_alloc::{PrefixMatch, RadixPrefixTree};

#[cfg(feature = "std")]
mod radix_std {
    use super::*;

    /// Number of tenant-sharded [`RadixPrefixTree`] locks in [`RadixKvCache`].
    pub const RADIX_SHARDS: usize = 16;

    #[inline(always)]
    const fn shard_index(tenant_id: u64) -> usize {
        ((tenant_id ^ (tenant_id >> 4)) as usize) & (RADIX_SHARDS - 1)
    }

    /// Thread-safe multi-tenant radix KV-cache combining tenant-sharded [`RadixPrefixTree`] locks
    /// with [`PrefixKvCache`] for deterministic prefix sharing, tree-aware pinning, and scan resistance.
    pub struct RadixKvCache<
        const SETS: usize = DEFAULT_KV_SETS,
        const WAYS: usize = DEFAULT_KV_WAYS,
        const TLS_CAP: usize = DEFAULT_TLS_CAP,
        const TOTAL_CAP: usize = DEFAULT_TOTAL_CAP,
        const MAX_THREADS: usize = DEFAULT_MAX_THREADS,
    > {
        shards: [CachePadded<RwLock<RadixPrefixTree>>; RADIX_SHARDS],
        kv: PrefixKvCache<SETS, WAYS, TLS_CAP, TOTAL_CAP, MAX_THREADS>,
        next_page_id: AtomicU32,
        active_pins: AtomicU64,
        evict_cursor: AtomicUsize,
    }

    /// Convenience alias for [`RadixKvCache`] using default capacities.
    pub type DefaultRadixKvCache = RadixKvCache;

    impl<
        const SETS: usize,
        const WAYS: usize,
        const TLS_CAP: usize,
        const TOTAL_CAP: usize,
        const MAX_THREADS: usize,
    > Default for RadixKvCache<SETS, WAYS, TLS_CAP, TOTAL_CAP, MAX_THREADS>
    {
        fn default() -> Self {
            Self::new()
        }
    }

    impl<
        const SETS: usize,
        const WAYS: usize,
        const TLS_CAP: usize,
        const TOTAL_CAP: usize,
        const MAX_THREADS: usize,
    > RadixKvCache<SETS, WAYS, TLS_CAP, TOTAL_CAP, MAX_THREADS>
    {
        fn init_shards() -> [CachePadded<RwLock<RadixPrefixTree>>; RADIX_SHARDS] {
            core::array::from_fn(|_| CachePadded::new(RwLock::new(RadixPrefixTree::new())))
        }

        /// Creates a new concurrent [`RadixKvCache`] with inline bounded QSBR reclamation.
        pub fn new() -> Self {
            Self {
                shards: Self::init_shards(),
                kv: PrefixKvCache::new(),
                next_page_id: AtomicU32::new(1),
                active_pins: AtomicU64::new(0),
                evict_cursor: AtomicUsize::new(0),
            }
        }

        /// Creates a new concurrent [`RadixKvCache`] with the background QSBR daemon enabled.
        #[cfg(feature = "daemon")]
        pub fn new_with_daemon() -> Self {
            Self {
                shards: Self::init_shards(),
                kv: PrefixKvCache::new_with_daemon(),
                next_page_id: AtomicU32::new(1),
                active_pins: AtomicU64::new(0),
                evict_cursor: AtomicUsize::new(0),
            }
        }

        /// Starts the background QSBR reclamation daemon if not already running.
        #[cfg(feature = "daemon")]
        pub fn start_daemon(&self) {
            self.kv.start_daemon();
        }

        /// Stops and joins the background QSBR reclamation daemon cleanly.
        #[cfg(feature = "daemon")]
        pub fn stop_daemon(&self) {
            self.kv.stop_daemon();
        }

        /// Registers the calling thread with the backing [`PrefixKvCache`] and returns its handle.
        pub fn register_thread(&self) -> KvTlsHandle<TLS_CAP, MAX_THREADS> {
            self.kv.register_thread()
        }

        /// Fallibly registers a worker thread with the backing [`PrefixKvCache`].
        pub fn try_register_thread(&self) -> Option<KvTlsHandle<TLS_CAP, MAX_THREADS>> {
            self.kv.try_register_thread()
        }

        #[inline(always)]
        fn read_shard(&self, tenant_id: u64) -> std::sync::RwLockReadGuard<'_, RadixPrefixTree> {
            self.shards[shard_index(tenant_id)]
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        }

        #[inline(always)]
        fn write_shard(&self, tenant_id: u64) -> std::sync::RwLockWriteGuard<'_, RadixPrefixTree> {
            self.shards[shard_index(tenant_id)]
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        }

        fn evict_unpinned_leaves_locked(
            tree: &mut RadixPrefixTree,
            kv: &PrefixKvCache<SETS, WAYS, TLS_CAP, TOTAL_CAP, MAX_THREADS>,
            max_evict: usize,
            handle: &KvTlsHandle<TLS_CAP, MAX_THREADS>,
        ) -> Vec<RadixNode> {
            let evicted = tree.evict_unpinned_leaves(max_evict);
            for node in &evicted {
                let _ = kv.remove(&node.key, handle);
            }
            evicted
        }

        fn evict_from_other_shards(
            &self,
            skip_shard: usize,
            max_evict: usize,
            handle: &KvTlsHandle<TLS_CAP, MAX_THREADS>,
        ) -> usize {
            let mut total = 0usize;
            for offset in 1..RADIX_SHARDS {
                if total >= max_evict {
                    break;
                }
                let sidx = (skip_shard + offset) & (RADIX_SHARDS - 1);
                let mut tree = self.shards[sidx]
                    .write()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let evicted =
                    Self::evict_unpinned_leaves_locked(&mut tree, &self.kv, max_evict - total, handle);
                total += evicted.len();
            }
            total
        }

        /// Inserts and pins a prefix chain for `tenant_id` in both [`RadixPrefixTree`] and
        /// [`PrefixKvCache`] (with [`KvPhase::SharedPrefix`]).
        pub fn insert_prefix_chain(
            &self,
            tenant_id: u64,
            blocks: &[&[u32]],
            handle: &KvTlsHandle<TLS_CAP, MAX_THREADS>,
        ) -> Vec<KvBlockKey> {
            let own_shard = shard_index(tenant_id);
            let mut tree = self.write_shard(tenant_id);
            let mut keys = Vec::with_capacity(blocks.len());
            let mut parent_hash = KvBlockKey::tenant_root_hash(tenant_id);
            let mut parent_id: Option<RadixNodeId> = None;

            for (idx, block) in blocks.iter().enumerate() {
                let prefix_hash = KvBlockKey::extend_prefix_hash(parent_hash, block);
                let depth = idx as u32;
                let key = KvBlockKey::new(prefix_hash, 0, depth);
                let already_resident = tree
                    .node(tenant_id, prefix_hash)
                    .is_some_and(|n| n.resident);

                if !already_resident {
                    let page_id = self.next_page_id.fetch_add(1, Ordering::Relaxed);
                    let token_count = block.len().min(u16::MAX as usize) as u16;
                    let meta = KvPageMeta::new(
                        page_id,
                        tenant_id,
                        (page_id as u64) * 4096,
                        token_count,
                        KvPhase::SharedPrefix,
                    )
                    .with_parent_hash(parent_hash);

                    let mut admitted = self.kv.pin_prefix(key, meta, handle);
                    if !admitted {
                        let evicted =
                            Self::evict_unpinned_leaves_locked(&mut tree, &self.kv, 16, handle);
                        if !evicted.is_empty() {
                            admitted = self.kv.pin_prefix(key, meta, handle);
                        } else {
                            drop(tree);
                            let other_evicted =
                                self.evict_from_other_shards(own_shard, 16, handle);
                            tree = self.write_shard(tenant_id);
                            if other_evicted > 0 {
                                admitted = self.kv.pin_prefix(key, meta, handle);
                            }
                        }
                    }
                    if !admitted {
                        break;
                    }
                }

                if !tree.insert_step(tenant_id, parent_id, prefix_hash, depth) {
                    if !already_resident {
                        let _ = self.kv.remove(&key, handle);
                    }
                    break;
                }

                self.active_pins.fetch_add(1, Ordering::Relaxed);
                keys.push(key);
                parent_hash = prefix_hash;
                parent_id = Some(RadixNodeId::new(tenant_id, prefix_hash));
            }
            keys
        }

        /// Computes the longest contiguous resident prefix match verified against both
        /// [`RadixPrefixTree`] and [`PrefixKvCache`] for `tenant_id`, writing keys into `out_keys`.
        pub fn longest_prefix_match_into(
            &self,
            tenant_id: u64,
            blocks: &[&[u32]],
            handle: &KvTlsHandle<TLS_CAP, MAX_THREADS>,
            out_keys: &mut Vec<KvBlockKey>,
        ) -> usize {
            out_keys.clear();
            if blocks.is_empty() {
                return 0;
            }
            let tree = self.read_shard(tenant_id);
            let mut cur_hash = KvBlockKey::tenant_root_hash(tenant_id);
            for (idx, block) in blocks.iter().enumerate() {
                cur_hash = KvBlockKey::extend_prefix_hash(cur_hash, block);
                let Some(node) = tree.node(tenant_id, cur_hash) else {
                    break;
                };
                if !node.resident {
                    break;
                }
                let key = KvBlockKey::new(cur_hash, 0, idx as u32);
                if self.kv.get_for_tenant(tenant_id, &key, handle).is_some() {
                    if out_keys.is_empty() && blocks.len() > out_keys.capacity() {
                        out_keys.reserve(blocks.len() - out_keys.capacity());
                    }
                    out_keys.push(key);
                } else {
                    break;
                }
            }
            out_keys.len()
        }

        /// Computes the longest contiguous resident prefix match verified against both
        /// [`RadixPrefixTree`] and [`PrefixKvCache`] for `tenant_id`.
        pub fn longest_prefix_match(
            &self,
            tenant_id: u64,
            blocks: &[&[u32]],
            handle: &KvTlsHandle<TLS_CAP, MAX_THREADS>,
        ) -> PrefixMatch {
            let mut matched_keys = Vec::new();
            let matched_blocks =
                self.longest_prefix_match_into(tenant_id, blocks, handle, &mut matched_keys);
            PrefixMatch {
                matched_blocks,
                matched_keys,
                uncached_tail_start: matched_blocks,
            }
        }

        /// Atomically matches the longest resident prefix for `(tenant_id, blocks)` and pins every
        /// matched node in the tree so concurrent eviction cannot reclaim them mid-request.
        pub fn match_and_pin_prefix(
            &self,
            tenant_id: u64,
            blocks: &[&[u32]],
            handle: &KvTlsHandle<TLS_CAP, MAX_THREADS>,
        ) -> PrefixMatch {
            if blocks.is_empty() {
                return PrefixMatch::default();
            }
            let mut tree = self.write_shard(tenant_id);
            let mut verified_keys = Vec::new();
            let mut cur_hash = KvBlockKey::tenant_root_hash(tenant_id);
            for (idx, block) in blocks.iter().enumerate() {
                cur_hash = KvBlockKey::extend_prefix_hash(cur_hash, block);
                let Some(node) = tree.node(tenant_id, cur_hash) else {
                    break;
                };
                if !node.resident {
                    break;
                }
                let key = KvBlockKey::new(cur_hash, 0, idx as u32);
                if self.kv.get_for_tenant(tenant_id, &key, handle).is_some()
                    && tree.pin_node(tenant_id, key.prefix_hash)
                {
                    self.active_pins.fetch_add(1, Ordering::Relaxed);
                    if verified_keys.is_empty() {
                        verified_keys.reserve(blocks.len());
                    }
                    verified_keys.push(key);
                } else {
                    break;
                }
            }
            let matched_blocks = verified_keys.len();
            PrefixMatch {
                matched_blocks,
                matched_keys: verified_keys,
                uncached_tail_start: matched_blocks,
            }
        }

        /// Releases/unpins a prefix branch strictly from `(tenant_id, leaf_prefix_hash)` back
        /// toward the tenant root, returning the number of nodes unpinned.
        pub fn release_branch_leaf_to_root(
            &self,
            tenant_id: u64,
            leaf_prefix_hash: u64,
        ) -> usize {
            let mut tree = self.write_shard(tenant_id);
            let released = tree.release_branch_leaf_to_root(tenant_id, leaf_prefix_hash);
            if released > 0 {
                let _ = self
                    .active_pins
                    .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                        Some(cur.saturating_sub(released as u64))
                    });
            }
            released
        }

        /// Returns a snapshot of all currently resident unpinned leaf nodes across all tenant shards.
        pub fn evictable_leaves(&self) -> Vec<RadixNode> {
            let mut all = Vec::new();
            for shard in &self.shards {
                let tree = shard
                    .read()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                all.extend(tree.evictable_leaves());
            }
            all
        }

        /// Returns a snapshot of currently resident unpinned leaf nodes for `tenant_id`.
        pub fn evictable_leaves_for_tenant(&self, tenant_id: u64) -> Vec<RadixNode> {
            self.read_shard(tenant_id)
                .evictable_leaves_for_tenant(tenant_id)
        }

        /// Evicts a single unpinned leaf node from both [`RadixPrefixTree`] and [`PrefixKvCache`].
        pub fn evict_leaf(
            &self,
            tenant_id: u64,
            prefix_hash: u64,
            handle: &KvTlsHandle<TLS_CAP, MAX_THREADS>,
        ) -> Option<RadixNode> {
            let mut tree = self.write_shard(tenant_id);
            let evicted = tree.evict_leaf(tenant_id, prefix_hash)?;
            let _ = self.kv.remove(&evicted.key, handle);
            Some(evicted)
        }

        /// Evicts up to `max_evict` unpinned leaves across tenant shards from both
        /// [`RadixPrefixTree`] and [`PrefixKvCache`].
        pub fn evict_unpinned_leaves(
            &self,
            max_evict: usize,
            handle: &KvTlsHandle<TLS_CAP, MAX_THREADS>,
        ) -> Vec<RadixNode> {
            let mut evicted = Vec::new();
            if max_evict == 0 {
                return evicted;
            }
            let start = self.evict_cursor.fetch_add(1, Ordering::Relaxed) & (RADIX_SHARDS - 1);
            for offset in 0..RADIX_SHARDS {
                let rem = max_evict.saturating_sub(evicted.len());
                if rem == 0 {
                    break;
                }
                let sidx = (start + offset) & (RADIX_SHARDS - 1);
                let mut tree = self.shards[sidx]
                    .write()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let part = Self::evict_unpinned_leaves_locked(&mut tree, &self.kv, rem, handle);
                evicted.extend(part);
            }
            evicted
        }

        /// Inserts a [`KvPhase::Decode`] block into the backing [`PrefixKvCache`].
        pub fn insert_decode(
            &self,
            key: KvBlockKey,
            mut meta: KvPageMeta,
            handle: &KvTlsHandle<TLS_CAP, MAX_THREADS>,
        ) -> bool {
            meta.phase = KvPhase::Decode;
            self.kv.insert(key, meta, handle)
        }

        /// Inserts a [`KvPhase::Decode`] block with explicit Belady MIN lookahead distance.
        pub fn insert_decode_with_lookahead(
            &self,
            key: KvBlockKey,
            mut meta: KvPageMeta,
            next_use_dist: u32,
            handle: &KvTlsHandle<TLS_CAP, MAX_THREADS>,
        ) -> bool {
            meta.phase = KvPhase::Decode;
            self.kv
                .insert_with_lookahead(key, meta, next_use_dist, handle)
        }

        /// Inserts a cold ephemeral [`KvPhase::PrefillBurst`] block (`priority = 0`,
        /// `strict_priority = true`), mathematically unable to evict `Decode` or `SharedPrefix`.
        pub fn insert_prefill_burst(
            &self,
            key: KvBlockKey,
            mut meta: KvPageMeta,
            handle: &KvTlsHandle<TLS_CAP, MAX_THREADS>,
        ) -> bool {
            meta.phase = KvPhase::PrefillBurst;
            meta.pinned = false;
            self.kv.insert(key, meta, handle)
        }

        /// Looks up a KV block in [`PrefixKvCache`] verifying strict ownership by `tenant_id`.
        pub fn get_for_tenant(
            &self,
            tenant_id: u64,
            key: &KvBlockKey,
            handle: &KvTlsHandle<TLS_CAP, MAX_THREADS>,
        ) -> Option<KvPageHandle> {
            self.kv.get_for_tenant(tenant_id, key, handle)
        }

        /// Returns a copy of the tracked [`RadixNode`] for `(tenant_id, prefix_hash)`, if any.
        pub fn node(&self, tenant_id: u64, prefix_hash: u64) -> Option<RadixNode> {
            self.read_shard(tenant_id)
                .node(tenant_id, prefix_hash)
                .copied()
        }

        /// Number of currently resident prefix nodes tracked across all tenant shards.
        pub fn resident_len(&self) -> usize {
            self.shards
                .iter()
                .map(|s| {
                    s.read()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .resident_len()
                })
                .sum()
        }

        /// Total active branch pin count across all resident nodes.
        pub fn active_pins(&self) -> u64 {
            self.active_pins.load(Ordering::Relaxed)
        }

        /// Returns aggregated statistics from the backing [`PrefixKvCache`].
        pub fn stats(&self) -> KvCacheStats {
            self.kv.stats()
        }

        /// Runs a bounded cooperative QSBR reclamation step on the backing [`PrefixKvCache`].
        pub fn reclaim_step(&self, budget: usize) -> usize {
            self.kv.reclaim_step(budget)
        }

        /// Advances the QSBR epoch and reclaims all retired slab entries.
        pub fn reclaim(&self) -> usize {
            self.kv.reclaim()
        }

        /// Clears all tenant-sharded [`RadixPrefixTree`] instances and [`PrefixKvCache`].
        pub fn clear(&self) {
            for shard in &self.shards {
                let mut tree = shard
                    .write()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                tree.clear();
            }
            self.active_pins.store(0, Ordering::Relaxed);
            self.kv.clear();
        }

        /// Exposes the underlying [`PrefixKvCache`].
        pub fn kv_cache(&self) -> &PrefixKvCache<SETS, WAYS, TLS_CAP, TOTAL_CAP, MAX_THREADS> {
            &self.kv
        }
    }
}

#[cfg(feature = "std")]
pub use radix_std::{DefaultRadixKvCache, RadixKvCache};
