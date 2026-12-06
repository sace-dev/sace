//! Persistent bounded-LRU content-addressed test result cache (`test_result_cache`,
//! Model `test_cache.qnt`, proofs `proofs/SACE/TestCache.lean`).
//!
//! Enforces two storage invariants directly at the persistence boundary:
//! - **`NoCachedFailure`:** `put_cached_test_result` refuses any entry with `exit_code != 0`
//!   (and the `SQLite` schema reinforces this with `CHECK (exit_code = 0)`).
//! - **Bounded storage:** the table retains at most [`MAX_TEST_CACHE_ENTRIES`] rows, evicting
//!   the least-recently-used rows (`ORDER BY last_used_at ASC, created_at ASC, cache_key ASC`)
//!   atomically inside the write transaction.

use crate::durable_tx::{from_sql_int, to_sql_int};
use crate::{SqliteStore, backend};
use rusqlite::{OptionalExtension, params};
use sace_engine::{StoreError, check_cacheable_test_result};

pub use sace_engine::{CachedTestResult, MAX_TEST_CACHE_ENTRIES};

impl SqliteStore {
    /// Look up a cached passing test result by `cache_key`, advancing its LRU timestamp on hit.
    pub(crate) fn os_get_cached_test_result(
        &self,
        cache_key: &str,
    ) -> Result<Option<CachedTestResult>, StoreError> {
        let conn = self.conn();
        let row: Option<(i32, String, String, i64, i64, i64)> = conn
            .query_row(
                "SELECT exit_code, stdout_tail, stderr_tail, duration_ms, created_at, last_used_at \
                 FROM test_result_cache WHERE cache_key = ?1",
                params![cache_key],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )
            .optional()
            .map_err(backend)?;
        let Some((exit_code, stdout_tail, stderr_tail, duration_ms, created_at, last_used_at)) =
            row
        else {
            return Ok(None);
        };
        if exit_code != 0 {
            return Ok(None);
        }
        // Advance `last_used_at` strictly past the current table maximum (clamped to i64::MAX)
        // so LRU order stays monotonic under both wall-clock and synthetic timestamps.
        let max_used: i64 = conn
            .query_row(
                "SELECT COALESCE(MAX(last_used_at), 0) FROM test_result_cache",
                [],
                |r| r.get(0),
            )
            .map_err(backend)?;
        let touched = max_used.saturating_add(1).max(last_used_at);
        if touched != last_used_at {
            let _ = conn.execute(
                "UPDATE test_result_cache SET last_used_at = ?2 WHERE cache_key = ?1",
                params![cache_key, touched],
            );
        }
        Ok(Some(CachedTestResult {
            exit_code,
            stdout_tail,
            stderr_tail,
            duration_ms: from_sql_int(duration_ms)?,
            created_at: from_sql_int(created_at)?,
            last_used_at: from_sql_int(touched)?,
        }))
    }

    /// Persist a passing test result under `cache_key`, enforcing `NoCachedFailure` and the
    /// bounded [`MAX_TEST_CACHE_ENTRIES`] LRU cap.
    pub(crate) fn os_put_cached_test_result(
        &self,
        cache_key: &str,
        entry: &CachedTestResult,
    ) -> Result<(), StoreError> {
        self.put_cached_test_result_with_cap(cache_key, entry, MAX_TEST_CACHE_ENTRIES)
    }

    /// Persist a passing test result enforcing an explicit LRU row cap `max_entries`.
    pub(crate) fn put_cached_test_result_with_cap(
        &self,
        cache_key: &str,
        entry: &CachedTestResult,
        max_entries: usize,
    ) -> Result<(), StoreError> {
        check_cacheable_test_result(entry)?;
        let mut conn = self.conn();
        let tx = conn.transaction().map_err(backend)?;
        tx.execute(
            "INSERT INTO test_result_cache \
             (cache_key, exit_code, stdout_tail, stderr_tail, duration_ms, created_at, last_used_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
             ON CONFLICT(cache_key) DO UPDATE SET \
             exit_code = excluded.exit_code, \
             stdout_tail = excluded.stdout_tail, \
             stderr_tail = excluded.stderr_tail, \
             duration_ms = excluded.duration_ms, \
             created_at = excluded.created_at, \
             last_used_at = excluded.last_used_at",
            params![
                cache_key,
                entry.exit_code,
                &entry.stdout_tail,
                &entry.stderr_tail,
                to_sql_int(entry.duration_ms)?,
                to_sql_int(entry.created_at)?,
                to_sql_int(entry.last_used_at)?,
            ],
        )
        .map_err(backend)?;
        let count_raw: i64 = tx
            .query_row("SELECT COUNT(*) FROM test_result_cache", [], |r| r.get(0))
            .map_err(backend)?;
        let count = usize::try_from(count_raw.max(0)).map_err(backend)?;
        if count > max_entries {
            let excess = to_sql_int((count - max_entries) as u64)?;
            tx.execute(
                "DELETE FROM test_result_cache WHERE cache_key IN (\
                    SELECT cache_key FROM test_result_cache \
                    ORDER BY last_used_at ASC, created_at ASC, cache_key ASC \
                    LIMIT ?1\
                )",
                params![excess],
            )
            .map_err(backend)?;
        }
        tx.commit().map_err(backend)?;
        Ok(())
    }

