import Std

namespace SACE.CleanupMerge

/-! Issue #347. The final candidate supplies both its rule definitions and the counts
computed using the target's old rules. A merge has no audited cancellation input. -/

structure Candidate (Rule : Type) where
  active : Rule → Prop
  preserves : Rule → Prop
  remainingUnderOldRule : Rule → Nat

def admits (active : Rule → Prop) (candidate : Candidate Rule) : Prop :=
  ∀ rule, active rule → candidate.remainingUnderOldRule rule > 0 →
    candidate.active rule ∧ candidate.preserves rule

inductive History (initial : Rule → Prop) : (Rule → Prop) →
    List ((Rule → Prop) × Candidate Rule) → Prop where
  | empty : History initial initial []
  | merge {active trace} (previous : History initial active trace)
      (candidate : Candidate Rule) (allowed : admits active candidate) :
      History initial candidate.active ((active, candidate) :: trace)

/-- Every merge in a history of arbitrary length preserves all unfinished target cleanups. -/
theorem unfinished_cleanups_preserved {initial active : Rule → Prop}
    {trace : List ((Rule → Prop) × Candidate Rule)} (history : History initial active trace) :
    ∀ landing ∈ trace, admits landing.1 landing.2 := by
  induction history with
  | empty => simp
  | merge _ candidate allowed ih =>
    intro landing member
    rcases List.mem_cons.mp member with same | earlier
    · subst landing
      exact allowed
    · exact ih landing earlier

end SACE.CleanupMerge
