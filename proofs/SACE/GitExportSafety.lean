/-!
# SACE.GitExportSafety — Git bridge export safety (issue #219)

Unbounded proofs matching `models/git_export_safety.qnt`, for ARBITRARY exporter, PR-branch,
local-branch and owner-marker types, and ARBITRARY numbers of exports, commits and syncs.

Protocol (one transition per constructor of `Step`):
* `export_git` / `export_pr` takes the writer lock only to snapshot the store and reserve an
  attempt id, then RELEASES it. Off-lock it observes the remote PR branch, refuses a tip that
  lacks its own owner marker, and pushes with `--force-with-lease=<branch>:<observed>` (or,
  for a local export, updates a local ref). The network may fail, reject, or time out after
  the remote already accepted the push.
* The exporter re-takes the lock only for a CAS-guarded store commit: the receipt for an
  acknowledged attempt, and a tracking cursor that only advances.
* Concurrently: agents commit, `auto_sync` fetches then advances the cursor, humans push
  foreign commits and merge into the remote target, and the user switches checkouts.
* `advance_worktree` fast-forwards the checkout only when it is the configured target branch.

Main theorems:
1. `receipt_requires_landed_export` (#2, #23) — every recorded export receipt belongs to an
   attempt whose push or local ref update really landed.
2. `owner_isolated_force_push` (#1) — with per-exporter owner markers, no exporter ever
   overwrites a remote tip authored by a peer exporter or a human.
3. `offlock_no_lost_commits` (#3, #12) — every step keeps every store commit and never
   regresses the tracking cursor; every agent commit survives; the cursor never runs ahead
   of the remote; and no exporter holds the writer lock during network Git.
4. `worktree_advance_scoped` (#19) — `advance_worktree` never moves a non-target branch.
5. `next_attempt_unlanded` — attempt ids are fresh, so no receipt is justified by a reused id.

Planted bugs, proved: `shared_marker_clobbers_peer`, `dropped_lease_clobbers_human`,
`receipt_before_push_unlanded`, `stale_writeback_loses_commit`,
`stale_writeback_regresses_cursor`, `advance_any_checkout_moves_foreign_branch`.
-/

namespace SACE.GitExportSafety

/-! ### Pointwise update -/

/-- Pointwise function update (core Lean has no `Function.update` without Mathlib). -/
def upd {α β : Type} [DecidableEq α] (f : α → β) (a : α) (b : β) : α → β :=
  fun x => if x = a then b else f x

@[simp] theorem upd_same {α β : Type} [DecidableEq α] (f : α → β) (a : α) (b : β) :
    upd f a b a = b := by
  simp [upd]

theorem upd_other {α β : Type} [DecidableEq α] (f : α → β) {a x : α} (b : β) (h : x ≠ a) :
    upd f a b x = f x := by
  simp [upd, h]

/-- Injectivity, stated locally (core Lean, no Mathlib). -/
def Injective {α β : Type} (f : α → β) : Prop := ∀ a b, f a = f b → a = b

/-! ### Model -/

/-- Ghost truth about who authored a remote commit. Guards never read it. -/
inductive Author (E : Type) where
  | exporter (e : E)
  | human

/-- A remote PR branch tip: the commit-message owner marker the guard reads (`none` for a
    foreign human commit), the ghost author, and the commit id. -/
structure Tip (E M : Type) where
  marker : Option M
  author : Author E
  id : Nat

inductive Phase where
  | idle | snapped | ready | landed | failed | commitLanded | commitFailed
  deriving DecidableEq

inductive Mode where
  | push | localRef
  deriving DecidableEq

/-- One exporter's in-flight export. -/
structure Exp (E B M : Type) where
  phase : Phase
  mode : Mode
  branch : B
  attempt : Nat
  snapCommits : Nat → Prop
  observed : Option (Tip E M)
  fetched : Nat

structure State (E B L M : Type) where
  -- SACE store
  commits : Nat → Prop
  receipts : Nat → Prop
  cursor : Nat
  -- exporters
  exps : E → Exp E B M
  -- Git: remote PR branch tips, local export refs, remote target branch sha
  tips : B → Option (Tip E M)
  localRefs : B → Nat
  sha : Nat
  -- repo writer lock (exporters hold it across the commit section; agents/sync atomically)
  lock : Option E
  -- `auto_sync` fetched sha awaiting its locked commit
  syncFetched : Option Nat
  -- local checkout
  checkedOut : L
  heads : L → Nat
  -- counters
  nextAttempt : Nat
  nextCommit : Nat
  -- ghosts
  landed : Nat → Prop
  clobbered : E → Author E → Prop
  agentCommits : Nat → Prop

/-- The owner-marker guard: the branch is absent, or its tip carries exactly `marker`. -/
def OkObs {E M : Type} (marker : M) (cur : Option (Tip E M)) : Prop :=
  cur = none ∨ ∃ t, cur = some t ∧ t.marker = some marker

/-- A force-push by `e` over `cur` would overwrite a commit authored by `a ≠ e`. -/
def Foreign {E M : Type} (e : E) (cur : Option (Tip E M)) (a : Author E) : Prop :=
  ∃ t, cur = some t ∧ t.author = a ∧ a ≠ .exporter e

/-- Phases in which an exporter performs network / ref I/O. -/
def NetPhase (p : Phase) : Prop :=
  p = .snapped ∨ p = .ready ∨ p = .landed ∨ p = .failed

/-- Markers really encode authorship: human commits carry no SACE marker, and an exporter's
    commits carry its own marker. -/
def TipWf {E M : Type} (markerOf : E → M) (t : Tip E M) : Prop :=
  (t.author = .human → t.marker = none) ∧ (∀ e, t.author = .exporter e → t.marker = some (markerOf e))

variable {E B L M : Type} [DecidableEq E] [DecidableEq B] [DecidableEq L]

inductive Step (markerOf : E → M) (target : L) : State E B L M → State E B L M → Prop where
  /-- Under the lock: snapshot + reserve an attempt id, then release the lock. -/
  | beginExport (s : State E B L M) (e : E) (b : B) (m : Mode)
      (hlock : s.lock = none) (hidle : (s.exps e).phase = .idle) :
      Step markerOf target s
        { s with
          exps := upd s.exps e
            { phase := .snapped, mode := m, branch := b, attempt := s.nextAttempt,
              snapCommits := s.commits, observed := none, fetched := s.cursor }
          nextAttempt := s.nextAttempt + 1 }
  /-- Off-lock `ls-remote` + `fetch`: the owner-marker guard passes. -/
  | observeOk (s : State E B L M) (e : E)
      (hlock : s.lock ≠ some e) (hp : (s.exps e).phase = .snapped)
      (hm : (s.exps e).mode = .push)
      (hguard : OkObs (markerOf e) (s.tips (s.exps e).branch)) :
      Step markerOf target s
        { s with
          exps := upd s.exps e
            { s.exps e with
              phase := .ready, observed := s.tips (s.exps e).branch, fetched := s.sha } }
  /-- Off-lock: the owner-marker guard refuses the branch. -/
  | observeRefuse (s : State E B L M) (e : E)
      (hlock : s.lock ≠ some e) (hp : (s.exps e).phase = .snapped)
      (hm : (s.exps e).mode = .push)
      (hguard : ¬ OkObs (markerOf e) (s.tips (s.exps e).branch)) :
      Step markerOf target s
        { s with exps := upd s.exps e { s.exps e with phase := .failed } }
  /-- Off-lock push whose lease matched: the remote moves. `ack = false` is a timeout after
      the remote already accepted it (the client sees an error). -/
  | pushLand (s : State E B L M) (e : E) (ack : Bool)
      (hlock : s.lock ≠ some e) (hp : (s.exps e).phase = .ready)
      (hm : (s.exps e).mode = .push)
      (hlease : s.tips (s.exps e).branch = (s.exps e).observed) :
      Step markerOf target s
        { s with
          tips := upd s.tips (s.exps e).branch
            (some ⟨some (markerOf e), .exporter e, (s.exps e).attempt⟩)
          landed := fun a => s.landed a ∨ a = (s.exps e).attempt
          clobbered := fun e' a =>
            s.clobbered e' a ∨ (e' = e ∧ Foreign e (s.tips (s.exps e).branch) a)
          exps := upd s.exps e
            { s.exps e with phase := if ack then .landed else .failed } }
  /-- Off-lock push rejected by the lease or failed on the network: the remote is unchanged. -/
  | pushFail (s : State E B L M) (e : E)
      (hlock : s.lock ≠ some e) (hp : (s.exps e).phase = .ready)
      (hm : (s.exps e).mode = .push) :
      Step markerOf target s
        { s with exps := upd s.exps e { s.exps e with phase := .failed } }
  /-- Local export: the ref update succeeds. -/
  | localLand (s : State E B L M) (e : E)
      (hlock : s.lock ≠ some e) (hp : (s.exps e).phase = .snapped)
      (hm : (s.exps e).mode = .localRef) :
      Step markerOf target s
        { s with
          localRefs := upd s.localRefs (s.exps e).branch (s.exps e).attempt
          landed := fun a => s.landed a ∨ a = (s.exps e).attempt
          exps := upd s.exps e { s.exps e with phase := .landed } }
  /-- Local export: the ref update fails. -/
  | localFail (s : State E B L M) (e : E)
      (hlock : s.lock ≠ some e) (hp : (s.exps e).phase = .snapped)
      (hm : (s.exps e).mode = .localRef) :
      Step markerOf target s
        { s with exps := upd s.exps e { s.exps e with phase := .failed } }
  /-- Re-take the lock for the post-network commit of an acknowledged export. -/
  | acquireLanded (s : State E B L M) (e : E)
      (hlock : s.lock = none) (hp : (s.exps e).phase = .landed) :
      Step markerOf target s
        { s with lock := some e, exps := upd s.exps e { s.exps e with phase := .commitLanded } }
  /-- Re-take the lock for the post-network commit of a failed export. -/
  | acquireFailed (s : State E B L M) (e : E)
      (hlock : s.lock = none) (hp : (s.exps e).phase = .failed) :
      Step markerOf target s
        { s with lock := some e, exps := upd s.exps e { s.exps e with phase := .commitFailed } }
  /-- CAS commit: receipt for the acknowledged attempt, cursor only advances; release. -/
  | commitLanded (s : State E B L M) (e : E)
      (hlock : s.lock = some e) (hp : (s.exps e).phase = .commitLanded) :
      Step markerOf target s
        { s with
          receipts := fun a => s.receipts a ∨ a = (s.exps e).attempt
          cursor := max s.cursor (s.exps e).fetched
          lock := none
          exps := upd s.exps e { s.exps e with phase := .idle } }
  /-- A failed export commits nothing; release. -/
  | commitFailed (s : State E B L M) (e : E)
      (hlock : s.lock = some e) (hp : (s.exps e).phase = .commitFailed) :
      Step markerOf target s
        { s with lock := none, exps := upd s.exps e { s.exps e with phase := .idle } }
  /-- A concurrent SACE agent commit (atomic under the lock). -/
  | agentCommit (s : State E B L M) (hlock : s.lock = none) :
      Step markerOf target s
        { s with
          commits := fun c => s.commits c ∨ c = s.nextCommit
          agentCommits := fun c => s.agentCommits c ∨ c = s.nextCommit
          nextCommit := s.nextCommit + 1 }
  /-- `auto_sync` off-lock fetch. -/
  | syncFetch (s : State E B L M) (h : s.syncFetched = none) :
      Step markerOf target s { s with syncFetched := some s.sha }
  /-- `auto_sync` locked CAS cursor advance. -/
  | syncCommit (s : State E B L M) (f : Nat) (hlock : s.lock = none) (h : s.syncFetched = some f) :
      Step markerOf target s { s with cursor := max s.cursor f, syncFetched := none }
  /-- `advance_worktree`: fast-forward the checkout, only when it is the target branch. -/
  | advanceWorktree (s : State E B L M)
      (htarget : s.checkedOut = target) (hff : s.heads s.checkedOut < s.cursor) :
      Step markerOf target s { s with heads := upd s.heads s.checkedOut s.cursor }
  /-- The user switches the local checkout. -/
  | checkout (s : State E B L M) (l : L) :
      Step markerOf target s { s with checkedOut := l }
  /-- A human pushes a foreign (marker-less) commit onto a PR branch. -/
  | humanPush (s : State E B L M) (b : B) (n : Nat) :
      Step markerOf target s { s with tips := upd s.tips b (some ⟨none, .human, n⟩) }
  /-- A PR merges into the remote target branch. -/
  | humanMerge (s : State E B L M) :
      Step markerOf target s { s with sha := s.sha + 1 }

/-- Initial states (any exporter / branch / commit counts). -/
structure Init (s : State E B L M) : Prop where
  no_receipts : ∀ a, ¬ s.receipts a
  cursor_zero : s.cursor = 0
  all_idle : ∀ e, (s.exps e).phase = .idle
  fetched_zero : ∀ e, (s.exps e).fetched = 0
  no_tips : ∀ b, s.tips b = none
  unlocked : s.lock = none
  no_sync : s.syncFetched = none
  heads_zero : ∀ l, s.heads l = 0
  no_clobber : ∀ e a, ¬ s.clobbered e a
  no_agent : ∀ c, ¬ s.agentCommits c
  no_landed : ∀ a, ¬ s.landed a

inductive Reachable (markerOf : E → M) (target : L) : State E B L M → Prop where
  | init (s : State E B L M) : Init s → Reachable markerOf target s
  | step (s s' : State E B L M) :
      Reachable markerOf target s → Step markerOf target s s' → Reachable markerOf target s'

/-! ### Frame lemmas -/

omit [DecidableEq B] [DecidableEq L] in
/-- The exporter record at `e'` after updating exporter `e` to `x`. -/
theorem upd_exp_cases (f : E → Exp E B M) (e e' : E) (x : Exp E B M) :
    (e' = e ∧ upd f e x e' = x) ∨ (e' ≠ e ∧ upd f e x e' = f e') := by
  by_cases h : e' = e
  · subst h; exact Or.inl ⟨rfl, upd_same _ _ _⟩
  · exact Or.inr ⟨h, upd_other _ _ h⟩

/-! ### Stepwise monotonicity (no invariant needed) -/

/-- Off-lock export never drops a store commit: every step keeps every commit. -/
theorem step_commits_mono {markerOf : E → M} {target : L} {s s' : State E B L M}
    (h : Step markerOf target s s') : ∀ c, s.commits c → s'.commits c := by
  cases h
  case agentCommit => intro c hc; exact Or.inl hc
  all_goals (intro c hc; exact hc)

/-- The tracking cursor never regresses. -/
theorem step_cursor_mono {markerOf : E → M} {target : L} {s s' : State E B L M}
    (h : Step markerOf target s s') : s.cursor ≤ s'.cursor := by
  cases h
  case commitLanded => exact Nat.le_max_left _ _
  case syncCommit => exact Nat.le_max_left _ _
  all_goals exact Nat.le_refl _

/-- Ghost `landed` only grows. -/
theorem step_landed_mono {markerOf : E → M} {target : L} {s s' : State E B L M}
    (h : Step markerOf target s s') : ∀ a, s.landed a → s'.landed a := by
  cases h
  case pushLand => intro a ha; exact Or.inl ha
  case localLand => intro a ha; exact Or.inl ha
  all_goals (intro a ha; exact ha)

/-- Only `advance_worktree` moves a local head, and only the target's. -/
theorem step_heads_frame {markerOf : E → M} {target : L} {s s' : State E B L M}
    (h : Step markerOf target s s') : ∀ l, l ≠ target → s'.heads l = s.heads l := by
  cases h
  case advanceWorktree htarget _ =>
    intro l hl
    show upd s.heads s.checkedOut s.cursor l = s.heads l
    rw [htarget]
    exact upd_other _ _ hl
  all_goals (intro l _; rfl)

/-! ### Safety invariant (receipts, lost commits, cursor, worktree, lock discipline) -/

structure SafetyInv (target : L) (s : State E B L M) : Prop where
  receipts_landed : ∀ a, s.receipts a → s.landed a
  phase_landed : ∀ e, ((s.exps e).phase = .landed ∨ (s.exps e).phase = .commitLanded) →
    s.landed (s.exps e).attempt
  agent_kept : ∀ c, s.agentCommits c → s.commits c
  cursor_le_sha : s.cursor ≤ s.sha
  fetched_le_sha : ∀ e, (s.exps e).fetched ≤ s.sha
  sync_le_sha : ∀ f, s.syncFetched = some f → f ≤ s.sha
  heads_scoped : ∀ l, l ≠ target → s.heads l = 0
  net_off_lock : ∀ e, NetPhase (s.exps e).phase → s.lock ≠ some e
  commit_holds_lock : ∀ e, ((s.exps e).phase = .commitLanded ∨ (s.exps e).phase = .commitFailed) →
    s.lock = some e

omit [DecidableEq E] [DecidableEq B] [DecidableEq L] in
theorem safetyInv_init {target : L} {s : State E B L M} (h : Init s) : SafetyInv target s where
  receipts_landed a ha := absurd ha (h.no_receipts a)
  phase_landed e he := by rw [h.all_idle e] at he; cases he <;> contradiction
  agent_kept c hc := absurd hc (h.no_agent c)
  cursor_le_sha := by rw [h.cursor_zero]; exact Nat.zero_le _
  fetched_le_sha e := by rw [h.fetched_zero e]; exact Nat.zero_le _
  sync_le_sha f hf := by rw [h.no_sync] at hf; cases hf
  heads_scoped l _ := h.heads_zero l
  net_off_lock e _ := by rw [h.unlocked]; intro h; cases h
  commit_holds_lock e he := by rw [h.all_idle e] at he; cases he <;> contradiction

omit [DecidableEq B] in
/-- Generic preservation for a step that only rewrites exporter `e`'s record. -/
theorem lift_exp {P : E → Exp E B M → Prop} (f : E → Exp E B M) (e : E) (x : Exp E B M)
    (hx : P e x) (hold : ∀ e', e' ≠ e → P e' (f e')) : ∀ e', P e' (upd f e x e') := by
  intro e'
  rcases upd_exp_cases f e e' x with ⟨rfl, h⟩ | ⟨hne, h⟩
  · rw [h]; exact hx
  · rw [h]; exact hold e' hne

theorem safetyInv_step {markerOf : E → M} {target : L} {s s' : State E B L M}
    (hi : SafetyInv target s) (h : Step markerOf target s s') : SafetyInv target s' := by
  cases h
  case beginExport e b m hlock hidle =>
    refine ⟨hi.receipts_landed, ?_, hi.agent_kept, hi.cursor_le_sha, ?_, hi.sync_le_sha,
      hi.heads_scoped, ?_, ?_⟩
    · exact lift_exp (P := fun e' x => (x.phase = .landed ∨ x.phase = .commitLanded) →
        s.landed x.attempt) _ _ _ (by intro h; cases h <;> contradiction)
        (fun e' _ => hi.phase_landed e')
    · exact lift_exp (P := fun _ x => x.fetched ≤ s.sha) _ _ _ hi.cursor_le_sha
        (fun e' _ => hi.fetched_le_sha e')
    · exact lift_exp (P := fun e' x => NetPhase x.phase → s.lock ≠ some e') _ _ _
        (by intro _; rw [hlock]; intro h; cases h)
        (fun e' _ => hi.net_off_lock e')
    · exact lift_exp (P := fun e' x => (x.phase = .commitLanded ∨ x.phase = .commitFailed) →
        s.lock = some e') _ _ _ (by intro h; cases h <;> contradiction)
        (fun e' _ => hi.commit_holds_lock e')
  case observeOk e hlock hp hm hguard =>
    refine ⟨hi.receipts_landed, ?_, hi.agent_kept, hi.cursor_le_sha, ?_, hi.sync_le_sha,
      hi.heads_scoped, ?_, ?_⟩
    · exact lift_exp (P := fun e' x => (x.phase = .landed ∨ x.phase = .commitLanded) →
        s.landed x.attempt) _ _ _ (by intro h; cases h <;> contradiction)
        (fun e' _ => hi.phase_landed e')
    · exact lift_exp (P := fun _ x => x.fetched ≤ s.sha) _ _ _ (Nat.le_refl _)
        (fun e' _ => hi.fetched_le_sha e')
    · exact lift_exp (P := fun e' x => NetPhase x.phase → s.lock ≠ some e') _ _ _
        (fun _ => hlock) (fun e' _ => hi.net_off_lock e')
    · exact lift_exp (P := fun e' x => (x.phase = .commitLanded ∨ x.phase = .commitFailed) →
        s.lock = some e') _ _ _ (by intro h; cases h <;> contradiction)
        (fun e' _ => hi.commit_holds_lock e')
  case observeRefuse e hlock hp hm hguard =>
    refine ⟨hi.receipts_landed, ?_, hi.agent_kept, hi.cursor_le_sha, ?_, hi.sync_le_sha,
      hi.heads_scoped, ?_, ?_⟩
    · exact lift_exp (P := fun e' x => (x.phase = .landed ∨ x.phase = .commitLanded) →
        s.landed x.attempt) _ _ _ (by intro h; cases h <;> contradiction)
        (fun e' _ => hi.phase_landed e')
    · exact lift_exp (P := fun _ x => x.fetched ≤ s.sha) _ _ _ (hi.fetched_le_sha e)
        (fun e' _ => hi.fetched_le_sha e')
    · exact lift_exp (P := fun e' x => NetPhase x.phase → s.lock ≠ some e') _ _ _
        (fun _ => hlock) (fun e' _ => hi.net_off_lock e')
    · exact lift_exp (P := fun e' x => (x.phase = .commitLanded ∨ x.phase = .commitFailed) →
        s.lock = some e') _ _ _ (by intro h; cases h <;> contradiction)
        (fun e' _ => hi.commit_holds_lock e')
  case pushLand e ack hlock hp hm hlease =>
    refine ⟨fun a ha => Or.inl (hi.receipts_landed a ha), ?_, hi.agent_kept, hi.cursor_le_sha,
      ?_, hi.sync_le_sha, hi.heads_scoped, ?_, ?_⟩
    · exact lift_exp (P := fun e' x => (x.phase = .landed ∨ x.phase = .commitLanded) →
        s.landed x.attempt ∨ x.attempt = (s.exps e).attempt) _ _ _ (fun _ => Or.inr rfl)
        (fun e' _ h => Or.inl (hi.phase_landed e' h))
    · exact lift_exp (P := fun _ x => x.fetched ≤ s.sha) _ _ _ (hi.fetched_le_sha e)
        (fun e' _ => hi.fetched_le_sha e')
    · exact lift_exp (P := fun e' x => NetPhase x.phase → s.lock ≠ some e') _ _ _
        (fun _ => hlock) (fun e' _ => hi.net_off_lock e')
    · exact lift_exp (P := fun e' x => (x.phase = .commitLanded ∨ x.phase = .commitFailed) →
        s.lock = some e') _ _ _ (by cases ack <;> (intro h; cases h <;> contradiction))
        (fun e' _ => hi.commit_holds_lock e')
  case pushFail e hlock hp hm =>
    refine ⟨hi.receipts_landed, ?_, hi.agent_kept, hi.cursor_le_sha, ?_, hi.sync_le_sha,
      hi.heads_scoped, ?_, ?_⟩
    · exact lift_exp (P := fun e' x => (x.phase = .landed ∨ x.phase = .commitLanded) →
        s.landed x.attempt) _ _ _ (by intro h; cases h <;> contradiction)
        (fun e' _ => hi.phase_landed e')
    · exact lift_exp (P := fun _ x => x.fetched ≤ s.sha) _ _ _ (hi.fetched_le_sha e)
        (fun e' _ => hi.fetched_le_sha e')
    · exact lift_exp (P := fun e' x => NetPhase x.phase → s.lock ≠ some e') _ _ _
        (fun _ => hlock) (fun e' _ => hi.net_off_lock e')
    · exact lift_exp (P := fun e' x => (x.phase = .commitLanded ∨ x.phase = .commitFailed) →
        s.lock = some e') _ _ _ (by intro h; cases h <;> contradiction)
        (fun e' _ => hi.commit_holds_lock e')
  case localLand e hlock hp hm =>
    refine ⟨fun a ha => Or.inl (hi.receipts_landed a ha), ?_, hi.agent_kept, hi.cursor_le_sha,
      ?_, hi.sync_le_sha, hi.heads_scoped, ?_, ?_⟩
    · exact lift_exp (P := fun e' x => (x.phase = .landed ∨ x.phase = .commitLanded) →
        s.landed x.attempt ∨ x.attempt = (s.exps e).attempt) _ _ _ (fun _ => Or.inr rfl)
        (fun e' _ h => Or.inl (hi.phase_landed e' h))
    · exact lift_exp (P := fun _ x => x.fetched ≤ s.sha) _ _ _ (hi.fetched_le_sha e)
        (fun e' _ => hi.fetched_le_sha e')
    · exact lift_exp (P := fun e' x => NetPhase x.phase → s.lock ≠ some e') _ _ _
        (fun _ => hlock) (fun e' _ => hi.net_off_lock e')
    · exact lift_exp (P := fun e' x => (x.phase = .commitLanded ∨ x.phase = .commitFailed) →
        s.lock = some e') _ _ _ (by intro h; cases h <;> contradiction)
        (fun e' _ => hi.commit_holds_lock e')
  case localFail e hlock hp hm =>
    refine ⟨hi.receipts_landed, ?_, hi.agent_kept, hi.cursor_le_sha, ?_, hi.sync_le_sha,
      hi.heads_scoped, ?_, ?_⟩
    · exact lift_exp (P := fun e' x => (x.phase = .landed ∨ x.phase = .commitLanded) →
        s.landed x.attempt) _ _ _ (by intro h; cases h <;> contradiction)
        (fun e' _ => hi.phase_landed e')
    · exact lift_exp (P := fun _ x => x.fetched ≤ s.sha) _ _ _ (hi.fetched_le_sha e)
        (fun e' _ => hi.fetched_le_sha e')
    · exact lift_exp (P := fun e' x => NetPhase x.phase → s.lock ≠ some e') _ _ _
        (fun _ => hlock) (fun e' _ => hi.net_off_lock e')
    · exact lift_exp (P := fun e' x => (x.phase = .commitLanded ∨ x.phase = .commitFailed) →
        s.lock = some e') _ _ _ (by intro h; cases h <;> contradiction)
        (fun e' _ => hi.commit_holds_lock e')
  case acquireLanded e hlock hp =>
    refine ⟨hi.receipts_landed, ?_, hi.agent_kept, hi.cursor_le_sha, ?_, hi.sync_le_sha,
      hi.heads_scoped, ?_, ?_⟩
    · exact lift_exp (P := fun e' x => (x.phase = .landed ∨ x.phase = .commitLanded) →
        s.landed x.attempt) _ _ _ (fun _ => hi.phase_landed e (Or.inl hp))
        (fun e' _ => hi.phase_landed e')
    · exact lift_exp (P := fun _ x => x.fetched ≤ s.sha) _ _ _ (hi.fetched_le_sha e)
        (fun e' _ => hi.fetched_le_sha e')
    · exact lift_exp (P := fun e' x => NetPhase x.phase → some e ≠ some e') _ _ _
        (by intro h; rcases h with h | h | h | h <;> contradiction)
        (fun e' hne _ h => hne (Option.some.inj h).symm)
    · exact lift_exp (P := fun e' x => (x.phase = .commitLanded ∨ x.phase = .commitFailed) →
        some e = some e') _ _ _ (fun _ => rfl)
        (fun e' _ h => by have := hi.commit_holds_lock e' h; rw [hlock] at this; cases this)
  case acquireFailed e hlock hp =>
    refine ⟨hi.receipts_landed, ?_, hi.agent_kept, hi.cursor_le_sha, ?_, hi.sync_le_sha,
      hi.heads_scoped, ?_, ?_⟩
    · exact lift_exp (P := fun e' x => (x.phase = .landed ∨ x.phase = .commitLanded) →
        s.landed x.attempt) _ _ _ (by intro h; cases h <;> contradiction)
        (fun e' _ => hi.phase_landed e')
    · exact lift_exp (P := fun _ x => x.fetched ≤ s.sha) _ _ _ (hi.fetched_le_sha e)
        (fun e' _ => hi.fetched_le_sha e')
    · exact lift_exp (P := fun e' x => NetPhase x.phase → some e ≠ some e') _ _ _
        (by intro h; rcases h with h | h | h | h <;> contradiction)
        (fun e' hne _ h => hne (Option.some.inj h).symm)
    · exact lift_exp (P := fun e' x => (x.phase = .commitLanded ∨ x.phase = .commitFailed) →
        some e = some e') _ _ _ (fun _ => rfl)
        (fun e' _ h => by have := hi.commit_holds_lock e' h; rw [hlock] at this; cases this)
  case commitLanded e hlock hp =>
    refine ⟨?_, ?_, hi.agent_kept, ?_, ?_, hi.sync_le_sha, hi.heads_scoped, ?_, ?_⟩
    · intro a ha
      rcases ha with ha | rfl
      · exact hi.receipts_landed a ha
      · exact hi.phase_landed e (Or.inr hp)
    · exact lift_exp (P := fun e' x => (x.phase = .landed ∨ x.phase = .commitLanded) →
        s.landed x.attempt) _ _ _ (by intro h; cases h <;> contradiction)
        (fun e' _ => hi.phase_landed e')
    · exact Nat.max_le.2 ⟨hi.cursor_le_sha, hi.fetched_le_sha e⟩
    · exact lift_exp (P := fun _ x => x.fetched ≤ s.sha) _ _ _ (hi.fetched_le_sha e)
        (fun e' _ => hi.fetched_le_sha e')
    · exact lift_exp (P := fun e' x => NetPhase x.phase → (none : Option E) ≠ some e') _ _ _
        (fun _ h => by cases h) (fun _ _ _ h => by cases h)
    · refine lift_exp (P := fun e' x => (x.phase = .commitLanded ∨ x.phase = .commitFailed) →
        (none : Option E) = some e') _ _ _ (by intro h; cases h <;> contradiction) ?_
      intro e' hne h
      have := hi.commit_holds_lock e' h
      rw [hlock] at this
      exact absurd (Option.some.inj this).symm hne
  case commitFailed e hlock hp =>
    refine ⟨hi.receipts_landed, ?_, hi.agent_kept, hi.cursor_le_sha, ?_, hi.sync_le_sha,
      hi.heads_scoped, ?_, ?_⟩
    · exact lift_exp (P := fun e' x => (x.phase = .landed ∨ x.phase = .commitLanded) →
        s.landed x.attempt) _ _ _ (by intro h; cases h <;> contradiction)
        (fun e' _ => hi.phase_landed e')
    · exact lift_exp (P := fun _ x => x.fetched ≤ s.sha) _ _ _ (hi.fetched_le_sha e)
        (fun e' _ => hi.fetched_le_sha e')
    · exact lift_exp (P := fun e' x => NetPhase x.phase → (none : Option E) ≠ some e') _ _ _
        (fun _ h => by cases h) (fun _ _ _ h => by cases h)
    · refine lift_exp (P := fun e' x => (x.phase = .commitLanded ∨ x.phase = .commitFailed) →
        (none : Option E) = some e') _ _ _ (by intro h; cases h <;> contradiction) ?_
      intro e' hne h
      have := hi.commit_holds_lock e' h
      rw [hlock] at this
      exact absurd (Option.some.inj this).symm hne
  case agentCommit hlock =>
    exact ⟨hi.receipts_landed, hi.phase_landed,
      fun c hc => hc.elim (fun h => Or.inl (hi.agent_kept c h)) Or.inr,
      hi.cursor_le_sha, hi.fetched_le_sha, hi.sync_le_sha, hi.heads_scoped, hi.net_off_lock,
      hi.commit_holds_lock⟩
  case syncFetch h =>
    refine ⟨hi.receipts_landed, hi.phase_landed, hi.agent_kept, hi.cursor_le_sha,
      hi.fetched_le_sha, ?_, hi.heads_scoped, hi.net_off_lock, hi.commit_holds_lock⟩
    intro f hf
    cases hf
    exact Nat.le_refl _
  case syncCommit f hlock h =>
    refine ⟨hi.receipts_landed, hi.phase_landed, hi.agent_kept,
      Nat.max_le.2 ⟨hi.cursor_le_sha, hi.sync_le_sha f h⟩, hi.fetched_le_sha, ?_,
      hi.heads_scoped, hi.net_off_lock, hi.commit_holds_lock⟩
    intro f' hf'
    cases hf'
  case advanceWorktree htarget hff =>
    refine ⟨hi.receipts_landed, hi.phase_landed, hi.agent_kept, hi.cursor_le_sha,
      hi.fetched_le_sha, hi.sync_le_sha, ?_, hi.net_off_lock, hi.commit_holds_lock⟩
    intro l hl
    show upd s.heads s.checkedOut s.cursor l = 0
    rw [htarget, upd_other _ _ hl]
    exact hi.heads_scoped l hl
  case checkout l =>
    exact ⟨hi.receipts_landed, hi.phase_landed, hi.agent_kept, hi.cursor_le_sha,
      hi.fetched_le_sha, hi.sync_le_sha, hi.heads_scoped, hi.net_off_lock, hi.commit_holds_lock⟩
  case humanPush b n =>
    exact ⟨hi.receipts_landed, hi.phase_landed, hi.agent_kept, hi.cursor_le_sha,
      hi.fetched_le_sha, hi.sync_le_sha, hi.heads_scoped, hi.net_off_lock, hi.commit_holds_lock⟩
  case humanMerge =>
    exact ⟨hi.receipts_landed, hi.phase_landed, hi.agent_kept,
      Nat.le_succ_of_le hi.cursor_le_sha, fun e => Nat.le_succ_of_le (hi.fetched_le_sha e),
      fun f hf => Nat.le_succ_of_le (hi.sync_le_sha f hf), hi.heads_scoped, hi.net_off_lock,
      hi.commit_holds_lock⟩

theorem safetyInv_reachable {markerOf : E → M} {target : L} {s : State E B L M}
    (h : Reachable markerOf target s) : SafetyInv target s := by
  induction h with
  | init s hs => exact safetyInv_init hs
  | step s s' _ hst ih => exact safetyInv_step ih hst

/-! ### Attempt-id freshness -/

/-- Every landed attempt id and every in-flight export's attempt id was already reserved. -/
structure FreshInv (s : State E B L M) : Prop where
  landed_lt : ∀ a, s.landed a → a < s.nextAttempt
  active_lt : ∀ e, (s.exps e).phase ≠ .idle → (s.exps e).attempt < s.nextAttempt

omit [DecidableEq E] [DecidableEq B] [DecidableEq L] in
theorem freshInv_init {s : State E B L M} (h : Init s) : FreshInv s where
  landed_lt a ha := absurd ha (h.no_landed a)
  active_lt e he := absurd (h.all_idle e) he

theorem freshInv_step {markerOf : E → M} {target : L} {s s' : State E B L M}
    (hi : FreshInv s) (h : Step markerOf target s s') : FreshInv s' := by
  cases h
  case beginExport e b m hlock hidle =>
    exact ⟨fun a ha => Nat.lt_succ_of_lt (hi.landed_lt a ha),
      lift_exp (P := fun _ x => x.phase ≠ .idle → x.attempt < s.nextAttempt + 1) _ _ _
        (fun _ => Nat.lt_succ_self _) (fun e' _ hp => Nat.lt_succ_of_lt (hi.active_lt e' hp))⟩
  case observeOk e hlock hp hm hguard =>
    exact ⟨hi.landed_lt, lift_exp (P := fun _ x => x.phase ≠ .idle → x.attempt < s.nextAttempt)
      _ _ _ (fun _ => hi.active_lt e (by rw [hp]; intro h; cases h)) (fun e' _ => hi.active_lt e')⟩
  case observeRefuse e hlock hp hm hguard =>
    exact ⟨hi.landed_lt, lift_exp (P := fun _ x => x.phase ≠ .idle → x.attempt < s.nextAttempt)
      _ _ _ (fun _ => hi.active_lt e (by rw [hp]; intro h; cases h)) (fun e' _ => hi.active_lt e')⟩
  case pushLand e ack hlock hp hm hlease =>
    have hact := hi.active_lt e (by rw [hp]; intro h; cases h)
    refine ⟨fun a ha => ha.elim (hi.landed_lt a) (fun h => by rw [h]; exact hact), ?_⟩
    exact lift_exp (P := fun _ x => x.phase ≠ .idle → x.attempt < s.nextAttempt)
      _ _ _ (fun _ => hact) (fun e' _ => hi.active_lt e')
  case pushFail e hlock hp hm =>
    exact ⟨hi.landed_lt, lift_exp (P := fun _ x => x.phase ≠ .idle → x.attempt < s.nextAttempt)
      _ _ _ (fun _ => hi.active_lt e (by rw [hp]; intro h; cases h)) (fun e' _ => hi.active_lt e')⟩
  case localLand e hlock hp hm =>
    have hact := hi.active_lt e (by rw [hp]; intro h; cases h)
    refine ⟨fun a ha => ha.elim (hi.landed_lt a) (fun h => by rw [h]; exact hact), ?_⟩
    exact lift_exp (P := fun _ x => x.phase ≠ .idle → x.attempt < s.nextAttempt)
      _ _ _ (fun _ => hact) (fun e' _ => hi.active_lt e')
  case localFail e hlock hp hm =>
    exact ⟨hi.landed_lt, lift_exp (P := fun _ x => x.phase ≠ .idle → x.attempt < s.nextAttempt)
      _ _ _ (fun _ => hi.active_lt e (by rw [hp]; intro h; cases h)) (fun e' _ => hi.active_lt e')⟩
  case acquireLanded e hlock hp =>
    exact ⟨hi.landed_lt, lift_exp (P := fun _ x => x.phase ≠ .idle → x.attempt < s.nextAttempt)
      _ _ _ (fun _ => hi.active_lt e (by rw [hp]; intro h; cases h)) (fun e' _ => hi.active_lt e')⟩
  case acquireFailed e hlock hp =>
    exact ⟨hi.landed_lt, lift_exp (P := fun _ x => x.phase ≠ .idle → x.attempt < s.nextAttempt)
      _ _ _ (fun _ => hi.active_lt e (by rw [hp]; intro h; cases h)) (fun e' _ => hi.active_lt e')⟩
  case commitLanded e hlock hp =>
    exact ⟨hi.landed_lt, lift_exp (P := fun _ x => x.phase ≠ .idle → x.attempt < s.nextAttempt)
      _ _ _ (fun h => (h rfl).elim) (fun e' _ => hi.active_lt e')⟩
  case commitFailed e hlock hp =>
    exact ⟨hi.landed_lt, lift_exp (P := fun _ x => x.phase ≠ .idle → x.attempt < s.nextAttempt)
      _ _ _ (fun h => (h rfl).elim) (fun e' _ => hi.active_lt e')⟩
  all_goals exact ⟨hi.landed_lt, hi.active_lt⟩

theorem freshInv_reachable {markerOf : E → M} {target : L} {s : State E B L M}
    (h : Reachable markerOf target s) : FreshInv s := by
  induction h with
  | init s hs => exact freshInv_init hs
  | step s s' _ hst ih => exact freshInv_step ih hst

/-- Attempt ids are fresh: in every reachable state the next attempt id has never landed, so
    a receipt can never be justified by an earlier attempt that reused its id. -/
theorem next_attempt_unlanded {markerOf : E → M} {target : L} {s : State E B L M}
    (h : Reachable markerOf target s) : ¬ s.landed s.nextAttempt :=
  fun hl => Nat.lt_irrefl _ ((freshInv_reachable h).landed_lt _ hl)

/-! ### Owner invariant (needs per-exporter markers) -/

structure OwnerInv (markerOf : E → M) (s : State E B L M) : Prop where
  tips_wf : ∀ b t, s.tips b = some t → TipWf markerOf t
  ready_ok : ∀ e, (s.exps e).phase = .ready → OkObs (markerOf e) (s.exps e).observed
  no_clobber : ∀ e a, ¬ s.clobbered e a

omit [DecidableEq E] [DecidableEq B] [DecidableEq L] in
theorem ownerInv_init {markerOf : E → M} {s : State E B L M} (h : Init s) :
    OwnerInv markerOf s where
  tips_wf b t ht := by rw [h.no_tips b] at ht; cases ht
  ready_ok e he := by rw [h.all_idle e] at he; cases he
  no_clobber := h.no_clobber

omit [DecidableEq E] [DecidableEq B] [DecidableEq L] in
/-- The core of owner isolation: a lease-checked push over a guard-approved observation
    never overwrites a foreign tip, provided markers are unique per exporter. -/
theorem no_foreign_overwrite {markerOf : E → M} (hinj : Injective markerOf)
    {e : E} {cur : Option (Tip E M)} {a : Author E}
    (hwf : ∀ t, cur = some t → TipWf markerOf t) (hok : OkObs (markerOf e) cur) :
    ¬ Foreign e cur a := by
  intro hf
  unfold Foreign at hf
  unfold OkObs at hok
  obtain ⟨t, hcur, hta, hne⟩ := hf
  rcases hok with hnone | ⟨t', hcur', hmk⟩
  · rw [hnone] at hcur; cases hcur
  · rw [hcur] at hcur'
    cases hcur'
    have hw := hwf t hcur
    cases hauth : t.author with
    | human =>
      have := hw.1 hauth
      rw [hmk] at this
      cases this
    | exporter e'' =>
      have := hw.2 e'' hauth
      rw [hmk] at this
      have heq : e = e'' := hinj _ _ (Option.some.inj this)
      subst heq
      rw [hauth] at hta
      exact hne hta.symm

theorem ownerInv_step {markerOf : E → M} {target : L} (hinj : Injective markerOf)
    {s s' : State E B L M} (hi : OwnerInv markerOf s) (h : Step markerOf target s s') :
    OwnerInv markerOf s' := by
  cases h
  case observeOk e hlock hp hm hguard =>
    refine ⟨hi.tips_wf, ?_, hi.no_clobber⟩
    exact lift_exp (P := fun e' x => x.phase = .ready → OkObs (markerOf e') x.observed) _ _ _
      (fun _ => hguard) (fun e' _ => hi.ready_ok e')
  case pushLand e ack hlock hp hm hlease =>
    refine ⟨?_, ?_, ?_⟩
    · intro b t ht
      change upd s.tips (s.exps e).branch _ b = some t at ht
      by_cases hb : b = (s.exps e).branch
      · subst hb
        rw [upd_same] at ht
        cases ht
        unfold TipWf
        refine ⟨(fun h => by cases h), fun e'' h => ?_⟩
        cases h
        rfl
      · rw [upd_other _ _ hb] at ht
        exact hi.tips_wf b t ht
    · exact lift_exp (P := fun e' x => x.phase = .ready → OkObs (markerOf e') x.observed) _ _ _
        (by cases ack <;> (intro h; cases h)) (fun e' _ => hi.ready_ok e')
    · intro e' a hc
      rcases hc with hc | ⟨rfl, hf⟩
      · exact hi.no_clobber e' a hc
      · have hok := hi.ready_ok e' hp
        rw [← hlease] at hok
        exact no_foreign_overwrite hinj (fun t ht => hi.tips_wf _ t ht) hok hf
  case humanPush b n =>
    refine ⟨?_, hi.ready_ok, hi.no_clobber⟩
    intro b' t ht
    change upd s.tips b _ b' = some t at ht
    by_cases hb : b' = b
    · subst hb
      rw [upd_same] at ht
      cases ht
      unfold TipWf
      exact ⟨fun _ => rfl, fun e h => by cases h⟩
    · rw [upd_other _ _ hb] at ht
      exact hi.tips_wf b' t ht
  case beginExport e b m hlock hidle =>
    exact ⟨hi.tips_wf, lift_exp (P := fun e' x => x.phase = .ready → OkObs (markerOf e') x.observed)
      _ _ _ (fun h => by cases h) (fun e' _ => hi.ready_ok e'), hi.no_clobber⟩
  case observeRefuse e hlock hp hm hguard =>
    exact ⟨hi.tips_wf, lift_exp (P := fun e' x => x.phase = .ready → OkObs (markerOf e') x.observed)
      _ _ _ (fun h => by cases h) (fun e' _ => hi.ready_ok e'), hi.no_clobber⟩
  case pushFail e hlock hp hm =>
    exact ⟨hi.tips_wf, lift_exp (P := fun e' x => x.phase = .ready → OkObs (markerOf e') x.observed)
      _ _ _ (fun h => by cases h) (fun e' _ => hi.ready_ok e'), hi.no_clobber⟩
  case localLand e hlock hp hm =>
    exact ⟨hi.tips_wf, lift_exp (P := fun e' x => x.phase = .ready → OkObs (markerOf e') x.observed)
      _ _ _ (fun h => by cases h) (fun e' _ => hi.ready_ok e'), hi.no_clobber⟩
  case localFail e hlock hp hm =>
    exact ⟨hi.tips_wf, lift_exp (P := fun e' x => x.phase = .ready → OkObs (markerOf e') x.observed)
      _ _ _ (fun h => by cases h) (fun e' _ => hi.ready_ok e'), hi.no_clobber⟩
  case acquireLanded e hlock hp =>
    exact ⟨hi.tips_wf, lift_exp (P := fun e' x => x.phase = .ready → OkObs (markerOf e') x.observed)
      _ _ _ (fun h => by cases h) (fun e' _ => hi.ready_ok e'), hi.no_clobber⟩
  case acquireFailed e hlock hp =>
    exact ⟨hi.tips_wf, lift_exp (P := fun e' x => x.phase = .ready → OkObs (markerOf e') x.observed)
      _ _ _ (fun h => by cases h) (fun e' _ => hi.ready_ok e'), hi.no_clobber⟩
  case commitLanded e hlock hp =>
    exact ⟨hi.tips_wf, lift_exp (P := fun e' x => x.phase = .ready → OkObs (markerOf e') x.observed)
      _ _ _ (fun h => by cases h) (fun e' _ => hi.ready_ok e'), hi.no_clobber⟩
  case commitFailed e hlock hp =>
    exact ⟨hi.tips_wf, lift_exp (P := fun e' x => x.phase = .ready → OkObs (markerOf e') x.observed)
      _ _ _ (fun h => by cases h) (fun e' _ => hi.ready_ok e'), hi.no_clobber⟩
  all_goals exact ⟨hi.tips_wf, hi.ready_ok, hi.no_clobber⟩

theorem ownerInv_reachable {markerOf : E → M} {target : L} (hinj : Injective markerOf)
    {s : State E B L M} (h : Reachable markerOf target s) : OwnerInv markerOf s := by
  induction h with
  | init s hs => exact ownerInv_init hs
  | step s s' _ hst ih => exact ownerInv_step hinj ih hst

/-! ### Main theorems -/

/-- **Theorem 1 (#2, #23).** In every reachable state, every export receipt belongs to an
    attempt whose push or local ref update really landed. A failed, rejected or timed-out
    attempt never gets a receipt. -/
theorem receipt_requires_landed_export {markerOf : E → M} {target : L} {s : State E B L M}
    (h : Reachable markerOf target s) : ∀ a, s.receipts a → s.landed a :=
  (safetyInv_reachable h).receipts_landed

/-- **Theorem 2 (#1).** With per-exporter owner markers, no exporter ever force-pushes over
    a remote tip authored by a peer exporter or a human, in any reachable state. -/
theorem owner_isolated_force_push {markerOf : E → M} {target : L} (hinj : Injective markerOf)
    {s : State E B L M} (h : Reachable markerOf target s) : ∀ e a, ¬ s.clobbered e a :=
  (ownerInv_reachable hinj h).no_clobber

/-- **Theorem 3 (#3, #12).** From any reachable state, every step (including an export's
    post-network commit racing agents and `auto_sync`) keeps every store commit and never
    regresses the tracking cursor; in every reachable state every agent commit is on the
    store, the cursor never runs ahead of the remote, and no exporter holds the writer lock
    while it does network Git. -/
theorem offlock_no_lost_commits {markerOf : E → M} {target : L} {s s' : State E B L M}
    (h : Reachable markerOf target s) (hst : Step markerOf target s s') :
    (∀ c, s.commits c → s'.commits c) ∧ s.cursor ≤ s'.cursor ∧
    (∀ c, s'.agentCommits c → s'.commits c) ∧ s'.cursor ≤ s'.sha ∧
    (∀ e, NetPhase (s'.exps e).phase → s'.lock ≠ some e) := by
  have hi := safetyInv_reachable (Reachable.step s s' h hst)
  exact ⟨step_commits_mono hst, step_cursor_mono hst, hi.agent_kept, hi.cursor_le_sha,
    hi.net_off_lock⟩

/-- **Theorem 4 (#19).** `advance_worktree` never moves a checked-out branch other than the
    configured target: every non-target local head keeps its initial value. -/
theorem worktree_advance_scoped {markerOf : E → M} {target : L} {s : State E B L M}
    (h : Reachable markerOf target s) : ∀ l, l ≠ target → s.heads l = 0 :=
  (safetyInv_reachable h).heads_scoped

/-! ### Planted bugs, proved -/

/-- **Bug (`git_export_safety_bug_shared_owner_marker`).** If two distinct exporters share a
    marker, the real protocol's guard and lease both pass over the peer's tip, and the push
    clobbers it: the injectivity hypothesis of Theorem 2 is necessary. -/
theorem shared_marker_clobbers_peer {markerOf : E → M} {target : L}
    (s : State E B L M) (e1 e2 : E) (n : Nat)
    (hne : e1 ≠ e2) (hshared : markerOf e1 = markerOf e2)
    (hlock : s.lock ≠ some e2) (hp : (s.exps e2).phase = .snapped)
    (hm : (s.exps e2).mode = .push)
    (htip : s.tips (s.exps e2).branch = some ⟨some (markerOf e1), .exporter e1, n⟩) :
    ∃ s1 s2, Step markerOf target s s1 ∧ Step markerOf target s1 s2 ∧
      s2.clobbered e2 (.exporter e1) := by
  have hguard : OkObs (markerOf e2) (s.tips (s.exps e2).branch) :=
    Or.inr ⟨_, htip, by rw [hshared]⟩
  refine ⟨_, _, Step.observeOk s e2 hlock hp hm hguard,
    Step.pushLand _ e2 true hlock (by simp) (by simp [hm]) (by simp), ?_⟩
  refine Or.inr ⟨rfl, ⟨some (markerOf e1), .exporter e1, n⟩, ?_, rfl, ?_⟩
  · simpa using htip
  · intro h
    cases h
    exact hne rfl

/-- Buggy push that drops `--force-with-lease`. -/
def pushNoLease {E B L M : Type} [DecidableEq E] [DecidableEq B]
    (markerOf : E → M) (s : State E B L M) (e : E) : State E B L M :=
  { s with
    tips := upd s.tips (s.exps e).branch (some ⟨some (markerOf e), .exporter e, (s.exps e).attempt⟩)
    landed := fun a => s.landed a ∨ a = (s.exps e).attempt
    clobbered := fun e' a => s.clobbered e' a ∨ (e' = e ∧ Foreign e (s.tips (s.exps e).branch) a)
    exps := upd s.exps e { s.exps e with phase := .landed } }

omit [DecidableEq L] in
/-- **Bug (`git_export_safety_bug_drop_lease`).** Without the lease, a human commit pushed
    after the guard observed the branch is clobbered. -/
theorem dropped_lease_clobbers_human {markerOf : E → M} (s : State E B L M) (e : E) (n : Nat)
    (htip : s.tips (s.exps e).branch = some ⟨none, .human, n⟩) :
    (pushNoLease markerOf s e).clobbered e .human :=
  Or.inr ⟨rfl, ⟨none, .human, n⟩, htip, rfl, fun h => by cases h⟩

/-- Buggy begin that records the receipt together with the snapshot. -/
def beginReceiptFirst {E B L M : Type} [DecidableEq E]
    (s : State E B L M) (e : E) (b : B) (m : Mode) : State E B L M :=
  { s with
    receipts := fun a => s.receipts a ∨ a = s.nextAttempt
    exps := upd s.exps e
      { phase := .snapped, mode := m, branch := b, attempt := s.nextAttempt,
        snapCommits := s.commits, observed := none, fetched := s.cursor }
    nextAttempt := s.nextAttempt + 1 }

/-- **Bug (`git_export_safety_bug_receipt_before_push`).** Recording the receipt before the
    push leaves a receipt for an attempt that has not landed, and a failing push keeps it
    unlanded: from ANY reachable state, the buggy begin followed by a failed ref update
    leaves a receipt for an attempt that never landed. -/
theorem receipt_before_push_unlanded {markerOf : E → M} {target : L}
    (s : State E B L M) (e : E) (b : B) (hr : Reachable markerOf target s)
    (hlock : s.lock ≠ some e) :
    let s1 := beginReceiptFirst s e b .localRef
    ∃ s2, Step markerOf target s1 s2 ∧ s2.receipts s.nextAttempt ∧ ¬ s2.landed s.nextAttempt := by
  intro s1
  refine ⟨_, Step.localFail s1 e hlock (by simp [s1, beginReceiptFirst])
    (by simp [s1, beginReceiptFirst]), Or.inr rfl, next_attempt_unlanded hr⟩

/-- Buggy post-network commit that writes back the pre-network snapshot. -/
def commitStale {E B L M : Type} [DecidableEq E] (s : State E B L M) (e : E) : State E B L M :=
  { s with
    commits := (s.exps e).snapCommits
    receipts := fun a => s.receipts a ∨ a = (s.exps e).attempt
    cursor := (s.exps e).fetched
    lock := none
    exps := upd s.exps e { s.exps e with phase := .idle } }

omit [DecidableEq B] [DecidableEq L] in
/-- **Bug (`git_export_safety_bug_stale_snapshot_writeback`).** An agent commit that landed
    during the off-lock window is lost by the stale write-back. -/
theorem stale_writeback_loses_commit (s : State E B L M) (e : E) (c : Nat)
    (hagent : s.agentCommits c) (hnot : ¬ (s.exps e).snapCommits c) :
    (commitStale s e).agentCommits c ∧ ¬ (commitStale s e).commits c :=
  ⟨hagent, hnot⟩

omit [DecidableEq B] [DecidableEq L] in
/-- **Bug (`git_export_safety_bug_stale_snapshot_writeback`).** If `auto_sync` advanced the
    cursor past the export's fetched sha, the stale write-back regresses it. -/
theorem stale_writeback_regresses_cursor (s : State E B L M) (e : E)
    (hover : (s.exps e).fetched < s.cursor) :
    (commitStale s e).cursor < s.cursor :=
  hover

/-- Buggy `advance_worktree` that fast-forwards whatever branch is checked out. -/
def advanceAny {E B L M : Type} [DecidableEq L] (s : State E B L M) : State E B L M :=
  { s with heads := upd s.heads s.checkedOut s.cursor }

omit [DecidableEq E] [DecidableEq B] in
/-- **Bug (`git_export_safety_bug_advance_any_checkout`).** With a non-target branch checked
    out, the buggy advance moves it. -/
theorem advance_any_checkout_moves_foreign_branch {target : L} (s : State E B L M)
    (hco : s.checkedOut ≠ target) (hff : s.heads s.checkedOut < s.cursor) :
    (advanceAny s).heads s.checkedOut ≠ s.heads s.checkedOut ∧ s.checkedOut ≠ target := by
  refine ⟨?_, hco⟩
  show upd s.heads s.checkedOut s.cursor s.checkedOut ≠ s.heads s.checkedOut
  rw [upd_same]
  exact Nat.ne_of_gt hff

/-! ### Crash-atomic tracking ref publication -/

/-- The durable references to one Git sync commit, including its SHA lookup. -/
structure TrackingPublication where
  trackingRef : Nat
  cursor : Nat
  shaMapping : Nat

/-- The effective publication resolves an interrupted sync from its prepared graph commit. -/
inductive TrackingReachable : TrackingPublication → Prop where
  | initial : TrackingReachable ⟨0, 0, 0⟩
  | rollback {s} : TrackingReachable s → TrackingReachable s
  | publish {s} (commit : Nat) : TrackingReachable s →
      TrackingReachable ⟨commit, commit, commit⟩

theorem tracking_cursor_atomic {s : TrackingPublication} (h : TrackingReachable s) :
    s.trackingRef = s.cursor ∧ s.cursor = s.shaMapping := by
  induction h with
  | initial => exact ⟨rfl, rfl⟩
  | rollback _ ih => exact ih
  | publish _ _ _ => exact ⟨rfl, rfl⟩

/-- A crash after a cursor-only write exposes a cursor that disagrees with the tracking ref. -/
theorem torn_cursor_breaks_atomicity (oldCommit newCommit : Nat) (h : oldCommit ≠ newCommit) :
    ¬ TrackingReachable ⟨oldCommit, newCommit, newCommit⟩ := by
  intro reachable
  exact h (tracking_cursor_atomic reachable).1

/-- A prepared Git sync is eligible for recovery only at the exact ref head it describes. -/
def recoverPreparedCursor (head storedCursor : Nat) (prepared : Option Nat) : Nat :=
  if prepared = some head then head else storedCursor

theorem prepared_cursor_repairs_interrupted_sync (head storedCursor : Nat) :
    recoverPreparedCursor head storedCursor (some head) = head := by
  simp [recoverPreparedCursor]

theorem uncommitted_preparation_preserves_cursor (head storedCursor attempted : Nat)
    (h : attempted ≠ head) :
    recoverPreparedCursor head storedCursor (some attempted) = storedCursor := by
  simp [recoverPreparedCursor, h]

/-! ### Fail-closed surgical export & stale hidden-ref safety (#307) -/

/-- Disk state of one file relative to the surgical export base snapshot. -/
inductive FileVer where
  | absent
  | base
  | drifted
  | exported
  deriving DecidableEq

/-- State of fail-closed surgical export over an arbitrary file-path domain `F`. -/
structure SurgicalState (F : Type) where
  headSha : Nat
  baseSha : Nat
  isNewFile : F → Prop
  disk : F → FileVer
  ownedByNewer : F → Prop
  clobberedNewer : F → Prop
  baseShaViolation : Prop

/-- Whether a file can be written by fail-closed surgical export without clobbering drift. -/
def FileCanWrite {F : Type} (s : SurgicalState F) (f : F) : Prop :=
  (s.isNewFile f ∧ (s.disk f = .absent ∨ s.disk f = .exported)) ∨
  (¬ s.isNewFile f ∧ (s.disk f = .base ∨ s.disk f = .exported))

/-- Every state transition of fail-closed surgical export (`export_surgical_verified` +
    `export_branch_anchored`), for arbitrary file-path sets `changed : F → Prop`. -/
inductive SurgicalStep {F : Type} [DecidableEq F] :
    SurgicalState F → SurgicalState F → Prop where
  /-- A newer Git commit advances `HEAD` and writes file `f` on disk. -/
  | gitCommitNewer (s : SurgicalState F) (f : F) :
      SurgicalStep s
        { s with
          headSha := s.headSha + 1
          disk := upd s.disk f .drifted
          ownedByNewer := fun x => s.ownedByNewer x ∨ x = f }
  /-- An uncommitted human edit modifies `f` on disk without advancing `HEAD`. -/
  | humanEdit (s : SurgicalState F) (f : F) :
      SurgicalStep s
        { s with
          disk := upd s.disk f .drifted
          ownedByNewer := fun x => s.ownedByNewer x ∨ x = f }
  /-- Two-phase surgical export succeeds only when `HEAD = baseSha` AND every changed file
      passes `FileCanWrite`. -/
  | surgicalExportOk (s : SurgicalState F) (changed : F → Prop) [DecidablePred changed]
      (hsha : s.headSha = s.baseSha)
      (hfiles : ∀ f, changed f → FileCanWrite s f) :
      SurgicalStep s
        { s with
          disk := fun f => if changed f then .exported else s.disk f
          clobberedNewer := fun f => s.clobberedNewer f ∨ (changed f ∧ s.ownedByNewer f)
          baseShaViolation := s.baseShaViolation ∨ s.headSha ≠ s.baseSha }
  /-- Base-SHA mismatch: fail closed with ZERO disk writes. -/
  | surgicalExportRefuseSha (s : SurgicalState F) (hsha : s.headSha ≠ s.baseSha) :
      SurgicalStep s s
  /-- Splice miss or unexpected existing file on any changed file: fail closed with ZERO disk writes. -/
  | surgicalExportRefuseConflict (s : SurgicalState F) (changed : F → Prop)
      (hmiss : ∃ f, changed f ∧ ¬ FileCanWrite s f) :
      SurgicalStep s s
  /-- Base-anchored branch export runs in an isolated temp worktree at `baseSha` and never
      mutates the caller checkout. -/
  | anchoredBranchExport (s : SurgicalState F) (changed : F → Prop) :
      SurgicalStep s s

structure SurgicalInit {F : Type} (s : SurgicalState F) : Prop where
  head_eq_base : s.headSha = s.baseSha
  disk_matches_base : ∀ f, (s.isNewFile f → s.disk f = .absent) ∧ (¬ s.isNewFile f → s.disk f = .base)
  no_newer : ∀ f, ¬ s.ownedByNewer f
  no_clobber : ∀ f, ¬ s.clobberedNewer f
  no_sha_violation : ¬ s.baseShaViolation

inductive SurgicalReachable {F : Type} [DecidableEq F] : SurgicalState F → Prop where
  | init (s : SurgicalState F) : SurgicalInit s → SurgicalReachable s
  | step (s s' : SurgicalState F) :
      SurgicalReachable s → SurgicalStep s s' → SurgicalReachable s'

structure SurgicalInv {F : Type} (s : SurgicalState F) : Prop where
  newer_is_drifted : ∀ f, s.ownedByNewer f → s.disk f = .drifted
  no_clobber : ∀ f, ¬ s.clobberedNewer f
  no_sha_violation : ¬ s.baseShaViolation

theorem surgicalInv_init {F : Type} {s : SurgicalState F} (h : SurgicalInit s) :
    SurgicalInv s where
  newer_is_drifted f hf := absurd hf (h.no_newer f)
  no_clobber := h.no_clobber
  no_sha_violation := h.no_sha_violation

theorem surgicalInv_step {F : Type} [DecidableEq F] {s s' : SurgicalState F}
    (hi : SurgicalInv s) (hst : SurgicalStep s s') : SurgicalInv s' := by
  cases hst with
  | gitCommitNewer f =>
    refine ⟨?_, hi.no_clobber, hi.no_sha_violation⟩
    intro x hx
    by_cases hxf : x = f
    · subst hxf; exact upd_same _ _ _
    · show upd s.disk f .drifted x = .drifted
      rw [upd_other _ _ hxf]
      rcases hx with hx | hx
      · exact hi.newer_is_drifted x hx
      · exact absurd hx hxf
  | humanEdit f =>
    refine ⟨?_, hi.no_clobber, hi.no_sha_violation⟩
    intro x hx
    by_cases hxf : x = f
    · subst hxf; exact upd_same _ _ _
    · show upd s.disk f .drifted x = .drifted
      rw [upd_other _ _ hxf]
      rcases hx with hx | hx
      · exact hi.newer_is_drifted x hx
      · exact absurd hx hxf
  | surgicalExportOk changed hsha hfiles =>
    have hdisj : ∀ f, changed f → ¬ s.ownedByNewer f := by
      intro f hchg hnew
      have hdrift := hi.newer_is_drifted f hnew
      have hok := hfiles f hchg
      rcases hok with ⟨_, h1 | h2⟩ | ⟨_, h1 | h2⟩
      · rw [h1] at hdrift; cases hdrift
      · rw [h2] at hdrift; cases hdrift
      · rw [h1] at hdrift; cases hdrift
      · rw [h2] at hdrift; cases hdrift
    refine ⟨?_, ?_, ?_⟩
    · intro f hnew
      have hnot : ¬ changed f := fun hchg => hdisj f hchg hnew
      simp [hnot, hi.newer_is_drifted f hnew]
    · intro f hclob
      rcases hclob with hprev | ⟨hchg, hnew⟩
      · exact hi.no_clobber f hprev
      · exact hdisj f hchg hnew
    · intro hviol
      rcases hviol with hprev | hne
      · exact hi.no_sha_violation hprev
      · exact hne hsha
  | surgicalExportRefuseSha _ => exact hi
  | surgicalExportRefuseConflict _ _ => exact hi
  | anchoredBranchExport _ => exact hi

theorem surgicalInv_reachable {F : Type} [DecidableEq F] {s : SurgicalState F}
    (h : SurgicalReachable s) : SurgicalInv s := by
  induction h with
  | init _ hs => exact surgicalInv_init hs
  | step _ _ _ hst ih => exact surgicalInv_step ih hst

/-- **Theorem 5 (#307 — No clobber of newer disk commits/edits).** In every reachable state
    (for arbitrary file-path domains and arbitrary multi-file edits), fail-closed surgical
    export never overwrites any file holding a newer Git commit or drifted human edit. -/
theorem surgical_no_clobber_newer {F : Type} [DecidableEq F] {s : SurgicalState F}
    (h : SurgicalReachable s) : ∀ f, ¬ s.clobberedNewer f :=
  (surgicalInv_reachable h).no_clobber

/-- **Theorem 6 (#307 — Base-SHA soundness).** In every reachable state, surgical export never
    writes to a Git worktree whose `HEAD` differs from `base_ref` recorded Git SHA. -/
theorem surgical_base_sha_sound {F : Type} [DecidableEq F] {s : SurgicalState F}
    (h : SurgicalReachable s) : ¬ s.baseShaViolation :=
  (surgicalInv_reachable h).no_sha_violation

/-- **Planted bug (#307): falling back to full-file overwrite on splice miss clobbers newer work.** -/
def buggyFallbackExport {F : Type} (s : SurgicalState F) (changed : F → Prop) [DecidablePred changed] :
    SurgicalState F :=
  { s with
    disk := fun f => if changed f then .exported else s.disk f
    clobberedNewer := fun f => s.clobberedNewer f ∨ (changed f ∧ s.ownedByNewer f) }

theorem bug_fallback_overwrite_clobbers_newer {F : Type} [DecidableEq F]
    (s : SurgicalState F) (f : F) (hnew : s.ownedByNewer f) :
    (buggyFallbackExport s (fun x => x = f)).clobberedNewer f :=
  Or.inr ⟨rfl, hnew⟩

/-- **Planted bug (#307): skipping the base-SHA check writes when `HEAD ≠ baseSha`.** -/
def buggySkipBaseShaExport {F : Type} (s : SurgicalState F) : SurgicalState F :=
  { s with baseShaViolation := s.baseShaViolation ∨ s.headSha ≠ s.baseSha }

theorem bug_skip_base_sha_violates_soundness {F : Type}
    (s : SurgicalState F) (hne : s.headSha ≠ s.baseSha) :
    (buggySkipBaseShaExport s).baseShaViolation :=
  Or.inr hne

/-- **Theorem 7 (#307 / Postmortem #15 — Stale hidden ref never shadows descendant).**
    Modeling `import_merge_base` candidate selection with an arbitrary decidable ancestor
    predicate `anc`, whenever a stale hidden `refs/sace/remotes/*` commit `sace` is an ancestor
    of `refs/remotes/*` commit `remote`, `selectImportBase` always returns `remote`. -/
def selectImportBase {C : Type} (anc : C → C → Bool) (remote sace : Option C) (localRef head : C) : C :=
  match remote, sace with
  | some r, some sc =>
      if anc sc r then r
      else if anc r sc then sc
      else r
  | some r, none => r
  | none, some sc =>
      if anc sc localRef then localRef
      else if anc sc head then head
      else sc
  | none, none => localRef

theorem import_merge_base_no_stale_shadow_remote {C : Type} (anc : C → C → Bool)
    (remote sace localRef head : C) (hstale : anc sace remote = true) :
    selectImportBase anc (some remote) (some sace) localRef head = remote := by
  simp [selectImportBase, hstale]

theorem import_merge_base_no_stale_shadow_local {C : Type} (anc : C → C → Bool)
    (sace localRef head : C) (hstale : anc sace localRef = true) :
    selectImportBase anc none (some sace) localRef head = localRef := by
  simp [selectImportBase, hstale]

theorem import_merge_base_prefers_newer_sace_ref {C : Type} (anc : C → C → Bool)
    (remote sace localRef head : C)
    (hnot : anc sace remote = false) (hnewer : anc remote sace = true) :
    selectImportBase anc (some remote) (some sace) localRef head = sace := by
  simp [selectImportBase, hnot, hnewer]


namespace Plumbing

abbrev Path := List String
abbrev Tree (Entry : Type) := Path → Option Entry

def forbiddenMode (mode : Nat) : Prop := mode = 120000 ∨ mode = 160000

/-- The path and every proper prefix are inspected in the immutable base tree. -/
def blocked (mode : Path → Nat) (changed : List Path) : Prop :=
  ∃ path ∈ changed, ∃ ancestor remainder, ancestor ++ remainder = path ∧ forbiddenMode (mode ancestor)

def updateIndex (content : Tree Entry) (index : Tree Entry) (path : Path) : Tree Entry :=
  fun p => if p = path then content p else index p

noncomputable def surgicalTree (base content : Tree Entry) (changed : List Path) : Tree Entry := by
  classical
  exact fun p => if p ∈ changed then content p else base p

theorem private_index_tree_exact (base content : Tree Entry) (changed : List Path) :
    changed.foldl (updateIndex content) base = surgicalTree base content changed := by
  induction changed generalizing base with
  | nil =>
    funext p
    simp [surgicalTree]
  | cons path rest ih =>
    rw [List.foldl_cons, ih]
    funext p
    simp only [surgicalTree, List.mem_cons, updateIndex]
    by_cases changedLater : p ∈ rest
    · simp [changedLater]
    · simp [changedLater]

structure UserState (Entry : Type) where
  worktree : Tree Entry
  realIndex : Tree Entry
  refTree : Tree Entry

/-- The private index starts at read-tree(base). Successful preparation models
    canonical blob hashing and index edits, then write-tree and commit-tree.
    Both exporters take the same canonical entries, including file mode, or
    none for deletion. Git command failures may also abort before publication. -/
noncomputable def prepare (base content : Tree Entry) (mode : Path → Nat)
    (changed : List Path) (commandsSucceeded : Bool) : Option (Tree Entry) := by
  classical
  exact if blocked mode changed ∨ commandsSucceeded = false then none
    else some (changed.foldl (updateIndex content) base)

def publish (user : UserState Entry) (commit : Option (Tree Entry)) : UserState Entry :=
  match commit with
  | none => user
  | some tree => { user with refTree := tree }

theorem publish_preserves_user_state (user : UserState Entry) (commit : Option (Tree Entry)) :
    (publish user commit).worktree = user.worktree ∧
    (publish user commit).realIndex = user.realIndex := by
  cases commit <;> exact ⟨rfl, rfl⟩

theorem unsafe_path_rejected_before_ref_write (user : UserState Entry)
    (base content : Tree Entry) (mode : Path → Nat) (changed : List Path)
    (success : Bool) (unsafePath : blocked mode changed) :
    prepare base content mode changed success = none ∧
      publish user (prepare base content mode changed success) = user := by
  classical
  simp [prepare, unsafePath, publish]

theorem plumbing_export_matches_surgical_tree (user : UserState Entry)
    (base content : Tree Entry) (mode : Path → Nat) (changed : List Path)
    (safe : ¬ blocked mode changed) :
    (publish user (prepare base content mode changed true)).refTree =
      surgicalTree base content changed := by
  classical
  simp [prepare, safe, publish, private_index_tree_exact]

end Plumbing

end SACE.GitExportSafety

namespace SACE.GitSnapshotAddress

/-! A Git landing installs a fresh snapshot under the ref CAS, or shares an existing immutable
snapshot. An occupied address rejects a delta before any payload or ref is changed. -/

structure State (Address Ref Payload : Type) where
  snapshots : Address → Option Payload
  refs : Ref → Address
  cursors : Ref → Address

variable {Address Ref Payload : Type} [DecidableEq Address] [DecidableEq Ref]

inductive Step : State Address Ref Payload → State Address Ref Payload → Prop where
  | delta (s : State Address Ref Payload) (r : Ref) (expected dest : Address) (payload : Payload)
      (cas : s.refs r = expected) (vacant : s.snapshots dest = none) :
      Step s
        { snapshots := GitExportSafety.upd s.snapshots dest (some payload)
          refs := GitExportSafety.upd s.refs r dest
          cursors := GitExportSafety.upd s.cursors r dest }
  | repoint (s : State Address Ref Payload) (r : Ref) (expected dest : Address) (payload : Payload)
      (cas : s.refs r = expected) (present : s.snapshots dest = some payload) :
      Step s
        { s with
          refs := GitExportSafety.upd s.refs r dest
          cursors := GitExportSafety.upd s.cursors r dest }

inductive Run : State Address Ref Payload → State Address Ref Payload → Prop where
  | zero (s : State Address Ref Payload) : Run s s
  | next {s t u : State Address Ref Payload} : Run s t → Step t u → Run s u

theorem step_preserves_present {s t : State Address Ref Payload} (step : Step s t)
    {addr : Address} {payload : Payload} (present : s.snapshots addr = some payload) :
    t.snapshots addr = some payload := by
  cases step with
  | delta _ _ dest _ _ vacant =>
    have other : addr ≠ dest := by
      intro equal
      subst dest
      rw [vacant] at present
      cases present
    simpa [GitExportSafety.upd, other] using present
  | repoint => exact present

theorem snapshot_payload_immutable {s t : State Address Ref Payload} (run : Run s t)
    {addr : Address} {payload : Payload} (present : s.snapshots addr = some payload) :
    t.snapshots addr = some payload := by
  induction run with
  | zero => exact present
  | next _ step ih => exact step_preserves_present step ih

theorem step_preserves_cursor {s t : State Address Ref Payload} (step : Step s t)
    (paired : ∀ r, s.refs r = s.cursors r) :
    ∀ r, t.refs r = t.cursors r := by
  cases step with
  | delta =>
      intro r
      simp [GitExportSafety.upd, paired]
  | repoint =>
      intro r
      simp [GitExportSafety.upd, paired]

theorem ref_cursor_atomic {s t : State Address Ref Payload} (run : Run s t)
    (paired : ∀ r, s.refs r = s.cursors r) :
    ∀ r, t.refs r = t.cursors r := by
  induction run with
  | zero => exact paired
  | next _ step ih => exact step_preserves_cursor step ih

end SACE.GitSnapshotAddress

namespace SACE.GitCheckoutLanding

/-! The SQLite write transaction either installs all four publication coordinates, or
leaves them intact. A checkout can be bound once, and retrying the same tuple is allowed.
The graph delta's own CAS and address checks are represented by the success guard. -/

structure Store (Commit Sha Prefix : Type) where
  reference : Commit
  cursor : Sha × Commit
  gitCommits : Sha → Option Commit
  checkout : Commit → Option (Sha × Prefix)

variable {Commit Sha Prefix : Type} [DecidableEq Commit] [DecidableEq Sha] [DecidableEq Prefix]

def compatible (old : Option (Sha × Prefix)) (entry : Sha × Prefix) : Prop :=
  old = none ∨ old = some entry

def publish (s : Store Commit Sha Prefix) (expected commit : Commit) (sha : Sha)
    (choice : Option Prefix) : Store Commit Sha Prefix :=
  if s.reference = expected then
    let advanced :=
      { s with
        reference := commit
        cursor := (sha, commit)
        gitCommits := GitExportSafety.upd s.gitCommits sha (some commit) }
    match choice with
    | none => advanced
    | some path =>
        if s.checkout commit = none ∨ s.checkout commit = some (sha, path) then
          { advanced with checkout := GitExportSafety.upd s.checkout commit (some (sha, path)) }
        else s
  else s

theorem stale_keeps_all_tables (s : Store Commit Sha Prefix) (expected commit : Commit)
    (sha : Sha) (choice : Option Prefix) (stale : s.reference ≠ expected) :
    publish s expected commit sha choice = s := by
  simp [publish, stale]

theorem conflicting_binding_rolls_back (s : Store Commit Sha Prefix) (expected commit : Commit)
    (sha : Sha) (path : Prefix) (conflict : ¬ compatible (s.checkout commit) (sha, path)) :
    publish s expected commit sha (some path) = s := by
  by_cases cas : s.reference = expected
  · change ¬ (s.checkout commit = none ∨ s.checkout commit = some (sha, path)) at conflict
    simp [publish, cas, conflict]
  · simp [publish, cas]

theorem successful_binding_is_atomic (s : Store Commit Sha Prefix) (expected commit : Commit)
    (sha : Sha) (path : Prefix) (cas : s.reference = expected)
    (allowed : compatible (s.checkout commit) (sha, path)) :
    let next := publish s expected commit sha (some path)
    next.reference = commit ∧ next.cursor = (sha, commit) ∧
      next.gitCommits sha = some commit ∧ next.checkout commit = some (sha, path) := by
  change s.checkout commit = none ∨ s.checkout commit = some (sha, path) at allowed
  simp [publish, cas, allowed]

theorem no_binding_keeps_checkout (s : Store Commit Sha Prefix) (expected commit : Commit)
    (sha : Sha) : (publish s expected commit sha none).checkout = s.checkout := by
  by_cases cas : s.reference = expected <;> simp [publish, cas]

end SACE.GitCheckoutLanding
