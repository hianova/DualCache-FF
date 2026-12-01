# DualCache-FF v5.0.0 (Zero-Heuristic Deterministic Engine)

**Zero-heuristic, single-copy, hardware-affinity concurrent cache built strictly with `#![forbid(unsafe_code)]`, Pure-`Init` Lean 4 proofs, and `no_std_tool`.**

DualCache-FF v5.0.0 extends the v4 deterministic single-copy engine (read-silent 1-bit per-set CLOCK/SIEVE, hard pin refcounts, priority-monotone admission guards, exact Belady MIN lookahead, and version-validated L1 TLS) with three `#![no_std]` + `#![forbid(unsafe_code)]` v5 modules and deadline-aware background daemon support:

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
                     │
  ┌──────────────────┼──────────────────────┬──────────────────────────┐
  ▼                  ▼                      ▼                          ▼
[radix]        [timer_wheel]          [cold_tier]                [daemon]
RadixKvCache   FixedTimerWheel        BitPackedU64Page           CacheDaemon::
RadixPrefix    TimerWheel             LosslessFloatPage/32       spawn_with_timeout
Tree (LPM +    TtlDualCache           QuantizedKvPage INT4/INT8  & unpark_after
ancestor pin)  (gen-tagged tokens)    ColdTierStore              (0 idle wakeups)
```

## v5.0.0 Modules

1. **Multi-Tenant Prefix-Tree KV-Cache ([`src/radix.rs`](src/radix.rs))**:
   - Unconditional `#![no_std]` primitives: `can_evict_node`, `attach_child_ref`, `detach_child_ref`, `attach_pin`, `detach_pin`, `RadixNodeId`, `RadixNode`.
   - `alloc`: `PrefixMatch`, `RadixPrefixTree` with longest-prefix matching (`longest_prefix_match`), parent-child refcounting (`child_refs > 0` prevents ancestor eviction while descendants stay resident), and leaf-to-root release (`release_branch_leaf_to_root`, `evict_unpinned_leaves`).
   - `std`: Concurrent `RadixKvCache` / `DefaultRadixKvCache` backed by `PrefixKvCache` (`SharedPrefix` pinning, `Decode` lookahead, `PrefillBurst` ephemeral scan guard, `match_and_pin_prefix`).
2. **2-Level Hierarchical Hashed Timer Wheel & TTL Cache ([`src/timer_wheel.rs`](src/timer_wheel.rs))**:
   - Unconditional `#![no_std]` primitives: `DEFAULT_L0_BUCKETS` (`64`), `DEFAULT_L1_BUCKETS` (`64`), `is_deadline_eligible`, `is_token_generation_live`, `TimerToken`, and zero-alloc `FixedTimerWheel<T, SLOTS, L0, L1>` using `no_std_tool::CachePadded`.
   - `alloc`: `WheelToken`, `TimerWheel` (O(1) L0/L1 `u64` bitmaps + `BTreeMap` overflow beyond `4,096` ticks), and concurrent `TtlDualCache` / `TtlTlsHandle` / `TtlValue` with zero-atomic lazy expiry on TLS reads plus active `sweep_expired`.
   - Deadline-aware [`src/daemon.rs`](src/daemon.rs): `CacheDaemon::spawn_with_timeout` (`thread::park_timeout` when a deadline is armed, `thread::park()` when `None` for `0.0` idle wakeups/sec) and `CacheDaemon::unpark_after`.
3. **Cold-Tier Lossless & Quantized Codecs ([`src/cold_tier.rs`](src/cold_tier.rs))**:
   - Unconditional `#![no_std]` math helpers: `minimal_bit_width`, `bit_packed_byte_len`, `slice_min_max_u64`, `frame_of_reference_width`, `unpack_u64_from_bytes`, `QuantBits` (`Int4`, `Int8`), `abs_f32`, `slice_max_abs_f32`, `quantize_scale`, `round_nearest_ties_away_i32`, `quantize_scalar_sym`, `dequantize_scalar_sym`, `quantize_error_bound`.
   - `alloc`: `BitPackedU64Page` (Frame-of-Reference + minimal `bit_width` with O(1) `get`), `LosslessFloatPage` / `LosslessFloat32Page` (bit-exact IEEE-754 Gorilla XOR compression), `QuantizedKvPage` (INT4 nibble-packed & INT8 symmetric quantization bounded by `scale / 2`), `ColdPage`, `ColdValue` (`KvInt4PageData`, `KvInt8PageData`), `ColdTierStats`, and `ColdTierStore`.

## Formal Guarantees (Pure-`Init` Lean 4.36.0)

Compiles under `-DwarningAsError=true` with `leanchecker DualCache` passing (`0 sorry`, `0 axiom`, `0 native_decide`).

