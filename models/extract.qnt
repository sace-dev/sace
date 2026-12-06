// -*- mode: Bluespec; -*-
// SACE v3 — Model 9: re-extraction of `refs` / `contract` on every staged write
//
// Mirrors `CommitEngine::stage_write_with_contract` (`crates/sace-core/src/commit.rs`) + the
// `write_symbol` / `replace_in_symbol` SGP tools, and is proven unbounded in
// `proofs/SACE/Extract.lean`.
//
// A symbol record carries its BODY (what a type checker compiles: here its own signature `sig`
// and the calls it makes, each written against an expected callee signature) and a STORED CACHE
// derived from it: `refs` (outgoing edges) and `contract` (public face). Phase 1's check set,
// Phase 2's outgoing-dependency guard and the reverse-impact index read ONLY the cache, exactly as
// the Rust engine does. Soundness (`invMainSound`) reads ONLY bodies.
//
// Scenario (exhaustive over every interleaving of two agents, retries included): agent edits are
// body-only — add a BRAND-NEW call to `f` inside `g`, change `f`'s signature, or fix `g`'s call —
// and no agent ever writes the cache by hand (no `contract_surface`).
//
//   real                    stage_write re-extracts refs AND contract  -> main always sound
//   bugSkipRefExtract       refs stay stale (newly added call invisible) -> unsound main
//   bugSkipContractExtract  contract stays stale (face never changes)    -> unsound main
//
// Reachability: a newly added call lands cleanly when compatible; a signature change lands; a
// stale commit is re-checked after a Phase 2 retry and rejected.

module extract_core {
  const BUG_SKIP_REFS: bool
  const BUG_SKIP_CONTRACT: bool

  pure val SYMS: Set[str] = Set("f", "g")
  pure val AGENTS: Set[str] = Set("A", "B")
  pure val MAX_SIG: int = 2
  pure val MAX_RETRIES: int = 1
  pure val MAX_TXS: int = 3

  // body: `sig` + `calls` (callee -> expected signature); cache: `refs` + `contract`.
  type Entry = { sig: int, calls: str -> int, refs: Set[str], contract: int, ver: int }
  type Snap = str -> Entry
  type Tx = { phase: str, base: Snap, checked: Snap, writes: str -> Entry, checkSet: Set[str], retries: int }

  pure val ENTRY0: Entry = { sig: 0, calls: Map(), refs: Set(), contract: 0, ver: 0 }
  pure val SNAP0: Snap = SYMS.mapBy(_ => ENTRY0)
  pure val IDLE: Tx = { phase: "Idle", base: SNAP0, checked: SNAP0, writes: Map(), checkSet: Set(), retries: 0 }

  // ── Semantics: computed from BODIES only ──────────────────────────────
  pure def validSym(s: Snap, x: str): bool =
    s.get(x).calls.keys().forall(c => s.get(c).sig == s.get(x).calls.get(c))
  pure def sound(s: Snap): bool = SYMS.forall(x => validSym(s, x))

  // ── Protocol helpers: computed from the STORED cache only ─────────────
  pure def overlay(s: Snap, w: str -> Entry): Snap =
    SYMS.mapBy(x => if (w.keys().contains(x)) w.get(x) else s.get(x))
  pure def written(w: str -> Entry, x: str): bool = w.keys().contains(x)
  pure def faceChanged(s: Snap, w: str -> Entry, y: str): bool =
    written(w, y) and w.get(y).contract != s.get(y).contract
  // Reverse-impact query over STORED refs (`impacted` / SQLite `head_edges`).
  pure def impacted(s: Snap, y: str, x: str): bool = s.get(x).refs.contains(y)
  pure def checkSetOf(s: Snap, w: str -> Entry): Set[str] =
    val after = overlay(s, w)
    SYMS.filter(x => written(w, x) or w.keys().exists(y => faceChanged(s, w, y) and impacted(after, y, x)))

  // `stage_write`: re-extract the cache from the edited body (unless a bug skips it).
  pure def extract(e: Entry): Entry = {
    ...e,
    refs: if (BUG_SKIP_REFS) e.refs else e.calls.keys(),
    contract: if (BUG_SKIP_CONTRACT) e.contract else e.sig,
  }

  var main: Snap
  var seq: int
  var txs: int
  var tx: str -> Tx
  var staleRejected: bool

  action init = all {
    main' = SNAP0,
    seq' = 0,
    txs' = 0,
    tx' = AGENTS.mapBy(_ => IDLE),
    staleRejected' = false,
  }

  action unchangedExceptTx = all { main' = main, seq' = seq, txs' = txs, staleRejected' = staleRejected }

  action beginTx(a: str): bool = all {
    tx.get(a).phase == "Idle",
    txs < MAX_TXS,
    tx' = tx.set(a, { phase: "Open", base: main, checked: main, writes: Map(), checkSet: Set(), retries: 0 }),
    txs' = txs + 1,
    main' = main, seq' = seq, staleRejected' = staleRejected,
  }

  action stage(a: str, sym: str, edited: Entry): bool = all {
    tx' = tx.set(a, { ...tx.get(a), writes: tx.get(a).writes.put(sym, extract(edited)) }),
    unchangedExceptTx,
  }

