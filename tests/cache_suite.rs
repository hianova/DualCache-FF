#![forbid(unsafe_code)]

use dualcache_ff::{DualCacheCore, DualCacheFF, EntryControl};
use no_std_tool::{LocalBatch, QsbrDomain};
use std::sync::{Arc, Barrier};
use std::thread;

type SmallCache<K, V> = DualCacheFF<K, V, 32, 4, 16, 512, 16>;

#[test]
fn core_no_std_put_get_evict_reclaim_read_silent() {
    let domain: QsbrDomain<4> = QsbrDomain::new();
    let core: DualCacheCore<u64, u64, 16, 4, 256> = DualCacheCore::new();
    let mut worker = domain.register().unwrap();
    let mut batch: LocalBatch<8> = LocalBatch::new();

    // Insert 5x total set capacity (64 slots) to exercise deterministic 1-bit CLOCK/SIEVE eviction & recycling.
    for k in 0u64..320 {
        let h = core.hash_key(&k);
        assert!(core.put(h, k, k * 10, &domain, &mut worker, Some(&mut batch)));
        if k % 16 == 0 {
            let _ = domain.advance_epoch();
            let _ = core.reclaim_step(&domain, 128);
        }
    }

    core.slab().drain_batch(&mut batch);
    assert!(core.core_stats().evictions > 0);
    assert!(core.core_stats().reclaimed > 0);

    // Read-silent second-chance test: initial_visited=false -> first read sets visited=1; repeat read is silent.
    let key = 9001u64;
    let kh = core.hash_key(&key);
    let cold_ctrl = EntryControl::standard().with_initial_visited(false);
    assert!(core.put_with_control(kh, key, 90010, cold_ctrl, &domain, &mut worker, Some(&mut batch)));
    assert_eq!(core.get_global(kh, &key, &mut worker).map(|(v, _)| v), Some(90010));
    assert_eq!(core.get_global(kh, &key, &mut worker).map(|(v, _)| v), Some(90010));

    assert!(core.remove(kh, &key, &domain, &mut worker));
    let _ = core.reclaim_all(&domain);
}

#[test]
fn ff_exact_versioned_tls_and_cross_thread_insert_coherency() {
    let cache = Arc::new(SmallCache::<u64, String>::new());
    let h1 = cache.register_thread();
    let h2 = cache.register_thread();

    cache.insert(42, "alpha".to_string(), &h1);
    assert_eq!(cache.get(&42, &h2).as_deref(), Some("alpha"));
    assert_eq!(cache.get(&42, &h2).as_deref(), Some("alpha"));
    assert!(h2.tls_hits() >= 1);

    // Cross-thread overwrite must immediately invalidate h2's TLS slot via per-set version bump (zero stale reads).
    cache.insert(42, "beta".to_string(), &h1);
    assert_eq!(cache.get(&42, &h2).as_deref(), Some("beta"));

    // Cross-thread remove -> bumps invalidate_epoch & set version -> immediate None on h2.
    assert!(cache.remove(&42, &h1));
    assert_eq!(cache.get(&42, &h2), None);

    // Explicit snapshot read works across non-removed keys and invalidates in O(1) on remove/clear.
    assert!(cache.insert_pinned(7, "pinned".to_string(), 3, &h1));
    assert_eq!(cache.get_snapshot(&7, &h2).as_deref(), Some("pinned"));
    assert_eq!(cache.get_snapshot(&7, &h2).as_deref(), Some("pinned"));

    cache.clear();
    assert_eq!(cache.get(&7, &h2), None);
    assert_eq!(cache.get_snapshot(&7, &h2), None);
    let _ = cache.reclaim();
}

#[test]
fn hard_pin_invariant_and_priority_monotone_admission() {
    // 1 associative set of 4 ways so all insertions collide onto set 0.
    let cache: DualCacheFF<u64, u64, 1, 4, 16, 64, 8> = DualCacheFF::new();
    let h = cache.register_thread();

    // Fill all 4 ways with pinned keys.
    for k in 0u64..4 {
        assert!(cache.insert_pinned(k, k * 100, 2, &h));
    }

    // Inserting a 5th key MUST return false cleanly and never evict any pinned entry.
    assert!(!cache.insert_with_control(99, 999, EntryControl::standard(), &h));
    assert_eq!(cache.stats().pin_rejects, 1);
    for k in 0u64..4 {
        assert_eq!(cache.get_consistent(&k, &h), Some(k * 100));
    }

    // Unpin key 2; now key 99 cleanly evicts only unpinned key 2.
    assert!(cache.unpin(&2, &h));
    assert!(cache.insert_with_control(99, 999, EntryControl::standard(), &h));
    assert_eq!(cache.get_consistent(&2, &h), None);
    assert_eq!(cache.get_consistent(&99, &h), Some(999));

    // Strict priority ephemeral burst (priority=0) must not evict remaining priority>=1 entries.
    assert!(!cache.insert_with_control(500, 5000, EntryControl::ephemeral(), &h));
    assert_eq!(cache.get_consistent(&500, &h), None);
    assert_eq!(cache.get_consistent(&99, &h), Some(999));

    let _ = cache.reclaim();
}

