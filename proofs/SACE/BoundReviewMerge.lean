import Std
namespace SACE.BoundReviewMerge
/-! Issue #25: Unbounded safety proof for protected-branch `propose_merge` / `approve_merge`
and cryptographically bound `ReviewPacket` verification (`HeadMoved` / `StaleReview`). -/

structure RepoState (C P : Type) where
  mainHead : C
  sourceHead : C
  policyDigest : P

structure ReviewPacket (C P D : Type) where
  targetHead : C
  sourceHead : C
  policyDigest : P
  packetDigest : D

structure Caller where
  isAdmin : Bool

abbrev DigestFn (C P D : Type) := C → C → P → D
def InjectiveDigest (hash : DigestFn C P D) : Prop :=
  ∀ t₁ s₁ p₁ t₂ s₂ p₂, hash t₁ s₁ p₁ = hash t₂ s₂ p₂ → t₁ = t₂ ∧ s₁ = s₂ ∧ p₁ = p₂
def proposeMerge (hash : DigestFn C P D) (st : RepoState C P) : ReviewPacket C P D :=
  ⟨st.mainHead, st.sourceHead, st.policyDigest, hash st.mainHead st.sourceHead st.policyDigest⟩
theorem digest_binding_exact (hash : DigestFn C P D) (inj : InjectiveDigest hash)
    (st₀ st₁ : RepoState C P) :
    (proposeMerge hash st₀).packetDigest = hash st₁.mainHead st₁.sourceHead st₁.policyDigest ↔
      st₀.mainHead = st₁.mainHead ∧ st₀.sourceHead = st₁.sourceHead ∧ st₀.policyDigest = st₁.policyDigest :=
  ⟨fun h => inj _ _ _ _ _ _ h, fun ⟨ht, hs, hp⟩ => by simp [proposeMerge, ht, hs, hp]⟩

inductive MergeError where | directWriteDenied | unauthorized | headMoved | staleReview
  deriving DecidableEq
def directWriteProtected (_nextMain : C) : Except MergeError C := .error .directWriteDenied

def approveMerge [DecidableEq C] [DecidableEq P] [DecidableEq D]
    (hash : DigestFn C P D) (st : RepoState C P) (caller : Caller)
    (packet : ReviewPacket C P D) (mergedCommit : C) : Except MergeError C :=
  if !caller.isAdmin then .error .unauthorized
  else if packet.targetHead ≠ st.mainHead then .error .headMoved
  else if packet.sourceHead ≠ st.sourceHead ∨ packet.policyDigest ≠ st.policyDigest ∨
          packet.packetDigest ≠ hash st.mainHead st.sourceHead st.policyDigest then .error .staleReview
  else .ok mergedCommit

inductive LandingKind where | directWrite | approvedMerge deriving DecidableEq
structure Landing (C P D : Type) where
  kind : LandingKind
  caller : Caller
  beforeState : RepoState C P
  packet : ReviewPacket C P D
  newMainHead : C

def ValidLanding (hash : DigestFn C P D) (l : Landing C P D) : Prop :=
  l.kind = .approvedMerge ∧ l.caller.isAdmin = true ∧
  l.packet.targetHead = l.beforeState.mainHead ∧ l.packet.sourceHead = l.beforeState.sourceHead ∧
  l.packet.policyDigest = l.beforeState.policyDigest ∧
  l.packet.packetDigest = hash l.beforeState.mainHead l.beforeState.sourceHead l.beforeState.policyDigest

def ProtectedBranchSafety (hash : DigestFn C P D) (trace : List (Landing C P D)) : Prop :=
  ∀ l ∈ trace, ValidLanding hash l

section Verification
variable {C P D : Type} [DecidableEq C] [DecidableEq P] [DecidableEq D]
variable (hash : DigestFn C P D)

theorem approve_merge_rejects_non_admin (st : RepoState C P) (caller : Caller)
    (packet : ReviewPacket C P D) (nextMain : C) (nonAdmin : caller.isAdmin = false) :
    approveMerge hash st caller packet nextMain = .error .unauthorized := by
  simp [approveMerge, nonAdmin]

theorem approve_merge_rejects_head_moved (st : RepoState C P) (caller : Caller)
    (packet : ReviewPacket C P D) (nextMain : C)
    (admin : caller.isAdmin = true) (moved : packet.targetHead ≠ st.mainHead) :
    approveMerge hash st caller packet nextMain = .error .headMoved := by
  simp [approveMerge, admin, moved]

