//! Persistent `SQLite` WAL `ObjectStore` with O(k) delta snapshots, materialized HEAD & reverse-edge
//! indexes, `SQLite` FTS5 trigram symbol search, bounded RAM cache, and delta-chain-safe exact GC.
//!
//! Directly implements the architectures formally verified in:
//!   - `models/memory.qnt` + `proofs/SACE/Memory.lean` (bounded RAM, O(k) storage, exact GC)
//!   - `models/delta.qnt`  + `proofs/SACE/Delta.lean`  (delta equivalence, HEAD/edge coherence, delta-GC closure)

use rusqlite::{Connection, OptionalExtension, params};
use sace_engine::{
    DeltaCommit, ExportProvenance, GitSyncLanding, ObjectStore, ScoredSymbol, SearchFilter,
    StoreError,
};
use sace_model::{
    Commit, CommitId, Container, ContainerId, RefName, ScopeKey, Snapshot, SnapshotId, SymbolId,
    SymbolVersion, VersionHash,
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

mod bulk_import;
mod codec;
pub mod dep_index;
pub mod durable_tx;
mod graph_health;
mod head_index;
mod object_store;
mod read_pool;
mod schema;
mod snapshot_cache;
mod status;
mod test_gate;

#[cfg(test)]
mod tests;

mod tx_ops;

pub(crate) use codec::{
    CTR_TOMBSTONE, EMPTY_MANIFEST, MASK_CTR, codec_err, decode_blob, trigram_and_query,
};
pub(crate) use head_index::HeadIdx;
pub(crate) use read_pool::ReadConn;
pub use test_gate::TestGateCheck;

/// Default RAM byte budget for [`BoundedSnapshotCache`] (32 MiB, issue #301).
pub const DEFAULT_SNAPSHOT_CACHE_MAX_BYTES: usize = 32 * 1024 * 1024;

/// Current `SQLite` `PRAGMA user_version` for the main SACE repository store ([`SqliteStore`]).
///
/// Governs the repository store only; the separate external dependency cache ([`dep_index`])
/// versions its own cache files via [`dep_index::DEP_INDEX_FORMAT`].
///
/// - `0`: legacy pre-versioning databases.
/// - `1`: baseline schema, which may still contain legacy member markers.
/// - `2`: symbol bodies checked for compatibility with structural member slots.
/// - `> SCHEMA_VERSION`: created by a newer version of SACE; refused fail-closed without
///   mutating the database.
pub const SCHEMA_VERSION: u32 = 2;

/// Validate `PRAGMA user_version` and scan older schemas for incompatible member markers.
/// Returns the validated version (`0..=SCHEMA_VERSION`) without mutating the database.
pub(crate) fn check_schema_version(conn: &Connection) -> Result<u32, StoreError> {
    let raw: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(backend)?;
    if raw < 0 {
        return Err(StoreError::Backend(format!(
            "invalid SACE database schema version {raw} (this binary supports up to v{SCHEMA_VERSION}); database header may be corrupted"
        )));
    }
    if raw > i64::from(SCHEMA_VERSION) {
        return Err(StoreError::Backend(format!(
            "database was created by a newer version of SACE (schema v{raw}, this binary supports up to v{SCHEMA_VERSION}); upgrade SACE to open this database"
        )));
    }
    let version = u32::try_from(raw).map_err(backend)?;
    if version < 2 {
        check_legacy_projection(conn)?;
    }
    Ok(version)
}

fn check_legacy_projection(conn: &Connection) -> Result<(), StoreError> {
    let has_blobs: bool = conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'symbol_blobs')",
            [],
            |row| row.get(0),
        )
        .map_err(backend)?;
    if !has_blobs {
        return Ok(());
    }

    let mut stmt = conn
        .prepare("SELECT payload FROM symbol_blobs")
        .map_err(backend)?;
    let mut rows = stmt.query([]).map_err(backend)?;
    while let Some(row) = rows.next().map_err(backend)? {
        let payload = row
            .get_ref(0)
            .map_err(backend)?
            .as_blob()
            .map_err(backend)?;
        let symbol: SymbolVersion = decode_blob(payload)?;
        let legacy_marker = match symbol.kind.as_str() {
            "class" => {
                symbol.body.contains("/*__sace_ts_method:")
                    || symbol.body.contains("# sace:python-method=")
            }
            "impl" => symbol.body.contains("/*__sace_impl_member:"),
            _ => false,
        };
        if legacy_marker {
            return Err(StoreError::Backend(
                "database was indexed with the pre-member_slots projection format; re-import the repository into a fresh SACE database"
                    .into(),
            ));
        }
    }
    Ok(())
}

// ── Blob codec ──────────────────────────────────────────────────────────────
//
// `symbol_blobs.payload` / `container_blobs.payload` are stored as `b"ZSTD"` + a zstd frame of the
// `serde_json` encoding. Rows written by older builds are raw JSON (they start with `b"{"`) and
// are decoded as-is, so old and new rows can live side by side in one database.

/// `head_overlay_masks.kind` of a symbol id an overlay hides from its base index (#77).
pub(crate) const MASK_SYM: i64 = 0;

pub(crate) fn backend(e: impl std::fmt::Display) -> StoreError {
    StoreError::Backend(e.to_string())
}

/// Lock `m`, recovering the guard if a previous holder panicked. Production code in this
/// workspace cannot panic (`clippy::{unwrap,expect,panic}_used` are denied), and an unwinding
/// `rusqlite::Transaction` rolls itself back on drop, so a poisoned guard is still consistent.
pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Kind of symbol change between two snapshots returned by [`SqliteStore::diff_symbol_changes`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SymbolDiffKind {
    Added,
    Modified,
    Removed,
}

#[derive(Debug)]
pub(crate) struct BoundedSnapshotCache {
    pub(crate) capacity: usize,
    pub(crate) max_bytes: usize,
    pub(crate) used_bytes: usize,
    pub(crate) order: VecDeque<SnapshotId>,
    entries: BTreeMap<SnapshotId, (usize, Arc<Snapshot>)>,
    large: VecDeque<(SnapshotId, usize, Arc<Snapshot>)>,
}

impl BoundedSnapshotCache {
    pub(crate) fn new(capacity: usize) -> Self {
        Self::with_max_bytes(capacity, DEFAULT_SNAPSHOT_CACHE_MAX_BYTES)
    }
}

/// Live memory & disk accounting stats for observability and tests.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StoreStats {
    pub ram_cache_entries: usize,
    pub ram_cache_capacity: usize,
    pub disk_snapshots: usize,
    pub disk_symbol_blobs: usize,
    pub disk_container_blobs: usize,
    pub disk_commits: usize,
    pub active_pins: usize,
    /// Materialized HEAD indexes (`head_refs_synced`).
    #[serde(default)]
    pub head_indexes: usize,
    /// Overlay HEAD indexes (`head_overlays`), including pinned-base overlays (#284).
    #[serde(default)]
    pub head_overlays: usize,
}

