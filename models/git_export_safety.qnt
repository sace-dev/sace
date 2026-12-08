// -*- mode: Bluespec; -*-
// SACE — Model 33: Git bridge export safety — receipt ordering, owner-guarded branch
//                  isolation and off-lock network Git (issue #219)
//
// Scenario:
//   * Several exporters (agents running `export_git` / `export_pr`) share one SACE store and
//     one Git remote. Each export:
//       1. takes the repo writer lock, snapshots the store (commits + tracking cursor), and
//          reserves a unique export attempt id, then RELEASES the lock;
//       2. off-lock: `ls-remote` + `fetch` the PR branch and the target branch, and refuses
//          a PR branch whose remote tip does not carry its own owner marker (#1);
//       3. off-lock: `git push --force-with-lease=<branch>:<observed tip>` (or, for a local
//          export, a local `update-ref`), which may fail, be rejected, or time out AFTER the
//          remote already moved;
//       4. re-takes the writer lock only for a CAS-guarded store commit: the export receipt
//          (only for an attempt whose push / ref update was acknowledged, #2 #23) and the
//          effective tracking cursor (only ever advanced, never regressed, #3 #12).
//          The model treats an eligible prepared sync as published once its graph ref moves.
//          If the stored cursor still lags, SACE repairs it from that exact commit.
//   * Concurrently: agents commit to SACE `main`, `auto_sync` fetches and advances the
//     tracking cursor, humans push foreign commits onto PR branches and merge into the
//     remote target branch, and the user switches the local checkout between branches.
//   * `advance_worktree` fast-forwards the local checkout to the pulled commit, but ONLY when
//     the checked-out branch is the configured target branch (#19).
//
// Ghost truth the guards never read: the real author of every remote tip (the guard only
// sees the commit-message marker), which attempts really landed, which commits agents made.
//
// Planted bugs (each violates exactly its own invariant):
//   BUG_RECEIPT_BEFORE_PUSH     : receipt recorded with the snapshot, before the push
//                                 -> violates invReceiptRequiresLandedExport
//   BUG_SHARED_OWNER_MARKER     : every exporter stamps the same marker
//                                 -> violates invOwnerIsolatedForcePush (peer branch clobbered)
//   BUG_DROP_LEASE              : plain `--force` instead of `--force-with-lease`
//                                 -> violates invOwnerIsolatedForcePush (human commit clobbered)
//   BUG_STALE_SNAPSHOT_WRITEBACK: the post-network commit writes back the pre-network
//                                 snapshot instead of CAS-merging into the current store
//                                 -> violates invOffLockNoLostCommits
//   BUG_ADVANCE_ANY_CHECKOUT    : `advance_worktree` fast-forwards whatever branch is checked out
//                                 -> violates invWorktreeAdvanceScoped
//
// Designed for fast exhaustive TLC checking.

module git_export_safety_core {
  const EXPORTERS: Set[str]
  const BRANCHES: Set[str]
  const LOCAL_BRANCHES: Set[str]
  const TARGET: str
  const MAX_ATTEMPTS: int
  const MAX_COMMITS: int
  const MAX_SHA: int
  const BUG_RECEIPT_BEFORE_PUSH: bool
  const BUG_SHARED_OWNER_MARKER: bool
  const BUG_DROP_LEASE: bool
  const BUG_STALE_SNAPSHOT_WRITEBACK: bool
  const BUG_ADVANCE_ANY_CHECKOUT: bool
  const BUG_TORN_CURSOR: bool

  pure val NOBODY = ""
  pure val HUMAN = "human"
  pure val NO_MARKER = ""
  pure val SHARED_MARKER = "sace-export"
  pure val HUMAN_TIP_ID = -1

  // Owner marker an exporter writes into (and requires on) its PR branch tip commits.
  pure def markerOf(e: str): str = if (BUG_SHARED_OWNER_MARKER) SHARED_MARKER else e

  pure def maxInt(a: int, b: int): int = if (a >= b) a else b

  // A remote branch tip: `id == 0` means the branch does not exist. `author` is ghost truth.
  type Tip = { marker: str, author: str, id: int }
  pure val NO_TIP: Tip = { marker: NO_MARKER, author: NOBODY, id: 0 }

  // One exporter's in-flight export.
  //   phase: "idle" | "snapped" | "ready" | "landed" | "failed" | "commit_landed" | "commit_failed"
  //   mode:  "push" (network push of a PR branch) | "local" (local ref update)
  //   reason (why a "failed" export failed): "" | "marker" | "lease" | "network" | "timeout"
  type Exp = {
    phase: str,
    mode: str,
    branch: str,
    attempt: int,
    snapCommits: Set[int],
    observed: Tip,
    fetched: int,
    reason: str,
  }
  pure val IDLE: Exp = {
    phase: "idle", mode: "push", branch: "", attempt: 0,
    snapCommits: Set(), observed: NO_TIP, fetched: 0, reason: "",
  }

  type Store = { commits: Set[int], receipts: Set[int], cursor: int, trackingRef: int }
  type Remote = { tips: str -> Tip, localRefs: str -> int, sha: int }
  type Sync = { phase: str, fetched: int }
  type Worktree = { checkedOut: str, heads: str -> int }
  type Ghost = {
    landed: Set[int],
    clobbered: Set[(str, str)],
    agentCommits: Set[int],
    cursorPeak: int,
    advanced: Set[str],
  }

