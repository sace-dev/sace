use super::*;
use sace_engine::{CachedTestResult, ObjectStore, TestCacheConfig};
use std::fmt::Write as _;

fn make_entry(ts: u64, stdout: &str) -> CachedTestResult {
    CachedTestResult {
        exit_code: 0,
        stdout_tail: stdout.into(),
        stderr_tail: String::new(),
        duration_ms: 10,
        created_at: ts,
        last_used_at: ts,
    }
}

#[test]
fn cli_cache_round_trip_stats_prune_export_import_clear() -> Result<()> {
    let scratch = sace_host::ScratchDir::new("cli-cache")?;
    let source_db = scratch.path().join("repo-a.sace.db");
    let target_db = scratch.path().join("repo-b.sace.db");
    let bundle = scratch.path().join("cache-bundle.zst");

    let now_ms = sace_sgp::SystemClock.now_ms();
    {
        let mut store_a = SqliteStore::open(&source_db, 4)?;
        store_a.put_cached_test_result(
            "k-old",
            &make_entry(now_ms.saturating_sub(30 * 24 * 60 * 60 * 1_000), "old-pass"),
        )?;
        store_a.put_cached_test_result("k-fresh", &make_entry(now_ms, "fresh-pass"))?;
    }

    let source_db_arg = source_db.to_string_lossy().into_owned();
    let target_db_arg = target_db.to_string_lossy().into_owned();
    let bundle_arg = bundle.to_string_lossy().into_owned();

    run_blocking(
        scratch.path(),
        "stats",
        &["--db".into(), source_db_arg.clone(), "--json".into()],
    )?;
    run_blocking(
        scratch.path(),
        "prune",
        &[
            "--db".into(),
            source_db_arg.clone(),
            "--max-age".into(),
            "7d".into(),
            "--json".into(),
        ],
    )?;
    let store_a = SqliteStore::open(&source_db, 4)?;
    assert_eq!(store_a.test_cache_len()?, 1);
    assert!(store_a.get_cached_test_result("k-fresh")?.is_some());
    drop(store_a);

    run_blocking(
        scratch.path(),
        "export",
        &[bundle_arg.clone(), "--db".into(), source_db_arg.clone()],
    )?;
    run_blocking(
        scratch.path(),
        "import",
        &[bundle_arg, "--db".into(), target_db_arg.clone()],
    )?;
    let store_b = SqliteStore::open(&target_db, 4)?;
    assert_eq!(store_b.test_cache_len()?, 1);
    assert_eq!(
        store_b
            .get_cached_test_result("k-fresh")?
            .expect("imported key must exist")
            .stdout_tail,
        "fresh-pass",
    );
    drop(store_b);

    run_blocking(
        scratch.path(),
        "clear",
        &["--db".into(), target_db_arg, "--json".into()],
    )?;
    let store_b = SqliteStore::open(&target_db, 4)?;
    assert_eq!(store_b.test_cache_len()?, 0);
    Ok(())
}

#[test]
fn cli_cache_prune_respects_max_bytes_and_max_age_separately() -> Result<()> {
    let scratch = sace_host::ScratchDir::new("cli-cache-prune-flags")?;
    let now_ms = sace_sgp::SystemClock.now_ms();
    let hour_ms = 60 * 60 * 1_000;
    let min_ms = 60 * 1_000;
    let day_ms = 24 * hour_ms;

    // 1. `--max-bytes` alone evicts oldest by bytes and keeps recent entries.
    let bytes_db = scratch.path().join("bytes-only.sace.db");
    let per_entry_bytes = {
        let mut store = SqliteStore::open(&bytes_db, 4)?;
        let mut payload = String::with_capacity(120 * 5);
        for i in 0..120 {
            let _ = write!(payload, "b{i:03x}_");
        }
        store.put_cached_test_result("k-older", &make_entry(now_ms - 2_000, &payload))?;
        let one_size = store.test_cache_stats()?.stored_bytes;
        store.put_cached_test_result("k-newer", &make_entry(now_ms - 1_000, &payload))?;
        one_size
    };
    let bytes_db_arg = bytes_db.to_string_lossy().into_owned();
    run_blocking(
        scratch.path(),
        "prune",
        &[
            "--db".into(),
            bytes_db_arg,
            "--max-bytes".into(),
            (per_entry_bytes + 16).to_string(),
        ],
    )?;
    let store = SqliteStore::open(&bytes_db, 4)?;
    assert_eq!(store.test_cache_len()?, 1);
    assert_eq!(store.get_cached_test_result("k-older")?, None);
    assert!(store.get_cached_test_result("k-newer")?.is_some());
    drop(store);

    // 2. `--max-age 0` disables TTL expiry and does NOT wipe the cache.
    let no_ttl_db = scratch.path().join("no-ttl.sace.db");
    {
        let mut store = SqliteStore::open(&no_ttl_db, 4)?;
        store.set_test_cache_config(TestCacheConfig {
            ttl_ms: 0,
            ..TestCacheConfig::default()
        });
        store.put_cached_test_result(
            "k-30d",
            &make_entry(now_ms.saturating_sub(30 * day_ms), "old-kept"),
        )?;
        store.put_cached_test_result("k-now", &make_entry(now_ms, "fresh-kept"))?;
        assert_eq!(store.test_cache_len()?, 2);
    }
    let no_ttl_db_arg = no_ttl_db.to_string_lossy().into_owned();
    run_blocking(
        scratch.path(),
        "prune",
        &["--db".into(), no_ttl_db_arg, "--max-age".into(), "0".into()],
    )?;
    let store = SqliteStore::open(&no_ttl_db, 4)?;
    assert_eq!(
        store.test_cache_len()?,
        2,
        "--max-age 0 must disable TTL without wiping entries"
    );
    drop(store);

    // 3. `--max-age 1h` expires 2h-old entries and keeps 10m-old entries.
    let age_db = scratch.path().join("age-1h.sace.db");
    {
        let mut store = SqliteStore::open(&age_db, 4)?;
        store.put_cached_test_result(
            "k-2h",
            &make_entry(now_ms.saturating_sub(2 * hour_ms), "expired"),
        )?;
        store.put_cached_test_result(
            "k-10m",
            &make_entry(now_ms.saturating_sub(10 * min_ms), "alive"),
        )?;
    }
    let age_db_arg = age_db.to_string_lossy().into_owned();
    run_blocking(
        scratch.path(),
        "prune",
        &["--db".into(), age_db_arg, "--max-age".into(), "1h".into()],
    )?;
    let store = SqliteStore::open(&age_db, 4)?;
    assert_eq!(store.test_cache_len()?, 1);
    assert_eq!(store.get_cached_test_result("k-2h")?, None);
    assert!(store.get_cached_test_result("k-10m")?.is_some());
    Ok(())
}

#[test]
fn read_only_commands_reject_missing_explicit_db_without_creating_it() -> Result<()> {
    let scratch = sace_host::ScratchDir::new("cli-cache-missing-db")?;
    let missing_db = scratch.path().join("typo.sace.db");
    let missing_arg = missing_db.to_string_lossy().into_owned();
    let out_bundle = scratch.path().join("out.zst");
    let out_arg = out_bundle.to_string_lossy().into_owned();

    assert!(
        run_blocking(
            scratch.path(),
            "stats",
            &["--db".into(), missing_arg.clone()]
        )
        .is_err()
    );
    assert!(
        run_blocking(
            scratch.path(),
            "export",
            &[out_arg, "--db".into(), missing_arg],
        )
        .is_err()
    );
    assert!(!missing_db.exists());
    assert!(!sidecar_path_for(&missing_db).exists());
    Ok(())
}
