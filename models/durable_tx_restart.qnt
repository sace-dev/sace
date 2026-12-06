// -*- mode: Bluespec; -*-

/// SACE Model 20: crash-durable transactions, monotonic unreusable `tx_id`s, session binding and
/// restart-transparent HMAC sessions (issues #98 / #99; `crates/sace-server`).
///
/// Several SGP sessions (`s1`, `s2`) may authenticate with the SAME bearer token, i.e. share one
/// `agent_id`. Every session holds a stateless HMAC-signed session token naming
/// `(agent_id, session_id)`. The server keeps:
///
///   durable (SQLite, survives every crash)
///     nextTxId    : the monotonic `tx_id` counter (persisted in the same SQLite tx as the row)
///     durableTxs  : tx_id -> { ownerSession, agentId, baseSeq, staged ops, state }
///                   state: Open | Committed | Aborted | Expired
///     idemLog     : (session, tx_id) Idempotency-Key -> the stored commit response
///     mainLog     : committed transactions, in order
///     hmacKey     : the session-token signing key (configuration, never regenerated)
///   ephemeral (RAM, wiped by every `serverCrashAndRestart`)
///     ramSessions : the verified-session cache
///
/// Clients keep their `tx_id`s and session tokens across a server crash and simply retry. The
/// `tx 25` incident: the counter lived in RAM, a restart re-issued `tx 25` to another agent, and
/// the first agent's retries landed in the stranger's transaction.
///
/// Ghost state: `held` (the exact issuances, `(tx_id, gid)`, each session was handed; a guessed
/// id carries gid -1), `issued` (every `tx_id` ever handed out, in order), `acked` (every
/// acknowledged staged op, with the crash epoch it was acked in), `idemResp` (every response a
/// commit Idempotency-Key ever produced), `aliased` / `authRejected` (latched violations).
///
/// Invariants (all exhaustive via TLC):
///   invNoTxIdReuse            : no `tx_id` is ever issued twice (`issued` strictly increasing)
///                               and `nextTxId` is above every issued id (never regresses).
///   invNoCrossSessionAliasing : no accepted stage / preview / commit / abort ever reached a tx
///                               that is not the exact issuance its session was handed -- not a
///                               tx of another session sharing the same `agent_id`, not a re-issue
///                               of a pre-crash id.
///   invAckedStageDurable      : every acknowledged staged op stays in its tx's durable row until
///                               the tx is committed (then it is in `mainLog`), aborted or expired.
///   invSessionSurvivesRestart : every valid pre-crash session token is still accepted, resolving
///                               to the same `(agent_id, session_id)`.
///   invIdempotentCommit       : no tx is committed twice and every commit Idempotency-Key always
///                               yields the same response, including retries after a crash.
///
/// Planted bugs (each a TLC [violation]):
///   dtr_bug_ram_counter_reset     the counter lives in RAM: a restart resets it to 1 and loses
///                                 open txs (`tx 25`)        -> invNoTxIdReuse, invNoCrossSessionAliasing
///   dtr_bug_agent_only_ownership  ownership checks `agent_id` only, not the session
///                                                           -> invNoCrossSessionAliasing
///   dtr_bug_drop_staged_on_crash  the tx row is durable but staged ops are RAM-only
///                                                           -> invAckedStageDurable
///   dtr_bug_ram_session_table     sessions are looked up in the RAM cache, not HMAC-verified
///                                                           -> invSessionSurvivesRestart
///   dtr_bug_idem_log_in_ram       the Idempotency-Key log is RAM-only
///                                                           -> invIdempotentCommit
module durable_tx_restart {

  const SESSIONS: Set[str]
  const AGENT_OF: str -> str    // the bearer-token identity of each session (may be shared)
  const SYMS: Set[str]
  const VALS: Set[int]
  const MAX_BEGINS: int
  const MAX_STAGES: int
  const MAX_CRASHES: int
  const BUG: str                // "none" for the real protocol

  pure val HMAC_KEY = 7
  pure val IDS = 1.to(MAX_BEGINS)

  type DTx = { owner: str, agent: str, baseSeq: int, staged: Set[(str, int)], state: str, gid: int }
  type Ident = { ok: bool, agent: str, sess: str }
  type Token = { agent: str, sess: str, key: int }
  type IdemEntry = { tx: int, gid: int, epoch: int }
  type Commit = { tx: int, gid: int, ops: Set[(str, int)] }

