//! Materialized HEAD index lifecycle: lookup, repointing, pruning, and base-row compaction.

use crate::codec::{CTR_TOMBSTONE, EMPTY_MANIFEST, codec_err};
use crate::head_index::HeadIdx;
use crate::{SqliteStore, backend};
use rusqlite::{Connection, OptionalExtension, params};
use sace_engine::StoreError;
use sace_model::{RefName, SnapshotId};
use std::collections::{BTreeMap, BTreeSet};

/// Where `prune_head_indexes_in_tx` collapses pre-#74 per-ref copies of one materialized index
/// at a snapshot some ref's HEAD is still at (unreferenced snapshots are always collapsed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Dedupe<'a> {
    /// Every snapshot (`gc_sweep`).
    Everywhere,
    /// Only the snapshot a ref just left (moved or deleted), as before #77.
    At(&'a str),
    /// Nowhere.
    Nowhere,
}

impl SqliteStore {
    /// Check if `snapshot_id` currently matches a materialized `head_*` index for some ref.
    pub(crate) fn find_synced_head_ref(conn: &Connection, snapshot_id: &str) -> Option<String> {
        conn.query_row(
            "SELECT ref_name FROM head_refs_synced WHERE snapshot_id = ?1 LIMIT 1",
            params![snapshot_id],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .unwrap_or(None)
    }

    /// Keys (`head_refs_synced.ref_name`) of every materialized HEAD index synced to
    /// `snapshot_id`, in key order. A key is opaque: it names the ref that first built the index,
    /// and the index serves EVERY ref whose HEAD is at `snapshot_id` (zero-copy branches, #74).
    /// Databases written before #74 may hold one identical copy per ref.
    pub(crate) fn index_keys_at(
        conn: &Connection,
        snapshot_id: &str,
    ) -> Result<Vec<String>, StoreError> {
        let mut stmt = conn
            .prepare_cached(
                "SELECT ref_name FROM head_refs_synced WHERE snapshot_id = ?1 ORDER BY ref_name",
            )
            .map_err(backend)?;
        let rows = stmt
            .query_map(params![snapshot_id], |r| r.get(0))
            .map_err(backend)?;
        rows.collect::<Result<_, _>>().map_err(backend)
    }

    /// The snapshot of commit `commit_id` (`None` if the commit is unknown).
    pub(crate) fn commit_snapshot(
        conn: &Connection,
        commit_id: &str,
    ) -> Result<Option<SnapshotId>, StoreError> {
        let json: Option<String> = conn
            .prepare_cached("SELECT payload FROM commits WHERE commit_id = ?1")
            .map_err(backend)?
            .query_row(params![commit_id], |r| r.get(0))
            .optional()
            .map_err(backend)?;
        json.map(|j| Self::payload_snapshot(&j)).transpose()
    }

    /// `snapshot_id` of a serialized `Commit`, skipping (not building) its other fields.
    pub(crate) fn payload_snapshot(json: &str) -> Result<SnapshotId, StoreError> {
        #[derive(serde::Deserialize)]
        struct SnapshotOnly {
            snapshot_id: SnapshotId,
        }
        serde_json::from_str::<SnapshotOnly>(json)
            .map(|c| c.snapshot_id)
            .map_err(codec_err)
    }

    /// Every ref whose HEAD commit is at `snapshot_id`, read inside `conn`'s transaction.
    pub(crate) fn refs_at_snapshot(
        conn: &Connection,
        snapshot_id: &str,
    ) -> Result<BTreeSet<RefName>, StoreError> {
        let mut stmt = conn
            .prepare_cached(
                "SELECT r.name FROM refs r JOIN commits c ON c.commit_id = r.commit_id \
                 WHERE json_extract(c.payload, '$.snapshot_id') = ?1",
            )
            .map_err(backend)?;
        let rows = stmt
            .query_map(params![snapshot_id], |r| r.get::<_, String>(0))
            .map_err(backend)?;
        let mut out = BTreeSet::new();
        for row in rows {
            out.insert(row.map_err(backend)?);
        }
        Ok(out)
    }

    /// Key for a NEW index built on behalf of ref `name`: `name` itself unless an index (still
    /// serving other refs) already uses it, then `name#1`, `name#2`, ... Materialized and overlay
    /// keys share the `head_*` tables (#77), so both registries are checked: building under a
    /// live key would destroy another ref's index.
    pub(crate) fn fresh_index_key(conn: &Connection, name: &str) -> Result<String, StoreError> {
        let mut taken = conn
            .prepare_cached(
                "SELECT 1 FROM head_refs_synced WHERE ref_name = ?1 \
                 UNION ALL SELECT 1 FROM head_overlays WHERE ov_key = ?1",
            )
            .map_err(backend)?;
        let mut key = name.to_string();
        let mut n = 0u64;
        while taken.exists(params![key]).map_err(backend)? {
            n += 1;
            key = format!("{name}#{n}");
        }
        Ok(key)
    }

    /// Purge every row (structural, FTS5, sync markers, overlay masks and registration) of HEAD
    /// index `key`, materialized or overlay.
    pub(crate) fn drop_head_index_in_tx(
        tx: &rusqlite::Transaction<'_>,
        key: &str,
    ) -> Result<(), StoreError> {
        Self::delete_body_fts_rows(tx, key)?;
        tx.execute(
            "DELETE FROM head_search_fts WHERE rowid IN \
             (SELECT id FROM head_search_fts_ids WHERE ref_name = ?1)",
            params![key],
        )
        .map_err(backend)?;
        for sql in [
            "DELETE FROM head_search_fts_ids WHERE ref_name = ?1",
            "DELETE FROM head_unresolved_edges WHERE ref_name = ?1",
            "DELETE FROM head_search_fts_synced WHERE ref_name = ?1",
            "DELETE FROM head_symbols WHERE ref_name = ?1",
            "DELETE FROM head_containers WHERE ref_name = ?1",
            "DELETE FROM head_edges WHERE ref_name = ?1",
            "DELETE FROM head_symbols_fts WHERE ref_name = ?1",
            "DELETE FROM head_refs_synced WHERE ref_name = ?1",
            "DELETE FROM head_overlay_masks WHERE ov_key = ?1",
            "DELETE FROM head_overlays WHERE ov_key = ?1",
        ] {
            tx.execute(sql, params![key]).map_err(backend)?;
        }
        Ok(())
    }

    /// Keep the HEAD indexes coherent after ref `name` moved from `old` to `new` by a
    /// full-snapshot `cas_ref` (`ensure_root`, `create_branch`, merge, `sync_from_git`) inside
    /// `tx`. A `new` snapshot that is already indexed (materialized or overlay, e.g. a branch
    /// forked from another ref) is shared in O(1): no `head_*` row is copied. Otherwise a fresh
    /// index is materialized (reusing the key `name` when the index it left is now an orphan).
    pub(crate) fn repoint_head_index_in_tx(
        tx: &rusqlite::Transaction<'_>,
        name: &str,
        old: Option<&str>,
        new: &str,
    ) -> Result<(), StoreError> {
        match Self::head_idx(tx, new)? {
            Some(HeadIdx { key, ov: None }) if old == Some(new) => {
                // Re-pointed at its own HEAD: one-time body / search backfill of a legacy index.
                Self::rebuild_head_index_in_tx(tx, &key, new)?;
            }
            Some(_) => {}
            None => {
                // Frees the key `name` when the index it left behind is now an orphan.
                Self::prune_head_indexes_in_tx(tx, old.map_or(Dedupe::Nowhere, Dedupe::At))?;
                let key = Self::fresh_index_key(tx, name)?;
                Self::rebuild_head_index_in_tx(tx, &key, new)?;
            }
        }
        Self::prune_head_indexes_in_tx(tx, old.map_or(Dedupe::Nowhere, Dedupe::At))
    }

    /// Garbage-collect HEAD indexes inside `tx` (O(refs + indexes)). Afterwards:
    /// - pre-#74 per-ref duplicates of one materialized index are down to one where `dedupe`
    ///   says and at snapshots no ref's HEAD is at; overlays over a dropped duplicate move to the
    ///   survivor;
    /// - an overlay survives only at a ref HEAD or a GC-pinned snapshot (#284) with no
    ///   materialized index, at most one per snapshot, over a live base; a pin-only overlay that
    ///   outgrew its base ([`Self::overlay_outgrew_base`]) is dropped instead (its pinned reads
    ///   take the exact delta-chain fallback): a pin never costs a full index copy;
    /// - a materialized index survives at a ref HEAD or a GC-pinned snapshot (#284: kept, never
    ///   copied), or while an overlay is layered on it.
    ///
    /// Callers run it whenever a ref moves or a pin goes (`unpin`, `narrow_pin`, closed / reaped
    /// durable txs), so an overlay kept only for a pin is reclaimed with its last pin.
    pub(crate) fn prune_head_indexes_in_tx(
        tx: &rusqlite::Transaction<'_>,
        dedupe: Dedupe<'_>,
    ) -> Result<(), StoreError> {
        let heads = Self::ref_head_snapshots(tx)?;
        let pinned = Self::pinned_snapshots(tx)?;
        let materialized: Vec<(String, SnapshotId)> = {
            let mut stmt = tx
                .prepare_cached(
                    "SELECT ref_name, snapshot_id FROM head_refs_synced ORDER BY ref_name",
                )
                .map_err(backend)?;
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(backend)?
                .collect::<Result<_, _>>()
                .map_err(backend)?
        };
        let mut survivor: BTreeMap<SnapshotId, String> = BTreeMap::new();
        let mut kept: Vec<(String, SnapshotId)> = Vec::new();
        for (key, sid) in materialized {
            let dedupe_here = !heads.contains(&sid)
                || match dedupe {
                    Dedupe::Everywhere => true,
                    Dedupe::At(at) => at == sid,
                    Dedupe::Nowhere => false,
                };
            match survivor.get(&sid) {
                Some(keep) if dedupe_here => {
                    tx.prepare_cached("UPDATE head_overlays SET base_key = ?2 WHERE base_key = ?1")
                        .map_err(backend)?
                        .execute(params![key, keep])
                        .map_err(backend)?;
                    Self::drop_head_index_in_tx(tx, &key)?;
                }
                Some(_) => kept.push((key, sid)),
                None => {
                    survivor.insert(sid, key);
                }
            }
        }
        let overlays: Vec<(String, String, SnapshotId)> = {
            let mut stmt = tx
                .prepare_cached(
                    "SELECT ov_key, base_key, snapshot_id FROM head_overlays ORDER BY ov_key",
                )
                .map_err(backend)?;
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .map_err(backend)?
                .collect::<Result<_, _>>()
                .map_err(backend)?
        };
        let live_keys: BTreeSet<String> = survivor
            .values()
            .chain(kept.iter().map(|(k, _)| k))
            .cloned()
            .collect();
        let mut served: BTreeSet<SnapshotId> = survivor.keys().cloned().collect();
        let mut bases: BTreeSet<String> = BTreeSet::new();
        for (ov, base, sid) in overlays {
            let wanted = heads.contains(&sid)
                || (pinned.contains(&sid) && !Self::overlay_outgrew_base(tx, &ov, &base)?);
            if wanted && live_keys.contains(&base) && served.insert(sid) {
                bases.insert(base);
            } else {
                Self::drop_head_index_in_tx(tx, &ov)?;
            }
        }
        for (sid, key) in survivor {
            if !heads.contains(&sid) && !pinned.contains(&sid) && !bases.contains(&key) {
                Self::drop_head_index_in_tx(tx, &key)?;
            }
        }
        Ok(())
    }

    /// [`Self::prune_head_indexes_in_tx`] after GC pins were released inside `tx` (#284): drops
    /// the overlays only those pins kept alive (and a materialized base only they layered on).
    pub(crate) fn prune_pinned_indexes_in_tx(
        tx: &rusqlite::Transaction<'_>,
    ) -> Result<(), StoreError> {
        Self::prune_head_indexes_in_tx(tx, Dedupe::Nowhere)
    }

    /// Write the full `snapshot_symbols` / `snapshot_containers` rows of delta snapshot
    /// `snapshot_id` straight from its delta chain (base rows, then every delta oldest -> newest,
    /// minus deleted containers), for `gc_sweep` to compact a HEAD that has no materialized index
    /// (a ref left behind by #74). `Ok(false)` (nothing written) when a snapshot of the chain still
    /// carries a legacy JSON manifest, whose entries are not all in the indexed tables.
    pub(crate) fn materialize_base_rows_in_tx(
        tx: &rusqlite::Transaction<'_>,
        snapshot_id: &str,
    ) -> Result<bool, StoreError> {
        let chain = Self::delta_chain(tx, snapshot_id)?;
        {
            let mut legacy = tx
                .prepare_cached(
                    "SELECT sym_hashes != ?2 OR ctr_hashes != ?2 FROM snapshots WHERE snapshot_id = ?1",
                )
                .map_err(backend)?;
            for sid in &chain {
                if legacy
                    .query_row(params![sid, EMPTY_MANIFEST], |r| r.get::<_, bool>(0))
                    .map_err(backend)?
                {
                    return Ok(false);
                }
            }
        }
        let Some((base, deltas)) = chain.split_last() else {
            return Ok(false);
        };
        tx.execute(
            "INSERT OR REPLACE INTO snapshot_symbols(snapshot_id, symbol_id, version_hash, display_name, namespace, container_id, alive) \
             SELECT ?1, symbol_id, version_hash, display_name, namespace, container_id, alive \
             FROM snapshot_symbols WHERE snapshot_id = ?2",
            params![snapshot_id, base],
        )
        .map_err(backend)?;
        tx.execute(
            "INSERT OR REPLACE INTO snapshot_containers(snapshot_id, container_id, container_hash, path_meta) \
             SELECT ?1, container_id, container_hash, path_meta \
             FROM snapshot_containers WHERE snapshot_id = ?2",
            params![snapshot_id, base],
        )
        .map_err(backend)?;
        for d_sid in deltas.iter().rev() {
            tx.execute(
                "INSERT OR REPLACE INTO snapshot_symbols(snapshot_id, symbol_id, version_hash, display_name, namespace, container_id, alive) \
                 SELECT ?1, symbol_id, version_hash, display_name, namespace, container_id, alive \
                 FROM snapshot_sym_deltas WHERE snapshot_id = ?2",
                params![snapshot_id, d_sid],
            )
            .map_err(backend)?;
            tx.execute(
                "INSERT OR REPLACE INTO snapshot_containers(snapshot_id, container_id, container_hash, path_meta) \
                 SELECT ?1, container_id, container_hash, path_meta \
                 FROM snapshot_ctr_deltas WHERE snapshot_id = ?2",
                params![snapshot_id, d_sid],
            )
            .map_err(backend)?;
        }
        tx.execute(
            "DELETE FROM snapshot_containers WHERE snapshot_id = ?1 AND container_hash = ?2",
            params![snapshot_id, CTR_TOMBSTONE],
        )
        .map_err(backend)?;
        Ok(true)
    }

    /// A ref whose structural HEAD indexes AND body index are both synced to `snapshot_id`.
    pub(crate) fn find_body_fts_ref(
        conn: &Connection,
        snapshot_id: &str,
    ) -> Result<Option<String>, StoreError> {
        conn.query_row(
            "SELECT f.ref_name FROM head_bodies_fts_synced f \
             JOIN head_refs_synced h ON h.ref_name = f.ref_name AND h.snapshot_id = f.snapshot_id \
             WHERE f.snapshot_id = ?1 ORDER BY f.ref_name LIMIT 1",
            params![snapshot_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(backend)
    }
}
