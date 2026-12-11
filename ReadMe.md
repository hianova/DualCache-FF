# DualCache-FF v6.0.0 — Pure C17 Hardware-Affinity Deterministic Cache

**Zero-heuristic, single-copy, hardware-affinity (`128 B` Apple Silicon cache-line aligned, NEON SIMD) concurrent cache built in Pure C17 with freestanding Pure-GPR core units, Pure-`Init` Lean 4 proofs, and `INFO` superposition KV-cache codecs.**

Compiled artifacts: [`build/libdualcache.a`](Makefile), `build/dualcache_cli`, and `build/dc_tests`, bridging [`FLOW/sdk/flow_prim.h`](../FLOW/sdk/flow_prim.h) (`splitmix64`) and [`INFO/build/libinfo.a`](../INFO/Makefile) (`ISP1`/`ISC1` LLM KV-cache superposition).

---

## Architecture (`csrc/` & `include/`)

- **Pure-GPR Core Units** (`-std=c17 -O2 -mgeneral-regs-only -fno-jump-tables`):
  - [`csrc/dc_tiers.c`](csrc/dc_tiers.c): Version-validated per-thread L1 cache (`TlsCache`, 2nd-hit promotion, zero atomics) + SWAR bit-parallel 1-bit SIEVE/CLOCK metadata.
  - [`csrc/dc_engine.c`](csrc/dc_engine.c): Single-copy associative `SetTable` with hard pin refcounts, priority-monotone admission pre-checks, and exact Belady MIN lookahead.
  - [`csrc/dc_radix.c`](csrc/dc_radix.c): 16-shard multi-tenant RadixAttention prefix tree with parent-child pin refcounting and longest-prefix match (`RadixKvCache`).
  - [`csrc/dc_timer.c`](csrc/dc_timer.c): 2-level hierarchical hashed timer wheel (`64 x 64 = 4,096` tick horizon + overflow) and lazy/active expiring `TtlDualCache`.
- **Hardware-Affinity Slab, Cold Tier & KV Superposition** (`-std=c17 -O2`):
  - [`csrc/dc_slab.c`](csrc/dc_slab.c): `128 B` cache-line aligned slab recycling (`LocalSlabPool`, `RetiredRing`, QSBR `active_mask`, lock-free deadline daemon wakeup with `0` idle wakeups).
  - [`csrc/dc_cold_tier.c`](csrc/dc_cold_tier.c): Bit-packed Frame-of-Reference `uint64_t` pages, bit-exact IEEE-754 Gorilla XOR float32/float64 pages, and symmetric `INT4`/`INT8` quantized KV cold pages.
  - [`csrc/dc_kv_superpos.c`](csrc/dc_kv_superpos.c) & [`include/dc_kv_superpos.h`](include/dc_kv_superpos.h): Integrates [`INFO`](../INFO/README.md) `ISP1` lossless & `ISC1` progressive superposition KV-cache compression (`AUDITOR` NSW-0 verified).
  - Public API headers: [`include/dualcache.h`](include/dualcache.h), [`include/dc_prim.h`](include/dc_prim.h), [`include/dc_kv_superpos.h`](include/dc_kv_superpos.h).
  - CLI & C17 Test Suite: [`csrc/dc_cli.c`](csrc/dc_cli.c) (`selftest`, `kv-superpos-bench`) and [`tests/dc_tests.c`](tests/dc_tests.c) (`40` tests).

See [`research/README.md`](research/README.md) for M1 cache-coherency forensics, SWAR/QSBR ablations, and hardware probes.

---

## Formal Guarantees (Pure-`Init` Lean 4)

Verified with `-DwarningAsError=true` and `leanchecker` (`0 sorry`, `0 axiom`, `0 native_decide`):

- [`DualCache/Theory.lean`](DualCache/Theory.lean): 64-bit `SlotMeta` bit-packing, read-silent 1-bit SIEVE/CLOCK & 2nd-hit TLS promotion, SWAR lane soundness, hard pin non-evictability, priority monotonicity, and Belady MIN optimality.
- [`DualCache/V5Theorems.lean`](DualCache/V5Theorems.lean): Radix tree ancestor pin preservation, timer wheel never-early firing & generation safety, FoR roundtrip, Gorilla XOR involution, and `INT4`/`INT8` quantization error bounds.
- [`DualCache/Wave5Cert.lean`](DualCache/Wave5Cert.lean) & [`DualCache.lean`](DualCache.lean): Wave-5 convergence certificates & umbrella export.

---

## Build & Verification

```sh
make all                         # Build libdualcache.a, dualcache_cli, dc_tests + run test
make fast-verify                 # Incremental Lean leanchecker + build + 40 tests + oracle + Auditor bugs/NSW
make verify                      # Full non-incremental Lean + build + test + oracle + Auditor audit
./build/dc_tests                 # 40/40 C17 tests (TLS, SIEVE/Belady, Radix, Timer Wheel, Cold Tier, SIMD/RCU)
./build/dualcache_cli selftest   # simd=neon cache_line=128B
./build/dualcache_cli kv-superpos-bench
python3 oracles/verify_dualcache_oracle.py
auditor scan -C . --bugs
auditor bug csrc/dc_kv_superpos.c -Iinclude -I../FLOW/sdk -I../INFO/include --check-nsw --strict
```

Observed benchmark & verification snapshot (`make fast-verify`):
- `dc_tests`: `40 passed; 0 failed`
- `dualcache_cli kv-superpos-bench`: `heads=16x64 raw=2048B | ISP1=1302B (1.57x exact=1) | ISC1(s2=261B/5.7dB, s4=485B/11.5dB, s8=933B/22.8dB cos=0.9974) | cache_rt=PASS`
- `verify_dualcache_oracle.py`: `ORACLE PASS: bitpack=10000 swar=20000 invariants=12000 | fifo=0.5677 clock1bit=0.7300 strict_guard=0.7985 belady_min=0.7985`
- `Auditor`: `DualCache-FF proved=4 violated=0 bugs=0`; `dc_kv_superpos.c` NSW `findings=0`
