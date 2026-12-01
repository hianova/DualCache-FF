#![forbid(unsafe_code)]

use std::collections::{HashSet, VecDeque};
use std::env;
use std::fs;
use std::path::PathBuf;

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

#[derive(Copy, Clone, Debug)]
enum Op {
    Get(u64),
    Put(u64),
}

// Exact competitor_bench ZipfSampler
fn gen_zipf_95_5(ops: usize) -> Vec<Op> {
    const KEYSPACE: u64 = 65_536;
    let hot_set = (KEYSPACE / 128).max(64);
    let mut rng = 0x517C_C1B7_2722_0A95u64;
    let mut out = Vec::with_capacity(32_768 + ops);
    for k in 0..32_768u64 {
        out.push(Op::Put(k));
    }
    for i in 0..ops {
        let r = xorshift64(&mut rng);
        let p = r % 100;
        let z = xorshift64(&mut rng);
        let key = if p < 80 {
            z % hot_set
        } else if p < 95 {
            z % (hot_set * 8).min(KEYSPACE)
        } else {
            z % KEYSPACE
        };
        if i % 20 == 0 {
            out.push(Op::Put(key));
        } else {
            out.push(Op::Get(key));
        }
    }
    out
}

// Classic inverse-power Zipf (s = 1.0) via fast CDF table
fn gen_zipf_s1_99_1(ops: usize) -> Vec<Op> {
    const N: usize = 131_072;
    let mut cdf = Vec::with_capacity(N);
    let mut sum = 0.0f64;
    for i in 1..=N {
        sum += 1.0 / (i as f64);
        cdf.push(sum);
    }
    for v in &mut cdf {
        *v /= sum;
    }
    let mut rng = 0xA5A5_5A5A_1234_5678u64;
    let mut out = Vec::with_capacity(32_768 + ops);
    for k in 0..32_768u64 {
        out.push(Op::Put(k));
    }
    for i in 0..ops {
        let u = ((xorshift64(&mut rng) >> 11) as f64) / ((1u64 << 53) as f64);
        let rank = cdf.partition_point(|&c| c < u).min(N - 1) as u64;
        if i % 100 == 0 {
            out.push(Op::Put(rank));
        } else {
            out.push(Op::Get(rank));
        }
    }
    out
}

fn gen_churn_50_50(ops: usize) -> Vec<Op> {
    const KEYSPACE: u64 = 200_000;
    let mut rng = 0xDEADBEEF_CAFEBABEu64;
    let mut out = Vec::with_capacity(ops);
    for i in 0..ops {
        let key = xorshift64(&mut rng) % KEYSPACE;
        if (i & 1) == 0 {
            out.push(Op::Put(key));
        } else {
            out.push(Op::Get(key));
        }
    }
    out
}

#[derive(Copy, Clone, Debug)]
enum PolicyKind {
    Clock1Init1,
    Clock1Init0,
    Clock2BitInit0,
    Clock2BitInit1,
}

#[derive(Copy, Clone)]
struct SimSlot {
    key: u64,
    occ: bool,
    score: u8,
}

struct SetAssocSim {
    sets: usize,
    ways: usize,
    two_choice: bool,
    policy: PolicyKind,
    slots: Vec<SimSlot>,
    hands: Vec<usize>,
}

impl SetAssocSim {
    fn new(cap: usize, ways: usize, two_choice: bool, policy: PolicyKind) -> Self {
        let sets = cap / ways;
        Self {
            sets,
            ways,
            two_choice,
            policy,
            slots: vec![
                SimSlot {
                    key: 0,
                    occ: false,
                    score: 0
                };
                cap
            ],
            hands: vec![0; sets],
        }
    }

    #[inline(always)]
    fn max_score(&self) -> u8 {
        match self.policy {
            PolicyKind::Clock1Init1 | PolicyKind::Clock1Init0 => 1,
            PolicyKind::Clock2BitInit0 | PolicyKind::Clock2BitInit1 => 3,
        }
    }

    #[inline(always)]
    fn init_score(&self) -> u8 {
        match self.policy {
            PolicyKind::Clock1Init1 | PolicyKind::Clock2BitInit1 => 1,
            PolicyKind::Clock1Init0 | PolicyKind::Clock2BitInit0 => 0,
        }
    }

    fn set_indices(&self, key: u64) -> (usize, usize) {
        let h1 = mix64(key);
        let s1 = ((h1 >> 16) as usize) & (self.sets - 1);
        let s2 = ((h1 >> 37) as usize) & (self.sets - 1);
        (s1, s2)
    }

