//! Persistent `SQLite` WAL `ObjectStore` with O(k) delta snapshots, materialized HEAD & reverse-edge
//! indexes, `SQLite` FTS5 trigram symbol search, bounded RAM cache, and delta-chain-safe exact GC.
//!
//! Directly implements the architectures formally verified in:
//!   - `models/memory.qnt` + `proofs/SACE/Memory.lean` (bounded RAM, O(k) storage, exact GC)
//!   - `models/delta.qnt`  + `proofs/SACE/Delta.lean`  (delta equivalence, HEAD/edge coherence, delta-GC closure)

use rusqlite::Connection;
use sace_engine::store::SnapshotDelta;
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
mod caller_directives;
mod codec;
mod delta_resolve;
pub mod dep_index;
pub mod durable_tx;
mod graph_health;
mod head_index;
mod head_lifecycle;
mod incremental_semantics;
pub mod migrations;
mod object_store;
mod read_pool;
mod schema;
mod snapshot_cache;
pub mod source_inventory;
mod status;
pub mod test_cache;
mod test_gate;

#[cfg(test)]
mod tests;

mod tx_ops;

pub(crate) use codec::{EMPTY_MANIFEST, codec_err, decode_blob};
pub(crate) use head_index::HeadIdx;
pub(crate) use head_lifecycle::Dedupe;
pub use migrations::{
    CURRENT_SCHEMA_VERSION, MIGRATIONS, Migration, MigrationReport, SchemaInvariantReport,
    validate_migrations_table,
};
pub(crate) use read_pool::{ReadConn, ReadPool};
pub use test_cache::{
    CachedTestResult, MAX_TEST_CACHE_ENTRIES, sidecar_path_for, test_cache_config_from_env,
};
pub use test_gate::TestGateCheck;

/// Default RAM byte budget for [`BoundedSnapshotCache`] (32 MiB, issue #301).
pub const DEFAULT_SNAPSHOT_CACHE_MAX_BYTES: usize = 32 * 1024 * 1024;

/// Read-only WAL connections a file-backed [`SqliteStore::open`] pools for concurrent reads.
pub const DEFAULT_READ_POOL_SIZE: usize = 4;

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
pub const SCHEMA_VERSION: u32 = CURRENT_SCHEMA_VERSION;

/// Validate `PRAGMA user_version` and scan older schemas for incompatible member markers.
/// Returns the validated version (`0..=SCHEMA_VERSION`) without mutating the database.
pub(crate) fn check_schema_version(conn: &Connection) -> Result<u32, StoreError> {
    let version = migrations::read_validated_user_version(conn, CURRENT_SCHEMA_VERSION)?;
    if version < 2 {
        check_legacy_projection(conn)?;
    }
    Ok(version)
}

