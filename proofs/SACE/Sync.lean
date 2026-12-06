import SACE.Adapter

/-!
# SACE.Sync — Unbounded Formal Proofs of Careful Synchronization

Proves 5 unbounded synchronization invariants matching `models/sync.qnt`,
`crates/sace-adapter-stdio/src/lib.rs`, `adapters/ts/src/ts_engine.ts`,
and `crates/sace-sgp/src/lib.rs`:

1. `slice_validation_equiv` — Validating a dependency-closed slice of an arbitrarily large
   monorepo snapshot produces the exact same semantic result as validating the full snapshot.
2. `warm_overlay_exact_coherence` — After projecting slice `S` into a warm compiler overlay
   (`wsDir`) with dirty writes + stale-key eviction, `effectiveView(wsDir, workspaceDisk)`
   agrees identically with the snapshot on every container in `S`, AND leaves zero stale
   entries outside `S` shadowing `workspaceDisk`.
3. `locked_overlay_no_torn_read` — Mutual exclusion on the warm overlay ensures an active
   validator's overlay view is never mutated by any concurrent agent.
4. `compiler_fail_closed` — Any compiler subprocess non-zero exit with a config/global error
   or zero recognized file diagnostics strictly rejects (never silently approves).
5. `pinned_export_atomic_snapshot` — One-way export pinned to a snapshot ID writes every
   container from that exact snapshot regardless of concurrent commits advancing `HEAD`.
-/

namespace SACE.Sync

/-- Abstract container projection hash / version. -/
abbrev CtrId := Nat
abbrev Ver := Nat
abbrev AgentId := Nat

/-- A snapshot maps every container to its projected version. -/
abbrev CtrSnap := CtrId → Ver

/-- Warm compiler overlay (`wsDir`): maps projected containers to `some ver`, absent to `none`. -/
abbrev Overlay := CtrId → Option Ver

/-- Effective view seen by `tsgo` under `rootDirs: [wsDir, workspaceDisk]`. -/
def effectiveView (ov : Overlay) (disk : CtrSnap) (c : CtrId) : Ver :=
  match ov c with
  | some v => v
  | none => disk c

/-- Incremental warm overlay synchronization: write every container in `slice` from `snap`,
    and evict (`none`) every container NOT in `slice` (prevents stale shadowing!). -/
def syncOverlay (snap : CtrSnap) (inSlice : CtrId → Bool) : Overlay :=
  fun c => if inSlice c then some (snap c) else none

/-- **Theorem 1 (Warm Overlay Exact Coherence — Zero Stale Shadowing):**
    After `syncOverlay snap inSlice`:
    (a) Every container in the slice reads its exact `snap` version through `effectiveView`,
        completely independent of whatever outdated version sits on `workspaceDisk`.
    (b) Every container outside the slice is absent from `wsDir` (`none`), so it NEVER
        shadows `workspaceDisk` with a stale version from an earlier snapshot. -/
theorem warm_overlay_exact_coherence
    (snap disk : CtrSnap) (inSlice : CtrId → Bool) :
    (∀ c, inSlice c = true → effectiveView (syncOverlay snap inSlice) disk c = snap c) ∧
    (∀ c, inSlice c = false → syncOverlay snap inSlice c = none ∧
                              effectiveView (syncOverlay snap inSlice) disk c = disk c) := by
  constructor
  · intro c hc
    simp [effectiveView, syncOverlay, hc]
  · intro c hc
    simp [effectiveView, syncOverlay, hc]

/-- Abstract scoped validator that satisfies Dependency-Closure Locality:
    its decision on `target` depends ONLY on the container versions inside `closure target`. -/
structure LocalValidator where
  closure : CtrId → CtrId → Bool
  check : CtrSnap → CtrId → Bool
  locality : ∀ (s1 s2 : CtrSnap) (target : CtrId),
    (∀ c, closure target c = true → s1 c = s2 c) →
    check s1 target = check s2 target

/-- **Theorem 2 (Scoped Slice Soundness Equivalence):**
    For ANY arbitrarily large monorepo snapshot `snap`, ANY `LocalValidator`, and ANY slice
    `inSlice` that contains the full transitive dependency closure of `target`, running the
    validator over the warm overlay `effectiveView (syncOverlay snap inSlice) disk` yields
    the EXACT same result as running it over the entire monorepo `snap`. -/
theorem slice_validation_equiv
    (V : LocalValidator) (snap disk : CtrSnap) (target : CtrId)
    (inSlice : CtrId → Bool)
    (hClosed : ∀ c, V.closure target c = true → inSlice c = true) :
    V.check (effectiveView (syncOverlay snap inSlice) disk) target = V.check snap target := by
  apply V.locality
  intro c hc
  have hIn := hClosed c hc
  exact (warm_overlay_exact_coherence snap disk inSlice).1 c hIn

