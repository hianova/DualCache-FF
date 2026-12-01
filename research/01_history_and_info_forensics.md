# 01｜`INFO` Git History 法醫審計與 v1→v5 機制考古

> 本文基於 [`INFO`](../../INFO/README.md) 工具鏈（`tools/info_history_audit.py`、`tools/info_ecosystem_audit.py`、`build/info eval-bpb`、`build/info alpha-ncd`）對 `DualCache-FF` 全歷史 `138` 次 commit 進行結構與資訊論解剖，並將歷史最高吞吐快照 **`1c125fb` (v1.0.1)** 與現行 **`b934615` (v5.0.0)** 逐行比對。

---

## 1. `INFO` 時間軸資訊論審計總表

執行 `python3 ~/Documents/INFO/tools/info_history_audit.py audit --repo ~/Documents/DualCache-FF` 與 `orphans --top 15` 實測摘要：

| 指標 | 實測數值 | 工程與結構解讀 |
| :--- | :--- | :--- |
| **總 Commit 數** | `138` | 經歷 `v0.1 → v1.0.1 (1c125fb) → v3 (d3e77ec) → v4 (62834b7) → v5 (b934615)` 多次全重構 |
| **`HEAD` 工作樹總大小** | `447,392 B` | 極為精煉（含完整 v5 模組、Lean 4 證明、Oracle 與競品基準） |
| **`.git` 倉庫與歷史膨脹** | `.git = 44,195,840 B`；Reachable Blobs `173,985,498 B`；**Dead Blobs `99.7%`** | 主因是 `e11940a` 等歷史 commit 曾將 `.covopt/target` 編譯快取交入版控（`9607478` 才清除），外加三次架構重寫 |
| **Transition 純淨度** | `58` 次轉移中 **`56` 次為實質結構變更**（僅 `2` 次 α-cosmetic 雜訊） | 平均 `raw_ncd = 0.3398`、`alpha_ncd = 0.5274`——演進高度真實，非無意義刷 commit |
| **高歷史變動熱點** | `src/lib.rs` (`86` rev, 冗餘 `37.4%`)、`PERF.md` (`21` rev, `81.3%`)、`src/core/engine.rs` (`21` rev, `58.7%`) | `engine.rs` 與 `lib.rs` 是架構翻新與效能試驗的主戰場 |
| **Top History Orphans** | `#1 tool/asm_scan.py` (`score=6.4`, `@3d149ee9`)、`#2 tool/update_max_threads.py` (`score=3.1`, `@3d149ee9`) | 其餘 `#3–#15` 皆為已被刪除的 `.covopt/target` 指紋殘留（`e11940a2`） |

### 跨版本資訊密度演進（`./build/info eval-bpb`）

| 檔案 | `v1 (1c125fb)` 位元組 / 密度 | `v3 (d3e77ec)` 位元組 | `v5 (HEAD b934615)` 位元組 / 密度 | 結構變化判斷 |
| :--- | :---: | :---: | :---: | :--- |
| **`core/engine.rs`** | `13,402 B`（`1.693 bpb`） | `30,009 B`（`1.305 bpb`） | `28,420 B`（`1.343 bpb`） | v5 從多層推廣簡化為單表零啟發式，仍含不少重複路徑待壓縮 |
| **`tls.rs`** | `12,441 B`（`1.570 bpb`） | — | **`9,334 B`（`2.009 bpb`）** | 移除 `16 KB` probation filter 與 `hits` 陣列，資訊密度顯著提高 |
| **`lib.rs`** | `27,767 B`（`1.295 bpb`） | — | **`21,613 B`（`1.595 bpb`）** | 去掉 `covopt_param!` / CATA-DC / MPSC channel 樣板噪音 |

*(註：經 `./build/info alpha-ncd --lang c` 驗證，v1 與 v5 `engine.rs` 的結構相似度已徹底重塑：`raw_ba_q12=141,182,963`、`alpha_ab_q12=44,222,257`；v3→v5 則保持高度同源 `raw_ba_q12=74,683,441`、`alpha_ba_q12=58,735,504`。)*

---

## 2. `no_std_tool` × `DualCache-FF` 跨倉結構審計（`info_ecosystem_audit.py`）

運行 `info_ecosystem_audit.py --roots ~/Documents/DualCache-FF ~/Documents/no_std_tool`：

- 無重複 Rust 實作群集跨越閾值——`DualCache-FF` 的安全邊界切割（`unsafe` 全下沉至 [`no_std_tool/src/`](../../../no_std_tool/src/lib.rs)，`DualCache-FF` 本體嚴格 `#![forbid(unsafe_code)]`）在程式碼層面極為乾淨。
- 跨倉邏輯相似僅出現在 Lean 4 證明輔理函數之間：`DualCache/Theory.lean::maxDistPick_ge_mem` 與 `NoStdTool/Theory.lean::minActiveAux_le_active`（`alphaNCD = 0.472`），屬正常列表極值歸納結構。

