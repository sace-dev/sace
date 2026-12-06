// -*- mode: Bluespec; -*-
// Issue #29: architectural boundary rules (`allow_only` and `seal_inbound_to`)
// with `exclude` exemptions enforced at stage, commit, rebase, and merge.
module boundary_policy_gate {
  const SKIP_ALLOW_ONLY: bool
  const SKIP_SEAL_INBOUND: bool

  type AllowOnlyRule = { fromPaths: Set[str], excludePaths: Set[str], allowedTargets: Set[str] }
  type SealInboundRule = { sealedTargets: Set[str], allowedCallers: Set[str], excludePaths: Set[str] }
  type Entry = { path: str, exists: bool, target: str }
  type Request = { kind: str, targetPath: str, importTarget: str }
  type Tx = { base: int, request: Request, rebased: bool }
  type Landing = { kind: str, before: Entry, after: Entry, rebased: bool }

  pure val PATHS = Set("domain", "domain_test", "adapter", "outside")
  pure val TARGETS = Set("none", "std", "domain_pkg", "external", "storage_internal")
  pure val ALLOW_ONLY_RULE: AllowOnlyRule = {
    fromPaths: Set("domain", "domain_test"), excludePaths: Set("domain_test"),
    allowedTargets: Set("std", "domain_pkg"),
  }
  pure val SEAL_INBOUND_RULE: SealInboundRule = {
    sealedTargets: Set("storage_internal"), allowedCallers: Set("adapter"), excludePaths: Set(),
  }
  pure val EMPTY_REQ: Request = { kind: "", targetPath: "", importTarget: "none" }
  pure val IDLE_TX: Tx = { base: -1, request: EMPTY_REQ, rebased: false }
  pure val REQUESTS: Set[Request] =
    PATHS.map(p => { kind: "move", targetPath: p, importTarget: "none" })
      .union(TARGETS.map(t => { kind: "edit", targetPath: "", importTarget: t }))
      .union(Set({ kind: "delete", targetPath: "", importTarget: "none" }))

  pure def applyReq(before: Entry, req: Request): Entry =
    if (req.kind == "move") { ...before, path: req.targetPath }
    else if (req.kind == "delete") { ...before, exists: false, target: "none" }
    else { path: before.path, exists: true, target: req.importTarget }

  pure def allowOnlySatisfied(entry: Entry): bool =
    if (not(entry.exists) or entry.target == "none") true
    else if (ALLOW_ONLY_RULE.fromPaths.contains(entry.path) and
             not(ALLOW_ONLY_RULE.excludePaths.contains(entry.path)))
      ALLOW_ONLY_RULE.allowedTargets.contains(entry.target)
    else true

  pure def sealInboundSatisfied(entry: Entry): bool =
    if (not(entry.exists) or entry.target == "none") true
    else if (SEAL_INBOUND_RULE.sealedTargets.contains(entry.target))
      SEAL_INBOUND_RULE.allowedCallers.contains(entry.path) or
      SEAL_INBOUND_RULE.excludePaths.contains(entry.path)
    else true

  pure def boundaryAllowedSpec(entry: Entry): bool =
    allowOnlySatisfied(entry) and sealInboundSatisfied(entry)

  pure def boundaryGateAllows(entry: Entry): bool =
    (SKIP_ALLOW_ONLY or allowOnlySatisfied(entry)) and
    (SKIP_SEAL_INBOUND or sealInboundSatisfied(entry))

  var current: Entry
  var revision: int
  var staged: Tx
  var landed: Set[Landing]

  action init = all {
    current' = { path: "domain_test", exists: true, target: "none" },
    revision' = 0, staged' = IDLE_TX, landed' = Set(),
  }

  action stage(req: Request): bool = all {
    staged == IDLE_TX, current.exists,
    boundaryGateAllows(applyReq(current, req)),
    staged' = { base: revision, request: req, rebased: false },
    current' = current, revision' = revision, landed' = landed,
  }

  action rebase: bool = all {
    staged.base >= 0, staged.base < revision,
    staged' = { ...staged, base: revision, rebased: true },
    current' = current, revision' = revision, landed' = landed,
  }

  action commit: bool = {
    val after = applyReq(current, staged.request)
    all {
      revision < 2, staged.base == revision, current.exists, after != current,
      boundaryGateAllows(after),
      current' = after, revision' = revision + 1, staged' = IDLE_TX,
      landed' = landed.union(Set({ kind: "commit", before: current, after: after, rebased: staged.rebased })),
    }
  }

  action merge(req: Request): bool = {
    val after = applyReq(current, req)
    all {
      revision < 2, current.exists, after != current,
      boundaryGateAllows(after),
      current' = after, revision' = revision + 1, staged' = staged,
      landed' = landed.union(Set({ kind: "merge", before: current, after: after, rebased: false })),
    }
  }

  action step = {
    nondet req = REQUESTS.oneOf()
    any {
      stage(req), rebase, commit, merge(req),
      all { current' = current, revision' = revision, staged' = staged, landed' = landed },
    }
  }

  val BoundaryPolicyInvariant =
    landed.forall(change => boundaryAllowedSpec(change.after))

  val obsAllowOnlyExcludePermitted = landed.exists(change =>
    change.after.exists and change.after.path == "domain_test" and change.after.target == "external")
  val obsSealInboundCallerPermitted = landed.exists(change =>
    change.after.exists and change.after.path == "adapter" and change.after.target == "storage_internal")
  val obsRebasedBoundaryLanded = landed.exists(change => change.rebased)
  val obsMergedBoundaryLanded = landed.exists(change => change.kind == "merge")
}

module boundary_policy_real {
  import boundary_policy_gate(SKIP_ALLOW_ONLY = false, SKIP_SEAL_INBOUND = false).*
}

module boundary_policy_bug_skip_allow_only {
  import boundary_policy_gate(SKIP_ALLOW_ONLY = true, SKIP_SEAL_INBOUND = false).*
}

module boundary_policy_bug_skip_seal_inbound {
  import boundary_policy_gate(SKIP_ALLOW_ONLY = false, SKIP_SEAL_INBOUND = true).*
}
