//! Dedicated sidecar `SQLite` WAL test result cache (`<repo>.test-cache.db`, #359;
//! Model `models/test_cache.qnt`, proofs `proofs/SACE/TestCache.lean`).
//!
//! Keeps all test-cache writes, LRU touches, zstd output tails, and eviction off the main
//! repository `SQLite` write lock so commits and test caching never contend, while enforcing:
//! - **`NoCachedFailure`:** `exit_code == 0` checked in Rust and via SQL `CHECK (exit_code = 0)`.
//! - **Byte-budgeted LRU + entry safety ceiling:** evicts oldest LRU rows atomically whenever
//!   `total_stored_bytes > max_bytes || count > max_entries`, and skips storing single entries
//!   larger than `max_bytes` so one huge output never thrashes the cache.
//! - **Freshness TTL:** expires untouched entries older than `ttl_ms` on lookup, write, and prune.
//! - **Debounced read-only hits:** skips `UPDATE last_used_at` when an entry was touched within
//!   `touch_debounce_ms` (or is already at the synthetic LRU head), keeping hot hits zero-write
//!   while still refreshing TTL past the debounce window.
//! - **Fail-open resilience:** a corrupt or unwritable sidecar degrades cleanly instead of
//!   failing `SqliteStore::open` or blocking test runs.

use crate::codec::{decode_blob, encode_blob};
use crate::durable_tx::{from_sql_int, to_sql_int};
use crate::{SqliteStore, backend};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use sace_engine::{
    EPOCH_MS_THRESHOLD, StoreError, TEST_CACHE_ROW_OVERHEAD_BYTES, TestCacheConfig,
    TestCacheExportEntry, TestCachePruneOptions, TestCachePruneReport, TestCacheStats,
    TestCacheStore, cached_test_raw_bytes, check_cacheable_test_result, is_cache_entry_expired,
};
use std::path::{Path, PathBuf};

pub use sace_engine::{CachedTestResult, MAX_TEST_CACHE_ENTRIES};

mod bundle;

#[cfg(test)]
use bundle::BundleHeader;
use bundle::{export_to_file, import_entries, import_from_file};

const SIDECAR_SCHEMA: &str = "\
PRAGMA busy_timeout = 2000;\
PRAGMA auto_vacuum = INCREMENTAL;\
PRAGMA journal_mode = WAL;\
PRAGMA synchronous = NORMAL;\
CREATE TABLE IF NOT EXISTS test_result_cache (\
    cache_key    TEXT PRIMARY KEY,\
    exit_code    INTEGER NOT NULL CHECK (exit_code = 0),\
    tails_blob   BLOB NOT NULL,\
    raw_bytes    INTEGER NOT NULL CHECK (raw_bytes >= 0),\
    stored_bytes INTEGER NOT NULL CHECK (stored_bytes >= 0),\
    duration_ms  INTEGER NOT NULL CHECK (duration_ms >= 0),\
    created_at   INTEGER NOT NULL,\
    last_used_at INTEGER NOT NULL\
);\
CREATE INDEX IF NOT EXISTS idx_test_result_cache_lru \
    ON test_result_cache(last_used_at, created_at, cache_key);";

