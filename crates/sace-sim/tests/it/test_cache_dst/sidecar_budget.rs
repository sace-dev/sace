//! Deterministic simulation tests for the dedicated test-cache sidecar DB,
//! byte-budgeted LRU eviction, freshness TTL & prune, portable bundle export/import,
//! and fail-open sidecar corruption recovery (#359).

use sace_engine::{
    CachedTestResult, EPOCH_MS_THRESHOLD, ObjectStore, TestCacheConfig, TestCacheExportEntry,
    TestCachePruneOptions, TestCacheStore,
};
use sace_host::ScratchDir;
use sace_sim::SplitMix64;
use sace_store_sqlite::SqliteStore;
use serde_json::json;
use std::collections::BTreeMap;
use std::fs;

const BASE_EPOCH_MS: u64 = EPOCH_MS_THRESHOLD + 1_000_000;

fn seeded_entry(rng: &mut SplitMix64, ts: u64, payload_len: usize) -> CachedTestResult {
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789-_";
    let mut stdout_tail = String::with_capacity(payload_len);
    for _ in 0..payload_len {
        let idx = usize::try_from(rng.next_u64() & 63).unwrap();
        stdout_tail.push(char::from(ALPHABET[idx]));
    }
    CachedTestResult {
        exit_code: 0,
        stdout_tail,
        stderr_tail: String::new(),
        duration_ms: 10 + (rng.next_u64() % 90),
        created_at: ts,
        last_used_at: ts,
    }
}

fn assert_hot_key_survives_lru(store: &mut SqliteStore, rng: &mut SplitMix64) {
    store.clear_test_cache().unwrap();
    store.set_test_cache_config(TestCacheConfig {
        max_bytes: 10_000,
        max_entries: 3,
        ttl_ms: 0,
        touch_debounce_ms: 5_000,
    });
    let t0 = BASE_EPOCH_MS + 10_000;
    for (key, dt) in [("hot", 0), ("cold_1", 1_000), ("cold_2", 2_000)] {
        let entry = seeded_entry(rng, t0 + dt, 80);
        store.put_cached_test_result(key, &entry).unwrap();
    }
    let debounced = store
        .get_cached_test_result_at("hot", t0 + 2_500)
        .unwrap()
        .unwrap();
    assert_eq!(debounced.last_used_at, t0);
    let touched = store
        .get_cached_test_result_at("hot", t0 + 8_000)
        .unwrap()
        .unwrap();
    assert_eq!(touched.last_used_at, t0 + 8_000);
    for (key, dt) in [("new_1", 9_000), ("new_2", 10_000)] {
        let entry = seeded_entry(rng, t0 + dt, 80);
        store.put_cached_test_result(key, &entry).unwrap();
    }
    assert!(
        store
            .get_cached_test_result_at("hot", t0 + 10_500)
            .unwrap()
            .is_some()
    );
    assert!(
        store
            .get_cached_test_result_at("cold_1", t0 + 10_500)
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .get_cached_test_result_at("cold_2", t0 + 10_500)
            .unwrap()
            .is_none()
    );
    assert_eq!(store.test_cache_stats().unwrap().entries, 3);
}

