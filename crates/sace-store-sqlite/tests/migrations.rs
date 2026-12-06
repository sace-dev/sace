//! Integration tests for deterministic, transactional `SQLite` `PRAGMA user_version`
//! forward migrations, schema invariant verification, and legacy fixture upgrades (#108).

use rusqlite::{Connection, OpenFlags, params};
use sace_engine::{CachedTestResult, ExportProvenance, ObjectStore, StoreError};
use sace_model::{Commit, Container, Contract, Snapshot, SymbolVersion};
use sace_store_sqlite::{
    CURRENT_SCHEMA_VERSION, MIGRATIONS, SCHEMA_VERSION, SqliteStore, validate_migrations_table,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};

type TestResult = Result<(), Box<dyn std::error::Error>>;

struct TempDb(PathBuf);

impl TempDb {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        Self(std::env::temp_dir().join(format!(
            "sace-migrations-it-{label}-{}-{seq}.db",
            std::process::id()
        )))
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn sidecar(&self, suffix: &str) -> PathBuf {
        let mut p = self.0.clone().into_os_string();
        p.push(suffix);
        PathBuf::from(p)
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(self.sidecar(suffix));
        }
    }
}

fn read_pragma_i64(path: &Path, pragma: &str) -> Result<i64, rusqlite::Error> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.query_row(&format!("PRAGMA {pragma}"), [], |row| row.get(0))
}

