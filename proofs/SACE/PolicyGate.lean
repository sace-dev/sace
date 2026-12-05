import Std

/-!
# SACE.PolicyGate — repository policy for staged and published changes (#202)

Paths and rule identifiers are arbitrary types. Scope predicates model the
results of matching normalized paths against configured globs. Entries carry
the test classification and matched import/pattern rules for that version of
a symbol or container. The gate compares the effective before/after entries,
so moving a symbol checks both endpoints and can introduce a newly applicable
content rule. Matching paths and extracting these facts are adapter inputs.

Publication checks the candidate against current HEAD. The proof covers all
identifiers and arbitrarily long histories, including candidates recomputed
after a concurrent commit or a rebase, and merges (`merge_branches`, #212):
a merged snapshot, caller resolutions included, is published only through the
same gate under the merging caller's scope.

The content rules match `crates/sace-engine/src/policy.rs` (and
`models/policy_gate.qnt`): forbidden imports and patterns are denied on every
live result (no grandfathering), test weakening is judged against an existing
test, and deleting a restricted kind is waived only for an admin holding the
protected grant.
-/

namespace SACE.PolicyGate

structure CallerPolicyScope (Path : Type) where
  isAdmin : Bool
  allowProtected : Bool
  allowPaths : Option (Path → Bool)
  denyPaths : Path → Bool

structure RepoPolicy (Path : Type) where
  protectedPaths : Path → Bool
  denyDeleteTest : Bool
  denyTestWeakening : Bool

structure Entry (Path Rule : Type) where
  path : Path
  isTest : Bool
  weakened : Bool
  forbiddenImport : Rule → Prop
  forbiddenPattern : Rule → Prop

def pathAllowed (scope : CallerPolicyScope Path) (policy : RepoPolicy Path)
    (path : Path) : Bool :=
  !scope.denyPaths path &&
    (scope.allowPaths.map (fun ruleApplies => ruleApplies path)).getD true &&
    (!policy.protectedPaths path || scope.isAdmin || scope.allowProtected)

theorem deny_overrides_allow (scope : CallerPolicyScope Path) (policy : RepoPolicy Path)
    (path : Path) (denied : scope.denyPaths path = true) :
    pathAllowed scope policy path = false := by
  simp [pathAllowed, denied]

theorem protected_requires_privilege (scope : CallerPolicyScope Path)
    (policy : RepoPolicy Path) (path : Path) (protectedPath : policy.protectedPaths path = true)
    (accepted : pathAllowed scope policy path = true) :
    scope.isAdmin = true ∨ scope.allowProtected = true := by
  simp [pathAllowed, protectedPath] at accepted
  exact accepted.2

def isTest (entry : Option (Entry Path Rule)) : Bool :=
  (entry.map Entry.isTest).getD false

def weakened (entry : Option (Entry Path Rule)) : Bool :=
  (entry.map Entry.weakened).getD false

def ruleApplies (ruleMatches : Entry Path Rule → Rule → Prop)
    (entry : Option (Entry Path Rule)) (rule : Rule) : Prop :=
  entry.elim False (fun value => ruleMatches value rule)

def allowsChange (scope : CallerPolicyScope Path) (policy : RepoPolicy Path)
    (before after : Option (Entry Path Rule)) : Prop :=
  (∀ old, before = some old → pathAllowed scope policy old.path = true) ∧
  (∀ new, after = some new → pathAllowed scope policy new.path = true) ∧
  (policy.denyDeleteTest = true → isTest before = true →
    ¬ (scope.isAdmin = true ∧ scope.allowProtected = true) → after ≠ none) ∧
  (policy.denyTestWeakening = true → before ≠ none → weakened after = true →
    weakened before = true) ∧
  (∀ rule, ¬ ruleApplies Entry.forbiddenImport after rule) ∧
  (∀ rule, ¬ ruleApplies Entry.forbiddenPattern after rule)

/-- Forbidden content is never grandfathered: an accepted change never yields an entry that
    matches a forbidden import or pattern rule, whatever the entry held before. -/
theorem accepted_change_has_no_forbidden_content (scope : CallerPolicyScope Path)
    (policy : RepoPolicy Path) (before : Option (Entry Path Rule)) (new : Entry Path Rule)
    (accepted : allowsChange scope policy before (some new)) (rule : Rule) :
    ¬ new.forbiddenImport rule ∧ ¬ new.forbiddenPattern rule :=
  ⟨accepted.2.2.2.2.1 rule, accepted.2.2.2.2.2 rule⟩

/-- Only an admin with the protected grant may delete a test under `denyDeleteTest`. -/
theorem test_delete_requires_privileged_admin (scope : CallerPolicyScope Path)
    (policy : RepoPolicy Path) (old : Entry Path Rule) (deny : policy.denyDeleteTest = true)
    (test : old.isTest = true) (accepted : allowsChange scope policy (some old) none) :
    scope.isAdmin = true ∧ scope.allowProtected = true := by
  by_cases privileged : scope.isAdmin = true ∧ scope.allowProtected = true
  · exact privileged
  · exact absurd rfl (accepted.2.2.1 deny (by simp [isTest, test]) privileged)

abbrev Snapshot (Key Path Rule : Type) := Key → Option (Entry Path Rule)

/-- Any changed identifier is checked against both its current and proposed entry. -/
def gate (scope : CallerPolicyScope Path) (policy : RepoPolicy Path)
    (before after : Snapshot Key Path Rule) : Prop :=
  ∀ id, before id ≠ after id → allowsChange scope policy (before id) (after id)

structure Tx (Key Path Rule : Type) where
  scope : CallerPolicyScope Path
  base : Snapshot Key Path Rule
  candidate : Snapshot Key Path Rule → Option (Snapshot Key Path Rule)

def stageAllowed (policy : RepoPolicy Path) (tx : Tx Key Path Rule) : Prop :=
  ∃ after, tx.candidate tx.base = some after ∧ gate tx.scope policy tx.base after

def rebase (tx : Tx Key Path Rule) (head : Snapshot Key Path Rule) : Tx Key Path Rule :=
  { tx with base := head }

/-- A conflict yields no candidate. A usable candidate still needs a current policy check. -/
noncomputable def commit (policy : RepoPolicy Path) (head : Snapshot Key Path Rule)
    (tx : Tx Key Path Rule) : Option (Snapshot Key Path Rule) := by
  classical
  exact (tx.candidate head).filter (fun after => decide (gate tx.scope policy head after))

private theorem commit_success (policy : RepoPolicy Path) (head : Snapshot Key Path Rule)
    (tx : Tx Key Path Rule) (after : Snapshot Key Path Rule)
    (published : commit policy head tx = some after) :
    tx.candidate head = some after ∧ gate tx.scope policy head after := by
  classical
  cases candidate : tx.candidate head with
  | none => simp [commit, candidate] at published
  | some next => simpa [commit, candidate] using published

theorem no_policy_violation_after_commit (policy : RepoPolicy Path)
    (head : Snapshot Key Path Rule) (tx : Tx Key Path Rule) (after : Snapshot Key Path Rule)
    (published : commit policy head tx = some after) :
    gate tx.scope policy head after :=
  (commit_success policy head tx after published).2

/-- A previously approved transaction cannot publish a disallowed rebased candidate. -/
theorem rebase_preserves_policy_gate (policy : RepoPolicy Path) (head : Snapshot Key Path Rule)
    (tx : Tx Key Path Rule) (after : Snapshot Key Path Rule)
    (published : commit policy head (rebase tx head) = some after) :
    stageAllowed policy (rebase tx head) :=
  ⟨after, commit_success policy head (rebase tx head) after published⟩

/-- `merge_branches` (#212): the merged snapshot (clean, or with caller-supplied conflict
    resolutions) is published by the mandatory policy context exactly like a commit whose
    candidate is that snapshot, checked against current HEAD. -/
noncomputable def mergePublish (policy : RepoPolicy Path) (head : Snapshot Key Path Rule)
    (scope : CallerPolicyScope Path) (merged : Snapshot Key Path Rule) :
    Option (Snapshot Key Path Rule) :=
  commit policy head { scope := scope, base := head, candidate := fun _ => some merged }

/-- A published merge is the merged snapshot and passed the gate under the merging caller's
    scope: no merge, resolutions included, bypasses the repository policy. -/
theorem merge_respects_policy_gate (policy : RepoPolicy Path) (head : Snapshot Key Path Rule)
    (scope : CallerPolicyScope Path) (merged after : Snapshot Key Path Rule)
    (published : mergePublish policy head scope merged = some after) :
    after = merged ∧ gate scope policy head after := by
  have h := commit_success policy head
    { scope := scope, base := head, candidate := fun _ => some merged } after published
  exact ⟨(Option.some.inj h.1).symm, h.2⟩

structure Landing (Key Path Rule : Type) where
  scope : CallerPolicyScope Path
  policy : RepoPolicy Path
  before : Snapshot Key Path Rule
  after : Snapshot Key Path Rule

inductive History (initial : Snapshot Key Path Rule) :
    Snapshot Key Path Rule → List (Landing Key Path Rule) → Prop where
  | empty : History initial initial []
  | publish {head trace} (previous : History initial head trace)
      (policy : RepoPolicy Path) (tx : Tx Key Path Rule) (after : Snapshot Key Path Rule)
      (published : commit policy head tx = some after) :
      History initial after (⟨tx.scope, policy, head, after⟩ :: trace)
  | merge {head trace} (previous : History initial head trace)
      (policy : RepoPolicy Path) (scope : CallerPolicyScope Path)
      (merged after : Snapshot Key Path Rule)
      (published : mergePublish policy head scope merged = some after) :
      History initial after (⟨scope, policy, head, after⟩ :: trace)

/-- Every publication in a history of any length was authorized against its own pre-state. -/
theorem history_has_no_policy_violation {initial head : Snapshot Key Path Rule}
    {trace : List (Landing Key Path Rule)} (history : History initial head trace) :
    ∀ landing ∈ trace, gate landing.scope landing.policy landing.before landing.after := by
  induction history with
  | empty => simp
  | publish _ policy tx after published ih =>
    intro landing member
    rcases List.mem_cons.mp member with same | earlier
    · subst landing
      exact no_policy_violation_after_commit policy _ tx after published
    · exact ih landing earlier
  | merge _ policy scope merged after published ih =>
    intro landing member
    rcases List.mem_cons.mp member with same | earlier
    · subst landing
      exact (merge_respects_policy_gate policy _ scope merged after published).2
    · exact ih landing earlier

end SACE.PolicyGate

namespace SACE.PolicyGate.AdapterRules

/-! Issue #337. Path predicates are normalized glob-match results. Codes are
arbitrary, and policy and diagnostic lists and publication histories are unbounded. -/

inductive Enforcement where
  | off | warn | error
  deriving DecidableEq

def Enforcement.rank : Enforcement → Nat
  | .off => 0
  | .warn => 1
  | .error => 2

inductive Severity where
  | hardError | advisory
  deriving DecidableEq

structure AdapterRule (Path Code : Type) where
  paths : Path → Bool
  exclude : Path → Bool
  rules : Code → Bool
  enforcement : Enforcement

structure Diagnostic (Path Code : Type) where
  path : Path
  code : Code
  severity : Severity

def ruleMatches (rule : AdapterRule Path Code) (d : Diagnostic Path Code) : Bool :=
  rule.paths d.path && !rule.exclude d.path && rule.rules d.code

def matchingRank (rule : AdapterRule Path Code) (d : Diagnostic Path Code) : Nat :=
  if ruleMatches rule d then rule.enforcement.rank else 0

def effectiveRank (rules : List (AdapterRule Path Code)) (d : Diagnostic Path Code) : Nat :=
  match rules with
  | [] => 0
  | rule :: rest => max (matchingRank rule d) (effectiveRank rest d)

/-- This characterization identifies the least upper bound, with Off as its floor. -/
theorem strictest_rule_wins (rules : List (AdapterRule Path Code))
    (d : Diagnostic Path Code) (bound : Nat) :
    effectiveRank rules d ≤ bound ↔
      ∀ rule ∈ rules, ruleMatches rule d = true → rule.enforcement.rank ≤ bound := by
  induction rules with
  | nil => simp [effectiveRank]
  | cons rule rest ih =>
    cases matched : ruleMatches rule d <;>
      simp [effectiveRank, matchingRank, matched, Nat.max_le, ih]

theorem effective_rank_order_independent {left right : List (AdapterRule Path Code)}
    (same : left.Perm right) (d : Diagnostic Path Code) :
    effectiveRank left d = effectiveRank right d := by
  apply Nat.le_antisymm
  · apply (strictest_rule_wins left d _).mpr
    intro rule member matched
    exact (strictest_rule_wins right d _).mp (Nat.le_refl _) rule
      (same.mem_iff.mp member) matched
  · apply (strictest_rule_wins right d _).mpr
    intro rule member matched
    exact (strictest_rule_wins left d _).mp (Nat.le_refl _) rule
      (same.mem_iff.mpr member) matched

theorem matching_error_has_highest_rank (rules : List (AdapterRule Path Code))
    (d : Diagnostic Path Code) {rule : AdapterRule Path Code}
    (member : rule ∈ rules) (matched : ruleMatches rule d = true)
    (strict : rule.enforcement = .error) :
    effectiveRank rules d = Enforcement.error.rank := by
  apply Nat.le_antisymm
  · apply (strictest_rule_wins rules d _).mpr
    intro other _ _
    cases other.enforcement <;> decide
  · have bound := (strictest_rule_wins rules d _).mp (Nat.le_refl _) rule member matched
    simpa [strict] using bound

structure Assessment where
  blocked : Bool
  emitted : Bool

def assess (rules : List (AdapterRule Path Code)) (d : Diagnostic Path Code) : Assessment :=
  match d.severity with
  | .hardError => ⟨true, true⟩
  | .advisory =>
    let rank := effectiveRank rules d
    ⟨rank == Enforcement.error.rank, rank != Enforcement.off.rank⟩

theorem advisory_disposition (rules : List (AdapterRule Path Code))
    (d : Diagnostic Path Code) (advisory : d.severity = .advisory) :
    ((assess rules d).blocked = true ↔ effectiveRank rules d = Enforcement.error.rank) ∧
    ((assess rules d).emitted = true ↔ effectiveRank rules d ≠ Enforcement.off.rank) := by
  simp [assess, advisory]

structure Candidate (Path Code : Type) where
  proposed : List (AdapterRule Path Code)
  diagnostics : List (Diagnostic Path Code)

/-- Only admins may edit the adapter-rule section. Diagnostics are assessed using
    the active rules before any proposed policy change takes effect. -/
def policyEditAllowed (active : List (AdapterRule Path Code)) (isAdmin : Bool)
    (candidate : Candidate Path Code) : Prop :=
  isAdmin = true ∨ candidate.proposed = active

def gateAllows (active : List (AdapterRule Path Code)) (isAdmin : Bool)
    (candidate : Candidate Path Code) : Prop :=
  policyEditAllowed active isAdmin candidate ∧
    ∀ d ∈ candidate.diagnostics, (assess active d).blocked = false

theorem hard_error_never_silenced (active : List (AdapterRule Path Code))
    (isAdmin : Bool) (candidate : Candidate Path Code) (d : Diagnostic Path Code)
    (member : d ∈ candidate.diagnostics) (hard : d.severity = .hardError) :
    ¬ gateAllows active isAdmin candidate ∧ (assess active d).emitted = true := by
  constructor
  · intro accepted
    simpa [assess, hard] using accepted.2 d member
  · simp [assess, hard]

theorem error_blocks_commit_and_warn_allows (active : List (AdapterRule Path Code))
    (isAdmin : Bool) (candidate : Candidate Path Code)
    (advisories : ∀ d ∈ candidate.diagnostics, d.severity = .advisory) :
    gateAllows active isAdmin candidate ↔
      policyEditAllowed active isAdmin candidate ∧
      ∀ d ∈ candidate.diagnostics, effectiveRank active d ≠ Enforcement.error.rank := by
  unfold gateAllows
  apply and_congr_right
  intro _
  constructor
  · intro accepted d member
    simpa [assess, advisories d member] using accepted d member
  · intro noError d member
    simpa [assess, advisories d member] using noError d member

theorem policy_tamper_blocked (active : List (AdapterRule Path Code))
    (candidate : Candidate Path Code) (accepted : gateAllows active false candidate) :
    candidate.proposed = active := by
  simpa [policyEditAllowed] using accepted.1

/-- The current HEAD supplies the active policy. The resolver supplies the final
    candidate and its diagnostics, including on a stale transaction or a merge. -/
noncomputable def publish (active : List (AdapterRule Path Code)) (isAdmin : Bool)
    (resolved : List (AdapterRule Path Code) → Option (Candidate Path Code)) :
    Option (Candidate Path Code) := by
  classical
  exact (resolved active).filter (fun candidate => decide (gateAllows active isAdmin candidate))

private theorem publish_success (active : List (AdapterRule Path Code)) (isAdmin : Bool)
    (resolved : List (AdapterRule Path Code) → Option (Candidate Path Code))
    (candidate : Candidate Path Code) (accepted : publish active isAdmin resolved = some candidate) :
    resolved active = some candidate ∧ gateAllows active isAdmin candidate := by
  classical
  cases final : resolved active with
  | none => simp [publish, final] at accepted
  | some next => simpa [publish, final] using accepted

inductive PublicationKind where
  | commit | rebase | merge

structure Publication (Path Code : Type) where
  kind : PublicationKind
  isAdmin : Bool
  active : List (AdapterRule Path Code)
  candidate : Candidate Path Code

inductive History (initial : List (AdapterRule Path Code)) :
    List (AdapterRule Path Code) → List (Publication Path Code) → Prop where
  | empty : History initial initial []
  | advance {active trace} (previous : History initial active trace)
      (kind : PublicationKind) (isAdmin : Bool)
      (resolve : List (AdapterRule Path Code) → Option (Candidate Path Code))
      (candidate : Candidate Path Code)
      (accepted : publish active isAdmin resolve = some candidate) :
      History initial candidate.proposed (⟨kind, isAdmin, active, candidate⟩ :: trace)

theorem history_respects_adapter_policy
    {initial active : List (AdapterRule Path Code)} {trace : List (Publication Path Code)}
    (history : History initial active trace) :
    ∀ landing ∈ trace, gateAllows landing.active landing.isAdmin landing.candidate := by
  induction history with
  | empty => simp
  | advance _ kind isAdmin resolve candidate accepted ih =>
    intro landing member
    rcases List.mem_cons.mp member with same | earlier
    · subst landing
      exact (publish_success _ isAdmin resolve candidate accepted).2
    · exact ih landing earlier

/-- Every published commit, rebase, and merge is free of hard errors and
    Error advisories, and a non-admin can never change the active policy. -/
theorem history_publication_guarantees
    {initial active : List (AdapterRule Path Code)} {trace : List (Publication Path Code)}
    (history : History initial active trace) (landing : Publication Path Code)
    (member : landing ∈ trace) :
    (landing.isAdmin = false → landing.candidate.proposed = landing.active) ∧
    ∀ d ∈ landing.candidate.diagnostics,
      d.severity ≠ .hardError ∧
      effectiveRank landing.active d ≠ Enforcement.error.rank := by
  have accepted := history_respects_adapter_policy history landing member
  constructor
  · intro nonAdmin
    exact policy_tamper_blocked landing.active landing.candidate (nonAdmin ▸ accepted)
  · intro d present
    have unblocked := accepted.2 d present
    cases severity : d.severity <;> simp [assess, severity] at unblocked ⊢
    exact unblocked

end SACE.PolicyGate.AdapterRules
