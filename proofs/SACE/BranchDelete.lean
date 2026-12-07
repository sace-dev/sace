/-!
# Deleting a ref

Companion of `models/branch_delete.qnt`, for any set of ref names.
`sace-sgp`'s `git_anchor` refuses the Git bridge's tracking ref and default branch, `origin-*`
refs and refs holding a sync cursor, and refuses everything while those cannot be read. -/

namespace SACE.BranchPolicy

structure Anchors (B : Type) where
  originPrefixed : B → Bool
  /-- The bridge's tracking ref or default branch. -/
  tracked : B → Bool
  cursor : B → Bool
  readable : Bool

def mayDelete {B : Type} [DecidableEq B] (main : B) (a : Anchors B) (b : B) : Bool :=
  decide (b ≠ main) && !a.originPrefixed b && a.readable && !a.tracked b && !a.cursor b

theorem mayDelete_iff {B : Type} [DecidableEq B] (main : B) (a : Anchors B) (b : B) :
    mayDelete main a b = true ↔
      b ≠ main ∧ a.originPrefixed b = false ∧ a.readable = true ∧ a.tracked b = false ∧
        a.cursor b = false := by
  simp [mayDelete, and_assoc]

/-- Git depends on `b`. -/
def Anchored {B : Type} (main : B) (a : Anchors B) (b : B) : Prop :=
  b = main ∨ a.originPrefixed b = true ∨ a.tracked b = true ∨ a.cursor b = true

structure RefState (B : Type) where
  refs : B → Bool
  anchors : Anchors B

inductive RefStep {B : Type} [DecidableEq B] (main : B) : RefState B → RefState B → Prop where
  | create (s : RefState B) (name : B) :
      RefStep main s { s with refs := fun b => if b = name then true else s.refs b }
  | delete (s : RefState B) (name : B) (allowed : mayDelete main s.anchors name = true) :
      RefStep main s { s with refs := fun b => if b = name then false else s.refs b }
  /-- A Git sync records cursors and a setting change renames the tracked ref. -/
  | reanchor (s : RefState B) (next : Anchors B) : RefStep main s { s with anchors := next }

/-- Whatever disappears was a ref Git did not depend on, and the anchors were readable. -/
theorem removed_ref_was_unanchored {B : Type} [DecidableEq B] (main : B) {s t : RefState B}
    (h : RefStep main s t) (b : B) (before : s.refs b = true) (after : t.refs b = false) :
    ¬ Anchored main s.anchors b ∧ s.anchors.readable = true := by
  cases h with
  | create name =>
    dsimp only at after
    split at after
    · cases after
    · rw [before] at after; cases after
  | delete name allowed =>
    dsimp only at after
    split at after
    next same =>
      subst same
      obtain ⟨notMain, notOrigin, readable, notTracked, noCursor⟩ :=
        (mayDelete_iff _ _ _).mp allowed
      refine ⟨?_, readable⟩
      rintro (h | h | h | h)
      · exact notMain h
      · rw [notOrigin] at h; cases h
      · rw [notTracked] at h; cases h
      · rw [noCursor] at h; cases h
    next => rw [before] at after; cases after
  | reanchor next => dsimp only at after; rw [before] at after; cases after

/-- A run in whose every state Git depends on `b`. -/
inductive AnchoredRun {B : Type} [DecidableEq B] (main : B) (b : B) :
    RefState B → RefState B → Prop where
  | refl (s : RefState B) : AnchoredRun main b s s
  | head {s t u : RefState B} : Anchored main s.anchors b → RefStep main s t →
      AnchoredRun main b t u → AnchoredRun main b s u

/-- A ref Git depends on survives any number of operations. -/
theorem anchored_ref_survives {B : Type} [DecidableEq B] (main : B) (b : B) {s t : RefState B}
    (run : AnchoredRun main b s t) (exists_ : s.refs b = true) : t.refs b = true := by
  induction run with
  | refl => exact exists_
  | @head s t u anchored step _ ih =>
    refine ih ?_
    cases kept : t.refs b with
    | true => rfl
    | false => exact absurd anchored (removed_ref_was_unanchored main step b exists_ kept).1

end SACE.BranchPolicy