  // ── State ───────────────────────────────────────────────────────────────
  var store: Store          // SACE store: commits on `main`, export receipts, tracking cursor
  var exps: str -> Exp      // per-exporter export state machine
  var remote: Remote        // Git: remote PR branch tips, local export refs, remote target sha
  var lock: str             // repo writer lock holder (NOBODY when free)
  var sync: Sync            // `auto_sync` fetch-then-commit state
  var wt: Worktree          // local Git checkout
  var nextAttempt: int
  var nextCommit: int
  var ghost: Ghost

  action init = all {
    store' = { commits: Set(), receipts: Set(), cursor: 0, trackingRef: 0 },
    exps' = EXPORTERS.mapBy(_ => IDLE),
    remote' = { tips: BRANCHES.mapBy(_ => NO_TIP), localRefs: BRANCHES.mapBy(_ => 0), sha: 0 },
    lock' = NOBODY,
    sync' = { phase: "idle", fetched: 0 },
    wt' = { checkedOut: TARGET, heads: LOCAL_BRANCHES.mapBy(_ => 0) },
    nextAttempt' = 1,
    nextCommit' = 1,
    ghost' = { landed: Set(), clobbered: Set(), agentCommits: Set(), cursorPeak: 0, advanced: Set() },
  }

  // ── Exporter (export_git / export_pr) ─────────────────────────────────────

