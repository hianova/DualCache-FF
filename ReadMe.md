# DualCache-FF v3

**Hardware-affinity multi-tier concurrent cache built strictly with `#![forbid(unsafe_code)]` atop [`no_std_tool`](../no_std_tool).**

DualCache-FF decouples **hot read locality**, **shared tier concurrency**, and **memory reclamation** across a four-level hierarchy (`TLS L1 -> T0 -> T1 -> T2`):

```
Reader Thread
  │
  ├─► [1] TLS L1 (TlsCache, direct-mapped, 0 atomics, <= 128 KB M1 L1D)
  │        └─ hit: immediate clone, epoch-checked on remove/clear
  │
  └─► [2] Shared Wait-Free Tables (QSBR-pinned via OwnedQsbrParticipant)
           ├─ T0 (HotTier, direct-mapped AtomicU64 SlotHandle, <= 2 MB L2)
           ├─ T1 (WarmTier, direct-mapped + atomic hit counter)
           └─ T2 (MainTier, 4-way set-associative, 16-bit hash tag, RingClock-LFU, <= 8 MB L2/SLC)
                    │
                    ▼
           TaggedSlab (ABA generation tags + LocalBatch<16> + QsbrDomain reclamation)
```

## Safety & Bare-Metal Architecture

- **`#![forbid(unsafe_code)]`** at crate root (`src/lib.rs`, tests, and examples).
- Zero raw pointers, zero manual `Drop` unsafety, zero auto-tuning macro clutter.
- All unsafe primitives (`TaggedSlab`, `QsbrDomain`, `OwnedQsbrParticipant`, `CachePadded` `128B`/`64B`, `BoundedQueue`) live strictly inside `no_std_tool`.
- Compiles on bare-metal `#![no_std]` (`--no-default-features` and `wasm32-unknown-unknown`) via `DualCacheCore` + `TlsCache`, as well as full `std` with optional RAII background reclamation (`daemon` feature).

## Apple Silicon M1 Benchmark (`examples/cache_bench.rs`, `--release`)

Workload: Zipf-like skew (`65,536` keyspace, `95% read / 5% insert`, `2,000,000` ops/thread), comparing `inline` reclamation (`DualCacheFF::new()`) vs lock-free event-driven `CacheDaemon` (`DualCacheFF::new_with_daemon()`, `0.0 idle wakeups/sec`):

| Configuration | Throughput | Speedup vs `RwLock` | Hit Rate | P50 | P99 | P99.9 |
|---|---:|---:|---:|---:|---:|---:|
| `RwLock<HashMap>` (1T) | 32.34 Mops/s | 1.00x | — | — | — | — |
| `DualCacheFF` (1T, `inline`) | 42.89 Mops/s | 1.33x | 97.55% | 42 ns | 84 ns | 209 ns |
| `DualCacheFF` (1T, `event-daemon`) | **47.54 Mops/s** | **1.47x** | 97.55% | 42 ns | 84 ns | 208 ns |
| `RwLock<HashMap>` (4T) | 27.25 Mops/s | 1.00x | — | — | — | — |
| `DualCacheFF` (4T, `inline`) | **123.13 Mops/s** | **4.52x** | **97.82%** | **42 ns** | **291 ns** | 1,375 ns |
| `DualCacheFF` (4T, `event-daemon`) | 70.37 Mops/s | 2.58x | 97.82% | 42 ns | 583 ns | **1,125 ns** |
| `RwLock<HashMap>` (8T) | 12.59 Mops/s | 1.00x | — | — | — | — |
| `DualCacheFF` (8T, `inline`) | 96.23 Mops/s | 7.64x | 98.10% | 42 ns | 750 ns | 7,083 ns |
| `DualCacheFF` (8T, `event-daemon`) | **97.03 Mops/s** | **7.71x** | 98.10% | 42 ns | 750 ns | 7,083 ns |

