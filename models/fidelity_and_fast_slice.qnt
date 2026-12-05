// -*- mode: Bluespec; -*-
// SACE v3 — Model 16: fidelity & fast-slice upgrades of the Worth polish wave
//
//   (1) minimal-slice `validate_scoped`: instead of shipping all N containers of a 39k-file repo to
//       the adapter, the engine loads ONLY the transitive dependency closure of `to_check` over the
//       union of FOUR edge kinds — `refs`, `dep_order`, container siblings / `mod` tree and
//       cross-language contract peers. Out-of-slice containers are unknown to the adapter
//       (permissive stubs), so an error is reported at `c` iff a broken container is reachable
//       from `c` along a path lying entirely INSIDE the loaded set. Soundness:
//       validate(slice(snap, to_check), to_check) == validate(snap, to_check) for every snapshot;
//   (2) order-preserving lossless projection: import splits a file into per-kind tables (setup
//       statements such as `sys.path.insert(...)`, imports, `mod` declarations, doc-attached
//       symbols), each entry keyed by its source ordinal; project merges the tables back by
//       ordinal, so project(import(f)) == f — no import is hoisted above the setup statement it
//       depends on, `mod` order is kept and doc comments stay attached;
//   (3) Rust test edges, deleted-file routing & manifest cache:
//       (a) out-of-line `#[cfg(test)] mod x;` (src/x.rs) and `tests/*.rs` calling
//           `crate_name::sym` produce resolved edges into impacted(sym) and turn on cfg(test)
//           checking;
//       (d) deleting an entire `.rs` file routes it to a workspace through the BASE snapshot's
//           container path (fail-closed: unroutable => reject, never silently dropped);
//       (b) the workspace-membership cache is keyed by the `Cargo.toml` content hashes, so editing
//           `[workspace] members / exclude` invalidates the stale membership immediately;
//   (4) sound baseline-delta filtering: with a pre-existing `TS2307` for the unbuilt external
//       package `worth-signals-wasm`, validation suppresses ONLY external-module-not-found
//       diagnostics whose (file, specifier) already failed identically in the base snapshot AND
//       whose import line the transaction did not touch; every other diagnostic in scope (new or
//       edited imports, internal `./gone` imports, type / call errors on touched or impacted
//       files) still rejects;
//   (5) empty-transaction guard: `commit` on a tx with zero staged writes, deletes, container
//       creates / deletes and import updates is rejected (no-op) — HEAD never advances and no
//       redundant commit is appended.
//
// Proven unbounded in `proofs/SACE/FidelityAndFastSlice.lean`.
//
// State-space shape. As in Model 15 the concerns share NO state: `init` picks a `focus` concern
// and only that concern's actions are enabled, so TLC explores the DISJOINT UNION of the seven
// state spaces. Every invariant reads exactly one concern's variable.
//
// Sizes (exhaustive TLC in seconds):
//   slice     containers {a, b, c, d}; 6 candidate edges (a->b refs, b->c refs, a->d dep_order,
//             c->d sibling, d->a peer, b->d peer), any subset; any broken subset; every non-empty
//             to_check checked in every state
//   proj      every file of <= 4 items over {setup, imp_pkg (needs setup), imp_os, mod_b, mod_a,
//             fn_f_doc, fn_g} (2801 files)
//   tests     `sym` (src/lib.rs) with callers `user` (lib), `x_t` (src/x.rs via out-of-line
//             `#[cfg(test)] mod x;`, `super::sym()`), `it_t` (tests/it.rs, `mycrate::sym()`);
//             rename_symbol, manual partial renames, test-body edits
//   delete    core.rs, util.rs (root ws, util uses core), store.rs, helper.rs (ws/store,
//             `mod helper;`); any non-empty deletion set, restores
//   wscache   root Cargo.toml {lists agent, excludes agent, does not list it} x agent Cargo.toml
//             {plain, own [workspace]}; cache of membership decisions; route + commit
//   baseline  5 import lines (a: worth-signals-wasm, ./gone; b: worth-signals-wasm, ./util; c: a
//             PRE-EXISTING internal ./legacy), each {absent, v1, v2}; any touched superset of the
//             changed lines; per-file body edit {none, clean, type error}; a's edit may break b's
//             call into a (b is impacted by every edit of a)
//   empty     symbol s (deleted | 0 | 1), container y (absent | present), x's import block; tx
//             view + staged-kind set over {write, delete, ccreate, cdelete, import}; commit / abort
//
//   invMinimalSliceSound          for every to_check: slice validation == full validation, and
//                                 no commit ever landed while full validation had errors
//   invOrderPreservingProjection  project(import(file)) == file, and the `sys.path`-dependent
//                                 import resolution of the projection == that of the file
//   invTestEdgesSound             every impacted(sym) == ground-truth callers (incl. the cfg(test)
//                                 mod file and tests/ crate-name callers), test targets compiled
//                                 whenever to_check holds a test symbol, nothing broken landed
//   invDeletedFileRoutedSound     every deleted file routed to its base-snapshot workspace, never
//                                 dropped, and no deletion breaking a dependent ever landed
//   invWorkspaceCacheCoherent     the cached membership for the current manifests == the fresh
//                                 decision, and no broken file landed through a stale route
//   invTestEdgesAndWorkspaceCacheSound = invTestEdgesSound /\ invDeletedFileRoutedSound /\
//                                        invWorkspaceCacheCoherent
//   invBaselineDeltaSound         an accepted tx has ONLY pre-existing, untouched external TS2307s
//                                 in scope (scope = touched files + impacted files)
//   invNoEmptyCommits             HEAD never advanced on a tx with an empty staged set (and an
//                                 empty staged set always means an unchanged view)
//   invNonEmptyCommitAccepted     the guard never rejected a tx with a non-empty staged set
//
// Planted bugs (each a TLC [violation] of its target invariant, [ok] on all the others):
//   fs_bug_drop_dep_order            (1)  slice follows refs/siblings/peers only: dep_order dropped
//   fs_bug_one_hop_slice             (1, extra) slice = to_check + direct neighbours, no transitive hops
//   fs_bug_hoist_imports             (2)  projection emits all imports as a header above setup stmts
//   fs_bug_sort_mod_decls            (2, extra) `mod` declarations re-emitted sorted by name
//   fs_bug_drop_doc_comments         (2, extra) import detaches doc comments from their symbols
//   fs_bug_ignore_tests_crate_name   (3a) `mycrate::sym` in tests/*.rs not mapped to the lib crate
//   fs_bug_cfg_test_not_propagated   (3a, extra) out-of-line `#[cfg(test)] mod x;` file not marked test
//   fs_bug_route_deleted_via_after   (3d) deleted file looked up in the AFTER snapshot only: dropped
//   fs_bug_cache_key_path_only       (3b) membership cache keyed by manifest path, not content hash
//   fs_bug_baseline_code_only        (4)  every TS2307 suppressed, by code alone
//   fs_bug_baseline_ignore_touched   (4, extra) baseline match only: an edited import line is masked
//   fs_bug_baseline_ignore_external  (4, extra) pre-existing INTERNAL TS2307 (`./legacy`) suppressed too
//   fs_bug_allow_empty_commit        (5)  no guard: an empty tx advances HEAD
//   fs_bug_guard_partial_kinds       (5, extra) guard counts only symbol writes / deletes: rejects
//                                    import-only / container-only txs (trips invNonEmptyCommitAccepted)

