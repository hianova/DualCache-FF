/-
  DualCache/Theory.lean — Pure-Init Lean 4.36.0 Formal Specification & Proofs
  for DualCache-FF v4 (Zero-Heuristic Single-Copy Deterministic Cache Engine).

  Pure-Init formal proof module without escape hatches.
-/

namespace DualCache.Theory

/-- Sentinel bit pattern for empty associative slot (`u64::MAX`). -/
def EMPTY_RAW : Nat := 18446744073709551615

/-- Transient exclusive lock pattern while mutating `(handle, meta)` (`index == u32::MAX`). -/
def INSTALLING_RAW : Nat := 4294967295

/-- Slab sentinel index (`u32::MAX`). -/
def SENTINEL_IDX : Nat := 4294967295

theorem installing_ne_empty : INSTALLING_RAW ≠ EMPTY_RAW := by decide

theorem installing_is_sentinel : INSTALLING_RAW % 4294967296 = SENTINEL_IDX := by decide

/-- Bit-field constants matching `DualCache-FF/src/core/policy.rs`. -/
def POW16 : Nat := 65536
def PRIO_BOUND : Nat := 128
def DIST_BOUND : Nat := 16777216

/-- Pack `(tag, visited, prio, pin, dist)` into a single 64-bit word. -/
def packMeta (tag : Nat) (visited : Bool) (prio pin dist : Nat) : Nat :=
  let v := if visited then 1 else 0
  tag + v * 65536 + prio * 131072 + pin * 16777216 + dist * 1099511627776

def tagOf (m : Nat) : Nat := m % 65536
def visitedOf (m : Nat) : Bool := (m / 65536) % 2 == 1
def prioOf (m : Nat) : Nat := (m / 131072) % 128
def pinOf (m : Nat) : Nat := (m / 16777216) % 65536
def distOf (m : Nat) : Nat := (m / 1099511627776) % 16777216

/-- Mark visited bit `0 -> 1` in-place without changing any other field. -/
def markVisited (m : Nat) : Nat :=
  if visitedOf m then m else m + 65536

private theorem div_add_mul_lt (a q K : Nat) (hK : K > 0) (ha : a < K) :
    (a + q * K) / K = q := by
  rw [Nat.add_mul_div_right a q hK, Nat.div_eq_of_lt ha, Nat.zero_add]

private theorem mod_add_mul_lt (a q K : Nat) (ha : a < K) :
    (a + q * K) % K = a := by
  rw [Nat.add_mul_mod_self_right, Nat.mod_eq_of_lt ha]

theorem tagOf_packMeta (tag : Nat) (visited : Bool) (prio pin dist : Nat)
    (htag : tag < POW16) :
    tagOf (packMeta tag visited prio pin dist) = tag := by
  unfold POW16 at htag
  unfold tagOf packMeta
  have hrew : tag + (if visited then 1 else 0) * 65536 + prio * 131072 + pin * 16777216 + dist * 1099511627776
      = tag + ((if visited then 1 else 0) + prio * 2 + pin * 256 + dist * 16777216) * 65536 := by
    simp only [Nat.add_mul, Nat.mul_assoc]
    omega
  rw [hrew]
  exact mod_add_mul_lt tag _ 65536 htag

theorem visitedOf_packMeta (tag : Nat) (visited : Bool) (prio pin dist : Nat)
    (htag : tag < POW16) :
    visitedOf (packMeta tag visited prio pin dist) = visited := by
  unfold POW16 at htag
  unfold visitedOf packMeta
  have hrew : tag + (if visited then 1 else 0) * 65536 + prio * 131072 + pin * 16777216 + dist * 1099511627776
      = tag + ((if visited then 1 else 0) + prio * 2 + pin * 256 + dist * 16777216) * 65536 := by
    simp only [Nat.add_mul, Nat.mul_assoc]
    omega
  rw [hrew, div_add_mul_lt tag _ 65536 (by decide) htag]
  cases visited <;> simp <;> omega

theorem prioOf_packMeta (tag : Nat) (visited : Bool) (prio pin dist : Nat)
    (htag : tag < POW16) (hprio : prio < PRIO_BOUND) :
    prioOf (packMeta tag visited prio pin dist) = prio := by
  unfold POW16 at htag
  unfold PRIO_BOUND at hprio
  unfold prioOf packMeta
  have hlow : tag + (if visited then 1 else 0) * 65536 < 131072 := by
    cases visited <;> simp <;> omega
  have hrew : tag + (if visited then 1 else 0) * 65536 + prio * 131072 + pin * 16777216 + dist * 1099511627776
      = (tag + (if visited then 1 else 0) * 65536) +
        (prio + (pin + dist * 65536) * 128) * 131072 := by
    simp only [Nat.add_mul, Nat.mul_assoc]
    omega
  rw [hrew, div_add_mul_lt _ _ 131072 (by decide) hlow]
  exact mod_add_mul_lt prio _ 128 hprio

theorem pinOf_packMeta (tag : Nat) (visited : Bool) (prio pin dist : Nat)
    (htag : tag < POW16) (hprio : prio < PRIO_BOUND) (hpin : pin < POW16) :
    pinOf (packMeta tag visited prio pin dist) = pin := by
  unfold POW16 at htag hpin
  unfold PRIO_BOUND at hprio
  unfold pinOf packMeta
  have hlow : tag + (if visited then 1 else 0) * 65536 + prio * 131072 < 16777216 := by
    cases visited <;> simp <;> omega
  have hrew : tag + (if visited then 1 else 0) * 65536 + prio * 131072 + pin * 16777216 + dist * 1099511627776
      = (tag + (if visited then 1 else 0) * 65536 + prio * 131072) +
        (pin + dist * 65536) * 16777216 := by
    simp only [Nat.add_mul, Nat.mul_assoc]
    omega
  rw [hrew, div_add_mul_lt _ _ 16777216 (by decide) hlow]
  exact mod_add_mul_lt pin _ 65536 hpin

theorem distOf_packMeta (tag : Nat) (visited : Bool) (prio pin dist : Nat)
    (htag : tag < POW16) (hprio : prio < PRIO_BOUND) (hpin : pin < POW16)
    (hdist : dist < DIST_BOUND) :
    distOf (packMeta tag visited prio pin dist) = dist := by
  unfold POW16 at htag hpin
  unfold PRIO_BOUND at hprio
  unfold DIST_BOUND at hdist
  unfold distOf packMeta
  have hlow : tag + (if visited then 1 else 0) * 65536 + prio * 131072 + pin * 16777216 < 1099511627776 := by
    cases visited <;> simp <;> omega
  have hrew : tag + (if visited then 1 else 0) * 65536 + prio * 131072 + pin * 16777216 + dist * 1099511627776
      = (tag + (if visited then 1 else 0) * 65536 + prio * 131072 + pin * 16777216) + dist * 1099511627776 := by
    omega
  rw [hrew, div_add_mul_lt _ _ 1099511627776 (by decide) hlow]
  exact Nat.mod_eq_of_lt hdist

