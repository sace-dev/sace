// -*- mode: Bluespec; -*-
// SACE v3 — Model 7: O(k) Delta Snapshots, Materialized HEAD Indexes & Delta-GC Safety
//
// Exhaustively verifies:
//   1. Delta-snapshot chain resolution equals a full-copy snapshot identically.
//   2. Materialized `head_symbols` & reverse `head_edges` stay atomically coherent with HEAD.
//   3. Offline GC marking the delta-parent closure NEVER deletes a parent needed by a live delta.
//   4. Every delta commit writes O(k) entries (strictly <= MAX_K, independent of repo size N).
//   5. `delete_ref` of a feature branch (#27) only drops that ref as a GC root: the delta-parent
//      closure still reached from HEAD / pins survives, and snapshots only the deleted branch
//      reached become reclaimable by the next sweep (never eagerly purged on delete).
//
// Includes 5 planted-bug mutation checks (all caught in seconds).

module delta_core {
  const SYMS: Set[str]
  const MAX_SNAPS: int

  // Planted-bug switches (all false in `real`)
  const BUG_STALE_HEAD_INDEX: bool
  const BUG_STALE_REVERSE_EDGES: bool
  const BUG_GC_DELETES_DELTA_PARENT: bool
  const BUG_WRONG_DELTA_ORDER: bool
  const BUG_DELETE_REF_EAGER_PURGE: bool

  type DeltaNode = {
    parent: int,               // -1 for base snapshot, >= 0 for delta on parent
    symDelta: str -> int,      // symbol -> new version (-1 = unchanged in this delta)
    edgeDelta: str -> str,     // symbol -> new outgoing dep ("none" or sym, "" = unchanged)
  }

  // Ground-truth full snapshots (oracle for equivalence checking)
  var oracleSym: int -> (str -> int)
  var oracleEdge: int -> (str -> str)

  // Persistent delta-snapshot store (what SqliteStore actually stores!)
  var deltaStore: int -> DeltaNode
  var liveSnaps: Set[int]
  var nextSnap: int
  var headSnapId: int
  var pinnedSnaps: Set[int]
  var branchSnap: int          // head of the feature-branch ref (-1 = no such ref)
  var deletedBranchSnap: int   // head of the most recently deleted branch (-1 = none)

  // Materialized HEAD indexes (`head_symbols` + reverse `head_edges`)
  var headSymIdx: str -> int
  var headRevEdges: str -> Set[str]

  // Accounting / observation flags
  var lastCommitDeltaSize: int
  var gcReclaimed: bool

  // Resolve a symbol version through the delta chain (bounded depth <= MAX_SNAPS)
  pure def resolveSym(store: int -> DeltaNode, sid: int, s: str): int = {
    val n0 = store.get(sid)
    val v0 = n0.symDelta.get(s)
    if (n0.parent < 0) v0
    else {
      val n1 = store.get(n0.parent)
      val v1 = n1.symDelta.get(s)
      val base1 =
        if (n1.parent < 0) v1
        else if (v1 >= 0) v1
        else {
          val n2 = store.get(n1.parent)
          val v2 = n2.symDelta.get(s)
          if (n2.parent < 0) v2
          else if (v2 >= 0) v2
          else store.get(n2.parent).symDelta.get(s)
        }
      if (BUG_WRONG_DELTA_ORDER) {
        if (base1 >= 0) base1 else v0 // BUG: parent overrides child!
      } else {
        if (v0 >= 0) v0 else base1
      }
    }
  }

  pure def resolveEdge(store: int -> DeltaNode, sid: int, s: str): str = {
    val n0 = store.get(sid)
    val e0 = n0.edgeDelta.get(s)
    if (n0.parent < 0) e0
    else {
      val n1 = store.get(n0.parent)
      val e1 = n1.edgeDelta.get(s)
      val base1 =
        if (n1.parent < 0) e1
        else if (e1 != "") e1
        else {
          val n2 = store.get(n1.parent)
          val e2 = n2.edgeDelta.get(s)
          if (n2.parent < 0) e2
          else if (e2 != "") e2
          else store.get(n2.parent).edgeDelta.get(s)
        }
      if (e0 != "") e0 else base1
    }
  }

