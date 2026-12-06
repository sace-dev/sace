// -*- mode: Bluespec; -*-
// Model 40: Content-addressed test result cache soundness & post-rebase gating.
module test_cache {
  const BUG_OMIT_TRANSITIVE_DEP: bool  const BUG_OMIT_GLOBAL_ROOT: bool  const BUG_CACHE_FAILURE: bool
  const BUG_SKIP_NOCACHE: bool  const BUG_OMIT_ENV_OR_TOOLCHAIN: bool  const BUG_IGNORE_UNRESOLVED: bool
  pure val PKG_ROOT = 0  pure val PKG_A = 1  pure val PKG_B = 2  pure val PKG_C = 3  pure val PKG_D = 4
  pure val ALL_PKGS: Set[int] = Set(0, 1, 2, 3, 4)  pure val GLOBAL_ROOTS: Set[int] = Set(0)
  pure val DEPS: int -> Set[int] = Map(0 -> Set(), 1 -> Set(2), 2 -> Set(3), 3 -> Set(), 4 -> Set())
  pure val TARGETS: Set[Set[int]] = Set(Set(PKG_A), Set())  pure val ZERO_VERS: int -> int = ALL_PKGS.mapBy(_ => 0)
  pure val TX_ID = 1  pure val MAX_COMMITS = 1  pure val MAX_RUNS = 2

  type ExecCtx = { cmd: int, argv: int, env_fp: int, toolchain_ver: int, checkout_clean: bool, no_cache: bool, suite_cacheable: bool }
  type Inputs = { target: Set[int], cmd: int, argv: int, env_fp: int, toolchain_ver: int, closureVers: int -> int }
  type CacheEntry = { passed: bool, timed_out: bool, originInputs: Inputs, originVers: int -> int }
  type ExecRecord = { inputs: Inputs, passed: bool, timed_out: bool, eligible: bool }
  type HitRecord = { valid: bool, ctx: ExecCtx, inputs: Inputs, entry: CacheEntry, afterRebase: bool, touched: Set[int], trueClosure: Set[int], snapVers: int -> int }
  type CommitRecord = { valid: bool, inputs: Inputs, wasRebased: bool, touched: Set[int], trueClosure: Set[int], usedHit: bool, gatePassed: bool, gateTimedOut: bool }
  type TxState = { open: bool, target: Set[int], baseVers: int -> int, ctx: ExecCtx, rebased: bool, touched: Set[int], gatePassed: bool, gateTimedOut: bool, fromHit: bool }

  pure val CTX_BASE: ExecCtx = { cmd: 0, argv: 0, env_fp: 0, toolchain_ver: 0, checkout_clean: true, no_cache: false, suite_cacheable: true }
  pure val CONTEXTS: Set[ExecCtx] = Set(CTX_BASE, { ...CTX_BASE, argv: 1 }, { ...CTX_BASE, env_fp: 1 }, { ...CTX_BASE, toolchain_ver: 1 },
    { ...CTX_BASE, checkout_clean: false }, { ...CTX_BASE, no_cache: true }, { ...CTX_BASE, suite_cacheable: false })
  pure val EMPTY_KEY: Inputs = { target: Set(), cmd: -1, argv: -1, env_fp: -1, toolchain_ver: -1, closureVers: Map() }
  pure val EMPTY_ENTRY: CacheEntry = { passed: false, timed_out: false, originInputs: EMPTY_KEY, originVers: ZERO_VERS }
  pure val NO_HIT: HitRecord = { valid: false, ctx: CTX_BASE, inputs: EMPTY_KEY, entry: EMPTY_ENTRY, afterRebase: false, touched: Set(), trueClosure: Set(), snapVers: ZERO_VERS }
  pure val NO_COMMIT: CommitRecord = { valid: false, inputs: EMPTY_KEY, wasRebased: false, touched: Set(), trueClosure: Set(), usedHit: false, gatePassed: false, gateTimedOut: false }

