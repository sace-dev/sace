//! Durable lease-backed transaction rows (`active_txs`) and the HTTP idempotency cache
//! (`idempotency_keys`) backing `sace-server`'s `DurableTxStore`.
//!
//! Lease boundary, used by EVERY query below: a tx is alive iff `lease_expires_at_ms > now_ms`
//! and reapable iff `lease_expires_at_ms <= now_ms`.
//!
//! Pin ownership: every `active_txs` row owns exactly one GC pin
//! `gc_pins(pin_id = tx_id, snapshot_id = base_snapshot_id)`. The row and its pin are inserted,
//! moved and deleted in ONE `SQLite` transaction, so a crash can never leave a live tx unpinned
//! (GC safety, `models/gc.qnt`) nor a deleted / reaped tx still pinned (no leaked pins).

mod sgp_tx;

#[cfg(test)]
mod sgp_tx_tests;

pub use sgp_tx::{AdoptSgpTxOutcome, SgpTxRow, SgpTxState};

use crate::{SqliteStore, backend};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use sace_engine::StoreError;

/// `idempotency_keys.status_code` of a reservation whose request is still running. Real HTTP
/// statuses are `100..=599`, so this marker can never collide with a recorded response.
pub const IDEMPOTENCY_PENDING_STATUS: u16 = 0;

/// One durable leased transaction row of `active_txs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveTxRow {
    pub tx_id: String,
    pub agent_id: String,
    pub base_snapshot_id: String,
    pub tx_version: u64,
    pub staged_json: Vec<u8>,
    pub lease_expires_at_ms: u64,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

/// A transaction removed by [`SqliteStore::reap_expired_txs`] (its GC pin is already released).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpiredTx {
    pub tx_id: String,
    pub agent_id: String,
    pub base_snapshot_id: String,
    pub lease_expires_at_ms: u64,
}

/// Outcome of [`SqliteStore::adopt_active_tx`] on a standalone `active_txs` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdoptActiveTxOutcome {
    /// Ownership was transferred and the lease was renewed.
    Adopted {
        previous_agent_id: String,
        row: Box<ActiveTxRow>,
    },
    NotFound,
    LeaseExpired {
        lease_expires_at_ms: u64,
    },
    ActiveLease {
        agent_id: String,
        lease_expires_at_ms: u64,
        remaining_ms: u64,
        idle_ms: u64,
    },
}

/// Result of a conditional (owner / version / lease checked) `active_txs` update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TxCasOutcome {
    /// The row was updated; carries the row as stored after the update.
    Updated(ActiveTxRow),
    NotFound,
    WrongOwner,
    /// `lease_expires_at_ms <= now_ms`: the lease is dead even if the reaper has not run yet.
    LeaseExpired {
        lease_expires_at_ms: u64,
    },
    VersionMismatch {
        actual: u64,
    },
}

/// One `idempotency_keys` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdempotencyRecord {
    pub agent_id: String,
    pub idem_key: String,
    pub request_hash: String,
    /// [`IDEMPOTENCY_PENDING_STATUS`] while the reserving request is still running.
    pub status_code: u16,
    pub response_json: String,
    pub created_at_ms: u64,
}

impl IdempotencyRecord {
    pub fn is_pending(&self) -> bool {
        self.status_code == IDEMPOTENCY_PENDING_STATUS
    }
}

