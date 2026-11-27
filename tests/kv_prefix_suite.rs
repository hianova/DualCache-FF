#![forbid(unsafe_code)]

use dualcache_ff::{
    DefaultExponentialPolicy, KvBlockKey, KvPageMeta, KvPhase, PrefixHasher, PrefixKvCache,
};
use std::sync::{Arc, Barrier};
use std::thread;

type SmallPrefixKvCache =
    PrefixKvCache<DefaultExponentialPolicy, 64, 128, 512, 64, 128, 512, 32, 1024, 2048, 16>;

#[test]
fn exact_prefix_tree_block_lookup() {
    let cache = SmallPrefixKvCache::new();
    let handle = cache.register_thread();

    let tenant_id = 42u64;
    let sys_b0 = [101u32, 102, 103, 104];
    let sys_b1 = [201u32, 202, 203, 204];
    let tool_b2 = [301u32, 302, 303, 304];
    let user_a_b3 = [401u32, 402, 403, 404];
    let user_b_b3 = [501u32, 502, 503, 504];

    // Insert shared 3-block system+tool prefix across layers 0..2, plus user A's 4th block.
    let mut hasher_a = PrefixHasher::new(tenant_id);
    for (idx, block) in [
        sys_b0.as_slice(),
        sys_b1.as_slice(),
        tool_b2.as_slice(),
        user_a_b3.as_slice(),
    ]
    .iter()
    .enumerate()
    {
        let parent_hash = hasher_a.current_hash();
        let (prefix_hash, block_idx) = hasher_a.push_block(block);
        assert_eq!(block_idx, idx as u32);
        let phase = if idx < 3 {
            KvPhase::SharedPrefix
        } else {
            KvPhase::Decode
        };
        for layer_id in 0u16..2 {
            let key = KvBlockKey::new(prefix_hash, layer_id, block_idx);
            let page_id = (idx as u32) * 10 + (layer_id as u32);
            let meta = KvPageMeta::new(
                page_id,
                tenant_id,
                (page_id as u64) * 4096,
                block.len() as u16,
                phase,
            )
            .with_parent_hash(parent_hash)
            .with_generation(7);
            cache.insert(key, meta, &handle);
        }
    }

    // Request B from the same tenant shares blocks 0..3 and diverges at block 3.
    let chain_layer0 = cache.match_prefix_chain(
        tenant_id,
        &[&sys_b0, &sys_b1, &tool_b2, &user_b_b3],
        0,
        &handle,
    );
    assert_eq!(chain_layer0.len(), 3);
    for (i, page) in chain_layer0.iter().enumerate() {
        assert_eq!(page.key.block_idx, i as u32);
        assert_eq!(page.key.layer_id, 0);
        assert_eq!(page.page_id(), (i as u32) * 10);
        assert_eq!(page.unified_offset(), (i as u64) * 10 * 4096);
        assert_eq!(page.generation(), 7);
        assert_eq!(page.token_count(), 4);
        assert_eq!(page.phase(), KvPhase::SharedPrefix);
        assert!(page.is_pinned());
    }

    // Full chain match for Request A hits all 4 blocks.
    let full_a = cache.match_prefix_chain(
        tenant_id,
        &[&sys_b0, &sys_b1, &tool_b2, &user_a_b3],
        1,
        &handle,
    );
    assert_eq!(full_a.len(), 4);
    assert_eq!(full_a[3].phase(), KvPhase::Decode);
    assert!(!full_a[3].is_pinned());

    let _ = cache.reclaim();
}

#[test]
fn multi_tenant_isolation() {
    let cache = SmallPrefixKvCache::new();
    let handle = cache.register_thread();

    let identical_sys_prompt = [10u32, 20, 30, 40, 50, 60, 70, 80];
    let identical_tools = [90u32, 91, 92, 93, 94, 95, 96, 97];

    let mut h1 = PrefixHasher::new(1001);
    let (p1_b0, _) = h1.push_block(&identical_sys_prompt);
    let (p1_b1, _) = h1.push_block(&identical_tools);

    let mut h2 = PrefixHasher::new(2002);
    let (p2_b0, _) = h2.push_block(&identical_sys_prompt);
    let (p2_b1, _) = h2.push_block(&identical_tools);

    assert_ne!(p1_b0, p2_b0);
    assert_ne!(p1_b1, p2_b1);

    let key_t1 = KvBlockKey::new(p1_b0, 0, 0);
    let key_t2 = KvBlockKey::new(p2_b0, 0, 0);

    cache.pin_prefix(
        key_t1,
        KvPageMeta::new(11, 1001, 0x1000, 8, KvPhase::SharedPrefix),
        &handle,
    );
    cache.pin_prefix(
        key_t2,
        KvPageMeta::new(22, 2002, 0x2000, 8, KvPhase::SharedPrefix),
        &handle,
    );

    // Each tenant sees only its own page, and forged cross-tenant key lookup is rejected.
    let got_t1 = cache.get_for_tenant(1001, &key_t1, &handle).unwrap();
    assert_eq!(got_t1.page_id(), 11);
    assert_eq!(got_t1.tenant_id(), 1001);

    let got_t2 = cache.get_for_tenant(2002, &key_t2, &handle).unwrap();
    assert_eq!(got_t2.page_id(), 22);
    assert_eq!(got_t2.tenant_id(), 2002);

    assert!(cache.get_for_tenant(2002, &key_t1, &handle).is_none());
    assert!(cache.get_for_tenant(1001, &key_t2, &handle).is_none());

    // Tenant 3 with identical prompt tokens sees zero cached blocks.
    let chain_t3 = cache.match_prefix_chain(
        3003,
        &[&identical_sys_prompt, &identical_tools],
        0,
        &handle,
    );
    assert!(chain_t3.is_empty());

    let _ = cache.reclaim();
}