#[derive(serde::Serialize, serde::Deserialize)]
struct CompressedTails {
    stdout_tail: String,
    stderr_tail: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InsertMode {
    Upsert,
    IgnoreExisting,
}

/// Derive the sibling sidecar path (`foo.sace.db` -> `foo.test-cache.db`).
#[must_use]
pub fn sidecar_path_for(main_db_path: &Path) -> PathBuf {
    let name = main_db_path.file_name().and_then(|n| n.to_str());
    if let Some(file_name) = name
        && let Some(stem) = file_name.strip_suffix(".sace.db")
    {
        return main_db_path.with_file_name(format!("{stem}.test-cache.db"));
    }
    let mut os = main_db_path.as_os_str().to_os_string();
    os.push(".test-cache.db");
    PathBuf::from(os)
}

/// Build a [`TestCacheConfig`] from optional free-disk bytes + `SACE_TEST_CACHE_*` env overrides.
#[must_use]
pub fn test_cache_config_from_env(free_bytes: Option<u64>) -> TestCacheConfig {
    let max_bytes = std::env::var("SACE_TEST_CACHE_MAX_BYTES").ok();
    let max_entries = std::env::var("SACE_TEST_CACHE_MAX_ENTRIES").ok();
    let ttl_secs = std::env::var("SACE_TEST_CACHE_TTL_SECS").ok();
    TestCacheConfig::with_overrides(
        free_bytes,
        max_bytes.as_deref(),
        max_entries.as_deref(),
        ttl_secs.as_deref(),
    )
}

fn sidecar_disk_bytes(path: &Path) -> u64 {
    ["", "-wal", "-shm"]
        .into_iter()
        .map(|suffix| {
            let mut os = path.as_os_str().to_os_string();
            os.push(suffix);
            std::fs::metadata(Path::new(&os)).map_or(0, |m| m.len())
        })
        .fold(0u64, u64::saturating_add)
}

fn insert_entry_in_tx(
    tx: &rusqlite::Transaction<'_>,
    cache_key: &str,
    entry: &CachedTestResult,
    cfg: TestCacheConfig,
    mode: InsertMode,
) -> Result<bool, StoreError> {
    check_cacheable_test_result(entry)?;
    if cfg.max_bytes == 0 || cfg.max_entries == 0 {
        return Ok(false);
    }
    let tails_blob = encode_blob(&CompressedTails {
        stdout_tail: entry.stdout_tail.clone(),
        stderr_tail: entry.stderr_tail.clone(),
    })?;
    let raw_bytes = cached_test_raw_bytes(cache_key, entry);
    let stored_bytes = u64::try_from(cache_key.len())
        .unwrap_or(u64::MAX)
        .saturating_add(u64::try_from(tails_blob.len()).unwrap_or(u64::MAX))
        .saturating_add(TEST_CACHE_ROW_OVERHEAD_BYTES);
    if stored_bytes > cfg.max_bytes {
        return Ok(false);
    }
    let sql = match mode {
        InsertMode::Upsert => {
            "INSERT INTO test_result_cache \
             (cache_key, exit_code, tails_blob, raw_bytes, stored_bytes, duration_ms, created_at, last_used_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) \
             ON CONFLICT(cache_key) DO UPDATE SET \
             exit_code = excluded.exit_code, \
             tails_blob = excluded.tails_blob, \
             raw_bytes = excluded.raw_bytes, \
             stored_bytes = excluded.stored_bytes, \
             duration_ms = excluded.duration_ms, \
             created_at = excluded.created_at, \
             last_used_at = excluded.last_used_at"
        }
        InsertMode::IgnoreExisting => {
            "INSERT OR IGNORE INTO test_result_cache \
             (cache_key, exit_code, tails_blob, raw_bytes, stored_bytes, duration_ms, created_at, last_used_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)"
        }
    };
    let changed = tx
        .execute(
            sql,
            params![
                cache_key,
                entry.exit_code,
                tails_blob,
                to_sql_int(raw_bytes)?,
                to_sql_int(stored_bytes)?,
                to_sql_int(entry.duration_ms)?,
                to_sql_int(entry.created_at)?,
                to_sql_int(entry.last_used_at)?,
            ],
        )
        .map_err(backend)?;
    Ok(changed > 0)
}

pub(crate) struct TestCacheSidecar {
    path: Option<PathBuf>,
    conn: Option<Connection>,
    config: TestCacheConfig,
}

impl TestCacheSidecar {
    pub(crate) fn open_in_memory(config: TestCacheConfig) -> Self {
        let conn = Connection::open_in_memory().ok().and_then(|c| {
            c.execute_batch(SIDECAR_SCHEMA).ok()?;
            Some(c)
        });
        Self {
            path: None,
            conn,
            config,
        }
    }

    pub(crate) fn open_file(
        main_db_path: &Path,
        main_conn: &Connection,
        config: TestCacheConfig,
    ) -> Self {
        let path = sidecar_path_for(main_db_path);
        let conn = Connection::open(&path).ok().and_then(|c| {
            c.execute_batch(SIDECAR_SCHEMA).ok()?;
            Some(c)
        });
        let mut sidecar = Self {
            path: Some(path),
            conn,
            config,
        };
        sidecar.migrate_legacy_rows(main_conn);
        sidecar
    }