/// Persistent `SQLite` WAL MVCC store with O(k) delta commits, FTS5 trigram search, reverse-edge
/// indexes, bounded RAM cache, and delta-parent-closure exact GC.
pub struct SqliteStore {
    pub(crate) conn: Mutex<Connection>,
    pub(crate) cache: Mutex<BoundedSnapshotCache>,
    /// Pooled read-only WAL connections for concurrent reads (empty: reads use `conn`).
    pub(crate) readers: ReadPool,
}

impl std::fmt::Debug for SqliteStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // `try_lock`: formatting must never block (or deadlock while the caller holds a guard).
        let mut d = f.debug_struct("SqliteStore");
        match self.cache.try_lock() {
            Ok(cache) => d.field("cached_snapshots", &cache.len()),
            Err(_) => d.field("cached_snapshots", &"<locked>"),
        };
        d.finish_non_exhaustive()
    }
}

impl SqliteStore {
    pub(crate) fn conn(&self) -> MutexGuard<'_, Connection> {
        lock(&self.conn)
    }

    pub(crate) fn cache(&self) -> MutexGuard<'_, BoundedSnapshotCache> {
        lock(&self.cache)
    }

    /// Lease a connection for one read-only call: a pooled read-only WAL connection inside a
    /// fresh read transaction, else (empty pool on `:memory:`, or `BEGIN` failed) the writer
    /// connection. Never call while holding another lease or the writer guard: neither the
    /// slots nor the writer mutex are re-entrant.
    pub(crate) fn read_conn(&self) -> ReadConn<'_> {
        if let Some(guard) = self.readers.lease() {
            if !guard.is_autocommit() {
                let _ = guard.execute_batch("ROLLBACK");
            }
            if guard.execute_batch("BEGIN DEFERRED").is_ok() {
                return ReadConn {
                    guard,
                    in_read_tx: true,
                };
            }
        }
        ReadConn {
            guard: self.conn(),
            in_read_tx: false,
        }
    }

    /// Number of pooled read-only connections (`0`: every read uses the writer connection).
    pub fn read_pool_size(&self) -> usize {
        self.readers.len()
    }

    /// Open (or create) a file-backed store with [`DEFAULT_READ_POOL_SIZE`] pooled read-only
    /// WAL connections.
    pub fn open(path: impl AsRef<Path>, cache_cap: usize) -> Result<Self, StoreError> {
        Self::open_with_pool(path, cache_cap, DEFAULT_READ_POOL_SIZE)
    }

    /// Open (or create) a store whose read-only `ObjectStore` calls run concurrently on
    /// `read_pool_size` read-only WAL connections. `0`, or a `:memory:` / empty path (a private
    /// database a second connection cannot share), routes every read through the writer.
    pub fn open_with_pool(
        path: impl AsRef<Path>,
        cache_cap: usize,
        read_pool_size: usize,
    ) -> Result<Self, StoreError> {
        let path = path.as_ref();
        let conn =
            Connection::open(path).map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
        let mut store = Self::init_conn(conn, cache_cap)?;
        let private_db = path.as_os_str().is_empty() || path == Path::new(":memory:");
        if read_pool_size > 0 && !private_db {
            store.readers = ReadPool::open(path, read_pool_size)?;
        }
        Ok(store)
    }

    pub fn open_in_memory(cache_cap: usize) -> Result<Self, StoreError> {
        let conn = Connection::open_in_memory()
            .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
        Self::init_conn(conn, cache_cap)
    }

    fn init_conn(conn: Connection, cache_cap: usize) -> Result<Self, StoreError> {
        Self::init_conn_impl(conn, cache_cap)
    }

    pub(crate) fn leased_search_ref(
        &self,
        snapshot_id: &str,
    ) -> Result<Option<(ReadConn<'_>, String)>, StoreError> {
        self.leased_search_ref_impl(snapshot_id)
    }

    pub fn ensure_root(
        &mut self,
        root_snapshot: Snapshot,
        ref_name: &str,
    ) -> Result<CommitId, StoreError> {
        if let Ok(existing) = self.get_ref(ref_name) {
            return Ok(existing);
        }
        let snap_id = self.put_snapshot(root_snapshot)?;
        let root_commit = Commit::new(vec![], snap_id, "system", 0, BTreeSet::new());
        let cid = self.put_commit(root_commit)?;
        self.cas_ref(ref_name, None, cid.clone())?;
        Ok(cid)
    }

    pub fn head_snapshot(&self, ref_name: &str) -> Result<(Commit, Snapshot), StoreError> {
        let cid = self.get_ref(ref_name)?;
        let commit = self.get_commit(&cid)?;
        let snap = self.get_snapshot(&commit.snapshot_id)?;
        Ok((commit, snap))
    }

    pub fn stats(&self) -> StoreStats {
        let conn = self.conn();
        let cache = self.cache();
        let count = |table: &str| -> usize {
            conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| {
                r.get::<_, i64>(0)
            })
            .ok()
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(0)
        };
        StoreStats {
            ram_cache_entries: cache.len(),
            ram_cache_capacity: cache.total_capacity(),
            disk_snapshots: count("snapshots"),
            disk_symbol_blobs: count("symbol_blobs"),
            disk_container_blobs: count("container_blobs"),
            disk_commits: count("commits"),
            active_pins: count("gc_pins"),
            head_indexes: count("head_refs_synced"),
            head_overlays: count("head_overlays"),
        }
    }

    /// Whether reads of `snapshot_id` are answered by a HEAD index (materialized, or an overlay
    /// over one: a ref HEAD, or a GC-pinned base kept indexed, #284) rather than by the
    /// delta-chain fallback. Answers are identical either way; only their cost differs.
    pub fn has_head_index(&self, snapshot_id: &str) -> Result<bool, StoreError> {
        Ok(Self::head_idx(&self.read_conn(), snapshot_id)?.is_some())
    }

    /// Check if `snapshot_id` currently matches a materialized `head_*` index for some ref.
    pub(crate) fn find_synced_head_ref(conn: &Connection, snapshot_id: &str) -> Option<String> {
        conn.query_row(
            "SELECT ref_name FROM head_refs_synced WHERE snapshot_id = ?1 LIMIT 1",
            params![snapshot_id],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .unwrap_or(None)
    }

    /// Keys (`head_refs_synced.ref_name`) of every materialized HEAD index synced to
    /// `snapshot_id`, in key order. A key is opaque: it names the ref that first built the index,
    /// and the index serves EVERY ref whose HEAD is at `snapshot_id` (zero-copy branches, #74).
    /// Databases written before #74 may hold one identical copy per ref.
    pub(crate) fn index_keys_at(
        conn: &Connection,
        snapshot_id: &str,
    ) -> Result<Vec<String>, StoreError> {
        let mut stmt = conn
            .prepare_cached(
                "SELECT ref_name FROM head_refs_synced WHERE snapshot_id = ?1 ORDER BY ref_name",
            )
            .map_err(backend)?;
        let rows = stmt
            .query_map(params![snapshot_id], |r| r.get(0))
            .map_err(backend)?;
        rows.collect::<Result<_, _>>().map_err(backend)
    }

    /// The snapshot of commit `commit_id` (`None` if the commit is unknown).
    pub(crate) fn commit_snapshot(
        conn: &Connection,
        commit_id: &str,
    ) -> Result<Option<SnapshotId>, StoreError> {
        let json: Option<String> = conn
            .prepare_cached("SELECT payload FROM commits WHERE commit_id = ?1")
            .map_err(backend)?
            .query_row(params![commit_id], |r| r.get(0))
            .optional()
            .map_err(backend)?;
        json.map(|j| Self::payload_snapshot(&j)).transpose()
    }

    /// `snapshot_id` of a serialized `Commit`, skipping (not building) its other fields.
    pub(crate) fn payload_snapshot(json: &str) -> Result<SnapshotId, StoreError> {
        #[derive(serde::Deserialize)]
        struct SnapshotOnly {
            snapshot_id: SnapshotId,
        }
        serde_json::from_str::<SnapshotOnly>(json)
            .map(|c| c.snapshot_id)
            .map_err(codec_err)
    }

    /// Every ref whose HEAD commit is at `snapshot_id`, read inside `conn`'s transaction.
    pub(crate) fn refs_at_snapshot(
        conn: &Connection,
        snapshot_id: &str,
    ) -> Result<BTreeSet<RefName>, StoreError> {
        let mut stmt = conn
            .prepare_cached(
                "SELECT r.name FROM refs r JOIN commits c ON c.commit_id = r.commit_id \
                 WHERE json_extract(c.payload, '$.snapshot_id') = ?1",
            )
            .map_err(backend)?;
        let rows = stmt
            .query_map(params![snapshot_id], |r| r.get::<_, String>(0))
            .map_err(backend)?;
        let mut out = BTreeSet::new();
        for row in rows {
            out.insert(row.map_err(backend)?);
        }
        Ok(out)
    }

    /// Key for a NEW index built on behalf of ref `name`: `name` itself unless an index (still
    /// serving other refs) already uses it, then `name#1`, `name#2`, ... Materialized and overlay
    /// keys share the `head_*` tables (#77), so both registries are checked: building under a
    /// live key would destroy another ref's index.
    pub(crate) fn fresh_index_key(conn: &Connection, name: &str) -> Result<String, StoreError> {
        let mut taken = conn
            .prepare_cached(
                "SELECT 1 FROM head_refs_synced WHERE ref_name = ?1 \
                 UNION ALL SELECT 1 FROM head_overlays WHERE ov_key = ?1",
            )
            .map_err(backend)?;
        let mut key = name.to_string();
        let mut n = 0u64;
        while taken.exists(params![key]).map_err(backend)? {
            n += 1;
            key = format!("{name}#{n}");
        }
        Ok(key)
    }

    /// Purge every row (structural, FTS5, sync markers, overlay masks and registration) of HEAD
    /// index `key`, materialized or overlay.
    pub(crate) fn drop_head_index_in_tx(
        tx: &rusqlite::Transaction<'_>,
        key: &str,
    ) -> Result<(), StoreError> {
        Self::delete_body_fts_rows(tx, key)?;
        tx.execute(
            "DELETE FROM head_search_fts WHERE rowid IN \
             (SELECT id FROM head_search_fts_ids WHERE ref_name = ?1)",
            params![key],
        )
        .map_err(backend)?;
        for sql in [
            "DELETE FROM head_search_fts_ids WHERE ref_name = ?1",
            "DELETE FROM head_unresolved_edges WHERE ref_name = ?1",
            "DELETE FROM head_search_fts_synced WHERE ref_name = ?1",
            "DELETE FROM head_symbols WHERE ref_name = ?1",
            "DELETE FROM head_containers WHERE ref_name = ?1",
            "DELETE FROM head_edges WHERE ref_name = ?1",
            "DELETE FROM head_symbols_fts WHERE ref_name = ?1",
            "DELETE FROM head_refs_synced WHERE ref_name = ?1",
            "DELETE FROM head_overlay_masks WHERE ov_key = ?1",
            "DELETE FROM head_overlays WHERE ov_key = ?1",
        ] {
            tx.execute(sql, params![key]).map_err(backend)?;
        }
        Ok(())
    }

    /// Keep the HEAD indexes coherent after ref `name` moved from `old` to `new` by a
    /// full-snapshot `cas_ref` (`ensure_root`, `create_branch`, merge, `sync_from_git`) inside
    /// `tx`. A `new` snapshot that is already indexed (materialized or overlay, e.g. a branch
    /// forked from another ref) is shared in O(1): no `head_*` row is copied. Otherwise a fresh
    /// index is materialized (reusing the key `name` when the index it left is now an orphan).
    pub(crate) fn repoint_head_index_in_tx(
        tx: &rusqlite::Transaction<'_>,
        name: &str,
        old: Option<&str>,
        new: &str,
    ) -> Result<(), StoreError> {
        match Self::head_idx(tx, new)? {
            Some(HeadIdx { key, ov: None }) if old == Some(new) => {
                // Re-pointed at its own HEAD: one-time body / search backfill of a legacy index.
                Self::rebuild_head_index_in_tx(tx, &key, new)?;
            }
            Some(_) => {}
            None => {
                // Frees the key `name` when the index it left behind is now an orphan.
                Self::prune_head_indexes_in_tx(tx, old.map_or(Dedupe::Nowhere, Dedupe::At))?;
                let key = Self::fresh_index_key(tx, name)?;
                Self::rebuild_head_index_in_tx(tx, &key, new)?;
            }
        }
        Self::prune_head_indexes_in_tx(tx, old.map_or(Dedupe::Nowhere, Dedupe::At))
    }

    /// Garbage-collect HEAD indexes inside `tx` (O(refs + indexes)). Afterwards:
    /// - pre-#74 per-ref duplicates of one materialized index are down to one where `dedupe`
    ///   says and at snapshots no ref's HEAD is at; overlays over a dropped duplicate move to the
    ///   survivor;
    /// - an overlay survives only at a ref HEAD or a GC-pinned snapshot (#284) with no
    ///   materialized index, at most one per snapshot, over a live base; a pin-only overlay that
    ///   outgrew its base ([`Self::overlay_outgrew_base`]) is dropped instead (its pinned reads
    ///   take the exact delta-chain fallback): a pin never costs a full index copy;
    /// - a materialized index survives at a ref HEAD or a GC-pinned snapshot (#284: kept, never
    ///   copied), or while an overlay is layered on it.
    ///
    /// Callers run it whenever a ref moves or a pin goes (`unpin`, `narrow_pin`, closed / reaped
    /// durable txs), so an overlay kept only for a pin is reclaimed with its last pin.
    pub(crate) fn prune_head_indexes_in_tx(
        tx: &rusqlite::Transaction<'_>,
        dedupe: Dedupe<'_>,
    ) -> Result<(), StoreError> {
        let heads = Self::ref_head_snapshots(tx)?;
        let pinned = Self::pinned_snapshots(tx)?;
        let materialized: Vec<(String, SnapshotId)> = {
            let mut stmt = tx
                .prepare_cached(
                    "SELECT ref_name, snapshot_id FROM head_refs_synced ORDER BY ref_name",
                )
                .map_err(backend)?;
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(backend)?
                .collect::<Result<_, _>>()
                .map_err(backend)?
        };
        let mut survivor: BTreeMap<SnapshotId, String> = BTreeMap::new();
        let mut kept: Vec<(String, SnapshotId)> = Vec::new();
        for (key, sid) in materialized {
            let dedupe_here = !heads.contains(&sid)
                || match dedupe {
                    Dedupe::Everywhere => true,
                    Dedupe::At(at) => at == sid,
                    Dedupe::Nowhere => false,
                };
            match survivor.get(&sid) {
                Some(keep) if dedupe_here => {
                    tx.prepare_cached("UPDATE head_overlays SET base_key = ?2 WHERE base_key = ?1")
                        .map_err(backend)?
                        .execute(params![key, keep])
                        .map_err(backend)?;
                    Self::drop_head_index_in_tx(tx, &key)?;
                }
                Some(_) => kept.push((key, sid)),
                None => {
                    survivor.insert(sid, key);
                }
            }
        }
        let overlays: Vec<(String, String, SnapshotId)> = {
            let mut stmt = tx
                .prepare_cached(
                    "SELECT ov_key, base_key, snapshot_id FROM head_overlays ORDER BY ov_key",
                )
                .map_err(backend)?;
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .map_err(backend)?
                .collect::<Result<_, _>>()
                .map_err(backend)?
        };
        let live_keys: BTreeSet<String> = survivor
            .values()
            .chain(kept.iter().map(|(k, _)| k))
            .cloned()
            .collect();
        let mut served: BTreeSet<SnapshotId> = survivor.keys().cloned().collect();
        let mut bases: BTreeSet<String> = BTreeSet::new();
        for (ov, base, sid) in overlays {
            let wanted = heads.contains(&sid)
                || (pinned.contains(&sid) && !Self::overlay_outgrew_base(tx, &ov, &base)?);
            if wanted && live_keys.contains(&base) && served.insert(sid) {
                bases.insert(base);
            } else {
                Self::drop_head_index_in_tx(tx, &ov)?;
            }
        }
        for (sid, key) in survivor {
            if !heads.contains(&sid) && !pinned.contains(&sid) && !bases.contains(&key) {
                Self::drop_head_index_in_tx(tx, &key)?;
            }
        }
        Ok(())
    }

    /// [`Self::prune_head_indexes_in_tx`] after GC pins were released inside `tx` (#284): drops
    /// the overlays only those pins kept alive (and a materialized base only they layered on).
    pub(crate) fn prune_pinned_indexes_in_tx(
        tx: &rusqlite::Transaction<'_>,
    ) -> Result<(), StoreError> {
        Self::prune_head_indexes_in_tx(tx, Dedupe::Nowhere)
    }

    /// Write the full `snapshot_symbols` / `snapshot_containers` rows of delta snapshot
    /// `snapshot_id` straight from its delta chain (base rows, then every delta oldest -> newest,
    /// minus deleted containers), for `gc_sweep` to compact a HEAD that has no materialized index
    /// (a ref left behind by #74). `Ok(false)` (nothing written) when a snapshot of the chain still
    /// carries a legacy JSON manifest, whose entries are not all in the indexed tables.
    pub(crate) fn materialize_base_rows_in_tx(
        tx: &rusqlite::Transaction<'_>,
        snapshot_id: &str,
    ) -> Result<bool, StoreError> {
        let chain = Self::delta_chain(tx, snapshot_id)?;
        {
            let mut legacy = tx
                .prepare_cached(
                    "SELECT sym_hashes != ?2 OR ctr_hashes != ?2 FROM snapshots WHERE snapshot_id = ?1",
                )
                .map_err(backend)?;
            for sid in &chain {
                if legacy
                    .query_row(params![sid, EMPTY_MANIFEST], |r| r.get::<_, bool>(0))
                    .map_err(backend)?
                {
                    return Ok(false);
                }
            }
        }
        let Some((base, deltas)) = chain.split_last() else {
            return Ok(false);
        };
        tx.execute(
            "INSERT OR REPLACE INTO snapshot_symbols(snapshot_id, symbol_id, version_hash, display_name, namespace, container_id, alive) \
             SELECT ?1, symbol_id, version_hash, display_name, namespace, container_id, alive \
             FROM snapshot_symbols WHERE snapshot_id = ?2",
            params![snapshot_id, base],
        )
        .map_err(backend)?;
        tx.execute(
            "INSERT OR REPLACE INTO snapshot_containers(snapshot_id, container_id, container_hash, path_meta) \
             SELECT ?1, container_id, container_hash, path_meta \
             FROM snapshot_containers WHERE snapshot_id = ?2",
            params![snapshot_id, base],
        )
        .map_err(backend)?;
        for d_sid in deltas.iter().rev() {
            tx.execute(
                "INSERT OR REPLACE INTO snapshot_symbols(snapshot_id, symbol_id, version_hash, display_name, namespace, container_id, alive) \
                 SELECT ?1, symbol_id, version_hash, display_name, namespace, container_id, alive \
                 FROM snapshot_sym_deltas WHERE snapshot_id = ?2",
                params![snapshot_id, d_sid],
            )
            .map_err(backend)?;
            tx.execute(
                "INSERT OR REPLACE INTO snapshot_containers(snapshot_id, container_id, container_hash, path_meta) \
                 SELECT ?1, container_id, container_hash, path_meta \
                 FROM snapshot_ctr_deltas WHERE snapshot_id = ?2",
                params![snapshot_id, d_sid],
            )
            .map_err(backend)?;
        }
        tx.execute(
            "DELETE FROM snapshot_containers WHERE snapshot_id = ?1 AND container_hash = ?2",
            params![snapshot_id, CTR_TOMBSTONE],
        )
        .map_err(backend)?;
        Ok(true)
    }

    /// A ref whose structural HEAD indexes AND body index are both synced to `snapshot_id`.
    pub(crate) fn find_body_fts_ref(
        conn: &Connection,
        snapshot_id: &str,
    ) -> Result<Option<String>, StoreError> {
        conn.query_row(
            "SELECT f.ref_name FROM head_bodies_fts_synced f \
             JOIN head_refs_synced h ON h.ref_name = f.ref_name AND h.snapshot_id = f.snapshot_id \
             WHERE f.snapshot_id = ?1 ORDER BY f.ref_name LIMIT 1",
            params![snapshot_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(backend)
    }

    /// Walk `snapshots.parent_snapshot_id` from `snapshot_id` down to its base snapshot.
    /// Returns `[snapshot_id, parent, ..., base_snapshot_id]` (newest first).
    pub(crate) fn delta_chain(
        conn: &Connection,
        snapshot_id: &str,
    ) -> Result<Vec<SnapshotId>, StoreError> {
        let mut chain = Vec::new();
        let mut cur = snapshot_id.to_string();
        let mut stmt = conn
            .prepare_cached("SELECT parent_snapshot_id FROM snapshots WHERE snapshot_id = ?1")
            .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
        for _ in 0..4096 {
            let row: Option<Option<String>> = stmt
                .query_row(params![cur], |r| r.get(0))
                .optional()
                .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
            let Some(parent_opt) = row else {
                return Err(StoreError::SnapshotNotFound(cur));
            };
            chain.push(cur);
            match parent_opt {
                Some(p) => cur = p,
                None => return Ok(chain),
            }
        }
        Err(StoreError::SnapshotNotFound(
            "delta chain cycle or overflow".into(),
        ))
    }

    /// Resolve ONE symbol's `version_hash` at ANY snapshot (O(1) on HEAD, O(depth) on historical delta).
    pub(crate) fn resolve_sym_hash(
        conn: &Connection,
        snapshot_id: &str,
        symbol_id: &str,
    ) -> Result<Option<VersionHash>, StoreError> {
        if let Some(idx) = Self::head_idx(conn, snapshot_id)? {
            let key = Self::row_key(conn, &idx, MASK_SYM, symbol_id)?;
            return conn
                .query_row(
                    "SELECT version_hash FROM head_symbols WHERE ref_name = ?1 AND symbol_id = ?2",
                    params![key, symbol_id],
                    |r| r.get::<_, String>(0),
                )
                .optional()
                .map_err(|e| StoreError::SnapshotNotFound(e.to_string()));
        }
        let chain = Self::delta_chain(conn, snapshot_id)?;
        Self::resolve_sym_hash_on_chain(conn, &chain, symbol_id)
    }

    pub(crate) fn resolve_sym_hash_on_chain(
        conn: &Connection,
        chain: &[SnapshotId],
        symbol_id: &str,
    ) -> Result<Option<VersionHash>, StoreError> {
        let (base_id, deltas) = chain
            .split_last()
            .ok_or_else(|| StoreError::SnapshotNotFound("missing base snapshot".into()))?;
        let mut d_stmt = conn
            .prepare_cached(
                "SELECT version_hash FROM snapshot_sym_deltas WHERE snapshot_id = ?1 AND symbol_id = ?2",
            )
            .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
        for d_sid in deltas {
            if let Some(vh) = d_stmt
                .query_row(params![d_sid, symbol_id], |r| r.get::<_, String>(0))
                .optional()
                .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?
            {
                return Ok(Some(vh));
            }
        }
        conn.query_row(
            "SELECT version_hash FROM snapshot_symbols WHERE snapshot_id = ?1 AND symbol_id = ?2",
            params![base_id, symbol_id],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))
    }

    /// Find a materialized descendant and the position of the requested snapshot in its chain.
    /// Body grep additionally requires a current body index on the descendant.
    pub(crate) fn indexed_descendant(
        conn: &Connection,
        snapshot_id: &str,
        needs_body_index: bool,
    ) -> Result<Option<(String, Vec<SnapshotId>, usize)>, StoreError> {
        let mut indexes = conn
            .prepare_cached(
                "SELECT h.ref_name, h.snapshot_id FROM head_refs_synced h \
             WHERE NOT ?1 OR EXISTS (SELECT 1 FROM head_bodies_fts_synced f \
             WHERE f.ref_name = h.ref_name AND f.snapshot_id = h.snapshot_id) ORDER BY h.ref_name",
            )
            .map_err(backend)?;
        let mut rows = indexes.query(params![needs_body_index]).map_err(backend)?;
        while let Some(row) = rows.next().map_err(backend)? {
            let key: String = row.get(0).map_err(backend)?;
            let head: String = row.get(1).map_err(backend)?;
            let chain = Self::delta_chain(conn, &head)?;
            if let Some(depth) = chain.iter().position(|id| id == snapshot_id) {
                return Ok(Some((key, chain, depth)));
            }
        }
        Ok(None)
    }

    /// Every historical match either still matches on HEAD or changed in an intervening delta.
    pub(crate) fn historical_symbol_candidates(
        conn: &Connection,
        sql: &str,
        key: &str,
        query: &str,
        newer: &[SnapshotId],
    ) -> Result<BTreeSet<SymbolId>, StoreError> {
        let mut hits = conn.prepare_cached(sql).map_err(backend)?;
        let mut ids = hits
            .query_map(params![query, key], |r| r.get::<_, String>(0))
            .map_err(backend)?
            .collect::<Result<BTreeSet<_>, _>>()
            .map_err(backend)?;
        let mut deltas = conn
            .prepare_cached("SELECT symbol_id FROM snapshot_sym_deltas WHERE snapshot_id = ?1")
            .map_err(backend)?;
        for id in newer {
            for sid in deltas
                .query_map(params![id], |r| r.get::<_, String>(0))
                .map_err(backend)?
            {
                ids.insert(sid.map_err(backend)?);
            }
        }
        Ok(ids)
    }

    pub(crate) fn grep_ancestor(
        conn: &Connection,
        snapshot_id: &str,
        pattern: &str,
        prefix: &str,
        limit: usize,
    ) -> Result<Option<Vec<SymbolVersion>>, StoreError> {
        let Some((key, chain, depth)) = Self::indexed_descendant(conn, snapshot_id, true)? else {
            return Ok(None);
        };
        let ids = Self::historical_symbol_candidates(
            conn,
            "SELECT m.symbol_id FROM head_bodies_fts f \
             CROSS JOIN head_bodies_fts_ids m ON m.id = f.rowid \
             WHERE head_bodies_fts MATCH ?1 AND m.ref_name = ?2",
            &key,
            &trigram_and_query(pattern),
            &chain[..depth],
        )?;
        let mut out = Vec::new();
        let mut matching_containers = BTreeMap::new();
        for sid in ids {
            let Some(hash) = Self::resolve_sym_hash_on_chain(conn, &chain[depth..], &sid)? else {
                continue;
            };
            let sv = Self::load_sym_blob(conn, &hash)?;
            if !sv.alive || !sv.body.contains(pattern) {
                continue;
            }
            if !prefix.is_empty() {
                let matches = if let Some(matches) = matching_containers.get(&sv.container_id) {
                    *matches
                } else {
                    let matches =
                        Self::resolve_ctr_hash_on_chain(conn, &chain[depth..], &sv.container_id)?
                            .map(|hash| Self::load_ctr_blob(conn, &hash))
                            .transpose()?
                            .is_some_and(|c| c.path_meta.starts_with(prefix));
                    matching_containers.insert(sv.container_id.clone(), matches);
                    matches
                };
                if !matches {
                    continue;
                }
            }
            out.push(sv);
            if out.len() == limit {
                break;
            }
        }
        Ok(Some(out))
    }

    pub(crate) fn grep_unindexed_history(
        conn: &Connection,
        snapshot_id: &str,
        pattern: &str,
        limit: usize,
    ) -> Result<Vec<SymbolVersion>, StoreError> {
        let chain = Self::delta_chain(conn, snapshot_id)?;
        let order: Vec<&str> = chain.iter().rev().map(String::as_str).collect();
        let (hashes, _) = Self::manifest_from_index(conn, &order)?;
        let mut out = Vec::new();
        for hash in hashes.into_values() {
            let sv = Self::load_sym_blob(conn, &hash)?;
            if sv.alive && sv.body.contains(pattern) {
                out.push(sv);
                if out.len() == limit {
                    break;
                }
            }
        }
        Ok(out)
    }

    /// Resolve ONE container's `container_hash` at ANY snapshot (O(1) on HEAD, O(depth) on historical delta).
    pub(crate) fn resolve_ctr_hash(
        conn: &Connection,
        snapshot_id: &str,
        container_id: &str,
    ) -> Result<Option<String>, StoreError> {
        if let Some(idx) = Self::head_idx(conn, snapshot_id)? {
            let key = Self::row_key(conn, &idx, MASK_CTR, container_id)?;
            return conn
                .query_row(
                    "SELECT container_hash FROM head_containers WHERE ref_name = ?1 AND container_id = ?2",
                    params![key, container_id],
                    |r| r.get::<_, String>(0),
                )
                .optional()
                .map_err(|e| StoreError::SnapshotNotFound(e.to_string()));
        }
        let chain = Self::delta_chain(conn, snapshot_id)?;
        Self::resolve_ctr_hash_on_chain(conn, &chain, container_id)
    }

    pub(crate) fn resolve_ctr_hash_on_chain(
        conn: &Connection,
        chain: &[SnapshotId],
        container_id: &str,
    ) -> Result<Option<String>, StoreError> {
        let (base_id, deltas) = chain
            .split_last()
            .ok_or_else(|| StoreError::SnapshotNotFound("missing base snapshot".into()))?;
        let mut d_stmt = conn
            .prepare_cached(
                "SELECT container_hash FROM snapshot_ctr_deltas WHERE snapshot_id = ?1 AND container_id = ?2",
            )
            .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
        for d_sid in deltas {
            if let Some(ch) = d_stmt
                .query_row(params![d_sid, container_id], |r| r.get::<_, String>(0))
                .optional()
                .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?
            {
                return Ok((ch != CTR_TOMBSTONE).then_some(ch));
            }
        }
        conn.query_row(
            "SELECT container_hash FROM snapshot_containers WHERE snapshot_id = ?1 AND container_id = ?2",
            params![base_id, container_id],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))
    }

    /// Each historical path index supplies candidates, rechecked against the latest row
    /// at the requested snapshot. A directory-existence query only needs the first live hit.
    pub(crate) fn historical_containers(
        conn: &Connection,
        snapshot_id: &str,
        prefix: &str,
        limit: usize,
    ) -> Result<Vec<Container>, StoreError> {
        let chain = Self::delta_chain(conn, snapshot_id)?;
        let (base, deltas) = chain
            .split_last()
            .ok_or_else(|| StoreError::SnapshotNotFound(snapshot_id.to_string()))?;
        let upper = Self::prefix_upper_bound(prefix);
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for (id, table) in deltas
            .iter()
            .map(|id| (id, "snapshot_ctr_deltas"))
            .chain(std::iter::once((base, "snapshot_containers")))
        {
            let range = if upper.is_some() {
                "AND path_meta < ?3"
            } else {
                "AND ?3 IS NULL"
            };
            let mut stmt = conn.prepare_cached(&format!(
                "SELECT container_id FROM {table} WHERE snapshot_id = ?1 AND path_meta >= ?2 {range}"
            )).map_err(backend)?;
            let mut rows = stmt.query(params![id, prefix, upper]).map_err(backend)?;
            while let Some(row) = rows.next().map_err(backend)? {
                let cid: String = row.get(0).map_err(backend)?;
                if seen.insert(cid.clone())
                    && let Some(hash) = Self::resolve_ctr_hash_on_chain(conn, &chain, &cid)?
                    && let Ok(container) = Self::load_ctr_blob(conn, &hash)
                    && container.path_meta.starts_with(prefix)
                {
                    out.push(container);
                    if out.len() == limit {
                        return Ok(out);
                    }
                }
            }
        }
        out.sort_by(|a, b| a.container_id.cmp(&b.container_id));
        Ok(out)
    }

    pub(crate) fn load_sym_blob(conn: &Connection, vh: &str) -> Result<SymbolVersion, StoreError> {
        let bytes: Vec<u8> = conn
            .query_row(
                "SELECT payload FROM symbol_blobs WHERE version_hash = ?1",
                params![vh],
                |r| r.get(0),
            )
            .map_err(|_| StoreError::SnapshotNotFound(format!("missing symbol blob {vh}")))?;
        decode_blob(&bytes)
    }

    /// Storage key of `sv`'s blob. Normally its `version_hash`; but `version_hash` deliberately
    /// does not cover `refs`, `sym_ver` or commit provenance, so a record that differs ONLY there
    /// (e.g. refs re-extracted after an imports edit, a re-committed body) would otherwise be
    /// silently dropped by `INSERT OR IGNORE` in favour of the older blob. Such a record gets the
    /// key `<version_hash>~<content hash prefix>` instead; every reader resolves blobs through the
    /// stored key column, so legacy rows and the common case stay byte-identical.
    pub(crate) fn symbol_blob_key(
        conn: &Connection,
        sv: &SymbolVersion,
    ) -> Result<String, StoreError> {
        let existing: Option<Vec<u8>> = conn
            .prepare_cached("SELECT payload FROM symbol_blobs WHERE version_hash = ?1")
            .map_err(backend)?
            .query_row(params![sv.version_hash], |r| r.get(0))
            .optional()
            .map_err(backend)?;
        match existing {
            Some(bytes) if decode_blob::<SymbolVersion>(&bytes)? != *sv => {
                Ok(Self::colliding_symbol_blob_key(sv))
            }
            _ => Ok(sv.version_hash.clone()),
        }
    }

    pub(crate) fn colliding_symbol_blob_key(sv: &SymbolVersion) -> String {
        format!(
            "{}~{}",
            sv.version_hash,
            &sace_model::content_hash(sv)[..16]
        )
    }

    pub(crate) fn load_ctr_blob(conn: &Connection, ch: &str) -> Result<Container, StoreError> {
        let bytes: Vec<u8> = conn
            .query_row(
                "SELECT payload FROM container_blobs WHERE container_hash = ?1",
                params![ch],
                |r| r.get(0),
            )
            .map_err(|_| StoreError::SnapshotNotFound(format!("missing container blob {ch}")))?;
        decode_blob(&bytes)
    }
}