module fidelity_core {
  const BUG_DROP_DEP_ORDER: bool
  const BUG_ONE_HOP_SLICE: bool
  const BUG_HOIST_IMPORTS: bool
  const BUG_SORT_MOD_DECLS: bool
  const BUG_DROP_DOC_COMMENTS: bool
  const BUG_IGNORE_TESTS_CRATE_NAME: bool
  const BUG_CFG_TEST_NOT_PROPAGATED: bool
  const BUG_ROUTE_DELETED_VIA_AFTER: bool
  const BUG_CACHE_KEY_PATH_ONLY: bool
  const BUG_BASELINE_CODE_ONLY: bool
  const BUG_BASELINE_IGNORE_TOUCHED: bool
  const BUG_BASELINE_IGNORE_EXTERNAL: bool
  const BUG_ALLOW_EMPTY_COMMIT: bool
  const BUG_GUARD_PARTIAL_KINDS: bool

  pure val CONCERNS: Set[str] = Set("slice", "proj", "tests", "delete", "wscache", "baseline", "empty")

  // ════════════════════════════════════════════════════════════════════════
  // (1) Minimal-slice validate_scoped
  // ════════════════════════════════════════════════════════════════════════

  pure val CTRS: Set[str] = Set("a", "b", "c", "d")
  pure val CAND: Set[(str, str, str)] = Set(
    ("a", "b", "refs"), ("b", "c", "refs"), ("a", "d", "dep_order"),
    ("c", "d", "sibling"), ("d", "a", "peer"), ("b", "d", "peer"))
  pure val TCS: Set[Set[str]] = CTRS.powerset().exclude(Set(Set()))
  pure val ALL_KINDS: Set[str] = Set("refs", "dep_order", "sibling", "peer")
  // BUG 1: the slice builder forgets `dep_order` edges.
  pure val ENGINE_KINDS: Set[str] = if (BUG_DROP_DEP_ORDER) ALL_KINDS.exclude(Set("dep_order")) else ALL_KINDS

  // The engine's slice: fixpoint of `S ∪ succ(S)` over the engine's edge kinds (|CTRS| rounds).
  // BUG (extra): one hop only.
  pure def engineSlice(edges: Set[(str, str, str)], tc: Set[str]): Set[str] = {
    val es = edges.filter(e => ENGINE_KINDS.contains(e._3))
    range(0, if (BUG_ONE_HOP_SLICE) 1 else CTRS.size()).foldl(tc, (s, _) =>
      s.union(es.filter(e => s.contains(e._1)).map(e => e._2)))
  }
  // Adapter semantics: containers outside the loaded set `s` are unknown to the adapter
  // (permissive stubs), so only paths lying entirely inside `s` are followed.
  pure def reachIn(edges: Set[(str, str, str)], s: Set[str], c: str): Set[str] =
    range(0, CTRS.size()).foldl(Set(c).intersect(s), (r, _) =>
      r.union(edges.filter(e => r.contains(e._1) and s.contains(e._2)).map(e => e._2)))
  pure def errorsIn(edges: Set[(str, str, str)], bad: Set[str], s: Set[str], tc: Set[str]): Set[str] =
    tc.filter(c => reachIn(edges, s, c).intersect(bad) != Set())
  // Oracle: validate on the FULL snapshot (no slice at all).
  pure def fullErrors(edges: Set[(str, str, str)], bad: Set[str], tc: Set[str]): Set[str] = errorsIn(edges, bad, CTRS, tc)
  pure def sliceErrors(edges: Set[(str, str, str)], bad: Set[str], tc: Set[str]): Set[str] =
    errorsIn(edges, bad, engineSlice(edges, tc), tc)

  type Sl = {
    edges: Set[(str, str, str)],
    bad: Set[str],
    unsoundLanded: bool,      // ghost: a slice-validated commit landed while full validation failed
    smallLanded: bool,        // witness: a commit landed validating a strict sub-slice
    depOrderCaught: bool,     // witness: an error reachable ONLY through a dep_order edge was caught
    hopCaught: bool,          // witness: an error >= 2 hops away was caught on a strict sub-slice
  }
  pure val SL0: Sl = { edges: CAND, bad: Set(), unsoundLanded: false, smallLanded: false, depOrderCaught: false, hopCaught: false }

  // ════════════════════════════════════════════════════════════════════════
  // (2) Order-preserving lossless projection
  // ════════════════════════════════════════════════════════════════════════

  pure val ITEMS: Set[str] = Set("setup", "imp_pkg", "imp_os", "mod_b", "mod_a", "fn_f_doc", "fn_g")
  pure val MAX_ITEMS: int = 4
  pure def kindOf(it: str): str =
    if (it == "setup") "stmt"
    else if (it == "imp_pkg" or it == "imp_os") "import"
    else if (it == "mod_a" or it == "mod_b") "mod"
    else "sym"
  // One table entry: source ordinal + kind + payload (symbols carry their attached doc comment).
  type Entry = { ord: int, kind: str, name: str, doc: bool }
  type Imported = { stmts: List[Entry], imports: List[Entry], mods: List[Entry], syms: List[Entry], count: int }
  pure val NOENTRY: Entry = { ord: -1, kind: "", name: "", doc: false }

  // BUG (extra): import detaches the doc comment from its symbol.
  pure def toEntry(it: str, i: int): Entry =
    if (it == "fn_f_doc") { ord: i, kind: "sym", name: "f", doc: not(BUG_DROP_DOC_COMMENTS) }
    else if (it == "fn_g") { ord: i, kind: "sym", name: "g", doc: false }
    else { ord: i, kind: kindOf(it), name: it, doc: false }
  // import(file): split the item sequence into per-kind tables, each entry keyed by its ordinal.
  pure def importFile(f: List[str]): Imported =
    range(0, f.length()).foldl({ stmts: [], imports: [], mods: [], syms: [], count: f.length() }, (r, i) => {
      val e = toEntry(f[i], i)
      if (e.kind == "stmt") { ...r, stmts: r.stmts.append(e) }
      else if (e.kind == "import") { ...r, imports: r.imports.append(e) }
      else if (e.kind == "mod") { ...r, mods: r.mods.append(e) }
      else { ...r, syms: r.syms.append(e) }
    })
  pure def allEntries(r: Imported): List[Entry] = r.stmts.concat(r.imports).concat(r.mods).concat(r.syms)
  pure def entryAt(r: Imported, i: int): Entry = {
    val hits = allEntries(r).select(e => e.ord == i)
    if (hits.length() == 0) NOENTRY else hits[0]
  }
  // BUG (extra): `mod` declarations are re-emitted sorted by name into the mod slots.
  pure def renderIn(r: Imported, e: Entry): str =
    if (e.kind == "sym") (if (e.name == "f") (if (e.doc) "fn_f_doc" else "fn_f") else "fn_g")
    else if (e.kind == "mod" and BUG_SORT_MOD_DECLS) {
      val k = r.mods.select(m => m.ord < e.ord).length()
      val nA = r.mods.select(m => m.name == "mod_a").length()
      if (k < nA) "mod_a" else "mod_b"
    }
    else e.name
  // project(imported): merge the tables back by ordinal.
  // BUG 2: every import is hoisted into a header above the setup statements.
  pure def project(r: Imported): List[str] = {
    val body = range(0, r.count).foldl([], (acc, i) => {
      val e = entryAt(r, i)
      if (BUG_HOIST_IMPORTS and e.kind == "import") acc else acc.append(renderIn(r, e))
    })
    if (BUG_HOIST_IMPORTS) r.imports.foldl([], (acc, e) => acc.append(renderIn(r, e))).concat(body) else body
  }
  // `sys.path` semantics: `import worth_pkg` resolves only after `sys.path.insert(...)` ran.
  pure def resolves(f: List[str]): bool =
    f.indices().forall(i => f[i] != "imp_pkg" or f.indices().exists(j => j < i and f[j] == "setup"))
  pure def before(f: List[str], x: str, y: str): bool =
    f.indices().exists(i => f.indices().exists(j => i < j and f[i] == x and f[j] == y))

