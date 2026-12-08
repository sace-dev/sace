//! Materialized HEAD index rebuilds, body/BM25 FTS5 maintenance, and search-index leasing.

use crate::bulk_import::{SqlArg, exec_batched};
use crate::codec::{CTR_TOMBSTONE, decode_blob};
use crate::head_index::HeadIdx;
use crate::{ReadConn, SqliteStore, backend};
use rusqlite::{Connection, OptionalExtension, params};
use sace_engine::StoreError;
use sace_model::{EdgeKind, SymbolVersion};
use std::collections::BTreeMap;

impl SqliteStore {
    pub(crate) fn rebuild_head_index_in_tx(
        tx: &rusqlite::Transaction<'_>,
        ref_name: &str,
        snapshot_id: &str,
    ) -> Result<(), StoreError> {
        let already: Option<String> = tx
            .query_row(
                "SELECT snapshot_id FROM head_refs_synced WHERE ref_name = ?1",
                params![ref_name],
                |r| r.get(0),
            )
            .optional()
            .unwrap_or(None);
        if already.as_deref() == Some(snapshot_id) {
            // The structural indexes are current, but a database written by an older build has
            // no (or a stale) body / search index: (re)build them once.
            Self::ensure_body_fts_in_tx(tx, ref_name, snapshot_id)?;
            return Self::ensure_search_fts_in_tx(tx, ref_name, snapshot_id);
        }

        let chain = Self::delta_chain(tx, snapshot_id)?;
        let (base_id, deltas) = chain
            .split_last()
            .ok_or_else(|| StoreError::SnapshotNotFound(snapshot_id.to_string()))?;

        tx.execute(
            "DELETE FROM head_symbols WHERE ref_name = ?1",
            params![ref_name],
        )
        .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
        tx.execute(
            "DELETE FROM head_containers WHERE ref_name = ?1",
            params![ref_name],
        )
        .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
        tx.execute(
            "DELETE FROM head_edges WHERE ref_name = ?1",
            params![ref_name],
        )
        .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
        tx.execute(
            "DELETE FROM head_symbols_fts WHERE ref_name = ?1",
            params![ref_name],
        )
        .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;

        // Fast bulk copy from base snapshot index (SQLite internal C loop — ~80ms for 315k rows!)
        tx.execute(
            "INSERT INTO head_symbols(ref_name, symbol_id, version_hash, display_name, namespace, container_id, alive) \
             SELECT ?1, symbol_id, version_hash, display_name, namespace, container_id, alive \
             FROM snapshot_symbols WHERE snapshot_id = ?2",
            params![ref_name, base_id],
        )
        .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;

        tx.execute(
            "INSERT INTO head_containers(ref_name, container_id, container_hash, path_meta) \
             SELECT ?1, container_id, container_hash, path_meta \
             FROM snapshot_containers WHERE snapshot_id = ?2",
            params![ref_name, base_id],
        )
        .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;

        // Apply deltas oldest -> newest
        for d_sid in deltas.iter().rev() {
            tx.execute(
                "INSERT INTO head_symbols(ref_name, symbol_id, version_hash, display_name, namespace, container_id, alive) \
                 SELECT ?1, symbol_id, version_hash, display_name, namespace, container_id, alive \
                 FROM snapshot_sym_deltas WHERE snapshot_id = ?2 \
                 ON CONFLICT(ref_name, symbol_id) DO UPDATE SET \
                   version_hash = excluded.version_hash, \
                   display_name = excluded.display_name, \
                   namespace = excluded.namespace, \
                   container_id = excluded.container_id, \
                   alive = excluded.alive",
                params![ref_name, d_sid],
            )
            .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;

            tx.execute(
                "INSERT INTO head_containers(ref_name, container_id, container_hash, path_meta) \
                 SELECT ?1, container_id, container_hash, path_meta \
                 FROM snapshot_ctr_deltas WHERE snapshot_id = ?2 \
                 ON CONFLICT(ref_name, container_id) DO UPDATE SET \
                   container_hash = excluded.container_hash, \
                   path_meta = excluded.path_meta",
                params![ref_name, d_sid],
            )
            .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
        }

        // Containers deleted by any delta in the chain are absent at HEAD.
        tx.execute(
            "DELETE FROM head_containers WHERE ref_name = ?1 AND container_hash = ?2",
            params![ref_name, CTR_TOMBSTONE],
        )
        .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;

        // Populate FTS5 trigram index in one SQLite bulk statement!
        tx.execute(
            "INSERT INTO head_symbols_fts(ref_name, symbol_id, display_name) \
             SELECT ref_name, symbol_id, display_name FROM head_symbols \
             WHERE ref_name = ?1 AND alive = 1",
            params![ref_name],
        )
        .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;

        // Populate reverse edges from live symbol blobs (streamed row-by-row -> O(1) RAM!)
        {
            let mut sel = tx
                .prepare(
                    "SELECT s.symbol_id, b.payload FROM head_symbols s \
                     JOIN symbol_blobs b ON b.version_hash = s.version_hash \
                     WHERE s.ref_name = ?1 AND s.alive = 1",
                )
                .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
            let mut ins_edge = tx
                .prepare_cached(
                    "INSERT OR IGNORE INTO head_edges(ref_name, from_id, to_id) VALUES (?1, ?2, ?3)",
                )
                .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
            let mut rows = sel
                .query(params![ref_name])
                .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
            while let Some(row) = rows
                .next()
                .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?
            {
                let from_id: String = row.get(0).unwrap_or_default();
                let bytes: Vec<u8> = row.get(1).unwrap_or_default();
                if let Ok(sv) = decode_blob::<SymbolVersion>(&bytes) {
                    for e in &sv.refs {
                        if e.kind != EdgeKind::Unresolved {
                            let _ = ins_edge.execute(params![ref_name, from_id, e.to]);
                        }
                    }
                    if let Some(pid) = &sv.parent_id {
                        let _ = ins_edge.execute(params![ref_name, from_id, pid]);
                    }
                }
            }
        }

        tx.execute(
            "INSERT INTO head_refs_synced(ref_name, snapshot_id) VALUES (?1, ?2) \
             ON CONFLICT(ref_name) DO UPDATE SET snapshot_id = excluded.snapshot_id",
            params![ref_name, snapshot_id],
        )
        .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;

        Self::rebuild_body_fts_in_tx(tx, ref_name, snapshot_id)?;
        Self::rebuild_search_fts_in_tx(tx, ref_name, snapshot_id)
    }

