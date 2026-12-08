use super::{BoundedSnapshotCache, MASK_SYM, ReadPool, SqliteStore, backend, check_schema_version};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use sace_engine::{ObjectStore, StoreError};
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

impl SqliteStore {
    /// Open a short-lived read-only view of an existing database.
    /// All reads share one WAL snapshot, without creating the database or applying migrations.
    pub fn open_status_reader(path: &Path) -> Result<Self, StoreError> {
        let conn =
            Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(backend)?;
        conn.busy_timeout(Duration::from_millis(100))
            .map_err(backend)?;
        // Pin one WAL read snapshot for the lifetime of this short-lived reader.
        conn.execute_batch("BEGIN DEFERRED").map_err(backend)?;
        check_schema_version(&conn)?;
        let has_directive_seed = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = 'initial_caller_directives' AND type = 'table')",
                [],
                |row| row.get(0),
            )
            .map_err(backend)?;
        Ok(Self {
            conn: Mutex::new(conn),
            cache: Mutex::new(BoundedSnapshotCache::new(1)),
            caller_directive_cache: Mutex::new(
                crate::caller_directives::CallerDirectiveCache::new(has_directive_seed),
            ),
            unresolved_container_languages: Mutex::default(),
            readers: ReadPool::disabled(),
            test_cache: Mutex::new(crate::test_cache::TestCacheSidecar::open_in_memory(
                sace_engine::TestCacheConfig::default(),
            )),
        })
    }

    /// Resolve a ref while distinguishing an absent ref from a failed query.
    pub fn status_ref_head(&self, name: &str) -> Result<Option<String>, StoreError> {
        self.read_conn()
            .query_row(
                "SELECT commit_id FROM refs WHERE name = ?1",
                params![name],
                |row| row.get(0),
            )
            .optional()
            .map_err(backend)
    }

    /// Count live symbols through the HEAD index, including a sparse overlay when present.
    pub fn status_symbol_count(&self, snapshot_id: &str) -> Result<u64, StoreError> {
        let conn = self.read_conn();
        let Some(index) = Self::head_idx(&conn, snapshot_id)? else {
            // A branch may have advanced since the caller read its HEAD.
            drop(conn);
            return Ok(
                u64::try_from(self.get_snapshot(snapshot_id)?.live_symbols().count())
                    .unwrap_or(u64::MAX),
            );
        };
        let count = |key: &str| -> Result<i64, StoreError> {
            conn.query_row(
                "SELECT COUNT(*) FROM head_symbols WHERE ref_name = ?1 AND alive = 1",
                params![key],
                |row| row.get(0),
            )
            .map_err(backend)
        };
        let base = count(&index.key)?;
        let Some(overlay) = index.ov.as_deref() else {
            return u64::try_from(base).map_err(backend);
        };
        let masked: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM head_overlay_masks m JOIN head_symbols s                  ON s.ref_name = ?1 AND s.symbol_id = m.id                  WHERE m.ov_key = ?2 AND m.kind = ?3 AND s.alive = 1",
                params![index.key, overlay, MASK_SYM],
                |row| row.get(0),
            )
            .map_err(backend)?;
        u64::try_from(base - masked + count(overlay)?).map_err(backend)
    }

    /// Every accepted REST or SGP transaction has one durable lease.
    pub fn status_live_leases(&self, now_ms: u64) -> Result<u64, StoreError> {
        let now_ms = i64::try_from(now_ms).unwrap_or(i64::MAX);
        let leases: i64 = self
            .read_conn()
            .query_row(
                "SELECT COUNT(*) FROM active_txs WHERE lease_expires_at_ms > ?1",
                params![now_ms],
                |row| row.get(0),
            )
            .map_err(backend)?;
        u64::try_from(leases).map_err(backend)
    }
}
