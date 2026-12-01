#![forbid(unsafe_code)]

use dualcache_ff::timer_wheel::{
    FixedTimerWheel, TimerToken, is_deadline_eligible, is_token_generation_live,
};

#[cfg(feature = "alloc")]
use dualcache_ff::timer_wheel::{TimerWheel, TtlDualCache};

#[cfg(feature = "std")]
use std::sync::{
    Arc, Barrier,
    atomic::{AtomicU64, Ordering},
};
#[cfg(feature = "std")]
use std::thread;

#[test]
fn pure_timing_predicates_match_invariants() {
    assert!(is_deadline_eligible(10, 10));
    assert!(is_deadline_eligible(9, 10));
    assert!(!is_deadline_eligible(11, 10));

    assert!(is_token_generation_live(3, 3, true));
    assert!(!is_token_generation_live(3, 4, true));
    assert!(!is_token_generation_live(3, 3, false));
}

#[test]
fn fixed_wheel_zero_early_firing_and_idle_none() {
    let mut wheel: FixedTimerWheel<u64, 64> = FixedTimerWheel::new();
    assert!(wheel.is_empty());
    assert_eq!(wheel.len(), 0);
    assert_eq!(wheel.next_deadline_tick(), None);

    // Advancing an empty wheel never fires anything and stays idle (None).
    assert_eq!(wheel.advance_to(50, |_, _| panic!("must not fire")), 0);
    assert_eq!(wheel.current_tick(), 50);
    assert_eq!(wheel.next_deadline_tick(), None);

    // Schedule timers at ttl=1 (deadline 51), ttl=10 (deadline 60), ttl=200 (deadline 250).
    let t1 = wheel.schedule(1, 1001).unwrap();
    let t2 = wheel.schedule(10, 1010).unwrap();
    let t3 = wheel.schedule(200, 1200).unwrap();
    assert_eq!(wheel.len(), 3);
    assert_eq!(wheel.next_deadline_tick(), Some(51));

    // Tick 50: deadline 51 > 50 -> zero early firing.
    let mut fired = Vec::new();
    assert_eq!(wheel.advance_to(50, |tok, v| fired.push((tok, v))), 0);
    assert!(fired.is_empty());
    assert_eq!(wheel.next_deadline_tick(), Some(51));

    // Tick 51: only deadline 51 fires.
    assert_eq!(wheel.advance_to(51, |tok, v| fired.push((tok, v))), 1);
    assert_eq!(fired, vec![(t1, 1001)]);
    assert_eq!(wheel.next_deadline_tick(), Some(60));
    fired.clear();

    // Tick 59: deadline 60 > 59 -> zero early firing.
    assert_eq!(wheel.advance_to(59, |tok, v| fired.push((tok, v))), 0);
    assert!(fired.is_empty());

    // Tick 60: deadline 60 fires; deadline 250 remains in L1.
    assert_eq!(wheel.advance_to(60, |tok, v| fired.push((tok, v))), 1);
    assert_eq!(fired, vec![(t2, 1010)]);
    assert_eq!(wheel.next_deadline_tick(), Some(250));
    fired.clear();

    // Tick 249: zero early firing.
    assert_eq!(wheel.advance_to(249, |tok, v| fired.push((tok, v))), 0);
    assert!(fired.is_empty());

    // Tick 250: fires t3 and returns to idle None.
    assert_eq!(wheel.advance_to(250, |tok, v| fired.push((tok, v))), 1);
    assert_eq!(fired, vec![(t3, 1200)]);
    assert!(wheel.is_empty());
    assert_eq!(wheel.next_deadline_tick(), None);
}

