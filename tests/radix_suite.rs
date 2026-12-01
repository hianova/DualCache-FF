#![forbid(unsafe_code)]

use dualcache_ff::radix::{
    PrefixMatch, RadixKvCache, RadixNodeId, RadixPrefixTree, attach_child_ref, attach_pin,
    can_evict_node, detach_child_ref, detach_pin,
};
use dualcache_ff::{KvBlockKey, KvPageMeta, KvPhase, PrefixHasher};
use std::sync::{Arc, Barrier};
use std::thread;

type SmallRadixKvCache = RadixKvCache<64, 8, 32, 2048, 16>;

#[test]
fn pure_tree_pinning_helpers_match_lean_invariants() {
    assert!(can_evict_node(0, 0));
    assert!(!can_evict_node(1, 0));
    assert!(!can_evict_node(0, 1));
    assert!(!can_evict_node(2, 3));

    assert_eq!(attach_child_ref(0), Some(1));
    assert_eq!(attach_child_ref(41), Some(42));
    assert_eq!(attach_child_ref(u32::MAX), None);

    assert_eq!(detach_child_ref(0), None);
    assert_eq!(detach_child_ref(1), Some(0));
    assert_eq!(detach_child_ref(42), Some(41));

    assert_eq!(attach_pin(0), Some(1));
    assert_eq!(attach_pin(u16::MAX), None);
    assert_eq!(detach_pin(0), None);
    assert_eq!(detach_pin(1), Some(0));

    // Lean theorem analogue: attachChild makes parent non-evictable even when pin_count == 0,
    // and detaching back from 1 -> 0 with pin_count == 0 restores evictability.
    let child_refs = attach_child_ref(0).unwrap();
    assert!(!can_evict_node(0, child_refs));
    let detached = detach_child_ref(child_refs).unwrap();
    assert!(can_evict_node(0, detached));
}

#[test]
fn lpm_splits_and_deterministic_key_chaining() {
    let mut tree = RadixPrefixTree::new();
    let tenant = 7u64;

    let sys0 = [1u32, 2, 3, 4];
    let sys1 = [5u32, 6, 7, 8];
    let tool = [9u32, 10, 11, 12];
    let user_a = [100u32, 101];
    let user_b = [200u32, 201];
    let probe_unseen = [300u32, 301];

    let keys_a = tree.insert_prefix_chain(tenant, &[&sys0, &sys1, &tool, &user_a]);
    let keys_b = tree.insert_prefix_chain(tenant, &[&sys0, &sys1, &user_b]);

    assert_eq!(keys_a.len(), 4);
    assert_eq!(keys_b.len(), 3);
    // Shared prefix blocks 0 and 1 yield identical keys.
    assert_eq!(keys_a[0], keys_b[0]);
    assert_eq!(keys_a[1], keys_b[1]);
    assert_ne!(keys_a[2], keys_b[2]);

    // Verify exact parity with PrefixHasher.
    let mut expected_hasher = PrefixHasher::new(tenant);
    for (i, blk) in [&sys0[..], &sys1[..], &tool[..], &user_a[..]]
        .iter()
        .enumerate()
    {
        let (ph, idx) = expected_hasher.push_block(blk);
        assert_eq!(keys_a[i], KvBlockKey::new(ph, 0, idx));
    }

    // Split probe matching [sys0, sys1] and missing at [probe_unseen].
    let split_match: PrefixMatch =
        tree.longest_prefix_match(tenant, &[&sys0, &sys1, &probe_unseen, &user_a]);
    assert_eq!(split_match.matched_blocks, 2);
    assert_eq!(split_match.uncached_tail_start, 2);
    assert_eq!(split_match.matched_keys, vec![keys_a[0], keys_a[1]]);

    // Full match on branch A.
    let full_a = tree.longest_prefix_match(tenant, &[&sys0, &sys1, &tool, &user_a]);
    assert_eq!(full_a.matched_blocks, 4);
    assert_eq!(full_a.uncached_tail_start, 4);
    assert_eq!(full_a.matched_keys, keys_a);

    // Empty probe returns empty match.
    let empty_match = tree.longest_prefix_match(tenant, &[]);
    assert_eq!(empty_match.matched_blocks, 0);
    assert_eq!(empty_match.uncached_tail_start, 0);
    assert!(empty_match.matched_keys.is_empty());

    // Node structural check: sys1 has 2 active children (tool and user_b).
    let sys1_node = tree.node(tenant, keys_a[1].prefix_hash).unwrap();
    assert_eq!(sys1_node.depth, 1);
    assert_eq!(sys1_node.pin_count, 2);
    assert_eq!(sys1_node.child_refs, 2);
    assert_eq!(
        sys1_node.parent,
        Some(RadixNodeId::new(tenant, keys_a[0].prefix_hash))
    );
}

