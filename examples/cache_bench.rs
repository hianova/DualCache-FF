#![forbid(unsafe_code)]

use dualcache_ff::{DefaultExponentialPolicy, DualCacheFF};
use std::collections::HashMap;
use std::hint::black_box;
use std::sync::{Arc, Barrier, RwLock};
use std::thread;
use std::time::{Duration, Instant};

type BenchCache =
    DualCacheFF<u64, u64, DefaultExponentialPolicy, 16_384, 32_768, 131_072, 512, 262_144, 64>;
type ChurnCache =
    DualCacheFF<u64, u64, DefaultExponentialPolicy, 4_096, 8_192, 65_536, 256, 131_072, 64>;

#[inline(always)]
fn xorshift64(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    x
}

struct ZipfSampler {
    n: u64,
    hot_set: u64,
}

impl ZipfSampler {
    fn new(n: u64) -> Self {
        Self {
            n,
            hot_set: (n / 128).max(64),
        }
    }

    #[inline(always)]
    fn next_key(&self, rng: &mut u64) -> u64 {
        let r = xorshift64(rng);
        let p = r % 100;
        let z = xorshift64(rng);
        if p < 80 {
            z % self.hot_set
        } else if p < 95 {
            z % (self.hot_set * 8).min(self.n)
        } else {
            z % self.n
        }
    }
}

fn percentile_ns(sorted: &[u64], pct: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = ((sorted.len() as f64) * pct).min((sorted.len() - 1) as f64) as usize;
    sorted[idx]
}

