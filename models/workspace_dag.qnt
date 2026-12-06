// -*- mode: Bluespec; -*-
// SACE v3 — Model 9: the SACE Rust workspace itself as a verified crate DAG
//
// Models seven workspace crates (`sace-model`, `sace-engine`, `sace-store-sqlite`,
// `sace-adapter-stdio`, `sace-git`, `sace-sgp`, `sace-sim`). The unbounded proof in
// `proofs/SACE/WorkspaceDag.lean` applies to any crate DAG and test suite.
// The edges between these crates come from their `Cargo.toml` files. Include both
// `[dependencies]` and `[dev-dependencies]`, since test builds link both.
//
// Exhaustively verifies, over EVERY sequence of up to MAX_EDITS proposed edits (any root crate,
// contract preserved or changed, with or without a local bug, ANY subset of reverse-dependents
// fixed up, and any one of those whose own contract cascades). MAX_EDITS = 2 and the single
// cascade keep the full check in a few seconds of TLC; the unbounded case is the Lean proof.
//
//   1. invAcyclicDag             no crate reaches itself through dependency edges.
//   2. invPureBoundary           PURE_CRATES depend only on PURE_CRATES, and nothing reachable
//                                from them uses I/O, SQLite, subprocesses, wall-clock or HashMap.
//   3. invIncrementalCheckSound  main stays fully sound; on a green baseline, whenever the
//                                incremental check passes (only the edited crate when its public
//                                contract is preserved, edited crate + all transitive reverse-
//                                dependents when it changes), the FULL-workspace check passes too.
//   4. invImpactTestsSound       on a green baseline, every test that fails in a full-workspace
//                                run is homed in {root} ∪ reverseReachable(root), so running only
//                                those tests catches every failure the full run catches.
//
// Modelling assumption (crate-interface locality, an explicit hypothesis in the Lean proof): a
// crate is sound iff its own body is correct and it was written against the CURRENT public
// contract of each direct dependency.
//
// Planted bugs (each must be caught as a TLC [violation] of its target invariant):
//   dag_bug_cycle                              sace-model depends back on sace-engine
//   dag_bug_pure_imports_io                    sace-engine imports rusqlite + SystemTime
//   dag_bug_skip_downstream_on_contract_break  contract changes are checked on the root only
//   dag_bug_tests_edited_only                  test selection runs only the edited crates' tests

module dag_core {
  const BUG_CYCLE: bool
  const BUG_PURE_IMPORTS_IO: bool
  const BUG_SKIP_DOWNSTREAM: bool
  const BUG_TESTS_EDITED_ONLY: bool

  // ── Crates and their dependency DAG ───────────────────────────────────

  pure val MODEL = "sace-model"
  pure val ENGINE = "sace-engine"
  pure val STORE = "sace-store-sqlite"
  pure val ADAPTER = "sace-adapter-stdio"
  pure val GIT = "sace-git"
  pure val SGP = "sace-sgp"
  pure val SIM = "sace-sim"

  pure val CRATES: Set[str] = Set(MODEL, ENGINE, STORE, ADAPTER, GIT, SGP, SIM)
  pure val PURE_CRATES: Set[str] = Set(MODEL, ENGINE)

  // crate -> workspace crates it depends on ([dependencies] ∪ [dev-dependencies]).
  pure val DEPS: str -> Set[str] = Map(
    MODEL -> (if (BUG_CYCLE) Set(ENGINE) else Set()), // BUG: model -> engine -> model
    ENGINE -> Set(MODEL),
    STORE -> Set(MODEL, ENGINE),
    ADAPTER -> Set(MODEL, ENGINE),
    GIT -> Set(MODEL, ENGINE),
    SGP -> Set(MODEL, ENGINE, STORE, ADAPTER, GIT),
    SIM -> Set(MODEL, ENGINE, STORE, ADAPTER, GIT, SGP), // store, adapter, git, and sgp are dev-deps
  )

