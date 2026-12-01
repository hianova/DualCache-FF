#![forbid(unsafe_code)]

use dualcache_ff::{
    BitPackedU64Page, ColdTierStore, DualCacheFF, EntryControl, KvInt4PageData, LosslessFloatPage,
    QuantizedKvPage, RadixKvCache, TimerWheel, TtlDualCache,
};
use std::collections::HashMap;
use std::hint::black_box;
use std::sync::{Arc, Barrier, RwLock};
use std::thread;
use std::time::{Duration, Instant};

const CAP_ZIPF: usize = 32_768;
const CAP_CHURN: usize = 65_536;
const CAP_SCAN: usize = 16_384;

type ZipfDualCache = DualCacheFF<u64, u64, 8_192, 4, 512, 65_536, 64>;
type ChurnDualCache = DualCacheFF<u64, u64, 16_384, 4, 256, 131_072, 64>;
type ScanDualCache = DualCacheFF<u64, u64, 4_096, 4, 256, 32_768, 64>;
type BenchRadixCache = RadixKvCache<2_048, 8, 256, 32_768, 64>;
type BenchTtlCache = TtlDualCache<u64, u64, 8_192, 4, 512, 65_536, 64>;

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

struct BenchMetrics {
    mops: f64,
    hit_rate_pct: f64,
    p50_ns: u64,
    p99_ns: u64,
    p999_ns: u64,
}

fn summarize(
    elapsed: Duration,
    total_ops: usize,
    reads: u64,
    hits: u64,
    samples: &mut [u64],
) -> BenchMetrics {
    samples.sort_unstable();
    let mops = (total_ops as f64) / elapsed.as_secs_f64() / 1e6;
    let hit_rate_pct = if reads == 0 {
        0.0
    } else {
        (hits as f64) * 100.0 / (reads as f64)
    };
    BenchMetrics {
        mops,
        hit_rate_pct,
        p50_ns: percentile_ns(samples, 0.50),
        p99_ns: percentile_ns(samples, 0.99),
        p999_ns: percentile_ns(samples, 0.999),
    }
}

fn print_metrics(label: &str, m: &BenchMetrics) {
    println!(
        "{label:<32} | {:7.2} Mops/s | hit={:6.2}% | P50={:4} ns | P99={:6} ns | P99.9={:7} ns",
        m.mops, m.hit_rate_pct, m.p50_ns, m.p99_ns, m.p999_ns
    );
}

