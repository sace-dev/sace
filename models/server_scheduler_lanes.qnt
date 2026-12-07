// -*- mode: Bluespec; -*-

/// SACE server scheduler: 3-lane scheduling, weighted RAM admission control (`MemoryBudget`)
/// and per-slot worker isolation (issues #98, #101, #102).
///
/// Every request is routed to exactly one lane:
///   FastAst : AST reads / `stage_batch` edits / doc-only (`.md`/`.txt`) commits (weight 0).
///             Dedicated lane; NEVER waits on `Compile` / `Test` lanes or `MemoryBudget`.
///   Compile : `validate_scoped`, classified `"express"` or `"heavy"` (manifests or >3 pkgs).
///             Takes exclusive slot `0..N_SLOTS-1` AND reserves `W_COMPILE`. Heavy compiles are
///             capped at `MAX_HEAVY_COMPILE` (< `N_SLOTS` when `N_SLOTS >= 2`) plus a `W_COMPILE`
///             Express RAM reserve so Heavy builds never starve Express commits.
///   Test    : `run_tests`. Reserves `W_TEST_LIGHT` or `W_TEST_HEAVY`, else `429 Retry-After`.
///
/// A heavy job ends by finishing, timing out, or being cancelled / panicking via the same RAII
/// drop guard, returning its exact weight and worker slot.
///
/// Invariants (all exhaustive via TLC):
///   invMemBounded, invSlotExclusive, invNoFastHolBlocking, invCleanIdle,
///   invHeavyCompileBounded, invExpressNeverStarvedByHeavy.
///
/// Planted bugs (each must be a TLC `[violation]`):
///   unbounded_test_ram, leak_permit_on_cancel, shared_slot, shared_pool_hol,
///   unbounded_heavy_compile.
module server_scheduler_lanes {
  const JOBS: Set[str]
  const N_SLOTS: int
  const MAX_MEM_BUDGET: int
  const W_COMPILE: int
  const W_TEST_LIGHT: int
  const W_TEST_HEAVY: int
  const MAX_TESTS_BY_COUNT: int
  const MAX_HEAVY_COMPILE: int
  const MAX_FAST: int
  const BUG: str

  pure val SLOTS = 0.to(N_SLOTS - 1)
  pure val NO_SLOT = -1
  pure val FREE = ""
  pure val TEST_WEIGHTS = Set(W_TEST_LIGHT, W_TEST_HEAVY)
  pure val LANES = Set("compile", "test")
  pure val COMPILE_CLASSES = Set("express", "heavy")

  type Job = { st: str, lane: str, w: int, slot: int, cclass: str }
  pure val IDLE_JOB: Job = { st: "idle", lane: "", w: 0, slot: NO_SLOT, cclass: "" }

  var jobs: str -> Job
  var memUsed: int
  var slotHeld: int -> str
  var fastActive: int
  var sawCancel: bool
  var sawTimeout: bool
  var lastEvent: str

  val activeJobs = JOBS.filter(j => jobs.get(j).st == "active")
  val activeCompile = activeJobs.filter(j => jobs.get(j).lane == "compile")
  val activeHeavyCompile = activeCompile.filter(j => jobs.get(j).cclass == "heavy")
  val activeExpressCompile = activeCompile.filter(j => jobs.get(j).cclass == "express")
  val activeTests = activeJobs.filter(j => jobs.get(j).lane == "test")
  val activeWeight = activeJobs.fold(0, (acc, j) => acc + jobs.get(j).w)
  val freeSlots = SLOTS.filter(s => slotHeld.get(s) == FREE)
  val saturated = memUsed == MAX_MEM_BUDGET and freeSlots == Set()

  val fastLaneReady = if (BUG == "shared_pool_hol") freeSlots != Set() else true

  def compileAdmissible(c: str): bool = {
    val slotOk = BUG == "shared_slot" or freeSlots != Set()
    val expressFit = memUsed + W_COMPILE <= MAX_MEM_BUDGET and slotOk
    if (c == "heavy" and BUG != "unbounded_heavy_compile") all {
      slotOk,
      activeHeavyCompile.size() < MAX_HEAVY_COMPILE,
      if (N_SLOTS >= 2 and MAX_MEM_BUDGET >= 2 * W_COMPILE)
        memUsed + W_COMPILE <= MAX_MEM_BUDGET - W_COMPILE
      else
        memUsed + W_COMPILE <= MAX_MEM_BUDGET,
    } else {
      expressFit
    }
  }

  def compileSlotOk(s: int): bool = BUG == "shared_slot" or slotHeld.get(s) == FREE

