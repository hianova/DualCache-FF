# 03｜Slab 回收架構解剖：為何 50R/50W Write Churn 崩潰與如何 20× 反超

> 本文所有數據來自微探針 [`probes/02_reclaim_probe.rs`](./probes/02_reclaim_probe.rs)（三輪中位數），原始 JSON 輸出位於 [`build/02_reclaim_results.json`](./build/02_reclaim_results.json)。

---

## 1. 問題起源：`ReadMe.md` 上的異常指標

在 [`competitor_bench.rs`](../examples/competitor_bench.rs#L380-L569)（4T、`50R/50W`、均勻鍵值、容量 `65,536`、總空間 `200,000`）的基線中，`DualCache-FF v5` 在 Zipf 讀多寫少能到 `112.31 Mops/s`（勝過 `quick_cache 94.67 Mops/s`），但一到寫入密集就呈現斷崖式敗退：

- `DualCacheFF (inline)`：**`16.47 Mops/s`** ｜ P50 `208 ns` ｜ P99 `4,292 ns` ｜ P99.9 **`53,500 ns`**
- `DualCacheFF (event-daemon)`：**`15.20 Mops/s`** ｜ P50 `209 ns` ｜ P99 `3,583 ns` ｜ P99.9 **`58,292 ns`**
- `quick_cache::sync::Cache`：**`43.60 Mops/s`**（快 `2.65×`）｜ P50 `83 ns` ｜ P99 **`500 ns`** ｜ P99.9 **`8,875 ns`**

檢查 [`no_std_tool/src/slab.rs#L332-L424`](../../../no_std_tool/src/slab.rs#L332-L424) 與 [`src/core/engine.rs#L212-L260`](../src/core/engine.rs#L212-L260) 可見三個致命設計連動成風暴：

1. **無退休名單的 O(N) 盲掃**：`slab.retire()` 只修改該 slot 狀態為 `ST_RETIRED`，並未記錄索引；`reclaim_step(256)` 必須從 `reclaim_cursor` 掃描 256 格全陣列（跨出 L2 觸及 DRAM），平均每 64 次寫就浪費大量無用載入，還伴隨 `64` 格 `min_active_epoch`。
2. **全域 `free_head` CAS 迴圈風暴**：回收時每釋放 1 格就必須透過全域 `free_head` CAS `push_free_index` 一次；分配端 `LocalBatch<16>` 用完 16 格又必須連續 CAS `pop_free_index` 16 次——8 核高寫入下全核卡在同一個 64-bit `free_head` 上自旋！
3. **`alloc_with_reclaim` 重試自旋牆 + 強制 `2×` 記憶體冗餘**：當寫入速度稍微超過回收掃描速度時，`alloc_batched` 回傳 `None`，進入 128 輪 `advance_epoch` + `reclaim_scan(512)` + `snooze()` + `thread::yield_now()` 迴圈（直接炸出 `50+ µs` 尾延遲），也迫使 `DualCache-FF` 預設配置 **`TOTAL_CAP = 2 × SETS × WAYS`**。

---

## 2. 實證對決：Blind Scan vs Active Mask vs Thread-Local RetiredRing

使用 `probes/02_reclaim_probe.rs` 精確模擬共用表（`live_set = 65,536`）的併發 `alloc + swap + retire` 壓力測試：
- **`v5_blind_scan_batch16`**：精確複製現行 `no_std_tool` 機制（`LocalBatch<16>` + 全掃 64 格 `min_active_epoch` + `reclaim_scan(256)` + 全域 `free_head`）。
- **`v5_active_mask_batch64`**：僅導入「活躍執行緒遮罩 + `LocalBatch<64>`」，保留 `reclaim_scan` 檢查「只改小修小補是否有效」。
- **`v6_retired_ring_direct_recycle`**：每執行緒私有 `RetiredRing<256>`（FIFO 環形紀錄 `(idx, gen, retired_epoch)`）＋ 活躍執行緒遮罩 ＋ 過寬限期後直接從環頭 O(1) 彈出送入本地 `LocalFree<256>`（**完全不進全域 `free_head`、零全表掃描**）＋ 32 格連續區塊 bump。

### 2.1 標準 `2.0×` Slab 餘裕（`N = 131,072`, `live = 65,536`, 每執行緒 `500,000` 次配置＋淘汰替換）

| 執行緒數 | 模式 | 吞吐 (`Mops/s`) | P50 (`ns`) | P99 (`ns`) | P99.9 (`ns`) | 平均掃描格數/op | 全域 CAS 次數/op | 阻塞重試 (`stalls`) |
| :---: | :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| `1T` | `v5_blind_scan_batch16` | `21.65` | `208` | `292` | `3,334` | `4.000` | `1.981` | `0` |
| `1T` | `v5_active_mask_batch64` | `28.69` | `83` | `750` | `834` | `4.000` | `1.981` | `0` |
| **`1T`** | **`v6_retired_ring_direct_recycle`** | **`61.51` (`2.84×`)** | `208` | `500` | `3,291` | **`0.000`** | **`0.000`** | **`0`** |
| `4T` | `v5_blind_scan_batch16` | `6.55` | `83` | `6,917` | `14,792` | `4.920` | `6.480` | `3,606` |
| `4T` | `v5_active_mask_batch64` | `6.59` | `83` | `12,042` | `29,041` | `4.280` | `4.780` | `1,081` |
| **`4T`** | **`v6_retired_ring_direct_recycle`** | **`133.08` (`20.32×`!)** | **`42`** | **`167` (`-41×`)** | **`500` (`-29.6×`)** | **`0.000`** | **`0.000`** | **`0`** |
| `8T` | `v5_blind_scan_batch16` | `2.65` | `208` | `38,750` | `206,625` | `8.150` | `9.700` | `32,406` |
| `8T` | `v5_active_mask_batch64` | `3.80` | `167` | `27,625` | `192,667` | `5.690` | `5.960` | `13,179` |
| **`8T`** | **`v6_retired_ring_direct_recycle`** | **`72.30` (`27.28×`!)** | **`83`** | **`667` (`-58×`)** | **`1,875` (`-110×`!)** | **`0.000`** | **`0.004`** | **`0`** |

```mermaid
xychart-beta
    title "Concurrent Alloc+Retire Throughput at N=131K, live=65K (Mops/s)"
    x-axis ["1T Blind16", "1T Ring", "4T Blind16", "4T Mask64", "4T Ring", "8T Blind16", "8T Ring"]
    y-axis "Mops/s" 0 --> 145
    bar [21.65, 61.51, 6.55, 6.59, 133.08, 2.65, 72.30]
```

### 2.2 嚴苛窄餘裕測試：`1.25×` Slab（`4T`, `N = 81,920`, `live = 65,536`, 每執行緒 `400,000` ops）

檢驗當我們把 `DualCache-FF` 記憶體配置從 wasteful 的 **`2.0×` 砍半縮至 `1.25×`** 時會發生什麼：

| 模式 (`4T`, `1.25×` 餘裕) | 吞吐 (`Mops/s`) | P50 (`ns`) | P99 (`ns`) | P99.9 (`ns`) | 平均掃描格數/op | 全域 CAS 次數/op | 阻塞重試 (`stalls`) |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| `v5_blind_scan_batch16` | `6.37` | `83` | `7,375` | `32,542` | `9.810` | `6.350` | `18,146` |
| `v5_active_mask_batch64` | `6.37` | `83` | `11,000` | `36,792` | `9.890` | `6.540` | `18,403` |
| **`v6_retired_ring_direct_recycle`** | **`132.56` (`20.81×`!)** | **`42`** | **`167`** | **`417` (`-78×`!)** | **`0.000`** | **`0.001`** | **`0`** |

---

## 3. 兩項關鍵工程診斷

1. **被推翻的局部修正幻想**：`v5_active_mask_batch64` 在 `4T` 跑出 `6.59 M/s`（與 `v5_blind_scan_batch16` `6.55 M/s` 幾乎毫無差別，窄餘裕更是完全打平 `6.37 M/s`）。這證實**只優化 epoch 掃描遮罩或放大 `LocalBatch` 無法救回寫入瓶頸**；只要還存在全陣列 `reclaim_scan` 與全域 `free_head` CAS 往返，4 核與 8 核就必然陷入 `stalls` 泥淖（`18,403` 次阻塞重試、P99.9 飆破 `36 µs`）。
2. **`RetiredRing + Direct Recycle` 一舉解決速度、尾延遲與 2× 記憶體冗餘**：
   - 當每執行緒把剛退休的 slot 直接推進自己的 L1 私有環 `RetiredRing<256>`，並在通過寬限期後直接轉回私有 `LocalFree` 時：**`slots_scanned_per_op = 0.000`**、**`global_cas_per_op = 0.000–0.004`**、**`stalls = 0`**！
   - 這使 `TaggedSlab` 在 **`1.25×` 容量下仍跑出 `132.56 Mops/s` 與 `417 ns` P99.9**，不僅寫入端速度暴漲 **20× 以上**，更能直接為 `DualCache-FF` 省下接近一半的常駐 RAM，把整個熱表重新鎖回 M1 的 `12 MB L2` 黃金區間內！
   - *(實作安全邊界提示：為了保持 `no_std` + `#![forbid(unsafe_code)]` 且執行緒退場不漏 slot，只需在 `TlsHandle::drop` 時將殘餘 `RetiredRing` 標記回 `ST_RETIRED` 並將 `LocalFree` 刷回 `free_head`，或僅保留少量全域掃描作為罕見滿溢／退場兜底。)*