/// Where `prune_head_indexes_in_tx` collapses pre-#74 per-ref copies of one materialized index
/// at a snapshot some ref's HEAD is still at (unreferenced snapshots are always collapsed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Dedupe<'a> {
    /// Every snapshot (`gc_sweep`).
    Everywhere,
    /// Only the snapshot a ref just left (moved or deleted), as before #77.
    At(&'a str),
    /// Nowhere.
    Nowhere,
}

impl SqliteStore {
    pub(crate) fn head_idx(
        conn: &Connection,
        snapshot_id: &str,
    ) -> Result<Option<HeadIdx>, StoreError> {
        Self::head_idx_impl(conn, snapshot_id)
    }
}

impl ObjectStore for SqliteStore {
    fn put_snapshot(&mut self, snapshot: Snapshot) -> Result<SnapshotId, StoreError> {
        self.os_put_snapshot(snapshot)
    }

    fn get_snapshot(&self, id: &str) -> Result<Snapshot, StoreError> {
        self.os_get_snapshot(id)
    }

    fn has_snapshot(&self, id: &str) -> bool {
        self.os_has_snapshot(id)
    }

    fn put_commit(&mut self, commit: Commit) -> Result<CommitId, StoreError> {
        self.os_put_commit(commit)
    }

    fn get_commit(&self, id: &str) -> Result<Commit, StoreError> {
        self.os_get_commit(id)
    }

