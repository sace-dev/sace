// -*- mode: Bluespec; -*-
// Model 40c: Single-flight coalescing, per-target batch split & L2 read-only fork boundary.
module test_cache_scale {
  const BUG_COALESCE_NOCACHE: bool  const BUG_FORK_WRITES_L2: bool
  const BUG_ACCEPT_POISONED_L2: bool  const BUG_SPLIT_SKIPS_MISS: bool
  pure val ROLE_TRUSTED = 0  pure val ROLE_FORK = 1
  pure val AGENT_TRUSTED = 1  pure val AGENT_FORK = 2
  pure val AGENTS: Set[int] = Set(AGENT_TRUSTED, AGENT_FORK)
  pure val TARGETS: Set[int] = Set(1, 2)  pure val MAX_OPS = 3
  type CacheEntry = { passed: bool }
  type Flight = { leader: int, eligible: bool }
  type Waiter = { agent: int, no_cache: bool }
  type SplitRecord = { valid: bool, validHits: Set[int], executedPassed: Set[int] }
  type ObsFlags = { coalescedHit: bool, forkL2ReadHit: bool, partialSplitHit: bool, leaderAbortWokeWaiters: bool }

  pure def roleOf(agent: int): int = if (agent == AGENT_TRUSTED) ROLE_TRUSTED else ROLE_FORK
  pure def isReadOnly(agent: int): bool = roleOf(agent) == ROLE_FORK
  pure def rmCache(m: int -> CacheEntry, k: int): int -> CacheEntry = m.keys().exclude(Set(k)).mapBy(x => m.get(x))
  pure def rmFlight(m: int -> Flight, k: int): int -> Flight = m.keys().exclude(Set(k)).mapBy(x => m.get(x))
  pure def rmWaiters(m: int -> Set[Waiter], k: int): int -> Set[Waiter] = m.keys().exclude(Set(k)).mapBy(x => m.get(x))
  pure def putPassed(m: int -> CacheEntry, ks: Set[int]): int -> CacheEntry =
    m.keys().union(ks).mapBy(x => if (ks.contains(x)) { passed: true } else m.get(x))

  var l1: int -> CacheEntry  var l2: int -> CacheEntry
  var inFlight: int -> Flight  var waiters: int -> Set[Waiter]
  var l2WritesByFork: int  var coalescedNoCache: bool
  var poisonedL2Hit: bool  var lastSplit: SplitRecord  var ops: int  var obs: ObsFlags