  // Under the writer lock: snapshot the store and reserve a unique attempt id; release.
  action beginExport(e: str, b: str, mode: str): bool = all {
    lock == NOBODY,
    exps.get(e).phase == "idle",
    nextAttempt <= MAX_ATTEMPTS,
    val a = nextAttempt
    all {
      exps' = exps.set(e, {
        phase: "snapped", mode: mode, branch: b, attempt: a,
        snapCommits: store.commits, observed: NO_TIP, fetched: store.cursor, reason: "",
      }),
      // BUG: the receipt is written together with the snapshot, before any Git I/O.
      store' = if (BUG_RECEIPT_BEFORE_PUSH) store.with("receipts", store.receipts.union(Set(a)))
               else store,
    },
    nextAttempt' = nextAttempt + 1,
    remote' = remote, lock' = lock, sync' = sync, wt' = wt, nextCommit' = nextCommit, ghost' = ghost,
  }

  // Off-lock: ls-remote + fetch. Refuse a branch whose tip lacks this exporter's marker.
  action observeRemote(e: str): bool = all {
    lock != e,
    val x = exps.get(e)
    val tip = remote.tips.get(x.branch)
    all {
      x.phase == "snapped",
      x.mode == "push",
      exps' = exps.set(e,
        if (tip.id == 0 or tip.marker == markerOf(e))
          x.with("phase", "ready").with("observed", tip).with("fetched", remote.sha)
        else
          x.with("phase", "failed").with("reason", "marker")),
    },
    store' = store, remote' = remote, lock' = lock, sync' = sync, wt' = wt,
    nextAttempt' = nextAttempt, nextCommit' = nextCommit, ghost' = ghost,
  }

  // Off-lock: `git push --force-with-lease=<b>:<observed>`. The network may reject, fail, or
  // time out after the remote already accepted the push (client sees an error).
  action pushBranch(e: str, outcome: str): bool = all {
    lock != e,
    val x = exps.get(e)
    val cur = remote.tips.get(x.branch)
    val leaseOk = BUG_DROP_LEASE or cur == x.observed
    val lands = leaseOk and outcome != "error"
    all {
      x.phase == "ready",
      x.mode == "push",
      remote' = if (lands)
                  remote.with("tips", remote.tips.set(x.branch,
                    { marker: markerOf(e), author: e, id: x.attempt }))
                else remote,
      ghost' = if (lands) ghost
                 .with("landed", ghost.landed.union(Set(x.attempt)))
                 .with("clobbered",
                   if (cur.id != 0 and cur.author != e)
                     ghost.clobbered.union(Set((e, cur.author)))
                   else ghost.clobbered)
               else ghost,
      exps' = exps.set(e,
        if (lands and outcome == "ok") x.with("phase", "landed")
        else x.with("phase", "failed").with("reason",
          if (not(leaseOk)) "lease" else if (lands) "timeout" else "network")),
    },
    store' = store, lock' = lock, sync' = sync, wt' = wt,
    nextAttempt' = nextAttempt, nextCommit' = nextCommit,
  }

  // Off-lock: local export branch `update-ref` (may fail).
  action updateLocalRef(e: str, outcome: str): bool = all {
    lock != e,
    val x = exps.get(e)
    val lands = outcome == "ok"
    all {
      x.phase == "snapped",
      x.mode == "local",
      remote' = if (lands) remote.with("localRefs", remote.localRefs.set(x.branch, x.attempt))
                else remote,
      ghost' = if (lands) ghost.with("landed", ghost.landed.union(Set(x.attempt))) else ghost,
      exps' = exps.set(e,
        if (lands) x.with("phase", "landed") else x.with("phase", "failed").with("reason", "network")),
    },
    store' = store, lock' = lock, sync' = sync, wt' = wt,
    nextAttempt' = nextAttempt, nextCommit' = nextCommit,
  }

  // Re-take the writer lock for the post-network store commit.
  action acquireForCommit(e: str): bool = all {
    lock == NOBODY,
    val x = exps.get(e)
    all {
      x.phase == "landed" or x.phase == "failed",
      exps' = exps.set(e, x.with("phase", if (x.phase == "landed") "commit_landed" else "commit_failed")),
    },
    lock' = e,
    store' = store, remote' = remote, sync' = sync, wt' = wt,
    nextAttempt' = nextAttempt, nextCommit' = nextCommit, ghost' = ghost,
  }

  // Under the lock: CAS-guarded receipt + cursor commit, then release.
  action commitExport(e: str): bool = all {
    lock == e,
    val x = exps.get(e)
    val ok = x.phase == "commit_landed"
    val newCursor =
      if (not(ok)) store.cursor
      else if (BUG_STALE_SNAPSHOT_WRITEBACK) x.fetched   // BUG: blind write of the stale value
      else maxInt(store.cursor, x.fetched)                // CAS: advance only, never regress
    all {
      x.phase == "commit_landed" or x.phase == "commit_failed",
      store' = {
        // BUG: write back the pre-network snapshot, dropping concurrent commits.
        commits: if (BUG_STALE_SNAPSHOT_WRITEBACK) x.snapCommits else store.commits,
        receipts: if (ok) store.receipts.union(Set(x.attempt)) else store.receipts,
        cursor: newCursor,
        trackingRef: newCursor,
      },
      ghost' = ghost.with("cursorPeak", maxInt(ghost.cursorPeak, newCursor)),
      exps' = exps.set(e, IDLE),
    },
    lock' = NOBODY,
    remote' = remote, sync' = sync, wt' = wt,
    nextAttempt' = nextAttempt, nextCommit' = nextCommit,
  }

  // ── Concurrent SACE agents ────────────────────────────────────────────────

  action agentCommit: bool = all {
    lock == NOBODY,
    nextCommit <= MAX_COMMITS,
    store' = store.with("commits", store.commits.union(Set(nextCommit))),
    ghost' = ghost.with("agentCommits", ghost.agentCommits.union(Set(nextCommit))),
    nextCommit' = nextCommit + 1,
    exps' = exps, remote' = remote, lock' = lock, sync' = sync, wt' = wt,
    nextAttempt' = nextAttempt,
  }

  // ── auto_sync: off-lock fetch, then a locked CAS cursor advance ────────────

  action syncFetch: bool = all {
    sync.phase == "idle",
    sync' = { phase: "fetched", fetched: remote.sha },
    store' = store, exps' = exps, remote' = remote, lock' = lock, wt' = wt,
    nextAttempt' = nextAttempt, nextCommit' = nextCommit, ghost' = ghost,
  }

  action syncCommit: bool = all {
    lock == NOBODY,
    sync.phase == "fetched",
    val c = maxInt(store.cursor, sync.fetched)
    all {
      store' = store.with("cursor", c)
        .with("trackingRef", if (BUG_TORN_CURSOR) store.trackingRef else c),
      ghost' = ghost.with("cursorPeak", maxInt(ghost.cursorPeak, c)),
    },
    sync' = { phase: "idle", fetched: 0 },
    exps' = exps, remote' = remote, lock' = lock, wt' = wt,
    nextAttempt' = nextAttempt, nextCommit' = nextCommit,
  }

  // ── advance_worktree after a pull ──────────────────────────────────────────

  // Fast-forward the checkout to the pulled commit (the tracking cursor), only when the
  // checked-out branch IS the configured target branch.
  action advanceWorktree: bool = all {
    val b = wt.checkedOut
    val pulled = store.cursor
    all {
      BUG_ADVANCE_ANY_CHECKOUT or b == TARGET,
      wt.heads.get(b) < pulled,
      wt' = wt.with("heads", wt.heads.set(b, pulled)),
      ghost' = ghost.with("advanced", ghost.advanced.union(Set(b))),
    },
    store' = store, exps' = exps, remote' = remote, lock' = lock, sync' = sync,
    nextAttempt' = nextAttempt, nextCommit' = nextCommit,
  }

  action checkout(b: str): bool = all {
    wt.checkedOut != b,
    wt' = wt.with("checkedOut", b),
    store' = store, exps' = exps, remote' = remote, lock' = lock, sync' = sync,
    nextAttempt' = nextAttempt, nextCommit' = nextCommit, ghost' = ghost,
  }

  // ── Humans on the remote ──────────────────────────────────────────────────

  // A human pushes a foreign commit (no SACE marker) onto a PR branch.
  action humanPush(b: str): bool = all {
    remote.tips.get(b).author != HUMAN,
    remote' = remote.with("tips", remote.tips.set(b,
      { marker: NO_MARKER, author: HUMAN, id: HUMAN_TIP_ID })),
    store' = store, exps' = exps, lock' = lock, sync' = sync, wt' = wt,
    nextAttempt' = nextAttempt, nextCommit' = nextCommit, ghost' = ghost,
  }

  // A PR merges into the remote target branch.
  action humanMerge: bool = all {
    remote.sha < MAX_SHA,
    remote' = remote.with("sha", remote.sha + 1),
    store' = store, exps' = exps, lock' = lock, sync' = sync, wt' = wt,
    nextAttempt' = nextAttempt, nextCommit' = nextCommit, ghost' = ghost,
  }

  action step = any {
    nondet e = EXPORTERS.oneOf()
    nondet b = BRANCHES.oneOf()
    nondet mode = Set("push", "local").oneOf()
    nondet pushOutcome = Set("ok", "error", "timeout_landed").oneOf()
    nondet refOutcome = Set("ok", "error").oneOf()
    any {
      beginExport(e, b, mode),
      observeRemote(e),
      pushBranch(e, pushOutcome),
      updateLocalRef(e, refOutcome),
      acquireForCommit(e),
      commitExport(e),
      humanPush(b),
    },
    agentCommit,
    syncFetch,
    syncCommit,
    advanceWorktree,
    nondet lb = LOCAL_BRANCHES.oneOf()
    checkout(lb),
    humanMerge,
  }

  // ── Invariants ──────────────────────────────────────────────────────────

  // #2 #23: a receipt exists only for an attempt whose push / local ref update really landed.
  val invReceiptRequiresLandedExport: bool =
    store.receipts.subseteq(ghost.landed)

  // #1: no exporter ever overwrites a remote tip authored by anyone else (peer or human).
  val invOwnerIsolatedForcePush: bool =
    ghost.clobbered == Set()

  // #3 #12: the off-lock window never loses a concurrent SACE commit, and the tracking cursor
  // never regresses (it always equals the highest value ever recorded) nor runs ahead of Git.
  val invOffLockNoLostCommits: bool = all {
    ghost.agentCommits.subseteq(store.commits),
    store.cursor == ghost.cursorPeak,
    store.cursor <= remote.sha,
  }

  // #19: `advance_worktree` only ever moves the configured target branch.
  val invWorktreeAdvanceScoped: bool = all {
    ghost.advanced.subseteq(Set(TARGET)),
    LOCAL_BRANCHES.forall(lb => lb != TARGET implies wt.heads.get(lb) == 0),
  }

  // Structural: no exporter holds the writer lock while doing network Git.
  val invNetworkOffLock: bool =
    EXPORTERS.forall(e =>
      Set("snapped", "ready", "landed", "failed").contains(exps.get(e).phase) implies lock != e)
  // #12: a crash must never expose only one half of a Git sync publication.
  val invTrackingCursorAtomic: bool = store.trackingRef == store.cursor

  val invAll: bool = all {
    invReceiptRequiresLandedExport,
    invOwnerIsolatedForcePush,
    invOffLockNoLostCommits,
    invTrackingCursorAtomic,
    invWorktreeAdvanceScoped,
    invNetworkOffLock,
  }

  // ── Reachability witnesses ──────────────────────────────────────────────

  // An agent commit landed while an export was in its off-lock network window, and the
  // export later committed its receipt without losing it.
  val obsCommitDuringExport: bool =
    EXPORTERS.exists(e => {
      val x = exps.get(e)
      x.phase == "commit_landed" and store.commits != x.snapCommits
    })

  // The push landed but the client saw a timeout: no receipt, the safe direction.
  val obsTimeoutLandedNoReceipt: bool =
    ghost.landed.exists(a => not(store.receipts.contains(a))) and
    EXPORTERS.forall(e => exps.get(e).phase == "idle")

  // A human pushed between observe and push; the lease rejected the exporter's push.
  val obsLeaseRejectedHuman: bool =
    EXPORTERS.exists(e => {
      val x = exps.get(e)
      x.phase == "failed" and x.reason == "lease" and x.observed.author != HUMAN and
        remote.tips.get(x.branch).author == HUMAN
    })

  // An exporter refused (by owner marker) a PR branch whose tip a peer exporter owns.
  val obsPeerBranchRefused: bool =
    EXPORTERS.exists(e => {
      val x = exps.get(e)
      x.phase == "failed" and x.reason == "marker" and
        EXPORTERS.exists(o => o != e and remote.tips.get(x.branch).author == o)
    })

  // An exporter refused (by owner marker) a PR branch carrying a foreign human commit.
  val obsHumanBranchRefused: bool =
    EXPORTERS.exists(e => {
      val x = exps.get(e)
      x.phase == "failed" and x.reason == "marker" and remote.tips.get(x.branch).author == HUMAN
    })

  // auto_sync advanced the cursor past an in-flight export's fetched sha; the export still
  // committed without regressing it.
  val obsSyncOvertookExport: bool =
    EXPORTERS.exists(e => {
      val x = exps.get(e)
      x.phase == "commit_landed" and store.cursor > x.fetched
    })

  val obsWorktreeAdvanced: bool =
    ghost.advanced.contains(TARGET)

  val obsReceiptRecorded: bool =
    store.receipts != Set()
}

