// -*- mode: Bluespec; -*-

/// SACE Model 28: Pre-commit bisecting group commit + O(1) culprit-first fast path (#98, #102).
///
/// Several ORTHOGONAL pending txs target `main`. When a batch fails merged validation:
///   - Real (`BUG = "none"`): `exclusiveCulprit` nominates a candidate `cul`; `process` splits
///     `[[cul], batch \ {cul}]` so `[cul]` is verified alone before rejection (O(1) 3 passes / 2 waves).
///   - Planted bug 4 (`culprit_ignore_cross_tx`): rejects `cul` without singleton verification -> violates `invValidNotDroppedByBadPeer`.
module group_commit_bisect {

  const TX_LIST: List[str]
  const WRITES: str -> Set[str]
  const BAD: Set[str]
  const INCOMPAT: Set[(str, str)]
  const COUPLED: Set[str]
  const K: int
  const BUG: str

  type Item = { txs: List[str], snap: int, spec: bool }

  var status: str -> str
  var baseSeq: str -> int
  var main: List[str]
  var queue: List[Item]
  var mainHighWater: List[str]
  var lastBatch: Set[str]
  var landedMulti: bool
  var usedCulpritFastPath: bool
  pure def elems(l: List[str]): Set[str] = l.indices().map(i => l[i])

  pure val TXS = elems(TX_LIST)

  pure def incompat(t: str, u: str): bool = INCOMPAT.contains((t, u)) or INCOMPAT.contains((u, t))

  pure def disjoint(t: str, u: str): bool = WRITES.get(t).intersect(WRITES.get(u)) == Set()

  /// A symbol `t` writes was committed on `m` after `t`'s base: committing `t` would silently
  /// overwrite a write it never saw.
  def isStale(t: str, m: List[str]): bool =
    m.indices().exists(i => i >= baseSeq.get(t) and not(disjoint(t, m[i])))

  /// `validate(base ++ batch)` on the ephemeral merged snapshot: every tx is individually valid,
  /// not stale against `base`, and compatible with every other tx of the merged snapshot.
  def mergedValid(base: List[str], batch: List[str]): bool = {
    val bs = elems(batch)
    val merged = elems(base).union(bs)
    bs.forall(t => all {
      not(BAD.contains(t)),
      not(isStale(t, base)),
      merged.forall(u => u == t or not(incompat(t, u))),
    })
  }

  /// Every write to `main` goes through here so the high-water ghost tracks the longest `main`.
  action setMain(m: List[str]): bool = all {
    main' = m,
    mainHighWater' = if (m.length() >= mainHighWater.length()) m else mainHighWater,
  }

  /// Candidate culprit heuristic (may even nominate a coupled peer; real `process` verifies `[cul]` alone).
  def exclusiveCulprit(base: List[str], batch: List[str]): str = {
    val bs = elems(batch)
    val merged = elems(base).union(bs)
    val staleOrIncompat = bs.exists(t => isStale(t, base) or merged.exists(u => u != t and incompat(t, u)))
    val coupled = bs.intersect(COUPLED).size() > 0
    if (coupled)
      TX_LIST.select(t => bs.contains(t) and COUPLED.contains(t)).head()
    else if (not(staleOrIncompat) and bs.intersect(BAD).size() == 1)
      TX_LIST.select(t => bs.contains(t) and BAD.contains(t)).head()
    else ""
  }

  action init = all {
    status' = TXS.mapBy(_ => "pending"), baseSeq' = TXS.mapBy(_ => 0),
    main' = [], queue' = [], mainHighWater' = [],
    lastBatch' = Set(), landedMulti' = false, usedCulpritFastPath' = false,
  }

  // ── Actions ──────────────────────────────────────────────────────────────

  /// Group-commit batching with the MVCC pre-filter: pairwise disjoint write-sets, no stale tx.
  action formBatch(s: Set[str]): bool = all {
    queue == [],
    s.size() >= 1,
    s.size() <= K,
    s.forall(t => status.get(t) == "pending" and not(isStale(t, main))),
    s.forall(t => s.forall(u => t == u or disjoint(t, u))),
    status' = TXS.mapBy(t => if (s.contains(t)) "batched" else status.get(t)),
    baseSeq' = baseSeq,
    main' = main, mainHighWater' = mainHighWater,
    queue' = [{ txs: TX_LIST.select(t => s.contains(t)), snap: main.length(), spec: false }],
    lastBatch' = s,
    landedMulti' = landedMulti,
    usedCulpritFastPath' = usedCulpritFastPath,
  }

