# DualCache-FF v6.0.0 (Zero-Heuristic Deterministic Engine)

**Zero-heuristic, single-copy, hardware-affinity concurrent cache built strictly with `#![forbid(unsafe_code)]`, Pure-`Init` Lean 4 proofs, and `no_std_tool`.**

DualCache-FF v6.0.0 builds on the v5 deterministic single-copy engine (read-silent 1-bit per-set SIEVE/CLOCK, hard pin refcounts, priority-monotone admission guards, exact Belady MIN lookahead, version-validated L1 TLS, RadixAttention prefix tree, 2-level timer wheel, and cold-tier codecs) with Apple Silicon M1 first-principles v6 upgrades:
- **O(1) Thread-Local Slab Recycling (`LocalSlabPool<256, 256>` + `RetiredRing<256>` + `active_mask` QSBR + 32-slot contiguous chunk bump)**: Eliminates full-slab `reclaim_scan` and `free_head` CAS storms, boosting 4T 50R/50W write churn **6.9x–9.0x** (`114–118 Mops/s`) while shrinking P99.9 tail latency **49x–58x** (`1.0 µs`) and cutting default slab headroom from `2.0x` to `1.25x` (`163,840` slots).
- **Safe Bit-Parallel SWAR `tags: AtomicU64` + SIEVE (`initial_visited = false`) + 2nd-Hit TLS Promotion**: `CacheSet` packs 4×16-bit (`WAYS <= 4`) or 8×8-bit (`WAYS == 8`) non-zero SWAR tags in a single atomic `u64` to skip non-matching ways without reading `TaggedSlab`; `EntryControl::standard()` uses SIEVE (`initial_visited = false`) with 2nd-hit TLS promotion (`promote` only when `was_visited` was already `true`).
- **Zero-Atomic Hot Counters, Zero-Clone `get_with`, Pre-Check Rejection & Lock-Free Daemon Wakeup**: Per-thread non-atomic `u64` counters flushed every 256 ops / `Drop` / `flush_stats()`, `DualCacheFF::get_with(&key, &handle, |&V| R)` zero-clone reads, strict-priority pre-check before allocation (`0` alloc / `0` retire on rejected scan bursts), lock-free `TaggedSlab<Thread, 32>` daemon unpark without `Mutex::try_lock`, and 16-shard tenant-isolated `RadixKvCache` with reduced-alloc `longest_prefix_match_into`.

```
Reader Thread
  │
  ├─► [1] TLS L1 (TlsCache, direct-mapped, 0 atomics, O(1) epoch + set_version checked)
  │        ├─ get() / get_with(): exact per-set version validation (2nd-hit TLS promotion)
  │        └─ get_snapshot():     zero-set-touch L1 read for immutable content-addressed keys
  │
  └─► [2] Shared Single-Copy Associative Table (SetTable<SETS, WAYS>, SWAR tags: AtomicU64)
           └─ SlotMeta (64-bit): tag[16] | visited[1] | prio[7] | pin[16] | lookahead_dist[24]
                ├─ Read-Silent 1-bit SIEVE/CLOCK: initial_visited=false, 0 writes on steady reads
                ├─ Hard Pin Refcount (pin > 0): mathematically non-evictable
                ├─ Strict Priority Pre-Check: cold bursts (prio=0) rejected with 0 alloc/0 retire
                └─ Exact Belady MIN Lookahead: furthest next_use_dist evicted first
                     │
                     ▼
            TaggedSlab (1.25x headroom + LocalSlabPool<256, 256> / RetiredRing<256> + active_mask QSBR)
                     │
  ┌──────────────────┼──────────────────────┬──────────────────────────┐
  ▼                  ▼                      ▼                          ▼
[radix]        [timer_wheel]          [cold_tier]                [daemon]
RadixKvCache   FixedTimerWheel        BitPackedU64Page           Lock-free
(16-shard      TimerWheel             LosslessFloatPage/32       TaggedSlab<Thread>
per-tenant     TtlDualCache           QuantizedKvPage INT4/INT8  unpark + deadline
RwLock + LPM)  (gen-tagged tokens)    ColdTierStore              (0 idle wakeups)
```