#[test]
fn fixed_wheel_zero_ttl_and_boundary_4096_horizon() {
    let mut wheel: FixedTimerWheel<u64, 32, 64, 64> = FixedTimerWheel::new();
    assert_eq!(wheel.horizon_ticks(), 4096);

    // ttl = 0 is immediately eligible at current_tick.
    let t0 = wheel.schedule(0, 7).unwrap();
    assert_eq!(wheel.next_deadline_tick(), Some(0));
    let mut fired = Vec::new();
    assert_eq!(wheel.advance_to(0, |tok, v| fired.push((tok, v))), 1);
    assert_eq!(fired, vec![(t0, 7)]);
    assert_eq!(wheel.next_deadline_tick(), None);

    // Advance to phase 63 (right before L0 wraparound) and test exact 4096 horizon vs 4097 overflow.
    assert_eq!(wheel.advance_to(63, |_, _| {}), 0);
    assert!(wheel.schedule(4097, 999).is_none());
    let edge = wheel.schedule(4096, 4096).unwrap();
    assert_eq!(wheel.next_deadline_tick(), Some(63 + 4096));

    let mut edge_fired = Vec::new();
    assert_eq!(wheel.advance_to(63 + 4095, |_, _| {}), 0);
    assert_eq!(
        wheel.advance_to(63 + 4096, |tok, v| edge_fired.push((tok, v))),
        1
    );
    assert_eq!(edge_fired, vec![(edge, 4096)]);
    assert_eq!(wheel.next_deadline_tick(), None);
}

#[test]
fn fixed_wheel_l1_to_l0_cascade_across_wraparound() {
    // Small 8x8 = 64 tick wheel to stress multiple full L0 and L1 wraparounds.
    let mut wheel: FixedTimerWheel<u64, 128, 8, 8> = FixedTimerWheel::new();

    // Advance past a full L1 revolution first (tick 70 -> epoch 8, slot 6).
    assert_eq!(wheel.advance_to(70, |_, _| {}), 0);

    let mut expected = Vec::new();
    // Schedule timers across multiple L0 epochs and L1 wraparound (offsets 0..=64).
    for offset in [0u64, 1, 2, 7, 8, 15, 16, 31, 32, 55, 63, 64] {
        let tok = wheel.schedule(offset, 70 + offset).unwrap();
        expected.push((70 + offset, tok));
    }
    assert_eq!(wheel.len(), expected.len());

    // Step tick-by-tick across wraparound and assert exact deadline firing.
    let mut fired = Vec::new();
    for t in 70u64..=140 {
        wheel.advance_to(t, |tok, val| {
            assert_eq!(val, t, "timer must fire on exact deadline tick {t}");
            fired.push((val, tok));
        });
    }
    assert_eq!(fired, expected);
    assert!(wheel.is_empty());
    assert_eq!(wheel.next_deadline_tick(), None);

    // Schedule across a second wraparound after reaching tick 140.
    let tok_late = wheel.schedule(64, 999).unwrap();
    assert_eq!(wheel.next_deadline_tick(), Some(204));
    assert_eq!(wheel.advance_to(203, |_, _| {}), 0);
    let mut late = Vec::new();
    assert_eq!(wheel.advance_to(204, |tok, v| late.push((tok, v))), 1);
    assert_eq!(late, vec![(tok_late, 999)]);
    assert_eq!(wheel.next_deadline_tick(), None);
}

#[test]
fn fixed_wheel_stale_and_double_cancel_safety() {
    // Capacity 2 so slots are guaranteed to be recycled immediately.
    let mut wheel: FixedTimerWheel<u64, 2, 8, 8> = FixedTimerWheel::new();

    let t1 = wheel.schedule(10, 100).unwrap();
    let t2 = wheel.schedule(20, 200).unwrap();
    assert!(wheel.schedule(5, 300).is_none()); // Capacity full.

    // Double cancel on t1: first true, second false.
    assert!(wheel.cancel(t1));
    assert!(!wheel.cancel(t1));
    assert!(!wheel.is_active(t1));
    assert_eq!(wheel.len(), 1);
    assert_eq!(wheel.next_deadline_tick(), Some(20));

    // Reuse freed slot; generation must advance so old token t1 remains inert.
    let t3 = wheel.schedule(15, 300).unwrap();
    assert_eq!(t3.slot, t1.slot);
    assert_ne!(t3.generation, t1.generation);
    assert!(!wheel.cancel(t1));
    assert!(wheel.is_active(t3));
    assert_eq!(wheel.next_deadline_tick(), Some(15));

    // Out-of-bounds token slot is safely ignored.
    assert!(!wheel.cancel(TimerToken::new(999, 1)));

    // Fire t3 at tick 15; cancelling expired t3 must return false.
    let mut fired = Vec::new();
    assert_eq!(wheel.advance_to(15, |tok, v| fired.push((tok, v))), 1);
    assert_eq!(fired, vec![(t3, 300)]);
    assert!(!wheel.cancel(t3));
    assert_eq!(wheel.next_deadline_tick(), Some(20));

    // Clear bumps t2's generation so cancelling t2 afterwards is also inert.
    wheel.clear();
    assert!(wheel.is_empty());
    assert_eq!(wheel.next_deadline_tick(), None);
    assert!(!wheel.cancel(t2));
}