    /// Number of rows currently retained in `test_result_cache`.
    pub fn test_cache_len(&self) -> Result<usize, StoreError> {
        let count: i64 = self
            .read_conn()
            .query_row("SELECT COUNT(*) FROM test_result_cache", [], |r| r.get(0))
            .map_err(backend)?;
        usize::try_from(count.max(0)).map_err(backend)
    }
}

#[cfg(test)]
mod tests {
    use super::{CachedTestResult, MAX_TEST_CACHE_ENTRIES};
    use crate::SqliteStore;
    use sace_engine::ObjectStore;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn passing_entry(ts: u64, stdout: &str) -> CachedTestResult {
        CachedTestResult {
            exit_code: 0,
            stdout_tail: stdout.to_string(),
            stderr_tail: String::new(),
            duration_ms: 42,
            created_at: ts,
            last_used_at: ts,
        }
    }

    #[test]
    fn put_get_roundtrip_and_no_cached_failure_invariant() -> TestResult {
        let mut store = SqliteStore::open_in_memory(4)?;
        assert_eq!(store.get_cached_test_result("missing")?, None);

        let failed = CachedTestResult {
            exit_code: 1,
            stdout_tail: "failed".into(),
            stderr_tail: "boom".into(),
            duration_ms: 15,
            created_at: 100,
            last_used_at: 100,
        };
        assert!(store.put_cached_test_result("k_fail", &failed).is_err());
        assert_eq!(store.get_cached_test_result("k_fail")?, None);
        assert_eq!(store.test_cache_len()?, 0);

        let ok = passing_entry(100, "test result: ok");
        store.put_cached_test_result("k_ok", &ok)?;
        let hit = store
            .get_cached_test_result("k_ok")?
            .ok_or("expected cached pass")?;
        assert_eq!(hit.exit_code, 0);
        assert_eq!(hit.stdout_tail, "test result: ok");
        assert_eq!(hit.duration_ms, 42);
        assert_eq!(hit.created_at, 100);
        assert!(hit.last_used_at >= 100);
        Ok(())
    }

    #[test]
    fn lru_eviction_keeps_recently_read_entries_within_cap() -> TestResult {
        let store = SqliteStore::open_in_memory(4)?;
        store.put_cached_test_result_with_cap("k1", &passing_entry(10, "one"), 3)?;
        store.put_cached_test_result_with_cap("k2", &passing_entry(20, "two"), 3)?;
        store.put_cached_test_result_with_cap("k3", &passing_entry(30, "three"), 3)?;

        // Touch k1 so k2 becomes the oldest unused entry.
        assert!(store.get_cached_test_result("k1")?.is_some());
        store.put_cached_test_result_with_cap("k4", &passing_entry(40, "four"), 3)?;

        assert_eq!(store.test_cache_len()?, 3);
        assert!(store.get_cached_test_result("k1")?.is_some());
        assert_eq!(store.get_cached_test_result("k2")?, None);
        assert!(store.get_cached_test_result("k3")?.is_some());
        assert!(store.get_cached_test_result("k4")?.is_some());
        Ok(())
    }

    #[test]
    fn default_cap_enforces_max_test_cache_entries() -> TestResult {
        let mut store = SqliteStore::open_in_memory(4)?;
        for i in 0..(MAX_TEST_CACHE_ENTRIES + 8) {
            let key = format!("key_{i:04}");
            store.put_cached_test_result(&key, &passing_entry(i as u64 + 1, &key))?;
        }
        assert_eq!(store.test_cache_len()?, MAX_TEST_CACHE_ENTRIES);
        assert_eq!(store.get_cached_test_result("key_0000")?, None);
        assert_eq!(store.get_cached_test_result("key_0007")?, None);
        assert!(store.get_cached_test_result("key_0008")?.is_some());
        Ok(())
    }

    #[test]
    fn cache_persists_across_reopen() -> TestResult {
        let path =
            std::env::temp_dir().join(format!("sace-test-cache-reopen-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        {
            let mut store = SqliteStore::open(&path, 4)?;
            store.put_cached_test_result("persist_key", &passing_entry(500, "persisted"))?;
        }
        {
            let store = SqliteStore::open(&path, 4)?;
            let hit = store
                .get_cached_test_result("persist_key")?
                .ok_or("expected persisted entry")?;
            assert_eq!(hit.stdout_tail, "persisted");
        }
        for suffix in ["", "-wal", "-shm"] {
            let mut p = path.clone().into_os_string();
            p.push(suffix);
            let _ = std::fs::remove_file(p);
        }
        Ok(())
    }
}