#[test]
fn dst_sidecar_isolation_and_byte_budget_lru() {
    let scratch = ScratchDir::new("test-cache-lru").unwrap();
    for seed in 0..6u64 {
        let main_db = scratch.path().join(format!("repo_{seed}.sace.db"));
        let sidecar_db = scratch.path().join(format!("repo_{seed}.test-cache.db"));
        let mut store = SqliteStore::open(&main_db, 8).unwrap();
        assert_eq!(
            store.test_cache_path().as_deref(),
            Some(sidecar_db.as_path())
        );
        assert!(sidecar_db.is_file());

        let cfg = TestCacheConfig {
            max_bytes: 1_200,
            max_entries: 5,
            ttl_ms: 0,
            touch_debounce_ms: 5_000,
        };
        store.set_test_cache_config(cfg);

        let mut rng = SplitMix64::new(0x5ACE_0359 + seed);
        let mut now_ms = BASE_EPOCH_MS;
        let mut expected: BTreeMap<String, String> = BTreeMap::new();
        for step in 0..40u64 {
            now_ms += 1_000 + (rng.next_u64() % 4_000);
            match rng.next_u64() % 5 {
                0..=2 => {
                    let key = format!("k_{seed}_{}", rng.next_u64() % 12);
                    let len = 60 + usize::try_from(rng.next_u64() % 100).unwrap();
                    let entry = seeded_entry(&mut rng, now_ms, len);
                    expected.insert(key.clone(), entry.stdout_tail.clone());
                    store.put_cached_test_result(&key, &entry).unwrap();
                    let stats = store.test_cache_stats().unwrap();
                    assert!(
                        stats.stored_bytes <= cfg.max_bytes,
                        "seed={seed} step={step}"
                    );
                    assert!(stats.entries <= cfg.max_entries, "seed={seed} step={step}");
                }
                3 => {
                    let before = store.test_cache_stats().unwrap();
                    let huge = seeded_entry(&mut rng, now_ms, 3_000);
                    store.put_cached_test_result("k_oversized", &huge).unwrap();
                    let after = store.test_cache_stats().unwrap();
                    assert_eq!(
                        (after.entries, after.stored_bytes),
                        (before.entries, before.stored_bytes)
                    );
                    assert!(
                        store
                            .get_cached_test_result_at("k_oversized", now_ms)
                            .unwrap()
                            .is_none()
                    );
                }
                _ => {
                    let key = format!("k_{seed}_{}", rng.next_u64() % 12);
                    if let Some(hit) = store.get_cached_test_result_at(&key, now_ms).unwrap() {
                        assert_eq!(hit.exit_code, 0);
                        assert_eq!(
                            expected.get(&key).map(String::as_str),
                            Some(hit.stdout_tail.as_str())
                        );
                    }
                }
            }
        }
        assert_hot_key_survives_lru(&mut store, &mut rng);
    }
}

#[test]
fn dst_ttl_expiry_and_explicit_prune() {
    let scratch = ScratchDir::new("test-cache-ttl").unwrap();
    let mut store = SqliteStore::open(scratch.path().join("ttl.sace.db"), 8).unwrap();
    let mut rng = SplitMix64::new(0x0359_7711);
    store.set_test_cache_config(TestCacheConfig {
        max_bytes: 64 * 1024,
        max_entries: 64,
        ttl_ms: 10_000,
        touch_debounce_ms: 2_000,
    });

    for key in ["k_old", "k_boundary"] {
        let entry = seeded_entry(&mut rng, BASE_EPOCH_MS + 1_000, 100);
        store.put_cached_test_result(key, &entry).unwrap();
    }
    let hit_before = store
        .get_cached_test_result_at("k_old", BASE_EPOCH_MS + 2_000)
        .unwrap();
    assert_eq!(hit_before.unwrap().last_used_at, BASE_EPOCH_MS + 1_000);

    for (key, dt) in [("k_mid", 5_000), ("k_fresh", 9_000)] {
        let entry = seeded_entry(&mut rng, BASE_EPOCH_MS + dt, 100);
        store.put_cached_test_result(key, &entry).unwrap();
    }
    assert!(
        store
            .get_cached_test_result_at("k_boundary", BASE_EPOCH_MS + 11_000)
            .unwrap()
            .is_some()
    );
    assert_eq!(
        store
            .get_cached_test_result_at("k_old", BASE_EPOCH_MS + 11_001)
            .unwrap(),
        None
    );
    assert!(
        store
            .get_cached_test_result_at("k_mid", BASE_EPOCH_MS + 11_001)
            .unwrap()
            .is_some()
    );
    assert!(
        store
            .get_cached_test_result_at("k_fresh", BASE_EPOCH_MS + 11_001)
            .unwrap()
            .is_some()
    );

    let ttl_report = store
        .prune_test_cache(BASE_EPOCH_MS + 11_001, TestCachePruneOptions::default())
        .unwrap();
    assert_eq!(
        (
            ttl_report.evicted_expired,
            ttl_report.evicted_lru,
            ttl_report.remaining_entries
        ),
        (1, 0, 3)
    );
    assert!(ttl_report.freed_bytes > 0);

    let recent = seeded_entry(&mut rng, BASE_EPOCH_MS + 15_000, 100);
    store.put_cached_test_result("k_recent", &recent).unwrap();
    let age_report = store
        .prune_test_cache(
            BASE_EPOCH_MS + 16_000,
            TestCachePruneOptions {
                max_age_ms: Some(2_000),
                max_bytes: None,
            },
        )
        .unwrap();
    assert_eq!(
        (age_report.evicted_expired, age_report.remaining_entries),
        (3, 1)
    );
    assert!(
        store
            .get_cached_test_result_at("k_recent", BASE_EPOCH_MS + 16_000)
            .unwrap()
            .is_some()
    );

    for i in 0..5u64 {
        let entry = seeded_entry(&mut rng, BASE_EPOCH_MS + 17_000 + i * 1_000, 140);
        store
            .put_cached_test_result(&format!("b_{i}"), &entry)
            .unwrap();
    }
    assert!(store.test_cache_stats().unwrap().stored_bytes > 600);
    let byte_report = store
        .prune_test_cache(
            BASE_EPOCH_MS + 22_000,
            TestCachePruneOptions {
                max_age_ms: Some(0),
                max_bytes: Some(600),
            },
        )
        .unwrap();
    assert_eq!(byte_report.evicted_expired, 0);
    assert!(byte_report.evicted_lru > 0 && byte_report.freed_bytes > 0);
    assert!(byte_report.remaining_bytes <= 600);
    assert_eq!(
        store.test_cache_stats().unwrap().stored_bytes,
        byte_report.remaining_bytes
    );
    assert!(
        store
            .get_cached_test_result_at("b_4", BASE_EPOCH_MS + 22_000)
            .unwrap()
            .is_some()
    );
    assert_eq!(
        store
            .get_cached_test_result_at("k_recent", BASE_EPOCH_MS + 22_000)
            .unwrap(),
        None
    );
}