#[test]
fn fixed_wheel_next_deadline_after_cancelling_l1_minimum() {
    let mut wheel: FixedTimerWheel<u64, 16, 64, 64> = FixedTimerWheel::new();
    // Both land in L1[1] (ticks 64..=127).
    let t_min = wheel.schedule(70, 70).unwrap();
    let t_mid = wheel.schedule(90, 90).unwrap();
    let _t_max = wheel.schedule(120, 120).unwrap();

    assert_eq!(wheel.next_deadline_tick(), Some(70));
    assert!(wheel.cancel(t_min));
    assert_eq!(wheel.next_deadline_tick(), Some(90));
    assert!(wheel.cancel(t_mid));
    assert_eq!(wheel.next_deadline_tick(), Some(120));
}

#[test]
fn fixed_wheel_backwards_clock_and_non_copy_payload() {
    let mut wheel: FixedTimerWheel<String, 8, 8, 8> = FixedTimerWheel::new();
    let t1 = wheel.schedule(5, String::from("alpha")).unwrap();
    let t2 = wheel.schedule(12, String::from("beta")).unwrap();
    assert_eq!(wheel.advance_to(5, |_, s| assert_eq!(s, "alpha")), 1);
    assert_eq!(wheel.current_tick(), 5);

    // Backwards advance_to must be a safe no-op.
    assert_eq!(wheel.advance_to(2, |_, _| panic!("must not go backwards")), 0);
    assert_eq!(wheel.current_tick(), 5);
    assert!(wheel.is_active(t2));
    assert!(!wheel.is_active(t1));

    assert!(wheel.cancel(t2));
    assert_eq!(wheel.next_deadline_tick(), None);
}

#[cfg(feature = "alloc")]
#[test]
fn alloc_wheel_past_deadline_and_clear() {
    let mut wheel: TimerWheel<u64> = TimerWheel::new();
    assert_eq!(wheel.advance_to(100, |_, _| {}), 0);

    let t_past = wheel.schedule_at(50, 50);
    let t_future = wheel.schedule_at(500, 500);
    assert_eq!(wheel.next_deadline_tick(), Some(50));

    let mut fired = Vec::new();
    assert_eq!(wheel.advance_to(100, |tok, v| fired.push((tok, v))), 1);
    assert_eq!(fired, vec![(t_past, 50)]);
    assert_eq!(wheel.next_deadline_tick(), Some(500));

    wheel.clear();
    assert!(wheel.is_empty());
    assert_eq!(wheel.next_deadline_tick(), None);
    assert!(!wheel.cancel(t_future));
}

#[cfg(feature = "alloc")]
#[test]
fn alloc_wheel_overflow_deadlines_and_cascade() {
    let mut wheel: TimerWheel<u64> = TimerWheel::new();
    assert!(wheel.is_empty());
    assert_eq!(wheel.next_deadline_tick(), None);

    let t_near = wheel.schedule(100, 100);
    let t_over1 = wheel.schedule(4097, 4097);
    let t_over_cancel = wheel.schedule(9_500, 9_500);
    let t_over2 = wheel.schedule(50_000, 50_000);
    let t_huge = wheel.schedule(1_000_000, 1_000_000);
    assert_eq!(wheel.len(), 5);
    assert_eq!(wheel.next_deadline_tick(), Some(100));

    // Cancel an overflow timer and verify double-cancel safety.
    assert!(wheel.cancel(t_over_cancel));
    assert!(!wheel.cancel(t_over_cancel));
    assert!(!wheel.is_active(t_over_cancel));
    assert_eq!(wheel.len(), 4);

    // Advance past t_near and ensure overflow deadlines do not fire early.
    let mut fired = Vec::new();
    assert_eq!(wheel.advance_to(4096, |tok, v| fired.push((tok, v))), 1);
    assert_eq!(fired, vec![(t_near, 100)]);
    assert_eq!(wheel.next_deadline_tick(), Some(4097));

    // At tick 4096, 4097 has cascaded into L0/L1 and fires cleanly at 4097.
    fired.clear();
    assert_eq!(wheel.advance_to(4097, |tok, v| fired.push((tok, v))), 1);
    assert_eq!(fired, vec![(t_over1, 4097)]);
    assert_eq!(wheel.next_deadline_tick(), Some(50_000));

    // Schedule an even earlier overflow item at tick 4097 vs later L1 item, verify next_deadline_tick min.
    let t_over_early = wheel.schedule(4097, 4097 + 4097); // deadline = 8194 (overflow)
    assert_eq!(wheel.advance_to(4107, |_, _| {}), 0);
    let t_l1_later = wheel.schedule(4096, 4107 + 4096); // deadline = 8203 (L1)
    assert_eq!(wheel.next_deadline_tick(), Some(8194));

    // Advance across all remaining deadlines in monotonic deadline order.
    fired.clear();
    assert_eq!(wheel.advance_to(1_000_000, |tok, v| fired.push((tok, v))), 4);
    assert_eq!(
        fired,
        vec![
            (t_over_early, 8194),
            (t_l1_later, 8203),
            (t_over2, 50_000),
            (t_huge, 1_000_000),
        ]
    );
    assert!(wheel.is_empty());
    assert_eq!(wheel.next_deadline_tick(), None);
}