  /// The agent of a stale pending tx rebases it onto the current `main`.
  action rebase(t: str): bool = all {
    status.get(t) == "pending",
    isStale(t, main),
    status' = status,
    baseSeq' = baseSeq.set(t, main.length()),
    main' = main, mainHighWater' = mainHighWater, queue' = queue,
    lastBatch' = lastBatch, landedMulti' = landedMulti, usedCulpritFastPath' = usedCulpritFastPath,
  }

  /// Validate the head item on an ephemeral merged snapshot, then land / reject / culprit / bisect.
  action process: bool = all {
    queue.length() > 0,
    val work = queue.head()
    val rest = queue.tail()
    val n = work.txs.length()
    val its = elems(work.txs)
    if (BUG == "commit_before_validate" and not(work.spec)) all {
      setMain(main.concat(work.txs)),
      queue' = [{ ...work, spec: true }].concat(rest),
      status' = status, baseSeq' = baseSeq,
      lastBatch' = lastBatch, landedMulti' = landedMulti, usedCulpritFastPath' = usedCulpritFastPath,
    } else {
      val pre = if (work.spec) main.slice(0, main.length() - n) else main
      val base = if (work.spec or BUG != "skip_recheck_after_left_commit") pre else pre.slice(0, work.snap)
      val cul = exclusiveCulprit(base, work.txs)
      if (mergedValid(base, work.txs)) all {
        setMain(pre.concat(work.txs)), queue' = rest,
        status' = TXS.mapBy(t => if (its.contains(t)) "committed" else status.get(t)),
        baseSeq' = baseSeq, lastBatch' = lastBatch,
        landedMulti' = (landedMulti or n >= 2), usedCulpritFastPath' = usedCulpritFastPath,
      } else if (n == 1 or BUG == "reject_whole_batch") all {
        setMain(pre), queue' = rest,
        status' = TXS.mapBy(t => if (its.contains(t)) "rejected" else status.get(t)),
        baseSeq' = baseSeq, lastBatch' = lastBatch, landedMulti' = landedMulti, usedCulpritFastPath' = usedCulpritFastPath,
      } else if (cul != "") all {
        setMain(pre),
        queue' = (if (BUG == "culprit_ignore_cross_tx") [] else [{ txs: [cul], snap: pre.length(), spec: false }])
          .concat([{ txs: work.txs.select(t => t != cul), snap: pre.length(), spec: false }]).concat(rest),
        status' = if (BUG == "culprit_ignore_cross_tx") status.set(cul, "rejected") else status,
        baseSeq' = baseSeq, lastBatch' = lastBatch, landedMulti' = landedMulti,
        usedCulpritFastPath' = (usedCulpritFastPath or n >= 2),
      } else all {
        setMain(pre),
        queue' = [
          { txs: work.txs.slice(0, n / 2), snap: pre.length(), spec: false },
          { txs: work.txs.slice(n / 2, n), snap: pre.length(), spec: false },
        ].concat(rest),
        status' = status, baseSeq' = baseSeq, lastBatch' = lastBatch, landedMulti' = landedMulti,
        usedCulpritFastPath' = usedCulpritFastPath,
      }
    },
  }

  /// Nothing to do (all txs decided, or only blocked ones left): the scheduler idles.
  action idle = all {
    status' = status, baseSeq' = baseSeq, main' = main, queue' = queue,
    mainHighWater' = mainHighWater, lastBatch' = lastBatch, landedMulti' = landedMulti,
    usedCulpritFastPath' = usedCulpritFastPath,
  }

  action step = {
    nondet s = TXS.powerset().oneOf()
    nondet t = TXS.oneOf()
    any {
      formBatch(s),
      rebase(t),
      process,
      idle,
    }
  }

  // ── Invariants ──────────────────────────────────────────────────────────

  val invNeverCommitsInvalid = {
    val m = elems(main)
    m.forall(t => not(BAD.contains(t)) and m.forall(u => not(incompat(t, u))))
  }

  val invNoReverts = all {
    mainHighWater.length() <= main.length(),
    mainHighWater.indices().forall(i => i < main.length() and mainHighWater[i] == main[i]),
    main.indices().forall(i => main.indices().forall(j => i == j or main[i] != main[j])),
  }

  val invNoLostUpdates = main.indices().forall(i => main.indices().forall(j =>
    (baseSeq.get(main[i]) <= j and j < i) implies disjoint(main[i], main[j])))

  val invValidNotDroppedByBadPeer = TXS.forall(t => status.get(t) == "rejected" implies
    (BAD.contains(t) or elems(main).exists(u => incompat(t, u))))

  val invAll = all {
    invNeverCommitsInvalid, invNoReverts, invNoLostUpdates, invValidNotDroppedByBadPeer,
  }

  // ── Reachability witnesses ──────────────────────────────────────────────

  /// A batch of >= 2 txs validated once and landed in one step.
  val obsBatchLandedMulti = landedMulti

  /// A batch holding an invalid tx was bisected: the bad tx was rejected and a good peer landed.
  val obsBisectIsolatedBadAndLandedGood = all {
    queue == [],
    lastBatch.size() >= 2,
    lastBatch.exists(t => BAD.contains(t) and status.get(t) == "rejected"),
    lastBatch.exists(u => not(BAD.contains(u)) and status.get(u) == "committed"),
  }

  /// A batch holding a hidden incompatible pair (both valid alone) was bisected: the left one
  /// landed, the right one re-validated against the new `main` and was rejected.
  val obsPairwiseConflictIsolated = all {
    queue == [],
    lastBatch.exists(t => lastBatch.exists(u => all {
      incompat(t, u), not(BAD.contains(t)), not(BAD.contains(u)),
      status.get(t) == "committed", status.get(u) == "rejected",
    })),
  }

  /// A tx that went stale (a write-overlapping tx landed first) was rebased and then landed.
  val obsStaleRebasedLanded = TXS.exists(t => status.get(t) == "committed" and baseSeq.get(t) > 0)

  val obsCulpritFastPath = usedCulpritFastPath
  val notObsBatchLandedMulti = not(obsBatchLandedMulti)
  val notObsBisectIsolatedBadAndLandedGood = not(obsBisectIsolatedBadAndLandedGood)
  val notObsPairwiseConflictIsolated = not(obsPairwiseConflictIsolated)
  val notObsStaleRebasedLanded = not(obsStaleRebasedLanded)
  val notObsCulpritFastPath = not(obsCulpritFastPath)
}

