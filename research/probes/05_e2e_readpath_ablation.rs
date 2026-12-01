#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::env;
use std::fs;
use std::hint::black_box;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering, fence};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

const MAX_THREADS: usize = 64;
const SENTINEL_IDX: u32 = u32::MAX;
const EMPTY_RAW: u64 = u64::MAX;
const INSTALLING_RAW: u64 = 0x0000_0000_FFFF_FFFF;
const VISITED_BIT: u64 = 1u64 << 16;

const ST_FREE: u64 = 0;
const ST_LIVE: u64 = 1;
const ST_RETIRED: u64 = 2;

const EPOCH_OFFLINE: u64 = 0;
const EPOCH_QUIESCENT: u64 = 1;
const EPOCH_INITIAL: u64 = 2;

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
const fn unpack_handle(raw: u64) -> Option<(u32, u32)> {
    let idx = raw as u32;
    if raw == EMPTY_RAW || idx == SENTINEL_IDX {
        None
    } else {
        Some(((raw >> 32) as u32, idx))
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

fn percentile_ns(sorted: &[u64], pct: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = ((sorted.len() as f64) * pct).min((sorted.len() - 1) as f64) as usize;
    sorted[idx]
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum StepKind {
    Step0V5Baseline,
    Step1LocalStats,
    Step2NoRefCellSingleVer,
    Step3Swar8Sieve2ndHitTls,
    Step4RetiredRingFullV6,
    Step4bSnapshotTlsFirst,
}

impl StepKind {
    fn label(self) -> &'static str {
        match self {
            Self::Step0V5Baseline => "step0_v5_baseline",
            Self::Step1LocalStats => "step1_local_stats",
            Self::Step2NoRefCellSingleVer => "step2_no_refcell_and_single_ver",
            Self::Step3Swar8Sieve2ndHitTls => "step3_swar8_sieve_2ndhit_tls",
            Self::Step4RetiredRingFullV6 => "step4_retired_ring_full_v6",
            Self::Step4bSnapshotTlsFirst => "step4b_snapshot_tls_first",
        }
    }

    fn use_local_stats(self) -> bool {
        !matches!(self, Self::Step0V5Baseline)
    }

    fn use_no_refcell_single_ver(self) -> bool {
        matches!(
            self,
            Self::Step2NoRefCellSingleVer
                | Self::Step3Swar8Sieve2ndHitTls
                | Self::Step4RetiredRingFullV6
                | Self::Step4bSnapshotTlsFirst
        )
    }

    fn use_swar8_sieve(self) -> bool {
        matches!(
            self,
            Self::Step3Swar8Sieve2ndHitTls
                | Self::Step4RetiredRingFullV6
                | Self::Step4bSnapshotTlsFirst
        )
    }

    fn use_retired_ring(self) -> bool {
        matches!(
            self,
            Self::Step4RetiredRingFullV6 | Self::Step4bSnapshotTlsFirst
        )
    }

    fn use_snapshot_tls(self) -> bool {
        matches!(self, Self::Step4bSnapshotTlsFirst)
    }
}

struct QsbrDomain {
    id: AtomicU64,
    global_epoch: CachePadded<AtomicU64>,
    active_mask: CachePadded<AtomicU64>,
    slots: Vec<CachePadded<AtomicU64>>,
}

impl QsbrDomain {
    fn new() -> Self {
        Self {
            id: AtomicU64::new(77),
            global_epoch: CachePadded::new(AtomicU64::new(EPOCH_INITIAL)),
            active_mask: CachePadded::new(AtomicU64::new(0)),
            slots: (0..MAX_THREADS)
                .map(|_| CachePadded::new(AtomicU64::new(EPOCH_OFFLINE)))
                .collect(),
        }
    }

    fn register(&self) -> usize {
        for (i, sl) in self.slots.iter().enumerate() {
            if sl
                .0
                .compare_exchange(
                    EPOCH_OFFLINE,
                    EPOCH_QUIESCENT,
                    Ordering::AcqRel,
                    Ordering::Relaxed,
                )
                .is_ok()
            {
                self.active_mask.0.fetch_or(1u64 << i, Ordering::Release);
                return i;
            }
        }
        panic!("too many threads");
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
    fn advance_epoch(&self) -> u64 {
        self.global_epoch.0.fetch_add(1, Ordering::SeqCst) + 1
    }

    #[inline(always)]
    fn current_epoch(&self) -> u64 {
        self.global_epoch.0.load(Ordering::SeqCst)
    }

    fn min_active_epoch(&self, masked: bool) -> u64 {
        fence(Ordering::SeqCst);
        let cur = self.global_epoch.0.load(Ordering::SeqCst);
        let mut min_p = cur.saturating_add(1);
        if masked {
            let mut mask = self.active_mask.0.load(Ordering::Acquire);
            while mask != 0 {
                let idx = mask.trailing_zeros() as usize;
                mask &= mask - 1;
                let e = self.slots[idx].0.load(Ordering::SeqCst);
                if e >= EPOCH_INITIAL && e < min_p {
                    min_p = e;
                }
            }
        } else {
            for sl in &self.slots {
                let e = sl.0.load(Ordering::SeqCst);
                if e >= EPOCH_INITIAL && e < min_p {
                    min_p = e;
                }
            }
        }
        min_p
    }
}

struct SlabSlot {
    state: AtomicU64,
    next_free: AtomicU32,
    retired_epoch: AtomicU64,
    hash: AtomicU64,
    key: AtomicU64,
    val: AtomicU64,
}

impl SlabSlot {
    fn new() -> Self {
        Self {
            state: AtomicU64::new(pack_state(0, ST_FREE)),
            next_free: AtomicU32::new(SENTINEL_IDX),
            retired_epoch: AtomicU64::new(0),
            hash: AtomicU64::new(0),
            key: AtomicU64::new(0),
            val: AtomicU64::new(0),
        }
    }
}

struct Slab {
    domain_id: AtomicU64,
    n: usize,
    bump: CachePadded<AtomicU32>,
    free_head: CachePadded<AtomicU64>,
    reclaim_cursor: CachePadded<AtomicU32>,
    slots: Vec<SlabSlot>,
}

impl Slab {
    fn new(n: usize) -> Self {
        let mut slots = Vec::with_capacity(n);
        for _ in 0..n {
            slots.push(SlabSlot::new());
        }
        Self {
            domain_id: AtomicU64::new(77),
            n,
            bump: CachePadded::new(AtomicU32::new(0)),
            free_head: CachePadded::new(AtomicU64::new(pack_head(0, SENTINEL_IDX))),
            reclaim_cursor: CachePadded::new(AtomicU32::new(0)),
            slots,
        }
    }

    fn pop_free_index(&self) -> Option<u32> {
        let mut head = self.free_head.0.load(Ordering::Acquire);
        loop {
            let (aba, idx) = unpack_head(head);
            if idx == SENTINEL_IDX {
                return None;
            }
            let next = self.slots[idx as usize].next_free.load(Ordering::Relaxed);
            let new_head = pack_head(aba.wrapping_add(1), next);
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

    fn push_free_index(&self, idx: u32) {
        let mut head = self.free_head.0.load(Ordering::Acquire);
        loop {
            let (aba, cur_idx) = unpack_head(head);
            self.slots[idx as usize]
                .next_free
                .store(cur_idx, Ordering::Relaxed);
            let new_head = pack_head(aba.wrapping_add(1), idx);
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

    fn bump_fresh(&self) -> Option<u32> {
        let mut cur = self.bump.0.load(Ordering::Relaxed);
        while (cur as usize) < self.n {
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

    fn bump_chunk(&self, chunk: usize, local: &mut Vec<u32>, max_cap: usize) -> Option<u32> {
        let mut cur = self.bump.0.load(Ordering::Relaxed);
        while (cur as usize) < self.n {
            let take = chunk.min(self.n - cur as usize).min(max_cap - local.len() + 1);
            let next = cur + take as u32;
            match self.bump.0.compare_exchange_weak(
                cur,
                next,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    for off in 1..take {
                        local.push(cur + off as u32);
                    }
                    return Some(cur);
                }
                Err(actual) => cur = actual,
            }
        }
        None
    }

    #[inline(always)]
    fn commit_slot(&self, idx: u32, hash: u64, key: u64, val: u64) -> u64 {
        let slot = &self.slots[idx as usize];
        let old_state = slot.state.load(Ordering::Acquire);
        let next_gen = unpack_gen(old_state).wrapping_add(1);
        slot.retired_epoch.store(u64::MAX, Ordering::Relaxed);
        slot.hash.store(hash, Ordering::Relaxed);
        slot.key.store(key, Ordering::Relaxed);
        slot.val.store(val, Ordering::Relaxed);
        slot.state
            .store(pack_state(next_gen, ST_LIVE), Ordering::Release);
        pack_handle(next_gen, idx)
    }

    #[inline(always)]
    fn get_kv(&self, raw: u64, hash: u64, key: u64, domain: Option<&QsbrDomain>) -> Option<u64> {
        if let Some(d) = domain {
            let d1 = d.id.load(Ordering::Acquire);
            let d2 = self.domain_id.load(Ordering::Acquire);
            if d1 == 0 || d1 != d2 {
                return None;
            }
        }
        let (gen_num, idx) = unpack_handle(raw)?;
        let slot = &self.slots[idx as usize];
        let st = slot.state.load(Ordering::Acquire);
        if unpack_status(st) == ST_LIVE
            && unpack_gen(st) == gen_num
            && slot.hash.load(Ordering::Relaxed) == hash
            && slot.key.load(Ordering::Relaxed) == key
        {
            Some(slot.val.load(Ordering::Relaxed))
        } else {
            None
        }
    }

    fn retire(&self, raw: u64, domain: &QsbrDomain) {
        if let Some((gen_num, idx)) = unpack_handle(raw) {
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
    }

    fn reclaim_scan(&self, domain: &QsbrDomain, budget: usize, masked: bool) -> usize {
        let limit = (self.bump.0.load(Ordering::Acquire) as usize).min(self.n);
        if limit == 0 || budget == 0 {
            return 0;
        }
        let safe_epoch = domain.min_active_epoch(masked);
        let steps = budget.min(limit);
        let start = self.reclaim_cursor.0.load(Ordering::Relaxed) as usize;
        let mut cursor = start % limit;
        let mut reclaimed = 0usize;
        for _ in 0..steps {
            let slot = &self.slots[cursor];
            let st = slot.state.load(Ordering::Acquire);
            if unpack_status(st) == ST_RETIRED {
                let ep = slot.retired_epoch.load(Ordering::Acquire);
                if ep < safe_epoch {
                    let gen_num = unpack_gen(st);
                    let next_free = pack_state(gen_num.wrapping_add(1), ST_FREE);
                    if slot
                        .state
                        .compare_exchange(st, next_free, Ordering::AcqRel, Ordering::Relaxed)
                        .is_ok()
                    {
                        self.push_free_index(cursor as u32);
                        reclaimed += 1;
                    }
                }
            }
            cursor += 1;
            if cursor == limit {
                cursor = 0;
            }
        }
        self.reclaim_cursor.0.store(cursor as u32, Ordering::Relaxed);
        reclaimed
    }
}

struct AosSlot {
    handle: AtomicU64,
    meta: AtomicU64,
}

impl AosSlot {
    fn new() -> Self {
        Self {
            handle: AtomicU64::new(EMPTY_RAW),
            meta: AtomicU64::new(0),
        }
    }
}

struct CacheSet<const W: usize> {
    tags: AtomicU64,
    slots: Vec<AosSlot>,
    hand: AtomicU8,
    version: AtomicU64,
}

impl<const W: usize> CacheSet<W> {
    fn new() -> Self {
        let mut slots = Vec::with_capacity(W);
        for _ in 0..W {
            slots.push(AosSlot::new());
        }
        Self {
            tags: AtomicU64::new(0),
            slots,
            hand: AtomicU8::new(0),
            version: AtomicU64::new(1),
        }
    }
}

#[derive(Copy, Clone)]
struct TlsSlot {
    hash: u64,
    epoch: u64,
    set_ver: u64,
    key: u64,
    val: u64,
    occ: bool,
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

struct WorkerState {
    qidx: usize,
    tls: Vec<TlsSlot>,
    local_free: Vec<u32>,
    ring: RetiredRing,
    inv_epoch: u64,
    op_count: u64,
    tls_hits: u64,
    global_hits: u64,
    misses: u64,
    inserts: u64,
    evictions: u64,
}

impl WorkerState {
    fn new(qidx: usize, tls_cap: usize) -> Self {
        Self {
            qidx,
            tls: vec![
                TlsSlot {
                    hash: 0,
                    epoch: 0,
                    set_ver: 0,
                    key: 0,
                    val: 0,
                    occ: false,
                };
                tls_cap
            ],
            local_free: Vec::with_capacity(256),
            ring: RetiredRing::new(256),
            inv_epoch: 1,
            op_count: 0,
            tls_hits: 0,
            global_hits: 0,
            misses: 0,
            inserts: 0,
            evictions: 0,
        }
    }
}

struct AtomicShard {
    tls_hits: AtomicU64,
    global_hits: AtomicU64,
    misses: AtomicU64,
}

struct AblationCache {
    step: StepKind,
    ways: usize,
    sets_mask: usize,
    tls_mask: usize,
    sets4: Vec<CachePadded<CacheSet<4>>>,
    sets8: Vec<CachePadded<CacheSet<8>>>,
    slab: Slab,
    domain: QsbrDomain,
    invalidate_epoch: CachePadded<AtomicU64>,
    inserts: CachePadded<AtomicU64>,
    evictions: CachePadded<AtomicU64>,
    shards: Vec<CachePadded<AtomicShard>>,
}

impl AblationCache {
    fn new(step: StepKind, cap: usize, slab_cap: usize, tls_cap: usize) -> Self {
        let ways = if step.use_swar8_sieve() { 8 } else { 4 };
        let num_sets = cap / ways;
        let sets4 = if ways == 4 {
            (0..num_sets).map(|_| CachePadded::new(CacheSet::new())).collect()
        } else {
            Vec::new()
        };
        let sets8 = if ways == 8 {
            (0..num_sets).map(|_| CachePadded::new(CacheSet::new())).collect()
        } else {
            Vec::new()
        };
        let shards = (0..MAX_THREADS)
            .map(|_| {
                CachePadded::new(AtomicShard {
                    tls_hits: AtomicU64::new(0),
                    global_hits: AtomicU64::new(0),
                    misses: AtomicU64::new(0),
                })
            })
            .collect();
        Self {
            step,
            ways,
            sets_mask: num_sets - 1,
            tls_mask: tls_cap - 1,
            sets4,
            sets8,
            slab: Slab::new(slab_cap),
            domain: QsbrDomain::new(),
            invalidate_epoch: CachePadded::new(AtomicU64::new(1)),
            inserts: CachePadded::new(AtomicU64::new(0)),
            evictions: CachePadded::new(AtomicU64::new(0)),
            shards,
        }
    }

    #[inline(always)]
    fn alloc_slot(&self, st: &mut WorkerState, hash: u64, key: u64, val: u64) -> Option<u64> {
        if self.step.use_retired_ring() {
            if st.ring.is_full() && self.drain_ring(st, true) == 0
                && let Some(item) = st.ring.pop_front()
            {
                let sl = &self.slab.slots[item.idx as usize];
                sl.retired_epoch.store(item.epoch, Ordering::Release);
                sl.state.store(pack_state(item.gen_num, ST_RETIRED), Ordering::Release);
            }
            if st.local_free.is_empty() {
                let _ = self.drain_ring(st, false);
            }
            let idx = if let Some(i) = st.local_free.pop() {
                i
            } else if let Some(i) = self.slab.pop_free_index() {
                for _ in 0..31 {
                    if st.local_free.len() >= 64 {
                        break;
                    }
                    if let Some(extra) = self.slab.pop_free_index() {
                        st.local_free.push(extra);
                    } else {
                        break;
                    }
                }
                i
            } else if let Some(i) = self.slab.bump_chunk(32, &mut st.local_free, 256) {
                i
            } else {
                let mut found = None;
                for attempt in 0..128 {
                    if self.drain_ring(st, true) > 0
                        && let Some(i) = st.local_free.pop()
                    {
                        found = Some(i);
                        break;
                    }
                    let _ = self.slab.reclaim_scan(&self.domain, 256, true);
                    if let Some(i) = self.slab.pop_free_index() {
                        found = Some(i);
                        break;
                    }
                    if attempt >= 8 {
                        thread::yield_now();
                    } else {
                        std::hint::spin_loop();
                    }
                }
                found?
            };
            Some(self.slab.commit_slot(idx, hash, key, val))
        } else {
            let pop_or_bump = |loc: &mut Vec<u32>| -> Option<u32> {
                if loc.is_empty() {
                    for _ in 0..16 {
                        if let Some(i) = self.slab.pop_free_index() {
                            loc.push(i);
                        } else {
                            break;
                        }
                    }
                }
                if let Some(i) = loc.pop() {
                    Some(i)
                } else {
                    self.slab.bump_fresh()
                }
            };
            if let Some(idx) = pop_or_bump(&mut st.local_free) {
                return Some(self.slab.commit_slot(idx, hash, key, val));
            }
            for attempt in 0..128 {
                let _ = self.domain.advance_epoch();
                let freed = self.slab.reclaim_scan(&self.domain, 512, false);
                if freed > 0
                    && let Some(idx) = pop_or_bump(&mut st.local_free)
                {
                    return Some(self.slab.commit_slot(idx, hash, key, val));
                }
                if attempt >= 8 {
                    thread::yield_now();
                } else {
                    std::hint::spin_loop();
                }
            }
            None
        }
    }

    fn drain_ring(&self, st: &mut WorkerState, force_adv: bool) -> usize {
        if force_adv {
            let _ = self.domain.advance_epoch();
        }
        let mut safe_ep = self.domain.min_active_epoch(true);
        if let Some(front) = st.ring.front()
            && front.epoch >= safe_ep
        {
            let _ = self.domain.advance_epoch();
            safe_ep = self.domain.min_active_epoch(true);
        }
        let mut cnt = 0usize;
        while let Some(front) = st.ring.front() {
            if front.epoch >= safe_ep {
                break;
            }
            let item = st.ring.pop_front().unwrap();
            let slot = &self.slab.slots[item.idx as usize];
            let next_free = pack_state(item.gen_num.wrapping_add(1), ST_FREE);
            slot.state.store(next_free, Ordering::Release);
            if st.local_free.len() < 256 {
                st.local_free.push(item.idx);
            } else {
                self.slab.push_free_index(item.idx);
            }
            cnt += 1;
        }
        cnt
    }

    #[inline(always)]
    fn retire_slot(&self, st: &mut WorkerState, raw: u64) {
        if self.step.use_retired_ring() {
            if let Some((gen_num, idx)) = unpack_handle(raw) {
                if st.ring.is_full() {
                    let _ = self.drain_ring(st, true);
                }
                if !st.ring.is_full() {
                    st.ring.push(RetiredItem {
                        idx,
                        gen_num,
                        epoch: self.domain.current_epoch(),
                    });
                    return;
                }
            }
        }
        self.slab.retire(raw, &self.domain);
    }

    #[inline(always)]
    fn maybe_reclaim_on_write(&self, st: &mut WorkerState) {
        if (st.op_count & 63) != 0 {
            return;
        }
        if self.step.use_retired_ring() {
            let _ = self.domain.advance_epoch();
            let _ = self.drain_ring(st, false);
        } else {
            let _ = self.domain.advance_epoch();
            let _ = self.slab.reclaim_scan(&self.domain, 256, false);
        }
    }

    #[inline(always)]
    fn get_inner(&self, key: u64, st: &mut WorkerState) -> Option<u64> {
        let hash = mix64(key);
        let inv_epoch = self.invalidate_epoch.0.load(Ordering::Acquire);
        st.inv_epoch = inv_epoch;
        st.op_count = st.op_count.wrapping_add(1);
        let tidx = (hash as usize) & self.tls_mask;
        let sidx = ((hash >> 16) as usize) & self.sets_mask;

        let set_ver = if self.step.use_snapshot_tls() {
            let tsl = &st.tls[tidx];
            if tsl.occ && tsl.epoch == inv_epoch && tsl.hash == hash && tsl.key == key {
                st.tls_hits += 1;
                return Some(tsl.val);
            }
            0
        } else if self.ways == 4 {
            let ver = self.sets4[sidx].0.version.load(Ordering::Acquire);
            let tsl = &st.tls[tidx];
            if tsl.occ
                && tsl.epoch == inv_epoch
                && tsl.set_ver == ver
                && tsl.hash == hash
                && tsl.key == key
            {
                if self.step.use_local_stats() {
                    st.tls_hits += 1;
                } else {
                    self.shards[st.qidx].0.tls_hits.fetch_add(1, Ordering::Relaxed);
                }
                return Some(tsl.val);
            }
            ver
        } else {
            let ver = self.sets8[sidx].0.version.load(Ordering::Acquire);
            let tsl = &st.tls[tidx];
            if tsl.occ
                && tsl.epoch == inv_epoch
                && tsl.set_ver == ver
                && tsl.hash == hash
                && tsl.key == key
            {
                st.tls_hits += 1;
                return Some(tsl.val);
            }
            ver
        };

        let domain_arg = if self.step.use_no_refcell_single_ver() {
            None
        } else {
            Some(&self.domain)
        };

        let mut hit_val: Option<(u64, u64, bool)> = None;
        self.domain.pin(st.qidx);
        if self.ways == 4 {
            let set = &self.sets4[sidx].0;
            let tag = (hash >> 48) as u16;
            for attempt in 0..4 {
                let ver = if attempt == 0 && !self.step.use_snapshot_tls() && self.step.use_no_refcell_single_ver() {
                    set_ver
                } else {
                    set.version.load(Ordering::Acquire)
                };
                let mut saw_inst = false;
                for slot in &set.slots {
                    let raw = slot.handle.load(Ordering::Acquire);
                    if raw == INSTALLING_RAW {
                        saw_inst = true;
                        continue;
                    }
                    if unpack_handle(raw).is_none() {
                        continue;
                    }
                    let meta = slot.meta.load(Ordering::Relaxed);
                    if (meta as u16) != tag {
                        continue;
                    }
                    if let Some(val) = self.slab.get_kv(raw, hash, key, domain_arg) {
                        let was_v = (meta & VISITED_BIT) != 0;
                        if !was_v {
                            slot.meta.fetch_or(VISITED_BIT, Ordering::Relaxed);
                        }
                        hit_val = Some((val, ver, true));
                        break;
                    }
                }
                if hit_val.is_some() {
                    break;
                }
                let ver_after = set.version.load(Ordering::Acquire);
                if !saw_inst && ver == ver_after {
                    break;
                }
            }
        } else {
            const LO: u64 = 0x7F7F_7F7F_7F7F_7F7F;
            const HI: u64 = 0x8080_8080_8080_8080;
            let set = &self.sets8[sidx].0;
            let t8 = ((hash >> 56) as u8).max(1) as u64;
            let pat = 0x0101_0101_0101_0101u64 * t8;
            for attempt in 0..4 {
                let ver = if attempt == 0 && !self.step.use_snapshot_tls() {
                    set_ver
                } else {
                    set.version.load(Ordering::Acquire)
                };
                let tags = set.tags.load(Ordering::Acquire);
                let x = tags ^ pat;
                let mut mask = !(((x & LO).wrapping_add(LO)) | x) & HI;
                let mut saw_inst = false;
                while mask != 0 {
                    let w = (mask.trailing_zeros() >> 3) as usize;
                    mask &= mask - 1;
                    let slot = &set.slots[w];
                    let raw = slot.handle.load(Ordering::Acquire);
                    if raw == INSTALLING_RAW {
                        saw_inst = true;
                        continue;
                    }
                    if unpack_handle(raw).is_none() {
                        continue;
                    }
                    let meta = slot.meta.load(Ordering::Relaxed);
                    if let Some(val) = self.slab.get_kv(raw, hash, key, domain_arg) {
                        let was_v = (meta & VISITED_BIT) != 0;
                        if !was_v {
                            slot.meta.fetch_or(VISITED_BIT, Ordering::Relaxed);
                        }
                        hit_val = Some((val, ver, was_v));
                        break;
                    }
                }
                if hit_val.is_some() {
                    break;
                }
                let ver_after = set.version.load(Ordering::Acquire);
                if !saw_inst && ver == ver_after {
                    break;
                }
            }
        }
        self.domain.unpin(st.qidx);

        if let Some((val, ver, promote_tls)) = hit_val {
            if self.step.use_local_stats() {
                st.global_hits += 1;
            } else {
                self.shards[st.qidx].0.global_hits.fetch_add(1, Ordering::Relaxed);
            }
            if !self.step.use_swar8_sieve() || promote_tls {
                st.tls[tidx] = TlsSlot {
                    hash,
                    epoch: inv_epoch,
                    set_ver: ver,
                    key,
                    val,
                    occ: true,
                };
            }
            Some(val)
        } else {
            if self.step.use_local_stats() {
                st.misses += 1;
            } else {
                self.shards[st.qidx].0.misses.fetch_add(1, Ordering::Relaxed);
            }
            None
        }
    }

    #[inline(always)]
    fn put_inner(&self, key: u64, val: u64, priority: u8, strict_prio: bool, st: &mut WorkerState) -> bool {
        let hash = mix64(key);
        let inv_epoch = self.invalidate_epoch.0.load(Ordering::Acquire);
        st.inv_epoch = inv_epoch;
        st.op_count = st.op_count.wrapping_add(1);
        let tidx = (hash as usize) & self.tls_mask;
        let sidx = ((hash >> 16) as usize) & self.sets_mask;

        // If step0-2 (precheck=false), mimic eager alloc before priority check
        let precheck_mode = self.step.use_swar8_sieve();
        let mut eager_raw: Option<u64> = if !precheck_mode {
            self.alloc_slot(st, hash, key, val)
        } else {
            None
        };
        if !precheck_mode && eager_raw.is_none() {
            return false;
        }

        let domain_arg = if self.step.use_no_refcell_single_ver() {
            None
        } else {
            Some(&self.domain)
        };

        let init_v = if self.step.use_swar8_sieve() { 0u64 } else { VISITED_BIT };
        let ok = if self.ways == 4 {
            let set = &self.sets4[sidx].0;
            let tag = (hash >> 48) as u16;
            let base_meta = (tag as u64) | init_v | ((priority as u64) << 17);
            let mut res = false;
            for _ in 0..32 {
                let mut raws = [EMPTY_RAW; 4];
                let mut metas = [0u64; 4];
                let mut match_w = None;
                let mut empty_w = None;
                let mut saw_inst = false;
                self.domain.pin(st.qidx);
                for (w, slot) in set.slots.iter().enumerate() {
                    let raw = slot.handle.load(Ordering::Acquire);
                    raws[w] = raw;
                    if raw == INSTALLING_RAW {
                        saw_inst = true;
                        continue;
                    }
                    if unpack_handle(raw).is_none() {
                        if empty_w.is_none() {
                            empty_w = Some(w);
                        }
                        continue;
                    }
                    let meta = slot.meta.load(Ordering::Acquire);
                    metas[w] = meta;
                    if (meta as u16) == tag && self.slab.get_kv(raw, hash, key, domain_arg).is_some() {
                        match_w = Some(w);
                        break;
                    }
                }
                self.domain.unpin(st.qidx);

                if let Some(w) = match_w {
                    let slot = &set.slots[w];
                    let old_raw = raws[w];
                    if slot.handle.compare_exchange(old_raw, INSTALLING_RAW, Ordering::SeqCst, Ordering::Relaxed).is_ok() {
                        let new_raw = eager_raw.take().unwrap_or_else(|| self.alloc_slot(st, hash, key, val).unwrap());
                        slot.meta.store(base_meta, Ordering::Relaxed);
                        slot.handle.store(new_raw, Ordering::Release);
                        set.version.fetch_add(1, Ordering::Release);
                        self.retire_slot(st, old_raw);
                        if self.step.use_local_stats() { st.inserts += 1; } else { self.inserts.0.fetch_add(1, Ordering::Relaxed); }
                        res = true;
                        break;
                    }
                    std::hint::spin_loop();
                    continue;
                }
                if saw_inst {
                    std::hint::spin_loop();
                    continue;
                }
                if let Some(w) = empty_w {
                    let slot = &set.slots[w];
                    if slot.handle.compare_exchange(EMPTY_RAW, INSTALLING_RAW, Ordering::SeqCst, Ordering::Relaxed).is_ok() {
                        let new_raw = eager_raw.take().unwrap_or_else(|| self.alloc_slot(st, hash, key, val).unwrap());
                        slot.meta.store(base_meta, Ordering::Relaxed);
                        slot.handle.store(new_raw, Ordering::Release);
                        set.version.fetch_add(1, Ordering::Release);
                        if self.step.use_local_stats() { st.inserts += 1; } else { self.inserts.0.fetch_add(1, Ordering::Relaxed); }
                        res = true;
                        break;
                    }
                    std::hint::spin_loop();
                    continue;
                }
                // Select victim
                let mut min_p = u8::MAX;
                for &m in &metas {
                    let p = ((m >> 17) & 0x7F) as u8;
                    if p < min_p {
                        min_p = p;
                    }
                }
                if strict_prio && min_p > priority {
                    break;
                }
                let start = (set.hand.load(Ordering::Relaxed) as usize) & 3;
                let mut clear_mask = 0u8;
                let mut vic = None;
                for step in 0..4 {
                    let w = (start + step) & 3;
                    let m = metas[w];
                    if ((m >> 17) & 0x7F) as u8 == min_p {
                        if (m & VISITED_BIT) == 0 {
                            vic = Some(w);
                            break;
                        }
                        clear_mask |= 1 << w;
                    }
                }
                let vic_w = vic.unwrap_or_else(|| {
                    for step in 0..4 {
                        let w = (start + step) & 3;
                        if ((metas[w] >> 17) & 0x7F) as u8 == min_p {
                            return w;
                        }
                    }
                    start
                });
                for w in 0..4 {
                    if (clear_mask & (1 << w)) != 0 {
                        set.slots[w].meta.fetch_and(!VISITED_BIT, Ordering::Relaxed);
                    }
                }
                let slot = &set.slots[vic_w];
                let old_raw = raws[vic_w];
                if slot.handle.compare_exchange(old_raw, INSTALLING_RAW, Ordering::SeqCst, Ordering::Relaxed).is_ok() {
                    let new_raw = eager_raw.take().unwrap_or_else(|| self.alloc_slot(st, hash, key, val).unwrap());
                    set.hand.store(((vic_w + 1) & 3) as u8, Ordering::Relaxed);
                    slot.meta.store(base_meta, Ordering::Relaxed);
                    slot.handle.store(new_raw, Ordering::Release);
                    set.version.fetch_add(1, Ordering::Release);
                    self.retire_slot(st, old_raw);
                    if self.step.use_local_stats() {
                        st.evictions += 1;
                        st.inserts += 1;
                    } else {
                        self.evictions.0.fetch_add(1, Ordering::Relaxed);
                        self.inserts.0.fetch_add(1, Ordering::Relaxed);
                    }
                    res = true;
                    break;
                }
            }
            if let Some(leftover) = eager_raw {
                self.retire_slot(st, leftover);
            }
            res
        } else {
            // 8-way SWAR
            let set = &self.sets8[sidx].0;
            let t8 = ((hash >> 56) as u8).max(1) as u64;
            let base_meta = ((hash >> 48) & 0xFFFF) | init_v | ((priority as u64) << 17);
            let mut res = false;
            for _ in 0..32 {
                let mut raws = [EMPTY_RAW; 8];
                let mut metas = [0u64; 8];
                let mut match_w = None;
                let mut empty_w = None;
                let mut saw_inst = false;
                self.domain.pin(st.qidx);
                for (w, slot) in set.slots.iter().enumerate() {
                    let raw = slot.handle.load(Ordering::Acquire);
                    raws[w] = raw;
                    if raw == INSTALLING_RAW {
                        saw_inst = true;
                        continue;
                    }
                    if unpack_handle(raw).is_none() {
                        if empty_w.is_none() {
                            empty_w = Some(w);
                        }
                        continue;
                    }
                    let meta = slot.meta.load(Ordering::Acquire);
                    metas[w] = meta;
                    if ((meta & 0xFFFF) == ((hash >> 48) & 0xFFFF))
                        && self.slab.get_kv(raw, hash, key, None).is_some()
                    {
                        match_w = Some(w);
                        break;
                    }
                }
                self.domain.unpin(st.qidx);

                if let Some(w) = match_w {
                    let slot = &set.slots[w];
                    let old_raw = raws[w];
                    if slot.handle.compare_exchange(old_raw, INSTALLING_RAW, Ordering::SeqCst, Ordering::Relaxed).is_ok() {
                        let new_raw = self.alloc_slot(st, hash, key, val).unwrap();
                        slot.meta.store(base_meta, Ordering::Relaxed);
                        let _ = set.tags.try_update(Ordering::Release, Ordering::Relaxed, |t| {
                            Some((t & !(0xFFu64 << (w * 8))) | (t8 << (w * 8)))
                        });
                        slot.handle.store(new_raw, Ordering::Release);
                        set.version.fetch_add(1, Ordering::Release);
                        self.retire_slot(st, old_raw);
                        st.inserts += 1;
                        res = true;
                        break;
                    }
                    std::hint::spin_loop();
                    continue;
                }
                if saw_inst {
                    std::hint::spin_loop();
                    continue;
                }
                if let Some(w) = empty_w {
                    let slot = &set.slots[w];
                    if slot.handle.compare_exchange(EMPTY_RAW, INSTALLING_RAW, Ordering::SeqCst, Ordering::Relaxed).is_ok() {
                        let new_raw = self.alloc_slot(st, hash, key, val).unwrap();
                        slot.meta.store(base_meta, Ordering::Relaxed);
                        let _ = set.tags.try_update(Ordering::Release, Ordering::Relaxed, |t| {
                            Some((t & !(0xFFu64 << (w * 8))) | (t8 << (w * 8)))
                        });
                        slot.handle.store(new_raw, Ordering::Release);
                        set.version.fetch_add(1, Ordering::Release);
                        st.inserts += 1;
                        res = true;
                        break;
                    }
                    std::hint::spin_loop();
                    continue;
                }
                let mut min_p = u8::MAX;
                for &m in &metas {
                    let p = ((m >> 17) & 0x7F) as u8;
                    if p < min_p {
                        min_p = p;
                    }
                }
                if strict_prio && min_p > priority {
                    break;
                }
                let start = (set.hand.load(Ordering::Relaxed) as usize) & 7;
                let mut clear_mask = 0u8;
                let mut vic = None;
                for step in 0..8 {
                    let w = (start + step) & 7;
                    let m = metas[w];
                    if ((m >> 17) & 0x7F) as u8 == min_p {
                        if (m & VISITED_BIT) == 0 {
                            vic = Some(w);
                            break;
                        }
                        clear_mask |= 1 << w;
                    }
                }
                let vic_w = vic.unwrap_or_else(|| {
                    for step in 0..8 {
                        let w = (start + step) & 7;
                        if ((metas[w] >> 17) & 0x7F) as u8 == min_p {
                            return w;
                        }
                    }
                    start
                });
                for w in 0..8 {
                    if (clear_mask & (1 << w)) != 0 {
                        set.slots[w].meta.fetch_and(!VISITED_BIT, Ordering::Relaxed);
                    }
                }
                let slot = &set.slots[vic_w];
                let old_raw = raws[vic_w];
                if slot.handle.compare_exchange(old_raw, INSTALLING_RAW, Ordering::SeqCst, Ordering::Relaxed).is_ok() {
                    let new_raw = self.alloc_slot(st, hash, key, val).unwrap();
                    set.hand.store(((vic_w + 1) & 7) as u8, Ordering::Relaxed);
                    slot.meta.store(base_meta, Ordering::Relaxed);
                    let _ = set.tags.try_update(Ordering::Release, Ordering::Relaxed, |t| {
                        Some((t & !(0xFFu64 << (vic_w * 8))) | (t8 << (vic_w * 8)))
                    });
                    slot.handle.store(new_raw, Ordering::Release);
                    set.version.fetch_add(1, Ordering::Release);
                    self.retire_slot(st, old_raw);
                    st.evictions += 1;
                    st.inserts += 1;
                    res = true;
                    break;
                }
            }
            res
        };

        if ok && !strict_prio && !self.step.use_swar8_sieve() {
            let ver = if self.ways == 4 {
                self.sets4[sidx].0.version.load(Ordering::Acquire)
            } else {
                self.sets8[sidx].0.version.load(Ordering::Acquire)
            };
            st.tls[tidx] = TlsSlot {
                hash,
                epoch: inv_epoch,
                set_ver: ver,
                key,
                val,
                occ: true,
            };
        } else if st.tls[tidx].occ && st.tls[tidx].key == key {
            st.tls[tidx].occ = false;
        }
        if ok || !precheck_mode {
            self.maybe_reclaim_on_write(st);
        }
        ok
    }
}

enum WorkerHandle {
    WithRefCell(RefCell<WorkerState>),
    Direct(WorkerState),
}

struct AblationRow {
    workload: &'static str,
    step: &'static str,
    threads: usize,
    mops: f64,
    metric_pct: f64, // hit_rate for zipf/churn, survival_pct for scan
    p50_ns: u64,
    p99_ns: u64,
    p999_ns: u64,
}

fn bench_zipf95(step: StepKind, threads: usize, ops_per_thread: usize) -> AblationRow {
    const CAP: usize = 32_768;
    const KEYSPACE: u64 = 65_536;
    const HOT_SET: u64 = KEYSPACE / 128;
    let cache = Arc::new(AblationCache::new(step, CAP, CAP * 2, 512));
    {
        let qidx = cache.domain.register();
        let mut ws = WorkerState::new(qidx, 512);
        for k in 0..(CAP as u64) {
            cache.put_inner(k, k.wrapping_mul(31), 1, false, &mut ws);
        }
        cache.domain.unregister(qidx);
    }

    let bar = Arc::new(Barrier::new(threads));
    let mut all_samples = Vec::with_capacity(threads * (ops_per_thread / 64 + 1));
    let mut total_reads = 0u64;
    let mut total_hits = 0u64;

    let start = Instant::now();
    thread::scope(|s| {
        let mut hs = Vec::with_capacity(threads);
        for tid in 0..threads {
            let c = Arc::clone(&cache);
            let b = Arc::clone(&bar);
            hs.push(s.spawn(move || {
                let qidx = c.domain.register();
                let mut wh = if c.step.use_no_refcell_single_ver() {
                    WorkerHandle::Direct(WorkerState::new(qidx, 512))
                } else {
                    WorkerHandle::WithRefCell(RefCell::new(WorkerState::new(qidx, 512)))
                };
                let mut rng = 0x517C_C1B7_2722_0A95u64
                    ^ ((tid as u64) + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
                let mut lats = Vec::with_capacity(ops_per_thread / 64 + 1);
                let mut reads = 0u64;
                let mut hits = 0u64;

                b.wait();
                for op in 0..ops_per_thread {
                    let r = xorshift64(&mut rng);
                    let p = r % 100;
                    let z = xorshift64(&mut rng);
                    let key = if p < 80 {
                        z % HOT_SET
                    } else if p < 95 {
                        z % (HOT_SET * 8).min(KEYSPACE)
                    } else {
                        z % KEYSPACE
                    };
                    let t0 = if (op & 63) == 0 {
                        Some(Instant::now())
                    } else {
                        None
                    };
                    if op % 20 == 0 {
                        match &mut wh {
                            WorkerHandle::WithRefCell(rc) => {
                                let mut g = rc.borrow_mut();
                                c.put_inner(key, key.wrapping_add(op as u64), 1, false, &mut g);
                            }
                            WorkerHandle::Direct(ws) => {
                                c.put_inner(key, key.wrapping_add(op as u64), 1, false, ws);
                            }
                        }
                    } else {
                        reads += 1;
                        let got = match &mut wh {
                            WorkerHandle::WithRefCell(rc) => {
                                let mut g = rc.borrow_mut();
                                c.get_inner(key, &mut g)
                            }
                            WorkerHandle::Direct(ws) => c.get_inner(key, ws),
                        };
                        if black_box(got).is_some() {
                            hits += 1;
                        }
                    }
                    if let Some(ts) = t0 {
                        lats.push(ts.elapsed().as_nanos() as u64);
                    }
                }
                c.domain.unregister(qidx);
                (reads, hits, lats)
            }));
        }
        for h in hs {
            let (r, hi, l) = h.join().unwrap();
            total_reads += r;
            total_hits += hi;
            all_samples.extend(l);
        }
    });
    let dt = start.elapsed();
    all_samples.sort_unstable();
    AblationRow {
        workload: "zipf_95_5",
        step: step.label(),
        threads,
        mops: (threads * ops_per_thread) as f64 / dt.as_secs_f64() / 1e6,
        metric_pct: total_hits as f64 * 100.0 / total_reads.max(1) as f64,
        p50_ns: percentile_ns(&all_samples, 0.50),
        p99_ns: percentile_ns(&all_samples, 0.99),
        p999_ns: percentile_ns(&all_samples, 0.999),
    }
}

fn bench_churn50(step: StepKind, threads: usize, ops_per_thread: usize) -> AblationRow {
    const CAP: usize = 65_536;
    const KEYSPACE: u64 = 200_000;
    let cache = Arc::new(AblationCache::new(step, CAP, CAP * 2, 256));
    let bar = Arc::new(Barrier::new(threads));
    let mut all_samples = Vec::with_capacity(threads * (ops_per_thread / 64 + 1));
    let mut total_reads = 0u64;
    let mut total_hits = 0u64;

    let start = Instant::now();
    thread::scope(|s| {
        let mut hs = Vec::with_capacity(threads);
        for tid in 0..threads {
            let c = Arc::clone(&cache);
            let b = Arc::clone(&bar);
            hs.push(s.spawn(move || {
                let qidx = c.domain.register();
                let mut wh = if c.step.use_no_refcell_single_ver() {
                    WorkerHandle::Direct(WorkerState::new(qidx, 256))
                } else {
                    WorkerHandle::WithRefCell(RefCell::new(WorkerState::new(qidx, 256)))
                };
                let mut rng = 0xDEADBEEF_CAFEBABEu64
                    ^ ((tid as u64) + 1).wrapping_mul(0x94D0_49BB_1331_11EB);
                let mut lats = Vec::with_capacity(ops_per_thread / 64 + 1);
                let mut reads = 0u64;
                let mut hits = 0u64;

                b.wait();
                for op in 0..ops_per_thread {
                    let key = xorshift64(&mut rng) % KEYSPACE;
                    let t0 = if (op & 63) == 0 {
                        Some(Instant::now())
                    } else {
                        None
                    };
                    if (op & 1) == 0 {
                        match &mut wh {
                            WorkerHandle::WithRefCell(rc) => {
                                let mut g = rc.borrow_mut();
                                c.put_inner(key, key, 1, false, &mut g);
                            }
                            WorkerHandle::Direct(ws) => {
                                c.put_inner(key, key, 1, false, ws);
                            }
                        }
                    } else {
                        reads += 1;
                        let got = match &mut wh {
                            WorkerHandle::WithRefCell(rc) => {
                                let mut g = rc.borrow_mut();
                                c.get_inner(key, &mut g)
                            }
                            WorkerHandle::Direct(ws) => c.get_inner(key, ws),
                        };
                        if black_box(got).is_some() {
                            hits += 1;
                        }
                    }
                    if let Some(ts) = t0 {
                        lats.push(ts.elapsed().as_nanos() as u64);
                    }
                }
                c.domain.unregister(qidx);
                (reads, hits, lats)
            }));
        }
        for h in hs {
            let (r, hi, l) = h.join().unwrap();
            total_reads += r;
            total_hits += hi;
            all_samples.extend(l);
        }
    });
    let dt = start.elapsed();
    all_samples.sort_unstable();
    AblationRow {
        workload: "churn_50_50",
        step: step.label(),
        threads,
        mops: (threads * ops_per_thread) as f64 / dt.as_secs_f64() / 1e6,
        metric_pct: total_hits as f64 * 100.0 / total_reads.max(1) as f64,
        p50_ns: percentile_ns(&all_samples, 0.50),
        p99_ns: percentile_ns(&all_samples, 0.99),
        p999_ns: percentile_ns(&all_samples, 0.999),
    }
}

fn bench_scan8x(step: StepKind) -> AblationRow {
    const CAP: usize = 16_384;
    const HOT: u64 = 4_096;
    const SCAN: u64 = 131_072;
    let cache = AblationCache::new(step, CAP, CAP * 2, 256);
    let qidx = cache.domain.register();
    let mut ws = WorkerState::new(qidx, 256);
    for k in 0..HOT {
        cache.put_inner(k, k * 7, 1, false, &mut ws);
    }
    for _ in 0..4 {
        for k in 0..HOT {
            black_box(cache.get_inner(k, &mut ws));
        }
    }
    let mut lats = Vec::with_capacity(SCAN as usize / 64 + 1);
    let t0 = Instant::now();
    for k in HOT..(HOT + SCAN) {
        let ts = if (k & 63) == 0 { Some(Instant::now()) } else { None };
        black_box(cache.put_inner(k, k, 0, true, &mut ws));
        if let Some(s) = ts {
            lats.push(s.elapsed().as_nanos() as u64);
        }
    }
    let dt = t0.elapsed();
    let mut survived = 0u64;
    for k in 0..HOT {
        if cache.get_inner(k, &mut ws).is_some() {
            survived += 1;
        }
    }
    cache.domain.unregister(qidx);
    lats.sort_unstable();
    let _: Duration = dt;
    AblationRow {
        workload: "scan_8x_strict_prio",
        step: step.label(),
        threads: 1,
        mops: SCAN as f64 / dt.as_secs_f64() / 1e6,
        metric_pct: survived as f64 * 100.0 / HOT as f64,
        p50_ns: percentile_ns(&lats, 0.50),
        p99_ns: percentile_ns(&lats, 0.99),
        p999_ns: percentile_ns(&lats, 0.999),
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

fn median3<F: FnMut() -> AblationRow>(mut f: F) -> AblationRow {
    let mut runs = vec![f(), f(), f()];
    runs.sort_by(|a, b| a.mops.total_cmp(&b.mops));
    runs.swap_remove(1)
}

fn main() {
    let json_path = parse_json_arg();
    let steps = [
        StepKind::Step0V5Baseline,
        StepKind::Step1LocalStats,
        StepKind::Step2NoRefCellSingleVer,
        StepKind::Step3Swar8Sieve2ndHitTls,
        StepKind::Step4RetiredRingFullV6,
        StepKind::Step4bSnapshotTlsFirst,
    ];

    let mut rows = Vec::new();
    println!("=== Causal Ablation Ladder: Zipf 95/5 (cap=32,768, keyspace=65,536, 1.5M ops/T, median of 3) ===");
    for &t in &[1usize, 4usize, 8usize] {
        for &st in &steps {
            let r = median3(|| bench_zipf95(st, t, 1_500_000));
            println!(
                "  {}T {:<32} | {:6.2} M/s | hit={:5.2}% | P50={:4}ns P99={:5}ns P99.9={:6}ns",
                r.threads, r.step, r.mops, r.metric_pct, r.p50_ns, r.p99_ns, r.p999_ns
            );
            rows.push(r);
        }
    }

    println!("=== Causal Ablation Ladder: Churn 50R/50W (4T, cap=65,536, keyspace=200k, 500k ops/T, median of 3) ===");
    for &st in &steps {
        let r = median3(|| bench_churn50(st, 4, 500_000));
        println!(
            "  {}T {:<32} | {:6.2} M/s | hit={:5.2}% | P50={:4}ns P99={:5}ns P99.9={:6}ns",
            r.threads, r.step, r.mops, r.metric_pct, r.p50_ns, r.p99_ns, r.p999_ns
        );
        rows.push(r);
    }

    println!("=== Causal Ablation Ladder: Scan 8x Strict Priority (1T, cap=16,384, scan=131,072, median of 3) ===");
    for &st in &steps {
        let r = median3(|| bench_scan8x(st));
        println!(
            "  {}T {:<32} | {:6.2} M/s | surv={:5.2}% | P50={:4}ns P99={:5}ns P99.9={:6}ns",
            r.threads, r.step, r.mops, r.metric_pct, r.p50_ns, r.p99_ns, r.p999_ns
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
                "    {{\"workload\": \"{}\", \"step\": \"{}\", \"threads\": {}, \"mops\": {:.2}, \"metric_pct\": {:.3}, \"p50_ns\": {}, \"p99_ns\": {}, \"p999_ns\": {}}}{}\n",
                r.workload,
                r.step,
                r.threads,
                r.mops,
                r.metric_pct,
                r.p50_ns,
                r.p99_ns,
                r.p999_ns,
                comma
            ));
        }
        j.push_str("  ]\n}\n");
        fs::write(&path, j).unwrap();
        println!("Wrote JSON -> {}", path.display());
    }
}
