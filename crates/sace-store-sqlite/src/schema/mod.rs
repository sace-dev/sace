//! Schema initialization, index rebuilds, delta application, and exact search internals.

mod delta;
mod fts;

use crate::durable_tx;
use crate::{
    BoundedSnapshotCache, ReadPool, SCHEMA_VERSION, SqliteStore, backend, check_schema_version,
};
use rusqlite::Connection;
use sace_engine::StoreError;
use sace_model::{ContainerId, SymbolId, VersionHash};
use std::collections::BTreeMap;
use std::sync::Mutex;

pub(crate) type SnapshotManifest = (
    BTreeMap<SymbolId, VersionHash>,
    BTreeMap<ContainerId, String>,
);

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
        // Fail closed BEFORE `PRAGMA journal_mode = WAL` or any DDL so a database created by a
        // newer version of SACE is never mutated on disk.
        let existing_version = check_schema_version(&conn)?;

        conn.execute_batch(
            r"
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA foreign_keys = ON;
            PRAGMA cache_size = -16384;
            PRAGMA mmap_size = 67108864;
            PRAGMA temp_store = MEMORY;

            -- Deduplicated immutable content-addressed blobs (written ONCE per unique hash)
            CREATE TABLE IF NOT EXISTS symbol_blobs (
                version_hash TEXT PRIMARY KEY,
                payload      BLOB NOT NULL
            );

            CREATE TABLE IF NOT EXISTS container_blobs (
                container_hash TEXT PRIMARY KEY,
                payload        BLOB NOT NULL
            );

            -- Base (`parent_snapshot_id IS NULL`) or O(k) delta (`parent_snapshot_id IS NOT NULL`) snapshots
            CREATE TABLE IF NOT EXISTS snapshots (
                snapshot_id        TEXT PRIMARY KEY,
                parent_snapshot_id TEXT,
                sym_hashes         TEXT NOT NULL,
                ctr_hashes         TEXT NOT NULL
            );

            -- Base snapshot indexed tables (populated once for base snapshots)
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

            -- Sparse O(k) delta tables (k rows per delta commit, NEVER N rows!)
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

            -- Materialized lightning-fast HEAD indexes per ref (SACE v3 §7, `proofs/SACE/Delta.lean`)
            CREATE TABLE IF NOT EXISTS head_refs_synced (
                ref_name    TEXT PRIMARY KEY,
                snapshot_id TEXT NOT NULL
            );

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

            -- Reverse-dependency edge index: covering O(deg) sub-millisecond `callers` & `impacted`!
            CREATE TABLE IF NOT EXISTS head_edges (
                ref_name TEXT NOT NULL,
                from_id  TEXT NOT NULL,
                to_id    TEXT NOT NULL,
                PRIMARY KEY (ref_name, from_id, to_id)
            ) WITHOUT ROWID;

            -- SQLite FTS5 trigram index for sub-millisecond substring `search_symbols` on 300k+ symbols!
            CREATE VIRTUAL TABLE IF NOT EXISTS head_symbols_fts USING fts5(
                ref_name UNINDEXED,
                symbol_id UNINDEXED,
                display_name,
                tokenize = 'trigram'
            );

            -- Body grep index (`grep_graph`): one FTS5 trigram row per LIVE head symbol, keyed by
            -- `rowid = head_bodies_fts_ids.id` (an INTEGER PRIMARY KEY owned by this index, so
            -- `VACUUM` never renumbers it) so per-symbol deletes are O(log n) rowid lookups, never
            -- a scan of the UNINDEXED columns. Contentless
            -- (`content=''`) and position-free (`detail=none`): bodies already live zstd-compressed
            -- in `symbol_blobs`, so only per-trigram rowid lists are stored; a query ANDs the
            -- pattern's trigrams and every candidate is re-read and re-checked against its blob.
            -- Trusted for a ref ONLY while `head_bodies_fts_synced.snapshot_id` equals that ref's
            -- synced HEAD; maintained inside the same transaction as the other `head_*` indexes.
            CREATE TABLE IF NOT EXISTS head_bodies_fts_synced (
                ref_name    TEXT PRIMARY KEY,
                snapshot_id TEXT NOT NULL
            );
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

            -- Natural-language BM25 search index (`search_symbols` mode semantic / hybrid): one
            -- row per LIVE head symbol with identifier-split name / container-path / contract /
            -- doc token columns (`sace_engine::search`), porter-stemmed. Keyed exactly like
            -- `head_bodies_fts` (`rowid = head_search_fts_ids.id`, VACUUM-stable), and the ids
            -- side-table carries `container_id` + `kind` so `path_prefix` / `kind` filter
            -- BEFORE `LIMIT`. Contentless: tokens are derived data. Trusted for a ref ONLY while
            -- `head_search_fts_synced.snapshot_id` equals that ref's synced HEAD.
            CREATE TABLE IF NOT EXISTS head_search_fts_synced (
                ref_name    TEXT PRIMARY KEY,
                snapshot_id TEXT NOT NULL
            );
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
            -- `Unresolved` edges of live head symbols (`callers` coverage reporting); maintained
            -- and synced together with `head_search_fts`.
            CREATE TABLE IF NOT EXISTS head_unresolved_edges (
                ref_name TEXT NOT NULL,
                from_id  TEXT NOT NULL,
                to_name  TEXT NOT NULL,
                PRIMARY KEY (ref_name, from_id, to_name)
            ) WITHOUT ROWID;

            -- Overlay HEAD indexes (#77): the HEAD index of a diverged ref is the materialized
            -- index `base_key` plus the overlay's OWN rows, kept in every `head_*` table above
            -- under the opaque key `ov_key` (complete per-symbol rows, so per-key joins stay
            -- valid). Additive: older DBs gain the (empty) tables on open.
            CREATE TABLE IF NOT EXISTS head_overlays (
                ov_key      TEXT PRIMARY KEY,
                base_key    TEXT NOT NULL,
                snapshot_id TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_ho_snap ON head_overlays(snapshot_id);
            CREATE INDEX IF NOT EXISTS idx_ho_base ON head_overlays(base_key);
            -- Symbol (`kind` 0) / container (`kind` 1) ids whose base row an overlay hides: the
            -- overlay's own row under `ov_key` is the HEAD record, and no row means absent.
            CREATE TABLE IF NOT EXISTS head_overlay_masks (
                ov_key TEXT NOT NULL,
                kind   INTEGER NOT NULL,
                id     TEXT NOT NULL,
                PRIMARY KEY (ov_key, kind, id)
            ) WITHOUT ROWID;

            -- Immutable multi-parent DAG commits
            CREATE TABLE IF NOT EXISTS commits (
                commit_id TEXT PRIMARY KEY,
                payload   TEXT NOT NULL
            );

            -- Mutable CAS refs
            CREATE TABLE IF NOT EXISTS refs (
                name      TEXT PRIMARY KEY,
                commit_id TEXT NOT NULL
            );

            -- Git commit SHA -> SACE commit id (`--import`, `sync_from_git`), so every `ref`
            -- parameter accepts a Git SHA or an unambiguous prefix. Additive: older DBs gain the
            -- (empty) table on open.
            CREATE TABLE IF NOT EXISTS git_commits (
                git_sha   TEXT PRIMARY KEY,
                commit_id TEXT NOT NULL
            ) WITHOUT ROWID;

            -- Tracking ref -> Git SHA it was last synced from + the SACE commit holding that sync
            -- (#55, `pull_from_git` / `sync_from_git` cursor). Additive: older DBs gain the
            -- (empty) table on open.
            CREATE TABLE IF NOT EXISTS git_ref_cursors (
                ref_name  TEXT PRIMARY KEY,
                git_sha   TEXT NOT NULL,
                commit_id TEXT NOT NULL
            ) WITHOUT ROWID;

            -- Exact checkout provenance (`commit_id -> (git_sha, subdir_prefix)`) recorded only
            -- for clean Git imports and exact-parent Git syncs (#334). Additive: older DBs gain
            -- the (empty) table on open and fail closed on delta checkout validation.
            CREATE TABLE IF NOT EXISTS git_checkout_provenance (
                commit_id TEXT PRIMARY KEY,
                git_sha   TEXT NOT NULL,
                prefix    TEXT NOT NULL
            ) WITHOUT ROWID;

            -- Export receipts (#56): provenance of every symbol version an export wrote to Git,
            -- so `sync_from_git` re-importing that exact version (GitHub squash / rebase merge)
            -- keeps it causally before newer local edits. Additive: older DBs gain the (empty)
            -- table on open.
            CREATE TABLE IF NOT EXISTS export_receipts (
                symbol_id    TEXT NOT NULL,
                version_hash TEXT NOT NULL,
                body_commit  TEXT NOT NULL,
                meta_commit  TEXT NOT NULL,
                last_commit  TEXT NOT NULL,
                PRIMARY KEY (symbol_id, version_hash)
            ) WITHOUT ROWID;

            -- Fail-closed `run_tests` gates of open SGP txs (`queue_on_busy`): a row means the
            -- tx may only commit after a passing test of exactly `tested_snapshot` (its base).
            -- Cleared in the same SQLite transaction that closes the tx's `sgp_txs` row.
            CREATE TABLE IF NOT EXISTS tx_test_gates (
                tx_id           INTEGER PRIMARY KEY,
                tested_snapshot TEXT NOT NULL
            );

            -- Active GC pins
            CREATE TABLE IF NOT EXISTS gc_pins (
                pin_id      TEXT NOT NULL,
                snapshot_id TEXT NOT NULL,
                PRIMARY KEY (pin_id, snapshot_id)
            ) WITHOUT ROWID;
            -- Pinned-base read indexes (#284) ask which pins hold one snapshot.
            CREATE INDEX IF NOT EXISTS idx_gc_pins_snap ON gc_pins(snapshot_id);
            ",
        )
        .map_err(|e| StoreError::SnapshotNotFound(format!("sqlite schema init failed: {e}")))?;
        conn.execute_batch(INITIAL_IMPORT_INDEXES)
            .map_err(backend)?;
        // Serialize the additive migration across concurrent openers.
        let migration = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(backend)?;
        let has_scope: bool = migration
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('tx_test_gates') \
                 WHERE name = 'tested_scope')",
                [],
                |row| row.get(0),
            )
            .map_err(backend)?;
        if !has_scope {
            migration
                .execute_batch("ALTER TABLE tx_test_gates ADD COLUMN tested_scope TEXT")
                .map_err(backend)?;
        }
        migration.commit().map_err(backend)?;
        durable_tx::init_schema(&conn)?;
        Self::retire_legacy_git_sync_intents(&mut conn)?;
        if existing_version < SCHEMA_VERSION {
            conn.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION};"))
                .map_err(backend)?;
        }

        Ok(Self {
            conn: Mutex::new(conn),
            cache: Mutex::new(BoundedSnapshotCache::new(cache_cap)),
            readers: ReadPool::disabled(),
        })
    }
}