  def testAdmissible(w: int): bool =
    if (BUG == "unbounded_test_ram") activeTests.size() < MAX_TESTS_BY_COUNT
    else memUsed + w <= MAX_MEM_BUDGET

  action init = all {
    jobs' = JOBS.mapBy(_ => IDLE_JOB), memUsed' = 0, slotHeld' = SLOTS.mapBy(_ => FREE),
    fastActive' = 0, sawCancel' = false, sawTimeout' = false, lastEvent' = "init",
  }

  /// Weight 0, in-process: never touches the budget or the worker slots.
  action admitFast = all {
    fastActive < MAX_FAST, fastLaneReady,
    jobs' = jobs, memUsed' = memUsed, slotHeld' = slotHeld,
    fastActive' = fastActive + 1, sawCancel' = sawCancel, sawTimeout' = sawTimeout,
    lastEvent' = "admitFast",
  }

  action finishFast = all {
    fastActive > 0, jobs' = jobs, memUsed' = memUsed, slotHeld' = slotHeld,
    fastActive' = fastActive - 1, sawCancel' = sawCancel, sawTimeout' = sawTimeout,
    lastEvent' = "finishFast",
  }

  /// `validate_scoped`: exclusive worker slot `s`, Heavy cap/reserve check, and `W_COMPILE` atomic.
  action admitCompile(j: str, s: int, c: str): bool = all {
    jobs.get(j).st == "idle", compileAdmissible(c), compileSlotOk(s),
    jobs' = jobs.set(j, { st: "active", lane: "compile", w: W_COMPILE, slot: s, cclass: c }),
    memUsed' = memUsed + W_COMPILE, slotHeld' = slotHeld.set(s, j),
    fastActive' = fastActive, sawCancel' = sawCancel, sawTimeout' = sawTimeout,
    lastEvent' = "admitCompile",
  }

  /// `run_tests`: reserves its weight (no worker slot).
  action admitTest(j: str, w: int): bool = all {
    jobs.get(j).st == "idle", testAdmissible(w),
    jobs' = jobs.set(j, { st: "active", lane: "test", w: w, slot: NO_SLOT, cclass: "" }),
    memUsed' = memUsed + w, slotHeld' = slotHeld,
    fastActive' = fastActive, sawCancel' = sawCancel, sawTimeout' = sawTimeout,
    lastEvent' = "admitTest",
  }

  /// `429 Retry-After`, immediately: nothing admitted, reserved, or queued.
  action rejectOverBudget429(j: str, lane: str, w: int, c: str): bool = all {
    jobs.get(j).st == "idle",
    if (lane == "test") not(testAdmissible(w)) else not(compileAdmissible(c)),
    jobs' = jobs, memUsed' = memUsed, slotHeld' = slotHeld,
    fastActive' = fastActive, sawCancel' = sawCancel, sawTimeout' = sawTimeout,
    lastEvent' = if (lane == "test") "reject429Test" else "reject429Compile",
  }

  /// The ONE release path (RAII drop guard) shared by finish, timeout and cancel / panic.
  action release(j: str, how: str): bool = {
    val job = jobs.get(j)
    val leakWeight = how == "cancel" and BUG == "leak_permit_on_cancel"
    all {
      job.st == "active",
      jobs' = jobs.set(j, IDLE_JOB),
      memUsed' = if (leakWeight) memUsed else memUsed - job.w,
      slotHeld' = if (job.lane == "compile") slotHeld.set(job.slot, FREE) else slotHeld,
      fastActive' = fastActive,
      sawCancel' = (sawCancel or how == "cancel"),
      sawTimeout' = (sawTimeout or how == "timeout"),
      lastEvent' = how,
    }
  }

  action finishJob(j: str): bool = release(j, "finish")
  action timeoutJob(j: str): bool = release(j, "timeout")
  action cancelOrPanicJob(j: str): bool = release(j, "cancel")

  action step = {
    nondet j = JOBS.oneOf()
    nondet s = SLOTS.oneOf()
    nondet w = TEST_WEIGHTS.oneOf()
    nondet lane = LANES.oneOf()
    nondet c = COMPILE_CLASSES.oneOf()
    any {
      admitFast, finishFast, admitCompile(j, s, c), admitTest(j, w),
      rejectOverBudget429(j, lane, w, c), finishJob(j), timeoutJob(j), cancelOrPanicJob(j),
    }
  }

  val invMemBounded = all {
    memUsed <= MAX_MEM_BUDGET, memUsed == activeWeight,
    activeCompile.forall(j => jobs.get(j).w == W_COMPILE),
    activeTests.forall(j => TEST_WEIGHTS.contains(jobs.get(j).w)),
  }