    pub(crate) fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub(crate) const fn set_config(&mut self, config: TestCacheConfig) {
        self.config = config;
    }

    pub(crate) const fn config(&self) -> TestCacheConfig {
        self.config
    }

    /// Best-effort one-time migration of legacy rows from `<repo>.sace.db` into the sidecar DB.
    ///
    /// Runs atomically in a single `BEGIN IMMEDIATE` sidecar transaction ordered by
    /// `last_used_at ASC` using `INSERT OR IGNORE` so a retry never overwrites a fresher sidecar
    /// entry, and enforces byte/entry budgets without running TTL expiry against untrusted legacy
    /// timestamps.
    fn migrate_legacy_rows(&mut self, main_conn: &Connection) {
        if self.conn.is_none() || self.config.max_bytes == 0 || self.config.max_entries == 0 {
            return;
        }
        let Ok(mut stmt) = main_conn.prepare(
            "SELECT cache_key, exit_code, stdout_tail, stderr_tail, duration_ms, created_at, last_used_at \
             FROM test_result_cache WHERE exit_code = 0 \
             ORDER BY last_used_at ASC, created_at ASC, cache_key ASC",
        ) else {
            return;
        };
        let Ok(rows) = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i32>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, i64>(6)?,
            ))
        }) else {
            return;
        };
        let mut migrated = Vec::new();
        for (key, exit_code, stdout_tail, stderr_tail, duration_ms, created_at, last_used_at) in
            rows.flatten()
        {
            if let (Ok(d), Ok(c), Ok(u)) = (
                from_sql_int(duration_ms),
                from_sql_int(created_at),
                from_sql_int(last_used_at),
            ) {
                migrated.push((
                    key,
                    CachedTestResult {
                        exit_code,
                        stdout_tail,
                        stderr_tail,
                        duration_ms: d,
                        created_at: c,
                        last_used_at: u,
                    },
                ));
            }
        }
        drop(stmt);
        if migrated.is_empty() {
            return;
        }
        let cfg = self.config;
        let Some(conn) = self.conn.as_mut() else {
            return;
        };
        let Ok(tx) = conn.transaction_with_behavior(TransactionBehavior::Immediate) else {
            return;
        };
        for (key, entry) in &migrated {
            if insert_entry_in_tx(&tx, key, entry, cfg, InsertMode::IgnoreExisting).is_err() {
                return;
            }
        }
        let Ok(report) = evict_in_tx(&tx, 0, 0, cfg.max_bytes, cfg.max_entries) else {
            return;
        };
        if tx.commit().is_err() {
            return;
        }
        if report.evicted_lru > 0 {
            let _ = conn.execute_batch("PRAGMA incremental_vacuum(64);");
        }
        let _ = main_conn.execute("DELETE FROM test_result_cache", []);
    }

    fn get_at(&self, cache_key: &str, now_ms: u64) -> Result<Option<CachedTestResult>, StoreError> {
        let Some(conn) = self.conn.as_ref() else {
            return Ok(None);
        };
        let row: Option<(i32, Vec<u8>, i64, i64, i64)> = conn
            .query_row(
                "SELECT exit_code, tails_blob, duration_ms, created_at, last_used_at \
                 FROM test_result_cache WHERE cache_key = ?1",
                params![cache_key],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .optional()
            .map_err(backend)?;
        let Some((exit_code, tails_blob, duration_ms, created_at, last_used_at_raw)) = row else {
            return Ok(None);
        };
        if exit_code != 0 {
            return Ok(None);
        }
        let last_used_at = from_sql_int(last_used_at_raw)?;
        if now_ms > 0 && is_cache_entry_expired(last_used_at, now_ms, self.config.ttl_ms) {
            return Ok(None);
        }
        let Ok(tails) = decode_blob::<CompressedTails>(&tails_blob) else {
            return Ok(None);
        };
        let effective_used = maybe_touch_lru(
            conn,
            cache_key,
            last_used_at,
            now_ms,
            self.config.touch_debounce_ms,
        );
        Ok(Some(CachedTestResult {
            exit_code,
            stdout_tail: tails.stdout_tail,
            stderr_tail: tails.stderr_tail,
            duration_ms: from_sql_int(duration_ms)?,
            created_at: from_sql_int(created_at)?,
            last_used_at: effective_used,
        }))
    }

    fn put_with_config(
        &mut self,
        cache_key: &str,
        entry: &CachedTestResult,
        cfg: TestCacheConfig,
    ) -> Result<(), StoreError> {
        check_cacheable_test_result(entry)?;
        if cfg.max_bytes == 0 || cfg.max_entries == 0 {
            return Ok(());
        }
        let Some(conn) = self.conn.as_mut() else {
            return Ok(());
        };
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(backend)?;
        if !insert_entry_in_tx(&tx, cache_key, entry, cfg, InsertMode::Upsert)? {
            return Ok(());
        }
        let report = evict_in_tx(
            &tx,
            entry.last_used_at,
            cfg.ttl_ms,
            cfg.max_bytes,
            cfg.max_entries,
        )?;
        tx.commit().map_err(backend)?;
        if report.evicted_expired > 0 || report.evicted_lru > 0 {
            let _ = conn.execute_batch("PRAGMA incremental_vacuum(64);");
        }
        Ok(())
    }

    fn stats(&self) -> Result<TestCacheStats, StoreError> {
        let db_file_bytes = self.path.as_deref().map_or(0, sidecar_disk_bytes);
        let Some(conn) = self.conn.as_ref() else {
            return Ok(TestCacheStats {
                max_bytes: self.config.max_bytes,
                max_entries: self.config.max_entries,
                ttl_ms: self.config.ttl_ms,
                db_file_bytes,
                ..TestCacheStats::default()
            });
        };
        let (count, stored, raw, oldest, newest): (i64, i64, i64, Option<i64>, Option<i64>) = conn
            .query_row(
                "SELECT COUNT(*), COALESCE(SUM(stored_bytes), 0), COALESCE(SUM(raw_bytes), 0), \
                 MIN(last_used_at), MAX(last_used_at) FROM test_result_cache",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .map_err(backend)?;
        Ok(TestCacheStats {
            entries: usize::try_from(count).unwrap_or(0),
            stored_bytes: from_sql_int(stored)?,
            raw_bytes: from_sql_int(raw)?,
            max_bytes: self.config.max_bytes,
            max_entries: self.config.max_entries,
            ttl_ms: self.config.ttl_ms,
            oldest_used_at: oldest.map(from_sql_int).transpose()?,
            newest_used_at: newest.map(from_sql_int).transpose()?,
            db_file_bytes,
        })
    }

    fn clear(&mut self) -> Result<usize, StoreError> {
        let Some(conn) = self.conn.as_mut() else {
            return Ok(0);
        };
        let deleted = conn
            .execute("DELETE FROM test_result_cache", [])
            .map_err(backend)?;
        let _ = conn.execute_batch("PRAGMA incremental_vacuum;");
        Ok(deleted)
    }

    fn prune(
        &mut self,
        now_ms: u64,
        options: TestCachePruneOptions,
    ) -> Result<TestCachePruneReport, StoreError> {
        let Some(conn) = self.conn.as_mut() else {
            return Ok(TestCachePruneReport::default());
        };
        let ttl = options.max_age_ms.unwrap_or(self.config.ttl_ms);
        let budget = options.max_bytes.unwrap_or(self.config.max_bytes);
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(backend)?;
        let report = evict_in_tx(&tx, now_ms, ttl, budget, self.config.max_entries)?;
        tx.commit().map_err(backend)?;
        if report.evicted_expired > 0 || report.evicted_lru > 0 {
            let _ = conn.execute_batch("PRAGMA incremental_vacuum;");
        }
        Ok(report)
    }

    fn export_entries(&self) -> Result<Vec<TestCacheExportEntry>, StoreError> {
        let Some(conn) = self.conn.as_ref() else {
            return Ok(Vec::new());
        };
        let mut stmt = conn
            .prepare(
                "SELECT cache_key, exit_code, tails_blob, duration_ms, created_at, last_used_at \
                 FROM test_result_cache WHERE exit_code = 0 \
                 ORDER BY last_used_at ASC, created_at ASC, cache_key ASC",
            )
            .map_err(backend)?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i32>(1)?,
                    row.get::<_, Vec<u8>>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, i64>(5)?,
                ))
            })
            .map_err(backend)?;
        let mut out = Vec::new();
        for row in rows {
            let (cache_key, exit_code, tails_blob, duration_ms, created_at, last_used_at) =
                row.map_err(backend)?;
            let Ok(tails) = decode_blob::<CompressedTails>(&tails_blob) else {
                continue;
            };
            out.push(TestCacheExportEntry {
                cache_key,
                entry: CachedTestResult {
                    exit_code,
                    stdout_tail: tails.stdout_tail,
                    stderr_tail: tails.stderr_tail,
                    duration_ms: from_sql_int(duration_ms)?,
                    created_at: from_sql_int(created_at)?,
                    last_used_at: from_sql_int(last_used_at)?,
                },
            });
        }
        Ok(out)
    }
}

