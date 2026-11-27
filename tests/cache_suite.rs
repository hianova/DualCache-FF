#![forbid(unsafe_code)]

use dualcache_ff::{
    DefaultExponentialPolicy, DualCacheCore, DualCacheFF, RingClockLfuPolicy,
};
use no_std_tool::{LocalBatch, QsbrDomain};
use std::sync::{Arc, Barrier};
use std::thread;

type SmallCache<K, V> = DualCacheFF<K, V, DefaultExponentialPolicy, 32, 64, 128, 16, 512, 16>;

#[test]
fn core_no_std_put_get_promote_evict_reclaim() {
    let domain: QsbrDomain<4> = QsbrDomain::new();
    let core: DualCacheCore<u64, u64, DefaultExponentialPolicy, 16, 32, 64, 256> =
        DualCacheCore::new(RingClockLfuPolicy);
    let mut worker = domain.register().unwrap();
    let mut batch: LocalBatch<8> = LocalBatch::new();

    // Insert 5x T2 capacity to force repeated set-associative evictions and slab recycling.
    for k in 0u64..320 {
        let h = core.hash_key(&k);
        assert!(core.put(h, k, k * 10, &domain, &mut worker, Some(&mut batch)));
        if k % 16 == 0 {
            let _ = domain.advance_epoch();
            let _ = core.reclaim_step(&domain, 128);
        }
    }

    // Drain batch so all slots can be accounted for, then check reclamation + promotion.
    core.slab().drain_batch(&mut batch);
    assert!(core.core_stats().evictions > 0);
    assert!(core.core_stats().reclaimed > 0);

    // Promote a hot key from T2 -> T1 -> T0 (default thresholds: 4 -> T1, 16 -> T0).
    let hot = 319u64;
    let h = core.hash_key(&hot);
    assert!(core.put(h, hot, 9999, &domain, &mut worker, Some(&mut batch)));
    for _ in 0..25 {
        let res = core.get_global(h, &hot, &domain, &mut worker, Some(&mut batch));
        assert_eq!(res.map(|(v, _)| v), Some(9999));
    }
    assert!(core.core_stats().promotions >= 2);

    // Confirm it now resides in T0!
    {
        let guard = worker.pin();
        assert_eq!(core.get_t0(h, &hot, &guard), Some(&9999));
    }

    assert!(core.remove(h, &hot, &domain, &mut worker));
    let _ = core.reclaim_all(&domain);
}

#[test]
fn ff_tls_hit_and_remove_coherency() {
    let cache = Arc::new(SmallCache::<u64, String>::new());
    let h1 = cache.register_thread();
    let h2 = cache.register_thread();

    cache.insert(42, "alpha".to_string(), &h1);
    // Warm up h2's TLS L1 cache for key 42.
    assert_eq!(cache.get(&42, &h2).as_deref(), Some("alpha"));
    assert_eq!(cache.get(&42, &h2).as_deref(), Some("alpha"));
    assert!(h2.tls_hits() >= 1);

    // Remove from h1 -> bumps invalidate_epoch -> h2 must see None immediately!
    assert!(cache.remove(&42, &h1));
    assert_eq!(cache.get(&42, &h2), None);

    // Direct T0 warmup pin + clear coherency across threads.
    cache.warmup(7, "pinned".to_string(), &h1);
    assert_eq!(cache.get_consistent(&7, &h2).as_deref(), Some("pinned"));
    assert_eq!(cache.get(&7, &h2).as_deref(), Some("pinned"));

    cache.clear();
    assert_eq!(cache.get(&7, &h2), None);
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

    // Warm base keys.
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
                    // Periodically drop & re-register TlsHandle to stress LocalBatch drain & QSBR offline!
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

#[test]
fn blackjack_dynamic_thresholds() {
    let cache = SmallCache::<u64, u64>::new();
    let (t0, t1, t2, warmup) = cache.blackjack().load_params();
    assert_eq!((t0, t1, t2, warmup), (16, 4, 1, 256));
    cache.blackjack().adjust_t1(2);
    cache.blackjack().adjust_t0(6);
    assert_eq!(cache.blackjack().load_params(), (6, 2, 1, 256));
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
    // Cleanly stops and joins background daemon on stop/drop without hanging.
    cache.stop_daemon();
    cache.start_daemon();
    let _ = cache.reclaim();
    drop(cache);
}
