/-!
# SACE.DynamicRepoOnboard — Unbounded Proofs for Dynamic Repository Onboarding (`POST /v1/repos`)

Models the `crates/sace-server` dynamic onboarding path: an `Admin` token whose ACL covers the new
repo id calls `POST /v1/repos`; the server stages a new registry image (registry entries + RBAC
grants) and atomically persists it (temp file + rename), then runs the initial import of `R_new`,
which commits to `Ready` only if it completes cleanly. Meanwhile any number of agents keep opening,
heartbeating, committing/aborting and reaping lease-backed transactions on existing repos, the
clock ticks and the process may crash at any point.

The theorems hold for ALL repo-id, agent, transaction-id and snapshot types, ALL lease durations,
ALL admin predicates and token ACLs, ALL interleavings and ALL traces of any length. Lean 4 core
only (no Mathlib), no unproved goals, no custom axioms.

1. **Onboarding never evicts leases on existing repos.**
   `onboard_never_evicts_existing_leases` — along EVERY trace of onboarding steps for `R_new`
   (registration, atomic persist, crash/restart, clean or failed import, retry), the durable lease
   table (owners and `lease_expires_at`) and the clock are untouched, and every existing repo
   `R_old ≠ R_new` that was `Ready` stays `Ready` with the same HEAD snapshot and exactly the same
   RBAC grants. `existing_lease_only_ended_by_its_own_tx` — in the FULL system, a held lease is
   only ever ended by a `finish`/`reap` of that very transaction and only re-timed by its own
   heartbeat. `counter_witness_register_reloads_lease_table` — a registration path that reloads
   the server state (dropping the lease table) evicts a live lease on `R_old`.
2. **Fail-closed import visibility.**
   `fail_closed_import_visibility` — in every reachable state every open transaction is on a
   `Ready` repo with a committed HEAD snapshot and a grant for its agent; `begin` is impossible on
   an unregistered, staged-but-unpersisted, importing or failed repo; a failed import never yields
   `Ready`; a crash never promotes a repo. `ready_only_via_clean_import` — the ONLY transition that
   makes a repo `Ready` is a clean import commit of that repo.
   `counter_witness_open_before_ready` — a `begin` that only checks registration opens a
   transaction on a still-importing repo with no HEAD.
3. **Atomic registry persistence: unique repo ids & RBAC soundness.**
   `atomic_registry_unique_and_rbac_sound` — in every reachable state (including after any number
   of crashes) the durable registry has pairwise-distinct repo ids, every grant names a registered
   repo, the staged image satisfies the same, crashes drop the staged image atomically, only an
   admin with ACL access can register a fresh id, no step ever changes the grants of an already
   registered repo, and opening a transaction requires a grant.
   `counter_witness_unchecked_register_duplicates` — skipping the existence check duplicates a
   repo id. `counter_witness_torn_registry_write` — writing grants before the registry (two
   separate files) and crashing in between leaves a dangling grant (RBAC invariant broken).
-/

namespace SACE.DynamicRepoOnboard

/-! ## Point update and traces -/

def upd {α β : Type} [DecidableEq α] (f : α → β) (a : α) (b : β) : α → β :=
  fun x => if x = a then b else f x

@[simp] theorem upd_same {α β : Type} [DecidableEq α] (f : α → β) (a : α) (b : β) :
    upd f a b a = b := by
  simp [upd]

theorem upd_other {α β : Type} [DecidableEq α] (f : α → β) {a x : α} (b : β) (h : x ≠ a) :
    upd f a b x = f x := by
  simp [upd, h]

/-- Reflexive-transitive closure of a step relation. -/
inductive Star {σ : Type} (R : σ → σ → Prop) : σ → σ → Prop where
  | refl (s : σ) : Star R s s
  | tail {s t u : σ} : Star R s t → R t u → Star R s u

theorem Star.induct_inv {σ : Type} {R : σ → σ → Prop} (P : σ → Prop)
    (hstep : ∀ s t, R s t → P s → P t) : ∀ {s t}, Star R s t → P s → P t := by
  intro s t h
  induction h with
  | refl => exact id
  | tail _ hr ih => exact fun hp => hstep _ _ hr (ih hp)

theorem Star.mono {σ : Type} {R Q : σ → σ → Prop} (hrq : ∀ s t, R s t → Q s t) :
    ∀ {s t}, Star R s t → Star Q s t := by
  intro s t h
  induction h with
  | refl => exact Star.refl _
  | tail _ hr ih => exact Star.tail ih (hrq _ _ hr)

theorem Star.trans {σ : Type} {R : σ → σ → Prop} {s t u : σ} (h1 : Star R s t) (h2 : Star R t u) :
    Star R s u := by
  induction h2 with
  | refl => exact h1
  | tail _ hr ih => exact Star.tail ih hr

/-! ## Registry -/

/-- Import phase of a registered repo. `ready` is the only phase in which transactions may open. -/
inductive Phase where
  | importing | ready | failed
  deriving DecidableEq, Repr

section Registry

variable {R : Type} [DecidableEq R]

/-- Repo ids of a registry image. -/
def keys (reg : List (R × Phase)) : List R := reg.map Prod.fst

def lookup : List (R × Phase) → R → Option Phase
  | [], _ => none
  | e :: rest, r => if e.1 = r then some e.2 else lookup rest r

def setPhase (reg : List (R × Phase)) (r : R) (p : Phase) : List (R × Phase) :=
  reg.map (fun e => if e.1 = r then (e.1, p) else e)

/-- On restart an interrupted import is marked failed (never promoted). -/
def demote : Phase → Phase
  | .importing => .failed
  | p => p

def crashReg (reg : List (R × Phase)) : List (R × Phase) := reg.map (fun e => (e.1, demote e.2))

theorem lookup_not_mem {reg : List (R × Phase)} {r : R} (h : r ∉ keys reg) : lookup reg r = none := by
  induction reg with
  | nil => rfl
  | cons e rest ih =>
      have hne : e.1 ≠ r := fun he => h (by simp [keys, he])
      have hr : r ∉ keys rest := fun hm => h (by simp [keys] at hm ⊢; exact Or.inr hm)
      simp [lookup, hne, ih hr]

theorem mem_keys_of_lookup {reg : List (R × Phase)} {r : R} {p : Phase} (h : lookup reg r = some p) :
    r ∈ keys reg := by
  by_cases hm : r ∈ keys reg
  · exact hm
  · rw [lookup_not_mem hm] at h; cases h

theorem lookup_cons_ne {reg : List (R × Phase)} {k r : R} (p : Phase) (h : k ≠ r) :
    lookup ((k, p) :: reg) r = lookup reg r := by
  simp [lookup, h]

theorem keys_setPhase (reg : List (R × Phase)) (r : R) (p : Phase) :
    keys (setPhase reg r p) = keys reg := by
  induction reg with
  | nil => rfl
  | cons e rest ih =>
      simp only [keys, setPhase, List.map_cons] at ih ⊢
      rw [ih]
      by_cases he : e.1 = r <;> simp [he]

theorem lookup_setPhase_ne (reg : List (R × Phase)) {r r' : R} (p : Phase) (h : r' ≠ r) :
    lookup (setPhase reg r p) r' = lookup reg r' := by
  induction reg with
  | nil => rfl
  | cons e rest ih =>
      obtain ⟨k, q⟩ := e
      simp only [setPhase, List.map_cons] at ih ⊢
      by_cases he : k = r
      · subst he
        have : k ≠ r' := fun h' => h h'.symm
        simp [lookup, this, ih]
      · simp [lookup, he, ih]

theorem lookup_setPhase_eq (reg : List (R × Phase)) (r : R) (p : Phase) {q : Phase}
    (h : lookup reg r = some q) : lookup (setPhase reg r p) r = some p := by
  induction reg with
  | nil => cases h
  | cons e rest ih =>
      simp only [setPhase, List.map_cons] at ih ⊢
      by_cases he : e.1 = r
      · simp [lookup, he]
      · simp [lookup, he] at h ⊢; exact ih h

omit [DecidableEq R] in
theorem keys_crashReg (reg : List (R × Phase)) : keys (crashReg reg) = keys reg := by
  induction reg with
  | nil => rfl
  | cons e rest ih => simp only [keys, crashReg, List.map_cons] at ih ⊢; rw [ih]

