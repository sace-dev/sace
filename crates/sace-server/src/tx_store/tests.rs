use super::*;
use sace_engine::SimClock;
use sace_model::Snapshot;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicUsize;

const AGENT: &str = "vm-agent-0001";
const LEASE: u64 = 10_000;

/// Unique on-disk `SQLite` file (plus `-wal` / `-shm`), removed on drop.
struct TempDb(PathBuf);

impl TempDb {
    fn new(name: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        Self(std::env::temp_dir().join(format!(
            "sace-tx-store-{name}-{}-{seq}.db",
            std::process::id()
        )))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm"] {
            let mut p = self.0.clone().into_os_string();
            p.push(suffix);
            let _ = std::fs::remove_file(PathBuf::from(p));
        }
    }
}

/// Store one unreferenced (no ref points at it) snapshot, so only a pin keeps it alive.
fn seed_snapshot(db: &TempDb) -> String {
    let mut store = SqliteStore::open(db.path(), 4).unwrap();
    store
        .put_snapshot(Snapshot::from_maps(BTreeMap::new(), BTreeMap::new()))
        .unwrap()
}

fn open(db: &TempDb, clock: &Arc<SimClock>) -> DurableTxStore {
    let store = Arc::new(SqliteStore::open(db.path(), 4).unwrap());
    let clock: Arc<dyn Clock> = clock.clone();
    DurableTxStore::new(store, clock, LEASE)
}

fn active_pins(db: &TempDb) -> usize {
    SqliteStore::open(db.path(), 4).unwrap().stats().active_pins
}

#[test]
fn tx_survives_server_restart() {
    let db = TempDb::new("restart");
    let snap = seed_snapshot(&db);
    let clock = Arc::new(SimClock::new(1_000));
    let staged = serde_json::json!({ "writes": [{ "symbol_id": "sym_a", "body": "fn a() {}" }] });

    let meta = {
        let txs = open(&db, &clock);
        let meta = txs.begin_tx(AGENT, &snap, LEASE).unwrap();
        assert!(meta.tx_id.starts_with("tx_") && meta.tx_id.len() == 35);
        assert_eq!(meta.tx_version, 0);
        assert_eq!(meta.lease_expires_at_ms, 1_000 + LEASE);
        let saved = txs.save_staged(&meta.tx_id, 0, &staged).unwrap();
        assert_eq!(saved.tx_version, 1);
        meta
        // `txs` and its `SqliteStore` are dropped here: the "server" is gone.
    };

    clock.advance(LEASE / 2);
    let txs = open(&db, &clock);
    let loaded = txs.load_tx(&meta.tx_id, AGENT).unwrap();
    assert_eq!(loaded.meta.tx_version, 1);
    assert_eq!(loaded.meta.base_snapshot_id, snap);
    assert_eq!(loaded.staged, staged);
    // The lease, the CAS version and the pin all survived the restart.
    let renewed = txs.heartbeat(&meta.tx_id, AGENT, LEASE).unwrap();
    assert_eq!(renewed.lease_expires_at_ms, 1_000 + LEASE / 2 + LEASE);
    assert_eq!(renewed.tx_version, 1, "heartbeat must not bump tx_version");
    assert_eq!(active_pins(&db), 1);
    assert_eq!(txs.list_active(Some(AGENT)).unwrap().len(), 1);
}

#[test]
fn expired_lease_blocks_late_commit_before_reaper_runs() {
    let db = TempDb::new("expiry");
    let snap = seed_snapshot(&db);
    let clock = Arc::new(SimClock::new(5_000));
    let txs = open(&db, &clock);
    let meta = txs.begin_tx(AGENT, &snap, LEASE).unwrap();

    // One millisecond before expiry the tx is alive...
    clock.advance(LEASE - 1);
    txs.load_tx(&meta.tx_id, AGENT).unwrap();
    // ...and at `now == lease_expires_at_ms` it is dead (Model 17: `lease <= now`).
    clock.advance(1);
    let expired = |r: Result<DurableTxMeta, TxStoreError>| {
        assert!(
            matches!(r, Err(TxStoreError::LeaseExpired { lease_expires_at_ms, .. })
                if lease_expires_at_ms == 5_000 + LEASE),
            "expected LeaseExpired, got {r:?}"
        );
    };
    expired(txs.load_tx(&meta.tx_id, AGENT).map(|t| t.meta));
    expired(txs.save_staged(&meta.tx_id, 0, &serde_json::json!({ "late": true })));
    expired(txs.heartbeat(&meta.tx_id, AGENT, LEASE));
    assert_eq!(
        txs.load_tx(&meta.tx_id, AGENT).unwrap_err().http_status(),
        410
    );

    // The reaper has NOT run: the row is still there, yet nothing above revived or mutated it.
    let rows = txs.list_active(None).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].tx_version, 0);
    assert_eq!(rows[0].lease_expires_at_ms, 5_000 + LEASE);

    assert_eq!(txs.reap_expired().unwrap(), 1);
    assert!(matches!(
        txs.load_tx(&meta.tx_id, AGENT),
        Err(TxStoreError::NotFound(_))
    ));
}