    fn get_ref(&self, name: &str) -> Result<CommitId, StoreError> {
        self.os_get_ref(name)
    }

    fn delete_ref(&mut self, name: &str) -> Result<CommitId, StoreError> {
        self.os_delete_ref(name)
    }

    fn list_refs(&self) -> BTreeMap<RefName, CommitId> {
        self.os_list_refs()
    }

    fn cas_ref(
        &mut self,
        name: &str,
        expected: Option<&str>,
        new_commit: CommitId,
    ) -> Result<(), StoreError> {
        self.os_cas_ref(name, expected, new_commit)
    }

    fn ancestors(&self, commit_id: &str) -> Result<BTreeSet<CommitId>, StoreError> {
        self.os_ancestors(commit_id)
    }

    fn pin_snapshot(&mut self, pin_id: &str, snapshot_id: SnapshotId) -> Result<(), StoreError> {
        self.os_pin_snapshot(pin_id, snapshot_id)
    }

    fn narrow_pin(&mut self, pin_id: &str, keep_snapshot: SnapshotId) -> Result<(), StoreError> {
        self.os_narrow_pin(pin_id, keep_snapshot)
    }

    fn unpin(&mut self, pin_id: &str) {
        self.os_unpin(pin_id);
    }

    fn gc_sweep(&mut self) -> usize {
        self.os_gc_sweep()
    }