#[cfg(feature = "alloc")]
#[test]
fn ttl_dual_cache_lazy_expiry_and_sweep_eviction() {
    type SmallTtlCache = TtlDualCache<u64, String, 32, 4, 16, 512, 16>;
    let cache = SmallTtlCache::new();
    let h1 = cache.register_thread();
    let h2 = cache.register_thread();

    assert_eq!(cache.next_deadline_tick(), None);
    assert!(cache.insert_at(1, "v1".to_string(), 10, 0, &h1)); // expires at 10
    assert!(cache.insert_at(2, "v2".to_string(), 50, 0, &h1)); // expires at 50
    assert!(cache.insert_at(3, "v3".to_string(), 5000, 0, &h1)); // overflow expires at 5000

    assert_eq!(cache.next_deadline_tick(), Some(10));
    assert_eq!(cache.active_timers(), 3);

    // Warm h2's TLS L1 cache at tick 5 (1st read marks visited, 2nd promotes to TLS, 3rd hits TLS).
    assert_eq!(cache.get(&1, &h2, 5).as_deref(), Some("v1"));
    assert_eq!(cache.get(&1, &h2, 7).as_deref(), Some("v1"));
    assert_eq!(cache.get(&1, &h2, 9).as_deref(), Some("v1"));
    assert!(h2.tls_hits() >= 1);

    // Lazy read expiry: at tick 10, even BEFORE sweep_expired runs, get() must return None!
    assert_eq!(cache.get(&1, &h2, 10), None);
    assert_eq!(cache.get_snapshot(&1, &h2, 10), None);
    assert_eq!(cache.get_consistent(&1, &h2, 10), None);
    assert_eq!(cache.get(&2, &h2, 10).as_deref(), Some("v2"));
    assert_eq!(cache.get(&3, &h2, 10).as_deref(), Some("v3"));

    // Overwrite key 2 at tick 10 with longer TTL (deadline 200) -> old deadline 50 must NOT evict key 2!
    assert!(cache.insert_at(2, "v2_refreshed".to_string(), 190, 10, &h1));
    assert_eq!(cache.sweep_expired(50, &h1), 1); // only key 1 evicted
    assert_eq!(cache.get(&1, &h2, 50), None);
    assert_eq!(cache.get(&2, &h2, 50).as_deref(), Some("v2_refreshed"));
    assert_eq!(cache.next_deadline_tick(), Some(200));

    // Sweep remaining entries.
    assert_eq!(cache.sweep_expired(200, &h1), 1); // key 2 evicted
    assert_eq!(cache.get(&2, &h2, 200), None);
    assert_eq!(cache.get(&3, &h2, 200).as_deref(), Some("v3"));
    assert_eq!(cache.next_deadline_tick(), Some(5000));

    assert_eq!(cache.sweep_expired(5000, &h1), 1); // key 3 evicted
    assert_eq!(cache.get(&3, &h2, 5000), None);
    assert_eq!(cache.next_deadline_tick(), None);
    assert_eq!(cache.active_timers(), 0);

    let _ = cache.reclaim();
}

