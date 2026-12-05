// -*- mode: Bluespec; -*-
// SACE v3 — Model 20: dynamic repo onboarding (`POST /v1/repos`, `crates/sace-server` registry)
//
//   (1) atomic `registry.json` persistence: the registry file is only ever replaced by
//       write-tmp + fsync + rename, under the registry mutex (read-modify-write of the CURRENT
//       contents). registry.json is never observable torn / truncated — not by a crash, not by
//       a concurrent `reload_if_changed`;
//   (2) live reload coherence: the live registry's Ready set == the repos listed in registry.json
//       (a repo is flipped Ready in the SAME critical section that renames the new registry into
//       place). A reload swaps in repos added on disk and keeps every already-open handle as is;
//       a reload that sees a corrupt file reports it and keeps the live state;
//   (3) concurrent onboarding never disrupts open repos: `Importing -> Ready | Failed` runs
//       alongside live transactions on already-open repos; finalizing an onboarding, a live
//       reload and a crash-restart never rebuild / evict an open handle under an active tx or
//       lease (the tx stays attached to the CURRENT handle of its repo);
//   (4) fail-closed rollback: a failed initial import (or a failed registry write) removes the
//       half-imported data dir and the in-memory entry; MCP/REST route resolution only ever
//       resolves a Ready, fully imported repo; nothing half-imported is ever routed or persisted;
//   (5) duplicate `repo_id` rejection: `POST /v1/repos` answers 409 while the id is Importing /
//       persisting OR already Ready (at most one onboarding per id in flight, none for an open id);
//   (6) RBAC: only an `Admin` Bearer token may onboard (403 otherwise; checked before the 409).
//
// Sizes (exhaustive TLC):
//   repos     {r0 (already open + Ready at boot, holding an active tx / lease), r1, r2}
//   callers   {admin (Role::Admin), writer (Role::Commit)}
//   import    FULL = 2 chunks (prog 1 = half-imported); <= 4 POSTs, <= 2 live reloads, <= 1 crash
//   actions   POST (any caller, any id), import chunk, import fail, import done (tmp write),
//             persist fail, finalize (rename + flip Ready), begin / end tx on a Ready repo,
//             live reload, server crash + restart (durable txs re-attached to the new handles)
//
//   invRegistryAtomic           registry.json is never torn / truncated on disk
//   invLiveDiskCoherent         live Ready set == registry.json contents (whenever parseable)
//   invOpenReposUndisturbed     every active tx is attached to the CURRENT handle of a Ready repo
//   invFailClosed               every routable or persisted repo is fully imported
//   invDuplicateRejected        <= 1 onboarding in flight per id; none for a Ready id
//   invAdminOnly                every accepted onboarding came from an Admin token
//
// Planted bugs (each a TLC [violation] of its target invariant, [ok] on the other five — except
// nonatomic_persist / ready_before_persist, which ALSO break invOpenReposUndisturbed: a crash on a
// torn / not-yet-written registry.json drops repos whose durable txs then dangle):
//   onb_bug_nonatomic_persist     (1) registry.json rewritten IN PLACE (truncate, then write)
//   onb_bug_ready_before_persist  (2) repo flipped Ready before registry.json is written
//   onb_bug_reload_rebuilds       (3) live reload rebuilds every handle: active txs orphaned
//   onb_bug_finalize_rebuilds_all (3) finalize swaps in a freshly built registry map: every
//                                     open handle is rebuilt under its active txs
//   onb_bug_expose_importing      (4) route resolver accepts Importing entries: half-imported reads
//   onb_bug_fail_open             (4) a failed import is still persisted + routed (no rollback)
//   onb_bug_dup_ignores_inflight  (5) the 409 check only looks at Ready repos: concurrent dup accepted
//   onb_bug_skip_rbac             (6) `POST /v1/repos` skips the Admin role check

module onboard_core {
  const BUG_NONATOMIC_PERSIST: bool
  const BUG_READY_BEFORE_PERSIST: bool
  const BUG_RELOAD_REBUILDS: bool
  const BUG_FINALIZE_REBUILDS_ALL: bool
  const BUG_EXPOSE_IMPORTING: bool
  const BUG_FAIL_OPEN: bool
  const BUG_DUP_IGNORES_INFLIGHT: bool
  const BUG_SKIP_RBAC: bool

