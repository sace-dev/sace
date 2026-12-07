/-!
# The one-thread heavy-work lane

Machine-checked companion of `models/heavy_lane.qnt` and
`sace-server/src/heavy_lane.rs`, for any number of jobs.

* At most one heavy job runs.
* Every submitted job is answered, running or queued, in submission order: nothing is lost,
  repeated or overtaken.
* A job's outcome, panic included, leaves the lane able to take the next one, and every
  queued job can be reached.
* Stopping the process is enabled in every state, whatever the lane holds.
-/

namespace SACE.HeavyLane

structure State (J : Type) where
  submitted : List J
  /-- Answered jobs, each with whether it panicked, oldest first. -/
  answered : List (J × Bool)
  running : List J
  queue : List J
  stopping : Bool
  exited : Bool

def init (J : Type) : State J := ⟨[], [], [], [], false, false⟩

inductive Step {J : Type} : State J → State J → Prop where
  | submit (s : State J) (j : J) (up : s.exited = false) :
      Step s { s with submitted := s.submitted ++ [j], queue := s.queue ++ [j] }
  | start (s : State J) (j : J) (rest : List J) (up : s.exited = false)
      (free : s.running = []) (next : s.queue = j :: rest) :
      Step s { s with running := [j], queue := rest }
  | finish (s : State J) (j : J) (panicked : Bool) (up : s.exited = false)
      (current : s.running = [j]) :
      Step s { s with answered := s.answered ++ [(j, panicked)], running := [] }
  | requestStop (s : State J) (up : s.exited = false) : Step s { s with stopping := true }
  | exit (s : State J) (asked : s.stopping = true) (up : s.exited = false) :
      Step s { s with exited := true }

inductive Steps {J : Type} : State J → State J → Prop where
  | refl (s : State J) : Steps s s
  | head {a b c : State J} : Step a b → Steps b c → Steps a c

def Reachable {J : Type} (s : State J) : Prop := Steps (init J) s

def Inv {J : Type} (s : State J) : Prop :=
  s.running.length ≤ 1 ∧
    s.answered.map Prod.fst ++ s.running ++ s.queue = s.submitted

theorem init_inv {J : Type} : Inv (init J) := ⟨Nat.zero_le _, rfl⟩

theorem step_preserves {J : Type} {a b : State J} (h : Step a b) (inv : Inv a) : Inv b := by
  obtain ⟨one, order⟩ := inv
  cases h with
  | submit j _ =>
    refine ⟨one, ?_⟩
    show _ ++ _ ++ (a.queue ++ [j]) = a.submitted ++ [j]
    rw [← List.append_assoc, order]
  | start j rest _ free next =>
    refine ⟨Nat.le_refl 1, ?_⟩
    rw [free, next] at order
    simpa using order
  | finish j panicked _ current =>
    refine ⟨Nat.zero_le _, ?_⟩
    rw [current] at order
    simpa using order
  | requestStop _ => exact ⟨one, order⟩
  | exit _ _ => exact ⟨one, order⟩

theorem steps_preserve {J : Type} {a b : State J} (h : Steps a b) (inv : Inv a) : Inv b := by
  induction h with
  | refl => exact inv
  | head first _ ih => exact ih (step_preserves first inv)

/-- At most one heavy job runs at a time. -/
theorem single_lane {J : Type} {s : State J} (h : Reachable s) : s.running.length ≤ 1 :=
  (steps_preserve h init_inv).1

/-- Answered, then running, then queued jobs are exactly the submitted ones, in order. -/
theorem fifo_and_nothing_lost {J : Type} {s : State J} (h : Reachable s) :
    s.answered.map Prod.fst ++ s.running ++ s.queue = s.submitted :=
  (steps_preserve h init_inv).2

/-- A free lane takes the oldest queued job, whatever happened to earlier ones. -/
theorem free_lane_starts_next {J : Type} (s : State J) (j : J) (rest : List J)
    (up : s.exited = false) (free : s.running = []) (next : s.queue = j :: rest) :
    ∃ t, Step s t ∧ t.running = [j] :=
  ⟨_, .start s j rest up free next, rfl⟩

private theorem reach_from_free {J : Type} (j : J) (post : List J) :
    ∀ (ahead : List J) (s : State J), s.exited = false → s.running = [] →
      s.queue = ahead ++ j :: post → ∃ t, Steps s t ∧ t.running = [j]
  | [], s, up, free, queued =>
    ⟨_, .head (.start s j post up free queued) (.refl _), rfl⟩
  | a :: more, s, up, free, queued => by
    have begun := Step.start s a (more ++ j :: post) up free queued
    have ended := Step.finish { s with running := [a], queue := more ++ j :: post } a true up rfl
    let after : State J :=
      ⟨s.submitted, s.answered ++ [(a, true)], [], more ++ j :: post, s.stopping, s.exited⟩
    obtain ⟨t, rest, last⟩ := reach_from_free j post more after up rfl rfl
    exact ⟨t, .head begun (.head ended rest), last⟩

/-- Every queued job is reached, even if each job ahead of it panics. -/
theorem queued_job_is_reached {J : Type} {s : State J} (h : Reachable s) (up : s.exited = false)
    (j : J) (ahead post : List J) (queued : s.queue = ahead ++ j :: post) :
    ∃ t, Steps s t ∧ t.running = [j] := by
  have one := single_lane h
  match current : s.running with
  | [] => exact reach_from_free j post ahead s up current queued
  | [a] =>
    obtain ⟨t, rest, last⟩ := reach_from_free j post ahead
      { s with answered := s.answered ++ [(a, true)], running := [] } up rfl queued
    exact ⟨t, .head (.finish s a true up current) rest, last⟩
  | _ :: _ :: _ => rw [current] at one; exact absurd one (by simp)

/-- A requested stop is enabled at once: it needs nothing of the running or queued jobs. -/
theorem exit_never_waits {J : Type} (s : State J) (asked : s.stopping = true)
    (up : s.exited = false) : ∃ t, Step s t ∧ t.exited = true :=
  ⟨_, .exit s asked up, rfl⟩

end SACE.HeavyLane