#[test]
fn multi_tenant_isolation_in_radix_tree() {
    let mut tree = RadixPrefixTree::new();
    let b0 = [10u32, 20, 30];
    let b1 = [40u32, 50, 60];

    let k_t1 = tree.insert_prefix_chain(101, &[&b0, &b1]);
    let k_t2 = tree.insert_prefix_chain(202, &[&b0, &b1]);

    assert_ne!(k_t1[0].prefix_hash, k_t2[0].prefix_hash);
    assert_ne!(k_t1[1].prefix_hash, k_t2[1].prefix_hash);

    // Tenant 303 sees nothing.
    let m_t3 = tree.longest_prefix_match(303, &[&b0, &b1]);
    assert_eq!(m_t3.matched_blocks, 0);
    assert!(m_t3.matched_keys.is_empty());

    // Release and evict Tenant 101 completely.
    assert_eq!(tree.release_branch_leaf_to_root(101, k_t1[1].prefix_hash), 2);
    let evicted = tree.evict_unpinned_leaves(10);
    assert_eq!(evicted.len(), 2);
    assert!(evicted.iter().all(|n| n.tenant_id == 101));

    // Tenant 101 is gone, Tenant 202 remains completely untouched & pinned.
    assert_eq!(tree.longest_prefix_match(101, &[&b0, &b1]).matched_blocks, 0);
    let m_t2 = tree.longest_prefix_match(202, &[&b0, &b1]);
    assert_eq!(m_t2.matched_blocks, 2);
    assert_eq!(m_t2.matched_keys, k_t2);
    assert!(tree.evictable_leaves().is_empty());
}