## Extension Modules (Radix, Timer Wheel & Cold Tier)

1. **Multi-Tenant Prefix-Tree KV-Cache (`src/radix.rs`)**:
   - Unconditional `#![no_std]` primitives: `can_evict_node`, `attach_child_ref`, `detach_child_ref`, `attach_pin`, `detach_pin`, `RadixNodeId`, `RadixNode`.
   - `alloc`: `PrefixMatch`, `RadixPrefixTree` with longest-prefix matching (`longest_prefix_match`), parent-child refcounting (`child_refs > 0` prevents ancestor eviction while descendants stay resident), and leaf-to-root release (`release_branch_leaf_to_root`, `evict_unpinned_leaves`).
   - `std`: Concurrent `RadixKvCache` / `DefaultRadixKvCache` backed by `PrefixKvCache` (`SharedPrefix` pinning, `Decode` lookahead, `PrefillBurst` ephemeral scan guard, `match_and_pin_prefix`).
2. **2-Level Hierarchical Hashed Timer Wheel & TTL Cache (`src/timer_wheel.rs`)**:
   - Unconditional `#![no_std]` primitives: `DEFAULT_L0_BUCKETS` (`64`), `DEFAULT_L1_BUCKETS` (`64`), `is_deadline_eligible`, `is_token_generation_live`, `TimerToken`, and zero-alloc `FixedTimerWheel<T, SLOTS, L0, L1>` using `no_std_tool::CachePadded`.
   - `alloc`: `WheelToken`, `TimerWheel` (O(1) L0/L1 `u64` bitmaps + `BTreeMap` overflow beyond `4,096` ticks), and concurrent `TtlDualCache` / `TtlTlsHandle` / `TtlValue` with zero-atomic lazy expiry on TLS reads plus active `sweep_expired`.
   - Deadline-aware `src/daemon.rs`: `CacheDaemon::spawn_with_timeout` (`thread::park_timeout` when a deadline is armed, `thread::park()` when `None` for `0.0` idle wakeups/sec) and `CacheDaemon::unpark_after`.
3. **Cold-Tier Lossless & Quantized Codecs (`src/cold_tier.rs`)**:
   - Unconditional `#![no_std]` math helpers: `minimal_bit_width`, `bit_packed_byte_len`, `slice_min_max_u64`, `frame_of_reference_width`, `unpack_u64_from_bytes`, `QuantBits` (`Int4`, `Int8`), `abs_f32`, `slice_max_abs_f32`, `quantize_scale`, `round_nearest_ties_away_i32`, `quantize_scalar_sym`, `dequantize_scalar_sym`, `quantize_error_bound`.
   - `alloc`: `BitPackedU64Page` (Frame-of-Reference + minimal `bit_width` with O(1) `get`), `LosslessFloatPage` / `LosslessFloat32Page` (bit-exact IEEE-754 Gorilla XOR compression), `QuantizedKvPage` (INT4 nibble-packed & INT8 symmetric quantization bounded by `scale / 2`), `ColdPage`, `ColdValue` (`KvInt4PageData`, `KvInt8PageData`), `ColdTierStats`, and `ColdTierStore`.

## Formal Guarantees (Pure-`Init` Lean 4.36.0)

Compiles under `-DwarningAsError=true` with `leanchecker DualCache` passing (`0 sorry`, `0 axiom`, `0 native_decide`).