/// Initialize the durable lease, idempotency, and SGP transaction tables.
pub(crate) fn init_schema(conn: &Connection) -> Result<(), StoreError> {
    conn.execute_batch(
        r"
        -- Durable lease-backed HTTP transactions (one GC pin per row, pin_id = tx_id)
        CREATE TABLE IF NOT EXISTS active_txs (
            tx_id               TEXT PRIMARY KEY,
            agent_id            TEXT NOT NULL,
            base_snapshot_id    TEXT NOT NULL,
            tx_version          INTEGER NOT NULL,
            staged_json         BLOB NOT NULL,
            lease_expires_at_ms INTEGER NOT NULL,
            created_at_ms       INTEGER NOT NULL,
            updated_at_ms       INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_active_txs_lease ON active_txs(lease_expires_at_ms);
        CREATE INDEX IF NOT EXISTS idx_active_txs_agent ON active_txs(agent_id);

        -- Exactly-once HTTP responses keyed by (agent, Idempotency-Key)
        CREATE TABLE IF NOT EXISTS idempotency_keys (
            agent_id      TEXT NOT NULL,
            idem_key      TEXT NOT NULL,
            request_hash  TEXT NOT NULL,
            status_code   INTEGER NOT NULL,
            response_json TEXT NOT NULL,
            created_at_ms INTEGER NOT NULL,
            PRIMARY KEY (agent_id, idem_key)
        ) WITHOUT ROWID;
        CREATE INDEX IF NOT EXISTS idx_idempotency_created ON idempotency_keys(created_at_ms);

        -- Crash-durable monotonic SGP `tx_id` sequence (ONE row; never reset, never decreases)
        CREATE TABLE IF NOT EXISTS sgp_tx_seq (
            id         INTEGER PRIMARY KEY CHECK (id = 1),
            next_tx_id INTEGER NOT NULL
        );
        INSERT OR IGNORE INTO sgp_tx_seq(id, next_tx_id) VALUES (1, 1);

        -- One row per issued SGP `tx_id`: its (agent, session) owner, the durable lease row it is
        -- linked to and the serialized staged tx (rows are tombstoned, never reused)
        CREATE TABLE IF NOT EXISTS sgp_txs (
            engine_tx_id     INTEGER PRIMARY KEY,
            agent_id         TEXT NOT NULL,
            session_id       TEXT NOT NULL,
            ref_name         TEXT NOT NULL,
            base_snapshot_id TEXT NOT NULL,
            durable_tx_id    TEXT NOT NULL,
            lease_ms         INTEGER NOT NULL,
            state            TEXT NOT NULL,
            staged_tx        BLOB NOT NULL,
            staged_version   INTEGER NOT NULL,
            created_at_ms    INTEGER NOT NULL,
            updated_at_ms    INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_sgp_txs_state ON sgp_txs(state, updated_at_ms);
        ",
    )
    .map_err(|e| StoreError::Backend(format!("durable tx schema init failed: {e}")))
}

pub(crate) fn to_sql_int(v: u64) -> Result<i64, StoreError> {
    i64::try_from(v).map_err(|_| StoreError::Backend(format!("value {v} exceeds SQLite INTEGER")))
}

pub(crate) fn from_sql_int(v: i64) -> Result<u64, StoreError> {
    u64::try_from(v).map_err(|_| StoreError::Backend(format!("negative stored value {v}")))
}

const ACTIVE_TX_COLUMNS: &str = "tx_id, agent_id, base_snapshot_id, tx_version, staged_json, \
     lease_expires_at_ms, created_at_ms, updated_at_ms";

/// Raw `active_txs` row as `SQLite` returns it (signed integers), converted by [`Self::decode`].
struct RawActiveTx {
    tx_id: String,
    agent_id: String,
    base_snapshot_id: String,
    tx_version: i64,
    staged_json: Vec<u8>,
    lease_expires_at_ms: i64,
    created_at_ms: i64,
    updated_at_ms: i64,
}

impl RawActiveTx {
    fn from_row(r: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            tx_id: r.get(0)?,
            agent_id: r.get(1)?,
            base_snapshot_id: r.get(2)?,
            tx_version: r.get(3)?,
            staged_json: r.get(4)?,
            lease_expires_at_ms: r.get(5)?,
            created_at_ms: r.get(6)?,
            updated_at_ms: r.get(7)?,
        })
    }

    fn decode(self) -> Result<ActiveTxRow, StoreError> {
        Ok(ActiveTxRow {
            tx_id: self.tx_id,
            agent_id: self.agent_id,
            base_snapshot_id: self.base_snapshot_id,
            tx_version: from_sql_int(self.tx_version)?,
            staged_json: self.staged_json,
            lease_expires_at_ms: from_sql_int(self.lease_expires_at_ms)?,
            created_at_ms: from_sql_int(self.created_at_ms)?,
            updated_at_ms: from_sql_int(self.updated_at_ms)?,
        })
    }
}

fn select_active_tx(conn: &Connection, tx_id: &str) -> Result<Option<ActiveTxRow>, StoreError> {
    conn.query_row(
        &format!("SELECT {ACTIVE_TX_COLUMNS} FROM active_txs WHERE tx_id = ?1"),
        params![tx_id],
        RawActiveTx::from_row,
    )
    .optional()
    .map_err(backend)?
    .map(RawActiveTx::decode)
    .transpose()
}

