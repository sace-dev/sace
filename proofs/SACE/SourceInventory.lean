/-!
The source inventory transaction publishes a graph revision, its source revision, and its ref
only after the expected-parent comparison and a successful source read. An invalid or interrupted
read rolls back. The source revision map is immutable, so aliases in a previous revision cannot
resolve to a newer revision's byte payload.
-/
namespace SACE.SourceInventory

structure Store (Rev Graph Sources : Type) where
  head : Option Rev
  graphs : Rev → Option Graph
  sources : Rev → Option Sources

structure Landing (Rev Graph Sources : Type) where
  expected : Option Rev
  id : Rev
  graph : Graph
  sources : Option Sources

def put {R A : Type} [DecidableEq R] (old : R → Option A) (id : R) (value : A) :
    R → Option A :=
  fun key => if key = id then some value else old key

def apply {R G S : Type} [DecidableEq R] (db : Store R G S) (job : Landing R G S) :
    Store R G S :=
  if db.head = job.expected ∧ (db.graphs job.id).isNone ∧ (db.sources job.id).isNone then
    match job.sources with
    | none => db
    | some sources =>
      ⟨some job.id, put db.graphs job.id job.graph, put db.sources job.id sources⟩
  else db

def paired {R G S : Type} (db : Store R G S) : Prop :=
  (∀ id, (db.graphs id).isSome = (db.sources id).isSome) ∧
  (∀ id, db.head = some id → (db.sources id).isSome)

theorem paired_initial {R G S : Type} :
    paired (⟨none, fun _ => none, fun _ => none⟩ : Store R G S) := by
  simp [paired]

theorem paired_apply {R G S : Type} [DecidableEq R] (db : Store R G S) (job : Landing R G S)
    (h : paired db) : paired (apply db job) := by
  unfold apply
  split
  · cases hs : job.sources with
    | none => exact h
    | some payload =>
      constructor
      · intro id
        by_cases hkey : id = job.id
        · simp [put, hkey]
        · simpa [put, hkey] using h.1 id
      · intro id hhead
        simp at hhead
        simp [put, hhead.symm]
  · exact h

theorem failed_source_read_rolls_back {R G S : Type} [DecidableEq R]
    (db : Store R G S) (job : Landing R G S) (h : job.sources = none) :
    apply db job = db := by
  simp [apply, h]

theorem published_source_is_immutable {R G S : Type} [DecidableEq R]
    (db : Store R G S) (job : Landing R G S) (id : R) (source : S)
    (h : db.sources id = some source) : (apply db job).sources id = some source := by
  unfold apply
  split
  · rename_i available
    cases hs : job.sources with
    | none => exact h
    | some payload =>
      have hkey : id ≠ job.id := by
        intro he
        subst id
        simp [h] at available
      simpa [put, hkey] using h
  · exact h

theorem all_traces_are_paired {R G S : Type} [DecidableEq R] (db : Store R G S)
    (jobs : List (Landing R G S)) (h : paired db) :
    paired (jobs.foldl apply db) := by
  induction jobs generalizing db with
  | nil => exact h
  | cons job rest ih =>
    exact ih (apply db job) (paired_apply db job h)

theorem planted_torn_publication_is_unpaired :
    ¬ paired (⟨some 0, fun _ => some (), fun _ => none⟩ : Store Nat Unit Unit) := by
  intro h
  have witness := h.1 0
  simp at witness

end SACE.SourceInventory
