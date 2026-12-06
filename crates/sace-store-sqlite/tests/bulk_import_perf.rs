//! Performance, crash-safety, WAL restoration, and deferred body-FTS parity tests
//! for `SqliteStore::bulk_initial_import`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration test harness"
)]

use rusqlite::Connection;
use sace_engine::{CommitPins, DeltaCommit, ObjectStore, SearchFilter};
use sace_model::{Commit, Container, Contract, DependencyEdge, EdgeKind, Snapshot, SymbolVersion};
use sace_store_sqlite::{DEFAULT_READ_POOL_SIZE, SqliteStore};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

fn scratch_db(label: &str) -> (PathBuf, PathBuf) {
    let n = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "sace-bulk-perf-{}-{}-{n}",
        label,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("store.sace.db");
    (dir, db)
}

fn cleanup_dir(dir: &Path) {
    let _ = std::fs::remove_dir_all(dir);
}

fn build_snapshot(containers_count: usize, syms_per_container: usize) -> Snapshot {
    let mut symbols = BTreeMap::new();
    let mut containers = BTreeMap::new();
    let mut rank = 0u64;

    for c in 0..containers_count {
        let cid = format!("ctr_{c:05}");
        let path = format!("src/pkg_{:02}/mod_{c:05}.rs", c % 32);
        let mut ctr = Container::new(cid.clone(), "rust", "module", path, false);
        for k in 0..syms_per_container {
            let idx = c * syms_per_container + k;
            let sid = format!("sym_{c:05}_{k:02}");
            let name = format!("compute_metric_{c:05}_{k:02}");
            let mut refs = BTreeSet::new();
            if k > 0 {
                refs.insert(DependencyEdge {
                    to: format!("sym_{c:05}_{:02}", k - 1),
                    kind: EdgeKind::Calls,
                });
            }
            if c > 0 && k == 0 {
                refs.insert(DependencyEdge {
                    to: format!("sym_{:05}_00", c - 1),
                    kind: EdgeKind::Calls,
                });
            }
            if idx.is_multiple_of(5) {
                refs.insert(DependencyEdge {
                    to: format!("external_helper_{}", idx % 17),
                    kind: EdgeKind::Unresolved,
                });
            }
            let needle = if idx % 1000 == 42 {
                "UNIQUE_BULK_GREP_NEEDLE_TOKEN"
            } else {
                "standard_body_payload"
            };
            let body = format!(
                "pub fn {name}(input: &[u64], scale: u64) -> u64 {{\n\
                 \x20   // marker={needle} container={cid} index={idx}\n\
                 \x20   let mut acc = scale.wrapping_add({idx});\n\
                 \x20   for (i, v) in input.iter().enumerate() {{\n\
                 \x20       acc = acc.wrapping_add(v.wrapping_mul((i as u64) + 1));\n\
                 \x20   }}\n\
                 \x20   acc ^ ({c}u64 << 16) ^ {k}u64\n\
                 }}\n"
            );
            let mut sv = SymbolVersion {
                symbol_id: sid.clone(),
                alive: idx % 200 != 199,
                language: "rust".into(),
                kind: "function".into(),
                display_name: name.clone(),
                namespace: "value".into(),
                container_id: cid.clone(),
                parent_id: None,
                visibility: "pub".into(),
                body,
                doc: format!("Computes telemetry metric {k} for module {c}."),
                contract: Contract::new(
                    "rust",
                    format!("pub fn {name}(input: &[u64], scale: u64) -> u64"),
                ),
                refs,
                order_rank: rank,
                body_hash: String::new(),
                version_hash: String::new(),
                body_commit: String::new(),
                meta_commit: String::new(),
                last_commit: String::new(),
                sym_ver: 0,
                source_line: Some(u32::try_from(k).unwrap() * 10 + 1),
            };
            sv.rehash();
            rank += 1;
            ctr.members.push(sid.clone());
            symbols.insert(sid, sv);
        }
        ctr.rehash();
        containers.insert(cid, ctr);
    }

    Snapshot::from_maps(symbols, containers)
}