pub(crate) fn check_legacy_projection(conn: &Connection) -> Result<(), StoreError> {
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
    caller_directive_cache: Mutex<caller_directives::CallerDirectiveCache>,
    unresolved_container_languages: Mutex<BTreeMap<String, String>>,
    /// Pooled read-only WAL connections for concurrent reads (empty: reads use `conn`).
    pub(crate) readers: ReadPool,
    /// Dedicated sibling `<repo>.test-cache.db` WAL store (#359), independent of `conn`.
    pub(crate) test_cache: Mutex<test_cache::TestCacheSidecar>,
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

    pub(crate) fn test_cache(&self) -> MutexGuard<'_, test_cache::TestCacheSidecar> {
        lock(&self.test_cache)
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
        if !private_db {
            let cfg = test_cache_config_from_env(None);
            let sidecar = {
                let main_conn = store.conn();
                test_cache::TestCacheSidecar::open_file(path, &main_conn, cfg)
            };
            store.test_cache = Mutex::new(sidecar);
            if read_pool_size > 0 {
                store.readers = ReadPool::open(path, read_pool_size)?;
            }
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

    pub(crate) fn head_idx(
        conn: &Connection,
        snapshot_id: &str,
    ) -> Result<Option<HeadIdx>, StoreError> {
        Self::head_idx_impl(conn, snapshot_id)
    }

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

    /// Diff symbol versions between two snapshots (`from_snapshot` -> `to_snapshot`).
    pub fn diff_symbol_changes(
        &self,
        from_snapshot: &SnapshotId,
        to_snapshot: &SnapshotId,
    ) -> Result<Vec<(SymbolId, SymbolDiffKind)>, StoreError> {
        self.diff_symbol_changes_impl(from_snapshot, to_snapshot)
    }
}

impl ObjectStore for SqliteStore {
    fn put_snapshot(&mut self, snapshot: Snapshot) -> Result<SnapshotId, StoreError> {
        self.os_put_snapshot(snapshot)
    }

    fn get_snapshot(&self, id: &str) -> Result<Snapshot, StoreError> {
        self.get_snapshot_shared(id).map(Arc::unwrap_or_clone)
    }

    fn get_snapshot_shared(&self, id: &str) -> Result<Arc<Snapshot>, StoreError> {
        self.os_get_snapshot_shared(id)
    }

    fn snapshot_id_with_delta(
        &self,
        id: &str,
        delta: &SnapshotDelta,
    ) -> Result<SnapshotId, StoreError> {
        self.os_snapshot_id_with_delta(id, delta)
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

    fn caller_directives_in_snapshot(
        &self,
        snapshot_id: &str,
    ) -> Result<sace_engine::graph_audit::CallerDirectives, StoreError> {
        self.read_caller_directives(snapshot_id)
    }

    fn changed_containers_between(
        &self,
        base_snapshot_id: &str,
        target_snapshot_id: &str,
    ) -> Result<Option<BTreeSet<ContainerId>>, StoreError> {
        self.os_changed_containers_between(base_snapshot_id, target_snapshot_id)
    }

    fn load_diff_snapshots(
        &self,
        base_snapshot_id: &str,
        target_snapshot_id: &str,
    ) -> Result<Option<(Snapshot, Snapshot)>, StoreError> {
        self.os_load_diff_snapshots(base_snapshot_id, target_snapshot_id)
    }

    fn list_containers_in_snapshot(
        &self,
        snapshot_id: &str,
        prefix: &str,
    ) -> Result<Vec<Container>, StoreError> {
        self.os_list_containers_in_snapshot(snapshot_id, prefix)
    }

    fn load_incremental_semantics(
        &self,
        source: &str,
        adapter: &str,
    ) -> Result<Option<BTreeMap<String, Vec<u8>>>, StoreError> {
        self.os_load_incremental_semantics(source, adapter)
    }

    fn record_incremental_semantics(
        &mut self,
        source: &str,
        adapter: &str,
        entries: &BTreeMap<String, Vec<u8>>,
    ) -> Result<(), StoreError> {
        self.os_record_incremental_semantics(source, adapter, entries)
    }

    fn record_incremental_semantics_delta(
        &mut self,
        source: &str,
        parent_source: &str,
        adapter: &str,
        entries: &BTreeMap<String, Option<Vec<u8>>>,
    ) -> Result<(), StoreError> {
        self.os_record_incremental_semantics_delta(
            source,
            parent_source,
            adapter,
            entries,
            incremental_semantics::ExistingFacts::VerifyBytes,
        )
    }

    fn record_incremental_semantics_delta_if_missing(
        &mut self,
        source: &str,
        parent_source: &str,
        adapter: &str,
        entries: &BTreeMap<String, Option<Vec<u8>>>,
    ) -> Result<(), StoreError> {
        self.os_record_incremental_semantics_delta(
            source,
            parent_source,
            adapter,
            entries,
            incremental_semantics::ExistingFacts::KeepEquivalent,
        )
    }

    fn inherit_incremental_semantics(
        &mut self,
        source: &str,
        parent_source: &str,
    ) -> Result<(), StoreError> {
        self.os_inherit_incremental_semantics(source, parent_source)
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

    fn visit_live_snapshot_symbols(
        &self,
        snapshot_id: &str,
        visit: &mut dyn FnMut(SymbolVersion),
    ) -> Result<(), StoreError> {
        self.os_visit_live_snapshot_symbols(snapshot_id, visit)
    }

    fn visit_live_symbol_names(
        &self,
        snapshot_id: &str,
        visit: &mut dyn FnMut(&str, &str, &str),
    ) -> Result<(), StoreError> {
        self.os_visit_live_symbol_names(snapshot_id, visit)
    }

    fn visit_matching_symbol_names(
        &self,
        snapshot_id: &str,
        keys: &BTreeSet<String>,
        visit: &mut dyn FnMut(&str, &str, &str),
    ) -> Result<(), StoreError> {
        self.os_visit_matching_symbol_names(snapshot_id, keys, visit)
    }

    fn visit_container_symbol_names(
        &self,
        snapshot_id: &str,
        containers: &BTreeSet<ContainerId>,
        visit: &mut dyn FnMut(&str, &str, &str),
    ) -> Result<(), StoreError> {
        self.os_visit_container_symbol_names(snapshot_id, containers, visit)
    }

    fn get_container_slice(
        &self,
        snapshot_id: &str,
        container_ids: &BTreeSet<ContainerId>,
    ) -> Result<Snapshot, StoreError> {
        self.os_get_container_slice(snapshot_id, container_ids)
    }

    fn reverse_calling_containers_in_snapshot(
        &self,
        snapshot_id: &str,
        target_ids: &BTreeSet<SymbolId>,
    ) -> Result<BTreeSet<ContainerId>, StoreError> {
        self.os_reverse_calling_containers_in_snapshot(snapshot_id, target_ids)
    }

    fn container_ids_for_paths_in_snapshot(
        &self,
        snapshot_id: &str,
        paths: &BTreeSet<String>,
    ) -> Result<BTreeMap<String, BTreeSet<ContainerId>>, StoreError> {
        self.os_container_ids_for_paths_in_snapshot(snapshot_id, paths)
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

    fn get_cached_test_result(
        &self,
        cache_key: &str,
    ) -> Result<Option<CachedTestResult>, StoreError> {
        self.os_get_cached_test_result(cache_key)
    }

    fn get_cached_test_result_at(
        &self,
        cache_key: &str,
        now_ms: u64,
    ) -> Result<Option<CachedTestResult>, StoreError> {
        self.os_get_cached_test_result_at(cache_key, now_ms)
    }

    fn put_cached_test_result(
        &mut self,
        cache_key: &str,
        entry: &CachedTestResult,
    ) -> Result<(), StoreError> {
        self.os_put_cached_test_result(cache_key, entry)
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

    fn commits_with_prefix(&self, prefix: &str, limit: usize) -> Result<Vec<CommitId>, StoreError> {
        // @sace-calls os_commits_with_prefix
        self.os_commits_with_prefix(prefix, limit)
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

    fn has_source_revision(&self, commit_id: &str) -> Result<bool, StoreError> {
        Self::has_source_revision(self, commit_id)
    }

    fn source_text_matches(
        &self,
        commit_id: &str,
        path: &str,
        text: &str,
    ) -> Result<bool, StoreError> {
        self.os_source_text_matches(commit_id, path, text)
    }

    fn check_projected_delta(
        &self,
        delta: DeltaCommit<'_>,
        adapter: &dyn sace_engine::LanguageAdapter,
        tx: &sace_engine::TxHandle,
    ) -> Result<(), StoreError> {
        self.os_check_projected_delta(delta, adapter, tx)
    }

    fn commit_projected_delta(
        &mut self,
        delta: DeltaCommit<'_>,
        adapter: &dyn sace_engine::LanguageAdapter,
        tx: &sace_engine::TxHandle,
    ) -> Result<CommitId, StoreError> {
        self.os_commit_projected_delta_chain(&[(delta, tx)], adapter)
    }

    fn commit_projected_delta_chain(
        &mut self,
        steps: &[(DeltaCommit<'_>, &sace_engine::TxHandle)],
        adapter: &dyn sace_engine::LanguageAdapter,
    ) -> Result<CommitId, StoreError> {
        self.os_commit_projected_delta_chain(steps, adapter)
    }

    fn commit_git_sync(
        &mut self,
        landing: GitSyncLanding<'_>,
        git_sha: &str,
    ) -> Result<CommitId, StoreError> {
        self.os_commit_git_sync(landing, git_sha, None)
    }

    fn commit_git_sync_with_checkout(
        &mut self,
        landing: GitSyncLanding<'_>,
        git_sha: &str,
        checkout_prefix: Option<&str>,
    ) -> Result<CommitId, StoreError> {
        self.os_commit_git_sync(landing, git_sha, checkout_prefix)
    }

    fn commit_delta_chain_cas(
        &mut self,
        deltas: &[DeltaCommit<'_>],
    ) -> Result<CommitId, StoreError> {
        self.os_commit_delta_chain(deltas)
    }
}

/// Serialize heavy multi-thousand-symbol stress tests against the `< 20 ms` graph-audit latency
/// test so 2-vCPU CI runners do not starve the latency measurement.
#[cfg(test)]
pub(crate) static HEAVY_TEST_LOCK: Mutex<()> = Mutex::new(());