  action init = all {
    l1' = Map(), l2' = Map(), inFlight' = Map(), waiters' = Map(), l2WritesByFork' = 0,
    coalescedNoCache' = false, poisonedL2Hit' = false,
    lastSplit' = { valid: false, validHits: Set(), executedPassed: Set() }, ops' = 0,
    obs' = { coalescedHit: false, forkL2ReadHit: false, partialSplitHit: false, leaderAbortWokeWaiters: false },
  }
  action startFlight(agent: int, k: int, no_cache: bool): bool = all {
    ops < MAX_OPS, not(inFlight.keys().contains(k)), not(l1.keys().contains(k)),
    inFlight' = inFlight.put(k, { leader: agent, eligible: not(no_cache) }),
    waiters' = waiters.put(k, Set()), ops' = ops + 1,
    l1' = l1, l2' = l2, l2WritesByFork' = l2WritesByFork, coalescedNoCache' = coalescedNoCache,
    poisonedL2Hit' = poisonedL2Hit, lastSplit' = lastSplit, obs' = obs,
  }
  action joinFlight(agent: int, k: int, no_cache: bool): bool = {
    val fl = inFlight.get(k)
    val canJoin = if (BUG_COALESCE_NOCACHE) fl.eligible else (fl.eligible and not(no_cache))
    all {
      ops < MAX_OPS, inFlight.keys().contains(k), fl.leader != agent,
      not(waiters.get(k).exists(w => w.agent == agent)), canJoin,
      waiters' = waiters.set(k, waiters.get(k).union(Set({ agent: agent, no_cache: no_cache }))),
      coalescedNoCache' = (coalescedNoCache or no_cache or not(fl.eligible)), ops' = ops + 1,
      l1' = l1, l2' = l2, inFlight' = inFlight, l2WritesByFork' = l2WritesByFork,
      poisonedL2Hit' = poisonedL2Hit, lastSplit' = lastSplit, obs' = obs,
    }
  }
  action finishFlightPass(k: int): bool = {
    val fl = inFlight.get(k)
    val ws = waiters.get(k)
    val writeL2 = fl.eligible and (not(isReadOnly(fl.leader)) or BUG_FORK_WRITES_L2)
    all {
      inFlight.keys().contains(k), inFlight' = rmFlight(inFlight, k), waiters' = rmWaiters(waiters, k),
      l1' = if (fl.eligible) l1.put(k, { passed: true }) else l1,
      l2' = if (writeL2) l2.put(k, { passed: true }) else l2,
      l2WritesByFork' = if (writeL2 and isReadOnly(fl.leader)) l2WritesByFork + 1 else l2WritesByFork,
      coalescedNoCache' = (coalescedNoCache or ws.exists(w => w.no_cache or not(fl.eligible))),
      obs' = { ...obs, coalescedHit: obs.coalescedHit or (fl.eligible and ws.size() > 0 and ws.forall(w => not(w.no_cache))) },
      poisonedL2Hit' = poisonedL2Hit, lastSplit' = lastSplit, ops' = ops,
    }
  }
  action finishFlightAbort(k: int): bool = {
    val ws = waiters.get(k)
    all {
      inFlight.keys().contains(k), inFlight' = rmFlight(inFlight, k), waiters' = rmWaiters(waiters, k),
      obs' = { ...obs, leaderAbortWokeWaiters: obs.leaderAbortWokeWaiters or (ws.size() > 0) },
      l1' = l1, l2' = l2, l2WritesByFork' = l2WritesByFork, coalescedNoCache' = coalescedNoCache,
      poisonedL2Hit' = poisonedL2Hit, lastSplit' = lastSplit, ops' = ops,
    }
  }
  action poisonL2(k: int): bool = all {
    ops < MAX_OPS, not(l2.keys().contains(k)), l2' = l2.put(k, { passed: false }), ops' = ops + 1,
    l1' = l1, inFlight' = inFlight, waiters' = waiters, l2WritesByFork' = l2WritesByFork,
    coalescedNoCache' = coalescedNoCache, poisonedL2Hit' = poisonedL2Hit, lastSplit' = lastSplit, obs' = obs,
  }
  action evictL1(k: int): bool = all {
    ops < MAX_OPS, l1.keys().contains(k), not(inFlight.keys().contains(k)),
    l1' = rmCache(l1, k), ops' = ops + 1, l2' = l2, inFlight' = inFlight, waiters' = waiters,
    l2WritesByFork' = l2WritesByFork, coalescedNoCache' = coalescedNoCache,
    poisonedL2Hit' = poisonedL2Hit, lastSplit' = lastSplit, obs' = obs,
  }
  action readL2(agent: int, k: int): bool = {
    val entry = l2.get(k)
    val accepted = if (BUG_ACCEPT_POISONED_L2) true else entry.passed
    all {
      ops < MAX_OPS, not(l1.keys().contains(k)), not(inFlight.keys().contains(k)), l2.keys().contains(k),
      l1' = if (accepted) l1.put(k, entry) else l1,
      poisonedL2Hit' = (poisonedL2Hit or (accepted and not(entry.passed))),
      obs' = { ...obs, forkL2ReadHit: obs.forkL2ReadHit or (accepted and entry.passed and isReadOnly(agent)) },
      ops' = ops + 1, l2' = l2, inFlight' = inFlight, waiters' = waiters, l2WritesByFork' = l2WritesByFork,
      coalescedNoCache' = coalescedNoCache, lastSplit' = lastSplit,
    }
  }
  action runSplitBatch(agent: int, missPassed: bool): bool = {
    val hits = TARGETS.filter(t => (l1.keys().contains(t) and l1.get(t).passed) or
      (not(l1.keys().contains(t)) and l2.keys().contains(t) and l2.get(t).passed))
    val misses = TARGETS.exclude(hits)
    val execTargets = if (BUG_SPLIT_SKIPS_MISS) Set() else misses
    val ok = (misses.size() == 0) or missPassed
    val writeL2 = ok and (execTargets.size() > 0) and (not(isReadOnly(agent)) or BUG_FORK_WRITES_L2)
    all {
      ops < MAX_OPS, inFlight.keys().size() == 0, (misses.size() > 0) or missPassed,
      l1' = if (ok) putPassed(l1, hits.union(execTargets)) else l1,
      l2' = if (writeL2) putPassed(l2, execTargets) else l2,
      l2WritesByFork' = if (writeL2 and isReadOnly(agent)) l2WritesByFork + 1 else l2WritesByFork,
      lastSplit' = if (ok) { valid: true, validHits: hits, executedPassed: execTargets } else lastSplit,
      obs' = { ...obs, partialSplitHit: obs.partialSplitHit or (ok and hits.size() > 0 and misses.size() > 0 and execTargets == misses) },
      ops' = ops + 1, inFlight' = inFlight, waiters' = waiters, coalescedNoCache' = coalescedNoCache,
      poisonedL2Hit' = poisonedL2Hit,
    }
  }
  action step = {
    nondet agent = AGENTS.oneOf()  nondet k = TARGETS.oneOf()  nondet flag = Set(false, true).oneOf()
    any { startFlight(agent, k, flag), joinFlight(agent, k, flag), finishFlightPass(k), finishFlightAbort(k),
          poisonL2(k), evictL1(k), readL2(agent, k), runSplitBatch(agent, flag) }
  }
  val invNoUnsoundCoalesce = and { not(coalescedNoCache),
    inFlight.keys().forall(k => waiters.get(k).forall(w => not(w.no_cache) and inFlight.get(k).eligible)) }
  val invForkNeverWritesL2 = l2WritesByFork == 0
  val invNoPoisonedL2Hit = and { not(poisonedL2Hit), l1.keys().forall(k => l1.get(k).passed) }
  val invSplitPreservesSoundness = lastSplit.valid implies
    TARGETS.forall(t => lastSplit.validHits.contains(t) or lastSplit.executedPassed.contains(t))
  val invAll = and { invNoUnsoundCoalesce, invForkNeverWritesL2, invNoPoisonedL2Hit, invSplitPreservesSoundness }
  val obsCoalescedHit = obs.coalescedHit  val obsForkL2ReadHit = obs.forkL2ReadHit
  val obsPartialSplitHit = obs.partialSplitHit  val obsLeaderAbortWokeWaiters = obs.leaderAbortWokeWaiters
}
module test_cache_scale_real { import test_cache_scale(BUG_COALESCE_NOCACHE=false, BUG_FORK_WRITES_L2=false, BUG_ACCEPT_POISONED_L2=false, BUG_SPLIT_SKIPS_MISS=false).* }
module test_cache_scale_bug_coalesce_nocache { import test_cache_scale(BUG_COALESCE_NOCACHE=true, BUG_FORK_WRITES_L2=false, BUG_ACCEPT_POISONED_L2=false, BUG_SPLIT_SKIPS_MISS=false).* }
module test_cache_scale_bug_fork_writes_l2 { import test_cache_scale(BUG_COALESCE_NOCACHE=false, BUG_FORK_WRITES_L2=true, BUG_ACCEPT_POISONED_L2=false, BUG_SPLIT_SKIPS_MISS=false).* }
module test_cache_scale_bug_accept_poisoned_l2 { import test_cache_scale(BUG_COALESCE_NOCACHE=false, BUG_FORK_WRITES_L2=false, BUG_ACCEPT_POISONED_L2=true, BUG_SPLIT_SKIPS_MISS=false).* }
module test_cache_scale_bug_split_skips_miss { import test_cache_scale(BUG_COALESCE_NOCACHE=false, BUG_FORK_WRITES_L2=false, BUG_ACCEPT_POISONED_L2=false, BUG_SPLIT_SKIPS_MISS=true).* }
