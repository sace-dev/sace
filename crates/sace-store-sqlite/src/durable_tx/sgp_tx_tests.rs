use super::{SgpTxRow, SgpTxState};
use crate::SqliteStore;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

/// Unique on-disk `SQLite` file (plus `-wal` / `-shm`), removed on drop.
struct TempDb(PathBuf);

impl TempDb {
    fn new(name: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        Self(std::env::temp_dir().join(format!(
            "sace-sgp-tx-{name}-{}-{seq}.db",
            std::process::id()
        )))
    }

    fn open(&self) -> SqliteStore {
        SqliteStore::open(&self.0, 4).unwrap()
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

fn row(id: u64, session: &str) -> SgpTxRow {
    SgpTxRow {
        engine_tx_id: id,
        agent_id: "agent".into(),
        session_id: session.into(),
        ref_name: "main".into(),
        base_snapshot_id: "snap-0".into(),
        durable_tx_id: format!("tx_{id}"),
        lease_ms: 1_000,
        state: SgpTxState::Open,
        staged_tx: b"{}".to_vec(),
        staged_version: 0,
        created_at_ms: 10,
        updated_at_ms: 10,
    }
}

#[test]
fn tx_id_sequence_starts_at_one_and_never_resets_across_reopen() {
    let db = TempDb::new("seq");
    let mut issued = Vec::new();
    for _crash in 0..4 {
        // Every reopen is a "restart": the counter must keep climbing (`tx 25` incident).
        let store = db.open();
        assert_eq!(
            store.peek_next_sgp_tx_id().unwrap(),
            issued.len() as u64 + 1
        );
        for _ in 0..3 {
            issued.push(store.allocate_sgp_tx_id().unwrap());
        }
    }
    let expected: Vec<u64> = (1..=12).collect();
    assert_eq!(issued, expected, "ids are 1, 2, 3, ... with no reuse");
}

#[test]
fn allocation_never_falls_below_an_existing_row() {
    let db = TempDb::new("floor");
    let store = db.open();
    // A row written by an older build that never bumped the counter.
    assert!(store.insert_sgp_tx(&row(41, "s1")).unwrap());
    assert_eq!(store.allocate_sgp_tx_id().unwrap(), 42);
    assert_eq!(store.allocate_sgp_tx_id().unwrap(), 43);
}

#[test]
fn binding_rows_survive_reopen_and_close_exactly_once() {
    let db = TempDb::new("rows");
    {
        let store = db.open();
        let id = store.allocate_sgp_tx_id().unwrap();
        assert!(store.insert_sgp_tx(&row(id, "s1")).unwrap());
        assert!(
            !store.insert_sgp_tx(&row(id, "s2")).unwrap(),
            "an id is bound to exactly one session"
        );
        assert!(
            store
                .save_sgp_tx_staged(id, "snap-1", b"{\"staged\":1}", 20)
                .unwrap()
        );
    }
    let store = db.open();
    let got = store.get_sgp_tx(1).unwrap().unwrap();
    assert_eq!(got.session_id, "s1");
    assert_eq!(got.base_snapshot_id, "snap-1");
    assert_eq!(got.staged_tx, b"{\"staged\":1}".to_vec());
    assert_eq!(got.staged_version, 1);
    assert_eq!(store.list_sgp_txs(Some(SgpTxState::Open)).unwrap().len(), 1);

    assert!(store.close_sgp_tx(1, SgpTxState::Committed, 30).unwrap());
    assert!(
        !store.close_sgp_tx(1, SgpTxState::Expired, 31).unwrap(),
        "terminal states are final"
    );
    assert!(
        !store.save_sgp_tx_staged(1, "snap-2", b"late", 32).unwrap(),
        "a closed tx never takes staged writes"
    );
    assert!(store.close_sgp_tx(1, SgpTxState::Open, 33).is_err());
    assert_eq!(
        store.get_sgp_tx(1).unwrap().unwrap().state,
        SgpTxState::Committed
    );
    assert!(
        store
            .list_sgp_txs(Some(SgpTxState::Open))
            .unwrap()
            .is_empty()
    );

    // Pruning drops the tombstone but never rewinds the counter.
    assert_eq!(store.prune_closed_sgp_txs(31).unwrap(), 1);
    assert!(store.get_sgp_tx(1).unwrap().is_none());
    assert_eq!(store.allocate_sgp_tx_id().unwrap(), 2);
}