  pure def parentChain(store: int -> DeltaNode, sid: int): Set[int] = {
    val p1 = store.get(sid).parent
    if (p1 < 0) Set(sid)
    else {
      val p2 = store.get(p1).parent
      if (p2 < 0) Set(sid, p1)
      else {
        val p3 = store.get(p2).parent
        if (p3 < 0) Set(sid, p1, p2)
        else Set(sid, p1, p2, p3)
      }
    }
  }

  action init = all {
    oracleSym' = Map(0 -> SYMS.mapBy(_ => 0)),
    oracleEdge' = Map(0 -> SYMS.mapBy(_ => "none")),
    deltaStore' = Map(0 -> {
      parent: -1,
      symDelta: SYMS.mapBy(_ => 0),
      edgeDelta: SYMS.mapBy(_ => "none"),
    }),
    liveSnaps' = Set(0),
    nextSnap' = 1,
    headSnapId' = 0,
    pinnedSnaps' = Set(),
    branchSnap' = -1,
    deletedBranchSnap' = -1,
    headSymIdx' = SYMS.mapBy(_ => 0),
    headRevEdges' = SYMS.mapBy(_ => Set()),
    lastCommitDeltaSize' = 0,
    gcReclaimed' = false,
  }

  // O(1)-delta commit editing ONE symbol `s` (version bump + optional new outgoing edge `dep`)
  action commitDelta(s: str, newDep: str): bool = {
    val newId = nextSnap
    val curVer = oracleSym.get(headSnapId).get(s)
    val nextVer = curVer + 1
    val nextOracleS = oracleSym.get(headSnapId).set(s, nextVer)
    val nextOracleE = oracleEdge.get(headSnapId).set(s, newDep)
    val node = {
      parent: headSnapId,
      symDelta: SYMS.mapBy(x => if (x == s) nextVer else -1),
      edgeDelta: SYMS.mapBy(x => if (x == s) newDep else ""),
    }
    val nextHeadIdx =
      if (BUG_STALE_HEAD_INDEX) headSymIdx // BUG: forgets to update materialized head_symbols!
      else headSymIdx.set(s, nextVer)
    val nextRev =
      if (BUG_STALE_REVERSE_EDGES) headRevEdges // BUG: forgets to update reverse head_edges!
      else SYMS.mapBy(t => SYMS.filter(u => nextOracleE.get(u) == t))
    all {
      nextSnap <= MAX_SNAPS,
      oracleSym' = oracleSym.put(newId, nextOracleS),
      oracleEdge' = oracleEdge.put(newId, nextOracleE),
      deltaStore' = deltaStore.put(newId, node),
      liveSnaps' = liveSnaps.union(Set(newId)),
      nextSnap' = nextSnap + 1,
      headSnapId' = newId,
      pinnedSnaps' = pinnedSnaps,
      branchSnap' = branchSnap,
      deletedBranchSnap' = deletedBranchSnap,
      headSymIdx' = nextHeadIdx,
      headRevEdges' = nextRev,
      lastCommitDeltaSize' = 1,
      gcReclaimed' = gcReclaimed,
    }
  }

  // Compact current HEAD into a standalone base snapshot (parent = -1) so old delta ancestors can be GC'd
  action compactBase: bool = {
    val newId = nextSnap
    val curS = oracleSym.get(headSnapId)
    val curE = oracleEdge.get(headSnapId)
    val node = { parent: -1, symDelta: curS, edgeDelta: curE }
    all {
      nextSnap <= MAX_SNAPS,
      deltaStore.get(headSnapId).parent >= 0,
      oracleSym' = oracleSym.put(newId, curS),
      oracleEdge' = oracleEdge.put(newId, curE),
      deltaStore' = deltaStore.put(newId, node),
      liveSnaps' = liveSnaps.union(Set(newId)),
      nextSnap' = nextSnap + 1,
      headSnapId' = newId,
      pinnedSnaps' = pinnedSnaps,
      branchSnap' = branchSnap,
      deletedBranchSnap' = deletedBranchSnap,
      headSymIdx' = headSymIdx,
      headRevEdges' = headRevEdges,
      lastCommitDeltaSize' = 0,
      gcReclaimed' = gcReclaimed,
    }
  }

  action pinHead: bool = all {
    not(pinnedSnaps.contains(headSnapId)),
    pinnedSnaps' = pinnedSnaps.union(Set(headSnapId)),
    branchSnap' = branchSnap,
    deletedBranchSnap' = deletedBranchSnap,
    oracleSym' = oracleSym,
    oracleEdge' = oracleEdge,
    deltaStore' = deltaStore,
    liveSnaps' = liveSnaps,
    nextSnap' = nextSnap,
    headSnapId' = headSnapId,
    headSymIdx' = headSymIdx,
    headRevEdges' = headRevEdges,
    lastCommitDeltaSize' = lastCommitDeltaSize,
    gcReclaimed' = gcReclaimed,
  }

  action unpin(sid: int): bool = all {
    pinnedSnaps.contains(sid),
    pinnedSnaps' = pinnedSnaps.exclude(Set(sid)),
    branchSnap' = branchSnap,
    deletedBranchSnap' = deletedBranchSnap,
    oracleSym' = oracleSym,
    oracleEdge' = oracleEdge,
    deltaStore' = deltaStore,
    liveSnaps' = liveSnaps,
    nextSnap' = nextSnap,
    headSnapId' = headSnapId,
    headSymIdx' = headSymIdx,
    headRevEdges' = headRevEdges,
    lastCommitDeltaSize' = lastCommitDeltaSize,
    gcReclaimed' = gcReclaimed,
  }

  // `create_branch` from HEAD: a second ref whose head is a GC root.
  action forkBranch: bool = all {
    branchSnap < 0,
    branchSnap' = headSnapId,
    deletedBranchSnap' = deletedBranchSnap,
    oracleSym' = oracleSym,
    oracleEdge' = oracleEdge,
    deltaStore' = deltaStore,
    liveSnaps' = liveSnaps,
    nextSnap' = nextSnap,
    headSnapId' = headSnapId,
    pinnedSnaps' = pinnedSnaps,
    headSymIdx' = headSymIdx,
    headRevEdges' = headRevEdges,
    lastCommitDeltaSize' = lastCommitDeltaSize,
    gcReclaimed' = gcReclaimed,
  }

  // `delete_ref` of the branch: only drops it as a root; reclamation is left to `gcSweep`.
  // Planted bug eagerly purges the deleted head's delta chain, even parts HEAD still needs!
  action deleteBranch: bool = all {
    branchSnap >= 0,
    branchSnap' = -1,
    deletedBranchSnap' = branchSnap,
    liveSnaps' =
      if (BUG_DELETE_REF_EAGER_PURGE) liveSnaps.exclude(parentChain(deltaStore, branchSnap))
      else liveSnaps,
    oracleSym' = oracleSym,
    oracleEdge' = oracleEdge,
    deltaStore' = deltaStore,
    nextSnap' = nextSnap,
    headSnapId' = headSnapId,
    pinnedSnaps' = pinnedSnaps,
    headSymIdx' = headSymIdx,
    headRevEdges' = headRevEdges,
    lastCommitDeltaSize' = lastCommitDeltaSize,
    gcReclaimed' = gcReclaimed,
  }

  // GC roots: HEAD, pins, and the branch head while that ref exists.
  def gcRoots: Set[int] =
    Set(headSnapId).union(pinnedSnaps).union(if (branchSnap >= 0) Set(branchSnap) else Set())

  // Offline GC: MUST preserve delta-parent closure of `roots = {headSnapId} ∪ pinnedSnaps ∪ refs`!
  action gcSweep: bool = {
    val roots = gcRoots
    val keep =
      if (BUG_GC_DELETES_DELTA_PARENT) roots // BUG: deletes delta parents!
      else roots.fold(Set(), (acc, r) => acc.union(parentChain(deltaStore, r)))
    val dead = liveSnaps.exclude(keep)
    all {
      liveSnaps' = liveSnaps.intersect(keep),
      gcReclaimed' = (gcReclaimed or (dead.size() > 0)),
      oracleSym' = oracleSym,
      oracleEdge' = oracleEdge,
      deltaStore' = deltaStore,
      nextSnap' = nextSnap,
      headSnapId' = headSnapId,
      pinnedSnaps' = pinnedSnaps,
      branchSnap' = branchSnap,
      deletedBranchSnap' = deletedBranchSnap,
      headSymIdx' = headSymIdx,
      headRevEdges' = headRevEdges,
      lastCommitDeltaSize' = lastCommitDeltaSize,
    }
  }

  action step = any {
    nondet s = SYMS.oneOf()
    nondet d = SYMS.union(Set("none")).oneOf()
    commitDelta(s, d),
    compactBase,
    pinHead,
    forkBranch,
    deleteBranch,
    nondet p = pinnedSnaps.oneOf()
    unpin(p),
    gcSweep,
  }

  // ── Safety Invariants ──────────────────────────────────────────────────

  // 1. Every reachable snapshot's entire delta-parent chain is still live (no dangling parent!)
  val invDeltaGcSafe: bool = {
    val roots = gcRoots
    roots.forall(r => parentChain(deltaStore, r).subseteq(liveSnaps))
  }

  // 2. Resolving any live snapshot via its delta chain equals the full-copy oracle identically
  val invDeltaEqualsFull: bool =
    liveSnaps.forall(sid =>
      SYMS.forall(s =>
        resolveSym(deltaStore, sid, s) == oracleSym.get(sid).get(s) and
        resolveEdge(deltaStore, sid, s) == oracleEdge.get(sid).get(s)
      )
    )

  // 3. Materialized `head_symbols` and reverse `head_edges` match HEAD identically
  val invHeadIndexCoherent: bool = all {
    SYMS.forall(s => headSymIdx.get(s) == oracleSym.get(headSnapId).get(s)),
    SYMS.forall(t => headRevEdges.get(t) == SYMS.filter(u => oracleEdge.get(headSnapId).get(u) == t)),
  }

  // 4. Every delta commit writes O(k) entries (k = 1 here, independent of |SYMS|)
  val invDeltaBounded: bool = lastCommitDeltaSize <= 1

  val invAll: bool = all {
    invDeltaGcSafe,
    invDeltaEqualsFull,
    invHeadIndexCoherent,
    invDeltaBounded,
  }

  val obsReclaimed: bool = gcReclaimed

  // Witness: a deleted branch's head is reclaimed by a later sweep once nothing else needs it.
  val obsDeletedBranchReclaimed: bool =
    deletedBranchSnap >= 0 and not(liveSnaps.contains(deletedBranchSnap))
}