    fn contains(&self, key: u64) -> bool {
        let (s1, s2) = self.set_indices(key);
        let base1 = s1 * self.ways;
        for w in 0..self.ways {
            let s = self.slots[base1 + w];
            if s.occ && s.key == key {
                return true;
            }
        }
        if self.two_choice && s2 != s1 {
            let base2 = s2 * self.ways;
            for w in 0..self.ways {
                let s = self.slots[base2 + w];
                if s.occ && s.key == key {
                    return true;
                }
            }
        }
        false
    }

    fn get(&mut self, key: u64) -> bool {
        let max_s = self.max_score();
        let (s1, s2) = self.set_indices(key);
        for sidx in if self.two_choice && s2 != s1 {
            [Some(s1), Some(s2)]
        } else {
            [Some(s1), None]
        }
        .into_iter()
        .flatten()
        {
            let base = sidx * self.ways;
            for w in 0..self.ways {
                let sl = &mut self.slots[base + w];
                if sl.occ && sl.key == key {
                    if sl.score < max_s {
                        sl.score += 1;
                    }
                    return true;
                }
            }
        }
        false
    }

    fn pick_choice_set(&self, s1: usize, s2: usize) -> usize {
        if !self.two_choice || s1 == s2 {
            return s1;
        }
        let score_set = |sidx: usize| -> (usize, usize) {
            let base = sidx * self.ways;
            let mut empty = 0usize;
            let mut zero = 0usize;
            let mut sum = 0usize;
            for w in 0..self.ways {
                let sl = self.slots[base + w];
                if !sl.occ {
                    empty += 1;
                } else {
                    if sl.score == 0 {
                        zero += 1;
                    }
                    sum += sl.score as usize;
                }
            }
            if empty > 0 {
                (0, self.ways - empty)
            } else {
                (1 + sum - zero.min(1), sum)
            }
        };
        if score_set(s1) <= score_set(s2) {
            s1
        } else {
            s2
        }
    }

    fn put(&mut self, key: u64) {
        let init_s = self.init_score();
        let (s1, s2) = self.set_indices(key);
        for sidx in if self.two_choice && s2 != s1 {
            [Some(s1), Some(s2)]
        } else {
            [Some(s1), None]
        }
        .into_iter()
        .flatten()
        {
            let base = sidx * self.ways;
            for w in 0..self.ways {
                let sl = &mut self.slots[base + w];
                if sl.occ && sl.key == key {
                    sl.score = init_s.max(sl.score);
                    return;
                }
            }
        }

        let target_set = self.pick_choice_set(s1, s2);
        let base = target_set * self.ways;
        for w in 0..self.ways {
            if !self.slots[base + w].occ {
                self.slots[base + w] = SimSlot {
                    key,
                    occ: true,
                    score: init_s,
                };
                return;
            }
        }

        let start = self.hands[target_set] % self.ways;
        let max_passes = self.max_score() as usize + 1;
        for _ in 0..max_passes {
            for step in 0..self.ways {
                let w = (start + step) % self.ways;
                let sl = &mut self.slots[base + w];
                if sl.score == 0 {
                    *sl = SimSlot {
                        key,
                        occ: true,
                        score: init_s,
                    };
                    self.hands[target_set] = (w + 1) % self.ways;
                    return;
                }
                sl.score -= 1;
            }
        }
        let w = start;
        self.slots[base + w] = SimSlot {
            key,
            occ: true,
            score: init_s,
        };
        self.hands[target_set] = (w + 1) % self.ways;
    }
}

struct S3FifoSim {
    small_cap: usize,
    main_cap: usize,
    ghost_cap: usize,
    small_q: VecDeque<(u64, u8)>,
    main_q: VecDeque<(u64, u8)>,
    ghost_q: VecDeque<u64>,
    ghost_set: HashSet<u64>,
    loc: std::collections::HashMap<u64, (bool, u8)>, // (in_main, freq)
}

impl S3FifoSim {
    fn new(cap: usize) -> Self {
        let small_cap = (cap / 10).max(1);
        let main_cap = cap - small_cap;
        Self {
            small_cap,
            main_cap,
            ghost_cap: main_cap,
            small_q: VecDeque::with_capacity(small_cap + 1),
            main_q: VecDeque::with_capacity(main_cap + 1),
            ghost_q: VecDeque::with_capacity(main_cap + 1),
            ghost_set: HashSet::with_capacity(main_cap),
            loc: std::collections::HashMap::with_capacity(cap),
        }
    }

    fn contains(&self, key: u64) -> bool {
        self.loc.contains_key(&key)
    }