  val invSlotExclusive = all {
    activeCompile.forall(a => activeCompile.forall(b => a != b implies jobs.get(a).slot != jobs.get(b).slot)),
    activeCompile.forall(a => SLOTS.contains(jobs.get(a).slot) and slotHeld.get(jobs.get(a).slot) == a),
    SLOTS.forall(s => slotHeld.get(s) != FREE implies
      (activeCompile.contains(slotHeld.get(s)) and jobs.get(slotHeld.get(s)).slot == s)),
  }

  val invNoFastHolBlocking = saturated implies fastLaneReady
  val invCleanIdle = activeJobs == Set() implies (memUsed == 0 and freeSlots == SLOTS)
  val invHeavyCompileBounded = all {
    activeHeavyCompile.size() <= MAX_HEAVY_COMPILE,
    activeCompile.forall(j => COMPILE_CLASSES.contains(jobs.get(j).cclass)),
  }
  val invExpressNeverStarvedByHeavy =
    (N_SLOTS >= 2 and MAX_MEM_BUDGET >= 2 * W_COMPILE
      and activeExpressCompile == Set() and activeTests == Set())
      implies compileAdmissible("express")

  val invAll = all {
    invMemBounded, invSlotExclusive, invNoFastHolBlocking, invCleanIdle,
    invHeavyCompileBounded, invExpressNeverStarvedByHeavy,
  }

  val obsFastDuringFullMem = lastEvent == "admitFast" and saturated
  val obsReject429 = lastEvent == "reject429Test"
  val obsRecoverAfterCancelTimeout = sawCancel and sawTimeout and saturated
  val obsAllSlotsUsedInParallel = activeCompile.size() == N_SLOTS and freeSlots == Set()
  val obsHeavyAtCapExpressAdmitted =
    activeHeavyCompile.size() == MAX_HEAVY_COMPILE and activeExpressCompile.size() >= 1
}

module ssl_real {
  import server_scheduler_lanes(JOBS = Set("j1", "j2", "j3"), N_SLOTS = 2, MAX_MEM_BUDGET = 5,
    W_COMPILE = 2, W_TEST_LIGHT = 1, W_TEST_HEAVY = 3, MAX_TESTS_BY_COUNT = 2,
    MAX_HEAVY_COMPILE = 1, MAX_FAST = 2, BUG = "none").*
}
module ssl_bug_unbounded_test_ram {
  import server_scheduler_lanes(JOBS = Set("j1", "j2", "j3"), N_SLOTS = 2, MAX_MEM_BUDGET = 5,
    W_COMPILE = 2, W_TEST_LIGHT = 1, W_TEST_HEAVY = 3, MAX_TESTS_BY_COUNT = 2,
    MAX_HEAVY_COMPILE = 1, MAX_FAST = 2, BUG = "unbounded_test_ram").*
}
module ssl_bug_leak_permit_on_cancel {
  import server_scheduler_lanes(JOBS = Set("j1", "j2", "j3"), N_SLOTS = 2, MAX_MEM_BUDGET = 5,
    W_COMPILE = 2, W_TEST_LIGHT = 1, W_TEST_HEAVY = 3, MAX_TESTS_BY_COUNT = 2,
    MAX_HEAVY_COMPILE = 1, MAX_FAST = 2, BUG = "leak_permit_on_cancel").*
}
module ssl_bug_shared_slot {
  import server_scheduler_lanes(JOBS = Set("j1", "j2", "j3"), N_SLOTS = 2, MAX_MEM_BUDGET = 5,
    W_COMPILE = 2, W_TEST_LIGHT = 1, W_TEST_HEAVY = 3, MAX_TESTS_BY_COUNT = 2,
    MAX_HEAVY_COMPILE = 1, MAX_FAST = 2, BUG = "shared_slot").*
}
module ssl_bug_shared_pool_hol {
  import server_scheduler_lanes(JOBS = Set("j1", "j2", "j3"), N_SLOTS = 2, MAX_MEM_BUDGET = 5,
    W_COMPILE = 2, W_TEST_LIGHT = 1, W_TEST_HEAVY = 3, MAX_TESTS_BY_COUNT = 2,
    MAX_HEAVY_COMPILE = 1, MAX_FAST = 2, BUG = "shared_pool_hol").*
}
module ssl_bug_unbounded_heavy_compile {
  import server_scheduler_lanes(JOBS = Set("j1", "j2", "j3"), N_SLOTS = 2, MAX_MEM_BUDGET = 5,
    W_COMPILE = 2, W_TEST_LIGHT = 1, W_TEST_HEAVY = 3, MAX_TESTS_BY_COUNT = 2,
    MAX_HEAVY_COMPILE = 1, MAX_FAST = 2, BUG = "unbounded_heavy_compile").*
}