#[cfg(feature = "std")]
#[test]
fn ttl_dual_cache_concurrent_lazy_and_active_expiry() {
    type ConcurrentTtlCache = TtlDualCache<u64, u64, 64, 4, 32, 1024, 16>;
    let cache = Arc::new(ConcurrentTtlCache::new());
    let now_tick = Arc::new(AtomicU64::new(0));

    let readers = if cfg!(miri) { 2 } else { 3 };
    let writers = if cfg!(miri) { 1 } else { 2 };
    let total_threads = readers + writers + 1; // +1 sweeper
    let steps = if cfg!(miri) { 40u64 } else { 600u64 };

    let barrier = Arc::new(Barrier::new(total_threads));

    thread::scope(|s| {
        // Sweeper thread advancing global logical clock and running active batch eviction.
        {
            let c = Arc::clone(&cache);
            let clk = Arc::clone(&now_tick);
            let b = Arc::clone(&barrier);
            s.spawn(move || {
                let h = c.register_thread();
                b.wait();
                for t in 1..=steps {
                    clk.store(t, Ordering::Release);
                    let _ = c.sweep_expired(t, &h);
                    if t % 16 == 0 {
                        let _ = c.reclaim();
                    }
                    thread::yield_now();
                }
            });
        }

        // Writer threads inserting keys with short & overflow TTLs encoding deadline in value!
        for wid in 0..writers {
            let c = Arc::clone(&cache);
            let clk = Arc::clone(&now_tick);
            let b = Arc::clone(&barrier);
            s.spawn(move || {
                let h = c.register_thread();
                b.wait();
                for i in 0..steps {
                    let t = clk.load(Ordering::Acquire);
                    let key = ((wid as u64) * 32) + (i % 32);
                    let ttl = if i % 11 == 0 { 4200 } else { (i % 15) + 1 };
                    let deadline = t.saturating_add(ttl);
                    // Store exact deadline in value so readers can verify zero expired reads!
                    let _ = c.insert_at(key, deadline, ttl, t, &h);
                    if i % 19 == 0 {
                        let _ = c.remove(&key, &h);
                    }
                }
            });
        }

        // Reader threads asserting lazy expiry invariant: never read a value whose deadline <= read_tick.
        for rid in 0..readers {
            let c = Arc::clone(&cache);
            let clk = Arc::clone(&now_tick);
            let b = Arc::clone(&barrier);
            s.spawn(move || {
                let h = c.register_thread();
                b.wait();
                for i in 0..steps * 2 {
                    let t = clk.load(Ordering::Acquire);
                    let key = ((rid as u64 % writers as u64) * 32) + (i % 32);
                    if let Some(val_deadline) = c.get(&key, &h, t) {
                        assert!(
                            val_deadline > t,
                            "lazy expiry violated: returned value with deadline {val_deadline} <= read tick {t}"
                        );
                    }
                }
            });
        }
    });

    // Final sweep way past max deadline (steps + 4200) must evict everything and return idle None.
    let h_final = cache.register_thread();
    let final_tick = steps + 5000;
    let _ = cache.sweep_expired(final_tick, &h_final);
    assert_eq!(cache.active_timers(), 0);
    assert_eq!(cache.next_deadline_tick(), None);
    for k in 0..(writers as u64 * 32) {
        assert_eq!(cache.get(&k, &h_final, final_tick), None);
    }
    let _ = cache.reclaim();
}

#[cfg(feature = "daemon")]
#[test]
fn ttl_dual_cache_remove_clear_and_daemon_idle_zero_wakeups() {
    let cache: TtlDualCache<u64, u64, 32, 4, 16, 512, 8> = TtlDualCache::new_with_daemon();
    assert_eq!(cache.next_deadline_tick(), None);
    assert_eq!(cache.daemon_wakeups(), 0);

    let h = cache.register_thread();
    assert!(cache.insert_at(10, 100, 30, 0, &h));
    assert!(cache.insert_at(20, 200, 60, 0, &h));
    assert_eq!(cache.active_timers(), 2);
    assert_eq!(cache.next_deadline_tick(), Some(30));

    assert!(cache.remove(&10, &h));
    assert_eq!(cache.get(&10, &h, 5), None);
    assert_eq!(cache.active_timers(), 1);
    assert_eq!(cache.next_deadline_tick(), Some(60));

    cache.clear();
    assert_eq!(cache.active_timers(), 0);
    assert_eq!(cache.next_deadline_tick(), None);
    assert_eq!(cache.get(&20, &h, 5), None);

    cache.stop_daemon();
}