  // External crates / std modules each crate uses, and the capabilities they grant.
  pure val EXTERN_CAPS: str -> Set[str] = Map(
    "serde" -> Set(),
    "serde_json" -> Set(),
    "sha2" -> Set(),
    "thiserror" -> Set(),
    "zstd" -> Set(),                       // in-memory compression: deterministic
    "proptest" -> Set(),                   // seeded in sace-sim
    "rusqlite" -> Set("sqlite", "io"),
    "std::fs" -> Set("io"),
    "std::env" -> Set("io"),
    "std::process" -> Set("subprocess", "io"),
    "std::time::SystemTime" -> Set("wallclock"),
    "std::collections::HashMap" -> Set("hashmap"), // RandomState: nondeterministic iteration
  )
  pure val IMPURE_CAPS: Set[str] = Set("io", "sqlite", "subprocess", "wallclock", "hashmap")

  pure val EXTERNS: str -> Set[str] = Map(
    MODEL -> Set("serde", "serde_json", "sha2"),
    ENGINE ->
      (if (BUG_PURE_IMPORTS_IO) Set("serde", "serde_json", "thiserror", "rusqlite", "std::time::SystemTime")
       else Set("serde", "serde_json", "thiserror")),
    STORE -> Set("serde", "serde_json", "rusqlite", "zstd"),
    ADAPTER -> Set("serde", "serde_json", "std::process"),
    GIT -> Set("serde", "thiserror", "std::fs", "std::env", "std::process"),
    SGP -> Set("serde", "serde_json", "std::fs", "std::env", "std::process"),
    SIM -> Set("serde", "serde_json", "proptest", "rusqlite"),
  )

  pure def capsOf(c: str): Set[str] =
    EXTERNS.get(c).fold(Set(), (acc, e) => acc.union(EXTERN_CAPS.get(e)))

  pure def depsOf(s: Set[str]): Set[str] = s.fold(Set(), (acc, c) => acc.union(DEPS.get(c)))
  pure def grow(s: Set[str]): Set[str] = s.union(depsOf(s))

  // Strict transitive closure (paths of length >= 1), unrolled to |CRATES| hops.
  pure def reachOf(c: str): Set[str] = grow(grow(grow(grow(grow(grow(DEPS.get(c)))))))
  pure val REACH: str -> Set[str] = CRATES.mapBy(c => reachOf(c))
  pure def reach(c: str): Set[str] = REACH.get(c)

  // Crates that transitively depend on `c` (reverseReachable), and the reverse-impact closure
  // {c} ∪ reverseReachable(c) of an edit to `c`.
  pure val REV: str -> Set[str] = CRATES.mapBy(c => CRATES.filter(x => reach(x).contains(c)))
  pure val IMPACT: str -> Set[str] = CRATES.mapBy(c => Set(c).union(REV.get(c)))

  // ── Tests: each is homed in a crate and exercises that crate plus some of its deps ──

  pure val TEST_HOME: str -> str = Map(
    "model::content_hash" -> MODEL,
    "engine::commit_prop" -> ENGINE,
    "store::delta_gc" -> STORE,
    "adapter::slice_closure" -> ADAPTER,
    "git::surgical_export" -> GIT,
    "sgp::dispatch" -> SGP,
    "sim::memory_gc" -> SIM,
    "sim::swarm_e2e" -> SIM,
  )
  pure val TEST_COVERS: str -> Set[str] = Map(
    "model::content_hash" -> Set(MODEL),
    "engine::commit_prop" -> Set(ENGINE, MODEL),
    "store::delta_gc" -> Set(STORE, ENGINE, MODEL),
    "adapter::slice_closure" -> Set(ADAPTER, MODEL),
    "git::surgical_export" -> Set(GIT, ENGINE, MODEL),
    "sgp::dispatch" -> Set(SGP, STORE, ADAPTER, GIT, ENGINE),
    "sim::memory_gc" -> Set(SIM, STORE, ENGINE, MODEL),
    "sim::swarm_e2e" -> CRATES,
  )
  pure val TESTS: Set[str] = TEST_HOME.keys()

  pure def testsHomedIn(s: Set[str]): Set[str] = TESTS.filter(t => s.contains(TEST_HOME.get(t)))

  // ── Ground truth: crate-interface locality ──────────────────────────────

  // `x` is sound iff its body is correct and it was written against the current contract of
  // every direct dependency.
  pure def okIn(ctr: str -> int, asm: str -> (str -> int), badBody: Set[str], x: str): bool = and {
    not(badBody.contains(x)),
    DEPS.get(x).forall(d => asm.get(x).get(d) == ctr.get(d)),
  }

  pure def brokenIn(ctr: str -> int, asm: str -> (str -> int), badBody: Set[str]): Set[str] =
    CRATES.filter(x => not(okIn(ctr, asm, badBody, x)))

