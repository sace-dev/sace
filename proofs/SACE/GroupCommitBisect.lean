/-!
# SACE Proof: Pre-Commit Bisecting Group Commit (Unbounded)
Issues #98 and #102. Models the server's group-commit pipeline: concurrently submitted transactions
are queued into batches, each batch is validated in ONE pass against the current `main`, and a
failing batch is bisected (`splitAt (B.length / 2)`) until every valid transaction has landed and
every invalid one is isolated and rejected. Everything holds for ANY transaction type `Tx`, ANY
symbol type `Sym`, ANY value type `Val`, ANY write sets / written values / observed versions, ANY
per-transaction check `good` and ANY whole-snapshot validator `snapOk`, ANY batch size, and ANY
number of steps. Lean 4 core only (no Mathlib), no `sorry`, no custom axioms.
A transaction `t` writes the symbols `writes t` (value `val t x`) and observed version `base t x`
of each of them. A batch `B` passes one validation pass (`batchOk`) iff every member passes `good`,
members write pairwise-disjoint symbol sets, every member's observed versions are still current
(the MVCC check: no unseen concurrent write), and the snapshot obtained by applying `B`
atomically satisfies `snapOk`.
The machine (`Step`) has one transition per action, so a trace shows every validation pass:
`submit` enqueues a batch, `land` commits the head sub-batch when it passes, `split` replaces a
failing head of length `≥ 2` by its two halves, and `reject` drops a failing singleton.
Proven for every reachable state:
1. `groupCommit_soundness` — every committed snapshot on `main` (genesis included) satisfies
   `validSnap`, every transaction in `mainLog` passed `good`, and every landed batch passed a full
   validation pass (no invalid tx and no invalid combined batch ever lands).
2. `groupCommit_monotone_no_reverts` — across any step `s → s'`, `mainLog`, the snapshot history
   and the commit log are prefixes of their successors (append-only, zero reverts);
   `groupCommit_monotone_star` lifts this to any number of steps.
3. `groupCommit_bisect_isolates_good` — `bisect` (recursive `splitAt (B.length / 2)`, well-founded
   on `B.length`, at most `2 * B.length - 1` validation passes) lands every valid orthogonal tx `t`
   and rejects an invalid `bad` sharing its batch; `t` is never rejected because of `bad`.
   `groupCommit_bisect_run` shows the step machine performs exactly this bisection.
4. `groupCommit_serializability_no_lost_update` — applying a pairwise-disjoint batch atomically
   equals applying its members sequentially (`atomic_eq_seq`), and every committed write saw the
   current version of its symbol and is the only write to it in its batch.
5. `witness_single_pass_batch` / `witness_mixed_batch_bisects` — concrete reachable traces: a
   3-tx batch landing in 1 validation pass, and a mixed batch bisecting to land the valid tx and
   reject the invalid one; `witness_isolation_hyps_satisfiable` discharges every hypothesis of
   theorem 3 on that instance (non-vacuity).
-/

namespace SACE.GroupCommitBisect
/-- The validation interface: write sets, written values, observed versions, the per-transaction
    check and the whole-snapshot validator. -/
structure Spec (Tx Sym Val : Type) where
  writes : Tx → List Sym
  val : Tx → Sym → Val
  base : Tx → Sym → Nat
  good : Tx → Bool
  snapOk : (Sym → Val) → Bool
/-- A snapshot of `main`: every symbol's value and version. -/
structure Main (Sym Val : Type) where
  val : Sym → Val
  ver : Sym → Nat
variable {Tx Sym Val : Type} (P : Spec Tx Sym Val)
/-- The validation predicate every committed snapshot must satisfy. -/
def validSnap (m : Main Sym Val) : Prop := P.snapOk m.val = true
omit P in
theorem main_ext {m₁ m₂ : Main Sym Val} (hv : ∀ x, m₁.val x = m₂.val x)
    (hr : ∀ x, m₁.ver x = m₂.ver x) : m₁ = m₂ := by
  cases m₁; cases m₂; simp only [Main.mk.injEq]; exact ⟨funext hv, funext hr⟩
theorem split_lt_left {B : List Tx} (hl : ¬ B.length ≤ 1) :
    (B.splitAt (B.length / 2)).1.length < B.length := by
  simp only [List.splitAt_eq, List.length_take]; omega
theorem split_lt_right {B : List Tx} (hl : ¬ B.length ≤ 1) :
    (B.splitAt (B.length / 2)).2.length < B.length := by
  simp only [List.splitAt_eq, List.length_drop]; omega
theorem split_len {B : List Tx} (hl : ¬ B.length ≤ 1) :
    (B.splitAt (B.length / 2)).1.length + (B.splitAt (B.length / 2)).2.length = B.length ∧
    0 < (B.splitAt (B.length / 2)).1.length ∧ 0 < (B.splitAt (B.length / 2)).2.length := by
  simp only [List.splitAt_eq, List.length_take, List.length_drop]; omega
theorem split_mem {B : List Tx} {t : Tx} :
    t ∈ B ↔ t ∈ (B.splitAt (B.length / 2)).1 ∨ t ∈ (B.splitAt (B.length / 2)).2 := by
  simp only [List.splitAt_eq]; rw [← List.mem_append, List.take_append_drop]
theorem split_nodup {B : List Tx} (h : B.Nodup) :
    (B.splitAt (B.length / 2)).1.Nodup ∧ (B.splitAt (B.length / 2)).2.Nodup ∧
    ∀ a ∈ (B.splitAt (B.length / 2)).1, ∀ b ∈ (B.splitAt (B.length / 2)).2, a ≠ b := by
  simp only [List.splitAt_eq]; rw [← List.take_append_drop (B.length / 2) B] at h; exact List.nodup_append.1 h
section Validation
variable [DecidableEq Sym]
/-- Sequential application of one transaction. -/
def applyTx (m : Main Sym Val) (t : Tx) : Main Sym Val :=
  { val := fun x => if x ∈ P.writes t then P.val t x else m.val x
    ver := fun x => if x ∈ P.writes t then m.ver x + 1 else m.ver x }
/-- Applying a batch one transaction after another. -/
def applySeq (m : Main Sym Val) (B : List Tx) : Main Sym Val := B.foldl (applyTx P) m
/-- The batch member whose write lands on symbol `x` in an atomic group write. -/
def writer (B : List Tx) (x : Sym) : Option Tx := B.find? fun t => decide (x ∈ P.writes t)
/-- Atomic group write: ONE new snapshot in which every written symbol takes its writer's value. -/
def applyAtomic (m : Main Sym Val) (B : List Tx) : Main Sym Val :=
  { val := fun x => (writer P B x).elim (m.val x) (fun t => P.val t x)
    ver := fun x => (writer P B x).elim (m.ver x) (fun _ => m.ver x + 1) }
/-- `a` writes no symbol that `b` writes. -/
def disj (a b : Tx) : Bool := (P.writes a).all fun x => !decide (x ∈ P.writes b)
/-- Batch members write pairwise-disjoint symbol sets. -/
def pairDisj : List Tx → Bool
  | [] => true
  | t :: ts => ts.all (disj P t) && pairDisj ts
/-- MVCC check: every symbol `t` writes is still at the version `t` observed. -/
def casOk (m : Main Sym Val) (t : Tx) : Bool :=
  (P.writes t).all fun x => decide (m.ver x = P.base t x)
/-- ONE validation pass of a batch against the current `main`. -/
def batchOk (m : Main Sym Val) (B : List Tx) : Bool :=
  B.all P.good && pairDisj P B && B.all (casOk P m) && P.snapOk (applyAtomic P m B).val
theorem disj_spec {a b : Tx} : disj P a b = true ↔ ∀ x ∈ P.writes a, x ∉ P.writes b := by
  simp [disj]
theorem disj_symm {a b : Tx} (h : disj P a b = true) : disj P b a = true := by
  rw [disj_spec] at h ⊢; exact fun x hb ha => h x ha hb
