// -*- mode: Bluespec; -*-
// Issue #202: policy checks must use the effective change against current HEAD.
// Issue #212: a ref-advancing merge (`merge_branches`, clean or with caller-supplied
// resolutions) lands through the same gate as a commit.
// Paths are distinct glob-match classes. Content flags stand for facts extracted
// by adapters. One symbol and two landings suffice to exercise a stale approval.
// The content rules mirror `crates/sace-engine/src/policy.rs` exactly: forbidden imports and
// patterns are denied on every live result (no grandfathering of pre-existing matches), test
// weakening compares against an existing test, and only an admin WITH the protected grant may
// delete a restricted kind.
module policy_gate {
  const TRUST_STAGED_APPROVAL: bool
  const MERGE_SKIPS_POLICY: bool

  type CallerPolicyScope = {
    isAdmin: bool, allowProtected: bool, allowPaths: Set[str], denyPaths: Set[str]
  }

  type RepoPolicy = {
    protectedPaths: Set[str], denyDeleteTest: bool, denyTestWeakening: bool,
    forbidImport: Set[str], forbidPattern: Set[str]
  }

  type Entry = {
    path: str, exists: bool, isTest: bool, weakened: bool, badImport: bool, badPattern: bool
  }

  type Request = { kind: str, target: str, content: str }
  type Tx = { base: int, request: Request, rebased: bool }
  type Landing = { actor: str, before: Entry, after: Entry, rebased: bool, merged: bool }

  pure val PATHS = Set("public", "protected", "denied", "outside")
  pure val ACTORS = Set("scoped", "delegate", "admin")
  pure val POLICY: RepoPolicy = {
    protectedPaths: Set("protected"), denyDeleteTest: true, denyTestWeakening: true,
    forbidImport: Set("public", "protected"), forbidPattern: Set("public", "protected")
  }

  pure def scope(actor: str): CallerPolicyScope =
    if (actor == "scoped") {
      isAdmin: false, allowProtected: false,
      allowPaths: Set("public", "protected", "denied"), denyPaths: Set("denied")
    } else {
      // `admin` is `CallerPolicyScope::unrestricted_admin` (admins hold the protected grant).
      isAdmin: actor == "admin", allowProtected: actor == "delegate" or actor == "admin",
      allowPaths: Set(), denyPaths: Set()
    }

  pure val EMPTY_REQUEST: Request = { kind: "", target: "", content: "" }
  pure val IDLE: Tx = { base: -1, request: EMPTY_REQUEST, rebased: false }
  pure val REQUESTS: Set[Request] =
    PATHS.map(path => { kind: "move", target: path, content: "" })
      .union(Set("clean", "test", "weak", "import", "pattern").map(content =>
        { kind: "edit", target: "", content: content }))
      .union(Set({ kind: "delete", target: "", content: "" }))

  pure def applyRequest(before: Entry, request: Request): Entry =
    if (request.kind == "move") { ...before, path: request.target }
    else if (request.kind == "delete") { ...before, exists: false }
    else {
      path: before.path, exists: true,
      isTest: request.content == "test" or request.content == "weak",
      weakened: request.content == "weak",
      badImport: request.content == "import", badPattern: request.content == "pattern"
    }

  pure def touched(before: Entry, after: Entry): Set[str] =
    (if (before.exists) Set(before.path) else Set())
      .union(if (after.exists) Set(after.path) else Set())

  pure def permits(s: CallerPolicyScope, path: str): bool =
    not(s.denyPaths.contains(path)) and
    (s.allowPaths == Set() or s.allowPaths.contains(path)) and
    (not(POLICY.protectedPaths.contains(path)) or s.isAdmin or s.allowProtected)

