//! Delta-chain walks, historical snapshot resolution, and symbol/container blob loading.

use crate::codec::{CTR_TOMBSTONE, MASK_CTR, decode_blob, trigram_and_query};
use crate::{MASK_SYM, SqliteStore, backend};
use rusqlite::{Connection, OptionalExtension, params};
use sace_engine::StoreError;
use sace_model::{Container, SnapshotId, SymbolId, SymbolVersion, VersionHash};
use std::collections::{BTreeMap, BTreeSet};

impl SqliteStore {
    /// Walk `snapshots.parent_snapshot_id` from `snapshot_id` down to its base snapshot.
    /// Returns `[snapshot_id, parent, ..., base_snapshot_id]` (newest first).
    pub(crate) fn delta_chain(
        conn: &Connection,
        snapshot_id: &str,
    ) -> Result<Vec<SnapshotId>, StoreError> {
        let mut chain = Vec::new();
        let mut cur = snapshot_id.to_string();
        let mut stmt = conn
            .prepare_cached("SELECT parent_snapshot_id FROM snapshots WHERE snapshot_id = ?1")
            .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
        for _ in 0..4096 {
            let row: Option<Option<String>> = stmt
                .query_row(params![cur], |r| r.get(0))
                .optional()
                .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
            let Some(parent_opt) = row else {
                return Err(StoreError::SnapshotNotFound(cur));
            };
            chain.push(cur);
            match parent_opt {
                Some(p) => cur = p,
                None => return Ok(chain),
            }
        }
        Err(StoreError::SnapshotNotFound(
            "delta chain cycle or overflow".into(),
        ))
    }

    /// Resolve ONE symbol's `version_hash` at ANY snapshot (O(1) on HEAD, O(depth) on historical delta).
    pub(crate) fn resolve_sym_hash(
        conn: &Connection,
        snapshot_id: &str,
        symbol_id: &str,
    ) -> Result<Option<VersionHash>, StoreError> {
        if let Some(idx) = Self::head_idx(conn, snapshot_id)? {
            let key = Self::row_key(conn, &idx, MASK_SYM, symbol_id)?;
            return conn
                .query_row(
                    "SELECT version_hash FROM head_symbols WHERE ref_name = ?1 AND symbol_id = ?2",
                    params![key, symbol_id],
                    |r| r.get::<_, String>(0),
                )
                .optional()
                .map_err(|e| StoreError::SnapshotNotFound(e.to_string()));
        }
        let chain = Self::delta_chain(conn, snapshot_id)?;
        Self::resolve_sym_hash_on_chain(conn, &chain, symbol_id)
    }