  // Agent sees its base plus its own staged writes.
  def view(a: str): Snap = overlay(tx.get(a).base, tx.get(a).writes)

  // Body edit: a BRAND-NEW call to `f` inside `g`, written against `f` as the agent sees it.
  action addCall(a: str): bool = {
    val g = view(a).get("g")
    all {
      tx.get(a).phase == "Open",
      not(g.calls.keys().contains("f")),
      stage(a, "g", { ...g, calls: g.calls.put("f", view(a).get("f").sig) }),
    }
  }

  // Body edit: change `f`'s signature (no `contract_surface`).
  action changeSig(a: str): bool = {
    val f = view(a).get("f")
    all {
      tx.get(a).phase == "Open",
      f.sig < MAX_SIG,
      stage(a, "f", { ...f, sig: f.sig + 1 }),
    }
  }

  // Body edit: update `g`'s existing call to `f`'s signature as the agent sees it.
  action fixCall(a: str): bool = {
    val g = view(a).get("g")
    val fsig = view(a).get("f").sig
    all {
      tx.get(a).phase == "Open",
      g.calls.keys().contains("f"),
      g.calls.get("f") != fsig,
      stage(a, "g", { ...g, calls: g.calls.put("f", fsig) }),
    }
  }

  action submit(a: str): bool = all {
    tx.get(a).phase == "Open",
    tx.get(a).writes.keys().size() > 0,
    tx' = tx.set(a, { ...tx.get(a), phase: "NeedsCheck" }),
    unchangedExceptTx,
  }

  // Phase 1 (outside the lock): validate ONLY the cache-derived check set on `checked + writes`.
  action phase1(a: str): bool = {
    val t = tx.get(a)
    val after = overlay(t.checked, t.writes)
    val cs = checkSetOf(t.checked, t.writes)
    all {
      t.phase == "NeedsCheck",
      if (cs.forall(x => validSym(after, x))) all {
        tx' = tx.set(a, { ...t, phase: "Checked", checkSet: cs }),
        unchangedExceptTx,
      } else all {
        tx' = tx.set(a, IDLE),
        main' = main, seq' = seq, txs' = txs,
        staleRejected' = (staleRejected or t.retries > 0),
      },
    }
  }

  // Phase 2 (atomic): write conflict, outgoing-dependency face guard, incoming-dependent guard.
  action phase2(a: str): bool = {
    val t = tx.get(a)
    val w = t.writes
    val afterChk = overlay(t.checked, w)
    val afterMain = overlay(main, w)
    val conflict = w.keys().exists(s => main.get(s).ver != t.base.get(s).ver)
    // (c) every outgoing STORED dependency of every checked symbol has an unchanged face
    val outStale = t.checkSet.exists(x =>
      afterChk.get(x).refs.exists(d => not(written(w, d)) and main.get(d).contract != t.checked.get(d).contract))
    // (d) every dependent impacted AT HEAD (stored reverse edges) is unchanged and was checked
    val inStale = w.keys().exists(y => faceChanged(main, w, y) and SYMS.exists(x =>
      not(written(w, x)) and impacted(afterMain, y, x) and
      (main.get(x).ver != t.checked.get(x).ver or not(t.checkSet.contains(x)))))
    all {
      t.phase == "Checked",
      if (conflict) all {
        tx' = tx.set(a, IDLE),
        unchangedExceptTx,
      } else if (outStale or inStale) all {
        tx' = tx.set(a, if (t.retries < MAX_RETRIES) { ...t, phase: "NeedsCheck", checked: main, retries: t.retries + 1 } else IDLE),
        unchangedExceptTx,
      } else all {
        main' = SYMS.mapBy(x => if (written(w, x)) { ...w.get(x), ver: seq + 1 } else main.get(x)),
        seq' = seq + 1,
        tx' = tx.set(a, IDLE),
        txs' = txs,
        staleRejected' = staleRejected,
      },
    }
  }

  action step = {
    nondet a = AGENTS.oneOf()
    any {
      beginTx(a),
      addCall(a),
      changeSig(a),
      fixCall(a),
      submit(a),
      phase1(a),
      phase2(a),
    }
  }

  // ── Properties ────────────────────────────────────────────────────────
  val invMainSound: bool = sound(main)
  // Re-extraction keeps the stored cache equal to what the body implies.
  val invCacheConsistent: bool =
    SYMS.forall(x => main.get(x).refs == main.get(x).calls.keys() and main.get(x).contract == main.get(x).sig)

  // Reachability witnesses (checked with `quint run --invariant not(...)`).
  val obsNewCallLanded: bool = main.get("g").calls.keys().contains("f") and sound(main)
  val obsSigChangeLanded: bool = main.get("f").sig > 0 and sound(main)
  val obsNewCallThenSigChange: bool =
    main.get("g").calls.keys().contains("f") and main.get("f").sig > 0 and sound(main)
  val obsStaleRejected: bool = staleRejected
}

module extract_real {
  import extract_core(BUG_SKIP_REFS = false, BUG_SKIP_CONTRACT = false).*
}

module bugSkipRefExtract {
  import extract_core(BUG_SKIP_REFS = true, BUG_SKIP_CONTRACT = false).*
}

module bugSkipContractExtract {
  import extract_core(BUG_SKIP_REFS = false, BUG_SKIP_CONTRACT = true).*
}