#[test]
fn reaper_releases_pins_so_gc_reclaims_unpinned_snapshot() {
    let db = TempDb::new("gc");
    let snap = seed_snapshot(&db);
    let clock = Arc::new(SimClock::new(0));
    let txs = open(&db, &clock);
    let dead = txs.begin_tx("vm-dead", &snap, LEASE).unwrap();
    assert_eq!(active_pins(&db), 1);

    // While the lease lives, GC (on a second connection, as an offline sweeper) keeps it.
    {
        let mut gc = SqliteStore::open(db.path(), 4).unwrap();
        gc.gc_sweep();
        assert!(
            gc.has_snapshot(&snap),
            "pinned base snapshot must survive GC"
        );
    }

    // The VM dies: no heartbeat, the lease runs out, the reaper aborts it.
    clock.advance(LEASE);
    assert_eq!(txs.reap_expired().unwrap(), 1);
    assert_eq!(txs.reap_expired().unwrap(), 0, "reaping is idempotent");
    assert_eq!(
        active_pins(&db),
        0,
        "reaper must release every pin it reaps"
    );
    assert!(matches!(
        txs.abort_tx(&dead.tx_id, "vm-dead"),
        Err(TxStoreError::NotFound(_))
    ));

    let mut gc = SqliteStore::open(db.path(), 4).unwrap();
    assert!(gc.has_snapshot(&snap));
    assert!(gc.gc_sweep() >= 1);
    assert!(
        !gc.has_snapshot(&snap),
        "unpinned snapshot must be reclaimed"
    );
}

#[test]
fn reaper_keeps_live_txs_and_their_pins() {
    let db = TempDb::new("reap-mixed");
    let snap = seed_snapshot(&db);
    let clock = Arc::new(SimClock::new(0));
    let txs = open(&db, &clock);
    let short = txs.begin_tx("vm-a", &snap, 1_000).unwrap();
    let long = txs.begin_tx("vm-b", &snap, 50_000).unwrap();
    clock.advance(1_000);
    assert_eq!(txs.reap_expired().unwrap(), 1);
    assert!(matches!(
        txs.load_tx(&short.tx_id, "vm-a"),
        Err(TxStoreError::NotFound(_))
    ));
    txs.load_tx(&long.tx_id, "vm-b").unwrap();
    assert_eq!(active_pins(&db), 1);
    let mut gc = SqliteStore::open(db.path(), 4).unwrap();
    gc.gc_sweep();
    assert!(
        gc.has_snapshot(&snap),
        "live tx's pin must keep its snapshot"
    );
}

#[test]
fn cas_conflict_rejects_concurrent_mutation() {
    let db = TempDb::new("cas");
    let snap = seed_snapshot(&db);
    let clock = Arc::new(SimClock::new(0));
    let txs = open(&db, &clock);
    let meta = txs.begin_tx(AGENT, &snap, LEASE).unwrap();
    let tx = txs.load_tx(&meta.tx_id, AGENT).unwrap();

    // Two reconnecting clients both read version 0 and race to save.
    let first = serde_json::json!({ "writer": "first" });
    let second = serde_json::json!({ "writer": "second" });
    assert_eq!(
        txs.save_staged(&meta.tx_id, tx.meta.tx_version, &first)
            .unwrap()
            .tx_version,
        1
    );
    let err = txs
        .save_staged(&meta.tx_id, tx.meta.tx_version, &second)
        .unwrap_err();
    assert_eq!(
        err,
        TxStoreError::VersionConflict {
            tx_id: meta.tx_id.clone(),
            expected: 0,
            actual: 1
        }
    );
    assert_eq!(err.http_status(), 409);
    assert_eq!(txs.load_tx(&meta.tx_id, AGENT).unwrap().staged, first);
    // The loser re-reads and retries at the current version.
    assert_eq!(
        txs.save_staged(&meta.tx_id, 1, &second).unwrap().tx_version,
        2
    );
    assert!(matches!(
        txs.save_staged("tx_missing", 0, &second),
        Err(TxStoreError::NotFound(_))
    ));
}