#[test]
fn ancestor_non_eviction_and_leaf_to_root_release_restores_parent_evictability() {
    let mut tree = RadixPrefixTree::new();
    let tenant = 55u64;
    let b0 = [1u32, 1];
    let b1 = [2u32, 2];
    let b2 = [3u32, 3];
    let b2_alt = [4u32, 4];

    // Insert main chain [b0, b1, b2] and split branch [b0, b1, b2_alt].
    let main_keys = tree.insert_prefix_chain(tenant, &[&b0, &b1, &b2]);
    let alt_keys = tree.insert_prefix_chain(tenant, &[&b0, &b1, &b2_alt]);
    assert_eq!(tree.resident_len(), 4);

    // Manually unpinning ancestors directly must NOT make them evictable while children exist.
    assert!(tree.unpin_node(tenant, main_keys[0].prefix_hash));
    assert!(tree.unpin_node(tenant, main_keys[1].prefix_hash));
    assert_eq!(tree.node(tenant, main_keys[0].prefix_hash).unwrap().pin_count, 1);
    assert!(tree.evict_leaf(tenant, main_keys[0].prefix_hash).is_none());
    assert!(tree.evict_leaf(tenant, main_keys[1].prefix_hash).is_none());
    // Re-pin so release counts match.
    assert!(tree.pin_node(tenant, main_keys[0].prefix_hash));
    assert!(tree.pin_node(tenant, main_keys[1].prefix_hash));

    // Release main branch strictly leaf-to-root: b2 -> b1 -> b0.
    assert_eq!(
        tree.release_branch_leaf_to_root(tenant, main_keys[2].prefix_hash),
        3
    );
    // Only b2 is an evictable leaf; b1 still has pin_count=1 and child_refs=2.
    let leaves = tree.evictable_leaves();
    assert_eq!(leaves.len(), 1);
    assert_eq!(leaves[0].prefix_hash, main_keys[2].prefix_hash);

    // Evicting b2 detaches 1 child_ref from b1 (2 -> 1), leaving alt branch intact.
    let ev_b2 = tree.evict_leaf(tenant, main_keys[2].prefix_hash).unwrap();
    assert!(!ev_b2.resident);
    assert!(tree.evict_leaf(tenant, main_keys[2].prefix_hash).is_none());
    assert_eq!(
        tree.node(tenant, main_keys[1].prefix_hash).unwrap().child_refs,
        1
    );
    assert!(tree.evictable_leaves().is_empty());

    // Now release alt branch: b2_alt -> b1 -> b0.
    assert_eq!(
        tree.release_branch_leaf_to_root(tenant, alt_keys[2].prefix_hash),
        3
    );
    // b2_alt is the ONLY evictable leaf; b1 & b0 still cannot be evicted until b2_alt is evicted.
    let leaves = tree.evictable_leaves();
    assert_eq!(leaves.len(), 1);
    assert_eq!(leaves[0].prefix_hash, alt_keys[2].prefix_hash);
    assert!(tree.evict_leaf(tenant, main_keys[1].prefix_hash).is_none());
    assert!(tree.evict_leaf(tenant, main_keys[0].prefix_hash).is_none());

    // Evicting b2_alt restores b1's evictability (child_refs 1 -> 0, pin_count == 0).
    tree.evict_leaf(tenant, alt_keys[2].prefix_hash).unwrap();
    let leaves = tree.evictable_leaves();
    assert_eq!(leaves.len(), 1);
    assert_eq!(leaves[0].prefix_hash, main_keys[1].prefix_hash);
    assert!(tree.evict_leaf(tenant, main_keys[0].prefix_hash).is_none());

    // Evicting b1 restores b0's evictability.
    tree.evict_leaf(tenant, main_keys[1].prefix_hash).unwrap();
    let leaves = tree.evictable_leaves();
    assert_eq!(leaves.len(), 1);
    assert_eq!(leaves[0].prefix_hash, main_keys[0].prefix_hash);

    // Evicting b0 leaves zero resident nodes.
    tree.evict_leaf(tenant, main_keys[0].prefix_hash).unwrap();
    assert!(tree.is_empty());
    assert_eq!(tree.resident_len(), 0);
    assert_eq!(tree.purge_non_resident(), 4);
    assert_eq!(tree.total_len(), 0);

    // Re-inserting after eviction cleanly restores residency and child refcounts.
    let re_keys = tree.insert_prefix_chain(tenant, &[&b0, &b1]);
    assert_eq!(re_keys.len(), 2);
    assert_eq!(tree.resident_len(), 2);
    assert_eq!(tree.node(tenant, re_keys[0].prefix_hash).unwrap().child_refs, 1);
}

