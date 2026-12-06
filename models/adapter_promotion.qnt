// -*- mode: Bluespec; -*-

/// SACE Model 19: Atomic live adapter promotion (`POST /v1/repos/{repo}/adapters`,
/// `sace-server repo add-adapter`; `crates/sace-server/src/promote.rs`,
/// `RepoRegistry::add_adapters`).
///
/// A repo tracks some files as opaque `text` documents (Day 0). An admin registers a new AST
/// adapter (`sql`) LIVE and promotes every container whose path the new adapter claims, while
/// agents keep transactions open and the server may crash at any step. The implementation is a
/// multi-step protocol, each step its own action here so every interleaving and every crash
/// window is explored:
///
///   request  : RBAC (Admin on the repo; a stdio command adapter needs a `*` Admin), spawn the
///              new adapter, materialize candidate bytes, import, diagnostics + byte-exact gate
///              (validation failure = fail-closed `422`, NOTHING mutated)
///   journal  : write `{repo}.promotion.json` (intent: commit id + adapter set)
///   commit   : ONE MVCC commit on `main` (old symbols tombstoned with a `sym_ver` bump); a
///              candidate changed since validation = conflict, nothing written, journal removed
///   persist  : `registry.json` gains the adapter
///   swap     : hot-swap the live routers, remove the journal
///   crash    : restart at any point; open SGP txs are lost; the journal is rolled FORWARD
///              (its commit landed) or DISCARDED (it did not)
///
/// Invariants (all exhaustive via TLC):
///   invByteExactPreserved   : promotion never changes the projected bytes of any container
///                             (only agent edits do: `mainBytes == ghostBytes`).
///   invFailClosedPromotion  : a failed promotion leaves `registry.json`, the live routers,
///                             `main`'s languages and the journal exactly as before it began.
///   invRegistryGraphCoherent: every language on `main` is served by `registry.json` or by a
///                             pending journal (so any crash recovers coherently), and when no
///                             promotion is in flight the live routers equal `registry.json`.
///   invConcurrentTxSafe     : a promotion never invalidates an open tx on an UNRELATED
///                             container, and no stale tx can overwrite a promoted container.
///   invAdminGated           : only Admins are accepted, and a stdio command adapter only from
///                             a `*` Admin.
module adapter_promotion {

  const CTRS: Set[str]       // container paths on `main`
  const CLAIMED: Set[str]    // paths the new adapter claims (subset of CTRS)
  const AGENTS: Set[str]
  const MAX_ATTEMPTS: int
  const MAX_EDITS: int
  const MAX_CRASHES: int
  const BUG: str             // "none" for the real protocol

  pure val OLD = "text"
  pure val NEW = "sql"
  pure val ACTORS = Set("adminAll", "adminRepo", "committer")
  pure val KINDS = Set("builtin", "stdio")

  type Tx = { open: bool, ctr: str, lang: str, baseVer: int, baseEdits: int, gen: int }

  // ── State ────────────────────────────────────────────────────────────────

  var mainLang: str -> str        // language of each container on `main`
  var mainBytes: str -> int       // projected bytes (abstracted as a content version)
  var ghostBytes: str -> int      // ghost: bytes as written by agent edits only
  var symVer: str -> int          // `sym_ver` of the container's symbols (MVCC check)
  var editCount: str -> int       // ghost: agent edit commits per container
  var promotedAtGen: str -> int   // ghost: promotion generation that promoted it (0 = never)
  var seq: int                    // `main` commit seq
  var promoGen: int               // successful promotion commits so far
  var regAdapters: Set[str]       // persisted `registry.json` adapter languages
  var liveAdapters: Set[str]      // live router languages of the open handle
  var journal: str                // "none" | "pending"
  var journalLanded: bool         // the journaled commit is on `main`
  var phase: str                  // "idle" | "validated" | "journaled" | "committed" | "persisted"
  var pendCands: Set[str]
  var pendVers: str -> int
  var pendBad: Set[str]           // candidates whose bytes the adapter breaks (only kept by a bug)
  var attemptReg: Set[str]        // ghost: state when the current attempt began
  var attemptLive: Set[str]
  var attemptLang: str -> str
  var lastFailed: bool            // ghost: the last promotion step was a failure
  var accepted: Set[(str, str)]   // ghost: (actor, kind) of every accepted request
  var txs: str -> Tx
  var attempts: int
  var edits: int
  var crashes: int
  var lastEvent: str              // ghost: the last step's outcome (reachability witnesses)

