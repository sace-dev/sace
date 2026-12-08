//! Export provenance, diffing, GC, and memory-management operations on [`SqliteStore`].

use rusqlite::{Connection, OptionalExtension, params};
use sace_engine::{DeltaCommit, StoreError};
use sace_model::{CommitId, SnapshotId, SymbolId};
use std::collections::{BTreeMap, BTreeSet};

use crate::codec::{
    CTR_TOMBSTONE, EMPTY_MANIFEST, PIN_OVERLAY_KEY, PRIMARY_REF, codec_err, encode_blob,
};
use crate::head_index::HeadIdx;
use crate::{Dedupe, SqliteStore, SymbolDiffKind, backend};

impl SqliteStore {
    /// The body of [`ObjectStore::commit_delta_full`] inside the caller's open `IMMEDIATE`
    /// transaction `tx` (committed by the caller, so [`ObjectStore::commit_git_sync`] can add its
    /// Git rows to the same transaction).
    pub(crate) fn commit_delta_in_tx(
        tx: &rusqlite::Transaction<'_>,
        delta: DeltaCommit<'_>,
    ) -> Result<CommitId, StoreError> {
        Self::check_delta_ref_in_tx(tx, delta)?;
        let blob_keys = Self::write_delta_objects_in_tx(tx, delta)?;
        Self::publish_delta_ref_in_tx(tx, delta, &blob_keys)?;
        Ok(delta.commit.commit_id.clone())
    }

    pub(crate) fn check_delta_ref_in_tx(
        tx: &rusqlite::Transaction<'_>,
        delta: DeltaCommit<'_>,
    ) -> Result<(), StoreError> {
        let DeltaCommit {
            ref_name,
            expected_parent_commit,
            ..
        } = delta;
        let current: Option<String> = tx
            .query_row(
                "SELECT commit_id FROM refs WHERE name = ?1",
                params![ref_name],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| StoreError::RefNotFound(e.to_string()))?;
        if current.as_deref() != Some(expected_parent_commit) {
            return Err(StoreError::CasFailed {
                ref_name: ref_name.to_string(),
                expected: Some(expected_parent_commit.to_string()),
                actual: current,
            });
        }

        Ok(())
    }