  type Pr = { file: List[str] }
  pure val PR0: Pr = { file: [] }

  // ════════════════════════════════════════════════════════════════════════
  // (3a) Out-of-line `#[cfg(test)] mod x;` + tests/ crate-name edges
  // ════════════════════════════════════════════════════════════════════════

  // `sym` lives in src/lib.rs (crate `mycrate`). Callers:
  //   user  src/lib.rs           `sym()`
  //   x_t   src/x.rs             declared by `#[cfg(test)] mod x;` in lib.rs, calls `super::sym()`
  //   it_t  tests/it.rs          integration test, calls `mycrate::sym()`
  pure val TCALLERS: Set[str] = Set("user", "x_t", "it_t")
  pure val TTESTS: Set[str] = Set("x_t", "it_t")
  pure val T_OLD: str = "sym"
  pure val T_NEW: str = "sym2"
  pure def otherT(n: str): str = if (n == T_OLD) T_NEW else T_OLD
  type Tst = {
    hName: str,
    ref: str -> str,           // the name each caller uses
    err: str -> bool,          // body-local type error (test fns)
    impactedMismatch: bool,    // ghost: a validator impacted set != ground-truth callers
    testsSkipped: bool,        // ghost: to_check held a test symbol but test targets were off
    brokenLanded: bool,        // ghost: a commit landed with a broken caller anywhere
    renamedViaCrateName: bool, // witness: rename_symbol rewrote tests/it.rs `mycrate::sym`
    renamedViaCfgMod: bool,    // witness: rename_symbol rewrote src/x.rs `super::sym`
    partialRejected: bool,     // witness: manual rename forgetting it_t rejected
    xTestErrRejected: bool,    // witness: type error in the out-of-line cfg(test) module rejected
  }
  pure val TST0: Tst = {
    hName: T_OLD, ref: TCALLERS.mapBy(_ => T_OLD), err: TTESTS.mapBy(_ => false),
    impactedMismatch: false, testsSkipped: false, brokenLanded: false,
    renamedViaCrateName: false, renamedViaCfgMod: false, partialRejected: false, xTestErrRejected: false,
  }
  // Resolver: `super::sym` from crate::x (out-of-line mod file) -> crate; `mycrate::sym` from a
  // tests/ target -> the library crate root. BUG 3a: the crate-name prefix is treated as external.
  pure def edgeResolves(c: str): bool = c == "user" or c == "x_t" or (c == "it_t" and not(BUG_IGNORE_TESTS_CRATE_NAME))
  pure def engineEdges(t: Tst): Set[str] = TCALLERS.filter(c => edgeResolves(c) and t.ref.get(c) == t.hName)
  pure def truthEdges(t: Tst): Set[str] = TCALLERS.filter(c => t.ref.get(c) == t.hName)
  // The engine's cfg(test) marking. BUG (extra): `#[cfg(test)]` on an OUT-OF-LINE `mod x;` is not
  // propagated to src/x.rs.
  pure def engineIsTest(c: str): bool = c == "it_t" or (c == "x_t" and not(BUG_CFG_TEST_NOT_PROPAGATED))
  pure def brokenT(t: Tst, c: str): bool = t.ref.get(c) != t.hName or (TTESTS.contains(c) and t.err.get(c))

  pure def commitT(t: Tst, after: Tst, written: Set[str], impacted: Set[str]): Tst = {
    val toCheck = written.union(impacted)
    val testsOn = toCheck.exists(c => engineIsTest(c))
    // a truly-test symbol only exists when test targets are compiled
    val compiled = toCheck.filter(c => TCALLERS.contains(c) and (TTESTS.contains(c) implies testsOn))
    val ok = not(compiled.exists(c => brokenT(after, c)))
    val truthImpacted = if (written.contains("sym")) truthEdges(t) else Set()
    val g = { ...t,
      testsSkipped: t.testsSkipped or (toCheck.exists(c => TTESTS.contains(c)) and not(testsOn)),
      impactedMismatch: t.impactedMismatch or (impacted != truthImpacted) }
    if (ok) { ...after,
      impactedMismatch: g.impactedMismatch, testsSkipped: g.testsSkipped,
      brokenLanded: t.brokenLanded or TCALLERS.exists(c => brokenT(after, c)),
      renamedViaCrateName: t.renamedViaCrateName, renamedViaCfgMod: t.renamedViaCfgMod,
      partialRejected: t.partialRejected, xTestErrRejected: t.xTestErrRejected }
    else { ...g,
      partialRejected: t.partialRejected or (written.contains("sym") and not(written.contains("it_t")) and brokenT(after, "it_t")),
      xTestErrRejected: t.xTestErrRejected or (written.contains("x_t") and after.err.get("x_t")) }
  }

  // ════════════════════════════════════════════════════════════════════════
  // (3d) Deleted-file routing through the base snapshot
  // ════════════════════════════════════════════════════════════════════════

  pure val DFILES: Set[str] = Set("core.rs", "util.rs", "store.rs", "helper.rs")
  pure val DPATH: str -> str = Map("core.rs" -> "src", "util.rs" -> "src", "store.rs" -> "ws/store/src", "helper.rs" -> "ws/store/src")
  pure val DWS: str -> str = Map("src" -> ".", "ws/store/src" -> "ws/store")
  // (dependent, dependency): util.rs uses core.rs; store.rs declares `mod helper;`
  pure val DDEPS: Set[(str, str)] = Set(("util.rs", "core.rs"), ("store.rs", "helper.rs"))
  type Del = {
    present: Set[str],
    landedBroken: bool,         // ghost: a deletion breaking a remaining dependent landed
    dropped: bool,              // ghost: a deleted file was routed nowhere and the tx landed
    misrouted: bool,            // ghost: a deleted file was routed to a workspace that does not own it
    deleteLanded: bool,         // witness: a clean deletion landed
    brokenDeleteRejected: bool, // witness: deleting core.rs under util.rs rejected
  }
  pure val DEL0: Del = { present: DFILES, landedBroken: false, dropped: false, misrouted: false, deleteLanded: false, brokenDeleteRejected: false }
  pure def pathIn(snap: Set[str], f: str): str = if (snap.contains(f)) DPATH.get(f) else ""
  // Real: after-snapshot path, else the BASE snapshot's container path. BUG: after only.
  pure def routeDel(base: Set[str], after: Set[str], f: str): str = {
    val p = if (pathIn(after, f) != "" or BUG_ROUTE_DELETED_VIA_AFTER) pathIn(after, f) else pathIn(base, f)
    if (p == "") "" else DWS.get(p)
  }

  // ════════════════════════════════════════════════════════════════════════
  // (3c) Workspace-membership cache keyed by Cargo.toml content hash
  // ════════════════════════════════════════════════════════════════════════