#[test]
fn scan_resistance_under_cold_prefill_flood() {
    let cache = SmallPrefixKvCache::new();
    let handle = cache.register_thread();

    const NUM_PREFIX: usize = 128;
    const NUM_HOT_DECODE: usize = 64;
    const FLOOD_PAGES: usize = 16_384; // 32x STREAM_T2_CAP

    let mut prefix_keys = Vec::with_capacity(NUM_PREFIX);
    for i in 0..NUM_PREFIX {
        let mut h = PrefixHasher::new(77);
        let tok = [i as u32, (i as u32) ^ 0xA5A5];
        let (ph, _) = h.push_block(&tok);
        let key = KvBlockKey::new(ph, (i % 4) as u16, i as u32);
        cache.pin_prefix(
            key,
            KvPageMeta::new(i as u32, 77, (i as u64) * 4096, 16, KvPhase::SharedPrefix),
            &handle,
        );
        prefix_keys.push(key);
    }

    let mut decode_keys = Vec::with_capacity(NUM_HOT_DECODE);
    for i in 0..NUM_HOT_DECODE {
        let mut h = PrefixHasher::new(88);
        let tok = [10_000 + i as u32, 20_000 + i as u32];
        let (ph, _) = h.push_block(&tok);
        let key = KvBlockKey::new(ph, 0, i as u32);
        cache.insert(
            key,
            KvPageMeta::new(
                (1000 + i) as u32,
                88,
                (i as u64) * 4096,
                16,
                KvPhase::Decode,
            ),
            &handle,
        );
        decode_keys.push(key);
    }
    // Heat up hot decode pages so they promote and gain LFU weight before the prefill burst.
    for _ in 0..18 {
        for key in &decode_keys {
            assert!(cache.get(key, &handle).is_some());
        }
    }

    // Flood with 32x stream T2 capacity of cold one-shot prefill blocks.
    for i in 0..FLOOD_PAGES {
        let burst_hash = KvBlockKey::chain_hash(0, 999, &[0xDEAD_0000 + i as u32]);
        let key = KvBlockKey::new(burst_hash, (i % 8) as u16, (i % 1024) as u32);
        cache.insert(
            key,
            KvPageMeta::new(
                (50_000 + i) as u32,
                999,
                (i as u64) * 4096,
                16,
                KvPhase::PrefillBurst,
            ),
            &handle,
        );
    }

    // Probe shared prefixes from a fresh thread handle (zero TLS warm bias).
    let probe_handle = cache.register_thread();
    let mut prefix_hits = 0usize;
    for (i, key) in prefix_keys.iter().enumerate() {
        if let Some(page) = cache.get_for_tenant(77, key, &probe_handle) {
            assert_eq!(page.page_id(), i as u32);
            prefix_hits += 1;
        }
    }
    let prefix_hit_rate = prefix_hits as f64 / NUM_PREFIX as f64;
    assert!(
        prefix_hit_rate >= 0.90,
        "expected shared prefix hit rate >= 90%, got {:.2}% ({prefix_hits}/{NUM_PREFIX})",
        prefix_hit_rate * 100.0
    );

    // Existing handle's TLS + T0/T1 hot decode entries should also remain largely intact.
    let mut decode_hits = 0usize;
    for key in &decode_keys {
        if cache.get(key, &handle).is_some() {
            decode_hits += 1;
        }
    }
    assert!(
        decode_hits >= NUM_HOT_DECODE / 2,
        "expected hot decode survival >= 50%, got {decode_hits}/{NUM_HOT_DECODE}"
    );

    let _ = cache.reclaim();
    let stats = cache.stats();
    assert_eq!(stats.prefix_inserts, NUM_PREFIX as u64);
    assert_eq!(stats.decode_inserts, NUM_HOT_DECODE as u64);
    assert_eq!(stats.burst_inserts, FLOOD_PAGES as u64);
    assert!(stats.evictions > 0);
    assert!(stats.reclaimed > 0);
}

