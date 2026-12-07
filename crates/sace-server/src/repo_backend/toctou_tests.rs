//! Regression tests for Blocker 3 (#102): admission routing TOCTOU closure and fail-closed
//! routing on `commit` and `preview_tx`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "unit test"
)]

use crate::registry::{RegistryConfig, RepoHandle, RepoRegistry};
use crate::scheduler::{COMPILE_WEIGHT_MB, JobLane, LaneScheduler};
use crate::sgp_http::{SgpBackend, rpc_code, tool_response};
use sace_engine::{Clock, SimClock};
use sace_model::{Container, Contract, Snapshot, SymbolVersion};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

const T0: u64 = 1_700_000_000_000;

fn test_dir(name: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let seq = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("sace-toctou-{name}-{}-{seq}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn call(handle: &RepoHandle, tool: &str, args: &Value) -> Value {
    let msg = json!({
        "jsonrpc": "2.0", "id": 7, "method": "tools/call",
        "params": { "name": tool, "arguments": args },
    });
    handle.handle_jsonrpc("session-1", &msg).unwrap()
}

fn error_code(reply: &Value) -> Option<i64> {
    reply.get("error")?.get("code")?.as_i64()
}

struct ToctouFixture {
    dir: PathBuf,
    scheduler: Arc<LaneScheduler>,
    _reg: RepoRegistry,
    handle: Arc<RepoHandle>,
    doc_sym: SymbolVersion,
    tx_id: u64,
}

fn setup_toctou_fixture(name: &str) -> ToctouFixture {
    let dir = test_dir(name);
    let clock = Arc::new(SimClock::new(T0));
    let shared: Arc<dyn Clock> = clock;
    let scheduler = Arc::new(LaneScheduler::new(COMPILE_WEIGHT_MB + 1024, 1));
    let mut cfg = RegistryConfig::new(&dir);
    cfg.scheduler = Arc::clone(&scheduler);
    let reg = RepoRegistry::open(cfg, shared).unwrap();
    let mut doc_sym = SymbolVersion {
        symbol_id: "s_doc".into(),
        alive: true,
        language: "text".into(),
        kind: "document".into(),
        display_name: "notes".into(),
        namespace: "value".into(),
        container_id: "c_doc".into(),
        parent_id: None,
        visibility: "pub".into(),
        body: "hello\n".into(),
        doc: String::new(),
        contract: Contract::new("text", "notes"),
        refs: BTreeSet::new(),
        order_rank: 0,
        body_hash: String::new(),
        version_hash: String::new(),
        body_commit: String::new(),
        meta_commit: String::new(),
        last_commit: String::new(),
        sym_ver: 0,
        source_line: None,
    };
    doc_sym.rehash();
    let mut c_doc = Container::new("c_doc", "text", "module", "notes.txt", false);
    c_doc.members = vec!["s_doc".into()];
    c_doc.rehash();
    let mut c_cargo = Container::new("c_cargo", "toml", "module", "Cargo.toml", false);
    c_cargo.rehash();
    reg.import_snapshot(
        reg.new_entry("r", None, Vec::new()).unwrap(),
        "seed",
        Snapshot::from_maps(
            BTreeMap::from([("s_doc".into(), doc_sym.clone())]),
            BTreeMap::from([("c_doc".into(), c_doc), ("c_cargo".into(), c_cargo)]),
        ),
    )
    .unwrap();
    let handle = reg.open_or_get("r").unwrap();
    let begun = call(
        &handle,
        "begin_tx",
        &json!({ "agent_id": "vm-1", "lease_ms": 60_000 }),
    );
    let resp = tool_response(&begun).unwrap();
    assert_eq!(resp["ok"], json!(true), "{resp}");
    let tx_id = resp["result"]["tx_id"].as_u64().unwrap();
    ToctouFixture {
        dir,
        scheduler,
        _reg: reg,
        handle,
        doc_sym,
        tx_id,
    }
}

/// Regression (Blocker 3): `commit` acquires `begin_commit` before routing & admission, so a
/// doc-only tx with an in-flight staging guard is refused `TX_BUSY` instead of racing onto
/// `FastAst`; missing containers and mutated manifests fail closed to `Compile` (`OVERLOADED`).
// @sace-calls setup_toctou_fixture
// @sace-calls call
// @sace-calls error_code
#[test]
fn commit_and_preview_close_admission_toctou_when_tx_is_mutating_or_mutated() {
    let ToctouFixture {
        dir,
        scheduler,
        _reg,
        handle: h,
        doc_sym,
        tx_id,
    } = setup_toctou_fixture("routing");

    // Stage a doc-only write into `tx_id`.
    {
        let mut updated = doc_sym.clone();
        updated.body = "updated\n".into();
        updated.rehash();
        let mut inner = h.sgp().lock();
        let mut tx = inner
            .server
            .commit_engine()
            .active_tx(tx_id)
            .unwrap()
            .clone();
        tx.writes.insert("s_doc".into(), updated);
        inner.server.restore_detached_tx(tx).unwrap();
    }
    // Saturate the single Compile slot completely.
    let compile_permit = scheduler.try_admit_compile().unwrap();
    assert_eq!(scheduler.snapshot().free_compile_slots, 0);

    // 1. While a staging guard is held on `tx_id`, `commit` must fail with TX_BUSY (no TOCTOU).
    let (_snap, stage_guard) = h.sgp().detach_tx(tx_id, true).unwrap().unwrap();
    let busy_reply = call(&h, "commit", &json!({ "tx_id": tx_id, "message": "race" }));
    assert_eq!(
        error_code(&busy_reply),
        Some(rpc_code::TX_BUSY),
        "{busy_reply}"
    );
    drop(stage_guard);

    // 2. Adding a missing container reference alongside `notes.txt` fails closed to Compile.
    {
        let mut ghost = doc_sym;
        ghost.symbol_id = "s_ghost".into();
        ghost.container_id = "c_missing".into();
        ghost.rehash();
        let mut inner = h.sgp().lock();
        let mut tx = inner
            .server
            .commit_engine()
            .active_tx(tx_id)
            .unwrap()
            .clone();
        tx.writes.insert("s_ghost".into(), ghost);
        inner.server.restore_detached_tx(tx).unwrap();
    }
    let missing_refused = call(&h, "commit", &json!({ "tx_id": tx_id, "message": "ghost" }));
    assert_eq!(
        error_code(&missing_refused),
        Some(rpc_code::OVERLOADED),
        "{missing_refused}"
    );

    // 3. Mutating `tx_id` to touch `Cargo.toml` forces Compile admission -> refused while saturated.
    {
        let mut updated_cargo = Container::new("c_cargo", "toml", "module", "Cargo.toml", false);
        updated_cargo.rehash();
        let mut inner = h.sgp().lock();
        let mut tx = inner
            .server
            .commit_engine()
            .active_tx(tx_id)
            .unwrap()
            .clone();
        tx.writes.remove("s_ghost");
        tx.container_writes.insert("c_cargo".into(), updated_cargo);
        inner.server.restore_detached_tx(tx).unwrap();
    }
    let overloaded = call(&h, "commit", &json!({ "tx_id": tx_id, "message": "heavy" }));
    assert_eq!(
        error_code(&overloaded),
        Some(rpc_code::OVERLOADED),
        "{overloaded}"
    );
    assert!(scheduler.rejected_total(JobLane::Compile) >= 2);

    // 4. While `commit` holds its guard, `preview_tx` is also refused `TX_BUSY`.
    let (commit_guard, _snap) = h.sgp().begin_commit(tx_id).unwrap();
    let preview_busy = call(&h, "preview_tx", &json!({ "tx_id": tx_id }));
    assert_eq!(
        error_code(&preview_busy),
        Some(rpc_code::TX_BUSY),
        "{preview_busy}"
    );
    drop(commit_guard);
    drop(compile_permit);
    drop(h);
    let _ = std::fs::remove_dir_all(dir);
}
