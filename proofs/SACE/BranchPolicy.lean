import Std
namespace SACE.BranchPolicy
/-! Issue #367: Unbounded safety proof for main-first branch creation policy,
typed branch reasons, role authorization, and audit completeness. -/
inductive Role where | read | commit | admin deriving DecidableEq, Repr
inductive BranchReason where | experiment | breakingMigration | release | quarantine deriving DecidableEq, Repr
def allReasons : List BranchReason := [.experiment, .breakingMigration, .release, .quarantine]
structure BranchPolicy where
  allowAgentCreate : Bool := false
  requireReasonForAdmin : Bool := false
  allowedReasons : List BranchReason := allReasons
  deriving DecidableEq
def defaultPolicy : BranchPolicy := ⟨false, false, allReasons⟩
def canCreateBranch (p : BranchPolicy) (role : Role) (reason : Option BranchReason) : Bool :=
  match role with
  | .read => false
  | .admin =>
    if p.requireReasonForAdmin then
      match reason with | some r => decide (r ∈ p.allowedReasons) | none => false
    else
      match reason with | none => true | some r => p.allowedReasons.isEmpty || decide (r ∈ p.allowedReasons)
  | .commit =>
    if p.allowAgentCreate then
      match reason with | some r => decide (r ∈ p.allowedReasons) | none => false
    else false
structure AuditRecord where
  creatorRole : Role
  reason : Option BranchReason
  policyAtCreation : BranchPolicy
structure State (B : Type) where
  branches : B → Bool
  audit : B → Option AuditRecord
  policy : BranchPolicy
  allowAgentEverEnabled : Bool
def initState {B : Type} [DecidableEq B] (main : B) : State B :=
  ⟨fun b => decide (b = main), fun _ => none, defaultPolicy, false⟩
inductive Step {B : Type} [DecidableEq B] (main : B) : State B → State B → Prop where
  | createBranch (s : State B) (role : Role) (name : B) (reason : Option BranchReason)
      (hNotMain : name ≠ main) (hFresh : s.branches name = false)
      (hAuth : canCreateBranch s.policy role reason = true) :
      Step main s { s with
        branches := fun b => if b = name then true else s.branches b,
        audit := fun b => if b = name then some ⟨role, reason, s.policy⟩ else s.audit b }
  | deleteBranch (s : State B) (name : B) (hNotMain : name ≠ main) (hExists : s.branches name = true) :
      Step main s { s with
        branches := fun b => if b = name then false else s.branches b,
        audit := fun b => if b = name then none else s.audit b }
  | updatePolicy (s : State B) (role : Role) (newPolicy : BranchPolicy) (hAdmin : role = .admin) :
      Step main s { s with
        policy := newPolicy,
        allowAgentEverEnabled := s.allowAgentEverEnabled || newPolicy.allowAgentCreate }