  pure def allowed(actor: str, kind: str): bool =
    actor == "adminAll" or (actor == "adminRepo" and kind == "builtin")

  pure def bugAllowed(actor: str, kind: str): bool =
    actor == "adminAll" or actor == "adminRepo"

  val candidates = CLAIMED.filter(c => mainLang.get(c) != NEW)

  val closedTx: Tx = { open: false, ctr: "", lang: "", baseVer: 0, baseEdits: 0, gen: 0 }

  action init = all {
    mainLang' = CTRS.mapBy(_ => OLD),
    mainBytes' = CTRS.mapBy(_ => 0),
    ghostBytes' = CTRS.mapBy(_ => 0),
    symVer' = CTRS.mapBy(_ => 0),
    editCount' = CTRS.mapBy(_ => 0),
    promotedAtGen' = CTRS.mapBy(_ => 0),
    seq' = 0,
    promoGen' = 0,
    regAdapters' = Set(OLD),
    liveAdapters' = Set(OLD),
    journal' = "none",
    journalLanded' = false,
    phase' = "idle",
    pendCands' = Set(),
    pendVers' = CTRS.mapBy(_ => 0),
    pendBad' = Set(),
    attemptReg' = Set(OLD),
    attemptLive' = Set(OLD),
    attemptLang' = CTRS.mapBy(_ => OLD),
    lastFailed' = false,
    accepted' = Set(),
    txs' = AGENTS.mapBy(_ => closedTx),
    attempts' = 0,
    edits' = 0,
    crashes' = 0,
    lastEvent' = "init",
  }

  // Frame helpers ------------------------------------------------------------

  action keepMain = all {
    mainLang' = mainLang, mainBytes' = mainBytes, ghostBytes' = ghostBytes, symVer' = symVer,
    editCount' = editCount, promotedAtGen' = promotedAtGen, seq' = seq, promoGen' = promoGen,
  }

  action keepPromotion = all {
    regAdapters' = regAdapters, liveAdapters' = liveAdapters, journal' = journal,
    journalLanded' = journalLanded, phase' = phase, pendCands' = pendCands,
    pendVers' = pendVers, pendBad' = pendBad, attemptReg' = attemptReg,
    attemptLive' = attemptLive, attemptLang' = attemptLang,
  }

  // ── Promotion steps ─────────────────────────────────────────────────────

