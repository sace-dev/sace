/-!
# PR export dry runs and the trusted-base combination check

Machine-checked companion of `models/pr_dry_run.qnt`.

* A dry run reads the store through an overlay that takes every write
  (`ScratchStore`): no sequence of writes changes the base.
* The combination of the upstream base and the exported ref is checked on a set that covers
  every symbol whose diagnostics can differ from the base's, excusing only what the base
  itself reports. An accepted combination reports nothing the base does not; over a valid
  base it is valid (the one-parent case of `SACE.Commit.phase2_commit_sound`).
* A check that did not run or finish accepts nothing and excuses nothing, and a stack may run
  the combination's check in its final slice together with that slice's own set
  (`models/pr_dry_run_verdict.qnt`). Taking a pass that stopped early for a finished one is
  unsound.
-/

namespace SACE.PrDryRun

/-- A read-only `base` store with a private `scratch` layer. -/
structure Overlay (Key Value : Type) where
  base : Key → Option Value
  scratch : Key → Option Value

variable {Key Value : Type} [DecidableEq Key]

def read (o : Overlay Key Value) (k : Key) : Option Value :=
  match o.scratch k with
  | some v => some v
  | none => o.base k

def write (o : Overlay Key Value) (k : Key) (v : Value) : Overlay Key Value :=
  { o with scratch := fun x => if x = k then some v else o.scratch x }

def run (o : Overlay Key Value) : List (Key × Value) → Overlay Key Value
  | [] => o
  | (k, v) :: rest => run (write o k v) rest

/-- No sequence of writes changes the base store. -/
theorem run_preserves_base (writes : List (Key × Value)) (o : Overlay Key Value) :
    (run o writes).base = o.base := by
  induction writes generalizing o with
  | nil => rfl
  | cons w rest ih => exact ih (write o w.1 w.2)

/-- The run still reads its own writes. -/
theorem read_after_write (o : Overlay Key Value) (k : Key) (v : Value) :
    read (write o k v) k = some v := by
  simp [read, write]

/-- Everything it did not write reads as in the base. -/
theorem read_untouched (o : Overlay Key Value) (k x : Key) (v : Value) (h : x ≠ k) :
    read (write o k v) x = read o x := by
  simp [read, write, h]

section Combination

variable {Sym Diag : Type}

/-- A diagnostic the check reports: found on a checked symbol and not reported by the base. -/
def introduced (merged base : Sym → Diag → Prop) (checked : Sym → Prop)
    (x : Sym) (d : Diag) : Prop :=
  checked x ∧ merged x d ∧ ¬ base x d

/-- If the check set covers every symbol whose diagnostics can differ from the base's and
    the check reports nothing, the combination has no diagnostic the base lacks. -/
theorem nothing_introduced (merged base : Sym → Diag → Prop) (checked : Sym → Prop)
    (hCovers : ∀ x, ¬ checked x → ∀ d, merged x d ↔ base x d)
    (hAccepted : ∀ x d, ¬ introduced merged base checked x d) :
    ∀ x d, merged x d → base x d := by
  intro x d hMerged
  by_cases hChecked : checked x
  · exact Classical.byContradiction fun hNew => hAccepted x d ⟨hChecked, hMerged, hNew⟩
  · exact (hCovers x hChecked d).mp hMerged

/-- Over a valid base, an accepted combination is valid. -/
theorem valid_base_gives_valid_merge (merged base : Sym → Diag → Prop) (checked : Sym → Prop)
    (hCovers : ∀ x, ¬ checked x → ∀ d, merged x d ↔ base x d)
    (hAccepted : ∀ x d, ¬ introduced merged base checked x d)
    (hValid : ∀ x d, ¬ base x d) :
    ∀ x d, ¬ merged x d :=
  fun x d hMerged =>
    hValid x d (nothing_introduced merged base checked hCovers hAccepted x d hMerged)

/-- What one check said, and whether it covered its whole set: a refused admission, a crash or
    a pass stopped early by a parse or configuration error did not. -/
structure Report (Sym Diag : Type) where
  said : Sym → Diag → Prop
  finished : Prop

/-- A finished check says exactly the checked symbols' diagnostics. Nothing is assumed of one
    that did not finish. -/
def Faithful (report : Report Sym Diag) (real : Sym → Diag → Prop) (checked : Sym → Prop) :
    Prop :=
  report.finished → ∀ x d, checked x → (report.said x d ↔ real x d)

/-- The verdict: the combination's check finished and found nothing, or the base's check
    finished too and excuses every finding. -/
def accepted (target before : Report Sym Diag) (checked : Sym → Prop) : Prop :=
  target.finished ∧
    ((∀ x d, checked x → ¬ target.said x d) ∨
      (before.finished ∧ ∀ x d, ¬ introduced target.said before.said checked x d))

/-- A check of the combination that did not finish accepts nothing, whatever the base's
    says. -/
theorem unfinished_never_accepted (target before : Report Sym Diag) (checked : Sym → Prop)
    (h : ¬ target.finished) : ¬ accepted target before checked :=
  fun a => h a.1

/-- Every accepted verdict introduces nothing. -/
theorem accepted_introduces_nothing (target before : Report Sym Diag)
    (merged base : Sym → Diag → Prop) (checked : Sym → Prop)
    (hCovers : ∀ x, ¬ checked x → ∀ d, merged x d ↔ base x d)
    (hTarget : Faithful target merged checked) (hBase : Faithful before base checked)
    (h : accepted target before checked) :
    ∀ x d, merged x d → base x d := by
  refine nothing_introduced merged base checked hCovers ?_
  intro x d hNew
  have said : target.said x d := (hTarget h.1 x d hNew.1).mpr hNew.2.1
  cases h.2 with
  | inl hClean => exact hClean x d hNew.1 said
  | inr hExcused =>
    exact hExcused.2 x d
      ⟨hNew.1, said, fun old => hNew.2.2 ((hBase hExcused.1 x d hNew.1).mp old)⟩

/-- Why a pass stopped early must not be marked finished: both sides then repeat the one error
    that stopped them, the base's excuses the combination's, and a diagnostic only the
    combination has is accepted unseen. -/
theorem aborted_pass_taken_for_finished_is_unsound :
    ∃ (stopped : Report Unit Bool) (merged base : Unit → Bool → Prop),
      accepted stopped stopped (fun _ => True) ∧ merged () true ∧ ¬ base () true := by
  refine ⟨⟨fun _ d => d = false, True⟩, fun _ _ => True, fun _ d => d = false, ?_, trivial,
    Bool.noConfusion⟩
  exact ⟨trivial, Or.inr ⟨trivial, fun _ _ h => h.2.2 h.2.1⟩⟩

/-- The final slice of a stack checks its `own` set and the combination's `checked` set at
    once: no less is guaranteed than by checking the combination separately. -/
theorem deferred_check_sound (merged base : Sym → Diag → Prop) (own checked : Sym → Prop)
    (hCovers : ∀ x, ¬ checked x → ∀ d, merged x d ↔ base x d)
    (hAccepted : ∀ x d, ¬ introduced merged base (fun y => own y ∨ checked y) x d) :
    ∀ x d, merged x d → base x d :=
  nothing_introduced merged base (fun y => own y ∨ checked y)
    (fun x h => hCovers x (fun hc => h (Or.inr hc))) hAccepted

end Combination

end SACE.PrDryRun