  pure val MAX_EDITS: int = 2

  var contract: str -> int          // public contract version of each crate on main
  var assumed: str -> (str -> int)  // assumed.get(x).get(d): contract of d that x is written against
  var edits: int
  // Sticky verdict flags, set by any proposal (landed OR rejected) made on a green baseline:
  var incMiss: bool                 // the incremental check passed but a full check would fail
  var testMiss: bool                // a test failing in a full run was not in the selected set
  // Outcome of the latest proposal (for reachability witnesses):
  // "none" | "single" | "contract" | "cascade" | "rejected"
  var lastOutcome: str

  action init = all {
    contract' = CRATES.mapBy(_ => 0),
    assumed' = CRATES.mapBy(_ => CRATES.mapBy(_ => 0)),
    edits' = 0,
    incMiss' = false,
    testMiss' = false,
    lastOutcome' = "none",
  }

  // Propose one edit rooted at `root`, run the incremental check, and land it only if it passes.
  // A contract-changing edit may also fix up ANY subset of `root`'s transitive reverse-dependents
  // (stale ones stay broken), and one fixed-up dependent's own contract may cascade.
  action propose = {
    nondet root = CRATES.oneOf()
    nondet contractChanged = Set(true, false).oneOf()
    nondet localBug = Set(true, false).oneOf()
    nondet fixes = REV.get(root).powerset().oneOf()
    nondet cascade = fixes.union(Set("")).oneOf() // "" = no cascade
    // A contract-preserving edit is a single-crate edit.
    val wellFormed = contractChanged or (fixes == Set() and cascade == "")
    val newContract = CRATES.mapBy(x =>
      if ((x == root and contractChanged) or x == cascade) contract.get(x) + 1
      else contract.get(x))
    val newAssumed = CRATES.mapBy(x =>
      if (fixes.contains(x)) CRATES.mapBy(d => newContract.get(d)) else assumed.get(x))
    val badBody = if (localBug) Set(root) else Set()
    val broken = brokenIn(newContract, newAssumed, badBody)
    val checked =
      if (contractChanged and not(BUG_SKIP_DOWNSTREAM)) IMPACT.get(root)
      else Set(root) // contract preserved (or BUG: downstream skipped on a contract change)
    val incPass = checked.forall(x => not(broken.contains(x)))
    val selected =
      if (BUG_TESTS_EDITED_ONLY) testsHomedIn(Set(root).union(fixes))
      else testsHomedIn(IMPACT.get(root))
    val failing = TESTS.filter(t => TEST_COVERS.get(t).exists(x => broken.contains(x)))
    val green = brokenIn(contract, assumed, Set()) == Set()
    all {
      edits < MAX_EDITS,
      wellFormed,
      contract' = if (incPass) newContract else contract,
      assumed' = if (incPass) newAssumed else assumed,
      edits' = edits + 1,
      incMiss' = (incMiss or (green and incPass and broken != Set())),
      testMiss' = (testMiss or (green and not(failing.subseteq(selected)))),
      lastOutcome' =
        if (not(incPass)) "rejected"
        else if (cascade != "") "cascade"
        else if (contractChanged) "contract"
        else "single",
    }
  }

  action stutter = all {
    edits == MAX_EDITS,
    contract' = contract,
    assumed' = assumed,
    edits' = edits,
    incMiss' = incMiss,
    testMiss' = testMiss,
    lastOutcome' = lastOutcome,
  }

  action step = any { propose, stutter }

  // ── Invariants ──────────────────────────────────────────────────────────

  // TLC reports a state-independent invariant that is FALSE as an error, not a [violation], so
  // the two static checks below are anchored to the state with the trivially true `edits >= 0`.

  // 1. The crate graph is a DAG.
  val invAcyclicDag: bool = edits >= 0 and CRATES.forall(c => not(reach(c).contains(c)))

  // 2. Purity boundary: pure crates only reach pure crates, and nothing they reach (themselves
  //    included) uses an I/O, SQLite, subprocess, wall-clock or HashMap capability.
  val invPureBoundary: bool = edits >= 0 and PURE_CRATES.forall(p => and {
    reach(p).subseteq(PURE_CRATES),
    Set(p).union(reach(p)).forall(x => capsOf(x).intersect(IMPURE_CAPS) == Set()),
  })

