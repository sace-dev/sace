//! `ObjectStore` container, reverse-caller, scope-collision, and closure query methods.

use super::decode_snapshot_blobs;
use crate::codec::{
    CTR_TOMBSTONE, MASK_CTR, MAX_CHANGED_DELTA_STEPS, decode_blob, decoded_blob_bytes,
};
use crate::{MASK_SYM, SqliteStore, backend};
use rusqlite::{Connection, OptionalExtension, params};
use sace_engine::{ObjectStore, StoreError};
use sace_model::{Container, ContainerId, EdgeKind, ScopeKey, Snapshot, SymbolId, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};

impl SqliteStore {
    pub(crate) fn os_visit_live_snapshot_symbols(
        &self,
        snapshot_id: &str,
        visit: &mut dyn FnMut(SymbolVersion),
    ) -> Result<(), StoreError> {
        let mut conn = self.read_conn();
        conn.pin_transaction()?;
        let Some(index) = Self::head_idx(&conn, snapshot_id)? else {
            drop(conn);
            for (_, symbol) in self.get_snapshot_shared(snapshot_id)?.live_symbols() {
                visit(symbol.clone());
            }
            return Ok(());
        };
        let (query, overlay) = match index.ov {
            Some(overlay) => (VISIT_OVERLAY_SYMBOLS, Some(overlay)),
            None => (VISIT_MATERIALIZED_SYMBOLS, None),
        };
        let mut stmt = conn.prepare_cached(query).map_err(backend)?;
        let mut rows = if let Some(overlay) = overlay {
            stmt.query(params![index.key, overlay, MASK_SYM])
        } else {
            stmt.query(params![index.key])
        }
        .map_err(backend)?;
        visit_indexed_payloads(&mut rows, visit)
    }

    pub(crate) fn os_visit_live_symbol_names(
        &self,
        snapshot_id: &str,
        visit: &mut dyn FnMut(&str, &str, &str),
    ) -> Result<(), StoreError> {
        let mut conn = self.read_conn();
        conn.pin_transaction()?;
        let Some(index) = Self::head_idx(&conn, snapshot_id)? else {
            drop(conn);
            return self.os_visit_live_snapshot_symbols(snapshot_id, &mut |symbol| {
                visit(
                    &symbol.symbol_id,
                    &symbol.display_name,
                    &symbol.container_id,
                );
            });
        };
        let query = if index.ov.is_some() {
            VISIT_OVERLAY_SYMBOL_NAMES
        } else {
            VISIT_MATERIALIZED_SYMBOL_NAMES
        };
        let mut stmt = conn.prepare_cached(query).map_err(backend)?;
        let mut rows = if let Some(overlay) = index.ov {
            stmt.query(params![index.key, overlay, MASK_SYM])
        } else {
            stmt.query(params![index.key])
        }
        .map_err(backend)?;

        while let Some(row) = rows.next().map_err(backend)? {
            let name = |column| {
                row.get_ref(column)
                    .map_err(backend)?
                    .as_str()
                    .map_err(backend)
            };
            visit(name(0)?, name(1)?, name(2)?);
        }
        Ok(())
    }

