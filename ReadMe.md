# DualCache-FF v4 (Zero-Heuristic Deterministic Engine)

**Zero-heuristic, single-copy, hardware-affinity concurrent cache built strictly with `#![forbid(unsafe_code)]`, Pure-`Init` Lean 4 proofs, and `no_std_tool`.**

DualCache-FF v4 removes all ad-hoc heuristic promotion thresholds (`PackedBlackjack` `4/16/256`), decaying approximate-LFU counters, duplicate `T0/T1/T2` copies, blind periodic TLS expiry masks (`TLS_REFRESH_MASK`), and saturating Bloom filters—replacing them with **deterministic structural primitives**:

```
Reader Thread
  │
  ├─► [1] TLS L1 (TlsCache, direct-mapped, 0 atomics, O(1) epoch + set_version checked)
  │        ├─ get():          exact per-set version validation (0 stale cross-thread reads)
  │        └─ get_snapshot(): zero-set-touch L1 read for immutable content-addressed keys
  │
  └─► [2] Shared Single-Copy Associative Table (SetTable<SETS, WAYS>, 128B CachePadded sets)
           └─ SlotMeta (64-bit): tag[16] | visited[1] | prio[7] | pin[16] | lookahead_dist[24]
                ├─ Read-Silent 1-bit CLOCK/SIEVE: steady-state hot reads perform 0 writes
                ├─ Hard Pin Refcount (pin > 0): mathematically non-evictable
                ├─ Strict Priority Guard: cold bursts (prio=0) cannot evict warm/hot classes
                └─ Exact Belady MIN Lookahead: furthest next_use_dist evicted first
                     │
                     ▼
            TaggedSlab (ABA generation tags + LocalBatch<16> + QsbrDomain reclamation)
```

## Key Guarantees (Proved in [`DualCache/Theory.lean`](DualCache/Theory.lean))

- **Pure-`Init` Lean 4.36.0**: Compiles under `-DwarningAsError=true` with `leanchecker DualCache` passing (`0 sorry`, `0 axiom`, `0 escape hatches`):
  - Exact 64-bit `SlotMeta` bit-packing roundtrips & field isolation under `markVisited`
  - Read-silent idempotence (`visitedOf m = true -> markVisited m = m`)
  - Hard pin non-eviction (`selectVictim_never_evicts_pinned`, `selectVictim_all_pinned_none`)
  - Priority monotonicity & strict scan guard (`selectVictim_priority_monotone`, `selectVictim_strict_priority_guard`)
  - Bounded unpinned termination (`selectVictim_terminates_unpinned`)
  - Exact Belady MIN optimality (`selectVictim_belady_optimal`)
- **`#![no_std]` + `#![forbid(unsafe_code)]`**: Zero raw pointers; passes bare-metal `--no-default-features`, `--features alloc`, and `wasm32-unknown-unknown`.

## Apple Silicon M1 Benchmarks (`--release`)

### 1. Core Concurrent Zipf Workload (`examples/cache_bench.rs`)

Workload: Zipf-like skew (`65,536` keyspace, `95% read / 5% insert`, `2,000,000` ops/thread), comparing **v3.0.0 (3-tier heuristic)** vs **v4.0.0 (Zero-Heuristic Single-Copy)**:

| Configuration | v3.0.0 Mops/s | v4.0.0 Mops/s | Delta | v4 Hit Rate | v4 P50 | v4 P99 | v4 P99.9 |
|---|---:|---:|---:|---:|---:|---:|---:|
| `RwLock<HashMap>` (1T) | 29.36 | 33.37 | baseline | — | — | — | — |
| `DualCacheFF` (1T, `inline`) | 44.31 | **45.32** | +2.3% | 97.50% | 42 ns | 208 ns | 250 ns |
| `DualCacheFF` (1T, `event-daemon`) | 45.82 | **50.15** | **+9.4%** | 97.50% | **41 ns** | **83 ns** | **84 ns** |
| `RwLock<HashMap>` (4T) | 28.11 | 29.47 | baseline | — | — | — | — |
| `DualCacheFF` (4T, `inline`) | 109.14 | **134.91** | **+23.6%** | 97.79% | 42 ns | 292 ns | 1,167 ns |
| `DualCacheFF` (4T, `event-daemon`) | 129.89 | **142.30** | **+9.6%** | 97.79% | 42 ns | **209 ns** | **459 ns** |
| `RwLock<HashMap>` (8T) | 13.99 | 13.79 | baseline | — | — | — | — |
| `DualCacheFF` (8T, `inline`) | 95.30 | **103.98** | **+9.1%** | 98.06% | 42 ns | 916 ns | 16,333 ns |
| `DualCacheFF` (8T, `event-daemon`) | 96.39 | **106.13** | **+10.1%** | 98.07% | 42 ns | 916 ns | 13,750 ns |

Heavy write churn (`50R/50W`, `200K > 64K` cap, 4T): `coop-driver` achieves `16.11 Mops/s` (P50 `84 ns`), `event-daemon` `15.35 Mops/s` (P50 `84 ns`, `0.0 wakeups/sec` when idle).

### 2. Unified-Memory LLM Paged KV-Cache (`src/kv_prefix.rs`, `examples/llm_kv_bench.rs`)

Merged into a single-copy `PrefixKvCache` (`EntryControl::pinned(2)` for `SharedPrefix`, `EntryControl::standard()`/`with_lookahead` for `Decode`, `EntryControl::ephemeral()` for `PrefillBurst`):

**(a) Multi-Tenant Agent Shared-Prefix Zipfian Workload** (`16` tenants, `1,000,000` ops/thread):

| Configuration | Throughput | Speedup vs `Mutex<LRU>` | Hit Rate | P50 | P99 | P99.9 |
|---|---:|---:|---:|---:|---:|---:|
| `Mutex<LruCache>` (1T) | 13.08 Mops/s | 1.00x | 99.27% | 84 ns | 250 ns | 916 ns |
| `PrefixKvCache v4` (1T) | **23.80 Mops/s** | **1.82x** | **99.28%** | **42 ns** | 250 ns | **292 ns** |
| `Mutex<LruCache>` (4T) | 7.90 Mops/s | 1.00x | 99.41% | 83 ns | 12,541 ns | 43,500 ns |
| `PrefixKvCache v4` (4T) | **82.89 Mops/s** | **10.49x** | **99.41%** | **42 ns** | **333 ns** | **375 ns** |
| `Mutex<LruCache>` (8T) | 4.24 Mops/s | 1.00x | 99.54% | 84 ns | 49,958 ns | 109,833 ns |
| `PrefixKvCache v4` (8T) | **87.30 Mops/s** | **20.60x** | **99.54%** | **83 ns** | **917 ns** | **3,666 ns** |

**(b) Zero-Heuristic Scan-Resistance** (`65,536` cold `PrefillBurst` pages = `8x` capacity):

| Engine | SharedPrefix Preservation | Burst Survival (Decode) | Burst Throughput |
|---|---:|---:|---:|
| `PrefixKvCache v4` | **100.00%** (`1024/1024`) | **100.00%** (`1023/1023`) | **13.00 Mops/s** |
| `Mutex<LruCache>` | 0.00% (`0/1024`) | 0.00% (`0/1024`) | 11.57 Mops/s |

### 3. External Float64 & State-Machine Oracle (`oracles/verify_dualcache_oracle.py`)

Verified `10,000` randomized bit-packing vectors, `12,000` randomized 2/4/8-way victim selection invariants, and trace simulations (`fifo=0.5677`, `clock1bit=0.7300`, `strict_guard=0.7985`, `belady_min=0.7985`).

## Verification Gates

```sh
make verify-all
cargo check --target wasm32-unknown-unknown --no-default-features
```