inductive Reachable {B : Type} [DecidableEq B] (main : B) : State B → Prop where
  | init : Reachable main (initState main)
  | step {s s' : State B} : Reachable main s → Step main s s' → Reachable main s'

def InvMainProtected {B : Type} (main : B) (s : State B) : Prop := s.branches main = true
def InvAuditComplete {B : Type} (main : B) (s : State B) : Prop :=
  ∀ b, (s.audit b).isSome = true ↔ (s.branches b = true ∧ b ≠ main)
def InvNoDefaultAgentBranch {B : Type} (s : State B) : Prop :=
  s.allowAgentEverEnabled = false → ∀ b rec, s.audit b = some rec → rec.creatorRole ≠ .commit
def InvAgentBranchHasAllowedReason {B : Type} (s : State B) : Prop :=
  ∀ b rec, s.audit b = some rec → rec.creatorRole = .commit →
    ∃ r, rec.reason = some r ∧ r ∈ rec.policyAtCreation.allowedReasons
def InvReadNeverCreates {B : Type} (s : State B) : Prop :=
  ∀ b rec, s.audit b = some rec → rec.creatorRole ≠ .read
def InvAdminReasonWhenRequired {B : Type} (s : State B) : Prop :=
  ∀ b rec, s.audit b = some rec → rec.creatorRole = .admin →
    rec.policyAtCreation.requireReasonForAdmin = true →
    ∃ r, rec.reason = some r ∧ r ∈ rec.policyAtCreation.allowedReasons
def InvFlagSound {B : Type} (s : State B) : Prop :=
  s.allowAgentEverEnabled = false → s.policy.allowAgentCreate = false
def AllInvariants {B : Type} (main : B) (s : State B) : Prop :=
  InvMainProtected main s ∧ InvAuditComplete main s ∧ InvNoDefaultAgentBranch s ∧
  InvAgentBranchHasAllowedReason s ∧ InvReadNeverCreates s ∧ InvAdminReasonWhenRequired s ∧
  InvFlagSound s

theorem read_always_denied (p : BranchPolicy) (reason : Option BranchReason) :
    canCreateBranch p .read reason = false := rfl
theorem commit_denied_when_disabled (p : BranchPolicy) (reason : Option BranchReason)
    (h : p.allowAgentCreate = false) : canCreateBranch p .commit reason = false := by simp [canCreateBranch, h]
theorem commit_denied_under_default_policy (reason : Option BranchReason) :
    canCreateBranch defaultPolicy .commit reason = false := rfl
theorem admin_default_allows_none : canCreateBranch defaultPolicy .admin none = true := rfl
theorem admin_empty_allowed_reasons_not_required (p : BranchPolicy) (r : BranchReason)
    (hNoReq : p.requireReasonForAdmin = false) (hEmpty : p.allowedReasons = []) :
    canCreateBranch p .admin (some r) = true := by simp [canCreateBranch, hNoReq, hEmpty]
theorem commit_auth_implies_enabled_and_reason (p : BranchPolicy) (reason : Option BranchReason)
    (h : canCreateBranch p .commit reason = true) :
    p.allowAgentCreate = true ∧ ∃ r, reason = some r ∧ r ∈ p.allowedReasons := by
  unfold canCreateBranch at h; cases hEn : p.allowAgentCreate
  · simp [hEn] at h
  · cases reason with | none => simp [hEn] at h | some r => simp [hEn] at h; exact ⟨rfl, r, rfl, h⟩
theorem admin_required_reason_sound (p : BranchPolicy) (reason : Option BranchReason)
    (hReq : p.requireReasonForAdmin = true) (h : canCreateBranch p .admin reason = true) :
    ∃ r, reason = some r ∧ r ∈ p.allowedReasons := by
  unfold canCreateBranch at h; cases reason with
  | none => simp [hReq] at h | some r => simp [hReq] at h; exact ⟨r, rfl, h⟩
private theorem audit_delete_some {B : Type} [DecidableEq B] {m : B → Option AuditRecord} {name b : B} {rec : AuditRecord}
    (h : (if b = name then none else m b) = some rec) : m b = some rec := by
  split at h; · cases h
  · exact h

theorem init_invariants {B : Type} [DecidableEq B] (main : B) : AllInvariants main (initState main) :=
  ⟨(by simp [InvMainProtected, initState]), (fun _ => by simp [initState]),
   (fun _ _ _ h => nomatch h), (fun _ _ h => nomatch h),
   (fun _ _ h => nomatch h), (fun _ _ h => nomatch h), (fun _ => rfl)⟩

theorem step_preserves_invariants {B : Type} [DecidableEq B] (main : B) {s s' : State B}
    (hInv : AllInvariants main s) (hStep : Step main s s') : AllInvariants main s' := by
  obtain ⟨hMain, hAudit, hNoAgent, hAgentReason, hNoRead, hAdminReq, hFlag⟩ := hInv
  cases hStep with
  | createBranch role name reason hNotMain _ hAuth =>
    refine ⟨by simp [InvMainProtected, hNotMain.symm]; exact hMain, ?_, ?_, ?_, ?_, ?_, hFlag⟩
    · intro b; by_cases hEq : b = name
      · subst hEq; simp [hNotMain]
      · simp [hEq]; exact hAudit b
    · intro hDis b rec hRec; by_cases hEq : b = name
      · subst hEq; simp only [↓reduceIte] at hRec; injection hRec with hR; subst hR; intro hC; subst hC
        have hEn := (commit_auth_implies_enabled_and_reason s.policy reason hAuth).1
        rw [hFlag hDis] at hEn; cases hEn
      · simp only [hEq, ↓reduceIte] at hRec; exact hNoAgent hDis b rec hRec
    · intro b rec hRec hC; by_cases hEq : b = name
      · subst hEq; simp only [↓reduceIte] at hRec; injection hRec with hR; subst hR
        dsimp only at hC ⊢; subst hC; exact (commit_auth_implies_enabled_and_reason s.policy reason hAuth).2
      · simp only [hEq, ↓reduceIte] at hRec; exact hAgentReason b rec hRec hC
    · intro b rec hRec; by_cases hEq : b = name
      · subst hEq; simp only [↓reduceIte] at hRec; injection hRec with hR; subst hR
        intro hRd; subst hRd; simp [canCreateBranch] at hAuth
      · simp only [hEq, ↓reduceIte] at hRec; exact hNoRead b rec hRec
    · intro b rec hRec hAdm hReq; by_cases hEq : b = name
      · subst hEq; simp only [↓reduceIte] at hRec; injection hRec with hR; subst hR
        dsimp only at hAdm hReq ⊢; subst hAdm; exact admin_required_reason_sound s.policy reason hReq hAuth
      · simp only [hEq, ↓reduceIte] at hRec; exact hAdminReq b rec hRec hAdm hReq
  | deleteBranch name hNotMain _ =>
    refine ⟨by simp [InvMainProtected, hNotMain.symm]; exact hMain, ?_,
      fun hDis b rec hRec => hNoAgent hDis b rec (audit_delete_some hRec),
      fun b rec hRec hC => hAgentReason b rec (audit_delete_some hRec) hC,
      fun b rec hRec => hNoRead b rec (audit_delete_some hRec),
      fun b rec hRec hAdm hReq => hAdminReq b rec (audit_delete_some hRec) hAdm hReq, hFlag⟩
    intro b; by_cases hEq : b = name; · subst hEq; simp
    · simp [hEq]; exact hAudit b
  | updatePolicy _ newPolicy _ =>
    refine ⟨hMain, hAudit, ?_, hAgentReason, hNoRead, hAdminReq, ?_⟩
    · intro hDis; exact hNoAgent (Bool.or_eq_false_iff.mp hDis).1
    · intro hDis; exact (Bool.or_eq_false_iff.mp hDis).2
theorem reachable_invariants {B : Type} [DecidableEq B] (main : B) {s : State B}
    (h : Reachable main s) : AllInvariants main s := by
  induction h with | init => exact init_invariants main | step _ hStep ih => exact step_preserves_invariants main ih hStep
end SACE.BranchPolicy