#[test]
fn owner_checks_on_heartbeat_load_and_abort() {
    let db = TempDb::new("owner");
    let snap = seed_snapshot(&db);
    let clock = Arc::new(SimClock::new(0));
    let txs = open(&db, &clock);
    let meta = txs.begin_tx(AGENT, &snap, LEASE).unwrap();
    let wrong = |r: Result<DurableTxMeta, TxStoreError>| {
        assert!(matches!(r, Err(TxStoreError::WrongOwner(_))), "got {r:?}");
    };
    wrong(txs.heartbeat(&meta.tx_id, "intruder", LEASE));
    wrong(txs.load_tx(&meta.tx_id, "intruder").map(|t| t.meta));
    wrong(txs.abort_tx(&meta.tx_id, "intruder"));
    assert_eq!(active_pins(&db), 1, "a rejected abort must not unpin");

    let aborted = txs.abort_tx(&meta.tx_id, AGENT).unwrap();
    assert_eq!(aborted.tx_id, meta.tx_id);
    assert_eq!(active_pins(&db), 0);
    assert!(txs.list_active(None).unwrap().is_empty());
}

#[test]
fn finish_committed_tx_unpins_and_is_single_shot() {
    let db = TempDb::new("finish");
    let snap = seed_snapshot(&db);
    let clock = Arc::new(SimClock::new(0));
    let txs = open(&db, &clock);
    let meta = txs.begin_tx(AGENT, &snap, LEASE).unwrap();
    txs.finish_committed_tx(&meta.tx_id).unwrap();
    assert_eq!(active_pins(&db), 0);
    assert!(matches!(
        txs.finish_committed_tx(&meta.tx_id),
        Err(TxStoreError::NotFound(_))
    ));
}

#[test]
fn begin_tx_validates_inputs_and_mints_unique_ids() {
    let db = TempDb::new("begin");
    let snap = seed_snapshot(&db);
    let clock = Arc::new(SimClock::new(42));
    let txs = open(&db, &clock);
    assert_eq!(
        txs.begin_tx(AGENT, &snap, 0).unwrap_err(),
        TxStoreError::InvalidLease(0)
    );
    assert_eq!(
        txs.begin_tx(AGENT, &snap, MAX_LEASE_MS + 1).unwrap_err(),
        TxStoreError::InvalidLease(MAX_LEASE_MS + 1)
    );
    assert!(matches!(
        txs.begin_tx(AGENT, "no-such-snapshot", LEASE),
        Err(TxStoreError::SnapshotNotFound(_))
    ));
    assert_eq!(
        txs.begin_tx_default(AGENT, &snap)
            .unwrap()
            .lease_expires_at_ms,
        42 + LEASE
    );

    // Same agent, snapshot and millisecond, even across a restart that resets the nonce:
    // ids never collide and no live tx is overwritten.
    let a = txs.begin_tx(AGENT, &snap, LEASE).unwrap();
    let restarted = open(&db, &clock);
    let b = restarted.begin_tx(AGENT, &snap, LEASE).unwrap();
    assert_ne!(a.tx_id, b.tx_id);
    assert_eq!(restarted.list_active(Some(AGENT)).unwrap().len(), 3);
    assert_eq!(active_pins(&db), 3);
}

#[derive(Debug, PartialEq, Eq)]
enum HandlerError {
    Tx(TxStoreError),
    Boom,
}

impl From<TxStoreError> for HandlerError {
    fn from(e: TxStoreError) -> Self {
        Self::Tx(e)
    }
}