module gcb_real {
  import group_commit_bisect(TX_LIST = ["a", "b", "c", "d", "e"],
    WRITES = Map("a" -> Set("x"), "b" -> Set("y"), "c" -> Set("z"), "d" -> Set("x"), "e" -> Set("w")),
    BAD = Set("c"), INCOMPAT = Set(("a", "b")), COUPLED = Set("e"), K = 4, BUG = "none").*
}
module gcb_bug_commit_before_validate {
  import group_commit_bisect(TX_LIST = ["a", "b", "c", "d", "e"],
    WRITES = Map("a" -> Set("x"), "b" -> Set("y"), "c" -> Set("z"), "d" -> Set("x"), "e" -> Set("w")),
    BAD = Set("c"), INCOMPAT = Set(("a", "b")), COUPLED = Set("e"), K = 4, BUG = "commit_before_validate").*
}
module gcb_bug_reject_whole_batch {
  import group_commit_bisect(TX_LIST = ["a", "b", "c", "d", "e"],
    WRITES = Map("a" -> Set("x"), "b" -> Set("y"), "c" -> Set("z"), "d" -> Set("x"), "e" -> Set("w")),
    BAD = Set("c"), INCOMPAT = Set(("a", "b")), COUPLED = Set("e"), K = 4, BUG = "reject_whole_batch").*
}
module gcb_bug_skip_recheck_after_left_commit {
  import group_commit_bisect(TX_LIST = ["a", "b", "c", "d", "e"],
    WRITES = Map("a" -> Set("x"), "b" -> Set("y"), "c" -> Set("z"), "d" -> Set("x"), "e" -> Set("w")),
    BAD = Set("c"), INCOMPAT = Set(("a", "b")), COUPLED = Set("e"), K = 4, BUG = "skip_recheck_after_left_commit").*
}
module gcb_bug_culprit_ignore_cross_tx {
  import group_commit_bisect(TX_LIST = ["a", "b", "c", "d", "e"],
    WRITES = Map("a" -> Set("x"), "b" -> Set("y"), "c" -> Set("z"), "d" -> Set("x"), "e" -> Set("w")),
    BAD = Set("c"), INCOMPAT = Set(("a", "b")), COUPLED = Set("e"), K = 4, BUG = "culprit_ignore_cross_tx").*
}