  /// `POST /v1/repos/{repo}/adapters` / `repo add-adapter`: RBAC, spawn, materialize, import,
  /// diagnostics and the byte-exact gate. `spawnOk` / `bad` are the adapter's (unknown) quality.
  action request(actor: str, kind: str, spawnOk: bool, bad: Set[str]): bool = {
    val gate = if (BUG == "repo_admin_stdio") bugAllowed(actor, kind) else allowed(actor, kind)
    val badCands = bad.intersect(candidates)
    val passes = spawnOk and (badCands == Set() or BUG == "skip_byte_check")
    val good = candidates.exclude(badCands)
    all {
      phase == "idle",
      attempts < MAX_ATTEMPTS,
      not(regAdapters.contains(NEW)),
      if (not(gate)) all {
        // 401 / 403: refused before anything else.
        keepMain, keepPromotion,
        lastFailed' = false, accepted' = accepted, txs' = txs,
        attempts' = attempts + 1, edits' = edits, crashes' = crashes,
        lastEvent' = "rbacRejected",
      } else if (passes) all {
        keepMain,
        // Planted bug: persist (and hot-swap) the adapter BEFORE the promotion commits.
        regAdapters' = if (BUG == "registry_first") regAdapters.union(Set(NEW)) else regAdapters,
        liveAdapters' = if (BUG == "registry_first") liveAdapters.union(Set(NEW)) else liveAdapters,
        journal' = journal, journalLanded' = false,
        phase' = "validated",
        pendCands' = candidates,
        pendVers' = symVer,
        pendBad' = badCands,
        attemptReg' = regAdapters, attemptLive' = liveAdapters, attemptLang' = mainLang,
        lastFailed' = false,
        accepted' = accepted.union(Set((actor, kind))),
        txs' = txs, attempts' = attempts + 1, edits' = edits, crashes' = crashes,
        lastEvent' = lastEvent,
      } else if (BUG == "partial_on_failure") all {
        // Planted bug: "best effort" -- promote the candidates that passed, register the
        // adapter, and report the failure anyway.
        mainLang' = mainLang.keys().mapBy(c => if (good.contains(c)) NEW else mainLang.get(c)),
        mainBytes' = mainBytes, ghostBytes' = ghostBytes,
        symVer' = symVer.keys().mapBy(c => if (good.contains(c)) seq + 1 else symVer.get(c)),
        editCount' = editCount,
        promotedAtGen' = promotedAtGen.keys().mapBy(c =>
          if (good.contains(c)) promoGen + 1 else promotedAtGen.get(c)),
        seq' = seq + 1, promoGen' = promoGen + 1,
        regAdapters' = regAdapters.union(Set(NEW)),
        liveAdapters' = liveAdapters.union(Set(NEW)),
        journal' = journal, journalLanded' = journalLanded, phase' = "idle",
        pendCands' = Set(), pendVers' = pendVers, pendBad' = Set(),
        attemptReg' = regAdapters, attemptLive' = liveAdapters, attemptLang' = mainLang,
        lastFailed' = true,
        accepted' = accepted.union(Set((actor, kind))),
        txs' = txs, attempts' = attempts + 1, edits' = edits, crashes' = crashes,
        lastEvent' = lastEvent,
      } else all {
        // 422 promotion_failed: spawn / import / diagnostic / byte mismatch. Nothing mutated.
        keepMain,
        regAdapters' = regAdapters, liveAdapters' = liveAdapters, journal' = journal,
        journalLanded' = journalLanded, phase' = phase, pendCands' = pendCands,
        pendVers' = pendVers, pendBad' = pendBad,
        attemptReg' = regAdapters, attemptLive' = liveAdapters, attemptLang' = mainLang,
        lastFailed' = true,
        accepted' = accepted.union(Set((actor, kind))),
        txs' = txs, attempts' = attempts + 1, edits' = edits, crashes' = crashes,
        lastEvent' = if (spawnOk) "byteGateRejected" else "spawnRejected",
      },
    }
  }

  /// Write the write-ahead journal (intent) right before the commit is stored.
  action writeJournal = all {
    phase == "validated",
    keepMain,
    regAdapters' = regAdapters, liveAdapters' = liveAdapters,
    journal' = if (BUG == "no_journal") journal else "pending",
    journalLanded' = false,
    phase' = "journaled",
    pendCands' = pendCands, pendVers' = pendVers, pendBad' = pendBad,
    attemptReg' = attemptReg, attemptLive' = attemptLive, attemptLang' = attemptLang,
    lastFailed' = false, accepted' = accepted, txs' = txs,
    attempts' = attempts, edits' = edits, crashes' = crashes, lastEvent' = lastEvent,
  }

  /// ONE MVCC commit on `main`, or a conflict when a candidate changed since validation.
  action commitPromotion = {
    val moved = pendCands.exists(c => symVer.get(c) != pendVers.get(c))
    all {
    phase == "journaled",
    if (moved) all {
      // 409 conflict: the CAS moved no ref; the intent is dropped.
      keepMain,
      regAdapters' = regAdapters, liveAdapters' = liveAdapters,
      journal' = "none", journalLanded' = false, phase' = "idle",
      pendCands' = Set(), pendVers' = pendVers, pendBad' = Set(),
      attemptReg' = attemptReg, attemptLive' = attemptLive, attemptLang' = attemptLang,
      lastFailed' = true, accepted' = accepted, txs' = txs,
      attempts' = attempts, edits' = edits, crashes' = crashes,
      lastEvent' = "conflictAborted",
    } else all {
      mainLang' = mainLang.keys().mapBy(c => if (pendCands.contains(c)) NEW else mainLang.get(c)),
      // The adapter's projection: identical bytes, unless it broke them (only a bug lets that in).
      mainBytes' = mainBytes.keys().mapBy(c =>
        if (pendBad.contains(c)) mainBytes.get(c) + 10 else mainBytes.get(c)),
      ghostBytes' = ghostBytes,
      symVer' = symVer.keys().mapBy(c =>
        if (BUG == "bump_all_containers") seq + 1
        else if (pendCands.contains(c) and BUG != "no_symver_bump") seq + 1
        else symVer.get(c)),
      editCount' = editCount,
      promotedAtGen' = promotedAtGen.keys().mapBy(c =>
        if (pendCands.contains(c)) promoGen + 1 else promotedAtGen.get(c)),
      seq' = seq + 1,
      promoGen' = promoGen + 1,
      regAdapters' = regAdapters, liveAdapters' = liveAdapters,
      journal' = journal, journalLanded' = true, phase' = "committed",
      pendCands' = pendCands, pendVers' = pendVers, pendBad' = pendBad,
      attemptReg' = attemptReg, attemptLive' = attemptLive, attemptLang' = attemptLang,
      lastFailed' = false, accepted' = accepted, txs' = txs,
      attempts' = attempts, edits' = edits, crashes' = crashes,
      lastEvent' = if (pendCands != Set()) "promoted" else "committedEmpty",
    },
    }
  }

  /// `registry.json` gains the adapter (atomic temp + fsync + rename).
  action persistRegistry = all {
    phase == "committed",
    keepMain,
    regAdapters' = regAdapters.union(Set(NEW)),
    liveAdapters' = liveAdapters, journal' = journal, journalLanded' = journalLanded,
    phase' = "persisted",
    pendCands' = pendCands, pendVers' = pendVers, pendBad' = pendBad,
    attemptReg' = attemptReg, attemptLive' = attemptLive, attemptLang' = attemptLang,
    lastFailed' = false, accepted' = accepted, txs' = txs,
    attempts' = attempts, edits' = edits, crashes' = crashes, lastEvent' = lastEvent,
  }

  /// Hot-swap the live routers in place and remove the journal.
  action hotSwap = all {
    phase == "persisted",
    keepMain,
    regAdapters' = regAdapters,
    liveAdapters' = if (BUG == "no_hot_swap") liveAdapters else regAdapters,
    journal' = "none", journalLanded' = false, phase' = "idle",
    pendCands' = Set(), pendVers' = pendVers, pendBad' = Set(),
    attemptReg' = attemptReg, attemptLive' = attemptLive, attemptLang' = attemptLang,
    lastFailed' = false, accepted' = accepted, txs' = txs,
    attempts' = attempts, edits' = edits, crashes' = crashes,
    lastEvent' = "swapped",
  }

  /// Crash + restart at any point: in-memory txs and the in-flight promotion are lost; the
  /// journal is rolled forward (commit landed) or discarded; live routers come from disk.
  action crashRestart = {
    val reg = if (journal == "pending" and journalLanded) regAdapters.union(Set(NEW)) else regAdapters
    all {
      crashes < MAX_CRASHES,
      keepMain,
      regAdapters' = reg, liveAdapters' = reg,
      journal' = "none", journalLanded' = false, phase' = "idle",
      pendCands' = Set(), pendVers' = pendVers, pendBad' = Set(),
      attemptReg' = attemptReg, attemptLive' = attemptLive, attemptLang' = attemptLang,
      lastFailed' = false, accepted' = accepted,
      txs' = AGENTS.mapBy(_ => closedTx),
      attempts' = attempts, edits' = edits, crashes' = crashes + 1,
      lastEvent' =
        if (journal == "pending" and journalLanded) "rolledForward"
        else if (journal == "pending") "discarded"
        else "restarted",
    }
  }

  // ── Agent transactions ──────────────────────────────────────────────────

  action beginTx(a: str, c: str): bool = all {
    not(txs.get(a).open),
    keepMain, keepPromotion,
    lastFailed' = false, accepted' = accepted,
    txs' = txs.set(a, { open: true, ctr: c, lang: mainLang.get(c), baseVer: symVer.get(c),
                        baseEdits: editCount.get(c), gen: promoGen }),
    attempts' = attempts, edits' = edits, crashes' = crashes, lastEvent' = lastEvent,
  }

  /// Commit an edit of the tx's container: Phase 2 `sym_ver` check, then the body lands (its
  /// symbols written back as the tx saw them, i.e. in the tx's language).
  action commitTx(a: str): bool = {
    val t = txs.get(a)
    val c = t.ctr
    all {
    t.open,
    edits < MAX_EDITS,
    if (symVer.get(c) == t.baseVer and liveAdapters.contains(t.lang)) all {
      mainLang' = mainLang.set(c, t.lang),
      mainBytes' = mainBytes.set(c, mainBytes.get(c) + 1),
      ghostBytes' = ghostBytes.set(c, ghostBytes.get(c) + 1),
      symVer' = symVer.set(c, seq + 1),
      editCount' = editCount.set(c, editCount.get(c) + 1),
      promotedAtGen' = promotedAtGen, seq' = seq + 1, promoGen' = promoGen,
      keepPromotion,
      lastFailed' = false, accepted' = accepted,
      txs' = txs.set(a, closedTx),
      attempts' = attempts, edits' = edits + 1, crashes' = crashes,
      lastEvent' =
        if (promoGen > t.gen and promotedAtGen.get(c) <= t.gen) "unrelatedTxLandedAfterPromotion"
        else "txLanded",
    } else all {
      // Conflict (or language not live): the commit is refused, nothing written.
      keepMain, keepPromotion,
      lastFailed' = false, accepted' = accepted,
      txs' = txs.set(a, closedTx),
      attempts' = attempts, edits' = edits, crashes' = crashes,
      lastEvent' = if (promotedAtGen.get(c) > t.gen) "staleTxConflict" else "txRefused",
    },
    }
  }

  action step = {
    nondet actor = ACTORS.oneOf()
    nondet kind = KINDS.oneOf()
    nondet spawnOk = Set(true, false).oneOf()
    nondet bad = CLAIMED.powerset().oneOf()
    nondet a = AGENTS.oneOf()
    nondet c = CTRS.oneOf()
    any {
      request(actor, kind, spawnOk, bad),
      writeJournal,
      commitPromotion,
      persistRegistry,
      hotSwap,
      crashRestart,
      beginTx(a, c),
      commitTx(a),
    }
  }

  // ── Invariants ──────────────────────────────────────────────────────────

  val invByteExactPreserved = CTRS.forall(c => mainBytes.get(c) == ghostBytes.get(c))

  val invFailClosedPromotion = lastFailed implies all {
    regAdapters == attemptReg,
    liveAdapters == attemptLive,
    journal == "none",
    CTRS.forall(c => mainLang.get(c) == NEW implies attemptLang.get(c) == NEW),
  }

  val invRegistryGraphCoherent = all {
    CTRS.forall(c => regAdapters.contains(mainLang.get(c))
      or (journal == "pending" and journalLanded and mainLang.get(c) == NEW)),
    phase == "idle" implies (liveAdapters == regAdapters and journal == "none"),
  }

  val invConcurrentTxSafe = all {
    // An open tx on a container no promotion touched since it began stays exactly as valid
    // as the agent edits alone make it.
    AGENTS.forall(a => {
      val t = txs.get(a)
      (t.open and promotedAtGen.get(t.ctr) <= t.gen) implies
        ((symVer.get(t.ctr) == t.baseVer) == (editCount.get(t.ctr) == t.baseEdits))
    }),
    // A promoted container is never overwritten back by a stale (pre-promotion) tx.
    CTRS.forall(c => promotedAtGen.get(c) > 0 implies mainLang.get(c) == NEW),
  }

  val invAdminGated = accepted.forall(p => allowed(p._1, p._2))

  val invAll = all {
    invByteExactPreserved, invFailClosedPromotion, invRegistryGraphCoherent,
    invConcurrentTxSafe, invAdminGated,
  }

  // ── Reachability witnesses ──────────────────────────────────────────────

  val obsPromotedAndSwapped = lastEvent == "swapped" and promoGen > 0
    and CLAIMED.forall(c => mainLang.get(c) == NEW) and liveAdapters.contains(NEW)
  val obsByteGateRejected = lastEvent == "byteGateRejected"
  val obsSpawnRejected = lastEvent == "spawnRejected"
  val obsRbacRejected = lastEvent == "rbacRejected"
  val obsConflictAborted = lastEvent == "conflictAborted"
  val obsStaleTxConflict = lastEvent == "staleTxConflict"
  val obsUnrelatedTxLanded = lastEvent == "unrelatedTxLandedAfterPromotion"
  val obsRolledForward = lastEvent == "rolledForward" and regAdapters.contains(NEW)
  val obsDiscarded = lastEvent == "discarded" and not(regAdapters.contains(NEW))
}