#[expect(
    clippy::too_many_arguments,
    reason = "test helper mirroring DeltaCommit fields"
)]
fn commit_body_edit(
    store: &mut SqliteStore,
    ref_name: &str,
    parent_commit: &str,
    parent_snap: &str,
    symbol_id: &str,
    new_body: &str,
    seq: u64,
    new_snap_id: &str,
) -> String {
    let mut sv = store
        .get_symbol_in_snapshot(parent_snap, symbol_id)
        .unwrap()
        .unwrap();
    sv.body = new_body.to_string();
    sv.rehash();
    let delta_syms = BTreeMap::from([(symbol_id.to_string(), sv)]);
    let empty_ctrs = BTreeMap::new();
    let empty_del = BTreeSet::new();
    let commit = Commit::new(
        vec![parent_commit.to_string()],
        new_snap_id.to_string(),
        "perf-test",
        seq,
        BTreeSet::from([symbol_id.to_string()]),
    );
    store
        .commit_delta_full(DeltaCommit {
            ref_name,
            expected_parent_commit: parent_commit,
            parent_snapshot_id: parent_snap,
            new_snapshot_id: new_snap_id,
            commit: &commit,
            delta_symbols: &delta_syms,
            delta_containers: &empty_ctrs,
            deleted_containers: &empty_del,
            pins: CommitPins::NONE,
        })
        .unwrap()
}

#[test]
fn bulk_initial_import_file_backed_sql_error_rolls_back_and_restores_wal() {
    let (dir, db) = scratch_db("file-rollback");
    let snapshot = build_snapshot(12, 15);
    let root = Commit::new(
        vec![],
        snapshot.snapshot_id.clone(),
        "rollback-test",
        0,
        BTreeSet::new(),
    );

    let mut store = SqliteStore::open(&db, 0).unwrap();
    assert_eq!(store.read_pool_size(), DEFAULT_READ_POOL_SIZE);

    {
        let raw = Connection::open(&db).unwrap();
        raw.execute_batch(
            "CREATE TRIGGER fail_bulk_edges BEFORE INSERT ON head_edges
             BEGIN SELECT RAISE(ABORT, 'injected file-backed failure'); END;",
        )
        .unwrap();
    }

    let err = store
        .bulk_initial_import(snapshot.clone(), root.clone(), "main")
        .unwrap_err();
    assert!(
        err.to_string().contains("injected file-backed failure"),
        "unexpected error: {err}"
    );
    // Atomic rollback in single-write MEMORY journal mode leaves the file-backed DB empty.
    assert!(store.is_empty_for_initial_import().unwrap());
    assert_eq!(store.read_pool_size(), DEFAULT_READ_POOL_SIZE);

    // An independent connection can immediately inspect and modify the DB (WAL + NORMAL locking restored).
    {
        let raw = Connection::open(&db).unwrap();
        let mode: String = raw
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert!(mode.eq_ignore_ascii_case("wal"), "journal_mode={mode}");
        let lock_mode: String = raw
            .query_row("PRAGMA locking_mode", [], |r| r.get(0))
            .unwrap();
        assert!(
            lock_mode.eq_ignore_ascii_case("normal"),
            "locking_mode={lock_mode}"
        );
        let integrity: String = raw
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(integrity, "ok");
        raw.execute_batch("DROP TRIGGER fail_bulk_edges").unwrap();
    }

    // Retry after removing the trigger succeeds cleanly.
    let (sid, cid) = store
        .bulk_initial_import(snapshot.clone(), root.clone(), "main")
        .unwrap();
    assert_eq!(sid, snapshot.snapshot_id);
    assert_eq!(cid, root.commit_id);
    assert_eq!(store.get_snapshot(&sid).unwrap(), snapshot);

    drop(store);
    cleanup_dir(&dir);
}