module git_export_safety_real {
  import git_export_safety_core(
    EXPORTERS = Set("e1", "e2"),
    BRANCHES = Set("b1"),
    LOCAL_BRANCHES = Set("main", "feature"),
    TARGET = "main",
    MAX_ATTEMPTS = 2,
    MAX_COMMITS = 1,
    MAX_SHA = 1,
    BUG_RECEIPT_BEFORE_PUSH = false,
    BUG_SHARED_OWNER_MARKER = false,
    BUG_DROP_LEASE = false,
    BUG_STALE_SNAPSHOT_WRITEBACK = false,
    BUG_ADVANCE_ANY_CHECKOUT = false,
    BUG_TORN_CURSOR = false,
  ).*
}

module git_export_safety_bug_receipt_before_push {
  import git_export_safety_core(
    EXPORTERS = Set("e1", "e2"),
    BRANCHES = Set("b1"),
    LOCAL_BRANCHES = Set("main", "feature"),
    TARGET = "main",
    MAX_ATTEMPTS = 2,
    MAX_COMMITS = 1,
    MAX_SHA = 1,
    BUG_RECEIPT_BEFORE_PUSH = true,
    BUG_SHARED_OWNER_MARKER = false,
    BUG_DROP_LEASE = false,
    BUG_STALE_SNAPSHOT_WRITEBACK = false,
    BUG_ADVANCE_ANY_CHECKOUT = false,
    BUG_TORN_CURSOR = false,
  ).*
}

module git_export_safety_bug_shared_owner_marker {
  import git_export_safety_core(
    EXPORTERS = Set("e1", "e2"),
    BRANCHES = Set("b1"),
    LOCAL_BRANCHES = Set("main", "feature"),
    TARGET = "main",
    MAX_ATTEMPTS = 2,
    MAX_COMMITS = 1,
    MAX_SHA = 1,
    BUG_RECEIPT_BEFORE_PUSH = false,
    BUG_SHARED_OWNER_MARKER = true,
    BUG_DROP_LEASE = false,
    BUG_STALE_SNAPSHOT_WRITEBACK = false,
    BUG_ADVANCE_ANY_CHECKOUT = false,
    BUG_TORN_CURSOR = false,
  ).*
}

