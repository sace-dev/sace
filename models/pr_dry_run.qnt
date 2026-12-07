// -*- mode: Bluespec; -*-
// SACE — PR export dry runs and the trusted-base combination check
//
// A stacked PR export imports upstream onto the tracking ref, combines it with the exported
// ref and validates the result:
//   * a DRY RUN changes nothing persistent while agents keep committing (`invDryRunPure`);
//   * the combination is checked against the upstream base alone (changed symbols and their
//     dependents), excusing only the base's own diagnostics (`invNothingIntroduced`).
// Symbols: `f` has a signature; `g` calls it with the one it was written against (`mismatch`).
// Either may also have a body error.
//
// Planted bugs (each violates exactly its own invariant):
//   BUG_WRITE_THROUGH    : the dry run's cursor write persists      -> invDryRunPure
//   BUG_SKIP_DEPENDENTS  : dependents of a changed face unchecked   -> invNothingIntroduced
//   BUG_EXCUSE_BY_SYMBOL : any diagnostic on a failing symbol passes -> invNothingIntroduced

module pr_dry_run_core {
  const BUG_WRITE_THROUGH: bool
  const BUG_SKIP_DEPENDENTS: bool
  const BUG_EXCUSE_BY_SYMBOL: bool

  type Sym = { sig: int, uses: int, bad: bool }
  type Snap = str -> Sym
  type Diag = { sym: str, code: str }
  // Persistent state a PR export could touch.
  type Persist = { tracking: int, cursor: int, shas: Set[int], main: int }

  pure val SYMS = Set("f", "g")
  pure val ROOT: Snap = SYMS.mapBy(_ => { sig: 0, uses: 0, bad: false })
  pure val VARIANTS: Set[Sym] =
    tuples(Set(0, 1), Set(0, 1), Set(false, true))
      .map(t => { sig: t._1, uses: t._2, bad: t._3 })

  pure def diags(s: Snap, checked: Set[str]): Set[Diag] =
    checked.filter(x => s.get(x).bad).map(x => { sym: x, code: "body" })
      .union(
        if (checked.contains("g") and s.get("g").uses != s.get("f").sig)
          Set({ sym: "g", code: "mismatch" })
        else Set())

  // Three-way combination of the upstream base and the exported ref over ROOT.
  pure def conflicts(base: Snap, work: Snap): bool =
    SYMS.exists(x => base.get(x) != ROOT.get(x) and work.get(x) != ROOT.get(x)
      and base.get(x) != work.get(x))
  pure def combine(base: Snap, work: Snap): Snap =
    SYMS.mapBy(x => if (work.get(x) != ROOT.get(x)) work.get(x) else base.get(x))

  pure def checkSet(base: Snap, merged: Snap): Set[str] = {
    val changed = SYMS.filter(x => merged.get(x) != base.get(x))
    val dependents =
      if (not(BUG_SKIP_DEPENDENTS) and merged.get("f").sig != base.get("f").sig) Set("g")
      else Set()
    changed.union(dependents)
  }

  pure def introduced(base: Snap, merged: Snap): Set[Diag] = {
    val checked = checkSet(base, merged)
    val found = diags(merged, checked)
    val had = diags(base, checked)
    if (BUG_EXCUSE_BY_SYMBOL) found.filter(d => not(had.exists(h => h.sym == d.sym)))
    else found.exclude(had)
  }

  var upstream: Snap
  var work: Snap
  var store: Persist
  var phase: str            // "idle" | "imported" | "accepted" | "refused"
  var dryRun: bool
  var atStart: Persist      // `store` when the export began, `main` kept current

  action init = all {
    nondet u = SYMS.setOfMaps(VARIANTS).oneOf()
    nondet h = SYMS.setOfMaps(VARIANTS).oneOf()
    all { upstream' = u, work' = h },
    store' = { tracking: 0, cursor: 0, shas: Set(0), main: 0 },
    atStart' = { tracking: 0, cursor: 0, shas: Set(0), main: 0 },
    phase' = "idle",
    dryRun' = true,
  }

  // Import the fetched upstream commit (id 1) onto the tracking ref.
  action importBase(dry: bool): bool = all {
    phase == "idle",
    dryRun' = dry,
    store' =
      if (not(dry)) { ...store, tracking: 1, cursor: 1, shas: store.shas.union(Set(1)) }
      else if (BUG_WRITE_THROUGH) { ...store, cursor: 1 }
      else store,
    phase' = "imported",
    atStart' = store,
    upstream' = upstream,
    work' = work,
  }

  // An agent commits to `main` while the export runs.
  action agentCommit = all {
    store.main < 2,
    store' = { ...store, main: store.main + 1 },
    atStart' = { ...atStart, main: store.main + 1 },
    upstream' = upstream, work' = work, phase' = phase, dryRun' = dryRun,
  }

  action validate = all {
    phase == "imported",
    phase' =
      if (not(conflicts(upstream, work)) and introduced(upstream, combine(upstream, work)) == Set())
        "accepted"
      else "refused",
    upstream' = upstream, work' = work, store' = store, dryRun' = dryRun, atStart' = atStart,
  }

  action done = all {
    phase == "accepted" or phase == "refused",
    upstream' = upstream, work' = work, store' = store, dryRun' = dryRun, atStart' = atStart,
    phase' = phase,
  }

  action step = any { importBase(true), importBase(false), agentCommit, validate, done }

  val invDryRunPure = dryRun implies store == atStart

  val invNothingIntroduced =
    phase == "accepted" implies
      diags(combine(upstream, work), SYMS).subseteq(diags(upstream, SYMS))

  val invAll = invDryRunPure and invNothingIntroduced

  val obsAcceptedWithInheritedError =
    phase == "accepted" and diags(combine(upstream, work), SYMS) != Set()
  val obsRefusedIntroduced =
    phase == "refused" and not(conflicts(upstream, work))
  val obsRealExportMovesTracking = not(dryRun) and store.tracking == 1
}

module pr_dry_run_real {
  import pr_dry_run_core(BUG_WRITE_THROUGH = false, BUG_SKIP_DEPENDENTS = false, BUG_EXCUSE_BY_SYMBOL = false).*
}
module pr_dry_run_bug_write_through {
  import pr_dry_run_core(BUG_WRITE_THROUGH = true, BUG_SKIP_DEPENDENTS = false, BUG_EXCUSE_BY_SYMBOL = false).*
}
module pr_dry_run_bug_skip_dependents {
  import pr_dry_run_core(BUG_WRITE_THROUGH = false, BUG_SKIP_DEPENDENTS = true, BUG_EXCUSE_BY_SYMBOL = false).*
}
module pr_dry_run_bug_excuse_by_symbol {
  import pr_dry_run_core(BUG_WRITE_THROUGH = false, BUG_SKIP_DEPENDENTS = false, BUG_EXCUSE_BY_SYMBOL = true).*
}