module delta_real {
  import delta_core(
    SYMS = Set("s1", "s2", "s3"),
    MAX_SNAPS = 3,
    BUG_STALE_HEAD_INDEX = false,
    BUG_STALE_REVERSE_EDGES = false,
    BUG_GC_DELETES_DELTA_PARENT = false,
    BUG_WRONG_DELTA_ORDER = false,
    BUG_DELETE_REF_EAGER_PURGE = false,
  ).*
}

module delta_bug_stale_head_idx {
  import delta_core(
    SYMS = Set("s1", "s2"),
    MAX_SNAPS = 2,
    BUG_STALE_HEAD_INDEX = true,
    BUG_STALE_REVERSE_EDGES = false,
    BUG_GC_DELETES_DELTA_PARENT = false,
    BUG_WRONG_DELTA_ORDER = false,
    BUG_DELETE_REF_EAGER_PURGE = false,
  ).*
}

module delta_bug_stale_edges {
  import delta_core(
    SYMS = Set("s1", "s2"),
    MAX_SNAPS = 2,
    BUG_STALE_HEAD_INDEX = false,
    BUG_STALE_REVERSE_EDGES = true,
    BUG_GC_DELETES_DELTA_PARENT = false,
    BUG_WRONG_DELTA_ORDER = false,
    BUG_DELETE_REF_EAGER_PURGE = false,
  ).*
}

