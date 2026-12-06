//! Issue #28: Regression tests measuring per-commit `.db-wal` byte delta on 500- and
//! 5,000-symbol repos, verifying legacy 4 KiB page-size preservation, and validating
//! exact index coherence across every incremental no-op skip path.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration test harness"
)]

use rusqlite::Connection;
use sace_engine::{ObjectStore, SearchFilter};
use sace_model::{
    Commit, Container, ContainerId, Contract, DependencyEdge, EdgeKind, Snapshot, SymbolId,
    SymbolVersion,
};
use sace_store_sqlite::SqliteStore;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

const CONTAINERS: usize = 50;
const WAL_DELTA_BUDGET_BYTES: u64 = 50 * 1024;
const LEGACY_4K_WAL_DELTA_BUDGET_BYTES: u64 = 100 * 1024;

fn scratch_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("sace-issue28-wal-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn make_symbol(
    id: &str,
    name: &str,
    ctr: &str,
    body: &str,
    surface: &str,
    doc: &str,
    deps: &[&str],
) -> SymbolVersion {
    let mut sv = SymbolVersion {
        symbol_id: id.into(),
        alive: true,
        language: "rust".into(),
        kind: "function".into(),
        display_name: name.into(),
        namespace: "value".into(),
        container_id: ctr.into(),
        parent_id: None,
        visibility: "pub".into(),
        body: body.into(),
        doc: doc.into(),
        contract: Contract::new("rust", surface),
        refs: deps
            .iter()
            .map(|to| DependencyEdge {
                to: (*to).into(),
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

fn seed_repo(containers: usize, per: usize) -> Snapshot {
    let mut symbols: BTreeMap<SymbolId, SymbolVersion> = BTreeMap::new();
    let mut ctrs: BTreeMap<ContainerId, Container> = BTreeMap::new();
    let pad = "x".repeat(160);
    for c in 0..containers {
        let ctr_id = format!("c{c}");
        let mut ctr = Container::new(&ctr_id, "rust", "module", format!("src/c{c}.rs"), false);
        for j in 0..per {
            let sym_id = format!("s{c}_{j}");
            let name = format!("fn_{c}_{j}");
            let sv = if j == 0 && c % 2 == 1 {
                let callee = format!("s{}_1", c - 1);
                make_symbol(
                    &sym_id,
                    &name,
                    &ctr_id,
                    &format!("pub fn {name}() {{ {callee}(); /* {pad} */ }}"),
                    "fn()",
                    "calls neighbor",
                    &[&callee],
                )
            } else {
                make_symbol(
                    &sym_id,
                    &name,
                    &ctr_id,
                    &format!("pub fn {name}() {{ /* {sym_id} {pad} */ }}"),
                    "fn()",
                    "leaf function",
                    &[],
                )
            };
            ctr.members.push(sym_id.clone());
            symbols.insert(sym_id, sv);
        }
        ctr.rehash();
        ctrs.insert(ctr_id, ctr);
    }
    Snapshot::from_maps(symbols, ctrs)
}

fn wal_size(db: &Path) -> u64 {
    std::fs::metadata(format!("{}-wal", db.display())).map_or(0, |m| m.len())
}

fn checkpoint_truncate(db: &Path) -> i64 {
    let conn = Connection::open(db).unwrap();
    let page_size: i64 = conn
        .query_row("PRAGMA page_size;", [], |r| r.get(0))
        .unwrap();
    let (busy, log, checkpointed): (i64, i64, i64) = conn
        .query_row("PRAGMA wal_checkpoint(TRUNCATE);", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .unwrap();
    assert_eq!(
        busy, 0,
        "checkpoint must not be busy (log={log}, checkpointed={checkpointed})"
    );
    page_size
}

fn commit_single_delta(
    store: &mut SqliteStore,
    parent_commit: &str,
    parent_snap: &str,
    seq: u64,
    new_snap: &str,
    delta_syms: &BTreeMap<SymbolId, SymbolVersion>,
    delta_ctrs: &BTreeMap<ContainerId, Container>,
) -> String {
    let touched: BTreeSet<String> = delta_syms.keys().cloned().collect();
    let commit = Commit::new(
        vec![parent_commit.to_string()],
        new_snap.to_string(),
        "bench",
        seq,
        touched,
    );
    store
        .commit_delta(
            "main",
            parent_commit,
            parent_snap,
            new_snap.to_string(),
            commit,
            delta_syms,
            delta_ctrs,
        )
        .unwrap()
}

fn measure_body_only_delta(tag: &str, per: usize) -> (i64, u64) {
    let dir = scratch_dir(tag);
    let db = dir.join("repo.sace.db");

    let mut store = SqliteStore::open_with_pool(&db, 16, 0).unwrap();
    let root_snap = seed_repo(CONTAINERS, per);
    let root_snap_id = root_snap.snapshot_id.clone();
    let root_commit = store.ensure_root(root_snap, "main").unwrap();

    let page_size = checkpoint_truncate(&db);
    let wal_before = wal_size(&db);
    assert_eq!(
        wal_before, 0,
        "WAL must be truncated to 0 bytes before delta commit"
    );

    let edited = make_symbol(
        "s0_2",
        "fn_0_2",
        "c0",
        "pub fn fn_0_2() { /* updated body for wal measurement */ }",
        "fn()",
        "leaf function",
        &[],
    );
    let delta_syms = BTreeMap::from([("s0_2".into(), edited.clone())]);
    let delta_ctrs = BTreeMap::new();
    let new_snap = format!("snap-delta-{tag}");
    let new_commit = commit_single_delta(
        &mut store,
        &root_commit,
        &root_snap_id,
        1,
        &new_snap,
        &delta_syms,
        &delta_ctrs,
    );

    let wal_after = wal_size(&db);
    let wal_delta = wal_after.saturating_sub(wal_before);
    let frame_size = u64::try_from(page_size).unwrap() + 24;
    let approx_frames = wal_delta.saturating_sub(32) / frame_size;
    let total_syms = CONTAINERS * per;
    println!(
        "ISSUE28 {total_syms}-symbol 1-symbol body-only delta commit: page_size={page_size} B, \
         wal_before={wal_before} B, wal_after={wal_after} B, wal_delta={wal_delta} B \
         (~{approx_frames} WAL frames)"
    );

    assert_eq!(store.get_ref("main").unwrap(), new_commit);
    assert_eq!(
        store
            .get_symbol_in_snapshot(&new_snap, "s0_2")
            .unwrap()
            .unwrap()
            .body,
        edited.body
    );
    let grep_hits = store
        .grep_in_snapshot(&new_snap, "updated body for wal measurement", 10)
        .unwrap();
    assert_eq!(grep_hits.len(), 1);
    assert_eq!(grep_hits[0].symbol_id, "s0_2");
    assert!(
        store
            .search_symbols_in_snapshot(&new_snap, "fn_0_2", 20)
            .unwrap()
            .iter()
            .any(|s| s.symbol_id == "s0_2")
    );
    assert!(
        !store
            .search_symbols_bm25_in_snapshot(&new_snap, "fn_0_2", &SearchFilter::new(10))
            .unwrap()
            .is_empty()
    );
    let callers = store
        .reverse_callers_in_snapshot(&new_snap, "s0_1")
        .unwrap();
    assert!(callers.contains("s1_0"));

    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
    (page_size, wal_delta)
}

#[test]
fn single_symbol_body_delta_wal_stays_under_50kb_on_500_symbols() {
    let (page_size, wal_delta) = measure_body_only_delta("500", 10);
    assert_eq!(page_size, 2048, "fresh SQLite store must use 2 KiB pages");
    assert!(
        wal_delta < WAL_DELTA_BUDGET_BYTES,
        "1-symbol delta WAL delta was {wal_delta} B (budget: < {WAL_DELTA_BUDGET_BYTES} B)"
    );
}

#[test]
fn single_symbol_body_delta_wal_stays_under_50kb_on_5000_symbols() {
    let (page_size, wal_delta) = measure_body_only_delta("5000", 100);
    assert_eq!(page_size, 2048, "fresh SQLite store must use 2 KiB pages");
    assert!(
        wal_delta < WAL_DELTA_BUDGET_BYTES,
        "5,000-symbol 1-symbol delta WAL delta was {wal_delta} B (budget: < {WAL_DELTA_BUDGET_BYTES} B)"
    );
}

#[test]
fn existing_4096_byte_database_keeps_page_size_and_reduces_wal() {
    let dir = scratch_dir("legacy4k");
    let db = dir.join("legacy.sace.db");

    // Pre-create a non-empty 4096-byte page database (simulating an existing pre-#28 store).
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "PRAGMA page_size = 4096;
             PRAGMA journal_mode = WAL;
             CREATE TABLE refs (name TEXT PRIMARY KEY, commit_id TEXT NOT NULL);",
        )
        .unwrap();
    }

    let mut store = SqliteStore::open_with_pool(&db, 16, 0).unwrap();
    let root_snap = seed_repo(CONTAINERS, 10);
    let root_snap_id = root_snap.snapshot_id.clone();
    let root_commit = store.ensure_root(root_snap, "main").unwrap();

    let page_size = checkpoint_truncate(&db);
    assert_eq!(
        page_size, 4096,
        "opening an existing 4096-byte DB must never alter its page_size"
    );
    assert_eq!(wal_size(&db), 0);

    let edited = make_symbol(
        "s0_2",
        "fn_0_2",
        "c0",
        "pub fn fn_0_2() { /* legacy 4k edited body */ }",
        "fn()",
        "leaf function",
        &[],
    );
    let delta_syms = BTreeMap::from([("s0_2".into(), edited)]);
    let empty_ctrs = BTreeMap::new();
    let _ = commit_single_delta(
        &mut store,
        &root_commit,
        &root_snap_id,
        1,
        "snap-legacy-1",
        &delta_syms,
        &empty_ctrs,
    );

    let wal_delta = wal_size(&db);
    println!(
        "ISSUE28 legacy 4096-byte DB 500-symbol 1-symbol body-only delta: wal_delta={wal_delta} B"
    );
    assert!(
        wal_delta < LEGACY_4K_WAL_DELTA_BUDGET_BYTES,
        "skip-noop index optimizations should keep 4 KiB DB WAL delta under {LEGACY_4K_WAL_DELTA_BUDGET_BYTES} B, got {wal_delta} B"
    );
    assert_eq!(
        store
            .grep_in_snapshot("snap-legacy-1", "legacy 4k edited body", 10)
            .unwrap()
            .len(),
        1
    );

    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn incremental_skip_paths_keep_search_and_edge_indexes_exact() {
    let dir = scratch_dir("coherence-search");
    let db = dir.join("coherence.sace.db");
    let mut store = SqliteStore::open_with_pool(&db, 16, 0).unwrap();
    let root_snap = seed_repo(4, 3);
    let mut cur_snap = root_snap.snapshot_id.clone();
    let mut cur_commit = store.ensure_root(root_snap, "main").unwrap();
    let empty_ctrs = BTreeMap::new();

    // 1. Rename display_name while keeping body unchanged (skips body FTS, updates name + BM25).
    let orig_body = store
        .get_symbol_in_snapshot(&cur_snap, "s0_2")
        .unwrap()
        .unwrap()
        .body;
    let renamed = make_symbol(
        "s0_2",
        "renamed_alpha_fn",
        "c0",
        &orig_body,
        "fn()",
        "leaf function",
        &[],
    );
    cur_commit = commit_single_delta(
        &mut store,
        &cur_commit,
        &cur_snap,
        1,
        "snap-1",
        &BTreeMap::from([("s0_2".into(), renamed)]),
        &empty_ctrs,
    );
    cur_snap = "snap-1".into();
    assert!(
        store
            .search_symbols_in_snapshot(&cur_snap, "fn_0_2", 10)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .search_symbols_in_snapshot(&cur_snap, "renamed_alpha", 10)
            .unwrap()
            .len(),
        1
    );
    assert!(
        store
            .search_symbols_bm25_in_snapshot(&cur_snap, "renamed alpha", &SearchFilter::new(10))
            .unwrap()
            .iter()
            .any(|s| s.symbol.symbol_id == "s0_2")
    );
    assert_eq!(
        store.grep_in_snapshot(&cur_snap, "s0_2", 10).unwrap().len(),
        1
    );

    // 2. Doc + contract + edge + unresolved edge update with unchanged body & display_name.
    let mut with_edges = make_symbol(
        "s0_2",
        "renamed_alpha_fn",
        "c0",
        &orig_body,
        "fn(i64) -> bool",
        "quantum telemetry validator",
        &["s0_1", "s2_0"],
    );
    with_edges.refs.insert(DependencyEdge {
        to: "missing_helper".into(),
        kind: EdgeKind::Unresolved,
    });
    with_edges.rehash();
    cur_commit = commit_single_delta(
        &mut store,
        &cur_commit,
        &cur_snap,
        2,
        "snap-2",
        &BTreeMap::from([("s0_2".into(), with_edges)]),
        &empty_ctrs,
    );
    cur_snap = "snap-2".into();
    assert!(
        store
            .search_symbols_bm25_in_snapshot(&cur_snap, "quantum telemetry", &SearchFilter::new(10))
            .unwrap()
            .iter()
            .any(|s| s.symbol.symbol_id == "s0_2")
    );
    assert!(
        store
            .reverse_callers_in_snapshot(&cur_snap, "s2_0")
            .unwrap()
            .contains("s0_2")
    );
    assert!(
        store
            .unresolved_edges_in_snapshot(&cur_snap, "")
            .unwrap()
            .iter()
            .any(|u| u.from_id == "s0_2" && u.to_name == "missing_helper")
    );

    // 3. Remove one resolved edge and the unresolved edge; keep body + name + doc unchanged.
    let trimmed = make_symbol(
        "s0_2",
        "renamed_alpha_fn",
        "c0",
        &orig_body,
        "fn(i64) -> bool",
        "quantum telemetry validator",
        &["s0_1"],
    );
    let _ = commit_single_delta(
        &mut store,
        &cur_commit,
        &cur_snap,
        3,
        "snap-3",
        &BTreeMap::from([("s0_2".into(), trimmed)]),
        &empty_ctrs,
    );
    assert!(
        !store
            .reverse_callers_in_snapshot("snap-3", "s2_0")
            .unwrap()
            .contains("s0_2")
    );
    assert!(
        store
            .reverse_callers_in_snapshot("snap-3", "s0_1")
            .unwrap()
            .contains("s0_2")
    );
    assert!(
        !store
            .unresolved_edges_in_snapshot("snap-3", "")
            .unwrap()
            .iter()
            .any(|u| u.from_id == "s0_2")
    );

    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn incremental_skip_paths_handle_container_rename_and_delete_revive() {
    let dir = scratch_dir("coherence-lifecycle");
    let db = dir.join("lifecycle.sace.db");
    let mut store = SqliteStore::open_with_pool(&db, 16, 0).unwrap();
    let root_snap = seed_repo(4, 3);
    let mut cur_snap = root_snap.snapshot_id.clone();
    let mut cur_commit = store.ensure_root(root_snap, "main").unwrap();
    let empty_syms = BTreeMap::new();
    let empty_ctrs = BTreeMap::new();

    // 1. Container path rename propagates into untouched sibling `s0_1`'s BM25 path tokens.
    let mut c0 = store
        .get_containers_in_snapshot(&cur_snap, &BTreeSet::from(["c0".to_string()]))
        .unwrap()
        .remove("c0")
        .unwrap();
    c0.path_meta = "src/aurora_module.rs".into();
    c0.rehash();
    cur_commit = commit_single_delta(
        &mut store,
        &cur_commit,
        &cur_snap,
        1,
        "snap-1",
        &empty_syms,
        &BTreeMap::from([("c0".into(), c0)]),
    );
    cur_snap = "snap-1".into();
    assert!(
        store
            .search_symbols_bm25_in_snapshot(&cur_snap, "aurora", &SearchFilter::new(10))
            .unwrap()
            .iter()
            .any(|s| s.symbol.symbol_id == "s0_1")
    );

    // 2. Delete `s1_0` (`alive = false`) and then revive it (`alive = true`).
    let live_s1_0 = store
        .get_symbol_in_snapshot(&cur_snap, "s1_0")
        .unwrap()
        .unwrap();
    let mut dead = live_s1_0.clone();
    dead.alive = false;
    dead.rehash();
    cur_commit = commit_single_delta(
        &mut store,
        &cur_commit,
        &cur_snap,
        2,
        "snap-2",
        &BTreeMap::from([("s1_0".into(), dead)]),
        &empty_ctrs,
    );
    cur_snap = "snap-2".into();
    assert!(
        store
            .search_symbols_in_snapshot(&cur_snap, "fn_1_0", 10)
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .grep_in_snapshot(&cur_snap, "fn_1_0", 10)
            .unwrap()
            .is_empty()
    );
    assert!(
        !store
            .reverse_callers_in_snapshot(&cur_snap, "s0_1")
            .unwrap()
            .contains("s1_0")
    );

    let _ = commit_single_delta(
        &mut store,
        &cur_commit,
        &cur_snap,
        3,
        "snap-3",
        &BTreeMap::from([("s1_0".into(), live_s1_0)]),
        &empty_ctrs,
    );
    assert_eq!(
        store
            .search_symbols_in_snapshot("snap-3", "fn_1_0", 10)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        store
            .grep_in_snapshot("snap-3", "fn_1_0", 10)
            .unwrap()
            .len(),
        1
    );
    assert!(
        store
            .reverse_callers_in_snapshot("snap-3", "s0_1")
            .unwrap()
            .contains("s1_0")
    );

    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
}