  pure val REPOS: Set[str] = Set("r0", "r1", "r2")
  pure val CALLERS: Set[str] = Set("admin", "writer")   // writer: a Role::Commit token
  pure val FULL: int = 2
  pure val MAX_POSTS: int = 4
  pure val MAX_RELOADS: int = 2

  // st: "absent" | "importing" | "persisting" (tmp registry written, not yet renamed) | "ready"
  type Rp = {
    st: str,
    prog: int,        // import progress: data chunks in the repo dir (FULL = fully imported)
    gen: int,         // handle generation: bumps every time the repo handle is (re)built
    claims: int,      // accepted onboardings of this id still in flight
    dirty: bool,      // (bug only) Ready but not yet written to registry.json
  }
  pure val RP_ABSENT: Rp = { st: "absent", prog: 0, gen: 0, claims: 0, dirty: false }
  pure val RP_R0: Rp = { st: "ready", prog: FULL, gen: 1, claims: 0, dirty: false }

  type Wit = {
    rej403: bool,               // a non-Admin POST was rejected
    rej409InFlight: bool,       // a POST collided with an in-flight onboarding of the same id
    rej409Existing: bool,       // a POST collided with an already-open repo
    failedOnce: Set[str],       // ids whose import failed (and was rolled back)
    reloadKeptTx: bool,         // a live reload ran while a tx was active, and the tx survived
    crashRecovered: bool,       // a crash-restart re-opened a dynamically onboarded repo
  }
  pure val WIT0: Wit = {
    rej403: false, rej409InFlight: false, rej409Existing: false, failedOnce: Set(),
    reloadKeptTx: false, crashRecovered: false,
  }

  // MCP / REST route resolution. real: Ready only. BUG: Importing / persisting entries too.
  pure def routable(m: str -> Rp, r: str): bool = {
    val st = m.get(r).st
    st == "ready" or (BUG_EXPOSE_IMPORTING and (st == "importing" or st == "persisting"))
  }
  pure def readySet(m: str -> Rp): Set[str] = REPOS.filter(r => m.get(r).st == "ready")
  pure def rebuild(x: Rp): Rp = { ...x, gen: x.gen + 1 }

  var repos: str -> Rp          // the live in-memory registry (repo handles)
  var disk: Set[str]            // registry.json contents (the last complete write)
  var diskTorn: bool            // registry.json bytes currently truncated / partially written
  var txGen: str -> int         // active tx (+ lease) per repo: the handle gen it is attached to (0 = none)
  var acceptedBy: str -> Set[str]   // callers whose POST for the id was accepted (202 Importing)
  var posts: int
  var reloads: int
  var crashed: bool
  var w: Wit

  action init = all {
    repos' = REPOS.mapBy(r => if (r == "r0") RP_R0 else RP_ABSENT),
    disk' = Set("r0"),
    diskTorn' = false,
    txGen' = REPOS.mapBy(r => if (r == "r0") 1 else 0),   // r0 already has an active, leased tx
    acceptedBy' = REPOS.mapBy(_ => Set()),
    posts' = 0, reloads' = 0, crashed' = false, w' = WIT0,
  }

  // ── POST /v1/repos {repo_id} ────────────────────────────────────────────
  action post(c: str, r: str): bool = {
    val x = repos.get(r)
    // real: 409 for ANY live entry (Importing / persisting / Ready). BUG: Ready only.
    val dup = if (BUG_DUP_IGNORES_INFLIGHT) x.st == "ready" else x.st != "absent"
    all {
      posts < MAX_POSTS,
      posts' = posts + 1,
      if (not(c == "admin" or BUG_SKIP_RBAC))
        all { repos' = repos, acceptedBy' = acceptedBy, w' = { ...w, rej403: true } }
      else if (dup)
        all { repos' = repos, acceptedBy' = acceptedBy,
              w' = { ...w, rej409InFlight: w.rej409InFlight or x.st != "ready",
                           rej409Existing: w.rej409Existing or x.st == "ready" } }
      else
        all { repos' = repos.set(r, if (x.st == "absent") { ...x, st: "importing", prog: 0, claims: 1 }
                                    else { ...x, claims: x.claims + 1 }),
              acceptedBy' = acceptedBy.set(r, acceptedBy.get(r).union(Set(c))),
              w' = w },
      disk' = disk, diskTorn' = diskTorn, txGen' = txGen, reloads' = reloads, crashed' = crashed,
    }
  }