fn make_symbol(id: &str, name: &str, body: &str, rank: u64) -> SymbolVersion {
    let mut sv = SymbolVersion {
        symbol_id: id.into(),
        alive: true,
        language: "rust".into(),
        kind: "function".into(),
        display_name: name.into(),
        namespace: "value".into(),
        container_id: "ctr_lib".into(),
        parent_id: None,
        visibility: "pub".into(),
        body: body.into(),
        doc: String::new(),
        contract: Contract::new("rust", format!("pub fn {name}();")),
        refs: BTreeSet::new(),
        order_rank: rank,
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

fn make_snapshot(symbols: Vec<SymbolVersion>) -> Snapshot {
    let mut ctr = Container::new("ctr_lib", "rust", "module", "src/lib.rs", false);
    let mut syms = BTreeMap::new();
    for sv in symbols {
        if sv.alive {
            ctr.members.push(sv.symbol_id.clone());
        }
        syms.insert(sv.symbol_id.clone(), sv);
    }
    ctr.rehash();
    let mut ctrs = BTreeMap::new();
    ctrs.insert(ctr.container_id.clone(), ctr);
    Snapshot::from_maps(syms, ctrs)
}

fn encode_zstd_blob<T: serde::Serialize>(value: &T) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let json = serde_json::to_vec(value)?;
    let compressed = zstd::bulk::compress(&json, 1)?;
    let mut out = Vec::with_capacity(4 + compressed.len());
    out.extend_from_slice(b"ZSTD");
    out.extend_from_slice(&compressed);
    Ok(out)
}

const LEGACY_V0_DDL: &str = r"
CREATE TABLE symbol_blobs (version_hash TEXT PRIMARY KEY, payload BLOB NOT NULL);
CREATE TABLE container_blobs (container_hash TEXT PRIMARY KEY, payload BLOB NOT NULL);
CREATE TABLE snapshots (
    snapshot_id TEXT PRIMARY KEY,
    parent_snapshot_id TEXT,
    sym_hashes TEXT NOT NULL,
    ctr_hashes TEXT NOT NULL
);
CREATE TABLE snapshot_symbols (
    snapshot_id TEXT NOT NULL, symbol_id TEXT NOT NULL, version_hash TEXT NOT NULL,
    display_name TEXT NOT NULL, namespace TEXT NOT NULL DEFAULT 'value',
    container_id TEXT NOT NULL, alive INTEGER NOT NULL,
    PRIMARY KEY (snapshot_id, symbol_id)
) WITHOUT ROWID;
CREATE TABLE snapshot_containers (
    snapshot_id TEXT NOT NULL, container_id TEXT NOT NULL,
    container_hash TEXT NOT NULL, path_meta TEXT NOT NULL,
    PRIMARY KEY (snapshot_id, container_id)
) WITHOUT ROWID;
CREATE TABLE snapshot_sym_deltas (
    snapshot_id TEXT NOT NULL, symbol_id TEXT NOT NULL, version_hash TEXT NOT NULL,
    display_name TEXT NOT NULL, namespace TEXT NOT NULL DEFAULT 'value',
    container_id TEXT NOT NULL, alive INTEGER NOT NULL,
    PRIMARY KEY (snapshot_id, symbol_id)
) WITHOUT ROWID;
CREATE TABLE snapshot_ctr_deltas (
    snapshot_id TEXT NOT NULL, container_id TEXT NOT NULL,
    container_hash TEXT NOT NULL, path_meta TEXT NOT NULL,
    PRIMARY KEY (snapshot_id, container_id)
) WITHOUT ROWID;
CREATE TABLE commits (commit_id TEXT PRIMARY KEY, payload TEXT NOT NULL);
CREATE TABLE refs (name TEXT PRIMARY KEY, commit_id TEXT NOT NULL);
CREATE TABLE gc_pins (
    pin_id TEXT NOT NULL, snapshot_id TEXT NOT NULL,
    PRIMARY KEY (pin_id, snapshot_id)
) WITHOUT ROWID;
";

/// Build a legacy `v0` (pre-versioning) fixture on disk using only pre-versioning core tables.
/// Populates a base snapshot on `main`, a delta snapshot on `feature`, raw JSON + zstd blobs,
/// and a GC pin, leaving `PRAGMA user_version = 0`.
fn create_legacy_v0_fixture(
    path: &Path,
) -> Result<(Commit, Snapshot, Commit, Snapshot), Box<dyn std::error::Error>> {
    let sym_a = make_symbol("sym_alpha", "alpha", "pub fn alpha() -> u32 { 1 }", 1);
    let sym_b = make_symbol("sym_beta", "beta", "pub fn beta() -> u32 { 2 }", 2);
    let base_snap = make_snapshot(vec![sym_a.clone(), sym_b.clone()]);
    let root_commit = Commit::new(
        vec![],
        base_snap.snapshot_id.clone(),
        "legacy-v0",
        1,
        BTreeSet::new(),
    );

    let sym_b_v2 = make_symbol("sym_beta", "beta", "pub fn beta() -> u32 { 42 }", 2);
    let delta_snap = make_snapshot(vec![sym_a.clone(), sym_b_v2.clone()]);
    let feature_commit = Commit::new(
        vec![root_commit.commit_id.clone()],
        delta_snap.snapshot_id.clone(),
        "legacy-v0-delta",
        2,
        BTreeSet::from(["sym_beta".to_string()]),
    );

    let conn = Connection::open(path)?;
    conn.execute_batch(LEGACY_V0_DDL)?;

    // Mix raw-JSON legacy blobs and zstd blobs to prove both survive migration intact.
    conn.execute(
        "INSERT INTO symbol_blobs VALUES (?1, ?2)",
        params![sym_a.version_hash, serde_json::to_vec(&sym_a)?],
    )?;
    conn.execute(
        "INSERT INTO symbol_blobs VALUES (?1, ?2)",
        params![sym_b.version_hash, encode_zstd_blob(&sym_b)?],
    )?;
    conn.execute(
        "INSERT INTO symbol_blobs VALUES (?1, ?2)",
        params![sym_b_v2.version_hash, encode_zstd_blob(&sym_b_v2)?],
    )?;

    let base_ctr = base_snap
        .containers
        .get("ctr_lib")
        .ok_or("missing base container")?;
    conn.execute(
        "INSERT INTO container_blobs VALUES (?1, ?2)",
        params![base_ctr.container_hash, serde_json::to_vec(base_ctr)?],
    )?;

    conn.execute(
        "INSERT INTO snapshots VALUES (?1, NULL, '{}', '{}')",
        params![base_snap.snapshot_id],
    )?;
    for sv in [&sym_a, &sym_b] {
        conn.execute(
            "INSERT INTO snapshot_symbols VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1)",
            params![
                base_snap.snapshot_id,
                sv.symbol_id,
                sv.version_hash,
                sv.display_name,
                sv.namespace,
                sv.container_id
            ],
        )?;
    }
    conn.execute(
        "INSERT INTO snapshot_containers VALUES (?1, ?2, ?3, ?4)",
        params![
            base_snap.snapshot_id,
            base_ctr.container_id,
            base_ctr.container_hash,
            base_ctr.path_meta
        ],
    )?;

    conn.execute(
        "INSERT INTO snapshots VALUES (?1, ?2, '{}', '{}')",
        params![delta_snap.snapshot_id, base_snap.snapshot_id],
    )?;
    conn.execute(
        "INSERT INTO snapshot_sym_deltas VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1)",
        params![
            delta_snap.snapshot_id,
            sym_b_v2.symbol_id,
            sym_b_v2.version_hash,
            sym_b_v2.display_name,
            sym_b_v2.namespace,
            sym_b_v2.container_id
        ],
    )?;

    conn.execute(
        "INSERT INTO commits VALUES (?1, ?2)",
        params![root_commit.commit_id, serde_json::to_string(&root_commit)?],
    )?;
    conn.execute(
        "INSERT INTO commits VALUES (?1, ?2)",
        params![
            feature_commit.commit_id,
            serde_json::to_string(&feature_commit)?
        ],
    )?;
    conn.execute(
        "INSERT INTO refs VALUES ('main', ?1)",
        params![root_commit.commit_id],
    )?;
    conn.execute(
        "INSERT INTO refs VALUES ('feature', ?1)",
        params![feature_commit.commit_id],
    )?;
    conn.execute(
        "INSERT INTO gc_pins VALUES ('legacy_pin', ?1)",
        params![base_snap.snapshot_id],
    )?;
    conn.execute_batch("PRAGMA user_version = 0;")?;
    Ok((root_commit, base_snap, feature_commit, delta_snap))
}

#[test]
fn fresh_db_stamps_current_schema_version_and_passes_invariants() -> TestResult {
    assert_eq!(SCHEMA_VERSION, CURRENT_SCHEMA_VERSION);
    validate_migrations_table(MIGRATIONS, CURRENT_SCHEMA_VERSION)?;

    let mem = SqliteStore::open_in_memory(4)?;
    assert_eq!(mem.schema_version()?, CURRENT_SCHEMA_VERSION);
    let mem_inv = mem.verify_schema_invariants()?;
    assert_eq!(mem_inv.user_version, CURRENT_SCHEMA_VERSION);

    let tmp = TempDb::new("fresh");
    {
        let store = SqliteStore::open(tmp.path(), 4)?;
        assert_eq!(store.schema_version()?, CURRENT_SCHEMA_VERSION);
        let inv = store.verify_schema_invariants()?;
        assert_eq!(inv.user_version, CURRENT_SCHEMA_VERSION);
        assert!(inv.required_tables_checked >= 30);
        assert!(inv.required_indexes_checked >= 15);
        assert!(inv.required_columns_checked >= 3);
    }
    assert_eq!(
        read_pragma_i64(tmp.path(), "user_version")?,
        i64::from(CURRENT_SCHEMA_VERSION)
    );
    Ok(())
}

#[test]
fn legacy_v0_fixture_upgrades_cleanly_preserving_all_data() -> TestResult {
    let tmp = TempDb::new("legacy_v0");
    let (root_commit, base_snap, feature_commit, delta_snap) =
        create_legacy_v0_fixture(tmp.path())?;
    assert_eq!(read_pragma_i64(tmp.path(), "user_version")?, 0);

    let mut store = SqliteStore::open(tmp.path(), 8)?;
    assert_eq!(store.schema_version()?, CURRENT_SCHEMA_VERSION);
    store.verify_schema_invariants()?;

    // 100% of refs, commits, base/delta snapshots, blobs, and GC pins preserved.
    let (got_main_commit, got_main_snap) = store.head_snapshot("main")?;
    assert_eq!(got_main_commit.commit_id, root_commit.commit_id);
    assert_eq!(got_main_snap.snapshot_id, base_snap.snapshot_id);
    assert_eq!(
        got_main_snap
            .symbols
            .get("sym_alpha")
            .ok_or("missing sym_alpha")?
            .body,
        "pub fn alpha() -> u32 { 1 }"
    );
    assert_eq!(
        got_main_snap
            .symbols
            .get("sym_beta")
            .ok_or("missing sym_beta")?
            .body,
        "pub fn beta() -> u32 { 2 }"
    );

    let (got_feat_commit, got_feat_snap) = store.head_snapshot("feature")?;
    assert_eq!(got_feat_commit.commit_id, feature_commit.commit_id);
    assert_eq!(got_feat_snap.snapshot_id, delta_snap.snapshot_id);
    assert_eq!(
        got_feat_snap
            .symbols
            .get("sym_beta")
            .ok_or("missing delta sym_beta")?
            .body,
        "pub fn beta() -> u32 { 42 }"
    );
    assert_eq!(store.stats().active_pins, 1);

    // v2 features work immediately after upgrade.
    store.set_scoped_tx_test_gate(11, &delta_snap.snapshot_id, Some("crates/sace-model"))?;
    assert_eq!(
        store.get_scoped_tx_test_gate(11)?,
        Some((
            delta_snap.snapshot_id.clone(),
            Some("crates/sace-model".to_string())
        ))
    );
    store.record_git_checkout_provenance(
        &root_commit.commit_id,
        "1111111111111111111111111111111111111111",
        "",
    )?;
    store.record_export_provenance(&[(
        "sym_alpha".to_string(),
        base_snap
            .symbols
            .get("sym_alpha")
            .ok_or("missing sym_alpha")?
            .version_hash
            .clone(),
        ExportProvenance {
            body_commit: root_commit.commit_id.clone(),
            meta_commit: root_commit.commit_id.clone(),
            last_commit: root_commit.commit_id.clone(),
        },
    )])?;
    drop(store);

    assert_eq!(
        read_pragma_i64(tmp.path(), "user_version")?,
        i64::from(CURRENT_SCHEMA_VERSION)
    );
    Ok(())
}

#[test]
fn legacy_v1_fixture_upgrades_cleanly_preserving_data_and_test_gates() -> TestResult {
    let tmp = TempDb::new("legacy_v1");
    let (root_commit, base_snap, _feature_commit, _delta_snap) =
        create_legacy_v0_fixture(tmp.path())?;
    {
        // Upgrade fixture shape to v1: add v1 `tx_test_gates` WITHOUT `tested_scope`.
        let conn = Connection::open(tmp.path())?;
        conn.execute_batch(
            "CREATE TABLE tx_test_gates (tx_id INTEGER PRIMARY KEY, tested_snapshot TEXT NOT NULL);
             PRAGMA user_version = 1;",
        )?;
        conn.execute(
            "INSERT INTO tx_test_gates (tx_id, tested_snapshot) VALUES (7, ?1)",
            params![base_snap.snapshot_id],
        )?;
    }
    assert_eq!(read_pragma_i64(tmp.path(), "user_version")?, 1);

    let store = SqliteStore::open(tmp.path(), 8)?;
    assert_eq!(store.schema_version()?, CURRENT_SCHEMA_VERSION);
    store.verify_schema_invariants()?;

    // Existing commit/snapshot data and legacy unscoped test gate row are preserved.
    let (commit, snap) = store.head_snapshot("main")?;
    assert_eq!(commit.commit_id, root_commit.commit_id);
    assert_eq!(snap.snapshot_id, base_snap.snapshot_id);
    assert_eq!(
        store.get_scoped_tx_test_gate(7)?,
        Some((base_snap.snapshot_id.clone(), None))
    );

    // New `tested_scope` column works after v1 -> v2 migration.
    store.set_scoped_tx_test_gate(8, &base_snap.snapshot_id, Some("src/lib.rs"))?;
    assert_eq!(
        store.get_scoped_tx_test_gate(8)?,
        Some((base_snap.snapshot_id, Some("src/lib.rs".to_string())))
    );
    Ok(())
}

#[test]
fn future_schema_version_rejected_without_mutating_single_byte() -> TestResult {
    for future_ver in [CURRENT_SCHEMA_VERSION + 1, CURRENT_SCHEMA_VERSION + 97] {
        let tmp = TempDb::new(&format!("future_v{future_ver}"));
        {
            let conn = Connection::open(tmp.path())?;
            conn.execute_batch(&format!(
                "CREATE TABLE future_sentinel (k TEXT PRIMARY KEY, v TEXT NOT NULL);
                 INSERT INTO future_sentinel VALUES ('state', 'untouched');
                 PRAGMA user_version = {future_ver};"
            ))?;
        }
        let before = std::fs::read(tmp.path())?;

        for (label, result) in [
            ("SqliteStore::open", SqliteStore::open(tmp.path(), 4)),
            (
                "SqliteStore::open_with_pool",
                SqliteStore::open_with_pool(tmp.path(), 4, 2),
            ),
            (
                "SqliteStore::open_status_reader",
                SqliteStore::open_status_reader(tmp.path()),
            ),
        ] {
            let err = result
                .err()
                .ok_or_else(|| format!("{label} unexpectedly accepted v{future_ver}"))?;
            assert!(
                matches!(err, StoreError::Backend(_)),
                "{label}: expected StoreError::Backend, got {err:?}"
            );
            let msg = err.to_string();
            assert!(
                msg.contains(&format!("v{future_ver}"))
                    && msg.contains(&format!("v{CURRENT_SCHEMA_VERSION}")),
                "{label}: expected both schema versions in error, got: {msg}"
            );
            assert!(
                msg.to_ascii_lowercase().contains("upgrade"),
                "{label}: expected upgrade guidance in error, got: {msg}"
            );
        }

        assert_eq!(
            std::fs::read(tmp.path())?,
            before,
            "future v{future_ver} DB must not have a single byte modified"
        );
        assert!(
            !tmp.sidecar("-wal").exists() && !tmp.sidecar("-shm").exists(),
            "future v{future_ver} DB must not gain WAL/SHM sidecars"
        );
        assert_eq!(
            read_pragma_i64(tmp.path(), "user_version")?,
            i64::from(future_ver)
        );
    }
    Ok(())
}

#[test]
fn negative_schema_version_rejected_without_mutating_single_byte() -> TestResult {
    let tmp = TempDb::new("negative");
    {
        let conn = Connection::open(tmp.path())?;
        conn.execute_batch("CREATE TABLE sentinel (x INTEGER); PRAGMA user_version = -1;")?;
    }
    let before = std::fs::read(tmp.path())?;

    let err = SqliteStore::open(tmp.path(), 4)
        .err()
        .ok_or("expected open to reject negative user_version")?;
    assert!(matches!(err, StoreError::Backend(_)));
    assert!(err.to_string().contains("-1"));

    let status_err = SqliteStore::open_status_reader(tmp.path())
        .err()
        .ok_or("expected status reader to reject negative user_version")?;
    assert!(matches!(status_err, StoreError::Backend(_)));

    assert_eq!(std::fs::read(tmp.path())?, before);
    assert!(!tmp.sidecar("-wal").exists() && !tmp.sidecar("-shm").exists());
    Ok(())
}

#[test]
fn reopening_upgraded_db_is_idempotent_with_zero_schema_writes() -> TestResult {
    let tmp = TempDb::new("idempotent");
    let (root_commit, base_snap, _feature_commit, _delta_snap) =
        create_legacy_v0_fixture(tmp.path())?;

    // First writer open upgrades v0 -> CURRENT_SCHEMA_VERSION.
    {
        let store = SqliteStore::open(tmp.path(), 4)?;
        assert_eq!(store.schema_version()?, CURRENT_SCHEMA_VERSION);
        store.verify_schema_invariants()?;
    }

    let schema_cookie_before = read_pragma_i64(tmp.path(), "schema_version")?;
    let user_version_before = read_pragma_i64(tmp.path(), "user_version")?;
    let bytes_before = std::fs::read(tmp.path())?;
    assert_eq!(user_version_before, i64::from(CURRENT_SCHEMA_VERSION));

    // Re-opening multiple times must perform zero schema writes and leave bytes identical.
    for _ in 0..3 {
        let store = SqliteStore::open(tmp.path(), 4)?;
        assert_eq!(store.schema_version()?, CURRENT_SCHEMA_VERSION);
        store.verify_schema_invariants()?;
        let (commit, snap) = store.head_snapshot("main")?;
        assert_eq!(commit.commit_id, root_commit.commit_id);
        assert_eq!(snap.snapshot_id, base_snap.snapshot_id);
    }

    assert_eq!(
        read_pragma_i64(tmp.path(), "schema_version")?,
        schema_cookie_before,
        "re-opening an already-current DB must not mutate PRAGMA schema_version"
    );
    assert_eq!(
        read_pragma_i64(tmp.path(), "user_version")?,
        user_version_before
    );
    assert_eq!(
        std::fs::read(tmp.path())?,
        bytes_before,
        "re-opening an already-current DB must perform zero database writes"
    );
    Ok(())
}

#[test]
fn concurrent_openers_on_legacy_v0_db_upgrade_safely() -> TestResult {
    let tmp = TempDb::new("concurrent_v0");
    let (root_commit, base_snap, _feature_commit, _delta_snap) =
        create_legacy_v0_fixture(tmp.path())?;
    let path = Arc::new(tmp.path().to_path_buf());
    let barrier = Arc::new(Barrier::new(4));

    let mut handles = Vec::new();
    for _ in 0..4 {
        let path = Arc::clone(&path);
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(
            move || -> Result<(String, String), String> {
                barrier.wait();
                let store = SqliteStore::open(path.as_ref(), 4).map_err(|e| e.to_string())?;
                let ver = store.schema_version().map_err(|e| e.to_string())?;
                if ver != CURRENT_SCHEMA_VERSION {
                    return Err(format!("expected v{CURRENT_SCHEMA_VERSION}, got v{ver}"));
                }
                store
                    .verify_schema_invariants()
                    .map_err(|e| e.to_string())?;
                let (commit, snap) = store.head_snapshot("main").map_err(|e| e.to_string())?;
                Ok((commit.commit_id, snap.snapshot_id))
            },
        ));
    }

    for handle in handles {
        let (cid, sid) = handle
            .join()
            .map_err(|_| "concurrent opener thread panicked")??;
        assert_eq!(cid, root_commit.commit_id);
        assert_eq!(sid, base_snap.snapshot_id);
    }
    assert_eq!(
        read_pragma_i64(tmp.path(), "user_version")?,
        i64::from(CURRENT_SCHEMA_VERSION)
    );
    Ok(())
}