/// Explain why a conditional update matched no row. Order: missing, owner, lease, version.
fn classify_miss(
    conn: &Connection,
    tx_id: &str,
    agent_id: Option<&str>,
    now_ms: u64,
) -> Result<TxCasOutcome, StoreError> {
    let Some(row) = select_active_tx(conn, tx_id)? else {
        return Ok(TxCasOutcome::NotFound);
    };
    if agent_id.is_some_and(|a| a != row.agent_id) {
        return Ok(TxCasOutcome::WrongOwner);
    }
    if row.lease_expires_at_ms <= now_ms {
        return Ok(TxCasOutcome::LeaseExpired {
            lease_expires_at_ms: row.lease_expires_at_ms,
        });
    }
    // Owner and lease hold, so the version differed (or a writer on another connection changed
    // the row in between): report the version actually stored.
    Ok(TxCasOutcome::VersionMismatch {
        actual: row.tx_version,
    })
}

fn select_idempotency(
    conn: &Connection,
    agent_id: &str,
    idem_key: &str,
) -> Result<Option<IdempotencyRecord>, StoreError> {
    let raw = conn
        .query_row(
            "SELECT request_hash, status_code, response_json, created_at_ms \
             FROM idempotency_keys WHERE agent_id = ?1 AND idem_key = ?2",
            params![agent_id, idem_key],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            },
        )
        .optional()
        .map_err(backend)?;
    let Some((request_hash, status, response_json, created)) = raw else {
        return Ok(None);
    };
    let status_code = u16::try_from(status)
        .map_err(|_| StoreError::Backend(format!("stored status code {status} out of range")))?;
    Ok(Some(IdempotencyRecord {
        agent_id: agent_id.to_string(),
        idem_key: idem_key.to_string(),
        request_hash,
        status_code,
        response_json,
        created_at_ms: from_sql_int(created)?,
    }))
}

/// Durable lease-backed transaction & idempotency API. Every method takes `&self` (the store is
/// shared as `Arc<SqliteStore>` by the HTTP server) and runs under the writer connection lock.
impl SqliteStore {
    /// Insert a NEW tx row and its GC pin atomically. Returns `false` (and changes nothing) when
    /// `tx_id` already exists, so a hash collision can never overwrite a live transaction.
    pub fn insert_active_tx(&self, row: &ActiveTxRow) -> Result<bool, StoreError> {
        let mut conn = self.conn();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(backend)?;
        let inserted = tx
            .execute(
                &format!(
                    "INSERT OR IGNORE INTO active_txs({ACTIVE_TX_COLUMNS}) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)"
                ),
                params![
                    row.tx_id,
                    row.agent_id,
                    row.base_snapshot_id,
                    to_sql_int(row.tx_version)?,
                    row.staged_json,
                    to_sql_int(row.lease_expires_at_ms)?,
                    to_sql_int(row.created_at_ms)?,
                    to_sql_int(row.updated_at_ms)?,
                ],
            )
            .map_err(backend)?;
        if inserted == 0 {
            return Ok(false);
        }
        tx.execute(
            "INSERT OR IGNORE INTO gc_pins(pin_id, snapshot_id) VALUES (?1, ?2)",
            params![row.tx_id, row.base_snapshot_id],
        )
        .map_err(backend)?;
        tx.commit().map_err(backend)?;
        Ok(true)
    }

    /// Insert or fully replace a tx row (e.g. after a rebase moved `base_snapshot_id`). Its GC pin
    /// is moved to the new base in the same transaction (`narrow_pin` semantics).
    pub fn upsert_active_tx(&self, row: &ActiveTxRow) -> Result<(), StoreError> {
        let mut conn = self.conn();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(backend)?;
        tx.execute(
            &format!(
                "INSERT INTO active_txs({ACTIVE_TX_COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) \
                 ON CONFLICT(tx_id) DO UPDATE SET agent_id = excluded.agent_id, \
                 base_snapshot_id = excluded.base_snapshot_id, tx_version = excluded.tx_version, \
                 staged_json = excluded.staged_json, \
                 lease_expires_at_ms = excluded.lease_expires_at_ms, \
                 updated_at_ms = excluded.updated_at_ms"
            ),
            params![
                row.tx_id,
                row.agent_id,
                row.base_snapshot_id,
                to_sql_int(row.tx_version)?,
                row.staged_json,
                to_sql_int(row.lease_expires_at_ms)?,
                to_sql_int(row.created_at_ms)?,
                to_sql_int(row.updated_at_ms)?,
            ],
        )
        .map_err(backend)?;
        // Pin the new base BEFORE dropping the old one (one tx: never a moment unpinned).
        tx.execute(
            "INSERT OR IGNORE INTO gc_pins(pin_id, snapshot_id) VALUES (?1, ?2)",
            params![row.tx_id, row.base_snapshot_id],
        )
        .map_err(backend)?;
        let moved = tx
            .execute(
                "DELETE FROM gc_pins WHERE pin_id = ?1 AND snapshot_id != ?2",
                params![row.tx_id, row.base_snapshot_id],
            )
            .map_err(backend)?;
        if moved > 0 {
            SqliteStore::prune_pinned_indexes_in_tx(&tx)?;
        }
        tx.commit().map_err(backend)
    }