module pr_real {
  import adapter_promotion(CTRS = Set("a.sql", "b.sql", "n.txt"), CLAIMED = Set("a.sql", "b.sql"),
    AGENTS = Set("A", "B"), MAX_ATTEMPTS = 2, MAX_EDITS = 1, MAX_CRASHES = 1, BUG = "none").*
}
module pr_bug_skip_byte_check {
  import adapter_promotion(CTRS = Set("a.sql", "b.sql", "n.txt"), CLAIMED = Set("a.sql", "b.sql"),
    AGENTS = Set("A", "B"), MAX_ATTEMPTS = 2, MAX_EDITS = 1, MAX_CRASHES = 1, BUG = "skip_byte_check").*
}
module pr_bug_registry_first {
  import adapter_promotion(CTRS = Set("a.sql", "b.sql", "n.txt"), CLAIMED = Set("a.sql", "b.sql"),
    AGENTS = Set("A", "B"), MAX_ATTEMPTS = 2, MAX_EDITS = 1, MAX_CRASHES = 1, BUG = "registry_first").*
}
module pr_bug_partial_on_failure {
  import adapter_promotion(CTRS = Set("a.sql", "b.sql", "n.txt"), CLAIMED = Set("a.sql", "b.sql"),
    AGENTS = Set("A", "B"), MAX_ATTEMPTS = 2, MAX_EDITS = 1, MAX_CRASHES = 1, BUG = "partial_on_failure").*
}
module pr_bug_no_journal {
  import adapter_promotion(CTRS = Set("a.sql", "b.sql", "n.txt"), CLAIMED = Set("a.sql", "b.sql"),
    AGENTS = Set("A", "B"), MAX_ATTEMPTS = 2, MAX_EDITS = 1, MAX_CRASHES = 1, BUG = "no_journal").*
}
module pr_bug_no_hot_swap {
  import adapter_promotion(CTRS = Set("a.sql", "b.sql", "n.txt"), CLAIMED = Set("a.sql", "b.sql"),
    AGENTS = Set("A", "B"), MAX_ATTEMPTS = 2, MAX_EDITS = 1, MAX_CRASHES = 1, BUG = "no_hot_swap").*
}
module pr_bug_no_symver_bump {
  import adapter_promotion(CTRS = Set("a.sql", "b.sql", "n.txt"), CLAIMED = Set("a.sql", "b.sql"),
    AGENTS = Set("A", "B"), MAX_ATTEMPTS = 2, MAX_EDITS = 1, MAX_CRASHES = 1, BUG = "no_symver_bump").*
}
module pr_bug_bump_all_containers {
  import adapter_promotion(CTRS = Set("a.sql", "b.sql", "n.txt"), CLAIMED = Set("a.sql", "b.sql"),
    AGENTS = Set("A", "B"), MAX_ATTEMPTS = 2, MAX_EDITS = 1, MAX_CRASHES = 1, BUG = "bump_all_containers").*
}
module pr_bug_repo_admin_stdio {
  import adapter_promotion(CTRS = Set("a.sql", "b.sql", "n.txt"), CLAIMED = Set("a.sql", "b.sql"),
    AGENTS = Set("A", "B"), MAX_ATTEMPTS = 2, MAX_EDITS = 1, MAX_CRASHES = 1, BUG = "repo_admin_stdio").*
}
