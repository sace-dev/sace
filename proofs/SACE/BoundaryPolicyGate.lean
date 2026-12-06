import Std
/-! # SACE.BoundaryPolicyGate — unbounded architectural boundary rules (#29)
Proves `allow_only` and `seal_inbound_to` safety (including `exclude` exemptions)
across arbitrary paths, targets, rule lists, snapshots, and commit/rebase/merge histories. -/
namespace SACE.BoundaryPolicyGate

structure AllowOnlyRule (Path Target : Type) where
  fromPaths : Path → Bool
  excludePaths : Path → Bool
  allowedTargets : Target → Bool

structure SealInboundRule (Path Target : Type) where
  sealedTargets : Target → Bool
  allowedCallers : Path → Bool
  excludePaths : Path → Bool

structure BoundaryPolicy (Path Target : Type) where
  allowOnly : List (AllowOnlyRule Path Target)
  sealInbound : List (SealInboundRule Path Target)

structure Entry (Path Target : Type) where
  path : Path
  imports : List Target

abbrev Snapshot (Key Path Target : Type) := Key → Option (Entry Path Target)
structure Tx (Key Path Target : Type) where
  base : Snapshot Key Path Target
  candidate : Snapshot Key Path Target → Option (Snapshot Key Path Target)
structure Landing (Key Path Target : Type) where
  policy : BoundaryPolicy Path Target
  before : Snapshot Key Path Target
  after : Snapshot Key Path Target

def allowOnlyApplies (rule : AllowOnlyRule Path Target) (path : Path) : Bool :=
  rule.fromPaths path && !rule.excludePaths path
def allowOnlySatisfied (policy : BoundaryPolicy Path Target) (entry : Entry Path Target) : Prop :=
  ∀ rule ∈ policy.allowOnly, allowOnlyApplies rule entry.path = true →
    ∀ dep ∈ entry.imports, rule.allowedTargets dep = true
def sealInboundSatisfied (policy : BoundaryPolicy Path Target) (entry : Entry Path Target) : Prop :=
  ∀ rule ∈ policy.sealInbound, ∀ dep ∈ entry.imports, rule.sealedTargets dep = true →
    rule.allowedCallers entry.path = true ∨ rule.excludePaths entry.path = true
def entrySafe (policy : BoundaryPolicy Path Target) (entry : Option (Entry Path Target)) : Prop :=
  match entry with
  | none => True
  | some live => allowOnlySatisfied policy live ∧ sealInboundSatisfied policy live
def boundaryGate (policy : BoundaryPolicy Path Target) (before after : Snapshot Key Path Target) : Prop :=
  ∀ id, before id ≠ after id → entrySafe policy (after id)

theorem allow_only_exclude_exempts (rule : AllowOnlyRule Path Target) (path : Path)
    (excluded : rule.excludePaths path = true) : allowOnlyApplies rule path = false := by
  simp [allowOnlyApplies, excluded]
theorem allow_only_rejects_unlisted_target (policy : BoundaryPolicy Path Target)
    (entry : Entry Path Target) (safe : entrySafe policy (some entry))
    {rule : AllowOnlyRule Path Target} (member : rule ∈ policy.allowOnly)
    (inScope : rule.fromPaths entry.path = true) (notExcluded : rule.excludePaths entry.path = false)
    {dep : Target} (imported : dep ∈ entry.imports) : rule.allowedTargets dep = true :=
  safe.1 rule member (by simp [allowOnlyApplies, inScope, notExcluded]) dep imported
theorem seal_inbound_restricts_callers (policy : BoundaryPolicy Path Target)
    (entry : Entry Path Target) (safe : entrySafe policy (some entry))
    {rule : SealInboundRule Path Target} (member : rule ∈ policy.sealInbound)
    {dep : Target} (imported : dep ∈ entry.imports) (sealed : rule.sealedTargets dep = true) :
    rule.allowedCallers entry.path = true ∨ rule.excludePaths entry.path = true :=
  safe.2 rule member dep imported sealed
theorem tightening_policy_preserves_safety (base ext : BoundaryPolicy Path Target)
    (hAllow : ∀ r ∈ base.allowOnly, r ∈ ext.allowOnly)
    (hSeal : ∀ r ∈ base.sealInbound, r ∈ ext.sealInbound)
    (entry : Option (Entry Path Target)) (safe : entrySafe ext entry) : entrySafe base entry := by
  cases entry with
  | none => trivial
  | some live => exact ⟨fun r hr => safe.1 r (hAllow r hr), fun r hr => safe.2 r (hSeal r hr)⟩

def rebase (tx : Tx Key Path Target) (head : Snapshot Key Path Target) : Tx Key Path Target :=
  { tx with base := head }
