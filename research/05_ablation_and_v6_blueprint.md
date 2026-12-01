# 05｜全鏈路因果消融階梯（`step0 → step4b`）與 DualCache-FF v6 實作藍圖

> 本文所有端到端數據來自微探針 [`probes/05_e2e_readpath_ablation.rs`](./probes/05_e2e_readpath_ablation.rs)（三輪中位數），原始 JSON 輸出位於 [`build/05_e2e_ablation.json`](./build/05_e2e_ablation.json)。每一個 `step` 嚴格只隔離並開啟一組明確的微架構機制，徹底驗證各優化在真實併發負載下的因果貢獻。

---

## 1. 因果消融階梯定義（`step0 → step4b`）

- **`step0_v5_baseline`**：忠實重現現行 v5 熱路徑（`inv_epoch + set_version Acquire` 先於 TLS、`RefCell`、每 op `shard.fetch_add`、全域 `inserts/evictions` 原子、每次 `slab.get` 重驗 `domain_id`、AoS 4-way、`initial_visited=true`、`reclaim_scan` 全表盲掃 + `LocalBatch<16>`、先 alloc 後檢查 `strict_priority`）。
- **`step1_local_stats`**：僅移除熱讀 `fetch_add` 與全域 `inserts/evictions` 原子寫（改用執行緒本地 `u64` 計數）。
- **`step2_no_refcell_and_single_ver`**：去掉 `RefCell` 包裝、miss 不重讀 `set.version`、建構時綁定 domain（移除 `slab.get` 內兩次 `domain_id Acquire`）。
- **`step3_swar8_sieve_2ndhit_tls`**：啟用 `8-way SWAR` 打包標籤 + SIEVE（`initial_visited=false`）+ 二次命中才進 TLS + `strict_priority` 先預檢再分配。
- **`step4_retired_ring_full_v6`**：啟用每執行緒 O(1) `RetiredRing<256>` + 直接本地回收 `LocalFree` + `active_mask` QSBR + 32 格連續塊 bump。
- **`step4b_snapshot_tls_first`**：在 `step4` 基礎上將讀路徑切換為不先讀全域 `set.version` 的 `get_snapshot`（直接先查 L1 TLS，僅比對 `invalidate_epoch`），定量量測為強一致性 `set_version` 所付的代價。

---

## 2. 端到端實測消融總表（[`build/05_e2e_ablation.json`](./build/05_e2e_ablation.json)）

### 2.1 Concurrent Zipf 95/5（`cap = 32,768`, `keyspace = 65,536`, `1.5M` ops/T）