    /// Replace the staged payload iff the row exists, `tx_version == expected_version` AND the
    /// lease is alive (`lease_expires_at_ms > now_ms`); bumps `tx_version` by one.
    pub fn cas_update_active_tx(
        &self,
        tx_id: &str,
        expected_version: u64,
        staged_json: &[u8],
        now_ms: u64,
    ) -> Result<TxCasOutcome, StoreError> {
        let conn = self.conn();
        let now = to_sql_int(now_ms)?;
        let changed = conn
            .execute(
                "UPDATE active_txs SET staged_json = ?1, tx_version = tx_version + 1, \
                 updated_at_ms = ?2 \
                 WHERE tx_id = ?3 AND tx_version = ?4 AND lease_expires_at_ms > ?2",
                params![staged_json, now, tx_id, to_sql_int(expected_version)?],
            )
            .map_err(backend)?;
        if changed == 0 {
            return classify_miss(&conn, tx_id, None, now_ms);
        }
        match select_active_tx(&conn, tx_id)? {
            Some(row) => Ok(TxCasOutcome::Updated(row)),
            None => Ok(TxCasOutcome::NotFound),
        }
    }

    /// Heartbeat (`renew` of Model 17, `proofs/SACE/NetworkTxServer.lean`): set an ALIVE lease
    /// owned by `agent_id` to `new_expires_at_ms`. Does NOT bump `tx_version` and never revives
    /// an expired lease (`lease_expires_at_ms <= now_ms` rows are left untouched).
    pub fn extend_active_tx_lease(
        &self,
        tx_id: &str,
        agent_id: &str,
        new_expires_at_ms: u64,
        now_ms: u64,
    ) -> Result<TxCasOutcome, StoreError> {
        let conn = self.conn();
        let now = to_sql_int(now_ms)?;
        let changed = conn
            .execute(
                "UPDATE active_txs SET lease_expires_at_ms = ?1, \
                 updated_at_ms = ?2 \
                 WHERE tx_id = ?3 AND agent_id = ?4 AND lease_expires_at_ms > ?2",
                params![to_sql_int(new_expires_at_ms)?, now, tx_id, agent_id],
            )
            .map_err(backend)?;
        if changed == 0 {
            return classify_miss(&conn, tx_id, Some(agent_id), now_ms);
        }
        match select_active_tx(&conn, tx_id)? {
            Some(row) => Ok(TxCasOutcome::Updated(row)),
            None => Ok(TxCasOutcome::NotFound),
        }
    }

    /// The tx row, alive or expired-but-not-yet-reaped (callers check the lease).
    pub fn get_active_tx(&self, tx_id: &str) -> Result<Option<ActiveTxRow>, StoreError> {
        select_active_tx(&self.conn(), tx_id)
    }

    /// Delete a tx row AND release its GC pin atomically. With `agent_id`, only that owner's row
    /// is deleted. Returns the deleted row (`None`: absent or owned by someone else).
    pub fn delete_active_tx(
        &self,
        tx_id: &str,
        agent_id: Option<&str>,
    ) -> Result<Option<ActiveTxRow>, StoreError> {
        let mut conn = self.conn();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(backend)?;
        let Some(row) = select_active_tx(&tx, tx_id)? else {
            return Ok(None);
        };
        if agent_id.is_some_and(|a| a != row.agent_id) {
            return Ok(None);
        }
        tx.execute("DELETE FROM active_txs WHERE tx_id = ?1", params![tx_id])
            .map_err(backend)?;
        tx.execute("DELETE FROM gc_pins WHERE pin_id = ?1", params![tx_id])
            .map_err(backend)?;
        // The read index kept only for this tx's pin goes with it (#284).
        SqliteStore::prune_pinned_indexes_in_tx(&tx)?;
        tx.commit().map_err(backend)?;
        Ok(Some(row))
    }