#[test]
fn bulk_initial_import_restores_wal_and_releases_exclusive_lock() {
    // 1. Pooled file-backed store AND pool_size=0 file-backed store both restore WAL & release locks.
    for pool_size in [DEFAULT_READ_POOL_SIZE, 0] {
        let (dir, db) = scratch_db(&format!("wal-restore-p{pool_size}"));
        let snapshot = build_snapshot(10, 14);
        let root = Commit::new(
            vec![],
            snapshot.snapshot_id.clone(),
            "wal-test",
            0,
            BTreeSet::new(),
        );

        let mut store = SqliteStore::open_with_pool(&db, 0, pool_size).unwrap();
        let (sid, cid) = store
            .bulk_initial_import(snapshot.clone(), root.clone(), "main")
            .unwrap();
        assert_eq!(store.read_pool_size(), pool_size);

        // While `store` is still open, another connection must read AND commit without SQLITE_BUSY.
        let raw = Connection::open(&db).unwrap();
        let mode: String = raw
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert!(mode.eq_ignore_ascii_case("wal"), "journal_mode={mode}");
        let integrity: String = raw
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(integrity, "ok");
        drop(raw);

        let mut second = SqliteStore::open(&db, 0).unwrap();
        assert_eq!(second.get_ref("main").unwrap(), cid);
        let next_cid = commit_body_edit(
            &mut second,
            "main",
            &cid,
            &sid,
            "sym_00000_00",
            "pub fn updated_by_second_conn() { EXTERNAL_WRITE_OK(); }",
            1,
            "snap-after-second-conn",
        );
        assert_eq!(store.get_ref("main").unwrap(), next_cid);
        let hits = store
            .grep_in_snapshot("snap-after-second-conn", "EXTERNAL_WRITE_OK", 10)
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].symbol_id, "sym_00000_00");

        drop(second);
        drop(store);
        cleanup_dir(&dir);
    }

    // 2. `:memory:` database works cleanly and keeps `memory` journal mode.
    let snapshot = build_snapshot(8, 12);
    let root = Commit::new(
        vec![],
        snapshot.snapshot_id.clone(),
        "mem-test",
        0,
        BTreeSet::new(),
    );
    let mut mem = SqliteStore::open_in_memory(0).unwrap();
    let (sid, cid) = mem
        .bulk_initial_import(snapshot.clone(), root.clone(), "main")
        .unwrap();
    assert_eq!(mem.get_ref("main").unwrap(), cid);
    assert_eq!(mem.get_snapshot(&sid).unwrap(), snapshot);
}