/-- Concurrent overlay state protected by a mutex owner (`Option AgentId`). -/
structure OverlayMutexState where
  owner : Option AgentId
  overlay : Overlay
  activeSnap : AgentId → Option CtrSnap
  activeSlice : AgentId → (CtrId → Bool)

/-- Safety invariant for a mutex-protected warm compiler overlay. -/
def OverlayMutexInv (st : OverlayMutexState) : Prop :=
  ∀ a s, st.activeSnap a = some s →
    st.owner = some a ∧
    (∀ c, st.activeSlice a c = true → st.overlay c = some (s c))

/-- Acquiring the overlay mutex when `owner = none` preserves `OverlayMutexInv`. -/
theorem acquire_preserves_mutex
    (st : OverlayMutexState) (a : AgentId) (snap : CtrSnap) (inSlice : CtrId → Bool)
    (hInv : OverlayMutexInv st)
    (hFree : st.owner = none) :
    let st' : OverlayMutexState := {
      owner := some a
      overlay := syncOverlay snap inSlice
      activeSnap := fun x => if x = a then some snap else st.activeSnap x
      activeSlice := fun x => if x = a then inSlice else st.activeSlice x
    }
    OverlayMutexInv st' := by
  intro st' x s hx
  by_cases hxa : x = a
  · subst hxa
    have hs : snap = s := by
      simpa [st'] using hx
    subst hs
    refine ⟨rfl, ?_⟩
    intro c hc
    have hc' : inSlice c = true := by simpa [st'] using hc
    simp [st', syncOverlay, hc']
  · have hxOld : st.activeSnap x = some s := by
      simpa [st', hxa] using hx
    have hOwner := (hInv x s hxOld).1
    rw [hFree] at hOwner
    cases hOwner

/-- **Theorem 3 (No Torn Overlay Reads Under Mutual Exclusion):**
    While agent `a` holds the overlay lock and is validating `snap`, `st.overlay` matches
    `snap` identically on every container in `a`'s slice (cannot be torn by another agent). -/
theorem locked_overlay_no_torn_read
    (st : OverlayMutexState) (a : AgentId) (snap : CtrSnap)
    (hInv : OverlayMutexInv st)
    (hActive : st.activeSnap a = some snap) :
    ∀ c, st.activeSlice a c = true → st.overlay c = some (snap c) :=
  (hInv a snap hActive).2

/-- Outcome of invoking an external compiler subprocess (`tsgo`). -/
structure CompilerRun where
  exitZero : Bool
  hasConfigOrGlobalErr : Bool
  sawAnyFileDiag : Bool
  targetFileErrors : Nat

/-- Fail-closed diagnostic acceptance predicate matching `validateScopedTsgo`. -/
def failClosedAccepted (r : CompilerRun) : Bool :=
  if r.exitZero then true
  else if r.hasConfigOrGlobalErr then false
  else if !r.sawAnyFileDiag then false
  else r.targetFileErrors == 0

/-- **Theorem 4 (Fail-Closed Compiler Synchronization):**
    (a) Any config/global compiler error (e.g., `TS5102` in `tsconfig.sace.json`) on non-zero
        exit strictly forces rejection (`failClosedAccepted = false`).
    (b) Any non-zero exit with unrecognized output (`sawAnyFileDiag = false`) strictly rejects.
    (c) Any matched error on a target file (`targetFileErrors > 0`) strictly rejects. -/
theorem compiler_fail_closed (r : CompilerRun) :
    (r.exitZero = false → r.hasConfigOrGlobalErr = true → failClosedAccepted r = false) ∧
    (r.exitZero = false → r.sawAnyFileDiag = false → failClosedAccepted r = false) ∧
    (r.exitZero = false → r.targetFileErrors > 0 → failClosedAccepted r = false) := by
  refine ⟨?_, ?_, ?_⟩
  · intro hNz hCfg
    simp [failClosedAccepted, hNz, hCfg]
  · intro hNz hNoFile
    by_cases hCfg : r.hasConfigOrGlobalErr = true
    · simp [failClosedAccepted, hNz, hCfg]
    · simp [failClosedAccepted, hNz, hCfg, hNoFile]
  · intro hNz hPos
    by_cases hCfg : r.hasConfigOrGlobalErr = true
    · simp [failClosedAccepted, hNz, hCfg]
    · by_cases hFile : r.sawAnyFileDiag = true
      · have hNe : (r.targetFileErrors == 0) = false := by
          cases h : r.targetFileErrors with
          | zero => omega
          | succ n => rfl
        simp [failClosedAccepted, hNz, hCfg, hFile, hNe]
      · simp [failClosedAccepted, hNz, hCfg, hFile]

/-- Atomic pinned export step: copies container `c` from `pinnedSnap` (ignoring `currentHead`). -/
def exportStep (pinnedSnap : CtrSnap) (written : CtrSnap) (c : CtrId) : CtrSnap :=
  fun x => if x = c then pinnedSnap c else written x

/-- **Theorem 5 (Atomic Pinned Export — No Torn Cross-Commit Disk Output):**
    Exporting any sequence of containers `cs` from a pinned snapshot `pinnedSnap` produces
    an output that agrees with `pinnedSnap` on every exported container, completely invariant
    to any concurrent commits advancing `HEAD`. -/
theorem pinned_export_atomic_snapshot
    (pinnedSnap initDisk : CtrSnap) :
    ∀ (cs : List CtrId) (c : CtrId),
      c ∈ cs →
      (cs.foldl (exportStep pinnedSnap) initDisk) c = pinnedSnap c := by
  intro cs
  induction cs generalizing initDisk with
  | nil =>
      intro c hc
      cases hc
  | cons hd tl ih =>
      intro c hc
      simp only [List.foldl_cons]
      cases List.mem_cons.mp hc with
      | inl hEq =>
          subst hEq
          -- Show `c` stays `pinnedSnap c` across remaining steps in `tl`
          have hStart : exportStep pinnedSnap initDisk c c = pinnedSnap c := by
            simp [exportStep]
          have hPres : ∀ (l : List CtrId) (w : CtrSnap),
              w c = pinnedSnap c → (l.foldl (exportStep pinnedSnap) w) c = pinnedSnap c := by
            intro l
            induction l with
            | nil => intro w hw; exact hw
            | cons x xs ihx =>
                intro w hw
                simp only [List.foldl_cons]
                apply ihx
                by_cases hxc : c = x
                · subst hxc; simp [exportStep]
                · simp [exportStep, hxc, hw]
          exact hPres tl (exportStep pinnedSnap initDisk c) hStart
      | inr hTail =>
          exact ih (exportStep pinnedSnap initDisk hd) c hTail

/-- Re-imported entries shadow their old versions in the resolver's view. An absent
    entry at a deleted path is pruned from the old context. -/
def partialLinkView {File Entry : Type} (replaced deleted : File → Bool)
    (context imported : File → Option Entry) : File → Option Entry :=
  fun file => if replaced file then imported file else if deleted file then none else context file

/-- Incremental linking matches a fresh full import when unchanged sources retain valid refs.
    The child resolver may inspect any file in its view, including files outside the batch. -/
theorem partial_link_equals_full_import {File Entry Refs : Type}
    (replaced deleted : File → Bool) (context imported target : File → Option Entry)
    (oldRefs : File → Refs) (link : (File → Option Entry) → File → Refs)
    (hPartial : ∀ file, replaced file = true → imported file = target file)
    (hDeleted : ∀ file, deleted file = true → target file = none)
    (hUnchanged : ∀ file, replaced file = false → deleted file = false →
      context file = target file)
    (hStable : ∀ file, replaced file = false → oldRefs file = link target file) :
    (fun file => if replaced file then link (partialLinkView replaced deleted context imported) file
      else oldRefs file) = link target := by
  have hView : partialLinkView replaced deleted context imported = target := by
    funext file
    cases h : replaced file with
    | false =>
        cases hd : deleted file with
        | false => simpa [partialLinkView, h, hd] using hUnchanged file h hd
        | true => simp [partialLinkView, h, hd, hDeleted file hd]
    | true => simpa [partialLinkView, h] using hPartial file h
  funext file
  cases h : replaced file with
  | false => simpa [h] using hStable file h
  | true => simp [hView]

/-- A partial import takes ownership of a container ID when it supplies a replacement.
    Otherwise only a Git deletion can remove the current owner. -/
def rewriteOwner {File : Type} (old incoming : Option File) (deleted : File → Bool) : Option File :=
  match incoming with
  | some file => some file
  | none => old.filter (fun file => !deleted file)

/-- A retained Git path keeps ownership through a sync. The collision guard supplies
    `compatible` for every accepted replacement, even if two paths share a hash. -/
theorem sync_preserves_retained_owner {File : Type} (file : File) (incoming : Option File)
    (deleted : File → Bool) (retained : deleted file = false)
    (compatible : ∀ replacement, incoming = some replacement → replacement = file) :
    rewriteOwner (some file) incoming deleted = some file := by
  cases h : incoming with
  | none => simp [rewriteOwner, retained]
  | some replacement =>
      have same := compatible replacement h
      simp [rewriteOwner, same]

end SACE.Sync