#[test]
fn radix_kv_cache_scan_resistance_and_lifecycle() {
    let cache = SmallRadixKvCache::new();
    let handle = cache.register_thread();

    let b0 = [11u32, 12, 13, 14];
    let b1 = [21u32, 22, 23, 24];
    let b2 = [31u32, 32, 33, 34];

    let keys_t1 = cache.insert_prefix_chain(1, &[&b0, &b1, &b2], &handle);
    let keys_t2 = cache.insert_prefix_chain(2, &[&b0, &b1], &handle);
    assert_eq!(keys_t1.len(), 3);
    assert_eq!(keys_t2.len(), 2);

    // Insert hot Decode pages alongside shared prefix.
    let mut decode_keys = Vec::new();
    for i in 0..32u32 {
        let ph = KvBlockKey::chain_hash(0, 1, &[10_000 + i]);
        let key = KvBlockKey::new(ph, 1, i);
        assert!(cache.insert_decode(
            key,
            KvPageMeta::new(500 + i, 1, (i as u64) * 4096, 8, KvPhase::Decode),
            &handle,
        ));
        decode_keys.push(key);
    }

    // Flood 32x capacity (512 global slots * 32 = 16,384) of ephemeral PrefillBurst pages.
    let flood_n = if cfg!(miri) { 128u32 } else { 16_384u32 };
    for i in 0..flood_n {
        let ph = KvBlockKey::chain_hash(0, 999, &[0xBEEF_0000 + i]);
        let key = KvBlockKey::new(ph, (i % 4) as u16, i);
        let _ = cache.insert_prefill_burst(
            key,
            KvPageMeta::new(10_000 + i, 999, (i as u64) * 4096, 16, KvPhase::PrefillBurst),
            &handle,
        );
    }

    // 100% of SharedPrefix and Decode blocks survive the PrefillBurst flood!
    assert_eq!(
        cache
            .longest_prefix_match(1, &[&b0, &b1, &b2], &handle)
            .matched_blocks,
        3
    );
    assert_eq!(
        cache
            .longest_prefix_match(2, &[&b0, &b1], &handle)
            .matched_blocks,
        2
    );
    for dk in &decode_keys {
        assert!(cache.get_for_tenant(1, dk, &handle).is_some());
    }

    // Cross-tenant lookup is blocked.
    assert!(cache.get_for_tenant(2, &keys_t1[0], &handle).is_none());

    // Release branch for tenant 1 and cascade-evict leaves.
    assert_eq!(cache.release_branch_leaf_to_root(1, keys_t1[2].prefix_hash), 3);
    let evicted = cache.evict_unpinned_leaves(10, &handle);
    assert_eq!(evicted.len(), 3);
    assert_eq!(
        cache
            .longest_prefix_match(1, &[&b0, &b1, &b2], &handle)
            .matched_blocks,
        0
    );
    // Tenant 2 remains pinned and untouched.
    assert_eq!(
        cache
            .longest_prefix_match(2, &[&b0, &b1], &handle)
            .matched_blocks,
        2
    );

    let _ = cache.reclaim();
}