    pub(crate) fn write_delta_objects_in_tx(
        tx: &rusqlite::Transaction<'_>,
        delta: DeltaCommit<'_>,
    ) -> Result<BTreeMap<SymbolId, String>, StoreError> {
        let DeltaCommit {
            parent_snapshot_id,
            new_snapshot_id,
            commit,
            delta_symbols,
            delta_containers,
            deleted_containers,
            pins,
            ..
        } = delta;
        // The committing tx's own pins go with the landing commit (#284): released inside
        //     THIS transaction, so a commit that fails from here on rolls back and keeps them.
        for pin in pins.release {
            tx.prepare_cached("DELETE FROM gc_pins WHERE pin_id = ?1")
                .map_err(backend)?
                .execute(params![pin])
                .map_err(backend)?;
        }

        // 2. Write ONLY the `k` new symbol & container blobs + O(k) delta rows (`SACE.Delta.delta_commit_storage_o_k`)
        let mut blob_keys: BTreeMap<SymbolId, String> = BTreeMap::new();
        {
            let mut sym_blob = tx
                .prepare_cached(
                    "INSERT OR IGNORE INTO symbol_blobs(version_hash, payload) VALUES (?1, ?2)",
                )
                .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
            let mut sym_delta = tx
                .prepare_cached(
                    "INSERT OR REPLACE INTO snapshot_sym_deltas(snapshot_id, symbol_id, version_hash, display_name, namespace, container_id, alive) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                )
                .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
            for (sym_id, sv) in delta_symbols {
                let bytes = encode_blob(sv)?;
                let key = Self::symbol_blob_key(tx, sv)?;
                sym_blob
                    .execute(params![key, bytes])
                    .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
                sym_delta
                    .execute(params![
                        new_snapshot_id,
                        sym_id,
                        key,
                        sv.display_name,
                        sv.namespace,
                        sv.container_id,
                        i64::from(sv.alive)
                    ])
                    .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
                blob_keys.insert(sym_id.clone(), key);
            }

            let mut ctr_blob = tx
                .prepare_cached(
                    "INSERT OR IGNORE INTO container_blobs(container_hash, payload) VALUES (?1, ?2)",
                )
                .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
            let mut ctr_delta = tx
                .prepare_cached(
                    "INSERT OR REPLACE INTO snapshot_ctr_deltas(snapshot_id, container_id, container_hash, path_meta) \
                     VALUES (?1, ?2, ?3, ?4)",
                )
                .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
            for (ctr_id, ctr) in delta_containers {
                let bytes = encode_blob(ctr)?;
                ctr_blob
                    .execute(params![ctr.container_hash, bytes])
                    .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
                ctr_delta
                    .execute(params![
                        new_snapshot_id,
                        ctr_id,
                        ctr.container_hash,
                        ctr.path_meta
                    ])
                    .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
            }
            // Tombstone rows for deleted containers (keep the old `path_meta` for diagnostics).
            for ctr_id in deleted_containers {
                if delta_containers.contains_key(ctr_id) {
                    return Err(StoreError::Backend(format!(
                        "container `{ctr_id}` is both written and deleted in one delta"
                    )));
                }
                let old_path: String = Self::resolve_ctr_hash(tx, parent_snapshot_id, ctr_id)?
                    .map(|ch| Self::load_ctr_blob(tx, &ch).map(|c| c.path_meta))
                    .transpose()?
                    .unwrap_or_default();
                ctr_delta
                    .execute(params![new_snapshot_id, ctr_id, CTR_TOMBSTONE, old_path])
                    .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
            }
        }

        // The `snapshot_sym_deltas` / `snapshot_ctr_deltas` rows above ARE the delta manifest.
        tx.execute(
            "INSERT OR IGNORE INTO snapshots(snapshot_id, parent_snapshot_id, sym_hashes, ctr_hashes) VALUES (?1, ?2, ?3, ?3)",
            params![new_snapshot_id, parent_snapshot_id, EMPTY_MANIFEST],
        )
        .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;

        // Persist the immutable commit.
        let cid = commit.commit_id.clone();
        let cjson = serde_json::to_string(commit).map_err(codec_err)?;
        tx.execute(
            "INSERT OR IGNORE INTO commits(commit_id, payload) VALUES (?1, ?2)",
            params![cid, cjson],
        )
        .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
        Ok(blob_keys)
    }

    pub(crate) fn publish_delta_ref_in_tx(
        tx: &rusqlite::Transaction<'_>,
        delta: DeltaCommit<'_>,
        blob_keys: &BTreeMap<SymbolId, String>,
    ) -> Result<(), StoreError> {
        let DeltaCommit {
            ref_name,
            expected_parent_commit,
            parent_snapshot_id,
            new_snapshot_id,
            commit,
            delta_symbols,
            delta_containers,
            deleted_containers,
            pins,
            ..
        } = delta;
        let updated = tx
            .execute(
                "UPDATE refs SET commit_id = ?2 WHERE name = ?1 AND commit_id = ?3",
                params![ref_name, commit.commit_id, expected_parent_commit],
            )
            .map_err(|e| StoreError::RefNotFound(e.to_string()))?;
        if updated != 1 {
            Self::check_delta_ref_in_tx(tx, delta)?;
            return Err(backend("ref CAS did not update a row"));
        }

        // Atomically move the HEAD index along (`SACE.Delta.head_index_coherent`) in O(k):
        //    never a full `head_*` copy, whichever refs stay behind (#74, #77).
        //    - The new snapshot is already materialized (another ref sits there): share it.
        //    - Pre-#74 per-ref copies at the parent: take one (the ref's own if any), the rest
        //      stay; overlays over the taken copy move to a remaining one.
        //    - `PRIMARY_REF` does not stay behind: the parent's materialized index advances in
        //      place. Overlays over it adopt the pre-images first, and refs left at the parent
        //      (or, #284, a pin other than the committing tx's own) get ONE overlay holding
        //      exactly those pre-images, shared by every pin on the parent.
        //    - `PRIMARY_REF` stays behind (a branch diverges from `main`): unless an overlay
        //      already serves the new snapshot, the branch gets an O(k) overlay over the index.
        //    - The parent is served by an overlay: it moves along (copied first when other refs
        //      or foreign pins stay behind on it); one that outgrew its base is materialized.
        //    - The parent has no index (legacy database): materialize the new snapshot.
        let parent_keys = Self::index_keys_at(tx, parent_snapshot_id)?;
        let left_behind = Self::refs_at_snapshot(tx, parent_snapshot_id)?;
        let parent_pinned = Self::foreign_pin_on(tx, parent_snapshot_id, pins)?;
        if !Self::index_keys_at(tx, new_snapshot_id)?.is_empty() {
            // Shared in O(1).
        } else if let [first, .., last] = parent_keys.as_slice() {
            let taken = parent_keys
                .iter()
                .find(|k| k.as_str() == ref_name)
                .unwrap_or(last);
            let keep = if taken == first { last } else { first };
            tx.execute(
                "UPDATE head_overlays SET base_key = ?2 WHERE base_key = ?1",
                params![taken, keep],
            )
            .map_err(backend)?;
            Self::apply_delta_to_head_in_tx(
                tx,
                taken,
                parent_snapshot_id,
                new_snapshot_id,
                delta_symbols,
                delta_containers,
                deleted_containers,
                blob_keys,
            )?;
        } else if let [key] = parent_keys.as_slice()
            && !left_behind.contains(PRIMARY_REF)
        {
            let stayer = match left_behind.iter().next() {
                Some(stayer) => Some(stayer.as_str()),
                None if parent_pinned && !Self::overlay_serves(tx, parent_snapshot_id)? => {
                    Some(PIN_OVERLAY_KEY)
                }
                None => None,
            };
            if let Some(stayer) = stayer {
                let ov = Self::fresh_index_key(tx, stayer)?;
                Self::register_overlay_in_tx(tx, &ov, key, parent_snapshot_id)?;
            }
            Self::rebase_overlays_in_tx(
                tx,
                key,
                delta_symbols,
                delta_containers,
                deleted_containers,
            )?;
            Self::apply_delta_to_head_in_tx(
                tx,
                key,
                parent_snapshot_id,
                new_snapshot_id,
                delta_symbols,
                delta_containers,
                deleted_containers,
                blob_keys,
            )?;
        } else if Self::head_idx(tx, new_snapshot_id)?.is_some() {
            // An overlay already serves the new snapshot: shared in O(1).
        } else if let Some(HeadIdx { key: base, ov }) = Self::head_idx(tx, parent_snapshot_id)? {
            let target = match ov {
                Some(ov) if left_behind.is_empty() && !parent_pinned => ov,
                ov => {
                    let target = Self::fresh_index_key(tx, ref_name)?;
                    Self::register_overlay_in_tx(tx, &target, &base, new_snapshot_id)?;
                    if let Some(ov) = ov {
                        Self::copy_overlay_in_tx(tx, &ov, &target, &base)?;
                    }
                    target
                }
            };
            Self::register_overlay_in_tx(tx, &target, &base, new_snapshot_id)?;
            Self::apply_delta_to_overlay_in_tx(
                tx,
                &target,
                &base,
                delta_symbols,
                delta_containers,
                deleted_containers,
                blob_keys,
            )?;
            Self::materialize_large_overlay_in_tx(tx, &target, &base, new_snapshot_id)?;
        } else {
            let key = Self::fresh_index_key(tx, ref_name)?;
            Self::rebuild_head_index_in_tx(tx, &key, new_snapshot_id)?;
        }
        Self::prune_head_indexes_in_tx(tx, Dedupe::At(parent_snapshot_id))?;
        Ok(())
    }

    /// The body of [`ObjectStore::cas_ref`] inside the caller's open `IMMEDIATE` transaction.
    pub(crate) fn cas_ref_in(
        tx: &rusqlite::Transaction<'_>,
        name: &str,
        expected: Option<&str>,
        new_commit: &str,
    ) -> Result<(), StoreError> {
        let current: Option<String> = tx
            .query_row(
                "SELECT commit_id FROM refs WHERE name = ?1",
                params![name],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| StoreError::RefNotFound(e.to_string()))?;

        if current.as_deref() != expected {
            return Err(StoreError::CasFailed {
                ref_name: name.to_string(),
                expected: expected.map(ToString::to_string),
                actual: current,
            });
        }

        let old_head = match current.as_deref() {
            Some(cid) => Self::commit_snapshot(tx, cid)?,
            None => None,
        };
        tx.execute(
            "INSERT INTO refs(name, commit_id) VALUES (?1, ?2) ON CONFLICT(name) DO UPDATE SET commit_id = excluded.commit_id",
            params![name, new_commit],
        )
        .map_err(|e| StoreError::RefNotFound(e.to_string()))?;

        // Synchronize materialized HEAD indexes (`head_symbols`, `head_containers`, `head_edges`,
        // FTS5), shared zero-copy by every ref at the same snapshot (#74).
        if let Some(new_head) = Self::commit_snapshot(tx, new_commit)? {
            Self::repoint_head_index_in_tx(tx, name, old_head.as_deref(), &new_head)?;
        }

        Ok(())
    }

    /// One-time cleanup of the pre-#246 `sync_from_git` recovery rows: `git_ref_cursors` entries
    /// keyed `\0sace.git-sync:<commit>:<ref>`, written before every Git-sync CAS and never
    /// collected. Git syncs now land atomically ([`ObjectStore::commit_git_sync`]) and never write
    /// such a row. A leftover whose commit is still its ref's HEAD while the ref's cursor lags (a
    /// crash between the old CAS and its cursor write) is promoted to that cursor first, exactly
    /// as the old lazy recovery would have; every leftover is then deleted. Idempotent and O(1)
    /// once clean.
    pub(crate) fn retire_legacy_git_sync_intents(conn: &mut Connection) -> Result<(), StoreError> {
        const PREFIX: &str = "\0sace.git-sync:";
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(backend)?;
        let legacy: Vec<(String, String, String)> = {
            // `ref_name` is never NUL-prefixed otherwise; compare bytes so no SQL text function
            // ever sees the embedded NUL.
            let mut stmt = tx
                .prepare(
                    "SELECT ref_name, git_sha, commit_id FROM git_ref_cursors \
                     WHERE substr(CAST(ref_name AS BLOB), 1, 1) = X'00'",
                )
                .map_err(backend)?;
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .map_err(backend)?
                .collect::<Result<_, _>>()
                .map_err(backend)?
        };
        for (key, sha, commit) in &legacy {
            let Some((intent_commit, ref_name)) = key
                .strip_prefix(PREFIX)
                .and_then(|rest| rest.split_once(':'))
            else {
                continue;
            };
            if intent_commit != commit {
                continue;
            }
            let head: Option<String> = tx
                .query_row(
                    "SELECT commit_id FROM refs WHERE name = ?1",
                    params![ref_name],
                    |r| r.get(0),
                )
                .optional()
                .map_err(backend)?;
            let cursor: Option<String> = tx
                .query_row(
                    "SELECT commit_id FROM git_ref_cursors WHERE ref_name = ?1",
                    params![ref_name],
                    |r| r.get(0),
                )
                .optional()
                .map_err(backend)?;
            if head.as_deref() == Some(commit.as_str())
                && cursor.is_some()
                && cursor.as_deref() != Some(commit.as_str())
            {
                Self::record_git_sha_in(&tx, sha, commit)?;
                Self::record_git_ref_cursor_in(&tx, ref_name, sha, commit)?;
            }
        }
        for (key, _, _) in &legacy {
            tx.execute(
                "DELETE FROM git_ref_cursors WHERE ref_name = ?1",
                params![key],
            )
            .map_err(backend)?;
        }
        tx.commit().map_err(backend)?;
        Ok(())
    }

    /// Upsert `git_sha` (normalized) -> `commit_id` on `conn` (a connection or open transaction).
    pub(crate) fn record_git_sha_in(
        conn: &Connection,
        sha: &str,
        commit_id: &str,
    ) -> Result<(), StoreError> {
        conn.execute(
            "INSERT INTO git_commits(git_sha, commit_id) VALUES (?1, ?2) \
             ON CONFLICT(git_sha) DO UPDATE SET commit_id = excluded.commit_id",
            params![sha, commit_id],
        )
        .map_err(backend)?;
        Ok(())
    }

    /// Upsert the Git cursor of `ref_name` on `conn` (a connection or open transaction).
    pub(crate) fn record_git_ref_cursor_in(
        conn: &Connection,
        ref_name: &str,
        sha: &str,
        commit_id: &str,
    ) -> Result<(), StoreError> {
        conn.execute(
            "INSERT INTO git_ref_cursors(ref_name, git_sha, commit_id) VALUES (?1, ?2, ?3) \
             ON CONFLICT(ref_name) DO UPDATE SET git_sha = excluded.git_sha, \
             commit_id = excluded.commit_id",
            params![ref_name, sha, commit_id],
        )
        .map_err(backend)?;
        Ok(())
    }
}

impl SqliteStore {
    /// Resolve a single symbol's live `version_hash` along an already-loaded delta chain
    /// (`[snapshot_id, ..., base_snapshot_id]`) without loading or decompressing any blob.
    pub(crate) fn resolve_alive_version_hash(
        conn: &Connection,
        chain: &[SnapshotId],
        symbol_id: &str,
    ) -> Result<Option<String>, StoreError> {
        let (base_id, deltas) = chain
            .split_last()
            .ok_or_else(|| StoreError::SnapshotNotFound(symbol_id.to_string()))?;
        let mut delta_stmt = conn
            .prepare_cached(
                "SELECT version_hash, alive FROM snapshot_sym_deltas                  WHERE snapshot_id = ?1 AND symbol_id = ?2",
            )
            .map_err(backend)?;
        for d_sid in deltas {
            if let Some((hash, alive)) = delta_stmt
                .query_row(params![d_sid, symbol_id], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? != 0))
                })
                .optional()
                .map_err(backend)?
            {
                return Ok(alive.then_some(hash));
            }
        }
        let base_row = conn
            .query_row(
                "SELECT version_hash, alive FROM snapshot_symbols                  WHERE snapshot_id = ?1 AND symbol_id = ?2",
                params![base_id, symbol_id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? != 0)),
            )
            .optional()
            .map_err(backend)?;
        Ok(base_row.and_then(|(hash, alive)| alive.then_some(hash)))
    }

    /// Materialize only `(symbol_id -> live version_hash)` from `SQLite` index rows for a snapshot
    /// chain (zero blob decompression; fallback when two snapshots have no shared delta ancestor).
    pub(crate) fn alive_symbol_hashes(
        conn: &Connection,
        chain: &[SnapshotId],
    ) -> Result<BTreeMap<SymbolId, String>, StoreError> {
        let (base_id, deltas) = chain
            .split_last()
            .ok_or_else(|| StoreError::SnapshotNotFound("empty delta chain".into()))?;
        let mut map: BTreeMap<SymbolId, String> = BTreeMap::new();
        {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT symbol_id, version_hash FROM snapshot_symbols                      WHERE snapshot_id = ?1 AND alive != 0",
                )
                .map_err(backend)?;
            let rows = stmt
                .query_map(params![base_id], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
                .map_err(backend)?;
            for row in rows {
                let (sid, hash) = row.map_err(backend)?;
                map.insert(sid, hash);
            }
        }
        {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT symbol_id, version_hash, alive FROM snapshot_sym_deltas                      WHERE snapshot_id = ?1",
                )
                .map_err(backend)?;
            for d_sid in deltas.iter().rev() {
                let rows = stmt
                    .query_map(params![d_sid], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, i64>(2)? != 0,
                        ))
                    })
                    .map_err(backend)?;
                for row in rows {
                    let (sid, hash, alive) = row.map_err(backend)?;
                    if alive {
                        map.insert(sid, hash);
                    } else {
                        map.remove(&sid);
                    }
                }
            }
        }
        Ok(map)
    }

    /// Compute exact `(symbol_id, Added|Modified|Removed)` differences between two snapshots in
    /// deterministic `SymbolId` order without loading full [`Snapshot`]s or decompressing symbol
    /// blobs (issue #301). When `before_snapshot_id` and `after_snapshot_id` share a delta-chain
    /// ancestor, runs in O(k) over only the symbols touched since their LCA.
    /// Strip the optional `~<16hex>` blob-key disambiguator written by `symbol_blob_key`
    /// when two `SymbolVersion`s share a semantic `version_hash` but differ in unhashed metadata.
    pub(crate) fn semantic_version_hash(blob_key: &str) -> &str {
        blob_key.split_once('~').map_or(blob_key, |(hash, _)| hash)
    }

    pub(crate) fn diff_symbol_changes_impl(
        &self,
        before_snapshot_id: &str,
        after_snapshot_id: &str,
    ) -> Result<Vec<(SymbolId, SymbolDiffKind)>, StoreError> {
        if before_snapshot_id == after_snapshot_id {
            return Ok(Vec::new());
        }
        let conn = self.read_conn();
        let before_chain = Self::delta_chain(&conn, before_snapshot_id)?;
        let after_chain = Self::delta_chain(&conn, after_snapshot_id)?;

        let before_set: BTreeSet<&str> = before_chain.iter().map(String::as_str).collect();
        if let Some(after_lca_idx) = after_chain
            .iter()
            .position(|id| before_set.contains(id.as_str()))
        {
            let lca_id = &after_chain[after_lca_idx];
            let before_lca_idx = before_chain
                .iter()
                .position(|id| id == lca_id)
                .unwrap_or(before_chain.len());
            let mut candidates: BTreeSet<SymbolId> = BTreeSet::new();
            {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT symbol_id FROM snapshot_sym_deltas WHERE snapshot_id = ?1",
                    )
                    .map_err(backend)?;
                for snap_id in before_chain[..before_lca_idx]
                    .iter()
                    .chain(after_chain[..after_lca_idx].iter())
                {
                    let rows = stmt
                        .query_map(params![snap_id], |r| r.get::<_, String>(0))
                        .map_err(backend)?;
                    for row in rows {
                        candidates.insert(row.map_err(backend)?);
                    }
                }
            }
            let mut out = Vec::new();
            for sid in candidates {
                let old = Self::resolve_alive_version_hash(&conn, &before_chain, &sid)?;
                let new = Self::resolve_alive_version_hash(&conn, &after_chain, &sid)?;
                match (old, new) {
                    (None, Some(_)) => out.push((sid, SymbolDiffKind::Added)),
                    (Some(_), None) => out.push((sid, SymbolDiffKind::Removed)),
                    (Some(a), Some(b))
                        if Self::semantic_version_hash(&a) != Self::semantic_version_hash(&b) =>
                    {
                        out.push((sid, SymbolDiffKind::Modified));
                    }
                    _ => {}
                }
            }
            return Ok(out);
        }

        let before_map = Self::alive_symbol_hashes(&conn, &before_chain)?;
        let after_map = Self::alive_symbol_hashes(&conn, &after_chain)?;
        let all_ids: BTreeSet<&str> = before_map
            .keys()
            .chain(after_map.keys())
            .map(String::as_str)
            .collect();
        let mut out = Vec::new();
        for sid in all_ids {
            match (before_map.get(sid), after_map.get(sid)) {
                (None, Some(_)) => out.push((sid.to_owned(), SymbolDiffKind::Added)),
                (Some(_), None) => out.push((sid.to_owned(), SymbolDiffKind::Removed)),
                (Some(a), Some(b))
                    if Self::semantic_version_hash(a) != Self::semantic_version_hash(b) =>
                {
                    out.push((sid.to_owned(), SymbolDiffKind::Modified));
                }
                _ => {}
            }
        }
        Ok(out)
    }
}
