//! Transactional `run_tests` gates of open SGP txs (`tx_test_gates`, Model `test_gate.qnt`).
//!
//! A queued (`queue_on_busy`) test registers a gate for its tx BEFORE it is acknowledged. While
//! the gate exists the tx may only commit onto exactly the snapshot its passing test ran against
//! (`tested_snapshot`); a server restart loses the in-memory test result but never the gate, so a
//! recovered tx fails closed until it is tested again. Closing the tx's `sgp_txs` row (commit,
//! abort, expiry) deletes the gate in the same `SQLite` transaction
//! ([`SqliteStore::close_sgp_tx`]), and [`SqliteStore::prune_orphan_tx_test_gates`] drops gates
//! whose tx can no longer commit.

use crate::durable_tx::{from_sql_int, to_sql_int};
use crate::{SqliteStore, backend};
use rusqlite::{OptionalExtension, params};
use sace_engine::StoreError;

/// What a commit of a tx may assume about its test gate ([`SqliteStore::check_tx_test_gate`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TestGateCheck {
    /// No gate: the tx never queued a test.
    Ungated,
    /// Gated, and the gate covers exactly the snapshot the commit would land on.
    Matches,
    /// Gated, but the commit's snapshot is not the one the gate was recorded for.
    Moved {
        /// The snapshot the gate requires.
        tested_snapshot: String,
    },
}

impl SqliteStore {
    /// Record (or move) `tx_id`'s gate to `tested_snapshot`. Idempotent.
    pub fn set_tx_test_gate(&self, tx_id: u64, tested_snapshot: &str) -> Result<(), StoreError> {
        self.set_scoped_tx_test_gate(tx_id, tested_snapshot, None)
    }

    /// Records the passing-test scope alongside the base. A missing scope requires exact head.
    pub fn set_scoped_tx_test_gate(
        &self,
        tx_id: u64,
        tested_snapshot: &str,
        tested_scope: Option<&str>,
    ) -> Result<(), StoreError> {
        self.conn()
            .execute(
                "INSERT INTO tx_test_gates(tx_id, tested_snapshot, tested_scope) VALUES (?1, ?2, ?3) \
                 ON CONFLICT(tx_id) DO UPDATE SET tested_snapshot = excluded.tested_snapshot, \
                 tested_scope = excluded.tested_scope",
                params![to_sql_int(tx_id)?, tested_snapshot, tested_scope],
            )
            .map_err(backend)?;
        Ok(())
    }

    /// The snapshot `tx_id`'s gate requires, `None` when the tx is ungated.
    pub fn get_tx_test_gate(&self, tx_id: u64) -> Result<Option<String>, StoreError> {
        Ok(self
            .get_scoped_tx_test_gate(tx_id)?
            .map(|(snapshot, _)| snapshot))
    }

    /// Reads both parts of a receipt in one `SQLite` view, including legacy exact-head gates.
    pub fn get_scoped_tx_test_gate(
        &self,
        tx_id: u64,
    ) -> Result<Option<(String, Option<String>)>, StoreError> {
        self.conn()
            .query_row(
                "SELECT tested_snapshot, tested_scope FROM tx_test_gates WHERE tx_id = ?1",
                params![to_sql_int(tx_id)?],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(backend)
    }

    /// Remove `tx_id`'s gate. `true` when one existed.
    pub fn clear_tx_test_gate(&self, tx_id: u64) -> Result<bool, StoreError> {
        let removed = self
            .conn()
            .execute(
                "DELETE FROM tx_test_gates WHERE tx_id = ?1",
                params![to_sql_int(tx_id)?],
            )
            .map_err(backend)?;
        Ok(removed == 1)
    }

    /// Compare `tx_id`'s gate with `snapshot`, the snapshot a commit would land on.
    pub fn check_tx_test_gate(
        &self,
        tx_id: u64,
        snapshot: &str,
    ) -> Result<TestGateCheck, StoreError> {
        Ok(match self.get_tx_test_gate(tx_id)? {
            None => TestGateCheck::Ungated,
            Some(tested) if tested == snapshot => TestGateCheck::Matches,
            Some(tested_snapshot) => TestGateCheck::Moved { tested_snapshot },
        })
    }

    /// Every gated tx id, ascending.
    pub fn list_tx_test_gates(&self) -> Result<Vec<u64>, StoreError> {
        let conn = self.conn();
        let mut stmt = conn
            .prepare("SELECT tx_id FROM tx_test_gates ORDER BY tx_id")
            .map_err(backend)?;
        let ids = stmt
            .query_map([], |row| row.get::<_, i64>(0))
            .map_err(backend)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(backend)?;
        ids.into_iter().map(from_sql_int).collect()
    }

    /// Delete gates whose tx can never commit again: no `sgp_txs` row in `open` / `committing`.
    /// Run it when no in-memory test state exists yet (repo open, crash recovery). Returns the
    /// number removed.
    pub fn prune_orphan_tx_test_gates(&self) -> Result<usize, StoreError> {
        self.conn()
            .execute(
                "DELETE FROM tx_test_gates WHERE tx_id NOT IN \
                 (SELECT engine_tx_id FROM sgp_txs WHERE state IN ('open', 'committing'))",
                [],
            )
            .map_err(backend)
    }
}

#[cfg(test)]
mod tests {
    use super::TestGateCheck;
    use crate::SqliteStore;
    use crate::durable_tx::{SgpTxRow, SgpTxState};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    struct TempDb(PathBuf);