  // Root Cargo.toml: `members = ["tools/agent", ...]` | `exclude = ["tools/agent"]` | not listed.
  // tools/agent/Cargo.toml: plain | its own `[workspace]` table.
  pure val ROOT_CONTENTS: Set[str] = Set("listed", "excluded", "unlisted")
  pure val AGENT_CONTENTS: Set[str] = Set("plain", "ws")
  pure def freshOwner(rootC: str, agentC: str): str =
    if (agentC == "ws") "tools/agent" else if (rootC == "listed") "." else "tools/agent"
  type CacheEntry = { key: (str, str, str), owner: str }
  type Wc = {
    rootC: str,
    agentC: str,
    cache: Set[CacheEntry],
    landedBroken: bool,     // ghost: broken agent.rs landed because cargo checked the wrong workspace
    hitServed: bool,        // witness: a route was served from the cache
    reroutedAfterEdit: bool,// witness: after a manifest edit, agent.rs routed to its NEW owner
  }
  pure val WC0: Wc = { rootC: "listed", agentC: "plain", cache: Set(), landedBroken: false, hitServed: false, reroutedAfterEdit: false }
  // Real key: (manifest path, hash(root Cargo.toml), hash(agent Cargo.toml)). BUG 3b: path only.
  pure def keyOf(w: Wc): (str, str, str) =
    if (BUG_CACHE_KEY_PATH_ONLY) ("tools/agent/Cargo.toml", "", "") else ("tools/agent/Cargo.toml", w.rootC, w.agentC)
  pure def cacheHits(w: Wc): Set[CacheEntry] = w.cache.filter(e => e.key == keyOf(w))
  pure def cachedOwner(w: Wc): str =
    if (cacheHits(w) == Set()) freshOwner(w.rootC, w.agentC) else cacheHits(w).fold("", (acc, e) => e.owner)

  // ════════════════════════════════════════════════════════════════════════
  // (4) Sound baseline-delta filtering
  // ════════════════════════════════════════════════════════════════════════

  pure val BFILES: Set[str] = Set("a", "b", "c")
  pure val WASM: str = "worth-signals-wasm"
  pure val LINES: Set[(str, str)] = Set(("a", WASM), ("a", "./gone"), ("b", WASM), ("b", "./util"), ("c", "./legacy"))
  // import-line content: 0 absent, 1 v1, 2 v2 (e.g. a different imported name list)
  // c.ts carries a PRE-EXISTING internal missing-module import (`./legacy`): never suppressed
  pure val BASE_LINES: (str, str) -> int = Map(("a", WASM) -> 1, ("a", "./gone") -> 0, ("b", WASM) -> 0, ("b", "./util") -> 1,
                                               ("c", "./legacy") -> 1)
  type Diag = { code: str, file: str, spec: str }
  // bare specifier = external package (unbuilt); `./x` = internal module
  pure def isExternal(spec: str): bool = spec == WASM
  pure def lineDiags(l: (str, str), v: int): Set[Diag] =
    if (v == 0) Set()
    else if (l._2 == WASM) Set({ code: "TS2307", file: l._1, spec: l._2 })     // package not built
    else if (l._2 == "./gone" or l._2 == "./legacy") Set({ code: "TS2307", file: l._1, spec: l._2 }) // module file missing
    else if (v == 2) Set({ code: "TS2305", file: l._1, spec: l._2 })           // ./util: no such export
    else Set()
  pure def diagsOf(lines: (str, str) -> int, edit: str -> int, aBreaks: bool): Set[Diag] =
    LINES.map(l => lineDiags(l, lines.get(l))).flatten()
      .union(BFILES.filter(f => edit.get(f) == 2).map(f => { code: "TS2322", file: f, spec: "" }))
      .union(if (aBreaks) Set({ code: "TS2554", file: "b", spec: "" }) else Set())
  pure val BASE_DIAGS: Set[Diag] = diagsOf(BASE_LINES, BFILES.mapBy(_ => 0), false)
  // The filter. Real: external TS2307 that failed identically in base AND whose line is untouched.
  pure def suppressed(touched: Set[(str, str)], d: Diag): bool =
    if (BUG_BASELINE_CODE_ONLY) d.code == "TS2307"
    else all {
      d.code == "TS2307",
      BUG_BASELINE_IGNORE_EXTERNAL or isExternal(d.spec),   // BUG (extra): internal TS2307 suppressed too
      BASE_DIAGS.contains(d),
      BUG_BASELINE_IGNORE_TOUCHED or not(touched.contains((d.file, d.spec))),
    }
  // Ground truth: pre-existing = external TS2307 already in base whose import line is byte-identical.
  pure def preExisting(after: (str, str) -> int, d: Diag): bool = all {
    d.code == "TS2307", isExternal(d.spec), BASE_DIAGS.contains(d),
    after.get((d.file, d.spec)) == BASE_LINES.get((d.file, d.spec)),
  }
  type Bl = {
    unsoundLanded: bool,   // ghost: accepted although an in-scope diagnostic was not pre-existing
    last: str,             // outcome of the last tx (witness category)
  }
  pure val BL0: Bl = { unsoundLanded: false, last: "none" }

  // ════════════════════════════════════════════════════════════════════════
  // (5) Empty-transaction guard
  // ════════════════════════════════════════════════════════════════════════

  pure val KINDS5: Set[str] = Set("write", "delete", "ccreate", "cdelete", "import")
  type Snap5 = { sv: int, y: bool, imp: bool }   // sv: -1 deleted, else value
  type Emp = {
    main: Snap5,
    view: Snap5,               // the tx's overlay view
    staged: Set[str],          // kinds of the staged operations
    emptyLanded: bool,         // ghost: HEAD advanced on an empty staged set
    falseReject: bool,         // ghost: a non-empty tx was rejected as empty
    last: str,                 // outcome of the last commit (witness category)
  }
  pure val SNAP5_0: Snap5 = { sv: 0, y: false, imp: false }
  pure val EMP0: Emp = { main: SNAP5_0, view: SNAP5_0, staged: Set(), emptyLanded: false, falseReject: false, last: "none" }
  // Real: reject iff nothing is staged across ALL five kinds. BUG 5: no guard. BUG (extra): only
  // symbol writes / deletes are counted.
  pure def guardRejects(staged: Set[str]): bool =
    if (BUG_ALLOW_EMPTY_COMMIT) false
    else if (BUG_GUARD_PARTIAL_KINDS) staged.intersect(Set("write", "delete")) == Set()
    else staged == Set()

  // ── State ───────────────────────────────────────────────────────────────

  var focus: str
  var sl: Sl
  var pr: Pr
  var tst: Tst
  var del: Del
  var wc: Wc
  var bl: Bl
  var emp: Emp

  action init = {
    nondet f = CONCERNS.oneOf()
    all { focus' = f, sl' = SL0, pr' = PR0, tst' = TST0, del' = DEL0, wc' = WC0, bl' = BL0, emp' = EMP0 }
  }

  // ── (1) actions ─────────────────────────────────────────────────────────