    pub(crate) fn resolve_sym_hash_on_chain(
        conn: &Connection,
        chain: &[SnapshotId],
        symbol_id: &str,
    ) -> Result<Option<VersionHash>, StoreError> {
        let (base_id, deltas) = chain
            .split_last()
            .ok_or_else(|| StoreError::SnapshotNotFound("missing base snapshot".into()))?;
        let mut d_stmt = conn
            .prepare_cached(
                "SELECT version_hash FROM snapshot_sym_deltas WHERE snapshot_id = ?1 AND symbol_id = ?2",
            )
            .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
        for d_sid in deltas {
            if let Some(vh) = d_stmt
                .query_row(params![d_sid, symbol_id], |r| r.get::<_, String>(0))
                .optional()
                .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?
            {
                return Ok(Some(vh));
            }
        }
        conn.query_row(
            "SELECT version_hash FROM snapshot_symbols WHERE snapshot_id = ?1 AND symbol_id = ?2",
            params![base_id, symbol_id],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))
    }

    /// Find a materialized descendant and the position of the requested snapshot in its chain.
    /// Body grep additionally requires a current body index on the descendant.
    pub(crate) fn indexed_descendant(
        conn: &Connection,
        snapshot_id: &str,
        needs_body_index: bool,
    ) -> Result<Option<(String, Vec<SnapshotId>, usize)>, StoreError> {
        let mut indexes = conn
            .prepare_cached(
                "SELECT h.ref_name, h.snapshot_id FROM head_refs_synced h \
             WHERE NOT ?1 OR EXISTS (SELECT 1 FROM head_bodies_fts_synced f \
             WHERE f.ref_name = h.ref_name AND f.snapshot_id = h.snapshot_id) ORDER BY h.ref_name",
            )
            .map_err(backend)?;
        let mut rows = indexes.query(params![needs_body_index]).map_err(backend)?;
        while let Some(row) = rows.next().map_err(backend)? {
            let key: String = row.get(0).map_err(backend)?;
            let head: String = row.get(1).map_err(backend)?;
            let chain = Self::delta_chain(conn, &head)?;
            if let Some(depth) = chain.iter().position(|id| id == snapshot_id) {
                return Ok(Some((key, chain, depth)));
            }
        }
        Ok(None)
    }

    /// Every historical match either still matches on HEAD or changed in an intervening delta.
    pub(crate) fn historical_symbol_candidates(
        conn: &Connection,
        sql: &str,
        key: &str,
        query: &str,
        newer: &[SnapshotId],
    ) -> Result<BTreeSet<SymbolId>, StoreError> {
        let mut hits = conn.prepare_cached(sql).map_err(backend)?;
        let mut ids = hits
            .query_map(params![query, key], |r| r.get::<_, String>(0))
            .map_err(backend)?
            .collect::<Result<BTreeSet<_>, _>>()
            .map_err(backend)?;
        let mut deltas = conn
            .prepare_cached("SELECT symbol_id FROM snapshot_sym_deltas WHERE snapshot_id = ?1")
            .map_err(backend)?;
        for id in newer {
            for sid in deltas
                .query_map(params![id], |r| r.get::<_, String>(0))
                .map_err(backend)?
            {
                ids.insert(sid.map_err(backend)?);
            }
        }
        Ok(ids)
    }

    pub(crate) fn grep_ancestor(
        conn: &Connection,
        snapshot_id: &str,
        pattern: &str,
        prefix: &str,
        limit: usize,
    ) -> Result<Option<Vec<SymbolVersion>>, StoreError> {
        let Some((key, chain, depth)) = Self::indexed_descendant(conn, snapshot_id, true)? else {
            return Ok(None);
        };
        let ids = Self::historical_symbol_candidates(
            conn,
            "SELECT m.symbol_id FROM head_bodies_fts f \
             CROSS JOIN head_bodies_fts_ids m ON m.id = f.rowid \
             WHERE head_bodies_fts MATCH ?1 AND m.ref_name = ?2",
            &key,
            &trigram_and_query(pattern),
            &chain[..depth],
        )?;
        let mut out = Vec::new();
        let mut matching_containers = BTreeMap::new();
        for sid in ids {
            let Some(hash) = Self::resolve_sym_hash_on_chain(conn, &chain[depth..], &sid)? else {
                continue;
            };
            let sv = Self::load_sym_blob(conn, &hash)?;
            if !sv.alive || !sv.body.contains(pattern) {
                continue;
            }
            if !prefix.is_empty() {
                let matches = if let Some(matches) = matching_containers.get(&sv.container_id) {
                    *matches
                } else {
                    let matches =
                        Self::resolve_ctr_hash_on_chain(conn, &chain[depth..], &sv.container_id)?
                            .map(|hash| Self::load_ctr_blob(conn, &hash))
                            .transpose()?
                            .is_some_and(|c| c.path_meta.starts_with(prefix));
                    matching_containers.insert(sv.container_id.clone(), matches);
                    matches
                };
                if !matches {
                    continue;
                }
            }
            out.push(sv);
            if out.len() == limit {
                break;
            }
        }
        Ok(Some(out))
    }

    pub(crate) fn grep_unindexed_history(
        conn: &Connection,
        snapshot_id: &str,
        pattern: &str,
        limit: usize,
    ) -> Result<Vec<SymbolVersion>, StoreError> {
        let chain = Self::delta_chain(conn, snapshot_id)?;
        let order: Vec<&str> = chain.iter().rev().map(String::as_str).collect();
        let (hashes, _) = Self::manifest_from_index(conn, &order)?;
        let mut out = Vec::new();
        for hash in hashes.into_values() {
            let sv = Self::load_sym_blob(conn, &hash)?;
            if sv.alive && sv.body.contains(pattern) {
                out.push(sv);
                if out.len() == limit {
                    break;
                }
            }
        }
        Ok(out)
    }

    /// Resolve ONE container's `container_hash` at ANY snapshot (O(1) on HEAD, O(depth) on historical delta).
    pub(crate) fn resolve_ctr_hash(
        conn: &Connection,
        snapshot_id: &str,
        container_id: &str,
    ) -> Result<Option<String>, StoreError> {
        if let Some(idx) = Self::head_idx(conn, snapshot_id)? {
            let key = Self::row_key(conn, &idx, MASK_CTR, container_id)?;
            return conn
                .query_row(
                    "SELECT container_hash FROM head_containers WHERE ref_name = ?1 AND container_id = ?2",
                    params![key, container_id],
                    |r| r.get::<_, String>(0),
                )
                .optional()
                .map_err(|e| StoreError::SnapshotNotFound(e.to_string()));
        }
        let chain = Self::delta_chain(conn, snapshot_id)?;
        Self::resolve_ctr_hash_on_chain(conn, &chain, container_id)
    }

    pub(crate) fn resolve_ctr_hash_on_chain(
        conn: &Connection,
        chain: &[SnapshotId],
        container_id: &str,
    ) -> Result<Option<String>, StoreError> {
        let (base_id, deltas) = chain
            .split_last()
            .ok_or_else(|| StoreError::SnapshotNotFound("missing base snapshot".into()))?;
        let mut d_stmt = conn
            .prepare_cached(
                "SELECT container_hash FROM snapshot_ctr_deltas WHERE snapshot_id = ?1 AND container_id = ?2",
            )
            .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
        for d_sid in deltas {
            if let Some(ch) = d_stmt
                .query_row(params![d_sid, container_id], |r| r.get::<_, String>(0))
                .optional()
                .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?
            {
                return Ok((ch != CTR_TOMBSTONE).then_some(ch));
            }
        }
        conn.query_row(
            "SELECT container_hash FROM snapshot_containers WHERE snapshot_id = ?1 AND container_id = ?2",
            params![base_id, container_id],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))
    }

    /// Each historical path index supplies candidates, rechecked against the latest row
    /// at the requested snapshot. A directory-existence query only needs the first live hit.
    pub(crate) fn historical_containers(
        conn: &Connection,
        snapshot_id: &str,
        prefix: &str,
        limit: usize,
    ) -> Result<Vec<Container>, StoreError> {
        let chain = Self::delta_chain(conn, snapshot_id)?;
        let (base, deltas) = chain
            .split_last()
            .ok_or_else(|| StoreError::SnapshotNotFound(snapshot_id.to_string()))?;
        let upper = Self::prefix_upper_bound(prefix);
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for (id, table) in deltas
            .iter()
            .map(|id| (id, "snapshot_ctr_deltas"))
            .chain(std::iter::once((base, "snapshot_containers")))
        {
            let range = if upper.is_some() {
                "AND path_meta < ?3"
            } else {
                "AND ?3 IS NULL"
            };
            let mut stmt = conn
                .prepare_cached(&format!(
                    "SELECT container_id FROM {table} WHERE snapshot_id = ?1 AND path_meta >= ?2 {range}"
                ))
                .map_err(backend)?;
            let mut rows = stmt.query(params![id, prefix, upper]).map_err(backend)?;
            while let Some(row) = rows.next().map_err(backend)? {
                let cid: String = row.get(0).map_err(backend)?;
                if seen.insert(cid.clone())
                    && let Some(hash) = Self::resolve_ctr_hash_on_chain(conn, &chain, &cid)?
                    && let Ok(container) = Self::load_ctr_blob(conn, &hash)
                    && container.path_meta.starts_with(prefix)
                {
                    out.push(container);
                    if out.len() == limit {
                        return Ok(out);
                    }
                }
            }
        }
        out.sort_by(|a, b| a.container_id.cmp(&b.container_id));
        Ok(out)
    }

    pub(crate) fn load_sym_blob(conn: &Connection, vh: &str) -> Result<SymbolVersion, StoreError> {
        let bytes: Vec<u8> = conn
            .query_row(
                "SELECT payload FROM symbol_blobs WHERE version_hash = ?1",
                params![vh],
                |r| r.get(0),
            )
            .map_err(|_| StoreError::SnapshotNotFound(format!("missing symbol blob {vh}")))?;
        decode_blob(&bytes)
    }

    /// Storage key of `sv`'s blob. Normally its `version_hash`; but `version_hash` deliberately
    /// does not cover `refs`, `sym_ver` or commit provenance, so a record that differs ONLY there
    /// (e.g. refs re-extracted after an imports edit, a re-committed body) would otherwise be
    /// silently dropped by `INSERT OR IGNORE` in favour of the older blob. Such a record gets the
    /// key `<version_hash>~<content hash prefix>` instead; every reader resolves blobs through the
    /// stored key column, so legacy rows and the common case stay byte-identical.
    pub(crate) fn symbol_blob_key(
        conn: &Connection,
        sv: &SymbolVersion,
    ) -> Result<String, StoreError> {
        let existing: Option<Vec<u8>> = conn
            .prepare_cached("SELECT payload FROM symbol_blobs WHERE version_hash = ?1")
            .map_err(backend)?
            .query_row(params![sv.version_hash], |r| r.get(0))
            .optional()
            .map_err(backend)?;
        match existing {
            Some(bytes) if decode_blob::<SymbolVersion>(&bytes)? != *sv => {
                Ok(Self::colliding_symbol_blob_key(sv))
            }
            _ => Ok(sv.version_hash.clone()),
        }
    }

    pub(crate) fn colliding_symbol_blob_key(sv: &SymbolVersion) -> String {
        format!(
            "{}~{}",
            sv.version_hash,
            &sace_model::content_hash(sv)[..16]
        )
    }

    pub(crate) fn load_ctr_blob(conn: &Connection, ch: &str) -> Result<Container, StoreError> {
        let bytes: Vec<u8> = conn
            .query_row(
                "SELECT payload FROM container_blobs WHERE container_hash = ?1",
                params![ch],
                |r| r.get(0),
            )
            .map_err(|_| StoreError::SnapshotNotFound(format!("missing container blob {ch}")))?;
        decode_blob(&bytes)
    }
}