- **[`DualCache/Theory.lean`](DualCache/Theory.lean)** (`namespace DualCache.Theory`):
  - Sentinels & `SlotMeta` 64-bit bit-packing: `installing_ne_empty`, `installing_is_sentinel`, `tagOf_packMeta`, `visitedOf_packMeta`, `prioOf_packMeta`, `pinOf_packMeta`, `distOf_packMeta`
  - Read-silent 1-bit CLOCK/SIEVE invariants: `markVisited_read_silent`, `markVisited_idempotent`, `markVisited_preserves_pin`, `markVisited_preserves_prio`
  - v6 SIEVE, 2nd-hit TLS promotion, strict-priority pre-check, & SWAR lane soundness: `standardControl_unvisited`, `onGlobalHit_first_access_sets_visited_no_tls`, `onGlobalHit_second_access_promotes_tls_silent`, `onGlobalHit_preserves_pin_and_prio`, `selectVictim_strict_priority_rejected`, `selectVictim_sieve_prefers_unvisited`, `swarTag_bounds`, `swarTag_nonzero`, `swarLaneGet_set_self`, `swarLaneSet_preserves_other`
  - Set indexing & candidate bounds: `indexedSlots_go_mem`, `indexedSlots_mem`, `rotateList_mem`, `mem_rotateList`, `minPrioAux_le_init`, `minPrioAux_le_mem`, `minPrioAux_attained`, `maxDistPick_mem`, `maxDistPick_ge_init`, `maxDistPick_ge_mem`, `clockFindUnvisited_spec`, `selectFromCandidates_mem`
  - Victim selection guarantees: `selectVictim_all_pinned_none`, `selectVictim_invariants`, `selectVictim_never_evicts_pinned`, `selectVictim_priority_monotone`, `selectVictim_strict_priority_guard`, `selectVictim_terminates_unpinned`, `selectVictim_belady_optimal`
- **[`DualCache/V5Theorems.lean`](DualCache/V5Theorems.lean)** (`namespace DualCache.V5`):
  - Radix pinning: `parent_non_evictable_while_child_active`, `evictable_implies_leaf_and_unpinned`, `pinned_non_evictable`, `detach_to_zero_unpinned_restores_evictability`
  - Hierarchical timer wheel: `wheel_never_fires_early`, `wheel_eligible_at_deadline`, `stale_token_inert_after_cancel`, `stale_gen_never_fires`
  - Cold-tier codecs & quantization: `for_offset_roundtrip`, `xor64_involutive`, `xor_nat_involutive`, `quantErrorBound`, `quantRound_le_qmax`

- **`#![no_std]` + `#![forbid(unsafe_code)]`**: Zero raw pointers; passes `--no-default-features`, `--features alloc`, `--all-features`, `--target x86_64-apple-darwin --all-features`, and `--target wasm32-unknown-unknown` (`no_std` & `alloc`).
- **Miri & Static Audits**:
  - Multi-seed Miri (`MIRIFLAGS='-Zmiri-seed=1|42|1337' cargo +nightly miri test --all-features`): **`38/38` integration tests pass** across `cache_suite` (`8`), `cold_tier_suite` (`6`), `kv_prefix_suite` (`5`), `radix_suite` (`7`), and `timer_suite` (`12`) with 0 UB, 0 leaks, and 0 data races.
  - `Auditor v2.0.0` (`auditor scan --bugs --strict`): **`PROVED=7 VIOLATION=0`**, `findings=0`.
  - `INFO` Lean Proof-DAG distillation: `110` decls (`108` live, `2` dead), `64,006` DAG nodes (**`58.32x`** tree sharing), `alpha` MDL **`55,866.91 B`**; cross-repo `INFO` ecosystem audit verified `0` multi-repo logic clone clusters.

## Apple Silicon M1 Benchmarks (`--release`)

### 1. Head-to-Head Competitor Benchmark (`examples/competitor_bench.rs`)

Measured via `cargo run --release --example competitor_bench`:

**(a) Concurrent Zipf Read-Heavy (`95%` read / `5%` insert, `cap = 32,768`, `keyspace = 65,536`, `1,500,000` ops/thread)**