  pure def contentAllowed(s: CallerPolicyScope, before: Entry, after: Entry): bool = and {
    // `deny_delete_symbol_kinds`: waived only for an admin with the protected grant.
    not(POLICY.denyDeleteTest and before.exists and before.isTest and not(after.exists) and
        not(s.isAdmin and s.allowProtected)),
    // `deny_test_weakening`: an existing test must not gain a disabling marker.
    not(POLICY.denyTestWeakening and before.exists and after.exists and after.weakened and
        not(before.weakened)),
    // `forbid_imports` / `forbid_patterns`: every live result is checked, for everyone.
    not(after.exists and after.badImport and POLICY.forbidImport.contains(after.path)),
    not(after.exists and after.badPattern and POLICY.forbidPattern.contains(after.path)),
  }

  pure def allowed(actor: str, before: Entry, after: Entry): bool =
    touched(before, after).forall(path => permits(scope(actor), path)) and
    contentAllowed(scope(actor), before, after)

  var current: Entry
  var revision: int
  var txs: str -> Tx
  var landed: Set[Landing]

  action init = all {
    current' = { path: "public", exists: true, isTest: true, weakened: false,
              badImport: false, badPattern: false },
    revision' = 0,
    txs' = ACTORS.mapBy(_ => IDLE),
    landed' = Set(),
  }

  // Opening and staging one operation are collapsed into one atomic step.
  action stage(actor: str, request: Request): bool = all {
    txs.get(actor) == IDLE,
    current.exists,
    allowed(actor, current, applyRequest(current, request)),
    txs' = txs.set(actor, { base: revision, request: request, rebased: false }),
    current' = current, revision' = revision, landed' = landed,
  }

  // Abstract a successful conflict resolution by keeping the staged request.
  // Its effective before/after entries will now be computed against new HEAD.
  action rebase(actor: str): bool = {
    val tx = txs.get(actor)
    all {
      tx.base >= 0,
      tx.base < revision,
      txs' = txs.set(actor, { ...tx, base: revision, rebased: true }),
      current' = current, revision' = revision, landed' = landed,
    }
  }

  action commit(actor: str): bool = {
    val tx = txs.get(actor)
    val after = applyRequest(current, tx.request)
    all {
      revision < 2,
      tx.base == revision,
      current.exists,
      after != current,
      (TRUST_STAGED_APPROVAL and tx.rebased) or allowed(actor, current, after),
      current' = after,
      revision' = revision + 1,
      txs' = txs.set(actor, IDLE),
      landed' = landed.union(Set({ actor: actor, before: current, after: after, rebased: tx.rebased, merged: false })),
    }
  }

  // `merge_branches` (issue #212): `actor` lands a branch whose net change (or the
  // conflict resolution it supplies) is `request`, possibly authored by someone else. The
  // engine checks the merged result against current HEAD under the merging caller's scope
  // (`PolicyContext::check_change`). Planted bug: the merge bypasses the gate.
  action merge(actor: str, request: Request): bool = {
    val after = applyRequest(current, request)
    all {
      revision < 2,
      current.exists,
      after != current,
      MERGE_SKIPS_POLICY or allowed(actor, current, after),
      current' = after,
      revision' = revision + 1,
      txs' = txs,
      landed' = landed.union(Set({ actor: actor, before: current, after: after, rebased: false, merged: true })),
    }
  }

  action step = {
    nondet actor = ACTORS.oneOf()
    nondet request = REQUESTS.oneOf()
    any {
      stage(actor, request),
      rebase(actor),
      commit(actor),
      merge(actor, request),
      all { current' = current, revision' = revision, txs' = txs, landed' = landed },
    }
  }

  val NoPolicyViolationCommitted =
    landed.forall(change => allowed(change.actor, change.before, change.after))

  val DenyPrecedence = landed.forall(change =>
    touched(change.before, change.after).intersect(scope(change.actor).denyPaths) == Set())

  val ProtectedRequiresPrivilege = landed.forall(change =>
    touched(change.before, change.after).intersect(POLICY.protectedPaths) == Set() or
    scope(change.actor).isAdmin or scope(change.actor).allowProtected)

  val obsRebasedCommit = landed.exists(change => change.rebased)
  val obsMergeLanded = landed.exists(change => change.merged)
  val obsAdminDeletedTest = landed.exists(change =>
    change.actor == "admin" and change.before.isTest and not(change.after.exists))
}