    pub(crate) fn os_changed_containers_between(
        &self,
        base_snapshot_id: &str,
        target_snapshot_id: &str,
    ) -> Result<Option<BTreeSet<ContainerId>>, StoreError> {
        if base_snapshot_id == target_snapshot_id {
            return Ok(Some(BTreeSet::new()));
        }
        let conn = self.read_conn();
        // Caller expansion needs the O(deg) `head_edges` index of an indexed target.
        let Some(idx) = Self::head_idx(&conn, target_snapshot_id)? else {
            return Ok(None);
        };
        // 1. `target` must descend from `base` within MAX_CHANGED_DELTA_STEPS delta steps.
        let mut chain: Vec<String> = Vec::new();
        let mut cur = target_snapshot_id.to_string();
        let mut found = false;
        {
            let mut parent_stmt = conn
                .prepare_cached("SELECT parent_snapshot_id FROM snapshots WHERE snapshot_id = ?1")
                .map_err(backend)?;
            for _ in 0..MAX_CHANGED_DELTA_STEPS {
                let parent: Option<Option<String>> = parent_stmt
                    .query_row(params![cur], |r| r.get(0))
                    .optional()
                    .map_err(backend)?;
                let Some(Some(parent)) = parent else {
                    break;
                };
                chain.push(std::mem::replace(&mut cur, parent));
                if cur == base_snapshot_id {
                    found = true;
                    break;
                }
            }
        }
        if !found {
            return Ok(None);
        }
        // 2. Every container and symbol any delta layer touched (newest record first).
        let mut out: BTreeSet<ContainerId> = BTreeSet::new();
        let mut syms: BTreeMap<SymbolId, (String, String, String, bool)> = BTreeMap::new();
        {
            let mut ctr_stmt = conn
                .prepare_cached(
                    "SELECT container_id, container_hash, path_meta FROM snapshot_ctr_deltas WHERE snapshot_id = ?1",
                )
                .map_err(backend)?;
            let mut sym_stmt = conn
                .prepare_cached(
                    "SELECT symbol_id, display_name, namespace, container_id, alive \
                     FROM snapshot_sym_deltas WHERE snapshot_id = ?1",
                )
                .map_err(backend)?;
            for d in &chain {
                let rows = ctr_stmt
                    .query_map(params![d], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                        ))
                    })
                    .map_err(backend)?;
                for row in rows {
                    let (cid, hash, path) = row.map_err(backend)?;
                    // A path change re-addresses imports and `dep_order` of OTHER containers
                    // with no reverse index to find them: give up (callers diff in full).
                    if hash != CTR_TOMBSTONE
                        && let Some(bh) = Self::resolve_ctr_hash(&conn, base_snapshot_id, &cid)?
                        && Self::load_ctr_blob(&conn, &bh)?.path_meta != path
                    {
                        return Ok(None);
                    }
                    out.insert(cid);
                }
                let rows = sym_stmt
                    .query_map(params![d], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            (
                                r.get::<_, String>(1)?,
                                r.get::<_, String>(2)?,
                                r.get::<_, String>(3)?,
                                r.get::<_, i64>(4)? != 0,
                            ),
                        ))
                    })
                    .map_err(backend)?;
                for row in rows {
                    let (sid, meta) = row.map_err(backend)?;
                    syms.entry(sid).or_insert(meta);
                }
            }
        }
        // 3. Each changed symbol's container at BOTH ends (a move records only the new one), and
        //    the containers of live callers of every symbol whose name / namespace / container /
        //    liveness changed (their derived imports change).
        for (sid, new_meta) in &syms {
            out.insert(new_meta.2.clone());
            let old_meta = Self::resolve_sym_meta(&conn, base_snapshot_id, sid)?;
            if let Some(old) = &old_meta {
                out.insert(old.2.clone());
            }
            let face_changed = old_meta.as_ref().is_some_and(|old| old != new_meta);
            if face_changed {
                for caller in Self::head_callers(&conn, &idx, sid)? {
                    if let Some(c) = Self::head_live_ctr_of(&conn, &idx, &caller)? {
                        out.insert(c);
                    }
                }
            }
        }
        Ok(Some(out))
    }

    pub(crate) fn os_list_containers_in_snapshot(
        &self,
        snapshot_id: &str,
        prefix: &str,
    ) -> Result<Vec<Container>, StoreError> {
        let conn = self.read_conn();
        Self::list_containers_at(&conn, snapshot_id, prefix)
    }

    pub(crate) fn list_containers_at(
        conn: &Connection,
        snapshot_id: &str,
        prefix: &str,
    ) -> Result<Vec<Container>, StoreError> {
        if let Some(idx) = Self::head_idx(conn, snapshot_id)? {
            // Full scan, or a true B-tree range scan `[prefix, hi)` on `idx_hc_path` (< 1 ms on
            // 61k containers!), run per layer and merged in `container_id` order.
            let (sql, range) = if prefix.is_empty() {
                (
                    "SELECT b.payload FROM head_containers c \
                     JOIN container_blobs b ON b.container_hash = c.container_hash \
                     WHERE c.ref_name = ?1 ORDER BY c.container_id ASC",
                    Vec::new(),
                )
            } else if let Some(hi) = Self::prefix_upper_bound(prefix) {
                (
                    "SELECT b.payload FROM head_containers c \
                     JOIN container_blobs b ON b.container_hash = c.container_hash \
                     WHERE c.ref_name = ?1 AND c.path_meta >= ?2 AND c.path_meta < ?3 \
                     ORDER BY c.container_id ASC",
                    vec![prefix.to_string(), hi],
                )
            } else {
                return Ok(Vec::new());
            };
            let args = |key: &str| {
                rusqlite::params_from_iter(std::iter::once(key.to_string()).chain(range.clone()))
            };
            let mut stmt = conn
                .prepare_cached(sql)
                .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
            let ov_rows: Vec<Container> = match idx.ov.as_deref() {
                Some(ov) => Self::decoded_rows(&mut stmt, args(ov))?,
                None => Vec::new(),
            };
            let masked = Self::masked_ids(conn, &idx, MASK_CTR)?;
            let mut rows = stmt
                .query(args(&idx.key))
                .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
            let mut out = Vec::new();
            Self::merge_layers(
                || Self::next_decoded(&mut rows),
                ov_rows,
                Self::ctr_id_of,
                &masked,
                |ctr| {
                    out.push(ctr);
                    Ok(true)
                },
            )?;
            return Ok(out);
        }

        Self::historical_containers(conn, snapshot_id, prefix, usize::MAX)
    }

    pub(crate) fn os_container_paths_in_snapshot(
        &self,
        snapshot_id: &str,
    ) -> Result<BTreeSet<String>, StoreError> {
        let conn = self.read_conn();
        if let Some(idx) = Self::head_idx(&conn, snapshot_id)? {
            let masked = Self::masked_ids(&conn, &idx, MASK_CTR)?;
            let mut stmt = conn
                .prepare_cached(
                    "SELECT container_id, path_meta FROM head_containers WHERE ref_name = ?1",
                )
                .map_err(backend)?;
            let mut out = BTreeSet::new();
            for (key, is_base) in std::iter::once((idx.key.as_str(), true))
                .chain(idx.ov.as_deref().map(|ov| (ov, false)))
            {
                let rows = stmt
                    .query_map(params![key], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    })
                    .map_err(backend)?;
                for row in rows {
                    let (cid, path) = row.map_err(backend)?;
                    if !(is_base && masked.contains(&cid)) {
                        out.insert(path);
                    }
                }
            }
            return Ok(out);
        }
        drop(conn);
        Ok(self
            .list_containers_in_snapshot(snapshot_id, "")?
            .into_iter()
            .map(|c| c.path_meta)
            .collect())
    }

    pub(crate) fn os_container_count_in_snapshot(
        &self,
        snapshot_id: &str,
    ) -> Result<usize, StoreError> {
        let conn = self.read_conn();
        if let Some(idx) = Self::head_idx(&conn, snapshot_id)? {
            let count = |key: &str| -> Result<i64, StoreError> {
                conn.query_row(
                    "SELECT COUNT(*) FROM head_containers WHERE ref_name = ?1",
                    params![key],
                    |r| r.get(0),
                )
                .map_err(backend)
            };
            let mut n = count(&idx.key)?;
            if let Some(ov) = idx.ov.as_deref() {
                let hidden: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM head_overlay_masks k \
                         JOIN head_containers c ON c.ref_name = ?1 AND c.container_id = k.id \
                         WHERE k.ov_key = ?2 AND k.kind = ?3",
                        params![idx.key, ov, MASK_CTR],
                        |r| r.get(0),
                    )
                    .map_err(backend)?;
                n = n - hidden + count(ov)?;
            }
            return Ok(usize::try_from(n).unwrap_or(0));
        }
        drop(conn);
        Ok(self.list_containers_in_snapshot(snapshot_id, "")?.len())
    }

    pub(crate) fn os_container_members_in_snapshot(
        &self,
        snapshot_id: &str,
        container_id: &str,
    ) -> Result<Vec<SymbolVersion>, StoreError> {
        let conn = self.read_conn();
        Self::container_members_at(&conn, snapshot_id, container_id)
    }

    pub(crate) fn container_members_at(
        conn: &Connection,
        snapshot_id: &str,
        container_id: &str,
    ) -> Result<Vec<SymbolVersion>, StoreError> {
        if let Some(idx) = Self::head_idx(conn, snapshot_id)? {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT b.payload FROM head_symbols s INDEXED BY idx_hs_ctr \
                     JOIN symbol_blobs b ON b.version_hash = s.version_hash \
                     WHERE s.ref_name = ?1 AND s.container_id = ?2 AND s.alive = 1",
                )
                .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
            let mut out: Vec<SymbolVersion> =
                Self::decoded_rows(&mut stmt, params![idx.key, container_id])?;
            if let Some(ov) = idx.ov.as_deref() {
                let masked = Self::masked_ids(conn, &idx, MASK_SYM)?;
                out.retain(|sv| !masked.contains(&sv.symbol_id));
                out.extend(Self::decoded_rows::<SymbolVersion>(
                    &mut stmt,
                    params![ov, container_id],
                )?);
            }
            out.sort_by(|a, b| a.symbol_id.cmp(&b.symbol_id));
            return Ok(out);
        }

        // Historical delta snapshot: collect candidate symbol_ids from base + delta layers
        let chain = Self::delta_chain(conn, snapshot_id)?;
        let (base_id, deltas) = chain
            .split_last()
            .ok_or_else(|| StoreError::SnapshotNotFound(snapshot_id.to_string()))?;
        let mut cand_ids: BTreeSet<SymbolId> = BTreeSet::new();
        {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT symbol_id FROM snapshot_symbols WHERE snapshot_id = ?1 AND container_id = ?2",
                )
                .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
            for id in stmt
                .query_map(params![base_id, container_id], |r| r.get::<_, String>(0))
                .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?
                .flatten()
            {
                cand_ids.insert(id);
            }
        }
        for d_sid in deltas {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT symbol_id FROM snapshot_sym_deltas WHERE snapshot_id = ?1 AND container_id = ?2",
                )
                .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
            for id in stmt
                .query_map(params![d_sid, container_id], |r| r.get::<_, String>(0))
                .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?
                .flatten()
            {
                cand_ids.insert(id);
            }
        }
        let mut out = Vec::new();
        for sid in cand_ids {
            if let Some(vh) = Self::resolve_sym_hash_on_chain(conn, &chain, &sid)?
                && let Ok(sv) = Self::load_sym_blob(conn, &vh)
                && sv.alive
                && sv.container_id == container_id
            {
                out.push(sv);
            }
        }
        Ok(out)
    }

    pub(crate) fn os_get_containers_in_snapshot(
        &self,
        snapshot_id: &str,
        container_ids: &BTreeSet<ContainerId>,
    ) -> Result<BTreeMap<ContainerId, Container>, StoreError> {
        if container_ids.is_empty() {
            return Ok(BTreeMap::new());
        }
        let conn = self.read_conn();
        Self::containers_at(&conn, snapshot_id, container_ids)
    }

    pub(crate) fn containers_at(
        conn: &Connection,
        snapshot_id: &str,
        container_ids: &BTreeSet<ContainerId>,
    ) -> Result<BTreeMap<ContainerId, Container>, StoreError> {
        let mut out = BTreeMap::new();
        for cid in container_ids {
            if let Some(ch) = Self::resolve_ctr_hash(conn, snapshot_id, cid)? {
                out.insert(cid.clone(), Self::load_ctr_blob(conn, &ch)?);
            }
        }
        Ok(out)
    }

    pub(crate) fn os_reverse_callers_in_snapshot(
        &self,
        snapshot_id: &str,
        target_id: &str,
    ) -> Result<BTreeSet<SymbolId>, StoreError> {
        let conn = self.read_conn();
        if let Some(idx) = Self::head_idx(&conn, snapshot_id)? {
            return Self::head_callers(&conn, &idx, target_id);
        }

        // Historical snapshot fallback: use any synced head_edges if same base, or scan deltas
        // Check if any ref's HEAD has `snapshot_id` in its delta chain; if so, start from head_edges + check symbols touched in intervening deltas!
        let mut out = BTreeSet::new();
        if let Ok(Some((ref_name, head_sid))) = conn
            .query_row(
                "SELECT ref_name, snapshot_id FROM head_refs_synced LIMIT 1",
                [],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()
            && let Ok(head_chain) = Self::delta_chain(&conn, &head_sid)
            && head_chain.iter().any(|s| s == snapshot_id)
        {
            // Candidate callers = current head callers ∪ symbols modified between snapshot_id and head_sid
            let mut cands: BTreeSet<SymbolId> = BTreeSet::new();
            {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT from_id FROM head_edges WHERE ref_name = ?1 AND to_id = ?2",
                    )
                    .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
                for id in stmt
                    .query_map(params![ref_name, target_id], |r| r.get::<_, String>(0))
                    .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?
                    .flatten()
                {
                    cands.insert(id);
                }
            }
            for sid in &head_chain {
                if sid == snapshot_id {
                    break;
                }
                if let Ok(mut stmt) = conn.prepare_cached(
                    "SELECT symbol_id FROM snapshot_sym_deltas WHERE snapshot_id = ?1",
                ) && let Ok(rows) = stmt.query_map(params![sid], |r| r.get::<_, String>(0))
                {
                    for id in rows.flatten() {
                        cands.insert(id);
                    }
                }
            }
            for cid in cands {
                if let Some(vh) = Self::resolve_sym_hash(&conn, snapshot_id, &cid)?
                    && let Ok(sv) = Self::load_sym_blob(&conn, &vh)
                    && sv.alive
                    && (sv
                        .refs
                        .iter()
                        .any(|e| e.to == target_id && e.kind != EdgeKind::Unresolved)
                        || sv.parent_id.as_deref() == Some(target_id))
                {
                    out.insert(cid);
                }
            }
            return Ok(out);
        }

        // General fallback (small DBs / unlinked snapshots)
        drop(conn);
        let snap = self.get_snapshot(snapshot_id)?;
        for sv in snap.symbols.values() {
            if sv.alive
                && (sv
                    .refs
                    .iter()
                    .any(|e| e.to == target_id && e.kind != EdgeKind::Unresolved)
                    || sv.parent_id.as_deref() == Some(target_id))
            {
                out.insert(sv.symbol_id.clone());
            }
        }
        Ok(out)
    }

    pub(crate) fn os_find_scope_collision_in_snapshot(
        &self,
        snapshot_id: &str,
        key: &ScopeKey,
        exclude: &BTreeSet<SymbolId>,
    ) -> Result<Option<SymbolId>, StoreError> {
        let conn = self.read_conn();
        if let Some(idx) = Self::head_idx(&conn, snapshot_id)? {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT symbol_id, version_hash FROM head_symbols \
                     WHERE ref_name = ?1 AND container_id = ?2 AND namespace = ?3 AND display_name = ?4 AND alive = 1",
                )
                .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
            // The overlay's own rows first, then the base rows it does not mask.
            for (layer, is_base) in idx
                .ov
                .as_deref()
                .map(|ov| (ov, false))
                .into_iter()
                .chain(std::iter::once((idx.key.as_str(), true)))
            {
                let rows: Vec<(String, String)> = stmt
                    .query_map(
                        params![layer, key.container_id, key.namespace, key.display_name],
                        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                    )
                    .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?
                    .flatten()
                    .collect();
                for (other_id, version_hash) in rows {
                    let hidden = is_base && Self::hides(&conn, &idx, MASK_SYM, &other_id)?;
                    // `head_symbols` indexes `(container, namespace, name)`; the structural
                    // parent (issue #278) is checked on the few same-named candidates' blobs, so
                    // existing v1 databases need no new column or index.
                    if !hidden
                        && !exclude.contains(&other_id)
                        && Self::load_sym_blob(&conn, &version_hash)?.parent_id == key.parent_id
                    {
                        return Ok(Some(other_id));
                    }
                }
            }
            return Ok(None);
        }
        drop(conn);
        for sv in self.container_members_in_snapshot(snapshot_id, &key.container_id)? {
            if !exclude.contains(&sv.symbol_id) && &sv.scope_key() == key {
                return Ok(Some(sv.symbol_id));
            }
        }
        Ok(None)
    }

    pub(crate) fn os_find_container_by_path_in_snapshot(
        &self,
        snapshot_id: &str,
        path: &str,
    ) -> Result<Option<ContainerId>, StoreError> {
        let conn = self.read_conn();
        let sql_err = |e: rusqlite::Error| StoreError::SnapshotNotFound(e.to_string());
        if let Some(idx) = Self::head_idx(&conn, snapshot_id)? {
            // O(1) on the `idx_hc_path` B-tree (tombstoned containers are absent from HEAD): the
            // lowest id per layer, skipping base ids the overlay masks.
            let mut stmt = conn
                .prepare_cached(
                    "SELECT container_id FROM head_containers WHERE ref_name = ?1 AND path_meta = ?2 \
                     ORDER BY container_id ASC",
                )
                .map_err(sql_err)?;
            let mut best: Option<String> = None;
            for (layer, is_base) in std::iter::once((idx.key.as_str(), true))
                .chain(idx.ov.as_deref().map(|ov| (ov, false)))
            {
                let mut rows = stmt.query(params![layer, path]).map_err(sql_err)?;
                while let Some(row) = rows.next().map_err(sql_err)? {
                    let cid: String = row.get(0).map_err(sql_err)?;
                    if is_base && Self::hides(&conn, &idx, MASK_CTR, &cid)? {
                        continue;
                    }
                    if best.as_ref().is_none_or(|b| cid < *b) {
                        best = Some(cid);
                    }
                    break;
                }
            }
            return Ok(best);
        }
        // Historical snapshot: candidate ids owning `path` in the base or any delta layer
        // (`idx_sc_path` / `idx_scd_path`), resolved at `snapshot_id`.
        let chain = Self::delta_chain(&conn, snapshot_id)?;
        let (base_id, deltas) = chain
            .split_last()
            .ok_or_else(|| StoreError::SnapshotNotFound(snapshot_id.to_string()))?;
        let mut ids: BTreeSet<String> = BTreeSet::new();
        let mut b_stmt = conn
            .prepare_cached(
                "SELECT container_id FROM snapshot_containers WHERE snapshot_id = ?1 AND path_meta = ?2",
            )
            .map_err(sql_err)?;
        ids.extend(
            b_stmt
                .query_map(params![base_id, path], |r| r.get::<_, String>(0))
                .map_err(sql_err)?
                .flatten(),
        );
        let mut d_stmt = conn
            .prepare_cached(
                "SELECT container_id FROM snapshot_ctr_deltas WHERE snapshot_id = ?1 AND path_meta = ?2",
            )
            .map_err(sql_err)?;
        for d_sid in deltas {
            ids.extend(
                d_stmt
                    .query_map(params![d_sid, path], |r| r.get::<_, String>(0))
                    .map_err(sql_err)?
                    .flatten(),
            );
        }
        for cid in ids {
            if let Some(ch) = Self::resolve_ctr_hash(&conn, snapshot_id, &cid)?
                && Self::load_ctr_blob(&conn, &ch)?.path_meta == path
            {
                return Ok(Some(cid));
            }
        }
        Ok(None)
    }

    pub(crate) fn os_find_container_by_path_prefix(
        &self,
        snapshot_id: &str,
        prefix: &str,
    ) -> Result<Option<ContainerId>, StoreError> {
        let conn = self.read_conn();
        if let Some(idx) = Self::head_idx(&conn, snapshot_id)?
            && let Some(hi) = Self::prefix_upper_bound(prefix)
        {
            return conn
                .prepare_cached(
                    "SELECT c.container_id FROM head_containers c \
                 WHERE c.ref_name = ?1 AND c.path_meta >= ?2 AND c.path_meta < ?3 \
                   AND NOT EXISTS (SELECT 1 FROM head_overlay_masks m \
                                   WHERE m.ov_key = ?4 AND m.kind = ?5 AND m.id = c.container_id) \
                 UNION ALL \
                 SELECT container_id FROM head_containers \
                 WHERE ref_name = ?4 AND path_meta >= ?2 AND path_meta < ?3 LIMIT 1",
                )
                .map_err(backend)?
                .query_row(params![idx.key, prefix, hi, idx.ov, MASK_CTR], |r| r.get(0))
                .optional()
                .map_err(backend);
        }
        Ok(Self::historical_containers(&conn, snapshot_id, prefix, 1)?
            .into_iter()
            .next()
            .map(|c| c.container_id))
    }

    pub(crate) fn os_get_closure_snapshot(
        &self,
        snapshot_id: &str,
        seed_containers: &BTreeSet<ContainerId>,
    ) -> Result<Snapshot, StoreError> {
        let conn = self.read_conn();
        let head = Self::head_idx(&conn, snapshot_id)?;

        let mut visited: BTreeSet<ContainerId> = seed_containers.clone();
        let mut frontier: Vec<ContainerId> = seed_containers.iter().cloned().collect();
        let mut seen_edge_targets: BTreeSet<SymbolId> = BTreeSet::new();
        let mut containers: BTreeMap<ContainerId, Container> = BTreeMap::new();
        let mut symbols: BTreeMap<SymbolId, SymbolVersion> = BTreeMap::new();

        if let Some(idx) = head {
            // Ultra-fast single-lock prepared-statement closure walk on materialized `head_*` indexes
            // (an overlay's own rows first, then the base rows it does not mask):
            // Zero redundant blob deserializations, zero mutex churn, O(closure) in < 5ms!
            let masked = Self::masked_ids(&conn, &idx, MASK_SYM)?;
            let mut ctr_stmt = conn
                .prepare_cached(
                    "SELECT b.payload FROM head_containers c \
                     JOIN container_blobs b ON b.container_hash = c.container_hash \
                     WHERE c.ref_name = ?1 AND c.container_id = ?2",
                )
                .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
            let mut mem_stmt = conn
                .prepare_cached(
                    "SELECT b.payload FROM head_symbols s INDEXED BY idx_hs_ctr \
                     JOIN symbol_blobs b ON b.version_hash = s.version_hash \
                     WHERE s.ref_name = ?1 AND s.container_id = ?2 AND s.alive = 1",
                )
                .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
            let mut sym_ctr_stmt = conn
                .prepare_cached(
                    "SELECT container_id FROM head_symbols WHERE ref_name = ?1 AND symbol_id = ?2",
                )
                .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;

            while let Some(cid) = frontier.pop() {
                let ctr_key = Self::row_key(&conn, &idx, MASK_CTR, &cid)?;
                let Some(ctr_bytes) = ctr_stmt
                    .query_row(params![ctr_key, cid], |r| r.get::<_, Vec<u8>>(0))
                    .optional()
                    .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?
                else {
                    continue;
                };
                let ctr: Container = decode_blob(&ctr_bytes)?;
                for dep in &ctr.dep_order {
                    if visited.insert(dep.container_id.clone()) {
                        frontier.push(dep.container_id.clone());
                    }
                }
                containers.insert(cid.clone(), ctr);

                let mut members: Vec<SymbolVersion> = Vec::new();
                for (layer, is_base) in idx
                    .ov
                    .as_deref()
                    .map(|ov| (ov, false))
                    .into_iter()
                    .chain(std::iter::once((idx.key.as_str(), true)))
                {
                    let rows = mem_stmt
                        .query_map(params![layer, cid], |r| r.get::<_, Vec<u8>>(0))
                        .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
                    for b in rows.flatten() {
                        if let Ok(sv) = decode_blob::<SymbolVersion>(&b)
                            && !(is_base && masked.contains(&sv.symbol_id))
                        {
                            members.push(sv);
                        }
                    }
                }
                for sv in members {
                    for edge in &sv.refs {
                        if !edge.kind.is_resolved() || !seen_edge_targets.insert(edge.to.clone()) {
                            continue;
                        }
                        let sym_key = Self::row_key(&conn, &idx, MASK_SYM, &edge.to)?;
                        if let Some(target_ctr) = sym_ctr_stmt
                            .query_row(params![sym_key, edge.to], |r| r.get::<_, String>(0))
                            .optional()
                            .unwrap_or(None)
                            && visited.insert(target_ctr.clone())
                        {
                            frontier.push(target_ctr);
                        }
                    }
                    symbols.insert(sv.symbol_id.clone(), sv);
                }
            }
        } else {
            // Historical delta snapshot path: single-lock delta chain resolution
            let chain = Self::delta_chain(&conn, snapshot_id)?;
            let (base_id, deltas) = chain
                .split_last()
                .ok_or_else(|| StoreError::SnapshotNotFound(snapshot_id.to_string()))?;

            let mut base_sym_ctr = conn
                .prepare_cached(
                    "SELECT container_id FROM snapshot_symbols WHERE snapshot_id = ?1 AND symbol_id = ?2",
                )
                .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
            let mut delta_sym_ctr = conn
                .prepare_cached(
                    "SELECT container_id FROM snapshot_sym_deltas WHERE snapshot_id = ?1 AND symbol_id = ?2",
                )
                .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;

            while let Some(cid) = frontier.pop() {
                let Some(ch) = Self::resolve_ctr_hash(&conn, snapshot_id, &cid)? else {
                    continue;
                };
                let ctr = Self::load_ctr_blob(&conn, &ch)?;
                for dep in &ctr.dep_order {
                    if visited.insert(dep.container_id.clone()) {
                        frontier.push(dep.container_id.clone());
                    }
                }
                containers.insert(cid.clone(), ctr);

                // Collect candidate member symbol_ids from base + deltas
                let mut cand_ids: BTreeSet<SymbolId> = BTreeSet::new();
                {
                    let mut stmt = conn
                        .prepare_cached(
                            "SELECT symbol_id FROM snapshot_symbols WHERE snapshot_id = ?1 AND container_id = ?2",
                        )
                        .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
                    for id in stmt
                        .query_map(params![base_id, cid], |r| r.get::<_, String>(0))
                        .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?
                        .flatten()
                    {
                        cand_ids.insert(id);
                    }
                }
                for d_sid in deltas {
                    let mut stmt = conn
                        .prepare_cached(
                            "SELECT symbol_id FROM snapshot_sym_deltas WHERE snapshot_id = ?1 AND container_id = ?2",
                        )
                        .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
                    for id in stmt
                        .query_map(params![d_sid, cid], |r| r.get::<_, String>(0))
                        .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?
                        .flatten()
                    {
                        cand_ids.insert(id);
                    }
                }

                for sid in cand_ids {
                    if let Some(vh) = Self::resolve_sym_hash(&conn, snapshot_id, &sid)? {
                        let sv = Self::load_sym_blob(&conn, &vh)?;
                        if sv.alive && sv.container_id == cid {
                            for edge in &sv.refs {
                                if !edge.kind.is_resolved()
                                    || !seen_edge_targets.insert(edge.to.clone())
                                {
                                    continue;
                                }
                                let mut target_ctr: Option<String> = None;
                                for d_sid in deltas {
                                    if let Some(tc) = delta_sym_ctr
                                        .query_row(params![d_sid, edge.to], |r| {
                                            r.get::<_, String>(0)
                                        })
                                        .optional()
                                        .unwrap_or(None)
                                    {
                                        target_ctr = Some(tc);
                                        break;
                                    }
                                }
                                if target_ctr.is_none() {
                                    target_ctr = base_sym_ctr
                                        .query_row(params![base_id, edge.to], |r| {
                                            r.get::<_, String>(0)
                                        })
                                        .optional()
                                        .unwrap_or(None);
                                }
                                if let Some(tc) = target_ctr
                                    && visited.insert(tc.clone())
                                {
                                    frontier.push(tc);
                                }
                            }
                            symbols.insert(sv.symbol_id.clone(), sv);
                        }
                    }
                }
            }
        }

        Ok(Snapshot {
            snapshot_id: snapshot_id.to_string(),
            symbols,
            containers,
        })
    }
}

