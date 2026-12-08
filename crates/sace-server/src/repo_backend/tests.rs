use super::*;

mod settle_retry_tests {
    use super::{IDEMPOTENCY_SETTLE_ATTEMPTS, retry_busy};
    use std::cell::Cell;

    /// #284: a settlement that hits `SQLITE_BUSY` is retried until it lands (bounded); any
    /// other error is returned at once.
    #[test]
    fn settlement_retries_sqlite_busy_then_lands_and_stays_bounded() {
        let calls = Cell::new(0);
        let landed = retry_busy(|| {
            calls.set(calls.get() + 1);
            if calls.get() < 3 {
                Err("backend: database is locked")
            } else {
                Ok("recorded")
            }
        });
        assert_eq!(landed, Ok("recorded"));
        assert_eq!(calls.get(), 3, "two busy attempts, then it lands");

        calls.set(0);
        let busy: Result<(), _> = retry_busy(|| {
            calls.set(calls.get() + 1);
            Err("database is busy")
        });
        assert!(busy.is_err());
        assert_eq!(calls.get(), IDEMPOTENCY_SETTLE_ATTEMPTS, "bounded");

        calls.set(0);
        let fatal: Result<(), _> = retry_busy(|| {
            calls.set(calls.get() + 1);
            Err("no such table: idempotency_keys")
        });
        assert!(fatal.is_err());
        assert_eq!(calls.get(), 1, "a non-transient error is never retried");
    }
}

use super::{LeaseLink, ReaperTick};
use crate::registry::{RegistryConfig, RepoHandle, RepoRegistry};
use crate::sgp_http::{SgpBackend, rpc_code, tool_response};
use sace_engine::{Clock, SimClock};
use sace_model::Snapshot;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;

const T0: u64 = 1_700_000_000_000;