  action slStep = any {
    // load any snapshot shape (edge subset + broken subset)
    nondet es = CAND.powerset().oneOf()
    nondet bad = CTRS.powerset().oneOf()
    sl' = { ...sl, edges: es, bad: bad },
    // validate_scoped(to_check) on the minimal slice, commit iff clean
    nondet tc = TCS.oneOf()
    val s = engineSlice(sl.edges, tc)
    val accepted = sliceErrors(sl.edges, sl.bad, tc) == Set()
    val full = fullErrors(sl.edges, sl.bad, tc)
    val direct = tc.union(sl.edges.filter(e => tc.contains(e._1)).map(e => e._2))
    sl' = { ...sl,
      unsoundLanded: sl.unsoundLanded or (accepted and full != Set()),
      smallLanded: sl.smallLanded or (accepted and s.size() < CTRS.size()),
      depOrderCaught: sl.depOrderCaught or (not(accepted) and
        fullErrors(sl.edges.filter(e => e._3 != "dep_order"), sl.bad, tc) == Set()),
      hopCaught: sl.hopCaught or (not(accepted) and s.size() < CTRS.size() and direct.intersect(sl.bad) == Set()),
    },
  }

  // ── (2) actions ─────────────────────────────────────────────────────────

  action prStep = any {
    nondet it = ITEMS.oneOf()
    all { pr.file.length() < MAX_ITEMS, pr' = { file: pr.file.append(it) } },
    all { pr.file.length() > 0, pr' = PR0 },
  }

  // ── (3a) actions ────────────────────────────────────────────────────────

  action tstStep = any {
    // rename_symbol(sym): sym + every caller the resolver binds to it, in ONE tx
    val nw = otherT(tst.hName)
    val rewrite = engineEdges(tst)
    val r = commitT(tst, { ...tst, hName: nw, ref: TCALLERS.mapBy(c => if (rewrite.contains(c)) nw else tst.ref.get(c)) },
                    Set("sym").union(rewrite), engineEdges(tst))
    tst' = { ...r,
      renamedViaCrateName: r.renamedViaCrateName or (rewrite.contains("it_t") and r.hName == nw),
      renamedViaCfgMod: r.renamedViaCfgMod or (rewrite.contains("x_t") and r.hName == nw) },
    // manual rename via edit_symbol: sym's name + any chosen subset of callers
    nondet upd = TCALLERS.powerset().oneOf()
    val nw = otherT(tst.hName)
    tst' = commitT(tst, { ...tst, hName: nw, ref: TCALLERS.mapBy(c => if (upd.contains(c)) nw else tst.ref.get(c)) },
                   Set("sym").union(upd), engineEdges(tst)),
    // edit a test body: introduce / fix a body-local type error (test fns have no callers)
    nondet c = TTESTS.oneOf()
    nondet e = Set(true, false).oneOf()
    all { tst.err.get(c) != e, tst' = commitT(tst, { ...tst, err: tst.err.set(c, e) }, Set(c), Set()) },
  }

  // ── (3d) actions ────────────────────────────────────────────────────────

  action delStep = any {
    nondet ds = del.present.powerset().exclude(Set(Set())).oneOf()
    val after = del.present.exclude(ds)
    val routes = ds.map(f => routeDel(del.present, after, f))
    val failClosed = routes.contains("")
    val wsSet = routes.exclude(Set(""))
    // workspace w's `cargo check` fails iff a remaining file of w depends on a deleted file
    def passes(w: str): bool = not(DDEPS.exists(p => after.contains(p._1) and ds.contains(p._2) and DWS.get(DPATH.get(p._1)) == w))
    val accept = (BUG_ROUTE_DELETED_VIA_AFTER or not(failClosed)) and wsSet.forall(w => passes(w))
    val trulyBroken = DDEPS.exists(p => after.contains(p._1) and ds.contains(p._2))
    del' = { ...del,
      present: if (accept) after else del.present,
      landedBroken: del.landedBroken or (accept and trulyBroken),
      dropped: del.dropped or (accept and failClosed),
      misrouted: del.misrouted or ds.exists(f => routeDel(del.present, after, f) != "" and routeDel(del.present, after, f) != DWS.get(DPATH.get(f))),
      deleteLanded: del.deleteLanded or (accept and not(trulyBroken)),
      brokenDeleteRejected: del.brokenDeleteRejected or (not(accept) and ds.contains("core.rs") and after.contains("util.rs")),
    },
    // restore every file (a revert commit)
    all { del.present != DFILES, del' = { ...del, present: DFILES } },
  }

  // ── (3c) actions ────────────────────────────────────────────────────────

  action wcStep = any {
    nondet c = ROOT_CONTENTS.oneOf()
    all { c != wc.rootC, wc' = { ...wc, rootC: c } },
    nondet c = AGENT_CONTENTS.oneOf()
    all { c != wc.agentC, wc' = { ...wc, agentC: c } },
    // route agent.rs (cache lookup, insert on miss) and validate a commit touching it
    nondet broken = Set(true, false).oneOf()
    val fresh = freshOwner(wc.rootC, wc.agentC)
    val routed = cachedOwner(wc)
    val hit = cacheHits(wc) != Set()
    // `cargo check` in workspace `routed` compiles agent.rs iff agent.rs truly belongs to it
    val accept = not(broken and fresh == routed)
    wc' = { ...wc,
      cache: if (hit) wc.cache else wc.cache.union(Set({ key: keyOf(wc), owner: fresh })),
      landedBroken: wc.landedBroken or (accept and broken),
      hitServed: wc.hitServed or hit,
      reroutedAfterEdit: wc.reroutedAfterEdit or (wc.cache.exists(e => e.owner != fresh) and routed == fresh),
    },
  }

  // ── (4) actions ─────────────────────────────────────────────────────────

  pure def blOutcome(b: Bl, after: (str, str) -> int, touched: Set[(str, str)], edit: str -> int, aBreaks: bool): Bl = {
      val tFiles = touched.map(l => l._1).union(BFILES.filter(f => edit.get(f) != 0))
      val impacted = if (tFiles.contains("a")) Set("b") else Set()   // b calls into a
      val scope = tFiles.union(impacted)
      val considered = diagsOf(after, edit, aBreaks).filter(d => scope.contains(d.file))
      val accept = considered.forall(d => suppressed(touched, d))
      val truth = considered.forall(d => preExisting(after, d))
      val cat =
        if (accept and considered.exists(d => d.code == "TS2307" and d.spec == WASM and d.file == "a")) "preexistingLanded"
        else if (not(accept) and considered.exists(d => d.file == "b" and d.spec == WASM)) "newWasmRejected"
        else if (not(accept) and touched.contains(("a", WASM)) and after.get(("a", WASM)) == 2) "editedImportRejected"
        else if (not(accept) and considered.exists(d => d.spec == "./legacy") and not(touched.contains(("c", "./legacy")))) "internalPreexistingRejected"
        else if (not(accept) and considered.exists(d => d.spec == "./gone")) "internalNotFoundRejected"
        else if (not(accept) and considered.exists(d => d.code == "TS2554")) "impactedCallRejected"
        else if (not(accept) and considered.exists(d => d.code == "TS2322")) "typeErrRejected"
        else if (accept) "otherLanded" else "otherRejected"
      { unsoundLanded: b.unsoundLanded or (accept and not(truth)), last: cat }
  }

  action blStep = any {
    // an arbitrary tx: any import-line contents, any touched superset of the changed lines,
    // any body edits, optionally breaking b's call into a
    nondet after = LINES.setOfMaps(Set(0, 1, 2)).oneOf()
    // (c.ts: only clean body edits; its line counts as touched only when changed — keeps TLC fast)
    nondet extra = LINES.filter(l => l._1 != "c").powerset().oneOf()
    nondet edit = BFILES.setOfMaps(Set(0, 1, 2)).filter(m => m.get("c") != 2).oneOf()
    nondet aBreaks = Set(true, false).oneOf()
    val touched = LINES.filter(l => after.get(l) != BASE_LINES.get(l)).union(extra)
    all {
      touched != Set() or BFILES.exists(f => edit.get(f) != 0),
      aBreaks implies edit.get("a") != 0,
      bl' = blOutcome(bl, after, touched, edit, aBreaks),
    },
    // the Worth case: a clean body edit of one file, no import line touched
    nondet f = BFILES.oneOf()
    bl' = blOutcome(bl, BASE_LINES, Set(), BFILES.mapBy(g => if (g == f) 1 else 0), false),
  }

  // ── (5) actions ─────────────────────────────────────────────────────────

  action empStep = any {
    // stage a symbol write (or re-create a deleted symbol)
    all { emp' = { ...emp, view: { ...emp.view, sv: if (emp.view.sv == -1) 0 else 1 - emp.view.sv },
                   staged: emp.staged.union(Set("write")) } },
    all { emp.view.sv != -1, emp' = { ...emp, view: { ...emp.view, sv: -1 }, staged: emp.staged.union(Set("delete")) } },
    all { not(emp.view.y), emp' = { ...emp, view: { ...emp.view, y: true }, staged: emp.staged.union(Set("ccreate")) } },
    all { emp.view.y, emp' = { ...emp, view: { ...emp.view, y: false }, staged: emp.staged.union(Set("cdelete")) } },
    all { emp' = { ...emp, view: { ...emp.view, imp: not(emp.view.imp) }, staged: emp.staged.union(Set("import")) } },
    // commit
    val rej = guardRejects(emp.staged)
    val cat =
      if (rej and emp.staged == Set()) "emptyRejected"
      else if (not(rej) and emp.staged == Set("import")) "importOnlyLanded"
      else if (not(rej) and emp.staged.intersect(Set("ccreate", "cdelete")) == emp.staged and emp.staged != Set()) "containerOnlyLanded"
      else if (not(rej) and emp.staged == Set("delete")) "deleteOnlyLanded"
      else if (rej) "otherRejected" else "otherLanded"
    emp' = { ...emp,
      main: if (rej) emp.main else emp.view,
      view: if (rej) emp.main else emp.view,
      staged: Set(),
      emptyLanded: emp.emptyLanded or (not(rej) and emp.staged == Set()),
      falseReject: emp.falseReject or (rej and emp.staged != Set()),
      last: cat },
    // abort
    all { emp.staged != Set(), emp' = { ...emp, view: emp.main, staged: Set() } },
  }

  // ── Step ────────────────────────────────────────────────────────────────

  action step = any {
    all { focus == "slice", slStep, pr' = pr, tst' = tst, del' = del, wc' = wc, bl' = bl, emp' = emp, focus' = focus },
    all { focus == "proj", prStep, sl' = sl, tst' = tst, del' = del, wc' = wc, bl' = bl, emp' = emp, focus' = focus },
    all { focus == "tests", tstStep, sl' = sl, pr' = pr, del' = del, wc' = wc, bl' = bl, emp' = emp, focus' = focus },
    all { focus == "delete", delStep, sl' = sl, pr' = pr, tst' = tst, wc' = wc, bl' = bl, emp' = emp, focus' = focus },
    all { focus == "wscache", wcStep, sl' = sl, pr' = pr, tst' = tst, del' = del, bl' = bl, emp' = emp, focus' = focus },
    all { focus == "baseline", blStep, sl' = sl, pr' = pr, tst' = tst, del' = del, wc' = wc, emp' = emp, focus' = focus },
    all { focus == "empty", empStep, sl' = sl, pr' = pr, tst' = tst, del' = del, wc' = wc, bl' = bl, focus' = focus },
  }

  // ── Properties ──────────────────────────────────────────────────────────

  val invMinimalSliceSound: bool = all {
    TCS.forall(tc => sliceErrors(sl.edges, sl.bad, tc) == fullErrors(sl.edges, sl.bad, tc)),
    not(sl.unsoundLanded),
  }
  val invOrderPreservingProjection: bool = {
    val p = project(importFile(pr.file))
    p == pr.file and resolves(p) == resolves(pr.file)
  }
  val invTestEdgesSound: bool = not(tst.impactedMismatch) and not(tst.testsSkipped) and not(tst.brokenLanded)
  val invDeletedFileRoutedSound: bool = not(del.landedBroken) and not(del.dropped) and not(del.misrouted)
  val invWorkspaceCacheCoherent: bool = cachedOwner(wc) == freshOwner(wc.rootC, wc.agentC) and not(wc.landedBroken)
  val invTestEdgesAndWorkspaceCacheSound: bool = invTestEdgesSound and invDeletedFileRoutedSound and invWorkspaceCacheCoherent
  val invBaselineDeltaSound: bool = not(bl.unsoundLanded)
  val invNoEmptyCommits: bool = not(emp.emptyLanded) and (emp.staged == Set() implies emp.view == emp.main)
  val invNonEmptyCommitAccepted: bool = not(emp.falseReject)

  val invAll: bool = all {
    invMinimalSliceSound,
    invOrderPreservingProjection,
    invTestEdgesSound,
    invDeletedFileRoutedSound,
    invWorkspaceCacheCoherent,
    invBaselineDeltaSound,
    invNoEmptyCommits,
    invNonEmptyCommitAccepted,
  }

  // ── Reachability witnesses (`quint run --invariant not(obs...)`) ────────

  val obsSliceSmallerLanded: bool = sl.smallLanded
  val obsDepOrderErrorCaught: bool = sl.depOrderCaught
  val obsTransitiveErrorCaught: bool = sl.hopCaught
  val obsSysPathOrderRoundTrips: bool = before(pr.file, "setup", "imp_pkg") and resolves(pr.file) and invOrderPreservingProjection
  val obsModOrderRoundTrips: bool = before(pr.file, "mod_b", "mod_a") and invOrderPreservingProjection
  val obsDocAttachedRoundTrips: bool = pr.file.indices().exists(i => pr.file[i] == "fn_f_doc") and
    pr.file.indices().exists(i => kindOf(pr.file[i]) == "import") and invOrderPreservingProjection
  val obsRenamedViaCrateName: bool = tst.renamedViaCrateName
  val obsRenamedViaCfgTestMod: bool = tst.renamedViaCfgMod
  val obsPartialRenameRejected: bool = tst.partialRejected
  val obsCfgTestModErrorRejected: bool = tst.xTestErrRejected
  val obsDeleteLanded: bool = del.deleteLanded
  val obsBrokenDeleteRejected: bool = del.brokenDeleteRejected
  val obsCacheHitServed: bool = wc.hitServed
  val obsReroutedAfterManifestEdit: bool = wc.reroutedAfterEdit
  val obsPreexistingWasmSuppressed: bool = bl.last == "preexistingLanded"
  val obsNewWasmImportRejected: bool = bl.last == "newWasmRejected"
  val obsEditedImportRejected: bool = bl.last == "editedImportRejected"
  val obsInternalNotFoundRejected: bool = bl.last == "internalNotFoundRejected"
  val obsInternalPreexistingRejected: bool = bl.last == "internalPreexistingRejected"
  val obsImpactedCallErrorRejected: bool = bl.last == "impactedCallRejected"
  val obsTypeErrorRejected: bool = bl.last == "typeErrRejected"
  val obsEmptyTxRejected: bool = emp.last == "emptyRejected"
  val obsImportOnlyLanded: bool = emp.last == "importOnlyLanded"
  val obsContainerOnlyLanded: bool = emp.last == "containerOnlyLanded"
  val obsDeleteOnlyLanded: bool = emp.last == "deleteOnlyLanded"
}

module fs_real {
  import fidelity_core(
    BUG_DROP_DEP_ORDER = false, BUG_ONE_HOP_SLICE = false, BUG_HOIST_IMPORTS = false,
    BUG_SORT_MOD_DECLS = false, BUG_DROP_DOC_COMMENTS = false, BUG_IGNORE_TESTS_CRATE_NAME = false,
    BUG_CFG_TEST_NOT_PROPAGATED = false, BUG_ROUTE_DELETED_VIA_AFTER = false, BUG_CACHE_KEY_PATH_ONLY = false,
    BUG_BASELINE_CODE_ONLY = false, BUG_BASELINE_IGNORE_TOUCHED = false, BUG_BASELINE_IGNORE_EXTERNAL = false,
    BUG_ALLOW_EMPTY_COMMIT = false, BUG_GUARD_PARTIAL_KINDS = false,
  ).*
}

module fs_bug_drop_dep_order {
  import fidelity_core(
    BUG_DROP_DEP_ORDER = true, BUG_ONE_HOP_SLICE = false, BUG_HOIST_IMPORTS = false,
    BUG_SORT_MOD_DECLS = false, BUG_DROP_DOC_COMMENTS = false, BUG_IGNORE_TESTS_CRATE_NAME = false,
    BUG_CFG_TEST_NOT_PROPAGATED = false, BUG_ROUTE_DELETED_VIA_AFTER = false, BUG_CACHE_KEY_PATH_ONLY = false,
    BUG_BASELINE_CODE_ONLY = false, BUG_BASELINE_IGNORE_TOUCHED = false, BUG_BASELINE_IGNORE_EXTERNAL = false,
    BUG_ALLOW_EMPTY_COMMIT = false, BUG_GUARD_PARTIAL_KINDS = false,
  ).*
}

module fs_bug_one_hop_slice {
  import fidelity_core(
    BUG_DROP_DEP_ORDER = false, BUG_ONE_HOP_SLICE = true, BUG_HOIST_IMPORTS = false,
    BUG_SORT_MOD_DECLS = false, BUG_DROP_DOC_COMMENTS = false, BUG_IGNORE_TESTS_CRATE_NAME = false,
    BUG_CFG_TEST_NOT_PROPAGATED = false, BUG_ROUTE_DELETED_VIA_AFTER = false, BUG_CACHE_KEY_PATH_ONLY = false,
    BUG_BASELINE_CODE_ONLY = false, BUG_BASELINE_IGNORE_TOUCHED = false, BUG_BASELINE_IGNORE_EXTERNAL = false,
    BUG_ALLOW_EMPTY_COMMIT = false, BUG_GUARD_PARTIAL_KINDS = false,
  ).*
}

module fs_bug_hoist_imports {
  import fidelity_core(
    BUG_DROP_DEP_ORDER = false, BUG_ONE_HOP_SLICE = false, BUG_HOIST_IMPORTS = true,
    BUG_SORT_MOD_DECLS = false, BUG_DROP_DOC_COMMENTS = false, BUG_IGNORE_TESTS_CRATE_NAME = false,
    BUG_CFG_TEST_NOT_PROPAGATED = false, BUG_ROUTE_DELETED_VIA_AFTER = false, BUG_CACHE_KEY_PATH_ONLY = false,
    BUG_BASELINE_CODE_ONLY = false, BUG_BASELINE_IGNORE_TOUCHED = false, BUG_BASELINE_IGNORE_EXTERNAL = false,
    BUG_ALLOW_EMPTY_COMMIT = false, BUG_GUARD_PARTIAL_KINDS = false,
  ).*
}

module fs_bug_sort_mod_decls {
  import fidelity_core(
    BUG_DROP_DEP_ORDER = false, BUG_ONE_HOP_SLICE = false, BUG_HOIST_IMPORTS = false,
    BUG_SORT_MOD_DECLS = true, BUG_DROP_DOC_COMMENTS = false, BUG_IGNORE_TESTS_CRATE_NAME = false,
    BUG_CFG_TEST_NOT_PROPAGATED = false, BUG_ROUTE_DELETED_VIA_AFTER = false, BUG_CACHE_KEY_PATH_ONLY = false,
    BUG_BASELINE_CODE_ONLY = false, BUG_BASELINE_IGNORE_TOUCHED = false, BUG_BASELINE_IGNORE_EXTERNAL = false,
    BUG_ALLOW_EMPTY_COMMIT = false, BUG_GUARD_PARTIAL_KINDS = false,
  ).*
}

module fs_bug_drop_doc_comments {
  import fidelity_core(
    BUG_DROP_DEP_ORDER = false, BUG_ONE_HOP_SLICE = false, BUG_HOIST_IMPORTS = false,
    BUG_SORT_MOD_DECLS = false, BUG_DROP_DOC_COMMENTS = true, BUG_IGNORE_TESTS_CRATE_NAME = false,
    BUG_CFG_TEST_NOT_PROPAGATED = false, BUG_ROUTE_DELETED_VIA_AFTER = false, BUG_CACHE_KEY_PATH_ONLY = false,
    BUG_BASELINE_CODE_ONLY = false, BUG_BASELINE_IGNORE_TOUCHED = false, BUG_BASELINE_IGNORE_EXTERNAL = false,
    BUG_ALLOW_EMPTY_COMMIT = false, BUG_GUARD_PARTIAL_KINDS = false,
  ).*
}

module fs_bug_ignore_tests_crate_name {
  import fidelity_core(
    BUG_DROP_DEP_ORDER = false, BUG_ONE_HOP_SLICE = false, BUG_HOIST_IMPORTS = false,
    BUG_SORT_MOD_DECLS = false, BUG_DROP_DOC_COMMENTS = false, BUG_IGNORE_TESTS_CRATE_NAME = true,
    BUG_CFG_TEST_NOT_PROPAGATED = false, BUG_ROUTE_DELETED_VIA_AFTER = false, BUG_CACHE_KEY_PATH_ONLY = false,
    BUG_BASELINE_CODE_ONLY = false, BUG_BASELINE_IGNORE_TOUCHED = false, BUG_BASELINE_IGNORE_EXTERNAL = false,
    BUG_ALLOW_EMPTY_COMMIT = false, BUG_GUARD_PARTIAL_KINDS = false,
  ).*
}

module fs_bug_cfg_test_not_propagated {
  import fidelity_core(
    BUG_DROP_DEP_ORDER = false, BUG_ONE_HOP_SLICE = false, BUG_HOIST_IMPORTS = false,
    BUG_SORT_MOD_DECLS = false, BUG_DROP_DOC_COMMENTS = false, BUG_IGNORE_TESTS_CRATE_NAME = false,
    BUG_CFG_TEST_NOT_PROPAGATED = true, BUG_ROUTE_DELETED_VIA_AFTER = false, BUG_CACHE_KEY_PATH_ONLY = false,
    BUG_BASELINE_CODE_ONLY = false, BUG_BASELINE_IGNORE_TOUCHED = false, BUG_BASELINE_IGNORE_EXTERNAL = false,
    BUG_ALLOW_EMPTY_COMMIT = false, BUG_GUARD_PARTIAL_KINDS = false,
  ).*
}

module fs_bug_route_deleted_via_after {
  import fidelity_core(
    BUG_DROP_DEP_ORDER = false, BUG_ONE_HOP_SLICE = false, BUG_HOIST_IMPORTS = false,
    BUG_SORT_MOD_DECLS = false, BUG_DROP_DOC_COMMENTS = false, BUG_IGNORE_TESTS_CRATE_NAME = false,
    BUG_CFG_TEST_NOT_PROPAGATED = false, BUG_ROUTE_DELETED_VIA_AFTER = true, BUG_CACHE_KEY_PATH_ONLY = false,
    BUG_BASELINE_CODE_ONLY = false, BUG_BASELINE_IGNORE_TOUCHED = false, BUG_BASELINE_IGNORE_EXTERNAL = false,
    BUG_ALLOW_EMPTY_COMMIT = false, BUG_GUARD_PARTIAL_KINDS = false,
  ).*
}

module fs_bug_cache_key_path_only {
  import fidelity_core(
    BUG_DROP_DEP_ORDER = false, BUG_ONE_HOP_SLICE = false, BUG_HOIST_IMPORTS = false,
    BUG_SORT_MOD_DECLS = false, BUG_DROP_DOC_COMMENTS = false, BUG_IGNORE_TESTS_CRATE_NAME = false,
    BUG_CFG_TEST_NOT_PROPAGATED = false, BUG_ROUTE_DELETED_VIA_AFTER = false, BUG_CACHE_KEY_PATH_ONLY = true,
    BUG_BASELINE_CODE_ONLY = false, BUG_BASELINE_IGNORE_TOUCHED = false, BUG_BASELINE_IGNORE_EXTERNAL = false,
    BUG_ALLOW_EMPTY_COMMIT = false, BUG_GUARD_PARTIAL_KINDS = false,
  ).*
}

module fs_bug_baseline_code_only {
  import fidelity_core(
    BUG_DROP_DEP_ORDER = false, BUG_ONE_HOP_SLICE = false, BUG_HOIST_IMPORTS = false,
    BUG_SORT_MOD_DECLS = false, BUG_DROP_DOC_COMMENTS = false, BUG_IGNORE_TESTS_CRATE_NAME = false,
    BUG_CFG_TEST_NOT_PROPAGATED = false, BUG_ROUTE_DELETED_VIA_AFTER = false, BUG_CACHE_KEY_PATH_ONLY = false,
    BUG_BASELINE_CODE_ONLY = true, BUG_BASELINE_IGNORE_TOUCHED = false, BUG_BASELINE_IGNORE_EXTERNAL = false,
    BUG_ALLOW_EMPTY_COMMIT = false, BUG_GUARD_PARTIAL_KINDS = false,
  ).*
}

module fs_bug_baseline_ignore_touched {
  import fidelity_core(
    BUG_DROP_DEP_ORDER = false, BUG_ONE_HOP_SLICE = false, BUG_HOIST_IMPORTS = false,
    BUG_SORT_MOD_DECLS = false, BUG_DROP_DOC_COMMENTS = false, BUG_IGNORE_TESTS_CRATE_NAME = false,
    BUG_CFG_TEST_NOT_PROPAGATED = false, BUG_ROUTE_DELETED_VIA_AFTER = false, BUG_CACHE_KEY_PATH_ONLY = false,
    BUG_BASELINE_CODE_ONLY = false, BUG_BASELINE_IGNORE_TOUCHED = true, BUG_BASELINE_IGNORE_EXTERNAL = false,
    BUG_ALLOW_EMPTY_COMMIT = false, BUG_GUARD_PARTIAL_KINDS = false,
  ).*
}

module fs_bug_baseline_ignore_external {
  import fidelity_core(
    BUG_DROP_DEP_ORDER = false, BUG_ONE_HOP_SLICE = false, BUG_HOIST_IMPORTS = false,
    BUG_SORT_MOD_DECLS = false, BUG_DROP_DOC_COMMENTS = false, BUG_IGNORE_TESTS_CRATE_NAME = false,
    BUG_CFG_TEST_NOT_PROPAGATED = false, BUG_ROUTE_DELETED_VIA_AFTER = false, BUG_CACHE_KEY_PATH_ONLY = false,
    BUG_BASELINE_CODE_ONLY = false, BUG_BASELINE_IGNORE_TOUCHED = false, BUG_BASELINE_IGNORE_EXTERNAL = true,
    BUG_ALLOW_EMPTY_COMMIT = false, BUG_GUARD_PARTIAL_KINDS = false,
  ).*
}

module fs_bug_allow_empty_commit {
  import fidelity_core(
    BUG_DROP_DEP_ORDER = false, BUG_ONE_HOP_SLICE = false, BUG_HOIST_IMPORTS = false,
    BUG_SORT_MOD_DECLS = false, BUG_DROP_DOC_COMMENTS = false, BUG_IGNORE_TESTS_CRATE_NAME = false,
    BUG_CFG_TEST_NOT_PROPAGATED = false, BUG_ROUTE_DELETED_VIA_AFTER = false, BUG_CACHE_KEY_PATH_ONLY = false,
    BUG_BASELINE_CODE_ONLY = false, BUG_BASELINE_IGNORE_TOUCHED = false, BUG_BASELINE_IGNORE_EXTERNAL = false,
    BUG_ALLOW_EMPTY_COMMIT = true, BUG_GUARD_PARTIAL_KINDS = false,
  ).*
}

module fs_bug_guard_partial_kinds {
  import fidelity_core(
    BUG_DROP_DEP_ORDER = false, BUG_ONE_HOP_SLICE = false, BUG_HOIST_IMPORTS = false,
    BUG_SORT_MOD_DECLS = false, BUG_DROP_DOC_COMMENTS = false, BUG_IGNORE_TESTS_CRATE_NAME = false,
    BUG_CFG_TEST_NOT_PROPAGATED = false, BUG_ROUTE_DELETED_VIA_AFTER = false, BUG_CACHE_KEY_PATH_ONLY = false,
    BUG_BASELINE_CODE_ONLY = false, BUG_BASELINE_IGNORE_TOUCHED = false, BUG_BASELINE_IGNORE_EXTERNAL = false,
    BUG_ALLOW_EMPTY_COMMIT = false, BUG_GUARD_PARTIAL_KINDS = true,
  ).*
}

// #334: outside targets and the complete change set, projection is inherited
// from the imported base. The LSP overlays files but cannot hide disk files.
module delta_validation_core {
  const BUG_TRUST_DIRTY: bool

  pure val paths = Set("target.ts", "dependency.ts", "unmodified.ts", "tsconfig.json")
  pure val absent = -1
  pure val imported = paths.mapBy(_ => 0)
  type Inputs = {
    checkoutSha: int,
    worktreeClean: bool,
    baseSnapshot: str -> int,
    checkout: str -> int,
    snapshot: str -> int,
    changed: Set[str],
  }

  var input: Inputs
  var validated: bool

  def deletedOnDisk =
    paths.exclude(Set("tsconfig.json")).exists(p =>
      input.baseSnapshot.get(p) != absent and input.snapshot.get(p) == absent and
        input.checkout.get(p) != absent)

  def baseMatchesCheckout =
    input.checkoutSha == 0 and input.worktreeClean and input.baseSnapshot == imported

  def useDelta =
    input.checkoutSha == 0 and (input.worktreeClean or BUG_TRUST_DIRTY) and
      input.baseSnapshot == imported and not(input.changed.contains("tsconfig.json")) and
      not(deletedOnDisk)

  def effectiveSources =
    if (useDelta) paths.mapBy(p =>
      if (input.changed.union(Set("target.ts")).contains(p) and input.snapshot.get(p) != absent)
        input.snapshot.get(p) else input.checkout.get(p))
    else input.snapshot

  action init = {
    nondet checkoutSha = Set(0, 1).oneOf()
    nondet worktreeClean = Bool.oneOf()
    nondet baseExact = Bool.oneOf()
    nondet changed = paths.powerset().oneOf()
    nondet dependency = Set(absent, 1).oneOf()
    val snapshotBase = imported.set("unmodified.ts", if (baseExact) 0 else 3)
    all {
      input' = {
        checkoutSha: checkoutSha,
        worktreeClean: worktreeClean,
        baseSnapshot: snapshotBase,
        checkout: imported.set("unmodified.ts", if (checkoutSha == 0 and worktreeClean) 0 else 2),
        snapshot: paths.mapBy(p =>
          if (not(changed.contains(p))) snapshotBase.get(p)
          else if (p == "dependency.ts") dependency
          else 1),
        changed: changed,
      },
      validated' = false,
    }
  }

  action step = all {
    not(validated),
    validated' = true,
    input' = input,
  }

  val invDeltaSourcesExact = not(validated) or effectiveSources == input.snapshot
  val invDeltaFailsClosed = not(validated) or not(useDelta) or
    (baseMatchesCheckout and not(input.changed.contains("tsconfig.json")) and not(deletedOnDisk))
}

module delta_validation_real {
  import delta_validation_core(BUG_TRUST_DIRTY = false).*
}

module delta_validation_bug_trust_dirty {
  import delta_validation_core(BUG_TRUST_DIRTY = true).*
}
