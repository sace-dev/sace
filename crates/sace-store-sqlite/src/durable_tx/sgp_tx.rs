//! Crash-durable SGP transaction ids, `(agent, session)` bindings and staged state (`sgp_txs`,
//! `sgp_tx_seq`).

use super::{ActiveTxRow, from_sql_int, select_active_tx, to_sql_int};
use crate::{SqliteStore, backend};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use sace_engine::StoreError;

/// Lifecycle of one issued SGP `tx_id` (`sgp_txs.state`). Only `Open` rows are hydrated after a
/// restart; every other state is a tombstone, so the id is never issued again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SgpTxState {
    Open,
    /// A commit is in flight. A crash in this state leaves the outcome unknown (the commit may
    /// or may not have landed), so recovery never re-opens the tx: at most one commit per tx.
    Committing,
    Committed,
    Aborted,
    /// The durable lease lapsed (or its row was reaped): every later call answers `410 Gone`.
    Expired,
}

impl SgpTxState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Committing => "committing",
            Self::Committed => "committed",
            Self::Aborted => "aborted",
            Self::Expired => "expired",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "open" => Some(Self::Open),
            "committing" => Some(Self::Committing),
            "committed" => Some(Self::Committed),
            "aborted" => Some(Self::Aborted),
            "expired" => Some(Self::Expired),
            _ => None,
        }
    }
}

/// One `sgp_txs` row: an issued SGP `tx_id` bound to the `(agent_id, session_id)` that opened
/// it, linked to its leased `active_txs` row (`durable_tx_id`), with the serialized staged tx.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SgpTxRow {
    pub engine_tx_id: u64,
    pub agent_id: String,
    pub session_id: String,
    pub ref_name: String,
    pub base_snapshot_id: String,
    pub durable_tx_id: String,
    pub lease_ms: u64,
    pub state: SgpTxState,
    /// Host-serialized staged transaction (opaque to the store).
    pub staged_tx: Vec<u8>,
    /// Bumped by every [`SqliteStore::save_sgp_tx_staged`].
    pub staged_version: u64,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

/// Outcome of [`SqliteStore::adopt_sgp_tx`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdoptSgpTxOutcome {
    /// Ownership was transferred atomically in both `sgp_txs` and `active_txs`.
    Adopted {
        previous_agent_id: String,
        previous_session_id: String,
        row: Box<SgpTxRow>,
        lease: Box<ActiveTxRow>,
    },
    /// No `sgp_txs` row exists for this id.
    NotFound,
    /// The `sgp_txs` row is currently `committing`.
    Busy,
    /// The `sgp_txs` row is already closed (`committed`, `aborted`, `expired`).
    Closed(SgpTxState),
    /// The linked `active_txs` lease is missing or expired (`lease_expires_at_ms <= now_ms`).
    LeaseExpired { lease_expires_at_ms: Option<u64> },
    /// The transaction still has an active lease held by another owner and `force` was `false`.
    ActiveLease {
        agent_id: String,
        session_id: String,
        lease_expires_at_ms: u64,
        remaining_ms: u64,
        idle_ms: u64,
    },
}

const SGP_TX_COLUMNS: &str = "engine_tx_id, agent_id, session_id, ref_name, base_snapshot_id, \
     durable_tx_id, lease_ms, state, staged_tx, staged_version, created_at_ms, updated_at_ms";

/// Raw `sgp_txs` row as `SQLite` returns it, converted by [`Self::decode`].
struct RawSgpTx {
    engine_tx_id: i64,
    agent_id: String,
    session_id: String,
    ref_name: String,
    base_snapshot_id: String,
    durable_tx_id: String,
    lease_ms: i64,
    state: String,
    staged_tx: Vec<u8>,
    staged_version: i64,
    created_at_ms: i64,
    updated_at_ms: i64,
}

impl RawSgpTx {
    fn from_row(r: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            engine_tx_id: r.get(0)?,
            agent_id: r.get(1)?,
            session_id: r.get(2)?,
            ref_name: r.get(3)?,
            base_snapshot_id: r.get(4)?,
            durable_tx_id: r.get(5)?,
            lease_ms: r.get(6)?,
            state: r.get(7)?,
            staged_tx: r.get(8)?,
            staged_version: r.get(9)?,
            created_at_ms: r.get(10)?,
            updated_at_ms: r.get(11)?,
        })
    }

    fn decode(self) -> Result<SgpTxRow, StoreError> {
        let state = SgpTxState::parse(&self.state).ok_or_else(|| {
            StoreError::Backend(format!(
                "sgp tx {} has unknown state `{}`",
                self.engine_tx_id, self.state
            ))
        })?;
        Ok(SgpTxRow {
            engine_tx_id: from_sql_int(self.engine_tx_id)?,
            agent_id: self.agent_id,
            session_id: self.session_id,
            ref_name: self.ref_name,
            base_snapshot_id: self.base_snapshot_id,
            durable_tx_id: self.durable_tx_id,
            lease_ms: from_sql_int(self.lease_ms)?,
            state,
            staged_tx: self.staged_tx,
            staged_version: from_sql_int(self.staged_version)?,
            created_at_ms: from_sql_int(self.created_at_ms)?,
            updated_at_ms: from_sql_int(self.updated_at_ms)?,
        })
    }
}