theorem lookup_crashReg (reg : List (R × Phase)) (r : R) :
    lookup (crashReg reg) r = (lookup reg r).map demote := by
  induction reg with
  | nil => rfl
  | cons e rest ih =>
      simp only [crashReg, List.map_cons] at ih ⊢
      by_cases he : e.1 = r <;> simp [lookup, he, ih]

theorem demote_eq_ready {p : Phase} : demote p = .ready ↔ p = .ready := by
  cases p <;> simp [demote]

theorem lookup_crashReg_ready (reg : List (R × Phase)) (r : R) :
    lookup (crashReg reg) r = some .ready ↔ lookup reg r = some .ready := by
  rw [lookup_crashReg]
  cases lookup reg r with
  | none => simp
  | some p => simp [demote_eq_ready]

end Registry

/-! ## Server state and transitions -/

section Server

variable {R A T B : Type} [DecidableEq R] [DecidableEq T]

/-- Server state. `reg`/`grants` are the durable registry file; `pending` is the staged registry
    image (temp file) that becomes durable atomically on rename; `head` is each repo's committed
    snapshot; `owner`/`lease` are the durable lease table (tx `t` held by agent `a` on repo `r`,
    `lease_expires_at`). -/
structure St (R A T B : Type) where
  now : Nat
  reg : List (R × Phase)
  grants : List (A × R)
  pending : Option (List (R × Phase) × List (A × R))
  head : R → Option B
  owner : T → Option (A × R)
  lease : T → Nat

def init : St R A T B :=
  { now := 0, reg := [], grants := [], pending := none, head := fun _ => none,
    owner := fun _ => none, lease := fun _ => 0 }

inductive Lbl (R A T B : Type) where
  | tick
  | register (a : A) (r : R) (gs : List A)
  | persist
  | crash
  | importDone (r : R) (clean : Bool) (b : B)
  | retry (r : R)
  | begin (a : A) (t : T) (r : R)
  | renew (t : T)
  | finish (t : T)
  | reap (t : T)

/-- The registry image staged by `POST /v1/repos` for `r` with initial grantees `gs`. -/
def regImage (reg : List (R × Phase)) (grants : List (A × R)) (r : R) (gs : List A) :
    List (R × Phase) × List (A × R) :=
  ((r, .importing) :: reg, gs.map (fun a => (a, r)) ++ grants)

/-- Server transitions with lease duration `d`, admin predicate `isAdmin` and token ACL
    `allowed`. Every transition is available at any time; all registry mutations hold the registry
    lock (`pending = none`), so a staged image is never computed from a stale registry. -/
inductive Step (d : Nat) (isAdmin : A → Bool) (allowed : A → R → Bool) :
    Lbl R A T B → St R A T B → St R A T B → Prop where
  | tick (s : St R A T B) : Step d isAdmin allowed .tick s { s with now := s.now + 1 }
  | register (s : St R A T B) (a : A) (r : R) (gs : List A) :
      isAdmin a = true → allowed a r = true → r ∉ keys s.reg → s.pending = none →
      Step d isAdmin allowed (.register a r gs) s
        { s with pending := some (regImage s.reg s.grants r gs) }
  | persist (s : St R A T B) (reg' : List (R × Phase)) (g' : List (A × R)) :
      s.pending = some (reg', g') →
      Step d isAdmin allowed .persist s { s with reg := reg', grants := g', pending := none }
  | crash (s : St R A T B) :
      Step d isAdmin allowed .crash s { s with reg := crashReg s.reg, pending := none }
  | importOk (s : St R A T B) (r : R) (b : B) :
      lookup s.reg r = some .importing → s.pending = none →
      Step d isAdmin allowed (.importDone r true b) s
        { s with reg := setPhase s.reg r .ready, head := upd s.head r (some b) }
  | importErr (s : St R A T B) (r : R) (b : B) :
      lookup s.reg r = some .importing → s.pending = none →
      Step d isAdmin allowed (.importDone r false b) s { s with reg := setPhase s.reg r .failed }
  | retry (s : St R A T B) (r : R) :
      lookup s.reg r = some .failed → s.pending = none →
      Step d isAdmin allowed (.retry r) s { s with reg := setPhase s.reg r .importing }
  | begin (s : St R A T B) (a : A) (t : T) (r : R) :
      s.owner t = none → lookup s.reg r = some .ready → (a, r) ∈ s.grants →
      Step d isAdmin allowed (.begin a t r) s
        { s with owner := upd s.owner t (some (a, r)), lease := upd s.lease t (s.now + d) }
  | renew (s : St R A T B) (t : T) (o : A × R) :
      s.owner t = some o → s.now < s.lease t →
      Step d isAdmin allowed (.renew t) s { s with lease := upd s.lease t (s.now + d) }
  | finish (s : St R A T B) (t : T) (o : A × R) :
      s.owner t = some o →
      Step d isAdmin allowed (.finish t) s { s with owner := upd s.owner t none }
  | reap (s : St R A T B) (t : T) (o : A × R) :
      s.owner t = some o → s.lease t ≤ s.now →
      Step d isAdmin allowed (.reap t) s { s with owner := upd s.owner t none }

/-- Reachable from the empty server along any trace. -/
def Reach (d : Nat) (isAdmin : A → Bool) (allowed : A → R → Bool) (s : St R A T B) : Prop :=
  Star (fun x y => ∃ ℓ, Step d isAdmin allowed ℓ x y) init s

/-- The onboarding steps for `R_new`: its registration and import, plus the global persist and
    crash/restart steps. -/
def IsOnb (rn : R) : Lbl R A T B → Prop
  | .register _ r _ => r = rn
  | .persist => True
  | .crash => True
  | .importDone r _ _ => r = rn
  | .retry r => r = rn
  | _ => False