fn maybe_touch_lru(
    conn: &Connection,
    cache_key: &str,
    last_used_at: u64,
    now_ms: u64,
    debounce_ms: u64,
) -> u64 {
    let max_used: u64 = conn
        .query_row(
            "SELECT COALESCE(MAX(last_used_at), 0) FROM test_result_cache",
            [],
            |r| r.get::<_, i64>(0),
        )
        .ok()
        .and_then(|v| from_sql_int(v).ok())
        .unwrap_or(last_used_at);
    let target_touch = if now_ms >= EPOCH_MS_THRESHOLD {
        now_ms.max(max_used)
    } else {
        max_used.saturating_add(1).max(last_used_at)
    };
    let already_hot = if target_touch >= EPOCH_MS_THRESHOLD && last_used_at >= EPOCH_MS_THRESHOLD {
        target_touch.saturating_sub(last_used_at) < debounce_ms
    } else {
        last_used_at == max_used
    };
    if !already_hot && target_touch > last_used_at {
        if let Ok(touch_sql) = to_sql_int(target_touch) {
            let _ = conn.execute(
                "UPDATE test_result_cache SET last_used_at = ?2 WHERE cache_key = ?1",
                params![cache_key, touch_sql],
            );
        }
        target_touch
    } else {
        last_used_at
    }
}

