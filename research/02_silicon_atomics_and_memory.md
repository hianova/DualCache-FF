# 02｜Apple M1 記憶體階層、原子原語與偽共享物理邊界

> 本文所有數據來自獨立微探針 [`probes/01_m1_atomics_probe.rs`](./probes/01_m1_atomics_probe.rs)，原始 JSON 輸出位於 [`build/01_m1_atomics.json`](./build/01_m1_atomics.json)。目標是用第一性原理精確標定 `DualCache-FF v5` 熱路徑每一條指令與快取行訪問的矽片時間預算。

---

## 1. 本機實測硬體與快取懸崖（Pointer-Chase）

硬體規格：`Apple M1`（`4P + 4E = 8 logical CPUs`、`128 B` cache line、`16,384 B` VM page、`8 GB UMA`、P-core `128 KB` L1D / `12 MB` 共享 L2）。

透過單一 Hamiltonian 循環隨機指針追蹤（確保每次 Load 具備真實資料相依性，無法被預取或亂序隱藏）橫掃 `8 KB → 32 MB`：

| 工作集大小 | 實測相依讀取延遲 (`ns/load`) | 物理快取層級 | 對 `DualCache-FF` 資料結構的工程意義 |
| :---: | :---: | :--- | :--- |
| `8 KB` | `1.918 ns` | P-core L1D 內 | `TlsCache<512>` 約 `16–24 KB`，熱命中完全鎖在 P-core L1D（`< 2 ns`） |
| `32 KB` | `1.531 ns` | P-core L1D 甜蜜點 | — |
| **`128 KB`** | **`1.351 ns`** | **L1D 物理極限** | 只要單執行緒 `TLS + LocalFree + RetiredRing` 控制在 `≤ 64 KB`，延遲恆在 `1.5 ns` 內 |
| `512 KB` | `4.950 ns` | 溢出 L1D → P-core L2 | 跳升 **`3.66×`** |
| `1,024 KB` (`1 MB`) | `5.573 ns` | P-core 12 MB L2 內 | `SetTable<8192, 4>` 最小配置僅約 `1 MB`；每次隨機查 `set_version` 至少 `~5.6 ns` |
| `4,096 KB` (`4 MB`) | `7.721 ns` | 共享 L2 內 | 預設 `SetTable<32768, 4>` 佔 **`4.0 MB`**（32,768 × 128 B），每次 `get()` 先去踩它就噴掉 `~7.7 ns`！ |
| **`12,288 KB` (`12 MB`)** | **`86.032 ns`** | **跨越 L2 邊界進入 SLC/DRAM** | 暴慢 **`63.7×` (vs 128 KB)**；預設 `TaggedSlab<262,144>` 若條目 ≥ 48 B 即超過 `12 MB` |
| **`32,768 KB` (`32 MB`)** | **`117.194 ns`** | **主記憶體 LPDDR4X** | **暴慢 `86.7×`**；盲掃 `reclaim_scan` 若踩出 12 MB 牆，每次 miss 都是百奈秒級災難 |

```mermaid
xychart-beta
    title "Apple M1 Dependent Random Load Latency vs Working Set (ns/load)"
    x-axis ["8K", "32K", "128K", "512K", "1M", "4M", "12M", "32M"]
    y-axis "ns / load" 0 --> 125
    bar [1.92, 1.53, 1.35, 4.95, 5.57, 7.72, 86.03, 117.19]
    line [1.92, 1.53, 1.35, 4.95, 5.57, 7.72, 86.03, 117.19]
```

**矽片物理定律 #1（Why `get()` 不能未查 TLS 先碰 4 MB `SetTable`）**：  
在 Apple M1 上，`1T` 隨機讀一次 `4 MB` 表格本身就是 `7.7 ns`（加上 hash 與比較即 `> 12 ns`），而 `quick_cache` 1T 整個 `71.37 Mops/s` 平均每次操作總預算只有 **`14.0 ns`**！若要突破 1T 天花板，`get()`（或明確的 fast/snapshot 路徑）不能在熱讀取時去隨機抓 `4 MB` 的 `set.version`。

---

## 2. 1T 原語指令成本實測（破除 `RefCell` 迷思，抓出真正吃效能的原語）