#[test]
fn concurrent_8_thread_radix_kv_cache_stress() {
    let cache = Arc::new(SmallRadixKvCache::new());
    let threads = if cfg!(miri) { 2 } else { 8 };
    let ops = if cfg!(miri) { 30usize } else { 400usize };
    let barrier = Arc::new(Barrier::new(threads));

    // Pre-seed shared system prefixes for 4 tenants.
    let sys_a = [1001u32, 1002, 1003, 1004];
    let sys_b = [2001u32, 2002, 2003, 2004];
    {
        let h = cache.register_thread();
        for tenant in 1..=4u64 {
            let keys = cache.insert_prefix_chain(tenant, &[&sys_a, &sys_b], &h);
            assert_eq!(keys.len(), 2);
            // Release initial setup pins so shared root stays resident while remaining testable
            // alongside worker pins.
            assert_eq!(cache.release_branch_leaf_to_root(tenant, keys[1].prefix_hash), 2);
        }
    }

    thread::scope(|s| {
        for tid in 0..threads {
            let c = Arc::clone(&cache);
            let bar = Arc::clone(&barrier);
            s.spawn(move || {
                let h = c.register_thread();
                let mut rng = 0x9E37_79B9_7F4A_7C15u64
                    ^ ((tid as u64 + 1).wrapping_mul(0xBF58_476D_1CE4_E5B9));
                bar.wait();

                for op in 0..ops {
                    rng ^= rng >> 12;
                    rng ^= rng << 25;
                    rng ^= rng >> 27;
                    let r = rng.wrapping_mul(0x2545_F491_4F6C_DD1D);
                    let tenant = (r % 4) + 1;
                    let turn_blk = [
                        3000 + (tid as u32),
                        4000 + ((op % 16) as u32),
                    ];
                    let leaf_blk = [5000 + (op as u32), tid as u32];

                    // Insert + pin branch, verify LPM returns full chain while pinned,
                    // verify isolation from another tenant, then release leaf-to-root.
                    let inserted = c.insert_prefix_chain(
                        tenant,
                        &[&sys_a, &sys_b, &turn_blk, &leaf_blk],
                        &h,
                    );
                    if let Some(leaf_key) = inserted.last() {
                        let matched = c.longest_prefix_match(
                            tenant,
                            &[&sys_a, &sys_b, &turn_blk, &leaf_blk],
                            &h,
                        );
                        assert_eq!(matched.matched_blocks, inserted.len());
                        assert_eq!(matched.matched_keys, inserted);

                        // Cross-tenant check: tenant + 100 never matches this chain.
                        let isolated = c.longest_prefix_match(
                            tenant + 100,
                            &[&sys_a, &sys_b, &turn_blk],
                            &h,
                        );
                        assert_eq!(isolated.matched_blocks, 0);

                        // Atomic match_and_pin followed by immediate release.
                        let pinned = c.match_and_pin_prefix(
                            tenant,
                            &[&sys_a, &sys_b, &turn_blk, &leaf_blk],
                            &h,
                        );
                        if let Some(p_leaf) = pinned.matched_keys.last() {
                            let rel_pinned =
                                c.release_branch_leaf_to_root(tenant, p_leaf.prefix_hash);
                            assert_eq!(rel_pinned, pinned.matched_blocks);
                        }

                        let rel = c.release_branch_leaf_to_root(tenant, leaf_key.prefix_hash);
                        assert_eq!(rel, inserted.len());
                    }

                    // Mix in concurrent PrefillBurst scan pressure and bounded leaf eviction.
                    match op % 4 {
                        0 => {
                            let burst_ph = KvBlockKey::chain_hash(
                                0,
                                888,
                                &[tid as u32, op as u32],
                            );
                            let burst_key = KvBlockKey::new(burst_ph, 0, op as u32);
                            let _ = c.insert_prefill_burst(
                                burst_key,
                                KvPageMeta::new(
                                    op as u32,
                                    888,
                                    (op as u64) * 4096,
                                    16,
                                    KvPhase::PrefillBurst,
                                ),
                                &h,
                            );
                        }
                        1 => {
                            let _ = c.evict_unpinned_leaves(2, &h);
                        }
                        2 => {
                            let leaves = c.evictable_leaves();
                            for leaf in leaves {
                                assert!(can_evict_node(leaf.pin_count, leaf.child_refs));
                            }
                        }
                        _ => {
                            let _ = c.reclaim_step(32);
                        }
                    }
                }
            });
        }
    });

    // After all worker threads finish, all pins are released and remaining leaves can be drained.
    assert_eq!(cache.active_pins(), 0);
    let h = cache.register_thread();
    loop {
        let evicted = cache.evict_unpinned_leaves(128, &h);
        if evicted.is_empty() {
            break;
        }
    }
    assert_eq!(cache.resident_len(), 0);
    assert!(cache.evictable_leaves().is_empty());
    let _ = cache.reclaim();
}

#[test]
fn longest_prefix_match_into_reuses_buffer_across_shards() {
    let cache = SmallRadixKvCache::new();
    let handle = cache.register_thread();
    let b0 = [1u32, 2, 3];
    let b1 = [4u32, 5, 6];
    let b2 = [7u32, 8, 9];

    let mut scratch = Vec::with_capacity(8);
    let empty_cap = scratch.capacity();
    assert_eq!(
        cache.longest_prefix_match_into(42, &[&b0, &b1], &handle, &mut scratch),
        0
    );
    assert!(scratch.is_empty());

    let inserted = cache.insert_prefix_chain(42, &[&b0, &b1, &b2], &handle);
    assert_eq!(inserted.len(), 3);
    let matched = cache.longest_prefix_match_into(42, &[&b0, &b1, &b2], &handle, &mut scratch);
    assert_eq!(matched, 3);
    assert_eq!(scratch, inserted);
    assert_eq!(scratch.capacity(), empty_cap);

    assert_eq!(cache.release_branch_leaf_to_root(42, inserted[2].prefix_hash), 3);
    assert_eq!(cache.evict_unpinned_leaves(10, &handle).len(), 3);
    let _ = cache.reclaim();
}