    fn get_symbol_in_snapshot(
        &self,
        snapshot_id: &str,
        symbol_id: &str,
    ) -> Result<Option<SymbolVersion>, StoreError> {
        self.os_get_symbol_in_snapshot(snapshot_id, symbol_id)
    }

    fn get_symbols_in_snapshot(
        &self,
        snapshot_id: &str,
        symbol_ids: &BTreeSet<SymbolId>,
    ) -> Result<BTreeMap<SymbolId, SymbolVersion>, StoreError> {
        self.os_get_symbols_in_snapshot(snapshot_id, symbol_ids)
    }

    fn symbol_versions_in_snapshot(
        &self,
        snapshot_id: &str,
        symbol_ids: &BTreeSet<SymbolId>,
    ) -> Result<BTreeMap<SymbolId, VersionHash>, StoreError> {
        self.os_symbol_versions_in_snapshot(snapshot_id, symbol_ids)
    }

    fn search_symbols_in_snapshot(
        &self,
        snapshot_id: &str,
        query: &str,
        limit: usize,
    ) -> Result<Vec<SymbolVersion>, StoreError> {
        self.os_search_symbols_in_snapshot(snapshot_id, query, limit)
    }

    fn search_symbols_filtered_in_snapshot(
        &self,
        snapshot_id: &str,
        query: &str,
        filter: &SearchFilter,
    ) -> Result<Vec<SymbolVersion>, StoreError> {
        self.os_search_symbols_filtered_in_snapshot(snapshot_id, query, filter)
    }

