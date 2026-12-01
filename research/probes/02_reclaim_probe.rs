#![forbid(unsafe_code)]

use std::env;
use std::fs;
use std::hint::black_box;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering, fence};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Instant;

const SENTINEL_IDX: u32 = u32::MAX;
const ST_FREE: u64 = 0;
const ST_LIVE: u64 = 1;
const ST_RETIRED: u64 = 2;
const EPOCH_OFFLINE: u64 = 0;
const EPOCH_QUIESCENT: u64 = 1;
const EPOCH_INITIAL: u64 = 2;
const MAX_THREADS: usize = 64;

#[repr(align(128))]
struct CachePadded<T>(T);

impl<T> CachePadded<T> {
    const fn new(v: T) -> Self {
        Self(v)
    }
}

#[inline(always)]
const fn pack_state(gen_num: u32, status: u64) -> u64 {
    ((gen_num as u64) << 2) | (status & 0x3)
}

#[inline(always)]
const fn unpack_gen(state: u64) -> u32 {
    (state >> 2) as u32
}

#[inline(always)]
const fn unpack_status(state: u64) -> u64 {
    state & 0x3
}

#[inline(always)]
const fn pack_head(aba: u32, idx: u32) -> u64 {
    ((aba as u64) << 32) | (idx as u64)
}

#[inline(always)]
const fn unpack_head(head: u64) -> (u32, u32) {
    ((head >> 32) as u32, head as u32)
}

#[inline(always)]
const fn pack_handle(gen_num: u32, idx: u32) -> u64 {
    ((gen_num as u64) << 32) | (idx as u64)
}

