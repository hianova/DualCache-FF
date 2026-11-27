#![forbid(unsafe_code)]

use dualcache_ff::{
    DefaultExponentialPolicy, KvBlockKey, KvPageMeta, KvPhase, PrefixHasher, PrefixKvCache,
};
use std::collections::HashMap;
use std::hint::black_box;
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::Instant;

type BenchPrefixCache = PrefixKvCache<
    DefaultExponentialPolicy,
    4_096,
    8_192,
    32_768,
    16_384,
    32_768,
    131_072,
    512,
    65_536,
    262_144,
    64,
>;

type ScanPrefixCache = PrefixKvCache<
    DefaultExponentialPolicy,
    512,
    1_024,
    4_096,
    1_024,
    2_048,
    8_192,
    256,
    8_192,
    16_384,
    64,
>;

const EMPTY_IDX: usize = usize::MAX;

struct LruNode<K, V> {
    key: K,
    val: V,
    prev: usize,
    next: usize,
}

/// Safe index-based intrusive `HashMap + LRU` baseline (zero `unsafe`).
struct LruCache<K, V> {
    cap: usize,
    head: usize,
    tail: usize,
    map: HashMap<K, usize>,
    nodes: Vec<LruNode<K, V>>,
    free: Vec<usize>,
}

impl<K: Eq + std::hash::Hash + Clone, V: Clone> LruCache<K, V> {
    fn new(cap: usize) -> Self {
        assert!(cap > 0);
        Self {
            cap,
            head: EMPTY_IDX,
            tail: EMPTY_IDX,
            map: HashMap::with_capacity(cap),
            nodes: Vec::with_capacity(cap),
            free: Vec::new(),
        }
    }

    #[inline]
    fn detach(&mut self, idx: usize) {
        let prev = self.nodes[idx].prev;
        let next = self.nodes[idx].next;
        if prev != EMPTY_IDX {
            self.nodes[prev].next = next;
        } else {
            self.head = next;
        }
        if next != EMPTY_IDX {
            self.nodes[next].prev = prev;
        } else {
            self.tail = prev;
        }
        self.nodes[idx].prev = EMPTY_IDX;
        self.nodes[idx].next = EMPTY_IDX;
    }

    #[inline]
    fn push_front(&mut self, idx: usize) {
        self.nodes[idx].prev = EMPTY_IDX;
        self.nodes[idx].next = self.head;
        if self.head != EMPTY_IDX {
            self.nodes[self.head].prev = idx;
        } else {
            self.tail = idx;
        }
        self.head = idx;
    }

    #[inline]
    fn get(&mut self, key: &K) -> Option<V> {
        let &idx = self.map.get(key)?;
        self.detach(idx);
        self.push_front(idx);
        Some(self.nodes[idx].val.clone())
    }

    #[inline]
    fn put(&mut self, key: K, val: V) {
        if let Some(&idx) = self.map.get(&key) {
            self.nodes[idx].val = val;
            self.detach(idx);
            self.push_front(idx);
            return;
        }
        let idx = if self.map.len() >= self.cap {
            let victim = self.tail;
            self.detach(victim);
            self.map.remove(&self.nodes[victim].key);
            self.nodes[victim].key = key.clone();
            self.nodes[victim].val = val;
            victim
        } else if let Some(reused) = self.free.pop() {
            self.nodes[reused].key = key.clone();
            self.nodes[reused].val = val;
            reused
        } else {
            let new_idx = self.nodes.len();
            self.nodes.push(LruNode {
                key: key.clone(),
                val,
                prev: EMPTY_IDX,
                next: EMPTY_IDX,
            });
            new_idx
        };
        self.push_front(idx);
        self.map.insert(key, idx);
    }
}

#[inline(always)]
fn xorshift64(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    x
}

fn percentile_ns(sorted: &[u64], pct: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = ((sorted.len() as f64) * pct).min((sorted.len() - 1) as f64) as usize;
    sorted[idx]
}

