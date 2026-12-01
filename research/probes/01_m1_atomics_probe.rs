#![forbid(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::env;
use std::fs;
use std::hint::black_box;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering, fence};
use std::thread;
use std::time::Instant;

#[repr(align(128))]
struct CachePadded<T>(T);

impl<T> CachePadded<T> {
    const fn new(v: T) -> Self {
        Self(v)
    }
}

#[derive(Clone)]
struct HostMeta {
    brand: String,
    logical_cpus: usize,
    p_cores: u64,
    e_cores: u64,
    cacheline_bytes: u64,
    page_bytes: u64,
    mem_bytes: u64,
    l1d_bytes: u64,
    l2_bytes: u64,
}

fn sysctl_str(key: &str) -> Option<String> {
    let out = Command::new("sysctl").args(["-n", key]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

fn sysctl_u64(key: &str) -> u64 {
    sysctl_str(key)
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0)
}

fn collect_host_meta() -> HostMeta {
    let logical_cpus = thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    HostMeta {
        brand: sysctl_str("machdep.cpu.brand_string").unwrap_or_else(|| "Unknown CPU".to_string()),
        logical_cpus,
        p_cores: sysctl_u64("hw.perflevel0.physicalcpu"),
        e_cores: sysctl_u64("hw.perflevel1.physicalcpu"),
        cacheline_bytes: sysctl_u64("hw.cachelinesize"),
        page_bytes: sysctl_u64("hw.pagesize"),
        mem_bytes: sysctl_u64("hw.memsize"),
        l1d_bytes: sysctl_u64("hw.perflevel0.l1dcachesize"),
        l2_bytes: sysctl_u64("hw.perflevel0.l2cachesize"),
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

fn bench_pointer_chase(bytes: usize, steps: usize) -> f64 {
    let len = (bytes / 8).max(64);
    let mut next = Vec::with_capacity(len);
    for i in 0..len {
        next.push(i as u64);
    }
    // Sattolo shuffle -> single Hamiltonian cycle so pointer chase touches every element.
    let mut rng = 0x9E37_79B9_7F4A_7C15u64 ^ (bytes as u64);
    for i in (1..len).rev() {
        let j = (xorshift64(&mut rng) as usize) % i;
        next.swap(i, j);
    }

    // Warm up caches
    let mut idx = 0usize;
    for _ in 0..len.min(65_536) {
        idx = next[idx] as usize;
    }
    black_box(idx);

    let mut samples = [0.0f64; 3];
    for sample in &mut samples {
        let mut cur = idx;
        let t0 = Instant::now();
        for _ in 0..steps {
            cur = next[cur] as usize;
        }
        let elapsed = t0.elapsed();
        black_box(cur);
        *sample = elapsed.as_nanos() as f64 / steps as f64;
    }
    samples.sort_by(|a, b| a.total_cmp(b));
    samples[1]
}

fn measure_1t<F: FnMut(usize) -> u64>(iters: usize, mut f: F) -> f64 {
    black_box(f(10_000));
    let mut samples = [0.0f64; 5];
    for s in &mut samples {
        let t0 = Instant::now();
        let sink = f(iters);
        let dt = t0.elapsed();
        black_box(sink);
        *s = dt.as_nanos() as f64 / iters as f64;
    }
    samples.sort_by(|a, b| a.total_cmp(b));
    samples[2]
}

struct ContentionsResult {
    threads: usize,
    local_u64_mops: f64,
    padded_atomic_owned_mops: f64,
    shared_atomic_mops: f64,
    set_version_1w_nr_read_mops: f64,
    set_version_0w_read_mops: f64,
}

fn bench_mt_counters(threads: usize, ops_per_thread: usize) -> ContentionsResult {
    let local_mops = {
        let bar = Arc::new(std::sync::Barrier::new(threads));
        let t0 = Instant::now();
        thread::scope(|s| {
            let mut hs = Vec::with_capacity(threads);
            for tid in 0..threads {
                let b = Arc::clone(&bar);
                hs.push(s.spawn(move || {
                    let mut c = tid as u64;
                    b.wait();
                    for _ in 0..ops_per_thread {
                        c = c.wrapping_add(1);
                    }
                    black_box(c);
                }));
            }
            for h in hs {
                h.join().unwrap();
            }
        });
        (threads * ops_per_thread) as f64 / t0.elapsed().as_secs_f64() / 1e6
    };

    let padded_owned_mops = {
        let shards: Arc<Vec<CachePadded<AtomicU64>>> = Arc::new(
            (0..threads)
                .map(|_| CachePadded::new(AtomicU64::new(0)))
                .collect(),
        );
        let bar = Arc::new(std::sync::Barrier::new(threads));
        let t0 = Instant::now();
        thread::scope(|s| {
            let mut hs = Vec::with_capacity(threads);
            for tid in 0..threads {
                let sh = Arc::clone(&shards);
                let b = Arc::clone(&bar);
                hs.push(s.spawn(move || {
                    let slot = &sh[tid].0;
                    b.wait();
                    for _ in 0..ops_per_thread {
                        black_box(slot.fetch_add(1, Ordering::Relaxed));
                    }
                }));
            }
            for h in hs {
                h.join().unwrap();
            }
        });
        (threads * ops_per_thread) as f64 / t0.elapsed().as_secs_f64() / 1e6
    };

    let shared_mops = {
        let shared = Arc::new(CachePadded::new(AtomicU64::new(0)));
        let bar = Arc::new(std::sync::Barrier::new(threads));
        let t0 = Instant::now();
        thread::scope(|s| {
            let mut hs = Vec::with_capacity(threads);
            for _ in 0..threads {
                let sh = Arc::clone(&shared);
                let b = Arc::clone(&bar);
                hs.push(s.spawn(move || {
                    b.wait();
                    for _ in 0..ops_per_thread {
                        black_box(sh.0.fetch_add(1, Ordering::Relaxed));
                    }
                }));
            }
            for h in hs {
                h.join().unwrap();
            }
        });
        (threads * ops_per_thread) as f64 / t0.elapsed().as_secs_f64() / 1e6
    };

    let set_ver_0w_mops = {
        let ver = Arc::new(CachePadded::new(AtomicU64::new(1)));
        let bar = Arc::new(std::sync::Barrier::new(threads));
        let t0 = Instant::now();
        thread::scope(|s| {
            let mut hs = Vec::with_capacity(threads);
            for _ in 0..threads {
                let v = Arc::clone(&ver);
                let b = Arc::clone(&bar);
                hs.push(s.spawn(move || {
                    let mut acc = 0u64;
                    b.wait();
                    for _ in 0..ops_per_thread {
                        acc ^= v.0.load(Ordering::Acquire);
                    }
                    black_box(acc);
                }));
            }
            for h in hs {
                h.join().unwrap();
            }
        });
        (threads * ops_per_thread) as f64 / t0.elapsed().as_secs_f64() / 1e6
    };

    let set_ver_1w_mops = if threads == 1 {
        set_ver_0w_mops
    } else {
        let ver = Arc::new(CachePadded::new(AtomicU64::new(1)));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let bar = Arc::new(std::sync::Barrier::new(threads));
        let reader_ops = ops_per_thread;
        let t0 = Instant::now();
        thread::scope(|s| {
            let vw = Arc::clone(&ver);
            let sw = Arc::clone(&stop);
            let bw = Arc::clone(&bar);
            let writer = s.spawn(move || {
                bw.wait();
                while !sw.load(Ordering::Relaxed) {
                    vw.0.fetch_add(1, Ordering::Release);
                    std::hint::spin_loop();
                }
            });
            let mut readers = Vec::with_capacity(threads - 1);
            for _ in 1..threads {
                let vr = Arc::clone(&ver);
                let br = Arc::clone(&bar);
                readers.push(s.spawn(move || {
                    let mut acc = 0u64;
                    br.wait();
                    for _ in 0..reader_ops {
                        acc ^= vr.0.load(Ordering::Acquire);
                    }
                    black_box(acc);
                }));
            }
            for r in readers {
                r.join().unwrap();
            }
            stop.store(true, Ordering::Relaxed);
            writer.join().unwrap();
        });
        ((threads - 1) * reader_ops) as f64 / t0.elapsed().as_secs_f64() / 1e6
    };

    ContentionsResult {
        threads,
        local_u64_mops: local_mops,
        padded_atomic_owned_mops: padded_owned_mops,
        shared_atomic_mops: shared_mops,
        set_version_1w_nr_read_mops: set_ver_1w_mops,
        set_version_0w_read_mops: set_ver_0w_mops,
    }
}

fn bench_min_active_epoch(active_threads: usize, scans: usize) -> (f64, f64) {
    let slots: Vec<CachePadded<AtomicU64>> = (0..64)
        .map(|i| {
            let init = if i < active_threads { 10 + i as u64 } else { 0 };
            CachePadded::new(AtomicU64::new(init))
        })
        .collect();
    let global_epoch = CachePadded::new(AtomicU64::new(20));
    let active_mask = CachePadded::new(AtomicU64::new(if active_threads >= 64 {
        u64::MAX
    } else {
        (1u64 << active_threads) - 1
    }));

    let full_scan_ns = measure_1t(scans, |n| {
        let mut sink = 0u64;
        for _ in 0..n {
            fence(Ordering::SeqCst);
            let cur = global_epoch.0.load(Ordering::SeqCst);
            let mut min_pinned = cur.saturating_add(1);
            for slot in &slots {
                let e = slot.0.load(Ordering::SeqCst);
                if e >= 2 && e < min_pinned {
                    min_pinned = e;
                }
            }
            sink ^= min_pinned;
        }
        sink
    });

    let mask_scan_ns = measure_1t(scans, |n| {
        let mut sink = 0u64;
        for _ in 0..n {
            fence(Ordering::SeqCst);
            let cur = global_epoch.0.load(Ordering::SeqCst);
            let mut mask = active_mask.0.load(Ordering::SeqCst);
            let mut min_pinned = cur.saturating_add(1);
            while mask != 0 {
                let idx = mask.trailing_zeros() as usize;
                mask &= mask - 1;
                let e = slots[idx].0.load(Ordering::SeqCst);
                if e >= 2 && e < min_pinned {
                    min_pinned = e;
                }
            }
            sink ^= min_pinned;
        }
        sink
    });

    (full_scan_ns, mask_scan_ns)
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            _ => out.push(ch),
        }
    }
    out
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
    let meta = collect_host_meta();
    println!(
        "[01_m1_atomics] CPU={} ({}P+{}E, {} logical), cacheline={}B, L1D={}KB, L2={}MB, mem={}GB",
        meta.brand,
        meta.p_cores,
        meta.e_cores,
        meta.logical_cpus,
        meta.cacheline_bytes,
        meta.l1d_bytes / 1024,
        meta.l2_bytes / (1024 * 1024),
        meta.mem_bytes / (1024 * 1024 * 1024)
    );

    let sweep_sizes: &[(usize, usize)] = &[
        (8 * 1024, 6_000_000),
        (32 * 1024, 6_000_000),
        (128 * 1024, 4_000_000),
        (512 * 1024, 4_000_000),
        (1024 * 1024, 2_000_000),
        (4 * 1024 * 1024, 1_500_000),
        (12 * 1024 * 1024, 1_000_000),
        (32 * 1024 * 1024, 800_000),
    ];

    let mut mem_sweep = Vec::with_capacity(sweep_sizes.len());
    println!("--- Pointer-Chase Latency Sweep ---");
    for &(bytes, steps) in sweep_sizes {
        let ns = bench_pointer_chase(bytes, steps);
        println!("  {:>8} KB : {:7.2} ns/load", bytes / 1024, ns);
        mem_sweep.push((bytes, ns));
    }

    let iters = 20_000_000usize;
    let plain_u64 = measure_1t(iters, |n| {
        let mut x = 0u64;
        for _ in 0..n {
            x = black_box(x).wrapping_add(1);
        }
        x
    });
    let cell_u64 = measure_1t(iters, |n| {
        let c = Cell::new(0u64);
        for _ in 0..n {
            c.set(black_box(c.get()).wrapping_add(1));
        }
        c.get()
    });
    let refcell_inc = measure_1t(iters, |n| {
        let rc = RefCell::new(0u64);
        for _ in 0..n {
            let mut g = rc.borrow_mut();
            *g = black_box(*g).wrapping_add(1);
        }
        *rc.borrow()
    });

    let atom_a = CachePadded::new(AtomicU64::new(1));
    let atom_b = CachePadded::new(AtomicU64::new(1));
    let atomic_load_relaxed = measure_1t(iters, |n| {
        let mut acc = 0u64;
        for _ in 0..n {
            acc ^= atom_a.0.load(Ordering::Relaxed);
        }
        acc
    });
    let atomic_load_acquire = measure_1t(iters, |n| {
        let mut acc = 0u64;
        for _ in 0..n {
            acc ^= atom_a.0.load(Ordering::Acquire);
        }
        acc
    });
    let atomic_store_release = measure_1t(iters, |n| {
        for i in 0..n {
            atom_a.0.store(i as u64, Ordering::Release);
        }
        atom_a.0.load(Ordering::Relaxed)
    });
    let atomic_store_seqcst = measure_1t(iters, |n| {
        for i in 0..n {
            atom_a.0.store(i as u64, Ordering::SeqCst);
        }
        atom_a.0.load(Ordering::Relaxed)
    });
    let atomic_fetch_add_relaxed = measure_1t(iters, |n| {
        for _ in 0..n {
            black_box(atom_a.0.fetch_add(1, Ordering::Relaxed));
        }
        atom_a.0.load(Ordering::Relaxed)
    });
    let atomic_cas_seqcst = measure_1t(iters, |n| {
        let mut cur = atom_a.0.load(Ordering::Relaxed);
        for _ in 0..n {
            let next = cur.wrapping_add(1);
            let _ = atom_a
                .0
                .compare_exchange(cur, next, Ordering::SeqCst, Ordering::Relaxed);
            cur = next;
        }
        cur
    });
    let qsbr_pin_unpin_seqcst = measure_1t(iters / 2, |n| {
        let mut sink = 0u64;
        for _ in 0..n {
            let ep = atom_a.0.load(Ordering::Acquire);
            atom_b.0.store(ep, Ordering::SeqCst);
            sink ^= ep;
            atom_b.0.store(1, Ordering::Release);
        }
        sink
    });
    let qsbr_pin_unpin_acqrel = measure_1t(iters / 2, |n| {
        let mut sink = 0u64;
        for _ in 0..n {
            let ep = atom_a.0.load(Ordering::Acquire);
            atom_b.0.store(ep, Ordering::Release);
            fence(Ordering::SeqCst);
            sink ^= ep;
            atom_b.0.store(1, Ordering::Release);
        }
        sink
    });
    let slab_domain_verify_2x_acquire = measure_1t(iters, |n| {
        let mut sink = 0u64;
        for _ in 0..n {
            let d1 = atom_a.0.load(Ordering::Acquire);
            let d2 = atom_b.0.load(Ordering::Acquire);
            sink ^= (d1 == d2) as u64;
        }
        sink
    });

    let primitives = [
        ("plain_u64_inc", plain_u64),
        ("cell_u64_inc", cell_u64),
        ("refcell_borrow_mut_inc", refcell_inc),
        ("atomic_load_relaxed", atomic_load_relaxed),
        ("atomic_load_acquire", atomic_load_acquire),
        ("atomic_store_release", atomic_store_release),
        ("atomic_store_seqcst", atomic_store_seqcst),
        ("atomic_fetch_add_relaxed", atomic_fetch_add_relaxed),
        ("atomic_cas_seqcst", atomic_cas_seqcst),
        ("qsbr_pin_unpin_seqcst", qsbr_pin_unpin_seqcst),
        ("qsbr_pin_unpin_acqrel", qsbr_pin_unpin_acqrel),
        ("slab_domain_verify_2x_acquire", slab_domain_verify_2x_acquire),
    ];

    println!("--- 1T Primitive Cost (ns/op) ---");
    for &(name, ns) in &primitives {
        println!("  {:<32}: {:7.3} ns", name, ns);
    }

    let mut mt_results = Vec::new();
    println!("--- Multi-Thread Counter & SetVersion Contention ---");
    for &t in &[1usize, 4usize, 8usize] {
        let res = bench_mt_counters(t, 4_000_000);
        println!(
            "  {}T | local={:7.1} M/s | padded_atom={:7.1} M/s | shared_atom={:6.2} M/s | ver_0W={:7.1} M/s | ver_1W={:6.2} M/s",
            res.threads,
            res.local_u64_mops,
            res.padded_atomic_owned_mops,
            res.shared_atomic_mops,
            res.set_version_0w_read_mops,
            res.set_version_1w_nr_read_mops
        );
        mt_results.push(res);
    }

    let mut epoch_scans = Vec::new();
    println!("--- QSBR min_active_epoch: 64-slot full scan vs active bitmask ---");
    for &act in &[1usize, 4usize, 8usize] {
        let (full_ns, mask_ns) = bench_min_active_epoch(act, 1_500_000);
        println!(
            "  active={} | full_64_slots={:6.2} ns | active_bitmask={:6.2} ns ({:.2}x)",
            act,
            full_ns,
            mask_ns,
            full_ns / mask_ns.max(0.01)
        );
        epoch_scans.push((act, full_ns, mask_ns));
    }

    if let Some(path) = json_path {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let mut j = String::new();
        j.push_str("{\n");
        j.push_str("  \"host\": {\n");
        j.push_str(&format!("    \"brand\": \"{}\",\n", json_escape(&meta.brand)));
        j.push_str(&format!("    \"logical_cpus\": {},\n", meta.logical_cpus));
        j.push_str(&format!("    \"p_cores\": {},\n", meta.p_cores));
        j.push_str(&format!("    \"e_cores\": {},\n", meta.e_cores));
        j.push_str(&format!("    \"cacheline_bytes\": {},\n", meta.cacheline_bytes));
        j.push_str(&format!("    \"page_bytes\": {},\n", meta.page_bytes));
        j.push_str(&format!("    \"mem_bytes\": {},\n", meta.mem_bytes));
        j.push_str(&format!("    \"l1d_bytes\": {},\n", meta.l1d_bytes));
        j.push_str(&format!("    \"l2_bytes\": {}\n", meta.l2_bytes));
        j.push_str("  },\n");

        j.push_str("  \"pointer_chase_ns\": [\n");
        for (i, (bytes, ns)) in mem_sweep.iter().enumerate() {
            let comma = if i + 1 < mem_sweep.len() { "," } else { "" };
            j.push_str(&format!(
                "    {{\"bytes\": {}, \"kb\": {}, \"ns_per_load\": {:.3}}}{}\n",
                bytes,
                bytes / 1024,
                ns,
                comma
            ));
        }
        j.push_str("  ],\n");

        j.push_str("  \"primitives_1t_ns\": {\n");
        for (i, (name, ns)) in primitives.iter().enumerate() {
            let comma = if i + 1 < primitives.len() { "," } else { "" };
            j.push_str(&format!("    \"{}\": {:.4}{}\n", name, ns, comma));
        }
        j.push_str("  },\n");

        j.push_str("  \"mt_contention\": [\n");
        for (i, r) in mt_results.iter().enumerate() {
            let comma = if i + 1 < mt_results.len() { "," } else { "" };
            j.push_str(&format!(
                "    {{\"threads\": {}, \"local_u64_mops\": {:.2}, \"padded_atomic_owned_mops\": {:.2}, \"shared_atomic_mops\": {:.2}, \"set_version_0w_read_mops\": {:.2}, \"set_version_1w_nr_read_mops\": {:.2}}}{}\n",
                r.threads,
                r.local_u64_mops,
                r.padded_atomic_owned_mops,
                r.shared_atomic_mops,
                r.set_version_0w_read_mops,
                r.set_version_1w_nr_read_mops,
                comma
            ));
        }
        j.push_str("  ],\n");

        j.push_str("  \"min_active_epoch_scan_ns\": [\n");
        for (i, (act, full_ns, mask_ns)) in epoch_scans.iter().enumerate() {
            let comma = if i + 1 < epoch_scans.len() { "," } else { "" };
            j.push_str(&format!(
                "    {{\"active_threads\": {}, \"full_64_slots_ns\": {:.3}, \"active_bitmask_ns\": {:.3}}}{}\n",
                act, full_ns, mask_ns, comma
            ));
        }
        j.push_str("  ]\n");
        j.push_str("}\n");
        fs::write(&path, j).unwrap();
        println!("Wrote JSON -> {}", path.display());
    }
}