#[test]
fn concurrent_8_thread_read_write_consistency() {
    let cache = Arc::new(SmallPrefixKvCache::new());
    let threads = if cfg!(miri) { 2 } else { 8 };
    let ops = if cfg!(miri) { 40usize } else { 3_000usize };

    // Pre-populate 64 shared prefix keys across 4 tenants.
    let mut shared_keys = Vec::with_capacity(64);
    {
        let h = cache.register_thread();
        for i in 0..64u64 {
            let tenant = (i % 4) + 1;
            let ph = KvBlockKey::chain_hash(0, tenant, &[i as u32, (i as u32) + 77]);
            let key = KvBlockKey::new(ph, (i % 4) as u16, i as u32);
            cache.pin_prefix(
                key,
                KvPageMeta::new(i as u32, tenant, i * 4096, 16, KvPhase::SharedPrefix)
                    .with_generation(3),
                &h,
            );
            shared_keys.push((tenant, i as u32, key));
        }
    }
    let shared_keys = Arc::new(shared_keys);
    let barrier = Arc::new(Barrier::new(threads));

    thread::scope(|s| {
        for tid in 0..threads {
            let c = Arc::clone(&cache);
            let sk = Arc::clone(&shared_keys);
            let bar = Arc::clone(&barrier);
            s.spawn(move || {
                let mut rng = 0x517C_C1B7_2722_0A95u64
                    ^ (tid as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
                bar.wait();
                let mut h = c.register_thread();
                for op in 0..ops {
                    if op > 0 && op % 250 == 0 {
                        // Exercise safe TLS drop + re-registration under load.
                        drop(h);
                        h = c.register_thread();
                    }
                    rng ^= rng >> 12;
                    rng ^= rng << 25;
                    rng ^= rng >> 27;
                    let r = rng.wrapping_mul(0x2545_F491_4F6C_DD1D);

                    match op % 10 {
                        0..=5 => {
                            let idx = (r as usize) % sk.len();
                            let (tenant, expected_page, key) = sk[idx];
                            if let Some(page) = c.get_for_tenant(tenant, &key, &h) {
                                assert_eq!(page.page_id(), expected_page);
                                assert_eq!(page.unified_offset(), (expected_page as u64) * 4096);
                                assert_eq!(page.generation(), 3);
                                assert!(page.is_pinned());
                            }
                        }
                        6..=7 => {
                            let decode_id = (r % 128) as u32;
                            let tenant = 10 + (tid as u64);
                            let ph = KvBlockKey::chain_hash(0, tenant, &[decode_id]);
                            let key = KvBlockKey::new(ph, 0, decode_id);
                            c.insert(
                                key,
                                KvPageMeta::new(decode_id, tenant, decode_id as u64 * 4096, 16, KvPhase::Decode),
                                &h,
                            );
                            if let Some(got) = c.get(&key, &h) {
                                assert_eq!(got.tenant_id(), tenant);
                                assert_eq!(got.page_id(), decode_id);
                            }
                        }
                        _ => {
                            let burst_id = ((tid as u64) << 32) | (op as u64);
                            let ph = KvBlockKey::chain_hash(0, 999, &[burst_id as u32, (burst_id >> 32) as u32]);
                            let key = KvBlockKey::new(ph, 1, op as u32);
                            c.insert(
                                key,
                                KvPageMeta::new(op as u32, 999, burst_id * 4096, 16, KvPhase::PrefillBurst),
                                &h,
                            );
                        }
                    }
                }
            });
        }
    });

    // Verify remove invalidates both global and remote TLS caches immediately.
    {
        let h1 = cache.register_thread();
        let h2 = cache.register_thread();
        let (tenant, _, victim_key) = shared_keys[0];
        assert!(cache.get_for_tenant(tenant, &victim_key, &h2).is_some());
        assert!(cache.remove(&victim_key, &h1));
        assert!(cache.get(&victim_key, &h2).is_none());
    }

    let stats = cache.stats();
    assert!(stats.total_hits() > 0);
    let _ = cache.reclaim();
}

#[cfg(feature = "daemon")]
#[test]
fn clear_and_daemon_lifecycle_no_leaks() {
    let cache = Arc::new(SmallPrefixKvCache::new_with_daemon());
    let iters = if cfg!(miri) { 32u32 } else { 600u32 };
    {
        let h = cache.register_thread();
        for i in 0..iters {
            let ph = KvBlockKey::chain_hash(0, 1, &[i]);
            let key = KvBlockKey::new(ph, 0, i);
            let phase = if i % 4 == 0 {
                KvPhase::SharedPrefix
            } else {
                KvPhase::PrefillBurst
            };
            cache.insert(key, KvPageMeta::new(i, 1, i as u64 * 4096, 16, phase), &h);
        }
        let check_key = KvBlockKey::new(KvBlockKey::chain_hash(0, 1, &[0]), 0, 0);
        assert!(cache.get(&check_key, &h).is_some());
    }
    cache.clear();
    {
        let h = cache.register_thread();
        let check_key = KvBlockKey::new(KvBlockKey::chain_hash(0, 1, &[0]), 0, 0);
        assert!(cache.get(&check_key, &h).is_none());
    }
    cache.stop_daemon();
    cache.start_daemon();
    let _ = cache.reclaim();
    drop(cache);
}
