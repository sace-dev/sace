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

/-- Two graph-addressable regions separated by original, unmatched source bytes. -/
structure NativeFile (Bytes : Type) where
  leadingBytes : Bytes
  first : Bytes
  separator : Bytes
  second : Bytes
  trailingBytes : Bytes

inductive Region where
  | first
  | second

def selected {B : Type} (region : Region) (source : NativeFile B) : B :=
  match region with
  | .first => source.first
  | .second => source.second

def other {B : Type} (region : Region) (source : NativeFile B) : B :=
  match region with
  | .first => source.second
  | .second => source.first

def splice {B : Type} (region : Region) (source : NativeFile B) (replacement : B) :
    NativeFile B :=
  match region with
  | .first => { source with first := replacement }
  | .second => { source with second := replacement }

def rebaseSplice {B : Type} [DecidableEq B] (region : Region)
    (staged current : NativeFile B) (replacement : B) : Option (NativeFile B) :=
  if selected region staged = selected region current then
    some (splice region current replacement)
  else none

theorem rebased_splice_retains_current_bytes {B : Type} [DecidableEq B]
    (region : Region) (staged current landed : NativeFile B) (replacement : B)
    (h : rebaseSplice region staged current replacement = some landed) :
    selected region landed = replacement ∧ other region landed = other region current ∧
      landed.leadingBytes = current.leadingBytes ∧ landed.separator = current.separator ∧
      landed.trailingBytes = current.trailingBytes := by
  unfold rebaseSplice at h
  split at h
  · have heq := Option.some.inj h
    subst landed
    cases region <;> simp [splice, selected, other]
  · contradiction

theorem stale_splice_of_same_region_refuses {B : Type} [DecidableEq B]
    (region : Region) (staged current : NativeFile B) (replacement : B)
    (h : selected region staged ≠ selected region current) :
    rebaseSplice region staged current replacement = none := by
  simp [rebaseSplice, h]

def prepareLanding {R G S : Type} [DecidableEq R] (db : Store R G S)
    (job : Landing R G S) : Option (Store R G S) :=
  if db.head = job.expected ∧ (db.graphs job.id).isNone ∧
      (db.sources job.id).isNone ∧ job.sources.isSome then
    some (apply db job)
  else none

def publishGroup {R G S : Type} [DecidableEq R] (db : Store R G S)
    (jobs : List (Landing R G S)) : Store R G S :=
  (jobs.foldlM prepareLanding db).getD db

theorem rejected_group_restores_head_and_history {R G S : Type} [DecidableEq R]
    (db : Store R G S) (jobs : List (Landing R G S))
    (refused : jobs.foldlM prepareLanding db = none) :
    publishGroup db jobs = db := by
  simp [publishGroup, refused]

theorem prepared_group_preserves_pairing {R G S : Type} [DecidableEq R]
    (db result : Store R G S) (jobs : List (Landing R G S)) (h : paired db)
    (prepared : jobs.foldlM prepareLanding db = some result) : paired result := by
  induction jobs generalizing db with
  | nil =>
    simp at prepared
    subst result
    exact h
  | cons job rest ih =>
    simp only [List.foldlM_cons] at prepared
    cases hstep : prepareLanding db job with
    | none => simp [hstep] at prepared
    | some next =>
      have hnext : paired next := by
        unfold prepareLanding at hstep
        split at hstep
        · have heq := Option.some.inj hstep
          subst next
          exact paired_apply db job h
        · contradiction
      exact ih next hnext (by simpa [hstep] using prepared)

theorem published_groups_keep_every_graph_paired {R G S : Type} [DecidableEq R]
    (db : Store R G S) (jobs : List (Landing R G S)) (h : paired db) :
    paired (publishGroup db jobs) := by
  cases prepared : jobs.foldlM prepareLanding db with
  | none => simpa [publishGroup, prepared] using h
  | some result =>
    simp [publishGroup, prepared]
    exact prepared_group_preserves_pairing db result jobs h prepared

end SACE.SourceInventory
