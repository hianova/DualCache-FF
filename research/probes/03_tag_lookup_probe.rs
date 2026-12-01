#![forbid(unsafe_code)]

use std::env;
use std::fs;
use std::hint::black_box;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Instant;

const TOTAL_SLOTS: usize = 32_768;
const EMPTY_KEY: u64 = u64::MAX;

#[repr(align(128))]
struct CachePadded<T>(T);

impl<T> CachePadded<T> {
    fn new(v: T) -> Self {
        Self(v)
    }
}

#[inline(always)]
fn mix64(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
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

struct AosSlot {
    handle: AtomicU64,
    meta: AtomicU64,
}

struct AosSet4 {
    slots: [AosSlot; 4],
    _ver: AtomicU64,
}

struct AosTable4 {
    sets: Vec<CachePadded<AosSet4>>,
    mask: usize,
    slab: Vec<(u64, u64)>, // (key, val)
}

impl AosTable4 {
    fn new(fill_count: usize) -> Self {
        let num_sets = TOTAL_SLOTS / 4;
        let mut sets = Vec::with_capacity(num_sets);
        for _ in 0..num_sets {
            sets.push(CachePadded::new(AosSet4 {
                slots: [
                    AosSlot {
                        handle: AtomicU64::new(EMPTY_KEY),
                        meta: AtomicU64::new(0),
                    },
                    AosSlot {
                        handle: AtomicU64::new(EMPTY_KEY),
                        meta: AtomicU64::new(0),
                    },
                    AosSlot {
                        handle: AtomicU64::new(EMPTY_KEY),
                        meta: AtomicU64::new(0),
                    },
                    AosSlot {
                        handle: AtomicU64::new(EMPTY_KEY),
                        meta: AtomicU64::new(0),
                    },
                ],
                _ver: AtomicU64::new(1),
            }));
        }
        let mut slab = Vec::with_capacity(TOTAL_SLOTS);
        let mask = num_sets - 1;
        for k in 0..(fill_count as u64) {
            let h = mix64(k);
            let sidx = ((h >> 16) as usize) & mask;
            let tag = h >> 48;
            let set = &sets[sidx].0;
            for w in 0..4 {
                if set.slots[w].handle.load(Ordering::Relaxed) == EMPTY_KEY {
                    let idx = slab.len() as u64;
                    slab.push((k, k.wrapping_mul(17)));
                    set.slots[w].meta.store(tag | (1 << 16), Ordering::Relaxed);
                    set.slots[w].handle.store(idx, Ordering::Relaxed);
                    break;
                }
            }
        }
        Self { sets, mask, slab }
    }

    #[inline(always)]
    fn lookup(&self, key: u64) -> (Option<u64>, u64) {
        let h = mix64(key);
        let set = &self.sets[((h >> 16) as usize) & self.mask].0;
        let tag = (h >> 48) as u16;
        let mut extra_loads = 0u64;
        for slot in &set.slots {
            let raw = slot.handle.load(Ordering::Acquire);
            if raw == EMPTY_KEY {
                continue;
            }
            let meta = slot.meta.load(Ordering::Relaxed);
            if (meta as u16) != tag {
                continue;
            }
            extra_loads += 1;
            let (ek, ev) = self.slab[raw as usize];
            if ek == key {
                return (Some(ev), extra_loads);
            }
        }
        (None, extra_loads)
    }
}

struct SwarSet4 {
    tags: AtomicU64, // 4 x 16-bit tags (0 reserved for empty -> live tag clamped >= 1)
    handles: [AtomicU64; 4],
}

struct SwarTable4 {
    sets: Vec<CachePadded<SwarSet4>>,
    mask: usize,
    slab: Vec<(u64, u64)>,
}

impl SwarTable4 {
    fn new(fill_count: usize) -> Self {
        let num_sets = TOTAL_SLOTS / 4;
        let mut sets = Vec::with_capacity(num_sets);
        for _ in 0..num_sets {
            sets.push(CachePadded::new(SwarSet4 {
                tags: AtomicU64::new(0),
                handles: [
                    AtomicU64::new(EMPTY_KEY),
                    AtomicU64::new(EMPTY_KEY),
                    AtomicU64::new(EMPTY_KEY),
                    AtomicU64::new(EMPTY_KEY),
                ],
            }));
        }
        let mut slab = Vec::with_capacity(TOTAL_SLOTS);
        let mask = num_sets - 1;
        for k in 0..(fill_count as u64) {
            let h = mix64(k);
            let sidx = ((h >> 16) as usize) & mask;
            let t16 = ((h >> 48) as u16).max(1) as u64;
            let set = &sets[sidx].0;
            for w in 0..4 {
                if set.handles[w].load(Ordering::Relaxed) == EMPTY_KEY {
                    let idx = slab.len() as u64;
                    slab.push((k, k.wrapping_mul(17)));
                    let cur = set.tags.load(Ordering::Relaxed);
                    set.tags.store(cur | (t16 << (w * 16)), Ordering::Relaxed);
                    set.handles[w].store(idx, Ordering::Relaxed);
                    break;
                }
            }
        }
        Self { sets, mask, slab }
    }

    #[inline(always)]
    fn lookup(&self, key: u64) -> (Option<u64>, u64) {
        const LO: u64 = 0x7FFF_7FFF_7FFF_7FFF;
        const HI: u64 = 0x8000_8000_8000_8000;
        let h = mix64(key);
        let set = &self.sets[((h >> 16) as usize) & self.mask].0;
        let t16 = ((h >> 48) as u16).max(1) as u64;
        let tags = set.tags.load(Ordering::Acquire);
        let x = tags ^ (0x0001_0001_0001_0001u64 * t16);
        let mut mask = !(((x & LO).wrapping_add(LO)) | x) & HI;
        let mut extra_loads = 0u64;
        while mask != 0 {
            let w = (mask.trailing_zeros() >> 4) as usize;
            mask &= mask - 1;
            let raw = set.handles[w].load(Ordering::Acquire);
            if raw != EMPTY_KEY {
                extra_loads += 1;
                let (ek, ev) = self.slab[raw as usize];
                if ek == key {
                    return (Some(ev), extra_loads);
                }
            }
        }
        (None, extra_loads)
    }
}

struct SwarSet8 {
    tags: AtomicU64, // 8 x 8-bit tags (0 reserved for empty -> live tag clamped >= 1)
    handles: [AtomicU64; 8],
}

struct SwarTable8 {
    sets: Vec<CachePadded<SwarSet8>>,
    mask: usize,
    slab: Vec<(u64, u64)>,
}

impl SwarTable8 {
    fn new(fill_count: usize) -> Self {
        let num_sets = TOTAL_SLOTS / 8;
        let mut sets = Vec::with_capacity(num_sets);
        for _ in 0..num_sets {
            sets.push(CachePadded::new(SwarSet8 {
                tags: AtomicU64::new(0),
                handles: [
                    AtomicU64::new(EMPTY_KEY),
                    AtomicU64::new(EMPTY_KEY),
                    AtomicU64::new(EMPTY_KEY),
                    AtomicU64::new(EMPTY_KEY),
                    AtomicU64::new(EMPTY_KEY),
                    AtomicU64::new(EMPTY_KEY),
                    AtomicU64::new(EMPTY_KEY),
                    AtomicU64::new(EMPTY_KEY),
                ],
            }));
        }
        let mut slab = Vec::with_capacity(TOTAL_SLOTS);
        let mask = num_sets - 1;
        for k in 0..(fill_count as u64) {
            let h = mix64(k);
            let sidx = ((h >> 16) as usize) & mask;
            let t8 = ((h >> 56) as u8).max(1) as u64;
            let set = &sets[sidx].0;
            for w in 0..8 {
                if set.handles[w].load(Ordering::Relaxed) == EMPTY_KEY {
                    let idx = slab.len() as u64;
                    slab.push((k, k.wrapping_mul(17)));
                    let cur = set.tags.load(Ordering::Relaxed);
                    set.tags.store(cur | (t8 << (w * 8)), Ordering::Relaxed);
                    set.handles[w].store(idx, Ordering::Relaxed);
                    break;
                }
            }
        }
        Self { sets, mask, slab }
    }

    #[inline(always)]
    fn lookup(&self, key: u64) -> (Option<u64>, u64) {
        const LO: u64 = 0x7F7F_7F7F_7F7F_7F7F;
        const HI: u64 = 0x8080_8080_8080_8080;
        let h = mix64(key);
        let set = &self.sets[((h >> 16) as usize) & self.mask].0;
        let t8 = ((h >> 56) as u8).max(1) as u64;
        let tags = set.tags.load(Ordering::Acquire);
        let x = tags ^ (0x0101_0101_0101_0101u64 * t8);
        let mut mask = !(((x & LO).wrapping_add(LO)) | x) & HI;
        let mut extra_loads = 0u64;
        while mask != 0 {
            let w = (mask.trailing_zeros() >> 3) as usize;
            mask &= mask - 1;
            let raw = set.handles[w].load(Ordering::Acquire);
            if raw != EMPTY_KEY {
                extra_loads += 1;
                let (ek, ev) = self.slab[raw as usize];
                if ek == key {
                    return (Some(ev), extra_loads);
                }
            }
        }
        (None, extra_loads)
    }
}

trait TagBenchTable: Sync {
    fn lookup(&self, key: u64) -> (Option<u64>, u64);
}
impl TagBenchTable for AosTable4 {
    #[inline(always)]
    fn lookup(&self, key: u64) -> (Option<u64>, u64) {
        AosTable4::lookup(self, key)
    }
}
impl TagBenchTable for SwarTable4 {
    #[inline(always)]
    fn lookup(&self, key: u64) -> (Option<u64>, u64) {
        SwarTable4::lookup(self, key)
    }
}
impl TagBenchTable for SwarTable8 {
    #[inline(always)]
    fn lookup(&self, key: u64) -> (Option<u64>, u64) {
        SwarTable8::lookup(self, key)
    }
}

struct TagRow {
    layout: &'static str,
    threads: usize,
    hit_ns: f64,
    miss_ns: f64,
    mixed_80_20_mops: f64,
    miss_fp_rate_pct: f64,
}

fn bench_layout<T: TagBenchTable + Send + 'static>(
    layout: &'static str,
    table: Arc<T>,
    threads: usize,
    ops_per_thread: usize,
) -> TagRow {
    let run_phase = |mode: u8| -> (f64, u64) {
        let bar = Arc::new(Barrier::new(threads));
        let total_fp = Arc::new(AtomicU64::new(0));
        let t0 = Instant::now();
        thread::scope(|s| {
            let mut hs = Vec::with_capacity(threads);
            for tid in 0..threads {
                let tbl = Arc::clone(&table);
                let b = Arc::clone(&bar);
                let fp = Arc::clone(&total_fp);
                hs.push(s.spawn(move || {
                    let mut rng = 0x1234_5678_9ABC_DEF0u64 ^ ((tid as u64 + 1) * 0x9E37_79B9);
                    let mut acc = 0u64;
                    let mut fp_local = 0u64;
                    b.wait();
                    for i in 0..ops_per_thread {
                        let key = match mode {
                            0 => xorshift64(&mut rng) % 16_384, // hit biased
                            1 => 1_000_000 + (xorshift64(&mut rng) % 1_000_000), // pure miss
                            _ => {
                                if (i % 5) == 0 {
                                    1_000_000 + (xorshift64(&mut rng) % 1_000_000)
                                } else {
                                    xorshift64(&mut rng) % 16_384
                                }
                            }
                        };
                        let (val, extra) = tbl.lookup(key);
                        if let Some(v) = val {
                            acc ^= v;
                        } else {
                            fp_local += extra;
                        }
                    }
                    fp.fetch_add(fp_local, Ordering::Relaxed);
                    black_box(acc);
                }));
            }
            for h in hs {
                h.join().unwrap();
            }
        });
        let dt = t0.elapsed();
        let total = (threads * ops_per_thread) as f64;
        (dt.as_nanos() as f64 / total, total_fp.load(Ordering::Relaxed))
    };

    let (hit_ns, _) = run_phase(0);
    let (miss_ns, miss_fps) = run_phase(1);
    let (mixed_ns, _) = run_phase(2);
    let total_miss_ops = (threads * ops_per_thread) as f64;
    TagRow {
        layout,
        threads,
        hit_ns,
        miss_ns,
        mixed_80_20_mops: 1000.0 / mixed_ns,
        miss_fp_rate_pct: (miss_fps as f64) * 100.0 / total_miss_ops,
    }
}

