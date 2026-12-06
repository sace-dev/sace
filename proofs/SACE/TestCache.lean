-- Unbounded soundness proofs for SACE's content-addressed test result cache (Model 40).
import SACE.TestCache.Defs
import SACE.TestCache.Eviction
import SACE.TestCache.Scale

namespace SACE.TestCache
open Classical

universe u
section Verification
variable {Pkg Ver Cmd Argv EnvFp Toolchain Digest : Type u}
local notation "Snap" => Snapshot Pkg Ver
local notation "Ctx" => ExecContext Cmd Argv EnvFp Toolchain
local notation "Req" => TestRequest Pkg Cmd Argv EnvFp Toolchain
local notation "Rec" => ExecutionRecord Pkg Ver Cmd Argv EnvFp Toolchain
local notation "CKey" => CacheKey Pkg Ver Cmd Argv EnvFp Toolchain
local notation "CMap" => Cache Pkg Ver Cmd Argv EnvFp Toolchain
local notation "St" => State Pkg Ver Cmd Argv EnvFp Toolchain

theorem reachable_preserves_invariant {s : St} (hr : Reachable s) : StateInvariant s := by
  induction hr with
  | init => exact And.intro (fun _ _ h => by cases h) (fun _ h => by cases h)
  | execute _ r ih =>
    refine ⟨fun k e hk => ?_, fun p hp => let ⟨r', hr', hrest⟩ := ih.2 p hp; ⟨r', List.mem_cons_of_mem r hr', hrest⟩⟩
    dsimp only at hk; unfold store at hk; split at hk
    · rename_i hElig; dsimp only at hk; split at hk
      · rename_i hEq; injection hk with hk; subst hk
        simp only [entryCacheable, eligibleForCache, Bool.and_eq_true, Bool.not_eq_true'] at hElig
        obtain ⟨⟨hp, ht⟩, ⟨hc, hnc⟩, hsc⟩ := hElig
        exact ⟨hp, ht, r, List.mem_cons_self, hp, ht, hc, hnc, hsc, hEq.symm⟩
      · obtain ⟨hp, ht, r', hr', hrest⟩ := ih.1 k e hk; exact ⟨hp, ht, r', List.mem_cons_of_mem r hr', hrest⟩
    · obtain ⟨hp, ht, r', hr', hrest⟩ := ih.1 k e hk; exact ⟨hp, ht, r', List.mem_cons_of_mem r hr', hrest⟩
  | evict _ _ ih =>
    refine ⟨fun k e hk => ?_, ih.2⟩
    dsimp only at hk; split at hk
    · cases hk
    · exact ih.1 k e hk
  | commitFromPass _ _ _ r hr hpt hEq ih =>
    exact ⟨ih.1, fun p hm => (List.mem_cons.mp hm).elim (fun h => by subst h; exact ⟨r, hr, hpt.1, hpt.2, hEq⟩) (ih.2 p)⟩
  | commitFromHit _ _ _ e hLook ih =>
    refine ⟨ih.1, fun p hm => (List.mem_cons.mp hm).elim (fun h => ?_) (ih.2 p)⟩
    subst h; unfold lookup at hLook; split at hLook
    · obtain ⟨_, _, r, hr, hp, ht, _, _, _, hKey⟩ := ih.1 _ e hLook; exact ⟨r, hr, hp, ht, hKey.symm⟩
    · cases hLook

/-- Theorem 1: Any cache hit in a reachable state guarantees a prior real passing, clean run on identical `effectiveInputs`. -/
theorem cache_hit_implies_real_pass_on_identical_inputs {s : St} (hr : Reachable s)
    (req : Req) (snap : Snap) (entry : CacheEntry) (hHit : lookup s.cache req snap = some entry) :
    entry.passed = true ∧ entry.timedOut = false ∧ req.ctx.checkoutClean = true ∧
    req.ctx.noCache = false ∧ req.ctx.suiteCacheable = true ∧
    ∃ r ∈ s.executed, r.passed = true ∧ !r.timedOut = true ∧ r.req.ctx.checkoutClean = true ∧
      effectiveInputs req snap = effectiveInputs r.req r.snap := by
  have hInv := (reachable_preserves_invariant hr).1; unfold lookup at hHit; split at hHit
  · rename_i hElig; simp only [eligibleForCache, Bool.and_eq_true, Bool.not_eq_true'] at hElig
    obtain ⟨⟨hc, hnc⟩, hsc⟩ := hElig; obtain ⟨hep, het, r, hrMem, hrp, hrt, hrc, _, _, hKey⟩ := hInv _ entry hHit
    exact ⟨hep, het, hc, hnc, hsc, r, hrMem, hrp, by simp [hrt], hrc, hKey.symm⟩
  · cases hHit

theorem committed_implies_real_pass_on_identical_inputs {s : St} (hr : Reachable s)
    {req : Req} {snap : Snap} (hMem : (req, snap) ∈ s.committed) :
    ∃ r ∈ s.executed, r.passed = true ∧ r.timedOut = false ∧ effectiveInputs req snap = effectiveInputs r.req r.snap :=
  (reachable_preserves_invariant hr).2 (req, snap) hMem

/-- Theorem 2: Any package mutation inside `effectiveClosure` strictly invalidates `cacheKey`. -/
theorem closure_mutation_invalidates_cache (req : Req) (snap snap' : Snap) (p : Pkg)
    (hIn : effectiveClosure req.scope snap p) (hDiff : snap'.version p ≠ snap.version p) :
    cacheKey req snap' ≠ cacheKey req snap := by
  intro hEq; have hCv := congrArg EffectiveInputs.closureVers hEq
  have hAt : (effectiveClosure req.scope snap' p ∧ snap'.version p = snap.version p) =
      (effectiveClosure req.scope snap p ∧ snap.version p = snap.version p) :=
    congrFun (congrFun hCv p) (snap.version p)
  exact hDiff (hAt.mpr ⟨hIn, rfl⟩).2

theorem global_root_mutation_invalidates_cache (req : Req) (snap snap' : Snap) (p : Pkg)
    (hRoot : snap.globalRoot p) (hDiff : snap'.version p ≠ snap.version p) : cacheKey req snap' ≠ cacheKey req snap :=
  closure_mutation_invalidates_cache req snap snap' p (.inr (.inr (.inr hRoot))) hDiff

theorem transitive_dep_mutation_invalidates_cache (pkgs : Pkg → Prop) (ctx : Ctx) (snap snap' : Snap)
    (root dep : Pkg) (hRoot : pkgs root) (hPath : ReachableDep snap.deps root dep)
    (hDiff : snap'.version dep ≠ snap.version dep) : cacheKey ⟨.targeted pkgs, ctx⟩ snap' ≠ cacheKey ⟨.targeted pkgs, ctx⟩ snap :=
  closure_mutation_invalidates_cache ⟨.targeted pkgs, ctx⟩ snap snap' dep (.inr (.inr (.inl ⟨root, hRoot, hPath⟩))) hDiff

theorem context_change_invalidates_cache (req req' : Req) (snap : Snap)
    (hDiff : req'.ctx.cmd ≠ req.ctx.cmd ∨ req'.ctx.argv ≠ req.ctx.argv ∨
      req'.ctx.envFp ≠ req.ctx.envFp ∨ req'.ctx.toolchainVer ≠ req.ctx.toolchainVer) : cacheKey req' snap ≠ cacheKey req snap := by
  intro hEq; rcases hDiff with h | h | h | h
  · exact h (congrArg EffectiveInputs.cmd hEq)
  · exact h (congrArg EffectiveInputs.argv hEq)
  · exact h (congrArg EffectiveInputs.envFp hEq)
  · exact h (congrArg EffectiveInputs.toolchainVer hEq)

theorem injective_digest_invalidates_cache (H : CKey → Digest) (hInj : ∀ k1 k2, H k1 = H k2 → k1 = k2)
    {req req' : Req} {snap snap' : Snap} (hNe : cacheKey req' snap' ≠ cacheKey req snap) :
    H (cacheKey req' snap') ≠ H (cacheKey req snap) := fun h => hNe (hInj _ _ h)

/-- Theorem 3: Disjoint rebase preserves `effectiveInputs` and `cacheKey`. -/
theorem disjoint_rebase_preserves_cache_key (req : Req) (snap snap' : Snap) (M : Pkg → Prop)
    (hDisj : ∀ p, effectiveClosure req.scope snap p → ¬ M p) (hVer : ∀ p, ¬ M p → snap'.version p = snap.version p)
    (hDeps : ∀ p q, effectiveClosure req.scope snap p → (snap'.deps p q ↔ snap.deps p q))
    (hUnres : ∀ p, effectiveClosure req.scope snap p → (snap'.unresolved p ↔ snap.unresolved p))
    (hRoots : ∀ p, snap'.globalRoot p ↔ snap.globalRoot p) :
    effectiveInputs req snap' = effectiveInputs req snap ∧ cacheKey req snap' = cacheKey req snap := by
  have hClos : ∀ p, effectiveClosure req.scope snap' p ↔ effectiveClosure req.scope snap p := by
    cases hScope : req.scope with
    | unscoped => intro p; simp [effectiveClosure, isUnscoped]
    | targeted pkgs =>
      have hMem : ∀ q, transitiveClosure pkgs snap.deps q → effectiveClosure req.scope snap q :=
        fun q hq => by rw [hScope]; exact .inr (.inr (.inl hq))
      have hTC : ∀ q, transitiveClosure pkgs snap'.deps q ↔ transitiveClosure pkgs snap.deps q := fun q =>
        ⟨fun ⟨r, hr, hp⟩ => (show ∀ a b, ReachableDep snap'.deps a b → transitiveClosure pkgs snap.deps a →
            transitiveClosure pkgs snap.deps b from fun a b h => by induction h with
            | refl => exact id
            | step e _ ih => intro ha; apply ih; obtain ⟨r0, hr0, hp0⟩ := ha
                             exact ⟨r0, hr0, hp0.trans (.step ((hDeps _ _ (hMem _ ⟨r0, hr0, hp0⟩)).mp e) (.refl _))⟩) r q hp ⟨r, hr, .refl r⟩,
         fun ⟨r, hr, hp⟩ => ⟨r, hr, (show ∀ a b, ReachableDep snap.deps a b → transitiveClosure pkgs snap.deps a →
            ReachableDep snap'.deps a b from fun a b h => by induction h with
            | refl => exact fun _ => .refl _
            | step e _ ih => intro ha; obtain ⟨r0, hr0, hp0⟩ := ha
                             exact .step ((hDeps _ _ (hMem _ ⟨r0, hr0, hp0⟩)).mpr e) (ih ⟨r0, hr0, hp0.trans (.step e (.refl _))⟩)) r q hp ⟨r, hr, .refl r⟩⟩⟩
      have hU : hasUnresolvedInClosure (.targeted pkgs) snap' ↔ hasUnresolvedInClosure (.targeted pkgs) snap :=
        ⟨fun ⟨p, hp, hu⟩ => let hp' := (hTC p).mp hp; ⟨p, hp', (hUnres p (hMem p hp')).mp hu⟩,
         fun ⟨p, hp, hu⟩ => ⟨p, (hTC p).mpr hp, (hUnres p (hMem p hp)).mpr hu⟩⟩
      intro p; simp only [effectiveClosure, scopeTransitiveClosure, hTC, hU, hRoots]
  have hEq : effectiveInputs req snap' = effectiveInputs req snap := by
    unfold effectiveInputs; congr 1; funext p v; exact propext
      ⟨fun ⟨hc', hv'⟩ => let hc := (hClos p).mp hc'; ⟨hc, (hVer p (hDisj p hc)).symm.trans hv'⟩,
       fun ⟨hc, hv⟩ => ⟨(hClos p).mpr hc, (hVer p (hDisj p hc)).trans hv⟩⟩
  exact ⟨hEq, hEq⟩

/-- Theorem 4: Failed/timed-out/dirty/no-cache/uncacheable runs never enter `cache` or hit on `lookup`. -/
theorem failed_dirty_or_nocache_never_cached_or_hit (cache : CMap) (r : Rec) (req : Req) (snap : Snap) :
    ((r.passed = false ∨ r.timedOut = true ∨ r.req.ctx.checkoutClean = false ∨ r.req.ctx.noCache = true ∨
      r.req.ctx.suiteCacheable = false) → store cache r = cache) ∧
    ((req.ctx.noCache = true ∨ req.ctx.checkoutClean = false ∨ req.ctx.suiteCacheable = false) → lookup cache req snap = none) :=
  ⟨fun h => by unfold store entryCacheable eligibleForCache; rcases h with h | h | h | h | h <;> simp [h],
   fun h => by unfold lookup eligibleForCache; rcases h with h | h | h <;> simp [h]⟩

/-- Theorem 5: Any unresolved dependency in the transitive closure falls back fail-closed to `fullUniverse`. -/
theorem unresolved_dep_falls_back_to_full_snapshot (pkgs : Pkg → Prop) (snap : Snap)
    (hUnres : ∃ p, transitiveClosure pkgs snap.deps p ∧ snap.unresolved p) :
    effectiveClosure (.targeted pkgs) snap = fullUniverse :=
  funext fun _ => propext ⟨fun _ => trivial, fun _ => .inr (.inl hUnres)⟩

theorem unresolved_dep_any_mutation_invalidates_cache (pkgs : Pkg → Prop) (ctx : Ctx)
    (snap snap' : Snap) (hUnres : ∃ p, transitiveClosure pkgs snap.deps p ∧ snap.unresolved p)
    (q : Pkg) (hDiff : snap'.version q ≠ snap.version q) :
    cacheKey ⟨.targeted pkgs, ctx⟩ snap' ≠ cacheKey ⟨.targeted pkgs, ctx⟩ snap :=
  closure_mutation_invalidates_cache ⟨.targeted pkgs, ctx⟩ snap snap' q
    (by rw [unresolved_dep_falls_back_to_full_snapshot pkgs snap hUnres]; trivial) hDiff
end Verification
end SACE.TestCache
