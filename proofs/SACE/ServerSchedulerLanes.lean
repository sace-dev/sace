/-!
# SACE Proof: 3-Lane Server Scheduler, Weighted RAM Admission & Per-Slot Worker Isolation

Unbounded Lean 4 counterpart of `models/server_scheduler_lanes.qnt` (issues #98, #101, #102).
Holds for ANY job-id type `J`, ANY `Compile` slot count `cfg.slots`, ANY `cfg.budget : Nat`,
ANY positive weights, and ANY unbounded interleaving of transitions (`FastAst` doc-only bypass
weight 0; `Compile` classified `.express` / `.heavy` with Heavy cap `compileCap` + Express RAM
reserve; `Test`; `429`; unified RAII `release`).

Proven for every reachable state (`Reachable cfg`):
1. `scheduler_mem_bounded` — `sumWeights active ≤ budget` and `memUsed = sumWeights active`.
2. `scheduler_no_permit_leak` / `scheduler_drain` — clean drain through finish/timeout/cancel/panic.
3. `scheduler_slot_isolation` — per-slot exclusive ownership for active `Compile` jobs.
4. `scheduler_fast_lane_nonblocking` — `FastAst` never blocked even at full saturation.
5. `scheduler_heavy_compile_bounded` & `scheduler_express_never_starved_by_heavy` — Heavy cap +
   slot pigeonhole + Express RAM reserve keep Express compiles unblocked.
-/

namespace SACE.ServerSchedulerLanes

/-- The three scheduler lanes. -/
inductive Lane where | fastAst | compile | test deriving DecidableEq

/-- Sub-classification for `Compile` jobs (`Express` vs `Heavy` manifest / >3-package). -/
inductive CompileClass where | express | heavy deriving DecidableEq

/-- How a heavy job ends; all four run the same drop guard (`release`). -/
inductive Exit where | finish | timeout | cancel | panic deriving DecidableEq

/-- Server configuration: `MemoryBudget` capacity and number of isolated `Compile` slots. -/
structure Config where
  budget : Nat
  slots : Nat

/-- Maximum concurrent `Heavy` compile jobs (`max 1 (slots / 3)` when `slots >= 2`). -/
def Config.compileCap (cfg : Config) : Nat :=
  if cfg.slots ≤ 1 then cfg.slots else max 1 (cfg.slots / 3)

theorem compileCap_lt_slots {cfg : Config} (h : 2 ≤ cfg.slots) : cfg.compileCap < cfg.slots := by
  have hnot : ¬ cfg.slots ≤ 1 := by omega
  simp [Config.compileCap, hnot]; omega

/-- An active heavy job: id, lane, reserved weight, worker slot, and compile class. -/
structure Job (J : Type) where
  id : J
  lane : Lane
  weight : Nat
  slot : Nat
  cclass : CompileClass := .express
  deriving DecidableEq

structure State (J : Type) where
  active : List (Job J)
  memUsed : Nat
  owner : Nat → Option J
  fast : List J
  rejected : List (J × Lane)
  exits : List (J × Exit)

variable {J : Type}

theorem iteTrue {α : Sort _} {c : Prop} [Decidable c] {a b : α} (hc : c) :
    (if c then a else b) = a := by simp [hc]

theorem iteFalse {α : Sort _} {c : Prop} [Decidable c] {a b : α} (hc : ¬c) :
    (if c then a else b) = b := by simp [hc]

/-- Summed reserved weight of a list of jobs. -/
def sumWeights : List (Job J) → Nat
  | [] => 0
  | x :: xs => x.weight + sumWeights xs

/-- Number of active `Heavy` compile jobs. -/
def heavyCount : List (Job J) → Nat
  | [] => 0
  | x :: xs => (if x.lane = .compile ∧ x.cclass = .heavy then 1 else 0) + heavyCount xs

theorem sumWeights_le_of_const {w : Nat} : ∀ l : List (Job J),
    (∀ x ∈ l, x.weight = w) → sumWeights l ≤ l.length * w
  | [], _ => by simp [sumWeights]
  | x :: xs, hw => by
    have hx := hw x (by simp)
    have ih := sumWeights_le_of_const xs (fun y hy => hw y (by simp [hy]))
    simp only [sumWeights, List.length_cons, Nat.succ_mul]
    omega

/-- Active job ids are pairwise distinct. -/
inductive Uniq : List (Job J) → Prop where
  | nil : Uniq []
  | cons {z : Job J} {zs : List (Job J)} : (∀ y ∈ zs, y.id ≠ z.id) → Uniq zs → Uniq (z :: zs)

theorem Uniq.eq_of_id {l : List (Job J)} (hu : Uniq l) {x y : Job J} (hx : x ∈ l) (hy : y ∈ l)
    (hid : x.id = y.id) : x = y := by
  induction hu with
  | nil => simp at hx
  | @cons z zs hzs _ ih =>
    rcases List.mem_cons.mp hx with hxz | hx'
    · rcases List.mem_cons.mp hy with hyz | hy'
      · rw [hxz, hyz]
      · rw [hxz] at hid; exact absurd hid.symm (hzs y hy')
    · rcases List.mem_cons.mp hy with hyz | hy'
      · rw [hyz] at hid; exact absurd hid (hzs x hx')
      · exact ih hx' hy'

def initState : State J :=
  { active := [], memUsed := 0, owner := fun _ => none, fast := [], rejected := [], exits := [] }

def admitFastSt (st : State J) (j : J) : State J := { st with fast := j :: st.fast }

def admitCompileSt (st : State J) (j : J) (w s : Nat)
    (c : CompileClass := .express) : State J :=
  { st with
    active := { id := j, lane := .compile, weight := w, slot := s, cclass := c } :: st.active
    memUsed := st.memUsed + w
    owner := fun t => if t = s then some j else st.owner t }

def admitTestSt (st : State J) (j : J) (w : Nat) : State J :=
  { st with
    active := { id := j, lane := .test, weight := w, slot := 0 } :: st.active
    memUsed := st.memUsed + w }

def reject429St (st : State J) (j : J) (lane : Lane) : State J :=
  { st with rejected := (j, lane) :: st.rejected }

/-- The safety properties plus the auxiliary facts that make them inductive. -/
structure Inv (cfg : Config) (st : State J) : Prop where
  memExact : st.memUsed = sumWeights st.active
  memBound : sumWeights st.active ≤ cfg.budget
  uniq : Uniq st.active
  posWeight : ∀ x ∈ st.active, 0 < x.weight
  heavyOnly : ∀ x ∈ st.active, x.lane ≠ .fastAst
  compileSlot : ∀ x ∈ st.active, x.lane = .compile → x.slot < cfg.slots ∧ st.owner x.slot = some x.id
  ownerSound : ∀ s k, st.owner s = some k → ∃ x ∈ st.active, x.id = k ∧ x.lane = .compile ∧ x.slot = s
  heavyCap : heavyCount st.active ≤ cfg.compileCap
  fastNeverRejected : ∀ p ∈ st.rejected, p.2 ≠ .fastAst

theorem inv_init (cfg : Config) : Inv cfg (initState (J := J)) where
  memExact := rfl
  memBound := Nat.zero_le _
  uniq := Uniq.nil
  posWeight := fun _ hx => by simp [initState] at hx
  heavyOnly := fun _ hx => by simp [initState] at hx
  compileSlot := fun _ hx => by simp [initState] at hx
  ownerSound := fun _ _ hk => by simp [initState] at hk
  heavyCap := Nat.zero_le _
  fastNeverRejected := fun _ hp => by simp [initState] at hp

section Transitions

variable {cfg : Config} {st : State J}

theorem inv_admitFast (h : Inv cfg st) {j : J} : Inv cfg (admitFastSt st j) where
  memExact := h.memExact; memBound := h.memBound; uniq := h.uniq
  posWeight := h.posWeight; heavyOnly := h.heavyOnly; compileSlot := h.compileSlot
  ownerSound := h.ownerSound; heavyCap := h.heavyCap; fastNeverRejected := h.fastNeverRejected

theorem inv_admitCompile (h : Inv cfg st) {j : J} {w s : Nat} {c : CompileClass} (hW : 0 < w)
    (hFresh : ∀ y ∈ st.active, y.id ≠ j) (hMem : st.memUsed + w ≤ cfg.budget)
    (hSlot : s < cfg.slots) (hFree : st.owner s = none)
    (hCap : c = .heavy → heavyCount st.active < cfg.compileCap) :
    Inv cfg (admitCompileSt st j w s c) where
  memExact := by have := h.memExact; simp only [admitCompileSt, sumWeights]; omega
  memBound := by have := h.memExact; simp only [admitCompileSt, sumWeights]; omega
  uniq := Uniq.cons hFresh h.uniq
  posWeight := fun x hx => by
    simp only [admitCompileSt, List.mem_cons] at hx; rcases hx with rfl | hx
    · exact hW
    · exact h.posWeight x hx
  heavyOnly := fun x hx => by
    simp only [admitCompileSt, List.mem_cons] at hx; rcases hx with rfl | hx
    · simp
    · exact h.heavyOnly x hx
  compileSlot := fun x hx hc => by
    simp only [admitCompileSt, List.mem_cons] at hx; simp only [admitCompileSt]
    rcases hx with rfl | hx
    · exact ⟨hSlot, by simp⟩
    · obtain ⟨hlt, hown⟩ := h.compileSlot x hx hc
      have hne : x.slot ≠ s := fun he => by rw [he, hFree] at hown; cases hown
      exact ⟨hlt, by simp [hne, hown]⟩
  ownerSound := fun t k hk => by
    simp only [admitCompileSt] at hk ⊢
    by_cases ht : t = s
    · rw [iteTrue ht] at hk; cases hk
      exact ⟨{ id := j, lane := .compile, weight := w, slot := s, cclass := c }, by simp, rfl, rfl, ht.symm⟩
    · rw [iteFalse ht] at hk; obtain ⟨x, hx, h1, h2, h3⟩ := h.ownerSound t k hk
      exact ⟨x, by simp [hx], h1, h2, h3⟩
  heavyCap := by
    simp only [admitCompileSt, heavyCount]
    cases hc : c with
    | express => simp [h.heavyCap]
    | heavy => have hhc := hCap hc; simp only [true_and, ↓reduceIte]; omega
  fastNeverRejected := h.fastNeverRejected

theorem inv_admitTest (h : Inv cfg st) {j : J} {w : Nat} (hW : 0 < w)
    (hFresh : ∀ y ∈ st.active, y.id ≠ j) (hMem : st.memUsed + w ≤ cfg.budget) :
    Inv cfg (admitTestSt st j w) where
  memExact := by have := h.memExact; simp only [admitTestSt, sumWeights]; omega
  memBound := by have := h.memExact; simp only [admitTestSt, sumWeights]; omega
  uniq := Uniq.cons hFresh h.uniq
  posWeight := fun x hx => by
    simp only [admitTestSt, List.mem_cons] at hx; rcases hx with rfl | hx
    · exact hW
    · exact h.posWeight x hx
  heavyOnly := fun x hx => by
    simp only [admitTestSt, List.mem_cons] at hx; rcases hx with rfl | hx
    · simp
    · exact h.heavyOnly x hx
  compileSlot := fun x hx hc => by
    simp only [admitTestSt, List.mem_cons] at hx; rcases hx with rfl | hx
    · simp at hc
    · exact h.compileSlot x hx hc
  ownerSound := fun t k hk => by
    obtain ⟨x, hx, h1, h2, h3⟩ := h.ownerSound t k hk; exact ⟨x, by simp [admitTestSt, hx], h1, h2, h3⟩
  heavyCap := by
    simp only [admitTestSt, heavyCount]
    simp [h.heavyCap]
  fastNeverRejected := h.fastNeverRejected

theorem inv_reject429 (h : Inv cfg st) {j : J} {lane : Lane} (hHeavy : lane ≠ .fastAst) :
    Inv cfg (reject429St st j lane) where
  memExact := h.memExact; memBound := h.memBound; uniq := h.uniq
  posWeight := h.posWeight; heavyOnly := h.heavyOnly; compileSlot := h.compileSlot
  ownerSound := h.ownerSound; heavyCap := h.heavyCap
  fastNeverRejected := fun p hp => by
    simp only [reject429St, List.mem_cons] at hp; rcases hp with rfl | hp
    · exact hHeavy
    · exact h.fastNeverRejected p hp

end Transitions

section Release

variable [DecidableEq J]

/-- Drop every active job with id `j` (by `Uniq`, exactly one when `j` is active). -/
def removeId (j : J) : List (Job J) → List (Job J)
  | [] => []
  | y :: ys => if y.id = j then removeId j ys else y :: removeId j ys

theorem mem_removeId {j : J} {y : Job J} {l : List (Job J)} :
    y ∈ removeId j l ↔ y ∈ l ∧ y.id ≠ j := by
  induction l with
  | nil => simp [removeId]
  | cons z zs ih =>
    by_cases hz : z.id = j
    · simp only [removeId, iteTrue hz, ih, List.mem_cons]
      refine ⟨fun hy => ⟨Or.inr hy.1, hy.2⟩, ?_⟩
      rintro ⟨hy1 | hy1, hy2⟩
      · exact absurd hz (hy1 ▸ hy2)
      · exact ⟨hy1, hy2⟩
    · simp only [removeId, iteFalse hz, ih, List.mem_cons]
      refine ⟨?_, ?_⟩
      · rintro (rfl | ⟨h1, h2⟩)
        · exact ⟨Or.inl rfl, hz⟩
        · exact ⟨Or.inr h1, h2⟩
      · rintro ⟨h1 | h1, h2⟩
        · exact Or.inl h1
        · exact Or.inr ⟨h1, h2⟩

theorem removeId_of_forall {j : J} {l : List (Job J)} (h : ∀ y ∈ l, y.id ≠ j) : removeId j l = l := by
  induction l with
  | nil => rfl
  | cons z zs ih =>
    have hz : z.id ≠ j := h z (by simp); simp only [removeId, iteFalse hz]
    rw [ih (fun y hy => h y (by simp [hy]))]

theorem length_removeId_le {j : J} {l : List (Job J)} : (removeId j l).length ≤ l.length := by
  induction l with
  | nil => simp [removeId]
  | cons z zs ih => by_cases hz : z.id = j <;> (first | (simp only [removeId, iteTrue hz, List.length_cons]; omega) | (simp only [removeId, iteFalse hz, List.length_cons]; omega))

theorem heavyCount_removeId_le {j : J} : ∀ l : List (Job J), heavyCount (removeId j l) ≤ heavyCount l
  | [] => Nat.le_refl 0
  | y :: ys => by
    have ih := heavyCount_removeId_le (j := j) ys
    by_cases hy : y.id = j
    · simp only [removeId, iteTrue hy, heavyCount]; omega
    · simp only [removeId, iteFalse hy, heavyCount]; omega

theorem uniq_removeId {j : J} {l : List (Job J)} (hu : Uniq l) : Uniq (removeId j l) := by
  induction hu with
  | nil => exact Uniq.nil
  | @cons z zs hzs _ ih =>
    by_cases hz : z.id = j
    · simp only [removeId, iteTrue hz]; exact ih
    · simp only [removeId, iteFalse hz]; exact Uniq.cons (fun y hy => hzs y (mem_removeId.mp hy).1) ih

/-- Releasing a uniquely-identified job returns exactly its weight. -/
theorem sum_removeId {x : Job J} {l : List (Job J)} (hu : Uniq l) (hx : x ∈ l) :
    sumWeights (removeId x.id l) + x.weight = sumWeights l := by
  induction hu with
  | nil => simp at hx
  | @cons z zs hzs _ ih =>
    rcases List.mem_cons.mp hx with hxz | hx'
    · rw [hxz]; simp only [removeId, ↓reduceIte, removeId_of_forall hzs, sumWeights]; omega
    · have hne : z.id ≠ x.id := fun he => hzs x hx' he.symm
      simp only [removeId, iteFalse hne, sumWeights]; have := ih hx'; omega

def finishFastSt (st : State J) (j : J) (how : Exit) : State J :=
  { st with fast := st.fast.erase j, exits := (j, how) :: st.exits }

/-- The shared RAII drop guard: finish, timeout, cancel and panic all hand back exact weight & slot. -/
def releaseSt (st : State J) (x : Job J) (how : Exit) : State J :=
  { st with
    active := removeId x.id st.active
    memUsed := st.memUsed - x.weight
    owner := fun t => if x.lane = .compile ∧ t = x.slot then none else st.owner t
    exits := (x.id, how) :: st.exits }

inductive Step (cfg : Config) : State J → State J → Prop where
  | admitFast (st : State J) (j : J) : Step cfg st (admitFastSt st j)
  | finishFast (st : State J) (j : J) (how : Exit) (hj : j ∈ st.fast) : Step cfg st (finishFastSt st j how)
  | admitCompile (st : State J) (j : J) (w s : Nat) (c : CompileClass) (hW : 0 < w)
      (hFresh : ∀ y ∈ st.active, y.id ≠ j) (hMem : st.memUsed + w ≤ cfg.budget)
      (hSlot : s < cfg.slots) (hFree : st.owner s = none)
      (hCap : c = .heavy → heavyCount st.active < cfg.compileCap)
      (hRes : c = .heavy → 2 ≤ cfg.slots → 2 * w ≤ cfg.budget → st.memUsed + w ≤ cfg.budget - w) :
      Step cfg st (admitCompileSt st j w s c)
  | admitTest (st : State J) (j : J) (w : Nat) (hW : 0 < w)
      (hFresh : ∀ y ∈ st.active, y.id ≠ j) (hMem : st.memUsed + w ≤ cfg.budget) :
      Step cfg st (admitTestSt st j w)
  | reject429 (st : State J) (j : J) (lane : Lane) (w : Nat) (hHeavy : lane ≠ .fastAst)
      (hRefused : cfg.budget < st.memUsed + w ∨ (lane = .compile ∧ ∀ s, s < cfg.slots → st.owner s ≠ none)) :
      Step cfg st (reject429St st j lane)
  | release (st : State J) (x : Job J) (how : Exit) (hx : x ∈ st.active) : Step cfg st (releaseSt st x how)

inductive Reachable (cfg : Config) : State J → Prop where
  | init : Reachable cfg initState
  | step {s₁ s₂ : State J} : Reachable cfg s₁ → Step cfg s₁ s₂ → Reachable cfg s₂

inductive Releases : State J → State J → Prop where
  | refl (st : State J) : Releases st st
  | head {st s₃ : State J} (x : Job J) (how : Exit) :
      x ∈ st.active → Releases (releaseSt st x how) s₃ → Releases st s₃

variable {cfg : Config}

theorem inv_finishFast {st : State J} (h : Inv cfg st) {j : J} {how : Exit} :
    Inv cfg (finishFastSt st j how) where
  memExact := h.memExact; memBound := h.memBound; uniq := h.uniq
  posWeight := h.posWeight; heavyOnly := h.heavyOnly; compileSlot := h.compileSlot
  ownerSound := h.ownerSound; heavyCap := h.heavyCap; fastNeverRejected := h.fastNeverRejected

theorem inv_release {st : State J} (h : Inv cfg st) (x : Job J) (how : Exit)
    (hx : x ∈ st.active) : Inv cfg (releaseSt st x how) where
  memExact := by have h1 := h.memExact; have h2 := sum_removeId h.uniq hx; simp only [releaseSt]; omega
  memBound := by have h1 := h.memBound; have h2 := sum_removeId h.uniq hx; simp only [releaseSt]; omega
  uniq := uniq_removeId h.uniq
  posWeight := fun y hy => h.posWeight y (mem_removeId.mp hy).1
  heavyOnly := fun y hy => h.heavyOnly y (mem_removeId.mp hy).1
  compileSlot := fun y hy hc => by
    simp only [releaseSt] at hy ⊢; obtain ⟨hy, hne⟩ := mem_removeId.mp hy
    obtain ⟨hlt, hown⟩ := h.compileSlot y hy hc; refine ⟨hlt, ?_⟩
    by_cases hcl : x.lane = .compile ∧ y.slot = x.slot
    · exfalso; obtain ⟨hxc, hs⟩ := hcl; have hxo := (h.compileSlot x hx hxc).2
      rw [← hs, hown] at hxo; injection hxo with hid; exact hne hid
    · rw [iteFalse hcl]; exact hown
  ownerSound := fun t k hk => by
    simp only [releaseSt] at hk ⊢
    by_cases hcl : x.lane = .compile ∧ t = x.slot
    · rw [iteTrue hcl] at hk; cases hk
    · rw [iteFalse hcl] at hk; obtain ⟨y, hy, hid, hc, hs⟩ := h.ownerSound t k hk
      refine ⟨y, mem_removeId.mpr ⟨hy, ?_⟩, hid, hc, hs⟩
      intro hyx; have hxy := h.uniq.eq_of_id hy hx hyx; rw [hxy] at hc hs; exact hcl ⟨hc, hs.symm⟩
  heavyCap := Nat.le_trans (heavyCount_removeId_le st.active) h.heavyCap
  fastNeverRejected := h.fastNeverRejected

theorem inv_step {s₁ s₂ : State J} (h : Inv cfg s₁) (hs : Step cfg s₁ s₂) : Inv cfg s₂ := by
  cases hs with
  | admitFast => exact inv_admitFast h
  | finishFast => exact inv_finishFast h
  | admitCompile _ _ _ _ hW hFresh hMem hSlot hFree hCap _ =>
    exact inv_admitCompile h hW hFresh hMem hSlot hFree hCap
  | admitTest _ _ hW hFresh hMem => exact inv_admitTest h hW hFresh hMem
  | reject429 _ _ _ hHeavy _ => exact inv_reject429 h hHeavy
  | release x how hx => exact inv_release h x how hx

theorem inv_reachable {st : State J} (h : Reachable cfg st) : Inv cfg st := by
  induction h with
  | init => exact inv_init cfg
  | step _ hs ih => exact inv_step ih hs

theorem Releases.reachable {s₁ s₂ : State J} (h : Reachable cfg s₁) (hr : Releases s₁ s₂) :
    Reachable cfg s₂ := by
  induction hr with
  | refl => exact h
  | head x how hx _ ih => exact ih (.step h (.release _ x how hx))

/-- Theorem 1 (weighted RAM admission): `memUsed = sumWeights active <= budget`. -/
theorem scheduler_mem_bounded {st : State J} (h : Reachable cfg st) :
    sumWeights st.active ≤ cfg.budget ∧ st.memUsed = sumWeights st.active ∧
    st.memUsed ≤ cfg.budget := by
  have hInv := inv_reachable h
  refine ⟨hInv.memBound, hInv.memExact, ?_⟩; rw [hInv.memExact]; exact hInv.memBound

/-- Theorem 2 (no permit leak, state form): idle => 0 RAM & every slot free. -/
theorem scheduler_no_permit_leak {st : State J} (h : Reachable cfg st)
    (hDrained : st.active = []) : st.memUsed = 0 ∧ ∀ s, st.owner s = none := by
  have hInv := inv_reachable h
  refine ⟨by simp [hInv.memExact, hDrained, sumWeights], fun s => ?_⟩
  cases ho : st.owner s with
  | none => rfl
  | some k => obtain ⟨x, hx, _⟩ := hInv.ownerSound s k ho; rw [hDrained] at hx; simp at hx

theorem scheduler_idle_of_mem_zero {st : State J} (h : Reachable cfg st)
    (h0 : st.memUsed = 0) : st.active = [] := by
  have hInv := inv_reachable h
  cases hA : st.active with
  | nil => rfl
  | cons x _ =>
    have hp := hInv.posWeight x (by rw [hA]; simp); have he := hInv.memExact
    rw [hA] at he; simp only [sumWeights] at he; omega

theorem releases_drain (how : J → Exit) :
    ∀ (n : Nat) (st : State J), st.active.length ≤ n → ∃ st', Releases st st' ∧ st'.active = []
  | 0, st, hl => by
    cases hA : st.active with
    | nil => exact ⟨st, .refl st, hA⟩
    | cons => rw [hA] at hl; simp at hl
  | n + 1, st, hl => by
    cases hA : st.active with
    | nil => exact ⟨st, .refl st, hA⟩
    | cons x xs =>
      have hx : x ∈ st.active := by rw [hA]; simp
      have h1 : (releaseSt st x (how x.id)).active = removeId x.id xs := by simp [releaseSt, hA, removeId]
      have h2 : (removeId x.id xs).length ≤ xs.length := length_removeId_le
      rw [hA] at hl; simp only [List.length_cons] at hl
      obtain ⟨st', hr, he⟩ := releases_drain how n _ (by rw [h1]; omega)
      exact ⟨st', .head x (how x.id) hx hr, he⟩

/-- Theorem 2 (no permit leak, trace form): draining all active heavy jobs hits 0 RAM & free slots. -/
theorem scheduler_drain {st : State J} (h : Reachable cfg st) (how : J → Exit) :
    ∃ st', Releases st st' ∧ Reachable cfg st' ∧ st'.active = [] ∧ st'.memUsed = 0 ∧
      ∀ s, st'.owner s = none := by
  obtain ⟨st', hr, he⟩ := releases_drain how st.active.length st (Nat.le_refl _)
  have hR := hr.reachable h; obtain ⟨h0, hs⟩ := scheduler_no_permit_leak hR he
  exact ⟨st', hr, hR, he, h0, hs⟩

/-- Theorem 3 (per-slot worker isolation): distinct active `Compile` jobs hold distinct in-range slots. -/
theorem scheduler_slot_isolation {st : State J} (h : Reachable cfg st) {j1 j2 : Job J}
    (h1 : j1 ∈ st.active) (h2 : j2 ∈ st.active)
    (hc1 : j1.lane = .compile) (hc2 : j2.lane = .compile) (hne : j1.id ≠ j2.id) :
    j1.slot ≠ j2.slot ∧ j1.slot < cfg.slots ∧ j2.slot < cfg.slots := by
  have hInv := inv_reachable h
  obtain ⟨hl1, ho1⟩ := hInv.compileSlot j1 h1 hc1; obtain ⟨hl2, ho2⟩ := hInv.compileSlot j2 h2 hc2
  refine ⟨fun hs => hne ?_, hl1, hl2⟩; rw [hs, ho2] at ho1; injection ho1 with h12; exact h12.symm

theorem scheduler_slot_isolation_jobs {st : State J} (h : Reachable cfg st) {j1 j2 : Job J}
    (h1 : j1 ∈ st.active) (h2 : j2 ∈ st.active)
    (hc1 : j1.lane = .compile) (hc2 : j2.lane = .compile) (hne : j1 ≠ j2) : j1.slot ≠ j2.slot :=
  (scheduler_slot_isolation h h1 h2 hc1 hc2 (fun hid => hne ((inv_reachable h).uniq.eq_of_id h1 h2 hid))).1

theorem scheduler_slot_owner_exact {st : State J} (h : Reachable cfg st) (s : Nat) (k : J) :
    st.owner s = some k ↔ ∃ x ∈ st.active, x.id = k ∧ x.lane = .compile ∧ x.slot = s := by
  have hInv := inv_reachable h
  exact ⟨hInv.ownerSound s k, fun ⟨x, hx, hid, hc, hsl⟩ => hid ▸ hsl ▸ (hInv.compileSlot x hx hc).2⟩

/-- Theorem 4 (zero head-of-line blocking): `FastAst` is admitted from ANY reachable state. -/
theorem scheduler_fast_lane_nonblocking {st : State J} (h : Reachable cfg st) (j : J) :
    Step cfg st (admitFastSt st j) ∧ Reachable cfg (admitFastSt st j) ∧
    j ∈ (admitFastSt st j).fast ∧ (admitFastSt st j).memUsed = st.memUsed ∧
    (admitFastSt st j).owner = st.owner ∧ (admitFastSt st j).active = st.active :=
  ⟨.admitFast st j, .step h (.admitFast st j), by simp [admitFastSt], rfl, rfl, rfl⟩

theorem scheduler_fast_lane_nonblocking_saturated {st : State J} (h : Reachable cfg st) (j : J)
    (hFull : st.memUsed = cfg.budget) (hBusy : ∀ s, s < cfg.slots → st.owner s ≠ none) :
    ∃ st', Step cfg st st' ∧ Reachable cfg st' ∧ j ∈ st'.fast ∧
      st'.memUsed = cfg.budget ∧ (∀ s, s < cfg.slots → st'.owner s ≠ none) ∧
      st'.active = st.active ∧ (∀ w, 0 < w → cfg.budget < st'.memUsed + w) := by
  obtain ⟨hs, hr, hj, hm, _, ha⟩ := scheduler_fast_lane_nonblocking h j
  refine ⟨admitFastSt st j, hs, hr, hj, hm.trans hFull, hBusy, ha, fun w hw => by rw [hm, hFull]; omega⟩

theorem scheduler_fast_lane_never_rejected {st : State J} (h : Reachable cfg st) :
    ∀ p ∈ st.rejected, p.2 ≠ .fastAst := (inv_reachable h).fastNeverRejected

theorem scheduler_compile_admit_or_429 (st : State J) (j : J) (w : Nat) (hW : 0 < w)
    (hFresh : ∀ y ∈ st.active, y.id ≠ j) :
    (∃ s, Step cfg st (admitCompileSt st j w s .express)) ∨ Step cfg st (reject429St st j .compile) := by
  by_cases hm : st.memUsed + w ≤ cfg.budget
  · by_cases hs : ∃ s, s < cfg.slots ∧ st.owner s = none
    · obtain ⟨s, hs1, hs2⟩ := hs
      exact Or.inl ⟨s, .admitCompile st j w s .express hW hFresh hm hs1 hs2 (fun h => by cases h) (fun h => by cases h)⟩
    · exact Or.inr (.reject429 st j .compile w (by decide) (Or.inr ⟨rfl, fun s hs1 hs2 => hs ⟨s, hs1, hs2⟩⟩))
  · exact Or.inr (.reject429 st j .compile w (by decide) (Or.inl (by omega)))

theorem scheduler_test_admit_or_429 (st : State J) (j : J) (w : Nat) (hW : 0 < w)
    (hFresh : ∀ y ∈ st.active, y.id ≠ j) :
    Step cfg st (admitTestSt st j w) ∨ Step cfg st (reject429St st j .test) := by
  by_cases hm : st.memUsed + w ≤ cfg.budget
  · exact Or.inl (.admitTest st j w hW hFresh hm)
  · exact Or.inr (.reject429 st j .test w (by decide) (Or.inl (by omega)))

/-- Theorem 5a: concurrent `Heavy` compile jobs never exceed `cfg.compileCap`. -/
theorem scheduler_heavy_compile_bounded {st : State J} (h : Reachable cfg st) :
    heavyCount st.active ≤ cfg.compileCap := (inv_reachable h).heavyCap

theorem nodup_length_le_filter_add_one {S : List Nat} (k : Nat) (hn : S.Nodup) :
    S.length ≤ (S.filter (fun s => decide (s ≠ k))).length + 1 := by
  induction S with
  | nil => simp
  | cons a as ih =>
    have hnd := List.nodup_cons.1 hn
    have ih' := ih hnd.2
    by_cases hak : a = k
    · have hEq : as.filter (fun s => decide (s ≠ k)) = as :=
        List.filter_eq_self.2 (fun s hs => decide_eq_true (fun hsk => hnd.1 (hak ▸ hsk ▸ hs)))
      simp only [List.filter_cons, hak, ne_eq, not_true_eq_false, decide_false, Bool.false_eq_true,
        ↓reduceIte, hEq, List.length_cons]; omega
    · have hne : decide (a ≠ k) = true := decide_eq_true hak
      simp only [List.filter_cons, hne, ↓reduceIte, List.length_cons]; omega

-- Pigeonhole on worker slots: duplicate-free slots owned by active jobs cannot outnumber active jobs.
omit [DecidableEq J] in
theorem slots_cover_le_active (S : List Nat) (hn : S.Nodup) :
    ∀ (L : List (Job J)), (∀ s ∈ S, ∃ x ∈ L, x.slot = s) → S.length ≤ L.length
  | [], hcov => by cases S with | nil => simp | cons s _ => obtain ⟨_, hx, _⟩ := hcov s (by simp); simp at hx
  | y :: ys, hcov => by
    have ih := slots_cover_le_active (S.filter (fun s => decide (s ≠ y.slot))) (hn.filter _) ys fun s hs => by
      simp only [List.mem_filter, decide_eq_true_eq] at hs
      obtain ⟨x, hx, hxs⟩ := hcov s hs.1
      rcases List.mem_cons.1 hx with rfl | hxy
      · exact absurd hxs.symm hs.2
      · exact ⟨x, hxy, hxs⟩
    have hstep := nodup_length_le_filter_add_one y.slot hn
    simp only [List.length_cons]; omega

/-- Theorem 5b (Heavy non-starvation, slot + budget): when `2 <= cfg.slots`, `(compileCap + 1) * w <= budget`,
    and all active jobs are `.heavy` compiles of weight `w`, an `.express` compile ALWAYS succeeds immediately. -/
theorem scheduler_express_never_starved_by_heavy {st : State J} (h : Reachable cfg st)
    (hSlots : 2 ≤ cfg.slots) {j : J} {w : Nat} (hW : 0 < w)
    (hFresh : ∀ y ∈ st.active, y.id ≠ j)
    (hBud : (cfg.compileCap + 1) * w ≤ cfg.budget)
    (hAllHeavy : ∀ x ∈ st.active, x.lane = .compile ∧ x.cclass = .heavy ∧ x.weight = w) :
    ∃ s, Step cfg st (admitCompileSt st j w s .express) := by
  have hInv := inv_reachable h
  have hLenHeavy : st.active.length = heavyCount st.active := by
    suffices hGen : ∀ (L : List (Job J)), (∀ x ∈ L, x.lane = .compile ∧ x.cclass = .heavy) →
        L.length = heavyCount L from hGen st.active fun x hx => ⟨(hAllHeavy x hx).1, (hAllHeavy x hx).2.1⟩
    intro L hL; induction L with
    | nil => rfl
    | cons z zs ih =>
      have hz := hL z (by simp)
      simp only [List.length_cons, heavyCount, hz.1, hz.2, and_self, ↓reduceIte]
      have := ih (fun u hu => hL u (by simp [hu])); omega
  have hLtSlots : st.active.length < cfg.slots := by
    have := hInv.heavyCap; have := compileCap_lt_slots hSlots; omega
  have hMem : st.memUsed + w ≤ cfg.budget := by
    have h1 := hInv.memExact
    have h2 := sumWeights_le_of_const st.active (fun x hx => (hAllHeavy x hx).2.2)
    have h3 : st.active.length ≤ cfg.compileCap := by have := hInv.heavyCap; omega
    have h4 : st.active.length * w ≤ cfg.compileCap * w := Nat.mul_le_mul_right w h3
    rw [Nat.succ_mul] at hBud; omega
  have hFree : ∃ s, s < cfg.slots ∧ st.owner s = none := by
    by_cases hex : ∃ s, s < cfg.slots ∧ st.owner s = none
    · exact hex
    · exfalso
      have hcov : ∀ s ∈ List.range cfg.slots, ∃ x ∈ st.active, x.slot = s := by
        intro s hs; rw [List.mem_range] at hs
        have hne : st.owner s ≠ none := fun hn => hex ⟨s, hs, hn⟩
        cases ho : st.owner s with
        | none => exact absurd ho hne
        | some k => obtain ⟨x, hx, _, _, hxs⟩ := hInv.ownerSound s k ho; exact ⟨x, hx, hxs⟩
      have hle := slots_cover_le_active (List.range cfg.slots) List.nodup_range st.active hcov
      rw [List.length_range] at hle; omega
  obtain ⟨s, hs1, hs2⟩ := hFree
  exact ⟨s, .admitCompile st j w s .express hW hFresh hMem hs1 hs2 (fun h => by cases h) (fun h => by cases h)⟩

end Release

section Witness

def wCfg : Config := { budget := 10, slots := 2 }
def w1 : State Nat := admitCompileSt initState 1 4 0
def w2 : State Nat := admitCompileSt w1 2 4 1
def w3 : State Nat := admitTestSt w2 3 2
def w4 : State Nat := reject429St w3 4 .test
def w5 : State Nat := reject429St w4 7 .compile
def w6 : State Nat := admitFastSt w5 5
def w7 : State Nat := releaseSt w6 { id := 1, lane := .compile, weight := 4, slot := 0 } .finish
def w8 : State Nat := admitCompileSt w7 6 4 0
def w9 : State Nat := releaseSt w8 { id := 6, lane := .compile, weight := 4, slot := 0 } .panic
def w10 : State Nat := releaseSt w9 { id := 2, lane := .compile, weight := 4, slot := 1 } .timeout
def w11 : State Nat := releaseSt w10 { id := 3, lane := .test, weight := 2, slot := 0 } .cancel
def w12 : State Nat := finishFastSt w11 5 .finish
def wh1 : State Nat := admitCompileSt initState 101 4 0 .heavy
def wh2 : State Nat := admitCompileSt wh1 102 4 1 .express

theorem w1_reachable : Reachable wCfg w1 :=
  .step .init (.admitCompile initState 1 4 0 .express (by decide) (by decide) (by decide) (by decide) (by decide) (fun h => by cases h) (fun h => by cases h))
theorem w2_reachable : Reachable wCfg w2 :=
  .step w1_reachable (.admitCompile w1 2 4 1 .express (by decide) (by decide) (by decide) (by decide) (by decide) (fun h => by cases h) (fun h => by cases h))
theorem w3_reachable : Reachable wCfg w3 := .step w2_reachable (.admitTest w2 3 2 (by decide) (by decide) (by decide))
theorem w4_reachable : Reachable wCfg w4 := .step w3_reachable (.reject429 w3 4 .test 1 (by decide) (Or.inl (by decide)))
theorem w5_reachable : Reachable wCfg w5 := .step w4_reachable (.reject429 w4 7 .compile 4 (by decide) (Or.inr ⟨rfl, by decide⟩))
theorem w6_reachable : Reachable wCfg w6 := .step w5_reachable (.admitFast w5 5)
theorem w7_reachable : Reachable wCfg w7 := .step w6_reachable (.release w6 _ .finish (by decide))
theorem w8_reachable : Reachable wCfg w8 :=
  .step w7_reachable (.admitCompile w7 6 4 0 .express (by decide) (by decide) (by decide) (by decide) (by decide) (fun h => by cases h) (fun h => by cases h))
theorem w9_reachable : Reachable wCfg w9 := .step w8_reachable (.release w8 _ .panic (by decide))
theorem w10_reachable : Reachable wCfg w10 := .step w9_reachable (.release w9 _ .timeout (by decide))
theorem w11_reachable : Reachable wCfg w11 := .step w10_reachable (.release w10 _ .cancel (by decide))
theorem w12_reachable : Reachable wCfg w12 := .step w11_reachable (.finishFast w11 5 .finish (by decide))
theorem wh1_reachable : Reachable wCfg wh1 :=
  .step .init (.admitCompile initState 101 4 0 .heavy (by decide) (by decide) (by decide) (by decide) (by decide) (fun _ => by decide) (fun _ _ _ => by decide))
theorem wh2_reachable : Reachable wCfg wh2 :=
  .step wh1_reachable (.admitCompile wh1 102 4 1 .express (by decide) (by decide) (by decide) (by decide) (by decide) (fun h => by cases h) (fun h => by cases h))

theorem witness_saturated :
    w3.memUsed = wCfg.budget ∧ (∀ s, s < wCfg.slots → w3.owner s ≠ none) ∧
    w3.owner 0 = some 1 ∧ w3.owner 1 = some 2 ∧ w3.active.length = 3 := by decide
theorem witness_429 : w5.rejected = [(7, .compile), (4, .test)] ∧ w5.memUsed = wCfg.budget ∧ w5.active.length = 3 := by decide
theorem witness_fast_while_saturated : 5 ∈ w6.fast ∧ w6.memUsed = wCfg.budget ∧ (∀ s, s < wCfg.slots → w6.owner s ≠ none) := by decide
theorem witness_fast_lane_theorem_applies :
    ∃ st', Step wCfg w5 st' ∧ Reachable wCfg st' ∧ 5 ∈ st'.fast ∧
      st'.memUsed = wCfg.budget ∧ (∀ s, s < wCfg.slots → st'.owner s ≠ none) ∧
      st'.active = w5.active ∧ (∀ w, 0 < w → wCfg.budget < st'.memUsed + w) :=
  scheduler_fast_lane_nonblocking_saturated w5_reachable 5 (by decide) (by decide)
theorem witness_slot_reuse : w7.owner 0 = none ∧ w8.owner 0 = some 6 ∧ w8.memUsed = wCfg.budget := by decide
theorem witness_drained : w11.active = [] ∧ w11.memUsed = 0 ∧ w11.exits.map Prod.snd = [.cancel, .timeout, .panic, .finish] ∧ w12.fast = [] := by decide
theorem witness_all_slots_free : ∀ s, w11.owner s = none := (scheduler_no_permit_leak w11_reachable (by decide)).2
theorem witness_heavy_cap_and_express_admitted :
    heavyCount wh1.active = wCfg.compileCap ∧ heavyCount wh2.active = wCfg.compileCap ∧
    wh2.owner 0 = some 101 ∧ wh2.owner 1 = some 102 := by decide

end Witness
end SACE.ServerSchedulerLanes