/// Keep the read view pinned while copying only a small ordered batch out of `SQLite`.
/// The codec owns per-blob bounds, and a single larger row is decoded without a batch copy.
fn visit_indexed_payloads(
    rows: &mut rusqlite::Rows<'_>,
    visit: &mut dyn FnMut(SymbolVersion),
) -> Result<(), StoreError> {
    const BATCH_BYTES: usize = 8 * 1024 * 1024;
    const BATCH_ROWS: usize = 2_048;
    let mut batch = Vec::with_capacity(BATCH_ROWS);
    let mut reserved = 0usize;
    while let Some(row) = rows.next().map_err(backend)? {
        let payload = row
            .get_ref(1)
            .map_err(backend)?
            .as_blob()
            .map_err(backend)?;
        let bytes = decoded_blob_bytes(payload).max(payload.len());
        if batch.len() == BATCH_ROWS || reserved.saturating_add(bytes) > BATCH_BYTES {
            visit_payload_batch(std::mem::take(&mut batch), visit)?;
            reserved = 0;
        }
        if bytes > BATCH_BYTES {
            visit(decode_blob(payload)?);
        } else {
            batch.push((row.get(0).map_err(backend)?, payload.to_vec()));
            reserved += bytes;
        }
    }
    visit_payload_batch(batch, visit)
}