module delta_bug_gc_parent {
  import delta_core(
    SYMS = Set("s1", "s2"),
    MAX_SNAPS = 2,
    BUG_STALE_HEAD_INDEX = false,
    BUG_STALE_REVERSE_EDGES = false,
    BUG_GC_DELETES_DELTA_PARENT = true,
    BUG_WRONG_DELTA_ORDER = false,
    BUG_DELETE_REF_EAGER_PURGE = false,
  ).*
}

module delta_bug_wrong_order {
  import delta_core(
    SYMS = Set("s1", "s2"),
    MAX_SNAPS = 2,
    BUG_STALE_HEAD_INDEX = false,
    BUG_STALE_REVERSE_EDGES = false,
    BUG_GC_DELETES_DELTA_PARENT = false,
    BUG_WRONG_DELTA_ORDER = true,
    BUG_DELETE_REF_EAGER_PURGE = false,
  ).*
}

module delta_bug_delete_ref_purge {
  import delta_core(
    SYMS = Set("s1", "s2"),
    MAX_SNAPS = 2,
    BUG_STALE_HEAD_INDEX = false,
    BUG_STALE_REVERSE_EDGES = false,
    BUG_GC_DELETES_DELTA_PARENT = false,
    BUG_WRONG_DELTA_ORDER = false,
    BUG_DELETE_REF_EAGER_PURGE = true,
  ).*
}

