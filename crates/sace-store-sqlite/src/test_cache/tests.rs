use super::*;
use sace_engine::{MemoryStore, ObjectStore, TestCachePruneOptions, TestCacheStore};
use std::fmt::Write as _;

const DAY_MS: u64 = 24 * 60 * 60 * 1_000;
const REAL_T0: u64 = 1_700_000_000_000;

fn passing_entry(ts: u64, out: &str) -> CachedTestResult {
    CachedTestResult {
        exit_code: 0,
        stdout_tail: out.to_owned(),
        stderr_tail: String::new(),
        duration_ms: 42,
        created_at: ts,
        last_used_at: ts,
    }
}

fn scratch_dir(tag: &str) -> Result<PathBuf, StoreError> {
    let unique = format!(
        "sace-test-cache-{tag}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    );
    let dir = std::env::temp_dir().join(unique);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(backend)?;
    Ok(dir)
}

#[test]
fn rejects_failed_runs_and_round_trips_compressed_passing_results() -> Result<(), StoreError> {
    let mut store = SqliteStore::open_in_memory(8)?;
    assert_eq!(store.get_cached_test_result("missing")?, None);

    let failed = CachedTestResult {
        exit_code: 101,
        stdout_tail: "FAILED".to_owned(),
        stderr_tail: "boom".to_owned(),
        duration_ms: 12,
        created_at: 1,
        last_used_at: 1,
    };
    assert!(store.put_cached_test_result("k_fail", &failed).is_err());
    assert_eq!(store.get_cached_test_result("k_fail")?, None);

    let big_out = "test result: ok. 54 passed; 0 failed\n".repeat(200);
    let ok = passing_entry(100, &big_out);
    store.put_cached_test_result("k_ok", &ok)?;
    let hit = store
        .get_cached_test_result("k_ok")?
        .expect("passing entry must hit");
    assert_eq!(hit.exit_code, 0);
    assert_eq!(hit.stdout_tail, big_out);
    assert_eq!(hit.duration_ms, 42);

    let stats = store.test_cache_stats()?;
    assert_eq!(stats.entries, 1);
    assert!(
        stats.stored_bytes < stats.raw_bytes / 4,
        "zstd should compress repetitive test output >4x: stored={} raw={}",
        stats.stored_bytes,
        stats.raw_bytes
    );
    Ok(())
}

#[test]
fn evicts_least_recently_used_entries_past_cap_and_byte_budget() -> Result<(), StoreError> {
    let mut store = SqliteStore::open_in_memory(8)?;
    store.put_cached_test_result_with_cap("k1", &passing_entry(10, "one"), 3)?;
    store.put_cached_test_result_with_cap("k2", &passing_entry(20, "two"), 3)?;
    store.put_cached_test_result_with_cap("k3", &passing_entry(30, "three"), 3)?;

    assert!(store.get_cached_test_result("k1")?.is_some());
    store.put_cached_test_result_with_cap("k4", &passing_entry(40, "four"), 3)?;

    assert!(store.get_cached_test_result("k1")?.is_some());
    assert_eq!(store.get_cached_test_result("k2")?, None);
    assert!(store.get_cached_test_result("k3")?.is_some());
    assert!(store.get_cached_test_result("k4")?.is_some());

    let stats = store.test_cache_stats()?;
    let per_entry = stats.stored_bytes / 3;
    store.set_test_cache_config(TestCacheConfig {
        max_bytes: per_entry * 2 + 20,
        max_entries: 100,
        ttl_ms: 0,
        touch_debounce_ms: 0,
    });
    let pruned = store.prune_test_cache(
        50,
        TestCachePruneOptions {
            max_age_ms: Some(0),
            max_bytes: None,
        },
    )?;
    assert!(pruned.evicted_lru >= 1);
    assert!(pruned.remaining_bytes <= per_entry * 2 + 20);

    let before = store.test_cache_stats()?.entries;
    let mut huge_out = String::with_capacity(5000 * 6);
    for i in 0..5000 {
        let _ = write!(huge_out, "u{i:04x}_");
    }
    let huge = passing_entry(60, &huge_out);
    store.put_cached_test_result("k_huge", &huge)?;
    assert_eq!(store.get_cached_test_result("k_huge")?, None);
    assert_eq!(store.test_cache_stats()?.entries, before);
    Ok(())
}

#[test]
fn enforces_ttl_expiry_on_lookup_and_prune() -> Result<(), StoreError> {
    let mut store = SqliteStore::open_in_memory(8)?;
    store.set_test_cache_config(TestCacheConfig {
        max_bytes: 1024 * 1024,
        max_entries: 100,
        ttl_ms: 1_000,
        touch_debounce_ms: 0,
    });
    store.put_cached_test_result("old", &passing_entry(10_000, "stale"))?;
    store.put_cached_test_result("fresh", &passing_entry(10_900, "fresh"))?;

    assert_eq!(store.get_cached_test_result_at("old", 11_500)?, None);
    assert!(store.get_cached_test_result_at("fresh", 11_500)?.is_some());

    let report = store.prune_test_cache(11_500, TestCachePruneOptions::default())?;
    assert_eq!(report.evicted_expired, 1);
    assert_eq!(report.remaining_entries, 1);
    Ok(())
}

#[test]
fn sidecar_enables_incremental_auto_vacuum_and_reports_wal_bytes() -> Result<(), StoreError> {
    let dir = scratch_dir("auto-vacuum")?;
    let main_db = dir.join("repo.sace.db");
    let mut store = SqliteStore::open(&main_db, 8)?;
    let sidecar_db = store.test_cache_path().expect("file store has sidecar");

    let verify_conn = Connection::open(&sidecar_db).map_err(backend)?;
    let mode: i64 = verify_conn
        .query_row("PRAGMA auto_vacuum;", [], |r| r.get(0))
        .map_err(backend)?;
    assert_eq!(
        mode, 2,
        "sidecar must enable PRAGMA auto_vacuum = INCREMENTAL (2)"
    );
    drop(verify_conn);

    store.put_cached_test_result("k_wal", &passing_entry(REAL_T0, &"ok\n".repeat(400)))?;
    let main_len = std::fs::metadata(&sidecar_db).map_or(0, |m| m.len());
    let stats = store.test_cache_stats()?;
    assert!(
        stats.db_file_bytes >= main_len && stats.db_file_bytes > 0,
        "db_file_bytes ({}) must include sidecar + wal/shm (main={main_len})",
        stats.db_file_bytes
    );

    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn hot_real_clock_entry_refreshes_ttl_past_debounce_even_when_sole_entry() -> Result<(), StoreError>
{
    let mut store = SqliteStore::open_in_memory(8)?;
    store.put_cached_test_result("k1", &passing_entry(REAL_T0, "hot-pass"))?;

    // Within 60s debounce: stays zero-write at REAL_T0.
    let within_debounce = store
        .get_cached_test_result_at("k1", REAL_T0 + 5_000)?
        .expect("must hit within debounce");
    assert_eq!(within_debounce.last_used_at, REAL_T0);

    // At day 10 (past 60s debounce), sole/max entry MUST still refresh last_used_at.
    let day10 = REAL_T0 + 10 * DAY_MS;
    let refreshed = store
        .get_cached_test_result_at("k1", day10)?
        .expect("must hit at day 10");
    assert_eq!(refreshed.last_used_at, day10);

    // At day 15 (15d after insert, 5d after day-10 hit), entry MUST STILL HIT (TTL is 14d).
    let day15 = REAL_T0 + 15 * DAY_MS;
    let still_alive = store.get_cached_test_result_at("k1", day15)?;
    assert!(
        still_alive.is_some(),
        "day-10 hit must refresh TTL so day-15 lookup still hits"
    );
    Ok(())
}

#[test]
fn import_is_atomic_counts_stored_entries_and_never_ttl_wipes_live_cache() -> Result<(), StoreError>
{
    let dir = scratch_dir("import-atomic")?;
    let main_db = dir.join("repo.sace.db");
    let mut store = SqliteStore::open(&main_db, 8)?;
    store.set_test_cache_config(TestCacheConfig {
        max_bytes: 1024 * 1024,
        max_entries: 100,
        ttl_ms: 14 * DAY_MS,
        touch_debounce_ms: 60_000,
    });

    // Seed 5 live entries at REAL_T0.
    for i in 0..5u64 {
        store.put_cached_test_result(
            &format!("live_{i}"),
            &passing_entry(REAL_T0 + i * 1_000, "live-ok"),
        )?;
    }

    // Importing an entry with a future timestamp (T + 30d) must NOT TTL-wipe the 5 live entries.
    let future_item = TestCacheExportEntry {
        cache_key: "future_key".to_owned(),
        entry: passing_entry(REAL_T0 + 30 * DAY_MS, "future-ok"),
    };
    assert_eq!(store.import_test_cache_entries(&[future_item])?, 1);
    for i in 0..5u64 {
        assert!(
            store
                .get_cached_test_result_at(&format!("live_{i}"), REAL_T0 + 5_000)?
                .is_some(),
            "live_{i} must not be TTL-wiped by untrusted future import timestamp"
        );
    }

    // Atomic rollback on bad entry #2 of 2 (entry #1 must NOT be committed).
    let mut bad = passing_entry(REAL_T0 + 2_000, "bad");
    bad.exit_code = 1;
    let mixed = vec![
        TestCacheExportEntry {
            cache_key: "atomic_entry_1".to_owned(),
            entry: passing_entry(REAL_T0 + 1_000, "good"),
        },
        TestCacheExportEntry {
            cache_key: "atomic_entry_2".to_owned(),
            entry: bad.clone(),
        },
    ];
    assert!(store.import_test_cache_entries(&mixed).is_err());
    assert_eq!(store.get_cached_test_result("atomic_entry_1")?, None);

    // Same atomic rollback via NDJSON file import.
    let bad_bundle = dir.join("bad-bundle.ndjson");
    let ndjson = format!(
        "{}\n{}\n{}\n",
        serde_json::to_string(&BundleHeader { version: 1 }).unwrap(),
        serde_json::to_string(&mixed[0]).unwrap(),
        serde_json::to_string(&mixed[1]).unwrap(),
    );
    std::fs::write(&bad_bundle, ndjson).map_err(backend)?;
    assert!(store.import_test_cache_file(&bad_bundle).is_err());
    assert_eq!(store.get_cached_test_result("atomic_entry_1")?, None);

    // MemoryStore must also roll back atomically and never TTL-wipe live entries.
    let mut mem = MemoryStore::new();
    for i in 0..5u64 {
        mem.put_cached_test_result(
            &format!("live_{i}"),
            &passing_entry(REAL_T0 + i * 1_000, "live-ok"),
        )?;
    }
    assert_eq!(
        mem.import_test_cache_entries(&[TestCacheExportEntry {
            cache_key: "future_key".to_owned(),
            entry: passing_entry(REAL_T0 + 30 * DAY_MS, "future-ok"),
        }])?,
        1
    );
    assert_eq!(mem.test_cache_stats()?.entries, 6);
    assert!(mem.import_test_cache_entries(&mixed).is_err());
    assert_eq!(mem.get_cached_test_result("atomic_entry_1")?, None);
    assert_eq!(mem.test_cache_stats()?.entries, 6);

    // Exact imported count excludes oversized entries and returns 0 when max_bytes == 0.
    let mut capped = SqliteStore::open_in_memory(8)?;
    capped.set_test_cache_config(TestCacheConfig {
        max_bytes: 256,
        max_entries: 100,
        ttl_ms: 0,
        touch_debounce_ms: 0,
    });
    let mut oversized_out = String::with_capacity(5000 * 6);
    for i in 0..5000 {
        let _ = write!(oversized_out, "x{i:04x}_");
    }
    let batch = vec![
        TestCacheExportEntry {
            cache_key: "small_ok".to_owned(),
            entry: passing_entry(REAL_T0, "ok"),
        },
        TestCacheExportEntry {
            cache_key: "too_big".to_owned(),
            entry: passing_entry(REAL_T0 + 1, &oversized_out),
        },
    ];
    assert_eq!(capped.import_test_cache_entries(&batch)?, 1);
    assert!(capped.get_cached_test_result("small_ok")?.is_some());
    assert_eq!(capped.get_cached_test_result("too_big")?, None);

    capped.set_test_cache_config(TestCacheConfig {
        max_bytes: 0,
        max_entries: 100,
        ttl_ms: 0,
        touch_debounce_ms: 0,
    });
    assert_eq!(capped.import_test_cache_entries(&batch[..1])?, 0);

    // Export to a path ending in `.tmp` round-trips cleanly and leaves no `.tmp.*` sibling behind.
    let tmp_named_bundle = dir.join("ci-cache.tmp");
    let (exported, bundle_bytes) = store.export_test_cache_file(&tmp_named_bundle)?;
    assert_eq!(exported, 6);
    assert!(bundle_bytes > 0);
    let leftovers: Vec<_> = std::fs::read_dir(&dir)
        .map_err(backend)?
        .filter_map(Result::ok)
        .filter(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            name.contains(".tmp.")
        })
        .collect();
    assert!(
        leftovers.is_empty(),
        "export must leave no temp files behind: {leftovers:?}"
    );
    let mut roundtrip = SqliteStore::open_in_memory(8)?;
    assert_eq!(roundtrip.import_test_cache_file(&tmp_named_bundle)?, 6);

    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn persists_in_dedicated_sidecar_migrates_legacy_and_round_trips_bundles() -> Result<(), StoreError>
{
    let dir = scratch_dir("sidecar")?;
    let main_db = dir.join("repo.sace.db");
    let sidecar_db = dir.join("repo.test-cache.db");
    let bundle_path = dir.join("cache.zst");

    {
        let mut store = SqliteStore::open(&main_db, 8)?;
        assert_eq!(
            store.test_cache_path().as_deref(),
            Some(sidecar_db.as_path())
        );
        // Pre-seed a fresher entry in the sidecar for `shared_k` to verify legacy migration uses
        // `INSERT OR IGNORE` and never overwrites a newer sidecar entry.
        store.put_cached_test_result("shared_k", &passing_entry(900, "fresher-sidecar"))?;
        store
            .conn()
            .execute(
                "INSERT INTO test_result_cache \
                 (cache_key, exit_code, stdout_tail, stderr_tail, duration_ms, created_at, last_used_at) \
                 VALUES (?1, 0, ?2, ?3, 15, 500, 500)",
                params!["legacy_k", "from-main", ""],
            )
            .map_err(backend)?;
        store
            .conn()
            .execute(
                "INSERT INTO test_result_cache \
                 (cache_key, exit_code, stdout_tail, stderr_tail, duration_ms, created_at, last_used_at) \
                 VALUES (?1, 0, ?2, ?3, 15, 400, 400)",
                params!["shared_k", "stale-legacy", ""],
            )
            .map_err(backend)?;
    }
    {
        let mut store = SqliteStore::open(&main_db, 8)?;
        let hit = store
            .get_cached_test_result("legacy_k")?
            .expect("legacy row must migrate into sidecar");
        assert_eq!(hit.stdout_tail, "from-main");
        let shared = store
            .get_cached_test_result("shared_k")?
            .expect("shared_k must remain in sidecar");
        assert_eq!(
            shared.stdout_tail, "fresher-sidecar",
            "legacy migration must use INSERT OR IGNORE and never overwrite fresher sidecar rows"
        );
        let legacy_remaining: i64 = store
            .conn()
            .query_row("SELECT COUNT(*) FROM test_result_cache", [], |r| r.get(0))
            .map_err(backend)?;
        assert_eq!(legacy_remaining, 0);
        assert!(sidecar_db.is_file());

        store.put_cached_test_result("new_k", &passing_entry(600, "sidecar-ok"))?;
        let (exported_count, bundle_bytes) = store.export_test_cache_file(&bundle_path)?;
        assert_eq!(exported_count, 3);
        assert!(bundle_bytes > 0);
    }

    let main_db_2 = dir.join("repo2.sace.db");
    let mut store2 = SqliteStore::open(&main_db_2, 8)?;
    let imported = store2.import_test_cache_file(&bundle_path)?;
    assert_eq!(imported, 3);
    assert_eq!(
        store2.get_cached_test_result("new_k")?.unwrap().stdout_tail,
        "sidecar-ok"
    );
    let cleared = store2.clear_test_cache()?;
    assert_eq!(cleared, 3);
    assert_eq!(store2.test_cache_stats()?.entries, 0);

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