#[test]
fn idempotency_returns_cached_response_exactly_once() {
    let db = TempDb::new("idem");
    let clock = Arc::new(SimClock::new(100));
    let runs = AtomicUsize::new(0);
    let hash = hash_request("POST", "/v1/repos/r/txs/tx_1/commit", br#"{"message":"m"}"#);
    let handler = || -> Result<(u16, String), HandlerError> {
        let n = runs.fetch_add(1, Ordering::SeqCst);
        Ok((201, format!(r#"{{"commit_id":"c{n}"}}"#)))
    };

    let first = {
        let txs = open(&db, &clock);
        let first = txs.lookup_or_run(AGENT, "key-1", &hash, handler).unwrap();
        assert!(!first.replayed);
        assert_eq!(first.status_code, 201);
        let again = txs.lookup_or_run(AGENT, "key-1", &hash, handler).unwrap();
        assert!(again.replayed);
        assert_eq!(again.response_json, first.response_json);
        first
    };
    // Retried after a server restart: still the cached response, the handler never reruns.
    let txs = open(&db, &clock);
    let replay = txs.lookup_or_run(AGENT, "key-1", &hash, handler).unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.response_json, first.response_json);
    assert_eq!(
        txs.check_idempotency(AGENT, "key-1", &hash).unwrap(),
        Some(replay.clone())
    );
    assert_eq!(
        runs.load(Ordering::SeqCst),
        1,
        "handler must run exactly once"
    );

    // Same key, different request: rejected without running the handler.
    let other = hash_request("POST", "/v1/repos/r/txs/tx_2/commit", b"{}");
    assert_eq!(
        txs.lookup_or_run(AGENT, "key-1", &other, handler),
        Err(HandlerError::Tx(TxStoreError::IdempotencyKeyReused(
            "key-1".into()
        )))
    );
    // Keys are scoped per agent.
    assert!(
        !txs.lookup_or_run("vm-other", "key-1", &other, handler)
            .unwrap()
            .replayed
    );
    assert_eq!(runs.load(Ordering::SeqCst), 2);

    // A recorded response is first-writer-wins.
    let late = txs
        .store_idempotency(AGENT, "key-1", &hash, 500, r#"{"error":"late"}"#)
        .unwrap();
    assert!(late.replayed);
    assert_eq!(late.response_json, first.response_json);
}

#[test]
fn idempotency_failed_or_in_flight_requests() {
    let db = TempDb::new("idem-fail");
    let clock = Arc::new(SimClock::new(0));
    let txs = open(&db, &clock);
    let hash = hash_request("POST", "/x", b"");

    // A failing handler releases its reservation, so the retry runs.
    assert_eq!(
        txs.lookup_or_run(AGENT, "k", &hash, || Err::<(u16, String), _>(
            HandlerError::Boom
        )),
        Err(HandlerError::Boom)
    );
    assert_eq!(txs.check_idempotency(AGENT, "k", &hash).unwrap(), None);
    let ok = txs
        .lookup_or_run(AGENT, "k", &hash, || {
            Ok::<_, HandlerError>((200, "{}".to_string()))
        })
        .unwrap();
    assert!(!ok.replayed);

    // While the first request is still running, a duplicate gets 409 instead of a rerun.
    let nested = txs
        .lookup_or_run(AGENT, "k2", &hash, || {
            let dup = txs.lookup_or_run(AGENT, "k2", &hash, || {
                Ok::<_, HandlerError>((200, "dup".to_string()))
            });
            assert_eq!(
                dup,
                Err(HandlerError::Tx(TxStoreError::IdempotencyInFlight(
                    "k2".into()
                )))
            );
            Ok::<_, HandlerError>((202, "original".to_string()))
        })
        .unwrap();
    assert_eq!(nested.response_json, "original");
    assert_eq!(
        txs.store_idempotency(AGENT, "k3", &hash, 0, "{}"),
        Err(TxStoreError::InvalidStatus(0))
    );

    // Pruning drops old records so the key can be reused.
    clock.advance(10_000);
    assert_eq!(txs.prune_idempotency(5_000).unwrap(), 2);
    assert_eq!(txs.check_idempotency(AGENT, "k", &hash).unwrap(), None);
}

#[tokio::test]
async fn background_reaper_task_reaps_dead_vm_leases() {
    let db = TempDb::new("reaper-task");
    let snap = seed_snapshot(&db);
    let clock = Arc::new(SimClock::new(0));
    let txs = Arc::new(open(&db, &clock).with_idempotency_ttl(50));
    let metrics = Arc::new(ServerMetrics::new());
    let hash = hash_request("POST", "/x", b"");
    txs.store_idempotency("vm-dead", "old-key", &hash, 200, "{}")
        .unwrap();
    let dead = txs.begin_tx("vm-dead", &snap, 100).unwrap();
    let live = txs.begin_tx("vm-live", &snap, LEASE).unwrap();
    clock.advance(100);

    let handle = spawn_reaper_task(
        Arc::clone(&txs),
        Duration::from_millis(5),
        Arc::clone(&metrics),
    );
    let mut reaped = 0;
    for _ in 0..400 {
        reaped = metrics.leases_reaped_total.load(Ordering::Relaxed);
        if reaped >= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    handle.abort();
    assert_eq!(reaped, 1);
    assert!(matches!(
        txs.load_tx(&dead.tx_id, "vm-dead"),
        Err(TxStoreError::NotFound(_))
    ));
    txs.load_tx(&live.tx_id, "vm-live").unwrap();
    assert_eq!(active_pins(&db), 1);
    assert_eq!(
        txs.check_idempotency("vm-dead", "old-key", &hash).unwrap(),
        None,
        "reaper pass must prune idempotency records past the TTL"
    );
}