module policy_gate_real {
  import policy_gate(TRUST_STAGED_APPROVAL = false, MERGE_SKIPS_POLICY = false).*
}

// A peer moves a symbol into a restricted path while a scoped edit is open.
// Trusting stage-time authorization after rebase permits an unauthorized write.
module policy_gate_bug {
  import policy_gate(TRUST_STAGED_APPROVAL = true, MERGE_SKIPS_POLICY = false).*
}

// Issue #212: `merge_branches` without the mandatory policy context lets a scoped token land
// a protected / denied path or forbidden content through a merge or its resolutions.
module policy_gate_merge_bug {
  import policy_gate(TRUST_STAGED_APPROVAL = false, MERGE_SKIPS_POLICY = true).*
}

// Issue #337. Paths stand for normalized glob-match classes. One diagnostic
// suffices to exercise each disposition; Lean lifts the gate to arbitrary lists.
module adapter_policy_gate {
  const SILENCE_HARD_ERROR: bool
  const FIRST_MATCH_WINS: bool

  pure val OFF = 0
  pure val WARN = 1
  pure val ERROR = 2

  type AdapterRule = { paths: Set[str], exclude: Set[str], rules: Set[str], enforcement: int }
  type Diagnostic = { path: str, code: str, hardError: bool }
  type Assessment = { blocked: bool, emitted: bool }
  type Attempt = {
    kind: str, isAdmin: bool, active: List[AdapterRule], proposed: List[AdapterRule],
    diagnostic: Diagnostic, effective: int, assessment: Assessment, published: bool
  }

  pure val BROAD_OFF: AdapterRule = {
    paths: Set("public", "strict", "excluded"), exclude: Set(), rules: Set("check"), enforcement: OFF
  }
  pure val NARROW_WARN: AdapterRule = {
    ...BROAD_OFF, paths: Set("public", "strict", "excluded"), exclude: Set("excluded"),
    enforcement: WARN
  }
  pure val NARROW_ERROR: AdapterRule = {
    ...NARROW_WARN, paths: Set("strict", "excluded"), enforcement: ERROR
  }
  pure val CONFIGS = Set(
    List(), List(BROAD_OFF), List(NARROW_WARN),
    List(BROAD_OFF, NARROW_WARN, NARROW_ERROR), List(NARROW_ERROR, NARROW_WARN, BROAD_OFF)
  )
  pure def matches(rule: AdapterRule, d: Diagnostic): bool =
    rule.paths.contains(d.path) and not(rule.exclude.contains(d.path)) and
    rule.rules.contains(d.code)

  pure def effectiveEnforcement(config: List[AdapterRule], d: Diagnostic): int = {
    val rank = config.foldl(-1, (best, rule) =>
      if (not(matches(rule, d))) best
      else if (FIRST_MATCH_WINS and best >= OFF) best
      else if (rule.enforcement > best) rule.enforcement
      else best)
    if (rank < OFF) OFF else rank
  }

  pure def assess(config: List[AdapterRule], d: Diagnostic, effective: int): Assessment = {
    val explicitOff = config.foldl(false, (found, rule) =>
      found or (matches(rule, d) and rule.enforcement == OFF))
    val hardBlocks = d.hardError and not(SILENCE_HARD_ERROR and effective == OFF and explicitOff)
    {
      blocked: hardBlocks or effective == ERROR,
      emitted: hardBlocks or effective != OFF
    }
  }

  var active: List[AdapterRule]
  var revision: int
  var stagedAt: int
  var last: Attempt