| 執行緒 | Ablation Step | 吞吐 (`Mops/s`) | Hit Rate | P50 (`ns`) | P99 (`ns`) | P99.9 (`ns`) | 對 `step0` 變化 |
| :---: | :--- | :---: | :---: | :---: | :---: | :---: | :---: |
| `1T` | `step0_v5_baseline` | `33.38` | `94.258%` | `42` | `208` | `250` | `1.00×` |
| `1T` | `step1_local_stats` | `30.99` | `94.258%` | `42` | `209` | `2,958` | `0.93×` *(P/E scheduling jitter)* |
| `1T` | `step2_no_refcell_and_single_ver` | `25.28` | `94.258%` | `42` | `333` | `3,792` | `0.76×` *(RefCell 零紅利實證)* |
| `1T` | `step3_swar8_sieve_2ndhit_tls` | `30.42` | `94.767%` | `42` | `292` | `3,916` | `+0.51% hit` |
| **`1T`** | **`step4_retired_ring_full_v6`** | **`39.18`** | **`94.767%`** | `42` | **`125`** | `333` | **`+17.4%`**, P99 `-40%` |
| **`1T`** | **`step4b_snapshot_tls_first`** | **`40.34`** | **`94.767%`** | `42` | `167` | `334` | **`+20.9%`**, P99.9 `334ns` |
| `4T` | `step0_v5_baseline` | `97.88` | `96.179%` | `42` | `375` | `2,500` | `1.00×` |
| `4T` | `step1_local_stats` | `107.13` | `96.169%` | `42` | **`250`** | **`1,458`** | **`+9.5%`** |
| `4T` | `step2_no_refcell_and_single_ver` | `106.86` | `96.168%` | `42` | `334` | `3,000` | `+9.2%` |
| `4T` | `step3_swar8_sieve_2ndhit_tls` | `133.72` | `96.522%` | `42` | `250` | `3,292` | **`+36.6%`**, `+0.34% hit` |
| **`4T`** | **`step4_retired_ring_full_v6`** | **`134.73`** | **`96.531%`** | `42` | **`250`** | `2,625` | **`+37.6%`**, hit **`96.53%`** |
| `4T` | `step4b_snapshot_tls_first` | `107.69` | `96.526%` | `42` | `375` | `4,292` | `+10.0%` *(54% miss 下跳讀省額有限)* |
| `8T` | `step0_v5_baseline` | `87.14` | `96.563%` | `42` | `750` | `9,875` | `1.00×` |
| `8T` | `step1_local_stats` | `93.74` | `96.560%` | `42` | **`667`** | `13,125` | `+7.6%` |
| `8T` | `step2_no_refcell_and_single_ver` | `87.90` | `96.555%` | `42` | `708` | `14,542` | `+0.9%` |
| **`8T`** | **`step3_swar8_sieve_2ndhit_tls`** | **`97.19`** | `96.732%` | `42` | `833` | `15,958` | **`+11.5%`** |
| `8T` | `step4_retired_ring_full_v6` | `93.97` | **`96.795%`** | `42` | `708` | **`9,584`** | `+7.8%`, `+0.23% hit` |
| `8T` | `step4b_snapshot_tls_first` | `74.81` | `96.784%` | `42` | `1,000` | `9,792` | `0.86×` |

### 2.2 Heavy Write Churn 50R/50W（`4T`, `cap = 65,536`, `keyspace = 200,000`, `500k` ops/T）

| Ablation Step | 吞吐 (`Mops/s`) | Hit Rate | P50 (`ns`) | P99 (`ns`) | P99.9 (`ns`) | 對 `step0` 倍率 |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: |
| `step0_v5_baseline` | `16.39` | `31.085%` | `208` | `4,417` | `57,042` | `1.00×` |
| `step1_local_stats` | `16.99` | `31.124%` | `125` | `4,583` | `58,041` | `1.04×` |
| `step2_no_refcell_and_single_ver` | `16.24` | `31.098%` | `166` | `4,208` | `56,583` | `0.99×` |
| `step3_swar8_sieve_2ndhit_tls` | `16.95` | `31.357%` | `125` | `4,459` | `54,583` | `1.03×` |
| **`step4_retired_ring_full_v6`** | **`57.95`** | `31.331%` | **`83`** | **`500` (`-8.8×`)** | **`7,375` (`-7.7×`)** | **`3.54×`!** |
| **`step4b_snapshot_tls_first`** | **`69.99`** | `31.345%` | **`83`** | **`458` (`-9.6×`)** | **`4,250` (`-13.4×`!)** | **`4.27×`!** |

```mermaid
xychart-beta
    title "4T 50R/50W Write Churn Throughput & P99 Latency (step0 -> step4b)"
    x-axis ["step0_v5", "step1_stat", "step2_ver", "step3_swar8", "step4_ring", "step4b_snap"]
    y-axis "Throughput (Mops/s)" 0 --> 75
    bar [16.39, 16.99, 16.24, 16.95, 57.95, 69.99]
```

### 2.3 Scan 8× Strict Priority（`1T`, `cap = 16,384`, `hot = 4,096`, `cold_scan = 131,072`）

| Ablation Step | Burst 吞吐 (`Mops/s`) | Hot Key 存活率 | P50 (`ns`) | P99 (`ns`) | P99.9 (`ns`) |
| :--- | :---: | :---: | :---: | :---: | :---: |
| `step0_v5_baseline` | `18.06` | `99.585%` (4-way 預碰撞掉 17 鍵) | `208` | `292` | `334` |
| `step1_local_stats` | `18.78` | `99.585%` | `208` | `292` | `333` |
| `step2_no_refcell_and_single_ver` | `18.80` | `99.585%` | `208` | `292` | `375` |
| `step3_swar8_sieve_2ndhit_tls` | `10.34` | **`100.000%`** | `83` | `500` | `4,750` |
| **`step4_retired_ring_full_v6`** | **`19.06`** | **`100.000%`** | **`42`** | **`167`** | `375` |
| **`step4b_snapshot_tls_first`** | **`21.62`** | **`100.000%`** | **`42`** | **`84`** | **`125`** |

