-- Unbounded eviction, TTL freshness, oversized protection, and import soundness proofs (Model 40b).
namespace SACE.TestCache.Eviction
universe u

structure CacheEntry (Key : Type u) where
  key      : Key
  size     : Nat
  lastUsed : Nat
  passed   : Bool
  deriving DecidableEq, Repr

abbrev Cache (Key : Type u) := List (CacheEntry Key)

section PureOps
variable {Key : Type u}
def totalBytes : Cache Key → Nat
  | [] => 0
  | e :: rest => e.size + totalBytes rest
def isExpired (lastUsed now ttl : Nat) : Bool := decide (ttl < now - lastUsed)
def ttlPrune (cache : Cache Key) (now ttl : Nat) : Cache Key := cache.filter (fun e => !isExpired e.lastUsed now ttl)
def evictToBudget (maxBytes : Nat) : Cache Key → Cache Key
  | [] => []
  | e :: rest => if totalBytes (e :: rest) ≤ maxBytes then e :: rest else evictToBudget maxBytes rest
theorem totalBytes_filter_le (p : CacheEntry Key → Bool) :
    ∀ c : Cache Key, totalBytes (c.filter p) ≤ totalBytes c
  | [] => Nat.le_refl 0
  | e :: rest => by
    simp only [List.filter, totalBytes]
    cases p e with
    | true => exact Nat.add_le_add_left (totalBytes_filter_le p rest) e.size
    | false => exact Nat.le_trans (totalBytes_filter_le p rest) (Nat.le_add_left _ _)
theorem evictToBudget_totalBytes_le (maxBytes : Nat) :
    ∀ c : Cache Key, totalBytes (evictToBudget maxBytes c) ≤ maxBytes
  | [] => Nat.zero_le maxBytes
  | e :: rest => by
    unfold evictToBudget; split
    · assumption
    · exact evictToBudget_totalBytes_le maxBytes rest
theorem evictToBudget_subset (maxBytes : Nat) :
    ∀ {c : Cache Key} {x : CacheEntry Key}, x ∈ evictToBudget maxBytes c → x ∈ c
  | [], _, h => h
  | e :: rest, x, h => by
    unfold evictToBudget at h; split at h
    · exact h
    · exact List.mem_cons_of_mem e (evictToBudget_subset maxBytes h)
theorem evictToBudget_preserves_last (maxBytes : Nat) (e : CacheEntry Key)
    (hFit : e.size ≤ maxBytes) : ∀ c : Cache Key, e ∈ evictToBudget maxBytes (c ++ [e])
  | [] => by
    simp only [List.nil_append]; unfold evictToBudget; split
    · exact List.mem_cons_self
    · rename_i h; exact absurd (by simpa [totalBytes] using hFit) h
  | x :: xs => by
    simp only [List.cons_append]; unfold evictToBudget; split
    · exact List.mem_cons_of_mem x (List.mem_append_right xs List.mem_cons_self)
    · exact evictToBudget_preserves_last maxBytes e hFit xs
/-- Theorem 3: TTL pruning removes every expired entry and preserves passing soundness and byte monotonicity. -/
theorem ttl_prune_removes_all_expired_and_preserves_soundness (cache : Cache Key) (now ttl : Nat)
    (hPassed : ∀ e ∈ cache, e.passed = true) :
    (∀ e ∈ ttlPrune cache now ttl, (!isExpired e.lastUsed now ttl) = true) ∧
    (∀ e ∈ ttlPrune cache now ttl, e.passed = true) ∧
    totalBytes (ttlPrune cache now ttl) ≤ totalBytes cache :=
  ⟨fun _ he => (List.mem_filter.mp he).2, fun e he => hPassed e (List.mem_filter.mp he).1, totalBytes_filter_le _ cache⟩
end PureOps

section KeyedOps
variable {Key : Type u} [DecidableEq Key]
def removeKey (cache : Cache Key) (k : Key) : Cache Key := cache.filter (fun e => e.key != k)
def put (cache : Cache Key) (maxBytes now ttl : Nat) (e : CacheEntry Key) : Cache Key :=
  if !e.passed then cache else if e.size > maxBytes then cache
  else evictToBudget maxBytes (ttlPrune (removeKey cache e.key) now ttl ++ [e])
def lookupAt (cache : Cache Key) (now ttl : Nat) (k : Key) : Option (CacheEntry Key) :=
  match cache.find? (fun e => e.key == k) with
  | some e => if isExpired e.lastUsed now ttl then none else some e
  | none => none
def importEntries (cache : Cache Key) (maxBytes now ttl : Nat) (entries : List (CacheEntry Key)) : Cache Key :=
  entries.foldl (fun acc e => put acc maxBytes now ttl e) cache