| 實測原語（`20M` ops 中位數） | 實測耗時 (`ns/op`) | 與 `atomic_load_relaxed` 倍率 | 解讀與實作映射 |
| :--- | :---: | :---: | :--- |
| `atomic_load_relaxed` | `0.1045 ns` | `1.0×` | 暫存器重用下純 Relaxed 讀取極快 |
| `atomic_load_acquire` (`ldar`) | `0.5420 ns` | `5.2×` | ARM64 `ldar` 在單核 L1 僅半個奈秒，但有順序柵欄相依 |
| `slab_domain_verify_2x_acquire` | `0.5050 ns` | `4.8×` | [`no_std_tool/src/slab.rs#L178-L198`](../../../no_std_tool/src/slab.rs#L178-L198) 每次 `slab.get()` 額外白跑兩次 `Acquire` load |
| `atomic_store_release` (`stlr`) | `0.3136 ns` | `3.0×` | — |
| `atomic_store_seqcst` (`stlr`) | `0.3260 ns` | `3.1×` | — |
| `qsbr_pin_unpin_seqcst` (`Acquire + stlr SeqCst + Release`) | `0.5480 ns` | `5.2×` | 單核無競爭下 M1 的 `SeqCst` pin/unpin 極快；但寫入後若緊跟不同位址 load 仍須注意 |
| `qsbr_pin_unpin_acqrel` (`Acquire + Release + fence(SeqCst) + Release`) | `1.4330 ns` | **`13.7×`** | 證明獨立 `fence(SeqCst)` 比隱式 `stlr(SeqCst)` 慢 **`2.6×`**，不該把 v5 的 `pin()` 改用顯式 fence |
| **`refcell_borrow_mut_inc`** vs `cell` vs `plain_u64` | **`1.980` / `2.048` / `2.097 ns`** | — | **重要否證：`RefCell::borrow_mut()` 在單執行緒熱迴圈幾乎零額外開銷** |
| **`atomic_fetch_add_relaxed` (`ldadd`)** | **`2.124 ns`** | **`20.3×`** | 光在 TLS Hit 時做一次 `shard.tls_hits.fetch_add(1)`（[`src/lib.rs#L282`](../src/lib.rs#L282)），就吃掉 **超過 2 ns**！ |
| **`atomic_cas_seqcst`** | **`6.754 ns`** | **`64.6×`** | 每次 `free_head` CAS 或 `INSTALLING_RAW` CAS 的硬底板代價（無競爭就已 `6.75 ns`） |

---

## 3. 多執行緒原子爭搶與 `min_active_epoch` 全表掃描懸崖

### 3.1 計數器與 `set.version` 跨核 MESI 崩潰

| 執行緒數 | Thread-Local `u64` (`Mops/s`) | Per-Thread `CachePadded<Atomic>` (`Mops/s`) | 單一全域 `AtomicU64` (`Mops/s`) | `set.version` 0W 純讀 (`Mops/s`) | `set.version` 1W 寫+N-1讀 (`Mops/s`) |
| :---: | :---: | :---: | :---: | :---: | :---: |
| **`1T`** | `35,714.3` | `452.8` | `483.12` | `1,824.4` | `1,824.40` |
| **`4T`** | `121,404.3` | `1,801.6` | **`89.10` (慢 `20.2×`)** | `6,468.9` | **`1,836.71` (`-3.52×`)** |
| **`8T`** | `149,038.9` | `2,290.3` | **`46.21` (慢 `49.6×` / vs local 慢 `3,225×`!)** | `7,449.7` | **`3,626.57` (`-2.05×`)** |

**工程對應**：
- [`DualCacheCore`](../src/core/engine.rs#L101-L104) 的 `self.inserts` / `self.evictions` / `self.pin_rejects` / `self.reclaimed` 是全核共搶的單一 `AtomicU64`——8T 寫入下吞吐上限直接撞牆（`46.21 M/s`），換成執行緒本地 `u64` 即可衝到理論極限（`149,038.9 M/s`），連 `CachePadded<Atomic>` 都能避免跨核 RFO。
- [`DualCacheFF::get`](../src/lib.rs#L282) 每次 TLS 命中都對 `SharedStats` shard 執行 `AtomicU64::fetch_add` (`ldadd`)：單核即限制在 `452.8 M/s` 上限（每次至少耗 `2.12 ns`），改為 `State` 內的普通 `u64`（每 `256`/`1024` 次或 `stats()` 查詢時同步）可徹底歸零原子成本。

### 3.2 `QsbrDomain::min_active_epoch()` 64 格全掃 vs 活躍執行緒遮罩

現行 [`no_std_tool/src/qsbr.rs#L117-L128`](../../../no_std_tool/src/qsbr.rs#L117-L128) 無論目前只有 1 條還是 4 條執行緒，每次回收都執行 `fence(SeqCst)` 並遍歷全部 **`64` 條 128B快取線（`8 KB`）**：

| 實際活躍執行緒數 | `v5` 全掃 64 格 (`ns/call`) | 活躍位元遮罩 `active_mask` (`ns/call`) | 實測加速比 |
| :---: | :---: | :---: | :---: |
| **`1` active** | `54.43 ns` | **`1.32 ns`** | **`41.19×`** |
| **`4` active** | `52.38 ns` | **`3.53 ns`** | **`14.84×`** |
| **`8` active** | `55.74 ns` | **`7.46 ns`** | **`7.47×`** |

---

## 4. 本章結論（硬體鐵律 #1–#3）

1. **鐵律 #1（零原子計數）**：熱路徑讀寫計數必須使用 Thread-Local `u64`（週期性歸集），嚴禁每 op 執行 `fetch_add`（單核 `-2.1 ns`，8T 全域計數慢 `49.6×`）。
2. **鐵律 #2（避開 4 MB 隨機版圖訪存）**：對不變/容許 epoch 失效的場景用 `get_snapshot` 避開每次都抓 `4 MB SetTable`（`7.7 ns`）；即使必須檢查 `set.version`，miss 路徑不可重複載入 `set.version` 或 `verify_or_bind_domain`。
3. **鐵律 #3（活躍執行緒遮罩）**：`QsbrDomain::min_active_epoch()` 應維護 `AtomicU64 active_mask`，將無效 64 格全掃壓縮 `7.5×–41.2×`。
