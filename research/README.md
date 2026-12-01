# DualCache-FF 第一性原理矽片調研與 v6 演進實證（`./research`）

> 比照 [`BLOOM/research`](../../bloom/research/README.md) 方法論，結合 [`INFO`](../../INFO/README.md) Git 歷史資訊論審計與 5 支獨立零依賴 `#![forbid(unsafe_code)]` Rust 微探針，對 `DualCache-FF v5.0.0`（及底層 `no_std_tool`）進行硬體級瓶頸解剖。

所有數據皆實測於本機 **`Apple M1`（`4P + 4E = 8 logical`, `L1D = 128 KB`, `L2 = 12 MB`, `CacheLine = 128 B`, `PageSize = 16 KB`, `UMA = 8 GB`）**，全數採用 `rustc --edition 2024 -C opt-level=3 -C target-cpu=native -D warnings` 編譯執行，且**完全不修改** `src/`、`tests/`、`DualCache/*.lean` 或 `../no_std_tool`。

---

## 0. 一鍵重現所有實測數據

```bash
make -C /Users/kuangtalin/Documents/DualCache-FF/research/probes clean && \
make -C /Users/kuangtalin/Documents/DualCache-FF/research/probes run-all
```

---

## 1. 研究報告目錄與核心實測結論

| 文件 / 探針 | 主題與核心實證結論 |
| :--- | :--- |
| **[`01_history_and_info_forensics.md`](./01_history_and_info_forensics.md)** | **`INFO` Git History 法醫與機制考古**：審計 `138` 次 commit（`99.7%` dead blobs、`.git = 44.20 MB` vs `HEAD = 447,392 B`、`56/58` 實質結構轉移）；拆解 v1 (`1c125fb`) 虛假高速機制（99.2% 寫入跳過同步、未 pin QSBR）與被誤丟的真實矽片優勢（每執行緒退休環＋緊湊 Tag 陣列＋無原子熱路徑計數＋8-Way/頻率淘汰） |
| **[`02_silicon_atomics_and_memory.md`](./02_silicon_atomics_and_memory.md)** | **Apple M1 記憶體階層與原子成本鐵律**：Pointer-Chase 精準標定 M1 懸崖（`128 KB L1D = 1.35 ns` → `1–4 MB L2 = 5.57–7.72 ns` → `12–32 MB DRAM = 86.03–117.19 ns`, 暴慢 **`86×`**）；破除 `RefCell` 迷思（`1.980 ns ≈ plain 2.097 ns`）；揭露 `shared_atomic_fetch_add` 8T 崩跌（`46.21` vs `padded 2,290.3 M/s`, 慢 **`49.6×`**）與 `min_active_epoch` 64 格全掃（`51.3–55.7 ns` vs 位元遮罩 `1.32–7.46 ns`, 快 **`7.5×–41.2×`**） |
| **[`03_reclaim_and_tail_latency.md`](./03_reclaim_and_tail_latency.md)** | **Slab 回收機制解剖（P0 核彈級發現）**：對決盲掃 `reclaim_scan` vs Thread-Local `RetiredRing + Direct Recycle`——4T 寫入回收吞吐由 `6.55 M/s` 暴衝至 **`133.08 M/s`（快 `20.3×`）**、8T 由 `2.65 M/s` 暴衝至 **`72.30 M/s`（`27.3×`）**、P99.9 延遲由 `206,625 ns` 崩降至 **`1,875 ns`（壓低 `110×`）**、`stalls: 32,406 → 0`；且證明在 **`1.25×` 極窄餘裕**下依然穩守 **`132.56 M/s` / `stalls=0`**（打破 v5 必須 `2×` 雙倍 slab 的緊箍咒） |
| **[`04_tag_swar_and_eviction_hitrate.md`](./04_tag_swar_and_eviction_hitrate.md)** | **SWAR Tag 濾網與無啟發式淘汰命中率實證**：`swar_4way_16bit` / `swar_8way_8bit` 在 4T 達 **`761.26 / 751.06 M/s`**（擊敗 v5 AoS `211.89 M/s` **`3.59×`**）；Pre-check-before-alloc 讓嚴格優先級拒收快 **`4.24×`**（`474.90` vs `112.10 M/s`）；實測破除單純 8-way SIEVE 能扛 8× 掃描的錯覺（仍 `0.00%`），並確立 **2-Choice 4-Way（`zipf_s1 83.05%` vs v5 `75.27%`, `+7.79%`）＋ `EntryControl::ephemeral()`（`100.00%` 掃描存活）** 路線 |
| **[`05_ablation_and_v6_blueprint.md`](./05_ablation_and_v6_blueprint.md)** | **端到端因果消融階梯（`step0 → step4b`）與 v6 藍圖**：在 4T Churn 50R/50W 上實現 `16.39 → 69.99 M/s`（**`4.27×`**, P99.9 `57,042 → 4,250 ns` **減 `13.4×`**）；4T Zipf `97.88 → 134.73 M/s`（`+37.6%`, hit `96.18% → 96.53%`）；1T Scan 8× `99.58% → 100.00%`；給出 P0–P2 模組邊界、Lean 4 定理遷移檢查表與硬體 CI 守門員 |
| [`probes/01_m1_atomics_probe.rs`](./probes/01_m1_atomics_probe.rs) | 記憶體延遲懸崖、1T 原語、多核計數器爭搶與 QSBR 遮罩微探針（輸出 [`build/01_m1_atomics.json`](./build/01_m1_atomics.json)） |
| [`probes/02_reclaim_probe.rs`](./probes/02_reclaim_probe.rs) | `v5` 盲掃 vs `active_mask+batch64` vs `v6 RetiredRing` 回收微探針（輸出 [`build/02_reclaim_results.json`](./build/02_reclaim_results.json)） |
| [`probes/03_tag_lookup_probe.rs`](./probes/03_tag_lookup_probe.rs) | `AoS 4-way` vs `SWAR 4×16` vs `SWAR 8×8` 與掃描預檢拒收微探針（輸出 [`build/03_tag_lookup.json`](./build/03_tag_lookup.json)） |
| [`probes/04_eviction_hitrate_probe.rs`](./probes/04_eviction_hitrate_probe.rs) | `Zipf 95/5` / `Zipf s=1.0` / `Churn 50/50` / `Scan 8×` 與 TLS 晉升策略模擬器（輸出 [`build/04_eviction_hitrate.json`](./build/04_eviction_hitrate.json)） |
| [`probes/05_e2e_readpath_ablation.rs`](./probes/05_e2e_readpath_ablation.rs) | `step0 → step4b` 全鏈路因果消融與快照對比基準（輸出 [`build/05_e2e_ablation.json`](./build/05_e2e_ablation.json)） |