Heavy write churn (`50R/50W`, `200K > 64K` cap, 4T): `inline` achieves `16.91 Mops/s` (P50 `125 ns`, P99 `3,417 ns`, `623,989` evictions, `976,313` reclaimed) vs `event-daemon` `14.59 Mops/s` (P50 `209 ns`, P99.9 `42,791 ns`). Idle power test (`100 ms` parked): **`wakeups_delta = 0` (`0.0 wakeups/sec`)**.

> **Recommendation**: Default to `DualCacheFF::new()` (`inline`) on multi-core workloads (or call `reclaim_step(budget)` cooperatively from your host event loop). Use `new_with_daemon()` only when offloading single-writer tail latency onto a spare core.

## Unified-Memory LLM Paged KV-Cache (`src/kv_prefix.rs`, `examples/llm_kv_bench.rs`)

`PrefixKvCache` wraps `DualCacheFF` (`TLS -> T0 -> T1 -> T2`) with `#![no_std]` + `#![forbid(unsafe_code)]`, tenant-isolated rolling prefix-tree keys (`KvBlockKey { prefix_hash, layer_id, block_idx }`, `PrefixHasher`), and phase-aware admission/pinning (`KvPhase::SharedPrefix`, `KvPhase::Decode`, `KvPhase::PrefillBurst`) backed by a lock-free 64 KB Bloom doorkeeper (`PrefixBloom`).

**(a) Multi-Tenant Agent Shared-Prefix Zipfian Workload** (`16` tenants, `1,024` shared prefix blocks, `16,384` Zipfian decode blocks, `1,000,000` ops/thread, `--release`):

| Configuration | Throughput | Speedup vs `Mutex<LRU>` | Hit Rate | P50 | P99 | P99.9 |
|---|---:|---:|---:|---:|---:|---:|
| `Mutex<LruCache>` (1T) | 7.51 Mops/s | 1.00x | 99.27% | 125 ns | 709 ns | 2,292 ns |
| `PrefixKvCache` (1T) | **8.60 Mops/s** | **1.15x** | **99.28%** | 125 ns | 709 ns | 2,458 ns |
| `Mutex<LruCache>` (4T) | 4.23 Mops/s | 1.00x | 99.41% | 84 ns | 48,042 ns | 535,000 ns |
| `PrefixKvCache` (4T) | **31.23 Mops/s** | **7.38x** | **99.41%** | 84 ns | **667 ns** | **3,750 ns** |
| `Mutex<LruCache>` (8T) | 3.94 Mops/s | 1.00x | 99.54% | 84 ns | 65,583 ns | 283,250 ns |
| `PrefixKvCache` (8T) | **75.19 Mops/s** | **19.10x** | **99.54%** | **83 ns** | **708 ns** | **8,208 ns** |

**(b) Phase-Aware Prefill-Burst vs Hot-Decode Scan-Resistance** (`65,536` cold `PrefillBurst` pages > `12,288` cache cap):

| Engine | Prefix Preservation | Hot-Decode Preservation | Burst Throughput |
|---|---:|---:|---:|
| `PrefixKvCache` (`DualCacheFF`) | **98.73%** (`1011/1024`) | **100.00%** (`1024/1024`) | **5.90 Mops/s** |
| `Mutex<LruCache>` (Baseline) | 0.00% (`0/1024`) | 0.00% (`0/1024`) | 5.31 Mops/s |

## Usage (`std`)

```rust
use dualcache_ff::DualCacheFF;

let cache: DualCacheFF<u64, String> = DualCacheFF::new_with_daemon();
let handle = cache.register_thread();

cache.insert(42, "hello".to_string(), &handle);
assert_eq!(cache.get(&42, &handle).as_deref(), Some("hello"));
assert_eq!(cache.fetch_update(&42, &handle, |s| format!("{s}!")).as_deref(), Some("hello!"));
assert!(cache.remove(&42, &handle));
```

## Verification Gates

```sh
cargo check --no-default-features
cargo check --no-default-features --features alloc
cargo check --target wasm32-unknown-unknown --no-default-features
cargo test --all-features
cargo clippy --all-targets --all-features -- -D warnings
cargo +nightly miri test --all-features
cargo run --release --example cache_bench --all-features
cargo run --release --example llm_kv_bench
```