  // ── State ────────────────────────────────────────────────────────────────

  // durable
  var nextTxId: int
  var durableTxs: int -> DTx
  var idemLog: (str, int) -> IdemEntry
  var mainLog: List[Commit]
  var hmacKey: int
  // ephemeral
  var ramSessions: Set[str]
  // client-held / ghost
  var held: str -> Set[(int, int)]
  var issued: List[int]
  var acked: Set[(int, int, str, int, int)]   // (tx_id, gid, sym, val, crash epoch of the ack)
  var idemResp: (str, int) -> Set[int]       // responses per key once it succeeded: gid, -1 error
  var aliased: bool
  var authRejected: bool
  var stages: int
  var crashes: int
  var lastEvent: str

  // ── Session tokens ───────────────────────────────────────────────────────

  /// The token each session was issued at login (before any crash), signed with `HMAC_KEY`.
  pure def tokenOf(s: str): Token = { agent: AGENT_OF.get(s), sess: s, key: HMAC_KEY }

  /// Authenticate a request: verify the token's HMAC against the configured key (stateless), so
  /// it survives every restart. The planted bug trusts only the RAM session cache.
  def resolve(s: str): Ident = {
    val tok = tokenOf(s)
    val ok = if (BUG == "ram_session_table") ramSessions.contains(s) else tok.key == hmacKey
    { ok: ok, agent: tok.agent, sess: tok.sess }
  }

  /// Ownership: the durable row is bound to `(agent_id, session_id)`, not to the bearer token.
  pure def owns(id: Ident, r: DTx): bool =
    if (BUG == "agent_only_ownership") r.agent == id.agent
    else r.agent == id.agent and r.owner == id.sess

  def accessOk(s: str, t: int): bool =
    durableTxs.keys().contains(t) and owns(resolve(s), durableTxs.get(t))

  def openOk(s: str, t: int): bool = accessOk(s, t) and durableTxs.get(t).state == "Open"

  /// Ghost: the accepted op reached a tx other than the exact issuance `(t, g)` the session meant.
  def aliasing(s: str, t: int, g: int): bool =
    durableTxs.get(t).owner != s or durableTxs.get(t).gid != g

  /// A request refused because the tx belongs to ANOTHER session holding the SAME bearer token.
  def crossSessionSameToken(s: str, t: int): bool =
    durableTxs.keys().contains(t) and durableTxs.get(t).owner != s
      and durableTxs.get(t).agent == AGENT_OF.get(s)

  /// What a session can send: an issuance it holds, or a guessed id it was never handed.
  def targets(s: str): Set[(int, int)] =
    held.get(s).union(IDS.filter(t => not(held.get(s).exists(h => h._1 == t))).map(t => (t, -1)))

  // ── Init / frame helpers ─────────────────────────────────────────────────

  action init = all {
    nextTxId' = 1,
    durableTxs' = Map(),
    idemLog' = Map(),
    mainLog' = List(),
    hmacKey' = HMAC_KEY,
    ramSessions' = SESSIONS,
    held' = SESSIONS.mapBy(_ => Set()),
    issued' = List(),
    acked' = Set(),
    idemResp' = tuples(SESSIONS, IDS).mapBy(_ => Set()),
    aliased' = false,
    authRejected' = false,
    stages' = 0,
    crashes' = 0,
    lastEvent' = "init",
  }

  action keepDurable = all {
    nextTxId' = nextTxId, durableTxs' = durableTxs, idemLog' = idemLog, mainLog' = mainLog,
    hmacKey' = hmacKey,
  }

  action keepClient = all {
    held' = held, issued' = issued, acked' = acked, stages' = stages, crashes' = crashes,
  }

  /// 401: the token was not accepted. Nothing else changes.
  action rejectAuth = all {
    keepDurable, keepClient,
    ramSessions' = ramSessions, idemResp' = idemResp,
    aliased' = aliased, authRejected' = true,
    lastEvent' = "authRejected",
  }

  /// 403 / 404 / 409: authenticated, but the tx is not this session's (or not open).
  action refuse(s: str, t: int, ev: str): bool = all {
    keepDurable, keepClient,
    ramSessions' = ramSessions.union(Set(s)), idemResp' = idemResp,
    aliased' = aliased, authRejected' = authRejected,
    lastEvent' = if (crossSessionSameToken(s, t)) "crossSessionRefused" else ev,
  }