#[test]
fn explicit_belady_min_lookahead_evicts_furthest() {
    let cache: DualCacheFF<u64, u64, 1, 4, 16, 64, 8> = DualCacheFF::new();
    let h = cache.register_thread();

    // Known future distances: key 10@5, key 20@100 (furthest), key 30@12, key 40@25.
    assert!(cache.insert_with_control(10, 10, EntryControl::with_lookahead(1, 5), &h));
    assert!(cache.insert_with_control(20, 20, EntryControl::with_lookahead(1, 100), &h));
    assert!(cache.insert_with_control(30, 30, EntryControl::with_lookahead(1, 12), &h));
    assert!(cache.insert_with_control(40, 40, EntryControl::with_lookahead(1, 25), &h));

    // Inserting key 50@3 must deterministically evict key 20 (furthest next-use distance = 100).
    assert!(cache.insert_with_control(50, 50, EntryControl::with_lookahead(1, 3), &h));
    assert_eq!(cache.get_consistent(&20, &h), None);
    assert_eq!(cache.get_consistent(&10, &h), Some(10));
    assert_eq!(cache.get_consistent(&30, &h), Some(30));
    assert_eq!(cache.get_consistent(&40, &h), Some(40));
    assert_eq!(cache.get_consistent(&50, &h), Some(50));

    // Dynamically update lookahead distance on key 40 to 500 -> becomes next victim.
    assert!(cache.set_lookahead(&40, 500, &h));
    assert!(cache.insert_with_control(60, 60, EntryControl::with_lookahead(1, 2), &h));
    assert_eq!(cache.get_consistent(&40, &h), None);
    assert_eq!(cache.get_consistent(&60, &h), Some(60));
    let _ = cache.reclaim();
}

#[test]
fn ff_fetch_update_concurrent() {
    let cache = Arc::new(SmallCache::<u64, u64>::new());
    let threads = if cfg!(miri) { 2 } else { 4 };
    let per_thread = if cfg!(miri) { 8u64 } else { 150u64 };

    {
        let setup = cache.register_thread();
        cache.insert(1, 0, &setup);
    }

    let barrier = Arc::new(Barrier::new(threads));
    thread::scope(|s| {
        for _ in 0..threads {
            let c = Arc::clone(&cache);
            let b = Arc::clone(&barrier);
            s.spawn(move || {
                let h = c.register_thread();
                b.wait();
                for _ in 0..per_thread {
                    let res = c.fetch_update(&1, &h, |v| v + 1);
                    assert!(res.is_some());
                }
            });
        }
    });

    let verify = cache.register_thread();
    assert_eq!(
        cache.get_consistent(&1, &verify),
        Some(threads as u64 * per_thread)
    );
    let _ = cache.reclaim();
}

#[test]
fn ff_concurrent_zipf_stress_and_dynamic_worker_drops() {
    let cache = Arc::new(SmallCache::<u64, u64>::new());
    let threads = if cfg!(miri) { 2 } else { 4 };
    let ops = if cfg!(miri) { 40usize } else { 2000usize };

    {
        let h = cache.register_thread();
        for k in 0..64u64 {
            cache.insert(k, k * 3, &h);
        }
    }

    thread::scope(|s| {
        for tid in 0..threads {
            let c = Arc::clone(&cache);
            s.spawn(move || {
                let mut state = 0x9E37_79B9_7F4A_7C15u64
                    ^ (tid as u64 + 1).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                for i in 0..ops {
                    let h = c.register_thread();
                    state ^= state >> 12;
                    state ^= state << 25;
                    state ^= state >> 27;
                    let key = (state.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 56) % 192;
                    if i % 5 == 0 {
                        c.insert(key, key ^ 0x55AA, &h);
                    } else if i % 17 == 0 {
                        let _ = c.remove(&key, &h);
                    } else {
                        let _ = c.get(&key, &h);
                    }
                    drop(h);
                }
            });
        }
    });

    let stats = cache.stats();
    assert!(stats.total_hits() + stats.misses >= (threads * ops / 2) as u64);
    let _ = cache.reclaim();
}

#[cfg(feature = "daemon")]
#[test]
fn ff_daemon_lifecycle_and_reclaim() {
    let cache = Arc::new(SmallCache::<u64, u64>::new_with_daemon());
    let iters = if cfg!(miri) { 40u64 } else { 400u64 };
    {
        let h = cache.register_thread();
        for k in 0..iters {
            cache.insert(k, k + 1, &h);
        }
    }
    cache.stop_daemon();
    cache.start_daemon();
    let _ = cache.reclaim();
    drop(cache);
}