fn select_sgp_tx(conn: &Connection, engine_tx_id: u64) -> Result<Option<SgpTxRow>, StoreError> {
    conn.query_row(
        &format!("SELECT {SGP_TX_COLUMNS} FROM sgp_txs WHERE engine_tx_id = ?1"),
        params![to_sql_int(engine_tx_id)?],
        RawSgpTx::from_row,
    )
    .optional()
    .map_err(backend)?
    .map(RawSgpTx::decode)
    .transpose()
}

/// Crash-durable SGP transaction ids, `(agent, session)` bindings and staged state (Model 20,
/// `models/durable_tx_restart.qnt`; `proofs/SACE/DurableTxRestart.lean`).
///
/// `sgp_tx_seq` holds the ONE monotonic counter: [`Self::allocate_sgp_tx_id`] bumps it in an
/// IMMEDIATE transaction before an id is handed out, so no id is ever issued twice, across any
/// number of crashes (`invNoTxIdReuse`). `sgp_txs` rows are tombstoned (`state`), never deleted
/// while live, so a closed or expired id keeps answering as such after a restart.
impl SqliteStore {
    /// Allocate the next SGP `tx_id` (starting at 1) from the durable counter. The counter is
    /// committed before this returns; an id whose `begin_tx` then fails is simply never used.
    pub fn allocate_sgp_tx_id(&self) -> Result<u64, StoreError> {
        let mut conn = self.conn();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(backend)?;
        let stored: i64 = tx
            .query_row("SELECT next_tx_id FROM sgp_tx_seq WHERE id = 1", [], |r| {
                r.get(0)
            })
            .map_err(backend)?;
        // Defensive floor: never below an id some row already carries.
        let max_row: Option<i64> = tx
            .query_row("SELECT MAX(engine_tx_id) FROM sgp_txs", [], |r| r.get(0))
            .map_err(backend)?;
        let floor = max_row.map_or(1, |m| m.saturating_add(1));
        let id = from_sql_int(stored.max(floor).max(1))?;
        let next = id
            .checked_add(1)
            .ok_or_else(|| StoreError::Backend("SGP tx id sequence exhausted".into()))?;
        tx.execute(
            "UPDATE sgp_tx_seq SET next_tx_id = ?1 WHERE id = 1",
            params![to_sql_int(next)?],
        )
        .map_err(backend)?;
        tx.commit().map_err(backend)?;
        Ok(id)
    }

    /// The id [`Self::allocate_sgp_tx_id`] would hand out next (read-only).
    pub fn peek_next_sgp_tx_id(&self) -> Result<u64, StoreError> {
        let stored: i64 = self
            .conn()
            .query_row("SELECT next_tx_id FROM sgp_tx_seq WHERE id = 1", [], |r| {
                r.get(0)
            })
            .map_err(backend)?;
        from_sql_int(stored)
    }

    /// Insert the binding row of a freshly issued id. `false` (nothing changed) when the id
    /// already has a row: an id is bound to exactly one `(agent, session)` forever.
    pub fn insert_sgp_tx(&self, row: &SgpTxRow) -> Result<bool, StoreError> {
        let inserted = self
            .conn()
            .execute(
                &format!(
                    "INSERT OR IGNORE INTO sgp_txs({SGP_TX_COLUMNS}) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)"
                ),
                params![
                    to_sql_int(row.engine_tx_id)?,
                    row.agent_id,
                    row.session_id,
                    row.ref_name,
                    row.base_snapshot_id,
                    row.durable_tx_id,
                    to_sql_int(row.lease_ms)?,
                    row.state.as_str(),
                    row.staged_tx,
                    to_sql_int(row.staged_version)?,
                    to_sql_int(row.created_at_ms)?,
                    to_sql_int(row.updated_at_ms)?,
                ],
            )
            .map_err(backend)?;
        Ok(inserted == 1)
    }

    /// The binding row of `engine_tx_id` (any state).
    pub fn get_sgp_tx(&self, engine_tx_id: u64) -> Result<Option<SgpTxRow>, StoreError> {
        select_sgp_tx(&self.conn(), engine_tx_id)
    }