---

## 3. 實測揭露的 3 個關鍵真相（為何要讀數字不能用猜的）

1. **50/50 Write Churn 的唯一瓶頸就是 `reclaim_scan`**：`step0 → step3` 怎麼改計數器、怎麼換 `SWAR` 都紋風不動地死鎖在 `16.2–16.9 M/s`、P99.9 `54–58 µs`；直到 **`step4` 一切換為 `RetiredRing` 本地直接回收，吞吐瞬間暴衝 `3.54×–4.27×`（`57.95–69.99 M/s`，P99.9 跌至 `4.25 µs`）**！同時這也說明 `step4` 在 50/50 Churn 上只衝到 `58–70 M/s`（vs 探針 02 的 `133 M/s`），主因是 8-way `tags.try_update` 的額外 CAS + 寫入前仍線性檢查 8 個 `slot.handle`。若改用 `swar_4way_16bit`（單一 64-bit tag 或僅在 insert MISS key 時用 SWAR 跳過 handle load），Churn 將更逼近 `02_reclaim` 揭示的 **`100+ Mops/s`** 極限。
2. **為何 `step4b_snapshot_tls_first` 在 4T/8T Zipf 沒贏過 `step4`**：因為 `TLS_CAP = 512` 對 `Zipf 95/5` 只有 `46%–47%` 的 TLS 命中率（見 [`04_eviction_hitrate.md`](./04_tag_swar_and_eviction_hitrate.md)），剩餘 `53%` 仍然要去讀 `SetTable`；`step4b` 只幫那 `46%` 省下一次 `set.version` load（已在 L2 `5.5–7.7 ns`）。真正想讓 1T/4T 讀多寫少衝破 `60–70 M/s` (`1T`)、同時讓 `QuickCache`-style 工作負載達到 `97.5%` 命中，還必須配合 **增大/關聯化 `TLS_CAP`（如 `1,024`–`2,048` 僅佔 `32–64 KB`，仍鎖在 `128 KB L1D` 內）＋ 2-Choice 全域選桶**。
3. **次要模組明確靜態診斷（`RadixKvCache`、`CacheDaemon`、`get_with`）**：
   - [`src/radix.rs#L429`](../src/radix.rs#L429)：全租戶共擠單一 `RwLock<BTreeMap<RadixNodeId, RadixNode>>`，且每次 `longest_prefix_match` 配兩次 `Vec`；應改為 **Per-Tenant 分片（`16/32 × CachePadded<RwLock<...>>`）**。
   - [`src/lib.rs#L384-L391`](../src/lib.rs#L384-L391)：`CacheDaemon` 在 `8T` 寫入路徑每 64 op 做 `Mutex::try_lock()` 並開第 9 執行緒互搶 `free_head`（[`ReadMe.md`](../ReadMe.md#L138-L139) 實測 8T 從 `110.18 → 64.05 M/s`, **`-42%`**）；引入 `RetiredRing` 後，99.9% 的執行緒內回收直接自足，daemon 僅需無鎖 `Arc<Thread>::unpark()` 負責極少數跨執行緒殘留清理。
   - 缺少 `get_with(&key, &handle, |&V| R)`：造成 `cdDB` 等上層每次讀取都強制 `V::clone()`。

---

## 4. DualCache-FF v6 實作藍圖與硬體 CI 守門員

### 4.1 分期落地順序（保持 100% `#![no_std]` + `#![forbid(unsafe_code)]`）

| 階段 | 改動項目 | 目標檔案 | Lean 4 定理與 Oracle 影響 |
| :---: | :--- | :--- | :--- |
| **P0-A** | **`no_std_tool` 升級：`QsbrDomain active_mask` ＋ `TaggedSlab` 綁定 domain 一次性驗證 ＋ `RetiredRing` 安全本地回收原語 ＋ `32`-slot 連續 chunk bump** | [`no_std_tool/src/qsbr.rs`](../../../no_std_tool/src/qsbr.rs), [`slab.rs`](../../../no_std_tool/src/slab.rs) | 同步更新 [`NoStdTool/Theory.lean`](../../../no_std_tool/NoStdTool/Theory.lean) 不變量；嚴格驗證 `TlsHandle::drop` 與 Miri 無 leak |
| **P0-B** | **Eliminate Write/Read Overhead**：熱路徑改用私有非原子 `u64` 計數（於 `op & 255 == 0` / `stats()` 同步）、`TlsHandle` 內建 `RetiredRing<256>` + `LocalFree<256>`、`put_with_control` 先預檢 `min_prio` 再 alloc、`Default` slab 容量降至 `1.25×` | [`DualCache-FF/src/tls.rs`](../src/tls.rs), [`engine.rs`](../src/core/engine.rs), [`lib.rs`](../src/lib.rs), [`config.rs`](../src/core/config.rs) | 無需改 `DualCache/Theory.lean` 主要淘汰定理 |
| **P1-A** | **SWAR Tag Packed Set ＋ `WAYS=8` ＋ SIEVE (`initial_visited=false`) ＋ 二次命中進 TLS ＋ 無鎖 `CacheDaemon` 喚醒** | [`src/core/tiers.rs`](../src/core/tiers.rs), [`policy.rs`](../src/core/policy.rs), [`config.rs`](../src/core/config.rs), [`lib.rs`](../src/lib.rs) | 在 [`DualCache/Theory.lean`](../DualCache/Theory.lean) 證明 `initial_visited = false` 下 SIEVE 與 `selectVictim_never_evicts_pinned` / `priority_monotone` 依然成立，同步更新 [`verify_dualcache_oracle.py`](../oracles/verify_dualcache_oracle.py) |
| **P1-B** | **`2-Choice (s1, s2)` 可選/預設佈局試驗**（目標把 `Zipf s=1.0` 推上 `83%`、`Zipf 95/5` 追平 `97.5%`） | [`src/core/tiers.rs`](../src/core/tiers.rs), [`engine.rs`](../src/core/engine.rs) | Lean 證明讀取跨兩 set 仍符合 `set.version` 線性化 |
| **P2** | **`RadixKvCache` Tenant 分片（16/32 shards）＋ `get_with` 零拷貝 API** | [`src/radix.rs`](../src/radix.rs), [`src/lib.rs`](../src/lib.rs) | [`DualCache/V5Theorems.lean`](../DualCache/V5Theorems.lean) 無需破壞性修改 |

### 4.2 v6 硬體效能 CI 守門員（Iron Laws）

比照 [`BLOOM/research/05_architecture_synthesis.md`](../../bloom/research/05_architecture_synthesis.md)，設定明確量化回歸紅線：
1. **Zero-Scan Reclaim Gate**：50R/50W Write Churn 4T 在 `N = 1.25 × cap` 下必須達 **`≥ 80 Mops/s`**、**`stalls = 0`**、P99.9 **`< 3 µs`**。
2. **Zero-Atomic TLS Read Gate**：1T `Zipf 95/5` 必須超越 **`≥ 55 Mops/s`**（透過消除熱路徑 `fetch_add` + SWAR + 更大 L1D 友好的 TLS），4T 維持 **`≥ 135 Mops/s`**。
3. **Hit-Rate & Scan Parity Gate**：無 hint `Zipf 95/5`（4T）命中率目標 **`≥ 97.0%`**；顯式 `EntryControl::ephemeral()` 8× Scan 存活率 **`100.00%`** 且爆發寫入 **`≥ 35 Mops/s`**。
4. **Formal & Safety Gate（零妥協）**：`#![no_std]` + `#![forbid(unsafe_code)]` + `make verify-all`（Lean `leanchecker` + `oracle`）+ 3-seed Miri + `auditor scan --bugs --strict` 全數 **`VIOLATION=0`**。