theorem pairDisj_mem {B : List Tx} (h : pairDisj P B = true) {t u : Tx} (ht : t ∈ B)
    (hu : u ∈ B) (hne : t ≠ u) : disj P t u = true := by
  induction B with
  | nil => cases ht
  | cons a rest ih =>
    simp only [pairDisj, Bool.and_eq_true, List.all_eq_true] at h
    obtain ⟨hA, hR⟩ := h
    rcases List.mem_cons.1 ht with rfl | ht' <;> rcases List.mem_cons.1 hu with rfl | hu'
    · exact absurd rfl hne
    · exact hA u hu'
    · exact disj_symm P (hA t ht')
    · exact ih hR ht' hu'
theorem writer_none {B : List Tx} {x : Sym} (h : ∀ u ∈ B, x ∉ P.writes u) :
    writer P B x = none := by
  simp only [writer, List.find?_eq_none]; intro u hu; simpa using h u hu
theorem writer_cons (t : Tx) (ts : List Tx) (x : Sym) :
    writer P (t :: ts) x = if x ∈ P.writes t then some t else writer P ts x := by
  by_cases hx : x ∈ P.writes t <;> simp [writer, hx]
theorem writer_some {B : List Tx} (hd : pairDisj P B = true) {t : Tx} (ht : t ∈ B) {x : Sym}
    (hx : x ∈ P.writes t) : writer P B x = some t := by
  induction B with
  | nil => cases ht
  | cons a rest ih =>
    simp only [pairDisj, Bool.and_eq_true, List.all_eq_true] at hd
    obtain ⟨hA, hR⟩ := hd
    rw [writer_cons]
    rcases List.mem_cons.1 ht with rfl | ht'
    · rw [ite_eq_left_of_eq_true _ _ (eq_true hx)]
    · have hna : x ∉ P.writes a := fun hxa => (disj_spec P).1 (hA t ht') x hxa hx
      rw [ite_eq_right_of_eq_false _ _ (eq_false hna)]
      exact ih hR ht'
theorem batchOk_parts {m : Main Sym Val} {B : List Tx} (h : batchOk P m B = true) :
    (∀ t ∈ B, P.good t = true) ∧ pairDisj P B = true ∧ (∀ t ∈ B, casOk P m t = true) ∧
    validSnap P (applyAtomic P m B) := by
  simp only [batchOk, Bool.and_eq_true, List.all_eq_true] at h; obtain ⟨⟨⟨h1, h2⟩, h3⟩, h4⟩ := h; exact ⟨h1, h2, h3, h4⟩
theorem batchOk_intro {m : Main Sym Val} {B : List Tx} (h1 : ∀ t ∈ B, P.good t = true)
    (h2 : pairDisj P B = true) (h3 : ∀ t ∈ B, casOk P m t = true)
    (h4 : validSnap P (applyAtomic P m B)) : batchOk P m B = true := by
  simp only [batchOk, Bool.and_eq_true, List.all_eq_true]; exact ⟨⟨⟨h1, h2⟩, h3⟩, h4⟩
/-- Theorem 4a (serializability): a pairwise-disjoint batch applied atomically produces exactly
    the state of applying its members one after another. -/
theorem atomic_eq_seq (m : Main Sym Val) (B : List Tx) (hd : pairDisj P B = true) :
    applyAtomic P m B = applySeq P m B := by
  induction B generalizing m with
  | nil => rfl | cons t ts ih =>
    simp only [pairDisj, Bool.and_eq_true, List.all_eq_true] at hd; obtain ⟨hA, hR⟩ := hd
    show applyAtomic P m (t :: ts) = applySeq P (applyTx P m t) ts; rw [← ih (applyTx P m t) hR]; apply main_ext
    · intro x; by_cases hx : x ∈ P.writes t
      · have hn : writer P ts x = none := writer_none P fun u hu => (disj_spec P).1 (hA u hu) x hx
        simp [applyAtomic, applyTx, writer_cons P t ts x, hx, hn]
      · simp [applyAtomic, applyTx, writer_cons P t ts x, hx]
    · intro x; by_cases hx : x ∈ P.writes t
      · have hn : writer P ts x = none := writer_none P fun u hu => (disj_spec P).1 (hA u hu) x hx
        simp [applyAtomic, applyTx, writer_cons P t ts x, hx, hn]
      · simp [applyAtomic, applyTx, writer_cons P t ts x, hx]
/-- Every landed batch's writes are serializable and lose no update: each written symbol was at
    the version its writer observed (no unseen concurrent write), takes exactly its writer's value
    and a fresh version, and no other member of the batch writes it. -/
theorem batchOk_no_lost_update {m : Main Sym Val} {B : List Tx} (h : batchOk P m B = true) :
    applyAtomic P m B = applySeq P m B ∧
    ∀ t ∈ B, ∀ x ∈ P.writes t,
      m.ver x = P.base t x ∧ (applyAtomic P m B).val x = P.val t x ∧
      (applyAtomic P m B).ver x = m.ver x + 1 ∧ ∀ u ∈ B, u ≠ t → x ∉ P.writes u := by
  obtain ⟨_, hd, hc, _⟩ := batchOk_parts P h
  refine ⟨atomic_eq_seq P m B hd, fun t ht x hx => ⟨?_, ?_, ?_, ?_⟩⟩
  · have hct := hc t ht; simp only [casOk, List.all_eq_true, decide_eq_true_eq] at hct; exact hct x hx
  · simp [applyAtomic, writer_some P hd ht hx]
  · simp [applyAtomic, writer_some P hd ht hx]
  · intro u hu hne hxu; exact (disj_spec P).1 (pairDisj_mem P hd ht hu (Ne.symm hne)) x hx hxu
/-- A transaction whose observed version of some written symbol is stale never lands. -/
theorem stale_tx_never_lands {m : Main Sym Val} {B : List Tx} {t : Tx} (ht : t ∈ B) {x : Sym}
    (hx : x ∈ P.writes t) (hStale : m.ver x ≠ P.base t x) : batchOk P m B = false := by
  cases h : batchOk P m B; rfl; exact absurd ((batchOk_no_lost_update P h).2 t ht x hx).1 hStale
/-! ## Bisection -/
/-- Outcome of validating (and, on failure, bisecting) one batch. -/
structure Res (Tx Sym Val : Type) where
  main : Main Sym Val
  landed : List Tx
  rejected : List Tx
  snaps : List (Main Sym Val)
  commits : List (Main Sym Val × List Tx)
  passes : Nat
/-- Validate `B` in one pass; on failure split it at `B.length / 2` and recurse on both halves,
    the right half against the `main` produced by the left half. Well-founded on `B.length`. -/
def bisect (m : Main Sym Val) (B : List Tx) : Res Tx Sym Val :=
  if batchOk P m B = true then
    { main := applyAtomic P m B, landed := B, rejected := [], snaps := [applyAtomic P m B],
      commits := [(m, B)], passes := 1 }
  else if B.length ≤ 1 then
    { main := m, landed := [], rejected := B, snaps := [], commits := [], passes := 1 }
  else
    let r₁ := bisect m (B.splitAt (B.length / 2)).1
    let r₂ := bisect r₁.main (B.splitAt (B.length / 2)).2
    { main := r₂.main, landed := r₁.landed ++ r₂.landed, rejected := r₁.rejected ++ r₂.rejected,
      snaps := r₁.snaps ++ r₂.snaps, commits := r₁.commits ++ r₂.commits,
      passes := 1 + r₁.passes + r₂.passes }
termination_by B.length
decreasing_by all_goals first | (apply split_lt_left; assumption) | (apply split_lt_right; assumption)
theorem bisect_of_ok {m : Main Sym Val} {B : List Tx} (h : batchOk P m B = true) :
    bisect P m B =
      { main := applyAtomic P m B, landed := B, rejected := [], snaps := [applyAtomic P m B],
        commits := [(m, B)], passes := 1 } := by
  conv => lhs; rw [bisect]; rw [ite_eq_left_of_eq_true _ _ (eq_true h)]
theorem bisect_of_short {m : Main Sym Val} {B : List Tx} (h : ¬ batchOk P m B = true)
    (hl : B.length ≤ 1) :
    bisect P m B =
      { main := m, landed := [], rejected := B, snaps := [], commits := [], passes := 1 } := by
  conv => lhs; rw [bisect]; rw [ite_eq_right_of_eq_false _ _ (eq_false h), ite_eq_left_of_eq_true _ _ (eq_true hl)]
theorem bisect_of_split {m : Main Sym Val} {B : List Tx} (h : ¬ batchOk P m B = true) (hl : ¬ B.length ≤ 1) :
    bisect P m B =
      let r₁ := bisect P m (B.splitAt (B.length / 2)).1
      let r₂ := bisect P r₁.main (B.splitAt (B.length / 2)).2
      { main := r₂.main, landed := r₁.landed ++ r₂.landed, rejected := r₁.rejected ++ r₂.rejected,
        snaps := r₁.snaps ++ r₂.snaps, commits := r₁.commits ++ r₂.commits, passes := 1 + r₁.passes + r₂.passes } := by
  conv => lhs; rw [bisect]; rw [ite_eq_right_of_eq_false _ _ (eq_false h), ite_eq_right_of_eq_false _ _ (eq_false hl)]
/-- Bisection soundness and completeness: snapshots stay valid, only `good` transactions land,
    every landing passed a full validation pass, and every member of `B` ends up landed or
    rejected (and nothing else does). -/
theorem bisect_spec (m : Main Sym Val) (B : List Tx) :
    (validSnap P m → validSnap P (bisect P m B).main) ∧
    (∀ s ∈ (bisect P m B).snaps, validSnap P s) ∧
    (∀ t ∈ (bisect P m B).landed, P.good t = true) ∧
    (∀ c ∈ (bisect P m B).commits, batchOk P c.1 c.2 = true) ∧
    (∀ t, t ∈ B ↔ t ∈ (bisect P m B).landed ∨ t ∈ (bisect P m B).rejected) := by
  by_cases hok : batchOk P m B = true
  · rw [bisect_of_ok P hok]
    obtain ⟨hg, _, _, hv⟩ := batchOk_parts P hok
    refine ⟨fun _ => hv, fun s hs => ?_, hg, fun c hc => ?_, fun t => ?_⟩
    · simp only [List.mem_singleton] at hs; rw [hs]; exact hv
    · simp only [List.mem_singleton] at hc; rw [hc]; exact hok
    · simp
  · by_cases hl : B.length ≤ 1
    · rw [bisect_of_short P hok hl]; refine ⟨id, ?_, ?_, ?_, ?_⟩ <;> simp
    · rw [bisect_of_split P hok hl]
      obtain ⟨v₁, s₁, g₁, c₁, p₁⟩ := bisect_spec m (B.splitAt (B.length / 2)).1
      obtain ⟨v₂, s₂, g₂, c₂, p₂⟩ :=
        bisect_spec (bisect P m (B.splitAt (B.length / 2)).1).main (B.splitAt (B.length / 2)).2
      refine ⟨fun hm => v₂ (v₁ hm), fun s hs => ?_, fun t ht => ?_, fun c hc => ?_, fun t => ?_⟩
      · rcases List.mem_append.1 hs with hs | hs <;> (first | exact s₁ s hs | exact s₂ s hs)
      · rcases List.mem_append.1 ht with ht | ht <;> (first | exact g₁ t ht | exact g₂ t ht)
      · rcases List.mem_append.1 hc with hc | hc <;> (first | exact c₁ c hc | exact c₂ c hc)
      · rw [split_mem (B := B), p₁ t, p₂ t, List.mem_append, List.mem_append]; constructor <;> rintro ((h | h) | (h | h)) <;> first | exact Or.inl (Or.inl h) | exact Or.inr (Or.inl h) | exact Or.inl (Or.inr h) | exact Or.inr (Or.inr h)
termination_by B.length
decreasing_by
  all_goals first | (apply split_lt_left; assumption) | (apply split_lt_right; assumption)
/-- Bisection never touches a symbol no member of `B` writes. -/
theorem bisect_frame (m : Main Sym Val) (B : List Tx) (x : Sym)
    (hx : ∀ u ∈ B, x ∉ P.writes u) :
    (bisect P m B).main.ver x = m.ver x ∧ (bisect P m B).main.val x = m.val x := by
  by_cases hok : batchOk P m B = true
  · rw [bisect_of_ok P hok]
    simp [applyAtomic, writer_none P hx]
  · by_cases hl : B.length ≤ 1
    · rw [bisect_of_short P hok hl]
      exact ⟨rfl, rfl⟩
    · rw [bisect_of_split P hok hl]
      have h₁ := bisect_frame m (B.splitAt (B.length / 2)).1 x
        (fun u hu => hx u (split_mem.2 (Or.inl hu)))
      have h₂ := bisect_frame (bisect P m (B.splitAt (B.length / 2)).1).main
        (B.splitAt (B.length / 2)).2 x (fun u hu => hx u (split_mem.2 (Or.inr hu)))
      exact ⟨h₂.1.trans h₁.1, h₂.2.trans h₁.2⟩
termination_by B.length
decreasing_by
  all_goals first | (apply split_lt_left; assumption) | (apply split_lt_right; assumption)
/-- Termination bound: bisecting a non-empty batch costs at most `2 * B.length - 1` passes. -/
theorem bisect_passes (m : Main Sym Val) (B : List Tx) (h : 0 < B.length) :
    (bisect P m B).passes ≤ 2 * B.length - 1 := by
  by_cases hok : batchOk P m B = true
  · rw [bisect_of_ok P hok]
    show 1 ≤ 2 * B.length - 1
    omega
  · by_cases hl : B.length ≤ 1
    · rw [bisect_of_short P hok hl]
      show 1 ≤ 2 * B.length - 1
      omega
    · rw [bisect_of_split P hok hl]
      obtain ⟨hsum, hpos₁, hpos₂⟩ := split_len hl
      have h₁ := bisect_passes m (B.splitAt (B.length / 2)).1 hpos₁
      have h₂ := bisect_passes (bisect P m (B.splitAt (B.length / 2)).1).main
        (B.splitAt (B.length / 2)).2 hpos₂
      show 1 + _ + _ ≤ 2 * B.length - 1
      omega
termination_by B.length
decreasing_by
  all_goals first | (apply split_lt_left; assumption) | (apply split_lt_right; assumption)
/-- A valid orthogonal transaction passes validation on its own. -/
theorem singleton_ok {m : Main Sym Val} {t : Tx} (hm : validSnap P m) (hg : P.good t = true)
    (hcas : casOk P m t = true)
    (hpres : ∀ m', validSnap P m' → validSnap P (applyTx P m' t)) :
    batchOk P m [t] = true := by
  have hd : pairDisj P [t] = true := rfl; have he : applyAtomic P m [t] = applyTx P m t := atomic_eq_seq P m [t] hd
  exact batchOk_intro P (fun u hu => by rw [List.mem_singleton.1 hu]; exact hg) hd (fun u hu => by rw [List.mem_singleton.1 hu]; exact hcas) (by rw [he]; exact hpres m hm)
/-- Isolation: a valid transaction that is write-disjoint from every other member of its batch,
    whose observed versions are current and whose change keeps any valid snapshot valid, always
    lands and is never rejected, however the rest of the batch fails. -/
theorem bisect_isolates (m : Main Sym Val) (B : List Tx) (t : Tx) (hm : validSnap P m)
    (hnd : B.Nodup) (ht : t ∈ B) (hg : P.good t = true)
    (horth : ∀ u ∈ B, u ≠ t → disj P t u = true) (hcas : casOk P m t = true)
    (hpres : ∀ m', validSnap P m' → validSnap P (applyTx P m' t)) :
    t ∈ (bisect P m B).landed ∧ t ∉ (bisect P m B).rejected := by
  by_cases hok : batchOk P m B = true
  · rw [bisect_of_ok P hok]
    exact ⟨ht, by simp⟩
  · by_cases hl : B.length ≤ 1
    · exfalso; have hB : B = [t] := by cases B with | nil => simp at ht | cons a r => cases r with | nil => rw [List.mem_singleton.1 ht] | cons _ _ => exact absurd hl (by simp only [List.length_cons]; omega)
      rw [hB] at hok; exact hok (singleton_ok P hm hg hcas hpres)
    · rw [bisect_of_split P hok hl]
      obtain ⟨nd₁, nd₂, hdis⟩ := split_nodup hnd
      have sub₁ : ∀ u ∈ (B.splitAt (B.length / 2)).1, u ∈ B :=
        fun u hu => split_mem.2 (Or.inl hu)
      have sub₂ : ∀ u ∈ (B.splitAt (B.length / 2)).2, u ∈ B :=
        fun u hu => split_mem.2 (Or.inr hu)
      rcases split_mem.1 ht with h₁ | h₂
      · have ih := bisect_isolates m (B.splitAt (B.length / 2)).1 t hm nd₁ h₁ hg
          (fun u hu => horth u (sub₁ u hu)) hcas hpres
        have hn₂ : t ∉ (B.splitAt (B.length / 2)).2 := fun h => hdis t h₁ t h rfl
        have p₂ := (bisect_spec P (bisect P m (B.splitAt (B.length / 2)).1).main
          (B.splitAt (B.length / 2)).2).2.2.2.2 t
        refine ⟨List.mem_append.2 (Or.inl ih.1), fun h => ?_⟩
        rcases List.mem_append.1 h with h | h; exact ih.2 h; exact hn₂ (p₂.2 (Or.inr h))
      · have hn₁ : t ∉ (B.splitAt (B.length / 2)).1 := fun h => hdis t h t h₂ rfl
        have spec₁ := bisect_spec P m (B.splitAt (B.length / 2)).1
        have p₁ := spec₁.2.2.2.2 t
        have hcas₁ : casOk P (bisect P m (B.splitAt (B.length / 2)).1).main t = true := by
          simp only [casOk, List.all_eq_true, decide_eq_true_eq] at hcas ⊢
          intro x hx
          have hno : ∀ u ∈ (B.splitAt (B.length / 2)).1, x ∉ P.writes u := by
            intro u hu hxu
            have hne : u ≠ t := fun e => hn₁ (e ▸ hu)
            exact (disj_spec P).1 (horth u (sub₁ u hu) hne) x hx hxu
          rw [(bisect_frame P m _ x hno).1]
          exact hcas x hx
        have ih := bisect_isolates (bisect P m (B.splitAt (B.length / 2)).1).main
          (B.splitAt (B.length / 2)).2 t (spec₁.1 hm) nd₂ h₂ hg
          (fun u hu => horth u (sub₂ u hu)) hcas₁ hpres
        refine ⟨List.mem_append.2 (Or.inr ih.1), fun h => ?_⟩
        rcases List.mem_append.1 h with h | h; exact hn₁ (p₁.2 (Or.inr h)); exact ih.2 h
termination_by B.length
decreasing_by
  all_goals first | (apply split_lt_left; assumption) | (apply split_lt_right; assumption)
/-- Theorem 3 (bisection isolates the good tx): in a batch holding a valid orthogonal `t` and an
    invalid `bad`, bisection terminates within `2 * B.length - 1` validation passes, lands `t`
    (never rejecting it because of `bad`), and rejects `bad` (never landing it). -/
theorem groupCommit_bisect_isolates_good (m : Main Sym Val) (B : List Tx) (t bad : Tx)
    (hm : validSnap P m) (hnd : B.Nodup) (ht : t ∈ B) (hbad : bad ∈ B)
    (hgood : P.good t = true) (hBad : P.good bad = false)
    (horth : ∀ u ∈ B, u ≠ t → disj P t u = true) (hcas : casOk P m t = true)
    (hpres : ∀ m', validSnap P m' → validSnap P (applyTx P m' t)) :
    t ∈ (bisect P m B).landed ∧ t ∉ (bisect P m B).rejected ∧
    bad ∈ (bisect P m B).rejected ∧ bad ∉ (bisect P m B).landed ∧
    (bisect P m B).passes ≤ 2 * B.length - 1 := by
  have iso := bisect_isolates P m B t hm hnd ht hgood horth hcas hpres; have spec := bisect_spec P m B
  have hnl : bad ∉ (bisect P m B).landed := fun hl => by have hg := spec.2.2.1 bad hl; rw [hBad] at hg; cases hg
  refine ⟨iso.1, iso.2, ?_, hnl, bisect_passes P m B (List.length_pos_of_mem ht)⟩
  rcases (spec.2.2.2.2 bad).1 hbad with h | h; exact absurd h hnl; exact h
/-! ## The group-commit state machine -/
structure State (Tx Sym Val : Type) where
  main : Main Sym Val
  /-- Committed transactions on `main`, oldest first. -/
  mainLog : List Tx
  /-- Every committed snapshot of `main`, genesis first. -/
  history : List (Main Sym Val)
  /-- Every landed batch with the `main` it was validated and applied against. -/
  commits : List (Main Sym Val × List Tx)
  rejected : List Tx
  /-- Pending (sub-)batches awaiting a validation pass. -/
  queue : List (List Tx)
  /-- Validation passes run so far. -/
  passes : Nat
def initState (m₀ : Main Sym Val) : State Tx Sym Val :=
  { main := m₀, mainLog := [], history := [m₀], commits := [], rejected := [], queue := [],
    passes := 0 }
inductive Step : State Tx Sym Val → State Tx Sym Val → Prop where
  /-- Concurrent submissions are grouped into a batch and queued. -/
  | submit (s : State Tx Sym Val) (B : List Tx) :
      Step s { s with queue := s.queue ++ [B] }
  /-- One validation pass succeeds: the whole (sub-)batch lands atomically. -/
  | land (s : State Tx Sym Val) (B : List Tx) (q : List (List Tx)) (hq : s.queue = B :: q) (hOk : batchOk P s.main B = true) :
      Step s { s with main := applyAtomic P s.main B, mainLog := s.mainLog ++ B, history := s.history ++ [applyAtomic P s.main B], commits := s.commits ++ [(s.main, B)], queue := q, passes := s.passes + 1 }
  /-- One validation pass fails on a batch of length `≥ 2`: bisect it. -/
  | split (s : State Tx Sym Val) (B : List Tx) (q : List (List Tx)) (hq : s.queue = B :: q) (hFail : ¬ batchOk P s.main B = true) (hLen : ¬ B.length ≤ 1) :
      Step s { s with queue := (B.splitAt (B.length / 2)).1 :: (B.splitAt (B.length / 2)).2 :: q, passes := s.passes + 1 }
  /-- One validation pass fails on a singleton (or empty) batch: reject it. -/
  | reject (s : State Tx Sym Val) (B : List Tx) (q : List (List Tx)) (hq : s.queue = B :: q)
      (hFail : ¬ batchOk P s.main B = true) (hLen : B.length ≤ 1) :
      Step s { s with rejected := s.rejected ++ B, queue := q, passes := s.passes + 1 }
inductive Reachable (m₀ : Main Sym Val) : State Tx Sym Val → Prop where
  | init : Reachable m₀ (initState m₀)
  | step {s₁ s₂ : State Tx Sym Val} : Reachable m₀ s₁ → Step P s₁ s₂ → Reachable m₀ s₂
inductive Star : State Tx Sym Val → State Tx Sym Val → Prop where
  | refl (s : State Tx Sym Val) : Star s s
  | head {a b c : State Tx Sym Val} : Step P a b → Star b c → Star a c
theorem star_trans {a b c : State Tx Sym Val} (h₁ : Star P a b) (h₂ : Star P b c) :
    Star P a c := by
  induction h₁ with | refl => exact h₂ | head hs _ ih => exact Star.head hs (ih h₂)
theorem reachable_star {m₀ : Main Sym Val} {a b : State Tx Sym Val} (ha : Reachable P m₀ a)
    (h : Star P a b) : Reachable P m₀ b := by
  induction h with | refl => exact ha | head hs _ ih => exact ih (Reachable.step ha hs)
/-- Simulation: from a queue headed by `B`, the machine runs (one step per validation pass) to
    exactly the outcome of `bisect`. -/
theorem run_bisect (s : State Tx Sym Val) (B : List Tx) (q : List (List Tx))
    (hq : s.queue = B :: q) :
    ∃ s', Star P s s' ∧ s'.main = (bisect P s.main B).main ∧
      s'.mainLog = s.mainLog ++ (bisect P s.main B).landed ∧
      s'.history = s.history ++ (bisect P s.main B).snaps ∧
      s'.commits = s.commits ++ (bisect P s.main B).commits ∧
      s'.rejected = s.rejected ++ (bisect P s.main B).rejected ∧
      s'.queue = q ∧ s'.passes = s.passes + (bisect P s.main B).passes := by
  by_cases hok : batchOk P s.main B = true
  · rw [bisect_of_ok P hok]; exact ⟨_, Star.head (Step.land s B q hq hok) (Star.refl _), rfl, rfl, rfl, rfl, by simp, rfl, rfl⟩
  · by_cases hl : B.length ≤ 1
    · rw [bisect_of_short P hok hl]; exact ⟨_, Star.head (Step.reject s B q hq hok hl) (Star.refl _), rfl, by simp, by simp, by simp, rfl, rfl, rfl⟩
    · rw [bisect_of_split P hok hl]
      obtain ⟨s₂, h₁₂, hm₂, hl₂, hh₂, hc₂, hr₂, hq₂, hp₂⟩ := run_bisect { s with queue := (B.splitAt (B.length / 2)).1 :: (B.splitAt (B.length / 2)).2 :: q, passes := s.passes + 1 } (B.splitAt (B.length / 2)).1 ((B.splitAt (B.length / 2)).2 :: q) rfl
      obtain ⟨s₃, h₂₃, hm₃, hl₃, hh₃, hc₃, hr₃, hq₃, hp₃⟩ := run_bisect s₂ (B.splitAt (B.length / 2)).2 q hq₂
      dsimp only at hm₂ hl₂ hh₂ hc₂ hr₂ hp₂; rw [hm₂] at hm₃ hl₃ hh₃ hc₃ hr₃ hp₃
      refine ⟨s₃, Star.head (Step.split s B q hq hok hl) (star_trans P h₁₂ h₂₃), hm₃, ?_, ?_, ?_, ?_, hq₃, ?_⟩
      · rw [hl₃, hl₂, List.append_assoc]
      · rw [hh₃, hh₂, List.append_assoc]
      · rw [hc₃, hc₂, List.append_assoc]
      · rw [hr₃, hr₂, List.append_assoc]
      · rw [hp₃, hp₂]; dsimp only; omega
termination_by B.length
decreasing_by
  all_goals first | (apply split_lt_left; assumption) | (apply split_lt_right; assumption)
/-- The safety invariant. -/
structure Inv (s : State Tx Sym Val) : Prop where
  mainValid : validSnap P s.main
  historyValid : ∀ h ∈ s.history, validSnap P h
  logGood : ∀ t ∈ s.mainLog, P.good t = true
  commitsOk : ∀ c ∈ s.commits, batchOk P c.1 c.2 = true
theorem inv_init {m₀ : Main Sym Val} (h₀ : validSnap P m₀) : Inv P (initState m₀ : State Tx Sym Val) where
  mainValid := h₀
  historyValid := fun h hh => by simp only [initState, List.mem_singleton] at hh; rw [hh]; exact h₀
  logGood := fun _ ht => by simp [initState] at ht
  commitsOk := fun _ hc => by simp [initState] at hc
theorem inv_step {s₁ s₂ : State Tx Sym Val} (h : Inv P s₁) (hs : Step P s₁ s₂) : Inv P s₂ := by
  cases hs with
  | submit => exact ⟨h.mainValid, h.historyValid, h.logGood, h.commitsOk⟩
  | land B q _ hOk =>
    obtain ⟨hg, _, _, hv⟩ := batchOk_parts P hOk
    refine ⟨hv, fun x hx => ?_, fun t ht => ?_, fun c hc => ?_⟩
    · rcases List.mem_append.1 hx with hx | hx <;> (first | exact h.historyValid x hx | (rw [List.mem_singleton.1 hx]; exact hv))
    · rcases List.mem_append.1 ht with ht | ht <;> (first | exact h.logGood t ht | exact hg t ht)
    · rcases List.mem_append.1 hc with hc | hc <;> (first | exact h.commitsOk c hc | (rw [List.mem_singleton.1 hc]; exact hOk))
  | split => exact ⟨h.mainValid, h.historyValid, h.logGood, h.commitsOk⟩
  | reject => exact ⟨h.mainValid, h.historyValid, h.logGood, h.commitsOk⟩
theorem inv_reachable {m₀ : Main Sym Val} (h₀ : validSnap P m₀) {s : State Tx Sym Val}
    (h : Reachable P m₀ s) : Inv P s := by
  induction h with | init => exact inv_init P h₀ | step _ hs ih => exact inv_step P ih hs
/-- Theorem 1 (soundness): from a valid genesis, every committed snapshot on `main` satisfies
    `validSnap`, every committed transaction passed `good`, and every landed batch passed a full
    validation pass (combined-batch validity). -/
theorem groupCommit_soundness {m₀ : Main Sym Val} (h₀ : validSnap P m₀) {s : State Tx Sym Val}
    (h : Reachable P m₀ s) :
    validSnap P s.main ∧ (∀ snap ∈ s.history, validSnap P snap) ∧
    (∀ t ∈ s.mainLog, P.good t = true) ∧ (∀ c ∈ s.commits, batchOk P c.1 c.2 = true) :=
  let hInv := inv_reachable P h₀ h
  ⟨hInv.mainValid, hInv.historyValid, hInv.logGood, hInv.commitsOk⟩
/-- No invalid transaction is ever on `main`. -/
theorem groupCommit_no_invalid_tx {m₀ : Main Sym Val} (h₀ : validSnap P m₀)
    {s : State Tx Sym Val} (h : Reachable P m₀ s) {t : Tx} (hBad : P.good t = false) :
    t ∉ s.mainLog := fun ht => by
  have hg := (inv_reachable P h₀ h).logGood t ht; rw [hBad] at hg; cases hg
/-- Theorem 2 (append-only, zero reverts): every step extends `mainLog`, the snapshot history and
    the commit log; nothing committed is ever removed or rewritten. -/
theorem groupCommit_monotone_no_reverts {s s' : State Tx Sym Val} (hs : Step P s s') :
    s.mainLog <+: s'.mainLog ∧ s.history <+: s'.history ∧ s.commits <+: s'.commits := by
  cases hs with | submit => exact ⟨⟨[], List.append_nil _⟩, ⟨[], List.append_nil _⟩, ⟨[], List.append_nil _⟩⟩ | land B => exact ⟨⟨B, rfl⟩, ⟨_, rfl⟩, ⟨_, rfl⟩⟩ | split => exact ⟨⟨[], List.append_nil _⟩, ⟨[], List.append_nil _⟩, ⟨[], List.append_nil _⟩⟩ | reject => exact ⟨⟨[], List.append_nil _⟩, ⟨[], List.append_nil _⟩, ⟨[], List.append_nil _⟩⟩
/-- Theorem 2 over any number of steps. -/
theorem groupCommit_monotone_star {s s' : State Tx Sym Val} (h : Star P s s') :
    s.mainLog <+: s'.mainLog ∧ s.history <+: s'.history ∧ s.commits <+: s'.commits := by
  induction h with
  | refl => exact ⟨⟨[], List.append_nil _⟩, ⟨[], List.append_nil _⟩, ⟨[], List.append_nil _⟩⟩
  | head hs _ ih =>
    have h₁ := groupCommit_monotone_no_reverts P hs
    exact ⟨h₁.1.trans ih.1, h₁.2.1.trans ih.2.1, h₁.2.2.trans ih.2.2⟩
/-- Theorem 3 on the machine: from any reachable state whose next pending batch holds a valid
    orthogonal `t` and an invalid `bad`, the machine bisects to a reachable state where `t` is on
    `main` and `bad` is rejected (and never on `main`). -/
theorem groupCommit_bisect_run {m₀ : Main Sym Val} (h₀ : validSnap P m₀)
    {s : State Tx Sym Val} (hr : Reachable P m₀ s) (B : List Tx) (q : List (List Tx))
    (hq : s.queue = B :: q) (t bad : Tx) (hnd : B.Nodup) (ht : t ∈ B) (hbad : bad ∈ B)
    (hgood : P.good t = true) (hBad : P.good bad = false)
    (horth : ∀ u ∈ B, u ≠ t → disj P t u = true) (hcas : casOk P s.main t = true)
    (hpres : ∀ m', validSnap P m' → validSnap P (applyTx P m' t)) :
    ∃ s', Reachable P m₀ s' ∧ s'.queue = q ∧ t ∈ s'.mainLog ∧ bad ∈ s'.rejected ∧
      bad ∉ s'.mainLog := by
  obtain ⟨s', hst, _, hl, _, _, hrj, hq', _⟩ := run_bisect P s B q hq
  have iso := groupCommit_bisect_isolates_good P s.main B t bad
    (inv_reachable P h₀ hr).mainValid hnd ht hbad hgood hBad horth hcas hpres
  have hr' := reachable_star P hr hst
  refine ⟨s', hr', hq', ?_, ?_, groupCommit_no_invalid_tx P h₀ hr' hBad⟩
  · rw [hl]; exact List.mem_append.2 (Or.inr iso.1)
  · rw [hrj]; exact List.mem_append.2 (Or.inr iso.2.2.1)
/-- Theorem 4 (serializability, no lost update): every batch that ever landed on `main` produced
    exactly the sequential result of its members, and each of its writes saw the current version
    of its symbol (no unseen concurrent write is overwritten) and is that symbol's only write in
    the batch. -/
theorem groupCommit_serializability_no_lost_update {m₀ : Main Sym Val} (h₀ : validSnap P m₀)
    {s : State Tx Sym Val} (h : Reachable P m₀ s) :
    ∀ c ∈ s.commits,
      applyAtomic P c.1 c.2 = applySeq P c.1 c.2 ∧
      ∀ t ∈ c.2, ∀ x ∈ P.writes t,
        c.1.ver x = P.base t x ∧ (applyAtomic P c.1 c.2).val x = P.val t x ∧
        (applyAtomic P c.1 c.2).ver x = c.1.ver x + 1 ∧ ∀ u ∈ c.2, u ≠ t → x ∉ P.writes u :=
  fun c hc => batchOk_no_lost_update P ((inv_reachable P h₀ h).commitsOk c hc)
end Validation
/-! ## Non-vacuity witnesses -/
/-- Concrete instance: tx `n` writes symbol `n` with value `1` having observed version `0`;
    tx `99` fails its own checks and would also break the invariant `snapshot 99 = 0`. -/
def demo : Spec Nat Nat Nat where
  writes t := [t]
  val _ _ := 1
  base _ _ := 0
  good t := t != 99
  snapOk σ := σ 99 == 0
def demo₀ : Main Nat Nat := { val := fun _ => 0, ver := fun _ => 0 }
/-- Witness 5a: a 3-tx batch lands on `main` in ONE validation pass. -/
theorem witness_single_pass_batch : ∃ s : State Nat Nat Nat, Reachable demo demo₀ s ∧ s.mainLog = [1, 2, 3] ∧ s.passes = 1 ∧ s.commits.length = 1 ∧ s.queue = [] :=
  ⟨_, Reachable.step (Reachable.step Reachable.init (Step.submit _ [1, 2, 3])) (Step.land _ [1, 2, 3] [] rfl (by decide)), rfl, rfl, rfl, rfl⟩
/-- Witness 5b: the mixed batch `[1, 99]` fails, is bisected, `1` lands and `99` is rejected,
    in three validation passes. -/
theorem witness_mixed_batch_bisects : ∃ s : State Nat Nat Nat, Reachable demo demo₀ s ∧ s.mainLog = [1] ∧ s.rejected = [99] ∧ s.passes = 3 ∧ s.queue = [] ∧ s.commits = [(demo₀, [1])] :=
  ⟨_, Reachable.step (Reachable.step (Reachable.step (Reachable.step Reachable.init (Step.submit _ [1, 99])) (Step.split _ [1, 99] [] rfl (by decide) (by decide))) (Step.land _ [1] [[99]] rfl (by decide))) (Step.reject _ [99] [] rfl (by decide) (by decide)), rfl, rfl, rfl, rfl, rfl⟩
theorem demo_pres (m' : Main Nat Nat) (h : validSnap demo m') :
    validSnap demo (applyTx demo m' 1) := by
  have h99 : (applyTx demo m' 1).val 99 = m'.val 99 := by simp [applyTx, demo]
  show ((applyTx demo m' 1).val 99 == 0) = true; rw [h99]; exact h
/-- Every hypothesis of theorem 3 holds on the witness batch, so its conclusion is not vacuous. -/
theorem witness_isolation_hyps_satisfiable : 1 ∈ (bisect demo demo₀ [1, 99]).landed ∧ 1 ∉ (bisect demo demo₀ [1, 99]).rejected ∧ 99 ∈ (bisect demo demo₀ [1, 99]).rejected ∧ 99 ∉ (bisect demo demo₀ [1, 99]).landed ∧ (bisect demo demo₀ [1, 99]).passes ≤ 3 :=
  groupCommit_bisect_isolates_good demo demo₀ [1, 99] 1 99 rfl (by decide) (by decide) (by decide) rfl rfl (by decide) rfl demo_pres
/-- The machine-level bisection run is reachable on the witness batch. -/
theorem witness_bisect_run : ∃ s', Reachable demo demo₀ s' ∧ s'.queue = [] ∧ 1 ∈ s'.mainLog ∧ 99 ∈ s'.rejected ∧ 99 ∉ s'.mainLog :=
  groupCommit_bisect_run demo (m₀ := demo₀) rfl (Reachable.step Reachable.init (Step.submit _ [1, 99])) [1, 99] [] rfl 1 99 (by decide) (by decide) (by decide) rfl rfl (by decide) rfl demo_pres
section CulpritFirst
variable [DecidableEq Tx]
def dropFirst (c : Tx) : List Tx → List Tx
  | [] => [] | a :: rest => if a = c then rest else a :: dropFirst c rest
theorem length_dropFirst_eq {c : Tx} : ∀ {B : List Tx}, c ∈ B → (dropFirst c B).length + 1 = B.length
  | [], h => by cases h
  | a :: rest, h => by
    by_cases ha : a = c
    · simp [dropFirst, ha]
    · have hm : c ∈ rest := by rcases List.mem_cons.1 h with rfl | hr; exact absurd rfl ha; exact hr
      have ih := length_dropFirst_eq hm; simp [dropFirst, ha]; omega
theorem length_dropFirst_lt {c : Tx} {B : List Tx} (h : c ∈ B) : (dropFirst c B).length < B.length := by
  have := length_dropFirst_eq h; omega
theorem mem_of_mem_dropFirst {c t : Tx} : ∀ {B : List Tx}, t ∈ dropFirst c B → t ∈ B
  | [], h => by simp [dropFirst] at h
  | a :: rest, h => by
    by_cases ha : a = c
    · simp [dropFirst, ha] at h; exact List.mem_cons_of_mem a h
    · simp only [dropFirst, ha, ↓reduceIte, List.mem_cons] at h ⊢
      rcases h with rfl | hr; exact Or.inl rfl; exact Or.inr (mem_of_mem_dropFirst hr)
theorem mem_dropFirst_of_ne {c t : Tx} (hne : t ≠ c) : ∀ {B : List Tx}, t ∈ B → t ∈ dropFirst c B
  | [], h => by cases h
  | a :: rest, h => by
    by_cases ha : a = c
    · rcases List.mem_cons.1 h with rfl | hr; exact absurd ha hne; simp [dropFirst, ha, hr]
    · simp only [dropFirst, ha, ↓reduceIte, List.mem_cons]
      rcases List.mem_cons.1 h with rfl | hr; exact Or.inl rfl; exact Or.inr (mem_dropFirst_of_ne hne hr)
theorem nodup_dropFirst {c : Tx} : ∀ {B : List Tx}, B.Nodup → (dropFirst c B).Nodup
  | [], _ => .nil
  | a :: rest, h => by have hnd := List.nodup_cons.1 h; by_cases ha : a = c; · simp [dropFirst, ha, hnd.2]
                       · simp only [dropFirst, ha, ↓reduceIte]; exact List.nodup_cons.2 ⟨fun ht => hnd.1 (mem_of_mem_dropFirst ht), nodup_dropFirst hnd.2⟩
theorem not_mem_dropFirst_self {c : Tx} : ∀ {B : List Tx}, B.Nodup → c ∉ dropFirst c B
  | [], _ => by simp [dropFirst]
  | a :: rest, h => by have hnd := List.nodup_cons.1 h; by_cases ha : a = c; · simp [dropFirst, ha]; exact ha ▸ hnd.1
                       · simp only [dropFirst, ha, ↓reduceIte, List.mem_cons]; rintro (rfl | hr); exact ha rfl; exact not_mem_dropFirst_self hnd.2 hr
def culpritHit (culprit : List Tx → Option Tx) (B : List Tx) : Option Tx :=
  match culprit B with | some c => if c ∈ B then some c else none | none => none
theorem culpritHit_eq_some_iff {culprit : List Tx → Option Tx} {B : List Tx} {c : Tx} : culpritHit culprit B = some c ↔ culprit B = some c ∧ c ∈ B := by
  unfold culpritHit; cases culprit B with | none => simp | some a => by_cases hm : a ∈ B <;> simp [hm] <;> exact fun h => h ▸ hm
theorem culpritHit_mem {culprit : List Tx → Option Tx} {B : List Tx} (h : (culpritHit culprit B).isSome) : (culpritHit culprit B).get h ∈ B :=
  (culpritHit_eq_some_iff.1 (Option.some_get h).symm).2
section BisectCulprit
variable [DecidableEq Sym]
/-- Verified O(1) culprit-first group-commit with binary fallback (#102): validates `[c]` alone before rejection. -/
def bisectCulprit (culprit : List Tx → Option Tx) (m : Main Sym Val) (B : List Tx) : Res Tx Sym Val :=
  if batchOk P m B = true then { main := applyAtomic P m B, landed := B, rejected := [], snaps := [applyAtomic P m B], commits := [(m, B)], passes := 1 }
  else if B.length ≤ 1 then { main := m, landed := [], rejected := B, snaps := [], commits := [], passes := 1 }
  else if hC : (culpritHit culprit B).isSome then
    let c := (culpritHit culprit B).get hC; let r₁ := bisectCulprit culprit m [c]; let r₂ := bisectCulprit culprit r₁.main (dropFirst c B)
    { main := r₂.main, landed := r₁.landed ++ r₂.landed, rejected := r₁.rejected ++ r₂.rejected, snaps := r₁.snaps ++ r₂.snaps, commits := r₁.commits ++ r₂.commits, passes := 1 + r₁.passes + r₂.passes }
  else
    let r₁ := bisectCulprit culprit m (B.splitAt (B.length / 2)).1; let r₂ := bisectCulprit culprit r₁.main (B.splitAt (B.length / 2)).2
    { main := r₂.main, landed := r₁.landed ++ r₂.landed, rejected := r₁.rejected ++ r₂.rejected, snaps := r₁.snaps ++ r₂.snaps, commits := r₁.commits ++ r₂.commits, passes := 1 + r₁.passes + r₂.passes }
termination_by B.length
decreasing_by all_goals first | (simp only [List.length_singleton]; omega) | exact length_dropFirst_lt (culpritHit_mem hC) | (apply split_lt_left; assumption) | (apply split_lt_right; assumption)
theorem bisectCulprit_of_ok {culprit : List Tx → Option Tx} {m : Main Sym Val} {B : List Tx} (h : batchOk P m B = true) :
    bisectCulprit P culprit m B = { main := applyAtomic P m B, landed := B, rejected := [], snaps := [applyAtomic P m B], commits := [(m, B)], passes := 1 } := by
  conv => lhs; rw [bisectCulprit]; simp only [ite_eq_left_of_eq_true _ _ (eq_true h)]
theorem bisectCulprit_of_short {culprit : List Tx → Option Tx} {m : Main Sym Val} {B : List Tx} (h : ¬ batchOk P m B = true) (hl : B.length ≤ 1) :
    bisectCulprit P culprit m B = { main := m, landed := [], rejected := B, snaps := [], commits := [], passes := 1 } := by
  conv => lhs; rw [bisectCulprit]; simp only [ite_eq_right_of_eq_false _ _ (eq_false h), ite_eq_left_of_eq_true _ _ (eq_true hl)]
theorem bisectCulprit_of_culprit {culprit : List Tx → Option Tx} {m : Main Sym Val} {B : List Tx} (h : ¬ batchOk P m B = true) (hl : ¬ B.length ≤ 1) (hC : (culpritHit culprit B).isSome) :
    bisectCulprit P culprit m B = let c := (culpritHit culprit B).get hC; let r₁ := bisectCulprit P culprit m [c]; let r₂ := bisectCulprit P culprit r₁.main (dropFirst c B); { main := r₂.main, landed := r₁.landed ++ r₂.landed, rejected := r₁.rejected ++ r₂.rejected, snaps := r₁.snaps ++ r₂.snaps, commits := r₁.commits ++ r₂.commits, passes := 1 + r₁.passes + r₂.passes } := by
  conv => lhs; rw [bisectCulprit]; simp only [ite_eq_right_of_eq_false _ _ (eq_false h), ite_eq_right_of_eq_false _ _ (eq_false hl), hC, ↓reduceDIte]
theorem bisectCulprit_of_split {culprit : List Tx → Option Tx} {m : Main Sym Val} {B : List Tx} (h : ¬ batchOk P m B = true) (hl : ¬ B.length ≤ 1) (hC : ¬ (culpritHit culprit B).isSome) :
    bisectCulprit P culprit m B = let r₁ := bisectCulprit P culprit m (B.splitAt (B.length / 2)).1; let r₂ := bisectCulprit P culprit r₁.main (B.splitAt (B.length / 2)).2; { main := r₂.main, landed := r₁.landed ++ r₂.landed, rejected := r₁.rejected ++ r₂.rejected, snaps := r₁.snaps ++ r₂.snaps, commits := r₁.commits ++ r₂.commits, passes := 1 + r₁.passes + r₂.passes } := by
  conv => lhs; rw [bisectCulprit]; simp only [ite_eq_right_of_eq_false _ _ (eq_false h), ite_eq_right_of_eq_false _ _ (eq_false hl)]
  split; exact absurd ‹_› hC; rfl
/-- O(1) verified fast path: isolating one culprit `c` settles any valid orthogonal batch in 3 passes total. -/
theorem bisectCulprit_o1_on_single_culprit (culprit : List Tx → Option Tx) (m : Main Sym Val) (B : List Tx)
    {c : Tx} (hFail : batchOk P m B ≠ true) (hLen : ¬ B.length ≤ 1) (hc : culprit B = some c) (hm : c ∈ B)
    (hBadC : batchOk P m [c] ≠ true) (hRest : batchOk P m (dropFirst c B) = true) :
    (bisectCulprit P culprit m B).landed = dropFirst c B ∧ (bisectCulprit P culprit m B).rejected = [c] ∧ (bisectCulprit P culprit m B).passes = 3 := by
  have hHit : culpritHit culprit B = some c := by simp [culpritHit, hc, hm]
  have hSome : (culpritHit culprit B).isSome = true := by simp [hHit]
  have hcEq : (culpritHit culprit B).get hSome = c := by simp [hHit]
  rw [bisectCulprit_of_culprit P hFail hLen hSome]; dsimp only
  rw [hcEq, bisectCulprit_of_short P hBadC (by simp), bisectCulprit_of_ok P hRest]; exact ⟨rfl, rfl, rfl⟩
/-- Worst-case pass bound across verified culprit-first and binary fallback (`≤ 2 * B.length - 1`). -/
theorem bisectCulprit_passes (culprit : List Tx → Option Tx) (m : Main Sym Val) (B : List Tx)
    (h : 0 < B.length) : (bisectCulprit P culprit m B).passes ≤ 2 * B.length - 1 := by
  by_cases hok : batchOk P m B = true
  · rw [bisectCulprit_of_ok P hok]; simp; omega
  · by_cases hl : B.length ≤ 1
    · rw [bisectCulprit_of_short P hok hl]; simp; omega
    · by_cases hC : (culpritHit culprit B).isSome
      · have hcMem := culpritHit_mem hC; have hEqLen := length_dropFirst_eq hcMem
        have h₁ := bisectCulprit_passes culprit m [(culpritHit culprit B).get hC] (by simp)
        have h₂ := bisectCulprit_passes culprit (bisectCulprit P culprit m [(culpritHit culprit B).get hC]).main (dropFirst ((culpritHit culprit B).get hC) B) (by omega)
        rw [bisectCulprit_of_culprit P hok hl hC]; dsimp only; simp only [List.length_singleton] at h₁; omega
      · obtain ⟨hsum, hpos₁, hpos₂⟩ := split_len hl
        have h₁ := bisectCulprit_passes culprit m (B.splitAt (B.length / 2)).1 hpos₁
        have h₂ := bisectCulprit_passes culprit (bisectCulprit P culprit m (B.splitAt (B.length / 2)).1).main (B.splitAt (B.length / 2)).2 hpos₂
        rw [bisectCulprit_of_split P hok hl hC]; dsimp only; omega
termination_by B.length
decreasing_by all_goals first | (simp only [List.length_singleton]; omega) | exact length_dropFirst_lt (culpritHit_mem hC) | (apply split_lt_left; assumption) | (apply split_lt_right; assumption)
/-- Soundness & partition completeness of `bisectCulprit`. -/
theorem bisectCulprit_spec (culprit : List Tx → Option Tx) (m : Main Sym Val) (B : List Tx) :
    (validSnap P m → validSnap P (bisectCulprit P culprit m B).main) ∧ (∀ s ∈ (bisectCulprit P culprit m B).snaps, validSnap P s) ∧
    (∀ t ∈ (bisectCulprit P culprit m B).landed, P.good t = true) ∧ (∀ c ∈ (bisectCulprit P culprit m B).commits, batchOk P c.1 c.2 = true) ∧
    (∀ t, t ∈ B ↔ t ∈ (bisectCulprit P culprit m B).landed ∨ t ∈ (bisectCulprit P culprit m B).rejected) := by
  by_cases hok : batchOk P m B = true
  · rw [bisectCulprit_of_ok P hok]; obtain ⟨hg, _, _, hv⟩ := batchOk_parts P hok
    refine ⟨fun _ => hv, fun s hs => by simp at hs; rw [hs]; exact hv, hg, fun c hc => by simp at hc; rw [hc]; exact hok, fun t => by simp⟩
  · by_cases hl : B.length ≤ 1
    · rw [bisectCulprit_of_short P hok hl]; refine ⟨id, ?_, ?_, ?_, ?_⟩ <;> simp
    · by_cases hC : (culpritHit culprit B).isSome
      · rw [bisectCulprit_of_culprit P hok hl hC]; dsimp only
        obtain ⟨v₁, s₁, g₁, c₁, p₁⟩ := bisectCulprit_spec culprit m [(culpritHit culprit B).get hC]
        obtain ⟨v₂, s₂, g₂, c₂, p₂⟩ := bisectCulprit_spec culprit (bisectCulprit P culprit m [(culpritHit culprit B).get hC]).main (dropFirst ((culpritHit culprit B).get hC) B)
        refine ⟨fun hm => v₂ (v₁ hm), fun s hs => by rcases List.mem_append.1 hs with h | h <;> (first | exact s₁ s h | exact s₂ s h),
          fun t ht => by rcases List.mem_append.1 ht with h | h <;> (first | exact g₁ t h | exact g₂ t h),
          fun c hc => by rcases List.mem_append.1 hc with h | h <;> (first | exact c₁ c h | exact c₂ c h),
          fun t => by
            have hmem : t ∈ B ↔ t ∈ [(culpritHit culprit B).get hC] ∨ t ∈ dropFirst ((culpritHit culprit B).get hC) B := by
              constructor
              · intro ht; by_cases htc : t = (culpritHit culprit B).get hC; exact Or.inl (by simp [htc]); exact Or.inr (mem_dropFirst_of_ne htc ht)
              · rintro (htc | hr); exact (List.mem_singleton.1 htc) ▸ culpritHit_mem hC; exact mem_of_mem_dropFirst hr
            rw [hmem, p₁ t, p₂ t, List.mem_append, List.mem_append]; constructor <;> rintro ((h | h) | (h | h)) <;> first | exact Or.inl (Or.inl h) | exact Or.inr (Or.inl h) | exact Or.inl (Or.inr h) | exact Or.inr (Or.inr h)⟩
      · rw [bisectCulprit_of_split P hok hl hC]; dsimp only
        obtain ⟨v₁, s₁, g₁, c₁, p₁⟩ := bisectCulprit_spec culprit m (B.splitAt (B.length / 2)).1
        obtain ⟨v₂, s₂, g₂, c₂, p₂⟩ := bisectCulprit_spec culprit (bisectCulprit P culprit m (B.splitAt (B.length / 2)).1).main (B.splitAt (B.length / 2)).2
        refine ⟨fun hm => v₂ (v₁ hm), fun s hs => by rcases List.mem_append.1 hs with h | h <;> (first | exact s₁ s h | exact s₂ s h),
          fun t ht => by rcases List.mem_append.1 ht with h | h <;> (first | exact g₁ t h | exact g₂ t h),
          fun c hc => by rcases List.mem_append.1 hc with h | h <;> (first | exact c₁ c h | exact c₂ c h),
          fun t => by rw [split_mem (B := B), p₁ t, p₂ t, List.mem_append, List.mem_append]; constructor <;> rintro ((h | h) | (h | h)) <;> first | exact Or.inl (Or.inl h) | exact Or.inr (Or.inl h) | exact Or.inl (Or.inr h) | exact Or.inr (Or.inr h)⟩
termination_by B.length
decreasing_by all_goals first | (simp only [List.length_singleton]; omega) | exact length_dropFirst_lt (culpritHit_mem hC) | (apply split_lt_left; assumption) | (apply split_lt_right; assumption)
theorem bisectCulprit_frame (culprit : List Tx → Option Tx) (m : Main Sym Val) (B : List Tx) (x : Sym) (hx : ∀ u ∈ B, x ∉ P.writes u) :
    (bisectCulprit P culprit m B).main.ver x = m.ver x ∧ (bisectCulprit P culprit m B).main.val x = m.val x := by
  by_cases hok : batchOk P m B = true
  · rw [bisectCulprit_of_ok P hok]; simp [applyAtomic, writer_none P hx]
  · by_cases hl : B.length ≤ 1
    · rw [bisectCulprit_of_short P hok hl]; exact ⟨rfl, rfl⟩
    · by_cases hC : (culpritHit culprit B).isSome
      · rw [bisectCulprit_of_culprit P hok hl hC]; dsimp only
        have h₁ := bisectCulprit_frame culprit m [(culpritHit culprit B).get hC] x (fun u hu => hx u ((List.mem_singleton.1 hu) ▸ culpritHit_mem hC))
        have h₂ := bisectCulprit_frame culprit (bisectCulprit P culprit m [(culpritHit culprit B).get hC]).main (dropFirst ((culpritHit culprit B).get hC) B) x (fun u hu => hx u (mem_of_mem_dropFirst hu))
        exact ⟨h₂.1.trans h₁.1, h₂.2.trans h₁.2⟩
      · rw [bisectCulprit_of_split P hok hl hC]; dsimp only
        have h₁ := bisectCulprit_frame culprit m (B.splitAt (B.length / 2)).1 x (fun u hu => hx u (split_mem.2 (Or.inl hu)))
        have h₂ := bisectCulprit_frame culprit (bisectCulprit P culprit m (B.splitAt (B.length / 2)).1).main (B.splitAt (B.length / 2)).2 x (fun u hu => hx u (split_mem.2 (Or.inr hu)))
        exact ⟨h₂.1.trans h₁.1, h₂.2.trans h₁.2⟩
termination_by B.length
decreasing_by all_goals first | (simp only [List.length_singleton]; omega) | exact length_dropFirst_lt (culpritHit_mem hC) | (apply split_lt_left; assumption) | (apply split_lt_right; assumption)
/-- Unconditional isolation (NO `hSound` assumption!): for ANY culprit heuristic, valid orthogonal txs always land. -/
theorem bisectCulprit_isolates (culprit : List Tx → Option Tx) (m : Main Sym Val) (B : List Tx) (t : Tx)
    (hm : validSnap P m) (hnd : B.Nodup) (ht : t ∈ B) (hg : P.good t = true) (horth : ∀ u ∈ B, u ≠ t → disj P t u = true)
    (hcas : casOk P m t = true) (hpres : ∀ m', validSnap P m' → validSnap P (applyTx P m' t)) :
    t ∈ (bisectCulprit P culprit m B).landed ∧ t ∉ (bisectCulprit P culprit m B).rejected := by
  by_cases hok : batchOk P m B = true
  · rw [bisectCulprit_of_ok P hok]; exact ⟨ht, by simp⟩
  · by_cases hl : B.length ≤ 1
    · exfalso; have hB : B = [t] := by cases B with | nil => simp at ht | cons a r => cases r with | nil => rw [List.mem_singleton.1 ht] | cons _ _ => exact absurd hl (by simp only [List.length_cons]; omega)
      rw [hB] at hok; exact hok (singleton_ok P hm hg hcas hpres)
    · by_cases hC : (culpritHit culprit B).isSome
      · rw [bisectCulprit_of_culprit P hok hl hC]; dsimp only
        by_cases htc : t = (culpritHit culprit B).get hC
        · have ih := bisectCulprit_isolates culprit m [(culpritHit culprit B).get hC] t hm (by simp) (by simp [htc]) hg (fun u hu hne => absurd (List.mem_singleton.1 hu ▸ htc.symm) hne) hcas hpres
          have hn₂ : t ∉ dropFirst ((culpritHit culprit B).get hC) B := htc ▸ not_mem_dropFirst_self hnd
          have p₂ := (bisectCulprit_spec P culprit (bisectCulprit P culprit m [(culpritHit culprit B).get hC]).main (dropFirst ((culpritHit culprit B).get hC) B)).2.2.2.2 t
          refine ⟨List.mem_append.2 (Or.inl ih.1), fun h => ?_⟩; rcases List.mem_append.1 h with h | h; exact ih.2 h; exact hn₂ (p₂.2 (Or.inr h))
        · have hn₁ : t ∉ [(culpritHit culprit B).get hC] := by simp [htc]
          have spec₁ := bisectCulprit_spec P culprit m [(culpritHit culprit B).get hC]; have p₁ := spec₁.2.2.2.2 t
          have hcas₁ : casOk P (bisectCulprit P culprit m [(culpritHit culprit B).get hC]).main t = true := by
            simp only [casOk, List.all_eq_true, decide_eq_true_eq] at hcas ⊢; intro x hx
            have hno : ∀ u ∈ [(culpritHit culprit B).get hC], x ∉ P.writes u := fun u hu hxu => (disj_spec P).1 (horth u ((List.mem_singleton.1 hu) ▸ culpritHit_mem hC) (fun e => hn₁ (e ▸ hu))) x hx hxu
            rw [(bisectCulprit_frame P culprit m _ x hno).1]; exact hcas x hx
          have ih := bisectCulprit_isolates culprit (bisectCulprit P culprit m [(culpritHit culprit B).get hC]).main (dropFirst ((culpritHit culprit B).get hC) B) t (spec₁.1 hm) (nodup_dropFirst hnd) (mem_dropFirst_of_ne htc ht) hg (fun u hu => horth u (mem_of_mem_dropFirst hu)) hcas₁ hpres
          refine ⟨List.mem_append.2 (Or.inr ih.1), fun h => ?_⟩; rcases List.mem_append.1 h with h | h; exact hn₁ (p₁.2 (Or.inr h)); exact ih.2 h
      · rw [bisectCulprit_of_split P hok hl hC]; dsimp only; obtain ⟨nd₁, nd₂, hdis⟩ := split_nodup hnd
        have sub₁ : ∀ u ∈ (B.splitAt (B.length / 2)).1, u ∈ B := fun u hu => split_mem.2 (Or.inl hu)
        have sub₂ : ∀ u ∈ (B.splitAt (B.length / 2)).2, u ∈ B := fun u hu => split_mem.2 (Or.inr hu)
        rcases split_mem.1 ht with h₁ | h₂
        · have ih := bisectCulprit_isolates culprit m _ t hm nd₁ h₁ hg (fun u hu => horth u (sub₁ u hu)) hcas hpres
          have hn₂ : t ∉ (B.splitAt (B.length / 2)).2 := fun h => hdis t h₁ t h rfl
          have p₂ := (bisectCulprit_spec P culprit (bisectCulprit P culprit m (B.splitAt (B.length / 2)).1).main (B.splitAt (B.length / 2)).2).2.2.2.2 t
          refine ⟨List.mem_append.2 (Or.inl ih.1), fun h => ?_⟩; rcases List.mem_append.1 h with h | h; exact ih.2 h; exact hn₂ (p₂.2 (Or.inr h))
        · have hn₁ : t ∉ (B.splitAt (B.length / 2)).1 := fun h => hdis t h t h₂ rfl
          have spec₁ := bisectCulprit_spec P culprit m (B.splitAt (B.length / 2)).1; have p₁ := spec₁.2.2.2.2 t
          have hcas₁ : casOk P (bisectCulprit P culprit m (B.splitAt (B.length / 2)).1).main t = true := by
            simp only [casOk, List.all_eq_true, decide_eq_true_eq] at hcas ⊢; intro x hx
            have hno : ∀ u ∈ (B.splitAt (B.length / 2)).1, x ∉ P.writes u := fun u hu hxu => (disj_spec P).1 (horth u (sub₁ u hu) (fun e => hn₁ (e ▸ hu))) x hx hxu
            rw [(bisectCulprit_frame P culprit m _ x hno).1]; exact hcas x hx
          have ih := bisectCulprit_isolates culprit (bisectCulprit P culprit m (B.splitAt (B.length / 2)).1).main _ t (spec₁.1 hm) nd₂ h₂ hg (fun u hu => horth u (sub₂ u hu)) hcas₁ hpres
          refine ⟨List.mem_append.2 (Or.inr ih.1), fun h => ?_⟩; rcases List.mem_append.1 h with h | h; exact hn₁ (p₁.2 (Or.inr h)); exact ih.2 h
termination_by B.length
decreasing_by all_goals first | (simp only [List.length_singleton]; omega) | exact length_dropFirst_lt (culpritHit_mem hC) | (apply split_lt_left; assumption) | (apply split_lt_right; assumption)
end BisectCulprit
end CulpritFirst
def demoCulprit (B : List Nat) : Option Nat := if 99 ∈ B then some 99 else none
def badDemoCulprit (_ : List Nat) : Option Nat := some 1
/-- O(1) verified witness: isolating `99` out of an 8-tx batch lands `[1..7]` in 3 passes total. -/
theorem witness_culprit_first_two_passes : (bisectCulprit demo demoCulprit demo₀ [1, 2, 3, 99, 4, 5, 6, 7]).landed = [1, 2, 3, 4, 5, 6, 7] ∧
    (bisectCulprit demo demoCulprit demo₀ [1, 2, 3, 99, 4, 5, 6, 7]).rejected = [99] ∧ (bisectCulprit demo demoCulprit demo₀ [1, 2, 3, 99, 4, 5, 6, 7]).passes = 3 :=
  bisectCulprit_o1_on_single_culprit demo demoCulprit demo₀ [1, 2, 3, 99, 4, 5, 6, 7] (c := 99) (by decide) (by decide) (by decide) (by decide) (by decide) (by decide)
/-- Even an adversarial culprit heuristic blaming valid `1` still lands `1` and rejects `99`. -/
theorem witness_adversarial_culprit_lands_valid : 1 ∈ (bisectCulprit demo badDemoCulprit demo₀ [1, 99]).landed ∧ 1 ∉ (bisectCulprit demo badDemoCulprit demo₀ [1, 99]).rejected :=
  bisectCulprit_isolates demo badDemoCulprit demo₀ [1, 99] 1 rfl (by decide) (by decide) rfl (by decide) rfl demo_pres

end SACE.GroupCommitBisect
