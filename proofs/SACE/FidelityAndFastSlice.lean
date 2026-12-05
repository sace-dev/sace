import SACE.RustScaleAndSafety

/-!
# SACE.FidelityAndFastSlice — Unbounded Proofs for the Worth Polish-Wave Fidelity & Fast-Slice Upgrades

Matches `models/fidelity_and_fast_slice.qnt` (Model 16: exhaustive TLC over a 4-container
snapshot with 6 toggleable edges of 4 kinds, every file of ≤ 4 items, a 3-caller Rust crate with an
out-of-line `#[cfg(test)] mod x;` and a `tests/` target, a 2-workspace deletion tree, a 3 × 2
manifest-content cache, 4 TypeScript import lines and a 5-kind staged transaction). The theorems
here hold for ALL container, item, name, file, path, workspace, manifest-content, hash, specifier,
line-content and snapshot types, ALL dependency graphs, ALL files, ALL reference paths and module
chains, ALL snapshots, ALL operation traces and ALL transactions.
Lean 4 core only (no Mathlib), no unproved goals, no custom axioms.

1. `slice_mem_iff` — the computed minimal slice (one visited-set worklist walk per `to_check` root
   over the UNION of `refs`, `dep_order`, sibling / `mod`-tree and contract-peer edges, reusing the
   Model 15 walk) contains exactly the containers reachable from `to_check`.
   `minimal_slice_sound` / `minimal_slice_validate_eq` / `minimal_slice_accept_iff` — for every
   snapshot, every broken set and every `to_check`, validating on the slice (out-of-slice containers
   are permissive stubs) reports EXACTLY the errors of validating on the full snapshot.
   `minimal_slice_necessary` — the slice is also minimal: dropping ANY slice container from the
   loaded set loses an error for some broken set.
   `counter_witness_drop_dep_order`, `counter_witness_one_hop_slice`.
2. `project_import_id` — for every item kind map and every file, `project (importFile f) = f`
   (per-kind tables keyed by ordinal, merged back by ordinal). `projection_preserves_semantics`,
   `projection_preserves_order`. `counter_witness_hoist_imports` — hoisting imports above a
   `sys.path.insert` breaks the dependent import; `counter_witness_drop_doc` — a detached doc comment
   does not round-trip.
3. `crate_name_resolution_exact` — the engine's resolver (tests/ `crate_name::p` rewritten to the
   library's `crate::p`) agrees with Rust path resolution on EVERY reference in EVERY context.
   `cfg_test_flag_exact` — the `cfg(test)` flag propagated along a chain of (inline OR out-of-line)
   `mod` declarations is set iff some declaration carries `#[cfg(test)]`.
   `test_edges_validation_sound` — with exact edges and test flags, an accepted commit leaves NO
   symbol broken (tests/ and `cfg(test)` mod callers included).
   `test_edges_end_to_end` — the same with impacted / test flags computed by the engine's own
   resolver and `cfg(test)` propagation.
   `counter_witness_ignore_tests_crate_name`, `counter_witness_cfg_test_not_propagated`.
   `deleted_file_routed_via_base` / `deleted_routing_fail_closed_sound` — a deleted file routes
   through the base snapshot's container path; acceptance (fail-closed) implies no deletion that
   breaks its workspace lands; `deleted_routing_fail_closed` — an unroutable touched file rejects.
   `counter_witness_route_deleted_via_after`.
   `cache_trace_coherent` — along EVERY trace of manifest edits and routes, a cache keyed by
   (manifest path, content hash) serves exactly the fresh membership decision (hash injective).
   `counter_witness_cache_key_path_only`.
4. `baseline_delta_sound` — for every touched set covering the changed import lines, an accepted
   commit has ONLY pre-existing (external, already-failing, byte-identical) `TS2307`s in scope;
   `baseline_delta_rejects_new` (every other in-scope diagnostic rejects) and
   `baseline_delta_unblocks_preexisting`. `counter_witness_baseline_code_only`,
   `counter_witness_baseline_ignore_touched`, `counter_witness_baseline_ignore_external`.
5. `empty_tx_rejected`, `nonempty_tx_lands`, `no_empty_commits_trace` — along EVERY sequence of
   transactions, HEAD and history are unchanged by every empty transaction and history grows by
   exactly the number of non-empty ones. `counter_witness_allow_empty_commit`,
   `counter_witness_guard_partial_kinds`.
-/

namespace SACE.FidelityAndFastSlice

open SACE.RustScaleAndSafety (Reach globWalk glob_resolve_terminates_bounded_exact)

/-! ## 1. Minimal-slice `validate_scoped` -/

section Slice

variable {C : Type}

/-- The four dependency edge kinds of a snapshot, as adjacency lists. -/
structure Graph (C : Type) where
  refs : C → List C
  depOrder : C → List C
  siblings : C → List C
  peers : C → List C

/-- The slice builder's adjacency: the union of all four kinds. -/
def Graph.next (g : Graph C) (c : C) : List C := g.refs c ++ g.depOrder c ++ g.siblings c ++ g.peers c

/-- BUG 1: the slice builder forgets `dep_order`. -/
def Graph.nextNoDep (g : Graph C) (c : C) : List C := g.refs c ++ g.siblings c ++ g.peers c