def OnbStep (d : Nat) (isAdmin : A → Bool) (allowed : A → R → Bool) (rn : R)
    (s s' : St R A T B) : Prop :=
  ∃ ℓ, IsOnb rn ℓ ∧ Step d isAdmin allowed ℓ s s'

/-! ## The invariant -/

structure Inv (s : St R A T B) : Prop where
  nodup : (keys s.reg).Nodup
  rbac : ∀ a r, (a, r) ∈ s.grants → r ∈ keys s.reg
  pend : ∀ img, s.pending = some img → ∃ r gs, r ∉ keys s.reg ∧ img = regImage s.reg s.grants r gs
  readyHead : ∀ r, lookup s.reg r = some .ready → ∃ b, s.head r = some b
  txReady : ∀ t a r, s.owner t = some (a, r) → lookup s.reg r = some .ready ∧ (a, r) ∈ s.grants

omit [DecidableEq T] in
theorem inv_init : Inv (init : St R A T B) where
  nodup := List.Pairwise.nil
  rbac := fun _ _ h => by simp [init] at h
  pend := fun _ h => by simp [init] at h
  readyHead := fun _ h => by simp [init, lookup] at h
  txReady := fun _ _ _ h => by simp [init] at h

omit [DecidableEq R] [DecidableEq T] in
theorem mem_image_grants {gs : List A} {grants : List (A × R)} {r r' : R} {a : A} :
    (a, r') ∈ gs.map (fun a => (a, r)) ++ grants ↔ (a ∈ gs ∧ r = r') ∨ (a, r') ∈ grants := by
  simp only [List.mem_append, List.mem_map, Prod.mk.injEq]
  constructor
  · rintro (⟨x, hx, rfl, rfl⟩ | h)
    · exact Or.inl ⟨hx, rfl⟩
    · exact Or.inr h
  · rintro (⟨hx, rfl⟩ | h)
    · exact Or.inl ⟨a, hx, rfl, rfl⟩
    · exact Or.inr h

theorem inv_step (d : Nat) (isAdmin : A → Bool) (allowed : A → R → Bool) :
    ∀ ℓ (s s' : St R A T B), Step d isAdmin allowed ℓ s s' → Inv s → Inv s' := by
  intro ℓ s s' h hi
  cases h with
  | tick => exact ⟨hi.nodup, hi.rbac, hi.pend, hi.readyHead, hi.txReady⟩
  | register _ a r gs _ _ hr _ =>
      refine ⟨hi.nodup, hi.rbac, ?_, hi.readyHead, hi.txReady⟩
      intro img himg
      exact ⟨r, gs, hr, (Option.some.inj himg).symm⟩
  | persist _ reg' g' hp =>
      obtain ⟨r0, gs, hr0, himg⟩ := hi.pend _ hp
      simp only [regImage, Prod.mk.injEq] at himg
      obtain ⟨rfl, rfl⟩ := himg
      refine ⟨?_, ?_, ?_, ?_, ?_⟩
      · show (r0 :: keys s.reg).Nodup
        exact List.nodup_cons.mpr ⟨hr0, hi.nodup⟩
      · intro a r hm
        show r ∈ r0 :: keys s.reg
        rcases mem_image_grants.mp hm with ⟨_, rfl⟩ | hm
        · exact List.mem_cons_self
        · exact List.mem_cons_of_mem _ (hi.rbac a r hm)
      · intro img h; cases h
      · intro r hr
        by_cases he : r0 = r
        · subst he; simp [lookup] at hr
        · rw [lookup_cons_ne _ he] at hr; exact hi.readyHead r hr
      · intro t a r ho
        obtain ⟨hl, hg⟩ := hi.txReady t a r ho
        have he : r0 ≠ r := fun he => hr0 (he ▸ mem_keys_of_lookup hl)
        exact ⟨by rw [lookup_cons_ne _ he]; exact hl, List.mem_append_right _ hg⟩
  | crash =>
      refine ⟨?_, ?_, ?_, ?_, ?_⟩
      · show (keys (crashReg s.reg)).Nodup
        rw [keys_crashReg]; exact hi.nodup
      · intro a r hm; show r ∈ keys (crashReg s.reg)
        rw [keys_crashReg]; exact hi.rbac a r hm
      · intro img h; cases h
      · intro r hr
        exact hi.readyHead r ((lookup_crashReg_ready s.reg r).mp hr)
      · intro t a r ho
        obtain ⟨hl, hg⟩ := hi.txReady t a r ho
        exact ⟨(lookup_crashReg_ready s.reg r).mpr hl, hg⟩
  | importOk _ r b hl hp =>
      refine ⟨?_, ?_, ?_, ?_, ?_⟩
      · show (keys (setPhase s.reg r .ready)).Nodup
        rw [keys_setPhase]; exact hi.nodup
      · intro a r' hm; show r' ∈ keys (setPhase s.reg r .ready)
        rw [keys_setPhase]; exact hi.rbac a r' hm
      · intro img h; simp [hp] at h
      · intro r' hr
        by_cases he : r' = r
        · subst he; exact ⟨b, upd_same _ _ _⟩
        · rw [lookup_setPhase_ne _ _ he] at hr
          show ∃ b', upd s.head r (some b) r' = some b'
          rw [upd_other _ _ he]; exact hi.readyHead r' hr
      · intro t a r' ho
        obtain ⟨hl', hg⟩ := hi.txReady t a r' ho
        have he : r' ≠ r := fun he => by subst he; rw [hl] at hl'; cases hl'
        exact ⟨by show lookup (setPhase s.reg r .ready) r' = _; rw [lookup_setPhase_ne _ _ he]; exact hl', hg⟩
  | importErr _ r b hl hp =>
      refine ⟨?_, ?_, ?_, ?_, ?_⟩
      · show (keys (setPhase s.reg r .failed)).Nodup
        rw [keys_setPhase]; exact hi.nodup
      · intro a r' hm; show r' ∈ keys (setPhase s.reg r .failed)
        rw [keys_setPhase]; exact hi.rbac a r' hm
      · intro img h; simp [hp] at h
      · intro r' hr
        by_cases he : r' = r
        · subst he
          have := lookup_setPhase_eq s.reg r' .failed hl
          simp only at hr; rw [this] at hr; cases hr
        · simp only at hr; rw [lookup_setPhase_ne _ _ he] at hr; exact hi.readyHead r' hr
      · intro t a r' ho
        obtain ⟨hl', hg⟩ := hi.txReady t a r' ho
        have he : r' ≠ r := fun he => by subst he; rw [hl] at hl'; cases hl'
        exact ⟨by show lookup (setPhase s.reg r .failed) r' = _; rw [lookup_setPhase_ne _ _ he]; exact hl', hg⟩
  | retry _ r hl hp =>
      refine ⟨?_, ?_, ?_, ?_, ?_⟩
      · show (keys (setPhase s.reg r .importing)).Nodup
        rw [keys_setPhase]; exact hi.nodup
      · intro a r' hm; show r' ∈ keys (setPhase s.reg r .importing)
        rw [keys_setPhase]; exact hi.rbac a r' hm
      · intro img h; simp [hp] at h
      · intro r' hr
        by_cases he : r' = r
        · subst he
          have := lookup_setPhase_eq s.reg r' .importing hl
          simp only at hr; rw [this] at hr; cases hr
        · simp only at hr; rw [lookup_setPhase_ne _ _ he] at hr; exact hi.readyHead r' hr
      · intro t a r' ho
        obtain ⟨hl', hg⟩ := hi.txReady t a r' ho
        have he : r' ≠ r := fun he => by subst he; rw [hl] at hl'; cases hl'
        exact ⟨by show lookup (setPhase s.reg r .importing) r' = _; rw [lookup_setPhase_ne _ _ he]; exact hl', hg⟩
  | begin _ a t r hn hl hg =>
      refine ⟨hi.nodup, hi.rbac, hi.pend, hi.readyHead, ?_⟩
      intro t' a' r' ho
      by_cases he : t' = t
      · subst he
        simp only [upd_same, Option.some.injEq, Prod.mk.injEq] at ho
        obtain ⟨rfl, rfl⟩ := ho
        exact ⟨hl, hg⟩
      · simp only [upd_other _ _ he] at ho; exact hi.txReady t' a' r' ho
  | renew => exact ⟨hi.nodup, hi.rbac, hi.pend, hi.readyHead, hi.txReady⟩
  | finish _ t o _ =>
      refine ⟨hi.nodup, hi.rbac, hi.pend, hi.readyHead, ?_⟩
      intro t' a' r' ho
      by_cases he : t' = t
      · subst he; simp at ho
      · simp only [upd_other _ _ he] at ho; exact hi.txReady t' a' r' ho
  | reap _ t o _ _ =>
      refine ⟨hi.nodup, hi.rbac, hi.pend, hi.readyHead, ?_⟩
      intro t' a' r' ho
      by_cases he : t' = t
      · subst he; simp at ho
      · simp only [upd_other _ _ he] at ho; exact hi.txReady t' a' r' ho

theorem reach_inv {d : Nat} {isAdmin : A → Bool} {allowed : A → R → Bool} {s : St R A T B}
    (hs : Reach d isAdmin allowed s) : Inv s :=
  Star.induct_inv Inv (fun x y ⟨ℓ, h⟩ hx => inv_step d isAdmin allowed ℓ x y h hx) hs inv_init

/-! ## 1. Onboarding never evicts leases on existing repos -/

/-- Single onboarding step: the lease table and clock are untouched, and every `Ready` repo keeps
    its phase, HEAD and grants. -/
theorem onb_step_preserves (d : Nat) (isAdmin : A → Bool) (allowed : A → R → Bool) (rn : R)
    {ℓ : Lbl R A T B} {s s' : St R A T B} (hi : Inv s) (hℓ : IsOnb rn ℓ)
    (h : Step d isAdmin allowed ℓ s s') :
    s'.owner = s.owner ∧ s'.lease = s.lease ∧ s'.now = s.now ∧
    ∀ r, lookup s.reg r = some .ready →
      lookup s'.reg r = some .ready ∧ s'.head r = s.head r ∧
      ∀ a, (a, r) ∈ s'.grants ↔ (a, r) ∈ s.grants := by
  cases h with
  | tick => exact absurd hℓ id
  | register _ a r gs _ _ _ _ => exact ⟨rfl, rfl, rfl, fun _ hr => ⟨hr, rfl, fun _ => Iff.rfl⟩⟩
  | persist _ reg' g' hp =>
      obtain ⟨r0, gs, hr0, himg⟩ := hi.pend _ hp
      simp only [regImage, Prod.mk.injEq] at himg
      obtain ⟨rfl, rfl⟩ := himg
      refine ⟨rfl, rfl, rfl, fun r hr => ?_⟩
      have he : r0 ≠ r := fun he => hr0 (he ▸ mem_keys_of_lookup hr)
      refine ⟨by show lookup ((r0, Phase.importing) :: s.reg) r = _; rw [lookup_cons_ne _ he]; exact hr,
        rfl, fun a => ?_⟩
      show (a, r) ∈ gs.map (fun a => (a, r0)) ++ s.grants ↔ _
      rw [mem_image_grants]
      exact ⟨fun h => h.elim (fun h' => absurd h'.2 he) id, Or.inr⟩
  | crash =>
      exact ⟨rfl, rfl, rfl, fun r hr => ⟨(lookup_crashReg_ready s.reg r).mpr hr, rfl, fun _ => Iff.rfl⟩⟩
  | importOk _ r b hl _ =>
      refine ⟨rfl, rfl, rfl, fun r' hr => ?_⟩
      have he : r' ≠ r := fun he => by subst he; rw [hl] at hr; cases hr
      exact ⟨by show lookup (setPhase s.reg r .ready) r' = _; rw [lookup_setPhase_ne _ _ he]; exact hr,
        upd_other _ _ he, fun _ => Iff.rfl⟩
  | importErr _ r b hl _ =>
      refine ⟨rfl, rfl, rfl, fun r' hr => ?_⟩
      have he : r' ≠ r := fun he => by subst he; rw [hl] at hr; cases hr
      exact ⟨by show lookup (setPhase s.reg r .failed) r' = _; rw [lookup_setPhase_ne _ _ he]; exact hr,
        rfl, fun _ => Iff.rfl⟩
  | retry _ r hl _ =>
      refine ⟨rfl, rfl, rfl, fun r' hr => ?_⟩
      have he : r' ≠ r := fun he => by subst he; rw [hl] at hr; cases hr
      exact ⟨by show lookup (setPhase s.reg r .importing) r' = _; rw [lookup_setPhase_ne _ _ he]; exact hr,
        rfl, fun _ => Iff.rfl⟩
  | begin => exact absurd hℓ id
  | renew => exact absurd hℓ id
  | finish => exact absurd hℓ id
  | reap => exact absurd hℓ id

/-- **Theorem 1a (Onboarding Never Evicts Existing Leases):** from ANY reachable state, along EVERY
    trace of any length of onboarding steps for `R_new` (registration, atomic persist, any number of
    crash/restarts, clean or failed imports, retries), the durable lease table — every owner and
    every `lease_expires_at` — and the clock are unchanged (so every lease that was live is still
    live and held by the same agent on the same repo), and every existing repo `R_old ≠ R_new` that
    was `Ready` is still `Ready`, with the same HEAD snapshot and exactly the same RBAC grants. -/
theorem onboard_never_evicts_existing_leases (d : Nat) (isAdmin : A → Bool)
    (allowed : A → R → Bool) (rn : R) {s s' : St R A T B} (hs : Reach d isAdmin allowed s)
    (htr : Star (OnbStep d isAdmin allowed rn) s s') :
    s'.owner = s.owner ∧ s'.lease = s.lease ∧ s'.now = s.now ∧
    (∀ t o, s.owner t = some o → s.now < s.lease t → s'.owner t = some o ∧ s'.now < s'.lease t) ∧
    ∀ r_old, r_old ≠ rn → lookup s.reg r_old = some .ready →
      lookup s'.reg r_old = some .ready ∧ s'.head r_old = s.head r_old ∧
      ∀ a, (a, r_old) ∈ s'.grants ↔ (a, r_old) ∈ s.grants := by
  let P : St R A T B → Prop := fun x =>
    Inv x ∧ x.owner = s.owner ∧ x.lease = s.lease ∧ x.now = s.now ∧
    ∀ r, lookup s.reg r = some .ready →
      lookup x.reg r = some .ready ∧ x.head r = s.head r ∧
      ∀ a, (a, r) ∈ x.grants ↔ (a, r) ∈ s.grants
  have hP : P s' := by
    refine Star.induct_inv P ?_ htr ⟨reach_inv hs, rfl, rfl, rfl, fun _ hr => ⟨hr, rfl, fun _ => Iff.rfl⟩⟩
    intro x y ⟨ℓ, hℓ, h⟩ ⟨hix, ho, hl, hn, hrd⟩
    obtain ⟨ho', hl', hn', hrd'⟩ := onb_step_preserves d isAdmin allowed rn hix hℓ h
    refine ⟨inv_step d isAdmin allowed ℓ x y h hix, ho'.trans ho, hl'.trans hl, hn'.trans hn,
      fun r hr => ?_⟩
    obtain ⟨hx1, hx2, hx3⟩ := hrd r hr
    obtain ⟨hy1, hy2, hy3⟩ := hrd' r hx1
    exact ⟨hy1, hy2.trans hx2, fun a => (hy3 a).trans (hx3 a)⟩
  obtain ⟨_, ho, hl, hn, hrd⟩ := hP
  refine ⟨ho, hl, hn, fun t o hto hlt => ⟨by rw [ho]; exact hto, by rw [hn, hl]; exact hlt⟩,
    fun r _ hr => hrd r hr⟩

/-- **Theorem 1b (Existing Lease Only Ended By Its Own Transaction):** in the FULL system, for EVERY
    step by any agent on any repo (including every onboarding step, every other transaction's
    begin/heartbeat/commit/abort/reap, clock ticks and crashes), a held lease keeps its owner and
    repo unless the step is a commit/abort (`finish`) or reaping of that very transaction, and keeps
    its `lease_expires_at` unless the step is that transaction's own heartbeat. -/
theorem existing_lease_only_ended_by_its_own_tx (d : Nat) (isAdmin : A → Bool)
    (allowed : A → R → Bool) {ℓ : Lbl R A T B} {s s' : St R A T B} {t : T} {o : A × R}
    (h : Step d isAdmin allowed ℓ s s') (ho : s.owner t = some o)
    (hf : ℓ ≠ .finish t) (hr : ℓ ≠ .reap t) :
    s'.owner t = some o ∧ (ℓ ≠ .renew t → s'.lease t = s.lease t) := by
  cases h with
  | begin _ a t' r hn _ _ =>
      have he : t ≠ t' := fun he => by subst he; rw [ho] at hn; cases hn
      exact ⟨by simp only [upd_other _ _ he]; exact ho, fun _ => by simp only [upd_other _ _ he]⟩
  | renew _ t' o' _ _ =>
      refine ⟨ho, fun hne => ?_⟩
      have he : t ≠ t' := fun he => hne (he ▸ rfl)
      simp only [upd_other _ _ he]
  | finish _ t' o' _ =>
      have he : t ≠ t' := fun he => hf (he ▸ rfl)
      exact ⟨by simp only [upd_other _ _ he]; exact ho, fun _ => rfl⟩
  | reap _ t' o' _ _ =>
      have he : t ≠ t' := fun he => hr (he ▸ rfl)
      exact ⟨by simp only [upd_other _ _ he]; exact ho, fun _ => rfl⟩
  | tick => exact ⟨ho, fun _ => rfl⟩
  | register => exact ⟨ho, fun _ => rfl⟩
  | persist => exact ⟨ho, fun _ => rfl⟩
  | crash => exact ⟨ho, fun _ => rfl⟩
  | importOk => exact ⟨ho, fun _ => rfl⟩
  | importErr => exact ⟨ho, fun _ => rfl⟩
  | retry => exact ⟨ho, fun _ => rfl⟩

/-! ## 2. Fail-closed import visibility -/

/-- **Theorem 2a (Fail-Closed Import Visibility):** in EVERY reachable state, every open
    transaction is on a `Ready` repo that has a committed HEAD snapshot and is held by an agent with
    a grant on that repo; `begin` on `r` succeeds only if `r` is `Ready` with a HEAD (so never on an
    unregistered, staged-but-unpersisted, importing or failed repo); a failed import leaves the repo
    `failed`; and a crash/restart neither promotes nor demotes any `Ready` repo. -/
theorem fail_closed_import_visibility (d : Nat) (isAdmin : A → Bool) (allowed : A → R → Bool)
    {s : St R A T B} (hs : Reach d isAdmin allowed s) :
    (∀ t a r, s.owner t = some (a, r) →
      lookup s.reg r = some .ready ∧ (∃ b, s.head r = some b) ∧ (a, r) ∈ s.grants) ∧
    (∀ a t r (s' : St R A T B), Step d isAdmin allowed (.begin a t r) s s' →
      lookup s.reg r = some .ready ∧ ∃ b, s.head r = some b) ∧
    (∀ r, lookup s.reg r ≠ some .ready → ∀ a t (s' : St R A T B),
      ¬ Step d isAdmin allowed (.begin a t r) s s') ∧
    (∀ r b (s' : St R A T B), Step d isAdmin allowed (.importDone r false b) s s' →
      lookup s'.reg r = some .failed) ∧
    (∀ (s' : St R A T B), Step d isAdmin allowed .crash s s' →
      ∀ r, lookup s'.reg r = some .ready ↔ lookup s.reg r = some .ready) := by
  have hi := reach_inv hs
  refine ⟨fun t a r ho => ?_, fun a t r s' h => ?_, fun r hnr a t s' h => ?_, fun r b s' h => ?_,
    fun s' h r => ?_⟩
  · obtain ⟨hl, hg⟩ := hi.txReady t a r ho
    exact ⟨hl, hi.readyHead r hl, hg⟩
  · cases h with
    | begin _ _ _ _ _ hl _ => exact ⟨hl, hi.readyHead r hl⟩
  · cases h with
    | begin _ _ _ _ _ hl _ => exact hnr hl
  · cases h with
    | importErr _ _ _ hl _ => exact lookup_setPhase_eq s.reg r .failed hl
  · cases h with
    | crash => exact lookup_crashReg_ready s.reg r

/-- **Theorem 2b (Ready Only Via Clean Import):** from ANY reachable state, the ONLY transition
    that turns a non-`Ready` repo `r` into a `Ready` one is a clean import commit of `r` itself
    (`importDone r true b`, which also installs `b` as `r`'s HEAD). Registration, persist, crashes,
    failed imports, retries and every transaction operation never expose a repo. -/
theorem ready_only_via_clean_import (d : Nat) (isAdmin : A → Bool) (allowed : A → R → Bool)
    {ℓ : Lbl R A T B} {s s' : St R A T B} (hs : Reach d isAdmin allowed s)
    (h : Step d isAdmin allowed ℓ s s') (r : R)
    (hnr : lookup s.reg r ≠ some .ready) (hr : lookup s'.reg r = some .ready) :
    ∃ b, ℓ = .importDone r true b ∧ s'.head r = some b := by
  have hi := reach_inv hs
  cases h with
  | persist _ reg' g' hp =>
      obtain ⟨r0, gs, _, himg⟩ := hi.pend _ hp
      simp only [regImage, Prod.mk.injEq] at himg
      obtain ⟨rfl, rfl⟩ := himg
      by_cases he : r0 = r
      · subst he; simp [lookup] at hr
      · exact absurd (by simpa only [lookup_cons_ne _ he] using hr) hnr
  | crash => exact absurd ((lookup_crashReg_ready s.reg r).mp hr) hnr
  | importOk _ r' b _ _ =>
      by_cases he : r = r'
      · subst he; exact ⟨b, rfl, upd_same _ _ _⟩
      · exact absurd (by simpa only [lookup_setPhase_ne _ _ he] using hr) hnr
  | importErr _ r' b hl _ =>
      by_cases he : r = r'
      · subst he; simp only at hr; rw [lookup_setPhase_eq s.reg r .failed hl] at hr; cases hr
      · exact absurd (by simpa only [lookup_setPhase_ne _ _ he] using hr) hnr
  | retry _ r' hl _ =>
      by_cases he : r = r'
      · subst he; simp only at hr; rw [lookup_setPhase_eq s.reg r .importing hl] at hr; cases hr
      · exact absurd (by simpa only [lookup_setPhase_ne _ _ he] using hr) hnr
  | tick => exact absurd hr hnr
  | register => exact absurd hr hnr
  | begin => exact absurd hr hnr
  | renew => exact absurd hr hnr
  | finish => exact absurd hr hnr
  | reap => exact absurd hr hnr

/-! ## 3. Atomic registry persistence: unique ids & RBAC soundness -/

/-- **Theorem 3 (Atomic Registry Persistence: Unique Repo IDs & RBAC Soundness):** in EVERY
    reachable state (after any number of registrations, crashes and restarts):
    the durable registry has pairwise-distinct repo ids; every durable grant names a registered
    repo (no dangling grant that a later registration of the same id could inherit); the staged
    image satisfies both properties too, so whichever of {old, new} image survives a crash is
    sound; a crash atomically drops the staged image and keeps ids and grants; only an admin whose
    token ACL covers `r` can register a fresh id `r`; NO step ever changes the grants of an
    already-registered repo (onboarding cannot escalate privileges on `R_old`); and opening a
    transaction requires a grant. -/
theorem atomic_registry_unique_and_rbac_sound (d : Nat) (isAdmin : A → Bool)
    (allowed : A → R → Bool) {s : St R A T B} (hs : Reach d isAdmin allowed s) :
    (keys s.reg).Nodup ∧
    (∀ a r, (a, r) ∈ s.grants → r ∈ keys s.reg) ∧
    (∀ reg' g', s.pending = some (reg', g') →
      (keys reg').Nodup ∧ (∀ a r, (a, r) ∈ g' → r ∈ keys reg')) ∧
    (∀ (s' : St R A T B), Step d isAdmin allowed .crash s s' →
      (keys s'.reg).Nodup ∧ keys s'.reg = keys s.reg ∧ s'.grants = s.grants ∧ s'.pending = none) ∧
    (∀ a r gs (s' : St R A T B), Step d isAdmin allowed (.register a r gs) s s' →
      isAdmin a = true ∧ allowed a r = true ∧ r ∉ keys s.reg) ∧
    (∀ ℓ (s' : St R A T B) a r, Step d isAdmin allowed ℓ s s' → r ∈ keys s.reg →
      ((a, r) ∈ s'.grants ↔ (a, r) ∈ s.grants)) ∧
    (∀ a t r (s' : St R A T B), Step d isAdmin allowed (.begin a t r) s s' → (a, r) ∈ s.grants) := by
  have hi := reach_inv hs
  refine ⟨hi.nodup, hi.rbac, fun reg' g' hp => ?_, fun s' h => ?_, fun a r gs s' h => ?_,
    fun ℓ s' a r h hr => ?_, fun a t r s' h => ?_⟩
  · obtain ⟨r0, gs, hr0, himg⟩ := hi.pend _ hp
    simp only [regImage, Prod.mk.injEq] at himg
    obtain ⟨rfl, rfl⟩ := himg
    refine ⟨List.nodup_cons.mpr ⟨hr0, hi.nodup⟩, fun a r hm => ?_⟩
    show r ∈ r0 :: keys s.reg
    rcases mem_image_grants.mp hm with ⟨_, rfl⟩ | hm
    · exact List.mem_cons_self
    · exact List.mem_cons_of_mem _ (hi.rbac a r hm)
  · cases h with
    | crash =>
        exact ⟨by show (keys (crashReg s.reg)).Nodup; rw [keys_crashReg]; exact hi.nodup,
          keys_crashReg s.reg, rfl, rfl⟩
  · cases h with
    | register _ _ _ _ ha hal hr _ => exact ⟨ha, hal, hr⟩
  · cases h with
    | persist _ reg' g' hp =>
        obtain ⟨r0, gs, hr0, himg⟩ := hi.pend _ hp
        simp only [regImage, Prod.mk.injEq] at himg
        obtain ⟨rfl, rfl⟩ := himg
        have he : r0 ≠ r := fun he => hr0 (he ▸ hr)
        show (a, r) ∈ gs.map (fun a => (a, r0)) ++ s.grants ↔ _
        rw [mem_image_grants]
        exact ⟨fun h => h.elim (fun h' => absurd h'.2 he) id, Or.inr⟩
    | tick => exact Iff.rfl
    | register => exact Iff.rfl
    | crash => exact Iff.rfl
    | importOk => exact Iff.rfl
    | importErr => exact Iff.rfl
    | retry => exact Iff.rfl
    | begin => exact Iff.rfl
    | renew => exact Iff.rfl
    | finish => exact Iff.rfl
    | reap => exact Iff.rfl
  · cases h with
    | begin _ _ _ _ _ _ hg => exact hg

end Server

/-! ## Counter-witnesses -/

section CounterWitness

/-- BUG 1: a registration path that reloads the whole server state, re-initialising the lease
    table. -/
def registerReload {R A T B : Type} (s : St R A T B) (r : R) (gs : List A) : St R A T B :=
  { s with pending := some (regImage s.reg s.grants r gs), owner := fun _ => none }

/-- Repo `0` is `Ready`, agent `0` holds a live lease (tx `0`, expires at `10`) on it. -/
def cwLive : St Nat Nat Nat Nat :=
  { now := 0, reg := [(0, .ready)], grants := [(0, 0)], pending := none, head := fun _ => some 0,
    owner := upd (fun _ => none) 0 (some (0, 0)), lease := fun _ => 10 }

/-- **Theorem 1c (Counter-witness: Registration Reloads the Lease Table):** while agent `0` holds a
    live lease on `R_old = 0`, onboarding `R_new = 1` through the reloading path evicts that lease;
    the correct `register` step for the same request keeps it. -/
theorem counter_witness_register_reloads_lease_table :
    cwLive.owner 0 = some (0, 0) ∧ cwLive.now < cwLive.lease 0 ∧
    (registerReload cwLive 1 [0]).owner 0 = none ∧
    ∃ s', Step 5 (fun _ => true) (fun _ _ => true) (.register 0 1 [0]) cwLive s' ∧
      s'.owner 0 = some (0, 0) := by
  refine ⟨rfl, by decide, rfl, _, Step.register cwLive 0 1 [0] rfl rfl (by decide) rfl, rfl⟩

/-- BUG 2: `begin` that only checks that the repo is registered, not that it is `Ready`. -/
inductive BeginLoose {R A T B : Type} [DecidableEq R] [DecidableEq T] (d : Nat) :
    St R A T B → St R A T B → Prop where
  | begin (s : St R A T B) (a : A) (t : T) (r : R) :
      s.owner t = none → r ∈ keys s.reg → (a, r) ∈ s.grants →
      BeginLoose d s
        { s with owner := upd s.owner t (some (a, r)), lease := upd s.lease t (s.now + d) }

/-- **Theorem 2c (Counter-witness: Open Before Ready):** register + persist repo `0` (still
    importing, no HEAD). This state is reachable, the correct server refuses every `begin` on
    repo `0`, but the loose `begin` opens transaction `0` on it — a client now works against a
    repo whose initial import has not committed (no HEAD snapshot). -/
theorem counter_witness_open_before_ready :
    ∃ s0 : St Nat Nat Nat Nat, Reach 5 (fun _ => true) (fun _ _ => true) s0 ∧
      lookup s0.reg 0 = some .importing ∧ s0.head 0 = none ∧
      (∀ a t (s'' : St Nat Nat Nat Nat),
        ¬ Step 5 (fun _ => true) (fun _ _ => true) (.begin a t 0) s0 s'') ∧
      ∃ s', BeginLoose 5 s0 s' ∧ s'.owner 0 = some (0, 0) ∧ s'.head 0 = none := by
  let s1 : St Nat Nat Nat Nat := { init with pending := some (regImage [] [] 0 [0]) }
  let s2 : St Nat Nat Nat Nat :=
    { s1 with reg := (regImage [] [] 0 [0]).1, grants := (regImage [] [] 0 [0]).2, pending := none }
  have h1 : Step 5 (fun _ => true) (fun _ _ => true) (.register 0 0 [0]) (init : St Nat Nat Nat Nat) s1 :=
    Step.register init 0 0 [0] rfl rfl (by simp [keys, init]) rfl
  have h2 : Step 5 (fun _ => true) (fun _ _ => true) .persist s1 s2 := Step.persist s1 _ _ rfl
  refine ⟨s2, Star.tail (Star.tail (Star.refl _) ⟨_, h1⟩) ⟨_, h2⟩, rfl, rfl, fun a t s'' h => ?_,
    _, BeginLoose.begin s2 0 0 0 rfl (by simp [s2, regImage, keys]) (by simp [s2, regImage]), rfl, rfl⟩
  cases h with
  | begin _ _ _ _ _ hl _ => simp [s2, regImage, lookup] at hl

/-- BUG 3a: registration without the existence check. -/
def registerUnchecked {R A T B : Type} (s : St R A T B) (r : R) (gs : List A) : St R A T B :=
  { s with reg := (regImage s.reg s.grants r gs).1, grants := (regImage s.reg s.grants r gs).2 }

/-- **Theorem 3b (Counter-witness: Unchecked Registration Duplicates an ID):** re-registering the
    existing repo `0` without the existence check yields a registry with a duplicated id (two
    entries for `0`, the new one `importing` shadowing the `Ready` one); the correct `register`
    step refuses the request. -/
theorem counter_witness_unchecked_register_duplicates :
    ¬ (keys (registerUnchecked cwLive 0 [1]).reg).Nodup ∧
    lookup (registerUnchecked cwLive 0 [1]).reg 0 = some .importing ∧
    ∀ s', ¬ Step 5 (fun _ => true) (fun _ _ => true) (.register 1 0 [1]) cwLive s' := by
  refine ⟨by simp [registerUnchecked, regImage, keys, cwLive], by simp [registerUnchecked, regImage,
    lookup, cwLive], fun s' h => ?_⟩
  cases h with
  | register _ _ _ _ _ _ hr _ => exact hr (by simp [keys, cwLive])

/-- BUG 3b: non-atomic two-file persistence: the grants file is written first; the registry file
    would be written second. -/
def writeGrantsOnly {R A T B : Type} (s : St R A T B) (r : R) (gs : List A) : St R A T B :=
  { s with grants := (regImage s.reg s.grants r gs).2 }

/-- **Theorem 3c (Counter-witness: Torn Registry Write):** onboarding `R_new = 1` with grantee `1`
    through the two-file write, then crashing between the writes, leaves a durable grant `(1, 1)`
    for an unregistered repo: the RBAC invariant is broken (a later, unrelated registration of id
    `1` would silently inherit agent `1`'s access). -/
theorem counter_witness_torn_registry_write :
    let s' : St Nat Nat Nat Nat :=
      { writeGrantsOnly cwLive 1 [1] with
        reg := crashReg (writeGrantsOnly cwLive 1 [1]).reg, pending := none }
    (1, 1) ∈ s'.grants ∧ (1 : Nat) ∉ keys s'.reg ∧ ¬ Inv s' := by
  intro s'
  have hg : (1, 1) ∈ s'.grants := by simp [s', writeGrantsOnly, regImage, cwLive]
  have hk : (1 : Nat) ∉ keys s'.reg := by simp [s', writeGrantsOnly, cwLive, crashReg, keys]
  exact ⟨hg, hk, fun hi => hk (hi.rbac 1 1 hg)⟩

end CounterWitness

/-! ## Fresh bulk SQLite import (#335) -/

namespace BulkInitialImport

structure Payload where
  versionHash : String
  contents : String
  refs : List Nat
  symVer : Nat
  provenance : String
  deriving DecidableEq

structure Symbol where
  id : Nat
  container : Nat
  payload : Payload
  deriving DecidableEq

structure Container where
  id : Nat
  contents : String
  deriving DecidableEq

/-- Key-addressed Snapshot contents. Enumerating this map by ascending key fixes traversal
    order independently of worker completion. Conflicting writes are outside the accepted
    domain: extraction must either agree on a shared key or reject it. -/
def mergeByKey {V : Type} (rows : List (Nat × V)) (id : Nat) : Option V :=
  ((rows.find? fun row => row.1 == id).map Prod.snd)

private theorem mergeByKey_some {V : Type} {rows : List (Nat × V)} {id : Nat} {v : V}
    (h : mergeByKey rows id = some v) : (id, v) ∈ rows := by
  induction rows with
  | nil => simp [mergeByKey] at h
  | cons row rows ih =>
    obtain ⟨key, value⟩ := row
    by_cases hk : key = id
    · subst key
      simp [mergeByKey] at h
      subst value
      simp
    · exact List.mem_cons_of_mem _ (ih (by simpa [mergeByKey, hk] using h))

private theorem mergeByKey_complete {V : Type} {rows : List (Nat × V)} {id : Nat} {v : V}
    (h : (id, v) ∈ rows) (agree : ∀ w, (id, w) ∈ rows → w = v) :
    mergeByKey rows id = some v := by
  induction rows with
  | nil => simp at h
  | cons row rows ih =>
    obtain ⟨key, value⟩ := row
    by_cases hk : key = id
    · subst key
      have hv := agree value List.mem_cons_self
      simp [mergeByKey, hv]
    · have ht : (id, v) ∈ rows := by
        rcases List.mem_cons.mp h with he | ht
        · cases he; exact False.elim (hk rfl)
        · exact ht
      simpa [mergeByKey, hk] using ih ht (fun w hw => agree w (List.mem_cons_of_mem _ hw))

/-- Arbitrarily many worker/file batches can be reordered. The resulting symbol and
    container maps have the same value at every key. Apply this theorem to each map. -/
theorem ParallelMergeDeterministic {V : Type} {xs ys : List (Nat × V)}
    (schedule : xs.Perm ys)
    (agree : ∀ id a b, (id, a) ∈ xs → (id, b) ∈ xs → a = b) :
    mergeByKey xs = mergeByKey ys := by
  funext id
  cases hx : mergeByKey xs id with
  | some v =>
    symm
    have hv := mergeByKey_some hx
    exact mergeByKey_complete (schedule.mem_iff.mp hv)
      (fun w hw => agree id w v (schedule.mem_iff.mpr hw) hv)
  | none =>
    cases hy : mergeByKey ys id with
    | none => rfl
    | some v =>
      have hv := schedule.mem_iff.mpr (mergeByKey_some hy)
      have he := mergeByKey_complete hv (fun w hw => agree id w v hw hv)
      simp [hx] at he

-- The suffix represents the encoded content-hash prefix; its injectivity on the
-- records sharing a version is an explicit premise of the losslessness theorem.
abbrev BlobKey := String × Option String

def firstVersion (v : String) (rows : List Symbol) : Option Symbol :=
  rows.find? fun row => row.payload.versionHash == v

def storageKey (contentPrefix : Payload → String) (first : Option Symbol) (s : Symbol) : BlobKey :=
  (s.payload.versionHash, match first with
    | none => none
    | some base => if base.payload = s.payload then none else some (contentPrefix s.payload))

def bulkRows (contentPrefix : Payload → String) (allRows rows : List Symbol) : List (Symbol × BlobKey) :=
  rows.map fun s => (s, storageKey contentPrefix (firstVersion s.payload.versionHash allRows) s)

/-- A fresh legacy store has the base key for exactly those versions seen in preceding rows.
    INSERT OR IGNORE preserves the first payload assigned to that key. -/
def incrementalRows (contentPrefix : Payload → String) (seen : List Symbol) :
    List Symbol → List (Symbol × BlobKey)
  | [] => []
  | s :: rest =>
    (s, storageKey contentPrefix (firstVersion s.payload.versionHash seen) s) ::
      incrementalRows contentPrefix (seen ++ [s]) rest

private theorem sameStorageKey (contentPrefix : Payload → String) (seen : List Symbol)
    (s : Symbol) (rest : List Symbol) :
    storageKey contentPrefix (firstVersion s.payload.versionHash (seen ++ s :: rest)) s =
      storageKey contentPrefix (firstVersion s.payload.versionHash seen) s := by
  induction seen with
  | nil => simp [firstVersion, storageKey]
  | cons x xs ih =>
    by_cases he : x.payload.versionHash = s.payload.versionHash
    · simp [firstVersion, he]
    · simpa [firstVersion, he] using ih

private theorem equivalentRows (contentPrefix : Payload → String) (seen rows : List Symbol) :
    bulkRows contentPrefix (seen ++ rows) rows = incrementalRows contentPrefix seen rows := by
  induction rows generalizing seen with
  | nil => rfl
  | cons s rest ih =>
    have ht := ih (seen ++ [s])
    rw [List.append_assoc] at ht
    simp only [List.singleton_append] at ht
    simp [bulkRows, incrementalRows, sameStorageKey, ← ht]

/-- Distinct payloads sharing a version get distinct keys, assuming distinct encoded
    prefixes within that version. Equal records for a version reuse one key. -/
theorem bulkKeyPreservesPayload (contentPrefix : Payload → String) (rows : List Symbol)
    (a b : Symbol)
    (noCollision : a.payload.versionHash = b.payload.versionHash →
      contentPrefix a.payload = contentPrefix b.payload → a.payload = b.payload)
    (h : storageKey contentPrefix (firstVersion a.payload.versionHash rows) a =
       storageKey contentPrefix (firstVersion b.payload.versionHash rows) b)
    (baseExists : ∃ base, firstVersion a.payload.versionHash rows = some base) :
    a.payload = b.payload := by
  have hv := congrArg Prod.fst h
  change a.payload.versionHash = b.payload.versionHash at hv
  obtain ⟨base, hb⟩ := baseExists
  have hb' : firstVersion b.payload.versionHash rows = some base := hv ▸ hb
  have hk := congrArg Prod.snd h
  by_cases ha : base.payload = a.payload <;> by_cases hc : base.payload = b.payload
  · exact ha.symm.trans hc
  · simpa [storageKey, hb, hb', ha] using hk
  · symm
    simpa [storageKey, hb, hb', hc] using hk
  · exact noCollision hv (by simpa [storageKey, hb, hb', ha, hc] using hk)

structure Tables where
  symbolBlobs : List (BlobKey × Payload)
  snapshotSymbols : List (Nat × BlobKey)
  snapshotContainers : List Container
  headSymbols : List Symbol
  headContainers : List Container
  headEdges : List (Nat × Nat)
  headSymbolsFts : List Nat

private def snapshotRows (rows : List (Symbol × BlobKey)) (containers : List Container) :
    Tables :=
  { symbolBlobs := (rows.map fun (s, k) => (k, s.payload)).eraseDups
    snapshotSymbols := (rows.map fun (s, k) => (s.id, k))
    snapshotContainers := containers
    headSymbols := []
    headContainers := []
    headEdges := []
    headSymbolsFts := [] }

private def materialize (tables : Tables) (symbols : List Symbol) (containers : List Container) :
    Tables :=
  { tables with
    headSymbols := symbols
    headContainers := containers
    headEdges := (symbols.flatMap fun s => s.payload.refs.map fun toId => (s.id, toId))
    headSymbolsFts := symbols.map Symbol.id }

def bulkTables (contentPrefix : Payload → String) (symbols : List Symbol) (containers : List Container) :
    Tables :=
  materialize (snapshotRows (bulkRows contentPrefix symbols symbols) containers) symbols containers

private def decodeHead (blobs : List (BlobKey × Payload)) (rows : List (Symbol × BlobKey)) :
    List Symbol :=
  rows.filterMap fun (s, key) =>
    (blobs.find? fun blob => decide (blob.1 = key)).map fun (_, payload) =>
      { s with payload := payload }

-- Legacy CAS follows the keys in the snapshot rows to materialize HEAD.
def legacyTables (contentPrefix : Payload → String) (symbols : List Symbol)
    (containers : List Container) : Tables :=
  let rows := incrementalRows contentPrefix [] symbols
  let stored := snapshotRows rows containers
  materialize stored (decodeHead stored.symbolBlobs rows) stored.snapshotContainers

private theorem decodeHead_eq (blobs : List (BlobKey × Payload)) (rows : List (Symbol × BlobKey))
    (resolves : ∀ s key, (s, key) ∈ rows →
      blobs.find? (fun blob => decide (blob.1 = key)) = some (key, s.payload)) :
    decodeHead blobs rows = rows.map Prod.fst := by
  induction rows with
  | nil => rfl
  | cons row rest ih =>
    obtain ⟨s, key⟩ := row
    have h := resolves s key List.mem_cons_self
    have ht := ih (fun s key hm => resolves s key (List.mem_cons_of_mem _ hm))
    simp [decodeHead, h, ← ht]

private theorem baseExists {s : Symbol} {rows : List Symbol} (h : s ∈ rows) :
    ∃ base, firstVersion s.payload.versionHash rows = some base := by
  have hs : (firstVersion s.payload.versionHash rows).isSome :=
    List.find?_isSome.mpr ⟨s, h, by simp⟩
  cases he : firstVersion s.payload.versionHash rows with
  | none => simp [he] at hs
  | some base => exact ⟨base, rfl⟩

/-- Full table equality for an arbitrary canonical snapshot. The hash premise is
    explicit because a truncated hash may collide within an input snapshot. -/
theorem BulkImportEquivIncremental (contentPrefix : Payload → String)
    (symbols : List Symbol) (containers : List Container)
    (noCollision : ∀ a b, a ∈ symbols → b ∈ symbols →
      a.payload.versionHash = b.payload.versionHash →
      contentPrefix a.payload = contentPrefix b.payload → a.payload = b.payload) :
    bulkTables contentPrefix symbols containers = legacyTables contentPrefix symbols containers := by
  let rows := bulkRows contentPrefix symbols symbols
  let stored := snapshotRows rows containers
  have hh : decodeHead stored.symbolBlobs rows = symbols := by
    have hd := decodeHead_eq stored.symbolBlobs rows (fun s key hm => by
      obtain ⟨source, hs, he⟩ := List.mem_map.mp hm
      let keyOf := fun s : Symbol =>
        storageKey contentPrefix (firstVersion s.payload.versionHash symbols) s
      change (source, keyOf source) = (s, key) at he
      obtain ⟨rfl, hk⟩ := Prod.mk.inj he
      subst key
      let key := keyOf source
      have hmBlob : (key, source.payload) ∈ stored.symbolBlobs :=
        List.mem_eraseDups.mpr (List.mem_map.mpr ⟨(source, key), hm, rfl⟩)
      change stored.symbolBlobs.find? (fun blob => decide (blob.1 = key)) =
        some (key, source.payload)
      have found : (stored.symbolBlobs.find? (fun blob => decide (blob.1 = key))).isSome :=
        List.find?_isSome.mpr ⟨(key, source.payload), hmBlob, by exact decide_eq_true rfl⟩
      cases hf : stored.symbolBlobs.find? (fun blob => decide (blob.1 = key)) with
      | none => simp [hf] at found
      | some blob =>
        have hkey : blob.1 = key := of_decide_eq_true (List.find?_some (p := fun row : BlobKey × Payload => decide (row.1 = key)) hf)
        have hmem := List.mem_of_find?_eq_some hf
        have hmStored : blob ∈ (rows.map fun (s, k) => (k, s.payload)) :=
          List.mem_eraseDups.mp hmem
        obtain ⟨⟨other, otherKey⟩, ho, he⟩ := List.mem_map.mp hmStored
        subst blob
        obtain ⟨input, hi, he⟩ := List.mem_map.mp ho
        change (input, keyOf input) = (other, otherKey) at he
        obtain ⟨rfl, hOtherKey⟩ := Prod.mk.inj he
        subst otherKey
        change keyOf input = key at hkey
        have hp := bulkKeyPreservesPayload contentPrefix symbols input source
          (noCollision input source hi hs) hkey (baseExists hi)
        simp [hkey, hp])
    simpa [rows, bulkRows, List.map_map, Function.comp_def] using hd
  have hr : bulkRows contentPrefix symbols symbols = incrementalRows contentPrefix [] symbols :=
    equivalentRows contentPrefix [] symbols
  unfold bulkTables legacyTables
  rw [← hr]
  change materialize stored symbols containers =
    materialize stored (decodeHead stored.symbolBlobs rows) containers
  rw [hh]

inductive ImportPhase where
  | idle | extracting | loading (inserted : Nat) | loaded | indexed | restored
  | durable | registered | rolledBack
  deriving DecidableEq

inductive SqliteFile where
  | db | wal | shm | journal

def sqliteFiles : List SqliteFile := [.db, .wal, .shm, .journal]

structure Progress where
  phase : ImportPhase
  files : List SqliteFile := []
  indexed : Bool := false
  syncNormal : Bool := true
  durable : Bool := false
  tables : Option Tables := none

def reserved : Progress := { phase := .extracting }
def rolledBack : Progress := { phase := .rolledBack }

/-- Atomic registry persistence is the visibility point. A crash before it is
    observed after recovery has removed the reservation's four SQLite paths.
    The transition abstracts successful SQLite calls and recovery/cleanup. -/
inductive ImportStep (contentPrefix : Payload → String) (symbols : List Symbol)
    (containers : List Container) : Progress → Progress → Prop where
  | reserve {s} : (s.phase = .idle ∨ s.phase = .rolledBack) → s.files = [] →
      ImportStep contentPrefix symbols containers s reserved
  | extract {s} : s.phase = .extracting →
      ImportStep contentPrefix symbols containers s s
  | openTemp {s} : s.phase = .extracting →
      ImportStep contentPrefix symbols containers s
        { phase := .loading 0, files := sqliteFiles, syncNormal := false }
  | insert {s n} : s.phase = .loading n → n < symbols.length →
      ImportStep contentPrefix symbols containers s { s with phase := .loading (n + 1) }
  | materialize {s} : s.phase = .loading symbols.length →
      ImportStep contentPrefix symbols containers s
        { s with phase := .loaded, tables := some (bulkTables contentPrefix symbols containers) }
  | buildIndexes {s} : s.phase = .loaded →
      ImportStep contentPrefix symbols containers s { s with phase := .indexed, indexed := true }
  | restoreSync {s} : s.phase = .indexed →
      ImportStep contentPrefix symbols containers s { s with phase := .restored, syncNormal := true }
  | checkpointAndFsync {s} : s.phase = .restored →
      ImportStep contentPrefix symbols containers s { s with phase := .durable, durable := true }
  | persistRegistry {s} : s.phase = .durable →
      ImportStep contentPrefix symbols containers s { s with phase := .registered }
  | crashOrError {s} : s.phase ≠ .idle → s.phase ≠ .registered →
      ImportStep contentPrefix symbols containers s rolledBack
  | recoverRegistered {s} : s.phase = .registered →
      ImportStep contentPrefix symbols containers s s

def progressInvariant (expected : Tables) (s : Progress) : Prop :=
  match s.phase with
  | .idle | .extracting => True
  | .loading _ => s.files = sqliteFiles
  | .rolledBack => s.files = [] ∧ s.tables = none
  | .loaded => s.tables = some expected ∧ s.files = sqliteFiles
  | .indexed => s.tables = some expected ∧ s.files = sqliteFiles ∧ s.indexed = true
  | .restored =>
    s.tables = some expected ∧ s.files = sqliteFiles ∧ s.indexed = true ∧ s.syncNormal = true
  | .durable | .registered =>
    s.tables = some expected ∧ s.files = sqliteFiles ∧ s.indexed = true ∧
      s.syncNormal = true ∧ s.durable = true

theorem progressInvariant_reachable {contentPrefix : Payload → String} {symbols : List Symbol}
    {containers : List Container} {s : Progress} (preexisting : List SqliteFile)
    (trace : Star (ImportStep contentPrefix symbols containers)
      { phase := .idle, files := preexisting } s) :
    progressInvariant (bulkTables contentPrefix symbols containers) s := by
  refine Star.induct_inv _ ?_ trace (by simp [progressInvariant])
  intro before after step ih
  cases step <;> simp_all [progressInvariant, reserved, rolledBack]

/-- Unbounded safety for any trace, including retries and failure after any pre-publication
    step. Existing artifacts forbid reservation. A failure from an owned, unpublished state
    removes the DB, WAL, SHM and rollback journal and leaves no registered entry. -/
theorem NoHalfBakedVisibleRepo {contentPrefix : Payload → String} {symbols : List Symbol}
    {containers : List Container} {s : Progress} (preexisting : List SqliteFile)
    (trace : Star (ImportStep contentPrefix symbols containers)
      { phase := .idle, files := preexisting } s) :
    (s.phase = .registered → s.files = sqliteFiles ∧ s.indexed = true ∧
      s.syncNormal = true ∧ s.durable = true) ∧
    (s.phase = .rolledBack → s.phase ≠ .registered ∧ s.files = [] ∧ s.tables = none) ∧
    (s.phase ≠ .idle → s.phase ≠ .registered →
      ImportStep contentPrefix symbols containers s rolledBack ∧
      rolledBack.phase ≠ .registered ∧ rolledBack.files = []) := by
  have h := progressInvariant_reachable preexisting trace
  refine ⟨fun hs => ?_, fun hs => ?_, fun hi hr => ?_⟩
  · simp only [progressInvariant, hs] at h
    exact h.2
  · exact ⟨by simp [hs], by simpa [progressInvariant, hs] using h⟩
  · exact ⟨.crashOrError hi hr, by decide, rfl⟩

theorem registeredTablesEquiv {contentPrefix : Payload → String} {symbols : List Symbol}
    {containers : List Container} {s : Progress} (preexisting : List SqliteFile)
    (trace : Star (ImportStep contentPrefix symbols containers)
      { phase := .idle, files := preexisting } s)
    (noCollision : ∀ a b, a ∈ symbols → b ∈ symbols →
      a.payload.versionHash = b.payload.versionHash →
      contentPrefix a.payload = contentPrefix b.payload → a.payload = b.payload)
    (registered : s.phase = .registered) :
    s.tables = some (legacyTables contentPrefix symbols containers) := by
  rw [← BulkImportEquivIncremental contentPrefix symbols containers noCollision]
  have h := progressInvariant_reachable preexisting trace
  simp only [progressInvariant, registered] at h
  exact h.1

end BulkInitialImport

end SACE.DynamicRepoOnboard