---

## 2. 本次調研建立的 4 項關鍵修正與被推翻的直覺假設

1. **被推翻的假設 A：`RefCell::borrow_mut` 是 1T 慢的原因**  
   實測 [`01_m1_atomics.json`](./build/01_m1_atomics.json) 顯示無競爭下 `refcell_borrow_mut_inc = 1.980 ns` 與 `plain_u64_inc = 2.097 ns` 幾乎零差異。真正吃掉 1T 速度的是 **每次 TLS Hit 之前仍隨機存取 `SetTable`（`5.57–7.72 ns` L2 負載）＋ 每次讀寫 `shared/atomic` 計數器 ＋ AoS 4-way 循序掃描**。
2. **被推翻的假設 B：只改 `min_active_epoch` 位元遮罩就能解決 50/50 寫入回收退化**  
   實測 [`02_reclaim_results.json`](./build/02_reclaim_results.json) 證明 `v5_active_mask_batch64` 4T 仍卡在 `6.59 M/s`（vs `v5_blind_scan_batch16` `6.55 M/s`）；唯有搭配 **`RetiredRing` 直接本地回收（0 次全表掃描 + 0 次全域 `free_head` CAS）** 才會在 4T 跳升至 **`133.08 M/s`**。
3. **被推翻的假設 C：無提示 8-way SIEVE (`initial_visited=false`) 足以扛住 8× 順序掃描**  
   實測 [`04_eviction_hitrate.json`](./build/04_eviction_hitrate.json) 證實固定 Set-Associative 的 `sieve_clock1_init0_8way` 與 `clock2bit_init0_8way` 在無提示 `8×` 順序掃描後存活率仍為 **`0.000%`**（每 set 被 32–64 次掃描貫穿）。**必須**依靠 `DualCache-FF` 顯式 `EntryControl::ephemeral()`（`100.000%`）或導入 **2-Choice / 小比例 Probation 路保留**。
4. **核心大發現：2-Choice (`s1, s2`) + `SWAR` 是無啟發式命中率天花板突破口**  
   在完全不引入任何複雜退火／頻率表的前提下，僅把 4-way 加上 2-Choice 雙候選桶就讓經典 `Zipf s=1.0 (99:1)` 命中率從 **`75.265%` 跳升到 `83.052%`（`+7.79%`！）**；而 8-way SWAR 在 4T 把標籤過濾吞吐從 `211.89 M/s` 推進到 **`751.06 M/s`**。