#[inline(always)]
const fn unpack_handle(raw: u64) -> (u32, u32) {
    ((raw >> 32) as u32, raw as u32)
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

struct QsbrDomain {
    global_epoch: CachePadded<AtomicU64>,
    active_mask: CachePadded<AtomicU64>,
    slots: Vec<CachePadded<AtomicU64>>,
}

impl QsbrDomain {
    fn new() -> Self {
        let slots = (0..MAX_THREADS)
            .map(|_| CachePadded::new(AtomicU64::new(EPOCH_OFFLINE)))
            .collect();
        Self {
            global_epoch: CachePadded::new(AtomicU64::new(EPOCH_INITIAL)),
            active_mask: CachePadded::new(AtomicU64::new(0)),
            slots,
        }
    }

    fn register(&self) -> usize {
        for (idx, slot) in self.slots.iter().enumerate() {
            if slot
                .0
                .compare_exchange(
                    EPOCH_OFFLINE,
                    EPOCH_QUIESCENT,
                    Ordering::AcqRel,
                    Ordering::Relaxed,
                )
                .is_ok()
            {
                self.active_mask.0.fetch_or(1u64 << idx, Ordering::Release);
                return idx;
            }
        }
        panic!("MAX_THREADS exceeded");
    }

    fn unregister(&self, idx: usize) {
        self.active_mask
            .0
            .fetch_and(!(1u64 << idx), Ordering::Release);
        self.slots[idx].0.store(EPOCH_OFFLINE, Ordering::Release);
    }

    #[inline(always)]
    fn pin(&self, idx: usize) {
        let ep = self.global_epoch.0.load(Ordering::Acquire);
        self.slots[idx].0.store(ep, Ordering::SeqCst);
    }

    #[inline(always)]
    fn unpin(&self, idx: usize) {
        self.slots[idx].0.store(EPOCH_QUIESCENT, Ordering::Release);
    }

    #[inline(always)]
    fn current_epoch(&self) -> u64 {
        self.global_epoch.0.load(Ordering::SeqCst)
    }

    #[inline(always)]
    fn advance_epoch(&self) -> u64 {
        self.global_epoch.0.fetch_add(1, Ordering::SeqCst) + 1
    }

    fn min_active_epoch_full(&self) -> u64 {
        fence(Ordering::SeqCst);
        let cur = self.global_epoch.0.load(Ordering::SeqCst);
        let mut min_pinned = cur.saturating_add(1);
        for slot in &self.slots {
            let e = slot.0.load(Ordering::SeqCst);
            if e >= EPOCH_INITIAL && e < min_pinned {
                min_pinned = e;
            }
        }
        min_pinned
    }

    fn min_active_epoch_masked(&self) -> u64 {
        fence(Ordering::SeqCst);
        let cur = self.global_epoch.0.load(Ordering::SeqCst);
        let mut mask = self.active_mask.0.load(Ordering::Acquire);
        let mut min_pinned = cur.saturating_add(1);
        while mask != 0 {
            let idx = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            let e = self.slots[idx].0.load(Ordering::SeqCst);
            if e >= EPOCH_INITIAL && e < min_pinned {
                min_pinned = e;
            }
        }
        min_pinned
    }
}

struct SlabSlot {
    state: AtomicU64,
    next_free: AtomicU32,
    retired_epoch: AtomicU64,
    payload: AtomicU64,
}

impl SlabSlot {
    fn new() -> Self {
        Self {
            state: AtomicU64::new(pack_state(0, ST_FREE)),
            next_free: AtomicU32::new(SENTINEL_IDX),
            retired_epoch: AtomicU64::new(0),
            payload: AtomicU64::new(0),
        }
    }
}

#[derive(Default)]
struct ThreadCounters {
    slots_scanned: u64,
    global_cas: u64,
    stall_retries: u64,
}

struct LocalStack {
    items: Vec<u32>,
    cap: usize,
}

impl LocalStack {
    fn new(cap: usize) -> Self {
        Self {
            items: Vec::with_capacity(cap),
            cap,
        }
    }
}

#[derive(Copy, Clone)]
struct RetiredItem {
    idx: u32,
    gen_num: u32,
    epoch: u64,
}

struct RetiredRing {
    buf: Vec<RetiredItem>,
    head: usize,
    len: usize,
    cap: usize,
}

impl RetiredRing {
    fn new(cap: usize) -> Self {
        Self {
            buf: vec![
                RetiredItem {
                    idx: 0,
                    gen_num: 0,
                    epoch: 0
                };
                cap
            ],
            head: 0,
            len: 0,
            cap,
        }
    }

    #[inline(always)]
    fn is_full(&self) -> bool {
        self.len == self.cap
    }

    #[inline(always)]
    fn push(&mut self, item: RetiredItem) {
        let tail = (self.head + self.len) % self.cap;
        self.buf[tail] = item;
        self.len += 1;
    }

    #[inline(always)]
    fn front(&self) -> Option<RetiredItem> {
        if self.len == 0 {
            None
        } else {
            Some(self.buf[self.head])
        }
    }

    #[inline(always)]
    fn pop_front(&mut self) -> Option<RetiredItem> {
        if self.len == 0 {
            return None;
        }
        let item = self.buf[self.head];
        self.head = (self.head + 1) % self.cap;
        self.len -= 1;
        Some(item)
    }
}

struct SlabModel {
    n: usize,
    bump: CachePadded<AtomicU32>,
    free_head: CachePadded<AtomicU64>,
    reclaim_cursor: CachePadded<AtomicU32>,
    slots: Vec<SlabSlot>,
    table: Vec<AtomicU64>,
}

impl SlabModel {
    fn new(n: usize, live_set: usize) -> Self {
        assert!(live_set < n);
        let mut slots = Vec::with_capacity(n);
        for _ in 0..n {
            slots.push(SlabSlot::new());
        }
        let mut table = Vec::with_capacity(live_set);
        for i in 0..live_set {
            slots[i].payload.store(i as u64, Ordering::Relaxed);
            slots[i].state.store(pack_state(1, ST_LIVE), Ordering::Relaxed);
            table.push(AtomicU64::new(pack_handle(1, i as u32)));
        }
        Self {
            n,
            bump: CachePadded::new(AtomicU32::new(live_set as u32)),
            free_head: CachePadded::new(AtomicU64::new(pack_head(0, SENTINEL_IDX))),
            reclaim_cursor: CachePadded::new(AtomicU32::new(0)),
            slots,
            table,
        }
    }

    fn pop_free_index(&self, stats: &mut ThreadCounters) -> Option<u32> {
        let mut head = self.free_head.0.load(Ordering::Acquire);
        loop {
            let (aba, idx) = unpack_head(head);
            if idx == SENTINEL_IDX {
                return None;
            }
            let next = self.slots[idx as usize].next_free.load(Ordering::Relaxed);
            let new_head = pack_head(aba.wrapping_add(1), next);
            stats.global_cas += 1;
            match self.free_head.0.compare_exchange_weak(
                head,
                new_head,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(idx),
                Err(actual) => head = actual,
            }
        }
    }

    fn push_free_index(&self, idx: u32, stats: &mut ThreadCounters) {
        let mut head = self.free_head.0.load(Ordering::Acquire);
        loop {
            let (aba, cur_idx) = unpack_head(head);
            self.slots[idx as usize]
                .next_free
                .store(cur_idx, Ordering::Relaxed);
            let new_head = pack_head(aba.wrapping_add(1), idx);
            stats.global_cas += 1;
            match self.free_head.0.compare_exchange_weak(
                head,
                new_head,
                Ordering::Release,
                Ordering::Acquire,
            ) {
                Ok(_) => return,
                Err(actual) => head = actual,
            }
        }
    }

    fn bump_fresh_single(&self, stats: &mut ThreadCounters) -> Option<u32> {
        let mut cur = self.bump.0.load(Ordering::Relaxed);
        while (cur as usize) < self.n {
            stats.global_cas += 1;
            match self.bump.0.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Some(cur),
                Err(actual) => cur = actual,
            }
        }
        None
    }

    fn bump_fresh_chunk(&self, max_chunk: usize, local: &mut LocalStack, stats: &mut ThreadCounters) -> Option<u32> {
        let mut cur = self.bump.0.load(Ordering::Relaxed);
        while (cur as usize) < self.n {
            let take = max_chunk.min(self.n - cur as usize).min(local.cap - local.items.len() + 1);
            let next = cur + take as u32;
            stats.global_cas += 1;
            match self.bump.0.compare_exchange_weak(
                cur,
                next,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    for offset in 1..take {
                        local.items.push(cur + offset as u32);
                    }
                    return Some(cur);
                }
                Err(actual) => cur = actual,
            }
        }
        None
    }

    #[inline(always)]
    fn commit_slot(&self, idx: u32, payload: u64) -> u64 {
        let slot = &self.slots[idx as usize];
        let old_state = slot.state.load(Ordering::Acquire);
        let next_gen = unpack_gen(old_state).wrapping_add(1);
        slot.retired_epoch.store(u64::MAX, Ordering::Relaxed);
        slot.payload.store(payload, Ordering::Relaxed);
        slot.state
            .store(pack_state(next_gen, ST_LIVE), Ordering::Release);
        pack_handle(next_gen, idx)
    }

    fn try_reclaim_at(&self, idx: usize, safe_epoch: u64, stats: &mut ThreadCounters) -> bool {
        let slot = &self.slots[idx];
        let st = slot.state.load(Ordering::Acquire);
        if unpack_status(st) != ST_RETIRED {
            return false;
        }
        let ep = slot.retired_epoch.load(Ordering::Acquire);
        if ep >= safe_epoch {
            return false;
        }
        let gen_num = unpack_gen(st);
        let next_free_state = pack_state(gen_num.wrapping_add(1), ST_FREE);
        if slot
            .state
            .compare_exchange(st, next_free_state, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
        {
            self.push_free_index(idx as u32, stats);
            true
        } else {
            false
        }
    }

    fn reclaim_scan(
        &self,
        domain: &QsbrDomain,
        budget: usize,
        use_masked: bool,
        stats: &mut ThreadCounters,
    ) -> usize {
        let limit = (self.bump.0.load(Ordering::Acquire) as usize).min(self.n);
        if limit == 0 || budget == 0 {
            return 0;
        }
        let safe_epoch = if use_masked {
            domain.min_active_epoch_masked()
        } else {
            domain.min_active_epoch_full()
        };
        let steps = budget.min(limit);
        let start = self.reclaim_cursor.0.load(Ordering::Relaxed) as usize;
        let mut cursor = start % limit;
        let mut reclaimed = 0usize;
        stats.slots_scanned += steps as u64;
        for _ in 0..steps {
            if self.try_reclaim_at(cursor, safe_epoch, stats) {
                reclaimed += 1;
            }
            cursor += 1;
            if cursor == limit {
                cursor = 0;
            }
        }
        self.reclaim_cursor.0.store(cursor as u32, Ordering::Relaxed);
        reclaimed
    }

    fn alloc_batched_scan(
        &self,
        payload: u64,
        local: &mut LocalStack,
        batch_refill: usize,
        domain: &QsbrDomain,
        use_masked: bool,
        stats: &mut ThreadCounters,
    ) -> Option<u64> {
        let try_pop_or_bump = |loc: &mut LocalStack, st: &mut ThreadCounters| -> Option<u32> {
            if loc.items.is_empty() {
                for _ in 0..batch_refill {
                    if let Some(idx) = self.pop_free_index(st) {
                        loc.items.push(idx);
                    } else {
                        break;
                    }
                }
            }
            if let Some(idx) = loc.items.pop() {
                Some(idx)
            } else {
                self.bump_fresh_single(st)
            }
        };

        if let Some(idx) = try_pop_or_bump(local, stats) {
            return Some(self.commit_slot(idx, payload));
        }

        for attempt in 0..128 {
            stats.stall_retries += 1;
            let _ = domain.advance_epoch();
            let freed = self.reclaim_scan(domain, 512, use_masked, stats);
            if freed > 0
                && let Some(idx) = try_pop_or_bump(local, stats)
            {
                return Some(self.commit_slot(idx, payload));
            }
            if attempt >= 8 {
                thread::yield_now();
            } else {
                std::hint::spin_loop();
            }
        }
        None
    }

    fn retire_scan_mark(&self, raw: u64, domain: &QsbrDomain) {
        let (gen_num, idx) = unpack_handle(raw);
        let slot = &self.slots[idx as usize];
        let expected = pack_state(gen_num, ST_LIVE);
        let retired = pack_state(gen_num, ST_RETIRED);
        if slot
            .state
            .compare_exchange(expected, retired, Ordering::SeqCst, Ordering::Relaxed)
            .is_ok()
        {
            slot.retired_epoch
                .store(domain.current_epoch(), Ordering::Release);
        }
    }

    fn drain_ring_direct(
        &self,
        domain: &QsbrDomain,
        ring: &mut RetiredRing,
        local: &mut LocalStack,
        stats: &mut ThreadCounters,
        force_advance: bool,
    ) -> usize {
        if force_advance {
            let _ = domain.advance_epoch();
        }
        let mut safe_epoch = domain.min_active_epoch_masked();
        if let Some(front) = ring.front()
            && front.epoch >= safe_epoch
        {
            let _ = domain.advance_epoch();
            safe_epoch = domain.min_active_epoch_masked();
        }
        let mut reclaimed = 0usize;
        while let Some(front) = ring.front() {
            if front.epoch >= safe_epoch {
                break;
            }
            let item = ring.pop_front().unwrap();
            let slot = &self.slots[item.idx as usize];
            let next_free = pack_state(item.gen_num.wrapping_add(1), ST_FREE);
            slot.state.store(next_free, Ordering::Release);
            if local.items.len() < local.cap {
                local.items.push(item.idx);
            } else {
                self.push_free_index(item.idx, stats);
            }
            reclaimed += 1;
        }
        reclaimed
    }
}