fn bench_scan_reject_write_path() -> (f64, f64, f64) {
    // 16,384-slot full table of priority=1 entries; attempt 131,072 strict_priority=true, priority=0 inserts.
    const SETS: usize = 4_096;
    const WAYS: usize = 4;
    let metas: Vec<[AtomicU64; WAYS]> = (0..SETS)
        .map(|_| std::array::from_fn(|_| AtomicU64::new(1 << 17))) // priority=1
        .collect();
    let free_head = CachePadded::new(AtomicU64::new(1));
    let slab_state: Vec<AtomicU64> = (0..16_384).map(|_| AtomicU64::new(0)).collect();
    let slab_payload: Vec<AtomicU64> = (0..16_384).map(|_| AtomicU64::new(0)).collect();

    const N_INS: usize = 131_072;

    let t_alloc_first = {
        let t0 = Instant::now();
        for k in 0..(N_INS as u64) {
            let slot_idx = (k as usize) & 16_383;
            // Eager alloc + retire
            let _ = free_head.0.fetch_add(1, Ordering::AcqRel);
            slab_state[slot_idx].store(1, Ordering::Release);
            slab_payload[slot_idx].store(k, Ordering::Relaxed);
            let h = mix64(k);
            let set = &metas[((h >> 16) as usize) & (SETS - 1)];
            let mut min_p = u64::MAX;
            for m in set {
                let v = (m.load(Ordering::Acquire) >> 17) & 0x7F;
                if v < min_p {
                    min_p = v;
                }
            }
            if min_p > 0 {
                // Rejected: must retire unused slot!
                slab_state[slot_idx].store(2, Ordering::Release);
            }
        }
        black_box(free_head.0.load(Ordering::Relaxed));
        N_INS as f64 / t0.elapsed().as_secs_f64() / 1e6
    };

    let t_precheck = {
        let t0 = Instant::now();
        let mut rejected = 0u64;
        for k in 0..(N_INS as u64) {
            let h = mix64(k);
            let set = &metas[((h >> 16) as usize) & (SETS - 1)];
            let mut min_p = u64::MAX;
            for m in set {
                let v = (m.load(Ordering::Relaxed) >> 17) & 0x7F;
                if v < min_p {
                    min_p = v;
                }
            }
            if min_p > 0 {
                rejected += 1;
            }
        }
        black_box(rejected);
        N_INS as f64 / t0.elapsed().as_secs_f64() / 1e6
    };

    (t_alloc_first, t_precheck, t_precheck / t_alloc_first)
}