module git_export_safety_bug_drop_lease {
  import git_export_safety_core(
    EXPORTERS = Set("e1", "e2"),
    BRANCHES = Set("b1"),
    LOCAL_BRANCHES = Set("main", "feature"),
    TARGET = "main",
    MAX_ATTEMPTS = 2,
    MAX_COMMITS = 1,
    MAX_SHA = 1,
    BUG_RECEIPT_BEFORE_PUSH = false,
    BUG_SHARED_OWNER_MARKER = false,
    BUG_DROP_LEASE = true,
    BUG_STALE_SNAPSHOT_WRITEBACK = false,
    BUG_ADVANCE_ANY_CHECKOUT = false,
    BUG_TORN_CURSOR = false,
  ).*
}

module git_export_safety_bug_stale_snapshot_writeback {
  import git_export_safety_core(
    EXPORTERS = Set("e1", "e2"),
    BRANCHES = Set("b1"),
    LOCAL_BRANCHES = Set("main", "feature"),
    TARGET = "main",
    MAX_ATTEMPTS = 2,
    MAX_COMMITS = 1,
    MAX_SHA = 1,
    BUG_RECEIPT_BEFORE_PUSH = false,
    BUG_SHARED_OWNER_MARKER = false,
    BUG_DROP_LEASE = false,
    BUG_STALE_SNAPSHOT_WRITEBACK = true,
    BUG_ADVANCE_ANY_CHECKOUT = false,
    BUG_TORN_CURSOR = false,
  ).*
}

module git_export_safety_bug_advance_any_checkout {
  import git_export_safety_core(
    EXPORTERS = Set("e1", "e2"),
    BRANCHES = Set("b1"),
    LOCAL_BRANCHES = Set("main", "feature"),
    TARGET = "main",
    MAX_ATTEMPTS = 2,
    MAX_COMMITS = 1,
    MAX_SHA = 1,
    BUG_RECEIPT_BEFORE_PUSH = false,
    BUG_SHARED_OWNER_MARKER = false,
    BUG_DROP_LEASE = false,
    BUG_STALE_SNAPSHOT_WRITEBACK = false,
    BUG_ADVANCE_ANY_CHECKOUT = true,
    BUG_TORN_CURSOR = false,
  ).*
}

module git_export_safety_bug_torn_cursor {
  import git_export_safety_core(
    EXPORTERS = Set("e1", "e2"),
    BRANCHES = Set("b1"),
    LOCAL_BRANCHES = Set("main", "feature"),
    TARGET = "main",
    MAX_ATTEMPTS = 2,
    MAX_COMMITS = 1,
    MAX_SHA = 1,
    BUG_RECEIPT_BEFORE_PUSH = false,
    BUG_SHARED_OWNER_MARKER = false,
    BUG_DROP_LEASE = false,
    BUG_STALE_SNAPSHOT_WRITEBACK = false,
    BUG_ADVANCE_ANY_CHECKOUT = false,
    BUG_TORN_CURSOR = true,
  ).*
}

// ── Issue #307: Fail-closed surgical export safety ──────────────────────────
//
// Models `export_surgical_verified` + `export_branch_anchored`:
//   * Base-SHA check: refuse surgical export with ZERO files written if Git `HEAD != base_ref`.
//   * Fail-closed splice miss: if a base file exists on disk and drifted (newer Git commit or
//     conflicting human edit), refuse instead of falling back to full-file overwrite.
//   * Two-phase atomic planning: a splice miss on file 2 never leaves file 1 partially written.
//   * Full projection is only valid for brand-new files absent on disk (or verified zero-drift).
//   * Base-anchored branch export lands onto a temp worktree at `baseSha` without mutating disk.
module surgical_export_safety_core {
  const FILES: Set[str]
  const NEW_FILES: Set[str]
  const MAX_HEAD: int
  const BUG_SKIP_BASE_SHA_CHECK: bool
  const BUG_FALLBACK_FULL_ON_SPLICE_MISS: bool
  const BUG_NON_ATOMIC_MULTI_FILE: bool

  pure val ABSENT = 0
  pure val BASE_VER = 1
  pure val DRIFTED = 2
  pure val EXPORTED = 3

  var headSha: int
  var baseSha: int
  var diskVer: str -> int
  var diskOwnedByNewer: Set[str]
  var clobberedNewer: Set[str]
  var baseShaViolation: bool
  var partialWriteOnRefusal: bool
  var exportSucceeded: bool
  var exportedNewFile: bool
  var anchoredExported: bool
  var refusedCount: int

  pure def fileCanWrite(f: str, dv: str -> int): bool =
    if (NEW_FILES.contains(f))
      dv.get(f) == ABSENT or dv.get(f) == EXPORTED or BUG_FALLBACK_FULL_ON_SPLICE_MISS
    else
      dv.get(f) == BASE_VER or dv.get(f) == EXPORTED or BUG_FALLBACK_FULL_ON_SPLICE_MISS

  action init = all {
    headSha' = 0,
    baseSha' = 0,
    diskVer' = FILES.mapBy(f => if (NEW_FILES.contains(f)) ABSENT else BASE_VER),
    diskOwnedByNewer' = Set(),
    clobberedNewer' = Set(),
    baseShaViolation' = false,
    partialWriteOnRefusal' = false,
    exportSucceeded' = false,
    exportedNewFile' = false,
    anchoredExported' = false,
    refusedCount' = 0,
  }