    impl TempDb {
        fn new() -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            Self(
                std::env::temp_dir()
                    .join(format!("sace-tx-test-gate-{}-{seq}.db", std::process::id())),
            )
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            for suffix in ["", "-wal", "-shm"] {
                let mut path = self.0.clone().into_os_string();
                path.push(suffix);
                let _ = std::fs::remove_file(PathBuf::from(path));
            }
        }
    }

    fn row(id: u64) -> SgpTxRow {
        SgpTxRow {
            engine_tx_id: id,
            agent_id: "agent".into(),
            session_id: "session".into(),
            ref_name: "main".into(),
            base_snapshot_id: "snap-0".into(),
            durable_tx_id: format!("tx_{id}"),
            lease_ms: 1_000,
            state: SgpTxState::Open,
            staged_tx: b"{}".to_vec(),
            staged_version: 0,
            created_at_ms: 1,
            updated_at_ms: 1,
        }
    }

    #[test]
    fn gate_round_trips_and_checks_the_landing_snapshot() -> TestResult {
        let store = SqliteStore::open_in_memory(4)?;
        assert_eq!(store.get_tx_test_gate(7)?, None);
        assert_eq!(store.check_tx_test_gate(7, "a")?, TestGateCheck::Ungated);
        store.set_tx_test_gate(7, "a")?;
        store.set_tx_test_gate(7, "a")?;
        assert_eq!(store.get_tx_test_gate(7)?.as_deref(), Some("a"));
        assert_eq!(store.check_tx_test_gate(7, "a")?, TestGateCheck::Matches);
        assert_eq!(
            store.check_tx_test_gate(7, "b")?,
            TestGateCheck::Moved {
                tested_snapshot: "a".into()
            }
        );
        store.set_tx_test_gate(7, "b")?;
        assert_eq!(store.check_tx_test_gate(7, "b")?, TestGateCheck::Matches);
        assert_eq!(store.list_tx_test_gates()?, vec![7]);
        assert!(store.clear_tx_test_gate(7)?);
        assert!(!store.clear_tx_test_gate(7)?);
        assert_eq!(store.check_tx_test_gate(7, "b")?, TestGateCheck::Ungated);
        Ok(())
    }

    #[test]
    fn gate_survives_a_restart_and_closing_the_tx_clears_it_atomically() -> TestResult {
        let db = TempDb::new();
        {
            let store = SqliteStore::open(&db.0, 4)?;
            store.insert_sgp_tx(&row(3))?;
            store.insert_sgp_tx(&row(4))?;
            store.set_tx_test_gate(3, "base")?;
            store.set_tx_test_gate(4, "base")?;
        }
        let store = SqliteStore::open(&db.0, 4)?;
        assert_eq!(store.get_tx_test_gate(3)?.as_deref(), Some("base"));
        assert!(store.close_sgp_tx(3, SgpTxState::Committed, 2)?);
        assert_eq!(store.get_tx_test_gate(3)?, None);
        assert!(store.close_sgp_tx(4, SgpTxState::Aborted, 2)?);
        assert_eq!(store.get_tx_test_gate(4)?, None);
        Ok(())
    }

    #[test]
    fn pruning_keeps_only_gates_of_txs_that_can_still_commit() -> TestResult {
        let store = SqliteStore::open_in_memory(4)?;
        store.insert_sgp_tx(&row(1))?;
        store.insert_sgp_tx(&row(2))?;
        assert!(store.mark_sgp_tx_committing(2, 2)?);
        store.set_tx_test_gate(1, "s")?;
        store.set_tx_test_gate(2, "s")?;
        // No binding row at all: the tx died with its process.
        store.set_tx_test_gate(9, "s")?;
        assert_eq!(store.prune_orphan_tx_test_gates()?, 1);
        assert_eq!(store.list_tx_test_gates()?, vec![1, 2]);
        Ok(())
    }

    #[test]
    fn existing_v1_databases_gain_the_table_without_a_version_bump() -> TestResult {
        let db = TempDb::new();
        {
            let conn = rusqlite::Connection::open(&db.0)?;
            conn.execute_batch("PRAGMA user_version = 1;")?;
        }
        let store = SqliteStore::open(&db.0, 4)?;
        store.set_tx_test_gate(1, "s")?;
        let version: i64 = store
            .conn()
            .query_row("PRAGMA user_version", [], |r| r.get(0))?;
        assert_eq!(version, i64::from(crate::SCHEMA_VERSION));
        Ok(())
    }
}