theorem approve_merge_rejects_stale_review (st : RepoState C P) (caller : Caller)
    (packet : ReviewPacket C P D) (nextMain : C)
    (admin : caller.isAdmin = true) (sameTarget : packet.targetHead = st.mainHead)
    (drifted : packet.sourceHead ≠ st.sourceHead ∨ packet.policyDigest ≠ st.policyDigest ∨
      packet.packetDigest ≠ hash st.mainHead st.sourceHead st.policyDigest) :
    approveMerge hash st caller packet nextMain = .error .staleReview := by
  simp [approveMerge, admin, sameTarget, drifted]

theorem approve_merge_sound (st : RepoState C P) (caller : Caller)
    (packet : ReviewPacket C P D) (nextMain : C)
    (accepted : approveMerge hash st caller packet nextMain = .ok nextMain) :
    ValidLanding hash ⟨.approvedMerge, caller, st, packet, nextMain⟩ := by
  unfold approveMerge at accepted
  by_cases hA : caller.isAdmin = true
  · by_cases hT : packet.targetHead = st.mainHead
    · by_cases hS : packet.sourceHead = st.sourceHead
      · by_cases hP : packet.policyDigest = st.policyDigest
        · by_cases hD : packet.packetDigest = hash st.mainHead st.sourceHead st.policyDigest
          · exact ⟨rfl, hA, hT, hS, hP, hD⟩
          · simp [hA, hT, hS, hP, hD] at accepted
        · simp [hA, hT, hS, hP] at accepted
      · simp [hA, hT, hS] at accepted
    · simp [hA, hT] at accepted
  · have hF : caller.isAdmin = false := Bool.eq_false_iff.mpr hA
    simp [hF] at accepted

theorem approve_merge_rejects_replay (st : RepoState C P) (caller : Caller)
    (packet : ReviewPacket C P D) (nextMain replayMain : C) (fresh : nextMain ≠ st.mainHead)
    (accepted : approveMerge hash st caller packet nextMain = .ok nextMain) :
    approveMerge hash { st with mainHead := nextMain } caller packet replayMain = .error .headMoved := by
  have ⟨_, hAdmin, hTarget, _, _, _⟩ := approve_merge_sound hash st caller packet nextMain accepted
  exact approve_merge_rejects_head_moved hash { st with mainHead := nextMain } caller packet
    replayMain hAdmin (by rw [hTarget]; exact fresh.symm)

theorem approve_merge_preserves_safety (st : RepoState C P) (caller : Caller)
    (packet : ReviewPacket C P D) (nextMain : C) (trace : List (Landing C P D))
    (safe : ProtectedBranchSafety hash trace)
    (accepted : approveMerge hash st caller packet nextMain = .ok nextMain) :
    ProtectedBranchSafety hash (⟨.approvedMerge, caller, st, packet, nextMain⟩ :: trace) := by
  intro l mem
  rcases List.mem_cons.mp mem with rfl | earlier
  · exact approve_merge_sound hash st caller packet nextMain accepted
  · exact safe l earlier

inductive History (initial : RepoState C P) :
    RepoState C P → List (Landing C P D) → Prop where
  | empty : History initial initial []
  | driftSource {st trace} (_ : History initial st trace) (nextSource : C) :
      History initial { st with sourceHead := nextSource } trace
  | driftPolicy {st trace} (_ : History initial st trace) (nextPolicy : P) :
      History initial { st with policyDigest := nextPolicy } trace
  | directWriteRejected {st trace} (_ : History initial st trace) (nextMain : C)
      (_ : directWriteProtected nextMain = .error .directWriteDenied) : History initial st trace
  | approveRejected {st trace} (_ : History initial st trace) (caller : Caller)
      (packet : ReviewPacket C P D) (nextMain : C) (err : MergeError)
      (_ : approveMerge hash st caller packet nextMain = .error err) : History initial st trace
  | approve {st trace} (_ : History initial st trace) (caller : Caller)
      (packet : ReviewPacket C P D) (nextMain : C)
      (_ : approveMerge hash st caller packet nextMain = .ok nextMain) :
      History initial { st with mainHead := nextMain } (⟨.approvedMerge, caller, st, packet, nextMain⟩ :: trace)

/-- Unbounded inductive safety: every landing in any reachable history is an admin-approved merge
    whose bound `ReviewPacket` matched live `(main, source, policy)`. -/
theorem history_preserves_protected_branch_safety {initial current : RepoState C P}
    {trace : List (Landing C P D)} (history : History hash initial current trace) :
    ProtectedBranchSafety hash trace := by
  induction history with
  | empty => intro _ h; cases h
  | driftSource _ _ ih | driftPolicy _ _ ih | directWriteRejected _ _ _ ih
  | approveRejected _ _ _ _ _ _ ih => exact ih
  | approve _ caller packet nextMain accepted ih =>
    exact approve_merge_preserves_safety hash _ caller packet nextMain _ ih accepted
end Verification
end SACE.BoundReviewMerge