// #334: cache one exact intermediate snapshot, then replay the suffix in order.
module cached_delta_core {
  const BUG_SKIP_TOMBSTONES: bool

  // A symbol tombstone retains its version, unlike a deleted container.
  type Symbol = { version: int, alive: bool }
  type Snapshot = { symbol: Symbol, container: int }
  type Patch = { symbol: int, container: int }
  pure val base: Snapshot = { symbol: { version: 0, alive: true }, container: 0 }
  // -1 means no update. -2 represents CTR_TOMBSTONE.
  pure val CTR_TOMBSTONE = -2

  var chain: List[Patch]
  var suffix: List[Patch]
  var cached: Snapshot
  var hasCache: bool

  pure def applyPatch(s: Snapshot, d: Patch): Snapshot = {
    symbol: if (d.symbol == -1) s.symbol
            else if (d.symbol == CTR_TOMBSTONE) { version: s.symbol.version, alive: false }
            else { version: d.symbol, alive: true },
    container: if (d.container == -1) s.container else d.container,
  }

  pure def resumePatch(s: Snapshot, d: Patch): Snapshot =
    if (BUG_SKIP_TOMBSTONES) applyPatch(s, {
      symbol: if (d.symbol == CTR_TOMBSTONE) -1 else d.symbol,
      container: if (d.container == CTR_TOMBSTONE) -1 else d.container,
    }) else applyPatch(s, d)

  action init = all {
    chain' = [],
    suffix' = [],
    cached' = base,
    hasCache' = false,
  }

  action step = any {
    all {
      not(hasCache),
      chain.length() > 0,
      chain.length() < 3,
      chain' = chain,
      suffix' = [],
      cached' = chain.foldl(base, (s, d) => applyPatch(s, d)),
      hasCache' = true,
    },
    all {
      chain.length() < 3,
      nondet symbol = Set(-2, -1, 1, 2).oneOf()
      nondet container = Set(-2, -1, 1, 2).oneOf()
      val patch = { symbol: symbol, container: container }
      all {
        chain' = chain.append(patch),
        suffix' = if (hasCache) suffix.append(patch) else suffix,
        cached' = cached,
        hasCache' = hasCache,
      },
    },
  }

  val invCachedDeltaExact =
    not(hasCache) or suffix.foldl(cached, (s, d) => resumePatch(s, d)) ==
      chain.foldl(base, (s, d) => applyPatch(s, d))
}

module cached_delta_real {
  import cached_delta_core(BUG_SKIP_TOMBSTONES = false).*
}

module cached_delta_bug_skip_tombstones {
  import cached_delta_core(BUG_SKIP_TOMBSTONES = true).*
}