fn visit_payload_batch(
    batch: Vec<(String, Vec<u8>)>,
    visit: &mut dyn FnMut(SymbolVersion),
) -> Result<(), StoreError> {
    for (_, symbol) in decode_snapshot_blobs(batch)? {
        visit(symbol);
    }
    Ok(())
}

const VISIT_MATERIALIZED_SYMBOLS: &str = "SELECT s.symbol_id, b.payload FROM head_symbols s
     LEFT JOIN symbol_blobs b ON b.version_hash = s.version_hash
     WHERE s.ref_name = ?1 AND s.alive = 1 ORDER BY s.symbol_id";

const VISIT_OVERLAY_SYMBOLS: &str = "SELECT s.symbol_id, b.payload FROM head_symbols s
     LEFT JOIN symbol_blobs b ON b.version_hash = s.version_hash
     WHERE s.ref_name = ?1 AND s.alive = 1 AND NOT EXISTS (
         SELECT 1 FROM head_overlay_masks m
         WHERE m.ov_key = ?2 AND m.kind = ?3 AND m.id = s.symbol_id
     )
     UNION ALL
     SELECT s.symbol_id, b.payload FROM head_symbols s
     LEFT JOIN symbol_blobs b ON b.version_hash = s.version_hash
     WHERE s.ref_name = ?2 AND s.alive = 1
     ORDER BY 1";

const VISIT_MATERIALIZED_SYMBOL_NAMES: &str = "
    SELECT symbol_id, display_name, container_id FROM head_symbols
    WHERE ref_name = ?1 AND alive = 1 ORDER BY symbol_id";

const VISIT_OVERLAY_SYMBOL_NAMES: &str = "
    SELECT s.symbol_id, s.display_name, s.container_id FROM head_symbols s
    WHERE s.ref_name = ?1 AND s.alive = 1 AND NOT EXISTS (
        SELECT 1 FROM head_overlay_masks m
        WHERE m.ov_key = ?2 AND m.kind = ?3 AND m.id = s.symbol_id
    )
    UNION ALL
    SELECT symbol_id, display_name, container_id FROM head_symbols
    WHERE ref_name = ?2 AND alive = 1
    ORDER BY 1";