#[test]
fn dst_portable_bundle_export_import_rejects_failures() {
    let scratch = ScratchDir::new("test-cache-bundle").unwrap();
    let mut rng = SplitMix64::new(0x0359_B0AD);
    let mut src_store = SqliteStore::open(scratch.path().join("src.sace.db"), 8).unwrap();

    let mut expected: BTreeMap<String, CachedTestResult> = BTreeMap::new();
    for i in 0..6u64 {
        let key = format!("bundle_k{i}");
        let entry = seeded_entry(&mut rng, BASE_EPOCH_MS + i * 1_000, 120);
        src_store.put_cached_test_result(&key, &entry).unwrap();
        expected.insert(key, entry);
    }

    let bundle_path = scratch.path().join("portable.zst");
    let (exported_count, bundle_bytes) = src_store.export_test_cache_file(&bundle_path).unwrap();
    assert_eq!(exported_count, expected.len());
    assert!(
        bundle_bytes > 0
            && fs::read(&bundle_path)
                .unwrap()
                .starts_with(&[0x28, 0xB5, 0x2F, 0xFD])
    );

    let mut full_store = SqliteStore::open(scratch.path().join("full.sace.db"), 8).unwrap();
    assert_eq!(
        full_store.import_test_cache_file(&bundle_path).unwrap(),
        expected.len()
    );
    assert_eq!(
        full_store.test_cache_stats().unwrap().entries,
        expected.len()
    );
    for (key, orig) in &expected {
        let got = full_store.get_cached_test_result(key).unwrap().unwrap();
        assert_eq!(
            (got.exit_code, got.stdout_tail, got.duration_ms),
            (0, orig.stdout_tail.clone(), orig.duration_ms)
        );
    }

    let mut tight_store = SqliteStore::open(scratch.path().join("tight.sace.db"), 8).unwrap();
    tight_store.set_test_cache_config(TestCacheConfig {
        max_bytes: 600,
        max_entries: 64,
        ttl_ms: 0,
        touch_debounce_ms: 0,
    });
    tight_store.import_test_cache_file(&bundle_path).unwrap();
    let tight_stats = tight_store.test_cache_stats().unwrap();
    assert!(tight_stats.stored_bytes <= 600);
    assert!(tight_stats.entries > 0 && tight_stats.entries < expected.len());

    let tampered_path = scratch.path().join("tampered.zst");
    let tampered_header = json!({"version": 1});
    let tampered_entry = json!({
        "cache_key": "tampered_fail_key",
        "entry": {
            "exit_code": 1,
            "stdout_tail": "partial",
            "stderr_tail": "assertion failed",
            "duration_ms": 42,
            "created_at": BASE_EPOCH_MS + 1_000,
            "last_used_at": BASE_EPOCH_MS + 1_000
        }
    });
    let tampered_ndjson = format!("{tampered_header}\n{tampered_entry}\n");
    fs::write(&tampered_path, tampered_ndjson.as_bytes()).unwrap();

    let mut reject_store = SqliteStore::open(scratch.path().join("reject.sace.db"), 8).unwrap();
    let err = reject_store
        .import_test_cache_file(&tampered_path)
        .unwrap_err();
    assert!(err.to_string().contains("non-zero exit_code"), "{err}");
    assert_eq!(
        reject_store
            .get_cached_test_result("tampered_fail_key")
            .unwrap(),
        None
    );
    assert_eq!(reject_store.test_cache_stats().unwrap().entries, 0);

    let mut failing_entry = seeded_entry(&mut rng, BASE_EPOCH_MS + 2_000, 64);
    failing_entry.exit_code = 2;
    let mixed = vec![
        TestCacheExportEntry {
            cache_key: "mixed_ok_key".into(),
            entry: seeded_entry(&mut rng, BASE_EPOCH_MS + 1_500, 64),
        },
        TestCacheExportEntry {
            cache_key: "mixed_fail_key".into(),
            entry: failing_entry,
        },
    ];
    assert!(reject_store.import_test_cache_entries(&mixed).is_err());
    assert_eq!(
        reject_store
            .get_cached_test_result("mixed_fail_key")
            .unwrap(),
        None
    );
}