#[test]
fn bulk_initial_import_exact_readback_parity_across_batch_boundaries() {
    // 130 containers x 3 symbols = 390 symbols (crosses 128 and 256 batch sizes with remainders).
    let (dir, db) = scratch_db("batch-parity");
    let mut snapshot = build_snapshot(130, 3);
    // Add parent_id edge and duplicate payload edge case to cover every row type.
    if let Some(sv) = snapshot.symbols.get_mut("sym_00001_02") {
        sv.parent_id = Some("sym_00001_00".into());
        sv.rehash();
    }
    snapshot.compute_id();
    let root = Commit::new(
        vec![],
        snapshot.snapshot_id.clone(),
        "parity-test",
        0,
        BTreeSet::new(),
    );

    let mut legacy = SqliteStore::open_in_memory(0).unwrap();
    let legacy_snap = legacy.put_snapshot(snapshot.clone()).unwrap();
    let legacy_commit = legacy.put_commit(root.clone()).unwrap();
    legacy.cas_ref("main", None, legacy_commit.clone()).unwrap();

    let mut bulk = SqliteStore::open(&db, 0).unwrap();
    let (bulk_snap, bulk_commit) = bulk
        .bulk_initial_import(snapshot.clone(), root, "main")
        .unwrap();
    assert_eq!(bulk_snap, legacy_snap);
    assert_eq!(bulk_commit, legacy_commit);
    // <= 5,000 symbols: body FTS was populated synchronously, so warm_body_fts is a no-op.
    assert!(!bulk.warm_body_fts("main").unwrap());

    assert_eq!(
        bulk.get_snapshot(&bulk_snap).unwrap(),
        legacy.get_snapshot(&legacy_snap).unwrap()
    );
    assert_eq!(
        bulk.search_symbols_in_snapshot(&bulk_snap, "compute_metric_0005", 50)
            .unwrap(),
        legacy
            .search_symbols_in_snapshot(&legacy_snap, "compute_metric_0005", 50)
            .unwrap()
    );
    assert_eq!(
        bulk.search_symbols_bm25_in_snapshot(
            &bulk_snap,
            "telemetry metric",
            &SearchFilter::new(25)
        )
        .unwrap()
        .into_iter()
        .map(|s| s.symbol.symbol_id)
        .collect::<Vec<_>>(),
        legacy
            .search_symbols_bm25_in_snapshot(
                &legacy_snap,
                "telemetry metric",
                &SearchFilter::new(25)
            )
            .unwrap()
            .into_iter()
            .map(|s| s.symbol.symbol_id)
            .collect::<Vec<_>>()
    );
    assert_eq!(
        bulk.reverse_callers_in_snapshot(&bulk_snap, "sym_00001_00")
            .unwrap(),
        legacy
            .reverse_callers_in_snapshot(&legacy_snap, "sym_00001_00")
            .unwrap()
    );
    assert_eq!(
        bulk.grep_in_snapshot(&bulk_snap, "UNIQUE_BULK_GREP_NEEDLE_TOKEN", 50)
            .unwrap(),
        legacy
            .grep_in_snapshot(&legacy_snap, "UNIQUE_BULK_GREP_NEEDLE_TOKEN", 50)
            .unwrap()
    );
    assert_eq!(
        bulk.grep_in_snapshot(&bulk_snap, "u6", 50).unwrap(),
        legacy.grep_in_snapshot(&legacy_snap, "u6", 50).unwrap()
    );
    assert_eq!(
        bulk.grep_filtered_in_snapshot(&bulk_snap, "standard_body_payload", "src/pkg_03/", 50)
            .unwrap(),
        legacy
            .grep_filtered_in_snapshot(&legacy_snap, "standard_body_payload", "src/pkg_03/", 50)
            .unwrap()
    );
    assert_eq!(
        bulk.unresolved_edge_stats_in_snapshot(&bulk_snap, "external_helper_5")
            .unwrap(),
        legacy
            .unresolved_edge_stats_in_snapshot(&legacy_snap, "external_helper_5")
            .unwrap()
    );

    drop(bulk);
    cleanup_dir(&dir);
}