/-- Theorem 1: Inserting an entry with `size ≤ maxBytes` and evicting preserves `totalBytes ≤ maxBytes`. -/
theorem byte_budget_preserved_after_put (cache : Cache Key) (maxBytes now ttl : Nat)
    (e : CacheEntry Key) (hBudget : totalBytes cache ≤ maxBytes) (_hFit : e.size ≤ maxBytes) :
    totalBytes (put cache maxBytes now ttl e) ≤ maxBytes := by
  unfold put; split
  · exact hBudget
  · split
    · exact hBudget
    · exact evictToBudget_totalBytes_le maxBytes _
theorem put_passing_fits_within_budget_and_retained (cache : Cache Key) (maxBytes now ttl : Nat)
    (e : CacheEntry Key) (hPass : e.passed = true) (hFit : e.size ≤ maxBytes) :
    totalBytes (put cache maxBytes now ttl e) ≤ maxBytes ∧ e ∈ put cache maxBytes now ttl e := by
  have hNotOver : ¬ (e.size > maxBytes) := Nat.not_lt.mpr hFit
  simp only [put, hPass, Bool.not_true, Bool.false_eq_true, ↓reduceIte, hNotOver]
  exact ⟨evictToBudget_totalBytes_le maxBytes _, evictToBudget_preserves_last maxBytes e hFit _⟩
/-- Theorem 2: Inserting an oversized entry (`size > maxBytes`) leaves the cache unchanged. -/
theorem oversized_entry_never_breaks_budget_or_evicts (cache : Cache Key) (maxBytes now ttl : Nat)
    (e : CacheEntry Key) (hOver : e.size > maxBytes) :
    put cache maxBytes now ttl e = cache ∧
    (totalBytes cache ≤ maxBytes → totalBytes (put cache maxBytes now ttl e) ≤ maxBytes) ∧
    (∀ x, x ∈ put cache maxBytes now ttl e ↔ x ∈ cache) := by
  have hEq : put cache maxBytes now ttl e = cache := by simp [put, hOver]
  exact ⟨hEq, fun hB => by rw [hEq]; exact hB, fun _ => by rw [hEq]⟩
/-- Theorem 4: `lookupAt` never returns an expired entry. -/
theorem lookup_at_never_returns_expired (cache : Cache Key) (now ttl : Nat) (k : Key)
    (e : CacheEntry Key) (hHit : lookupAt cache now ttl k = some e) :
    (!isExpired e.lastUsed now ttl) = true := by
  unfold lookupAt at hHit
  cases hFind : cache.find? (fun x => x.key == k) with
  | none => simp [hFind] at hHit
  | some found =>
    simp only [hFind] at hHit
    cases hExp : isExpired found.lastUsed now ttl with
    | true => simp [hExp] at hHit
    | false => simp only [hExp, Bool.false_eq_true, ↓reduceIte, Option.some.injEq] at hHit; subst hHit; simp [hExp]
theorem put_preserves_invariants (cache : Cache Key) (maxBytes now ttl : Nat) (e : CacheEntry Key)
    (hPassed : ∀ x ∈ cache, x.passed = true) (hBudget : totalBytes cache ≤ maxBytes) :
    (∀ x ∈ put cache maxBytes now ttl e, x.passed = true) ∧ totalBytes (put cache maxBytes now ttl e) ≤ maxBytes := by
  unfold put; split
  · exact ⟨hPassed, hBudget⟩
  · have hPass : e.passed = true := by cases h : e.passed <;> simp_all
    split
    · exact ⟨hPassed, hBudget⟩
    · refine ⟨fun x hx => ?_, evictToBudget_totalBytes_le maxBytes _⟩
      rcases List.mem_append.mp (evictToBudget_subset maxBytes hx) with hOld | hNew
      · exact hPassed x (List.mem_filter.mp (List.mem_filter.mp hOld).1).1
      · rcases List.mem_cons.mp hNew with rfl | hEmpty
        · exact hPass
        · cases hEmpty
/-- Theorem 5: Importing arbitrary candidate entries filters failures, skips oversized entries, and preserves invariants. -/
theorem import_preserves_no_cached_failure_and_budget (entries : List (CacheEntry Key)) (cache : Cache Key)
    (maxBytes now ttl : Nat) (hPassed : ∀ x ∈ cache, x.passed = true) (hBudget : totalBytes cache ≤ maxBytes) :
    (∀ x ∈ importEntries cache maxBytes now ttl entries, x.passed = true) ∧
    totalBytes (importEntries cache maxBytes now ttl entries) ≤ maxBytes := by
  induction entries generalizing cache with
  | nil => exact ⟨hPassed, hBudget⟩
  | cons e rest ih =>
    have ⟨hP, hB⟩ := put_preserves_invariants cache maxBytes now ttl e hPassed hBudget
    exact ih (put cache maxBytes now ttl e) hP hB
end KeyedOps
end SACE.TestCache.Eviction