#[test]
fn dst_sidecar_corruption_fails_open() {
    let scratch = ScratchDir::new("test-cache-corrupt").unwrap();
    let main_db = scratch.path().join("app.sace.db");
    let sidecar_db = scratch.path().join("app.test-cache.db");
    let mut rng = SplitMix64::new(0x0359_C0AA);

    let c1 = {
        let mut store = SqliteStore::open(&main_db, 8).unwrap();
        assert_eq!(
            store.test_cache_path().as_deref(),
            Some(sidecar_db.as_path())
        );
        let sym1 = super::make_py_symbol(
            "sym_app",
            "ctr_app",
            "app",
            "def app():\n    return 1\n",
            vec![],
        );
        let snap1 = super::build_snap(vec![("ctr_app", "src/app.py", sym1)]);
        let cid = super::commit_snapshot(&mut store, snap1, None, 1);
        let entry = seeded_entry(&mut rng, BASE_EPOCH_MS + 1_000, 80);
        store.put_cached_test_result("k_before", &entry).unwrap();
        assert!(store.get_cached_test_result("k_before").unwrap().is_some());
        cid
    };

    let _ = fs::remove_file(scratch.path().join("app.test-cache.db-wal"));
    let _ = fs::remove_file(scratch.path().join("app.test-cache.db-shm"));
    fs::write(&sidecar_db, b"NOT_A_SQLITE_DB_CORRUPT_GARBAGE!".repeat(128)).unwrap();

    let mut reopened = SqliteStore::open(&main_db, 8).unwrap();
    let (head_commit, head_snap) = reopened.head_snapshot("main").unwrap();
    assert_eq!(head_commit.commit_id, c1);
    assert!(head_snap.symbols.contains_key("sym_app"));

    let sym2 = super::make_py_symbol(
        "sym_app",
        "ctr_app",
        "app",
        "def app():\n    return 2\n",
        vec![],
    );
    let snap2 = super::build_snap(vec![("ctr_app", "src/app.py", sym2)]);
    let c2 = super::commit_snapshot(&mut reopened, snap2, Some(&c1), 2);
    let (new_commit, new_snap) = reopened.head_snapshot("main").unwrap();
    assert_eq!(new_commit.commit_id, c2);
    assert!(new_snap.symbols["sym_app"].body.contains("return 2"));

    assert_eq!(reopened.get_cached_test_result("k_before").unwrap(), None);
    assert_eq!(
        reopened
            .get_cached_test_result_at("k_before", BASE_EPOCH_MS + 9_000)
            .unwrap(),
        None
    );
    assert_eq!(reopened.test_cache_stats().unwrap().entries, 0);
    let after_entry = seeded_entry(&mut rng, BASE_EPOCH_MS + 9_000, 64);
    reopened
        .put_cached_test_result("k_after", &after_entry)
        .unwrap();
    assert_eq!(reopened.get_cached_test_result("k_after").unwrap(), None);

    let mut bad = seeded_entry(&mut rng, BASE_EPOCH_MS + 9_500, 32);
    bad.exit_code = 1;
    assert!(reopened.put_cached_test_result("k_bad", &bad).is_err());

    assert_eq!(reopened.clear_test_cache().unwrap(), 0);
    let report = reopened
        .prune_test_cache(BASE_EPOCH_MS + 10_000, TestCachePruneOptions::default())
        .unwrap();
    assert_eq!(report.remaining_entries, 0);
}
