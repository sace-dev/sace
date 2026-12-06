-- Unbounded soundness proofs for Model 40c: single-flight test coalescing,
-- per-target batch splitting, and shared L2 remote cache with read-only fork trust boundary.
import SACE.TestCache.Defs

namespace SACE.TestCache
open Classical
universe u
section Scale

structure FlightRequest (Key : Type u) where
  key     : Key
  noCache : Bool
structure FlightLeader (Key : Type u) where
  key     : Key
  passed  : Bool
  aborted : Bool
def coalesceDeliver {Key : Type u} [DecidableEq Key]
    (req : FlightRequest Key) (leader : FlightLeader Key) : Option CacheEntry :=
  if !req.noCache && req.key == leader.key && leader.passed && !leader.aborted then
    some ⟨true, false⟩
  else none

/-- Theorem 1: A waiter only receives a passing cached result if its request was eligible
    (`noCache = false`) and the leader executed the exact same key and passed. -/
theorem coalesce_preserves_soundness {Key : Type u} [DecidableEq Key]
    (req : FlightRequest Key) (leader : FlightLeader Key) (e : CacheEntry)
    (h : coalesceDeliver req leader = some e) :
    req.noCache = false ∧ req.key = leader.key ∧
    leader.passed = true ∧ leader.aborted = false ∧
    e.passed = true ∧ e.timedOut = false := by
  unfold coalesceDeliver at h; split at h
  · rename_i hCond; injection h with he; subst he
    simp only [Bool.and_eq_true, Bool.not_eq_true', beq_iff_eq] at hCond
    obtain ⟨⟨⟨hnc, hkey⟩, hpass⟩, habort⟩ := hCond
    exact ⟨hnc, hkey, hpass, habort, rfl, rfl⟩
  · cases h

theorem coalesce_rejects_ineligible_or_failed {Key : Type u} [DecidableEq Key]
    (req : FlightRequest Key) (leader : FlightLeader Key)
    (hBad : req.noCache = true ∨ req.key ≠ leader.key ∨ leader.passed = false ∨ leader.aborted = true) :
    coalesceDeliver req leader = none := by
  unfold coalesceDeliver; rcases hBad with h | h | h | h <;> simp [h]

structure L2Config where
  readOnly : Bool

abbrev L2Cache (Key : Type u) := Key → Option CacheEntry

noncomputable def l2Put {Key : Type u} (cfg : L2Config) (l2 : L2Cache Key)
    (k : Key) (e : CacheEntry) : L2Cache Key :=
  if !cfg.readOnly && e.passed && !e.timedOut then
    fun k' => if k' = k then some e else l2 k'
  else l2

def l2Get {Key : Type u} (l2 : L2Cache Key) (k : Key) : Option CacheEntry :=
  match l2 k with
  | some e => if e.passed && !e.timedOut then some e else none
  | none   => none

/-- Theorem 2: A read-only (untrusted PR fork) actor never mutates L2. -/
theorem readonly_fork_never_mutates_l2 {Key : Type u} (cfg : L2Config) (l2 : L2Cache Key)
    (k : Key) (e : CacheEntry) (hRO : cfg.readOnly = true) :
    l2Put cfg l2 k e = l2 := by
  unfold l2Put; simp [hRO]

/-- Theorem 3: Even with arbitrary adversarially poisoned `passed = false` entries in `l2`,
    `l2Get` only ever returns passing entries (`e.passed = true`). -/
theorem poisoned_l2_entry_never_hits {Key : Type u} (l2 : L2Cache Key) (k : Key)
    (e : CacheEntry) (h : l2Get l2 k = some e) :
    e.passed = true := by
  unfold l2Get at h
  cases hRaw : l2 k with
  | none => simp [hRaw] at h
  | some e0 =>
    simp only [hRaw] at h; split at h
    · rename_i hOk; injection h with he; subst he
      exact (Bool.and_eq_true _ _ |>.mp hOk).1
    · cases h

theorem poisoned_l2_entry_rejected {Key : Type u} (l2 : L2Cache Key) (k : Key)
    (e : CacheEntry) (hRaw : l2 k = some e) (hBad : e.passed = false ∨ e.timedOut = true) :
    l2Get l2 k = none := by
  unfold l2Get; rw [hRaw]; rcases hBad with h | h <;> simp [h]

def splitTargets {Target : Type u} (lookupFn : Target → Option CacheEntry) :
    List Target → List (Target × CacheEntry) × List Target
  | [] => ([], [])
  | t :: ts =>
    let (hits, misses) := splitTargets lookupFn ts
    match lookupFn t with
    | some e => if e.passed && !e.timedOut then ((t, e) :: hits, misses) else (hits, t :: misses)
    | none   => (hits, t :: misses)

/-- Theorem 4: Partitioning any finite list `ts` via `splitTargets lookupFn ts` yields
    `(hits, misses)` where every hit is a passing entry, every `t ∈ ts` is either a passing
    hit or in `misses`, and `hits.map Prod.fst ++ misses` is a permutation of `ts`. -/
theorem partial_split_executes_every_miss {Target : Type u}
    (lookupFn : Target → Option CacheEntry) (ts : List Target) :
    let (hits, misses) := splitTargets lookupFn ts
    (∀ t e, (t, e) ∈ hits → lookupFn t = some e ∧ e.passed = true ∧ e.timedOut = false) ∧
    (∀ t, t ∈ ts → (∃ e, (t, e) ∈ hits ∧ e.passed = true) ∨ t ∈ misses) ∧
    List.Perm (hits.map Prod.fst ++ misses) ts := by
  induction ts with
  | nil => exact ⟨(fun _ _ h => by cases h), (fun _ h => by cases h), List.Perm.nil⟩
  | cons t rest ih =>
    dsimp only [splitTargets]
    rcases hRec : splitTargets lookupFn rest with ⟨hits, misses⟩
    rw [hRec] at ih; dsimp only at ih; obtain ⟨ihHits, ihCov, ihPerm⟩ := ih
    cases hLk : lookupFn t with
    | none =>
      simp only
      refine ⟨ihHits, fun x hx => ?_, List.perm_middle.trans (ihPerm.cons t)⟩
      rcases List.mem_cons.mp hx with rfl | hm
      · exact Or.inr List.mem_cons_self
      · exact (ihCov x hm).elim Or.inl (fun h => Or.inr (List.mem_cons_of_mem t h))
    | some e =>
      simp only
      cases hOk : (e.passed && !e.timedOut) with
      | false =>
        simp only [Bool.false_eq_true, ite_false]
        refine ⟨ihHits, fun x hx => ?_, List.perm_middle.trans (ihPerm.cons t)⟩
        rcases List.mem_cons.mp hx with rfl | hm
        · exact Or.inr List.mem_cons_self
        · exact (ihCov x hm).elim Or.inl (fun h => Or.inr (List.mem_cons_of_mem t h))
      | true =>
        simp only [ite_true]
        have hPass : e.passed = true := (Bool.and_eq_true _ _ |>.mp hOk).1
        have hNoTO : e.timedOut = false := Bool.not_eq_true' _ |>.mp (Bool.and_eq_true _ _ |>.mp hOk).2
        refine ⟨fun x e' hm => ?_, fun x hx => ?_, ihPerm.cons t⟩
        · rcases List.mem_cons.mp hm with hEq | hTail
          · injection hEq with h1 h2; subst h1; subst h2; exact ⟨hLk, hPass, hNoTO⟩
          · exact ihHits x e' hTail
        · rcases List.mem_cons.mp hx with rfl | hm
          · exact Or.inl ⟨e, List.mem_cons_self, hPass⟩
          · exact (ihCov x hm).elim (fun ⟨e', hIn, hP⟩ => Or.inl ⟨e', List.mem_cons_of_mem (t, e) hIn, hP⟩) Or.inr

theorem partial_split_batch_soundness {Target : Type u}
    (lookupFn : Target → Option CacheEntry) (ts : List Target) (executedPassed : Target → Prop)
    (hExec : ∀ t, t ∈ (splitTargets lookupFn ts).2 → executedPassed t) :
    ∀ t ∈ ts, (∃ e, (t, e) ∈ (splitTargets lookupFn ts).1 ∧ e.passed = true) ∨ executedPassed t := by
  intro t ht
  have hSplit := partial_split_executes_every_miss lookupFn ts
  rcases hEq : splitTargets lookupFn ts with ⟨hits, misses⟩
  simp only [hEq] at hSplit hExec ⊢
  exact (hSplit.2.1 t ht).elim Or.inl (fun hm => Or.inr (hExec t hm))

end Scale
end SACE.TestCache