- **[`DualCache/Theory.lean`](DualCache/Theory.lean)** (`namespace DualCache.Theory`):
  - Sentinels & `SlotMeta` 64-bit bit-packing: `installing_ne_empty`, `installing_is_sentinel`, `tagOf_packMeta`, `visitedOf_packMeta`, `prioOf_packMeta`, `pinOf_packMeta`, `distOf_packMeta`
  - Read-silent 1-bit CLOCK/SIEVE invariants: `markVisited_read_silent`, `markVisited_idempotent`, `markVisited_preserves_pin`, `markVisited_preserves_prio`
  - Set indexing & candidate bounds: `indexedSlots_go_mem`, `indexedSlots_mem`, `rotateList_mem`, `mem_rotateList`, `minPrioAux_le_init`, `minPrioAux_le_mem`, `minPrioAux_attained`, `maxDistPick_mem`, `maxDistPick_ge_init`, `maxDistPick_ge_mem`, `clockFindUnvisited_spec`, `selectFromCandidates_mem`
  - Victim selection guarantees: `selectVictim_all_pinned_none`, `selectVictim_invariants`, `selectVictim_never_evicts_pinned`, `selectVictim_priority_monotone`, `selectVictim_strict_priority_guard`, `selectVictim_terminates_unpinned`, `selectVictim_belady_optimal`
- **[`DualCache/V5Theorems.lean`](DualCache/V5Theorems.lean)** (`namespace DualCache.V5`):
  - Radix pinning: `parent_non_evictable_while_child_active`, `evictable_implies_leaf_and_unpinned`, `pinned_non_evictable`, `detach_to_zero_unpinned_restores_evictability`
  - Hierarchical timer wheel: `wheel_never_fires_early`, `wheel_eligible_at_deadline`, `stale_token_inert_after_cancel`, `stale_gen_never_fires`
  - Cold-tier codecs & quantization: `for_offset_roundtrip`, `xor64_involutive`, `xor_nat_involutive`, `quantErrorBound`, `quantRound_le_qmax`

- **`#![no_std]` + `#![forbid(unsafe_code)]`**: Zero raw pointers; passes `--no-default-features`, `--features alloc`, `--all-features`, `--target x86_64-apple-darwin --all-features`, and `--target wasm32-unknown-unknown` (`no_std` & `alloc`).
- **Miri, Static & Proof-DAG Audits**:
  - Miri (`cargo +nightly miri test --all-features`): **`36/36` integration tests pass** across `cache_suite` (`7`), `cold_tier_suite` (`6`), `kv_prefix_suite` (`5`), `radix_suite` (`6`), and `timer_suite` (`12`) with 0 UB, 0 leaks, and 0 data races.
  - `Auditor v2.0.0` (`auditor scan --bugs --strict`): **`PROVED=6 VIOLATION=0`**.
  - `INFO` Lean Proof-DAG distillation: `95` decls (`93` live, `2` dead), `51,144` DAG nodes (**`59.74x`** tree sharing), `alpha` MDL **`46,901.36 B`**.

## Apple Silicon M1 Benchmarks (`--release`)

### 1. Head-to-Head Competitor Benchmark (`examples/competitor_bench.rs`)

Measured via `cargo run --release --example competitor_bench`:

**(a) Concurrent Zipf Read-Heavy (`95%` read / `5%` insert, `cap = 32,768`, `keyspace = 65,536`, `1,500,000` ops/thread)**

| Threads | Engine | Throughput | Hit Rate | P50 | P99 | P99.9 |
|---:|---|---:|---:|---:|---:|---:|
| 1T | `DualCacheFF (inline)` | 22.40 Mops/s | 94.14% | 42 ns | 250 ns | 833 ns |
| 1T | `DualCacheFF (event-daemon)` | 37.13 Mops/s | 94.14% | 42 ns | 208 ns | 333 ns |
| 1T | `moka::sync::Cache` | 8.45 Mops/s | 97.48% | 83 ns | 583 ns | 1,209 ns |
| 1T | `quick_cache::sync::Cache` | **71.37 Mops/s** | 97.48% | **41 ns** | **83 ns** | 250 ns |
| 1T | `RwLock<HashMap>` (unbounded) | 48.91 Mops/s | 97.56% | 42 ns | 84 ns | **208 ns** |
| 4T | `DualCacheFF (inline)` | 111.58 Mops/s | 96.14% | **42 ns** | 292 ns | 1,292 ns |
| 4T | `DualCacheFF (event-daemon)` | **112.31 Mops/s** | 96.14% | **42 ns** | 375 ns | 2,167 ns |
| 4T | `moka::sync::Cache` | 10.61 Mops/s | 97.49% | 250 ns | 3,541 ns | 18,792 ns |
| 4T | `quick_cache::sync::Cache` | 94.67 Mops/s | 97.50% | **42 ns** | **209 ns** | **1,000 ns** |
| 4T | `RwLock<HashMap>` (unbounded) | 18.14 Mops/s | 97.76% | 83 ns | 9,500 ns | 51,333 ns |
| 8T | `DualCacheFF (inline)` | 85.64 Mops/s | 96.50% | **42 ns** | 750 ns | 13,125 ns |
| 8T | `DualCacheFF (event-daemon)` | **90.44 Mops/s** | 96.50% | **42 ns** | 833 ns | 14,041 ns |
| 8T | `moka::sync::Cache` | 8.03 Mops/s | 97.49% | 375 ns | 8,500 ns | 86,250 ns |
| 8T | `quick_cache::sync::Cache` | 61.92 Mops/s | 97.50% | 125 ns | **542 ns** | **6,916 ns** |
| 8T | `RwLock<HashMap>` (unbounded) | 11.21 Mops/s | 97.99% | 125 ns | 36,833 ns | 90,334 ns |