  action gitCommitNewer(f: str): bool = all {
    headSha < MAX_HEAD,
    headSha' = headSha + 1,
    diskVer' = diskVer.set(f, DRIFTED),
    diskOwnedByNewer' = diskOwnedByNewer.union(Set(f)),
    baseSha' = baseSha,
    clobberedNewer' = clobberedNewer,
    baseShaViolation' = baseShaViolation,
    partialWriteOnRefusal' = partialWriteOnRefusal,
    exportSucceeded' = exportSucceeded,
    exportedNewFile' = exportedNewFile,
    anchoredExported' = anchoredExported,
    refusedCount' = refusedCount,
  }

  action humanEditDisk(f: str): bool = all {
    diskVer.get(f) != DRIFTED,
    diskVer' = diskVer.set(f, DRIFTED),
    diskOwnedByNewer' = diskOwnedByNewer.union(Set(f)),
    headSha' = headSha,
    baseSha' = baseSha,
    clobberedNewer' = clobberedNewer,
    baseShaViolation' = baseShaViolation,
    partialWriteOnRefusal' = partialWriteOnRefusal,
    exportSucceeded' = exportSucceeded,
    exportedNewFile' = exportedNewFile,
    anchoredExported' = anchoredExported,
    refusedCount' = refusedCount,
  }

  action surgicalExport(changed: Set[str]): bool = {
    val baseShaOk = BUG_SKIP_BASE_SHA_CHECK or headSha == baseSha
    val allOk = changed.forall(f => fileCanWrite(f, diskVer))
    val writableSubset = changed.filter(f => fileCanWrite(f, diskVer))
    all {
      changed != Set(),
      if (not(baseShaOk)) all {
        diskVer' = diskVer,
        clobberedNewer' = clobberedNewer,
        baseShaViolation' = baseShaViolation,
        partialWriteOnRefusal' = partialWriteOnRefusal,
        exportSucceeded' = exportSucceeded,
        exportedNewFile' = exportedNewFile,
        refusedCount' = if (refusedCount < 2) refusedCount + 1 else refusedCount,
      } else if (allOk) all {
        diskVer' = FILES.mapBy(f => if (changed.contains(f)) EXPORTED else diskVer.get(f)),
        clobberedNewer' = clobberedNewer.union(changed.intersect(diskOwnedByNewer)),
        baseShaViolation' = (baseShaViolation or (headSha != baseSha)),
        partialWriteOnRefusal' = partialWriteOnRefusal,
        exportSucceeded' = true,
        exportedNewFile' = (exportedNewFile or (changed.intersect(NEW_FILES) != Set())),
        refusedCount' = refusedCount,
      } else if (BUG_NON_ATOMIC_MULTI_FILE and writableSubset != Set()) all {
        diskVer' = FILES.mapBy(f => if (writableSubset.contains(f)) EXPORTED else diskVer.get(f)),
        clobberedNewer' = clobberedNewer.union(writableSubset.intersect(diskOwnedByNewer)),
        baseShaViolation' = (baseShaViolation or (headSha != baseSha)),
        partialWriteOnRefusal' = true,
        exportSucceeded' = exportSucceeded,
        exportedNewFile' = exportedNewFile,
        refusedCount' = if (refusedCount < 2) refusedCount + 1 else refusedCount,
      } else all {
        diskVer' = diskVer,
        clobberedNewer' = clobberedNewer,
        baseShaViolation' = baseShaViolation,
        partialWriteOnRefusal' = partialWriteOnRefusal,
        exportSucceeded' = exportSucceeded,
        exportedNewFile' = exportedNewFile,
        refusedCount' = if (refusedCount < 2) refusedCount + 1 else refusedCount,
      },
      headSha' = headSha,
      baseSha' = baseSha,
      diskOwnedByNewer' = diskOwnedByNewer,
      anchoredExported' = anchoredExported,
    }
  }

  action anchoredBranchExport(changed: Set[str]): bool = all {
    changed != Set(),
    anchoredExported' = true,
    headSha' = headSha,
    baseSha' = baseSha,
    diskVer' = diskVer,
    diskOwnedByNewer' = diskOwnedByNewer,
    clobberedNewer' = clobberedNewer,
    baseShaViolation' = baseShaViolation,
    partialWriteOnRefusal' = partialWriteOnRefusal,
    exportSucceeded' = exportSucceeded,
    exportedNewFile' = exportedNewFile,
    refusedCount' = refusedCount,
  }

  action step = any {
    nondet f = FILES.oneOf()
    any {
      gitCommitNewer(f),
      humanEditDisk(f),
    },
    nondet changed = FILES.powerset().oneOf()
    any {
      surgicalExport(changed),
      anchoredBranchExport(changed),
    },
  }

  val invNoClobberNewer: bool = clobberedNewer == Set()
  val invBaseShaSound: bool = not(baseShaViolation)
  val invAtomicZeroWriteOnRefusal: bool = not(partialWriteOnRefusal)
  val invSurgicalAll: bool = all {
    invNoClobberNewer,
    invBaseShaSound,
    invAtomicZeroWriteOnRefusal,
  }

  val obsCleanExport: bool = exportSucceeded
  val obsBrandNewFileExported: bool = exportedNewFile
  val obsAnchoredExportOnDrift: bool = anchoredExported and headSha > baseSha
  val obsRefusedOnDrift: bool = refusedCount > 0 and clobberedNewer == Set()
}

module surgical_export_safety_real {
  import surgical_export_safety_core(
    FILES = Set("f1", "f2", "fnew"),
    NEW_FILES = Set("fnew"),
    MAX_HEAD = 2,
    BUG_SKIP_BASE_SHA_CHECK = false,
    BUG_FALLBACK_FULL_ON_SPLICE_MISS = false,
    BUG_NON_ATOMIC_MULTI_FILE = false,
  ).*
}