#[test]
fn pre_cache_v2_db_atomically_creates_test_result_cache_preserving_data() -> TestResult {
    let tmp = TempDb::new("pre_cache_v2");
    let sym_a = make_symbol("sym_alpha", "alpha", "pub fn alpha() -> u32 { 7 }", 1);
    let base_snap = make_snapshot(vec![sym_a]);
    let root_commit = Commit::new(
        vec![],
        base_snap.snapshot_id.clone(),
        "pre-cache-v2",
        1,
        BTreeSet::new(),
    );

    {
        let mut store = SqliteStore::open(tmp.path(), 8)?;
        store.put_snapshot(base_snap.clone())?;
        let cid = store.put_commit(root_commit.clone())?;
        store.cas_ref("main", None, cid)?;
        store.set_scoped_tx_test_gate(9, &base_snap.snapshot_id, Some("src/lib.rs"))?;
    }
    {
        let conn = Connection::open(tmp.path())?;
        conn.execute_batch(
            "DROP INDEX idx_test_result_cache_lru;
             DROP TABLE test_result_cache;",
        )?;
        let has_table: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'test_result_cache')",
            [],
            |row| row.get(0),
        )?;
        let has_index: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'index' AND name = 'idx_test_result_cache_lru')",
            [],
            |row| row.get(0),
        )?;
        assert!(!has_table && !has_index);
    }
    assert_eq!(read_pragma_i64(tmp.path(), "user_version")?, 2);

    let mut store = SqliteStore::open(tmp.path(), 8)?;
    assert_eq!(store.schema_version()?, CURRENT_SCHEMA_VERSION);
    store.verify_schema_invariants()?;

    let (got_commit, got_snap) = store.head_snapshot("main")?;
    assert_eq!(got_commit.commit_id, root_commit.commit_id);
    assert_eq!(got_snap.snapshot_id, base_snap.snapshot_id);
    assert_eq!(
        got_snap
            .symbols
            .get("sym_alpha")
            .ok_or("missing sym_alpha after pre-cache v2 upgrade")?
            .body,
        "pub fn alpha() -> u32 { 7 }"
    );
    assert_eq!(
        store.get_scoped_tx_test_gate(9)?,
        Some((base_snap.snapshot_id, Some("src/lib.rs".to_string())))
    );

    let entry = CachedTestResult {
        exit_code: 0,
        stdout_tail: "ok".into(),
        stderr_tail: String::new(),
        duration_ms: 12,
        created_at: 100,
        last_used_at: 100,
    };
    store.put_cached_test_result("k_pre_cache_v2", &entry)?;
    assert_eq!(
        store
            .get_cached_test_result("k_pre_cache_v2")?
            .map(|e| e.stdout_tail),
        Some("ok".to_string())
    );
    drop(store);

    let conn = Connection::open_with_flags(tmp.path(), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let has_table: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'test_result_cache')",
        [],
        |row| row.get(0),
    )?;
    let has_index: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'index' AND name = 'idx_test_result_cache_lru')",
        [],
        |row| row.get(0),
    )?;
    assert!(has_table, "test_result_cache table must exist after open");
    assert!(
        has_index,
        "idx_test_result_cache_lru index must exist after open"
    );
    Ok(())
}