    /// Rebuild `head_bodies_fts` for `ref_name` unless it is already synced to `snapshot_id`.
    /// Requires the structural `head_symbols` rows of `ref_name` to be at `snapshot_id`.
    pub(crate) fn ensure_body_fts_in_tx(
        tx: &rusqlite::Transaction<'_>,
        ref_name: &str,
        snapshot_id: &str,
    ) -> Result<(), StoreError> {
        if Self::body_fts_synced_snapshot(tx, ref_name)?.as_deref() == Some(snapshot_id) {
            return Ok(());
        }
        Self::rebuild_body_fts_in_tx(tx, ref_name, snapshot_id)
    }

    /// The snapshot `head_bodies_fts` of `ref_name` currently reflects (`None` if never built).
    pub(crate) fn body_fts_synced_snapshot(
        conn: &Connection,
        ref_name: &str,
    ) -> Result<Option<String>, StoreError> {
        conn.query_row(
            "SELECT snapshot_id FROM head_bodies_fts_synced WHERE ref_name = ?1",
            params![ref_name],
            |r| r.get(0),
        )
        .optional()
        .map_err(backend)
    }

    /// Full O(n) rebuild of the body index of `ref_name` from its (already current) `head_symbols`
    /// rows: used by `ensure_root`, full-snapshot `cas_ref`, [`Self::warm_body_fts`], and the
    /// one-time legacy-DB backfill. Streams rows in bounded batches (O(1) RAM).
    pub(crate) fn rebuild_body_fts_in_tx(
        tx: &rusqlite::Transaction<'_>,
        ref_name: &str,
        snapshot_id: &str,
    ) -> Result<(), StoreError> {
        const BODY_REBUILD_BATCH: usize = 128;

        Self::delete_body_fts_rows(tx, ref_name)?;
        let mut next_id: i64 = tx
            .query_row(
                "SELECT COALESCE(MAX(id), 0) + 1 FROM head_bodies_fts_ids",
                [],
                |r| r.get(0),
            )
            .map_err(backend)?;
        let flush_batch = |batch: &[(i64, String, String)]| -> Result<(), StoreError> {
            exec_batched(
                tx,
                "INSERT INTO head_bodies_fts_ids(id, ref_name, symbol_id)",
                3,
                BODY_REBUILD_BATCH,
                batch,
                |(id, symbol_id, _), out| {
                    out.push(SqlArg::Int(*id));
                    out.push(SqlArg::Text(ref_name));
                    out.push(SqlArg::Text(symbol_id));
                },
            )?;
            exec_batched(
                tx,
                "INSERT INTO head_bodies_fts(rowid, body)",
                2,
                BODY_REBUILD_BATCH,
                batch,
                |(id, _, body), out| {
                    out.push(SqlArg::Int(*id));
                    out.push(SqlArg::Text(body));
                },
            )
        };
        let mut batch: Vec<(i64, String, String)> = Vec::with_capacity(BODY_REBUILD_BATCH);
        {
            let mut sel = tx
                .prepare(
                    "SELECT s.symbol_id, b.payload FROM head_symbols s \
                     JOIN symbol_blobs b ON b.version_hash = s.version_hash \
                     WHERE s.ref_name = ?1 AND s.alive = 1",
                )
                .map_err(backend)?;
            let mut rows = sel.query(params![ref_name]).map_err(backend)?;
            while let Some(row) = rows.next().map_err(backend)? {
                let symbol_id: String = row.get(0).map_err(backend)?;
                let bytes: Vec<u8> = row.get(1).map_err(backend)?;
                let sv = decode_blob::<SymbolVersion>(&bytes)?;
                let id = next_id;
                next_id = next_id
                    .checked_add(1)
                    .ok_or_else(|| StoreError::Backend("body fts id overflow".into()))?;
                batch.push((id, symbol_id, sv.body));
                if batch.len() == BODY_REBUILD_BATCH {
                    flush_batch(&batch)?;
                    batch.clear();
                }
            }
        }
        if !batch.is_empty() {
            flush_batch(&batch)?;
        }
        Self::mark_body_fts_synced(tx, ref_name, snapshot_id)
    }