  pure def expandOnce(s: Set[int], d: int -> Set[int]): Set[int] = s.union(s.fold(Set(), (acc, p) => acc.union(d.get(p))))
  pure def transitiveClosure(t: Set[int], d: int -> Set[int]): Set[int] = expandOnce(expandOnce(expandOnce(expandOnce(t, d), d), d), d)
  pure def effectiveClosure(t: Set[int], d: int -> Set[int], unres: Set[int]): Set[int] = {
    val tc = transitiveClosure(t, d)
    if (t.size() == 0 or tc.intersect(unres).size() > 0) ALL_PKGS else tc.union(GLOBAL_ROOTS)
  }
  pure def keyClosure(t: Set[int], d: int -> Set[int], unres: Set[int]): Set[int] = {
    val tc = if (BUG_OMIT_TRANSITIVE_DEP) t else transitiveClosure(t, d)
    if (t.size() == 0 or (not(BUG_IGNORE_UNRESOLVED) and tc.intersect(unres).size() > 0)) ALL_PKGS
    else if (BUG_OMIT_GLOBAL_ROOT) tc else tc.union(GLOBAL_ROOTS)
  }
  pure def effectiveInputs(t: Set[int], c: ExecCtx, v: int -> int, d: int -> Set[int], u: Set[int]): Inputs =
    { target: t, cmd: c.cmd, argv: c.argv, env_fp: c.env_fp, toolchain_ver: c.toolchain_ver, closureVers: effectiveClosure(t, d, u).mapBy(p => v.get(p)) }
  pure def cacheKey(t: Set[int], c: ExecCtx, v: int -> int, d: int -> Set[int], u: Set[int]): Inputs =
    { target: t, cmd: c.cmd, argv: if (BUG_OMIT_ENV_OR_TOOLCHAIN) 0 else c.argv, env_fp: if (BUG_OMIT_ENV_OR_TOOLCHAIN) 0 else c.env_fp,
      toolchain_ver: if (BUG_OMIT_ENV_OR_TOOLCHAIN) 0 else c.toolchain_ver, closureVers: keyClosure(t, d, u).mapBy(p => v.get(p)) }
  pure def oraclePasses(inp: Inputs): bool = inp.argv == 0 and inp.env_fp == 0 and inp.toolchain_ver == 0 and
    inp.closureVers.keys().forall(p => (p == PKG_A or p == PKG_D) or inp.closureVers.get(p) == 0)
  pure def trueEligible(c: ExecCtx): bool = c.checkout_clean and c.suite_cacheable and not(c.no_cache)
  pure def lookupAllowed(c: ExecCtx): bool = c.checkout_clean and c.suite_cacheable and (BUG_SKIP_NOCACHE or not(c.no_cache))
  pure def storeAllowed(passed: bool, timedOut: bool, c: ExecCtx): bool = (BUG_CACHE_FAILURE or (passed and not(timedOut))) and lookupAllowed(c)

  var headVers: int -> int  var deps: int -> Set[int]  var unresolved: Set[int]
  var tx: TxState  var tx_gate: int -> Inputs  var executed: Set[ExecRecord]
  var cache: Inputs -> CacheEntry  var lastHit: HitRecord  var lastCommit: CommitRecord
  var meta: { commits: int, runs: int, closureMiss: bool, unresMiss: bool }