    /// Atomically delete every tx whose lease is dead (`lease_expires_at_ms <= now_ms`) AND
    /// release all of their GC pins, in one IMMEDIATE transaction.
    pub fn reap_expired_txs(&self, now_ms: u64) -> Result<Vec<ExpiredTx>, StoreError> {
        let now = to_sql_int(now_ms)?;
        let mut conn = self.conn();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(backend)?;
        let raw: Vec<(String, String, String, i64)> = {
            let mut stmt = tx
                .prepare(
                    "SELECT tx_id, agent_id, base_snapshot_id, lease_expires_at_ms \
                     FROM active_txs WHERE lease_expires_at_ms <= ?1 ORDER BY tx_id",
                )
                .map_err(backend)?;
            stmt.query_map(params![now], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .map_err(backend)?
            .collect::<rusqlite::Result<_>>()
            .map_err(backend)?
        };
        if raw.is_empty() {
            return Ok(Vec::new());
        }
        let mut expired = Vec::with_capacity(raw.len());
        for (tx_id, agent_id, base_snapshot_id, lease) in raw {
            tx.execute("DELETE FROM gc_pins WHERE pin_id = ?1", params![tx_id])
                .map_err(backend)?;
            expired.push(ExpiredTx {
                tx_id,
                agent_id,
                base_snapshot_id,
                lease_expires_at_ms: from_sql_int(lease)?,
            });
        }
        tx.execute(
            "DELETE FROM active_txs WHERE lease_expires_at_ms <= ?1",
            params![now],
        )
        .map_err(backend)?;
        // Read indexes kept only for the reaped pins go with them (#284).
        SqliteStore::prune_pinned_indexes_in_tx(&tx)?;
        tx.commit().map_err(backend)?;
        Ok(expired)
    }

    /// Transfer ownership of a live `active_txs` row to `new_agent_id` and renew its lease to
    /// `now_ms + lease_ms`. Refuses an active lease (`remaining > lease_ms / 2`) held by another
    /// agent unless `force` is `true`. Never revives an expired lease.
    pub fn adopt_active_tx(
        &self,
        tx_id: &str,
        new_agent_id: &str,
        lease_ms: u64,
        now_ms: u64,
        force: bool,
    ) -> Result<AdoptActiveTxOutcome, StoreError> {
        let mut conn = self.conn();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(backend)?;
        let Some(row) = select_active_tx(&tx, tx_id)? else {
            return Ok(AdoptActiveTxOutcome::NotFound);
        };
        if row.lease_expires_at_ms <= now_ms {
            return Ok(AdoptActiveTxOutcome::LeaseExpired {
                lease_expires_at_ms: row.lease_expires_at_ms,
            });
        }
        let remaining_ms = row.lease_expires_at_ms.saturating_sub(now_ms);
        if row.agent_id != new_agent_id && !force && remaining_ms > lease_ms / 2 {
            return Ok(AdoptActiveTxOutcome::ActiveLease {
                agent_id: row.agent_id,
                lease_expires_at_ms: row.lease_expires_at_ms,
                remaining_ms,
                idle_ms: now_ms.saturating_sub(row.updated_at_ms),
            });
        }
        let new_deadline = now_ms
            .checked_add(lease_ms)
            .ok_or_else(|| StoreError::Backend("lease deadline overflow".into()))?;
        let now_sql = to_sql_int(now_ms)?;
        let deadline_sql = to_sql_int(new_deadline)?;
        let changed = tx
            .execute(
                "UPDATE active_txs SET agent_id = ?1, lease_expires_at_ms = ?2, \
                 updated_at_ms = ?3 WHERE tx_id = ?4 AND lease_expires_at_ms > ?3",
                params![new_agent_id, deadline_sql, now_sql, tx_id],
            )
            .map_err(backend)?;
        if changed != 1 {
            return Ok(AdoptActiveTxOutcome::LeaseExpired {
                lease_expires_at_ms: row.lease_expires_at_ms,
            });
        }
        let updated = select_active_tx(&tx, tx_id)?
            .ok_or_else(|| StoreError::Backend(format!("active tx {tx_id} vanished")))?;
        tx.commit().map_err(backend)?;
        Ok(AdoptActiveTxOutcome::Adopted {
            previous_agent_id: row.agent_id,
            row: Box::new(updated),
        })
    }

    /// Every tx row (optionally one agent's), oldest first.
    pub fn list_active_txs(&self, agent_id: Option<&str>) -> Result<Vec<ActiveTxRow>, StoreError> {
        let conn = self.conn();
        let mut stmt = conn
            .prepare(&format!(
                "SELECT {ACTIVE_TX_COLUMNS} FROM active_txs \
                 WHERE ?1 IS NULL OR agent_id = ?1 ORDER BY created_at_ms, tx_id"
            ))
            .map_err(backend)?;
        let raw = stmt
            .query_map(params![agent_id], RawActiveTx::from_row)
            .map_err(backend)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(backend)?;
        raw.into_iter().map(RawActiveTx::decode).collect()
    }

    /// The stored idempotency record (final or pending) for `(agent_id, idem_key)`.
    pub fn check_idempotency(
        &self,
        agent_id: &str,
        idem_key: &str,
    ) -> Result<Option<IdempotencyRecord>, StoreError> {
        select_idempotency(&self.conn(), agent_id, idem_key)
    }

    /// Claim `(agent_id, idem_key)` with a pending marker. `Ok(None)`: the caller now owns the
    /// key and must [`Self::record_idempotency`] or [`Self::release_idempotency`]. `Ok(Some(r))`:
    /// someone already holds it (pending or final) and `r` is their record.
    pub fn reserve_idempotency(
        &self,
        agent_id: &str,
        idem_key: &str,
        request_hash: &str,
        now_ms: u64,
    ) -> Result<Option<IdempotencyRecord>, StoreError> {
        let conn = self.conn();
        let inserted = conn
            .execute(
                "INSERT OR IGNORE INTO idempotency_keys\
                 (agent_id, idem_key, request_hash, status_code, response_json, created_at_ms) \
                 VALUES (?1, ?2, ?3, ?4, '', ?5)",
                params![
                    agent_id,
                    idem_key,
                    request_hash,
                    IDEMPOTENCY_PENDING_STATUS,
                    to_sql_int(now_ms)?
                ],
            )
            .map_err(backend)?;
        if inserted == 1 {
            return Ok(None);
        }
        select_idempotency(&conn, agent_id, idem_key)
    }

    /// Record the final response. First writer wins: an existing FINAL record (or one for a
    /// different `request_hash`) is never overwritten; only a matching pending reservation is
    /// finalized. Returns the record as stored.
    pub fn record_idempotency(
        &self,
        record: &IdempotencyRecord,
    ) -> Result<IdempotencyRecord, StoreError> {
        let conn = self.conn();
        conn.execute(
            "INSERT INTO idempotency_keys\
             (agent_id, idem_key, request_hash, status_code, response_json, created_at_ms) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
             ON CONFLICT(agent_id, idem_key) DO UPDATE SET \
             status_code = excluded.status_code, response_json = excluded.response_json \
             WHERE idempotency_keys.status_code = ?7 \
             AND idempotency_keys.request_hash = excluded.request_hash",
            params![
                record.agent_id,
                record.idem_key,
                record.request_hash,
                record.status_code,
                record.response_json,
                to_sql_int(record.created_at_ms)?,
                IDEMPOTENCY_PENDING_STATUS,
            ],
        )
        .map_err(backend)?;
        select_idempotency(&conn, &record.agent_id, &record.idem_key)?.ok_or_else(|| {
            StoreError::Backend(format!(
                "idempotency record {}/{} vanished after write",
                record.agent_id, record.idem_key
            ))
        })
    }

    /// Drop a still-pending reservation (the request failed before producing a response) so a
    /// retry can run. Final records are never released. Returns whether a row was removed.
    pub fn release_idempotency(
        &self,
        agent_id: &str,
        idem_key: &str,
        request_hash: &str,
    ) -> Result<bool, StoreError> {
        let removed = self
            .conn()
            .execute(
                "DELETE FROM idempotency_keys WHERE agent_id = ?1 AND idem_key = ?2 \
                 AND request_hash = ?3 AND status_code = ?4",
                params![agent_id, idem_key, request_hash, IDEMPOTENCY_PENDING_STATUS],
            )
            .map_err(backend)?;
        Ok(removed > 0)
    }

    /// Delete every idempotency record (final or abandoned pending) created before
    /// `older_than_ms`. Returns the number removed.
    pub fn prune_idempotency(&self, older_than_ms: u64) -> Result<usize, StoreError> {
        self.conn()
            .execute(
                "DELETE FROM idempotency_keys WHERE created_at_ms < ?1",
                params![to_sql_int(older_than_ms)?],
            )
            .map_err(backend)
    }
}
