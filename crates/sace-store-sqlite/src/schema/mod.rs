//! Schema initialization, index rebuilds, delta application, and exact search internals.

mod delta;
mod fts;

use crate::migrations;
use crate::{BoundedSnapshotCache, ReadPool, SqliteStore, backend};
use rusqlite::Connection;
use sace_engine::StoreError;
use sace_model::{ContainerId, SymbolId, VersionHash};
use std::collections::BTreeMap;
use std::sync::Mutex;

pub(crate) type SnapshotManifest = (
    BTreeMap<SymbolId, VersionHash>,
    BTreeMap<ContainerId, String>,
);

/// Core content-addressed blobs, snapshots, sparse deltas, commits, refs, Git provenance,
/// export receipts, test gates, and GC pins.
pub(crate) const CORE_STORE_DDL: &str = r"
CREATE TABLE IF NOT EXISTS symbol_blobs (
    version_hash TEXT PRIMARY KEY,
    payload      BLOB NOT NULL
);

CREATE TABLE IF NOT EXISTS container_blobs (
    container_hash TEXT PRIMARY KEY,
    payload        BLOB NOT NULL
);

CREATE TABLE IF NOT EXISTS snapshots (
    snapshot_id        TEXT PRIMARY KEY,
    parent_snapshot_id TEXT,
    sym_hashes         TEXT NOT NULL,
    ctr_hashes         TEXT NOT NULL
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS snapshot_symbols (
    snapshot_id  TEXT NOT NULL,
    symbol_id    TEXT NOT NULL,
    version_hash TEXT NOT NULL,
    display_name TEXT NOT NULL,
    namespace    TEXT NOT NULL DEFAULT 'value',
    container_id TEXT NOT NULL,
    alive        INTEGER NOT NULL,
    PRIMARY KEY (snapshot_id, symbol_id)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS snapshot_containers (
    snapshot_id    TEXT NOT NULL,
    container_id   TEXT NOT NULL,
    container_hash TEXT NOT NULL,
    path_meta      TEXT NOT NULL,
    PRIMARY KEY (snapshot_id, container_id)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS snapshot_sym_deltas (
    snapshot_id  TEXT NOT NULL,
    symbol_id    TEXT NOT NULL,
    version_hash TEXT NOT NULL,
    display_name TEXT NOT NULL,
    namespace    TEXT NOT NULL DEFAULT 'value',
    container_id TEXT NOT NULL,
    alive        INTEGER NOT NULL,
    PRIMARY KEY (snapshot_id, symbol_id)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS idx_ssd_ctr
    ON snapshot_sym_deltas(snapshot_id, container_id);

CREATE TABLE IF NOT EXISTS snapshot_ctr_deltas (
    snapshot_id    TEXT NOT NULL,
    container_id   TEXT NOT NULL,
    container_hash TEXT NOT NULL,
    path_meta      TEXT NOT NULL,
    PRIMARY KEY (snapshot_id, container_id)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS idx_scd_path
    ON snapshot_ctr_deltas(snapshot_id, path_meta);

CREATE TABLE IF NOT EXISTS commits (
    commit_id TEXT PRIMARY KEY,
    payload   TEXT NOT NULL
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS refs (
    name      TEXT PRIMARY KEY,
    commit_id TEXT NOT NULL
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS git_commits (
    git_sha   TEXT PRIMARY KEY,
    commit_id TEXT NOT NULL
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS git_ref_cursors (
    ref_name  TEXT PRIMARY KEY,
    git_sha   TEXT NOT NULL,
    commit_id TEXT NOT NULL
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS git_checkout_provenance (
    commit_id TEXT PRIMARY KEY,
    git_sha   TEXT NOT NULL,
    prefix    TEXT NOT NULL
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS export_receipts (
    symbol_id    TEXT NOT NULL,
    version_hash TEXT NOT NULL,
    body_commit  TEXT NOT NULL,
    meta_commit  TEXT NOT NULL,
    last_commit  TEXT NOT NULL,
    PRIMARY KEY (symbol_id, version_hash)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS tx_test_gates (
    tx_id           INTEGER PRIMARY KEY,
    tested_snapshot TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS test_result_cache (
    cache_key    TEXT PRIMARY KEY,
    exit_code    INTEGER NOT NULL CHECK (exit_code = 0),
    stdout_tail  TEXT NOT NULL,
    stderr_tail  TEXT NOT NULL,
    duration_ms  INTEGER NOT NULL,
    created_at   INTEGER NOT NULL,
    last_used_at INTEGER NOT NULL
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS idx_test_result_cache_lru
    ON test_result_cache(last_used_at, created_at, cache_key);

CREATE TABLE IF NOT EXISTS gc_pins (
    pin_id      TEXT NOT NULL,
    snapshot_id TEXT NOT NULL,
    PRIMARY KEY (pin_id, snapshot_id)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS idx_gc_pins_snap ON gc_pins(snapshot_id);
";

/// Materialized HEAD indexes, FTS5 trigram / BM25 search tables, unresolved edge index,
/// and overlay HEAD tables (#77).
pub(crate) const HEAD_INDEX_DDL: &str = r"
CREATE TABLE IF NOT EXISTS initial_caller_directives (
    snapshot_id TEXT PRIMARY KEY REFERENCES snapshots(snapshot_id) ON DELETE CASCADE,
    format      INTEGER NOT NULL,
    payload     TEXT NOT NULL
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS head_refs_synced (
    ref_name    TEXT PRIMARY KEY,
    snapshot_id TEXT NOT NULL
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS head_symbols (
    ref_name     TEXT NOT NULL,
    symbol_id    TEXT NOT NULL,
    version_hash TEXT NOT NULL,
    display_name TEXT NOT NULL,
    namespace    TEXT NOT NULL,
    container_id TEXT NOT NULL,
    alive        INTEGER NOT NULL,
    PRIMARY KEY (ref_name, symbol_id)
);

CREATE TABLE IF NOT EXISTS head_containers (
    ref_name       TEXT NOT NULL,
    container_id   TEXT NOT NULL,
    container_hash TEXT NOT NULL,
    path_meta      TEXT NOT NULL,
    PRIMARY KEY (ref_name, container_id)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS head_edges (
    ref_name TEXT NOT NULL,
    from_id  TEXT NOT NULL,
    to_id    TEXT NOT NULL,
    PRIMARY KEY (ref_name, from_id, to_id)
) WITHOUT ROWID;

CREATE VIRTUAL TABLE IF NOT EXISTS head_symbols_fts USING fts5(
    ref_name UNINDEXED,
    symbol_id UNINDEXED,
    display_name,
    tokenize = 'trigram'
);

CREATE TABLE IF NOT EXISTS head_bodies_fts_synced (
    ref_name    TEXT PRIMARY KEY,
    snapshot_id TEXT NOT NULL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS head_bodies_fts_ids (
    id        INTEGER PRIMARY KEY,
    ref_name  TEXT NOT NULL,
    symbol_id TEXT NOT NULL,
    UNIQUE (ref_name, symbol_id)
);
CREATE VIRTUAL TABLE IF NOT EXISTS head_bodies_fts USING fts5(
    ref_name UNINDEXED,
    symbol_id UNINDEXED,
    body,
    content = '',
    contentless_delete = 1,
    detail = none,
    tokenize = 'trigram case_sensitive 1'
);

CREATE TABLE IF NOT EXISTS head_search_fts_synced (
    ref_name    TEXT PRIMARY KEY,
    snapshot_id TEXT NOT NULL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS head_search_fts_ids (
    id           INTEGER PRIMARY KEY,
    ref_name     TEXT NOT NULL,
    symbol_id    TEXT NOT NULL,
    container_id TEXT NOT NULL,
    kind         TEXT NOT NULL,
    UNIQUE (ref_name, symbol_id)
);
CREATE INDEX IF NOT EXISTS idx_hsfi_ctr
    ON head_search_fts_ids(ref_name, container_id);
CREATE VIRTUAL TABLE IF NOT EXISTS head_search_fts USING fts5(
    name_tokens,
    path_tokens,
    contract_tokens,
    doc_tokens,
    content = '',
    contentless_delete = 1,
    tokenize = 'porter unicode61'
);

CREATE TABLE IF NOT EXISTS head_unresolved_edges (
    ref_name TEXT NOT NULL,
    from_id  TEXT NOT NULL,
    to_name  TEXT NOT NULL,
    PRIMARY KEY (ref_name, from_id, to_name)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS head_overlays (
    ov_key      TEXT PRIMARY KEY,
    base_key    TEXT NOT NULL,
    snapshot_id TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_ho_snap ON head_overlays(snapshot_id);
CREATE INDEX IF NOT EXISTS idx_ho_base ON head_overlays(base_key);

CREATE TABLE IF NOT EXISTS head_overlay_masks (
    ov_key TEXT NOT NULL,
    kind   INTEGER NOT NULL,
    id     TEXT NOT NULL,
    PRIMARY KEY (ov_key, kind, id)
) WITHOUT ROWID;
";

pub(crate) const INITIAL_IMPORT_INDEXES: &str = r"
CREATE INDEX IF NOT EXISTS idx_ss_ctr
                ON snapshot_symbols(snapshot_id, container_id, alive);
CREATE INDEX IF NOT EXISTS idx_sc_path
                ON snapshot_containers(snapshot_id, path_meta);
CREATE INDEX IF NOT EXISTS idx_hs_ctr
                ON head_symbols(ref_name, container_id, alive, symbol_id);
CREATE INDEX IF NOT EXISTS idx_hs_scope
                ON head_symbols(ref_name, container_id, namespace, display_name, alive);
CREATE INDEX IF NOT EXISTS idx_hs_name
                ON head_symbols(ref_name, alive, display_name COLLATE NOCASE);
CREATE INDEX IF NOT EXISTS idx_hc_path
                ON head_containers(ref_name, path_meta);
CREATE INDEX IF NOT EXISTS idx_he_rev
                ON head_edges(ref_name, to_id, from_id);
";

impl SqliteStore {
    pub(crate) fn init_conn_impl(
        mut conn: Connection,
        cache_cap: usize,
    ) -> Result<Self, StoreError> {
        conn.busy_timeout(std::time::Duration::from_secs(10))
            .map_err(backend)?;
        // Set 2 KiB pages on brand-new empty DBs BEFORE WAL/DDL (#28); existing DBs (including
        // legacy 4 KiB and future-version DBs) have page_count > 0 and are untouched here.
        let page_count: i64 = conn
            .query_row("PRAGMA page_count;", [], |r| r.get(0))
            .map_err(backend)?;
        if page_count == 0 {
            let raw_version: i64 = conn
                .query_row("PRAGMA user_version;", [], |r| r.get(0))
                .map_err(backend)?;
            if raw_version == 0 {
                conn.execute_batch("PRAGMA page_size = 2048;")
                    .map_err(backend)?;
            }
        }
        migrations::ensure_schema_ready(&mut conn)?;
        if migrations::has_legacy_git_sync_intents(&conn)? {
            Self::retire_legacy_git_sync_intents(&mut conn)?;
        }

        Ok(Self {
            conn: Mutex::new(conn),
            cache: Mutex::new(BoundedSnapshotCache::new(cache_cap)),
            caller_directive_cache: Mutex::new(
                crate::caller_directives::CallerDirectiveCache::new(true),
            ),
            unresolved_container_languages: Mutex::default(),
            readers: ReadPool::disabled(),
            test_cache: Mutex::new(crate::test_cache::TestCacheSidecar::open_in_memory(
                crate::test_cache::test_cache_config_from_env(None),
            )),
        })
    }
}