| Threads | Engine | Throughput | Hit Rate | P50 | P99 | P99.9 |
|---:|---|---:|---:|---:|---:|---:|
| 1T | `DualCacheFF (inline)` | 35.30 Mops/s | 94.24% | 42 ns | 125 ns | 167 ns |
| 1T | `DualCacheFF (event-daemon)` | 42.83 Mops/s | 94.24% | 42 ns | 84 ns | 125 ns |
| 1T | `moka::sync::Cache` | 10.27 Mops/s | 97.48% | 83 ns | 458 ns | 542 ns |
| 1T | `quick_cache::sync::Cache` | **77.24 Mops/s** | 97.47% | **41 ns** | **42 ns** | **84 ns** |
| 1T | `RwLock<HashMap>` (unbounded) | 53.04 Mops/s | 97.56% | 42 ns | 84 ns | **84 ns** |
| 4T | `DualCacheFF (inline)` | 146.37 Mops/s | 96.22% | **42 ns** | **167 ns** | **250 ns** |
| 4T | `DualCacheFF (event-daemon)` | **146.50 Mops/s** | 96.22% | **42 ns** | **167 ns** | 708 ns |
| 4T | `moka::sync::Cache` | 11.62 Mops/s | 97.49% | 250 ns | 2,667 ns | 18,500 ns |
| 4T | `quick_cache::sync::Cache` | 110.03 Mops/s | 97.49% | **42 ns** | 208 ns | 417 ns |
| 4T | `RwLock<HashMap>` (unbounded) | 22.90 Mops/s | 97.76% | **42 ns** | 5,875 ns | 37,250 ns |
| 8T | `DualCacheFF (inline)` | **145.76 Mops/s** | 96.55% | **42 ns** | **459 ns** | 2,917 ns |
| 8T | `DualCacheFF (event-daemon)` | 144.61 Mops/s | 96.54% | **42 ns** | **459 ns** | 1,750 ns |
| 8T | `moka::sync::Cache` | 8.10 Mops/s | 97.49% | 500 ns | 9,250 ns | 30,584 ns |
| 8T | `quick_cache::sync::Cache` | 70.16 Mops/s | 97.50% | 125 ns | 583 ns | **1,416 ns** |
| 8T | `RwLock<HashMap>` (unbounded) | 12.05 Mops/s | 97.99% | 84 ns | 33,166 ns | 83,209 ns |

**(b) Heavy Write Churn (`50R / 50W`, `4T`, `cap = 65,536`, `keyspace = 200,000`, `500,000` ops/thread)**

| Engine | Throughput | Hit Rate | P50 | P99 | P99.9 |
|---|---:|---:|---:|---:|---:|
| `DualCacheFF (inline)` | 114.32 Mops/s | 31.02% | **42 ns** | **125 ns** | 1,083 ns |
| `DualCacheFF (event-daemon)` | **116.75 Mops/s** | 31.02% | **42 ns** | **125 ns** | **1,000 ns** |
| `moka::sync::Cache` | 5.13 Mops/s | 31.57% | 416 ns | 7,833 ns | 84,834 ns |
| `quick_cache::sync::Cache` | 49.36 Mops/s | 31.59% | 83 ns | 458 ns | 5,125 ns |
| `RwLock<HashMap>` (unbounded) | 16.48 Mops/s | 80.16% | 83 ns | 8,875 ns | 25,333 ns |

**(c) Scan Resistance / Burst Pollution (`cap = 16,384`, `hot = 4,096`, `cold_scan = 131,072` = `8x` capacity)**

| Engine | Hot Key Survival | Scan Burst Throughput |
|---|---:|---:|
| `DualCacheFF (Priority Guard)` | **100.00%** (`4,070/4,070` pre-scan resident) | 25.37 Mops/s |
| `DualCacheFF (1-bit CLOCK)` | 0.00% (`0/4,070`) | **29.27 Mops/s** |
| `moka::sync::Cache (W-TinyLFU)` | **100.00%** (`4,096/4,096`) | 2.49 Mops/s |
| `quick_cache::sync::Cache (S3-FIFO)` | **100.00%** (`4,096/4,096`) | 28.81 Mops/s |

**(d) DualCache-FF Primitives Showcase**