    fn get(&mut self, key: u64) -> bool {
        if let Some((_, freq)) = self.loc.get_mut(&key) {
            *freq = (*freq + 1).min(3);
            true
        } else {
            false
        }
    }

    fn evict_main(&mut self) {
        while let Some((k, _)) = self.main_q.pop_front() {
            if let Some(&(_, f)) = self.loc.get(&k) {
                if f > 0 {
                    let nf = f - 1;
                    self.loc.insert(k, (true, nf));
                    self.main_q.push_back((k, nf));
                } else {
                    self.loc.remove(&k);
                    return;
                }
            }
        }
    }

    fn evict_small(&mut self) {
        while let Some((k, _)) = self.small_q.pop_front() {
            if let Some(&(_, cur_f)) = self.loc.get(&k) {
                if cur_f > 1 {
                    if self.main_q.len() >= self.main_cap {
                        self.evict_main();
                    }
                    self.loc.insert(k, (true, 0));
                    self.main_q.push_back((k, 0));
                    return;
                } else {
                    self.loc.remove(&k);
                    if self.ghost_q.len() >= self.ghost_cap
                        && let Some(gk) = self.ghost_q.pop_front()
                    {
                        self.ghost_set.remove(&gk);
                    }
                    self.ghost_q.push_back(k);
                    self.ghost_set.insert(k);
                    return;
                }
            }
        }
    }

    fn put(&mut self, key: u64) {
        if self.loc.contains_key(&key) {
            return;
        }
        if self.ghost_set.remove(&key) {
            while self.loc.len() >= self.small_cap + self.main_cap && self.main_q.len() >= self.main_cap {
                self.evict_main();
            }
            if self.main_q.len() >= self.main_cap {
                self.evict_main();
            }
            self.loc.insert(key, (true, 0));
            self.main_q.push_back((key, 0));
        } else {
            if self.small_q.len() >= self.small_cap {
                self.evict_small();
            }
            while self.loc.len() >= self.small_cap + self.main_cap {
                if !self.small_q.is_empty() {
                    self.evict_small();
                } else {
                    self.evict_main();
                }
            }
            self.loc.insert(key, (false, 0));
            self.small_q.push_back((key, 0));
        }
    }
}

trait SimCache {
    fn get_k(&mut self, key: u64) -> bool;
    fn put_k(&mut self, key: u64);
    fn contains_k(&self, key: u64) -> bool;
}

impl SimCache for SetAssocSim {
    fn get_k(&mut self, key: u64) -> bool {
        self.get(key)
    }
    fn put_k(&mut self, key: u64) {
        self.put(key);
    }
    fn contains_k(&self, key: u64) -> bool {
        self.contains(key)
    }
}
impl SimCache for S3FifoSim {
    fn get_k(&mut self, key: u64) -> bool {
        self.get(key)
    }
    fn put_k(&mut self, key: u64) {
        self.put(key);
    }
    fn contains_k(&self, key: u64) -> bool {
        self.contains(key)
    }
}

fn eval_trace(sim: &mut dyn SimCache, ops: &[Op]) -> f64 {
    let mut reads = 0u64;
    let mut hits = 0u64;
    for &op in ops {
        match op {
            Op::Put(k) => sim.put_k(k),
            Op::Get(k) => {
                reads += 1;
                if sim.get_k(k) {
                    hits += 1;
                }
            }
        }
    }
    (hits as f64) * 100.0 / (reads.max(1) as f64)
}

fn eval_scan_8x(sim: &mut dyn SimCache) -> f64 {
    const HOT: u64 = 4_096;
    const SCAN: u64 = 131_072; // 8x of 16,384 cap
    for k in 0..HOT {
        sim.put_k(k);
    }
    for _ in 0..4 {
        for k in 0..HOT {
            sim.get_k(k);
        }
    }
    let pre_resident = (0..HOT).filter(|&k| sim.contains_k(k)).count();
    for k in HOT..(HOT + SCAN) {
        sim.put_k(k);
    }
    let post_resident = (0..HOT).filter(|&k| sim.contains_k(k)).count();
    (post_resident as f64) * 100.0 / (pre_resident.max(1) as f64)
}

struct HitrateRow {
    config: &'static str,
    zipf_95_5_pct: f64,
    zipf_s1_99_1_pct: f64,
    churn_50_50_pct: f64,
    scan_8x_survival_pct: f64,
}

#[derive(Copy, Clone)]
enum TlsMode {
    AlwaysPromote,
    PromoteIfVisited,
    Prob1In8,
    NoTls,
}

