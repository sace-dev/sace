// -*- mode: Bluespec; -*-
// SACE — the verdict of a stacked PR export's final check
//
// Companion of `pr_dry_run.qnt`. A merge leaves its check to the stack's final slice, which
// checks its own set and the merge's at once on the combination; either that check or the
// upstream base's (run to excuse inherited findings) may not run at all, because admission
// refused it or the tool crashed, or may stop early on an error about the environment
// (`tsc` TS2688, a broken config) that both sides share, having typed no code. A check that
// did not run or finish is never excused and never serves as the baseline.
//
// Planted bugs:
//   BUG_EXCUSE_UNRUN  : equal refusals on both sides cancel out -> invCheckRan
//   BUG_DROP_DEFERRED : the final slice checks only its own set -> invNothingIntroduced
//   BUG_ABORTED_AS_COMPLETE : a pass that stopped early reports only its error, as a finished
//                             check would -> invNothingIntroduced

module pr_dry_run_verdict_core {
  const BUG_EXCUSE_UNRUN: bool
  const BUG_DROP_DEFERRED: bool
  const BUG_ABORTED_AS_COMPLETE: bool

  pure val SYMS = Set("f", "g", "h")
  pure val NOT_RUN = "not-run"
  pure val GLOBAL = "options"        // the error that stops a pass early
  pure val PASSES = Set("complete", "aborted", "refused")

  var base: Set[str]        // symbols with a finding on the upstream base
  var merged: Set[str]      // symbols with a finding on the combination
  var mergeSet: Set[str]    // covers every symbol whose findings can differ
  var ownSet: Set[str]      // what the final slice checks for itself
  var targetPass: str       // how the combination's check ended
  var basePass: str         // how the base's check ended

  action init = {
    nondet b = SYMS.powerset().oneOf()
    nondet m = SYMS.powerset().oneOf()
    nondet c = SYMS.powerset().oneOf()
    nondet o = SYMS.powerset().oneOf()
    nondet t = PASSES.oneOf()
    nondet r = PASSES.oneOf()
    all {
      SYMS.exclude(c).forall(x => b.contains(x) == m.contains(x)),
      base' = b, merged' = m, mergeSet' = c, ownSet' = o, targetPass' = t, basePass' = r,
    }
  }

  action step = all {
    base' = base, merged' = merged, mergeSet' = mergeSet, ownSet' = ownSet,
    targetPass' = targetPass, basePass' = basePass,
  }

  pure def answer(findings: Set[str], checked: Set[str], pass: str): Set[str] =
    if (pass == "complete") findings.intersect(checked)
    else if (pass == "refused") Set(NOT_RUN)
    else if (BUG_ABORTED_AS_COMPLETE) Set(GLOBAL)
    else Set(GLOBAL, NOT_RUN)

  // What refuses the final slice; nothing means it is accepted.
  val refusing: Set[str] = {
    val checked = if (BUG_DROP_DEFERRED) ownSet else ownSet.union(mergeSet)
    val found = answer(merged, checked, targetPass)
    val had = answer(base, checked, basePass)
    if (found == Set()) Set()
    else if (BUG_EXCUSE_UNRUN) found.exclude(had)
    else if (found.contains(NOT_RUN)) found
    else if (had.contains(NOT_RUN)) found.union(Set(NOT_RUN))
    else found.exclude(had)
  }

  val accepted = refusing == Set()
  val invNothingIntroduced = accepted implies merged.subseteq(base)
  val invCheckRan = accepted implies targetPass == "complete"
  val invSoundWhenComplete = (accepted and targetPass == "complete" and basePass == "complete")
    implies merged.subseteq(base)
  val invAll = invNothingIntroduced and invCheckRan

  val obsAcceptedWithInheritedError = accepted and merged != Set()
  val obsRefusedOnlyUnrun = not(accepted) and merged.subseteq(base)
  val obsBothStoppedEarly = targetPass == "aborted" and basePass == "aborted" and
    not(merged.subseteq(base))
}

module pr_dry_run_verdict_real {
  import pr_dry_run_verdict_core(BUG_EXCUSE_UNRUN = false, BUG_DROP_DEFERRED = false, BUG_ABORTED_AS_COMPLETE = false).*
}
module pr_dry_run_verdict_bug_excuse_unrun {
  import pr_dry_run_verdict_core(BUG_EXCUSE_UNRUN = true, BUG_DROP_DEFERRED = false, BUG_ABORTED_AS_COMPLETE = false).*
}
module pr_dry_run_verdict_bug_drop_deferred {
  import pr_dry_run_verdict_core(BUG_EXCUSE_UNRUN = false, BUG_DROP_DEFERRED = true, BUG_ABORTED_AS_COMPLETE = false).*
}
module pr_dry_run_verdict_bug_aborted_as_complete {
  import pr_dry_run_verdict_core(BUG_EXCUSE_UNRUN = false, BUG_DROP_DEFERRED = false, BUG_ABORTED_AS_COMPLETE = true).*
}