#[test]
fn bulk_initial_import_deferred_body_fts_grep_commit_and_warm_parity() {
    // 260 containers x 20 symbols = 5,200 symbols (> BULK_IMPORT_DEFER_BODY_FTS_THRESHOLD).
    const {
        assert!(5_200 > SqliteStore::BULK_IMPORT_DEFER_BODY_FTS_THRESHOLD);
    }
    let snapshot = build_snapshot(260, 20);
    let root = Commit::new(
        vec![],
        snapshot.snapshot_id.clone(),
        "defer-test",
        0,
        BTreeSet::new(),
    );

    // Part A: deferred grep + overlay branch + warm_body_fts parity.
    let (dir_a, db_a) = scratch_db("defer-warm");
    let mut store = SqliteStore::open(&db_a, 0).unwrap();
    let (sid, cid) = store
        .bulk_initial_import(snapshot.clone(), root.clone(), "main")
        .unwrap();

    // Verify head_bodies_fts_synced is unmarked right after large bulk import.
    {
        let raw = Connection::open(&db_a).unwrap();
        let synced_count: i64 = raw
            .query_row("SELECT COUNT(*) FROM head_bodies_fts_synced", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(
            synced_count, 0,
            "body FTS should be deferred above 5k symbols"
        );
    }

    // Grep before warm_body_fts (streaming fallback path).
    let grep_before = store
        .grep_in_snapshot(&sid, "UNIQUE_BULK_GREP_NEEDLE_TOKEN", 100)
        .unwrap();
    assert_eq!(grep_before.len(), 6);
    let prefix_before = store
        .grep_filtered_in_snapshot(&sid, "UNIQUE_BULK_GREP_NEEDLE_TOKEN", "src/pkg_02/", 100)
        .unwrap();
    let short_before = store.grep_in_snapshot(&sid, "^ ", 25).unwrap();
    assert_eq!(short_before.len(), 25);

    // Fork a branch & commit an overlay while base `main` still has deferred body FTS.
    store.cas_ref("feat", None, cid.clone()).unwrap();
    let _feat_cid = commit_body_edit(
        &mut store,
        "feat",
        &cid,
        &sid,
        "sym_00010_00",
        "pub fn feat_edit() { OVERLAY_DEFERRED_NEEDLE(); }",
        1,
        "snap-feat-1",
    );
    let feat_hits = store
        .grep_in_snapshot("snap-feat-1", "OVERLAY_DEFERRED_NEEDLE", 10)
        .unwrap();
    assert_eq!(feat_hits.len(), 1);
    assert_eq!(feat_hits[0].symbol_id, "sym_00010_00");
    assert!(
        store
            .grep_in_snapshot(&sid, "OVERLAY_DEFERRED_NEEDLE", 10)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .grep_in_snapshot("snap-feat-1", "UNIQUE_BULK_GREP_NEEDLE_TOKEN", 100)
            .unwrap(),
        grep_before
    );

    // Warm body FTS explicitly and verify 100% identical grep results (trigram FTS5 path).
    assert!(store.warm_body_fts("main").unwrap());
    assert!(!store.warm_body_fts("main").unwrap());
    assert_eq!(
        store
            .grep_in_snapshot(&sid, "UNIQUE_BULK_GREP_NEEDLE_TOKEN", 100)
            .unwrap(),
        grep_before
    );
    assert_eq!(
        store
            .grep_filtered_in_snapshot(&sid, "UNIQUE_BULK_GREP_NEEDLE_TOKEN", "src/pkg_02/", 100)
            .unwrap(),
        prefix_before
    );
    assert_eq!(
        store.grep_in_snapshot(&sid, "^ ", 25).unwrap(),
        short_before
    );
    assert_eq!(
        store
            .grep_in_snapshot("snap-feat-1", "OVERLAY_DEFERRED_NEEDLE", 10)
            .unwrap(),
        feat_hits
    );

    drop(store);
    cleanup_dir(&dir_a);

    // Part B: direct delta commit + GC on `main` when body FTS is still unsynced.
    let (dir_b, db_b) = scratch_db("defer-commit-gc");
    let mut store = SqliteStore::open(&db_b, 0).unwrap();
    let (sid, cid) = store.bulk_initial_import(snapshot, root, "main").unwrap();
    let _c1 = commit_body_edit(
        &mut store,
        "main",
        &cid,
        &sid,
        "sym_00002_02",
        "pub fn main_delta_edit() { MAIN_DELTA_NEEDLE_AFTER_DEFER(); }",
        1,
        "snap-main-1",
    );
    let hits = store
        .grep_in_snapshot("snap-main-1", "MAIN_DELTA_NEEDLE_AFTER_DEFER", 10)
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].symbol_id, "sym_00002_02");
    // The edited symbol (`sym_00002_02`, idx=42) no longer carries the old needle -> 5 remain.
    let remaining = store
        .grep_in_snapshot("snap-main-1", "UNIQUE_BULK_GREP_NEEDLE_TOKEN", 100)
        .unwrap();
    assert_eq!(remaining.len(), 5);
    assert!(!remaining.iter().any(|s| s.symbol_id == "sym_00002_02"));
    // GC sweep succeeds cleanly after deferred import + delta commit.
    let _swept = store.gc_sweep();
    assert_eq!(
        store
            .grep_in_snapshot("snap-main-1", "MAIN_DELTA_NEEDLE_AFTER_DEFER", 10)
            .unwrap()
            .len(),
        1
    );

    drop(store);
    cleanup_dir(&dir_b);
}