    /// The binding row linked to `durable_tx_id` (any state).
    pub fn get_sgp_tx_by_durable_id(
        &self,
        durable_tx_id: &str,
    ) -> Result<Option<SgpTxRow>, StoreError> {
        self.conn()
            .query_row(
                &format!("SELECT {SGP_TX_COLUMNS} FROM sgp_txs WHERE durable_tx_id = ?1"),
                params![durable_tx_id],
                RawSgpTx::from_row,
            )
            .optional()
            .map_err(backend)?
            .map(RawSgpTx::decode)
            .transpose()
    }

    /// Atomically transfer ownership of an `Open` `sgp_txs` row and its linked `active_txs`
    /// lease row to `(new_agent_id, new_session_id)`, persisting `staged_tx` and renewing the
    /// lease to `now_ms + row.lease_ms`.
    ///
    /// Refuses an actively leased transaction held by a different `(agent_id, session_id)`
    /// (`remaining_ms > row.lease_ms / 2`) unless `force` is `true`. Never revives an expired
    /// lease or interrupts a `Committing` transaction.
    pub fn adopt_sgp_tx(
        &self,
        engine_tx_id: u64,
        new_agent_id: &str,
        new_session_id: &str,
        staged_tx: &[u8],
        now_ms: u64,
        force: bool,
    ) -> Result<AdoptSgpTxOutcome, StoreError> {
        let mut conn = self.conn();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(backend)?;
        let Some(row) = select_sgp_tx(&tx, engine_tx_id)? else {
            return Ok(AdoptSgpTxOutcome::NotFound);
        };
        match row.state {
            SgpTxState::Open => {}
            SgpTxState::Committing => return Ok(AdoptSgpTxOutcome::Busy),
            closed => return Ok(AdoptSgpTxOutcome::Closed(closed)),
        }
        let Some(lease) = select_active_tx(&tx, &row.durable_tx_id)? else {
            return Ok(AdoptSgpTxOutcome::LeaseExpired {
                lease_expires_at_ms: None,
            });
        };
        if lease.lease_expires_at_ms <= now_ms {
            return Ok(AdoptSgpTxOutcome::LeaseExpired {
                lease_expires_at_ms: Some(lease.lease_expires_at_ms),
            });
        }
        let same_owner = row.agent_id == new_agent_id && row.session_id == new_session_id;
        let remaining_ms = lease.lease_expires_at_ms.saturating_sub(now_ms);
        if !same_owner && !force && remaining_ms > row.lease_ms / 2 {
            let last_activity = row.updated_at_ms.max(lease.updated_at_ms);
            return Ok(AdoptSgpTxOutcome::ActiveLease {
                agent_id: row.agent_id,
                session_id: row.session_id,
                lease_expires_at_ms: lease.lease_expires_at_ms,
                remaining_ms,
                idle_ms: now_ms.saturating_sub(last_activity),
            });
        }
        let new_deadline = now_ms
            .checked_add(row.lease_ms)
            .ok_or_else(|| StoreError::Backend("lease deadline overflow".into()))?;
        let now_sql = to_sql_int(now_ms)?;
        let deadline_sql = to_sql_int(new_deadline)?;
        let tx_id_sql = to_sql_int(engine_tx_id)?;
        let updated_sgp = tx
            .execute(
                "UPDATE sgp_txs SET agent_id = ?1, session_id = ?2, staged_tx = ?3, \
                 staged_version = staged_version + 1, updated_at_ms = ?4 \
                 WHERE engine_tx_id = ?5 AND state = 'open'",
                params![new_agent_id, new_session_id, staged_tx, now_sql, tx_id_sql],
            )
            .map_err(backend)?;
        if updated_sgp != 1 {
            return Ok(AdoptSgpTxOutcome::Busy);
        }
        let updated_lease = tx
            .execute(
                "UPDATE active_txs SET agent_id = ?1, lease_expires_at_ms = ?2, \
                 updated_at_ms = ?3 WHERE tx_id = ?4 AND lease_expires_at_ms > ?3",
                params![new_agent_id, deadline_sql, now_sql, &row.durable_tx_id],
            )
            .map_err(backend)?;
        if updated_lease != 1 {
            return Ok(AdoptSgpTxOutcome::LeaseExpired {
                lease_expires_at_ms: Some(lease.lease_expires_at_ms),
            });
        }
        let updated_row = select_sgp_tx(&tx, engine_tx_id)?
            .ok_or_else(|| StoreError::Backend(format!("sgp tx {engine_tx_id} vanished")))?;
        let updated_lease = select_active_tx(&tx, &row.durable_tx_id)?.ok_or_else(|| {
            StoreError::Backend(format!("active tx {} vanished", row.durable_tx_id))
        })?;
        tx.commit().map_err(backend)?;
        Ok(AdoptSgpTxOutcome::Adopted {
            previous_agent_id: row.agent_id,
            previous_session_id: row.session_id,
            row: Box::new(updated_row),
            lease: Box::new(updated_lease),
        })
    }

