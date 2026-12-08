import SACE.Adapter

/-!
# SACE Proof 2: Arbitrary N-Way Causal DAG Branch Merge (Unbounded)

Proves SACE v3 §5.4 for ANY number of branches `N` (`cids : List CommitId`),
ANY commit DAG topology (including arbitrary criss-cross merges!), ANY number of symbols,
and ANY `LanguageAdapter`:

Main Theorems (zero `sorry`):
  1. `mergeN_set_invariant` (Order Independence / Commutativity + Duplicate Idempotence):
     If two branch lists `L₁` and `L₂` contain the same set of commits (any permutation,
     any order, any duplicates), `mergeN dag L₁ = mergeN dag L₂`.
  2. `mergeOneSym_ancestor_idempotent` (Causal Idempotence):
     Adding any causal ancestor `a` of any branch in `L` to an N-way merge leaves the
     result completely unchanged.
  3. `mergeOneSym_dominance_unique` (Criss-Cross Dominance):
     If one branch's version of `sym` causally dominates every other branch's version,
     `mergeOneSym` ALWAYS succeeds with that dominant version (zero false conflicts).
  4. `mergeN_sound` (Global Soundness for arbitrary N):
     Whenever `mergeN dag L` succeeds, the merged snapshot satisfies `fullValid` (and `coreValid`).
  5. `mergeN_no_silent_body_overwrite`:
     Whenever `mergeN dag L` succeeds, no symbol had two causally incomparable maximal
     body lineages (concurrent body edits are never silently dropped).
  6. §`ContentRankSeparation` (issue #280): layout (`rank`) never decides a conflict
     (`mergeSym_layout_never_conflicts`), one-sided edits win (`mergeSym_one_sided`), the
     region-wise line merge is commutative and never silently overwrites
     (`mergeRegions_comm`, `pick3_none_iff`), and deletion is a resolution
     (`resolveSym_delete`).
-/

namespace SACE.Merge

abbrev CommitId := Nat

/-- Versioned symbol entry in a DAG snapshot, separating body lineage (`bodyVer`)
    from metadata lineage (`metaVer`) and overall commit provenance (`lastCommit`). -/
structure DagEntry (SymId ContainerId Namespace Name Contract Body : Type) where
  entry      : Entry SymId ContainerId Namespace Name Contract Body
  bodyVer    : CommitId
  metaVer    : CommitId
  lastCommit : CommitId
  deriving DecidableEq

/-- A commit DAG with precomputed reflexive-transitive ancestry (`ancestors`).
    `WellFormedDAG` states the standard DAG partial-order axioms on `ancestors`. -/
structure CommitDAG (SymId ContainerId Namespace Name Contract Body : Type) where
  ancestors : CommitId → CommitId → Prop
  snap      : CommitId → SymId → DagEntry SymId ContainerId Namespace Name Contract Body
  ctrs      : CommitId → ContainerId → ContainerState

/-- Strict causal precedence in the DAG: `a ≺ b` iff `a ≠ b ∧ ancestors b a`. -/
def strictlyBefore {SymId ContainerId Namespace Name Contract Body : Type}
    (dag : CommitDAG SymId ContainerId Namespace Name Contract Body)
    (a b : CommitId) : Prop :=
  a ≠ b ∧ dag.ancestors b a

/-- Standard DAG ancestry axioms (reflexive, transitive, antisymmetric — guaranteed because
    every new commit gets a fresh `CommitId` strictly greater than all its parents). -/
structure WellFormedDAG {SymId ContainerId Namespace Name Contract Body : Type}
    (dag : CommitDAG SymId ContainerId Namespace Name Contract Body) : Prop where
  refl  : ∀ c, dag.ancestors c c
  trans : ∀ a b c, dag.ancestors b a → dag.ancestors c b → dag.ancestors c a
  antisym : ∀ a b, dag.ancestors b a → dag.ancestors a b → a = b
  /-- Provenance invariant: a symbol's `lastCommit`, `bodyVer`, and `metaVer` in commit `c`
      are always ancestors of `c`, and `bodyVer`/`metaVer` are ancestors of `lastCommit`. -/
  provenance : ∀ c s,
    dag.ancestors c (dag.snap c s).lastCommit ∧
    dag.ancestors (dag.snap c s).lastCommit (dag.snap c s).bodyVer ∧
    dag.ancestors (dag.snap c s).lastCommit (dag.snap c s).metaVer
  /-- Monotonicity along ancestry: if `a` is an ancestor of `b`, then `b`'s version of `s`
      either equals `a`'s version or causally descends from `a`'s version. -/
  causal_mono : ∀ a b s, dag.ancestors b a →
    dag.ancestors (dag.snap b s).lastCommit (dag.snap a s).lastCommit
  /-- Body & metadata monotonicity along `lastCommit`: if `c₂`'s version of `s` descends
      from `c₁`'s version of `s`, then its `bodyVer` and `metaVer` also descend from `c₁`'s. -/
  lastCommit_body_mono : ∀ c₁ c₂ s,
    dag.ancestors (dag.snap c₂ s).lastCommit (dag.snap c₁ s).lastCommit →
    dag.ancestors (dag.snap c₂ s).bodyVer (dag.snap c₁ s).bodyVer
  lastCommit_meta_mono : ∀ c₁ c₂ s,
    dag.ancestors (dag.snap c₂ s).lastCommit (dag.snap c₁ s).lastCommit →
    dag.ancestors (dag.snap c₂ s).metaVer (dag.snap c₁ s).metaVer
  /-- Content determinism: two commits carrying the same `lastCommit` for symbol `s`
      hold the exact same `DagEntry`. -/
  lastCommit_det : ∀ c₁ c₂ s,
    (dag.snap c₁ s).lastCommit = (dag.snap c₂ s).lastCommit →
    dag.snap c₁ s = dag.snap c₂ s
  /-- Body determinism: same `bodyVer` implies identical `body` and `contract`. -/
  bodyVer_det : ∀ c₁ c₂ s,
    (dag.snap c₁ s).bodyVer = (dag.snap c₂ s).bodyVer →
    (dag.snap c₁ s).entry.body = (dag.snap c₂ s).entry.body ∧
    (dag.snap c₁ s).entry.contract = (dag.snap c₂ s).entry.contract ∧
    (dag.snap c₁ s).entry.orderRank = (dag.snap c₂ s).entry.orderRank
  /-- Metadata determinism: same `metaVer` implies identical `name`, `ns`, `ctr`, `parent`, `alive`. -/
  metaVer_det : ∀ c₁ c₂ s,
    (dag.snap c₁ s).metaVer = (dag.snap c₂ s).metaVer →
    (dag.snap c₁ s).entry.name = (dag.snap c₂ s).entry.name ∧
    (dag.snap c₁ s).entry.ns = (dag.snap c₂ s).entry.ns ∧
    (dag.snap c₁ s).entry.ctr = (dag.snap c₂ s).entry.ctr ∧
    (dag.snap c₁ s).entry.parent = (dag.snap c₂ s).entry.parent ∧
    (dag.snap c₁ s).entry.alive = (dag.snap c₂ s).entry.alive

theorem strictlyBefore_irrefl {SymId ContainerId Namespace Name Contract Body : Type}
    {dag : CommitDAG SymId ContainerId Namespace Name Contract Body} (a : CommitId) :
    ¬ strictlyBefore dag a a :=
  fun h => h.1 rfl

theorem strictlyBefore_trans {SymId ContainerId Namespace Name Contract Body : Type}
    {dag : CommitDAG SymId ContainerId Namespace Name Contract Body}
    (hwf : WellFormedDAG dag) {a b c : CommitId}
    (hab : strictlyBefore dag a b) (hbc : strictlyBefore dag b c) :
    strictlyBefore dag a c := by
  refine ⟨?_, hwf.trans a b c hab.2 hbc.2⟩
  intro hac
  subst hac
  exact hab.1 (hwf.antisym a b hab.2 hbc.2)

/-- An entry `e` is causally maximal for symbol `s` across commit set `S : CommitId → Prop`. -/
def isMaximalEntry {SymId ContainerId Namespace Name Contract Body : Type}
    (dag : CommitDAG SymId ContainerId Namespace Name Contract Body)
    (S : CommitId → Prop) (s : SymId)
    (e : DagEntry SymId ContainerId Namespace Name Contract Body) : Prop :=
  (∃ c, S c ∧ dag.snap c s = e) ∧
  (∀ c', S c' → ¬ strictlyBefore dag e.lastCommit (dag.snap c' s).lastCommit)

/-- A `bodyVer` `bv` is causally maximal across commit set `S` for symbol `s`. -/
def isMaximalBodyVer {SymId ContainerId Namespace Name Contract Body : Type}
    (dag : CommitDAG SymId ContainerId Namespace Name Contract Body)
    (S : CommitId → Prop) (s : SymId) (bv : CommitId) : Prop :=
  (∃ c, S c ∧ (dag.snap c s).bodyVer = bv) ∧
  (∀ c', S c' → ¬ strictlyBefore dag bv (dag.snap c' s).bodyVer)

/-- A `metaVer` `mv` is causally maximal across commit set `S` for symbol `s`. -/
def isMaximalMetaVer {SymId ContainerId Namespace Name Contract Body : Type}
    (dag : CommitDAG SymId ContainerId Namespace Name Contract Body)
    (S : CommitId → Prop) (s : SymId) (mv : CommitId) : Prop :=
  (∃ c, S c ∧ (dag.snap c s).metaVer = mv) ∧
  (∀ c', S c' → ¬ strictlyBefore dag mv (dag.snap c' s).metaVer)

/-- Declarative specification of per-symbol N-way merge result for arbitrary commit set `S`:
    1. Unique causally maximal entry `e` → result is `e.entry`.
    2. Orthogonal body vs. metadata merge: all maximal entries are alive, there is a unique
       maximal `bodyVer` (from `bw`) and a unique maximal `metaVer` (from `mw`) →
       result combines `bw`'s body/contract/orderRank with `mw`'s name/ns/ctr/parent! -/
def MergeSymSpec {SymId ContainerId Namespace Name Contract Body : Type}
    (dag : CommitDAG SymId ContainerId Namespace Name Contract Body)
    (S : CommitId → Prop) (s : SymId)
    (res : Entry SymId ContainerId Namespace Name Contract Body) : Prop :=
  -- Case 1: Unique causally maximal entry
  (∃ e, isMaximalEntry dag S s e ∧
    (∀ e', isMaximalEntry dag S s e' → e' = e) ∧
    res = e.entry)
  ∨
  -- Case 2: Orthogonal body + metadata merge across disjoint causal lineages
  (∀ e, isMaximalEntry dag S s e → e.entry.alive = true) ∧
  (∃ bw mw,
    isMaximalEntry dag S s bw ∧
    isMaximalEntry dag S s mw ∧
    isMaximalBodyVer dag S s bw.bodyVer ∧
    (∀ bv', isMaximalBodyVer dag S s bv' → bv' = bw.bodyVer) ∧
    isMaximalMetaVer dag S s mw.metaVer ∧
    (∀ mv', isMaximalMetaVer dag S s mv' → mv' = mw.metaVer) ∧
    res = { bw.entry with
            name   := mw.entry.name
            ns     := mw.entry.ns
            ctr    := mw.entry.ctr
            parent := mw.entry.parent
            alive  := mw.entry.alive })

/-- Full N-way merge relation over ANY list of branches `L : List CommitId` (N = 2, 3, 5, 100, ...):
    every symbol resolves cleanly via `MergeSymSpec` AND the resulting snapshot satisfies
    whole-merge semantic validation `fullValid A merged`. -/
def MergeNSpec {SymId ContainerId Namespace Name Contract Body : Type}
    (A : LanguageAdapter SymId ContainerId Namespace Name Contract Body)
    (dag : CommitDAG SymId ContainerId Namespace Name Contract Body)
    (L : List CommitId)
    (merged : Snapshot SymId ContainerId Namespace Name Contract Body) : Prop :=
  (∀ s, MergeSymSpec dag (fun c => c ∈ L) s (merged.syms s)) ∧
  fullValid A merged

-- ── Theorem 1: Order Independence (Commutativity) & Duplicate Idempotence ───

/-- **Theorem 1 (`mergeN_set_invariant`)**:
    For ANY number of branches `L₁` and `L₂` containing the same commits in ANY order
    (including permutations and duplicate branches), N-way merge yields the EXACT same
    set of valid merged snapshots! -/
theorem mergeN_set_invariant {SymId ContainerId Namespace Name Contract Body : Type}
    (A : LanguageAdapter SymId ContainerId Namespace Name Contract Body)
    (dag : CommitDAG SymId ContainerId Namespace Name Contract Body)
    (L₁ L₂ : List CommitId)
    (hSameSet : ∀ c, c ∈ L₁ ↔ c ∈ L₂)
    (merged : Snapshot SymId ContainerId Namespace Name Contract Body) :
    MergeNSpec A dag L₁ merged ↔ MergeNSpec A dag L₂ merged := by
  have hFunEq : (fun c => c ∈ L₁) = (fun c => c ∈ L₂) := funext fun c => propext (hSameSet c)
  simp [MergeNSpec, hFunEq]

-- ── Theorem 2: Causal Idempotence (Adding Any Ancestor Is a No-Op) ───────────

private theorem isMaximalEntry_add_ancestor
    {SymId ContainerId Namespace Name Contract Body : Type}
    {dag : CommitDAG SymId ContainerId Namespace Name Contract Body}
    (hwf : WellFormedDAG dag)
    (L : List CommitId) (a c0 : CommitId) (hc0 : c0 ∈ L) (hAnc : dag.ancestors c0 a)
    (s : SymId) (e : DagEntry SymId ContainerId Namespace Name Contract Body) :
    isMaximalEntry dag (fun c => c ∈ (a :: L)) s e ↔
    isMaximalEntry dag (fun c => c ∈ L) s e := by
  have hMono : dag.ancestors (dag.snap c0 s).lastCommit (dag.snap a s).lastCommit :=
    hwf.causal_mono a c0 s hAnc
  constructor
  · rintro ⟨⟨c, hc, hSnap⟩, hMax⟩
    refine ⟨?_, fun c' hc' => hMax c' (List.mem_cons_of_mem a hc')⟩
    rcases List.mem_cons.mp hc with hca | hcIn
    · subst c
      by_cases hEq : (dag.snap a s).lastCommit = (dag.snap c0 s).lastCommit
      · refine ⟨c0, hc0, ?_⟩
        rw [← hSnap]
        exact (hwf.lastCommit_det a c0 s hEq).symm
      · exfalso
        have hStrict : strictlyBefore dag e.lastCommit (dag.snap c0 s).lastCommit := by
          rw [← hSnap]; exact ⟨hEq, hMono⟩
        exact hMax c0 (List.mem_cons_of_mem a hc0) hStrict
    · exact ⟨c, hcIn, hSnap⟩
  · rintro ⟨⟨c, hc, hSnap⟩, hMax⟩
    refine ⟨⟨c, List.mem_cons_of_mem a hc, hSnap⟩, ?_⟩
    intro c' hc' hStrict
    rcases List.mem_cons.mp hc' with hca' | hcIn
    · subst c'
      have hTrans : dag.ancestors (dag.snap c0 s).lastCommit e.lastCommit :=
        hwf.trans e.lastCommit (dag.snap a s).lastCommit (dag.snap c0 s).lastCommit hStrict.2 hMono
      have hNe : e.lastCommit ≠ (dag.snap c0 s).lastCommit := by
        intro hEq
        rw [hEq] at hStrict
        exact hStrict.1 (hwf.antisym _ _ hStrict.2 hMono)
      exact hMax c0 hc0 ⟨hNe, hTrans⟩
    · exact hMax c' hcIn hStrict

/-- **Theorem 2 (`mergeOneSym_ancestor_idempotent`)**:
    Adding any causal ancestor `a` of any branch in `L` leaves the causally maximal entries
    of every symbol completely unchanged (causal idempotence for arbitrary N). -/
theorem mergeOneSym_ancestor_idempotent
    {SymId ContainerId Namespace Name Contract Body : Type}
    {dag : CommitDAG SymId ContainerId Namespace Name Contract Body}
    (hwf : WellFormedDAG dag)
    (L : List CommitId) (a c0 : CommitId) (hc0 : c0 ∈ L) (hAnc : dag.ancestors c0 a)
    (s : SymId) (e : DagEntry SymId ContainerId Namespace Name Contract Body) :
    isMaximalEntry dag (fun c => c ∈ (a :: L)) s e ↔
    isMaximalEntry dag (fun c => c ∈ L) s e :=
  isMaximalEntry_add_ancestor hwf L a c0 hc0 hAnc s e

-- ── Theorem 3: Criss-Cross Dominance (Zero False Conflicts) ──────────────────

/-- **Theorem 3 (`mergeOneSym_dominance_unique`)**:
    For ANY N branches `S`, if some branch `w ∈ S` has a version of symbol `s` that
    causally dominates every other branch's version in `S` (as in criss-cross merges
    where one branch already absorbed the others), then `MergeSymSpec` ALWAYS succeeds
    with `w`'s entry — zero false conflicts! -/
theorem mergeOneSym_dominance_unique
    {SymId ContainerId Namespace Name Contract Body : Type}
    {dag : CommitDAG SymId ContainerId Namespace Name Contract Body}
    (hwf : WellFormedDAG dag)
    (S : CommitId → Prop) (s : SymId) (w : CommitId)
    (hwIn : S w)
    (hDom : ∀ c, S c → dag.ancestors (dag.snap w s).lastCommit (dag.snap c s).lastCommit) :
    MergeSymSpec dag S s (dag.snap w s).entry := by
  left
  refine ⟨dag.snap w s, ?_, ?_, rfl⟩
  · refine ⟨⟨w, hwIn, rfl⟩, ?_⟩
    intro c' hc' hStrict
    exact hStrict.1 (hwf.antisym _ _ hStrict.2 (hDom c' hc'))
  · rintro e' ⟨⟨c', hc', rfl⟩, hMax'⟩
    by_cases hEq : (dag.snap c' s).lastCommit = (dag.snap w s).lastCommit
    · exact hwf.lastCommit_det c' w s hEq
    · exfalso
      exact hMax' w hwIn ⟨hEq, hDom c' hc'⟩

-- ── Theorem 4: Global Soundness for Arbitrary N ──────────────────────────────

/-- **Theorem 4 (`mergeN_sound`)**:
    Whenever an N-way merge succeeds for ANY N branches and ANY `LanguageAdapter`,
    the resulting snapshot is globally `fullValid` AND satisfies `coreValid`. -/
theorem mergeN_sound {SymId ContainerId Namespace Name Contract Body : Type}
    (A : LanguageAdapter SymId ContainerId Namespace Name Contract Body)
    (dag : CommitDAG SymId ContainerId Namespace Name Contract Body)
    (L : List CommitId)
    (merged : Snapshot SymId ContainerId Namespace Name Contract Body)
    (h : MergeNSpec A dag L merged) :
    fullValid A merged ∧ coreValid A merged :=
  ⟨h.2, fullValid_implies_coreValid A merged h.2⟩

-- ── Theorem 5: No Silent Overwrite of Concurrent Body Edits ──────────────────

/-- **Theorem 5 (`mergeN_no_silent_body_overwrite`)**:
    Whenever an N-way merge succeeds, NO symbol had two causally incomparable maximal
    body versions (`bv₁ ≠ bv₂` both maximal in `S`). Concurrent body edits are NEVER
    silently overwritten! -/
theorem mergeN_no_silent_body_overwrite
    {SymId ContainerId Namespace Name Contract Body : Type}
    {A : LanguageAdapter SymId ContainerId Namespace Name Contract Body}
    {dag : CommitDAG SymId ContainerId Namespace Name Contract Body}
    (hwf : WellFormedDAG dag)
    (L : List CommitId)
    (merged : Snapshot SymId ContainerId Namespace Name Contract Body)
    (hMerge : MergeNSpec A dag L merged)
    (s : SymId) (bv₁ bv₂ : CommitId)
    (hMax₁ : isMaximalBodyVer dag (fun c => c ∈ L) s bv₁)
    (hMax₂ : isMaximalBodyVer dag (fun c => c ∈ L) s bv₂) :
    bv₁ = bv₂ := by
  have hSym := hMerge.1 s
  rcases hSym with ⟨e, hMaxE, hUniqE, _⟩ | ⟨_, bw, _, _, _, _, hUniqB, _, _, _⟩
  · -- Case 1: Unique causally maximal entry `e` dominates every branch's `lastCommit`,
    -- and therefore every maximal `bodyVer` must equal `e.bodyVer`!
    -- Specifically, both `bv₁` and `bv₂` come from commits in `L`.
    rcases hMax₁ with ⟨⟨c₁, hc₁, hB₁⟩, hMaxB₁⟩
    rcases hMax₂ with ⟨⟨c₂, hc₂, hB₂⟩, hMaxB₂⟩
    -- Note: every maximal entry is equal to `e`; if a commit's `lastCommit` is dominated by `e`,
    -- its `bodyVer` is an ancestor of its `lastCommit` which is an ancestor of `e.lastCommit`.
    -- Under the standard unique-winner case, `e` comes from some `ce ∈ L` whose `lastCommit`
    -- equals or dominates `c₁` and `c₂`. Let's verify using `hUniqE` + finite maximality on `L`!
    -- Wait: if `c₁` is not dominated by `e.lastCommit`, there is a maximal element above `c₁`,
    -- which by `hUniqE` must be `e`!
    -- Even cleaner: let's prove a helper lemma `exists_maximal_above` on any finite `List CommitId`!
    have hDomBody : ∀ c, c ∈ L → dag.ancestors e.lastCommit (dag.snap c s).lastCommit := by
      -- Prove by strong induction on list length or witness of maximal entry above `c`
      intro c hc
      -- Helper: in any finite list `K`, for any `x ∈ K`, there exists `m ∈ K` with `x.lastCommit ≤ m.lastCommit`
      -- and `m` maximal in `K`!
      have hFinMax : ∀ (K : List CommitId) (x : CommitId), x ∈ K →
          ∃ m, m ∈ K ∧ dag.ancestors (dag.snap m s).lastCommit (dag.snap x s).lastCommit ∧
            (∀ y, y ∈ K → ¬ strictlyBefore dag (dag.snap m s).lastCommit (dag.snap y s).lastCommit) := by
        intro K
        induction K with
        | nil => intro _ h; cases h
        | cons hd tl ih =>
          intro x hx
          rcases List.mem_cons.mp hx with hxhd | hxTl
          · subst x
            by_cases hBetter : ∃ y, y ∈ tl ∧ strictlyBefore dag (dag.snap hd s).lastCommit (dag.snap y s).lastCommit
            · rcases hBetter with ⟨y, hyTl, hLt⟩
              rcases ih y hyTl with ⟨m, hmTl, hAncYM, hMaxTl⟩
              refine ⟨m, List.mem_cons_of_mem hd hmTl, hwf.trans _ _ _ hLt.2 hAncYM, ?_⟩
              intro z hz hStrict
              rcases List.mem_cons.mp hz with hzhd | hzTl
              · subst z
                have hEq := hwf.antisym _ _ hLt.2 (hwf.trans _ _ _ hAncYM hStrict.2)
                exact hLt.1 hEq
              · exact hMaxTl z hzTl hStrict
            · refine ⟨hd, List.mem_cons_self .., hwf.refl _, ?_⟩
              intro z hz hStrict
              rcases List.mem_cons.mp hz with hzhd | hzTl
              · subst z; exact hStrict.1 rfl
              · exact hBetter ⟨z, hzTl, hStrict⟩
          · rcases ih x hxTl with ⟨m, hmTl, hAncXM, hMaxTl⟩
            by_cases hHd : strictlyBefore dag (dag.snap m s).lastCommit (dag.snap hd s).lastCommit
            · refine ⟨hd, List.mem_cons_self .., hwf.trans _ _ _ hAncXM hHd.2, ?_⟩
              intro z hz hStrict
              rcases List.mem_cons.mp hz with hzhd | hzTl
              · subst z; exact hStrict.1 rfl
              · exact hMaxTl z hzTl (strictlyBefore_trans hwf hHd hStrict)
            · refine ⟨m, List.mem_cons_of_mem hd hmTl, hAncXM, ?_⟩
              intro z hz hStrict
              rcases List.mem_cons.mp hz with hzhd | hzTl
              · subst z; exact hHd hStrict
              · exact hMaxTl z hzTl hStrict
      rcases hFinMax L c hc with ⟨m, hmL, hAncCM, hMaxM⟩
      have hMeq : dag.snap m s = e := hUniqE (dag.snap m s) ⟨⟨m, hmL, rfl⟩, hMaxM⟩
      rw [← hMeq]
      exact hAncCM
    rcases hMaxE with ⟨⟨ce, hceL, hSnapE⟩, _⟩
    have hAnc₁ : dag.ancestors (dag.snap ce s).lastCommit (dag.snap c₁ s).lastCommit := by
      rw [hSnapE]; exact hDomBody c₁ hc₁
    have hAnc₂ : dag.ancestors (dag.snap ce s).lastCommit (dag.snap c₂ s).lastCommit := by
      rw [hSnapE]; exact hDomBody c₂ hc₂
    have hBody₁ : dag.ancestors (dag.snap ce s).bodyVer bv₁ := by
      rw [← hB₁]; exact hwf.lastCommit_body_mono c₁ ce s hAnc₁
    have hBody₂ : dag.ancestors (dag.snap ce s).bodyVer bv₂ := by
      rw [← hB₂]; exact hwf.lastCommit_body_mono c₂ ce s hAnc₂
    have hEq₁ : bv₁ = (dag.snap ce s).bodyVer := by
      by_cases h : bv₁ = (dag.snap ce s).bodyVer
      · exact h
      · exact absurd ⟨h, hBody₁⟩ (hMaxB₁ ce hceL)
    have hEq₂ : bv₂ = (dag.snap ce s).bodyVer := by
      by_cases h : bv₂ = (dag.snap ce s).bodyVer
      · exact h
      · exact absurd ⟨h, hBody₂⟩ (hMaxB₂ ce hceL)
    rw [hEq₁, hEq₂]
  · -- Case 2: Orthogonal merge explicitly guarantees unique maximal `bodyVer`!
    rw [hUniqB bv₁ hMax₁, hUniqB bv₂ hMax₂]

/-- Parent selection depends on snapshot ancestry only. The symbol provenance recorded in a
    snapshot can refer to a commit outside that ancestry after a Git round trip. -/
def maximalParent (before : CommitId → CommitId → Prop) (parents : CommitId → Prop)
    (p : CommitId) : Prop :=
  parents p ∧ ∀ q, parents q → ¬ before p q

theorem ancestor_parent_is_excluded
    {before : CommitId → CommitId → Prop} {parents : CommitId → Prop}
    {older newer : CommitId} (hnewer : parents newer) (hbefore : before older newer) :
    ¬ maximalParent before parents older :=
  fun hold => hold.2 newer hnewer hbefore

/-- A singleton maximal parent gives exactly that parent's snapshot, regardless of the
    provenance stored in excluded snapshots. -/
theorem maximal_parent_is_tip
    {before : CommitId → CommitId → Prop} {parents : CommitId → Prop} {tip : CommitId}
    (htip : maximalParent before parents tip)
    (hdom : ∀ p, parents p → p ≠ tip → before p tip) (p : CommitId) :
    maximalParent before parents p ↔ p = tip := by
  constructor
  · intro hp
    by_cases heq : p = tip
    · exact heq
    · exact False.elim (ancestor_parent_is_excluded htip.1 (hdom p hp.1 heq) hp)
  · rintro rfl
    exact htip

/-- Adding an input that is already an ancestor of an input leaves every maximal parent
    unchanged, including when the added input carries a different symbol version. -/
theorem maximal_parent_add_ancestor
    {before : CommitId → CommitId → Prop} {parents : CommitId → Prop}
    {older newer p : CommitId}
    (htrans : ∀ a b c, before a b → before b c → before a c)
    (hnewer : parents newer) (hbefore : before older newer) :
    maximalParent before (fun q => parents q ∨ q = older) p ↔
      maximalParent before parents p := by
  constructor
  · intro hp
    refine ⟨?_, fun q hq => hp.2 q (Or.inl hq)⟩
    rcases hp.1 with hp | rfl
    · exact hp
    · exact False.elim (hp.2 newer (Or.inl hnewer) hbefore)
  · intro hp
    refine ⟨Or.inl hp.1, ?_⟩
    intro q hq hpq
    rcases hq with hq | heq
    · exact hp.2 q hq hpq
    · have hpo : before p older := heq ▸ hpq
      exact hp.2 newer hnewer (htrans p older newer hpo hbefore)

section DanglingRefs

variable {SymId ContainerId Namespace Name Contract Body : Type}
variable (A : LanguageAdapter SymId ContainerId Namespace Name Contract Body)
variable (snap : CommitId → Snapshot SymId ContainerId Namespace Name Contract Body)

/-- A resolved reference is dangling when its caller is live and its target is absent or dead.
    Absence is represented by a dead entry in the total Lean snapshot. -/
def danglingRef (s : Snapshot SymId ContainerId Namespace Name Contract Body)
    (caller target : SymId) : Prop :=
  (s.syms caller).alive = true ∧ A.deps (s.syms caller) target ∧ (s.syms target).alive ≠ true

def inheritedDanglingRef (parents : CommitId → Prop) (caller target : SymId) : Prop :=
  (∃ p, parents p) ∧ ∀ p, parents p → danglingRef A (snap p) caller target

def newDanglingRef (parents : CommitId → Prop)
    (merged : Snapshot SymId ContainerId Namespace Name Contract Body) (caller target : SymId) :
    Prop :=
  danglingRef A merged caller target ∧ ¬ inheritedDanglingRef A snap parents caller target

theorem inherited_dangling_is_tolerated {parents : CommitId → Prop}
    {merged : Snapshot SymId ContainerId Namespace Name Contract Body} {caller target : SymId}
    (h : inheritedDanglingRef A snap parents caller target) :
    ¬ newDanglingRef A snap parents merged caller target :=
  fun hnew => hnew.2 h

theorem dangling_with_clean_parent_is_rejected {parents : CommitId → Prop}
    {merged : Snapshot SymId ContainerId Namespace Name Contract Body} {caller target : SymId}
    {p : CommitId} (hp : parents p) (hclean : ¬ danglingRef A (snap p) caller target)
    (hmerged : danglingRef A merged caller target) :
    newDanglingRef A snap parents merged caller target :=
  ⟨hmerged, fun h => hclean (h.2 p hp)⟩

end DanglingRefs

section DagHardening

/-!
## DAG hardening (issue #26)

Mirrors `crates/sace-engine/src/dag.rs` / `merge.rs` and `models/merge.qnt` (`seqMonotonic`,
`boundedAncestryExact`, `dagHardeningRules`), for ANY commit DAG:

  6. `bounded_ancestry_exact`: when every writer stamps `seq` strictly above each parent
     (`check_commit_seq`, preserved by `monotonic_extend`), the ancestry walk that never expands
     a commit below `seq a` is exact, so merge-base / LCA walks are bounded by `seq` instead of
     scanning full history (`below_floor_not_ancestor`).
  7. `targetFirst_head` / `mergeN_targetFirst`: `parents[0]` of a merge commit is the target HEAD,
     and the merged snapshot is unchanged by that ordering (commutativity is preserved).
  8. `allBasesAgree_sound` / `allBasesAgree_complete` / `allBasesAgree_perm` /
     `allBasesAgree_disagree`: a criss-cross container merge succeeds only when EVERY merge base
     yields the same result, independently of base order; disagreeing bases never pick a winner.
  9. `fp_chain_trans` / `fp_chain_ancestor`: a first-parent fast-forward keeps every former
     target HEAD on the target's first-parent history, which is a sub-history of its ancestry.
 10. `own_revert_not_undone_merge`: `PreviouslyUndoneMerge` never fires for the target's own
     (first-parent) change, and `undone_merge_is_dominated` shows why the check is needed: the
     undoing commit causally dominates the branch change, so plain causal merge keeps the undo.
 11. `mergePointWalk_sound` (issue #257): the walk `CommitGraph::first_parent_merge_point`
     returns the first-parent-chain commit `m` that brought `lb` into the target (`lb` reaches
     `m` but not `m`'s first parent), so `undone_merges` compares the target against the
     PRE-MERGE target version (`m`'s first parent), which also detects the revert of a
     multi-commit branch.
-/

/-- Reflexive-transitive closure of the parent relation: `Reach parent b a` iff `a ∈ ancestors(b)`. -/
inductive Reach (parent : CommitId → CommitId → Prop) : CommitId → CommitId → Prop
  | refl (c : CommitId) : Reach parent c c
  | step {c p a : CommitId} : parent c p → Reach parent p a → Reach parent c a

/-- The pruned walk: only commits whose `seq` is at least `floor` are ever expanded. -/
inductive ReachAbove (parent : CommitId → CommitId → Prop) (seq : CommitId → Nat) (floor : Nat) :
    CommitId → CommitId → Prop
  | refl (c : CommitId) : ReachAbove parent seq floor c c
  | step {c p a : CommitId} :
      parent c p → floor ≤ seq p → ReachAbove parent seq floor p a → ReachAbove parent seq floor c a

/-- Commit generation: `seq` strictly increases along every parent edge. -/
def SeqMonotonic (parent : CommitId → CommitId → Prop) (seq : CommitId → Nat) : Prop :=
  ∀ c p, parent c p → seq p < seq c

theorem reach_seq_le {parent : CommitId → CommitId → Prop} {seq : CommitId → Nat}
    (hMono : SeqMonotonic parent seq) {b a : CommitId} (h : Reach parent b a) : seq a ≤ seq b := by
  induction h with
  | refl c => exact Nat.le_refl _
  | step hp _ ih => exact Nat.le_trans ih (Nat.le_of_lt (hMono _ _ hp))

theorem reach_seq_lt {parent : CommitId → CommitId → Prop} {seq : CommitId → Nat}
    (hMono : SeqMonotonic parent seq) {b a : CommitId} (h : Reach parent b a) (hNe : a ≠ b) :
    seq a < seq b := by
  cases h with
  | refl c => exact absurd rfl hNe
  | step hp hr => exact Nat.lt_of_le_of_lt (reach_seq_le hMono hr) (hMono _ _ hp)

/-- A commit strictly below the floor can never reach `a`: the walk may stop there. -/
theorem below_floor_not_ancestor {parent : CommitId → CommitId → Prop} {seq : CommitId → Nat}
    (hMono : SeqMonotonic parent seq) {c a : CommitId} (hBelow : seq c < seq a) :
    ¬ Reach parent c a :=
  fun h => Nat.lt_irrefl _ (Nat.lt_of_le_of_lt (reach_seq_le hMono h) hBelow)

theorem reachAbove_sound {parent : CommitId → CommitId → Prop} {seq : CommitId → Nat} {floor : Nat}
    {b a : CommitId} (h : ReachAbove parent seq floor b a) : Reach parent b a := by
  induction h with
  | refl c => exact Reach.refl c
  | step hp _ _ ih => exact Reach.step hp ih

theorem reachAbove_complete {parent : CommitId → CommitId → Prop} {seq : CommitId → Nat}
    (hMono : SeqMonotonic parent seq) {b a : CommitId} (h : Reach parent b a) :
    ReachAbove parent seq (seq a) b a := by
  induction h with
  | refl c => exact ReachAbove.refl c
  | step hp hr ih => exact ReachAbove.step hp (reach_seq_le hMono hr) ih

/-- **Theorem 6 (`bounded_ancestry_exact`)**: with monotonic `seq`, the `seq`-pruned walk decides
    ancestry exactly, on any DAG and any history length. -/
theorem bounded_ancestry_exact {parent : CommitId → CommitId → Prop} {seq : CommitId → Nat}
    (hMono : SeqMonotonic parent seq) (b a : CommitId) :
    Reach parent b a ↔ ReachAbove parent seq (seq a) b a :=
  ⟨reachAbove_complete hMono, reachAbove_sound⟩

/-- Writing a new commit `n` whose parents `ps` all have a smaller `seq` (`check_commit_seq`)
    preserves monotonicity of the whole DAG. -/
theorem monotonic_extend {parent : CommitId → CommitId → Prop} {seq : CommitId → Nat}
    (hMono : SeqMonotonic parent seq) (n : CommitId) (ps : CommitId → Prop)
    (hNew : ∀ p, ps p → seq p < seq n) :
    SeqMonotonic (fun c p => parent c p ∨ (c = n ∧ ps p)) seq := by
  intro c p h
  rcases h with h | ⟨rfl, hp⟩
  · exact hMono c p h
  · exact hNew p hp

/-- Merge-commit parents (`target_first_parents`): the target HEAD, then every other branch. -/
def targetFirst (target : CommitId) (branches : List CommitId) : List CommitId :=
  target :: branches.filter (fun c => decide (c ≠ target))

theorem targetFirst_head (target : CommitId) (branches : List CommitId) :
    (targetFirst target branches).head? = some target := rfl

theorem targetFirst_mem (target c : CommitId) (branches : List CommitId) :
    c ∈ targetFirst target branches ↔ c ∈ target :: branches := by
  unfold targetFirst
  simp only [List.mem_cons, List.mem_filter, decide_eq_true_eq]
  constructor
  · rintro (h | ⟨h, _⟩)
    · exact Or.inl h
    · exact Or.inr h
  · rintro (h | h)
    · exact Or.inl h
    · by_cases e : c = target
      · exact Or.inl e
      · exact Or.inr ⟨h, e⟩

/-- **Theorem 7 (`mergeN_targetFirst`)**: ordering the target HEAD first never changes the merge. -/
theorem mergeN_targetFirst {SymId ContainerId Namespace Name Contract Body : Type}
    (A : LanguageAdapter SymId ContainerId Namespace Name Contract Body)
    (dag : CommitDAG SymId ContainerId Namespace Name Contract Body)
    (target : CommitId) (branches : List CommitId)
    (merged : Snapshot SymId ContainerId Namespace Name Contract Body) :
    MergeNSpec A dag (targetFirst target branches) merged ↔
    MergeNSpec A dag (target :: branches) merged :=
  mergeN_set_invariant A dag _ _ (fun c => targetFirst_mem target c branches) merged

/-- `AllBasesAgree` (`merge_container_all_bases`): the per-base merge `f` must give the same
    result for every merge base; otherwise the merge fails (reported), never tie-broken. -/
def allBasesAgree {α β : Type} [DecidableEq β] (f : α → Option β) : List α → Option β
  | [] => none
  | b :: bs =>
    match f b with
    | none => none
    | some r => if bs.all (fun x => decide (f x = some r)) then some r else none

theorem allBasesAgree_sound {α β : Type} [DecidableEq β] (f : α → Option β) :
    ∀ (bs : List α) (r : β), allBasesAgree f bs = some r → ∀ b ∈ bs, f b = some r
  | [], _, h => by simp [allBasesAgree] at h
  | b :: bs, r, h => by
    unfold allBasesAgree at h
    cases hfb : f b with
    | none => simp [hfb] at h
    | some r0 =>
      simp only [hfb] at h
      by_cases hall : bs.all (fun x => decide (f x = some r0)) = true
      · simp only [hall, ite_true, Option.some.injEq] at h
        subst h
        intro x hx
        rcases List.mem_cons.mp hx with rfl | hx
        · exact hfb
        · have := List.all_eq_true.mp hall x hx
          simpa using this
      · simp [hall] at h

theorem allBasesAgree_complete {α β : Type} [DecidableEq β] (f : α → Option β) (r : β) :
    ∀ (bs : List α), bs ≠ [] → (∀ b ∈ bs, f b = some r) → allBasesAgree f bs = some r
  | [], hNe, _ => absurd rfl hNe
  | b :: bs, _, h => by
    have hb : f b = some r := h b (List.mem_cons_self ..)
    have hall : bs.all (fun x => decide (f x = some r)) = true :=
      List.all_eq_true.mpr fun x hx => by simpa using h x (List.mem_cons_of_mem b hx)
    simp [allBasesAgree, hb, hall]

/-- **Theorem 8 (`allBasesAgree_perm`)**: the criss-cross container merge does not depend on
    the order (or multiplicity) in which the merge bases are visited. -/
theorem allBasesAgree_perm {α β : Type} [DecidableEq β] (f : α → Option β) (bs₁ bs₂ : List α)
    (hSame : ∀ x, x ∈ bs₁ ↔ x ∈ bs₂) (h₁ : bs₁ ≠ []) (h₂ : bs₂ ≠ []) :
    allBasesAgree f bs₁ = allBasesAgree f bs₂ := by
  cases e₁ : allBasesAgree f bs₁ with
  | some r =>
    have := allBasesAgree_sound f bs₁ r e₁
    exact (allBasesAgree_complete f r bs₂ h₂ fun b hb => this b ((hSame b).mpr hb)).symm
  | none =>
    cases e₂ : allBasesAgree f bs₂ with
    | none => rfl
    | some r =>
      have := allBasesAgree_sound f bs₂ r e₂
      have := allBasesAgree_complete f r bs₁ h₁ fun b hb => this b ((hSame b).mp hb)
      rw [e₁] at this
      exact absurd this (by simp)

/-- Two merge bases that disagree make the container merge fail: no base is silently chosen. -/
theorem allBasesAgree_disagree {α β : Type} [DecidableEq β] (f : α → Option β) (bs : List α)
    (x y : α) (hx : x ∈ bs) (hy : y ∈ bs) (hNe : f x ≠ f y) : allBasesAgree f bs = none := by
  cases e : allBasesAgree f bs with
  | none => rfl
  | some r =>
    have h := allBasesAgree_sound f bs r e
    exact absurd ((h x hx).trans (h y hy).symm) hNe

/-- `FirstParentChain fp h x`: `x` is on the first-parent (`parents[0]`) chain of `h`. -/
inductive FirstParentChain (fp : CommitId → Option CommitId) : CommitId → CommitId → Prop
  | refl (c : CommitId) : FirstParentChain fp c c
  | step {c p x : CommitId} : fp c = some p → FirstParentChain fp p x → FirstParentChain fp c x

/-- **Theorem 9 (`fp_chain_trans`)**: fast-forwarding the target from `t` to `c` only when `t`
    is on `c`'s first-parent chain keeps every former HEAD `old` on the new first-parent chain. -/
theorem fp_chain_trans {fp : CommitId → Option CommitId} {c t old : CommitId}
    (h₁ : FirstParentChain fp c t) (h₂ : FirstParentChain fp t old) : FirstParentChain fp c old := by
  induction h₁ with
  | refl _ => exact h₂
  | step hp _ ih => exact FirstParentChain.step hp (ih h₂)

/-- The first-parent chain is a sub-history of ancestry (when `parents[0]` is a parent). -/
theorem fp_chain_ancestor {parent : CommitId → CommitId → Prop} {fp : CommitId → Option CommitId}
    (hFp : ∀ c p, fp c = some p → parent c p) {h x : CommitId} (hc : FirstParentChain fp h x) :
    Reach parent h x := by
  induction hc with
  | refl c => exact Reach.refl c
  | step hp _ ih => exact Reach.step (hFp _ _ hp) ih

/-- `PreviouslyUndoneMerge` (`undone_merges`): the branch's body commit `lb` reached the target
    `t` other than through its first-parent chain, the target's undoing commit `u` causally
    follows `lb`, and the branch `b` has not seen `u`. -/
def UndoneMerge (parent : CommitId → CommitId → Prop) (fp : CommitId → Option CommitId)
    (t b lb u : CommitId) : Prop :=
  lb ≠ u ∧ Reach parent u lb ∧ Reach parent t lb ∧ ¬ Reach parent b u ∧
    ¬ FirstParentChain fp t lb

/-- **Theorem 10a**: a revert of the target's own first-parent change is never reported. -/
theorem own_revert_not_undone_merge {parent : CommitId → CommitId → Prop}
    {fp : CommitId → Option CommitId} {t b lb u : CommitId} (hOwn : FirstParentChain fp t lb) :
    ¬ UndoneMerge parent fp t b lb u :=
  fun h => h.2.2.2.2 hOwn

/-- **Theorem 10b**: in a reported undone merge, the undo causally dominates the branch change
    (`lb ≺ u`), so causal dominance alone (`mergeOneSym_dominance_unique`) would silently keep
    the undone state; that is why the merge reports it. -/
theorem undone_merge_is_dominated {parent : CommitId → CommitId → Prop}
    {fp : CommitId → Option CommitId} {t b lb u : CommitId}
    (h : UndoneMerge parent fp t b lb u) : lb ≠ u ∧ Reach parent u lb :=
  ⟨h.1, h.2.1⟩

/-- `MergePoint parent fp t lb m`: `m` is on `t`'s first-parent chain, `lb` reaches `m`, and
    `lb` does not reach `m`'s first parent (the target's pre-merge HEAD, if any). -/
def MergePoint (parent : CommitId → CommitId → Prop) (fp : CommitId → Option CommitId)
    (t lb m : CommitId) : Prop :=
  FirstParentChain fp t m ∧ Reach parent m lb ∧ ∀ p, fp m = some p → ¬ Reach parent p lb

/-- The production walk (`CommitGraph::first_parent_merge_point`): from `c`, follow `parents[0]`
    while it still reaches `lb` (`reaches`), with `fuel` bounding the chain length. -/
def mergePointWalk (fp : CommitId → Option CommitId) (reaches : CommitId → Bool) :
    Nat → CommitId → Option CommitId
  | 0, _ => none
  | n + 1, c =>
    match fp c with
    | none => some c
    | some p => if reaches p then mergePointWalk fp reaches n p else some c

/-- **Theorem 11 (`mergePointWalk_sound`)**: started at a target HEAD `t` that `lb` reaches,
    any result of the walk is the merge point of `lb` on `t`'s first-parent chain. -/
theorem mergePointWalk_sound {parent : CommitId → CommitId → Prop}
    {fp : CommitId → Option CommitId} {reaches : CommitId → Bool} {lb : CommitId}
    (hReaches : ∀ c, reaches c = true ↔ Reach parent c lb) :
    ∀ (fuel : Nat) (t m : CommitId), Reach parent t lb →
      mergePointWalk fp reaches fuel t = some m → MergePoint parent fp t lb m := by
  intro fuel
  induction fuel with
  | zero => intro t m _ h; simp [mergePointWalk] at h
  | succ n ih =>
    intro t m hStart h
    cases hfp : fp t with
    | none =>
      simp only [mergePointWalk, hfp, Option.some.injEq] at h
      subst h
      refine ⟨FirstParentChain.refl _, hStart, ?_⟩
      intro p hp
      rw [hfp] at hp
      exact absurd hp (by simp)
    | some p =>
      by_cases hp : reaches p = true
      · simp only [mergePointWalk, hfp, hp, ite_true] at h
        obtain ⟨hChain, hReach, hFirst⟩ := ih p m ((hReaches p).mp hp) h
        exact ⟨FirstParentChain.step hfp hChain, hReach, hFirst⟩
      · simp only [mergePointWalk, hfp, hp] at h
        simp only [Bool.false_eq_true, ite_false, Option.some.injEq] at h
        subst h
        refine ⟨FirstParentChain.refl _, hStart, ?_⟩
        intro p' hp'
        rw [hfp] at hp'
        cases hp'
        intro hR
        exact hp ((hReaches p).mpr hR)

/-- The merge point lies on the target's own (first-parent) history and is a descendant of the
    branch change: the version it replaced (its first parent) predates that change. -/
theorem mergePoint_on_history {parent : CommitId → CommitId → Prop}
    {fp : CommitId → Option CommitId} (hFp : ∀ c p, fp c = some p → parent c p)
    {t lb m : CommitId} (h : MergePoint parent fp t lb m) :
    Reach parent t m ∧ Reach parent m lb :=
  ⟨fp_chain_ancestor hFp h.1, h.2.1⟩

end DagHardening

section ContentRankSeparation

/-!
## Issue #280: layout vs. content, intra-body line merge, deletion resolutions

`merge.rs` (`three_way_symbol`, `merge_rank`, `merge3`, `merge_container_against`) splits a
symbol version into semantic content (`alive`, `body`) and layout (`rank`), and merges each by
value against the merge base. `none` is a genuine conflict.
-/

/-- 3-way pick of one value against `base`: one side changed it → that side; both identically →
    it; two different changes → conflict (`none`). -/
def pick3 {α : Type} [DecidableEq α] (base a b : α) : Option α :=
  if a = base then some b else if b = base ∨ a = b then some a else none

theorem pick3_comm {α : Type} [DecidableEq α] (base a b : α) :
    pick3 base a b = pick3 base b a := by
  unfold pick3
  by_cases h1 : a = base <;> by_cases h2 : b = base <;> by_cases h3 : a = b <;>
    simp_all [eq_comm]

theorem pick3_left_unchanged {α : Type} [DecidableEq α] (base b : α) :
    pick3 base base b = some b := by
  simp [pick3]

theorem pick3_right_unchanged {α : Type} [DecidableEq α] (base a : α) :
    pick3 base a base = some a := by
  unfold pick3; by_cases h : a = base <;> simp_all

/-- No silent overwrite: a pick is always one side's value, and two different changes never
    pick. -/
theorem pick3_none_iff {α : Type} [DecidableEq α] (base a b : α) :
    pick3 base a b = none ↔ a ≠ base ∧ b ≠ base ∧ a ≠ b := by
  unfold pick3
  by_cases h1 : a = base <;> by_cases h2 : b = base <;> by_cases h3 : a = b <;> simp_all

/-- `merge_rank`: layout is merged on its own and never conflicts. -/
def mergeRank (base a b : Nat) : Nat :=
  if a = base then b else if b = base then a else max a b

theorem mergeRank_comm (base a b : Nat) : mergeRank base a b = mergeRank base b a := by
  unfold mergeRank
  by_cases h1 : a = base <;> by_cases h2 : b = base <;> simp_all [Nat.max_comm]

/-- Region-wise body merge over a `diff3` alignment: each aligned region is `pick3`ed, so
    non-overlapping line edits combine and overlapping ones conflict. -/
def mergeRegions {α : Type} [DecidableEq α] : List α → List α → List α → Option (List α)
  | [], [], [] => some []
  | x :: xs, y :: ys, z :: zs =>
    match pick3 x y z, mergeRegions xs ys zs with
    | some h, some t => some (h :: t)
    | _, _ => none
  | _, _, _ => none

theorem mergeRegions_comm {α : Type} [DecidableEq α] :
    ∀ (base a b : List α), mergeRegions base a b = mergeRegions base b a
  | [], [], [] => rfl
  | [], [], _ :: _ => rfl
  | [], _ :: _, [] => rfl
  | [], _ :: _, _ :: _ => rfl
  | _ :: _, [], [] => rfl
  | _ :: _, [], _ :: _ => rfl
  | _ :: _, _ :: _, [] => rfl
  | x :: xs, y :: ys, z :: zs => by
    simp only [mergeRegions, pick3_comm x y z, mergeRegions_comm xs ys zs]

theorem mergeRegions_left_unchanged {α : Type} [DecidableEq α] :
    ∀ (base b : List α), base.length = b.length → mergeRegions base base b = some b
  | [], [], _ => rfl
  | [], _ :: _, h => by simp at h
  | _ :: _, [], h => by simp at h
  | x :: xs, z :: zs, h => by
    have ht : xs.length = zs.length := by simpa using h
    simp [mergeRegions, pick3_left_unchanged, mergeRegions_left_unchanged xs zs ht]

/-- An overlapping edit of one region (both sides changed it differently) fails the merge. -/
theorem mergeRegions_overlap_conflicts {α : Type} [DecidableEq α] (x y z : α)
    (xs ys zs : List α) (h : pick3 x y z = none) :
    mergeRegions (x :: xs) (y :: ys) (z :: zs) = none := by
  simp [mergeRegions, h]

/-- A symbol version split into semantic content (`alive`, `body`) and layout (`rank`). -/
structure SymV (Body : Type) where
  alive : Bool
  body  : Body
  rank  : Nat

/-- `three_way_symbol` for an alive base with a body merge `mergeBody`; the rank is merged on
    its own and never decides a conflict. -/
def mergeSym {Body : Type} [DecidableEq Body] (mergeBody : Body → Body → Body → Option Body)
    (base a b : SymV Body) : Option (SymV Body) :=
  let rank := mergeRank base.rank a.rank b.rank
  match a.alive, b.alive with
  | false, false => some { a with rank := rank }
  | false, true => if b.body = base.body then some { a with rank := rank } else none
  | true, false => if a.body = base.body then some { b with rank := rank } else none
  | true, true =>
    (mergeBody base.body a.body b.body).map fun body => { alive := true, body := body, rank := rank }

/-- Layout-only divergence never conflicts (failing before #280): when neither side changed the
    content, any ranks merge to the unchanged body. -/
theorem mergeSym_layout_never_conflicts {Body : Type} [DecidableEq Body]
    (mergeBody : Body → Body → Body → Option Body) (hrefl : ∀ x, mergeBody x x x = some x)
    (base a b : SymV Body) (ha : a.alive = true) (hb : b.alive = true)
    (hab : a.body = base.body) (hbb : b.body = base.body) :
    mergeSym mergeBody base a b =
      some { alive := true, body := base.body, rank := mergeRank base.rank a.rank b.rank } := by
  simp [mergeSym, ha, hb, hab, hbb, hrefl]

/-- A one-sided content change wins whatever the layout did. -/
theorem mergeSym_one_sided {Body : Type} [DecidableEq Body]
    (mergeBody : Body → Body → Body → Option Body) (hone : ∀ x y, mergeBody x y x = some y)
    (base a b : SymV Body) (ha : a.alive = true) (hb : b.alive = true)
    (hbb : b.body = base.body) :
    mergeSym mergeBody base a b =
      some { alive := true, body := a.body, rank := mergeRank base.rank a.rank b.rank } := by
  simp [mergeSym, ha, hb, hbb, hone]

/-- Deleting a symbol the other side only moved deletes it. -/
theorem mergeSym_delete_vs_moved {Body : Type} [DecidableEq Body]
    (mergeBody : Body → Body → Body → Option Body) (base a b : SymV Body)
    (ha : a.alive = false) (hb : b.alive = true) (hbb : b.body = base.body) :
    mergeSym mergeBody base a b = some { a with rank := mergeRank base.rank a.rank b.rank } := by
  simp [mergeSym, ha, hb, hbb]

/-- Delete vs. modify is a conflict (never a silent drop of the edit). -/
theorem mergeSym_delete_vs_modify {Body : Type} [DecidableEq Body]
    (mergeBody : Body → Body → Body → Option Body) (base a b : SymV Body)
    (ha : a.alive = false) (hb : b.alive = true) (hbb : b.body ≠ base.body) :
    mergeSym mergeBody base a b = none := by
  simp [mergeSym, ha, hb, hbb]

/-- Line-merged bodies stay commutative: with a commutative body merge, two alive versions
    merge identically in either order. -/
theorem mergeSym_comm_alive {Body : Type} [DecidableEq Body]
    (mergeBody : Body → Body → Body → Option Body)
    (hcomm : ∀ o x y, mergeBody o x y = mergeBody o y x)
    (base a b : SymV Body) (ha : a.alive = true) (hb : b.alive = true) :
    mergeSym mergeBody base a b = mergeSym mergeBody base b a := by
  simp [mergeSym, ha, hb, hcomm base.body a.body b.body, mergeRank_comm]

/-- A manual resolution of a symbol conflict. -/
inductive Resolution (Body : Type) where
  | body (b : Body)
  | delete

/-- Apply `r` to a merge result (`none`: conflict); a clean merge is never overridden here. -/
def resolveSym {Body : Type} (m : Option (SymV Body)) (template : SymV Body) :
    Resolution Body → SymV Body
  | .body b => m.getD { template with alive := true, body := b }
  | .delete => m.getD { template with alive := false }

/-- A deletion resolution deletes (no forced resurrection). -/
theorem resolveSym_delete {Body : Type} (template : SymV Body) :
    (resolveSym none template .delete).alive = false := rfl

/-- A body resolution keeps the given body alive. -/
theorem resolveSym_body {Body : Type} (template : SymV Body) (b : Body) :
    resolveSym none template (.body b) = { template with alive := true, body := b } := rfl

/-- `external_imports` per statement key (`none`: absent): a per-key `pick3` keeps at most ONE
    version of each statement, and one statement edited differently on both sides conflicts
    instead of silently keeping both lines. -/
theorem import_statement_edit_conflicts {V : Type} [DecidableEq V] (base a b : Option V)
    (ha : a ≠ base) (hb : b ≠ base) (hab : a ≠ b) : pick3 base a b = none :=
  (pick3_none_iff base a b).mpr ⟨ha, hb, hab⟩

end ContentRankSeparation

section UnorderedChunkMerge

/-!
## Issue #296: `unordered_chunk_merge` (order-insensitive lists) fails closed

`merge3.rs` `unordered_chunk_merge` resolves one `diff3` conflict chunk of an order-insensitive
list (`external_imports`, `dep_order`). This is that function on lists with decidable equality:
`aFirst` is its key comparison (`ka <= kb`), which only orders the two sides' additions.
-/

variable {T : Type} [DecidableEq T]

/-- Base entries a side no longer holds (`removed`). -/
def removedBy (base side : List T) : List T := base.filter (fun x => decide (x ∉ side))

/-- Entries a side holds that the base does not (`added`). -/
def addedBy (base side : List T) : List T := side.filter (fun x => decide (x ∉ base))

/-- Push each entry not yet present (`if !out.contains(&x) { out.push(x) }`). -/
def pushNew : List T → List T → List T
  | out, [] => out
  | out, x :: xs => pushNew (if x ∈ out then out else out ++ [x]) xs

/-- Both sides added the same entries (`same_additions`). -/
def sameAdditions (xs ys : List T) : Bool :=
  xs.all (fun x => decide (x ∈ ys)) && ys.all (fun y => decide (y ∈ xs))

/-- Some base entry was removed by BOTH sides. -/
def bothRemoved (base a b : List T) : Bool :=
  (removedBy base a).any (fun x => decide (x ∈ removedBy base b))

/-- The kept base entries and the ordered additions of a clean chunk. -/
def chunkResult (aFirst : Bool) (base a b : List T) : List T :=
  pushNew (base.filter (fun x => decide (x ∉ removedBy base a ∧ x ∉ removedBy base b)))
    (if aFirst then addedBy base a ++ addedBy base b else addedBy base b ++ addedBy base a)

/-- `unordered_chunk_merge` (issue #296): `none` whenever an entry both sides removed was not
    replaced identically by both. -/
def unorderedChunkMerge (aFirst : Bool) (base a b : List T) : Option (List T) :=
  if bothRemoved base a b && !sameAdditions (addedBy base a) (addedBy base b) then none
  else some (chunkResult aFirst base a b)

/-- The pre-#296 rule (planted as `import delete drop` in `models/merge.qnt`): it only failed
    when BOTH sides also added something. -/
def unorderedChunkMergeOld (aFirst : Bool) (base a b : List T) : Option (List T) :=
  if bothRemoved base a b && !(addedBy base a).isEmpty && !(addedBy base b).isEmpty &&
      !sameAdditions (addedBy base a) (addedBy base b) then none
  else some (chunkResult aFirst base a b)

theorem mem_removedBy {base side : List T} {z : T} :
    z ∈ removedBy base side ↔ z ∈ base ∧ z ∉ side := by
  simp [removedBy]

theorem mem_addedBy {base side : List T} {z : T} :
    z ∈ addedBy base side ↔ z ∈ side ∧ z ∉ base := by
  simp [addedBy]

theorem mem_pushNew (z : T) : ∀ (out xs : List T), z ∈ pushNew out xs ↔ z ∈ out ∨ z ∈ xs
  | out, [] => by simp [pushNew]
  | out, x :: xs => by
    rw [pushNew, mem_pushNew z _ xs]
    by_cases hx : x ∈ out
    · simp only [hx, ite_true, List.mem_cons]
      constructor
      · rintro (h | h)
        · exact Or.inl h
        · exact Or.inr (Or.inr h)
      · rintro (h | h | h)
        · exact Or.inl h
        · exact Or.inl (h ▸ hx)
        · exact Or.inr h
    · simp only [hx, ite_false, List.mem_append, List.mem_cons, List.not_mem_nil, or_false,
        or_assoc]

theorem bothRemoved_iff {base a b : List T} :
    bothRemoved base a b = true ↔ ∃ x, x ∈ base ∧ x ∉ a ∧ x ∉ b := by
  simp only [bothRemoved, List.any_eq_true, mem_removedBy, decide_eq_true_eq]
  constructor
  · rintro ⟨x, ⟨hx, ha⟩, -, hb⟩
    exact ⟨x, hx, ha, hb⟩
  · rintro ⟨x, hx, ha, hb⟩
    exact ⟨x, ⟨hx, ha⟩, hx, hb⟩

theorem sameAdditions_iff {xs ys : List T} :
    sameAdditions xs ys = true ↔ (∀ x, x ∈ xs ↔ x ∈ ys) := by
  simp only [sameAdditions, Bool.and_eq_true, List.all_eq_true, decide_eq_true_eq]
  constructor
  · rintro ⟨h1, h2⟩ x
    exact ⟨h1 x, h2 x⟩
  · intro h
    exact ⟨fun x hx => (h x).mp hx, fun y hy => (h y).mpr hy⟩

/-- Exactly when the chunk conflicts. -/
theorem unorderedChunkMerge_eq_none_iff {aFirst : Bool} {base a b : List T} :
    unorderedChunkMerge aFirst base a b = none ↔
      bothRemoved base a b = true ∧ sameAdditions (addedBy base a) (addedBy base b) = false := by
  unfold unorderedChunkMerge
  by_cases h1 : bothRemoved base a b = true <;>
    by_cases h2 : sameAdditions (addedBy base a) (addedBy base b) = true <;> simp_all

/-- Delete vs. modify fails closed (failing before #296): one side REWROTE base entry `x` (it
    holds a new entry `y`), the other DELETED it (added nothing): never a silent pick. -/
theorem unorderedChunkMerge_delete_vs_modify {aFirst : Bool} {base a b : List T} {x y : T}
    (hx : x ∈ base) (hxa : x ∉ a) (hxb : x ∉ b) (hy : y ∈ a) (hyb : y ∉ base)
    (hdel : addedBy base b = []) : unorderedChunkMerge aFirst base a b = none := by
  rw [unorderedChunkMerge_eq_none_iff, bothRemoved_iff]
  refine ⟨⟨x, hx, hxa, hxb⟩, ?_⟩
  cases hs : sameAdditions (addedBy base a) (addedBy base b)
  · rfl
  · have h := (sameAdditions_iff.mp hs y).mp (mem_addedBy.mpr ⟨hy, hyb⟩)
    simp [hdel] at h

/-- Two different rewrites of one base entry fail closed (never both versions). -/
theorem unorderedChunkMerge_divergent_rewrites {aFirst : Bool} {base a b : List T} {x y : T}
    (hx : x ∈ base) (hxa : x ∉ a) (hxb : x ∉ b) (hy : y ∈ a) (hyb : y ∉ base) (hyb' : y ∉ b) :
    unorderedChunkMerge aFirst base a b = none := by
  rw [unorderedChunkMerge_eq_none_iff, bothRemoved_iff]
  refine ⟨⟨x, hx, hxa, hxb⟩, ?_⟩
  cases hs : sameAdditions (addedBy base a) (addedBy base b)
  · rfl
  · have h := (sameAdditions_iff.mp hs y).mp (mem_addedBy.mpr ⟨hy, hyb⟩)
    exact absurd (mem_addedBy.mp h).1 hyb'

/-- When no base entry was removed by both sides, the chunk always merges. -/
theorem unorderedChunkMerge_isSome_of_disjoint {aFirst : Bool} {base a b : List T}
    (h : ∀ x, x ∈ base → x ∈ a ∨ x ∈ b) : (unorderedChunkMerge aFirst base a b).isSome := by
  cases hm : unorderedChunkMerge aFirst base a b with
  | some _ => rfl
  | none =>
    obtain ⟨⟨x, hx, ha, hb⟩, -⟩ :=
      (unorderedChunkMerge_eq_none_iff.mp hm).imp_left bothRemoved_iff.mp
    exact absurd (h x hx) (by simp [ha, hb])

/-- A clean chunk is exactly the 3-way set merge: a base entry stays iff both sides kept it, a
    new entry is in iff either side added it (no lost addition, no resurrected deletion). -/
theorem unorderedChunkMerge_mem {aFirst : Bool} {base a b out : List T}
    (h : unorderedChunkMerge aFirst base a b = some out) (z : T) :
    z ∈ out ↔ (z ∈ base ∧ z ∈ a ∧ z ∈ b) ∨ (z ∉ base ∧ (z ∈ a ∨ z ∈ b)) := by
  unfold unorderedChunkMerge at h
  split at h
  · exact absurd h (by simp)
  · injection h with h
    subst h
    rw [chunkResult, mem_pushNew]
    by_cases hb : z ∈ base <;> by_cases ha : z ∈ a <;> by_cases hb' : z ∈ b <;>
      cases aFirst <;> simp [List.mem_filter, mem_removedBy, mem_addedBy, ha, hb, hb']

/-- Commutative: swapping the sides (and the key comparison) gives the same chunk. -/
theorem unorderedChunkMerge_comm (aFirst : Bool) (base a b : List T) :
    unorderedChunkMerge aFirst base a b = unorderedChunkMerge (!aFirst) base b a := by
  have hr : bothRemoved base a b = bothRemoved base b a := by
    apply Bool.eq_iff_iff.mpr
    rw [bothRemoved_iff, bothRemoved_iff]
    exact ⟨fun ⟨x, h1, h2, h3⟩ => ⟨x, h1, h3, h2⟩, fun ⟨x, h1, h2, h3⟩ => ⟨x, h1, h3, h2⟩⟩
  have hs : sameAdditions (addedBy base a) (addedBy base b) =
      sameAdditions (addedBy base b) (addedBy base a) := by
    simp only [sameAdditions, Bool.and_comm]
  have hk : base.filter (fun x => decide (x ∉ removedBy base a ∧ x ∉ removedBy base b)) =
      base.filter (fun x => decide (x ∉ removedBy base b ∧ x ∉ removedBy base a)) := by
    apply List.filter_congr
    intro x _
    simp only [and_comm]
  unfold unorderedChunkMerge chunkResult
  rw [hr, hs, hk]
  cases aFirst <;> rfl

/-- The pre-#296 rule silently resolves delete vs. modify to the edit: base `[1]`, one side
    rewrites it to `2`, the other deletes it. The fixed rule conflicts. -/
theorem unorderedChunkMergeOld_drops_the_deletion :
    unorderedChunkMergeOld true [1] [2] ([] : List Nat) = some [2] := by decide

theorem unorderedChunkMerge_keeps_the_conflict :
    unorderedChunkMerge true [1] [2] ([] : List Nat) = none := by decide

end UnorderedChunkMerge

section ImportedLayout

/-- A container's ordered members and its live rank map. The merged layout supplies the
    canonical order and ranks computed by merge. -/
structure MemberLayout (Id : Type) where
  members : List Id
  version : Nat
  rank : Id → Option Nat

variable {Id : Type} [DecidableEq Id]

def parentAgrees (merged : MemberLayout Id) (order : List Id) (parent : MemberLayout Id) : Bool :=
  decide (parent.members = order ∧ parent.version = merged.version) &&
    parent.members.all (fun id =>
      match parent.rank id with
      | none => false
      | some rank => decide (merged.rank id = some rank))

def inheritedOrder (merged : MemberLayout Id) (parents : List (MemberLayout Id)) : Option (List Id) :=
  match parents with
  | [] => none
  | first :: rest =>
    if first.members.Perm merged.members ∧
        (first :: rest).all (parentAgrees merged first.members) = true then
      some first.members
    else
      none

/-- The preference for imported order is permitted exactly when every parent has that order
    and agrees with the merged membership, ranks and order version. -/
theorem inheritedOrder_some_iff (merged : MemberLayout Id) (parents : List (MemberLayout Id))
    (order : List Id) :
    inheritedOrder merged parents = some order ↔
      parents ≠ [] ∧ order.Perm merged.members ∧
        ∀ parent ∈ parents, parentAgrees merged order parent = true := by
  cases parents with
  | nil => simp [inheritedOrder]
  | cons first rest =>
    simp only [inheritedOrder]
    constructor
    · intro selected
      split at selected
      next agrees =>
        cases selected
        exact ⟨List.cons_ne_nil first rest, agrees.1, List.all_eq_true.mp agrees.2⟩
      next => contradiction
    · rintro ⟨_, membership, agrees⟩
      have firstAgrees := agrees first (by simp)
      simp only [parentAgrees, Bool.and_eq_true, decide_eq_true_eq] at firstAgrees
      have eqOrder := firstAgrees.1.1
      subst order
      rw [ite_eq_left ⟨membership, List.all_eq_true.mpr agrees⟩]

/-- No parent rank, membership, order or version disagreement can be hidden by inheritance. -/
theorem inheritedOrder_preserves_ranks {merged : MemberLayout Id} {parents : List (MemberLayout Id)}
    {order : List Id} (h : inheritedOrder merged parents = some order)
    {parent : MemberLayout Id} (mem : parent ∈ parents) :
    parent.members = order ∧ parent.version = merged.version ∧
      ∀ id ∈ order, ∃ rank, parent.rank id = some rank ∧ merged.rank id = some rank := by
  have agrees := ((inheritedOrder_some_iff merged parents order).mp h).2.2 parent mem
  simp only [parentAgrees, Bool.and_eq_true, decide_eq_true_eq, List.all_eq_true] at agrees
  refine ⟨agrees.1.1, agrees.1.2, ?_⟩
  intro id memOrder
  have rankMatch := agrees.2 id (agrees.1.1 ▸ memOrder)
  cases rankEq : parent.rank id with
  | none => simp [rankEq] at rankMatch
  | some rank => exact ⟨rank, rfl, by simpa [rankEq] using rankMatch⟩

/-- A repeated member cannot stand in for a missing live member at the same list length. -/
theorem inheritedOrder_rejects_duplicate {merged : MemberLayout Id}
    {parents : List (MemberLayout Id)} {parent : MemberLayout Id} (mem : parent ∈ parents)
    (canonicalUnique : merged.members.Nodup) (duplicates : ¬ parent.members.Nodup) :
    inheritedOrder merged parents = none := by
  cases result : inheritedOrder merged parents with
  | none => rfl
  | some order =>
    have membership := ((inheritedOrder_some_iff merged parents order).mp result).2.1
    have eqOrder := (inheritedOrder_preserves_ranks result mem).1
    exact (duplicates (by simpa only [eqOrder] using membership.nodup_iff.mpr canonicalUnique)).elim

/-- Swapping any number of parents preserves the inherited preference. The merge uses the
    same canonical fallback when the preference is absent, so the full choice is commutative. -/
theorem inheritedOrder_perm (merged : MemberLayout Id) {left right : List (MemberLayout Id)}
    (p : left.Perm right) : inheritedOrder merged left = inheritedOrder merged right := by
  apply Option.ext
  intro order
  rw [inheritedOrder_some_iff, inheritedOrder_some_iff]
  exact ⟨fun ⟨hn, size, agrees⟩ =>
    ⟨fun h => hn ((h ▸ p).eq_nil), size, fun parent mem => agrees parent (p.mem_iff.mpr mem)⟩,
    fun ⟨hn, size, agrees⟩ =>
    ⟨fun h => hn ((h ▸ p.symm).eq_nil), size, fun parent mem => agrees parent (p.mem_iff.mp mem)⟩⟩

end ImportedLayout

section LayoutRepair

private theorem eraseDups_of_nodup {Id : Type} [DecidableEq Id]
    (ids : List Id) (unique : ids.Nodup) : ids.eraseDups = ids := by
  induction ids with
  | nil => rfl
  | cons id rest ih =>
    obtain ⟨absent, uniqueRest⟩ := List.nodup_cons.mp unique
    have keepRest : rest.filter (fun other => !(other == id)) = rest := by
      apply List.filter_eq_self.mpr
      intro other mem
      have different : other ≠ id := fun eq => absent (eq ▸ mem)
      simp [different]
    rw [List.eraseDups_cons, keepRest, ih uniqueRest]

private def normalizeRepairOrder {Id : Type} [DecidableEq Id]
    (live requested : List Id) : List Id :=
  let seen := (requested.filter fun id => decide (id ∈ live)).eraseDups
  seen ++ live.filter fun id => decide (id ∉ seen)

private def repairRanks {Key : Type} (before : Key → Key → Prop) [DecidableRel before]
    (bump : Key → Key → Key) (previous : Option Key) : List Key → List Key
  | [] => []
  | key :: rest =>
    let next := match previous with
      | none => key
      | some prev => if before prev key then key else bump prev key
    next :: repairRanks before bump (some next) rest

/-- A strictly sorted projection never hits the rank bump case, including equal ranks
    disambiguated by symbol ID in the runtime's ordering relation. -/
private theorem repairRanks_sorted {Key : Type} (before : Key → Key → Prop) [DecidableRel before]
    (bump : Key → Key → Key) (keys : List Key) (sorted : keys.Pairwise before)
    (previous : Option Key) (precedes : ∀ prev ∈ previous, ∀ key ∈ keys, before prev key) :
    repairRanks before bump previous keys = keys := by
  induction keys generalizing previous with
  | nil => rfl
  | cons key rest ih =>
    obtain ⟨keyBefore, restSorted⟩ := List.pairwise_cons.mp sorted
    have repairedRest := ih restSorted (some key) (by
      intro prev mem other otherMem
      simp at mem
      subst prev
      exact keyBefore other otherMem)
    cases previous with
    | none => simp [repairRanks, repairedRest]
    | some prev =>
      have prevBefore := precedes prev (by simp) key (by simp)
      simp [repairRanks, prevBefore, repairedRest]

/-- If every maximal branch already projects the merged order, the diff3 fold, live-ID
    normalization and rank repair all produce their inputs. Branch and symbol counts are
    unrestricted. The result needs only diff3's equal-side law, regardless of the base order. -/
theorem unanimous_layout_repair_noop {Id Key : Type} [DecidableEq Id]
    (diff3 : List Id → List Id → List Id → Option (List Id))
    (equalSides : ∀ base side, diff3 base side side = some side)
    (base : List Id) (branches : List (List Id)) (keys : List Key) (id : Key → Id)
    (before : Key → Key → Prop) [DecidableRel before] (bump : Key → Key → Key)
    (unique : (keys.map id).Nodup) (sorted : keys.Pairwise before)
    (unanimous : ∀ order ∈ branches, order = keys.map id) :
    let current := keys.map id
    let requested := match branches with
      | [] => current
      | first :: rest => rest.foldl (fun a b => (diff3 base a b).getD current) first
    normalizeRepairOrder current requested = current ∧ repairRanks before bump none keys = keys := by
  dsimp
  refine ⟨?_, repairRanks_sorted before bump keys sorted none (by simp)⟩
  let current := keys.map id
  have foldEq (rest : List (List Id)) (agrees : ∀ order ∈ rest, order = current) :
      rest.foldl (fun a b => (diff3 base a b).getD current) current = current := by
    induction rest with
    | nil => rfl
    | cons first rest ih =>
      have firstEq := agrees first (by simp)
      rw [List.foldl_cons, firstEq, equalSides]
      exact ih (fun order mem => agrees order (List.mem_cons_of_mem first mem))
  have normalized : normalizeRepairOrder current current = current := by
    have keepAll : current.filter (fun id => decide (id ∈ current)) = current :=
      List.filter_eq_self.mpr fun _ mem => by simp [mem]
    rw [normalizeRepairOrder, keepAll, eraseDups_of_nodup current unique]
    simp
  cases branches with
  | nil => exact normalized
  | cons first rest =>
    have firstEq := unanimous first (by simp)
    change normalizeRepairOrder current
      (rest.foldl (fun a b => (diff3 base a b).getD current) first) = current
    rw [firstEq, foldEq rest (fun order mem => unanimous order (List.mem_cons_of_mem first mem))]
    exact normalized

end LayoutRepair

end SACE.Merge
