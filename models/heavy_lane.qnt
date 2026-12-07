// -*- mode: Bluespec; -*-
// SACE — the one-thread heavy-work lane (`sace-server/src/heavy_lane.rs`)
//
// Work that materializes whole-repository snapshots (PR export, Git pull, auto-sync) queues
// for one long-lived thread. At most one such job runs, jobs start in the order submitted, a
// panicking job fails alone, and stopping the server never waits for the lane.
//
// Planted bugs:
//   BUG_CONCURRENT        : a job starts while another runs      -> invSingleLane
//   BUG_NEWEST_FIRST      : the lane takes the newest job first  -> invFifo
//   BUG_PANIC_KILLS_LANE  : a panic unwinds the lane thread      -> invLaneSurvives
//   BUG_SHUTDOWN_JOINS    : shutdown waits for the lane to drain -> invExitNeverWaits

module heavy_lane_core {
  const BUG_CONCURRENT: bool
  const BUG_NEWEST_FIRST: bool
  const BUG_PANIC_KILLS_LANE: bool
  const BUG_SHUTDOWN_JOINS: bool

  pure val JOBS = Set(1, 2, 3)

  var submitted: List[int]  // in the order the callers queued them
  var started: List[int]    // in the order the lane took them
  var queue: List[int]
  var running: Set[int]
  var done: Set[int]        // answered with a value
  var failed: Set[int]      // answered with the panic
  var alive: bool           // the lane thread
  var stopping: bool        // shutdown was requested
  var exited: bool          // the process is gone

  action init = all {
    submitted' = [], started' = [], queue' = [], running' = Set(),
    done' = Set(), failed' = Set(), alive' = true, stopping' = false, exited' = false,
  }

  val seen: Set[int] = submitted.indices().map(i => submitted[i])
  val drained = running == Set() and queue == []
  val mayExit = not(BUG_SHUTDOWN_JOINS) or drained

  action submit(j: int): bool = all {
    not(exited), not(seen.contains(j)),
    submitted' = submitted.append(j), queue' = queue.append(j),
    started' = started, running' = running, done' = done, failed' = failed,
    alive' = alive, stopping' = stopping, exited' = exited,
  }

  action start = {
    val at = if (BUG_NEWEST_FIRST) queue.length() - 1 else 0
    all {
      not(exited), alive, queue != [],
      BUG_CONCURRENT or running == Set(),
      started' = started.append(queue[at]),
      running' = running.union(Set(queue[at])),
      queue' = if (BUG_NEWEST_FIRST) queue.slice(0, at) else queue.slice(1, queue.length()),
      submitted' = submitted, done' = done, failed' = failed,
      alive' = alive, stopping' = stopping, exited' = exited,
    }
  }

  action finish(j: int, panicked: bool): bool = all {
    not(exited), running.contains(j),
    running' = running.exclude(Set(j)),
    done' = if (panicked) done else done.union(Set(j)),
    failed' = if (panicked) failed.union(Set(j)) else failed,
    alive' = (alive and not(panicked and BUG_PANIC_KILLS_LANE)),
    submitted' = submitted, started' = started, queue' = queue,
    stopping' = stopping, exited' = exited,
  }

  action requestStop = all {
    not(exited), not(stopping), stopping' = true,
    submitted' = submitted, started' = started, queue' = queue, running' = running,
    done' = done, failed' = failed, alive' = alive, exited' = exited,
  }

  action exit = all {
    stopping, not(exited), mayExit, exited' = true,
    submitted' = submitted, started' = started, queue' = queue, running' = running,
    done' = done, failed' = failed, alive' = alive, stopping' = stopping,
  }

  action halted = all {
    exited,
    submitted' = submitted, started' = started, queue' = queue, running' = running,
    done' = done, failed' = failed, alive' = alive, stopping' = stopping, exited' = exited,
  }

  action step = {
    nondet j = JOBS.oneOf()
    nondet panicked = Set(true, false).oneOf()
    any { submit(j), start, finish(j, panicked), requestStop, exit, halted }
  }

  val invSingleLane = running.size() <= 1
  val invFifo = started.length() <= submitted.length() and
    started.indices().forall(i => started[i] == submitted[i])
  val invLaneSurvives = alive
  val invExitNeverWaits = (stopping and not(exited)) implies mayExit
  // Every submitted job is queued, running or answered, and in only one of them.
  val invNoJobLost = {
    val waiting = queue.indices().map(i => queue[i])
    seen == waiting.union(running).union(done).union(failed) and
    waiting.size() + running.size() + done.size() + failed.size() == seen.size()
  }
  val invAll = invSingleLane and invFifo and invLaneSurvives and invExitNeverWaits and invNoJobLost

  val obsQueuedBehindRunning = running.size() == 1 and queue.length() == 2
  val obsRunsAfterPanic = failed != Set() and done != Set() and
    submitted.length() > 1 and failed.contains(submitted[0])
  val obsExitWithWorkLeft = exited and running != Set() and queue != []
}

module heavy_lane_real {
  import heavy_lane_core(BUG_CONCURRENT = false, BUG_NEWEST_FIRST = false, BUG_PANIC_KILLS_LANE = false, BUG_SHUTDOWN_JOINS = false).*
}
module heavy_lane_bug_concurrent {
  import heavy_lane_core(BUG_CONCURRENT = true, BUG_NEWEST_FIRST = false, BUG_PANIC_KILLS_LANE = false, BUG_SHUTDOWN_JOINS = false).*
}
module heavy_lane_bug_newest_first {
  import heavy_lane_core(BUG_CONCURRENT = false, BUG_NEWEST_FIRST = true, BUG_PANIC_KILLS_LANE = false, BUG_SHUTDOWN_JOINS = false).*
}
module heavy_lane_bug_panic_kills_lane {
  import heavy_lane_core(BUG_CONCURRENT = false, BUG_NEWEST_FIRST = false, BUG_PANIC_KILLS_LANE = true, BUG_SHUTDOWN_JOINS = false).*
}
module heavy_lane_bug_shutdown_joins {
  import heavy_lane_core(BUG_CONCURRENT = false, BUG_NEWEST_FIRST = false, BUG_PANIC_KILLS_LANE = false, BUG_SHUTDOWN_JOINS = true).*
}