    fn search_symbols_bm25_in_snapshot(
        &self,
        snapshot_id: &str,
        query: &str,
        filter: &SearchFilter,
    ) -> Result<Vec<ScoredSymbol>, StoreError> {
        self.os_search_symbols_bm25_in_snapshot(snapshot_id, query, filter)
    }

    fn unresolved_edge_stats_in_snapshot(
        &self,
        snapshot_id: &str,
        target_name: &str,
    ) -> Result<(usize, usize), StoreError> {
        self.os_unresolved_edge_stats_in_snapshot(snapshot_id, target_name)
    }

    fn changed_containers_between(
        &self,
        base_snapshot_id: &str,
        target_snapshot_id: &str,
    ) -> Result<Option<BTreeSet<ContainerId>>, StoreError> {
        self.os_changed_containers_between(base_snapshot_id, target_snapshot_id)
    }

    fn list_containers_in_snapshot(
        &self,
        snapshot_id: &str,
        prefix: &str,
    ) -> Result<Vec<Container>, StoreError> {
        self.os_list_containers_in_snapshot(snapshot_id, prefix)
    }

    fn container_paths_in_snapshot(
        &self,
        snapshot_id: &str,
    ) -> Result<BTreeSet<String>, StoreError> {
        self.os_container_paths_in_snapshot(snapshot_id)
    }