theorem markVisited_read_silent (m : Nat) (h : visitedOf m = true) :
    markVisited m = m := by
  simp [markVisited, h]

theorem markVisited_idempotent (m : Nat) :
    markVisited (markVisited m) = markVisited m := by
  unfold markVisited visitedOf
  by_cases hv : ((m / 65536) % 2 == 1)
  · simp [hv]
  · have hmod0 : (m / 65536) % 2 = 0 := by
      have : (m / 65536) % 2 < 2 := Nat.mod_lt _ (by decide)
      simp at hv; omega
    have hdiv : (m + 65536) / 65536 = m / 65536 + 1 := Nat.add_div_right m (by decide)
    simp only [hv, Bool.false_eq_true, ↓reduceIte, hdiv]
    simp; omega

theorem markVisited_preserves_pin (m : Nat) :
    pinOf (markVisited m) = pinOf m := by
  unfold markVisited visitedOf pinOf
  by_cases hv : ((m / 65536) % 2 == 1)
  · simp [hv]
  · have hmod0 : (m / 65536) % 2 = 0 := by
      have : (m / 65536) % 2 < 2 := Nat.mod_lt _ (by decide)
      simp at hv; omega
    have hr : m % 65536 + ((m / 65536 / 2) % 128) * 131072 + 65536 < 16777216 := by
      have h1 : m % 65536 < 65536 := Nat.mod_lt _ (by decide)
      have h2 : (m / 65536 / 2) % 128 < 128 := Nat.mod_lt _ (by decide)
      omega
    have hm_decomp : m = (m % 65536 + ((m / 65536 / 2) % 128) * 131072) +
        (m / 65536 / 2 / 128) * 16777216 := by
      have h0 := Nat.mod_add_div' m 65536
      have h1 : m / 65536 = 2 * (m / 65536 / 2) := by
        have hx := Nat.div_add_mod (m / 65536) 2
        rw [hmod0, Nat.add_zero] at hx; exact hx.symm
      have h2 := Nat.mod_add_div' (m / 65536 / 2) 128
      omega
    have hm1_eq : m + 65536 = (m % 65536 + ((m / 65536 / 2) % 128) * 131072 + 65536) +
        (m / 65536 / 2 / 128) * 16777216 := by omega
    have hlow0 : m % 65536 + ((m / 65536 / 2) % 128) * 131072 < 16777216 := by omega
    have hdiv_eq : m / 65536 / 2 / 128 = m / 16777216 := by
      rw [Nat.div_div_eq_div_mul, Nat.div_div_eq_div_mul]
    have hdiv : (m + 65536) / 16777216 = m / 16777216 := by
      rw [hm1_eq, div_add_mul_lt _ _ 16777216 (by decide) hr, hdiv_eq]
    simp [hv, hdiv]

theorem markVisited_preserves_prio (m : Nat) :
    prioOf (markVisited m) = prioOf m := by
  unfold markVisited visitedOf prioOf
  by_cases hv : ((m / 65536) % 2 == 1)
  · simp [hv]
  · have hmod0 : (m / 65536) % 2 = 0 := by
      have : (m / 65536) % 2 < 2 := Nat.mod_lt _ (by decide)
      simp at hv; omega
    have hr : m % 65536 + 65536 < 131072 := by
      have : m % 65536 < 65536 := Nat.mod_lt _ (by decide)
      omega
    have hm_decomp : m = m % 65536 + (m / 65536 / 2) * 131072 := by
      have h0 := Nat.mod_add_div' m 65536
      have h1 : m / 65536 = 2 * (m / 65536 / 2) := by
        have hx := Nat.div_add_mod (m / 65536) 2
        rw [hmod0, Nat.add_zero] at hx; exact hx.symm
      omega
    have hm1_eq : m + 65536 = (m % 65536 + 65536) + (m / 65536 / 2) * 131072 := by omega
    have hdiv_eq : m / 65536 / 2 = m / 131072 := by
      rw [Nat.div_div_eq_div_mul]
    have hdiv : (m + 65536) / 131072 = m / 131072 := by
      rw [hm1_eq, div_add_mul_lt _ _ 131072 (by decide) hr, hdiv_eq]
    simp [hv, hdiv]

/-- Logical state of one way in an associative cache set. -/
structure SlotState where
  tag : Nat
  visited : Bool
  prio : Nat
  pin : Nat
  dist : Nat

/-- Result of deterministic victim selection. -/
structure VictimDecision where
  way : Nat
  nextHand : Nat
  clearCount : Nat

/-- Indexed representation preserving original way indices across hand rotation. -/
def indexedSlots (metas : List SlotState) : List (Nat × SlotState) :=
  let rec go (idx : Nat) : List SlotState → List (Nat × SlotState)
    | [] => []
    | s :: rest => (idx, s) :: go (idx + 1) rest
  go 0 metas

theorem indexedSlots_go_mem (idx : Nat) (metas : List SlotState) (w : Nat) (s : SlotState) :
    (w, s) ∈ indexedSlots.go idx metas →
      idx ≤ w ∧ w < idx + metas.length ∧ metas[w - idx]? = some s := by
  induction metas generalizing idx with
  | nil => simp [indexedSlots.go]
  | cons hd tl ih =>
      intro hmem
      simp only [indexedSlots.go, List.mem_cons, Prod.mk.injEq] at hmem
      rcases hmem with ⟨rfl, rfl⟩ | htl
      · refine ⟨Nat.le_refl _, by simp, by simp⟩
      · have hres := ih (idx + 1) htl
        have hlt : idx < w := Nat.lt_of_lt_of_le (Nat.lt_succ_self idx) hres.1
        have hsub : w - idx = (w - (idx + 1)) + 1 := by omega
        refine ⟨Nat.le_of_lt hlt, by simp; omega, ?_⟩
        rw [hsub]
        simpa [List.length_cons] using hres.2.2

theorem indexedSlots_mem (metas : List SlotState) (w : Nat) (s : SlotState) :
    (w, s) ∈ indexedSlots metas → w < metas.length ∧ metas[w]? = some s := by
  intro hmem
  have h := indexedSlots_go_mem 0 metas w s hmem
  exact ⟨by simpa using h.2.1, by simpa using h.2.2⟩

