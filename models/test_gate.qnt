// -*- mode: Bluespec; -*-

/// SACE Model 36: fail-closed transactional test gate for queued `run_tests` (#241).
///
/// A staged SGP tx may queue its test (`run_tests { queue_on_busy: true }`). Before the job
/// is acknowledged the server writes a DURABLE gate row (`tx_test_gates`: tx -> the base
/// snapshot under test). The test result itself lives only in memory and is lost on a server
/// restart. A commit of a gated tx needs:
///   - an in-memory passing result for exactly the tx's current revision and base, and
///   - the gate to name that same base, and
///   - a linear intervening history containing only non-global commits disjoint from the
///     tested closure, checked under the commit lock.
/// Closing the tx (commit or abort) deletes the gate in the same SQLite transaction.
///
/// `committed` is a ghost log of every landed commit: the tx, its revision, the snapshot it
/// landed on, whether the tx ever queued a test, and whether a test of exactly that
/// (revision, snapshot) passed.
module test_gate {
  // Planted-bug switches. All false in `test_gate_real`.
  const COMMIT_IGNORES_HEAD: bool  // no CommitPreconditions: a gated commit auto-rebases onto a moved tip
  const ALLOW_OVERLAPPING_REBASE: bool
  const GATE_IN_MEMORY: bool       // the gate is a process-memory flag, lost on restart
  const ABORT_KEEPS_GATE: bool     // abort forgets the job but leaves the gate row behind

  pure val Txs = Set(1)
  pure val Scopes = Set(1, 2)
  pure val MaxHead = 2
  pure val MaxRev = 1
  pure val NONE = -1

  type Impact = { scope: Set[int], global: bool }
  type Job = { status: str, rev: int, base: int, scope: Set[int] }   // status: none | pending | passed | failed
  type Landed = { tx: int, rev: int, on: int, base: int, queued: bool, tested: bool }

  // ── State ────────────────────────────────────────────────────────────────

  var tip: int                    // snapshot at the branch tip
  var history: int -> Impact      // transition i -> i + 1
  var open: int -> bool
  var base: int -> int             // tx base snapshot
  var rev: int -> int              // staged revision (bumped by every edit)
  var gate: int -> int             // durable `tx_test_gates` row (NONE = no row)
  var job: int -> Job              // in-memory queued test job
  var passed: int -> Set[(int, int)]  // ghost: (rev, snapshot) pairs a test of the tx passed on
  var queued: int -> bool          // ghost: the tx queued a test since it was opened
  var committed: Set[Landed]       // ghost: every landed commit
  var last: str                    // ghost: last action

  pure val noJob: Job = { status: "none", rev: 0, base: 0, scope: Set() }

  // ── Actions ──────────────────────────────────────────────────────────────

  action init = all {
    tip' = 0,
    history' = Map(),
    open' = Txs.mapBy(_ => false),
    base' = Txs.mapBy(_ => 0),
    rev' = Txs.mapBy(_ => 0),
    gate' = Txs.mapBy(_ => NONE),
    job' = Txs.mapBy(_ => noJob),
    passed' = Txs.mapBy(_ => Set()),
    queued' = Txs.mapBy(_ => false),
    committed' = Set(),
    last' = "init",
  }