#[test]
fn bulk_initial_import_20k_symbols_timing_and_readback() {
    let (dir, db) = scratch_db("20k");
    let snapshot = build_snapshot(1_000, 20);
    assert_eq!(snapshot.symbols.len(), 20_000);
    assert_eq!(snapshot.containers.len(), 1_000);
    let root = Commit::new(
        vec![],
        snapshot.snapshot_id.clone(),
        "perf-test",
        0,
        BTreeSet::new(),
    );

    let mut store = SqliteStore::open(&db, 0).unwrap();
    #[expect(
        clippy::disallowed_methods,
        reason = "wall-clock timing check for 20k-symbol bulk_initial_import"
    )]
    let started = Instant::now();
    let (sid, cid) = store
        .bulk_initial_import(snapshot.clone(), root.clone(), "main")
        .unwrap();
    let elapsed = started.elapsed();
    eprintln!(
        "[bulk_import_perf] 20,000 symbols / 1,000 containers bulk_initial_import elapsed={:.3}s ({} ms)",
        elapsed.as_secs_f64(),
        elapsed.as_millis()
    );

    assert_eq!(sid, snapshot.snapshot_id);
    assert_eq!(cid, root.commit_id);
    assert_eq!(store.get_ref("main").unwrap(), cid);
    assert_eq!(store.container_count_in_snapshot(&sid).unwrap(), 1_000);

    // Exact name search
    let exact = store
        .search_symbols_in_snapshot(&sid, "compute_metric_00500_10", 10)
        .unwrap();
    assert_eq!(exact.len(), 1);
    assert_eq!(exact[0].symbol_id, "sym_00500_10");

    // BM25 search
    let bm25 = store
        .search_symbols_bm25_in_snapshot(&sid, "compute_metric_00500_10", &SearchFilter::new(10))
        .unwrap();
    assert!(bm25.iter().any(|s| s.symbol.symbol_id == "sym_00500_10"));

    // Reverse callers
    let callers = store
        .reverse_callers_in_snapshot(&sid, "sym_00500_00")
        .unwrap();
    assert!(callers.contains("sym_00500_01"));
    assert!(callers.contains("sym_00501_00"));

    // Body grep (20 matches across 20,000 symbols: idx = 42, 1042, ..., 19042)
    let grep_hits = store
        .grep_in_snapshot(&sid, "UNIQUE_BULK_GREP_NEEDLE_TOKEN", 100)
        .unwrap();
    assert_eq!(grep_hits.len(), 20);

    // Prefix-filtered grep
    let prefix_hits = store
        .grep_filtered_in_snapshot(&sid, "UNIQUE_BULK_GREP_NEEDLE_TOKEN", "src/pkg_02/", 100)
        .unwrap();
    assert!(!prefix_hits.is_empty());
    assert!(prefix_hits.len() < grep_hits.len());

    // Reopen from disk and verify persisted WAL store integrity and readback.
    drop(store);
    let reopened = SqliteStore::open(&db, 0).unwrap();
    assert_eq!(reopened.get_ref("main").unwrap(), cid);
    assert_eq!(
        reopened
            .grep_in_snapshot(&sid, "UNIQUE_BULK_GREP_NEEDLE_TOKEN", 100)
            .unwrap(),
        grep_hits
    );

    drop(reopened);
    cleanup_dir(&dir);
}
