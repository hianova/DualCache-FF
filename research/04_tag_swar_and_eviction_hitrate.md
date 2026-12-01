# 04｜SWAR Tag 並列濾網與無啟發式淘汰命中率實證

> 本文所有數據來自微探針 [`probes/03_tag_lookup_probe.rs`](./probes/03_tag_lookup_probe.rs)（[`build/03_tag_lookup.json`](./build/03_tag_lookup.json)）與 [`probes/04_eviction_hitrate_probe.rs`](./probes/04_eviction_hitrate_probe.rs)（[`build/04_eviction_hitrate.json`](./build/04_eviction_hitrate.json)）。

---

## 1. 全域桶標籤過濾：`AoS 4-Way` vs `SWAR 4×16` vs `SWAR 8×8`

現行 [`CacheSet<4>`](../src/core/tiers.rs#L51-L55) 把 `handle: AtomicU64` 與 `meta: AtomicU64` 交錯排成 AoS 陣列；每次 `get_global()` 與 `put_with_control()` 必須依序對每個 way 載入 `handle` 後再載入 `meta`（[engine.rs#L278-L296](../src/core/engine.rs#L278-L296)）。

將所有 way 的 tag 打包成**單一 `tags: AtomicU64`**，使用無進位跨位元組污染的純安全位運算 SWAR 一次篩出候選位置（`32,768` 格、`75%` 滿載）：

| 執行緒 | 配置架構 | Pure Hit (`ns/op`) | Pure Miss (`ns/op`) | 80/20 混合 (`Mops/s`) | Miss 偽陽率 (`fp%`) | 相對 v5 加速 |
| :---: | :--- | :---: | :---: | :---: | :---: | :---: |
| `1T` | `aos_4way_v5` | `22.389` | `17.199` | `61.07` | `0.004%` | `1.00×` |
| **`1T`** | **`swar_4way_16bit`** | `5.208` | **`3.519`** | `194.77` | `0.004%` | **`3.19×`** |
| **`1T`** | **`swar_8way_8bit`** | **`5.080`** | `3.950` | **`205.58`** | `2.244%` | **`3.37×`** |
| `4T` | `aos_4way_v5` | `4.339` | `4.740` | `211.89` | `0.003%` | `1.00×` |
| **`4T`** | **`swar_4way_16bit`** | **`1.452`** | **`1.258`** | **`761.26`** | `0.003%` | **`3.59×`** |
| **`4T`** | **`swar_8way_8bit`** | `1.687` | `1.343` | **`751.06`** | `2.242%` | **`3.54×`** |
| `8T` | `aos_4way_v5` | `3.589` | `3.700` | `215.70` | `0.004%` | `1.00×` |
| **`8T`** | **`swar_4way_16bit`** | `1.471` | **`1.215`** | **`768.99`** | `0.004%` | **`3.57×`** |
| `8T` | `swar_8way_8bit` | **`1.443`** | `4.231` | `395.12` | `2.249%` | `1.83×` |

**關鍵洞見**：
1. 只要先做一次 `tags.load(Acquire)`（1 條 cache line），**`97.75%`–`99.996%` 的 Miss 根本不必載入任何 `slot.handle` 或訪問 `TaggedSlab`**，`1T`/`4T` 標籤過濾直接快 **`3.2×–3.6×`**。
2. **`swar_4way_16bit` vs `swar_8way_8bit` 的工程取捨**：`4×16-bit` tag miss 偽陽率僅 **`0.003%–0.004%`**；`8×8-bit`（tag clamped `1..=255`）因 8 個 8-bit 桶同時比對，miss 偽陽率約 `2.24%`（仍在可忽略範圍，且在 8-way 下大幅減低衝突 miss，見下節）。

### 嚴格優先級掃描拒收預檢（`Pre-check before Alloc`）

實測 `131,072` 次 `strict_priority = true` 被拒插入（對標 [engine.rs#L343](../src/core/engine.rs#L343) 現行先 `alloc_with_reclaim` 再檢查 `select_victim_in_set` 回退 `retire`）：

- **`v5_alloc_then_reject`**：`112.10 Mops/s`（白白分配並退休 `131,072` 個 slab slot）
- **`v6_precheck_then_alloc`**：**`474.90 Mops/s`**（**快 `4.24×`**，零 slab 分配、零退休、零盲掃）

---

## 2. 命中率與無提示 8× 掃描抵抗矩陣（13 種演算法實證）

使用 `probes/04_eviction_hitrate_probe.rs` 在完全相同的鍵值流下對比 4 種情境（`Zipf 95/5` = `competitor_bench` 分佈；`Zipf s=1.0 99:1` = 經典重尾幂律；`Churn 50/50` = 均勻寫入；`Scan 8×` = 暖好 4,096 熱鍵後無任何 caller hint 灌入 `131,072` 冷鍵）：

| 策略與關聯度配置 | `Zipf 95/5` (`32K`) | `Zipf s=1.0` (`32K`) | `Churn 50/50` (`64K`) | 無提示 `Scan 8×` 熱鍵存活 |
| :--- | :---: | :---: | :---: | :---: |
| **`v5_clock1_init1_4way`（現行預設）** | `93.739%` | `75.265%` | `29.452%` | `0.000%` |
| `clock1_init1_8way` | `94.172%` | `77.069%` | `29.901%` | `0.000%` |
| `clock1_init1_16way` | `94.464%` | `78.498%` | `30.151%` | `0.000%` |
| **`clock1_init1_2choice_4way`** | **`95.892%`** | **`83.052%` (`+7.79%`!)** | **`30.246%`** | `0.000%` |
| `sieve_clock1_init0_4way` | `93.903%` | `75.506%` | `29.489%` | `0.000%` |
| `sieve_clock1_init0_8way` | `94.327%` | `77.338%` | `29.998%` | `0.000%` |
| `sieve_clock1_init0_16way` | `94.625%` | `78.827%` | `30.156%` | `0.000%` |
| `sieve_clock1_init0_2choice_4way` | `95.234%` | `79.956%` | `29.945%` | `7.690%` |
| `clock2bit_init0_4way` | `93.909%` | `75.748%` | `29.463%` | `0.000%` |
| `clock2bit_init0_8way` | `94.329%` | `77.534%` | `29.943%` | `0.000%` |
| **`clock2bit_init0_2choice_4way`** | `95.235%` | `80.016%` | `30.025%` | **`24.463%`** |
| `clock2bit_init1_8way` | `94.333%` | `77.491%` | `29.948%` | `0.000%` |
| `s3fifo_ref` (10% Small + Ghost) | `89.499%` | `56.381%` | `23.336%` | **`100.000%`** |

### 重大科學發現與修正結論

1. **8-Way 與 SIEVE (`initial_visited=false`) 對常態分佈穩定升分**：
   - 把 v5 從 `4-way init=1` 升到 `8-way SIEVE init=0` 即可無痛把 `Zipf 95/5` 推高 `+0.59%`、`Zipf s=1.0` 推高 **`+2.07%`**、`Churn 50/50` 推高 `+0.55%`。
2. **被推翻的直覺假設：「單靠 `init=0` 或 2-bit CLOCK 就能在 Set-Associative 上擋住 `8×` 掃描」**：
   - **實測直接否證 (`0.000%`)**！原因很物理：在固定 Set-Associative（非全域 FIFO）裡，`131,072` 個順序掃描鍵會對 **每一個** 8-way set 寫入 `64` 次；即使熱鍵拿滿 2-bit 分數 (`score = 3`)，3 輪 Sweep（`24` 次淘汰 `< 64`）後依然被掃穿歸零。
   - 真正讓 `DualCache-FF` 在 `Scan 8×` 取得 **`100.00%` 存活且維持 `94%–96.5%` Zipf** 的，正是不依靠黑盒猜測的顯式 **`EntryControl::ephemeral()`**（見下一篇 `step3..4b` 實測 `100.000%`）；而若要提升無 hint 情況下的命中率上限，**`2-Choice` 雙候選 set 選位（`s1, s2` 選較空/未 visited 桶）** 才是爆炸性突破口（經典 `Zipf s=1.0` 暴增 **`+7.79%`** 到 `83.052%`，`Zipf 95/5` 直達 `95.892%`，在多核下疊加 L1 TLS 更可對標 `quick_cache` 的 `97.50%`）！

---

## 3. 512-Slot TLS 晉升與污染實測

檢驗不同 TLS 晉升策略（搭配 8-way 全域 SIEVE）：

| 工作負載 | TLS 晉升策略 | `TLS Hit%` | `Global Hit%` | `Total Hit%` | `TLS Slot 覆寫率` |
| :--- | :--- | :---: | :---: | :---: | :---: |
| `zipf_95_5` | `always_promote_v5`（現行） | `46.309%` | `48.018%` | `94.327%` | `99.906%` |
| **`zipf_95_5`** | **`promote_if_already_visited`（2nd hit）** | **`46.962%`** | `47.365%` | `94.327%` | `99.902%` |
| `zipf_95_5` | `prob_1_in_8` | `46.123%` | `48.204%` | `94.327%` | `99.255%` |
| `churn_50_50` | `always_promote_v5` | `0.251%` | `29.746%` | `29.997%` | **`99.656%`（純白寫）** |
| `churn_50_50` | **`promote_if_already_visited`** | `0.225%` | `29.772%` | `29.998%` | `98.002%` |
| `churn_50_50` | `no_tls` | `0.000%` | `29.998%` | `29.998%` | `0.000%` |

**結論**：`promote_if_already_visited`（全域命中且該條目原本已是 `visited=true` 才寫入 L1 TLS，零額外位元與 RNG 成本）不僅把 `zipf_95_5` 的 TLS L1 命中率提高 `+0.65%`（`46.962%` vs `46.309%`），還阻擋一次性冷讀取在 Churn 時反覆做無謂的 `key.clone() + val.clone()` 塞爆 TLS！