    /// Replace the staged tx (and its base) of an OPEN row and bump `staged_version`. `false`
    /// when the row is missing or no longer open (nothing is written then).
    pub fn save_sgp_tx_staged(
        &self,
        engine_tx_id: u64,
        base_snapshot_id: &str,
        staged_tx: &[u8],
        now_ms: u64,
    ) -> Result<bool, StoreError> {
        let changed = self
            .conn()
            .execute(
                "UPDATE sgp_txs SET staged_tx = ?1, base_snapshot_id = ?2, \
                 staged_version = staged_version + 1, updated_at_ms = ?3 \
                 WHERE engine_tx_id = ?4 AND state = 'open'",
                params![
                    staged_tx,
                    base_snapshot_id,
                    to_sql_int(now_ms)?,
                    to_sql_int(engine_tx_id)?
                ],
            )
            .map_err(backend)?;
        Ok(changed == 1)
    }

    /// `Open` -> `Committing` before a commit runs. `false` unless the row was open.
    pub fn mark_sgp_tx_committing(
        &self,
        engine_tx_id: u64,
        now_ms: u64,
    ) -> Result<bool, StoreError> {
        self.move_sgp_tx(engine_tx_id, "open", SgpTxState::Committing, now_ms)
    }

    /// `Committing` -> `Open` after a commit was refused (the tx stays open for a retry).
    pub fn reopen_sgp_tx(&self, engine_tx_id: u64, now_ms: u64) -> Result<bool, StoreError> {
        self.move_sgp_tx(engine_tx_id, "committing", SgpTxState::Open, now_ms)
    }

    fn move_sgp_tx(
        &self,
        engine_tx_id: u64,
        from: &str,
        to: SgpTxState,
        now_ms: u64,
    ) -> Result<bool, StoreError> {
        let changed = self
            .conn()
            .execute(
                "UPDATE sgp_txs SET state = ?1, updated_at_ms = ?2 \
                 WHERE engine_tx_id = ?3 AND state = ?4",
                params![
                    to.as_str(),
                    to_sql_int(now_ms)?,
                    to_sql_int(engine_tx_id)?,
                    from
                ],
            )
            .map_err(backend)?;
        Ok(changed == 1)
    }

    /// Close an `Open` or `Committing` row (`Committed` / `Aborted` / `Expired`). Terminal
    /// states are final: returns `false` (nothing changed) for a missing or closed row.
    pub fn close_sgp_tx(
        &self,
        engine_tx_id: u64,
        state: SgpTxState,
        now_ms: u64,
    ) -> Result<bool, StoreError> {
        if matches!(state, SgpTxState::Open | SgpTxState::Committing) {
            return Err(StoreError::Backend(
                "close_sgp_tx needs a terminal state".into(),
            ));
        }
        let mut conn = self.conn();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(backend)?;
        let changed = tx
            .execute(
                "UPDATE sgp_txs SET state = ?1, updated_at_ms = ?2 \
                 WHERE engine_tx_id = ?3 AND state IN ('open', 'committing')",
                params![
                    state.as_str(),
                    to_sql_int(now_ms)?,
                    to_sql_int(engine_tx_id)?
                ],
            )
            .map_err(backend)?;
        // A closed tx can never commit again: its test gate goes in the same transaction.
        tx.execute(
            "DELETE FROM tx_test_gates WHERE tx_id = ?1",
            params![to_sql_int(engine_tx_id)?],
        )
        .map_err(backend)?;
        tx.commit().map_err(backend)?;
        Ok(changed == 1)
    }

    /// Every row in `state` (all rows when `None`), oldest id first.
    pub fn list_sgp_txs(&self, state: Option<SgpTxState>) -> Result<Vec<SgpTxRow>, StoreError> {
        let conn = self.conn();
        let mut stmt = conn
            .prepare(&format!(
                "SELECT {SGP_TX_COLUMNS} FROM sgp_txs \
                 WHERE ?1 IS NULL OR state = ?1 ORDER BY engine_tx_id"
            ))
            .map_err(backend)?;
        let raw = stmt
            .query_map(params![state.map(SgpTxState::as_str)], RawSgpTx::from_row)
            .map_err(backend)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(backend)?;
        raw.into_iter().map(RawSgpTx::decode).collect()
    }

    /// Delete tombstones (non-open rows) last updated before `older_than_ms`. The counter is
    /// untouched, so a pruned id is still never reissued. Returns the number removed.
    pub fn prune_closed_sgp_txs(&self, older_than_ms: u64) -> Result<usize, StoreError> {
        self.conn()
            .execute(
                "DELETE FROM sgp_txs WHERE state NOT IN ('open', 'committing') \
                 AND updated_at_ms < ?1",
                params![to_sql_int(older_than_ms)?],
            )
            .map_err(backend)
    }
}