  // ── background import worker ────────────────────────────────────────────
  action importChunk(r: str): bool = {
    val x = repos.get(r)
    all { x.st == "importing", x.prog < FULL,
          repos' = repos.set(r, { ...x, prog: x.prog + 1 }),
          disk' = disk, diskTorn' = diskTorn, w' = w }
  }

  action importFail(r: str): bool = {
    val x = repos.get(r)
    all { x.st == "importing",
          if (BUG_FAIL_OPEN)
            // BUG: the registration runs regardless of the import outcome
            all { repos' = repos.set(r, { ...x, st: "ready", gen: x.gen + 1, claims: 0 }),
                  disk' = disk.union(Set(r)), diskTorn' = diskTorn, w' = w }
          else
            // real: remove the half-imported dir + the in-memory entry; registry.json untouched
            all { repos' = repos.set(r, { ...RP_ABSENT, gen: x.gen }),
                  disk' = disk, diskTorn' = diskTorn,
                  w' = { ...w, failedOnce: w.failedOnce.union(Set(r)) } } }
  }

  // import complete: write the new registry to registry.json.tmp + fsync.
  //   BUG nonatomic: registry.json itself is truncated and rewritten in place.
  //   BUG ready-before-persist: the repo is flipped Ready now, registry.json written later.
  action importDone(r: str): bool = {
    val x = repos.get(r)
    all { x.st == "importing", x.prog == FULL,
          if (BUG_READY_BEFORE_PERSIST)
            all { repos' = repos.set(r, { ...x, st: "ready", gen: x.gen + 1, claims: 0, dirty: true }),
                  disk' = disk, diskTorn' = diskTorn }
          else
            all { repos' = repos.set(r, { ...x, st: "persisting" }),
                  disk' = disk, diskTorn' = (diskTorn or BUG_NONATOMIC_PERSIST) },
          w' = w }
  }

  // registry write fails (ENOSPC / EIO): tmp removed, import rolled back, registry.json untouched
  action persistFail(r: str): bool = {
    val x = repos.get(r)
    all { x.st == "persisting",
          repos' = repos.set(r, { ...RP_ABSENT, gen: x.gen }),
          disk' = disk, diskTorn' = diskTorn,
          w' = { ...w, failedOnce: w.failedOnce.union(Set(r)) } }
  }

  // finalize (under the registry mutex): rename tmp -> registry.json (= current contents + r),
  // then open r's handle and flip it Ready. Other handles are untouched.
  action finalize(r: str): bool = {
    val x = repos.get(r)
    val opened = repos.set(r, { ...x, st: "ready", gen: x.gen + 1, claims: 0 })
    all { x.st == "persisting",
          // BUG: a freshly built map is swapped in — every other open handle is rebuilt too
          repos' = if (BUG_FINALIZE_REBUILDS_ALL)
                     REPOS.mapBy(q => if (q != r and opened.get(q).st == "ready") rebuild(opened.get(q)) else opened.get(q))
                   else opened,
          disk' = disk.union(Set(r)), diskTorn' = false, w' = w }
  }

  // (bug ready-before-persist only) the deferred registry.json write
  action flush(r: str): bool = {
    val x = repos.get(r)
    all { x.dirty, repos' = repos.set(r, { ...x, dirty: false }),
          disk' = disk.union(Set(r)), diskTorn' = diskTorn, w' = w }
  }

  // ── transactions on open repos (the lease-backed txs of Model 17) ───────
  action beginTx(r: str): bool = all {
    repos.get(r).st == "ready", txGen.get(r) == 0,
    txGen' = txGen.set(r, repos.get(r).gen),
  }
  // commit / abort / lease expiry by the tx's owner
  action endTx(r: str): bool = all { txGen.get(r) != 0, txGen' = txGen.set(r, 0) }

  // ── live reload (`reload_if_changed` / admin reload) ────────────────────
  action reload = {
    val after = REPOS.mapBy(r => {
      val x = repos.get(r)
      if (disk.contains(r))
        if (x.st == "ready") (if (BUG_RELOAD_REBUILDS) rebuild(x) else x)   // keep the open handle
        else if (x.st == "absent") { ...x, st: "ready", prog: FULL, gen: x.gen + 1, claims: 0 }
        else x
      else if (x.st == "ready") { ...RP_ABSENT, gen: x.gen }   // removed from registry.json: close
      else x                                                 // in-flight onboardings untouched
    })
    all { reloads < MAX_RELOADS,
          reloads' = reloads + 1,
          // a corrupt registry.json is reported and the live state is kept
          repos' = if (diskTorn) repos else after,
          w' = { ...w, reloadKeptTx: w.reloadKeptTx or
                   (not(diskTorn) and REPOS.exists(r => txGen.get(r) != 0) and
                    REPOS.forall(r => txGen.get(r) != 0 implies after.get(r).gen == txGen.get(r))) },
          disk' = disk, diskTorn' = diskTorn, txGen' = txGen,
          posts' = posts, acceptedBy' = acceptedBy, crashed' = crashed }
  }

  // ── server crash + restart ──────────────────────────────────────────────
  // In-memory state is lost; registry.json is re-parsed and every listed repo re-opened (new
  // handle gen); orphaned import dirs are swept. Txs are durable (`active_txs`): they are
  // re-attached to the new handle of their repo — if that repo is still registered.
  action crash = {
    val listed = if (diskTorn) Set() else disk    // a torn registry.json parses to nothing
    val after = REPOS.mapBy(r => {
      val x = repos.get(r)
      if (listed.contains(r)) { ...x, st: "ready", gen: x.gen + 1, claims: 0, dirty: false }
      else { ...RP_ABSENT, gen: x.gen }
    })
    all { not(crashed),
          crashed' = true,
          repos' = after,
          disk' = listed,
          txGen' = REPOS.mapBy(r => if (txGen.get(r) != 0 and listed.contains(r)) after.get(r).gen else txGen.get(r)),
          w' = { ...w, crashRecovered: w.crashRecovered or listed.exists(r => r != "r0") },
          diskTorn' = diskTorn, posts' = posts, acceptedBy' = acceptedBy, reloads' = reloads }
  }

  action step = any {
    nondet c = CALLERS.oneOf()
    nondet r = REPOS.oneOf()
    post(c, r),
    nondet r = REPOS.oneOf()
    any {
      all { any { importChunk(r), importFail(r), importDone(r), persistFail(r), finalize(r), flush(r) },
            txGen' = txGen, acceptedBy' = acceptedBy, posts' = posts, reloads' = reloads, crashed' = crashed },
      all { any { beginTx(r), endTx(r) },
            repos' = repos, disk' = disk, diskTorn' = diskTorn, acceptedBy' = acceptedBy,
            posts' = posts, reloads' = reloads, crashed' = crashed, w' = w },
    },
    reload,
    crash,
  }

  // ── Invariants ──────────────────────────────────────────────────────────

  val invRegistryAtomic: bool = not(diskTorn)

  val invLiveDiskCoherent: bool = not(diskTorn) implies readySet(repos) == disk

  val invOpenReposUndisturbed: bool = REPOS.forall(r =>
    txGen.get(r) != 0 implies (repos.get(r).st == "ready" and repos.get(r).gen == txGen.get(r)))

  val invFailClosed: bool = REPOS.forall(r =>
    (routable(repos, r) or disk.contains(r)) implies repos.get(r).prog == FULL)

  val invDuplicateRejected: bool = REPOS.forall(r => all {
    repos.get(r).claims <= 1,
    repos.get(r).st == "ready" implies repos.get(r).claims == 0,
  })

  val invAdminOnly: bool = REPOS.forall(r => acceptedBy.get(r).subseteq(Set("admin")))

  val invAll: bool = all {
    invRegistryAtomic, invLiveDiskCoherent, invOpenReposUndisturbed,
    invFailClosed, invDuplicateRejected, invAdminOnly,
  }

  // ── Reachability witnesses (`quint run --invariant not(obs...)`) ────────

  // r1 and r2 import concurrently while r0's tx stays live on its original handle
  val obsConcurrentImportsWhileTxLive: bool =
    repos.get("r1").st == "importing" and repos.get("r2").st == "importing" and txGen.get("r0") == 1
  // a dynamically onboarded repo is Ready + persisted while r0's tx is still active
  val obsOnboardedWhileTxLive: bool =
    REPOS.exists(r => r != "r0" and repos.get(r).st == "ready" and disk.contains(r)) and
    txGen.get("r0") != 0
  val obsTxOnOnboardedRepo: bool = REPOS.exists(r => r != "r0" and txGen.get(r) != 0)
  val obsFailedRolledBackThenReady: bool = w.failedOnce.exists(r => repos.get(r).st == "ready")
  val obsDuplicateInFlight409: bool = w.rej409InFlight
  val obsDuplicateExisting409: bool = w.rej409Existing
  val obsNonAdmin403: bool = w.rej403
  val obsReloadKeepsOpenTx: bool = w.reloadKeptTx
  val obsCrashRecoversOnboarded: bool = w.crashRecovered
}

module onb_real {
  import onboard_core(
    BUG_NONATOMIC_PERSIST = false, BUG_READY_BEFORE_PERSIST = false, BUG_RELOAD_REBUILDS = false,
    BUG_FINALIZE_REBUILDS_ALL = false, BUG_EXPOSE_IMPORTING = false, BUG_FAIL_OPEN = false,
    BUG_DUP_IGNORES_INFLIGHT = false, BUG_SKIP_RBAC = false,
  ).*
}

module onb_bug_nonatomic_persist {
  import onboard_core(
    BUG_NONATOMIC_PERSIST = true, BUG_READY_BEFORE_PERSIST = false, BUG_RELOAD_REBUILDS = false,
    BUG_FINALIZE_REBUILDS_ALL = false, BUG_EXPOSE_IMPORTING = false, BUG_FAIL_OPEN = false,
    BUG_DUP_IGNORES_INFLIGHT = false, BUG_SKIP_RBAC = false,
  ).*
}

module onb_bug_ready_before_persist {
  import onboard_core(
    BUG_NONATOMIC_PERSIST = false, BUG_READY_BEFORE_PERSIST = true, BUG_RELOAD_REBUILDS = false,
    BUG_FINALIZE_REBUILDS_ALL = false, BUG_EXPOSE_IMPORTING = false, BUG_FAIL_OPEN = false,
    BUG_DUP_IGNORES_INFLIGHT = false, BUG_SKIP_RBAC = false,
  ).*
}

module onb_bug_reload_rebuilds {
  import onboard_core(
    BUG_NONATOMIC_PERSIST = false, BUG_READY_BEFORE_PERSIST = false, BUG_RELOAD_REBUILDS = true,
    BUG_FINALIZE_REBUILDS_ALL = false, BUG_EXPOSE_IMPORTING = false, BUG_FAIL_OPEN = false,
    BUG_DUP_IGNORES_INFLIGHT = false, BUG_SKIP_RBAC = false,
  ).*
}

module onb_bug_finalize_rebuilds_all {
  import onboard_core(
    BUG_NONATOMIC_PERSIST = false, BUG_READY_BEFORE_PERSIST = false, BUG_RELOAD_REBUILDS = false,
    BUG_FINALIZE_REBUILDS_ALL = true, BUG_EXPOSE_IMPORTING = false, BUG_FAIL_OPEN = false,
    BUG_DUP_IGNORES_INFLIGHT = false, BUG_SKIP_RBAC = false,
  ).*
}

module onb_bug_expose_importing {
  import onboard_core(
    BUG_NONATOMIC_PERSIST = false, BUG_READY_BEFORE_PERSIST = false, BUG_RELOAD_REBUILDS = false,
    BUG_FINALIZE_REBUILDS_ALL = false, BUG_EXPOSE_IMPORTING = true, BUG_FAIL_OPEN = false,
    BUG_DUP_IGNORES_INFLIGHT = false, BUG_SKIP_RBAC = false,
  ).*
}

module onb_bug_fail_open {
  import onboard_core(
    BUG_NONATOMIC_PERSIST = false, BUG_READY_BEFORE_PERSIST = false, BUG_RELOAD_REBUILDS = false,
    BUG_FINALIZE_REBUILDS_ALL = false, BUG_EXPOSE_IMPORTING = false, BUG_FAIL_OPEN = true,
    BUG_DUP_IGNORES_INFLIGHT = false, BUG_SKIP_RBAC = false,
  ).*
}

module onb_bug_dup_ignores_inflight {
  import onboard_core(
    BUG_NONATOMIC_PERSIST = false, BUG_READY_BEFORE_PERSIST = false, BUG_RELOAD_REBUILDS = false,
    BUG_FINALIZE_REBUILDS_ALL = false, BUG_EXPOSE_IMPORTING = false, BUG_FAIL_OPEN = false,
    BUG_DUP_IGNORES_INFLIGHT = true, BUG_SKIP_RBAC = false,
  ).*
}

module onb_bug_skip_rbac {
  import onboard_core(
    BUG_NONATOMIC_PERSIST = false, BUG_READY_BEFORE_PERSIST = false, BUG_RELOAD_REBUILDS = false,
    BUG_FINALIZE_REBUILDS_ALL = false, BUG_EXPOSE_IMPORTING = false, BUG_FAIL_OPEN = false,
    BUG_DUP_IGNORES_INFLIGHT = false, BUG_SKIP_RBAC = true,
  ).*
}

// Fresh initial import before registration. Crash is observed after restart cleanup;
// the .db and three sidecars here belong solely to this reservation.
module bulk_initial_import {
  const EARLY_REGISTER: bool
  const HASH_ONLY: bool

  type Record = { version: str, tag: str, refs: Set[int], symVer: int, provenance: int }
  type Symbol = { id: int, container: int, record: Record }
  type Container = { id: int, path: str }
  pure val base: Record = { version: "v", tag: "base", refs: Set(), symVer: 1, provenance: 0 }
  pure val otherRecord: Record = { ...base, tag: "variant", refs: Set(0), symVer: 2, provenance: 1 }
  pure val symbols: Set[Symbol] = Set(
    { id: 0, container: 0, record: base },
    { id: 1, container: 1, record: otherRecord },
    { id: 2, container: 1, record: base })
  pure val containers: Set[Container] = Set({ id: 0, path: "a.ts" }, { id: 1, path: "b.py" })
  pure val workers = Set(0, 1, 2)
  pure val sqliteFiles = Set(".db", "-wal", "-shm", "-journal")

  type Stored = { blobs: str -> Record, links: int -> str }
  pure val emptyStored: Stored = { blobs: Map(), links: Map() }
  pure def suffix(r: Record): str = if (r.tag == "variant") "v~variant" else "v~base"

  // Snapshot map traversal is by symbol id, independent of worker delivery. The
  // fixture includes two equal payloads plus a distinct payload at the same hash.
  pure def ordered(rows: Set[Symbol]): List[Symbol] =
    [0, 1, 2].foldl([], (acc, id) => acc.concat(rows.filter(s => s.id == id).fold(
      [], (one, s) => one.append(s))))

  pure def insertSymbol(st: Stored, s: Symbol, key: str): Stored = {
    blobs: if (st.blobs.keys().contains(key)) st.blobs else st.blobs.put(key, s.record),
    links: st.links.put(s.id, key),
  }
  pure def incremental(rows: List[Symbol]): Stored = rows.foldl(emptyStored, (st, s) => {
    val v = s.record.version
    val key = if (st.blobs.keys().contains(v) and st.blobs.get(v) != s.record) suffix(s.record) else v
    insertSymbol(st, s, key)
  })
  pure def bulkKey(rows: List[Symbol], s: Symbol): str = {
    val first = rows.select(row => row.record.version == s.record.version).head()
    if (HASH_ONLY or first.record == s.record) s.record.version else suffix(s.record)
  }

  pure def edges(rows: Set[Symbol]): Set[(int, int)] =
    rows.fold(Set(), (acc, s) => acc.union(s.record.refs.map(target => (s.id, target))))

  var state: {
    phase: str, registered: bool, files: Set[str], completed: Set[int],
    symbols: Set[Symbol], containers: Set[Container], stored: Stored,
    snapshotContainers: Set[Container], headSymbols: Set[Symbol],
    headContainers: Set[Container], headEdges: Set[(int, int)], headFts: Set[int],
    indexes: bool, syncNormal: bool, durable: bool,
  }
  pure val empty = {
    phase: "idle", registered: false, files: Set(), completed: Set(),
    symbols: Set(), containers: Set(), stored: emptyStored,
    snapshotContainers: Set(), headSymbols: Set(), headContainers: Set(),
    headEdges: Set(), headFts: Set(), indexes: false, syncNormal: true, durable: false,
  }

  action init = any {
    state' = empty,
    // Refused reservation with pre-existing SQLite artifacts.
    state' = { ...empty, files: sqliteFiles },
  }
  action reserve = all {
    (state.phase == "idle" or state.phase == "rolledBack") and
      not(state.registered) and state.files == Set(),
    state' = { ...empty, phase: "extracting" },
  }
  action worker(w: int): bool = all {
    state.phase == "extracting" and not(state.completed.contains(w)),
    state' = { ...state, completed: state.completed.union(Set(w)),
      symbols: state.symbols.union(symbols.filter(s => s.id == w)),
      containers: state.containers.union(containers.filter(c => c.id == w)) },
  }
  action openTemp = all {
    state.phase == "extracting" and state.completed == workers,
    state' = { ...state, phase: "loading", files: sqliteFiles, syncNormal: false },
  }
  action insertRow = {
    val rows = ordered(state.symbols)
    val rowIndex = state.stored.links.keys().size()
    all {
      state.phase == "loading" and rowIndex < rows.length(),
      state' = { ...state, stored: insertSymbol(state.stored, rows[rowIndex], bulkKey(rows, rows[rowIndex])) },
    }
  }
  action materializeHead = all {
    state.phase == "loading" and state.stored.links.keys().size() == state.symbols.size(),
    state' = { ...state, phase: "loaded", snapshotContainers: state.containers,
      headSymbols: state.symbols, headContainers: state.containers,
      headEdges: edges(state.symbols), headFts: state.symbols.map(s => s.id) },
  }
  action buildIndexes = all {
    state.phase == "loaded",
    state' = { ...state, phase: "indexed", indexes: true },
  }
  action restoreSync = all {
    state.phase == "indexed",
    state' = { ...state, phase: "restored", syncNormal: true },
  }
  action checkpointAndFsync = all {
    state.phase == "restored",
    state' = { ...state, phase: "durable", durable: true },
  }
  action persistRegistry = all {
    state.phase == "durable" or (EARLY_REGISTER and state.phase == "indexed"),
    state' = { ...state, phase: "registered", registered: true },
  }
  action crashOrError = all {
    state.phase != "idle" and state.phase != "rolledBack" and not(state.registered),
    state' = { ...empty, phase: "rolledBack" },
  }
  action step = any {
    reserve,
    nondet w = workers.oneOf()
    worker(w),
    openTemp, insertRow, materializeHead, buildIndexes, restoreSync, checkpointAndFsync,
    persistRegistry, crashOrError, state' = state,
  }

  val NoHalfBakedVisibleRepo =
    (state.registered implies
      state.indexes and state.syncNormal and state.durable and state.files.contains(".db"))
    and (state.phase == "rolledBack" implies not(state.registered) and state.files == Set())

  val ParallelMergeDeterministic =
    state.symbols == symbols.filter(s => state.completed.contains(s.id))
    and state.containers == containers.filter(c => state.completed.contains(c.id))

  val BulkImportEquivIncremental = {
    val legacy = incremental(ordered(symbols))
    val fromStored = symbols.map(s => { ...s, record: legacy.blobs.get(legacy.links.get(s.id)) })
    state.registered implies
      state.stored == legacy and state.snapshotContainers == containers
      and state.headSymbols == fromStored and state.headContainers == containers
      and state.headEdges == edges(fromStored) and state.headFts == fromStored.map(s => s.id)
  }
  val bulkAll = NoHalfBakedVisibleRepo and ParallelMergeDeterministic and BulkImportEquivIncremental
  val bulkRegistered = state.registered
  val bulkRolledBack = state.phase == "rolledBack"
}

module bulk_import_real {
  import bulk_initial_import(EARLY_REGISTER = false, HASH_ONLY = false).*
}
module bulk_import_early_register {
  import bulk_initial_import(EARLY_REGISTER = true, HASH_ONLY = false).*
}
module bulk_import_hash_only {
  import bulk_initial_import(EARLY_REGISTER = false, HASH_ONLY = true).*
}