**(b) Heavy Write Churn (`50R / 50W`, `4T`, `cap = 65,536`, `keyspace = 200,000`, `500,000` ops/thread)**

| Engine | Throughput | Hit Rate | P50 | P99 | P99.9 |
|---|---:|---:|---:|---:|---:|
| `DualCacheFF (inline)` | 16.47 Mops/s | 31.02% | 208 ns | 4,292 ns | 53,500 ns |
| `DualCacheFF (event-daemon)` | 15.20 Mops/s | 31.01% | 209 ns | 3,583 ns | 58,292 ns |
| `moka::sync::Cache` | 3.90 Mops/s | 31.62% | 417 ns | 8,417 ns | 104,167 ns |
| `quick_cache::sync::Cache` | **43.60 Mops/s** | 31.61% | **83 ns** | **500 ns** | **8,875 ns** |
| `RwLock<HashMap>` (unbounded) | 14.97 Mops/s | 80.16% | **83 ns** | 11,333 ns | 32,542 ns |

**(c) Scan Resistance / Burst Pollution (`cap = 16,384`, `hot = 4,096`, `cold_scan = 131,072` = `8x` capacity)**

| Engine | Hot Key Survival | Scan Burst Throughput |
|---|---:|---:|
| `DualCacheFF (Priority Guard)` | **100.00%** (`4,070/4,070` pre-scan resident) | 18.57 Mops/s |
| `DualCacheFF (1-bit CLOCK)` | 0.00% (`0/4,070`) | 18.43 Mops/s |
| `moka::sync::Cache (W-TinyLFU)` | **100.00%** (`4,096/4,096`) | 2.49 Mops/s |
| `quick_cache::sync::Cache (S3-FIFO)` | **100.00%** (`4,096/4,096`) | **28.63 Mops/s** |

**(d) DualCache-FF v5.0.0 Primitives Showcase**

| Primitive / Benchmark | Measured Output |
|---|---|
| `RadixKvCache` (`4T` LPM, 4-block chain, 16 tenants) | **14.95 Mops/s** \| P50 `292 ns`, P99 `708 ns` \| `ancestor_non_evict = VERIFIED` |
| `TtlDualCache` (`4T` hot-read + active sweep) | **154.37 Mops/s** \| P50 `42 ns`, P99 `84 ns` \| `sweep(8,151) = 415.2 us` |
| `TimerWheel` (`10,000` timers, O(1) hierarchical wheel) | `sched = 13.0 ns/timer` \| `fire_sweep = 6.6 ns/timer` \| `idle_next = None` |
| `BitPackedU64Page` (`4,096` `u64` offsets) | **3.99x** (`32,768 -> 8,209 B`) \| roundtrip **2,392.6 MB/s** |
| `LosslessFloatPage` (`4,096` `f64` samples, bit-exact) | **7.09x** (`32,768 -> 4,621 B`) \| roundtrip **689.0 MB/s** |
| `QuantizedKvPage` INT8 (`4,096` `f32` KV activations) | **3.99x** (`16,384 -> 4,109 B`) \| roundtrip **785.0 MB/s** \| `max_err = 0.0138` |
| `QuantizedKvPage` INT4 (`4,096` `f32` KV activations) | **7.95x** (`16,384 -> 2,061 B`) \| roundtrip **710.3 MB/s** \| `max_err = 0.2500` |
| `ColdTierStore` (`64` INT4 demotes / `32` promotes) | `resident = 32 pages` \| **7.95x** \| **87.4%** space savings |

### 2. Core Concurrent Zipf & Churn (`examples/cache_bench.rs`)

Measured via `cargo run --release --example cache_bench` (`65,536` keyspace, `131,072`-slot `32,768 x 4` table, `2,000,000` ops/thread):