  // Well-formedness of the test suite: a test only exercises its home crate and its deps.
  val invTestsCoverOnlyDeps: bool =
    TESTS.forall(t => TEST_COVERS.get(t).subseteq(Set(TEST_HOME.get(t)).union(reach(TEST_HOME.get(t)))))

  // 3. Contract-preserving single-crate check / reverse-impact check soundness: main stays fully
  //    sound, and no proposal on a green baseline ever passed the incremental check while a
  //    full-workspace check would have failed.
  val invMainSound: bool = brokenIn(contract, assumed, Set()) == Set()
  val invIncrementalCheckSound: bool = invMainSound and not(incMiss)

  // 4. Impact-scoped test selection: on a green baseline, every test a full run fails is among
  //    the tests homed in {root} ∪ reverseReachable(root).
  val invImpactTestsSound: bool = not(testMiss)

  val invAll: bool = and {
    invAcyclicDag,
    invPureBoundary,
    invTestsCoverOnlyDeps,
    invIncrementalCheckSound,
    invImpactTestsSound,
  }

  // ── Reachability witnesses (non-vacuity) ────────────────────────────────

  // A contract-preserving edit was checked on its own crate only and landed.
  val obsSingleCrateLanded: bool = lastOutcome == "single"
  // A contract change landed after its reverse-dependents were fixed up and rechecked.
  val obsContractChangeLanded: bool = lastOutcome == "contract"
  // A contract change cascaded through a fixed-up dependent's own contract and still landed.
  val obsCascadeLanded: bool = lastOutcome == "cascade"
  // The incremental check rejected a proposal.
  val obsRejected: bool = lastOutcome == "rejected"
  // Two edits landed in a row (the second on a non-initial contract state).
  val obsTwoContractChanges: bool = CRATES.exists(c => contract.get(c) >= 2)
}

module dag_real {
  import dag_core(BUG_CYCLE = false, BUG_PURE_IMPORTS_IO = false, BUG_SKIP_DOWNSTREAM = false, BUG_TESTS_EDITED_ONLY = false).*
}

module dag_bug_cycle {
  import dag_core(BUG_CYCLE = true, BUG_PURE_IMPORTS_IO = false, BUG_SKIP_DOWNSTREAM = false, BUG_TESTS_EDITED_ONLY = false).*
}

module dag_bug_pure_imports_io {
  import dag_core(BUG_CYCLE = false, BUG_PURE_IMPORTS_IO = true, BUG_SKIP_DOWNSTREAM = false, BUG_TESTS_EDITED_ONLY = false).*
}

module dag_bug_skip_downstream_on_contract_break {
  import dag_core(BUG_CYCLE = false, BUG_PURE_IMPORTS_IO = false, BUG_SKIP_DOWNSTREAM = true, BUG_TESTS_EDITED_ONLY = false).*
}

module dag_bug_tests_edited_only {
  import dag_core(BUG_CYCLE = false, BUG_PURE_IMPORTS_IO = false, BUG_SKIP_DOWNSTREAM = false, BUG_TESTS_EDITED_ONLY = true).*
}

// A runner's original invocation defines which tests it can run. Cwd and match globs may
// identify additional candidates, but name/module runners cannot use them to exclude tests.
// A file-scoped runner may restrict to scope only when it covers the invocation's impact.
module suite_scope_core {
  const BUG_DROP_OUTSIDE_SCOPE: bool

  pure val tests = Set("local", "outside")
  var missed: bool

  action init = missed' = false

  action step = {
    nondet impacted = tests.powerset().oneOf()
    nondet original = tests.powerset().oneOf()
    nondet scope = tests.powerset().oneOf()
    nondet fileScoped = Set(false, true).oneOf()
    val required = impacted.intersect(original)
    val scoped = impacted.intersect(scope)
    val selected =
      if (BUG_DROP_OUTSIDE_SCOPE) scoped
      else if (not(fileScoped)) required.union(scoped)
      else if (required.subseteq(scoped)) scoped
      else original
    missed' = (missed or not(required.subseteq(selected)))
  }

  val invSuiteScopeSound = not(missed)
}

module suite_scope_real {
  import suite_scope_core(BUG_DROP_OUTSIDE_SCOPE = false).*
}

module suite_scope_bug_drop_outside {
  import suite_scope_core(BUG_DROP_OUTSIDE_SCOPE = true).*
}
