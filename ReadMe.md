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

Workload: Zipf-like skew (`65,536` keyspace, `95% read / 5% insert`, `2,000,000` ops/thread):

| Configuration | Throughput | Speedup vs `RwLock` | Hit Rate | P50 | P99 | P99.9 |
|---|---:|---:|---:|---:|---:|---:|
| `RwLock<HashMap>` (1T) | 29.14 Mops/s | 1.00x | — | — | — | — |
| `DualCacheFF` (1T, `daemon=off`) | 45.02 Mops/s | 1.54x | 97.55% | 42 ns | 84 ns | 250 ns |
| `DualCacheFF` (1T, `daemon=on`) | 45.62 Mops/s | 1.57x | 97.55% | 42 ns | 167 ns | 250 ns |
| `RwLock<HashMap>` (4T) | 27.77 Mops/s | 1.00x | — | — | — | — |
| `DualCacheFF` (4T, `daemon=off`) | **129.28 Mops/s** | **4.66x** | **97.82%** | **42 ns** | **250 ns** | 1,250 ns |
| `DualCacheFF` (4T, `daemon=on`) | **114.09 Mops/s** | **4.11x** | **97.82%** | **42 ns** | **250 ns** | 4,792 ns |

Uniform 200K > 64K capacity churn (4T): `34.90 Mops/s`, `500,000` inserts, `287,347` evictions, `481,725` slab slots safely reclaimed with zero slab exhaustion.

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
cargo check --target wasm32-unknown-unknown --no-default-features
cargo test --all-features
cargo clippy --all-targets --all-features -- -D warnings
cargo +nightly miri test --all-features
cargo run --release --example cache_bench --all-features
```