| Configuration | Throughput | Hit Rate | P50 | P99 | P99.9 | Wakeups |
|---|---:|---:|---:|---:|---:|---:|
| `RwLock<HashMap>` (1T) | 34.83 Mops/s | — | — | — | — | — |
| `DualCacheFF` (1T, `inline`) | **40.22 Mops/s** | 97.50% | 42 ns | 208 ns | 333 ns | 0 |
| `DualCacheFF` (1T, `event-daemon`) | 38.71 Mops/s | 97.50% | 42 ns | 208 ns | 375 ns | 444 |
| `RwLock<HashMap>` (4T) | 20.68 Mops/s | — | — | — | — | — |
| `DualCacheFF` (4T, `inline`) | 124.25 Mops/s | 97.79% | 42 ns | 416 ns | 1,709 ns | 0 |
| `DualCacheFF` (4T, `event-daemon`) | **142.31 Mops/s** | 97.79% | 42 ns | **250 ns** | **750 ns** | 449 |
| `RwLock<HashMap>` (8T) | 13.25 Mops/s | — | — | — | — | — |
| `DualCacheFF` (8T, `inline`) | **110.18 Mops/s** | 98.06% | 42 ns | 875 ns | 13,250 ns | 0 |
| `DualCacheFF` (8T, `event-daemon`) | 64.05 Mops/s | 98.06% | 42 ns | 792 ns | 7,875 ns | 388 |

Heavy write churn (`50R/50W`, `200K` keyspace, `65,536`-slot `16,384 x 4` table, `4T`, `500,000` ops/thread):
- `inline`: `14.12 Mops/s` (P50 `291 ns`, P99 `4,542 ns`, P99.9 `52,959 ns`, `evict=624,121`, `reclaim=934,506`)
- `event-daemon`: `13.17 Mops/s` (P50 `292 ns`, P99 `4,375 ns`, P99.9 `52,500 ns`, `evict=624,019`, `reclaim=934,506`)
- `coop-driver`: `11.12 Mops/s` (P50 `334 ns`, P99 `16,084 ns`, P99.9 `71,708 ns`, `evict=623,835`, `reclaim=934,506`)
- Idle Power Test (`100 ms` parked): `wakeups_delta = 0` (`0.0 wakeups/sec when idle`)

### 3. Unified-Memory LLM Paged KV-Cache (`examples/llm_kv_bench.rs`)

Measured via `cargo run --release --example llm_kv_bench` (`16` tenants, `1,000,000` ops/thread):

**(a) Multi-Tenant Agent Shared-Prefix Zipfian Workload**

| Configuration | Throughput | Speedup vs `Mutex<LruCache>` | Hit Rate | P50 | P99 | P99.9 |
|---|---:|---:|---:|---:|---:|---:|
| `Mutex<LruCache>` (1T) | 18.48 Mops/s | 1.00x | 99.27% | 83 ns | 375 ns | 583 ns |
| `PrefixKvCache` (1T) | **19.25 Mops/s** | **1.04x** | 99.28% | **42 ns** | 375 ns | 709 ns |
| `Mutex<LruCache>` (4T) | 5.75 Mops/s | 1.00x | 99.41% | 83 ns | 24,584 ns | 95,500 ns |
| `PrefixKvCache` (4T) | **74.80 Mops/s** | **13.00x** | 99.41% | **42 ns** | **459 ns** | **3,125 ns** |
| `Mutex<LruCache>` (8T) | 3.76 Mops/s | 1.00x | 99.54% | 125 ns | 55,375 ns | 129,333 ns |
| `PrefixKvCache` (8T) | **76.14 Mops/s** | **20.24x** | 99.54% | **83 ns** | **958 ns** | **4,208 ns** |

**(b) Zero-Heuristic Scan-Resistance (`65,536` cold `PrefillBurst` pages > `8,192` capacity)**

| Engine | SharedPrefix Preservation | Burst Survival (Decode) | Burst Throughput |
|---|---:|---:|---:|
| `PrefixKvCache v4` | **100.00%** (`1,024/1,024`) | **100.00%** (`1,023/1,023`) | **12.63 Mops/s** |
| `Mutex<LruCache>` | 0.00% (`0/1,024`) | 0.00% (`0/1,024`) | 11.86 Mops/s |

### 4. External Float64 & State-Machine Oracle ([`oracles/verify_dualcache_oracle.py`](oracles/verify_dualcache_oracle.py))

Verified `10,000` randomized bit-packing vectors, `12,000` randomized 2/4/8-way victim selection invariants, and trace simulations (`fifo=0.5677`, `clock1bit=0.7300`, `strict_guard=0.7985`, `belady_min=0.7985`).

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