  action init = all {
    active' = List(BROAD_OFF, NARROW_WARN, NARROW_ERROR),
    revision' = 0,
    stagedAt' = -1,
    last' = {
      kind: "idle", isAdmin: false, active: List(), proposed: List(),
      diagnostic: { path: "outside", code: "other", hardError: false },
      effective: OFF, assessment: { blocked: false, emitted: false }, published: false
    },
  }

  // Staging records a base revision. Publication always consumes the diagnostic
  // from the effective candidate, including conflict resolutions after a rebase.
  action stage(d: Diagnostic): bool = all {
    stagedAt == -1,
    not(assess(active, d, effectiveEnforcement(active, d)).blocked),
    stagedAt' = revision,
    active' = active, revision' = revision, last' = last,
  }

  action publish(kind: str, isAdmin: bool, proposed: List[AdapterRule], d: Diagnostic): bool = {
    val effective = effectiveEnforcement(active, d)
    val assessment = assess(active, d, effective)
    val authorized = isAdmin or active == proposed
    val published = authorized and not(assessment.blocked)
    all {
      last' = {
        kind: kind, isAdmin: isAdmin, active: active, proposed: proposed,
        diagnostic: d, effective: effective, assessment: assessment, published: published
      },
      active' = if (published) proposed else active,
      revision' = if (published) revision + 1 else revision,
      stagedAt' = if (published and kind != "merge") -1 else stagedAt,
    }
  }

  action step = {
    nondet isAdmin = Set(false, true).oneOf()
    nondet proposed = CONFIGS.oneOf()
    nondet path = Set("public", "strict", "excluded", "outside").oneOf()
    nondet code = Set("check", "other").oneOf()
    nondet hardError = Set(false, true).oneOf()
    val d = { path: path, code: code, hardError: hardError }
    any {
      stage(d),
      all { stagedAt == revision, publish("commit", isAdmin, proposed, d) },
      all { stagedAt >= 0, stagedAt < revision, publish("rebase", isAdmin, proposed, d) },
      publish("merge", isAdmin, proposed, d),
    }
  }

  val HardErrorNeverSilenced =
    last.diagnostic.hardError implies
      (last.assessment.blocked and last.assessment.emitted and not(last.published))

  // Independent specification of max over matching ranks, with Off as the floor.
  val StrictestRuleWins = {
    val matchingRanks = last.active.foldl(Set(OFF), (ranks, rule) =>
      if (matches(rule, last.diagnostic)) ranks.union(Set(rule.enforcement)) else ranks)
    matchingRanks.contains(last.effective) and matchingRanks.forall(rank => rank <= last.effective)
  }

  val ErrorBlocksCommitAndWarnAllows =
    not(last.diagnostic.hardError) implies and {
      last.assessment.blocked == (last.effective == ERROR),
      last.assessment.emitted == (last.effective != OFF),
      last.kind != "idle" implies
        (last.published == ((last.isAdmin or last.active == last.proposed) and last.effective != ERROR)),
    }

  // Any non-admin change to the adapter-rule section is rejected. Rejected
  // candidates leave the active policy intact, including merge resolutions.
  val PolicyTamperBlocked = not(last.isAdmin) implies and {
    active == (if (last.kind == "idle") List(BROAD_OFF, NARROW_WARN, NARROW_ERROR) else last.active),
    last.active != last.proposed implies not(last.published),
  }

  val obsRebasedAdvisoryBlocked =
    last.kind == "rebase" and not(last.diagnostic.hardError) and
    last.effective == ERROR and last.assessment.blocked and not(last.published)
  val obsMergeWarningPublished =
    last.kind == "merge" and not(last.diagnostic.hardError) and
    last.effective == WARN and last.assessment.emitted and last.published
  val obsNonAdminRemovalBlocked =
    last.kind != "idle" and not(last.isAdmin) and last.active != List() and
    last.proposed == List() and not(last.assessment.blocked) and not(last.published)
}

module adapter_policy_real {
  import adapter_policy_gate(SILENCE_HARD_ERROR = false, FIRST_MATCH_WINS = false).*
}

module adapter_policy_bug_silence_hard_error {
  import adapter_policy_gate(SILENCE_HARD_ERROR = true, FIRST_MATCH_WINS = false).*
}

module adapter_policy_bug_first_match {
  import adapter_policy_gate(SILENCE_HARD_ERROR = false, FIRST_MATCH_WINS = true).*
}