fn test_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir()
        .join("sace-repo-backend-tests")
        .join(format!("{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A registry on a deterministic clock with one imported (empty) repo `r`.
fn repo(name: &str) -> (Arc<SimClock>, RepoRegistry, Arc<RepoHandle>, PathBuf) {
    let dir = test_dir(name);
    let clock = Arc::new(SimClock::new(T0));
    let shared: Arc<dyn Clock> = clock.clone();
    let reg = RepoRegistry::open(RegistryConfig::new(&dir), shared).unwrap();
    reg.import_snapshot(
        reg.new_entry("r", None, Vec::new()).unwrap(),
        "seed",
        Snapshot::default(),
    )
    .unwrap();
    let handle = reg.open_or_get("r").unwrap();
    (clock, reg, handle, dir)
}

fn call(handle: &RepoHandle, tool: &str, args: &Value) -> Value {
    let msg = json!({
        "jsonrpc": "2.0", "id": 7, "method": "tools/call",
        "params": { "name": tool, "arguments": args },
    });
    handle.handle_jsonrpc("session-1", &msg).unwrap()
}

fn error_code(reply: &Value) -> Option<i64> {
    reply.pointer("/error/code").and_then(Value::as_i64)
}

#[test]
fn git_pr_admission_rejects_export_and_slicing_during_red_pressure() {
    use crate::rest::RestBackend as _;

    let (_clock, registry, handle, dir) = repo("git-pr-admission");
    registry
        .config()
        .scheduler
        .set_pressure(crate::pressure::PressureLevel::Red, 0);
    for tool in ["export_pr", "slice_pr"] {
        let reply = call(&handle, tool, &json!({}));
        assert_eq!(
            error_code(&reply),
            Some(rpc_code::OVERLOADED),
            "{tool}: {reply}"
        );
        assert_eq!(reply["error"]["data"]["reason"], "pressure_red");
    }
    let state = crate::AppState::new(
        crate::ServerConfig::default(),
        Arc::new(crate::auth::TokenStore::new()),
        Arc::new(registry),
        Arc::new(crate::metrics::ServerMetrics::new()),
    );
    let request = sace_git::pr::ExportPrRequest {
        export_dir: Some(dir.join("not-created").to_string_lossy().into_owned()),
        ..sace_git::pr::ExportPrRequest::default()
    };
    let error = state.git_pr("r", &request).unwrap_err();
    assert_eq!(error.status, http::StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(error.detail.unwrap()["reason"], "pressure_red");
    assert!(!dir.join("not-created").exists());
}

/// `begin_tx` for `vm-1` with `lease_ms`; returns `(engine tx id, durable tx id)`.
fn begin(handle: &RepoHandle, lease_ms: u64) -> (u64, String) {
    let reply = call(
        handle,
        "begin_tx",
        &json!({ "agent_id": "vm-1", "lease_ms": lease_ms }),
    );
    let resp = tool_response(&reply).unwrap();
    assert_eq!(resp["ok"], json!(true), "{resp}");
    let tx_id = resp["result"]["tx_id"].as_u64().unwrap();
    let durable = resp["result"]["lease"]["durable_tx_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(resp["result"]["lease"]["lease_ms"], json!(lease_ms));
    (tx_id, durable)
}

fn lease_deadline(handle: &RepoHandle, durable: &str) -> u64 {
    handle
        .tx_store()
        .list_active(None)
        .unwrap()
        .into_iter()
        .find(|m| m.tx_id == durable)
        .unwrap()
        .lease_expires_at_ms
}

#[test]
fn sgp_lease_expiry_refuses_late_commit_then_reaper_tears_down_both_sides() {
    let (clock, _reg, h, dir) = repo("lease-expiry");
    let pins_before = h.store().stats().active_pins;
    let (tx_id, durable) = begin(&h, 100);
    assert_eq!(
        h.sgp_lease(tx_id),
        Some(LeaseLink {
            durable_tx_id: durable.clone(),
            agent_id: "vm-1".into(),
            lease_ms: 100,
        })
    );
    assert_eq!(lease_deadline(&h, &durable), T0 + 100);
    // Engine pin + durable pin, and the handle is busy (never LRU-evicted).
    assert_eq!(h.store().stats().active_pins, pins_before + 2);
    assert_eq!((h.sgp().open_tx_count(), h.active_txs()), (1, 1));

    // While more than half the lease is left, activity costs no SQLite write ...
    clock.advance(40);
    let _ = call(&h, "rebase_tx", &json!({ "tx_id": tx_id }));
    assert_eq!(lease_deadline(&h, &durable), T0 + 100);
    // ... past half-life the next tx-scoped call renews it (heartbeat on activity).
    clock.advance(20);
    let _ = call(&h, "rebase_tx", &json!({ "tx_id": tx_id }));
    assert_eq!(lease_deadline(&h, &durable), T0 + 60 + 100);

    // Lapsed but NOT yet reaped: the late commit is refused with the lease-expired code.
    clock.advance(150);
    let late = call(&h, "commit", &json!({ "tx_id": tx_id, "message": "late" }));
    assert_eq!(error_code(&late), Some(rpc_code::LEASE_EXPIRED), "{late}");
    assert_eq!(late.pointer("/error/data/http_status"), Some(&json!(410)));
    let late_write = call(
        &h,
        "write_symbol",
        &json!({ "tx_id": tx_id, "symbol_id": "x", "body": "y" }),
    );
    assert_eq!(error_code(&late_write), Some(rpc_code::LEASE_EXPIRED));
    assert_eq!(h.tx_store().list_active(None).unwrap().len(), 1);
    assert_eq!(h.sgp().open_tx_count(), 1, "the reaper owns the teardown");

    // One reaper tick releases the durable row AND aborts + unpins the engine tx.
    let tick = h.reaper_tick().unwrap();
    assert_eq!(
        tick,
        ReaperTick {
            leases_reaped: 1,
            sgp_txs_aborted: 1,
            live_leases: 0,
        }
    );
    assert!(h.tx_store().list_active(None).unwrap().is_empty());
    assert_eq!((h.sgp().open_tx_count(), h.active_txs()), (0, 0));
    assert_eq!(h.store().stats().active_pins, pins_before, "no pin leaks");
    assert_eq!(h.sgp_lease(tx_id), None);
    // Idempotent: a second tick has nothing left to do.
    assert_eq!(h.reaper_tick().unwrap(), ReaperTick::default());
    drop(h);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn abort_and_out_of_band_row_deletion_close_both_sides() {
    let (clock, _reg, h, dir) = repo("lease-abort");
    let pins_before = h.store().stats().active_pins;

    // `abort` over SGP deletes the durable row too.
    let (tx_id, _durable) = begin(&h, 10_000);
    let aborted = call(&h, "abort", &json!({ "tx_id": tx_id }));
    assert_eq!(tool_response(&aborted).unwrap()["ok"], json!(true));
    assert!(h.tx_store().list_active(None).unwrap().is_empty());
    assert_eq!(h.store().stats().active_pins, pins_before);
    assert_eq!(h.active_txs(), 0);

    // A row deleted behind SGP's back (REST `DELETE /tx/{id}`, another reaper): the next
    // call is refused, and the reaper reconciles the orphaned engine tx.
    let (tx_id, durable) = begin(&h, 10_000);
    h.tx_store().abort_tx(&durable, "vm-1").unwrap();
    clock.advance(6_000); // past half-life: the next call re-checks the row
    let refused = call(&h, "rebase_tx", &json!({ "tx_id": tx_id }));
    assert_eq!(error_code(&refused), Some(rpc_code::LEASE_EXPIRED));
    let tick = h.reaper_tick().unwrap();
    assert_eq!((tick.leases_reaped, tick.sgp_txs_aborted), (0, 1));
    assert_eq!((h.sgp().open_tx_count(), h.active_txs()), (0, 0));
    assert_eq!(h.store().stats().active_pins, pins_before);

    // Invalid lease lengths are refused before any tx is opened.
    for bad in [
        json!(0),
        json!("soon"),
        json!(crate::tx_store::MAX_LEASE_MS + 1),
    ] {
        let reply = call(
            &h,
            "begin_tx",
            &json!({ "agent_id": "vm-1", "lease_ms": bad }),
        );
        assert_eq!(
            error_code(&reply),
            Some(rpc_code::INVALID_PARAMS),
            "{reply}"
        );
    }
    assert_eq!(h.sgp().open_tx_count(), 0);
    drop(h);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn calls_on_a_committing_tx_are_refused_busy() {
    let (_clock, _reg, h, dir) = repo("lease-busy");
    let (tx_id, _durable) = begin(&h, 10_000);
    let (guard, snapshot) = h.sgp().begin_commit(tx_id).unwrap();
    assert_eq!(snapshot.map(|tx| tx.tx_id), Some(tx_id));
    for tool in ["write_symbol", "commit", "abort"] {
        let reply = call(
            &h,
            tool,
            &json!({ "tx_id": tx_id, "symbol_id": "x", "body": "y" }),
        );
        assert_eq!(
            error_code(&reply),
            Some(rpc_code::TX_BUSY),
            "{tool}: {reply}"
        );
    }
    // The reaper never tears down a tx mid-commit, even when its row is gone.
    let durable = h.sgp_lease(tx_id).unwrap().durable_tx_id;
    h.tx_store().abort_tx(&durable, "vm-1").unwrap();
    assert_eq!(h.reaper_tick().unwrap().sgp_txs_aborted, 0);
    assert_eq!(h.sgp().open_tx_count(), 1);
    drop(guard);
    assert_eq!(h.reaper_tick().unwrap().sgp_txs_aborted, 1);
    assert_eq!(h.sgp().open_tx_count(), 0);
    drop(h);
    let _ = std::fs::remove_dir_all(dir);
}

mod read_pool_tests {
    use super::{ToolCall, is_pooled_read, pooled_reads::PooledReads, registered_tools};
    use crate::registry::{RegistryConfig, RepoHandle, RepoRegistry};
    use crate::sgp_http::{SgpBackend, tool_response};
    use sace_engine::{Clock, ObjectStore, SimClock};
    use sace_model::{
        Commit, Container, Contract, DependencyEdge, EdgeKind, Snapshot, SymbolVersion,
    };
    use sace_sgp::tool_registry::ToolDescriptor;
    use sace_store_sqlite::SqliteStore;
    use serde_json::{Value, json};
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::mpsc;
    use std::time::Duration;

    /// Readers racing the held writer lock (the issue asks for 16+).
    const READERS: usize = 24;

    fn sym(id: &str, ctr: &str, body: &str, calls: &[&str]) -> SymbolVersion {
        let mut sv = SymbolVersion {
            symbol_id: id.into(),
            alive: true,
            language: "test".into(),
            kind: "function".into(),
            display_name: id.into(),
            namespace: "value".into(),
            container_id: ctr.into(),
            parent_id: None,
            visibility: "pub".into(),
            body: body.into(),
            doc: format!("{id} helper"),
            contract: Contract::new("test", format!("fn {id}()")),
            refs: calls
                .iter()
                .map(|to| DependencyEdge {
                    to: (*to).to_string(),
                    kind: EdgeKind::Calls,
                })
                .collect(),
            order_rank: 0,
            body_hash: String::new(),
            version_hash: String::new(),
            body_commit: String::new(),
            meta_commit: String::new(),
            last_commit: String::new(),
            sym_ver: 0,
            source_line: None,
        };
        sv.rehash();
        sv
    }

    /// `alpha` called by `beta` (same file) and `gamma` (another file).
    fn seed_snapshot() -> Snapshot {
        let syms = [
            sym("alpha", "ctr_a", "fn alpha() {}", &[]),
            sym("beta", "ctr_a", "fn beta() { alpha() }", &["alpha"]),
            sym("gamma", "ctr_b", "fn gamma() { alpha() }", &["alpha"]),
        ];
        let mut containers = BTreeMap::new();
        for (cid, path) in [("ctr_a", "src/a.test"), ("ctr_b", "src/b.test")] {
            let mut ctr = Container::new(cid, "test", "module", path, false);
            ctr.members = syms
                .iter()
                .filter(|sv| sv.container_id == cid)
                .map(|sv| sv.symbol_id.clone())
                .collect();
            ctr.rehash();
            containers.insert(cid.to_string(), ctr);
        }
        let symbols = syms
            .into_iter()
            .map(|sv| (sv.symbol_id.clone(), sv))
            .collect();
        Snapshot::from_maps(symbols, containers)
    }

    fn seeded(name: &str) -> (RepoRegistry, Arc<RepoHandle>, PathBuf) {
        let dir = std::env::temp_dir()
            .join("sace-read-pool-tests")
            .join(format!("{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let clock: Arc<dyn Clock> = Arc::new(SimClock::new(1_700_000_000_000));
        let reg = RepoRegistry::open(RegistryConfig::new(&dir), clock).unwrap();
        reg.import_snapshot(
            reg.new_entry("r", None, Vec::new()).unwrap(),
            "seed",
            seed_snapshot(),
        )
        .unwrap();
        let handle = reg.open_or_get("r").unwrap();
        (reg, handle, dir)
    }

    fn msg(tool: &str, args: &Value) -> Value {
        json!({
            "jsonrpc": "2.0", "id": 9, "method": "tools/call",
            "params": { "name": tool, "arguments": args },
        })
    }

    fn call_as(handle: &RepoHandle, session: &str, tool: &str, args: &Value) -> Value {
        handle.handle_jsonrpc(session, &msg(tool, args)).unwrap()
    }

    /// The `ToolResponse` of a reply, asserting the call succeeded without any `SQLite`
    /// contention leaking into it.
    fn ok_response(tool: &str, reply: &Value) -> Value {
        let text = reply.to_string().to_lowercase();
        assert!(
            !text.contains("database is locked") && !text.contains("sqlite_busy"),
            "{tool}: {reply}"
        );
        let resp = tool_response(reply).unwrap_or_else(|| panic!("{tool}: {reply}"));
        assert_eq!(resp["ok"], json!(true), "{tool}: {resp}");
        resp
    }

    /// Another agent's commit, landed through its OWN writer connection: `symbol`'s body
    /// becomes `body` on `main`.
    fn external_commit(db: &Path, symbol: &str, body: &str) {
        let mut writer = SqliteStore::open(db, 4).unwrap();
        let head = writer.get_commit(&writer.get_ref("main").unwrap()).unwrap();
        let snap = writer.get_snapshot(&head.snapshot_id).unwrap();
        let mut symbols = snap.symbols.clone();
        let sv = symbols.get_mut(symbol).unwrap();
        sv.body = body.to_string();
        sv.rehash();
        let next = Snapshot::from_maps(symbols, snap.containers.clone());
        let commit = Commit::new(
            vec![head.commit_id.clone()],
            next.snapshot_id.clone(),
            "other-agent",
            head.seq + 1,
            BTreeSet::from([symbol.to_string()]),
        );
        sace_engine::store::commit_snapshot_onto(
            &mut writer,
            "main",
            Some((&head, &snap)),
            next,
            commit,
        )
        .unwrap();
    }

    /// One reader's tx-free calls (every one takes the pooled read path).
    fn reader_calls() -> Vec<(&'static str, Value)> {
        vec![
            ("read_symbol", json!({ "symbol_id": "alpha" })),
            ("search_symbols", json!({ "query": "alp" })),
            (
                "search_symbols",
                json!({ "query": "alpha helper", "mode": "semantic" }),
            ),
            ("log_commits", json!({ "limit": 5 })),
            ("callers", json!({ "symbol_id": "alpha" })),
            ("grep_graph", json!({ "pattern": "alpha" })),
            ("list_containers", json!({})),
            ("head", json!({ "tx_id": null })),
        ]
    }

    #[test]
    fn pooled_reads_finish_while_a_stateful_call_holds_the_server_lock_and_writer() {
        let (_reg, h, dir) = seeded("parallel");
        let db = h.entry().db_path.clone();
        let calls = reader_calls();
        let (sent, received) = mpsc::channel();
        std::thread::scope(|scope| {
            // A stateful call in flight: the server lock AND the runtime's one writer
            // connection are held until every pooled read below has answered. (Inside the
            // scope closure, so a failed assertion releases them before the scope joins.)
            let inner = h.sgp().lock();
            let writer = h.sgp().store_lock();
            // Meanwhile another agent commits 8 times through its own writer connection.
            let committer = scope.spawn(|| {
                for i in 0..8 {
                    external_commit(
                        &db,
                        "gamma",
                        &format!("fn gamma() {{ alpha(); /* {i} */ }}"),
                    );
                }
            });
            for reader in 0..READERS {
                let sent = sent.clone();
                let (h, calls) = (&h, &calls);
                scope.spawn(move || {
                    // Every 4th reader shares ONE session (parallel calls on one SGP session).
                    let session = if reader % 4 == 0 {
                        "shared-session".to_string()
                    } else {
                        format!("reader-{reader}")
                    };
                    for (tool, args) in calls {
                        let reply = call_as(h, &session, tool, args);
                        if sent.send((*tool, reply)).is_err() {
                            return;
                        }
                    }
                });
            }
            drop(sent);
            for _ in 0..READERS * calls.len() {
                let (tool, reply) = received
                    .recv_timeout(Duration::from_mins(2))
                    .expect("a tx-free read blocked behind the held server lock / writer");
                let resp = ok_response(tool, &reply);
                if tool == "read_symbol" {
                    assert_eq!(resp["result"]["symbol"]["body"], json!("fn alpha() {}"));
                }
            }
            committer.join().unwrap();
            drop(writer);
            drop(inner);
        });
        // Every external commit landed, and pooled reads see the newest one at once.
        let log = ok_response(
            "log_commits",
            &call_as(&h, "late", "log_commits", &json!({})),
        );
        assert_eq!(log["result"]["commits"].as_array().map(Vec::len), Some(9));
        let gamma = ok_response(
            "read_symbol",
            &call_as(&h, "late", "read_symbol", &json!({ "symbol_id": "gamma" })),
        );
        assert_eq!(
            gamma["result"]["symbol"]["body"],
            json!("fn gamma() { alpha(); /* 7 */ }")
        );
        drop(h);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn tx_scoped_reads_stay_on_the_stateful_path() {
        let (_reg, h, dir) = seeded("tx-reads");
        let begun = ok_response(
            "begin_tx",
            &call_as(&h, "s", "begin_tx", &json!({ "agent_id": "vm-1" })),
        );
        let tx_id = begun["result"]["tx_id"].as_u64().unwrap();
        let read = json!({ "symbol_id": "alpha", "tx_id": tx_id });
        let (sent, received) = mpsc::channel();
        std::thread::scope(|scope| {
            let inner = h.sgp().lock();
            let (h, read) = (&h, &read);
            scope.spawn(move || {
                let _ = sent.send(call_as(h, "s", "read_symbol", read));
            });
            // The tx read needs the stateful server: it waits for the held lock ...
            assert!(received.recv_timeout(Duration::from_millis(300)).is_err());
            drop(inner);
            // ... and answers from the tx once it is released.
            let reply = received.recv_timeout(Duration::from_mins(1)).unwrap();
            let resp = ok_response("read_symbol", &reply);
            assert_eq!(resp["result"]["symbol"]["symbol_id"], json!("alpha"));
        });
        ok_response(
            "abort",
            &call_as(&h, "s", "abort", &json!({ "tx_id": tx_id })),
        );
        drop(h);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn shown(resp: &Value) -> Vec<String> {
        resp.get("warnings")
            .and_then(|w| w.get("shown"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .map(|w| w["symbol_id"].as_str().unwrap().to_string())
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn one_warning_cursor_per_session_spans_pooled_and_stateful_calls() {
        let (_reg, h, dir) = seeded("warnings");
        let db = h.entry().db_path.clone();
        // A pooled read records `alpha` in session `s`'s cursor ...
        let read = ok_response(
            "read_symbol",
            &call_as(&h, "s", "read_symbol", &json!({ "symbol_id": "alpha" })),
        );
        assert!(shown(&read).is_empty());
        external_commit(&db, "alpha", "fn alpha() { /* v2 */ }");
        // ... so the session's next STATEFUL call (begin_tx) delivers the stale warning once.
        let begun = ok_response(
            "begin_tx",
            &call_as(&h, "s", "begin_tx", &json!({ "agent_id": "vm-1" })),
        );
        assert_eq!(shown(&begun), ["alpha"]);
        assert!(begun["result"].get("active_siblings").is_none(), "{begun}");
        let tx_id = begun["result"]["tx_id"].as_u64().unwrap();
        let again = ok_response("head", &call_as(&h, "s", "head", &json!({})));
        assert!(shown(&again).is_empty(), "delivered once: {again}");
        // Reverse: a tx-scoped (stateful) read of `beta` records it; the next POOLED call of
        // the session warns after another agent changes `beta`. Other sessions never do.
        ok_response(
            "read_symbol",
            &call_as(
                &h,
                "s",
                "read_symbol",
                &json!({ "symbol_id": "beta", "tx_id": tx_id }),
            ),
        );
        external_commit(&db, "beta", "fn beta() { alpha(); alpha() }");
        let log = ok_response("log_commits", &call_as(&h, "s", "log_commits", &json!({})));
        assert_eq!(shown(&log), ["beta"]);
        let other = ok_response("log_commits", &call_as(&h, "t", "log_commits", &json!({})));
        assert!(shown(&other).is_empty());
        ok_response(
            "abort",
            &call_as(&h, "s", "abort", &json!({ "tx_id": tx_id })),
        );
        drop(h);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn batch_discovery_reader_calls() -> [(&'static str, Value); 4] {
        [
            (
                "search_symbols",
                json!({ "queries": ["alp", "alpha", "gamma"], "limit": 2 }),
            ),
            (
                "search_symbols",
                json!({ "queries": ["alpha", "gamma"], "mode": "hybrid", "include_deps": true }),
            ),
            (
                "grep_graph",
                json!({ "patterns": ["alpha", "gamma"], "max_matches_per_pattern": 1 }),
            ),
            (
                "read_container",
                json!({ "paths": ["src/a.test", "missing.test"], "bodies": true }),
            ),
        ]
    }

    #[test]
    fn pooled_replies_match_the_stateful_path_byte_for_byte() {
        let (_reg, h, dir) = seeded("parity");
        external_commit(
            &h.entry().db_path.clone(),
            "gamma",
            "fn gamma() { alpha(); }",
        );
        let head = ok_response("head", &call_as(&h, "x", "head", &json!({})));
        let head_commit = head["result"]["commit_id"].clone();
        let cases = [
            ("head", json!({})),
            ("head", json!({ "ref": "no-such-ref" })),
            ("list_containers", json!({ "prefix": "src/" })),
            ("search_symbols", json!({ "query": "a" })),
            (
                "search_symbols",
                json!({ "query": "alpha helper", "mode": "semantic" }),
            ),
            (
                "search_symbols",
                json!({ "query": "gamma", "mode": "hybrid" }),
            ),
            ("grep_graph", json!({ "pattern": "alpha" })),
            ("read_symbol", json!({ "symbol_id": "beta" })),
            ("read_symbol", json!({ "symbol_id": "missing" })),
            (
                "read_symbols",
                json!({ "symbol_ids": ["alpha", "beta", "missing"], "include_outline": true, "include_deps": true, "include_imports": true }),
            ),
            (
                "read_neighborhood",
                json!({ "symbol_ids": ["alpha", "beta", "missing"], "caller_depth": 2 }),
            ),
            ("read_container", json!({ "path": "src/a.test" })),
            (
                "read_container",
                json!({ "path": "src/a.test", "bodies": true }),
            ),
            ("callers", json!({ "symbol_id": "alpha" })),
            ("read_dependency", json!({ "symbol_id": "dep:none" })),
            ("log_commits", json!({ "limit": 3 })),
            ("commit_info", json!({})),
            ("diff_refs", json!({ "commit_id": head_commit })),
            ("list_branches", json!({})),
            ("find_impacted_tests", json!({ "symbol_ids": ["alpha"] })),
            ("preview_merge", json!({ "commits": [head_commit] })),
            ("graph_health", json!({})),
            ("graph_health", json!({ "top": 1, "ref": "no-such-ref" })),
            ("audit_bloat", json!({})),
            ("suggest_split", json!({ "path": "src/a.test" })),
            ("cleanup_status", json!({ "limit": 1 })),
            ("list_unresolved", json!({})),
            (
                "list_unresolved",
                json!({ "path_prefix": "src/", "limit": 1, "language": "rust" }),
            ),
        ];
        let mut covered = BTreeSet::new();
        let batch_cases = batch_discovery_reader_calls();
        for (i, (tool, args)) in cases.iter().chain(&batch_cases).enumerate() {
            let request = msg(tool, args);
            assert!(
                is_pooled_read(&ToolCall::parse(&request).unwrap()),
                "{tool}"
            );
            covered.insert(*tool);
            let pooled = h.handle_jsonrpc(&format!("pooled-{i}"), &request).unwrap();
            if i >= cases.len() || *tool == "cleanup_status" {
                let _ = ok_response(tool, &pooled);
            }
            let (stateful, _, _) = h.sgp().dispatch_runtime_rpc(
                h.adapter().as_ref(),
                &format!("stateful-{i}"),
                &request,
            );
            assert_eq!(Some(pooled), stateful, "{tool} {args}");
        }
        assert_eq!(
            covered,
            registered_tools(ToolDescriptor::pooled_read)
                .into_iter()
                .collect()
        );
        // #39's audit tools really answer on the pooled path (not merely identical errors).
        for tool in ["graph_health", "list_unresolved"] {
            let request = msg(tool, &json!({}));
            assert!(
                is_pooled_read(&ToolCall::parse(&request).unwrap()),
                "{tool}"
            );
            let resp = ok_response(tool, &call_as(&h, "audit", tool, &json!({})));
            assert!(resp["result"].is_object(), "{tool}: {resp}");
        }
        // No `arguments` at all: both paths default them to `{}`.
        let bare = json!({ "jsonrpc": "2.0", "id": "b", "method": "tools/call",
                           "params": { "name": "log_commits" } });
        let pooled = h.handle_jsonrpc("bare-1", &bare);
        let (stateful, _, _) = h
            .sgp()
            .dispatch_runtime_rpc(h.adapter().as_ref(), "bare-2", &bare);
        assert_eq!(pooled, stateful);
        drop(h);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn only_tx_free_read_tools_are_routed_to_the_pool() {
        for (tool, args, pooled) in [
            ("read_symbol", json!({ "symbol_id": "a" }), true),
            (
                "read_symbol",
                json!({ "symbol_id": "a", "tx_id": null }),
                true,
            ),
            (
                "read_symbol",
                json!({ "symbol_id": "a", "tx_id": 4 }),
                false,
            ),
            (
                "read_symbol",
                json!({ "symbol_id": "a", "tx_id": "4" }),
                false,
            ),
            ("callers", json!({ "symbol_id": "a", "tx_id": 4 }), false),
            ("find_impacted_tests", json!({ "tx_id": 4 }), false),
            ("graph_health", json!({}), true),
            ("list_unresolved", json!({ "tx_id": null }), true),
            ("list_unresolved", json!({ "tx_id": 4 }), false),
            ("write_symbol", json!({ "symbol_id": "a" }), false),
            ("begin_tx", json!({}), false),
            ("gc_sweep", json!({}), false),
            ("export_git", json!({ "out_dir": "x" }), false),
            ("merge_branches", json!({ "commits": [] }), false),
            ("run_tests", json!({ "command": "true" }), false),
        ] {
            let request = msg(tool, &args);
            let call = ToolCall::parse(&request).unwrap();
            assert_eq!(is_pooled_read(&call), pooled, "{tool} {args}");
        }
    }

    #[test]
    fn pooled_store_view_refuses_every_write() {
        let store = SqliteStore::open_in_memory(2).unwrap();
        let mut view = PooledReads(&store);
        let snap = seed_snapshot();
        assert!(view.put_snapshot(snap.clone()).is_err());
        assert!(
            view.put_commit(Commit::new(
                Vec::new(),
                snap.snapshot_id.clone(),
                "a",
                1,
                BTreeSet::new()
            ))
            .is_err()
        );
        assert!(view.cas_ref("main", None, "c".into()).is_err());
        assert!(view.delete_ref("main").is_err());
        assert!(view.pin_snapshot("p", snap.snapshot_id.clone()).is_err());
        assert!(view.narrow_pin("p", snap.snapshot_id.clone()).is_err());
        assert!(view.record_git_sha("abc1234", "c").is_err());
        assert!(
            view.record_git_ref_cursor("origin-main", "abc1234", "c")
                .is_err()
        );
        assert!(
            view.commit_git_sync(
                sace_engine::GitSyncLanding::Ref {
                    ref_name: "origin-main",
                    expected: None,
                    commit_id: "c",
                },
                "abc1234",
            )
            .is_err()
        );
        assert!(view.record_runtime_edges(&[]).is_err());
        assert_eq!(view.gc_sweep(), 0);
        view.unpin("p");
        assert!(store.list_refs().is_empty(), "nothing reached the store");
    }

    /// #296: `PooledReads` answers the reads the trait DEFAULTS (`resolve_git_sha` to `None`,
    /// `get_git_ref_cursor` to `None`) from its inner store. The impl is generated from the
    /// trait's single method list, so a read added later is forwarded at compile time.
    #[test]
    fn pooled_store_view_forwards_defaulted_reads() {
        let mut store = sace_engine::MemoryStore::default();
        let sha = "abc1234def5678abc1234def5678abc1234def56";
        store.record_git_sha(sha, "commit-1").unwrap();
        store
            .record_git_ref_cursor("origin-main", sha, "commit-1")
            .unwrap();
        let view = PooledReads(&store);
        assert_eq!(
            view.resolve_git_sha(&sha[..9]).unwrap().as_deref(),
            Some("commit-1")
        );
        assert_eq!(
            view.get_git_ref_cursor("origin-main").unwrap(),
            Some((sha.to_string(), "commit-1".to_string()))
        );
        assert_eq!(view.supports_delta_commit(), store.supports_delta_commit());
    }

    #[test]
    fn export_git_runs_off_the_server_lock_one_export_at_a_time() {
        let (_reg, h, dir) = seeded("export");
        let out = dir.join("export-out");
        let export = json!({ "out_dir": out.to_string_lossy() });
        let (sent, received) = mpsc::channel();
        std::thread::scope(|scope| {
            // A stateful call holds the server lock and the writer: the export still answers.
            let inner = h.sgp().lock();
            let writer = h.sgp().store_lock();
            let sent_first = sent.clone();
            let (hr, export_ref) = (&h, &export);
            scope.spawn(move || {
                let _ = sent_first.send(call_as(hr, "admin", "export_git", export_ref));
            });
            let pooled = received
                .recv_timeout(Duration::from_mins(1))
                .expect("export_git blocked behind the held server lock / writer");
            drop(writer);
            drop(inner);
            // Same reply as the stateful path gives (fresh sessions, same out_dir).
            let (stateful, _, _) = h.sgp().dispatch_runtime_rpc(
                h.adapter().as_ref(),
                "admin-stateful",
                &msg("export_git", &export),
            );
            let pooled_text = tool_response(&pooled).unwrap();
            assert_eq!(Some(pooled_text), stateful.as_ref().and_then(tool_response));
            // While one export runs (its slot is held), a second export queues ...
            let slot = h.sgp().export_slot();
            scope.spawn(move || {
                let _ = sent.send(call_as(hr, "admin-2", "export_git", export_ref));
            });
            assert!(received.recv_timeout(Duration::from_millis(300)).is_err());
            // ... but reads of every session do not.
            ok_response(
                "read_symbol",
                &call_as(
                    &h,
                    "reader",
                    "read_symbol",
                    &json!({ "symbol_id": "alpha" }),
                ),
            );
            drop(slot);
            received.recv_timeout(Duration::from_mins(1)).unwrap();
        });
        drop(h);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Issue #64: tx-scoped reads, staging calls and `preview_tx` run detached from the
    /// runtime's server lock and writer connection; slow adapter work runs on a compiler-pool
    /// worker; the same tx is staged by one call at a time.
    mod detached_tx {
        use super::super::{SGP_MAX_IDLE_READERS, SGP_MAX_RETRIES, registered_tools};
        use super::{call_as, ok_response, seed_snapshot};
        use crate::compiler_pool::CompilerPoolConfig;
        use crate::registry::{LiveRouters, RegistryConfig, RepoHandle, RepoRegistry};
        use crate::sgp_http::{rpc_code, tool_response};
        use sace_engine::{Clock, CompatClass, LanguageAdapter, SimClock, SoundnessMode};
        use sace_model::{
            ContainerId, Contract, DependencyEdge, Diagnostic, ProjectedContainer, Snapshot,
            SymbolId, SymbolVersion,
        };
        use sace_sgp::tool_registry::ToolDescriptor;
        use serde_json::{Value, json};
        use std::collections::{BTreeMap, BTreeSet};
        use std::path::PathBuf;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Condvar, Mutex, mpsc};
        use std::time::Duration;

        /// Bound on waiting for a gated call to be entered (or a reply to arrive).
        const PATIENCE: Duration = Duration::from_mins(1);
        /// Hang guard of a call that must never wait for another agent's held adapter call:
        /// half the gate's own bound (~[`PATIENCE`]), so a call queued behind the held one can
        /// only answer after this guard has failed the test. Never a performance budget.
        const UNBLOCKED: Duration = Duration::from_secs(30);

        /// Holds every gated adapter call until the test opens it.
        #[derive(Default)]
        struct Gate {
            open: Mutex<bool>,
            opened: Condvar,
            validation_only: AtomicBool,
        }

        impl Gate {
            fn wait(&self) {
                // Bounded (~PATIENCE) without reading a clock: 20 ms waits.
                let mut open = self.open.lock().unwrap();
                for _ in 0..PATIENCE.as_millis() / 20 {
                    if *open {
                        break;
                    }
                    open = self
                        .opened
                        .wait_timeout(open, Duration::from_millis(20))
                        .unwrap()
                        .0;
                }
            }

            fn release(&self) {
                *self.open.lock().unwrap() = true;
                self.opened.notify_all();
            }

            /// Hold every LATER gated call again.
            fn close(&self) {
                *self.open.lock().unwrap() = false;
            }
        }

        enum CommitValidation {
            Paused(mpsc::Sender<()>),
            Finished(Value),
        }

        /// A slow adapter instance: `analyze_symbol` and `validate_scoped` report
        /// `(instance, method)` on `entered`, then block until the gate opens, holding this
        /// instance's `pipe` (one call at a time, like one stdio sidecar).
        struct GatedAdapter {
            name: String,
            gate: Arc<Gate>,
            entered: Mutex<mpsc::Sender<(String, &'static str)>>,
            pipe: Mutex<()>,
            commit_validation: Option<mpsc::Sender<CommitValidation>>,
        }

        impl GatedAdapter {
            fn hold(&self, method: &'static str) {
                let _pipe = self.pipe.lock().unwrap();
                let _ = self
                    .entered
                    .lock()
                    .unwrap()
                    .send((self.name.clone(), method));
                self.gate.wait();
            }
        }

        impl LanguageAdapter for GatedAdapter {
            fn language(&self) -> &'static str {
                "test"
            }
            fn soundness_mode(&self) -> SoundnessMode {
                SoundnessMode::StaticSound
            }
            fn compute_derived_writes(
                &self,
                _snapshot: &Snapshot,
                _writes: &BTreeMap<SymbolId, SymbolVersion>,
            ) -> BTreeMap<SymbolId, SymbolVersion> {
                BTreeMap::new()
            }
            fn classify_compat(&self, old: &Contract, new: &Contract) -> CompatClass {
                if old.contract_hash == new.contract_hash {
                    CompatClass::Identical
                } else {
                    CompatClass::Breaking
                }
            }
            fn impacted(&self, _snapshot: &Snapshot, _target: &SymbolId) -> BTreeSet<SymbolId> {
                BTreeSet::new()
            }
            fn validate_scoped(
                &self,
                overlay: &Snapshot,
                to_check: &BTreeSet<SymbolId>,
            ) -> Result<(), Vec<Diagnostic>> {
                if let Some(events) = &self.commit_validation {
                    if self.name.starts_with("worker-")
                        && to_check.contains("beta")
                        && overlay
                            .symbols
                            .get("beta")
                            .is_some_and(|symbol| symbol.body.contains("hold validation"))
                    {
                        let (resume, held) = mpsc::channel();
                        if events.send(CommitValidation::Paused(resume)).is_ok() {
                            let _ = held.recv_timeout(PATIENCE);
                        }
                    }
                } else {
                    self.hold("validate_scoped");
                }
                Ok(())
            }
            fn project_container(
                &self,
                _snapshot: &Snapshot,
                _container_id: &ContainerId,
            ) -> Result<ProjectedContainer, String> {
                Err("projection unsupported by the gated test adapter".into())
            }
            fn analyze_symbol(
                &self,
                _overlay: &Snapshot,
                symbol: &SymbolVersion,
            ) -> Result<(BTreeSet<DependencyEdge>, Contract), String> {
                let contract = if self.commit_validation.is_some() {
                    if symbol.symbol_id == "alpha" {
                        // Editing alpha changes the dependency face checked by beta.
                        Contract::new("test", symbol.body.clone())
                    } else {
                        symbol.contract.clone()
                    }
                } else {
                    if !self.gate.validation_only.load(Ordering::Relaxed) {
                        self.hold("analyze_symbol");
                    }
                    symbol.contract.clone()
                };
                Ok((symbol.refs.clone(), contract))
            }
            /// Held like a slow Rust plan over a huge workspace (#281); plans nothing.
            fn plan_move_containers(
                &self,
                _snapshot: &Snapshot,
                _moves: &[sace_engine::ContainerMoveRequest],
            ) -> Result<sace_engine::MovePlan, String> {
                self.hold("plan_move_containers");
                Ok(sace_engine::MovePlan::default())
            }
            /// One whole-file symbol per path, so `write_file` stages on the detached path.
            fn import_files(
                &self,
                repo_root: &str,
                rel_paths: &[String],
            ) -> Result<Snapshot, String> {
                let mut symbols = BTreeMap::new();
                let mut containers = BTreeMap::new();
                for path in rel_paths {
                    let file = std::path::Path::new(repo_root).join(path);
                    let body = std::fs::read_to_string(file).map_err(|e| e.to_string())?;
                    let slug = path.replace(['/', '.'], "_");
                    let (cid, sid) = (format!("ctr_{slug}"), format!("sym_{slug}"));
                    let mut ctr = sace_model::Container::new(&cid, "test", "module", path, false);
                    ctr.members = vec![sid.clone()];
                    ctr.rehash();
                    symbols.insert(sid.clone(), super::sym(&sid, &cid, &body, &[]));
                    containers.insert(cid, ctr);
                }
                Ok(Snapshot::from_maps(symbols, containers))
            }
        }

        /// A seeded repo whose guard and pool workers are distinct [`GatedAdapter`]s sharing
        /// one gate.
        struct Gated {
            _reg: RepoRegistry,
            h: Arc<RepoHandle>,
            dir: PathBuf,
            gate: Arc<Gate>,
            entered: mpsc::Receiver<(String, &'static str)>,
            rt: tokio::runtime::Runtime,
        }

        impl Drop for Gated {
            fn drop(&mut self) {
                self.gate.release();
                let _ = std::fs::remove_dir_all(&self.dir);
            }
        }

        impl Gated {
            fn open(name: &str, compiler: CompilerPoolConfig) -> Self {
                Self::open_with_adapter(name, compiler, None)
            }

            fn open_with_adapter(
                name: &str,
                compiler: CompilerPoolConfig,
                commit_validation: Option<&mpsc::Sender<CommitValidation>>,
            ) -> Self {
                let dir = std::env::temp_dir()
                    .join("sace-detached-tx-tests")
                    .join(format!("{name}-{}", std::process::id()));
                let _ = std::fs::remove_dir_all(&dir);
                std::fs::create_dir_all(&dir).unwrap();
                let clock: Arc<dyn Clock> = Arc::new(SimClock::new(1_700_000_000_000));
                let mut config = RegistryConfig::new(&dir);
                config.compiler = compiler;
                let reg = RepoRegistry::open(config, clock).unwrap();
                reg.import_snapshot(
                    reg.new_entry("r", None, Vec::new()).unwrap(),
                    "seed",
                    seed_snapshot(),
                )
                .unwrap();
                let h = reg.open_or_get("r").unwrap();
                let gate = Arc::new(Gate::default());
                let (sent, entered) = mpsc::channel();
                let adapter = |name: String| -> Arc<dyn LanguageAdapter> {
                    Arc::new(GatedAdapter {
                        name,
                        gate: Arc::clone(&gate),
                        entered: Mutex::new(sent.clone()),
                        pipe: Mutex::new(()),
                        commit_validation: commit_validation.cloned(),
                    })
                };
                let workers = (0..h.worker_count())
                    .map(|i| adapter(format!("worker-{i}")))
                    .collect();
                h.install_routers(
                    LiveRouters {
                        guard: adapter("guard".into()),
                        fast: adapter("fast".into()),
                        workers,
                    },
                    h.adapter_specs(),
                );
                let rt = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                    .unwrap();
                Self {
                    _reg: reg,
                    h,
                    dir,
                    gate,
                    entered,
                    rt,
                }
            }

            /// `(instance, method)` of the next gated adapter call.
            fn next_entered(&self) -> (String, &'static str) {
                self.entered
                    .recv_timeout(PATIENCE)
                    .expect("no gated adapter call was entered")
            }

            fn begin(&self, session: &str) -> u64 {
                self.begin_on(session, "main")
            }

            fn begin_on(&self, session: &str, target_ref: &str) -> u64 {
                let begun = ok_response(
                    "begin_tx",
                    &call_as(
                        &self.h,
                        session,
                        "begin_tx",
                        &json!({ "agent_id": session, "ref": target_ref }),
                    ),
                );
                begun["result"]["tx_id"].as_u64().unwrap()
            }

            fn write(&self, session: &str, tx_id: u64, symbol_id: &str, body: &str) {
                ok_response(
                    "write_symbol",
                    &call_as(
                        &self.h,
                        session,
                        "write_symbol",
                        &json!({ "tx_id": tx_id, "symbol_id": symbol_id, "body": body }),
                    ),
                );
            }

            /// Run `tool` on another thread (inside the Tokio runtime's context, like the HTTP
            /// transport's `spawn_blocking` workers); its reply arrives on the receiver.
            fn spawn_call<'scope>(
                &self,
                scope: &'scope std::thread::Scope<'scope, '_>,
                session: &'static str,
                tool: &'static str,
                args: Value,
            ) -> mpsc::Receiver<Value> {
                let (sent, received) = mpsc::channel();
                let (h, runtime) = (Arc::clone(&self.h), self.rt.handle().clone());
                scope.spawn(move || {
                    let _ctx = runtime.enter();
                    let _ = sent.send(call_as(&h, session, tool, &args));
                });
                received
            }

            /// `tool`'s reply, run on its own thread while another agent's adapter call is held
            /// at the gate (or holds the compiler pool). A call that waited for the held one
            /// could not answer before the gate opens, which the test only does afterwards, so
            /// it trips the [`UNBLOCKED`] hang guard instead of racing a wall-clock budget.
            fn unblocked(&self, session: &'static str, tool: &'static str, args: &Value) -> Value {
                std::thread::scope(|scope| {
                    let reply = self.spawn_call(scope, session, tool, args.clone());
                    reply.recv_timeout(UNBLOCKED).unwrap_or_else(|_| {
                        // Let the stuck call (and this scope's join) finish, then fail.
                        self.gate.release();
                        panic!("{tool} waited for another agent's held adapter call");
                    })
                })
            }
        }

        fn rpc_error_code(reply: &Value) -> Option<i64> {
            reply.pointer("/error/code").and_then(Value::as_i64)
        }

        #[test]
        fn another_agents_slow_staging_never_blocks_begin_abort_or_reads() {
            let g = Gated::open("stage-unblocked", CompilerPoolConfig::default());
            let _ctx = g.rt.enter();
            let tx_a = g.begin("agent-a");
            let tx_b = g.begin("agent-b");
            std::thread::scope(|scope| {
                let staged = g.spawn_call(
                    scope,
                    "agent-a",
                    "write_symbol",
                    json!({ "tx_id": tx_a, "symbol_id": "alpha", "body": "fn alpha() { 1 }" }),
                );
                // Agent A is now inside the (slow) adapter, on the fast AST staging lane (issue
                // #100: never a compiler-pool worker).
                let (instance, method) = g.next_entered();
                assert_eq!(instance, "fast", "{instance} ran {method}");

                // Agent B: begin_tx, tx-scoped read, tx-free read, staging its OWN tx's
                // bookkeeping and abort all answer at once.
                let begun = g.unblocked("agent-b", "begin_tx", &json!({}));
                let tx_c = ok_response("begin_tx", &begun)["result"]["tx_id"]
                    .as_u64()
                    .unwrap();
                let read = g.unblocked(
                    "agent-b",
                    "read_symbol",
                    &json!({ "symbol_id": "alpha", "tx_id": tx_b }),
                );
                let read = ok_response("read_symbol", &read);
                assert_eq!(read["result"]["symbol"]["body"], json!("fn alpha() {}"));
                let read = g.unblocked("agent-b", "read_symbol", &json!({ "symbol_id": "beta" }));
                ok_response("read_symbol", &read);
                for tool in registered_tools(ToolDescriptor::tx_detached_read) {
                    if tool == "read_dependency" {
                        continue;
                    }
                    let args = json!({ "tx_id": tx_b, "symbol_id": "alpha", "symbol_ids": ["alpha"], "query": "alp",
                        "pattern": "alpha", "target": "main" });
                    // A lock wait would last until the gate opens.
                    g.unblocked("agent-b", tool, &args);
                }
                let aborted = g.unblocked("agent-b", "abort", &json!({ "tx_id": tx_c }));
                ok_response("abort", &aborted);
                // ... all while A's call is still blocked in the adapter.
                assert!(
                    staged.try_recv().is_err(),
                    "A finished before the gate opened"
                );

                g.gate.release();
                let reply = staged.recv_timeout(PATIENCE).unwrap();
                ok_response("write_symbol", &reply);
            });
            // A's write landed on its tx; B's tx never saw it; `main` is untouched.
            let mine = ok_response(
                "read_symbol",
                &call_as(
                    &g.h,
                    "agent-a",
                    "read_symbol",
                    &json!({ "symbol_id": "alpha", "tx_id": tx_a }),
                ),
            );
            assert_eq!(mine["result"]["symbol"]["body"], json!("fn alpha() { 1 }"));
            let theirs = ok_response(
                "read_symbol",
                &call_as(
                    &g.h,
                    "agent-b",
                    "read_symbol",
                    &json!({ "symbol_id": "alpha", "tx_id": tx_b }),
                ),
            );
            assert_eq!(theirs["result"]["symbol"]["body"], json!("fn alpha() {}"));
            assert_eq!(g.h.sgp().open_tx_count(), 2);
        }

        /// #281: a slow `plan_move_containers` (a dry run over a 44-crate workspace) ran under
        /// the runtime lock and stalled every other agent's `head` / `begin_tx` / reads for its
        /// whole duration. It now runs on a detached tx copy, off the lock.
        #[test]
        fn a_slow_plan_move_containers_never_blocks_head_begin_or_reads() {
            let g = Gated::open("plan-move-unblocked", CompilerPoolConfig::default());
            let _ctx = g.rt.enter();
            let tx_a = g.begin("agent-a");
            let tx_b = g.begin("agent-b");
            std::thread::scope(|scope| {
                let planned = g.spawn_call(
                    scope,
                    "agent-a",
                    "plan_move_containers",
                    json!({ "tx_id": tx_a, "moves": [{ "from_path": "src/a.test", "to_path": "src/moved/a.test" }] }),
                );
                let (_, method) = g.next_entered();
                assert_eq!(method, "plan_move_containers");

                ok_response("head", &g.unblocked("agent-b", "head", &json!({})));
                let begun = g.unblocked("agent-b", "begin_tx", &json!({}));
                let tx_c = ok_response("begin_tx", &begun)["result"]["tx_id"]
                    .as_u64()
                    .unwrap();
                let read = g.unblocked(
                    "agent-b",
                    "read_container",
                    &json!({ "container_id": "ctr_a" }),
                );
                ok_response("read_container", &read);
                let read = g.unblocked(
                    "agent-b",
                    "read_symbol",
                    &json!({ "symbol_id": "alpha", "tx_id": tx_b }),
                );
                ok_response("read_symbol", &read);
                ok_response(
                    "abort",
                    &g.unblocked("agent-b", "abort", &json!({ "tx_id": tx_c })),
                );
                assert!(
                    planned.try_recv().is_err(),
                    "the plan finished before the gate opened"
                );

                g.gate.release();
                let reply = planned.recv_timeout(PATIENCE).unwrap();
                let plan = ok_response("plan_move_containers", &reply);
                assert_eq!(plan["result"]["dry_run"], json!(true));
            });
            // The dry run staged nothing and left both txs open.
            assert_eq!(g.h.sgp().open_tx_count(), 2);
        }

        #[test]
        fn a_second_mutation_or_commit_on_a_staging_tx_is_busy_and_no_write_is_lost() {
            let g = Gated::open("stage-busy", CompilerPoolConfig::default());
            let _ctx = g.rt.enter();
            let tx = g.begin("agent-a");
            std::thread::scope(|scope| {
                let staged = g.spawn_call(
                    scope,
                    "agent-a",
                    "write_symbol",
                    json!({ "tx_id": tx, "symbol_id": "alpha", "body": "fn alpha() { 1 }" }),
                );
                g.next_entered();
                for (tool, args) in [
                    ("commit", json!({ "tx_id": tx, "message": "racing" })),
                    (
                        "write_symbol",
                        json!({ "tx_id": tx, "symbol_id": "beta", "body": "fn beta() { 2 }" }),
                    ),
                    (
                        "replace_in_symbol",
                        json!({ "tx_id": tx, "symbol_id": "alpha", "old": "{}", "new": "{ 3 }" }),
                    ),
                    (
                        "delete_symbol",
                        json!({ "tx_id": tx, "symbol_id": "gamma" }),
                    ),
                    (
                        "stage_batch",
                        json!({ "tx_id": tx, "ops": [{ "op": "delete_symbol", "symbol_id": "gamma" }] }),
                    ),
                    ("rebase_tx", json!({ "tx_id": tx })),
                ] {
                    let reply = g.unblocked("agent-a", tool, &args);
                    assert_eq!(
                        rpc_error_code(&reply),
                        Some(rpc_code::TX_BUSY),
                        "{tool}: {reply}"
                    );
                }
                // Reads of the same tx still answer (from the tx as it was before the stage).
                let read = g.unblocked(
                    "agent-a",
                    "read_symbol",
                    &json!({ "symbol_id": "alpha", "tx_id": tx }),
                );
                let read = ok_response("read_symbol", &read);
                assert_eq!(read["result"]["symbol"]["body"], json!("fn alpha() {}"));
                g.gate.release();
                ok_response("write_symbol", &staged.recv_timeout(PATIENCE).unwrap());
            });
            // The in-flight write landed, the refused ones staged nothing, and it commits.
            let read = ok_response(
                "read_symbol",
                &call_as(
                    &g.h,
                    "agent-a",
                    "read_symbol",
                    &json!({ "symbol_id": "gamma", "tx_id": tx }),
                ),
            );
            assert_eq!(
                read["result"]["symbol"]["body"],
                json!("fn gamma() { alpha() }")
            );
            let diff = ok_response(
                "diff_tx",
                &call_as(&g.h, "agent-a", "diff_tx", &json!({ "tx_id": tx })),
            );
            assert_eq!(
                diff["result"]["summary"]["symbols_modified"],
                json!(1),
                "{diff}"
            );
            ok_response(
                "commit",
                &call_as(
                    &g.h,
                    "agent-a",
                    "commit",
                    &json!({ "tx_id": tx, "message": "landed" }),
                ),
            );
            let main = ok_response(
                "read_symbol",
                &call_as(
                    &g.h,
                    "agent-a",
                    "read_symbol",
                    &json!({ "symbol_id": "alpha" }),
                ),
            );
            assert_eq!(main["result"]["symbol"]["body"], json!("fn alpha() { 1 }"));
            assert_eq!(g.h.sgp().open_tx_count(), 0);
        }

        #[test]
        fn abort_during_an_off_lock_stage_lands_nothing_and_reports_tx_not_found() {
            let g = Gated::open("stage-abort", CompilerPoolConfig::default());
            let _ctx = g.rt.enter();
            let tx = g.begin("agent-a");
            std::thread::scope(|scope| {
                let staged = g.spawn_call(
                    scope,
                    "agent-a",
                    "write_symbol",
                    json!({ "tx_id": tx, "symbol_id": "alpha", "body": "fn alpha() { 1 }" }),
                );
                g.next_entered();
                let aborted = g.unblocked("agent-a", "abort", &json!({ "tx_id": tx }));
                ok_response("abort", &aborted);
                assert_eq!(g.h.sgp().open_tx_count(), 0);
                g.gate.release();
                let reply = staged.recv_timeout(PATIENCE).unwrap();
                let resp = tool_response(&reply).unwrap();
                assert_eq!(resp["ok"], json!(false), "{resp}");
                assert_eq!(
                    resp["result"]["error"],
                    json!(format!("tx not found: {tx}"))
                );
            });
            assert_eq!(g.h.sgp().open_tx_count(), 0);
            // Nothing leaked: `main` is untouched and a fresh tx stages and reads normally.
            let main = ok_response(
                "read_symbol",
                &call_as(
                    &g.h,
                    "agent-a",
                    "read_symbol",
                    &json!({ "symbol_id": "alpha" }),
                ),
            );
            assert_eq!(main["result"]["symbol"]["body"], json!("fn alpha() {}"));
            let next = g.begin("agent-a");
            ok_response(
                "write_symbol",
                &call_as(
                    &g.h,
                    "agent-a",
                    "write_symbol",
                    &json!({ "tx_id": next, "symbol_id": "alpha", "body": "fn alpha() { 2 }" }),
                ),
            );
        }

        #[test]
        fn write_file_validation_tracks_a_worker_and_budget_until_it_exits_after_abort() {
            use crate::scheduler::COMPILE_WEIGHT_MB;

            let g = Gated::open("validation-accounting", CompilerPoolConfig::default());
            g.gate.validation_only.store(true, Ordering::Relaxed);
            let _ctx = g.rt.enter();
            let tx = g.begin("agent-a");
            let pool = g.h.compiler_pool();
            let scheduler = g.h.sgp().scheduler();
            std::thread::scope(|scope| {
                let staged = g.spawn_call(scope, "agent-a", "write_file", json!({
                    "tx_id": tx, "path": "src/metrics.test", "content": "fn metrics() {}", "validate": true
                }));
                let entered = g.next_entered();
                let in_flight = (
                    pool.active_workers(),
                    pool.idle_workers(),
                    scheduler.snapshot().used_mb,
                );
                let aborted = call_as(&g.h, "agent-a", "abort", &json!({"tx_id": tx}));
                let after_abort = (pool.active_workers(), scheduler.snapshot().used_mb);
                g.gate.release();
                assert_eq!(entered, ("fast".to_owned(), "validate_scoped"));
                assert_eq!(in_flight, (1, pool.max_workers(), COMPILE_WEIGHT_MB));
                ok_response("abort", &aborted);
                assert_eq!(after_abort, (1, COMPILE_WEIGHT_MB));
                let reply = staged.recv_timeout(PATIENCE).unwrap();
                assert_eq!(tool_response(&reply).unwrap()["ok"], false, "{reply}");
            });
            assert_eq!(pool.active_workers(), 0);
            assert!(scheduler.snapshot().is_drained());
        }

        #[test]
        fn slow_preview_tx_runs_on_a_pool_worker_and_never_blocks_other_agents() {
            let g = Gated::open("preview", CompilerPoolConfig::default());
            let _ctx = g.rt.enter();
            let tx_a = g.begin("agent-a");
            // Stage with the gate open, then close it for the preview's validation.
            g.gate.release();
            ok_response(
                "delete_symbol",
                &call_as(
                    &g.h,
                    "agent-a",
                    "delete_symbol",
                    &json!({ "tx_id": tx_a, "symbol_id": "gamma" }),
                ),
            );
            while g.entered.try_recv().is_ok() {}
            g.gate.close();
            std::thread::scope(|scope| {
                let preview =
                    g.spawn_call(scope, "agent-a", "preview_tx", json!({ "tx_id": tx_a }));
                let (instance, method) = g.next_entered();
                assert!(instance.starts_with("worker-"), "{instance} ran {method}");
                let begun = g.unblocked("agent-b", "begin_tx", &json!({}));
                let tx_b = ok_response("begin_tx", &begun)["result"]["tx_id"]
                    .as_u64()
                    .unwrap();
                let read = g.unblocked(
                    "agent-b",
                    "read_symbol",
                    &json!({ "symbol_id": "alpha", "tx_id": tx_b }),
                );
                ok_response("read_symbol", &read);
                let aborted = g.unblocked("agent-b", "abort", &json!({ "tx_id": tx_b }));
                ok_response("abort", &aborted);
                assert!(preview.try_recv().is_err());
                g.gate.release();
                let report = ok_response("preview_tx", &preview.recv_timeout(PATIENCE).unwrap());
                assert_eq!(report["result"]["would_commit"], json!(true), "{report}");
            });
        }

        #[test]
        fn exhausting_commit_retries_does_not_block_an_unrelated_commit() {
            let (sent, events) = mpsc::channel();
            let g = Gated::open_with_adapter(
                "commit-unblocked",
                CompilerPoolConfig {
                    max_workers: 2,
                    ..CompilerPoolConfig::default()
                },
                Some(&sent),
            );
            let _ctx = g.rt.enter();
            ok_response(
                "create_branch",
                &call_as(
                    &g.h,
                    "agent-a",
                    "create_branch",
                    &json!({ "name": "side", "from_ref": "main" }),
                ),
            );
            let slow = g.begin("agent-a");
            let other_ref = g.begin_on("agent-c", "side");
            g.write(
                "agent-a",
                slow,
                "beta",
                "fn beta() { alpha(); /* hold validation */ }",
            );
            g.write(
                "agent-c",
                other_ref,
                "gamma",
                "fn gamma() { alpha(); /* side */ }",
            );

            std::thread::scope(|scope| {
                let (h, runtime) = (Arc::clone(&g.h), g.rt.handle().clone());
                scope.spawn(move || {
                    let _ctx = runtime.enter();
                    let reply = call_as(&h, "agent-a", "commit", &json!({ "tx_id": slow }));
                    let _ = sent.send(CommitValidation::Finished(reply));
                });

                // Move the dependency every time the slow commit validates, through the
                // initial attempt and all optimistic retries. Each edit lands through SGP.
                for attempt in 0..=SGP_MAX_RETRIES {
                    let CommitValidation::Paused(resume) = events.recv_timeout(PATIENCE).unwrap()
                    else {
                        panic!("commit stopped before validation attempt {attempt}");
                    };
                    let edit = g.begin("agent-b");
                    g.write(
                        "agent-b",
                        edit,
                        "alpha",
                        &format!("fn alpha() {{ {attempt} }}"),
                    );
                    ok_response(
                        "commit",
                        &call_as(&g.h, "agent-b", "commit", &json!({ "tx_id": edit })),
                    );
                    drop(resume);
                }

                // After retry exhaustion the caller may be asked to rebase. If it continues
                // validating, it must leave the unrelated ref free to commit meanwhile.
                let (resume, finished) = match events.recv_timeout(PATIENCE).unwrap() {
                    CommitValidation::Paused(resume) => (Some(resume), None),
                    CommitValidation::Finished(reply) => (None, Some(reply)),
                };
                let other = g.spawn_call(scope, "agent-c", "commit", json!({ "tx_id": other_ref }));
                let result = other.recv_timeout(Duration::from_secs(5));
                drop(resume);
                ok_response(
                    "commit",
                    &result.expect("unrelated ref blocked behind exhausted commit retries"),
                );

                let finished = finished.unwrap_or_else(|| {
                    let CommitValidation::Finished(reply) = events.recv_timeout(PATIENCE).unwrap()
                    else {
                        panic!("the slow commit kept retrying after the final attempt");
                    };
                    reply
                });
                let response = tool_response(&finished).unwrap();
                if response["ok"] == json!(false) {
                    assert_eq!(
                        response["result"]["needs_rebase"],
                        json!(true),
                        "{response}"
                    );
                    assert_eq!(response["result"]["tx_alive"], json!(true), "{response}");
                }
            });
        }

        #[test]
        fn a_saturated_pool_refuses_preview_but_the_fast_lane_still_stages() {
            let g = Gated::open(
                "overloaded",
                CompilerPoolConfig {
                    max_workers: 1,
                    max_queue_depth: 0,
                    retry_after_secs: 3,
                },
            );
            g.gate.release();
            let _ctx = g.rt.enter();
            let tx = g.begin("agent-a");
            let held = g.rt.block_on(g.h.compiler_pool().acquire()).unwrap();
            // Issue #100: staging never takes a compiler worker (fast AST lane), so it lands
            // at once while the pool is saturated; only the compiler-bound preview is refused.
            let staged = g.unblocked(
                "agent-a",
                "write_symbol",
                &json!({ "tx_id": tx, "symbol_id": "beta", "body": "fn beta() { 2 }" }),
            );
            ok_response("write_symbol", &staged);
            {
                let (tool, args) = ("preview_tx", json!({ "tx_id": tx }));
                let reply = call_as(&g.h, "agent-a", tool, &args);
                assert_eq!(
                    rpc_error_code(&reply),
                    Some(rpc_code::OVERLOADED),
                    "{tool}: {reply}"
                );
                assert_eq!(
                    reply["error"]["data"]["retry_after_secs"],
                    json!(3),
                    "{reply}"
                );
                assert_eq!(reply["error"]["data"]["tx_alive"], json!(true), "{reply}");
            }
            assert_eq!(g.h.sgp().open_tx_count(), 1);
            drop(held);
            // The refused stage left no busy mark behind: the retry stages.
            ok_response(
                "write_symbol",
                &call_as(
                    &g.h,
                    "agent-a",
                    "write_symbol",
                    &json!({ "tx_id": tx, "symbol_id": "alpha", "body": "fn alpha() { 1 }" }),
                ),
            );
        }

        /// Every routed staging tool runs on the detached path without a store write being
        /// refused (`PooledReads`) and leaves its effect on the stateful tx.
        #[test]
        fn every_detached_staging_tool_only_reads_the_store() {
            let g = Gated::open("stage-tools", CompilerPoolConfig::default());
            g.gate.release();
            let _ctx = g.rt.enter();
            let tx = g.begin("agent-a");
            let calls = [
                (
                    "write_symbol",
                    json!({ "symbol_id": "alpha", "body": "fn alpha() { 1 }" }),
                ),
                (
                    "replace_in_symbol",
                    json!({ "symbol_id": "alpha", "old": "1", "new": "2" }),
                ),
                (
                    "replace_in_graph",
                    json!({ "from": "alpha", "to": "alpha", "dry_run": true }),
                ),
                (
                    "rename_symbol",
                    json!({ "symbol_id": "beta", "new_name": "beta2", "update_references": false }),
                ),
                (
                    "rename_symbol",
                    json!({ "symbol_id": "gamma", "new_name": "gamma2" }),
                ),
                (
                    "move_symbol",
                    json!({ "symbol_id": "beta", "container_id": "ctr_b" }),
                ),
                ("delete_symbol", json!({ "symbol_id": "gamma" })),
                (
                    "create_container",
                    json!({ "path": "src/new_mod.test", "language": "test" }),
                ),
                (
                    "create_symbol",
                    json!({ "path": "src/new_mod.test", "body": "fn fresh() {}", "name": "fresh",
                        "kind": "function", "namespace": "value", "contract_surface": "fn fresh()" }),
                ),
                (
                    "update_container_imports",
                    json!({ "path": "src/new_mod.test", "external_imports": ["use x;"] }),
                ),
                (
                    "stage_batch",
                    json!({ "ops": [{ "op": "write_symbol", "symbol_id": "alpha", "body": "fn alpha() { 4 }" }] }),
                ),
                (
                    "write_file",
                    json!({ "path": "src/whole.test", "content": "fn whole() {}" }),
                ),
                ("delete_container", json!({ "path": "src/new_mod.test" })),
                ("move_containers", json!({ "moves": [] })),
            ];
            let mut seen = BTreeSet::new();
            for (tool, mut args) in calls {
                assert!(ToolDescriptor::of(tool).tx_detached_stage(), "{tool}");
                seen.insert(tool);
                args["tx_id"] = json!(tx);
                let reply = call_as(&g.h, "agent-a", tool, &args);
                let text = reply.to_string();
                assert!(
                    !text.contains("pooled read path is read-only"),
                    "{tool}: {reply}"
                );
                assert!(!text.contains("tx not found"), "{tool}: {reply}");
                if tool == "write_file" {
                    ok_response(tool, &reply);
                }
            }
            assert_eq!(
                seen.len(),
                // `run_codegen` needs a configured generator: covered by its own test.
                registered_tools(ToolDescriptor::tx_detached_stage).len() - 1,
                "every staging tool is exercised"
            );
            let read = ok_response(
                "read_symbol",
                &call_as(
                    &g.h,
                    "agent-a",
                    "read_symbol",
                    &json!({ "symbol_id": "alpha", "tx_id": tx }),
                ),
            );
            assert_eq!(read["result"]["symbol"]["body"], json!("fn alpha() { 4 }"));
            let whole = ok_response(
                "read_symbol",
                &call_as(
                    &g.h,
                    "agent-a",
                    "read_symbol",
                    &json!({ "symbol_id": "sym_src_whole_test", "tx_id": tx }),
                ),
            );
            assert_eq!(whole["result"]["symbol"]["body"], json!("fn whole() {}"));
        }

        #[test]
        fn readers_share_one_dep_cache_and_idle_readers_stay_bounded() {
            let g = Gated::open("reader-bound", CompilerPoolConfig::default());
            g.gate.release();
            let tx = g.begin("agent-a");
            let (h, rt) = (&g.h, g.rt.handle());
            std::thread::scope(|scope| {
                for i in 0..4 * SGP_MAX_IDLE_READERS {
                    scope.spawn(move || {
                        let _ctx = rt.enter();
                        let args = if i % 2 == 0 {
                            json!({ "symbol_id": "alpha" })
                        } else {
                            json!({ "symbol_id": "alpha", "tx_id": tx })
                        };
                        ok_response(
                            "read_symbol",
                            &call_as(h, &format!("s{i}"), "read_symbol", &args),
                        );
                    });
                }
            });
            let idle = g.h.sgp().idle_readers();
            assert!(
                (1..=SGP_MAX_IDLE_READERS).contains(&idle),
                "{idle} idle readers"
            );
            assert!(g.h.sgp().readers_share_dep_cache());
        }
    }
}

mod sibling_additions_tests {
    use crate::registry::{RegistryConfig, RepoHandle, RepoRegistry};
    use crate::sgp_http::{SgpBackend, tool_response};
    use sace_engine::{Clock, SimClock};
    use serde_json::{Value, json};
    use std::path::PathBuf;
    use std::sync::Arc;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir()
            .join("sace-sibling-additions-tests")
            .join(format!("{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Repo `r`: `settings.toml` (`[alpha]`, `[beta]`) and `other.toml` (`[gamma]`).
    fn seeded(name: &str) -> (RepoRegistry, Arc<RepoHandle>, PathBuf) {
        let root = scratch(&format!("{name}-repo"));
        std::fs::write(
            root.join("settings.toml"),
            "[alpha]\nx = 1\n\n[beta]\ny = 2\n",
        )
        .unwrap();
        std::fs::write(root.join("other.toml"), "[gamma]\nz = 3\n").unwrap();
        let data = scratch(&format!("{name}-data"));
        let clock: Arc<dyn Clock> = Arc::new(SimClock::new(1_700_000_000_000));
        let reg = RepoRegistry::open(RegistryConfig::new(&data), clock).unwrap();
        let builtins = vec![("config".to_string(), vec!["builtin".to_string()])];
        reg.import_repo_with_adapters("r", &root, "seed", builtins)
            .unwrap();
        let handle = reg.open_or_get("r").unwrap();
        (reg, handle, root)
    }

    /// The `ToolResponse` of one successful `tools/call` by `session`.
    fn call(handle: &RepoHandle, session: &str, tool: &str, args: &Value) -> Value {
        let msg = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": tool, "arguments": args },
        });
        let reply = handle.handle_jsonrpc(session, &msg).unwrap();
        let resp = tool_response(&reply).unwrap_or_else(|| panic!("{tool}: {reply}"));
        assert_eq!(resp["ok"], json!(true), "{tool}: {resp}");
        resp
    }

    /// `call` from a blocking thread inside the Tokio runtime, as `sace-server` runs SGP calls,
    /// so `commit` takes the two-phase `RepoCommitter` path.
    async fn call_pooled(
        handle: &Arc<RepoHandle>,
        session: &'static str,
        tool: &'static str,
        args: Value,
    ) -> Value {
        let handle = Arc::clone(handle);
        tokio::task::spawn_blocking(move || call(&handle, session, tool, &args))
            .await
            .unwrap()
    }

    /// `session` lands one new `[name]` table in `path` (begin, create, two-phase commit) and
    /// returns the commit's `ToolResponse`.
    async fn land(
        handle: &Arc<RepoHandle>,
        session: &'static str,
        path: &'static str,
        name: &'static str,
    ) -> Value {
        let begun = call_pooled(handle, session, "begin_tx", json!({ "agent_id": session })).await;
        let tx = begun["result"]["tx_id"].as_u64().unwrap();
        let create = json!({
            "tx_id": tx, "path": path, "display_name": format!("[{name}]"),
            "body": format!("[{name}]\nv = 1\n"),
        });
        call_pooled(handle, session, "create_symbol", create).await;
        let committed = call_pooled(handle, session, "commit", json!({ "tx_id": tx })).await;
        assert!(
            committed["result"]["two_phase"].is_object(),
            "the commit must take the two-phase path: {committed}"
        );
        committed
    }

    fn sibling_names(resp: &Value) -> Vec<String> {
        resp["warnings"]["sibling_additions"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .map(|item| item["name"].as_str().unwrap().to_string())
                    .collect()
            })
            .unwrap_or_default()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pooled_reads_track_containers_and_own_two_phase_commits_stay_silent() {
        let (_reg, handle, root) = seeded("hosted");
        let found = call_pooled(&handle, "me", "search_symbols", json!({ "query": "alpha" })).await;
        let alpha = found["result"]["matches"][0]["symbol_id"]
            .as_str()
            .unwrap()
            .to_string();
        // A pooled (detached) read of `[alpha]` tracks `settings.toml` for session `me`.
        let read = call_pooled(&handle, "me", "read_symbol", json!({ "symbol_id": alpha })).await;
        assert!(sibling_names(&read).is_empty(), "{read}");

        // A teammate adds a public table there and another in the unread `other.toml`.
        land(&handle, "mate", "settings.toml", "delta").await;
        land(&handle, "mate", "other.toml", "far").await;
        let told = call_pooled(&handle, "me", "head", json!({})).await;
        let names = sibling_names(&told);
        assert_eq!(names.len(), 1, "{told}");
        assert!(names[0].contains("delta"), "{told}");
        assert!(told["warnings"]["note"].is_string(), "{told}");
        let quiet = call_pooled(&handle, "me", "head", json!({})).await;
        assert!(quiet.get("warnings").is_none(), "delivered once: {quiet}");

        // `me` lands its own table in the container it read: not reported, on the commit
        // reply (the two-phase path) or after it.
        let own = land(&handle, "me", "settings.toml", "epsilon").await;
        assert!(sibling_names(&own).is_empty(), "{own}");
        let after = call_pooled(&handle, "me", "head", json!({})).await;
        assert!(sibling_names(&after).is_empty(), "{after}");

        drop(handle);
        let _ = std::fs::remove_dir_all(root);
    }
}

mod test_slot_tests {
    use super::{TestSlotPool, is_cargo_run, slot_target_dir};
    use crate::registry::{RegistryConfig, RepoHandle, RepoRegistry};
    use crate::sgp_http::{SgpBackend, tool_response};
    use sace_engine::{Clock, SimClock};
    use sace_model::Snapshot;
    use serde_json::{Value, json};
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, mpsc};
    use std::time::Duration;

    /// Upper bound of every wait below: only ever reached when the code under test is broken.
    const PATIENCE: Duration = Duration::from_secs(90);

    fn slot_test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir()
            .join("sace-test-slot-tests")
            .join(format!("{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A registry with one imported (empty) repo allowing `slots` concurrent Cargo runs.
    fn slotted_repo(name: &str, slots: usize) -> (RepoRegistry, Arc<RepoHandle>, PathBuf) {
        let dir = slot_test_dir(name);
        let mut config = RegistryConfig::new(dir.join("data"));
        config.test_slots_per_repo = slots;
        let clock: Arc<dyn Clock> = Arc::new(SimClock::new(1_700_000_000_000));
        let reg = RepoRegistry::open(config, clock).unwrap();
        reg.import_snapshot(
            reg.new_entry(name, None, Vec::new()).unwrap(),
            "seed",
            Snapshot::default(),
        )
        .unwrap();
        let handle = reg.open_or_get(name).unwrap();
        (reg, handle, dir)
    }

    /// Invoke the probe through `run_tests` on a background thread; the receiver
    /// yields its `ToolResponse` JSON.
    fn spawn_run(
        handle: &Arc<RepoHandle>,
        session: &str,
        command: &Path,
        probe_args: &[&str],
    ) -> mpsc::Receiver<Value> {
        let mut args = vec![
            "--exact",
            "--nocapture",
            concat!(module_path!(), "::slot_probe")
                .split_once("::")
                .unwrap()
                .1,
            "--",
        ];
        args.extend_from_slice(probe_args);
        let args = json!({"command": command, "args": args, "timeout_ms": 120_000});
        let (tx, rx) = mpsc::channel();
        let handle = Arc::clone(handle);
        let session = session.to_string();
        std::thread::spawn(move || {
            let _ = tx.send(run_tests(&handle, &session, &args));
        });
        rx
    }

    /// Block (bounded by `PATIENCE`) until `path` exists.
    fn wait_for(path: &Path) {
        for _ in 0..PATIENCE.as_millis() / 20 {
            if path.exists() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("{} never appeared", path.display());
    }

    /// Give the probe a Cargo program name so it exercises the real slot classifier.
    fn cargo_probe(dir: &Path) -> PathBuf {
        let cargo = dir.join(format!("cargo{}", std::env::consts::EXE_SUFFIX));
        std::fs::copy(std::env::current_exe().unwrap(), &cargo).unwrap();
        cargo
    }

    #[test]
    fn slot_probe() {
        let mut args = std::env::args_os().skip_while(|arg| arg != "--").skip(1);
        let Some(mode) = args.next() else {
            return;
        };
        let target = std::env::var("CARGO_TARGET_DIR").unwrap();
        if mode == "hold" {
            let dir = PathBuf::from(args.next().unwrap());
            let tag = args.next().unwrap();
            let tag = tag.to_str().unwrap();
            let pending = dir.join(format!("pending-{tag}"));
            std::fs::write(&pending, &target).unwrap();
            std::fs::rename(pending, dir.join(format!("started-{tag}"))).unwrap();
            wait_for(&dir.join("release"));
        } else {
            assert_eq!(mode, "print");
            println!("\ntarget dir: {target}");
        }
    }

    fn spawn_held(
        handle: &Arc<RepoHandle>,
        session: &str,
        command: &Path,
        meet: &Path,
        tag: &str,
    ) -> mpsc::Receiver<Value> {
        spawn_run(
            handle,
            session,
            command,
            &["hold", meet.to_str().unwrap(), tag],
        )
    }

    fn started_dir(dir: &Path, tag: &str) -> PathBuf {
        PathBuf::from(
            std::fs::read_to_string(dir.join(format!("started-{tag}")))
                .unwrap()
                .trim(),
        )
    }

    fn assert_passed(report: &Value) {
        assert_eq!(report["ok"], json!(true), "{report}");
        assert_eq!(report["result"]["passed"], json!(true), "{report}");
    }

    #[test]
    fn pool_hands_out_the_lowest_free_slot_and_takes_it_back_on_drop() {
        let pool = TestSlotPool::new(3);
        assert_eq!((pool.capacity(), pool.available()), (3, 3));
        let a = pool.acquire();
        let b = pool.acquire();
        assert_eq!((a.index(), b.index()), (0, 1));
        drop(a);
        assert_eq!(pool.available(), 2);
        let c = pool.acquire();
        assert_eq!(c.index(), 0, "the lowest free index first");
        drop((b, c));
        assert_eq!(pool.available(), 3);
        assert_eq!(TestSlotPool::new(0).capacity(), 1, "never below one slot");
    }

    #[test]
    fn a_full_pool_blocks_the_next_acquirer_until_a_slot_drops() {
        let pool = Arc::new(TestSlotPool::new(2));
        let held = [pool.acquire(), pool.acquire()];
        let (tx, rx) = mpsc::channel();
        let waiter = {
            let pool = Arc::clone(&pool);
            std::thread::spawn(move || {
                let slot = pool.acquire();
                tx.send(slot.index()).unwrap();
            })
        };
        assert!(
            rx.recv_timeout(Duration::from_millis(200)).is_err(),
            "acquired a slot of a full pool"
        );
        let [first, second] = held;
        drop(second);
        assert_eq!(rx.recv_timeout(PATIENCE).unwrap(), 1, "woken by the drop");
        waiter.join().unwrap();
        drop(first);
        assert_eq!(pool.available(), 2);
    }

    #[test]
    fn pools_own_their_warm_state_and_signal_every_release() {
        let signal = Arc::new(crate::scheduler::CapacitySignal::default());
        let pool = TestSlotPool::new(1).with_release_signal(Arc::clone(&signal));
        let other = TestSlotPool::new(1);
        assert_ne!(
            pool.workspace_id(),
            other.workspace_id(),
            "no shared workspaces"
        );
        let seen = signal.generation();
        let slot = pool.acquire();
        assert_eq!(signal.generation(), seen, "acquiring is silent");
        drop(slot);
        assert_ne!(
            signal.generation(),
            seen,
            "a returned slot wakes queued tests"
        );
        // Dropping a pool drops its warm manifests with it: nothing is keyed by its address.
        drop(pool);
        drop(other);
    }

    #[test]
    fn a_panicking_holder_still_returns_its_slot() {
        let pool = Arc::new(TestSlotPool::new(1));
        let holder = {
            let pool = Arc::clone(&pool);
            std::thread::spawn(move || {
                let _slot = pool.acquire();
                panic!("holder panics while holding slot 0");
            })
        };
        assert!(holder.join().is_err());
        assert_eq!(pool.available(), 1);
        assert_eq!(pool.acquire().index(), 0);
    }

    #[test]
    fn cargo_detection_only_counts_command_positions() {
        let run = |command: &str, args: &[&str]| json!({ "command": command, "args": args });
        for cargo in [
            run("sh", &["-c", "command -v cargo >/dev/null; echo ok"]),
            run("xargs", &["-n1", "cargo"]),
            run("timeout", &["60", "cargo", "test"]),
            run(
                "sh",
                &["-c", "if true; then RUSTFLAGS='-D warnings' cargo test; fi"],
            ),
            run("cmd.exe", &["/D", "/C", "cargo --version & echo done"]),
        ] {
            assert!(is_cargo_run(&cargo), "{cargo}");
        }
        for other in [
            run("echo", &["cargo"]),
            run("sh", &["-c", "echo cargo; printf 'cargo test'"]),
            run("sh", &["-c", ": cargo"]),
            run("grep", &["-r", "cargo", "."]),
            run("python3", &["-m", "pytest", "-k", "cargo"]),
        ] {
            assert!(!is_cargo_run(&other), "{other}");
        }
    }

    #[test]
    fn cargo_runs_are_recognized_by_program_name_and_shell_words() {
        let run = |command: &str, args: &[&str]| json!({ "command": command, "args": args });
        for cargo in [
            run("cargo", &["test", "-p", "x"]),
            run("/home/u/.cargo/bin/cargo", &["clippy"]),
            run("cargo.exe", &["test"]),
            run("cargo-nextest", &["run"]),
            run("rustc", &["--test", "lib.rs"]),
            run("rustup", &["run", "nightly", "cargo", "test"]),
            run("sh", &["-c", "cargo test"]),
            run("bash", &["-lc", "set -e; cd crates/x && cargo fmt --check"]),
            run("/bin/sh", &["-c", "(cargo build)|tail"]),
            run("env", &["RUSTFLAGS=-Dwarnings", "cargo", "test"]),
            run("sh", &["-c", "X=$(cargo metadata)"]),
            json!({ "commands": [["pytest"], ["cargo", "test"]] }),
        ] {
            assert!(is_cargo_run(&cargo), "{cargo}");
        }
        for other in [
            run("vitest", &["run"]),
            run("npm", &["test"]),
            run("pnpm", &["exec", "vitest"]),
            run("node", &["--test"]),
            run("pytest", &["-q", "tests/test_cargo_parse.py"]),
            run("phpunit", &[]),
            run("go", &["test", "./..."]),
            run("swift", &["test"]),
            run("gradle", &["test"]),
            run("/bin/sh", &["-c", "echo ok"]),
            run("make", &["test"]),
            json!({ "command": "true" }),
            json!({}),
        ] {
            assert!(!is_cargo_run(&other), "{other}");
        }
    }

    /// Use SGP dispatch so explicit commands and named suites both exercise slot selection.
    fn run_tests(handle: &RepoHandle, session: &str, args: &Value) -> Value {
        let message = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "run_tests", "arguments": args },
        });
        tool_response(&handle.handle_jsonrpc(session, &message).unwrap()).unwrap()
    }

    fn warm_workspace(report: &Value) -> PathBuf {
        assert_passed(report);
        assert!(report["result"]["workspace_sync"].is_object(), "{report}");
        let workspace = PathBuf::from(report["result"]["workspace"].as_str().unwrap());
        assert!(workspace.is_dir(), "workspace removed after run: {report}");
        workspace
    }

    #[test]
    fn bare_commands_and_resolved_suites_reuse_warm_workspaces() {
        let dir = slot_test_dir("named-warm-workspaces");
        let root = dir.join("checkout");
        std::fs::create_dir_all(&root).unwrap();

        #[cfg(not(windows))]
        let rust_command = [
            "sh",
            "-c",
            r#"command -v cargo >/dev/null; printf '%s' "$CARGO_TARGET_DIR""#,
        ]
        .as_slice();
        #[cfg(windows)]
        let rust_command = [
            "cmd.exe",
            "/D",
            "/C",
            "cargo --version >NUL 2>&1 & echo %CARGO_TARGET_DIR%",
        ]
        .as_slice();
        let test_exe = std::env::current_exe().unwrap();
        #[cfg(not(windows))]
        let web_command = ["sh", "-c", "true"].as_slice();
        #[cfg(windows)]
        let web_command = ["cmd.exe", "/D", "/C", "ver"].as_slice();
        let config = format!(
            "[tests.web]\ncommand = {}\n\n[tests.rust]\ncommand = {}\n",
            json!(web_command),
            json!(rust_command),
        );
        std::fs::write(root.join("sace.toml"), config).unwrap();

        let mut config = RegistryConfig::new(dir.join("suite-data"));
        config.test_slots_per_repo = 2;
        let clock: Arc<dyn Clock> = Arc::new(SimClock::new(1_700_000_000_000));
        let registry = RepoRegistry::open(config, clock).unwrap();
        let repo_id = "warm-suites";
        let entry = registry
            .new_entry(
                repo_id,
                Some(root.clone()),
                vec![("config".into(), vec!["builtin".into()])],
            )
            .unwrap();
        registry
            .import_configured_repo(entry, &root, "seed")
            .unwrap();
        let handle = registry.open_or_get(repo_id).unwrap();

        let bare = run_tests(
            &handle,
            "bare",
            &json!({ "command": test_exe, "args": ["--list"] }),
        );
        let web = run_tests(&handle, "web", &json!({ "suite": "web" }));
        let rust = run_tests(&handle, "rust", &json!({ "suite": "rust" }));
        let rust_again = run_tests(&handle, "rust-again", &json!({ "suite": "rust" }));

        let bare_workspace = warm_workspace(&bare);
        let rust_workspace = warm_workspace(&rust);
        assert_eq!(bare_workspace, warm_workspace(&web));
        assert_eq!(rust_workspace, warm_workspace(&rust_again));
        assert_eq!(web["result"]["workspace_sync"]["state"], json!("warm"));
        assert_eq!(
            rust_again["result"]["workspace_sync"]["state"],
            json!("warm")
        );
        assert_ne!(rust_workspace, bare_workspace);
        assert_eq!(
            rust["result"]["stdout"].as_str().unwrap().trim(),
            slot_target_dir(Some(&root), 0).to_string_lossy(),
        );

        drop(handle);
        drop(registry);
        let _ = std::fs::remove_dir_all(bare_workspace);
        let _ = std::fs::remove_dir_all(rust_workspace);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn concurrent_non_cargo_runs_get_distinct_warm_workspaces() {
        let (_reg, handle, dir) = slotted_repo("non-cargo-overlap", 1);
        let meet = dir.join("meet");
        std::fs::create_dir_all(&meet).unwrap();
        let exe = std::env::current_exe().unwrap();
        let first = spawn_held(&handle, "first", &exe, &meet, "1");
        let second = spawn_held(&handle, "second", &exe, &meet, "2");
        wait_for(&meet.join("started-1"));
        wait_for(&meet.join("started-2"));
        assert_eq!(handle.sgp().cargo_slots.available(), 1);
        assert_eq!(
            handle.sgp().other_slots.available(),
            handle.sgp().other_slots.capacity() - 2,
        );
        std::fs::write(meet.join("release"), "").unwrap();

        let first_workspace = warm_workspace(&first.recv_timeout(PATIENCE).unwrap());
        let second_workspace = warm_workspace(&second.recv_timeout(PATIENCE).unwrap());
        assert_ne!(first_workspace, second_workspace);
        let reused = run_tests(
            &handle,
            "reuse",
            &json!({ "command": std::env::current_exe().unwrap(), "args": ["--list"] }),
        );
        let reused_workspace = warm_workspace(&reused);
        assert!(reused_workspace == first_workspace || reused_workspace == second_workspace);
        assert_eq!(reused["result"]["workspace_sync"]["state"], json!("warm"));

        drop(handle);
        let _ = std::fs::remove_dir_all(first_workspace);
        let _ = std::fs::remove_dir_all(second_workspace);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Issue #82: with 2 Cargo slots, two Cargo runs execute AT THE SAME TIME (both probes are
    /// running before either is released) in distinct per-slot target dirs, and a third waits
    /// until one of them finishes, then reuses that slot's warm dir.
    #[test]
    fn two_cargo_slots_run_two_cargo_commands_at_once_and_queue_the_third() {
        let (_reg, h, dir) = slotted_repo("two-slots", 2);
        let meet = dir.join("meet");
        std::fs::create_dir_all(&meet).unwrap();
        assert_eq!(h.sgp().cargo_slots.capacity(), 2);
        let cargo = cargo_probe(&dir);
        let first = spawn_held(&h, "s1", &cargo, &meet, "1");
        let second = spawn_held(&h, "s2", &cargo, &meet, "2");
        // Rendezvous: both commands are running while neither may finish yet.
        wait_for(&meet.join("started-1"));
        wait_for(&meet.join("started-2"));
        assert_eq!(h.sgp().cargo_slots.available(), 0);
        let third = spawn_held(&h, "s3", &cargo, &meet, "3");
        assert!(
            third.recv_timeout(Duration::from_millis(300)).is_err(),
            "a third Cargo run finished while both Cargo slots were held"
        );
        assert!(
            !meet.join("started-3").exists(),
            "a third Cargo run started while both Cargo slots were held"
        );
        let slots: Vec<PathBuf> = (0..2).map(|i| slot_target_dir(None, i)).collect();
        let mut dirs = vec![started_dir(&meet, "1"), started_dir(&meet, "2")];
        dirs.sort();
        assert_eq!(dirs, slots, "two concurrent Cargo runs share no target dir");
        assert!(slots[0].ends_with("slot-0") && slots[1].ends_with("slot-1"));
        std::fs::write(meet.join("release"), "").unwrap();
        for run in [first, second, third] {
            assert_passed(&run.recv_timeout(PATIENCE).unwrap());
        }
        assert!(slots.contains(&started_dir(&meet, "3")));
        assert_eq!(h.sgp().cargo_slots.available(), 2);
        drop(h);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Issue #82: while every Cargo slot is held, a non-Cargo `run_tests` still completes at once
    /// (with the default Cargo target dir), whereas a Cargo run waits for a slot.
    #[test]
    fn non_cargo_runs_never_wait_for_busy_cargo_slots() {
        let (_reg, h, dir) = slotted_repo("bypass", 2);
        let held: Vec<_> = (0..2).map(|_| h.sgp().cargo_slots.acquire()).collect();
        assert_eq!(h.sgp().cargo_slots.available(), 0);
        let exe = std::env::current_exe().unwrap();
        let quick = spawn_run(&h, "n1", &exe, &["print"]);
        let report = quick
            .recv_timeout(PATIENCE)
            .expect("a non-Cargo run must not wait for a Cargo slot");
        assert_passed(&report);
        let default_dir = sace_sgp::test_runner::isolated_cargo_target_dir(None);
        assert_target_dir(&report, &default_dir);
        let cargo_bin = cargo_probe(&dir);
        let cargo = spawn_run(&h, "c1", &cargo_bin, &["print"]);
        assert!(
            cargo.recv_timeout(Duration::from_millis(300)).is_err(),
            "a Cargo run finished while every Cargo slot was held"
        );
        drop(held);
        let report = cargo.recv_timeout(PATIENCE).unwrap();
        assert_passed(&report);
        assert_target_dir(&report, &slot_target_dir(None, 0));
        drop(h);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn assert_target_dir(report: &Value, expected: &Path) {
        let line = format!("target dir: {}", expected.display());
        assert!(
            report["result"]["stdout"]
                .as_str()
                .unwrap()
                .lines()
                .any(|candidate| candidate == line),
            "{report}"
        );
    }
}

mod import_tests {
    use super::{
        ImportState, ImportSummary, ImportTracker, MAX_TRACKED_IMPORTS, import_fail_closed_with,
        import_repo_fail_closed, sqlite_files,
    };
    use crate::registry::{ImportOutcome, RegistryConfig, RegistryError, RepoRegistry};
    use sace_engine::{Clock, SimClock};
    use sace_model::Snapshot;
    use sace_store_sqlite::SqliteStore;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    const T0: u64 = 1_700_000_000_000;

    fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir()
            .join("sace-import-tests")
            .join(format!("{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Registry under `<dir>/data` importing with the builtin config adapter, plus a source tree
    /// `<dir>/src` holding two config files.
    fn registry(name: &str) -> (Arc<SimClock>, RepoRegistry, PathBuf) {
        let dir = test_dir(name);
        let src = dir.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("app.toml"), "[server]\nport = 8080\n").unwrap();
        std::fs::write(src.join("settings.json"), "{\"debug\": true}\n").unwrap();
        let clock = Arc::new(SimClock::new(T0));
        let shared: Arc<dyn Clock> = clock.clone();
        let mut config = RegistryConfig::new(dir.join("data"));
        config.default_adapters = vec![("config".to_string(), vec!["builtin".to_string()])];
        let reg = RepoRegistry::open(config, shared).unwrap();
        (clock, reg, src)
    }

    fn no_db_files(db: &Path) -> bool {
        sqlite_files(db).iter().all(|p| !p.exists())
    }

    fn summary(commit_id: &str) -> ImportSummary {
        ImportSummary {
            symbols: 2,
            containers: 1,
            commit_id: commit_id.to_string(),
            import_manifest: None,
        }
    }

    #[test]
    fn tracker_runs_one_import_per_repo_and_records_outcomes() {
        let clock = Arc::new(SimClock::new(T0));
        let tracker = Arc::new(ImportTracker::new(clock.clone()));
        assert_eq!(tracker.status("r"), None);

        let ticket = tracker.begin("r").unwrap();
        assert_eq!(ticket.repo_id(), "r");
        assert!(tracker.is_running("r"));
        assert!(
            tracker.begin("r").is_err(),
            "second import of a running repo"
        );
        let other = tracker.begin("other").unwrap();
        let running = tracker.status("r").unwrap();
        assert_eq!(running.state, ImportState::Running);
        assert_eq!((running.started_at_ms, running.finished_at_ms), (T0, None));

        clock.advance(25);
        ticket.finish(Ok(summary("c1")));
        let done = tracker.status("r").unwrap();
        assert_eq!(done.state, ImportState::Succeeded);
        assert_eq!(done.finished_at_ms, Some(T0 + 25));
        assert_eq!(done.summary, Some(summary("c1")));
        assert!(!tracker.is_running("r"));
        let json = serde_json::to_value(&done).unwrap();
        assert_eq!(json["state"], "succeeded");
        assert_eq!(json["symbols"], 2);
        assert_eq!(json["commit_id"], "c1");
        assert!(json.get("error").is_none());

        other.finish(Err("adapter exploded".to_string()));
        let failed = tracker.status("other").unwrap();
        assert_eq!(failed.state, ImportState::Failed);
        assert_eq!(failed.error.as_deref(), Some("adapter exploded"));
        assert_eq!(failed.summary, None);

        // A finished repo can be imported again (e.g. retry after a failure).
        let retry = tracker.begin("other").unwrap();
        assert!(tracker.is_running("other"));
        retry.finish(Ok(summary("c2")));
        assert_eq!(
            tracker.status("other").unwrap().state,
            ImportState::Succeeded
        );
    }

    #[test]
    fn dropped_ticket_fails_closed_instead_of_sticking_at_running() {
        let tracker = Arc::new(ImportTracker::new(Arc::new(SimClock::new(T0))));
        let ticket = tracker.begin("r").unwrap();
        let joined = std::thread::spawn(move || {
            let _held = ticket;
            panic!("import task panicked");
        })
        .join();
        assert!(joined.is_err());
        let status = tracker.status("r").unwrap();
        assert_eq!(status.state, ImportState::Failed);
        assert!(status.error.unwrap().contains("without reporting"));
        assert!(!tracker.is_running("r"));
    }

    #[test]
    fn tracker_evicts_oldest_finished_entry_never_a_running_one() {
        let clock = Arc::new(SimClock::new(T0));
        let tracker = Arc::new(ImportTracker::new(clock.clone()));
        let running = tracker.begin("running").unwrap();
        for i in 1..MAX_TRACKED_IMPORTS {
            clock.advance(1);
            tracker
                .begin(&format!("r{i}"))
                .unwrap()
                .finish(Ok(summary("c")));
        }
        assert!(tracker.status("r1").is_some());
        tracker.begin("newcomer").unwrap().finish(Ok(summary("c")));
        assert!(tracker.status("r1").is_none(), "oldest finished evicted");
        assert!(tracker.status("r2").is_some());
        assert!(tracker.is_running("running"));
        assert!(tracker.status("newcomer").is_some());
        running.finish(Ok(summary("c")));
    }

    #[test]
    fn successful_import_registers_and_reports_counts() {
        let (_clock, reg, src) = registry("ok");
        let summary = import_repo_fail_closed(&reg, "cfg", &src, "importer").unwrap();
        assert_eq!(summary.containers, 2, "{summary:?}");
        assert!(summary.symbols >= 2, "{summary:?}");
        let entry = reg.get_entry("cfg").unwrap();
        assert_eq!(entry.repo_root.as_deref(), Some(src.as_path()));
        let handle = reg.open_or_get("cfg").unwrap();
        let main = sace_engine::ObjectStore::get_ref(handle.store().as_ref(), "main").unwrap();
        assert_eq!(main, summary.commit_id);

        // A second import of a registered repo is refused and leaves it intact.
        let again = import_repo_fail_closed(&reg, "cfg", &src, "importer");
        assert!(matches!(again, Err(RegistryError::AlreadyRegistered(_))));
        assert!(reg.get_entry("cfg").is_some());
        assert!(entry.db_path.exists());
    }

    #[test]
    fn adapter_failure_registers_nothing_and_leaves_no_db() {
        let (_clock, reg, src) = registry("adapter-fail");
        let missing = src.join("does-not-exist");
        let err = import_repo_fail_closed(&reg, "cfg", &missing, "importer").unwrap_err();
        assert!(matches!(err, RegistryError::Adapter(_)), "{err}");
        assert!(reg.get_entry("cfg").is_none());
        assert!(no_db_files(&reg.db_path_for("cfg").unwrap()));
        // The failure does not poison the id: a correct retry succeeds.
        import_repo_fail_closed(&reg, "cfg", &src, "importer").unwrap();
    }

    #[test]
    fn failure_after_writing_the_db_rolls_back_registration_and_files() {
        let (_clock, reg, src) = registry("late-fail");
        let db = reg.db_path_for("cfg").unwrap();
        let err = import_fail_closed_with(&reg, "cfg", || {
            // The root commit lands and the repo is registered, then the import still fails.
            reg.import_snapshot(
                reg.new_entry("cfg", Some(src.clone()), Vec::new()).unwrap(),
                "importer",
                Snapshot::default(),
            )?;
            assert!(db.exists());
            Err(RegistryError::Adapter("late failure".to_string()))
        })
        .unwrap_err();
        assert!(matches!(err, RegistryError::Adapter(_)));
        assert!(
            reg.get_entry("cfg").is_none(),
            "never registered as healthy"
        );
        assert!(no_db_files(&db), "half-imported DB removed");
        let retry = import_repo_fail_closed(&reg, "cfg", &src, "importer").unwrap();
        assert!(retry.symbols >= 2);
    }

    #[test]
    fn unreadable_import_result_is_rolled_back() {
        let (_clock, reg, _src) = registry("bad-count");
        let db = reg.db_path_for("cfg").unwrap();
        let err = import_fail_closed_with(&reg, "cfg", || {
            let outcome = reg.import_snapshot(
                reg.new_entry("cfg", None, Vec::new()).unwrap(),
                "importer",
                Snapshot::default(),
            )?;
            Ok(ImportOutcome {
                commit_id: "c_missing".to_string(),
                ..outcome
            })
        })
        .unwrap_err();
        assert!(err.to_string().contains("unreadable"), "{err}");
        assert!(reg.get_entry("cfg").is_none());
        assert!(no_db_files(&db));
    }

    #[test]
    fn preexisting_db_is_never_deleted_by_a_failed_import() {
        let (_clock, reg, src) = registry("preexisting");
        let db = reg.db_path_for("cfg").unwrap();
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        drop(SqliteStore::open(&db, 4).unwrap());
        assert!(db.exists());
        let err = import_fail_closed_with(&reg, "cfg", || {
            Err(RegistryError::Adapter("boom".to_string()))
        })
        .unwrap_err();
        assert!(matches!(err, RegistryError::Adapter(_)));
        assert!(db.exists(), "operator-owned DB kept");
        assert!(reg.get_entry("cfg").is_none());
        // An already-registered repo is refused before the import even runs.
        reg.register_repo(reg.new_entry("live", Some(src), Vec::new()).unwrap())
            .unwrap();
        let refused = import_fail_closed_with(&reg, "live", || unreachable!("must not run"));
        assert!(matches!(refused, Err(RegistryError::AlreadyRegistered(_))));
        assert!(reg.get_entry("live").is_some());
    }
}

mod slot_workspace_dir_tests {
    use super::{slot_target_dir, slot_workspace_dir, slot_workspace_dir_in};
    use std::path::Path;

    #[test]
    fn each_cargo_slot_gets_its_own_stable_workspace_outside_repo_root() {
        let root = Path::new("/tmp/sace-slot-ws-repo");
        let zero = slot_workspace_dir(Some(root), "repo", 0);
        assert_ne!(
            zero,
            slot_workspace_dir(Some(root), "repo", 1),
            "two slots share one"
        );
        assert_eq!(
            zero,
            slot_workspace_dir(Some(root), "repo", 0),
            "not stable"
        );
        assert!(!zero.starts_with(root), "slot workspace inside repo_root");
        assert_eq!(zero.parent(), slot_target_dir(Some(root), 0).parent());
        assert_ne!(zero, slot_target_dir(Some(root), 0));
    }

    #[test]
    fn repos_and_processes_sharing_one_base_never_share_a_slot_workspace() {
        let base = Path::new("/warm/target");
        let a = slot_workspace_dir_in(base, "repo-a", 7, 0);
        assert_eq!(
            a,
            base.join(sace_sgp::scratch_gc::slot_workspace_name("repo-a", 7, 0))
        );
        let name = a.file_name().and_then(|n| n.to_str()).unwrap();
        assert_eq!(
            sace_sgp::scratch_gc::parse_slot_workspace_pid(name),
            Some(7),
            "the GC can still tell the owner PID: {name}"
        );
        assert_ne!(
            a,
            slot_workspace_dir_in(base, "repo-b", 7, 0),
            "two repos share one"
        );
        assert_ne!(
            a,
            slot_workspace_dir_in(base, "repo-a", 8, 0),
            "two processes share one"
        );
        // Ids that are not path-safe stay ONE segment and never collide with a safe id.
        let odd = slot_workspace_dir_in(base, "../x/y z", 7, 0);
        assert_eq!(odd.parent(), Some(base));
        assert_ne!(
            slot_workspace_dir_in(base, "a%2Fb", 7, 0),
            slot_workspace_dir_in(base, "a/b", 7, 0)
        );
    }

    #[test]
    fn slot_workspace_names_are_compact_for_windows_max_path() {
        // Issue #282: a long repo id plus pool id must not lengthen every projected path.
        let base = Path::new("/warm/target");
        let owner = format!(
            "{}-pool-123456",
            "a-very-long-repository-identifier".repeat(3)
        );
        let dir = slot_workspace_dir_in(base, &owner, 4_194_304, 3);
        let name = dir.file_name().and_then(|n| n.to_str()).unwrap();
        assert!(
            name.len() <= 24,
            "slot workspace name is {} chars: {name}",
            name.len()
        );
        assert!(!name.contains("pool"), "{name}");
    }
}