    fn container_count_in_snapshot(&self, snapshot_id: &str) -> Result<usize, StoreError> {
        self.os_container_count_in_snapshot(snapshot_id)
    }

    fn container_members_in_snapshot(
        &self,
        snapshot_id: &str,
        container_id: &str,
    ) -> Result<Vec<SymbolVersion>, StoreError> {
        self.os_container_members_in_snapshot(snapshot_id, container_id)
    }

    fn get_containers_in_snapshot(
        &self,
        snapshot_id: &str,
        container_ids: &BTreeSet<ContainerId>,
    ) -> Result<BTreeMap<ContainerId, Container>, StoreError> {
        self.os_get_containers_in_snapshot(snapshot_id, container_ids)
    }

    fn reverse_callers_in_snapshot(
        &self,
        snapshot_id: &str,
        target_id: &str,
    ) -> Result<BTreeSet<SymbolId>, StoreError> {
        self.os_reverse_callers_in_snapshot(snapshot_id, target_id)
    }

    fn find_scope_collision_in_snapshot(
        &self,
        snapshot_id: &str,
        key: &ScopeKey,
        exclude: &BTreeSet<SymbolId>,
    ) -> Result<Option<SymbolId>, StoreError> {
        self.os_find_scope_collision_in_snapshot(snapshot_id, key, exclude)
    }

    fn find_container_by_path_in_snapshot(
        &self,
        snapshot_id: &str,
        path: &str,
    ) -> Result<Option<ContainerId>, StoreError> {
        self.os_find_container_by_path_in_snapshot(snapshot_id, path)
    }

    fn grep_in_snapshot(
        &self,
        snapshot_id: &str,
        pattern: &str,
        limit: usize,
    ) -> Result<Vec<SymbolVersion>, StoreError> {
        self.os_grep_in_snapshot(snapshot_id, pattern, limit)
    }

    fn grep_filtered_in_snapshot(
        &self,
        snapshot_id: &str,
        pattern: &str,
        prefix: &str,
        limit: usize,
    ) -> Result<Vec<SymbolVersion>, StoreError> {
        self.os_grep_filtered_in_snapshot(snapshot_id, pattern, prefix, limit)
    }

    fn find_container_by_path_prefix(
        &self,
        snapshot_id: &str,
        prefix: &str,
    ) -> Result<Option<ContainerId>, StoreError> {
        self.os_find_container_by_path_prefix(snapshot_id, prefix)
    }

    fn get_closure_snapshot(
        &self,
        snapshot_id: &str,
        seed_containers: &BTreeSet<ContainerId>,
    ) -> Result<Snapshot, StoreError> {
        self.os_get_closure_snapshot(snapshot_id, seed_containers)
    }

    fn record_runtime_edges(
        &mut self,
        edges: &[sace_model::RuntimeEdge],
    ) -> Result<usize, StoreError> {
        self.os_record_runtime_edges(edges)
    }