private theorem mem_indexedSlots_of_getElem (metas : List SlotState) (i : Nat) (hi : i < metas.length) :
    (i, metas[i]) ∈ indexedSlots metas := by
  have hgo : ∀ idx ls (j : Nat) (hj : j < ls.length),
      (idx + j, ls[j]) ∈ indexedSlots.go idx ls := by
    intro idx ls
    induction ls generalizing idx with
    | nil => intro j hj; simp at hj
    | cons a as iha =>
        intro j hj
        cases j with
        | zero => simp [indexedSlots.go]
        | succ j' =>
            simp only [indexedSlots.go, List.mem_cons]
            right
            have hadd : idx + (j' + 1) = (idx + 1) + j' := by omega
            rw [hadd]
            exact iha (idx + 1) j' (Nat.lt_of_succ_lt_succ hj)
  have h0 := hgo 0 metas i hi
  rw [Nat.zero_add] at h0
  exact h0

def rotateList {α : Type} (xs : List α) (k : Nat) : List α :=
  xs.drop k ++ xs.take k

theorem rotateList_mem {α : Type} (xs : List α) (k : Nat) (x : α) :
    x ∈ rotateList xs k → x ∈ xs := by
  unfold rotateList
  intro h
  rcases List.mem_append.mp h with hd | ht
  · exact List.mem_of_mem_drop hd
  · exact List.mem_of_mem_take ht

theorem mem_rotateList {α : Type} (xs : List α) (k : Nat) (x : α) (hx : x ∈ xs) :
    x ∈ rotateList xs k := by
  unfold rotateList
  rw [List.mem_append]
  have hsplit := List.take_append_drop k xs
  have hmem_split : x ∈ xs.take k ++ xs.drop k := by rw [hsplit]; exact hx
  rcases List.mem_append.mp hmem_split with h1 | h2
  · exact Or.inr h1
  · exact Or.inl h2

/-- Argmin of priorities over a non-empty list of indexed slots. -/
def minPrioAux (cur : Nat) : List (Nat × SlotState) → Nat
  | [] => cur
  | (_, s) :: rest => minPrioAux (Nat.min cur s.prio) rest

theorem minPrioAux_le_init (cur : Nat) (xs : List (Nat × SlotState)) :
    minPrioAux cur xs ≤ cur := by
  induction xs generalizing cur with
  | nil => simp [minPrioAux]
  | cons hd tl ih => exact Nat.le_trans (ih _) (Nat.min_le_left _ _)

theorem minPrioAux_le_mem (cur : Nat) (xs : List (Nat × SlotState)) (p : Nat × SlotState) :
    p ∈ xs → minPrioAux cur xs ≤ p.2.prio := by
  induction xs generalizing cur with
  | nil => simp
  | cons hd tl ih =>
      intro hmem
      simp only [List.mem_cons] at hmem
      rcases hmem with rfl | htl
      · exact Nat.le_trans (minPrioAux_le_init _ tl) (Nat.min_le_right _ _)
      · exact ih _ htl

theorem minPrioAux_attained (u0 : Nat × SlotState) (us : List (Nat × SlotState)) :
    ∃ x ∈ u0 :: us, x.2.prio = minPrioAux u0.2.prio us := by
  induction us generalizing u0 with
  | nil => exact ⟨u0, by simp, rfl⟩
  | cons hd tl ih =>
      dsimp [minPrioAux]
      by_cases hle : u0.2.prio ≤ hd.2.prio
      · have hmin : Nat.min u0.2.prio hd.2.prio = u0.2.prio := Nat.min_eq_left hle
        rw [hmin]
        rcases ih u0 with ⟨x, hx, hpx⟩
        rcases List.mem_cons.mp hx with hxy | htl
        · subst hxy; exact ⟨x, by simp, hpx⟩
        · exact ⟨x, List.mem_cons.mpr (Or.inr (List.mem_cons.mpr (Or.inr htl))), hpx⟩
      · have hmin : Nat.min u0.2.prio hd.2.prio = hd.2.prio :=
          Nat.min_eq_right (Nat.le_of_lt (Nat.not_le.mp hle))
        rw [hmin]
        rcases ih hd with ⟨x, hx, hpx⟩
        exact ⟨x, List.mem_cons.mpr (Or.inr hx), hpx⟩

/-- Argmax of `dist` over a non-empty list of candidate slots. -/
def maxDistPick (best : Nat × SlotState) : List (Nat × SlotState) → Nat × SlotState
  | [] => best
  | cur :: rest =>
      if cur.2.dist > best.2.dist then maxDistPick cur rest else maxDistPick best rest

theorem maxDistPick_mem (best : Nat × SlotState) (xs : List (Nat × SlotState)) :
    maxDistPick best xs = best ∨ maxDistPick best xs ∈ xs := by
  induction xs generalizing best with
  | nil => simp [maxDistPick]
  | cons hd tl ih =>
      dsimp [maxDistPick]
      by_cases hgt : hd.2.dist > best.2.dist
      · simp only [hgt, ↓reduceIte]
        rcases ih hd with h | h
        · right; exact List.mem_cons.mpr (Or.inl h)
        · right; exact List.mem_cons.mpr (Or.inr h)
      · simp only [hgt, ↓reduceIte]
        rcases ih best with h | h
        · left; exact h
        · right; exact List.mem_cons.mpr (Or.inr h)

theorem maxDistPick_ge_init (best : Nat × SlotState) (xs : List (Nat × SlotState)) :
    best.2.dist ≤ (maxDistPick best xs).2.dist := by
  induction xs generalizing best with
  | nil => simp [maxDistPick]
  | cons hd tl ih =>
      dsimp [maxDistPick]
      by_cases hgt : hd.2.dist > best.2.dist
      · simp only [hgt, ↓reduceIte]; exact Nat.le_trans (Nat.le_of_lt hgt) (ih hd)
      · simp only [hgt, ↓reduceIte]; exact ih best

theorem maxDistPick_ge_mem (best : Nat × SlotState) (xs : List (Nat × SlotState))
    (q : Nat × SlotState) (hq : q ∈ xs) :
    q.2.dist ≤ (maxDistPick best xs).2.dist := by
  induction xs generalizing best with
  | nil => simp at hq
  | cons hd tl ih =>
      dsimp [maxDistPick]
      simp only [List.mem_cons] at hq
      by_cases hgt : hd.2.dist > best.2.dist
      · simp only [hgt, ↓reduceIte]
        rcases hq with heq | htl
        · rw [heq]; exact maxDistPick_ge_init hd tl
        · exact ih hd htl
      · simp only [hgt, ↓reduceIte]
        rcases hq with heq | htl
        · rw [heq]; exact Nat.le_trans (Nat.not_lt.mp hgt) (maxDistPick_ge_init best tl)
        · exact ih best htl

/-- First candidate with `visited = false` in CLOCK scan, tracking cleared count. -/
def clockFindUnvisited (cleared : Nat) :
    List (Nat × SlotState) → Option (Nat × SlotState × Nat)
  | [] => none
  | (w, s) :: rest =>
      if !s.visited then some (w, s, cleared) else clockFindUnvisited (cleared + 1) rest

theorem clockFindUnvisited_spec (cleared : Nat) (xs : List (Nat × SlotState))
    (w : Nat) (s : SlotState) (c : Nat) :
    clockFindUnvisited cleared xs = some (w, s, c) →
      (w, s) ∈ xs ∧ s.visited = false ∧ c ≤ cleared + xs.length := by
  induction xs generalizing cleared with
  | nil => simp [clockFindUnvisited]
  | cons hd tl ih =>
      rcases hd with ⟨w0, s0⟩
      dsimp [clockFindUnvisited]
      by_cases hv : s0.visited
      · simp only [hv, Bool.not_true, Bool.false_eq_true, ↓reduceIte]
        intro hrec
        have h := ih (cleared + 1) hrec
        refine ⟨List.mem_cons.mpr (Or.inr h.1), h.2.1, ?_⟩
        omega
      · have hf : s0.visited = false := Bool.eq_false_iff.mpr hv
        simp only [hf, Bool.not_false, ↓reduceIte, Option.some.injEq, Prod.mk.injEq]
        rintro ⟨rfl, rfl, rfl⟩
        exact ⟨by simp, hf, by simp⟩

/-- Helper dispatching lookahead vs CLOCK on a non-empty minimum-priority candidate list. -/
def selectFromCandidates (ways : Nat) (c0 : Nat × SlotState) (cs : List (Nat × SlotState)) :
    VictimDecision :=
  let cands := c0 :: cs
  if cands.any (fun p => p.2.dist > 0) then
    let pick := maxDistPick c0 cs
    { way := pick.1, nextHand := (pick.1 + 1) % ways, clearCount := 0 }
  else
    match clockFindUnvisited 0 cands with
    | some (w, _, cleared) =>
        { way := w, nextHand := (w + 1) % ways, clearCount := cleared }
    | none =>
        { way := c0.1, nextHand := (c0.1 + 1) % ways, clearCount := cands.length }

theorem selectFromCandidates_mem (ways : Nat) (c0 : Nat × SlotState) (cs : List (Nat × SlotState)) :
    ∃ s, ((selectFromCandidates ways c0 cs).way, s) ∈ c0 :: cs ∧
         (selectFromCandidates ways c0 cs).nextHand = ((selectFromCandidates ways c0 cs).way + 1) % ways := by
  unfold selectFromCandidates
  dsimp only
  by_cases hany : (c0 :: cs).any (fun p => p.2.dist > 0)
  · simp only [hany, ↓reduceIte]
    have hmem : maxDistPick c0 cs ∈ c0 :: cs := by
      rcases maxDistPick_mem c0 cs with h | h
      · rw [h]; exact List.mem_cons.mpr (Or.inl rfl)
      · exact List.mem_cons.mpr (Or.inr h)
    exact ⟨(maxDistPick c0 cs).2, hmem, trivial⟩
  · simp only [hany, Bool.false_eq_true, ↓reduceIte]
    cases hclk : clockFindUnvisited 0 (c0 :: cs) with
    | some res =>
        rcases res with ⟨w, s0, c⟩
        have hs := clockFindUnvisited_spec 0 (c0 :: cs) w s0 c hclk
        exact ⟨s0, hs.1, rfl⟩
    | none =>
        exact ⟨c0.2, List.mem_cons.mpr (Or.inl rfl), rfl⟩

/-- Pure zero-heuristic victim selection matching `select_victim_in_set` in Rust. -/
def selectVictim (metas : List SlotState) (hand incomingPrio : Nat)
    (strictPriority : Bool) : Option VictimDecision :=
  if metas.length == 0 then
    none
  else
    let ordered := rotateList (indexedSlots metas) (hand % metas.length)
    match ordered.filter (fun p => p.2.pin == 0) with
    | [] => none
    | u0 :: us =>
        let mp := minPrioAux u0.2.prio us
        if strictPriority && incomingPrio < mp then
          none
        else
          match (u0 :: us).filter (fun p => p.2.prio == mp) with
          | [] => none
          | c0 :: cs => some (selectFromCandidates metas.length c0 cs)

theorem selectVictim_all_pinned_none (metas : List SlotState) (hand incomingPrio : Nat)
    (strict : Bool) (hpinned : ∀ s ∈ metas, s.pin > 0) :
    selectVictim metas hand incomingPrio strict = none := by
  unfold selectVictim
  by_cases hw : metas.length == 0
  · simp [hw]
  · simp only [hw, Bool.false_eq_true, ↓reduceIte]
    have hfilt : (rotateList (indexedSlots metas) (hand % metas.length)).filter
        (fun p => p.2.pin == 0) = [] := by
      rw [List.filter_eq_nil_iff]
      intro p hp
      have hidx := rotateList_mem _ _ _ hp
      have hspec := indexedSlots_mem metas p.1 p.2 hidx
      have hmem : p.2 ∈ metas := List.mem_of_getElem? hspec.2
      have hpos := hpinned p.2 hmem
      simp; omega
    simp [hfilt]

/-- Every decision returned by `selectVictim` names a valid in-bounds unpinned slot attaining
    the minimum priority among all unpinned slots in the set. -/
theorem selectVictim_invariants (metas : List SlotState) (hand incomingPrio : Nat)
    (strict : Bool) (dec : VictimDecision)
    (hsel : selectVictim metas hand incomingPrio strict = some dec) :
    ∃ s, metas[dec.way]? = some s ∧ dec.way < metas.length ∧ dec.nextHand < metas.length ∧
         s.pin = 0 ∧ (∀ q ∈ metas, q.pin = 0 → s.prio ≤ q.prio) ∧
         (strict = true → s.prio ≤ incomingPrio) := by
  unfold selectVictim at hsel
  dsimp only at hsel
  split at hsel
  · simp at hsel
  · rename_i hw_ne
    have hlen : metas.length > 0 := Nat.pos_of_ne_zero (by simpa using hw_ne)
    split at hsel
    · simp at hsel
    · rename_i u0 us hunp
      split at hsel
      · simp at hsel
      · rename_i hguard_neg
        split at hsel
        · simp at hsel
        · rename_i c0 cs hc
          simp only [Option.some.injEq] at hsel
          subst hsel
          rcases selectFromCandidates_mem metas.length c0 cs with ⟨s, hsmem, hnh⟩
          have hs_cands : ((selectFromCandidates metas.length c0 cs).way, s) ∈
              (u0 :: us).filter (fun p => p.2.prio == minPrioAux u0.2.prio us) := hc ▸ hsmem
          have hfilt := List.mem_filter.mp hs_cands
          have hunp_spec := List.mem_filter.mp (hunp ▸ hfilt.1)
          have hs_idx := rotateList_mem _ _ _ hunp_spec.1
          have hs_orig := indexedSlots_mem metas _ s hs_idx
          have hs_pin : s.pin = 0 := by simpa using hunp_spec.2
          have hs_prio : s.prio = minPrioAux u0.2.prio us := by simpa using hfilt.2
          refine ⟨s, hs_orig.2, hs_orig.1, by rw [hnh]; exact Nat.mod_lt _ hlen, hs_pin, ?_, ?_⟩
          · intro q hq hqpin
            rcases List.getElem_of_mem hq with ⟨i, hi, rfl⟩
            have hi_ord := mem_rotateList _ (hand % metas.length) _ (mem_indexedSlots_of_getElem metas i hi)
            have hi_unp : (i, metas[i]) ∈ u0 :: us := by
              rw [← hunp]
              exact List.mem_filter.mpr ⟨hi_ord, by simpa using hqpin⟩
            rw [hs_prio]
            rcases List.mem_cons.mp hi_unp with h0 | hrest
            · rw [← h0]; exact minPrioAux_le_init _ _
            · exact minPrioAux_le_mem _ _ _ hrest
          · intro hst
            rw [hs_prio]
            rw [hst] at hguard_neg
            simp only [Bool.true_and, decide_eq_true_eq, Nat.not_lt] at hguard_neg
            exact hguard_neg

theorem selectVictim_never_evicts_pinned (metas : List SlotState) (hand incomingPrio : Nat)
    (strict : Bool) (dec : VictimDecision)
    (hsel : selectVictim metas hand incomingPrio strict = some dec) :
    ∃ s, metas[dec.way]? = some s ∧ s.pin = 0 := by
  rcases selectVictim_invariants metas hand incomingPrio strict dec hsel with
    ⟨s, hm, _, _, hpin, _, _⟩
  exact ⟨s, hm, hpin⟩

theorem selectVictim_priority_monotone (metas : List SlotState) (hand incomingPrio : Nat)
    (strict : Bool) (dec : VictimDecision)
    (hsel : selectVictim metas hand incomingPrio strict = some dec) :
    ∀ s q, metas[dec.way]? = some s → q ∈ metas → q.pin = 0 → s.prio ≤ q.prio := by
  intro s q hms hq hqpin
  rcases selectVictim_invariants metas hand incomingPrio strict dec hsel with
    ⟨s', hm', _, _, _, hmin, _⟩
  rw [hms] at hm'
  cases hm'
  exact hmin q hq hqpin

theorem selectVictim_strict_priority_guard (metas : List SlotState) (hand incomingPrio : Nat)
    (dec : VictimDecision) (hsel : selectVictim metas hand incomingPrio true = some dec) :
    ∀ s, metas[dec.way]? = some s → s.prio ≤ incomingPrio := by
  intro s hms
  rcases selectVictim_invariants metas hand incomingPrio true dec hsel with
    ⟨s', hm', _, _, _, _, hguard⟩
  rw [hms] at hm'
  cases hm'
  exact hguard rfl

/-- Whenever `strictPriority = false` and at least one unpinned way exists, `selectVictim`
    always terminates cleanly with an in-bounds decision. -/
theorem selectVictim_terminates_unpinned (metas : List SlotState) (hand incomingPrio : Nat)
    (hex : ∃ s ∈ metas, s.pin = 0) :
    ∃ dec, selectVictim metas hand incomingPrio false = some dec ∧
           dec.way < metas.length ∧ dec.nextHand < metas.length := by
  rcases hex with ⟨s0, hs0_mem, hs0_pin⟩
  have hne_len : metas.length ≠ 0 := by
    intro h0; rw [List.length_eq_zero_iff] at h0; subst h0; simp at hs0_mem
  have hlen : metas.length > 0 := Nat.pos_of_ne_zero hne_len
  have hunp_ne : (rotateList (indexedSlots metas) (hand % metas.length)).filter
      (fun p => p.2.pin == 0) ≠ [] := by
    rcases List.getElem_of_mem hs0_mem with ⟨i, hi, rfl⟩
    have hi_ord := mem_rotateList _ (hand % metas.length) _ (mem_indexedSlots_of_getElem metas i hi)
    have hi_unp : (i, metas[i]) ∈ (rotateList (indexedSlots metas) (hand % metas.length)).filter
        (fun p => p.2.pin == 0) :=
      List.mem_filter.mpr ⟨hi_ord, by simpa using hs0_pin⟩
    intro hnil; rw [hnil] at hi_unp; simp at hi_unp
  unfold selectVictim
  have hlen_bool : (metas.length == 0) = false := by
    cases h : metas.length with
    | zero => exact absurd h hne_len
    | succ _ => rfl
  simp only [hlen_bool, Bool.false_eq_true, ↓reduceIte]
  split
  · rename_i hnil; exact absurd hnil hunp_ne
  · rename_i u0 us hunp
    simp only [Bool.false_and, Bool.false_eq_true, ↓reduceIte]
    have hc_ne : (u0 :: us).filter (fun p => p.2.prio == minPrioAux u0.2.prio us) ≠ [] := by
      rcases minPrioAux_attained u0 us with ⟨x, hx, hpx⟩
      have hx_in : x ∈ (u0 :: us).filter (fun p => p.2.prio == minPrioAux u0.2.prio us) :=
        List.mem_filter.mpr ⟨hx, by simpa using hpx⟩
      intro hnil; rw [hnil] at hx_in; simp at hx_in
    split
    · rename_i hc_nil; exact absurd hc_nil hc_ne
    · rename_i c0 cs hc
      rcases selectFromCandidates_mem metas.length c0 cs with ⟨s, hsmem, hnh⟩
      have hs_cands : ((selectFromCandidates metas.length c0 cs).way, s) ∈
          (u0 :: us).filter (fun p => p.2.prio == minPrioAux u0.2.prio us) := hc ▸ hsmem
      have hs_unp : ((selectFromCandidates metas.length c0 cs).way, s) ∈
          (rotateList (indexedSlots metas) (hand % metas.length)).filter (fun p => p.2.pin == 0) :=
        hunp ▸ (List.mem_filter.mp hs_cands).1
      have hs_orig := indexedSlots_mem metas _ s (rotateList_mem _ _ _ (List.mem_filter.mp hs_unp).1)
      exact ⟨selectFromCandidates metas.length c0 cs, rfl, hs_orig.1, by rw [hnh]; exact Nat.mod_lt _ hlen⟩

/-- In Belady lookahead mode (`dist > 0`), the selected victim maximizes `dist` across all
    minimum-priority unpinned candidates in the set. -/
theorem selectVictim_belady_optimal (metas : List SlotState) (hand incomingPrio : Nat)
    (strict : Bool) (dec : VictimDecision)
    (hdists : ∃ s ∈ metas, s.pin = 0 ∧ s.dist > 0)
    (hsame_prio : ∀ a ∈ metas, ∀ b ∈ metas, a.pin = 0 → b.pin = 0 → a.prio = b.prio)
    (hsel : selectVictim metas hand incomingPrio strict = some dec) :
    ∀ s q, metas[dec.way]? = some s → q ∈ metas → q.pin = 0 → q.dist ≤ s.dist := by
  intro s q hms hq hqpin
  unfold selectVictim at hsel
  dsimp only at hsel
  split at hsel
  · simp at hsel
  · split at hsel
    · simp at hsel
    · rename_i u0 us hunp
      split at hsel
      · simp at hsel
      · have all_match_mp : ∀ x ∈ u0 :: us, x.2.prio = minPrioAux u0.2.prio us := by
          intro x hx
          rcases minPrioAux_attained u0 us with ⟨m, hm, hpm⟩
          have hx_f := List.mem_filter.mp (hunp ▸ hx)
          have hm_f := List.mem_filter.mp (hunp ▸ hm)
          have hx_orig := indexedSlots_mem metas x.1 x.2 (rotateList_mem _ _ _ hx_f.1)
          have hm_orig := indexedSlots_mem metas m.1 m.2 (rotateList_mem _ _ _ hm_f.1)
          have hxpin : x.2.pin = 0 := by simpa using hx_f.2
          have hmpin : m.2.pin = 0 := by simpa using hm_f.2
          rw [← hpm]
          exact hsame_prio x.2 (List.mem_of_getElem? hx_orig.2)
            m.2 (List.mem_of_getElem? hm_orig.2) hxpin hmpin
        have hcands_eq : (u0 :: us).filter (fun p => p.2.prio == minPrioAux u0.2.prio us) = u0 :: us := by
          rw [List.filter_eq_self]
          intro x hx
          simpa using all_match_mp x hx
        split at hsel
        · simp at hsel
        · rename_i c0 cs hc_eq
          simp only [Option.some.injEq] at hsel
          have hcons_eq : u0 :: us = c0 :: cs := hcands_eq.symm.trans hc_eq
          cases hcons_eq
          have helper_mem : ∀ r ∈ metas, r.pin = 0 → ∃ w, (w, r) ∈ u0 :: us := by
            intro r hr hrpin
            rcases List.getElem_of_mem hr with ⟨i, hi, rfl⟩
            have hi_ord := mem_rotateList _ (hand % metas.length) _ (mem_indexedSlots_of_getElem metas i hi)
            exact ⟨i, by rw [← hunp]; exact List.mem_filter.mpr ⟨hi_ord, by simpa using hrpin⟩⟩
          have hany : (u0 :: us).any (fun p => p.2.dist > 0) = true := by
            rcases hdists with ⟨r, hr, hrpin, hrpos⟩
            rcases helper_mem r hr hrpin with ⟨w, hwmem⟩
            exact List.any_eq_true.mpr ⟨(w, r), hwmem, by simpa using hrpos⟩
          have hpick_way : dec.way = (maxDistPick u0 us).1 := by
            rw [← hsel]
            unfold selectFromCandidates
            simp [hany]
          have hpick_mem : maxDistPick u0 us ∈ u0 :: us := by
            rcases maxDistPick_mem u0 us with h | h
            · rw [h]; exact List.mem_cons.mpr (Or.inl rfl)
            · exact List.mem_cons.mpr (Or.inr h)
          have hpick_orig := indexedSlots_mem metas (maxDistPick u0 us).1 (maxDistPick u0 us).2
            (rotateList_mem _ _ _ (List.mem_filter.mp (hunp ▸ hpick_mem)).1)
          rw [hpick_way, hpick_orig.2] at hms
          cases hms
          rcases helper_mem q hq hqpin with ⟨wq, hwq⟩
          rcases List.mem_cons.mp hwq with heq | hrest
          · have hqd : q.dist = u0.2.dist := congrArg (fun p => p.2.dist) heq
            rw [hqd]; exact maxDistPick_ge_init u0 us
          · exact maxDistPick_ge_mem u0 us (wq, q) hrest

/-! ## v6 Extensions: SIEVE Default, 2nd-Hit TLS Promotion, Pre-Check Rejection, & SWAR Tag Lanes -/

/-- Standard v6 SIEVE admission control (`priority = 1`, `initial_visited = false`). -/
def standardControl (tag : Nat) : SlotState :=
  { tag := tag, visited := false, prio := 1, pin := 0, dist := 0 }

theorem standardControl_unvisited (tag : Nat) :
    (standardControl tag).visited = false := rfl

/-- Global-hit transition returning `(promoteTls, nextMeta)`:
    only promotes into L1 TLS when `wasVisited = true` (2nd-hit TLS promotion). -/
def onGlobalHit (m : Nat) : Bool × Nat :=
  (visitedOf m, markVisited m)

theorem onGlobalHit_first_access_sets_visited_no_tls (m : Nat) (h : visitedOf m = false) :
    (onGlobalHit m).1 = false ∧ visitedOf (onGlobalHit m).2 = true := by
  unfold onGlobalHit markVisited visitedOf at *
  have hmod0 : (m / 65536) % 2 = 0 := by
    have : (m / 65536) % 2 < 2 := Nat.mod_lt _ (by decide)
    simp at h
    omega
  have hdiv : (m + 65536) / 65536 = m / 65536 + 1 := Nat.add_div_right m (by decide)
  simp only [h, Bool.false_eq_true, ↓reduceIte, hdiv, true_and]
  simp
  omega

theorem onGlobalHit_second_access_promotes_tls_silent (m : Nat) (h : visitedOf m = true) :
    onGlobalHit m = (true, m) := by
  simp [onGlobalHit, markVisited, h]

theorem onGlobalHit_preserves_pin_and_prio (m : Nat) :
    pinOf (onGlobalHit m).2 = pinOf m ∧ prioOf (onGlobalHit m).2 = prioOf m :=
  ⟨markVisited_preserves_pin m, markVisited_preserves_prio m⟩

/-- Pre-check rejection safety: when `strictPriority = true` and every unpinned way
    strictly exceeds `incomingPrio`, `selectVictim` returns `none` (0 alloc / 0 retire). -/
theorem selectVictim_strict_priority_rejected (metas : List SlotState) (hand incomingPrio : Nat)
    (hrej : ∀ s ∈ metas, s.pin = 0 → incomingPrio < s.prio) :
    selectVictim metas hand incomingPrio true = none := by
  cases h : selectVictim metas hand incomingPrio true with
  | none => rfl
  | some dec =>
      rcases selectVictim_invariants metas hand incomingPrio true dec h with
        ⟨s, hms, _, _, hpin, _, hguard⟩
      have hmem : s ∈ metas := List.mem_of_getElem? hms
      have hlt := hrej s hmem hpin
      have hle := hguard rfl
      omega

private theorem clockFindUnvisited_of_exists (cleared : Nat) (xs : List (Nat × SlotState))
    (hex : ∃ p ∈ xs, p.2.visited = false) :
    ∃ res, clockFindUnvisited cleared xs = some res := by
  induction xs generalizing cleared with
  | nil =>
      rcases hex with ⟨_, hmem, _⟩
      simp at hmem
  | cons hd tl ih =>
      rcases hd with ⟨w0, s0⟩
      dsimp [clockFindUnvisited]
      by_cases hv : s0.visited
      · simp only [hv, Bool.not_true, Bool.false_eq_true, ↓reduceIte]
        rcases hex with ⟨p, hp, hpv⟩
        simp only [List.mem_cons] at hp
        rcases hp with rfl | htl
        · simp [hv] at hpv
        · exact ih (cleared + 1) ⟨p, htl, hpv⟩
      · have hf : s0.visited = false := Bool.eq_false_iff.mpr hv
        simp only [hf, Bool.not_false, ↓reduceIte]
        exact ⟨(w0, s0, cleared), rfl⟩

/-- Under SIEVE (`dist = 0`), whenever an unvisited min-priority unpinned slot exists,
    `selectVictim` always evicts an unvisited slot rather than a visited slot. -/
theorem selectVictim_sieve_prefers_unvisited (metas : List SlotState) (hand incomingPrio : Nat)
    (strict : Bool) (dec : VictimDecision)
    (hsel : selectVictim metas hand incomingPrio strict = some dec)
    (hno_dist : ∀ s ∈ metas, s.dist = 0)
    (hunvis : ∃ s ∈ metas, s.pin = 0 ∧ s.visited = false ∧ (∀ q ∈ metas, q.pin = 0 → s.prio ≤ q.prio)) :
    ∃ v, metas[dec.way]? = some v ∧ v.visited = false ∧ v.pin = 0 := by
  rcases hunvis with ⟨su, hsu_mem, hsu_pin, hsu_unvis, hsu_min⟩
  unfold selectVictim at hsel
  dsimp only at hsel
  split at hsel
  · simp at hsel
  · split at hsel
    · simp at hsel
    · rename_i u0 us hunp
      split at hsel
      · simp at hsel
      · split at hsel
        · simp at hsel
        · rename_i c0 cs hc
          simp only [Option.some.injEq] at hsel
          have hno_any_dist : (c0 :: cs).any (fun p => p.2.dist > 0) = false := by
            rw [Bool.eq_false_iff]
            intro hany
            rcases List.any_eq_true.mp hany with ⟨p, hp_mem, hp_dist⟩
            have hp_f := List.mem_filter.mp (hc ▸ hp_mem)
            have hp_u := List.mem_filter.mp (hunp ▸ hp_f.1)
            have hp_orig := indexedSlots_mem metas p.1 p.2 (rotateList_mem _ _ _ hp_u.1)
            have h0 := hno_dist p.2 (List.mem_of_getElem? hp_orig.2)
            simp at hp_dist
            omega
          rcases List.getElem_of_mem hsu_mem with ⟨iu, hiu, rfl⟩
          have hiu_ord := mem_rotateList _ (hand % metas.length) _ (mem_indexedSlots_of_getElem metas iu hiu)
          have hiu_unp : (iu, metas[iu]) ∈ u0 :: us := by
            rw [← hunp]
            exact List.mem_filter.mpr ⟨hiu_ord, by simpa using hsu_pin⟩
          have hsu_mp : metas[iu].prio = minPrioAux u0.2.prio us := by
            have hle1 : minPrioAux u0.2.prio us ≤ metas[iu].prio := by
              rcases List.mem_cons.mp hiu_unp with h0 | hrest
              · rw [← h0]; exact minPrioAux_le_init _ _
              · exact minPrioAux_le_mem _ _ _ hrest
            rcases minPrioAux_attained u0 us with ⟨m, hm_in, hm_prio⟩
            have hm_u := List.mem_filter.mp (hunp ▸ hm_in)
            have hm_orig := indexedSlots_mem metas m.1 m.2 (rotateList_mem _ _ _ hm_u.1)
            have hm_pin : m.2.pin = 0 := by simpa using hm_u.2
            have hle2 := hsu_min m.2 (List.mem_of_getElem? hm_orig.2) hm_pin
            omega
          have hiu_cands : (iu, metas[iu]) ∈ c0 :: cs := by
            rw [← hc]
            exact List.mem_filter.mpr ⟨hiu_unp, by simpa using hsu_mp⟩
          rcases clockFindUnvisited_of_exists 0 (c0 :: cs) ⟨(iu, metas[iu]), hiu_cands, hsu_unvis⟩ with
            ⟨⟨w, sv, c⟩, hclk⟩
          have hspec := clockFindUnvisited_spec 0 (c0 :: cs) w sv c hclk
          have hway : dec.way = w := by
            rw [← hsel]
            unfold selectFromCandidates
            simp [hno_any_dist, hclk]
          have hsv_f := List.mem_filter.mp (hc ▸ hspec.1)
          have hsv_u := List.mem_filter.mp (hunp ▸ hsv_f.1)
          have hsv_orig := indexedSlots_mem metas w sv (rotateList_mem _ _ _ hsv_u.1)
          have hsv_pin : sv.pin = 0 := by simpa using hsv_u.2
          exact ⟨sv, by rw [hway]; exact hsv_orig.2, hspec.2.1, hsv_pin⟩

/-- Non-zero SWAR tag clamping (`>= 1` so empty `0` lanes never collide). -/
def swarTag (hash shift bound : Nat) : Nat :=
  max 1 ((hash / shift) % bound)

theorem swarTag_bounds (hash shift bound : Nat) (hb : bound ≥ 2) :
    1 ≤ swarTag hash shift bound ∧ swarTag hash shift bound < bound := by
  unfold swarTag
  have hlt : (hash / shift) % bound < bound := Nat.mod_lt _ (by omega)
  omega

theorem swarTag_nonzero (hash shift bound : Nat) :
    swarTag hash shift bound ≠ 0 := by
  unfold swarTag
  omega

/-- Extract `width`-bit SWAR lane `way` from packed 64-bit word `word`. -/
def swarLaneGet (word width way : Nat) : Nat :=
  (word / (2 ^ (width * way))) % (2 ^ width)

/-- Update `width`-bit SWAR lane `way` in `word` to `val` without disturbing other lanes. -/
def swarLaneSet (word width way val : Nat) : Nat :=
  let base := 2 ^ (width * way)
  let span := 2 ^ width
  (word % base) + (val % span) * base + (word / (base * span)) * (base * span)

private theorem pow2_pos (k : Nat) : 0 < 2 ^ k :=
  Nat.pow_pos (by decide)

theorem swarLaneGet_set_self (word width way val : Nat) (hval : val < 2 ^ width) :
    swarLaneGet (swarLaneSet word width way val) width way = val := by
  unfold swarLaneGet swarLaneSet
  dsimp only
  let base := 2 ^ (width * way)
  let span := 2 ^ width
  have hbase : 0 < base := pow2_pos (width * way)
  have hspan : 0 < span := pow2_pos width
  have hmod_val : val % span = val := Nat.mod_eq_of_lt hval
  have hmod_base : word % base < base := Nat.mod_lt _ hbase
  have hrew : word % base + (val % span) * base + word / (base * span) * (base * span)
      = word % base + (val + (word / (base * span)) * span) * base := by
    have hmul : word / (base * span) * (base * span) = (word / (base * span) * span) * base := by
      ac_rfl
    rw [hmod_val, hmul, Nat.add_assoc, ← Nat.add_mul]
  change (word % base + val % span * base + word / (base * span) * (base * span)) / base % span = val
  rw [hrew, div_add_mul_lt _ _ base hbase hmod_base]
  exact mod_add_mul_lt val _ span hval

theorem swarLaneSet_preserves_other (word width w1 w2 val : Nat) (hne : w1 ≠ w2) :
    swarLaneGet (swarLaneSet word width w1 val) width w2 = swarLaneGet word width w2 := by
  unfold swarLaneGet swarLaneSet
  dsimp only
  let span := 2 ^ width
  have hspan : 0 < span := pow2_pos width
  have hmod_val : val % span < span := Nat.mod_lt _ hspan
  change (word % 2 ^ (width * w1) + val % span * 2 ^ (width * w1) +
        word / (2 ^ (width * w1) * span) * (2 ^ (width * w1) * span)) /
      2 ^ (width * w2) % span = word / 2 ^ (width * w2) % span
  rcases Nat.lt_trichotomy w1 w2 with hlt | heq | hgt
  · have hexp : width * w2 = width * w1 + width + width * (w2 - w1 - 1) := by
      have hk : w2 = w1 + 1 + (w2 - w1 - 1) := by omega
      calc
        width * w2 = width * (w1 + 1 + (w2 - w1 - 1)) := congrArg (width * ·) hk
        _ = width * w1 + width + width * (w2 - w1 - 1) := by
          rw [Nat.mul_add, Nat.mul_add, Nat.mul_one]
    have hpow1 : 2 ^ (width * w2) = 2 ^ (width * w1) * span * 2 ^ (width * (w2 - w1 - 1)) := by
      rw [hexp, Nat.pow_add, Nat.pow_add]
    let base1 := 2 ^ (width * w1)
    let rest := 2 ^ (width * (w2 - w1 - 1))
    have hbase1 : 0 < base1 := pow2_pos (width * w1)
    have hlow : word % base1 + (val % span) * base1 < base1 * span := by
      have hm : word % base1 < base1 := Nat.mod_lt _ hbase1
      have hmul : (val % span + 1) * base1 ≤ span * base1 := Nat.mul_le_mul_right base1 hmod_val
      calc
        word % base1 + (val % span) * base1 < base1 + (val % span) * base1 := Nat.add_lt_add_right hm _
        _ = (val % span + 1) * base1 := by rw [Nat.add_mul, Nat.one_mul, Nat.add_comm]
        _ ≤ span * base1 := hmul
        _ = base1 * span := Nat.mul_comm span base1
    have hdiv_eq : (word % base1 + (val % span) * base1 + word / (base1 * span) * (base1 * span)) /
        (base1 * span * rest) = word / (base1 * span * rest) := by
      change (word % base1 + (val % span) * base1 + word / (base1 * span) * (base1 * span)) /
          (base1 * span * rest) = word / (base1 * span * rest)
      rw [← Nat.div_div_eq_div_mul (word % base1 + val % span * base1 + word / (base1 * span) * (base1 * span)) (base1 * span) rest]
      rw [← Nat.div_div_eq_div_mul word (base1 * span) rest]
      rw [div_add_mul_lt _ _ (base1 * span) (Nat.mul_pos hbase1 hspan) hlow]
    rw [hpow1, hdiv_eq]
  · exact absurd heq hne
  · have hexp : width * w1 = width * w2 + width + width * (w1 - w2 - 1) := by
      have hk : w1 = w2 + 1 + (w1 - w2 - 1) := by omega
      calc
        width * w1 = width * (w2 + 1 + (w1 - w2 - 1)) := congrArg (width * ·) hk
        _ = width * w2 + width + width * (w1 - w2 - 1) := by
          rw [Nat.mul_add, Nat.mul_add, Nat.mul_one]
    have hpow2 : 2 ^ (width * w1) = 2 ^ (width * w2) * span * 2 ^ (width * (w1 - w2 - 1)) := by
      rw [hexp, Nat.pow_add, Nat.pow_add]
    let base2 := 2 ^ (width * w2)
    let rest := 2 ^ (width * (w1 - w2 - 1))
    let base1 := base2 * span * rest
    have hbase2 : 0 < base2 := pow2_pos (width * w2)
    rw [hpow2]
    change (word % base1 + val % span * base1 + word / (base1 * span) * (base1 * span)) / base2 % span =
        word / base2 % span
    have htail_mul : (val % span) * base1 + word / (base1 * span) * (base1 * span)
        = ((val % span) * rest + word / (base1 * span) * (rest * span)) * (base2 * span) := by
      have h1 : (val % span) * base1 = (val % span) * rest * (base2 * span) := by
        dsimp [base1]; ac_rfl
      have h2 : word / (base1 * span) * (base1 * span)
          = word / (base1 * span) * (rest * span) * (base2 * span) := by
        dsimp [base1]; ac_rfl
      rw [h1, h2, ← Nat.add_mul]
    have hfull_eq : word % base1 + (val % span) * base1 + word / (base1 * span) * (base1 * span)
        = word % base1 + ((val % span) * rest + word / (base1 * span) * (rest * span)) * (base2 * span) := by
      rw [Nat.add_assoc, htail_mul]
    rw [hfull_eq]
    have hmod_mod : (word % base1) / base2 % span = (word / base2) % span := by
      have hdecomp : word = word % base1 + (word / base1) * base1 :=
        (Nat.mod_add_div' word base1).symm
      have hq : word / base1 * base1 = (word / base1 * (span * rest)) * base2 := by
        dsimp [base1]; ac_rfl
      have hdiv_w : word / base2 = (word % base1) / base2 + (word / base1 * rest) * span := by
        have hstep : word = word % base1 + (word / base1 * (span * rest)) * base2 := by
          rw [← hq]; exact hdecomp
        have hd := congrArg (· / base2) hstep
        rw [Nat.add_mul_div_right _ _ hbase2] at hd
        rw [hd]
        have hsr : word / base1 * (span * rest) = word / base1 * rest * span := by ac_rfl
        rw [hsr]
      rw [hdiv_w, Nat.add_mul_mod_self_right]
    have hdiv_add : (word % base1 + ((val % span) * rest + word / (base1 * span) * (rest * span)) * (base2 * span)) / base2
        = (word % base1) / base2 + ((val % span) * rest + word / (base1 * span) * (rest * span)) * span := by
      have hm_assoc : ((val % span) * rest + word / (base1 * span) * (rest * span)) * (base2 * span)
          = (((val % span) * rest + word / (base1 * span) * (rest * span)) * span) * base2 := by
        ac_rfl
      rw [hm_assoc, Nat.add_mul_div_right _ _ hbase2]
    rw [hdiv_add, Nat.add_mul_mod_self_right, hmod_mod]

end DualCache.Theory