    /// Drop every body-index row of `ref_name` and mark its index unsynced.
    pub(crate) fn delete_body_fts_rows(
        tx: &rusqlite::Transaction<'_>,
        ref_name: &str,
    ) -> Result<(), StoreError> {
        tx.execute(
            "DELETE FROM head_bodies_fts WHERE rowid IN \
             (SELECT id FROM head_bodies_fts_ids WHERE ref_name = ?1)",
            params![ref_name],
        )
        .map_err(backend)?;
        for sql in [
            "DELETE FROM head_bodies_fts_ids WHERE ref_name = ?1",
            "DELETE FROM head_bodies_fts_synced WHERE ref_name = ?1",
        ] {
            tx.execute(sql, params![ref_name]).map_err(backend)?;
        }
        Ok(())
    }

    /// Remove `symbol_id`'s body row of `ref_name` (if any), keeping its stable id.
    pub(crate) fn drop_body_row(
        tx: &rusqlite::Transaction<'_>,
        ref_name: &str,
        symbol_id: &str,
    ) -> Result<Option<i64>, StoreError> {
        let id: Option<i64> = tx
            .prepare_cached(
                "SELECT id FROM head_bodies_fts_ids WHERE ref_name = ?1 AND symbol_id = ?2",
            )
            .map_err(backend)?
            .query_row(params![ref_name, symbol_id], |r| r.get(0))
            .optional()
            .map_err(backend)?;
        if let Some(id) = id {
            tx.prepare_cached("DELETE FROM head_bodies_fts WHERE rowid = ?1")
                .map_err(backend)?
                .execute(params![id])
                .map_err(backend)?;
        }
        Ok(id)
    }