    fn runtime_edges_to(
        &self,
        target_id: &str,
    ) -> Result<Vec<sace_model::RuntimeEdge>, StoreError> {
        self.os_runtime_edges_to(target_id)
    }

    fn runtime_edge_count(&self) -> Result<usize, StoreError> {
        self.os_runtime_edge_count()
    }

    fn edge_tallies_in_snapshot(
        &self,
        snapshot_id: &str,
    ) -> Result<Vec<sace_engine::ContainerTally>, StoreError> {
        self.os_edge_tallies_in_snapshot(snapshot_id)
    }

    fn unresolved_edges_in_snapshot(
        &self,
        snapshot_id: &str,
        path_prefix: &str,
    ) -> Result<Vec<sace_engine::UnresolvedEdge>, StoreError> {
        self.os_unresolved_edges_in_snapshot(snapshot_id, path_prefix)
    }

    fn supports_delta_commit(&self) -> bool {
        self.os_supports_delta_commit()
    }

    fn record_export_provenance(
        &mut self,
        receipts: &[(SymbolId, VersionHash, ExportProvenance)],
    ) -> Result<(), StoreError> {
        self.os_record_export_provenance(receipts)
    }

    fn lookup_export_provenance(
        &self,
        symbol_id: &str,
        version_hash: &str,
    ) -> Result<Option<ExportProvenance>, StoreError> {
        self.os_lookup_export_provenance(symbol_id, version_hash)
    }

    fn record_git_sha(&mut self, git_sha: &str, commit_id: &str) -> Result<(), StoreError> {
        self.os_record_git_sha(git_sha, commit_id)
    }

    fn resolve_git_sha(&self, sha_or_prefix: &str) -> Result<Option<CommitId>, StoreError> {
        self.os_resolve_git_sha(sha_or_prefix)
    }

    fn git_shas_for_commit(&self, commit_id: &str) -> Result<Vec<String>, StoreError> {
        self.os_git_shas_for_commit(commit_id)
    }

    fn record_git_ref_cursor(
        &mut self,
        ref_name: &str,
        git_sha: &str,
        commit_id: &str,
    ) -> Result<(), StoreError> {
        self.os_record_git_ref_cursor(ref_name, git_sha, commit_id)
    }

    fn get_git_ref_cursor(&self, ref_name: &str) -> Result<Option<(String, CommitId)>, StoreError> {
        self.os_get_git_ref_cursor(ref_name)
    }

    fn record_git_checkout_provenance(
        &mut self,
        commit_id: &str,
        git_sha: &str,
        prefix: &str,
    ) -> Result<(), StoreError> {
        self.os_record_git_checkout_provenance(commit_id, git_sha, prefix)
    }

    fn git_checkout_provenance(
        &self,
        commit_id: &str,
    ) -> Result<Option<(String, String)>, StoreError> {
        self.os_git_checkout_provenance(commit_id)
    }

    fn commit_delta(
        &mut self,
        ref_name: &str,
        expected_parent_commit: &str,
        parent_snapshot_id: &str,
        new_snapshot_id: SnapshotId,
        commit: Commit,
        delta_symbols: &BTreeMap<SymbolId, SymbolVersion>,
        delta_containers: &BTreeMap<ContainerId, Container>,
    ) -> Result<CommitId, StoreError> {
        self.os_commit_delta(
            ref_name,
            expected_parent_commit,
            parent_snapshot_id,
            new_snapshot_id,
            commit,
            delta_symbols,
            delta_containers,
        )
    }

    fn commit_delta_full(&mut self, delta: DeltaCommit<'_>) -> Result<CommitId, StoreError> {
        self.os_commit_delta_full(delta)
    }

    fn commit_git_sync(
        &mut self,
        landing: GitSyncLanding<'_>,
        git_sha: &str,
    ) -> Result<CommitId, StoreError> {
        self.os_commit_git_sync(landing, git_sha)
    }
}

impl SqliteStore {
    /// Release cached snapshots and ask `SQLite` to free page-cache memory on the writer and every
    /// pooled reader connection (issue #301).
    pub fn shrink_memory(&self) {
        self.cache().clear();
        {
            let conn = self.conn();
            let _ = conn.execute_batch("PRAGMA shrink_memory;");
        }
        self.readers.shrink_memory();
    }
}

impl ReadPool {
    /// Ask `SQLite` to release as much cached page memory as possible on every pooled reader.
    pub(crate) fn shrink_memory(&self) {
        for slot in &self.slots {
            let conn = lock(slot);
            let _ = conn.execute_batch("PRAGMA shrink_memory;");
        }
    }
}

impl SqliteStore {
    /// Diff symbol versions between two snapshots (`from_snapshot` -> `to_snapshot`).
    pub fn diff_symbol_changes(
        &self,
        from_snapshot: &SnapshotId,
        to_snapshot: &SnapshotId,
    ) -> Result<Vec<(SymbolId, SymbolDiffKind)>, StoreError> {
        self.diff_symbol_changes_impl(from_snapshot, to_snapshot)
    }
}

/// Serialize heavy multi-thousand-symbol stress tests against the `< 20 ms` graph-audit latency
/// test so 2-vCPU CI runners do not starve the latency measurement.
#[cfg(test)]
pub(crate) static HEAVY_TEST_LOCK: Mutex<()> = Mutex::new(());

/// Read-only WAL connections a file-backed [`SqliteStore::open`] pools for concurrent reads.
pub const DEFAULT_READ_POOL_SIZE: usize = 4;

/// Bounded pool of read-only WAL connections, one `Mutex` per slot, leased round-robin with
/// `try_lock` (blocking on the rotating slot only when every slot is busy). Read-only
/// `ObjectStore` calls run on these in parallel instead of queueing behind the writer
/// connection's mutex. Empty for `:memory:` databases, which a second connection cannot share:
/// every read then uses the writer connection, exactly as before the pool existed.
pub(crate) struct ReadPool {
    pub(crate) slots: Vec<Mutex<Connection>>,
    pub(crate) next: std::sync::atomic::AtomicUsize,
}

impl ReadPool {
    pub(crate) fn disabled() -> Self {
        Self {
            slots: Vec::new(),
            next: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// Open `size` `SQLITE_OPEN_READ_ONLY` connections to the (already WAL-initialized) file.
    pub(crate) fn open(path: &Path, size: usize) -> Result<Self, StoreError> {
        let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
            | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX
            | rusqlite::OpenFlags::SQLITE_OPEN_URI;
        let mut slots = Vec::with_capacity(size);
        for _ in 0..size {
            let conn = Connection::open_with_flags(path, flags).map_err(backend)?;
            conn.busy_timeout(std::time::Duration::from_secs(10))
                .map_err(backend)?;
            conn.execute_batch(
                r"
                PRAGMA query_only = ON;
                PRAGMA temp_store = MEMORY;
                PRAGMA cache_size = -16384;
                PRAGMA mmap_size = 67108864;
                ",
            )
            .map_err(backend)?;
            check_schema_version(&conn)?;
            slots.push(Mutex::new(conn));
        }
        Ok(Self {
            slots,
            next: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    pub(crate) fn len(&self) -> usize {
        self.slots.len()
    }
}