struct AgentWorkload {
    prefix_keys: Vec<(KvBlockKey, KvPageMeta)>,
    decode_keys: Vec<(KvBlockKey, KvPageMeta)>,
}

fn build_agent_workload() -> AgentWorkload {
    const NUM_TENANTS: u64 = 16;
    const PREFIX_BLOCKS: u32 = 16;
    const LAYERS: u16 = 4;
    const DECODE_KEYSPACE: usize = 16_384;

    let mut prefix_keys = Vec::with_capacity((NUM_TENANTS as usize) * (PREFIX_BLOCKS as usize) * (LAYERS as usize));
    for tenant in 0..NUM_TENANTS {
        let mut hasher = PrefixHasher::new(tenant + 1);
        for blk in 0..PREFIX_BLOCKS {
            let (ph, idx) = hasher.push_block(&[100 + blk, 200 + (tenant as u32)]);
            for layer in 0..LAYERS {
                let key = KvBlockKey::new(ph, layer, idx);
                let page_id = (prefix_keys.len()) as u32;
                let meta = KvPageMeta::new(
                    page_id,
                    tenant + 1,
                    (page_id as u64) * 4096,
                    16,
                    KvPhase::SharedPrefix,
                );
                prefix_keys.push((key, meta));
            }
        }
    }

    let mut decode_keys = Vec::with_capacity(DECODE_KEYSPACE);
    for i in 0..DECODE_KEYSPACE {
        let tenant = (i as u64 % NUM_TENANTS) + 1;
        let ph = KvBlockKey::chain_hash(0, tenant, &[10_000 + i as u32, 20_000 + i as u32]);
        let key = KvBlockKey::new(ph, (i % 4) as u16, i as u32);
        let page_id = 100_000 + i as u32;
        let meta = KvPageMeta::new(
            page_id,
            tenant,
            (page_id as u64) * 4096,
            16,
            KvPhase::Decode,
        );
        decode_keys.push((key, meta));
    }

    AgentWorkload {
        prefix_keys,
        decode_keys,
    }
}

#[inline(always)]
fn sample_zipf_decode_idx(rng: &mut u64, len: usize) -> usize {
    let p = xorshift64(rng) % 100;
    let z = xorshift64(rng) as usize;
    if p < 80 {
        z % 256.min(len)
    } else if p < 95 {
        z % 2048.min(len)
    } else {
        z % len
    }
}

struct BenchMetrics {
    mops: f64,
    hit_rate: f64,
    p50: u64,
    p99: u64,
    p999: u64,
}