/-- The minimal slice: one visited-set worklist walk (Model 15's `globWalk`) per `to_check` root. -/
def slice [DecidableEq C] (univ : List C) (next : C → List C) (tc : List C) : List C :=
  tc.flatMap (fun c => (globWalk univ next c).1)

/-- `ReachIn next S a b`: a path `a → … → b` lying entirely inside the loaded set `S`. -/
inductive ReachIn (next : C → List C) (S : C → Prop) (a : C) : C → Prop where
  | refl : S a → ReachIn next S a a
  | step {b c : C} : ReachIn next S a b → c ∈ next b → S c → ReachIn next S a c

/-- Adapter semantics: an error is reported at `c` iff a broken container is reachable from `c`
    inside the loaded set (out-of-set containers are unknown, i.e. permissive stubs). -/
def errorAt (next : C → List C) (S : C → Prop) (bad : C → Prop) (c : C) : Prop :=
  ∃ d, bad d ∧ ReachIn next S c d

/-- The full snapshot: everything loaded. -/
def Full : C → Prop := fun _ => True

theorem reachIn_reach {next : C → List C} {S : C → Prop} {a b : C} (h : ReachIn next S a b) :
    Reach next a b := by
  induction h with
  | refl _ => exact .refl
  | step _ hc _ ih => exact .step ih hc

theorem reachIn_end {next : C → List C} {S : C → Prop} {a b : C} (h : ReachIn next S a b) : S b := by
  cases h with
  | refl h => exact h
  | step _ _ h => exact h

theorem reach_reachIn {next : C → List C} {S : C → Prop} {a b : C} (h : Reach next a b)
    (hS : ∀ x, Reach next a x → S x) : ReachIn next S a b := by
  induction h with
  | refl => exact .refl (hS _ .refl)
  | step hab hc ih => exact .step ih hc (hS _ (.step hab hc))

/-- **Theorem 1a (The Computed Slice Is the Transitive Closure):** for every snapshot graph over a
    container table listing every container, the slice holds exactly the containers reachable from
    some `to_check` root along the union of the four edge kinds. -/
theorem slice_mem_iff [DecidableEq C] (univ : List C) (next : C → List C) (tc : List C)
    (hUniv : ∀ m : C, m ∈ univ) (d : C) :
    d ∈ slice univ next tc ↔ ∃ c ∈ tc, Reach next c d := by
  unfold slice
  rw [List.mem_flatMap]
  constructor
  · rintro ⟨c, hc, hd⟩
    obtain ⟨_, _, _, _, hR⟩ := glob_resolve_terminates_bounded_exact univ next c hUniv
    exact ⟨c, hc, (hR d).mp hd⟩
  · rintro ⟨c, hc, hr⟩
    obtain ⟨_, _, _, _, hR⟩ := glob_resolve_terminates_bounded_exact univ next c hUniv
    exact ⟨c, hc, (hR d).mpr hr⟩

/-- **Theorem 1b (Minimal-Slice Validation Is Sound and Complete, Per Symbol):** for EVERY
    snapshot, EVERY broken set and EVERY `to_check`, each `to_check` container errors on the slice
    iff it errors on the full snapshot. -/
theorem minimal_slice_sound [DecidableEq C] (univ : List C) (next : C → List C) (tc : List C)
    (hUniv : ∀ m : C, m ∈ univ) (bad : C → Prop) (c : C) (hc : c ∈ tc) :
    errorAt next (· ∈ slice univ next tc) bad c ↔ errorAt next Full bad c := by
  constructor
  · rintro ⟨d, hb, hr⟩
    exact ⟨d, hb, reach_reachIn (reachIn_reach hr) (fun _ _ => trivial)⟩
  · rintro ⟨d, hb, hr⟩
    refine ⟨d, hb, reach_reachIn (reachIn_reach hr) (fun x hx => ?_)⟩
    exact (slice_mem_iff univ next tc hUniv x).mpr ⟨c, hc, hx⟩

/-- `validate(S, to_check)`: the `to_check` containers reported broken when `S` is loaded. -/
def validate (next : C → List C) (S : C → Prop) (bad : C → Prop) (tc : List C) (c : C) : Prop :=
  c ∈ tc ∧ errorAt next S bad c

/-- **Theorem 1c (`validate(minimal_slice(snap, to_check), to_check) == validate(snap, to_check)`).** -/
theorem minimal_slice_validate_eq [DecidableEq C] (univ : List C) (next : C → List C) (tc : List C)
    (hUniv : ∀ m : C, m ∈ univ) (bad : C → Prop) (c : C) :
    validate next (· ∈ slice univ next tc) bad tc c ↔ validate next Full bad tc c := by
  unfold validate
  constructor
  · rintro ⟨hc, h⟩; exact ⟨hc, (minimal_slice_sound univ next tc hUniv bad c hc).mp h⟩
  · rintro ⟨hc, h⟩; exact ⟨hc, (minimal_slice_sound univ next tc hUniv bad c hc).mpr h⟩

/-- **Theorem 1d (Same Commit Decision):** the slice-validated commit is accepted iff the
    full-snapshot-validated commit is — so no edit that would fail on the full repo ever lands. -/
theorem minimal_slice_accept_iff [DecidableEq C] (univ : List C) (next : C → List C) (tc : List C)
    (hUniv : ∀ m : C, m ∈ univ) (bad : C → Prop) :
    (∀ c ∈ tc, ¬ errorAt next (· ∈ slice univ next tc) bad c) ↔ (∀ c ∈ tc, ¬ errorAt next Full bad c) := by
  constructor
  · intro h c hc he; exact h c hc ((minimal_slice_sound univ next tc hUniv bad c hc).mpr he)
  · intro h c hc he; exact h c hc ((minimal_slice_sound univ next tc hUniv bad c hc).mp he)

/-- **Theorem 1e (The Slice Is Minimal):** for EVERY loaded set `S` that misses some slice container
    `d`, there is a broken set (`{d}`) on which validating with `S` loses an error that full
    validation reports. So no strictly smaller load is sound. -/
theorem minimal_slice_necessary [DecidableEq C] (univ : List C) (next : C → List C) (tc : List C)
    (hUniv : ∀ m : C, m ∈ univ) (S : C → Prop) (d : C) (hd : d ∈ slice univ next tc) (hS : ¬ S d) :
    ∃ c ∈ tc, errorAt next Full (· = d) c ∧ ¬ errorAt next S (· = d) c := by
  obtain ⟨c, hc, hr⟩ := (slice_mem_iff univ next tc hUniv d).mp hd
  refine ⟨c, hc, ⟨d, rfl, reach_reachIn hr (fun _ _ => trivial)⟩, ?_⟩
  rintro ⟨d', hd', hr'⟩
  subst hd'
  exact hS (reachIn_end hr')

/-! ### Counter-witnesses -/

inductive Ctr where
  | a
  | b
  | c
  | d
  deriving DecidableEq

/-- `a → b` (refs), `b → c` (refs, a re-export hop), `a → d` (dep_order). -/
def demo : Graph Ctr where
  refs := fun | .a => [.b] | .b => [.c] | _ => []
  depOrder := fun | .a => [.d] | _ => []
  siblings := fun _ => []
  peers := fun _ => []

def ctrs : List Ctr := [.a, .b, .c, .d]

theorem ctrs_all : ∀ m : Ctr, m ∈ ctrs := by intro m; cases m <;> decide

theorem not_error_of_not_loaded {next : Ctr → List Ctr} {S : Ctr → Prop} {t u : Ctr} (h : ¬ S t) :
    ¬ errorAt next S (· = t) u := by
  rintro ⟨d', hd', hr⟩
  subst hd'
  exact h (reachIn_end hr)

/-- **Theorem 1f (Counter-witness: Dropping `dep_order` Lands an Unsound Edit):** with `a → d` a
    `dep_order` edge and `d` broken, full validation of `to_check = [a]` reports `a`, but the
    `dep_order`-less slice never loads `d`, so slice validation accepts. -/
theorem counter_witness_drop_dep_order :
    errorAt demo.next Full (· = Ctr.d) .a ∧
    Ctr.d ∉ slice ctrs demo.nextNoDep [.a] ∧
    ¬ errorAt demo.nextNoDep (· ∈ slice ctrs demo.nextNoDep [Ctr.a]) (· = Ctr.d) .a ∧
    ¬ errorAt demo.next (· ∈ slice ctrs demo.nextNoDep [Ctr.a]) (· = Ctr.d) .a := by
  have hd : Ctr.d ∉ slice ctrs demo.nextNoDep [.a] := by decide
  refine ⟨⟨.d, rfl, .step (.refl trivial) (by decide) trivial⟩, hd,
    not_error_of_not_loaded hd, not_error_of_not_loaded hd⟩

/-- BUG (extra): the one-hop slice, `to_check` plus direct neighbours only. -/
def oneHop (next : C → List C) (tc : List C) : List C := tc ++ tc.flatMap next

/-- **Theorem 1g (Counter-witness: a One-Hop Slice Drops a Transitive Dependency):** `a → b → c`
    with `c` broken: full validation reports `a`; the one-hop slice `{a, b, d}` misses `c`. -/
theorem counter_witness_one_hop_slice :
    errorAt demo.next Full (· = Ctr.c) .a ∧
    Ctr.c ∉ oneHop demo.next [.a] ∧
    ¬ errorAt demo.next (· ∈ oneHop demo.next [Ctr.a]) (· = Ctr.c) .a := by
  have hc : Ctr.c ∉ oneHop demo.next [.a] := by decide
  refine ⟨⟨.c, rfl, ReachIn.step (b := Ctr.b) (ReachIn.step (b := Ctr.a) (.refl trivial) (by decide) trivial)
    (by decide) trivial⟩, hc,
    not_error_of_not_loaded hc⟩

end Slice

/-! ## 2. Order-preserving lossless projection -/

section Projection

variable {α : Type}

/-- Item kinds of a source file. -/
inductive Kind where
  | stmt     -- setup statement, e.g. `sys.path.insert(0, ...)`
  | imp      -- import
  | modDecl  -- `mod x;`
  | sym      -- symbol (with its attached doc comment)
  deriving DecidableEq

/-- The imported form: per-kind tables, every entry keyed by its source ordinal. -/
structure Imported (α : Type) where
  stmts : List (Nat × α)
  imports : List (Nat × α)
  mods : List (Nat × α)
  syms : List (Nat × α)
  count : Nat

/-- Pair every item with its ordinal, starting at `n`. -/
def enum : Nat → List α → List (Nat × α)
  | _, [] => []
  | n, x :: xs => (n, x) :: enum (n + 1) xs

/-- `import(file)`. -/
def importFile (kind : α → Kind) (f : List α) : Imported α :=
  let e := enum 0 f
  { stmts := e.filter (fun p => decide (kind p.2 = .stmt))
    imports := e.filter (fun p => decide (kind p.2 = .imp))
    mods := e.filter (fun p => decide (kind p.2 = .modDecl))
    syms := e.filter (fun p => decide (kind p.2 = .sym))
    count := f.length }

def Imported.all (r : Imported α) : List (Nat × α) := r.stmts ++ r.imports ++ r.mods ++ r.syms

/-- First entry with ordinal `i`. -/
def lookupOrd (i : Nat) : List (Nat × α) → Option α
  | [] => none
  | (k, v) :: rest => if i = k then some v else lookupOrd i rest

/-- Emit the entries with ordinals `i, i+1, …, i+k-1`, in that order. -/
def emit (L : List (Nat × α)) : Nat → Nat → List α
  | _, 0 => []
  | i, k + 1 =>
      match lookupOrd i L with
      | some x => x :: emit L (i + 1) k
      | none => emit L (i + 1) k

/-- `project(imported)`: merge the tables back by ordinal. -/
def project (r : Imported α) : List α := emit r.all 0 r.count

theorem lookupOrd_some {i : Nat} {v : α} : ∀ {L : List (Nat × α)}, lookupOrd i L = some v → (i, v) ∈ L
  | [], h => by simp [lookupOrd] at h
  | (k, w) :: rest, h => by
      unfold lookupOrd at h
      by_cases hik : i = k
      · rw [ite_eq_left_of_eq_true _ _ (eq_true hik)] at h; cases h; subst hik; exact List.mem_cons_self ..
      · rw [ite_eq_right_of_eq_false _ _ (eq_false hik)] at h; exact List.mem_cons_of_mem _ (lookupOrd_some h)

theorem lookupOrd_none_of {i : Nat} : ∀ {L : List (Nat × α)}, (∀ v, (i, v) ∉ L) → lookupOrd i L = none
  | [], _ => rfl
  | (k, w) :: rest, h => by
      unfold lookupOrd
      by_cases hik : i = k
      · subst hik; exact absurd (List.mem_cons_self ..) (h w)
      · rw [ite_eq_right_of_eq_false _ _ (eq_false hik)]
        exact lookupOrd_none_of (fun v hv => h v (List.mem_cons_of_mem _ hv))

theorem mem_enum : ∀ (f : List α) (n k : Nat) (v : α), (k, v) ∈ enum n f ↔ ∃ j, k = n + j ∧ f[j]? = some v
  | [], n, k, v => by simp [enum]
  | x :: xs, n, k, v => by
      simp only [enum, List.mem_cons, Prod.mk.injEq]
      rw [mem_enum xs (n + 1) k v]
      constructor
      · rintro (⟨hk, hv⟩ | ⟨j, hk, hj⟩)
        · exact ⟨0, by omega, by simp [hv]⟩
        · exact ⟨j + 1, by omega, by simpa using hj⟩
      · rintro ⟨j, hk, hj⟩
        cases j with
        | zero => left; simp at hj; exact ⟨by omega, hj.symm⟩
        | succ j => right; exact ⟨j, by omega, by simpa using hj⟩

theorem mem_all_import (kind : α → Kind) (f : List α) (p : Nat × α) :
    p ∈ (importFile kind f).all ↔ p ∈ enum 0 f := by
  simp only [Imported.all, importFile, List.mem_append, List.mem_filter, decide_eq_true_eq]
  constructor
  · rintro (((⟨h, _⟩ | ⟨h, _⟩) | ⟨h, _⟩) | ⟨h, _⟩) <;> exact h
  · intro h
    cases hk : kind p.2
    · exact Or.inl (Or.inl (Or.inl ⟨h, rfl⟩))
    · exact Or.inl (Or.inl (Or.inr ⟨h, rfl⟩))
    · exact Or.inl (Or.inr ⟨h, rfl⟩)
    · exact Or.inr ⟨h, rfl⟩

theorem lookup_import (kind : α → Kind) (f : List α) (i : Nat) :
    lookupOrd i (importFile kind f).all = f[i]? := by
  cases hfi : f[i]? with
  | none =>
      apply lookupOrd_none_of
      intro v hv
      obtain ⟨j, hj, hjv⟩ := (mem_enum f 0 i v).mp ((mem_all_import kind f (i, v)).mp hv)
      have : j = i := by omega
      subst this; rw [hfi] at hjv; cases hjv
  | some x =>
      have hmem : (i, x) ∈ (importFile kind f).all :=
        (mem_all_import kind f (i, x)).mpr ((mem_enum f 0 i x).mpr ⟨i, by omega, hfi⟩)
      cases hl : lookupOrd i (importFile kind f).all with
      | none =>
          exfalso
          -- a `none` lookup means no entry has ordinal `i`, contradicting `hmem`
          have key : ∀ (L : List (Nat × α)), lookupOrd i L = none → ∀ v, (i, v) ∉ L := by
            intro L
            induction L with
            | nil => intro _ v hv; cases hv
            | cons hd tl ih =>
                obtain ⟨k, w⟩ := hd
                intro h v hv
                unfold lookupOrd at h
                by_cases hik : i = k
                · rw [ite_eq_left_of_eq_true _ _ (eq_true hik)] at h; cases h
                · rw [ite_eq_right_of_eq_false _ _ (eq_false hik)] at h
                  rcases List.mem_cons.mp hv with he | he
                  · simp only [Prod.mk.injEq] at he; exact hik he.1
                  · exact ih h v he
          exact key _ hl x hmem
      | some y =>
          have hy := lookupOrd_some hl
          obtain ⟨j, hj, hjv⟩ := (mem_enum f 0 i y).mp ((mem_all_import kind f (i, y)).mp hy)
          have : j = i := by omega
          subst this; rw [hfi] at hjv; exact hjv.symm ▸ rfl

theorem emit_eq (L : List (Nat × α)) : ∀ (f : List α) (n : Nat),
    (∀ i, lookupOrd (n + i) L = f[i]?) → emit L n f.length = f
  | [], _, _ => rfl
  | x :: xs, n, h => by
      have h0 : lookupOrd n L = some x := by simpa using h 0
      simp only [List.length_cons, emit, h0]
      congr 1
      apply emit_eq L xs (n + 1)
      intro i
      have := h (i + 1)
      rw [show n + (i + 1) = n + 1 + i by omega] at this
      simpa using this

/-- **Theorem 2a (Lossless, Order-Preserving Projection):** for EVERY kind map and EVERY file —
    any interleaving of setup statements, imports, `mod` declarations and doc-attached symbols —
    projecting the imported per-kind tables reproduces the file exactly. -/
theorem project_import_id (kind : α → Kind) (f : List α) : project (importFile kind f) = f := by
  unfold project
  show emit (importFile kind f).all 0 f.length = f
  exact emit_eq _ f 0 (fun i => by rw [Nat.zero_add]; exact lookup_import kind f i)

/-- **Theorem 2b (Every Order-Sensitive Semantics Is Preserved):** for any semantics of a file
    (e.g. `sys.path`-dependent import resolution, `mod` declaration order, doc attachment), the
    projected file means exactly what the source file means. -/
theorem projection_preserves_semantics {β : Type} (kind : α → Kind) (run : List α → β) (f : List α) :
    run (project (importFile kind f)) = run f := by
  rw [project_import_id]

/-- **Theorem 2c (Relative Order Preserved):** every item keeps its position, so any setup
    statement that precedes an import in the source precedes it in the projection. -/
theorem projection_preserves_order (kind : α → Kind) (f : List α) (i : Nat) :
    (project (importFile kind f))[i]? = f[i]? := by
  rw [project_import_id]

/-! ### Counter-witnesses -/

/-- A concrete item language: `sys.path.insert(p)`, `import m` (resolves iff some setup inserted
    path `m`, or `m = 0`, the default path), `mod n;`, and a symbol with an optional doc comment. -/
inductive Item where
  | setup (p : Nat)
  | importMod (m : Nat)
  | modDecl (n : Nat)
  | sym (name : Nat) (doc : Bool)
  deriving DecidableEq

def itemKind : Item → Kind
  | .setup _ => .stmt
  | .importMod _ => .imp
  | .modDecl _ => .modDecl
  | .sym _ _ => .sym

/-- Python-style execution: every import must find its module on the current `sys.path`. -/
def resolvesFrom : List Nat → List Item → Bool
  | _, [] => true
  | path, .setup p :: rest => resolvesFrom (p :: path) rest
  | path, .importMod m :: rest => decide (m ∈ path) && resolvesFrom path rest
  | path, _ :: rest => resolvesFrom path rest

def resolves (f : List Item) : Bool := resolvesFrom [0] f

/-- BUG 2: every import hoisted into a header above the rest. -/
def hoistProject (r : Imported α) : List α :=
  r.imports.map Prod.snd ++ emit (r.stmts ++ r.mods ++ r.syms) 0 r.count

def sysPathFile : List Item := [.setup 1, .importMod 1, .sym 7 true]

/-- **Theorem 2d (Counter-witness: Hoisting Imports Breaks a `sys.path`-Dependent Import):** the
    file `sys.path.insert(1); import m1; f` resolves, and so does its projection; the hoisting
    projection emits `import m1` before the setup and fails. -/
theorem counter_witness_hoist_imports :
    resolves sysPathFile = true ∧
    resolves (project (importFile itemKind sysPathFile)) = true ∧
    hoistProject (importFile itemKind sysPathFile) = [.importMod 1, .setup 1, .sym 7 true] ∧
    resolves (hoistProject (importFile itemKind sysPathFile)) = false := by
  refine ⟨by decide, by rw [project_import_id]; decide, by decide, by decide⟩

/-- BUG (extra): import detaches doc comments. -/
def dropDoc : Item → Item
  | .sym n _ => .sym n false
  | i => i

/-- **Theorem 2e (Counter-witness: a Detached Doc Comment Does Not Round-Trip).** -/
theorem counter_witness_drop_doc :
    project (importFile itemKind (sysPathFile.map dropDoc)) ≠ sysPathFile := by decide

end Projection

/-! ## 3. Rust test edges, deleted-file routing & manifest cache -/

section TestEdges

variable {N : Type}

/-- A reference path as written: `crate::p`, `super::p`, `k::p` (an extern crate name) or `p`. -/
inductive Ref (N : Type) where
  | abs (p : List N)
  | sup (p : List N)
  | ext (k : N) (p : List N)
  | rel (p : List N)

/-- Where the referencing code lives: a library module (its path from the crate root), or an
    integration-test target under `tests/`. -/
inductive Ctx (N : Type) where
  | lib (m : List N)
  | integ

/-- Rust path resolution into the library crate (`none`: not an item of the library). In a
    `tests/*.rs` target the library is the extern crate `crateName`. -/
def rustResolve [DecidableEq N] (crateName : N) : Ctx N → Ref N → Option (List N)
  | .lib _, .abs p => some p
  | .lib m, .sup p => some (m.dropLast ++ p)
  | .lib m, .rel p => some (m ++ p)
  | .lib _, .ext _ _ => none
  | .integ, .ext k p => if k = crateName then some p else none
  | .integ, _ => none

/-- The engine's library resolver (it only knows library contexts). -/
def libResolve : List N → Ref N → Option (List N)
  | _, .abs p => some p
  | m, .sup p => some (m.dropLast ++ p)
  | m, .rel p => some (m ++ p)
  | _, .ext _ _ => none

/-- The engine: a `tests/` reference `crateName::p` is rewritten to the library's `crate::p`.
    BUG 3a (`ignoreCrateName = true`): the crate-name prefix is treated as a foreign crate. -/
def engineResolve [DecidableEq N] (ignoreCrateName : Bool) (crateName : N) : Ctx N → Ref N → Option (List N)
  | .lib m, r => libResolve m r
  | .integ, .ext k p => if !ignoreCrateName && decide (k = crateName) then libResolve [] (.abs p) else none
  | .integ, _ => none

/-- **Theorem 3a (Crate-Name Resolution Is Exact):** for EVERY reference in EVERY context —
    library modules (incl. out-of-line `mod x;` files, whose module path is their declaration
    chain) and `tests/` targets — the engine resolves to exactly Rust's target. -/
theorem crate_name_resolution_exact [DecidableEq N] (crateName : N) (ctx : Ctx N) (r : Ref N) :
    engineResolve false crateName ctx r = rustResolve crateName ctx r := by
  cases ctx with
  | lib m => cases r <;> rfl
  | integ =>
      cases r with
      | ext k p =>
          by_cases hk : k = crateName
          · simp [engineResolve, rustResolve, hk, libResolve]
          · simp [engineResolve, rustResolve, hk]
      | _ => rfl

/-- One `mod` declaration on a module's declaration chain. -/
structure ModDecl (N : Type) where
  name : N
  cfgTest : Bool
  outOfLine : Bool    -- `mod x;` (src/x.rs) rather than `mod x { ... }`

/-- The engine's `cfg(test)` flag for a module reached through `chain`.
    BUG (extra, `inlineOnly = true`): only inline declarations propagate `#[cfg(test)]`. -/
def engineCfgTest (inlineOnly : Bool) (chain : List (ModDecl N)) : Bool :=
  chain.any (fun d => d.cfgTest && (!inlineOnly || !d.outOfLine))

/-- **Theorem 3b (`cfg(test)` Propagates Through Out-of-Line `mod x;`):** a module is test-only iff
    some declaration on its chain — inline or out-of-line — carries `#[cfg(test)]`. -/
theorem cfg_test_flag_exact (chain : List (ModDecl N)) :
    engineCfgTest false chain = true ↔ ∃ d ∈ chain, d.cfgTest = true := by
  unfold engineCfgTest
  rw [List.any_eq_true]
  simp

variable {Sym : Type}

/-- `validate_scoped` on a commit: `to_check = written ∪ impacted`; test targets are compiled iff
    `to_check` holds a symbol the engine marks test; a truly test-only symbol is only compiled with
    test targets on; accept iff no compiled symbol is broken. -/
def acceptT (engineTest isTest broken : Sym → Prop) (written impacted : Sym → Prop) : Prop :=
  let toCheck := fun s => written s ∨ impacted s
  let testsOn := ∃ s, toCheck s ∧ engineTest s
  ∀ s, toCheck s → (isTest s → testsOn) → ¬ broken s

/-- **Theorem 3c (Test Edges + `cfg(test)` ⇒ Nothing Broken Lands):** if the impacted set holds
    every true caller (Theorem 3a), the engine's test marking is exact (Theorem 3b), and an edit
    only breaks written symbols or true callers, then an accepted commit leaves NO symbol broken —
    `#[cfg(test)] mod x;` callers and `tests/` crate-name callers included. -/
theorem test_edges_validation_sound (engineTest isTest broken written impacted trueCaller : Sym → Prop)
    (hImp : ∀ s, trueCaller s → impacted s) (hTest : ∀ s, isTest s → engineTest s)
    (hBreak : ∀ s, broken s → written s ∨ trueCaller s) :
    acceptT engineTest isTest broken written impacted → ∀ s, ¬ broken s := by
  intro h s hb
  have hc : written s ∨ impacted s := (hBreak s hb).elim Or.inl (fun t => Or.inr (hImp s t))
  exact h s hc (fun ht => ⟨s, hc, hTest s ht⟩) hb

/-- **Theorem 3c' (End-to-End: Engine Resolver + Engine `cfg(test)` Flag ⇒ Nothing Broken Lands):**
    take impacted(sym) = the symbols whose reference the ENGINE resolves (Theorem 3a's resolver)
    to `sym`'s path `tp`, and engine test marking = `tests/` targets plus Theorem 3b's propagated
    `cfg(test)` flag over each module's declaration chain. If an edit of `sym` only breaks written
    symbols or symbols whose reference Rust resolves to `tp`, an accepted commit leaves NO symbol
    broken — `tests/` `crate_name::sym` callers and out-of-line `#[cfg(test)] mod x;` callers
    included. -/
theorem test_edges_end_to_end [DecidableEq N] (crateName : N) (tp : List N)
    (ctx : Sym → Ctx N) (ref : Sym → Ref N) (chain : Sym → List (ModDecl N))
    (isTest broken written : Sym → Prop)
    (hIsTest : ∀ s, isTest s → (∃ d ∈ chain s, d.cfgTest = true) ∨ ctx s = .integ)
    (hBreak : ∀ s, broken s → written s ∨ rustResolve crateName (ctx s) (ref s) = some tp) :
    acceptT (fun s => engineCfgTest false (chain s) = true ∨ ctx s = .integ) isTest broken written
        (fun s => engineResolve false crateName (ctx s) (ref s) = some tp) →
      ∀ s, ¬ broken s := by
  apply test_edges_validation_sound _ _ _ _ _ (fun s => rustResolve crateName (ctx s) (ref s) = some tp)
  · intro s h; rw [crate_name_resolution_exact]; exact h
  · intro s h
    rcases hIsTest s h with h | h
    · exact Or.inl ((cfg_test_flag_exact (chain s)).mpr h)
    · exact Or.inr h
  · exact hBreak

/-! ### Counter-witnesses -/

inductive Nm where
  | mycrate
  | sym
  | x
  deriving DecidableEq

/-- **Theorem 3d (Counter-witness: Ignoring the `tests/` Crate Name Lands a Broken Test):**
    `tests/it.rs` calls `mycrate::sym`. Rust resolves it to `sym`; the buggy engine does not, so a
    rename that forgets `it.rs` is accepted (`it.rs` is never in `to_check`) while `it.rs` breaks.
    (Symbols: `0` = `sym`, written; `2` = `it_t`, test-only and broken; impacted = ∅.) -/
theorem counter_witness_ignore_tests_crate_name :
    rustResolve Nm.mycrate .integ (.ext .mycrate [.sym]) = some [.sym] ∧
    engineResolve true Nm.mycrate .integ (.ext .mycrate [.sym]) = none ∧
    acceptT (Sym := Nat) (fun s => s = 2) (fun s => s = 2) (fun s => s = 2) (fun s => s = 0) (fun _ => False) ∧
    ¬ (∀ s : Nat, ¬ (s = 2)) := by
  refine ⟨by simp [rustResolve], by simp [engineResolve], ?_, fun h => h 2 rfl⟩
  intro s hs _ hb
  rcases hs with h | h
  · subst h; cases hb
  · exact h

/-- **Theorem 3e (Counter-witness: an Unmarked Out-of-Line `#[cfg(test)] mod x;` Lands a
    Test-Only Error):** with only inline declarations propagating `cfg(test)`, src/x.rs is not
    marked test, so editing it alone never turns test targets on and its type error lands. -/
theorem counter_witness_cfg_test_not_propagated :
    engineCfgTest true [{ name := Nm.x, cfgTest := true, outOfLine := true }] = false ∧
    engineCfgTest false [{ name := Nm.x, cfgTest := true, outOfLine := true }] = true ∧
    acceptT (Sym := Nat) (fun _ => False) (fun s => s = 1) (fun s => s = 1) (fun s => s = 1) (fun _ => False) := by
  refine ⟨by decide, by decide, ?_⟩
  intro s _ hTestsOn hb
  obtain ⟨_, _, hf⟩ := hTestsOn hb
  exact hf

end TestEdges

/-! ### Deleted-file routing through the base snapshot -/

section Delete

variable {F P W : Type}

/-- Real router: the AFTER snapshot's container path, else the BASE snapshot's (a deleted file is
    gone from `after`). `none` = unroutable (fail-closed). -/
def routeReal (base after : F → Option P) (ws : P → W) (f : F) : Option W :=
  match after f with
  | some p => some (ws p)
  | none => (base f).map ws

/-- BUG: after snapshot only — every deleted file is unroutable. -/
def routeAfterOnly (after : F → Option P) (ws : P → W) (f : F) : Option W := (after f).map ws

/-- Fail-closed acceptance: every touched file routes, and every routed workspace passes. -/
def acceptDel (route : F → Option W) (passes : W → Prop) (touched : List F) : Prop :=
  (∀ f ∈ touched, route f ≠ none) ∧ (∀ f ∈ touched, ∀ w, route f = some w → passes w)

/-- BUG: unroutable files silently dropped (only routed workspaces are checked). -/
def acceptDrop (route : F → Option W) (passes : W → Prop) (touched : List F) : Prop :=
  ∀ f ∈ touched, ∀ w, route f = some w → passes w

/-- **Theorem 3f (Deleted Files Route Through the Base Snapshot):** a file present in the base
    snapshot at container path `p` and deleted in the transaction routes to `ws p`. -/
theorem deleted_file_routed_via_base (base after : F → Option P) (ws : P → W) (f : F) (p : P)
    (hb : base f = some p) (ha : after f = none) : routeReal base after ws f = some (ws p) := by
  simp [routeReal, ha, hb]

/-- **Theorem 3g (Fail-Closed Deletion Routing Is Sound):** if deleting a file breaks its own
    (base-snapshot) workspace's build, an accepted commit never contains that deletion — for every
    snapshot pair, every workspace layout and every touched set. -/
theorem deleted_routing_fail_closed_sound (base after : F → Option P) (ws : P → W) (passes : W → Prop)
    (touched : List F) (breaks : F → Prop)
    (hBreak : ∀ f ∈ touched, breaks f → ∀ p, base f = some p → after f = none → ¬ passes (ws p))
    (hExists : ∀ f ∈ touched, breaks f → after f = none ∧ ∃ p, base f = some p) :
    acceptDel (routeReal base after ws) passes touched → ∀ f ∈ touched, ¬ breaks f := by
  rintro ⟨_, hpass⟩ f hf hbr
  obtain ⟨ha, p, hb⟩ := hExists f hf hbr
  exact hBreak f hf hbr p hb ha (hpass f hf (ws p) (deleted_file_routed_via_base base after ws f p hb ha))

/-- **Theorem 3g' (Fail-Closed):** a touched file that routes nowhere (absent from BOTH the base
    and the after snapshot) makes the commit rejected — it is never silently dropped. -/
theorem deleted_routing_fail_closed (base after : F → Option P) (ws : P → W) (passes : W → Prop)
    (touched : List F) (f : F) (hf : f ∈ touched) (hnone : routeReal base after ws f = none) :
    ¬ acceptDel (routeReal base after ws) passes touched :=
  fun h => h.1 f hf hnone

/-- **Theorem 3h (Counter-witness: After-Only Routing Drops a Deleted File):** deleting `core.rs`
    (base path `src`, root workspace) whose removal breaks `util.rs`: the after-only router finds
    no path, the drop-on-unroutable validator checks nothing and accepts. -/
theorem counter_witness_route_deleted_via_after :
    routeAfterOnly (P := Nat) (W := Nat) (fun (_ : Nat) => none) id 0 = none ∧
    routeReal (fun (_ : Nat) => some 0) (fun _ => none) id 0 = some 0 ∧
    acceptDrop (routeAfterOnly (P := Nat) (fun (_ : Nat) => none) id) (fun w => w ≠ 0) [0] ∧
    ¬ acceptDel (routeReal (fun (_ : Nat) => some 0) (fun _ => none) id) (fun w => w ≠ 0) [0] := by
  refine ⟨rfl, rfl, ?_, ?_⟩
  · intro f _ w hw; simp [routeAfterOnly] at hw
  · rintro ⟨_, h⟩; exact h 0 (List.mem_singleton_self _) 0 rfl rfl

end Delete

/-! ### Workspace-membership cache keyed by `Cargo.toml` content hash -/

section Cache

variable {P Cn H V : Type} [DecidableEq P] [DecidableEq H]

/-- First cached value under key `k`. -/
def findKey {K : Type} [DecidableEq K] (k : K) : List (K × V) → Option V
  | [] => none
  | (k', v) :: rest => if k = k' then some v else findKey k rest

theorem findKey_mem {K : Type} [DecidableEq K] {k : K} {v : V} :
    ∀ {L : List (K × V)}, findKey k L = some v → (k, v) ∈ L
  | [], h => by simp [findKey] at h
  | (k', w) :: rest, h => by
      unfold findKey at h
      by_cases hk : k = k'
      · rw [ite_eq_left_of_eq_true _ _ (eq_true hk)] at h; cases h; subst hk; exact List.mem_cons_self ..
      · rw [ite_eq_right_of_eq_false _ _ (eq_false hk)] at h; exact List.mem_cons_of_mem _ (findKey_mem h)

/-- Membership lookup for manifest `p` with current contents: serve the cached decision on a hit,
    else parse and insert. The key is (manifest path, hash of its content). -/
def cachedGet (hash : Cn → H) (parse : P → Cn → V) (contents : P → Cn) (cache : List ((P × H) × V))
    (p : P) : V × List ((P × H) × V) :=
  match findKey (p, hash (contents p)) cache with
  | some v => (v, cache)
  | none => (parse p (contents p), ((p, hash (contents p)), parse p (contents p)) :: cache)

/-- Every cached decision is the parse of a content with that hash. -/
def CacheWF (hash : Cn → H) (parse : P → Cn → V) (cache : List ((P × H) × V)) : Prop :=
  ∀ p h v, ((p, h), v) ∈ cache → ∀ c, hash c = h → v = parse p c

theorem cachedGet_fresh (hash : Cn → H) (parse : P → Cn → V) (hinj : ∀ a b, hash a = hash b → a = b)
    (contents : P → Cn) (cache : List ((P × H) × V)) (p : P) (hwf : CacheWF hash parse cache) :
    (cachedGet hash parse contents cache p).1 = parse p (contents p) ∧
    CacheWF hash parse (cachedGet hash parse contents cache p).2 := by
  unfold cachedGet
  cases hf : findKey (p, hash (contents p)) cache with
  | some v => exact ⟨hwf p _ v (findKey_mem hf) (contents p) rfl, hwf⟩
  | none =>
      refine ⟨rfl, ?_⟩
      intro q h v hm c hc
      rcases List.mem_cons.mp hm with he | he
      · simp only [Prod.mk.injEq] at he
        obtain ⟨⟨hq, hh⟩, hv⟩ := he
        subst hq; subst hv
        rw [hinj _ _ (hc.trans hh)]
      · exact hwf q h v he c hc

/-- A trace step: edit manifest `p` to content `c`, or route through manifest `p`. -/
inductive CacheOp (P Cn : Type) where
  | edit (p : P) (c : Cn)
  | route (p : P)

/-- Run a trace; every route yields (served, fresh). -/
def runCache (hash : Cn → H) (parse : P → Cn → V) :
    (P → Cn) → List ((P × H) × V) → List (CacheOp P Cn) → List (V × V)
  | _, _, [] => []
  | contents, cache, .edit p c :: ops =>
      runCache hash parse (fun q => if q = p then c else contents q) cache ops
  | contents, cache, .route p :: ops =>
      let r := cachedGet hash parse contents cache p
      (r.1, parse p (contents p)) :: runCache hash parse contents r.2 ops

/-- **Theorem 3i (Content-Hash-Keyed Membership Cache Is Coherent):** for an injective content
    hash, along EVERY trace of manifest edits (`[workspace] members / exclude`, own `[workspace]`
    tables) and routes, starting from any well-formed (e.g. empty) cache, every route is served
    exactly the decision a fresh parse of the CURRENT manifests gives. -/
theorem cache_trace_coherent (hash : Cn → H) (parse : P → Cn → V) (hinj : ∀ a b, hash a = hash b → a = b) :
    ∀ (ops : List (CacheOp P Cn)) (contents : P → Cn) (cache : List ((P × H) × V)),
      CacheWF hash parse cache → ∀ r ∈ runCache hash parse contents cache ops, r.1 = r.2 := by
  intro ops
  induction ops with
  | nil => intro _ _ _ r hr; simp [runCache] at hr
  | cons op ops ih =>
      intro contents cache hwf r hr
      cases op with
      | edit p c => exact ih _ cache hwf r hr
      | route p =>
          obtain ⟨h1, h2⟩ := cachedGet_fresh hash parse hinj contents cache p hwf
          simp only [runCache, List.mem_cons] at hr
          rcases hr with he | he
          · subst he; exact h1
          · exact ih contents _ h2 r he

omit [DecidableEq P] [DecidableEq H] in
theorem cacheWF_nil (hash : Cn → H) (parse : P → Cn → V) : CacheWF hash parse [] := by
  intro _ _ _ h; cases h

/-- BUG 3b: the cache keyed by manifest path only. -/
def pathGet (parse : P → Cn → V) (contents : P → Cn) (cache : List (P × V)) (p : P) : V × List (P × V) :=
  match findKey p cache with
  | some v => (v, cache)
  | none => (parse p (contents p), (p, parse p (contents p)) :: cache)

/-- **Theorem 3j (Counter-witness: a Path-Keyed Cache Serves Stale Membership):** route agent.rs
    while the root lists `tools/agent` (owner: root), then edit the root to `exclude` it: the
    path-keyed cache still answers "root", the fresh decision is "own manifest"; the hash-keyed
    cache answers correctly. (Contents: `true` = listed; decision `true` = root workspace.) -/
theorem counter_witness_cache_key_path_only :
    let parse : Unit → Bool → Bool := fun _ listed => listed
    let c1 := (pathGet parse (fun _ => true) [] ()).2
    (pathGet parse (fun _ => false) c1 ()).1 = true ∧ parse () false = false ∧
    runCache (H := Bool) id parse (fun _ => true) [] [.route (), .edit () false, .route ()] =
      [(true, true), (false, false)] := by
  decide

end Cache

/-! ## 4. Sound baseline-delta filtering for pre-existing unbuilt external modules -/

section Baseline

variable {F S L : Type}

/-- A diagnostic: module-not-found (`TS2307`) for specifier `s` in file `f`, or any other code. -/
inductive Diag (F S : Type) where
  | notFound (f : F) (s : S)
  | other (f : F) (code : Nat)

/-- The real filter: an external `TS2307` that already failed in the base snapshot AND whose import
    line the transaction did not touch. -/
def suppressReal (external : S → Prop) (baseD : Diag F S → Prop) (touched : F → S → Prop) : Diag F S → Prop
  | .notFound f s => external s ∧ baseD (.notFound f s) ∧ ¬ touched f s
  | .other _ _ => False

/-- Ground truth: pre-existing = external, already failing in base, import line byte-identical. -/
def preExisting (external : S → Prop) (baseD : Diag F S → Prop) (base after : F → S → Option L) :
    Diag F S → Prop
  | .notFound f s => external s ∧ baseD (.notFound f s) ∧ base f s = after f s
  | .other _ _ => False

/-- Accept iff every in-scope diagnostic of the after snapshot is suppressed. -/
def acceptBl (suppress afterD inScope : Diag F S → Prop) : Prop := ∀ d, afterD d → inScope d → suppress d

/-- **Theorem 4a (Baseline-Delta Filtering Is Sound):** for EVERY base / after snapshot pair, EVERY
    baseline, EVERY scope (touched + impacted files) and EVERY touched set covering the changed
    import lines, an accepted commit has ONLY pre-existing external `TS2307`s in scope: no new or
    edited import, no internal missing module and no type / syntax / call error is ever masked. -/
theorem baseline_delta_sound (external : S → Prop) (baseD afterD inScope : Diag F S → Prop)
    (base after : F → S → Option L) (touched : F → S → Prop)
    (hTouch : ∀ f s, base f s ≠ after f s → touched f s) :
    acceptBl (suppressReal external baseD touched) afterD inScope →
      ∀ d, afterD d → inScope d → preExisting external baseD base after d := by
  intro h d had hin
  have hs := h d had hin
  cases d with
  | notFound f s =>
      obtain ⟨he, hb, ht⟩ := hs
      refine ⟨he, hb, ?_⟩
      exact Classical.byContradiction (fun hne => ht (hTouch f s hne))
  | other _ _ => exact hs.elim

/-- **Theorem 4b (Every Non-Pre-Existing In-Scope Diagnostic Rejects).** -/
theorem baseline_delta_rejects_new (external : S → Prop) (baseD afterD inScope : Diag F S → Prop)
    (base after : F → S → Option L) (touched : F → S → Prop)
    (hTouch : ∀ f s, base f s ≠ after f s → touched f s) (d : Diag F S)
    (hd : afterD d) (hin : inScope d) (hnew : ¬ preExisting external baseD base after d) :
    ¬ acceptBl (suppressReal external baseD touched) afterD inScope :=
  fun h => hnew (baseline_delta_sound external baseD afterD inScope base after touched hTouch h d hd hin)

/-- **Theorem 4c (The Worth Case Is Unblocked):** if every in-scope diagnostic is an external
    `TS2307` already failing in base on an untouched line (e.g. the unbuilt `worth-signals-wasm`
    while an unrelated body is edited), the commit is accepted. -/
theorem baseline_delta_unblocks_preexisting (external : S → Prop) (baseD afterD inScope : Diag F S → Prop)
    (touched : F → S → Prop)
    (h : ∀ d, afterD d → inScope d → ∃ f s, d = .notFound f s ∧ external s ∧ baseD (.notFound f s) ∧ ¬ touched f s) :
    acceptBl (suppressReal external baseD touched) afterD inScope := by
  intro d had hin
  obtain ⟨f, s, rfl, he, hb, ht⟩ := h d had hin
  exact ⟨he, hb, ht⟩

/-- BUG 4: every `TS2307`, by code alone. -/
def suppressCodeOnly : Diag F S → Prop
  | .notFound _ _ => True
  | .other _ _ => False

/-- BUG (extra): baseline match only, touched lines ignored. -/
def suppressIgnoreTouched (external : S → Prop) (baseD : Diag F S → Prop) : Diag F S → Prop
  | .notFound f s => external s ∧ baseD (.notFound f s)
  | .other _ _ => False

/-- **Theorem 4d (Counter-witness: Code-Only Filtering Masks a Brand-New Broken Import):** base has
    `TS2307` for `worth-signals-wasm` in `a.ts` only (files / specifiers `0`); the tx adds the same
    unbuilt import to `b.ts` (`1`): the code-only filter accepts, although the diagnostic is new. -/
theorem counter_witness_baseline_code_only :
    let baseD : Diag Nat Nat → Prop := fun d => d = .notFound 0 0
    let afterD : Diag Nat Nat → Prop := fun d => d = .notFound 0 0 ∨ d = .notFound 1 0
    let base : Nat → Nat → Option Nat := fun f s => if f = 0 ∧ s = 0 then some 1 else none
    let after : Nat → Nat → Option Nat := fun _ s => if s = 0 then some 1 else none
    acceptBl suppressCodeOnly afterD (fun _ => True) ∧
    ¬ preExisting (fun s => s = 0) baseD base after (.notFound 1 0) := by
  refine ⟨fun d _ _ => ?_, ?_⟩
  · cases d with
    | notFound _ _ => trivial
    | other _ _ => simp_all
  · rintro ⟨_, h, _⟩; cases h

/-- **Theorem 4e (Counter-witness: Ignoring Touched Lines Masks an Edited Import):** the tx rewrites
    `a.ts`'s pre-existing `worth-signals-wasm` import line (v1 → v2): still `TS2307`, still in the
    baseline, so the touch-blind filter accepts an unverifiable edit. -/
theorem counter_witness_baseline_ignore_touched :
    let baseD : Diag Nat Nat → Prop := fun d => d = .notFound 0 0
    let base : Nat → Nat → Option Nat := fun _ _ => some 1
    let after : Nat → Nat → Option Nat := fun _ _ => some 2
    acceptBl (suppressIgnoreTouched (fun s => s = 0) baseD) (fun d => d = .notFound 0 0) (fun _ => True) ∧
    ¬ preExisting (fun s => s = 0) baseD base after (.notFound 0 0) := by
  refine ⟨fun d hd _ => ?_, ?_⟩
  · subst hd; exact ⟨rfl, rfl⟩
  · rintro ⟨_, _, h⟩; cases h

/-- BUG (extra): baseline + untouched, but internal specifiers suppressed too. -/
def suppressIgnoreExternal (baseD : Diag F S → Prop) (touched : F → S → Prop) : Diag F S → Prop
  | .notFound f s => baseD (.notFound f s) ∧ ¬ touched f s
  | .other _ _ => False

/-- **Theorem 4f (Counter-witness: an External-Blind Filter Masks an Internal Missing Module):**
    `c.ts`'s pre-existing, untouched `import "./legacy"` (`TS2307`, specifier `1`, internal) is
    suppressed by the external-blind filter, although only external packages may be. -/
theorem counter_witness_baseline_ignore_external :
    let baseD : Diag Nat Nat → Prop := fun d => d = .notFound 2 1
    acceptBl (suppressIgnoreExternal baseD (fun _ _ => False)) (fun d => d = .notFound 2 1) (fun _ => True) ∧
    ¬ preExisting (fun s => s = 0) baseD (fun _ _ => some (1 : Nat)) (fun _ _ => some 1) (.notFound 2 1) := by
  refine ⟨fun d hd _ => ?_, ?_⟩
  · subst hd; exact ⟨rfl, fun h => h⟩
  · rintro ⟨h, _, _⟩; cases h

end Baseline

/-! ## 5. Empty-transaction guard -/

section Empty

variable {σ α : Type}

/-- The five staged operation kinds of a transaction. -/
inductive Op (α : Type) where
  | write (a : α)
  | delete (a : α)
  | ccreate (a : α)
  | cdelete (a : α)
  | importUpd (a : α)

structure Repo (σ : Type) where
  head : σ
  history : List σ

/-- `commit`. Real guard: reject (no-op) iff NOTHING is staged, across all five kinds. -/
def commit (apply : Op α → σ → σ) (r : Repo σ) : List (Op α) → Repo σ × Bool
  | [] => (r, false)
  | o :: os =>
      let s := (o :: os).foldl (fun s o => apply o s) r.head
      ({ head := s, history := r.history ++ [s] }, true)

/-- Run a sequence of transactions. -/
def runTxs (apply : Op α → σ → σ) : Repo σ → List (List (Op α)) → Repo σ
  | r, [] => r
  | r, t :: ts => runTxs apply (commit apply r t).1 ts

/-- **Theorem 5a (An Empty Transaction Is a No-Op):** HEAD and history are unchanged and the
    commit reports rejection. -/
theorem empty_tx_rejected (apply : Op α → σ → σ) (r : Repo σ) : commit apply r [] = (r, false) := rfl

/-- **Theorem 5b (Every Non-Empty Transaction Lands):** exactly one entry is appended. -/
theorem nonempty_tx_lands (apply : Op α → σ → σ) (r : Repo σ) (t : List (Op α)) (ht : t ≠ []) :
    (commit apply r t).2 = true ∧
    (commit apply r t).1.history.length = r.history.length + 1 := by
  cases t with
  | nil => exact absurd rfl ht
  | cons o os => simp [commit]

/-- **Theorem 5c (No Empty Commits, Along Every Trace):** for EVERY sequence of transactions, the
    history grows by exactly the number of NON-empty ones (no redundant entry from an empty
    transaction), and a trace of only empty transactions leaves HEAD and history untouched. -/
theorem no_empty_commits_trace (apply : Op α → σ → σ) :
    ∀ (ts : List (List (Op α))) (r : Repo σ),
      (runTxs apply r ts).history.length = r.history.length + (ts.filter (fun t => !t.isEmpty)).length ∧
      ((∀ t ∈ ts, t = []) → runTxs apply r ts = r) := by
  intro ts
  induction ts with
  | nil => intro r; simp [runTxs]
  | cons t ts ih =>
      intro r
      cases t with
      | nil =>
          obtain ⟨h1, h2⟩ := ih r
          refine ⟨by simpa [runTxs, commit] using h1, fun h => ?_⟩
          simp only [runTxs, commit]
          exact h2 (fun t ht => h t (List.mem_cons_of_mem _ ht))
      | cons o os =>
          obtain ⟨h1, _⟩ := ih (commit apply r (o :: os)).1
          refine ⟨?_, fun h => absurd (h _ (List.mem_cons_self ..)) (by simp)⟩
          simp only [runTxs, List.filter_cons, List.isEmpty_cons, Bool.not_false, ↓reduceIte,
            List.length_cons]
          rw [h1]
          simp [commit]
          omega

/-- BUG 5: no guard. -/
def commitNoGuard (apply : Op α → σ → σ) (r : Repo σ) (t : List (Op α)) : Repo σ × Bool :=
  let s := t.foldl (fun s o => apply o s) r.head
  ({ head := s, history := r.history ++ [s] }, true)

/-- **Theorem 5d (Counter-witness: Without the Guard an Empty Transaction Appends a Redundant
    Commit):** HEAD "advances" to an identical snapshot and history grows. -/
theorem counter_witness_allow_empty_commit (apply : Op α → σ → σ) (r : Repo σ) :
    (commitNoGuard apply r []).2 = true ∧
    (commitNoGuard apply r []).1.history = r.history ++ [r.head] ∧
    (commitNoGuard apply r []).1.head = r.head := by
  simp [commitNoGuard]

def isWriteOrDelete : Op α → Bool
  | .write _ => true
  | .delete _ => true
  | _ => false

/-- BUG (extra): the guard counts only symbol writes / deletes. -/
def partialGuardRejects (t : List (Op α)) : Bool := !(t.any isWriteOrDelete)

/-- **Theorem 5e (Counter-witness: a Partial-Kind Guard Rejects a Non-Empty Transaction):** an
    import-only (or container-only) transaction is non-empty, lands under the real guard, and is
    wrongly rejected by the partial guard. -/
theorem counter_witness_guard_partial_kinds (apply : Op α → σ → σ) (r : Repo σ) (a : α) :
    partialGuardRejects [Op.importUpd a] = true ∧ partialGuardRejects [Op.ccreate a] = true ∧
    (commit apply r [.importUpd a]).2 = true := by
  simp [partialGuardRejects, isWriteOrDelete, commit]

end Empty


namespace DeltaValidation

abbrev Sources (Path Bytes : Type) := Path → Option Bytes

structure Inputs (Path Bytes Sha : Type) where
  head : Sha
  baseSha : Sha
  clean : Bool
  imported : Sources Path Bytes
  base : Sources Path Bytes
  checkout : Sources Path Bytes
  snapshot : Sources Path Bytes
  targets : Path → Prop
  changed : Path → Prop
  config : Path → Prop

def Inputs.safe (i : Inputs Path Bytes Sha) : Prop :=
  i.head = i.baseSha ∧ i.clean = true ∧ i.base = i.imported ∧
    (∀ p, i.config p → ¬ i.changed p) ∧
    (∀ p, i.base p ≠ none → i.snapshot p = none → i.checkout p = none)

noncomputable def effectiveSources (i : Inputs Path Bytes Sha) : Sources Path Bytes := by
  classical
  exact if i.safe then fun p =>
    if i.targets p ∨ i.changed p then (i.snapshot p).orElse (fun _ => i.checkout p)
    else i.checkout p
  else i.snapshot

/-- A failed guard selects the full snapshot without consulting checkout bytes. -/
theorem guard_failure_uses_full_projection (i : Inputs Path Bytes Sha)
    (failed : ¬ i.safe) : effectiveSources i = i.snapshot := by
  classical
  simp [effectiveSources, failed]

/-- Clean checkout evidence identifies the imported source map at the base SHA.
    The change set accounts for every projected difference outside the targets,
    including changes arising from cross-container projection. -/
theorem delta_projection_exact (i : Inputs Path Bytes Sha)
    (cleanCheckout : i.head = i.baseSha → i.clean = true → i.checkout = i.imported)
    (complete : ∀ p, ¬ (i.targets p ∨ i.changed p) → i.snapshot p = i.base p) :
    effectiveSources i = i.snapshot := by
  classical
  by_cases safe : i.safe
  · have disk : i.checkout = i.base :=
      (cleanCheckout safe.1 safe.2.1).trans safe.2.2.1.symm
    funext p
    simp only [effectiveSources, ite_eq_left safe]
    by_cases selected : i.targets p ∨ i.changed p
    · rw [ite_eq_left selected]
      cases entry : i.snapshot p with
      | some bytes => rfl
      | none =>
        have absent : i.checkout p = none := by
          by_cases deleted : i.base p ≠ none
          · exact safe.2.2.2.2 p deleted entry
          · simpa [disk] using deleted
        simp [absent]
    · rw [ite_eq_right selected, disk, complete p selected]
  · exact guard_failure_uses_full_projection i safe

theorem delta_diagnostics_exact (i : Inputs Path Bytes Sha)
    (diagnose : Sources Path Bytes → Diagnostics)
    (cleanCheckout : i.head = i.baseSha → i.clean = true → i.checkout = i.imported)
    (complete : ∀ p, ¬ (i.targets p ∨ i.changed p) → i.snapshot p = i.base p) :
    diagnose (effectiveSources i) = diagnose i.snapshot :=
  congrArg diagnose (delta_projection_exact i cleanCheckout complete)

end DeltaValidation

end SACE.FidelityAndFastSlice