module surgical_export_safety_bug_skip_base_sha {
  import surgical_export_safety_core(
    FILES = Set("f1", "f2", "fnew"),
    NEW_FILES = Set("fnew"),
    MAX_HEAD = 2,
    BUG_SKIP_BASE_SHA_CHECK = true,
    BUG_FALLBACK_FULL_ON_SPLICE_MISS = false,
    BUG_NON_ATOMIC_MULTI_FILE = false,
  ).*
}

module surgical_export_safety_bug_fallback_overwrite {
  import surgical_export_safety_core(
    FILES = Set("f1", "f2", "fnew"),
    NEW_FILES = Set("fnew"),
    MAX_HEAD = 2,
    BUG_SKIP_BASE_SHA_CHECK = false,
    BUG_FALLBACK_FULL_ON_SPLICE_MISS = true,
    BUG_NON_ATOMIC_MULTI_FILE = false,
  ).*
}

module surgical_export_safety_bug_non_atomic {
  import surgical_export_safety_core(
    FILES = Set("f1", "f2", "fnew"),
    NEW_FILES = Set("fnew"),
    MAX_HEAD = 2,
    BUG_SKIP_BASE_SHA_CHECK = false,
    BUG_FALLBACK_FULL_ON_SPLICE_MISS = false,
    BUG_NON_ATOMIC_MULTI_FILE = true,
  ).*
}

// #334: read-tree seeds a private index. Only guarded text changes reach
// update-index, and only a successfully prepared tree reaches update-ref.
module plumbing_export_core {
  const BUG_SKIP_PREFIX: bool

  pure val paths = Set("dir/file.ts", "other.ts", "untouched.ts")
  pure val touchedPaths = Set("dir/file.ts", "other.ts")
  pure val modePaths = paths.union(Set("dir"))
  pure val absent = -1
  type Entry = { mode: int, oid: int }
  pure val noEntry: Entry = { mode: 0, oid: absent }
  pure val initialWorktree = modePaths.mapBy(_ => { mode: 100644, oid: 2 })
  pure val initialRealIndex = modePaths.mapBy(_ => { mode: 100644, oid: 3 })

  var userWorktree: str -> Entry
  var realIndex: str -> Entry
  var baseModes: str -> int
  var changed: Set[str]
  var content: str -> int
  var privateIndex: str -> Entry
  var commitTree: str -> Entry
  var phase: str
  var refUpdated: bool

  pure def unsafeMode(mode: int): bool = mode == 120000 or mode == 160000

  def unsafeTarget = changed.exists(p => unsafeMode(baseModes.get(p)))
  def unsafePrefix = changed.contains("dir/file.ts") and unsafeMode(baseModes.get("dir"))

  // Flatten the tree to leaf entries. A directory is implicit in its children.
  def base = modePaths.mapBy(p =>
    if (baseModes.get(p) == 0 or baseModes.get(p) == 40000) noEntry
    else { mode: baseModes.get(p), oid: 1 })

  def hashedEntry(p: str): Entry =
    if (content.get(p) == absent) noEntry else {
      mode: if (baseModes.get(p) == 0) 100644 else baseModes.get(p),
      oid: content.get(p),
    }

  // Both exporters stage the same canonical blob and preserve the file mode.
  def surgicalTree = modePaths.mapBy(p =>
    if (changed.contains(p)) hashedEntry(p) else base.get(p))

  action init = {
    nondet dirMode = Set(40000, 120000, 160000).oneOf()
    nondet fileMode = Set(0, 100644, 100755, 120000, 160000).oneOf()
    nondet selected = touchedPaths.powerset().oneOf()
    nondet fileContent = Set(absent, 4).oneOf()
    all {
      userWorktree' = initialWorktree,
      realIndex' = initialRealIndex,
      baseModes' = modePaths.mapBy(p =>
        if (p == "dir") dirMode
        else if (p == "dir/file.ts") (if (dirMode == 40000) fileMode else 0)
        else 100644),
      changed' = selected,
      content' = paths.mapBy(p => if (p == "dir/file.ts") fileContent else 5),
      privateIndex' = Map(),
      commitTree' = Map(),
      phase' = "start",
      refUpdated' = false,
    }
  }

  action step = all {
    userWorktree' = userWorktree,
    realIndex' = realIndex,
    baseModes' = baseModes,
    changed' = changed,
    content' = content,
    any {
      all {
        phase == "start",
        privateIndex' = base,
        commitTree' = commitTree,
        phase' = "loaded",
        refUpdated' = false,
      },
      all {
        phase == "loaded",
        val rejected = unsafeTarget or (unsafePrefix and not(BUG_SKIP_PREFIX))
        all {
          privateIndex' = if (rejected) privateIndex else
            changed.fold(privateIndex, (index, p) => index.set(p, hashedEntry(p))),
          commitTree' = commitTree,
          phase' = if (rejected) "rejected" else "staged",
          refUpdated' = false,
        },
      },
      all {
        phase == "staged",
        privateIndex' = privateIndex,
        commitTree' = privateIndex,
        phase' = "committed",
        refUpdated' = false,
      },
      all {
        phase == "committed",
        privateIndex' = privateIndex,
        commitTree' = commitTree,
        phase' = "published",
        refUpdated' = true,
      },
    },
  }

  val invUserStatePreserved = userWorktree == initialWorktree and realIndex == initialRealIndex
  val invUnsafePathsRejected = not(refUpdated) or not(unsafeTarget or unsafePrefix)
  val invPublishedTreeExact = not(refUpdated) or commitTree == surgicalTree
}