    /// (Re)index `body` as `symbol_id`'s live body for `ref_name` (O(log n)).
    pub(crate) fn put_body_row(
        tx: &rusqlite::Transaction<'_>,
        ref_name: &str,
        symbol_id: &str,
        body: &str,
    ) -> Result<(), StoreError> {
        let id = match Self::drop_body_row(tx, ref_name, symbol_id)? {
            Some(id) => id,
            None => tx
                .prepare_cached(
                    "INSERT INTO head_bodies_fts_ids(ref_name, symbol_id) VALUES (?1, ?2) RETURNING id",
                )
                .map_err(backend)?
                .query_row(params![ref_name, symbol_id], |r| r.get(0))
                .map_err(backend)?,
        };
        tx.prepare_cached("INSERT INTO head_bodies_fts(rowid, body) VALUES (?1, ?2)")
            .map_err(backend)?
            .execute(params![id, body])
            .map_err(backend)?;
        Ok(())
    }

    pub(crate) fn mark_body_fts_synced(
        tx: &rusqlite::Transaction<'_>,
        ref_name: &str,
        snapshot_id: &str,
    ) -> Result<(), StoreError> {
        let updated = tx
            .prepare_cached(
                "UPDATE head_bodies_fts_synced SET snapshot_id = ?2 WHERE ref_name = ?1",
            )
            .map_err(backend)?
            .execute(params![ref_name, snapshot_id])
            .map_err(backend)?;
        if updated == 0 {
            tx.execute(
                "INSERT INTO head_bodies_fts_synced(ref_name, snapshot_id) VALUES (?1, ?2)",
                params![ref_name, snapshot_id],
            )
            .map_err(backend)?;
        }
        Ok(())
    }

    /// The snapshot `head_search_fts` (and `head_unresolved_edges`) of `ref_name` reflects.
    pub(crate) fn search_fts_synced_snapshot(
        conn: &Connection,
        ref_name: &str,
    ) -> Result<Option<String>, StoreError> {
        conn.query_row(
            "SELECT snapshot_id FROM head_search_fts_synced WHERE ref_name = ?1",
            params![ref_name],
            |r| r.get(0),
        )
        .optional()
        .map_err(backend)
    }

    /// Rebuild `head_search_fts` for `ref_name` unless it is already synced to `snapshot_id`.
    pub(crate) fn ensure_search_fts_in_tx(
        tx: &rusqlite::Transaction<'_>,
        ref_name: &str,
        snapshot_id: &str,
    ) -> Result<(), StoreError> {
        if Self::search_fts_synced_snapshot(tx, ref_name)?.as_deref() == Some(snapshot_id) {
            return Ok(());
        }
        Self::rebuild_search_fts_in_tx(tx, ref_name, snapshot_id)
    }