fn evict_in_tx(
    tx: &rusqlite::Transaction<'_>,
    now_ms: u64,
    ttl_ms: u64,
    max_bytes: u64,
    max_entries: usize,
) -> Result<TestCachePruneReport, StoreError> {
    let mut evicted_expired = 0usize;
    let mut evicted_lru = 0usize;
    let mut freed_bytes = 0u64;

    if now_ms > 0 && ttl_ms > 0 && now_ms > ttl_ms {
        let cutoff_sql = to_sql_int(now_ms - ttl_ms)?;
        let (exp_count, exp_bytes): (i64, i64) = tx
            .query_row(
                "SELECT COUNT(*), COALESCE(SUM(stored_bytes), 0) \
                 FROM test_result_cache WHERE last_used_at < ?1",
                params![cutoff_sql],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(backend)?;
        if exp_count > 0 {
            tx.execute(
                "DELETE FROM test_result_cache WHERE last_used_at < ?1",
                params![cutoff_sql],
            )
            .map_err(backend)?;
            evicted_expired = usize::try_from(exp_count).unwrap_or(0);
            freed_bytes = freed_bytes.saturating_add(from_sql_int(exp_bytes)?);
        }
    }

    let (mut count, mut total_bytes) = query_totals(tx)?;
    while count > max_entries || total_bytes > max_bytes {
        let mut stmt = tx
            .prepare_cached(
                "SELECT cache_key, stored_bytes FROM test_result_cache \
                 ORDER BY last_used_at ASC, created_at ASC, cache_key ASC LIMIT 64",
            )
            .map_err(backend)?;
        let victims: Vec<(String, u64)> = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
            .map_err(backend)?
            .filter_map(Result::ok)
            .filter_map(|(k, b)| from_sql_int(b).ok().map(|u| (k, u)))
            .collect();
        drop(stmt);
        if victims.is_empty() {
            break;
        }
        for (key, bytes) in victims {
            if count <= max_entries && total_bytes <= max_bytes {
                break;
            }
            tx.execute(
                "DELETE FROM test_result_cache WHERE cache_key = ?1",
                params![key],
            )
            .map_err(backend)?;
            evicted_lru += 1;
            count = count.saturating_sub(1);
            total_bytes = total_bytes.saturating_sub(bytes);
            freed_bytes = freed_bytes.saturating_add(bytes);
        }
        (count, total_bytes) = query_totals(tx)?;
    }

    Ok(TestCachePruneReport {
        evicted_expired,
        evicted_lru,
        freed_bytes,
        remaining_entries: count,
        remaining_bytes: total_bytes,
    })
}

fn query_totals(tx: &rusqlite::Transaction<'_>) -> Result<(usize, u64), StoreError> {
    let (count_i64, total_i64): (i64, i64) = tx
        .query_row(
            "SELECT COUNT(*), COALESCE(SUM(stored_bytes), 0) FROM test_result_cache",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(backend)?;
    Ok((
        usize::try_from(count_i64).unwrap_or(0),
        from_sql_int(total_i64)?,
    ))
}

impl SqliteStore {
    /// Path to the dedicated sibling `<repo>.test-cache.db` file (`None` for in-memory stores).
    pub fn test_cache_path(&self) -> Option<PathBuf> {
        self.test_cache().path().map(Path::to_path_buf)
    }

    /// Number of passing test results currently retained in the sidecar cache.
    pub fn test_cache_len(&self) -> Result<usize, StoreError> {
        Ok(self.test_cache().stats()?.entries)
    }

    /// Update the live byte-budget, entry-ceiling, and freshness TTL policy for this store.
    pub fn set_test_cache_config(&self, config: TestCacheConfig) {
        self.test_cache().set_config(config);
    }

    /// Export all cached passing test entries to a portable zstd-compressed NDJSON bundle file.
    // @sace-calls export_to_file
    pub fn export_test_cache_file(&self, out_path: &Path) -> Result<(usize, u64), StoreError> {
        export_to_file(&self.test_cache(), out_path)
    }

    /// Import passing test entries from a portable zstd-compressed NDJSON bundle file.
    // @sace-calls import_from_file
    pub fn import_test_cache_file(&mut self, in_path: &Path) -> Result<usize, StoreError> {
        import_from_file(&mut self.test_cache(), in_path)
    }

    pub(crate) fn os_get_cached_test_result(
        &self,
        cache_key: &str,
    ) -> Result<Option<CachedTestResult>, StoreError> {
        self.os_get_cached_test_result_at(cache_key, 0)
    }

    pub(crate) fn os_get_cached_test_result_at(
        &self,
        cache_key: &str,
        now_ms: u64,
    ) -> Result<Option<CachedTestResult>, StoreError> {
        self.test_cache().get_at(cache_key, now_ms)
    }

    pub(crate) fn os_put_cached_test_result(
        &self,
        cache_key: &str,
        entry: &CachedTestResult,
    ) -> Result<(), StoreError> {
        let mut cache = self.test_cache();
        let cfg = cache.config();
        cache.put_with_config(cache_key, entry, cfg)
    }

    #[cfg(test)]
    pub(crate) fn put_cached_test_result_with_cap(
        &self,
        cache_key: &str,
        entry: &CachedTestResult,
        max_entries: usize,
    ) -> Result<(), StoreError> {
        let mut cache = self.test_cache();
        let mut cfg = cache.config();
        cfg.max_entries = max_entries;
        cache.put_with_config(cache_key, entry, cfg)
    }
}

impl TestCacheStore for SqliteStore {
    fn test_cache_stats(&self) -> Result<TestCacheStats, StoreError> {
        self.test_cache().stats()
    }

    fn clear_test_cache(&mut self) -> Result<usize, StoreError> {
        self.test_cache().clear()
    }

    fn prune_test_cache(
        &mut self,
        now_ms: u64,
        options: TestCachePruneOptions,
    ) -> Result<TestCachePruneReport, StoreError> {
        self.test_cache().prune(now_ms, options)
    }

    fn export_test_cache_entries(&self) -> Result<Vec<TestCacheExportEntry>, StoreError> {
        self.test_cache().export_entries()
    }

    // @sace-calls import_entries
    fn import_test_cache_entries(
        &mut self,
        entries: &[TestCacheExportEntry],
    ) -> Result<usize, StoreError> {
        import_entries(&mut self.test_cache(), entries)
    }
}

#[cfg(test)]
mod tests;