fn parse_json_arg() -> Option<PathBuf> {
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--json" {
            return args.next().map(PathBuf::from);
        }
    }
    None
}

fn main() {
    let json_path = parse_json_arg();
    let fill = 24_576usize; // 75% load factor on 32,768 slots
    let aos4 = Arc::new(AosTable4::new(fill));
    let swar4 = Arc::new(SwarTable4::new(fill));
    let swar8 = Arc::new(SwarTable8::new(fill));

    let mut rows = Vec::new();
    println!("=== 32,768-Slot Tag Filter Micro-Probe (75% fill) ===");
    for &t in &[1usize, 4usize, 8usize] {
        let ops = if t == 1 { 2_000_000 } else { 1_000_000 };
        for (name, r) in [
            ("aos_4way_v5", bench_layout("aos_4way_v5", Arc::clone(&aos4), t, ops)),
            ("swar_4way_16bit", bench_layout("swar_4way_16bit", Arc::clone(&swar4), t, ops)),
            ("swar_8way_8bit", bench_layout("swar_8way_8bit", Arc::clone(&swar8), t, ops)),
        ] {
            println!(
                "  {}T {:<16} | hit={:5.2}ns miss={:5.2}ns | 80/20={:6.2} M/s | miss_fp={:5.2}%",
                r.threads, name, r.hit_ns, r.miss_ns, r.mixed_80_20_mops, r.miss_fp_rate_pct
            );
            rows.push(r);
        }
    }

    let (alloc_mops, precheck_mops, speedup) = bench_scan_reject_write_path();
    println!("=== 131,072 Strict-Priority Scan Reject Write Path ===");
    println!(
        "  v5_alloc_then_reject={:6.2} M/s | v6_precheck_then_alloc={:6.2} M/s ({:.2}x)",
        alloc_mops, precheck_mops, speedup
    );

    if let Some(path) = json_path {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let mut j = String::new();
        j.push_str("{\n  \"tag_lookup\": [\n");
        for (i, r) in rows.iter().enumerate() {
            let comma = if i + 1 < rows.len() { "," } else { "" };
            j.push_str(&format!(
                "    {{\"layout\": \"{}\", \"threads\": {}, \"hit_ns\": {:.3}, \"miss_ns\": {:.3}, \"mixed_80_20_mops\": {:.2}, \"miss_fp_rate_pct\": {:.3}}}{}\n",
                r.layout,
                r.threads,
                r.hit_ns,
                r.miss_ns,
                r.mixed_80_20_mops,
                r.miss_fp_rate_pct,
                comma
            ));
        }
        j.push_str("  ],\n");
        j.push_str(&format!(
            "  \"scan_reject_write_path\": {{\"v5_alloc_then_reject_mops\": {:.2}, \"v6_precheck_then_alloc_mops\": {:.2}, \"speedup\": {:.2}}}\n",
            alloc_mops, precheck_mops, speedup
        ));
        j.push_str("}\n");
        fs::write(&path, j).unwrap();
        println!("Wrote JSON -> {}", path.display());
    }
}