  // ── Client actions ───────────────────────────────────────────────────────

  /// `begin_tx`: allocate the next id from the durable counter and insert the row, in ONE SQLite
  /// tx, before answering.
  action beginTx(s: str): bool = all {
    issued.length() < MAX_BEGINS,
    if (not(resolve(s).ok)) rejectAuth
    else {
      val t = nextTxId
      val g = issued.length()
      all {
        nextTxId' = nextTxId + 1,
        durableTxs' = durableTxs.put(t, { owner: s, agent: AGENT_OF.get(s), baseSeq: mainLog.length(),
                                          staged: Set(), state: "Open", gid: g }),
        idemLog' = idemLog, mainLog' = mainLog, hmacKey' = hmacKey,
        ramSessions' = ramSessions.union(Set(s)),
        held' = held.set(s, held.get(s).union(Set((t, g)))),
        issued' = issued.append(t),
        acked' = acked, stages' = stages, crashes' = crashes,
        idemResp' = idemResp, aliased' = aliased, authRejected' = authRejected,
        lastEvent' = "began",
      }
    }
  }

  /// `write_symbol(tx_id)`: the staged op is persisted in the durable row BEFORE it is acked.
  action stageOp(s: str, t: int, g: int, sym: str, v: int): bool = all {
    stages < MAX_STAGES,
    if (not(resolve(s).ok)) rejectAuth
    else if (openOk(s, t)) {
      val r = durableTxs.get(t)
      all {
        nextTxId' = nextTxId,
        durableTxs' = durableTxs.set(t, { ...r, staged: r.staged.union(Set((sym, v))) }),
        idemLog' = idemLog, mainLog' = mainLog, hmacKey' = hmacKey,
        ramSessions' = ramSessions.union(Set(s)),
        held' = held, issued' = issued,
        acked' = acked.union(Set((t, r.gid, sym, v, crashes))),
        stages' = stages + 1, crashes' = crashes,
        idemResp' = idemResp, aliased' = (aliased or aliasing(s, t, g)), authRejected' = authRejected,
        lastEvent' = "staged",
      }
    }
    else refuse(s, t, "stageRefused"),
  }

  /// `preview_tx(tx_id)`: read-only, but still bound to the owning session.
  action previewTx(s: str, t: int, g: int): bool =
    if (not(resolve(s).ok)) rejectAuth
    else if (openOk(s, t)) all {
      keepDurable, keepClient,
      ramSessions' = ramSessions.union(Set(s)), idemResp' = idemResp,
      aliased' = (aliased or aliasing(s, t, g)), authRejected' = authRejected,
      lastEvent' = "previewed",
    }
    else refuse(s, t, "previewRefused")

  /// The server's `commit` handler (Idempotency-Key = `(session, tx_id)`). The response is stored
  /// in `idemLog` in the SAME SQLite tx as the commit, so any retry is answered from it.
  action handleCommit(s: str, t: int, g: int, retry: bool): bool = {
    val key = (s, t)
    if (not(resolve(s).ok)) rejectAuth
    else if (idemLog.keys().contains(key)) {
      val e = idemLog.get(key)
      all {
        keepDurable, keepClient,
        ramSessions' = ramSessions.union(Set(s)),
        idemResp' = idemResp.set(key, idemResp.get(key).union(Set(e.gid))),
        aliased' = aliased, authRejected' = authRejected,
        lastEvent' = if (retry and e.epoch < crashes) "idemReplayAfterCrash" else "idemReplay",
      }
    }
    else if (openOk(s, t)) {
      val r = durableTxs.get(t)
      all {
        nextTxId' = nextTxId,
        durableTxs' = durableTxs.set(t, { ...r, state: "Committed" }),
        idemLog' = idemLog.put(key, { tx: t, gid: r.gid, epoch: crashes }),
        mainLog' = mainLog.append({ tx: t, gid: r.gid, ops: r.staged }),
        hmacKey' = hmacKey,
        ramSessions' = ramSessions.union(Set(s)),
        keepClient,
        idemResp' = idemResp.set(key, idemResp.get(key).union(Set(r.gid))),
        aliased' = (aliased or aliasing(s, t, g)), authRejected' = authRejected,
        lastEvent' =
          if (acked.exists(a => a._1 == t and a._2 == r.gid and a._5 < crashes)) "committedAfterCrash"
          else "committed",
      }
    }
    else all {
      keepDurable, keepClient,
      ramSessions' = ramSessions.union(Set(s)),
      // An error before any success is not a stored response (a later success may follow);
      // an error AFTER the key succeeded is a changed response and is recorded.
      idemResp' = if (idemResp.get(key) == Set()) idemResp
                  else idemResp.set(key, idemResp.get(key).union(Set(-1))),
      aliased' = aliased, authRejected' = authRejected,
      lastEvent' = if (crossSessionSameToken(s, t)) "crossSessionRefused" else "commitRefused",
    }
  }

  /// A `commit` of a key that has not succeeded yet.
  action commitTx(s: str, t: int, g: int): bool = all {
    idemResp.get((s, t)) == Set(),
    handleCommit(s, t, g, false),
  }

  /// A client still holding its pre-crash `tx_id` and session token re-sends the same commit
  /// (same Idempotency-Key) -- e.g. its response was lost in the crash.
  action clientRetry(s: str, t: int, g: int): bool = all {
    idemResp.get((s, t)) != Set(),
    handleCommit(s, t, g, true),
  }

  /// `abort_tx(tx_id)`: the row stays (state Aborted), so its id is never reused.
  action abortTx(s: str, t: int, g: int): bool =
    if (not(resolve(s).ok)) rejectAuth
    else if (openOk(s, t)) {
      val r = durableTxs.get(t)
      all {
        nextTxId' = nextTxId,
        durableTxs' = durableTxs.set(t, { ...r, state: "Aborted" }),
        idemLog' = idemLog, mainLog' = mainLog, hmacKey' = hmacKey,
        ramSessions' = ramSessions.union(Set(s)),
        keepClient, idemResp' = idemResp,
        aliased' = (aliased or aliasing(s, t, g)), authRejected' = authRejected,
        lastEvent' = "aborted",
      }
    }
    else refuse(s, t, "abortRefused")

  /// The reaper: an open tx whose durable lease lapsed becomes Expired (the row stays).
  action expireLease(t: int): bool = all {
    durableTxs.keys().contains(t),
    durableTxs.get(t).state == "Open",
    nextTxId' = nextTxId,
    durableTxs' = durableTxs.set(t, { ...durableTxs.get(t), state: "Expired" }),
    idemLog' = idemLog, mainLog' = mainLog, hmacKey' = hmacKey,
    ramSessions' = ramSessions, keepClient, idemResp' = idemResp,
    aliased' = aliased, authRejected' = authRejected,
    lastEvent' = "expired",
  }

  /// Crash + restart: RAM is wiped; SQLite and the configured HMAC key survive. Clients keep
  /// their `tx_id`s and tokens.
  action serverCrashAndRestart = all {
    crashes < MAX_CRASHES,
    nextTxId' = if (BUG == "ram_counter_reset") 1 else nextTxId,
    durableTxs' =
      if (BUG == "ram_counter_reset")
        durableTxs.keys().filter(t => durableTxs.get(t).state != "Open").mapBy(t => durableTxs.get(t))
      else if (BUG == "drop_staged_on_crash")
        durableTxs.keys().mapBy(t => {
          val r = durableTxs.get(t)
          if (r.state == "Open") { ...r, staged: Set() } else r
        })
      else durableTxs,
    idemLog' = if (BUG == "idem_log_in_ram") Map() else idemLog,
    mainLog' = mainLog, hmacKey' = hmacKey,
    ramSessions' = Set(),
    held' = held, issued' = issued, acked' = acked, stages' = stages,
    crashes' = crashes + 1,
    idemResp' = idemResp, aliased' = aliased, authRejected' = authRejected,
    lastEvent' = "restarted",
  }

  action step = {
    nondet s = SESSIONS.oneOf()
    nondet h = targets(s).oneOf()
    nondet sym = SYMS.oneOf()
    nondet v = VALS.oneOf()
    nondet t = IDS.oneOf()
    any {
      beginTx(s),
      stageOp(s, h._1, h._2, sym, v),
      previewTx(s, h._1, h._2),
      commitTx(s, h._1, h._2),
      abortTx(s, h._1, h._2),
      expireLease(t),
      serverCrashAndRestart,
      clientRetry(s, h._1, h._2),
    }
  }

  // ── Invariants ──────────────────────────────────────────────────────────

  val invNoTxIdReuse = all {
    issued.indices().forall(i => issued.indices().forall(j => i < j implies issued[i] < issued[j])),
    issued.indices().forall(i => issued[i] < nextTxId),
  }

  val invNoCrossSessionAliasing = not(aliased)

  val invAckedStageDurable = acked.forall(a => all {
    durableTxs.keys().contains(a._1),
    durableTxs.get(a._1).gid == a._2,
    durableTxs.get(a._1).state == "Open" implies durableTxs.get(a._1).staged.contains((a._3, a._4)),
    durableTxs.get(a._1).state == "Committed" implies
      mainLog.indices().exists(i => mainLog[i].gid == a._2 and mainLog[i].ops.contains((a._3, a._4))),
  })

  val invSessionSurvivesRestart = all {
    not(authRejected),
    SESSIONS.forall(s => resolve(s) == { ok: true, agent: AGENT_OF.get(s), sess: s }),
  }

  val invIdempotentCommit = all {
    mainLog.indices().forall(i => mainLog.indices().forall(j => i < j implies mainLog[i].gid != mainLog[j].gid)),
    idemResp.keys().forall(k => idemResp.get(k).size() <= 1),
  }

  val invAll = all {
    invNoTxIdReuse, invNoCrossSessionAliasing, invAckedStageDurable, invSessionSurvivesRestart,
    invIdempotentCommit,
  }

  // ── Reachability witnesses ──────────────────────────────────────────────

  /// An op acked before the crash is committed after it, with the op in `mainLog`.
  val obsStageSurvivesCrashAndCommits = lastEvent == "committedAfterCrash"
  /// A session sharing the bearer token is refused another session's tx.
  val obsCrossSessionSameTokenRefused = lastEvent == "crossSessionRefused"
  /// A commit retried after the crash is answered from the durable Idempotency-Key log.
  val obsRetryAfterCrashIdempotent = lastEvent == "idemReplayAfterCrash" and mainLog.length() == 1
  /// A pre-crash token is accepted after the restart and a fresh id is still unique.
  val obsBeginAfterRestart = lastEvent == "began" and crashes > 0 and issued.length() == 2
}