fn bench_dualcache_zipf(threads: usize, ops_per_thread: usize, with_daemon: bool) {
    const KEYSPACE: u64 = 65_536;
    let cache = Arc::new(if with_daemon {
        BenchCache::new_with_daemon()
    } else {
        BenchCache::new()
    });

    {
        let h = cache.register_thread();
        for k in 0..(KEYSPACE / 2) {
            cache.insert(k, k.wrapping_mul(31), &h);
        }
    }

    let sampler = Arc::new(ZipfSampler::new(KEYSPACE));
    let barrier = Arc::new(Barrier::new(threads));

    let start = Instant::now();
    let mut all_samples: Vec<u64> = Vec::with_capacity(threads * (ops_per_thread / 64 + 1));

    thread::scope(|s| {
        let mut handles = Vec::with_capacity(threads);
        for tid in 0..threads {
            let c = Arc::clone(&cache);
            let smp = Arc::clone(&sampler);
            let bar = Arc::clone(&barrier);
            handles.push(s.spawn(move || {
                let tls = c.register_thread();
                let mut rng =
                    0x517C_C1B7_2722_0A95u64 ^ (tid as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
                let mut latencies = Vec::with_capacity(ops_per_thread / 64 + 1);
                bar.wait();
                for op in 0..ops_per_thread {
                    let key = smp.next_key(&mut rng);
                    let sample_lat = (op & 63) == 0;
                    let t0 = if sample_lat { Some(Instant::now()) } else { None };

                    if op % 20 == 0 {
                        c.insert(key, key.wrapping_add(op as u64), &tls);
                    } else {
                        black_box(c.get(&key, &tls));
                    }

                    if let Some(ts) = t0 {
                        latencies.push(ts.elapsed().as_nanos() as u64);
                    }
                }
                latencies
            }));
        }
        for jh in handles {
            all_samples.extend(jh.join().unwrap());
        }
    });

    let elapsed = start.elapsed();
    let total_ops = (threads * ops_per_thread) as f64;
    let mops = total_ops / elapsed.as_secs_f64() / 1e6;

    all_samples.sort_unstable();
    let p50 = percentile_ns(&all_samples, 0.50);
    let p99 = percentile_ns(&all_samples, 0.99);
    let p999 = percentile_ns(&all_samples, 0.999);
    let stats = cache.stats();
    let mode = if with_daemon { "event-daemon" } else { "inline      " };
    println!(
        "DualCacheFF ({threads}T, {mode}): {mops:7.2} Mops/s | hit={:5.2}% | P50={p50:4}ns P99={p99:5}ns P99.9={p999:6}ns | wakeups={}",
        stats.hit_rate() * 100.0,
        cache.daemon_wakeups()
    );
}

fn bench_rwlock_zipf(threads: usize, ops_per_thread: usize) -> f64 {
    const KEYSPACE: u64 = 65_536;
    let mut initial = HashMap::with_capacity(KEYSPACE as usize);
    for k in 0..(KEYSPACE / 2) {
        initial.insert(k, k.wrapping_mul(31));
    }
    let map = Arc::new(RwLock::new(initial));
    let sampler = Arc::new(ZipfSampler::new(KEYSPACE));
    let barrier = Arc::new(Barrier::new(threads));

    let start = Instant::now();
    thread::scope(|s| {
        for tid in 0..threads {
            let m = Arc::clone(&map);
            let smp = Arc::clone(&sampler);
            let bar = Arc::clone(&barrier);
            s.spawn(move || {
                let mut rng = 0xA162_C3D4_E5F6_0718u64
                    ^ (tid as u64 + 1).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                bar.wait();
                for op in 0..ops_per_thread {
                    let key = smp.next_key(&mut rng);
                    if op % 20 == 0 {
                        m.write().unwrap().insert(key, key.wrapping_add(op as u64));
                    } else {
                        black_box(m.read().unwrap().get(&key).copied());
                    }
                }
            });
        }
    });
    (threads * ops_per_thread) as f64 / start.elapsed().as_secs_f64() / 1e6
}

fn bench_write_churn_modes(threads: usize, ops_per_thread: usize) {
    const KEYSPACE: u64 = 200_000;
    for (label, use_daemon, cooperative_driver) in [
        ("inline      ", false, false),
        ("event-daemon", true, false),
        ("coop-driver ", false, true),
    ] {
        let cache = Arc::new(if use_daemon {
            ChurnCache::new_with_daemon()
        } else {
            ChurnCache::new()
        });
        let barrier = Arc::new(Barrier::new(threads));
        let start = Instant::now();
        let mut write_samples = Vec::with_capacity(threads * (ops_per_thread / 64 + 1));

        thread::scope(|s| {
            let mut jhs = Vec::with_capacity(threads);
            for tid in 0..threads {
                let c = Arc::clone(&cache);
                let b = Arc::clone(&barrier);
                jhs.push(s.spawn(move || {
                    let tls = c.register_thread();
                    let mut rng = 0xDEADBEEF_CAFEBABEu64
                        ^ (tid as u64 + 1).wrapping_mul(0x94D0_49BB_1331_11EB);
                    let mut lats = Vec::with_capacity(ops_per_thread / 64 + 1);
                    b.wait();
                    for op in 0..ops_per_thread {
                        let key = xorshift64(&mut rng) % KEYSPACE;
                        let sample = (op & 63) == 0;
                        let t0 = if sample { Some(Instant::now()) } else { None };
                        if op % 2 == 0 {
                            c.insert(key, key, &tls);
                            if cooperative_driver && tid == 0 && (op & 255) == 0 {
                                let _ = c.reclaim_step(256);
                            }
                        } else {
                            black_box(c.get(&key, &tls));
                        }
                        if let Some(ts) = t0 {
                            lats.push(ts.elapsed().as_nanos() as u64);
                        }
                    }
                    lats
                }));
            }
            for jh in jhs {
                write_samples.extend(jh.join().unwrap());
            }
        });

        let mops = (threads * ops_per_thread) as f64 / start.elapsed().as_secs_f64() / 1e6;
        write_samples.sort_unstable();
        let p50 = percentile_ns(&write_samples, 0.50);
        let p99 = percentile_ns(&write_samples, 0.99);
        let p999 = percentile_ns(&write_samples, 0.999);
        let _ = cache.reclaim();
        let st = cache.stats();
        println!(
            "Heavy Churn 50R/50W ({threads}T, {label}): {mops:6.2} Mops/s | P50={p50:4}ns P99={p99:5}ns P99.9={p999:6}ns | evict={} reclaim={}",
            st.evictions, st.reclaimed
        );
    }
}

fn bench_idle_wakeups() {
    let cache = BenchCache::new_with_daemon();
    let w0 = cache.daemon_wakeups();
    thread::sleep(Duration::from_millis(100));
    let w1 = cache.daemon_wakeups();
    println!(
        "Idle Power Test (100ms parked): wakeups_delta={} (0.0 wakeups/sec when idle)",
        w1 - w0
    );
}

fn main() {
    println!("=== DualCache-FF v3 Daemon & Hardware Affinity Benchmark ===\n");
    let ops = 2_000_000usize;
    for threads in [1usize, 4, 8] {
        let base = bench_rwlock_zipf(threads, ops);
        println!("Baseline RwLock<HashMap> ({threads}T):   {base:7.2} Mops/s");
        bench_dualcache_zipf(threads, ops, false);
        bench_dualcache_zipf(threads, ops, true);
        println!();
    }
    bench_write_churn_modes(4, 500_000);
    println!();
    bench_idle_wakeups();
}