noncomputable def commit (policy : BoundaryPolicy Path Target) (head : Snapshot Key Path Target)
    (tx : Tx Key Path Target) : Option (Snapshot Key Path Target) := by
  classical
  exact (tx.candidate head).filter (fun after => decide (boundaryGate policy head after))
private theorem commit_success (policy : BoundaryPolicy Path Target) (head : Snapshot Key Path Target)
    (tx : Tx Key Path Target) (after : Snapshot Key Path Target)
    (published : commit policy head tx = some after) :
    tx.candidate head = some after ∧ boundaryGate policy head after := by
  classical
  cases cand : tx.candidate head with
  | none => simp [commit, cand] at published
  | some next => simpa [commit, cand] using published
theorem commit_preserves_boundary_gate (policy : BoundaryPolicy Path Target)
    (head : Snapshot Key Path Target) (tx : Tx Key Path Target) (after : Snapshot Key Path Target)
    (published : commit policy head tx = some after) : boundaryGate policy head after :=
  (commit_success policy head tx after published).2
theorem rebase_preserves_boundary_gate (policy : BoundaryPolicy Path Target)
    (head : Snapshot Key Path Target) (tx : Tx Key Path Target) (after : Snapshot Key Path Target)
    (published : commit policy head (rebase tx head) = some after) : boundaryGate policy head after :=
  (commit_success policy head (rebase tx head) after published).2
noncomputable def mergePublish (policy : BoundaryPolicy Path Target) (head : Snapshot Key Path Target)
    (merged : Snapshot Key Path Target) : Option (Snapshot Key Path Target) :=
  commit policy head { base := head, candidate := fun _ => some merged }
theorem merge_preserves_boundary_gate (policy : BoundaryPolicy Path Target)
    (head merged after : Snapshot Key Path Target)
    (published : mergePublish policy head merged = some after) :
    after = merged ∧ boundaryGate policy head after := by
  have h := commit_success policy head { base := head, candidate := fun _ => some merged } after published
  exact ⟨(Option.some.inj h.1).symm, h.2⟩

inductive History (initial : Snapshot Key Path Target) :
    Snapshot Key Path Target → List (Landing Key Path Target) → Prop where
  | empty : History initial initial []
  | publish {head trace} (prev : History initial head trace) (policy : BoundaryPolicy Path Target)
      (tx : Tx Key Path Target) (after : Snapshot Key Path Target) (ok : commit policy head tx = some after) :
      History initial after (⟨policy, head, after⟩ :: trace)
  | merge {head trace} (prev : History initial head trace) (policy : BoundaryPolicy Path Target)
      (merged after : Snapshot Key Path Target) (ok : mergePublish policy head merged = some after) :
      History initial after (⟨policy, head, after⟩ :: trace)

theorem history_landings_respect_boundaries {initial head : Snapshot Key Path Target}
    {trace : List (Landing Key Path Target)} (history : History initial head trace) :
    ∀ landing ∈ trace, boundaryGate landing.policy landing.before landing.after := by
  induction history with
  | empty => simp
  | publish _ policy tx after ok ih =>
    intro l m; rcases List.mem_cons.mp m with rfl | e; exact commit_preserves_boundary_gate policy _ tx after ok; exact ih l e
  | merge _ policy merged after ok ih =>
    intro l m; rcases List.mem_cons.mp m with rfl | e; exact (merge_preserves_boundary_gate policy _ merged after ok).2; exact ih l e

private theorem step_preserves_safe {policy : BoundaryPolicy Path Target}
    {before after : Snapshot Key Path Target} (prev : ∀ id, entrySafe policy (before id))
    (gated : boundaryGate policy before after) : ∀ id, entrySafe policy (after id) := by
  intro id; by_cases eq : before id = after id
  · exact eq ▸ prev id
  · exact gated id eq

theorem history_all_live_entries_safe {policy : BoundaryPolicy Path Target}
    {initial head : Snapshot Key Path Target} {trace : List (Landing Key Path Target)}
    (history : History initial head trace) (initSafe : ∀ id, entrySafe policy (initial id))
    (fixedPolicy : ∀ landing ∈ trace, landing.policy = policy) : ∀ id, entrySafe policy (head id) := by
  induction history with
  | empty => exact initSafe
  | publish _ p tx after ok ih =>
    have hp := fixedPolicy _ (List.mem_cons_self ..)
    exact step_preserves_safe (ih (fun l hl => fixedPolicy l (List.mem_cons_of_mem _ hl)))
      (hp ▸ commit_preserves_boundary_gate p _ tx after ok)
  | merge _ p merged after ok ih =>
    have hp := fixedPolicy _ (List.mem_cons_self ..)
    exact step_preserves_safe (ih (fun l hl => fixedPolicy l (List.mem_cons_of_mem _ hl)))
      (hp ▸ (merge_preserves_boundary_gate p _ merged after ok).2)
end SACE.BoundaryPolicyGate