| Primitive / Benchmark | Measured Output |
|---|---|
| `RadixKvCache` (`4T` LPM, 4-block chain, 16 tenants) | **21.81 Mops/s** \| P50 `167 ns`, P99 `333 ns` \| `ancestor_non_evict = VERIFIED` |
| `TtlDualCache` (`4T` hot-read + active sweep) | **193.01 Mops/s** \| P50 `42 ns`, P99 `84 ns` \| `sweep(8,151) = 399.9 us` |
| `TimerWheel` (`10,000` timers, O(1) hierarchical wheel) | `sched = 6.1 ns/timer` \| `fire_sweep = 6.6 ns/timer` \| `idle_next = None` |
| `BitPackedU64Page` (`4,096` `u64` offsets) | **3.99x** (`32,768 -> 8,209 B`) \| roundtrip **2,395.1 MB/s** |
| `LosslessFloatPage` (`4,096` `f64` samples, bit-exact) | **7.09x** (`32,768 -> 4,621 B`) \| roundtrip **694.2 MB/s** |
| `QuantizedKvPage` INT8 (`4,096` `f32` KV activations) | **3.99x** (`16,384 -> 4,109 B`) \| roundtrip **789.1 MB/s** \| `max_err = 0.0138` |
| `QuantizedKvPage` INT4 (`4,096` `f32` KV activations) | **7.95x** (`16,384 -> 2,061 B`) \| roundtrip **718.1 MB/s** \| `max_err = 0.2500` |
| `ColdTierStore` (`64` INT4 demotes / `32` promotes) | `resident = 32 pages` \| **7.95x** \| **87.4%** space savings |

### 2. Core Concurrent Zipf & Churn (`examples/cache_bench.rs`)

Measured via `cargo run --release --example cache_bench` (`65,536` keyspace, `131,072`-slot `32,768 x 4` table, `2,000,000` ops/thread):

| Configuration | Throughput | Hit Rate | P50 | P99 | P99.9 | Wakeups |
|---|---:|---:|---:|---:|---:|---:|
| `RwLock<HashMap>` (1T) | **53.58 Mops/s** | — | — | — | — | — |
| `DualCacheFF` (1T, `inline`) | 43.63 Mops/s | 97.50% | 42 ns | 84 ns | 208 ns | 0 |
| `DualCacheFF` (1T, `event-daemon`) | 43.93 Mops/s | 97.50% | 42 ns | 84 ns | **125 ns** | 35 |
| `RwLock<HashMap>` (4T) | 28.96 Mops/s | — | — | — | — | — |
| `DualCacheFF` (4T, `inline`) | 140.84 Mops/s | 97.80% | 42 ns | 167 ns | 2,125 ns | 0 |
| `DualCacheFF` (4T, `event-daemon`) | **149.25 Mops/s** | 97.80% | 42 ns | **167 ns** | **541 ns** | 32 |
| `RwLock<HashMap>` (8T) | 13.82 Mops/s | — | — | — | — | — |
| `DualCacheFF` (8T, `inline`) | 144.88 Mops/s | 98.07% | 42 ns | 500 ns | **2,625 ns** | 0 |
| `DualCacheFF` (8T, `event-daemon`) | **147.83 Mops/s** | 98.07% | 42 ns | **459 ns** | 2,875 ns | 29 |

Heavy write churn (`50R/50W`, `200K` keyspace, `65,536`-slot `16,384 x 4` table, `4T`, `500,000` ops/thread):
- `inline`: **`116.46 Mops/s`** (P50 `42 ns`, P99 `125 ns`, P99.9 `1,083 ns`, `evict=624,286`, `reclaim=698,200`)
- `event-daemon`: **`118.10 Mops/s`** (P50 `42 ns`, P99 `125 ns`, P99.9 `1,042 ns`, `evict=624,306`, `reclaim=700,023`)
- `coop-driver`: **`115.08 Mops/s`** (P50 `42 ns`, P99 `459 ns`, P99.9 `542 ns`, `evict=624,318`, `reclaim=910,069`)
- Idle Power Test (`100 ms` parked): `wakeups_delta = 0` (`0.0 wakeups/sec when idle`)