fn bench_prefix_kv_zipf(
    workload: &Arc<AgentWorkload>,
    threads: usize,
    ops_per_thread: usize,
) -> BenchMetrics {
    let cache = Arc::new(BenchPrefixCache::new());
    {
        let h = cache.register_thread();
        for (k, m) in &workload.prefix_keys {
            cache.insert(*k, *m, &h);
        }
        // Pre-warm the hot half of decode working set.
        for (k, m) in workload.decode_keys.iter().take(workload.decode_keys.len() / 2) {
            cache.insert(*k, *m, &h);
        }
    }

    let barrier = Arc::new(Barrier::new(threads));
    let mut all_samples = Vec::with_capacity(threads * (ops_per_thread / 64 + 1));
    let start = Instant::now();

    thread::scope(|s| {
        let mut jhs = Vec::with_capacity(threads);
        for tid in 0..threads {
            let c = Arc::clone(&cache);
            let wl = Arc::clone(workload);
            let bar = Arc::clone(&barrier);
            jhs.push(s.spawn(move || {
                let tls = c.register_thread();
                let mut rng = 0x517C_C1B7_2722_0A95u64
                    ^ (tid as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
                let mut lats = Vec::with_capacity(ops_per_thread / 64 + 1);
                let p_len = wl.prefix_keys.len();
                let d_len = wl.decode_keys.len();
                bar.wait();

                for op in 0..ops_per_thread {
                    let sample = (op & 63) == 0;
                    let t0 = if sample { Some(Instant::now()) } else { None };
                    let sel = op % 20;
                    if sel == 0 {
                        let idx = sample_zipf_decode_idx(&mut rng, d_len);
                        let (k, mut m) = wl.decode_keys[idx];
                        m.generation = m.generation.wrapping_add(1);
                        c.insert(k, m, &tls);
                    } else if sel <= 13 {
                        let idx = (xorshift64(&mut rng) as usize) % p_len;
                        let (k, _) = wl.prefix_keys[idx];
                        black_box(c.get(&k, &tls));
                    } else {
                        let idx = sample_zipf_decode_idx(&mut rng, d_len);
                        let (k, _) = wl.decode_keys[idx];
                        black_box(c.get(&k, &tls));
                    }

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
    let mops = (threads * ops_per_thread) as f64 / elapsed.as_secs_f64() / 1e6;
    all_samples.sort_unstable();
    let stats = cache.stats();

    BenchMetrics {
        mops,
        hit_rate: stats.hit_rate(),
        p50: percentile_ns(&all_samples, 0.50),
        p99: percentile_ns(&all_samples, 0.99),
        p999: percentile_ns(&all_samples, 0.999),
    }
}

fn bench_mutex_lru_zipf(
    workload: &Arc<AgentWorkload>,
    threads: usize,
    ops_per_thread: usize,
) -> BenchMetrics {
    const LRU_CAP: usize = 163_840;
    let lru = Arc::new(Mutex::new(LruCache::new(LRU_CAP)));
    {
        let mut g = lru.lock().unwrap();
        for (k, m) in &workload.prefix_keys {
            g.put(*k, *m);
        }
        for (k, m) in workload.decode_keys.iter().take(workload.decode_keys.len() / 2) {
            g.put(*k, *m);
        }
    }

    let barrier = Arc::new(Barrier::new(threads));
    let mut all_samples = Vec::with_capacity(threads * (ops_per_thread / 64 + 1));
    let mut total_hits = 0u64;
    let mut total_gets = 0u64;
    let start = Instant::now();

    thread::scope(|s| {
        let mut jhs = Vec::with_capacity(threads);
        for tid in 0..threads {
            let l = Arc::clone(&lru);
            let wl = Arc::clone(workload);
            let bar = Arc::clone(&barrier);
            jhs.push(s.spawn(move || {
                let mut rng = 0xA162_C3D4_E5F6_0718u64
                    ^ (tid as u64 + 1).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                let mut lats = Vec::with_capacity(ops_per_thread / 64 + 1);
                let mut hits = 0u64;
                let mut gets = 0u64;
                let p_len = wl.prefix_keys.len();
                let d_len = wl.decode_keys.len();
                bar.wait();

                for op in 0..ops_per_thread {
                    let sample = (op & 63) == 0;
                    let t0 = if sample { Some(Instant::now()) } else { None };
                    let sel = op % 20;
                    if sel == 0 {
                        let idx = sample_zipf_decode_idx(&mut rng, d_len);
                        let (k, mut m) = wl.decode_keys[idx];
                        m.generation = m.generation.wrapping_add(1);
                        l.lock().unwrap().put(k, m);
                    } else if sel <= 13 {
                        let idx = (xorshift64(&mut rng) as usize) % p_len;
                        let (k, _) = wl.prefix_keys[idx];
                        gets += 1;
                        if l.lock().unwrap().get(&k).is_some() {
                            hits += 1;
                        }
                    } else {
                        let idx = sample_zipf_decode_idx(&mut rng, d_len);
                        let (k, _) = wl.decode_keys[idx];
                        gets += 1;
                        if l.lock().unwrap().get(&k).is_some() {
                            hits += 1;
                        }
                    }

                    if let Some(ts) = t0 {
                        lats.push(ts.elapsed().as_nanos() as u64);
                    }
                }
                (lats, hits, gets)
            }));
        }
        for jh in jhs {
            let (lats, h, g) = jh.join().unwrap();
            all_samples.extend(lats);
            total_hits += h;
            total_gets += g;
        }
    });

    let elapsed = start.elapsed();
    let mops = (threads * ops_per_thread) as f64 / elapsed.as_secs_f64() / 1e6;
    all_samples.sort_unstable();

    BenchMetrics {
        mops,
        hit_rate: total_hits as f64 / total_gets.max(1) as f64,
        p50: percentile_ns(&all_samples, 0.50),
        p99: percentile_ns(&all_samples, 0.99),
        p999: percentile_ns(&all_samples, 0.999),
    }
}

fn bench_scan_resistance() {
    const NUM_PREFIX: usize = 1_024;
    const NUM_HOT_DECODE: usize = 1_024;
    const BURST_PAGES: usize = 65_536; // >5x total capacity (4096 + 8192 = 12288)
    const LRU_CAP: usize = 12_288;

    let mut prefix_keys = Vec::with_capacity(NUM_PREFIX);
    for i in 0..NUM_PREFIX {
        let ph = KvBlockKey::chain_hash(0, (i as u64 % 8) + 1, &[i as u32]);
        prefix_keys.push((
            KvBlockKey::new(ph, (i % 4) as u16, i as u32),
            KvPageMeta::new(i as u32, (i as u64 % 8) + 1, i as u64 * 4096, 16, KvPhase::SharedPrefix),
        ));
    }

    let mut decode_keys = Vec::with_capacity(NUM_HOT_DECODE);
    for i in 0..NUM_HOT_DECODE {
        let ph = KvBlockKey::chain_hash(0, 99, &[50_000 + i as u32]);
        decode_keys.push((
            KvBlockKey::new(ph, 0, i as u32),
            KvPageMeta::new(10_000 + i as u32, 99, i as u64 * 4096, 16, KvPhase::Decode),
        ));
    }

    // 1) PrefixKvCache scan resistance
    let kv_cache = ScanPrefixCache::new();
    let h = kv_cache.register_thread();
    for (k, m) in &prefix_keys {
        kv_cache.pin_prefix(*k, *m, &h);
    }
    for (k, m) in &decode_keys {
        kv_cache.insert(*k, *m, &h);
    }
    // Warm hot decode pages so they promote and gain LFU weight.
    for _ in 0..18 {
        for (k, _) in &decode_keys {
            black_box(kv_cache.get(k, &h));
        }
    }

    let t_burst_kv = Instant::now();
    for i in 0..BURST_PAGES {
        let ph = KvBlockKey::chain_hash(0, 777, &[1_000_000 + i as u32]);
        let key = KvBlockKey::new(ph, (i % 8) as u16, (i % 1024) as u32);
        let meta = KvPageMeta::new(100_000 + i as u32, 777, i as u64 * 4096, 16, KvPhase::PrefillBurst);
        kv_cache.insert(key, meta, &h);
    }
    let kv_burst_mops = BURST_PAGES as f64 / t_burst_kv.elapsed().as_secs_f64() / 1e6;

    // Probe from a fresh handle (cold TLS) so we prove global tier preservation.
    let probe_h = kv_cache.register_thread();
    let kv_prefix_hits = prefix_keys
        .iter()
        .filter(|(k, _)| kv_cache.get(k, &probe_h).is_some())
        .count();
    let kv_decode_hits = decode_keys
        .iter()
        .filter(|(k, _)| kv_cache.get(k, &h).is_some())
        .count();

    // 2) Mutex<LruCache> baseline
    let lru = Mutex::new(LruCache::new(LRU_CAP));
    {
        let mut g = lru.lock().unwrap();
        for (k, m) in &prefix_keys {
            g.put(*k, *m);
        }
        for (k, m) in &decode_keys {
            g.put(*k, *m);
        }
        for _ in 0..18 {
            for (k, _) in &decode_keys {
                black_box(g.get(k));
            }
        }
    }

    let t_burst_lru = Instant::now();
    {
        let mut g = lru.lock().unwrap();
        for i in 0..BURST_PAGES {
            let ph = KvBlockKey::chain_hash(0, 777, &[1_000_000 + i as u32]);
            let key = KvBlockKey::new(ph, (i % 8) as u16, (i % 1024) as u32);
            let meta = KvPageMeta::new(100_000 + i as u32, 777, i as u64 * 4096, 16, KvPhase::PrefillBurst);
            g.put(key, meta);
        }
    }
    let lru_burst_mops = BURST_PAGES as f64 / t_burst_lru.elapsed().as_secs_f64() / 1e6;

    let (lru_prefix_hits, lru_decode_hits) = {
        let mut g = lru.lock().unwrap();
        let p = prefix_keys.iter().filter(|(k, _)| g.get(k).is_some()).count();
        let d = decode_keys.iter().filter(|(k, _)| g.get(k).is_some()).count();
        (p, d)
    };

    println!("=== (b) Phase-Aware Prefill-Burst vs Hot-Decode Scan-Resistance ({BURST_PAGES} cold burst pages > {LRU_CAP} cap) ===");
    println!(
        "PrefixKvCache (DualCacheFF): Prefix Preservation = {:6.2}% ({kv_prefix_hits}/{NUM_PREFIX}) | Hot-Decode Preservation = {:6.2}% ({kv_decode_hits}/{NUM_HOT_DECODE}) | Burst={kv_burst_mops:6.2} Mops/s",
        (kv_prefix_hits as f64 / NUM_PREFIX as f64) * 100.0,
        (kv_decode_hits as f64 / NUM_HOT_DECODE as f64) * 100.0
    );
    println!(
        "Mutex<LruCache> (Baseline):  Prefix Preservation = {:6.2}% ({lru_prefix_hits}/{NUM_PREFIX}) | Hot-Decode Preservation = {:6.2}% ({lru_decode_hits}/{NUM_HOT_DECODE}) | Burst={lru_burst_mops:6.2} Mops/s",
        (lru_prefix_hits as f64 / NUM_PREFIX as f64) * 100.0,
        (lru_decode_hits as f64 / NUM_HOT_DECODE as f64) * 100.0
    );

    assert!(kv_prefix_hits * 10 >= NUM_PREFIX * 9);
}

fn main() {
    println!("=== DualCache-FF Target 3A: Unified-Memory LLM Paged KV-Cache Benchmark ===\n");
    let workload = Arc::new(build_agent_workload());
    let ops_per_thread = 1_000_000usize;

    println!("=== (a) Multi-Tenant Agent Shared-Prefix Zipfian Workload ({ops_per_thread} ops/thread) ===");
    for threads in [1usize, 4, 8] {
        let lru = bench_mutex_lru_zipf(&workload, threads, ops_per_thread);
        let kv = bench_prefix_kv_zipf(&workload, threads, ops_per_thread);
        let speedup = kv.mops / lru.mops;
        println!(
            "Mutex<LruCache> ({threads}T):  {:7.2} Mops/s | hit={:5.2}% | P50={:4}ns P99={:6}ns P99.9={:7}ns",
            lru.mops,
            lru.hit_rate * 100.0,
            lru.p50,
            lru.p99,
            lru.p999
        );
        println!(
            "PrefixKvCache   ({threads}T):  {:7.2} Mops/s | hit={:5.2}% | P50={:4}ns P99={:6}ns P99.9={:7}ns | speedup={speedup:5.2}x\n",
            kv.mops,
            kv.hit_rate * 100.0,
            kv.p50,
            kv.p99,
            kv.p999
        );
        assert!(kv.hit_rate >= 0.85, "expected hit rate >= 85%");
    }

    bench_scan_resistance();
}