module plumbing_export_real {
  import plumbing_export_core(BUG_SKIP_PREFIX = false).*
}

module plumbing_export_bug_skip_prefix {
  import plumbing_export_core(BUG_SKIP_PREFIX = true).*
}

// Two writers can derive the same legacy address from equal body and metadata roots even
// when their stored edges differ. Delta publication checks address vacancy under the same
// writer transaction as the ref CAS. Repointing to a known commit preserves its payload.
module git_snapshot_address_core {
  const BUG_OVERWRITE_ADDRESS: bool

  pure val Addrs = Set(0, 1, 2)
  pure val Writers = Set("left", "right")
  pure val Payloads = Set(1, 2)
  pure val NoPayload = -1

  var snapshots: int -> int
  var firstPayload: int -> int
  var refs: str -> int
  var cursors: str -> int

  action init = all {
    snapshots' = Addrs.mapBy(a => if (a == 0) 0 else NoPayload),
    firstPayload' = Addrs.mapBy(a => if (a == 0) 0 else NoPayload),
    refs' = Writers.mapBy(_ => 0),
    cursors' = Writers.mapBy(_ => 0),
  }

  action publish(writer, expected, addr, payload) = all {
    refs.get(writer) == expected,
    addr != 0,
    addr != expected,
    snapshots.get(addr) == NoPayload or BUG_OVERWRITE_ADDRESS,
    snapshots' = snapshots.set(addr, payload),
    firstPayload' = if (firstPayload.get(addr) == NoPayload)
      firstPayload.set(addr, payload)
    else firstPayload,
    refs' = refs.set(writer, addr),
    cursors' = cursors.set(writer, addr),
  }

  action repoint(writer, expected, addr) = all {
    refs.get(writer) == expected,
    snapshots.get(addr) != NoPayload,
    snapshots' = snapshots,
    firstPayload' = firstPayload,
    refs' = refs.set(writer, addr),
    cursors' = cursors.set(writer, addr),
  }

  action step = {
    nondet writer = Writers.oneOf()
    nondet expected = Addrs.oneOf()
    nondet addr = Addrs.oneOf()
    nondet payload = Payloads.oneOf()
    any {
      publish(writer, expected, addr, payload),
      repoint(writer, expected, addr),
    }
  }

  val invAddressImmutable = snapshots == firstPayload
  val invRefCursorAddress = Writers.forall(r =>
    refs.get(r) == cursors.get(r) and snapshots.get(refs.get(r)) != NoPayload)
}

module git_snapshot_address_real {
  import git_snapshot_address_core(BUG_OVERWRITE_ADDRESS = false).*
}

module git_snapshot_address_bug_overwrite {
  import git_snapshot_address_core(BUG_OVERWRITE_ADDRESS = true).*
}

// An optional exact checkout binding shares the ref CAS, SHA mapping, and cursor transaction.
// A different binding for the same SACE commit, or a stale expected ref, rejects the landing.
module git_checkout_landing_core {
  const BUG_TORN_CHECKOUT: bool

  type Binding = { sha: int, prefix: int }
  type Landing = { commit: int, sha: int, prefix: int }
  type Store = {
    ref: int,
    cursor: { sha: int, commit: int },
    gitCommits: int -> int,
    checkout: int -> Binding,
  }

  pure val Commits = Set(0, 1)
  pure val Shas = Set(0, 1)
  pure val Prefixes = Set(-1, 0, 1)
  pure val Unbound: Binding = { sha: -1, prefix: -1 }
  pure val Initial: Store = {
    ref: 0,
    cursor: { sha: 0, commit: 0 },
    gitCommits: Map(0 -> 0, 1 -> -1),
    checkout: Commits.mapBy(_ => Unbound),
  }

  var store: Store
  var before: Store
  var attempted: Landing
  var succeeded: bool

  action init = all {
    store' = Initial,
    before' = Initial,
    attempted' = { commit: 0, sha: 0, prefix: -1 },
    succeeded' = true,
  }

  action step = {
    nondet expected = Commits.oneOf()
    nondet commit = Commits.oneOf()
    nondet sha = Shas.oneOf()
    nondet prefix = Prefixes.oneOf()
    val old = store.checkout.get(commit)
    val binding = { sha: sha, prefix: prefix }
    val bindingValid = prefix == -1 or old == Unbound or old == binding
    val accepted = store.ref == expected and bindingValid
    all {
      before' = store,
      attempted' = { commit: commit, sha: sha, prefix: prefix },
      succeeded' = accepted,
      store' = if (accepted or (BUG_TORN_CHECKOUT and store.ref == expected)) {
        ref: commit,
        cursor: { sha: sha, commit: commit },
        gitCommits: store.gitCommits.set(sha, commit),
        checkout: if (prefix != -1 and bindingValid) store.checkout.set(commit, binding)
                  else store.checkout,
      } else store,
    }
  }

  val invCheckoutLandingAtomic = if (succeeded)
    store.ref == attempted.commit and
    store.cursor == { sha: attempted.sha, commit: attempted.commit } and
    store.gitCommits.get(attempted.sha) == attempted.commit and
    (attempted.prefix == -1 or
      store.checkout.get(attempted.commit) == { sha: attempted.sha, prefix: attempted.prefix })
  else store == before

  val invCheckoutBindingImmutable = Commits.forall(c =>
    before.checkout.get(c) == Unbound or
      store.checkout.get(c) == before.checkout.get(c))
}

module git_checkout_landing_real {
  import git_checkout_landing_core(BUG_TORN_CHECKOUT = false).*
}

module git_checkout_landing_bug_torn {
  import git_checkout_landing_core(BUG_TORN_CHECKOUT = true).*
}