### 3. Unified-Memory LLM Paged KV-Cache (`examples/llm_kv_bench.rs`)

Measured via `cargo run --release --example llm_kv_bench` (`16` tenants, `1,000,000` ops/thread):

**(a) Multi-Tenant Agent Shared-Prefix Zipfian Workload**

| Configuration | Throughput | Speedup vs `Mutex<LruCache>` | Hit Rate | P50 | P99 | P99.9 |
|---|---:|---:|---:|---:|---:|---:|
| `Mutex<LruCache>` (1T) | 18.52 Mops/s | 1.00x | 99.27% | 83 ns | 209 ns | 500 ns |
| `PrefixKvCache` (1T) | **23.43 Mops/s** | **1.26x** | 99.28% | **42 ns** | **125 ns** | **375 ns** |
| `Mutex<LruCache>` (4T) | 7.64 Mops/s | 1.00x | 99.41% | 83 ns | 13,708 ns | 34,083 ns |
| `PrefixKvCache` (4T) | **79.23 Mops/s** | **10.36x** | 99.41% | 83 ns | **167 ns** | **625 ns** |
| `Mutex<LruCache>` (8T) | 4.42 Mops/s | 1.00x | 99.54% | 84 ns | 49,125 ns | 106,625 ns |
| `PrefixKvCache` (8T) | **89.24 Mops/s** | **20.21x** | 99.55% | **83 ns** | **583 ns** | **2,959 ns** |

**(b) Zero-Heuristic Scan-Resistance (`65,536` cold `PrefillBurst` pages > `8,192` capacity)**

| Engine | SharedPrefix Preservation | Burst Survival (Decode) | Burst Throughput |
|---|---:|---:|---:|
| `PrefixKvCache` | **100.00%** (`1,024/1,024`) | **100.00%** (`1,023/1,023`) | **15.21 Mops/s** |
| `Mutex<LruCache>` | 0.00% (`0/1,024`) | 0.00% (`0/1,024`) | 12.35 Mops/s |

### 4. External Float64 & State-Machine Oracle ([`oracles/verify_dualcache_oracle.py`](oracles/verify_dualcache_oracle.py))

Verified `10,000` randomized bit-packing vectors, `20,000` randomized 4×16-bit & 8×8-bit SWAR tag vectors, SIEVE + 2nd-hit TLS promotion state transitions, `12,000` randomized 2/4/8-way victim selection invariants, and trace simulations (`fifo=0.5677`, `clock1bit=0.7300`, `strict_guard=0.7985`, `belady_min=0.7985`).

### 5. `INFO` Superposition LLM KV-Cache Compression ([`include/dc_kv_superpos.h`](include/dc_kv_superpos.h), [`csrc/dc_kv_superpos.c`](csrc/dc_kv_superpos.c))

Integrates `../INFO/build/libinfo.a` (`ISP1` exact dual-basis + combinatorial rank lossless packing, `ISC1` seeded FWHT-OMP residual codebook at `stages=2,4,8`) directly into `DualCache-FF` tensor-head storage pages (`dc_kv_packed_page_t`), keyed via `dc_kv_tenant_root_hash` + `dc_kv_extend_prefix_hash` and verified via `./build/dualcache_cli kv-superpos-bench` + 4 Pure-`Init` Lean 4 theorems in [`DualCache/V5Theorems.lean`](DualCache/V5Theorems.lean).

## Verification Gates

```sh
make verify-all
cargo check --target x86_64-apple-darwin --all-features
cargo check --target wasm32-unknown-unknown --no-default-features
cargo check --target wasm32-unknown-unknown --no-default-features --features alloc
cargo clippy --all-targets --all-features -- -D warnings
cargo +nightly miri test --all-features
cargo run --release --example competitor_bench
```