struct TlsRow {
    workload: &'static str,
    mode: &'static str,
    tls_hit_pct: f64,
    global_hit_pct: f64,
    total_hit_pct: f64,
    tls_overwrite_rate_pct: f64,
}

fn run_tls_sim(workload: &'static str, ops: &[Op], cap: usize, mode: TlsMode) -> TlsRow {
    const TLS_CAP: usize = 512;
    let mut tls: Vec<Option<u64>> = vec![None; TLS_CAP];
    let mut global = SetAssocSim::new(cap, 8, false, PolicyKind::Clock1Init0);

    let mut reads = 0u64;
    let mut tls_hits = 0u64;
    let mut global_hits = 0u64;
    let mut tls_writes = 0u64;
    let mut tls_evictions = 0u64;
    let mut counter = 0u64;

    for &op in ops {
        match op {
            Op::Put(k) => {
                global.put(k);
                let tidx = (mix64(k) as usize) & (TLS_CAP - 1);
                if tls[tidx] == Some(k) {
                    // keep consistent
                }
            }
            Op::Get(k) => {
                reads += 1;
                counter += 1;
                let tidx = (mix64(k) as usize) & (TLS_CAP - 1);
                if !matches!(mode, TlsMode::NoTls) && tls[tidx] == Some(k) {
                    tls_hits += 1;
                    continue;
                }
                // Check global
                let was_visited = {
                    let s1 = ((mix64(k) >> 16) as usize) & (global.sets - 1);
                    let base = s1 * global.ways;
                    let mut v = false;
                    for w in 0..global.ways {
                        let sl = global.slots[base + w];
                        if sl.occ && sl.key == k {
                            v = sl.score > 0;
                            break;
                        }
                    }
                    v
                };
                if global.get(k) {
                    global_hits += 1;
                    let should_promote = match mode {
                        TlsMode::AlwaysPromote => true,
                        TlsMode::PromoteIfVisited => was_visited,
                        TlsMode::Prob1In8 => (counter & 7) == 0,
                        TlsMode::NoTls => false,
                    };
                    if should_promote {
                        if tls[tidx].is_some() && tls[tidx] != Some(k) {
                            tls_evictions += 1;
                        }
                        tls[tidx] = Some(k);
                        tls_writes += 1;
                    }
                }
            }
        }
    }

    let mode_str = match mode {
        TlsMode::AlwaysPromote => "always_promote_v5",
        TlsMode::PromoteIfVisited => "promote_if_already_visited",
        TlsMode::Prob1In8 => "prob_1_in_8",
        TlsMode::NoTls => "no_tls",
    };

    TlsRow {
        workload,
        mode: mode_str,
        tls_hit_pct: tls_hits as f64 * 100.0 / reads.max(1) as f64,
        global_hit_pct: global_hits as f64 * 100.0 / reads.max(1) as f64,
        total_hit_pct: (tls_hits + global_hits) as f64 * 100.0 / reads.max(1) as f64,
        tls_overwrite_rate_pct: if tls_writes == 0 {
            0.0
        } else {
            tls_evictions as f64 * 100.0 / tls_writes as f64
        },
    }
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
    let tr_zipf95 = gen_zipf_95_5(1_200_000);
    let tr_zipf99 = gen_zipf_s1_99_1(1_000_000);
    let tr_churn = gen_churn_50_50(1_000_000);

    let configs: &[(&'static str, fn(usize) -> Box<dyn SimCache>)] = &[
        ("v5_clock1_init1_4way", |cap| Box::new(SetAssocSim::new(cap, 4, false, PolicyKind::Clock1Init1))),
        ("clock1_init1_8way", |cap| Box::new(SetAssocSim::new(cap, 8, false, PolicyKind::Clock1Init1))),
        ("clock1_init1_16way", |cap| Box::new(SetAssocSim::new(cap, 16, false, PolicyKind::Clock1Init1))),
        ("clock1_init1_2choice_4way", |cap| Box::new(SetAssocSim::new(cap, 4, true, PolicyKind::Clock1Init1))),
        ("sieve_clock1_init0_4way", |cap| Box::new(SetAssocSim::new(cap, 4, false, PolicyKind::Clock1Init0))),
        ("sieve_clock1_init0_8way", |cap| Box::new(SetAssocSim::new(cap, 8, false, PolicyKind::Clock1Init0))),
        ("sieve_clock1_init0_16way", |cap| Box::new(SetAssocSim::new(cap, 16, false, PolicyKind::Clock1Init0))),
        ("sieve_clock1_init0_2choice_4way", |cap| Box::new(SetAssocSim::new(cap, 4, true, PolicyKind::Clock1Init0))),
        ("clock2bit_init0_4way", |cap| Box::new(SetAssocSim::new(cap, 4, false, PolicyKind::Clock2BitInit0))),
        ("clock2bit_init0_8way", |cap| Box::new(SetAssocSim::new(cap, 8, false, PolicyKind::Clock2BitInit0))),
        ("clock2bit_init0_2choice_4way", |cap| Box::new(SetAssocSim::new(cap, 4, true, PolicyKind::Clock2BitInit0))),
        ("clock2bit_init1_8way", |cap| Box::new(SetAssocSim::new(cap, 8, false, PolicyKind::Clock2BitInit1))),
        ("s3fifo_ref", |cap| Box::new(S3FifoSim::new(cap))),
    ];

    println!("=== Eviction Policy & Associativity Hit-Rate / Scan-Survival Matrix ===");
    let mut rows = Vec::with_capacity(configs.len());
    for &(name, ctor) in configs {
        let mut s_z95 = ctor(32_768);
        let z95 = eval_trace(&mut *s_z95, &tr_zipf95);
        let mut s_z99 = ctor(32_768);
        let z99 = eval_trace(&mut *s_z99, &tr_zipf99);
        let mut s_ch = ctor(65_536);
        let ch = eval_trace(&mut *s_ch, &tr_churn);
        let mut s_sc = ctor(16_384);
        let sc = eval_scan_8x(&mut *s_sc);
        println!(
            "  {:<30} | z95/5={:6.2}% | s1_99/1={:6.2}% | churn50={:6.2}% | scan8x_surv={:6.2}%",
            name, z95, z99, ch, sc
        );
        rows.push(HitrateRow {
            config: name,
            zipf_95_5_pct: z95,
            zipf_s1_99_1_pct: z99,
            churn_50_50_pct: ch,
            scan_8x_survival_pct: sc,
        });
    }

    println!("=== 512-Slot TLS Promotion Policy (8-Way Global SIEVE) ===");
    let mut tls_rows = Vec::new();
    for (wlabel, trace, cap) in [
        ("zipf_95_5", &tr_zipf95[..], 32_768usize),
        ("churn_50_50", &tr_churn[..], 65_536usize),
    ] {
        for mode in [
            TlsMode::AlwaysPromote,
            TlsMode::PromoteIfVisited,
            TlsMode::Prob1In8,
            TlsMode::NoTls,
        ] {
            let r = run_tls_sim(wlabel, trace, cap, mode);
            println!(
                "  {:<12} {:<26} | tls_hit={:6.2}% global_hit={:6.2}% total={:6.2}% | overwrite={:6.2}%",
                r.workload,
                r.mode,
                r.tls_hit_pct,
                r.global_hit_pct,
                r.total_hit_pct,
                r.tls_overwrite_rate_pct
            );
            tls_rows.push(r);
        }
    }

    if let Some(path) = json_path {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let mut j = String::new();
        j.push_str("{\n  \"eviction_matrix\": [\n");
        for (i, r) in rows.iter().enumerate() {
            let comma = if i + 1 < rows.len() { "," } else { "" };
            j.push_str(&format!(
                "    {{\"config\": \"{}\", \"zipf_95_5_pct\": {:.3}, \"zipf_s1_99_1_pct\": {:.3}, \"churn_50_50_pct\": {:.3}, \"scan_8x_survival_pct\": {:.3}}}{}\n",
                r.config,
                r.zipf_95_5_pct,
                r.zipf_s1_99_1_pct,
                r.churn_50_50_pct,
                r.scan_8x_survival_pct,
                comma
            ));
        }
        j.push_str("  ],\n  \"tls_promotion\": [\n");
        for (i, r) in tls_rows.iter().enumerate() {
            let comma = if i + 1 < tls_rows.len() { "," } else { "" };
            j.push_str(&format!(
                "    {{\"workload\": \"{}\", \"mode\": \"{}\", \"tls_hit_pct\": {:.3}, \"global_hit_pct\": {:.3}, \"total_hit_pct\": {:.3}, \"tls_overwrite_rate_pct\": {:.3}}}{}\n",
                r.workload,
                r.mode,
                r.tls_hit_pct,
                r.global_hit_pct,
                r.total_hit_pct,
                r.tls_overwrite_rate_pct,
                comma
            ));
        }
        j.push_str("  ]\n}\n");
        fs::write(&path, j).unwrap();
        println!("Wrote JSON -> {}", path.display());
    }
}