#[derive(Copy, Clone, Debug)]
enum ReclaimMode {
    V5BlindScanBatch16,
    V5ActiveMaskBatch64,
    V6RetiredRingDirectRecycle,
}

impl ReclaimMode {
    fn label(self) -> &'static str {
        match self {
            Self::V5BlindScanBatch16 => "v5_blind_scan_batch16",
            Self::V5ActiveMaskBatch64 => "v5_active_mask_batch64",
            Self::V6RetiredRingDirectRecycle => "v6_retired_ring_direct_recycle",
        }
    }
}

struct BenchRow {
    scenario: &'static str,
    mode: &'static str,
    threads: usize,
    n_slots: usize,
    live_set: usize,
    mops: f64,
    p50_ns: u64,
    p99_ns: u64,
    p999_ns: u64,
    slots_scanned_per_op: f64,
    global_cas_per_op: f64,
    stall_retries: u64,
}

fn run_reclaim_bench(
    scenario: &'static str,
    mode: ReclaimMode,
    threads: usize,
    n_slots: usize,
    live_set: usize,
    ops_per_thread: usize,
) -> BenchRow {
    let model = Arc::new(SlabModel::new(n_slots, live_set));
    let domain = Arc::new(QsbrDomain::new());
    let bar = Arc::new(Barrier::new(threads));

    let mut all_samples = Vec::with_capacity(threads * (ops_per_thread / 32 + 1));
    let mut total_stats = ThreadCounters::default();

    let start = Instant::now();
    thread::scope(|s| {
        let mut handles = Vec::with_capacity(threads);
        for tid in 0..threads {
            let m = Arc::clone(&model);
            let d = Arc::clone(&domain);
            let b = Arc::clone(&bar);
            handles.push(s.spawn(move || {
                let qidx = d.register();
                let mut rng = 0xD1B5_4A32_D192_ED03u64
                    ^ ((tid as u64) + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
                let mut local = LocalStack::new(256);
                let mut ring = RetiredRing::new(256);
                let mut stats = ThreadCounters::default();
                let mut lats = Vec::with_capacity(ops_per_thread / 32 + 1);

                b.wait();
                for op in 0..ops_per_thread {
                    let t0 = if (op & 31) == 0 {
                        Some(Instant::now())
                    } else {
                        None
                    };
                    let slot_idx = (xorshift64(&mut rng) as usize) % live_set;
                    match mode {
                        ReclaimMode::V5BlindScanBatch16 => {
                            let new_raw = m
                                .alloc_batched_scan(
                                    op as u64, &mut local, 16, &d, false, &mut stats,
                                )
                                .unwrap();
                            d.pin(qidx);
                            let old_raw = m.table[slot_idx].swap(new_raw, Ordering::AcqRel);
                            d.unpin(qidx);
                            m.retire_scan_mark(old_raw, &d);
                            if (op & 63) == 63 {
                                let _ = d.advance_epoch();
                                let _ = m.reclaim_scan(&d, 256, false, &mut stats);
                            }
                        }
                        ReclaimMode::V5ActiveMaskBatch64 => {
                            let new_raw = m
                                .alloc_batched_scan(
                                    op as u64, &mut local, 64, &d, true, &mut stats,
                                )
                                .unwrap();
                            d.pin(qidx);
                            let old_raw = m.table[slot_idx].swap(new_raw, Ordering::AcqRel);
                            d.unpin(qidx);
                            m.retire_scan_mark(old_raw, &d);
                            if (op & 63) == 63 {
                                let _ = d.advance_epoch();
                                let _ = m.reclaim_scan(&d, 256, true, &mut stats);
                            }
                        }
                        ReclaimMode::V6RetiredRingDirectRecycle => {
                            if ring.is_full() {
                                let drained = m.drain_ring_direct(&d, &mut ring, &mut local, &mut stats, true);
                                if drained == 0 {
                                    // Spill oldest entry via slab retire so slot stays trackable
                                    if let Some(old_item) = ring.pop_front() {
                                        let slot = &m.slots[old_item.idx as usize];
                                        slot.retired_epoch.store(old_item.epoch, Ordering::Release);
                                        slot.state.store(
                                            pack_state(old_item.gen_num, ST_RETIRED),
                                            Ordering::Release,
                                        );
                                    }
                                }
                            }
                            if local.items.is_empty() {
                                let _ = m.drain_ring_direct(&d, &mut ring, &mut local, &mut stats, false);
                            }
                            let idx = if let Some(i) = local.items.pop() {
                                i
                            } else if let Some(i) = m.pop_free_index(&mut stats) {
                                for _ in 0..31 {
                                    if local.items.len() >= 64 {
                                        break;
                                    }
                                    if let Some(extra) = m.pop_free_index(&mut stats) {
                                        local.items.push(extra);
                                    } else {
                                        break;
                                    }
                                }
                                i
                            } else if let Some(i) = m.bump_fresh_chunk(32, &mut local, &mut stats) {
                                i
                            } else {
                                let mut found = None;
                                for attempt in 0..128 {
                                    stats.stall_retries += 1;
                                    if m.drain_ring_direct(&d, &mut ring, &mut local, &mut stats, true) > 0
                                        && let Some(i) = local.items.pop()
                                    {
                                        found = Some(i);
                                        break;
                                    }
                                    let _ = m.reclaim_scan(&d, 256, true, &mut stats);
                                    if let Some(i) = m.pop_free_index(&mut stats) {
                                        found = Some(i);
                                        break;
                                    }
                                    if attempt >= 8 {
                                        thread::yield_now();
                                    } else {
                                        std::hint::spin_loop();
                                    }
                                }
                                found.unwrap()
                            };
                            let new_raw = m.commit_slot(idx, op as u64);
                            d.pin(qidx);
                            let old_raw = m.table[slot_idx].swap(new_raw, Ordering::AcqRel);
                            d.unpin(qidx);
                            let (old_gen, old_idx) = unpack_handle(old_raw);
                            ring.push(RetiredItem {
                                idx: old_idx,
                                gen_num: old_gen,
                                epoch: d.current_epoch(),
                            });
                            if (op & 63) == 63 {
                                let _ = d.advance_epoch();
                                let _ = m.drain_ring_direct(&d, &mut ring, &mut local, &mut stats, false);
                            }
                        }
                    }

                    if let Some(ts) = t0 {
                        lats.push(ts.elapsed().as_nanos() as u64);
                    }
                }
                d.unregister(qidx);
                (stats, lats)
            }));
        }
        for h in handles {
            let (st, lats) = h.join().unwrap();
            total_stats.slots_scanned += st.slots_scanned;
            total_stats.global_cas += st.global_cas;
            total_stats.stall_retries += st.stall_retries;
            all_samples.extend(lats);
        }
    });
    let elapsed = start.elapsed();
    all_samples.sort_unstable();
    let total_ops = (threads * ops_per_thread) as f64;
    black_box(&model.table[0]);

    BenchRow {
        scenario,
        mode: mode.label(),
        threads,
        n_slots,
        live_set,
        mops: total_ops / elapsed.as_secs_f64() / 1e6,
        p50_ns: percentile_ns(&all_samples, 0.50),
        p99_ns: percentile_ns(&all_samples, 0.99),
        p999_ns: percentile_ns(&all_samples, 0.999),
        slots_scanned_per_op: total_stats.slots_scanned as f64 / total_ops,
        global_cas_per_op: total_stats.global_cas as f64 / total_ops,
        stall_retries: total_stats.stall_retries,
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

fn median_reclaim_bench(
    scenario: &'static str,
    mode: ReclaimMode,
    threads: usize,
    n_slots: usize,
    live_set: usize,
    ops_per_thread: usize,
) -> BenchRow {
    let mut runs = Vec::with_capacity(3);
    for _ in 0..3 {
        runs.push(run_reclaim_bench(
            scenario,
            mode,
            threads,
            n_slots,
            live_set,
            ops_per_thread,
        ));
    }
    runs.sort_by(|a, b| a.mops.total_cmp(&b.mops));
    runs.swap_remove(1)
}

fn main() {
    let json_path = parse_json_arg();
    let mut rows = Vec::new();

    println!("=== Standard Headroom: N=131,072, live=65,536 (2.0x), 500k ops/thread (median of 3) ===");
    for &t in &[1usize, 4usize, 8usize] {
        for mode in [
            ReclaimMode::V5BlindScanBatch16,
            ReclaimMode::V5ActiveMaskBatch64,
            ReclaimMode::V6RetiredRingDirectRecycle,
        ] {
            let r = median_reclaim_bench("standard_2x", mode, t, 131_072, 65_536, 500_000);
            println!(
                "  {}T {:<30} | {:6.2} M/s | P50={:4}ns P99={:5}ns P99.9={:6}ns | scan/op={:5.2} cas/op={:4.2} stalls={}",
                r.threads,
                r.mode,
                r.mops,
                r.p50_ns,
                r.p99_ns,
                r.p999_ns,
                r.slots_scanned_per_op,
                r.global_cas_per_op,
                r.stall_retries
            );
            rows.push(r);
        }
    }

    println!("=== Tight Headroom Stress: 4T, N=81,920, live=65,536 (1.25x), 400k ops/thread (median of 3) ===");
    for mode in [
        ReclaimMode::V5BlindScanBatch16,
        ReclaimMode::V5ActiveMaskBatch64,
        ReclaimMode::V6RetiredRingDirectRecycle,
    ] {
        let r = median_reclaim_bench("tight_1_25x", mode, 4, 81_920, 65_536, 400_000);
        println!(
            "  {}T {:<30} | {:6.2} M/s | P50={:4}ns P99={:5}ns P99.9={:6}ns | scan/op={:5.2} cas/op={:4.2} stalls={}",
            r.threads,
            r.mode,
            r.mops,
            r.p50_ns,
            r.p99_ns,
            r.p999_ns,
            r.slots_scanned_per_op,
            r.global_cas_per_op,
            r.stall_retries
        );
        rows.push(r);
    }

    if let Some(path) = json_path {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let mut j = String::new();
        j.push_str("{\n  \"results\": [\n");
        for (i, r) in rows.iter().enumerate() {
            let comma = if i + 1 < rows.len() { "," } else { "" };
            j.push_str(&format!(
                "    {{\"scenario\": \"{}\", \"mode\": \"{}\", \"threads\": {}, \"n_slots\": {}, \"live_set\": {}, \"mops\": {:.2}, \"p50_ns\": {}, \"p99_ns\": {}, \"p999_ns\": {}, \"slots_scanned_per_op\": {:.3}, \"global_cas_per_op\": {:.3}, \"stall_retries\": {}}}{}\n",
                r.scenario,
                r.mode,
                r.threads,
                r.n_slots,
                r.live_set,
                r.mops,
                r.p50_ns,
                r.p99_ns,
                r.p999_ns,
                r.slots_scanned_per_op,
                r.global_cas_per_op,
                r.stall_retries,
                comma
            ));
        }
        j.push_str("  ]\n}\n");
        fs::write(&path, j).unwrap();
        println!("Wrote JSON -> {}", path.display());
    }
}