  action unchangedGhost = all { passed' = passed, queued' = queued, committed' = committed }

  action begin(t: int): bool = all {
    not(open.get(t)),
    committed.forall(c => c.tx != t),  // tx ids are never reused (Model 25)
    open' = open.set(t, true),
    base' = base.set(t, tip),
    rev' = rev.set(t, 0),
    gate' = gate, job' = job, tip' = tip, history' = history,
    passed' = passed.set(t, Set()), queued' = queued.set(t, false), committed' = committed,
    last' = "begin",
  }

  action edit(t: int): bool = all {
    open.get(t), rev.get(t) < MaxRev,
    rev' = rev.set(t, rev.get(t) + 1),
    open' = open, base' = base, gate' = gate, job' = job, tip' = tip, history' = history,
    unchangedGhost, last' = "edit",
  }

  action rebase(t: int): bool = all {
    open.get(t), base.get(t) != tip,
    base' = base.set(t, tip),
    open' = open, rev' = rev, gate' = gate, job' = job, tip' = tip, history' = history,
    unchangedGhost, last' = "rebase",
  }

  /// The gate row is written BEFORE the job is acknowledged (one step).
  action queueTest(t: int): bool = all {
    open.get(t),
    gate' = gate.set(t, base.get(t)),
    job' = job.set(t, { status: "pending", rev: rev.get(t), base: base.get(t), scope: Set(t) }),
    open' = open, base' = base, rev' = rev, tip' = tip, history' = history,
    passed' = passed, queued' = queued.set(t, true), committed' = committed,
    last' = "queueTest",
  }

  action finishTest(t: int, ok: bool): bool = {
    val j = job.get(t)
    all {
      j.status == "pending",
      job' = job.set(t, { ...j, status: if (ok) "passed" else "failed" }),
      passed' = if (ok) passed.set(t, passed.get(t).union(Set((j.rev, j.base)))) else passed,
      open' = open, base' = base, rev' = rev, gate' = gate, tip' = tip, history' = history,
      queued' = queued, committed' = committed, last' = "finishTest",
    }
  }

  /// Another writer lands on the branch.
  action otherCommit(scope: int, global: bool): bool = all {
    tip < MaxHead,
    tip' = tip + 1,
    open' = open, base' = base, rev' = rev, gate' = gate, job' = job,
    history' = history.put(tip, { scope: Set(scope), global: global }),
    unchangedGhost, last' = "otherCommit",
  }

  /// Process restart: in-memory jobs are lost; open txs are recovered (Model 25); the
  /// durable gate survives unless it was (buggily) kept in memory.
  action restart: bool = all {
    job' = Txs.mapBy(_ => noJob),
    gate' = if (GATE_IN_MEMORY) Txs.mapBy(_ => NONE) else gate,
    open' = open, base' = base, rev' = rev, tip' = tip, history' = history,
    unchangedGhost, last' = "restart",
  }

  def fresh(from: int, scope: Set[int]): bool =
    history.keys().forall(i => (i >= from and i < tip) implies {
      val change = history.get(i)
      not(change.global) and change.scope.intersect(scope) == Set()
    })

  /// The commit gate (`Queue::commit_gate`) plus `CommitPreconditions` under the commit lock.
  def mayCommit(t: int): bool = {
    val j = job.get(t)
    val g = gate.get(t)
    if (g == NONE and j.status == "none") true  // never queued a test (or the gate is gone)
    else and {
      j.status == "passed", j.rev == rev.get(t), j.base == base.get(t), g == base.get(t),
      COMMIT_IGNORES_HEAD or ALLOW_OVERLAPPING_REBASE or fresh(g, j.scope),
    }
  }

  /// Land `t` on the head and close it; the gate row goes in the same transaction.
  action commit(t: int): bool = all {
    open.get(t), tip < MaxHead, mayCommit(t),
    committed' = committed.union(Set({
      tx: t, rev: rev.get(t), on: tip, base: base.get(t), queued: queued.get(t),
      tested: passed.get(t).contains((rev.get(t), base.get(t))) and fresh(base.get(t), Set(t)),
    })),
    tip' = tip + 1,
    history' = history.put(tip, { scope: Set(t), global: false }),
    open' = open.set(t, false),
    gate' = gate.set(t, NONE),
    job' = job.set(t, noJob),
    base' = base, rev' = rev, passed' = passed, queued' = queued,
    last' = "commit",
  }

  action abort(t: int): bool = all {
    open.get(t),
    open' = open.set(t, false),
    gate' = if (ABORT_KEEPS_GATE) gate else gate.set(t, NONE),
    job' = job.set(t, noJob),
    base' = base, rev' = rev, tip' = tip, history' = history,
    unchangedGhost, last' = "abort",
  }

  action step = {
    nondet t = Txs.oneOf()
    nondet ok = Set(true, false).oneOf()
    nondet scope = Scopes.oneOf()
    any {
      begin(t), edit(t), rebase(t), queueTest(t), finishTest(t, ok), commit(t), abort(t),
      otherCommit(scope, ok),
      restart,
    }
  }

  // ── Invariants ───────────────────────────────────────────────────────────

  /// A tx that queued a test never lands a (revision, snapshot) no passing test covered.
  val invGatedCommitIsTested =
    committed.forall(c => c.queued implies c.tested)

  /// A closed tx holds no gate row (commit and abort clear it atomically).
  val invClosedTxHasNoGate =
    Txs.forall(t => not(open.get(t)) implies gate.get(t) == NONE)

  /// Fail closed: while a queued tx's gate row exists, it names the base the job was queued
  /// for, and an open tx that queued a test always still holds its gate.
  val invQueuedTxStaysGated =
    Txs.forall(t => (open.get(t) and queued.get(t)) implies gate.get(t) != NONE)

  val invAll = and { invGatedCommitIsTested, invClosedTxHasNoGate, invQueuedTxStaysGated }

  // ── Reachability witnesses (non-vacuity) ─────────────────────────────────

  /// A queued, passing test lets its tx commit.
  val obsGatedCommit = last == "commit" and committed.exists(c => c.queued)
  val obsDisjointRebase = committed.exists(c => c.queued and c.tested and c.on > c.base)
  /// After a restart a gated open tx exists whose result is gone (its commit is refused).
  val obsRestartKeepsGate =
    last == "restart" and Txs.exists(t => open.get(t) and gate.get(t) != NONE)
  /// A passing receipt can outlive its base at the branch tip.
  val obsPassThenHeadMoved =
    Txs.exists(t => open.get(t) and job.get(t).status == "passed" and gate.get(t) != NONE
      and tip != gate.get(t))
}

module test_gate_real {
  import test_gate(COMMIT_IGNORES_HEAD = false, ALLOW_OVERLAPPING_REBASE = false, GATE_IN_MEMORY = false, ABORT_KEEPS_GATE = false).*
}

/// Planted bug: the tested snapshot is not a commit precondition (auto-rebase past the test).
module test_gate_bug_ignores_head {
  import test_gate(COMMIT_IGNORES_HEAD = true, ALLOW_OVERLAPPING_REBASE = false, GATE_IN_MEMORY = false, ABORT_KEEPS_GATE = false).*
}

/// Planted bug: the gate is an in-memory flag (`.test-gates` lost / process global).
module test_gate_bug_memory_gate {
  import test_gate(COMMIT_IGNORES_HEAD = false, ALLOW_OVERLAPPING_REBASE = false, GATE_IN_MEMORY = true, ABORT_KEEPS_GATE = false).*
}

/// Planted bug: abort deletes the job but not the gate row.
module test_gate_bug_abort_keeps_gate {
  import test_gate(COMMIT_IGNORES_HEAD = false, ALLOW_OVERLAPPING_REBASE = false, GATE_IN_MEMORY = false, ABORT_KEEPS_GATE = true).*
}

/// Planted bug: accept an intervening overlapping or global change.
module test_gate_bug_overlapping_rebase {
  import test_gate(COMMIT_IGNORES_HEAD = false, ALLOW_OVERLAPPING_REBASE = true, GATE_IN_MEMORY = false, ABORT_KEEPS_GATE = false).*
}