  action init = all {
    headVers' = ZERO_VERS, deps' = DEPS, unresolved' = Set(),
    tx' = { open: false, target: Set(PKG_A), baseVers: ZERO_VERS, ctx: CTX_BASE, rebased: false, touched: Set(), gatePassed: false, gateTimedOut: false, fromHit: false },
    tx_gate' = Map(TX_ID -> EMPTY_KEY), executed' = Set(), cache' = Map(), lastHit' = NO_HIT, lastCommit' = NO_COMMIT,
    meta' = { commits: 0, runs: 0, closureMiss: false, unresMiss: false },
  }
  action openTx(target: Set[int]): bool = all {
    not(tx.open), not(lastCommit.valid),
    tx' = { open: true, target: target, baseVers: headVers, ctx: CTX_BASE, rebased: false, touched: Set(), gatePassed: false, gateTimedOut: false, fromHit: false },
    tx_gate' = Map(TX_ID -> EMPTY_KEY), headVers' = headVers, deps' = deps, unresolved' = unresolved,
    executed' = executed, cache' = cache, lastHit' = lastHit, lastCommit' = lastCommit, meta' = meta,
  }
  action concurrentCommit(p: int): bool = all {
    tx.open, meta.runs > 0, meta.commits < MAX_COMMITS, headVers.get(p) == 0,
    headVers' = headVers.set(p, 1), meta' = { ...meta, commits: meta.commits + 1 },
    deps' = deps, unresolved' = unresolved, tx' = tx, tx_gate' = tx_gate, executed' = executed, cache' = cache, lastHit' = lastHit, lastCommit' = lastCommit,
  }
  action markUnresolved: bool = all {
    tx.open, meta.runs == 0, not(unresolved.contains(PKG_C)), unresolved' = unresolved.union(Set(PKG_C)),
    headVers' = headVers, deps' = deps, tx' = tx, tx_gate' = tx_gate, executed' = executed, cache' = cache, lastHit' = lastHit, lastCommit' = lastCommit, meta' = meta,
  }
  action rebaseTx: bool = all {
    tx.open, tx.baseVers != headVers,
    tx' = { ...tx, baseVers: headVers, rebased: true, touched: tx.touched.union(ALL_PKGS.filter(p => tx.baseVers.get(p) != headVers.get(p))) },
    headVers' = headVers, deps' = deps, unresolved' = unresolved, tx_gate' = tx_gate, executed' = executed, cache' = cache, lastHit' = lastHit, lastCommit' = lastCommit, meta' = meta,
  }
  action runTest(ctx: ExecCtx, timedOut: bool): bool = {
    val key = cacheKey(tx.target, ctx, tx.baseVers, deps, unresolved)
    val inp = effectiveInputs(tx.target, ctx, tx.baseVers, deps, unresolved)
    val ec = effectiveClosure(tx.target, deps, unresolved)
    val isHit = lookupAllowed(ctx) and cache.keys().contains(key)
    val oracle = oraclePasses(inp)
    val passed = oracle and not(timedOut)
    val okGate = if (isHit) BUG_CACHE_FAILURE or (cache.get(key).passed and not(cache.get(key).timed_out)) else BUG_CACHE_FAILURE or (passed and not(timedOut))
    all {
      tx.open, meta.runs < MAX_RUNS,
      timedOut implies (not(isHit) and oracle and trueEligible(ctx)),
      tx' = { ...tx, ctx: ctx, fromHit: isHit, gatePassed: if (isHit) cache.get(key).passed else passed, gateTimedOut: if (isHit) cache.get(key).timed_out else timedOut },
      tx_gate' = tx_gate.set(TX_ID, if (okGate) key else EMPTY_KEY),
      lastHit' = if (isHit) { valid: true, ctx: ctx, inputs: inp, entry: cache.get(key), afterRebase: tx.rebased, touched: tx.touched, trueClosure: ec, snapVers: tx.baseVers } else lastHit,
      executed' = if (isHit) executed else executed.union(Set({ inputs: inp, passed: passed, timed_out: timedOut, eligible: trueEligible(ctx) })),
      cache' = if (not(isHit) and storeAllowed(passed, timedOut, ctx)) cache.put(key, { passed: passed, timed_out: timedOut, originInputs: inp, originVers: tx.baseVers }) else cache,
      meta' = { ...meta, runs: meta.runs + 1, closureMiss: meta.closureMiss or (not(isHit) and tx.rebased and tx.touched.intersect(ec).size() > 0),
        unresMiss: meta.unresMiss or (not(isHit) and tx.rebased and tx.target == Set(PKG_A) and unresolved.contains(PKG_C) and tx.touched == Set(PKG_D)) },
      headVers' = headVers, deps' = deps, unresolved' = unresolved, lastCommit' = lastCommit,
    }
  }
  action commitTx: bool = {
    val curKey = cacheKey(tx.target, tx.ctx, tx.baseVers, deps, unresolved)
    val curInp = effectiveInputs(tx.target, tx.ctx, tx.baseVers, deps, unresolved)
    all {
      tx.open, tx.baseVers == headVers, tx_gate.get(TX_ID) != EMPTY_KEY, tx_gate.get(TX_ID) == curKey,
      tx' = { ...tx, open: false, gatePassed: false, gateTimedOut: false, fromHit: false },
      tx_gate' = tx_gate.set(TX_ID, EMPTY_KEY),
      lastCommit' = { valid: true, inputs: curInp, wasRebased: tx.rebased, touched: tx.touched,
        trueClosure: effectiveClosure(tx.target, deps, unresolved), usedHit: tx.fromHit, gatePassed: tx.gatePassed, gateTimedOut: tx.gateTimedOut },
      headVers' = headVers, deps' = deps, unresolved' = unresolved, executed' = executed, cache' = cache, lastHit' = lastHit, meta' = meta,
    }
  }
  action step = {
    nondet target = TARGETS.oneOf()  nondet p = ALL_PKGS.oneOf()
    nondet ctx = CONTEXTS.oneOf()    nondet timedOut = Set(false, true).oneOf()
    any { openTx(target), concurrentCommit(p), markUnresolved, rebaseTx, runTest(ctx, timedOut), commitTx }
  }
  val NoUnsoundCacheHit = lastHit.valid implies (trueEligible(lastHit.ctx) and lastHit.entry.passed and not(lastHit.entry.timed_out) and
    oraclePasses(lastHit.inputs) and executed.exists(r => r.passed and not(r.timed_out) and r.eligible and r.inputs == lastHit.inputs))
  val NoCachedFailure = and {
    cache.keys().forall(k => cache.get(k).passed and not(cache.get(k).timed_out) and
      executed.exists(r => r.passed and not(r.timed_out) and r.eligible and r.inputs == cache.get(k).originInputs)),
    (tx_gate.get(TX_ID) != EMPTY_KEY) implies (tx.gatePassed and not(tx.gateTimedOut)),
    lastCommit.valid implies (lastCommit.gatePassed and not(lastCommit.gateTimedOut)),
  }
  val RebasePreservesSoundness = and {
    (lastHit.valid and lastHit.afterRebase and lastHit.touched.intersect(lastHit.trueClosure).size() > 0) implies
      lastHit.trueClosure.forall(p => lastHit.entry.originVers.get(p) == lastHit.snapVers.get(p)),
    lastCommit.valid implies executed.exists(r => r.passed and not(r.timed_out) and r.inputs == lastCommit.inputs),
  }
  val invAll = and { NoUnsoundCacheHit, NoCachedFailure, RebasePreservesSoundness }
  val obsPostRebaseDisjointHit = lastHit.valid and lastHit.afterRebase and lastHit.touched == Set(PKG_D) and lastHit.touched.intersect(lastHit.trueClosure).size() == 0
  val obsPostRebaseDisjointCommit = lastCommit.valid and lastCommit.wasRebased and lastCommit.usedHit and lastCommit.touched == Set(PKG_D)
  val obsPostRebaseClosureMiss = meta.closureMiss
  val obsPostRebaseClosureReexecCommit = lastCommit.valid and lastCommit.wasRebased and not(lastCommit.usedHit) and lastCommit.touched.intersect(lastCommit.trueClosure).size() > 0
  val obsUnresolvedFallbackMiss = meta.unresMiss
}
module test_cache_real { import test_cache(BUG_OMIT_TRANSITIVE_DEP=false, BUG_OMIT_GLOBAL_ROOT=false, BUG_CACHE_FAILURE=false, BUG_SKIP_NOCACHE=false, BUG_OMIT_ENV_OR_TOOLCHAIN=false, BUG_IGNORE_UNRESOLVED=false).* }
module test_cache_bug_omit_transitive_dep { import test_cache(BUG_OMIT_TRANSITIVE_DEP=true, BUG_OMIT_GLOBAL_ROOT=false, BUG_CACHE_FAILURE=false, BUG_SKIP_NOCACHE=false, BUG_OMIT_ENV_OR_TOOLCHAIN=false, BUG_IGNORE_UNRESOLVED=false).* }
module test_cache_bug_omit_global_root { import test_cache(BUG_OMIT_TRANSITIVE_DEP=false, BUG_OMIT_GLOBAL_ROOT=true, BUG_CACHE_FAILURE=false, BUG_SKIP_NOCACHE=false, BUG_OMIT_ENV_OR_TOOLCHAIN=false, BUG_IGNORE_UNRESOLVED=false).* }
module test_cache_bug_cache_failure { import test_cache(BUG_OMIT_TRANSITIVE_DEP=false, BUG_OMIT_GLOBAL_ROOT=false, BUG_CACHE_FAILURE=true, BUG_SKIP_NOCACHE=false, BUG_OMIT_ENV_OR_TOOLCHAIN=false, BUG_IGNORE_UNRESOLVED=false).* }
module test_cache_bug_skip_nocache { import test_cache(BUG_OMIT_TRANSITIVE_DEP=false, BUG_OMIT_GLOBAL_ROOT=false, BUG_CACHE_FAILURE=false, BUG_SKIP_NOCACHE=true, BUG_OMIT_ENV_OR_TOOLCHAIN=false, BUG_IGNORE_UNRESOLVED=false).* }
module test_cache_bug_cache_failure_or_skip_nocache { import test_cache(BUG_OMIT_TRANSITIVE_DEP=false, BUG_OMIT_GLOBAL_ROOT=false, BUG_CACHE_FAILURE=true, BUG_SKIP_NOCACHE=true, BUG_OMIT_ENV_OR_TOOLCHAIN=false, BUG_IGNORE_UNRESOLVED=false).* }
module test_cache_bug_omit_env_or_toolchain { import test_cache(BUG_OMIT_TRANSITIVE_DEP=false, BUG_OMIT_GLOBAL_ROOT=false, BUG_CACHE_FAILURE=false, BUG_SKIP_NOCACHE=false, BUG_OMIT_ENV_OR_TOOLCHAIN=true, BUG_IGNORE_UNRESOLVED=false).* }
module test_cache_bug_ignore_unresolved { import test_cache(BUG_OMIT_TRANSITIVE_DEP=false, BUG_OMIT_GLOBAL_ROOT=false, BUG_CACHE_FAILURE=false, BUG_SKIP_NOCACHE=false, BUG_OMIT_ENV_OR_TOOLCHAIN=false, BUG_IGNORE_UNRESOLVED=true).* }
