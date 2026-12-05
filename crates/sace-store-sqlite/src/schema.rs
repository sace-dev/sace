//! Schema initialization, index rebuilds, delta application, and exact search internals.

use crate::codec::{CTR_TOMBSTONE, EMPTY_MANIFEST, decode_blob, merge_legacy_manifest, sql_limit};
use crate::durable_tx;
use crate::head_index::HeadIdx;
use crate::{
    BoundedSnapshotCache, MASK_SYM, ReadConn, ReadPool, SCHEMA_VERSION, SqliteStore, backend,
    check_schema_version,
};
use rusqlite::{Connection, OptionalExtension, params};
use sace_engine::{SearchFilter, StoreError};
use sace_model::{Container, ContainerId, EdgeKind, SymbolId, SymbolVersion, VersionHash};
use std::collections::{BTreeMap, BTreeSet};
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

            -- Fail-closed `run_tests` gates of open MCP txs (`queue_on_busy`): a row means the
            -- tx may only commit after a passing test of exactly `tested_snapshot` (its base).
            -- Cleared in the same SQLite transaction that closes the tx's `mcp_txs` row.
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

    pub(crate) fn rebuild_head_index_in_tx(
        tx: &rusqlite::Transaction<'_>,
        ref_name: &str,
        snapshot_id: &str,
    ) -> Result<(), StoreError> {
        let already: Option<String> = tx
            .query_row(
                "SELECT snapshot_id FROM head_refs_synced WHERE ref_name = ?1",
                params![ref_name],
                |r| r.get(0),
            )
            .optional()
            .unwrap_or(None);
        if already.as_deref() == Some(snapshot_id) {
            // The structural indexes are current, but a database written by an older build has
            // no (or a stale) body / search index: (re)build them once.
            Self::ensure_body_fts_in_tx(tx, ref_name, snapshot_id)?;
            return Self::ensure_search_fts_in_tx(tx, ref_name, snapshot_id);
        }

        let chain = Self::delta_chain(tx, snapshot_id)?;
        let (base_id, deltas) = chain
            .split_last()
            .ok_or_else(|| StoreError::SnapshotNotFound(snapshot_id.to_string()))?;

        tx.execute(
            "DELETE FROM head_symbols WHERE ref_name = ?1",
            params![ref_name],
        )
        .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
        tx.execute(
            "DELETE FROM head_containers WHERE ref_name = ?1",
            params![ref_name],
        )
        .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
        tx.execute(
            "DELETE FROM head_edges WHERE ref_name = ?1",
            params![ref_name],
        )
        .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
        tx.execute(
            "DELETE FROM head_symbols_fts WHERE ref_name = ?1",
            params![ref_name],
        )
        .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;

        // Fast bulk copy from base snapshot index (SQLite internal C loop — ~80ms for 315k rows!)
        tx.execute(
            "INSERT INTO head_symbols(ref_name, symbol_id, version_hash, display_name, namespace, container_id, alive) \
             SELECT ?1, symbol_id, version_hash, display_name, namespace, container_id, alive \
             FROM snapshot_symbols WHERE snapshot_id = ?2",
            params![ref_name, base_id],
        )
        .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;

        tx.execute(
            "INSERT INTO head_containers(ref_name, container_id, container_hash, path_meta) \
             SELECT ?1, container_id, container_hash, path_meta \
             FROM snapshot_containers WHERE snapshot_id = ?2",
            params![ref_name, base_id],
        )
        .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;

        // Apply deltas oldest -> newest
        for d_sid in deltas.iter().rev() {
            tx.execute(
                "INSERT INTO head_symbols(ref_name, symbol_id, version_hash, display_name, namespace, container_id, alive) \
                 SELECT ?1, symbol_id, version_hash, display_name, namespace, container_id, alive \
                 FROM snapshot_sym_deltas WHERE snapshot_id = ?2 \
                 ON CONFLICT(ref_name, symbol_id) DO UPDATE SET \
                   version_hash = excluded.version_hash, \
                   display_name = excluded.display_name, \
                   namespace = excluded.namespace, \
                   container_id = excluded.container_id, \
                   alive = excluded.alive",
                params![ref_name, d_sid],
            )
            .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;

            tx.execute(
                "INSERT INTO head_containers(ref_name, container_id, container_hash, path_meta) \
                 SELECT ?1, container_id, container_hash, path_meta \
                 FROM snapshot_ctr_deltas WHERE snapshot_id = ?2 \
                 ON CONFLICT(ref_name, container_id) DO UPDATE SET \
                   container_hash = excluded.container_hash, \
                   path_meta = excluded.path_meta",
                params![ref_name, d_sid],
            )
            .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
        }

        // Containers deleted by any delta in the chain are absent at HEAD.
        tx.execute(
            "DELETE FROM head_containers WHERE ref_name = ?1 AND container_hash = ?2",
            params![ref_name, CTR_TOMBSTONE],
        )
        .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;

        // Populate FTS5 trigram index in one SQLite bulk statement!
        tx.execute(
            "INSERT INTO head_symbols_fts(ref_name, symbol_id, display_name) \
             SELECT ref_name, symbol_id, display_name FROM head_symbols \
             WHERE ref_name = ?1 AND alive = 1",
            params![ref_name],
        )
        .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;

        // Populate reverse edges from live symbol blobs (streamed row-by-row -> O(1) RAM!)
        {
            let mut sel = tx
                .prepare(
                    "SELECT s.symbol_id, b.payload FROM head_symbols s \
                     JOIN symbol_blobs b ON b.version_hash = s.version_hash \
                     WHERE s.ref_name = ?1 AND s.alive = 1",
                )
                .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
            let mut ins_edge = tx
                .prepare_cached(
                    "INSERT OR IGNORE INTO head_edges(ref_name, from_id, to_id) VALUES (?1, ?2, ?3)",
                )
                .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
            let mut rows = sel
                .query(params![ref_name])
                .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
            while let Some(row) = rows
                .next()
                .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?
            {
                let from_id: String = row.get(0).unwrap_or_default();
                let bytes: Vec<u8> = row.get(1).unwrap_or_default();
                if let Ok(sv) = decode_blob::<SymbolVersion>(&bytes) {
                    for e in &sv.refs {
                        if e.kind != EdgeKind::Unresolved {
                            let _ = ins_edge.execute(params![ref_name, from_id, e.to]);
                        }
                    }
                    if let Some(pid) = &sv.parent_id {
                        let _ = ins_edge.execute(params![ref_name, from_id, pid]);
                    }
                }
            }
        }

        tx.execute(
            "INSERT INTO head_refs_synced(ref_name, snapshot_id) VALUES (?1, ?2) \
             ON CONFLICT(ref_name) DO UPDATE SET snapshot_id = excluded.snapshot_id",
            params![ref_name, snapshot_id],
        )
        .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;

        Self::rebuild_body_fts_in_tx(tx, ref_name, snapshot_id)?;
        Self::rebuild_search_fts_in_tx(tx, ref_name, snapshot_id)
    }

    /// Rebuild `head_bodies_fts` for `ref_name` unless it is already synced to `snapshot_id`.
    /// Requires the structural `head_symbols` rows of `ref_name` to be at `snapshot_id`.
    pub(crate) fn ensure_body_fts_in_tx(
        tx: &rusqlite::Transaction<'_>,
        ref_name: &str,
        snapshot_id: &str,
    ) -> Result<(), StoreError> {
        if Self::body_fts_synced_snapshot(tx, ref_name)?.as_deref() == Some(snapshot_id) {
            return Ok(());
        }
        Self::rebuild_body_fts_in_tx(tx, ref_name, snapshot_id)
    }

    /// The snapshot `head_bodies_fts` of `ref_name` currently reflects (`None` if never built).
    pub(crate) fn body_fts_synced_snapshot(
        conn: &Connection,
        ref_name: &str,
    ) -> Result<Option<String>, StoreError> {
        conn.query_row(
            "SELECT snapshot_id FROM head_bodies_fts_synced WHERE ref_name = ?1",
            params![ref_name],
            |r| r.get(0),
        )
        .optional()
        .map_err(backend)
    }

    /// Full O(n) rebuild of the body index of `ref_name` from its (already current) `head_symbols`
    /// rows: used by `ensure_root`, full-snapshot `cas_ref` and the one-time legacy-DB backfill.
    pub(crate) fn rebuild_body_fts_in_tx(
        tx: &rusqlite::Transaction<'_>,
        ref_name: &str,
        snapshot_id: &str,
    ) -> Result<(), StoreError> {
        Self::delete_body_fts_rows(tx, ref_name)?;
        {
            let mut sel = tx
                .prepare(
                    "SELECT s.symbol_id, b.payload FROM head_symbols s \
                     JOIN symbol_blobs b ON b.version_hash = s.version_hash \
                     WHERE s.ref_name = ?1 AND s.alive = 1",
                )
                .map_err(backend)?;
            let mut rows = sel.query(params![ref_name]).map_err(backend)?;
            while let Some(row) = rows.next().map_err(backend)? {
                let symbol_id: String = row.get(0).map_err(backend)?;
                let bytes: Vec<u8> = row.get(1).map_err(backend)?;
                let sv = decode_blob::<SymbolVersion>(&bytes)?;
                Self::put_body_row(tx, ref_name, &symbol_id, &sv.body)?;
            }
        }
        Self::mark_body_fts_synced(tx, ref_name, snapshot_id)
    }

    /// Drop every body-index row of `ref_name` and mark its index unsynced.
    pub(crate) fn delete_body_fts_rows(
        tx: &rusqlite::Transaction<'_>,
        ref_name: &str,
    ) -> Result<(), StoreError> {
        tx.execute(
            "DELETE FROM head_bodies_fts WHERE rowid IN \
             (SELECT id FROM head_bodies_fts_ids WHERE ref_name = ?1)",
            params![ref_name],
        )
        .map_err(backend)?;
        for sql in [
            "DELETE FROM head_bodies_fts_ids WHERE ref_name = ?1",
            "DELETE FROM head_bodies_fts_synced WHERE ref_name = ?1",
        ] {
            tx.execute(sql, params![ref_name]).map_err(backend)?;
        }
        Ok(())
    }

    /// Remove `symbol_id`'s body row of `ref_name` (if any), keeping its stable id.
    pub(crate) fn drop_body_row(
        tx: &rusqlite::Transaction<'_>,
        ref_name: &str,
        symbol_id: &str,
    ) -> Result<Option<i64>, StoreError> {
        let id: Option<i64> = tx
            .prepare_cached(
                "SELECT id FROM head_bodies_fts_ids WHERE ref_name = ?1 AND symbol_id = ?2",
            )
            .map_err(backend)?
            .query_row(params![ref_name, symbol_id], |r| r.get(0))
            .optional()
            .map_err(backend)?;
        if let Some(id) = id {
            tx.prepare_cached("DELETE FROM head_bodies_fts WHERE rowid = ?1")
                .map_err(backend)?
                .execute(params![id])
                .map_err(backend)?;
        }
        Ok(id)
    }

    /// (Re)index `body` as `symbol_id`'s live body for `ref_name` (O(log n)).
    pub(crate) fn put_body_row(
        tx: &rusqlite::Transaction<'_>,
        ref_name: &str,
        symbol_id: &str,
        body: &str,
    ) -> Result<(), StoreError> {
        let id = match Self::drop_body_row(tx, ref_name, symbol_id)? {
            Some(id) => id,
            None => tx
                .prepare_cached(
                    "INSERT INTO head_bodies_fts_ids(ref_name, symbol_id) VALUES (?1, ?2) RETURNING id",
                )
                .map_err(backend)?
                .query_row(params![ref_name, symbol_id], |r| r.get(0))
                .map_err(backend)?,
        };
        tx.prepare_cached("INSERT INTO head_bodies_fts(rowid, body) VALUES (?1, ?2)")
            .map_err(backend)?
            .execute(params![id, body])
            .map_err(backend)?;
        Ok(())
    }

    pub(crate) fn mark_body_fts_synced(
        tx: &rusqlite::Transaction<'_>,
        ref_name: &str,
        snapshot_id: &str,
    ) -> Result<(), StoreError> {
        tx.execute(
            "INSERT INTO head_bodies_fts_synced(ref_name, snapshot_id) VALUES (?1, ?2) \
             ON CONFLICT(ref_name) DO UPDATE SET snapshot_id = excluded.snapshot_id",
            params![ref_name, snapshot_id],
        )
        .map_err(backend)?;
        Ok(())
    }

    /// The snapshot `head_search_fts` (and `head_unresolved_edges`) of `ref_name` reflects.
    pub(crate) fn search_fts_synced_snapshot(
        conn: &Connection,
        ref_name: &str,
    ) -> Result<Option<String>, StoreError> {
        conn.query_row(
            "SELECT snapshot_id FROM head_search_fts_synced WHERE ref_name = ?1",
            params![ref_name],
            |r| r.get(0),
        )
        .optional()
        .map_err(backend)
    }

    /// Rebuild `head_search_fts` for `ref_name` unless it is already synced to `snapshot_id`.
    pub(crate) fn ensure_search_fts_in_tx(
        tx: &rusqlite::Transaction<'_>,
        ref_name: &str,
        snapshot_id: &str,
    ) -> Result<(), StoreError> {
        if Self::search_fts_synced_snapshot(tx, ref_name)?.as_deref() == Some(snapshot_id) {
            return Ok(());
        }
        Self::rebuild_search_fts_in_tx(tx, ref_name, snapshot_id)
    }

    /// Full O(n) rebuild of the BM25 search index (and unresolved-edge index) of `ref_name` from
    /// its already-current `head_symbols` / `head_containers` rows.
    pub(crate) fn rebuild_search_fts_in_tx(
        tx: &rusqlite::Transaction<'_>,
        ref_name: &str,
        snapshot_id: &str,
    ) -> Result<(), StoreError> {
        tx.execute(
            "DELETE FROM head_search_fts WHERE rowid IN \
             (SELECT id FROM head_search_fts_ids WHERE ref_name = ?1)",
            params![ref_name],
        )
        .map_err(backend)?;
        for sql in [
            "DELETE FROM head_search_fts_ids WHERE ref_name = ?1",
            "DELETE FROM head_unresolved_edges WHERE ref_name = ?1",
            "DELETE FROM head_search_fts_synced WHERE ref_name = ?1",
        ] {
            tx.execute(sql, params![ref_name]).map_err(backend)?;
        }
        let mut paths: BTreeMap<String, String> = BTreeMap::new();
        {
            let mut stmt = tx
                .prepare("SELECT container_id, path_meta FROM head_containers WHERE ref_name = ?1")
                .map_err(backend)?;
            let rows = stmt
                .query_map(params![ref_name], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(backend)?;
            for row in rows {
                let (cid, path): (String, String) = row.map_err(backend)?;
                paths.insert(cid, path);
            }
        }
        {
            let mut sel = tx
                .prepare(
                    "SELECT b.payload FROM head_symbols s \
                     JOIN symbol_blobs b ON b.version_hash = s.version_hash \
                     WHERE s.ref_name = ?1 AND s.alive = 1",
                )
                .map_err(backend)?;
            let mut rows = sel.query(params![ref_name]).map_err(backend)?;
            while let Some(row) = rows.next().map_err(backend)? {
                let bytes: Vec<u8> = row.get(0).map_err(backend)?;
                let sv = decode_blob::<SymbolVersion>(&bytes)?;
                let path = paths.get(&sv.container_id).map_or("", String::as_str);
                Self::insert_search_row(tx, ref_name, &sv, path)?;
            }
        }
        Self::mark_search_fts_synced(tx, ref_name, snapshot_id)
    }

    pub(crate) fn mark_search_fts_synced(
        tx: &rusqlite::Transaction<'_>,
        ref_name: &str,
        snapshot_id: &str,
    ) -> Result<(), StoreError> {
        tx.execute(
            "INSERT INTO head_search_fts_synced(ref_name, snapshot_id) VALUES (?1, ?2) \
             ON CONFLICT(ref_name) DO UPDATE SET snapshot_id = excluded.snapshot_id",
            params![ref_name, snapshot_id],
        )
        .map_err(backend)?;
        Ok(())
    }

    /// Remove `symbol_id`'s search row + unresolved edges of `ref_name` (if any).
    pub(crate) fn drop_search_row(
        tx: &rusqlite::Transaction<'_>,
        ref_name: &str,
        symbol_id: &str,
    ) -> Result<(), StoreError> {
        let id: Option<i64> = tx
            .prepare_cached(
                "SELECT id FROM head_search_fts_ids WHERE ref_name = ?1 AND symbol_id = ?2",
            )
            .map_err(backend)?
            .query_row(params![ref_name, symbol_id], |r| r.get(0))
            .optional()
            .map_err(backend)?;
        if let Some(id) = id {
            tx.prepare_cached("DELETE FROM head_search_fts WHERE rowid = ?1")
                .map_err(backend)?
                .execute(params![id])
                .map_err(backend)?;
            tx.prepare_cached("DELETE FROM head_search_fts_ids WHERE id = ?1")
                .map_err(backend)?
                .execute(params![id])
                .map_err(backend)?;
        }
        tx.prepare_cached("DELETE FROM head_unresolved_edges WHERE ref_name = ?1 AND from_id = ?2")
            .map_err(backend)?
            .execute(params![ref_name, symbol_id])
            .map_err(backend)?;
        Ok(())
    }

    /// (Re)index live `sv` (in a container at `path`) for `ref_name`: O(log n).
    pub(crate) fn put_search_row(
        tx: &rusqlite::Transaction<'_>,
        ref_name: &str,
        sv: &SymbolVersion,
        path: &str,
    ) -> Result<(), StoreError> {
        Self::drop_search_row(tx, ref_name, &sv.symbol_id)?;
        Self::insert_search_row(tx, ref_name, sv, path)
    }

    /// Index live `sv` for `ref_name`, which must have NO row yet (bulk rebuild path).
    pub(crate) fn insert_search_row(
        tx: &rusqlite::Transaction<'_>,
        ref_name: &str,
        sv: &SymbolVersion,
        path: &str,
    ) -> Result<(), StoreError> {
        let id: i64 = tx
            .prepare_cached(
                "INSERT INTO head_search_fts_ids(ref_name, symbol_id, container_id, kind) \
                 VALUES (?1, ?2, ?3, ?4) RETURNING id",
            )
            .map_err(backend)?
            .query_row(
                params![ref_name, sv.symbol_id, sv.container_id, sv.kind],
                |r| r.get(0),
            )
            .map_err(backend)?;
        let [name, path_toks, contract, doc] = sace_engine::search::symbol_columns(sv, path);
        tx.prepare_cached(
            "INSERT INTO head_search_fts(rowid, name_tokens, path_tokens, contract_tokens, doc_tokens) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )
        .map_err(backend)?
        .execute(params![id, name, path_toks, contract, doc])
        .map_err(backend)?;
        let mut ins = tx
            .prepare_cached(
                "INSERT OR IGNORE INTO head_unresolved_edges(ref_name, from_id, to_name) VALUES (?1, ?2, ?3)",
            )
            .map_err(backend)?;
        for e in sv.refs.iter().filter(|e| e.kind == EdgeKind::Unresolved) {
            ins.execute(params![ref_name, sv.symbol_id, e.to])
                .map_err(backend)?;
        }
        Ok(())
    }

    /// Lease a read connection whose WAL snapshot has `snapshot_id` served by a HEAD index whose
    /// (base) search index is current, and return it with that index. The check and the caller's
    /// `head_*` queries share the lease's read transaction, so a concurrent commit cannot move
    /// HEAD in between. A stale index (database written by an older build) is backfilled on the
    /// writer connection with the lease released, then re-checked. `None`: a historical snapshot
    /// (or HEAD moved on during the backfill), which the caller ranks in memory.
    pub(crate) fn leased_head_idx(
        &self,
        snapshot_id: &str,
    ) -> Result<Option<(ReadConn<'_>, HeadIdx)>, StoreError> {
        for _ in 0..2 {
            let conn = self.read_conn();
            let Some(idx) = Self::head_idx(&conn, snapshot_id)? else {
                return Ok(None);
            };
            // An overlay's own search rows are always current; its base must be too.
            let base_snapshot = match idx.ov {
                None => snapshot_id.to_string(),
                Some(_) => match Self::index_snapshot(&conn, &idx.key)? {
                    Some(sid) => sid,
                    None => return Ok(None),
                },
            };
            if Self::search_fts_synced_snapshot(&conn, &idx.key)?.as_deref()
                == Some(base_snapshot.as_str())
            {
                return Ok(Some((conn, idx)));
            }
            drop(conn);
            self.backfill_search_fts(&base_snapshot)?;
        }
        Ok(None)
    }

    /// [`Self::leased_head_idx`] for callers that scan ONE whole materialized index by key
    /// (`graph_health`): an overlay HEAD (#77) yields `None`, so they take their exact
    /// snapshot fallback instead of reading the base index alone.
    pub(crate) fn leased_search_ref_impl(
        &self,
        snapshot_id: &str,
    ) -> Result<Option<(ReadConn<'_>, String)>, StoreError> {
        Ok(self
            .leased_head_idx(snapshot_id)?
            .and_then(|(conn, idx)| idx.ov.is_none().then_some((conn, idx.key))))
    }

    /// Lazy backfill of the search index of the ref synced to `snapshot_id`. `IMMEDIATE` takes
    /// the write lock up front and the sync state is re-read under it, so concurrent backfills
    /// (threads or processes) neither hit `SQLITE_BUSY` on a read->write upgrade nor rebuild twice.
    pub(crate) fn backfill_search_fts(&self, snapshot_id: &str) -> Result<(), StoreError> {
        let mut conn = self.conn();
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(backend)?;
        if let Some(ref_name) = Self::find_synced_head_ref(&tx, snapshot_id)
            && Self::search_fts_synced_snapshot(&tx, &ref_name)?.as_deref() != Some(snapshot_id)
        {
            Self::rebuild_search_fts_in_tx(&tx, &ref_name, snapshot_id)?;
        }
        tx.commit().map_err(backend)
    }

    /// `(display_name, namespace, container_id, alive)` of ONE symbol at ANY snapshot.
    pub(crate) fn resolve_sym_meta(
        conn: &Connection,
        snapshot_id: &str,
        symbol_id: &str,
    ) -> Result<Option<(String, String, String, bool)>, StoreError> {
        let row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<(String, String, String, bool)> {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get::<_, i64>(3)? != 0))
        };
        if let Some(idx) = Self::head_idx(conn, snapshot_id)? {
            let key = Self::row_key(conn, &idx, MASK_SYM, symbol_id)?;
            return conn
                .query_row(
                    "SELECT display_name, namespace, container_id, alive FROM head_symbols \
                     WHERE ref_name = ?1 AND symbol_id = ?2",
                    params![key, symbol_id],
                    row,
                )
                .optional()
                .map_err(backend);
        }
        let chain = Self::delta_chain(conn, snapshot_id)?;
        let (base_id, deltas) = chain
            .split_last()
            .ok_or_else(|| StoreError::SnapshotNotFound(snapshot_id.to_string()))?;
        let mut d_stmt = conn
            .prepare_cached(
                "SELECT display_name, namespace, container_id, alive FROM snapshot_sym_deltas \
                 WHERE snapshot_id = ?1 AND symbol_id = ?2",
            )
            .map_err(backend)?;
        for d_sid in deltas {
            if let Some(m) = d_stmt
                .query_row(params![d_sid, symbol_id], row)
                .optional()
                .map_err(backend)?
            {
                return Ok(Some(m));
            }
        }
        conn.query_row(
            "SELECT display_name, namespace, container_id, alive FROM snapshot_symbols \
             WHERE snapshot_id = ?1 AND symbol_id = ?2",
            params![base_id, symbol_id],
            row,
        )
        .optional()
        .map_err(backend)
    }

    /// Incrementally update `head_*` tables for ONLY the `k` changed symbols/containers (O(k), < 1 ms!).
    #[expect(
        clippy::too_many_arguments,
        reason = "one argument per delta component, mirroring `DeltaCommit`"
    )]
    pub(crate) fn apply_delta_to_head_in_tx(
        tx: &rusqlite::Transaction<'_>,
        ref_name: &str,
        parent_snapshot_id: &str,
        new_snapshot_id: &str,
        delta_symbols: &BTreeMap<SymbolId, SymbolVersion>,
        delta_containers: &BTreeMap<ContainerId, Container>,
        deleted_containers: &BTreeSet<ContainerId>,
        blob_keys: &BTreeMap<SymbolId, String>,
    ) -> Result<(), StoreError> {
        // The body index moves in O(k) only from the exact parent it reflects; otherwise (legacy
        // DB, or an index left behind by an older build) it is rebuilt once below.
        let body_incremental =
            Self::body_fts_synced_snapshot(tx, ref_name)?.as_deref() == Some(parent_snapshot_id);
        let search_incremental =
            Self::search_fts_synced_snapshot(tx, ref_name)?.as_deref() == Some(parent_snapshot_id);
        // Containers whose path changes in this delta: their untouched members' `path_tokens`
        // must be re-indexed too (captured before `head_containers` moves).
        let mut path_changed: BTreeSet<&ContainerId> = BTreeSet::new();
        if search_incremental {
            let mut old_path = tx
                .prepare_cached(
                    "SELECT path_meta FROM head_containers WHERE ref_name = ?1 AND container_id = ?2",
                )
                .map_err(backend)?;
            for (cid, ctr) in delta_containers {
                let old: Option<String> = old_path
                    .query_row(params![ref_name, cid], |r| r.get(0))
                    .optional()
                    .map_err(backend)?;
                if old.is_some_and(|p| p != ctr.path_meta) {
                    path_changed.insert(cid);
                }
            }
        }
        {
            let mut up_sym = tx
                .prepare_cached(
                    "INSERT INTO head_symbols(ref_name, symbol_id, version_hash, display_name, namespace, container_id, alive) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
                     ON CONFLICT(ref_name, symbol_id) DO UPDATE SET \
                       version_hash = excluded.version_hash, \
                       display_name = excluded.display_name, \
                       namespace = excluded.namespace, \
                       container_id = excluded.container_id, \
                       alive = excluded.alive",
                )
                .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
            let mut del_edge = tx
                .prepare_cached("DELETE FROM head_edges WHERE ref_name = ?1 AND from_id = ?2")
                .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
            let mut ins_edge = tx
                .prepare_cached(
                    "INSERT OR IGNORE INTO head_edges(ref_name, from_id, to_id) VALUES (?1, ?2, ?3)",
                )
                .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
            let mut del_fts = tx
                .prepare_cached(
                    "DELETE FROM head_symbols_fts WHERE ref_name = ?1 AND symbol_id = ?2",
                )
                .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
            let mut ins_fts = tx
                .prepare_cached(
                    "INSERT INTO head_symbols_fts(ref_name, symbol_id, display_name) VALUES (?1, ?2, ?3)",
                )
                .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;

            for (sym_id, sv) in delta_symbols {
                let key = blob_keys.get(sym_id).unwrap_or(&sv.version_hash);
                if body_incremental {
                    if sv.alive {
                        Self::put_body_row(tx, ref_name, sym_id, &sv.body)?;
                    } else if Self::drop_body_row(tx, ref_name, sym_id)?.is_some() {
                        tx.prepare_cached(
                            "DELETE FROM head_bodies_fts_ids WHERE ref_name = ?1 AND symbol_id = ?2",
                        )
                        .map_err(backend)?
                        .execute(params![ref_name, sym_id])
                        .map_err(backend)?;
                    }
                }
                up_sym
                    .execute(params![
                        ref_name,
                        sym_id,
                        key,
                        sv.display_name,
                        sv.namespace,
                        sv.container_id,
                        i64::from(sv.alive)
                    ])
                    .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;

                del_edge
                    .execute(params![ref_name, sym_id])
                    .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
                del_fts
                    .execute(params![ref_name, sym_id])
                    .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;

                if sv.alive {
                    ins_fts
                        .execute(params![ref_name, sym_id, sv.display_name])
                        .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
                    for e in &sv.refs {
                        if e.kind != EdgeKind::Unresolved {
                            let _ = ins_edge.execute(params![ref_name, sym_id, e.to]);
                        }
                    }
                    if let Some(pid) = &sv.parent_id {
                        let _ = ins_edge.execute(params![ref_name, sym_id, pid]);
                    }
                }
            }

            let mut up_ctr = tx
                .prepare_cached(
                    "INSERT INTO head_containers(ref_name, container_id, container_hash, path_meta) \
                     VALUES (?1, ?2, ?3, ?4) \
                     ON CONFLICT(ref_name, container_id) DO UPDATE SET \
                       container_hash = excluded.container_hash, \
                       path_meta = excluded.path_meta",
                )
                .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
            for (ctr_id, ctr) in delta_containers {
                up_ctr
                    .execute(params![ref_name, ctr_id, ctr.container_hash, ctr.path_meta])
                    .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
            }
            let mut del_ctr = tx
                .prepare_cached(
                    "DELETE FROM head_containers WHERE ref_name = ?1 AND container_id = ?2",
                )
                .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
            for ctr_id in deleted_containers {
                del_ctr
                    .execute(params![ref_name, ctr_id])
                    .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
            }
        }

        tx.execute(
            "INSERT INTO head_refs_synced(ref_name, snapshot_id) VALUES (?1, ?2) \
             ON CONFLICT(ref_name) DO UPDATE SET snapshot_id = excluded.snapshot_id",
            params![ref_name, new_snapshot_id],
        )
        .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
        if body_incremental {
            Self::mark_body_fts_synced(tx, ref_name, new_snapshot_id)?;
        } else {
            Self::rebuild_body_fts_in_tx(tx, ref_name, new_snapshot_id)?;
        }
        if search_incremental {
            Self::apply_delta_to_search_in_tx(tx, ref_name, delta_symbols, &path_changed)?;
            Self::mark_search_fts_synced(tx, ref_name, new_snapshot_id)
        } else {
            Self::rebuild_search_fts_in_tx(tx, ref_name, new_snapshot_id)
        }
    }

    /// O(k) maintenance of `head_search_fts` after `head_symbols` / `head_containers` moved to
    /// the new snapshot: re-index every delta symbol, plus the untouched members of containers
    /// whose path changed.
    pub(crate) fn apply_delta_to_search_in_tx(
        tx: &rusqlite::Transaction<'_>,
        ref_name: &str,
        delta_symbols: &BTreeMap<SymbolId, SymbolVersion>,
        path_changed: &BTreeSet<&ContainerId>,
    ) -> Result<(), StoreError> {
        let mut paths: BTreeMap<String, String> = BTreeMap::new();
        let mut path_of = |cid: &str| -> Result<String, StoreError> {
            if let Some(p) = paths.get(cid) {
                return Ok(p.clone());
            }
            let p: String = tx
                .prepare_cached(
                    "SELECT path_meta FROM head_containers WHERE ref_name = ?1 AND container_id = ?2",
                )
                .map_err(backend)?
                .query_row(params![ref_name, cid], |r| r.get(0))
                .optional()
                .map_err(backend)?
                .unwrap_or_default();
            paths.insert(cid.to_string(), p.clone());
            Ok(p)
        };
        for (sym_id, sv) in delta_symbols {
            if sv.alive {
                let path = path_of(&sv.container_id)?;
                Self::put_search_row(tx, ref_name, sv, &path)?;
            } else {
                Self::drop_search_row(tx, ref_name, sym_id)?;
            }
        }
        for cid in path_changed {
            let members: Vec<String> = {
                let mut stmt = tx
                    .prepare_cached(
                        "SELECT symbol_id FROM head_search_fts_ids WHERE ref_name = ?1 AND container_id = ?2",
                    )
                    .map_err(backend)?;
                stmt.query_map(params![ref_name, cid], |r| r.get(0))
                    .map_err(backend)?
                    .collect::<Result<_, _>>()
                    .map_err(backend)?
            };
            let path = path_of(cid)?;
            for sid in members {
                if delta_symbols.contains_key(&sid) {
                    continue;
                }
                let vh: Option<String> = tx
                    .prepare_cached(
                        "SELECT version_hash FROM head_symbols WHERE ref_name = ?1 AND symbol_id = ?2 AND alive = 1",
                    )
                    .map_err(backend)?
                    .query_row(params![ref_name, sid], |r| r.get(0))
                    .optional()
                    .map_err(backend)?;
                if let Some(vh) = vh {
                    let sv = Self::load_sym_blob(tx, &vh)?;
                    Self::put_search_row(tx, ref_name, &sv, &path)?;
                }
            }
        }
        Ok(())
    }

    /// Rebuild the `symbol_id -> version_hash` / `container_id -> container_hash` manifest of a
    /// snapshot from its delta chain `order` (base first, then deltas oldest -> newest), reading the
    /// indexed `snapshot_symbols` / `snapshot_containers` (base) and `snapshot_sym_deltas` /
    /// `snapshot_ctr_deltas` (delta) rows. Legacy JSON manifests (older builds) are merged first.
    pub(crate) fn manifest_from_index(
        conn: &Connection,
        order: &[&str],
    ) -> Result<SnapshotManifest, StoreError> {
        let sql_err = |e: rusqlite::Error| StoreError::SnapshotNotFound(e.to_string());
        let mut sym_hashes: BTreeMap<SymbolId, VersionHash> = BTreeMap::new();
        let mut ctr_hashes: BTreeMap<ContainerId, String> = BTreeMap::new();
        let mut legacy = conn
            .prepare_cached("SELECT sym_hashes, ctr_hashes FROM snapshots WHERE snapshot_id = ?1")
            .map_err(sql_err)?;
        for (pos, sid) in order.iter().enumerate() {
            let (sj, cj): (String, String) = legacy
                .query_row(params![sid], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(|_| StoreError::SnapshotNotFound(sid.to_string()))?;
            merge_legacy_manifest(&sj, &mut sym_hashes)?;
            merge_legacy_manifest(&cj, &mut ctr_hashes)?;

            let (sym_sql, ctr_sql) = if pos == 0 {
                (
                    "SELECT symbol_id, version_hash FROM snapshot_symbols WHERE snapshot_id = ?1",
                    "SELECT container_id, container_hash FROM snapshot_containers WHERE snapshot_id = ?1",
                )
            } else {
                (
                    "SELECT symbol_id, version_hash FROM snapshot_sym_deltas WHERE snapshot_id = ?1",
                    "SELECT container_id, container_hash FROM snapshot_ctr_deltas WHERE snapshot_id = ?1",
                )
            };
            let mut stmt = conn.prepare_cached(sym_sql).map_err(sql_err)?;
            let rows = stmt
                .query_map(params![sid], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
                .map_err(sql_err)?;
            for row in rows {
                let (k, v) = row.map_err(sql_err)?;
                sym_hashes.insert(k, v);
            }
            let mut stmt = conn.prepare_cached(ctr_sql).map_err(sql_err)?;
            let rows = stmt
                .query_map(params![sid], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
                .map_err(sql_err)?;
            for row in rows {
                let (k, v) = row.map_err(sql_err)?;
                if v == CTR_TOMBSTONE {
                    ctr_hashes.remove(&k);
                } else {
                    ctr_hashes.insert(k, v);
                }
            }
        }
        Ok((sym_hashes, ctr_hashes))
    }

    /// Every blob hash referenced by a surviving snapshot (base rows, delta rows, legacy manifests).
    pub(crate) fn live_blob_hashes(conn: &Connection) -> (BTreeSet<String>, BTreeSet<String>) {
        let collect = |sql: &str, out: &mut BTreeSet<String>| {
            if let Ok(mut stmt) = conn.prepare(sql)
                && let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0))
            {
                out.extend(rows.flatten());
            }
        };
        let mut live_sym = BTreeSet::new();
        let mut live_ctr = BTreeSet::new();
        collect(
            "SELECT version_hash FROM snapshot_symbols WHERE snapshot_id IN (SELECT snapshot_id FROM snapshots) \
             UNION SELECT version_hash FROM snapshot_sym_deltas WHERE snapshot_id IN (SELECT snapshot_id FROM snapshots)",
            &mut live_sym,
        );
        collect(
            "SELECT container_hash FROM snapshot_containers WHERE snapshot_id IN (SELECT snapshot_id FROM snapshots) \
             UNION SELECT container_hash FROM snapshot_ctr_deltas WHERE snapshot_id IN (SELECT snapshot_id FROM snapshots)",
            &mut live_ctr,
        );
        if let Ok(mut stmt) = conn.prepare(
            "SELECT sym_hashes, ctr_hashes FROM snapshots WHERE sym_hashes != ?1 OR ctr_hashes != ?1",
        ) && let Ok(rows) = stmt.query_map(params![EMPTY_MANIFEST], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        }) {
            for (sj, cj) in rows.flatten() {
                let mut m = BTreeMap::new();
                if merge_legacy_manifest(&sj, &mut m).is_ok() {
                    live_sym.extend(m.into_values());
                }
                let mut m = BTreeMap::new();
                if merge_legacy_manifest(&cj, &mut m).is_ok() {
                    live_ctr.extend(m.into_values());
                }
            }
        }
        (live_sym, live_ctr)
    }

    /// Case-insensitive display-name substring search at ANY snapshot, with `filter.kind` /
    /// `filter.path_prefix` applied BEFORE `filter.limit` (results in `symbol_id` order).
    pub(crate) fn search_exact(
        &self,
        snapshot_id: &str,
        query: &str,
        filter: &SearchFilter,
    ) -> Result<Vec<SymbolVersion>, StoreError> {
        let limit = filter.limit;
        if limit == 0 {
            return Ok(Vec::new());
        }
        let filtered = filter.kind.is_some() || filter.path_prefix.is_some();
        // Rows are decoded lazily; with filters the SQL LIMIT is lifted and applied in Rust.
        let sql_lim = if filtered { i64::MAX } else { sql_limit(limit) };
        let conn = self.read_conn();
        let mut paths: BTreeMap<String, String> = BTreeMap::new();
        let mut path_ok = |conn: &Connection, sv: &SymbolVersion| -> Result<bool, StoreError> {
            if !filtered {
                return Ok(true);
            }
            if !paths.contains_key(&sv.container_id) {
                let p = Self::resolve_ctr_hash(conn, snapshot_id, &sv.container_id)?
                    .map(|ch| Self::load_ctr_blob(conn, &ch).map(|c| c.path_meta))
                    .transpose()?
                    .unwrap_or_default();
                paths.insert(sv.container_id.clone(), p);
            }
            Ok(filter.accepts(sv, paths.get(&sv.container_id).map_or("", String::as_str)))
        };
        let like = format!(
            "%{}%",
            query
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_")
        );
        let trigram =
            (query.chars().count() >= 3).then(|| format!("\"{}\"", query.replace('"', "\"\"")));
        if let Some(idx) = Self::head_idx(&conn, snapshot_id)? {
            // Sub-millisecond SQLite FTS5 trigram index for queries >= 3 chars, else LIKE.
            let (sql, pattern) = if let Some(pattern) = &trigram {
                (
                    "SELECT b.payload FROM head_symbols_fts f \
                     CROSS JOIN head_symbols s ON s.ref_name = f.ref_name AND s.symbol_id = f.symbol_id \
                     CROSS JOIN symbol_blobs b ON b.version_hash = s.version_hash \
                     WHERE f.ref_name = ?1 AND f.display_name MATCH ?2 AND s.alive = 1 \
                     ORDER BY s.symbol_id ASC LIMIT ?3",
                    pattern,
                )
            } else {
                (
                    "SELECT b.payload FROM head_symbols s \
                     JOIN symbol_blobs b ON b.version_hash = s.version_hash \
                     WHERE s.ref_name = ?1 AND s.alive = 1 AND s.display_name LIKE ?2 ESCAPE '\\' \
                     ORDER BY s.symbol_id ASC LIMIT ?3",
                    &like,
                )
            };
            let masked = Self::masked_ids(&conn, &idx, MASK_SYM)?;
            let mut stmt = conn.prepare_cached(sql).map_err(backend)?;
            let ov_rows: Vec<SymbolVersion> = match idx.ov.as_deref() {
                Some(ov) => Self::decoded_rows(&mut stmt, params![ov, pattern, sql_lim])?,
                None => Vec::new(),
            };
            // The base LIMIT may count rows the overlay masks: over-fetch by that many.
            let base_lim = if filtered {
                sql_lim
            } else {
                sql_limit(limit.saturating_add(masked.len()))
            };
            let mut rows = stmt
                .query(params![idx.key, pattern, base_lim])
                .map_err(backend)?;
            let mut out = Vec::new();
            Self::merge_layers(
                || Self::next_decoded(&mut rows),
                ov_rows,
                Self::sym_id_of,
                &masked,
                |sv| {
                    if path_ok(&conn, &sv)? {
                        out.push(sv);
                    }
                    Ok(out.len() < limit)
                },
            )?;
            return Ok(out);
        }

        let q = query.to_lowercase();
        if let Some(pattern) = &trigram
            && let Some((key, chain, depth)) = Self::indexed_descendant(&conn, snapshot_id, false)?
        {
            let ids = Self::historical_symbol_candidates(
                &conn,
                "SELECT symbol_id FROM head_symbols_fts WHERE display_name MATCH ?1 AND ref_name = ?2",
                &key,
                pattern,
                &chain[..depth],
            )?;
            let mut out = Vec::new();
            for sid in ids {
                if let Some(vh) = Self::resolve_sym_hash_on_chain(&conn, &chain[depth..], &sid)?
                    && let Ok(sv) = Self::load_sym_blob(&conn, &vh)
                    && sv.alive
                    && sv.display_name.to_lowercase().contains(&q)
                    && path_ok(&conn, &sv)?
                {
                    out.push(sv);
                    if out.len() == limit {
                        break;
                    }
                }
            }
            return Ok(out);
        }

        // No indexed descendant: gather candidate IDs from structural metadata in each layer.
        let chain = Self::delta_chain(&conn, snapshot_id)?;
        let (base_id, deltas) = chain
            .split_last()
            .ok_or_else(|| StoreError::SnapshotNotFound(snapshot_id.to_string()))?;
        let mut ids: BTreeSet<String> = BTreeSet::new();
        {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT symbol_id FROM snapshot_symbols \
                     WHERE snapshot_id = ?1 AND alive = 1 AND display_name LIKE ?2 ESCAPE '\\'",
                )
                .map_err(backend)?;
            ids.extend(
                stmt.query_map(params![base_id, like], |r| r.get::<_, String>(0))
                    .map_err(backend)?
                    .flatten(),
            );
            let mut d_stmt = conn
                .prepare_cached(
                    "SELECT symbol_id FROM snapshot_sym_deltas \
                     WHERE snapshot_id = ?1 AND display_name LIKE ?2 ESCAPE '\\'",
                )
                .map_err(backend)?;
            for d in deltas {
                ids.extend(
                    d_stmt
                        .query_map(params![d, like], |r| r.get::<_, String>(0))
                        .map_err(backend)?
                        .flatten(),
                );
            }
        }
        let mut out = Vec::new();
        for sid in ids {
            if out.len() >= limit {
                break;
            }
            if let Some(vh) = Self::resolve_sym_hash_on_chain(&conn, &chain, &sid)?
                && let Ok(sv) = Self::load_sym_blob(&conn, &vh)
                && sv.alive
                && sv.display_name.to_lowercase().contains(&q)
                && path_ok(&conn, &sv)?
            {
                out.push(sv);
            }
        }
        Ok(out)
    }

    pub(crate) fn prefix_upper_bound(prefix: &str) -> Option<String> {
        for (index, ch) in prefix.char_indices().rev() {
            let next = u32::from(ch) + 1;
            if let Some(next) = char::from_u32(if next == 0xD800 { 0xE000 } else { next }) {
                let mut upper = prefix[..index].to_string();
                upper.push(next);
                return Some(upper);
            }
        }
        None
    }
}