    /// Full O(n) rebuild of the BM25 search index (and unresolved-edge index) of `ref_name` from
    /// its already-current `head_symbols` / `head_containers` rows.
    pub(crate) fn rebuild_search_fts_in_tx(
        tx: &rusqlite::Transaction<'_>,
        ref_name: &str,
        snapshot_id: &str,
    ) -> Result<(), StoreError> {
        tx.execute(
            "DELETE FROM head_search_fts WHERE rowid IN \
             (SELECT id FROM head_search_fts_ids WHERE ref_name = ?1)",
            params![ref_name],
        )
        .map_err(backend)?;
        for sql in [
            "DELETE FROM head_search_fts_ids WHERE ref_name = ?1",
            "DELETE FROM head_unresolved_edges WHERE ref_name = ?1",
            "DELETE FROM head_search_fts_synced WHERE ref_name = ?1",
        ] {
            tx.execute(sql, params![ref_name]).map_err(backend)?;
        }
        let mut paths: BTreeMap<String, String> = BTreeMap::new();
        {
            let mut stmt = tx
                .prepare("SELECT container_id, path_meta FROM head_containers WHERE ref_name = ?1")
                .map_err(backend)?;
            let rows = stmt
                .query_map(params![ref_name], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(backend)?;
            for row in rows {
                let (cid, path): (String, String) = row.map_err(backend)?;
                paths.insert(cid, path);
            }
        }
        {
            let mut sel = tx
                .prepare(
                    "SELECT b.payload FROM head_symbols s \
                     JOIN symbol_blobs b ON b.version_hash = s.version_hash \
                     WHERE s.ref_name = ?1 AND s.alive = 1",
                )
                .map_err(backend)?;
            let mut rows = sel.query(params![ref_name]).map_err(backend)?;
            while let Some(row) = rows.next().map_err(backend)? {
                let bytes: Vec<u8> = row.get(0).map_err(backend)?;
                let sv = decode_blob::<SymbolVersion>(&bytes)?;
                let path = paths.get(&sv.container_id).map_or("", String::as_str);
                Self::insert_search_row(tx, ref_name, &sv, path)?;
            }
        }
        Self::mark_search_fts_synced(tx, ref_name, snapshot_id)
    }

    pub(crate) fn mark_search_fts_synced(
        tx: &rusqlite::Transaction<'_>,
        ref_name: &str,
        snapshot_id: &str,
    ) -> Result<(), StoreError> {
        let updated = tx
            .prepare_cached(
                "UPDATE head_search_fts_synced SET snapshot_id = ?2 WHERE ref_name = ?1",
            )
            .map_err(backend)?
            .execute(params![ref_name, snapshot_id])
            .map_err(backend)?;
        if updated == 0 {
            tx.execute(
                "INSERT INTO head_search_fts_synced(ref_name, snapshot_id) VALUES (?1, ?2)",
                params![ref_name, snapshot_id],
            )
            .map_err(backend)?;
        }
        Ok(())
    }

    /// Remove `symbol_id`'s search row + unresolved edges of `ref_name` (if any).
    pub(crate) fn drop_search_row(
        tx: &rusqlite::Transaction<'_>,
        ref_name: &str,
        symbol_id: &str,
    ) -> Result<(), StoreError> {
        let id: Option<i64> = tx
            .prepare_cached(
                "SELECT id FROM head_search_fts_ids WHERE ref_name = ?1 AND symbol_id = ?2",
            )
            .map_err(backend)?
            .query_row(params![ref_name, symbol_id], |r| r.get(0))
            .optional()
            .map_err(backend)?;
        if let Some(id) = id {
            tx.prepare_cached("DELETE FROM head_search_fts WHERE rowid = ?1")
                .map_err(backend)?
                .execute(params![id])
                .map_err(backend)?;
            tx.prepare_cached("DELETE FROM head_search_fts_ids WHERE id = ?1")
                .map_err(backend)?
                .execute(params![id])
                .map_err(backend)?;
        }
        tx.prepare_cached("DELETE FROM head_unresolved_edges WHERE ref_name = ?1 AND from_id = ?2")
            .map_err(backend)?
            .execute(params![ref_name, symbol_id])
            .map_err(backend)?;
        Ok(())
    }

    /// (Re)index live `sv` (in a container at `path`) for `ref_name`: O(log n).
    pub(crate) fn put_search_row(
        tx: &rusqlite::Transaction<'_>,
        ref_name: &str,
        sv: &SymbolVersion,
        path: &str,
    ) -> Result<(), StoreError> {
        Self::drop_search_row(tx, ref_name, &sv.symbol_id)?;
        Self::insert_search_row(tx, ref_name, sv, path)
    }

    /// Index live `sv` for `ref_name`, which must have NO row yet (bulk rebuild path).
    pub(crate) fn insert_search_row(
        tx: &rusqlite::Transaction<'_>,
        ref_name: &str,
        sv: &SymbolVersion,
        path: &str,
    ) -> Result<(), StoreError> {
        let id: i64 = tx
            .prepare_cached(
                "INSERT INTO head_search_fts_ids(ref_name, symbol_id, container_id, kind) \
                 VALUES (?1, ?2, ?3, ?4) RETURNING id",
            )
            .map_err(backend)?
            .query_row(
                params![ref_name, sv.symbol_id, sv.container_id, sv.kind],
                |r| r.get(0),
            )
            .map_err(backend)?;
        let [name, path_toks, contract, doc] = sace_engine::search::symbol_columns(sv, path);
        tx.prepare_cached(
            "INSERT INTO head_search_fts(rowid, name_tokens, path_tokens, contract_tokens, doc_tokens) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )
        .map_err(backend)?
        .execute(params![id, name, path_toks, contract, doc])
        .map_err(backend)?;
        let mut ins = tx
            .prepare_cached(
                "INSERT OR IGNORE INTO head_unresolved_edges(ref_name, from_id, to_name) VALUES (?1, ?2, ?3)",
            )
            .map_err(backend)?;
        for e in sv.refs.iter().filter(|e| e.kind == EdgeKind::Unresolved) {
            ins.execute(params![ref_name, sv.symbol_id, e.to])
                .map_err(backend)?;
        }
        Ok(())
    }

    /// Lease a read connection whose WAL snapshot has `snapshot_id` served by a HEAD index whose
    /// (base) search index is current, and return it with that index. The check and the caller's
    /// `head_*` queries share the lease's read transaction, so a concurrent commit cannot move
    /// HEAD in between. A stale index (database written by an older build) is backfilled on the
    /// writer connection with the lease released, then re-checked. `None`: a historical snapshot
    /// (or HEAD moved on during the backfill), which the caller ranks in memory.
    pub(crate) fn leased_head_idx(
        &self,
        snapshot_id: &str,
    ) -> Result<Option<(ReadConn<'_>, HeadIdx)>, StoreError> {
        for _ in 0..2 {
            let mut conn = self.read_conn();
            conn.pin_transaction()?;
            let Some(idx) = Self::head_idx(&conn, snapshot_id)? else {
                return Ok(None);
            };
            // An overlay's own search rows are always current; its base must be too.
            let base_snapshot = match idx.ov {
                None => snapshot_id.to_string(),
                Some(_) => match Self::index_snapshot(&conn, &idx.key)? {
                    Some(sid) => sid,
                    None => return Ok(None),
                },
            };
            if Self::search_fts_synced_snapshot(&conn, &idx.key)?.as_deref()
                == Some(base_snapshot.as_str())
            {
                return Ok(Some((conn, idx)));
            }
            drop(conn);
            self.backfill_search_fts(&base_snapshot)?;
        }
        Ok(None)
    }

    /// [`Self::leased_head_idx`] for callers that scan ONE whole materialized index by key
    /// (`graph_health`): an overlay HEAD (#77) yields `None`, so they take their exact
    /// snapshot fallback instead of reading the base index alone.
    pub(crate) fn leased_search_ref_impl(
        &self,
        snapshot_id: &str,
    ) -> Result<Option<(ReadConn<'_>, String)>, StoreError> {
        Ok(self
            .leased_head_idx(snapshot_id)?
            .and_then(|(conn, idx)| idx.ov.is_none().then_some((conn, idx.key))))
    }

    /// Lazy backfill of the search index of the ref synced to `snapshot_id`. `IMMEDIATE` takes
    /// the write lock up front and the sync state is re-read under it, so concurrent backfills
    /// (threads or processes) neither hit `SQLITE_BUSY` on a read->write upgrade nor rebuild twice.
    pub(crate) fn backfill_search_fts(&self, snapshot_id: &str) -> Result<(), StoreError> {
        let mut conn = self.conn();
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(backend)?;
        if let Some(ref_name) = Self::find_synced_head_ref(&tx, snapshot_id)
            && Self::search_fts_synced_snapshot(&tx, &ref_name)?.as_deref() != Some(snapshot_id)
        {
            Self::rebuild_search_fts_in_tx(&tx, &ref_name, snapshot_id)?;
        }
        tx.commit().map_err(backend)
    }

    /// Populate `head_bodies_fts` for `ref_name` if its materialized HEAD index is synced to a
    /// snapshot whose body trigram index was deferred (for example after a large
    /// [`Self::bulk_initial_import`]). Returns `Ok(true)` when the index was built and `Ok(false)`
    /// when it was already current or `ref_name` has no materialized HEAD index.
    pub fn warm_body_fts(&self, ref_name: &str) -> Result<bool, StoreError> {
        let mut conn = self.conn();
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(backend)?;
        let Some(snapshot_id) = Self::index_snapshot(&tx, ref_name)? else {
            return Ok(false);
        };
        if Self::body_fts_synced_snapshot(&tx, ref_name)?.as_deref() == Some(snapshot_id.as_str()) {
            return Ok(false);
        }
        Self::rebuild_body_fts_in_tx(&tx, ref_name, &snapshot_id)?;
        tx.commit().map_err(backend)?;
        Ok(true)
    }
}