module dtr_real {
  import durable_tx_restart(SESSIONS = Set("s1", "s2"), AGENT_OF = Map("s1" -> "A", "s2" -> "A"),
    SYMS = Set("x"), VALS = Set(1, 2), MAX_BEGINS = 2, MAX_STAGES = 2, MAX_CRASHES = 1, BUG = "none").*
}

module dtr_bug_ram_counter_reset {
  import durable_tx_restart(SESSIONS = Set("s1", "s2"), AGENT_OF = Map("s1" -> "A", "s2" -> "A"),
    SYMS = Set("x"), VALS = Set(1, 2), MAX_BEGINS = 2, MAX_STAGES = 2, MAX_CRASHES = 1, BUG = "ram_counter_reset").*
}

module dtr_bug_agent_only_ownership {
  import durable_tx_restart(SESSIONS = Set("s1", "s2"), AGENT_OF = Map("s1" -> "A", "s2" -> "A"),
    SYMS = Set("x"), VALS = Set(1, 2), MAX_BEGINS = 2, MAX_STAGES = 2, MAX_CRASHES = 1, BUG = "agent_only_ownership").*
}

module dtr_bug_drop_staged_on_crash {
  import durable_tx_restart(SESSIONS = Set("s1", "s2"), AGENT_OF = Map("s1" -> "A", "s2" -> "A"),
    SYMS = Set("x"), VALS = Set(1, 2), MAX_BEGINS = 2, MAX_STAGES = 2, MAX_CRASHES = 1, BUG = "drop_staged_on_crash").*
}

module dtr_bug_ram_session_table {
  import durable_tx_restart(SESSIONS = Set("s1", "s2"), AGENT_OF = Map("s1" -> "A", "s2" -> "A"),
    SYMS = Set("x"), VALS = Set(1, 2), MAX_BEGINS = 2, MAX_STAGES = 2, MAX_CRASHES = 1, BUG = "ram_session_table").*
}

module dtr_bug_idem_log_in_ram {
  import durable_tx_restart(SESSIONS = Set("s1", "s2"), AGENT_OF = Map("s1" -> "A", "s2" -> "A"),
    SYMS = Set("x"), VALS = Set(1, 2), MAX_BEGINS = 2, MAX_STAGES = 2, MAX_CRASHES = 1, BUG = "idem_log_in_ram").*
}
