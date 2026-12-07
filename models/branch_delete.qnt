// -*- mode: Bluespec; -*-
// Companion of `branch_policy.qnt` (Model 41) and `proofs/SACE/BranchDelete.lean`.
//
// Deleting a ref: the Git bridge's tracking ref and default branch, every `origin-*` ref and
// every ref holding a Git sync cursor stay, and nothing is deleted while the bridge setting or
// the cursors cannot be read (`sace-sgp/src/branches.rs::git_anchor`).
//
// Planted bugs:
//   BUG_PREFIX_ONLY       : only `origin-*` names count as Git's -> invTrackingKept
//   BUG_IGNORE_CURSOR     : sync cursors are not consulted       -> invCursorKept
//   BUG_UNREADABLE_ALLOWS : an unreadable setting allows deletes -> invTrackingKept
module branch_delete_core {
  const BUG_PREFIX_ONLY: bool  const BUG_IGNORE_CURSOR: bool  const BUG_UNREADABLE_ALLOWS: bool

  pure val MAIN = "main"
  pure val NAMES = Set(MAIN, "origin-main", "upstream-main", "develop", "topic")
  pure val TRACKABLE = Set("origin-main", "upstream-main", "develop")
  pure val ORIGIN = Set("origin-main")

  var refs: Set[str]
  var tracking: str        // the ref the bridge names
  var cursors: Set[str]    // refs holding a Git sync cursor
  var readable: bool       // the setting and cursors can be read
  var lostTracking: bool   // ghost: the tracked ref was deleted
  var lostCursor: bool     // ghost: a ref with a cursor was deleted

  action init = all {
    refs' = Set(MAIN), tracking' = "origin-main", cursors' = Set(), readable' = true,
    lostTracking' = false, lostCursor' = false,
  }

  def mayDelete(n: str): bool =
    n != MAIN and not(ORIGIN.contains(n)) and (BUG_PREFIX_ONLY or
      if (readable) n != tracking and (BUG_IGNORE_CURSOR or not(cursors.contains(n)))
      else BUG_UNREADABLE_ALLOWS)

  action create(n: str): bool = all {
    not(refs.contains(n)), refs' = refs.union(Set(n)),
    tracking' = tracking, cursors' = cursors, readable' = readable,
    lostTracking' = lostTracking, lostCursor' = lostCursor,
  }

  action delete(n: str): bool = all {
    refs.contains(n), mayDelete(n),
    refs' = refs.exclude(Set(n)),
    lostTracking' = (lostTracking or n == tracking),
    lostCursor' = (lostCursor or cursors.contains(n)),
    tracking' = tracking, cursors' = cursors, readable' = readable,
  }

  action sync(n: str): bool = all {
    refs.contains(n), n != MAIN, cursors' = cursors.union(Set(n)),
    refs' = refs, tracking' = tracking, readable' = readable,
    lostTracking' = lostTracking, lostCursor' = lostCursor,
  }

  action configure(t: str, ok: bool): bool = all {
    tracking' = t, readable' = ok,
    refs' = refs, cursors' = cursors, lostTracking' = lostTracking, lostCursor' = lostCursor,
  }

  action step = {
    nondet n = NAMES.oneOf()
    nondet t = TRACKABLE.oneOf()
    nondet ok = Set(true, false).oneOf()
    any { create(n), delete(n), sync(n), configure(t, ok) }
  }

  val invMainKept = refs.contains(MAIN)
  val invTrackingKept = not(lostTracking)
  val invCursorKept = not(lostCursor)
  val invAnchorsKept = invMainKept and invTrackingKept and invCursorKept

  val obsOrdinaryDeleted = cursors == Set() and refs == Set(MAIN) and tracking == "develop"
  val obsCustomTrackingExists = tracking == "upstream-main" and refs.contains("upstream-main")
}

module branch_delete_real { import branch_delete_core(BUG_PREFIX_ONLY=false, BUG_IGNORE_CURSOR=false, BUG_UNREADABLE_ALLOWS=false).* }
module branch_delete_bug_prefix_only { import branch_delete_core(BUG_PREFIX_ONLY=true, BUG_IGNORE_CURSOR=false, BUG_UNREADABLE_ALLOWS=false).* }
module branch_delete_bug_ignore_cursor { import branch_delete_core(BUG_PREFIX_ONLY=false, BUG_IGNORE_CURSOR=true, BUG_UNREADABLE_ALLOWS=false).* }
module branch_delete_bug_unreadable_allows { import branch_delete_core(BUG_PREFIX_ONLY=false, BUG_IGNORE_CURSOR=false, BUG_UNREADABLE_ALLOWS=true).* }