---

## 3. 法醫拆解：為何歷史上 `1c125fb`（v1.0.1）看起來跑那麼快？

翻閱 `1c125fb:PERF.md`，v1 在 `4T Zipf (99:1)` 曾測出 `121.54 Mops/s`（`P50=42 ns`、`P99=250 ns`），但同時 `50:50 Churn` 只有 **`7.19 Mops/s`**、命中率僅 **`85.10%`**。逐行核對 `1c125fb` 原始碼後，真相一分為二：**一半是「必須丟棄的作弊/危險捷徑」，另一半則是「重構為 v4/v5 時被連同洗澡水一起倒掉的真矽片紅利」**：

### 3.1 「該丟的」假高速機制（v4/v5 正確廢棄）

1. **99.2% 穩態寫入被靜默丟棄**（`1c125fb:src/lib.rs:339-349`）：`insert()` 在 Arena 填充超過 95% 後，只有 `(op_count & 127) == 0` 才呼叫 `core.put()` 寫入全域表！等同 **128 次寫入有 127 次根本沒進全域快取**，自然換出假性的 100M+ 讀吞吐與高達 15% 的 miss。
2. **未 pin QSBR 讀取（潛在 Use-After-Free）**（`1c125fb:src/lib.rs:263-274`）：`get()` 使用 `Guard::unpinned()`，每 64 次讀取才用 `Ordering::Relaxed` 刷新執行緒 epoch——在嚴格記憶體模型／Miri 下屬於無保護懸垂讀風險。
3. **重度啟發式與 3× 記憶體重複**（`T0 + T1 + T2` 三份複本、`CATA-DC` 退火共享寫入、`16 KB` TLS probation filter）：實測已被 v4/v5 的單複本 `SetTable + EntryControl` 在 `4T Zipf` 用真寫入一致追平甚至超越（`112.31 Mops/s` @ `96.14%` hit）。

### 3.2 「被誤丟的」真矽片級優勢（v5 需要奪回）

| v1 (`1c125fb`) 保留/採用的高效機制 | v5 (`b934615`) 現況問題 | 第一性原理後果（詳見後續章節實測） |
| :--- | :--- | :--- |
| **每執行緒 `GarbageQueue` ＋ `LocalFreeQueue<4096>`**（`qsbr.rs:14-127`, `arena.rs:64-73`） | 改用 [`TaggedSlab::reclaim_scan`](../../../no_std_tool/src/slab.rs#L397-L424) 每 64 次寫入**盲掃 256 格全域陣列**＋ `LocalBatch<16>` 全域鏈結 CAS | 50R/50W Write Churn 4T 退化為 **`6.55 Mops/s`**、P99.9 炸裂（**`206 µs`** @ 8T），且強迫配置 `2×` 記憶體冗餘 |
| **獨立緊湊 `tags: Box<[AtomicU8]>`**（`cache_tier.rs:15,103-112`） | 改為 `CacheSet<4>` AoS 陣列（`[AtomicU64 handle, AtomicU64 meta] × 4`），每次搜尋循序 load 4 個 `handle` 與 `meta` | 無法單指令並排濾波，1T 標籤過濾慢了 **`3.19×–3.37×`** |
| **TLS Hit 路徑零統計原子 RMW** | [`DualCacheFF::get`](../src/lib.rs#L272-L299) 先對全域 `SetTable` 做 `set_version(Acquire)`，命中後又執行 **`shard.tls_hits.fetch_add(Relaxed)`** (`ldadd`) | 連 100% L1 TLS 命中都帶上全域 L2 隨機存取與原子 RMW 延遲 |
| **8-Way 關聯度 ＋ 頻率累積保護**（`cache_tier.rs:14`, `policy.rs`） | 改為預設 `4-Way` ＋ 新條目自帶 **`initial_visited = true`**（[`config.rs:44`](../src/core/config.rs#L44)） | `4-Way` 生日悖論碰撞拉低 Zipf 命中率（`94.1–96.5%` vs `quick_cache 97.5%`），且所有冷掃描一進門就有護盾 |

---

## 4. 結論導向

`DualCache-FF v5` 的設計哲學（`#![no_std]` + `#![forbid(unsafe_code)]` + 零啟發式顯式不變量 + Pure-`Init` Lean 4 證明）方向**完全正確**；目前與 `quick_cache` 的差距，**`0%` 來自安全/無 unsafe 限制，幾乎 `100%` 來自上述 4 項可精準替換的微架構機制**。接下來第 2～5 篇以實測微探針逐一量化每一項的硬體真實代價。