fn run_zipf_dualcache(threads: usize, ops_per_thread: usize, with_daemon: bool) -> BenchMetrics {
    const KEYSPACE: u64 = 65_536;
    let cache = Arc::new(if with_daemon {
        ZipfDualCache::new_with_daemon()
    } else {
        ZipfDualCache::new()
    });
    {
        let tls = cache.register_thread();
        for k in 0..(CAP_ZIPF as u64) {
            cache.insert(k, k.wrapping_mul(31), &tls);
        }
    }

    let sampler = Arc::new(ZipfSampler::new(KEYSPACE));
    let barrier = Arc::new(Barrier::new(threads));
    let mut all_samples = Vec::with_capacity(threads * (ops_per_thread / 64 + 1));
    let mut total_reads = 0u64;
    let mut total_hits = 0u64;

    let start = Instant::now();
    thread::scope(|s| {
        let mut handles = Vec::with_capacity(threads);
        for tid in 0..threads {
            let c = Arc::clone(&cache);
            let smp = Arc::clone(&sampler);
            let bar = Arc::clone(&barrier);
            handles.push(s.spawn(move || {
                let tls = c.register_thread();
                let mut rng = 0x517C_C1B7_2722_0A95u64
                    ^ ((tid as u64) + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
                let mut lats = Vec::with_capacity(ops_per_thread / 64 + 1);
                let mut reads = 0u64;
                let mut hits = 0u64;
                bar.wait();
                for op in 0..ops_per_thread {
                    let key = smp.next_key(&mut rng);
                    let t0 = if (op & 63) == 0 {
                        Some(Instant::now())
                    } else {
                        None
                    };
                    if op % 20 == 0 {
                        c.insert(key, key.wrapping_add(op as u64), &tls);
                    } else {
                        reads += 1;
                        if black_box(c.get(&key, &tls)).is_some() {
                            hits += 1;
                        }
                    }
                    if let Some(ts) = t0 {
                        lats.push(ts.elapsed().as_nanos() as u64);
                    }
                }
                (reads, hits, lats)
            }));
        }
        for jh in handles {
            let (r, h, l) = jh.join().unwrap();
            total_reads += r;
            total_hits += h;
            all_samples.extend(l);
        }
    });
    let elapsed = start.elapsed();
    summarize(
        elapsed,
        threads * ops_per_thread,
        total_reads,
        total_hits,
        &mut all_samples,
    )
}

fn run_zipf_moka(threads: usize, ops_per_thread: usize) -> BenchMetrics {
    const KEYSPACE: u64 = 65_536;
    let cache = Arc::new(moka::sync::Cache::<u64, u64>::new(CAP_ZIPF as u64));
    for k in 0..(CAP_ZIPF as u64) {
        cache.insert(k, k.wrapping_mul(31));
    }
    cache.run_pending_tasks();

    let sampler = Arc::new(ZipfSampler::new(KEYSPACE));
    let barrier = Arc::new(Barrier::new(threads));
    let mut all_samples = Vec::with_capacity(threads * (ops_per_thread / 64 + 1));
    let mut total_reads = 0u64;
    let mut total_hits = 0u64;

    let start = Instant::now();
    thread::scope(|s| {
        let mut handles = Vec::with_capacity(threads);
        for tid in 0..threads {
            let c = Arc::clone(&cache);
            let smp = Arc::clone(&sampler);
            let bar = Arc::clone(&barrier);
            handles.push(s.spawn(move || {
                let mut rng = 0x517C_C1B7_2722_0A95u64
                    ^ ((tid as u64) + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
                let mut lats = Vec::with_capacity(ops_per_thread / 64 + 1);
                let mut reads = 0u64;
                let mut hits = 0u64;
                bar.wait();
                for op in 0..ops_per_thread {
                    let key = smp.next_key(&mut rng);
                    let t0 = if (op & 63) == 0 {
                        Some(Instant::now())
                    } else {
                        None
                    };
                    if op % 20 == 0 {
                        c.insert(key, key.wrapping_add(op as u64));
                    } else {
                        reads += 1;
                        if black_box(c.get(&key)).is_some() {
                            hits += 1;
                        }
                    }
                    if let Some(ts) = t0 {
                        lats.push(ts.elapsed().as_nanos() as u64);
                    }
                }
                (reads, hits, lats)
            }));
        }
        for jh in handles {
            let (r, h, l) = jh.join().unwrap();
            total_reads += r;
            total_hits += h;
            all_samples.extend(l);
        }
    });
    let elapsed = start.elapsed();
    summarize(
        elapsed,
        threads * ops_per_thread,
        total_reads,
        total_hits,
        &mut all_samples,
    )
}

fn run_zipf_quick_cache(threads: usize, ops_per_thread: usize) -> BenchMetrics {
    const KEYSPACE: u64 = 65_536;
    let cache = Arc::new(quick_cache::sync::Cache::<u64, u64>::new(CAP_ZIPF));
    for k in 0..(CAP_ZIPF as u64) {
        cache.insert(k, k.wrapping_mul(31));
    }

    let sampler = Arc::new(ZipfSampler::new(KEYSPACE));
    let barrier = Arc::new(Barrier::new(threads));
    let mut all_samples = Vec::with_capacity(threads * (ops_per_thread / 64 + 1));
    let mut total_reads = 0u64;
    let mut total_hits = 0u64;

    let start = Instant::now();
    thread::scope(|s| {
        let mut handles = Vec::with_capacity(threads);
        for tid in 0..threads {
            let c = Arc::clone(&cache);
            let smp = Arc::clone(&sampler);
            let bar = Arc::clone(&barrier);
            handles.push(s.spawn(move || {
                let mut rng = 0x517C_C1B7_2722_0A95u64
                    ^ ((tid as u64) + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
                let mut lats = Vec::with_capacity(ops_per_thread / 64 + 1);
                let mut reads = 0u64;
                let mut hits = 0u64;
                bar.wait();
                for op in 0..ops_per_thread {
                    let key = smp.next_key(&mut rng);
                    let t0 = if (op & 63) == 0 {
                        Some(Instant::now())
                    } else {
                        None
                    };
                    if op % 20 == 0 {
                        c.insert(key, key.wrapping_add(op as u64));
                    } else {
                        reads += 1;
                        if black_box(c.get(&key)).is_some() {
                            hits += 1;
                        }
                    }
                    if let Some(ts) = t0 {
                        lats.push(ts.elapsed().as_nanos() as u64);
                    }
                }
                (reads, hits, lats)
            }));
        }
        for jh in handles {
            let (r, h, l) = jh.join().unwrap();
            total_reads += r;
            total_hits += h;
            all_samples.extend(l);
        }
    });
    let elapsed = start.elapsed();
    summarize(
        elapsed,
        threads * ops_per_thread,
        total_reads,
        total_hits,
        &mut all_samples,
    )
}

fn run_zipf_rwlock(threads: usize, ops_per_thread: usize) -> BenchMetrics {
    const KEYSPACE: u64 = 65_536;
    let mut initial = HashMap::with_capacity(KEYSPACE as usize);
    for k in 0..(CAP_ZIPF as u64) {
        initial.insert(k, k.wrapping_mul(31));
    }
    let map = Arc::new(RwLock::new(initial));
    let sampler = Arc::new(ZipfSampler::new(KEYSPACE));
    let barrier = Arc::new(Barrier::new(threads));
    let mut all_samples = Vec::with_capacity(threads * (ops_per_thread / 64 + 1));
    let mut total_reads = 0u64;
    let mut total_hits = 0u64;

    let start = Instant::now();
    thread::scope(|s| {
        let mut handles = Vec::with_capacity(threads);
        for tid in 0..threads {
            let m = Arc::clone(&map);
            let smp = Arc::clone(&sampler);
            let bar = Arc::clone(&barrier);
            handles.push(s.spawn(move || {
                let mut rng = 0x517C_C1B7_2722_0A95u64
                    ^ ((tid as u64) + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
                let mut lats = Vec::with_capacity(ops_per_thread / 64 + 1);
                let mut reads = 0u64;
                let mut hits = 0u64;
                bar.wait();
                for op in 0..ops_per_thread {
                    let key = smp.next_key(&mut rng);
                    let t0 = if (op & 63) == 0 {
                        Some(Instant::now())
                    } else {
                        None
                    };
                    if op % 20 == 0 {
                        m.write().unwrap().insert(key, key.wrapping_add(op as u64));
                    } else {
                        reads += 1;
                        if black_box(m.read().unwrap().get(&key).copied()).is_some() {
                            hits += 1;
                        }
                    }
                    if let Some(ts) = t0 {
                        lats.push(ts.elapsed().as_nanos() as u64);
                    }
                }
                (reads, hits, lats)
            }));
        }
        for jh in handles {
            let (r, h, l) = jh.join().unwrap();
            total_reads += r;
            total_hits += h;
            all_samples.extend(l);
        }
    });
    let elapsed = start.elapsed();
    summarize(
        elapsed,
        threads * ops_per_thread,
        total_reads,
        total_hits,
        &mut all_samples,
    )
}

fn bench_churn_50_50(threads: usize, ops_per_thread: usize) {
    const KEYSPACE: u64 = 200_000;
    println!("--- (b) Heavy Write Churn (50R / 50W, {threads}T, cap={CAP_CHURN}, keyspace={KEYSPACE}) ---");

    for (label, with_daemon) in [
        ("DualCacheFF (inline)", false),
        ("DualCacheFF (event-daemon)", true),
    ] {
        let cache = Arc::new(if with_daemon {
            ChurnDualCache::new_with_daemon()
        } else {
            ChurnDualCache::new()
        });
        let barrier = Arc::new(Barrier::new(threads));
        let mut all_samples = Vec::with_capacity(threads * (ops_per_thread / 64 + 1));
        let mut total_reads = 0u64;
        let mut total_hits = 0u64;
        let start = Instant::now();
        thread::scope(|s| {
            let mut handles = Vec::with_capacity(threads);
            for tid in 0..threads {
                let c = Arc::clone(&cache);
                let bar = Arc::clone(&barrier);
                handles.push(s.spawn(move || {
                    let tls = c.register_thread();
                    let mut rng = 0xDEADBEEF_CAFEBABEu64
                        ^ ((tid as u64) + 1).wrapping_mul(0x94D0_49BB_1331_11EB);
                    let mut lats = Vec::with_capacity(ops_per_thread / 64 + 1);
                    let mut reads = 0u64;
                    let mut hits = 0u64;
                    bar.wait();
                    for op in 0..ops_per_thread {
                        let key = xorshift64(&mut rng) % KEYSPACE;
                        let t0 = if (op & 63) == 0 {
                            Some(Instant::now())
                        } else {
                            None
                        };
                        if (op & 1) == 0 {
                            c.insert(key, key, &tls);
                        } else {
                            reads += 1;
                            if black_box(c.get(&key, &tls)).is_some() {
                                hits += 1;
                            }
                        }
                        if let Some(ts) = t0 {
                            lats.push(ts.elapsed().as_nanos() as u64);
                        }
                    }
                    (reads, hits, lats)
                }));
            }
            for jh in handles {
                let (r, h, l) = jh.join().unwrap();
                total_reads += r;
                total_hits += h;
                all_samples.extend(l);
            }
        });
        let elapsed = start.elapsed();
        let m = summarize(
            elapsed,
            threads * ops_per_thread,
            total_reads,
            total_hits,
            &mut all_samples,
        );
        print_metrics(label, &m);
    }

    // moka::sync::Cache
    {
        let cache = Arc::new(moka::sync::Cache::<u64, u64>::new(CAP_CHURN as u64));
        let barrier = Arc::new(Barrier::new(threads));
        let mut all_samples = Vec::with_capacity(threads * (ops_per_thread / 64 + 1));
        let mut total_reads = 0u64;
        let mut total_hits = 0u64;
        let start = Instant::now();
        thread::scope(|s| {
            let mut handles = Vec::with_capacity(threads);
            for tid in 0..threads {
                let c = Arc::clone(&cache);
                let bar = Arc::clone(&barrier);
                handles.push(s.spawn(move || {
                    let mut rng = 0xDEADBEEF_CAFEBABEu64
                        ^ ((tid as u64) + 1).wrapping_mul(0x94D0_49BB_1331_11EB);
                    let mut lats = Vec::with_capacity(ops_per_thread / 64 + 1);
                    let mut reads = 0u64;
                    let mut hits = 0u64;
                    bar.wait();
                    for op in 0..ops_per_thread {
                        let key = xorshift64(&mut rng) % KEYSPACE;
                        let t0 = if (op & 63) == 0 {
                            Some(Instant::now())
                        } else {
                            None
                        };
                        if (op & 1) == 0 {
                            c.insert(key, key);
                        } else {
                            reads += 1;
                            if black_box(c.get(&key)).is_some() {
                                hits += 1;
                            }
                        }
                        if let Some(ts) = t0 {
                            lats.push(ts.elapsed().as_nanos() as u64);
                        }
                    }
                    (reads, hits, lats)
                }));
            }
            for jh in handles {
                let (r, h, l) = jh.join().unwrap();
                total_reads += r;
                total_hits += h;
                all_samples.extend(l);
            }
        });
        let elapsed = start.elapsed();
        let m = summarize(
            elapsed,
            threads * ops_per_thread,
            total_reads,
            total_hits,
            &mut all_samples,
        );
        print_metrics("moka::sync::Cache", &m);
    }

    // quick_cache::sync::Cache
    {
        let cache = Arc::new(quick_cache::sync::Cache::<u64, u64>::new(CAP_CHURN));
        let barrier = Arc::new(Barrier::new(threads));
        let mut all_samples = Vec::with_capacity(threads * (ops_per_thread / 64 + 1));
        let mut total_reads = 0u64;
        let mut total_hits = 0u64;
        let start = Instant::now();
        thread::scope(|s| {
            let mut handles = Vec::with_capacity(threads);
            for tid in 0..threads {
                let c = Arc::clone(&cache);
                let bar = Arc::clone(&barrier);
                handles.push(s.spawn(move || {
                    let mut rng = 0xDEADBEEF_CAFEBABEu64
                        ^ ((tid as u64) + 1).wrapping_mul(0x94D0_49BB_1331_11EB);
                    let mut lats = Vec::with_capacity(ops_per_thread / 64 + 1);
                    let mut reads = 0u64;
                    let mut hits = 0u64;
                    bar.wait();
                    for op in 0..ops_per_thread {
                        let key = xorshift64(&mut rng) % KEYSPACE;
                        let t0 = if (op & 63) == 0 {
                            Some(Instant::now())
                        } else {
                            None
                        };
                        if (op & 1) == 0 {
                            c.insert(key, key);
                        } else {
                            reads += 1;
                            if black_box(c.get(&key)).is_some() {
                                hits += 1;
                            }
                        }
                        if let Some(ts) = t0 {
                            lats.push(ts.elapsed().as_nanos() as u64);
                        }
                    }
                    (reads, hits, lats)
                }));
            }
            for jh in handles {
                let (r, h, l) = jh.join().unwrap();
                total_reads += r;
                total_hits += h;
                all_samples.extend(l);
            }
        });
        let elapsed = start.elapsed();
        let m = summarize(
            elapsed,
            threads * ops_per_thread,
            total_reads,
            total_hits,
            &mut all_samples,
        );
        print_metrics("quick_cache::sync::Cache", &m);
    }

    // RwLock<HashMap>
    {
        let map = Arc::new(RwLock::new(HashMap::with_capacity(KEYSPACE as usize)));
        let barrier = Arc::new(Barrier::new(threads));
        let mut all_samples = Vec::with_capacity(threads * (ops_per_thread / 64 + 1));
        let mut total_reads = 0u64;
        let mut total_hits = 0u64;
        let start = Instant::now();
        thread::scope(|s| {
            let mut handles = Vec::with_capacity(threads);
            for tid in 0..threads {
                let m = Arc::clone(&map);
                let bar = Arc::clone(&barrier);
                handles.push(s.spawn(move || {
                    let mut rng = 0xDEADBEEF_CAFEBABEu64
                        ^ ((tid as u64) + 1).wrapping_mul(0x94D0_49BB_1331_11EB);
                    let mut lats = Vec::with_capacity(ops_per_thread / 64 + 1);
                    let mut reads = 0u64;
                    let mut hits = 0u64;
                    bar.wait();
                    for op in 0..ops_per_thread {
                        let key = xorshift64(&mut rng) % KEYSPACE;
                        let t0 = if (op & 63) == 0 {
                            Some(Instant::now())
                        } else {
                            None
                        };
                        if (op & 1) == 0 {
                            m.write().unwrap().insert(key, key);
                        } else {
                            reads += 1;
                            if black_box(m.read().unwrap().get(&key).copied()).is_some() {
                                hits += 1;
                            }
                        }
                        if let Some(ts) = t0 {
                            lats.push(ts.elapsed().as_nanos() as u64);
                        }
                    }
                    (reads, hits, lats)
                }));
            }
            for jh in handles {
                let (r, h, l) = jh.join().unwrap();
                total_reads += r;
                total_hits += h;
                all_samples.extend(l);
            }
        });
        let elapsed = start.elapsed();
        let m = summarize(
            elapsed,
            threads * ops_per_thread,
            total_reads,
            total_hits,
            &mut all_samples,
        );
        print_metrics("RwLock<HashMap>", &m);
    }
    println!();
}

fn bench_scan_resistance() {
    const HOT_KEYS: u64 = 4_096;
    const SCAN_KEYS: u64 = 131_072; // 8x cache capacity (16,384)
    println!(
        "--- (c) Scan Resistance / Burst Pollution (cap={CAP_SCAN}, hot={HOT_KEYS}, cold_scan={SCAN_KEYS} = 8x cap) ---"
    );

    // 1. DualCacheFF with structural Priority Guard (standard hot priority=1, cold burst ephemeral priority=0)
    {
        let cache = ScanDualCache::new();
        let tls = cache.register_thread();
        for k in 0..HOT_KEYS {
            cache.insert(k, k * 7, &tls);
        }
        // Touch hot working set
        for _ in 0..4 {
            for k in 0..HOT_KEYS {
                black_box(cache.get(&k, &tls));
            }
        }
        let pre_scan = (0..HOT_KEYS)
            .filter(|k| cache.get_consistent(k, &tls).is_some())
            .count();
        let t0 = Instant::now();
        for k in HOT_KEYS..(HOT_KEYS + SCAN_KEYS) {
            cache.insert_with_control(k, k, EntryControl::ephemeral(), &tls);
        }
        let scan_mops = (SCAN_KEYS as f64) / t0.elapsed().as_secs_f64() / 1e6;
        let survived = (0..HOT_KEYS)
            .filter(|k| cache.get_consistent(k, &tls).is_some())
            .count();
        println!(
            "DualCacheFF (Priority Guard)     | hot_survival={survived}/{pre_scan} ({:6.2}%) | scan={scan_mops:6.2} Mops/s",
            (survived as f64) * 100.0 / (pre_scan as f64)
        );
    }

    // 2. DualCacheFF default 1-bit CLOCK/SIEVE (all standard)
    {
        let cache = ScanDualCache::new();
        let tls = cache.register_thread();
        for k in 0..HOT_KEYS {
            cache.insert(k, k * 7, &tls);
        }
        for _ in 0..4 {
            for k in 0..HOT_KEYS {
                black_box(cache.get(&k, &tls));
            }
        }
        let pre_scan = (0..HOT_KEYS)
            .filter(|k| cache.get_consistent(k, &tls).is_some())
            .count();
        let t0 = Instant::now();
        for k in HOT_KEYS..(HOT_KEYS + SCAN_KEYS) {
            cache.insert(k, k, &tls);
        }
        let scan_mops = (SCAN_KEYS as f64) / t0.elapsed().as_secs_f64() / 1e6;
        let survived = (0..HOT_KEYS)
            .filter(|k| cache.get_consistent(k, &tls).is_some())
            .count();
        println!(
            "DualCacheFF (1-bit CLOCK)        | hot_survival={survived}/{pre_scan} ({:6.2}%) | scan={scan_mops:6.2} Mops/s",
            (survived as f64) * 100.0 / (pre_scan as f64)
        );
    }

    // 3. moka::sync::Cache (W-TinyLFU)
    {
        let cache = moka::sync::Cache::<u64, u64>::new(CAP_SCAN as u64);
        for k in 0..HOT_KEYS {
            cache.insert(k, k * 7);
        }
        cache.run_pending_tasks();
        for _ in 0..4 {
            for k in 0..HOT_KEYS {
                black_box(cache.get(&k));
            }
        }
        cache.run_pending_tasks();
        let t0 = Instant::now();
        for k in HOT_KEYS..(HOT_KEYS + SCAN_KEYS) {
            cache.insert(k, k);
        }
        cache.run_pending_tasks();
        let scan_mops = (SCAN_KEYS as f64) / t0.elapsed().as_secs_f64() / 1e6;
        let mut survived = 0usize;
        for k in 0..HOT_KEYS {
            if cache.get(&k).is_some() {
                survived += 1;
            }
        }
        println!(
            "moka::sync::Cache (W-TinyLFU)    | hot_survival={survived}/{HOT_KEYS} ({:6.2}%) | scan={scan_mops:6.2} Mops/s",
            (survived as f64) * 100.0 / (HOT_KEYS as f64)
        );
    }

    // 4. quick_cache::sync::Cache (S3-FIFO)
    {
        let cache = quick_cache::sync::Cache::<u64, u64>::new(CAP_SCAN);
        for k in 0..HOT_KEYS {
            cache.insert(k, k * 7);
        }
        for _ in 0..4 {
            for k in 0..HOT_KEYS {
                black_box(cache.get(&k));
            }
        }
        let t0 = Instant::now();
        for k in HOT_KEYS..(HOT_KEYS + SCAN_KEYS) {
            cache.insert(k, k);
        }
        let scan_mops = (SCAN_KEYS as f64) / t0.elapsed().as_secs_f64() / 1e6;
        let mut survived = 0usize;
        for k in 0..HOT_KEYS {
            if cache.get(&k).is_some() {
                survived += 1;
            }
        }
        println!(
            "quick_cache::sync::Cache (S3FIFO)| hot_survival={survived}/{HOT_KEYS} ({:6.2}%) | scan={scan_mops:6.2} Mops/s",
            (survived as f64) * 100.0 / (HOT_KEYS as f64)
        );
    }
    println!();
}

fn bench_v5_primitives() {
    println!("--- (d) DualCache-FF v5.0.0 Primitives Showcase ---");

    // 1. RadixKvCache multi-tenant LPM throughput + ancestor non-eviction invariant
    {
        let radix = Arc::new(BenchRadixCache::new());
        let tls = radix.register_thread();
        let tenants = 16u64;
        let branches_per_tenant = 8usize;
        let sys_blk0 = [1u32, 2, 3, 4];
        let sys_blk1 = [5u32, 6, 7, 8];
        let tool_blk = [9u32, 10, 11, 12];

        let mut leaf_keys = Vec::new();
        let mut ancestor_hashes = Vec::new();
        for t in 0..tenants {
            for b in 0..branches_per_tenant {
                let user_blk = [1000 + b as u32, 2000 + t as u32];
                let chain = [&sys_blk0[..], &sys_blk1[..], &tool_blk[..], &user_blk[..]];
                let keys = radix.insert_prefix_chain(t, &chain, &tls);
                assert_eq!(keys.len(), 4);
                ancestor_hashes.push((t, keys[0].prefix_hash, keys[1].prefix_hash, keys[2].prefix_hash));
                leaf_keys.push((t, keys[3].prefix_hash));
            }
        }

        // Release leaves (pin_count -> 0 on leaves) and run evict_unpinned_leaves;
        // ancestors with child_refs > 0 MUST NOT be evicted!
        for &(t, leaf_hash) in &leaf_keys {
            let _ = radix.release_branch_leaf_to_root(t, leaf_hash);
        }
        // Re-pin leaf 0 of tenant 0 so its ancestor chain remains protected while others can evict.
        let protected_user = [1000u32, 2000u32];
        let protected_chain = [&sys_blk0[..], &sys_blk1[..], &tool_blk[..], &protected_user[..]];
        let m_pin = radix.match_and_pin_prefix(0, &protected_chain, &tls);
        assert_eq!(m_pin.matched_blocks, 4);
        let evicted = radix.evict_unpinned_leaves(4, &tls);
        assert!(!evicted.is_empty());
        // Tenant 0 shared ancestors (depth 0..2) must remain resident & non-evictable due to child_refs > 0
        let (t0, h0, h1, h2) = ancestor_hashes[0];
        assert!(radix.node(t0, h0).is_some_and(|n| n.resident && !n.can_evict()));
        assert!(radix.node(t0, h1).is_some_and(|n| n.resident && !n.can_evict()));
        assert!(radix.node(t0, h2).is_some_and(|n| n.resident && !n.can_evict()));
        let _ = radix.release_branch_leaf_to_root(0, m_pin.matched_keys[3].prefix_hash);

        // Benchmark 4T concurrent multi-tenant LPM throughput on tenant 0..16
        let threads = 4usize;
        let ops_per_thread = 100_000usize;
        let barrier = Arc::new(Barrier::new(threads));
        let mut all_samples = Vec::with_capacity(threads * (ops_per_thread / 32 + 1));
        let start = Instant::now();
        thread::scope(|s| {
            let mut jhs = Vec::with_capacity(threads);
            for tid in 0..threads {
                let r = Arc::clone(&radix);
                let bar = Arc::clone(&barrier);
                jhs.push(s.spawn(move || {
                    let h = r.register_thread();
                    let mut rng = 0x1357_2468_ACE0_BDF1u64
                        ^ ((tid as u64) + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
                    let mut lats = Vec::with_capacity(ops_per_thread / 32 + 1);
                    bar.wait();
                    for op in 0..ops_per_thread {
                        let tenant = xorshift64(&mut rng) % tenants;
                        let user_blk = [1000u32, 2000 + tenant as u32];
                        let probe = [&sys_blk0[..], &sys_blk1[..], &tool_blk[..], &user_blk[..]];
                        let t0 = if (op & 31) == 0 {
                            Some(Instant::now())
                        } else {
                            None
                        };
                        let m = black_box(r.longest_prefix_match(tenant, &probe, &h));
                        assert!(m.matched_blocks >= 3);
                        if let Some(ts) = t0 {
                            lats.push(ts.elapsed().as_nanos() as u64);
                        }
                    }
                    lats
                }));
            }
            for jh in jhs {
                all_samples.extend(jh.join().unwrap());
            }
        });
        let elapsed = start.elapsed();
        all_samples.sort_unstable();
        let lpm_mops = ((threads * ops_per_thread) as f64) / elapsed.as_secs_f64() / 1e6;
        let p50 = percentile_ns(&all_samples, 0.50);
        let p99 = percentile_ns(&all_samples, 0.99);
        println!(
            "RadixKvCache (4T LPM, 4-blk chain)  | {lpm_mops:6.2} Mops/s | P50={p50:4} ns P99={p99:5} ns | ancestor_non_evict=VERIFIED"
        );
    }

    // 2. TtlDualCache hot-read + TimerWheel sweep latency
    {
        let ttl_cache = Arc::new(BenchTtlCache::new());
        {
            let tls = ttl_cache.register_thread();
            for k in 0..8_192u64 {
                ttl_cache.insert_at(k, k * 13, 1_000, 0, &tls);
            }
        }
        let threads = 4usize;
        let ops_per_thread = 1_000_000usize;
        let barrier = Arc::new(Barrier::new(threads));
        let mut all_samples = Vec::with_capacity(threads * (ops_per_thread / 64 + 1));
        let start = Instant::now();
        thread::scope(|s| {
            let mut jhs = Vec::with_capacity(threads);
            for tid in 0..threads {
                let c = Arc::clone(&ttl_cache);
                let bar = Arc::clone(&barrier);
                jhs.push(s.spawn(move || {
                    let tls = c.register_thread();
                    let mut rng = 0xCAFE_BABE_1234_5678u64
                        ^ ((tid as u64) + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
                    let mut lats = Vec::with_capacity(ops_per_thread / 64 + 1);
                    bar.wait();
                    for op in 0..ops_per_thread {
                        let key = xorshift64(&mut rng) % 8_192;
                        let t0 = if (op & 63) == 0 {
                            Some(Instant::now())
                        } else {
                            None
                        };
                        let v = black_box(c.get(&key, &tls, 100));
                        debug_assert!(v.is_some());
                        if let Some(ts) = t0 {
                            lats.push(ts.elapsed().as_nanos() as u64);
                        }
                    }
                    lats
                }));
            }
            for jh in jhs {
                all_samples.extend(jh.join().unwrap());
            }
        });
        let elapsed = start.elapsed();
        all_samples.sort_unstable();
        let read_mops = ((threads * ops_per_thread) as f64) / elapsed.as_secs_f64() / 1e6;
        let p50 = percentile_ns(&all_samples, 0.50);
        let p99 = percentile_ns(&all_samples, 0.99);

        let tls = ttl_cache.register_thread();
        let live_before_sweep = (0..8_192u64)
            .filter(|k| ttl_cache.get_consistent(k, &tls, 100).is_some())
            .count();
        let sweep_t0 = Instant::now();
        let swept = ttl_cache.sweep_expired(1_000, &tls);
        let sweep_us = sweep_t0.elapsed().as_secs_f64() * 1e6;
        assert_eq!(swept, live_before_sweep);
        assert_eq!(ttl_cache.active_timers(), 0);

        // Standalone TimerWheel 10,000 timers schedule + sweep
        const N_TIMERS: usize = 10_000;
        let mut wheel: TimerWheel<u64> = TimerWheel::new();
        let sched_t0 = Instant::now();
        for i in 0..N_TIMERS {
            wheel.schedule((i as u64 % 3_500) + 1, i as u64);
        }
        let sched_ns_per = (sched_t0.elapsed().as_nanos() as f64) / (N_TIMERS as f64);

        let wheel_sweep_t0 = Instant::now();
        let mut fired_count = 0usize;
        for tick in 1..=3_500u64 {
            fired_count += wheel.advance_to(tick, |_, _| {});
        }
        assert_eq!(fired_count, N_TIMERS);
        let wheel_sweep_ns_per = (wheel_sweep_t0.elapsed().as_nanos() as f64) / (N_TIMERS as f64);

        println!(
            "TtlDualCache (4T hot-read)         | {read_mops:6.2} Mops/s | P50={p50:4} ns P99={p99:5} ns | sweep({swept})={sweep_us:.1} us"
        );
        println!(
            "TimerWheel (10k timers O(1) wheel) | sched={sched_ns_per:5.1} ns/timer | fire_sweep={wheel_sweep_ns_per:5.1} ns/timer | idle_next={:?}",
            wheel.next_deadline_tick()
        );
    }

    // 3. ColdTierStore codecs (BitPackedU64Page, LosslessFloatPage, QuantizedKvPage INT4/INT8)
    {
        const N_ELEMS: usize = 4_096;
        const ITERS: usize = 1_000;

        // BitPackedU64Page: monotonic block offsets fitting in 16 bits
        let u64_data: Vec<u64> = (0..N_ELEMS)
            .map(|i| 1_000_000_000u64 + (i as u64) * 15)
            .collect();
        let bp_page = BitPackedU64Page::encode(&u64_data);
        assert_eq!(bp_page.decode_all(), u64_data);
        let bp_t0 = Instant::now();
        for _ in 0..ITERS {
            let p = BitPackedU64Page::encode(&u64_data);
            black_box(p.decode_all());
        }
        let bp_mbps = ((ITERS * N_ELEMS * 8) as f64) / bp_t0.elapsed().as_secs_f64() / 1e6;

        // LosslessFloatPage: smooth telemetry/KV norms (high XOR zero sharing)
        let f64_data: Vec<f64> = (0..N_ELEMS)
            .map(|i| 100.0 + ((i % 64) as f64) * 0.25)
            .collect();
        let fp_page = LosslessFloatPage::encode(&f64_data);
        assert_eq!(
            fp_page
                .decode_all()
                .iter()
                .map(|x| x.to_bits())
                .collect::<Vec<_>>(),
            f64_data.iter().map(|x| x.to_bits()).collect::<Vec<_>>()
        );
        let fp_t0 = Instant::now();
        for _ in 0..ITERS {
            let p = LosslessFloatPage::encode(&f64_data);
            black_box(p.decode_all());
        }
        let fp_mbps = ((ITERS * N_ELEMS * 8) as f64) / fp_t0.elapsed().as_secs_f64() / 1e6;

        // QuantizedKvPage INT4 & INT8
        let kv_data: Vec<f32> = (0..N_ELEMS)
            .map(|i| (((i as f32) * 0.0173).sin()) * 3.5)
            .collect();
        let q8_page = QuantizedKvPage::encode_int8(&kv_data);
        let q8_recon = q8_page.reconstruct_f32();
        let q8_max_err = kv_data
            .iter()
            .zip(q8_recon.iter())
            .map(|(a, b)| (a - b).abs())
            .fold(0.0_f32, f32::max);
        assert!(q8_max_err <= q8_page.max_abs_error_bound() + 1e-5);
        let q8_t0 = Instant::now();
        for _ in 0..ITERS {
            let p = QuantizedKvPage::encode_int8(&kv_data);
            black_box(p.reconstruct_f32());
        }
        let q8_mbps = ((ITERS * N_ELEMS * 4) as f64) / q8_t0.elapsed().as_secs_f64() / 1e6;

        let q4_page = QuantizedKvPage::encode_int4(&kv_data);
        let q4_recon = q4_page.reconstruct_f32();
        let q4_max_err = kv_data
            .iter()
            .zip(q4_recon.iter())
            .map(|(a, b)| (a - b).abs())
            .fold(0.0_f32, f32::max);
        assert!(q4_max_err <= q4_page.max_abs_error_bound() + 1e-5);
        let q4_t0 = Instant::now();
        for _ in 0..ITERS {
            let p = QuantizedKvPage::encode_int4(&kv_data);
            black_box(p.reconstruct_f32());
        }
        let q4_mbps = ((ITERS * N_ELEMS * 4) as f64) / q4_t0.elapsed().as_secs_f64() / 1e6;

        // ColdTierStore aggregate demote/promote showcase (INT4 KV-cache pages)
        let mut store: ColdTierStore<u64, KvInt4PageData> = ColdTierStore::new();
        let kv_cold = KvInt4PageData(kv_data.clone());
        for page_id in 0..64u64 {
            store.demote(page_id, &kv_cold);
        }
        for page_id in 0..32u64 {
            assert!(store.promote(&page_id).is_some());
        }
        let cstats = store.stats();

        println!(
            "ColdTier BitPackedU64Page (4096)   | ratio={:5.2}x ({} -> {} B) | roundtrip={bp_mbps:7.1} MB/s",
            bp_page.compression_ratio(),
            bp_page.raw_bytes(),
            bp_page.compressed_bytes()
        );
        println!(
            "ColdTier LosslessFloatPage (4096)  | ratio={:5.2}x ({} -> {} B) | roundtrip={fp_mbps:7.1} MB/s (bit-exact)",
            fp_page.compression_ratio(),
            fp_page.raw_bytes(),
            fp_page.compressed_bytes()
        );
        println!(
            "ColdTier QuantizedKvPage INT8      | ratio={:5.2}x ({} -> {} B) | roundtrip={q8_mbps:7.1} MB/s | max_err={q8_max_err:.4}",
            q8_page.compression_ratio(),
            q8_page.raw_bytes(),
            q8_page.compressed_bytes()
        );
        println!(
            "ColdTier QuantizedKvPage INT4      | ratio={:5.2}x ({} -> {} B) | roundtrip={q4_mbps:7.1} MB/s | max_err={q4_max_err:.4}",
            q4_page.compression_ratio(),
            q4_page.raw_bytes(),
            q4_page.compressed_bytes()
        );
        println!(
            "ColdTierStore (64 demote/32 promote)| resident={} pages | ratio={:5.2}x | savings={:5.1}%",
            cstats.pages,
            cstats.compression_ratio(),
            cstats.space_savings_ratio() * 100.0
        );
    }
}

fn main() {
    println!("=== DualCache-FF v5.0.0 Head-to-Head Competitor & Primitives Benchmark ===\n");

    let ops_per_thread = 1_500_000usize;
    for threads in [1usize, 4, 8] {
        println!(
            "--- (a) Concurrent Zipf Read-Heavy (95R / 5W, {threads}T, cap={CAP_ZIPF}, keyspace=65536) ---"
        );
        print_metrics(
            "DualCacheFF (inline)",
            &run_zipf_dualcache(threads, ops_per_thread, false),
        );
        print_metrics(
            "DualCacheFF (event-daemon)",
            &run_zipf_dualcache(threads, ops_per_thread, true),
        );
        print_metrics("moka::sync::Cache", &run_zipf_moka(threads, ops_per_thread));
        print_metrics(
            "quick_cache::sync::Cache",
            &run_zipf_quick_cache(threads, ops_per_thread),
        );
        print_metrics("RwLock<HashMap>", &run_zipf_rwlock(threads, ops_per_thread));
        println!();
    }

    bench_churn_50_50(4, 500_000);
    bench_scan_resistance();
    bench_v5_primitives();
}
