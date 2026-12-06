//! Incremental HEAD delta application, manifest reconstruction, live-blob collection, and exact search.

use super::SnapshotManifest;
use crate::codec::{CTR_TOMBSTONE, EMPTY_MANIFEST, merge_legacy_manifest, sql_limit};
use crate::{MASK_SYM, SqliteStore, backend};
use rusqlite::{Connection, OptionalExtension, params};
use sace_engine::{SearchFilter, StoreError};
use sace_model::{Container, ContainerId, EdgeKind, SymbolId, SymbolVersion, VersionHash};
use std::collections::{BTreeMap, BTreeSet};

impl SqliteStore {
    /// `(display_name, namespace, container_id, alive)` of ONE symbol at ANY snapshot.
    pub(crate) fn resolve_sym_meta(
        conn: &Connection,
        snapshot_id: &str,
        symbol_id: &str,
    ) -> Result<Option<(String, String, String, bool)>, StoreError> {
        let row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<(String, String, String, bool)> {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get::<_, i64>(3)? != 0))
        };
        if let Some(idx) = Self::head_idx(conn, snapshot_id)? {
            let key = Self::row_key(conn, &idx, MASK_SYM, symbol_id)?;
            return conn
                .query_row(
                    "SELECT display_name, namespace, container_id, alive FROM head_symbols \
                     WHERE ref_name = ?1 AND symbol_id = ?2",
                    params![key, symbol_id],
                    row,
                )
                .optional()
                .map_err(backend);
        }
        let chain = Self::delta_chain(conn, snapshot_id)?;
        let (base_id, deltas) = chain
            .split_last()
            .ok_or_else(|| StoreError::SnapshotNotFound(snapshot_id.to_string()))?;
        let mut d_stmt = conn
            .prepare_cached(
                "SELECT display_name, namespace, container_id, alive FROM snapshot_sym_deltas \
                 WHERE snapshot_id = ?1 AND symbol_id = ?2",
            )
            .map_err(backend)?;
        for d_sid in deltas {
            if let Some(m) = d_stmt
                .query_row(params![d_sid, symbol_id], row)
                .optional()
                .map_err(backend)?
            {
                return Ok(Some(m));
            }
        }
        conn.query_row(
            "SELECT display_name, namespace, container_id, alive FROM snapshot_symbols \
             WHERE snapshot_id = ?1 AND symbol_id = ?2",
            params![base_id, symbol_id],
            row,
        )
        .optional()
        .map_err(backend)
    }

    /// Incrementally update `head_*` tables for ONLY the `k` changed symbols/containers (O(k), < 1 ms!),
    /// skipping redundant index, edge, and FTS writes whenever indexed columns did not change (#28).
    #[expect(clippy::too_many_arguments, reason = "mirrors DeltaCommit components")]
    pub(crate) fn apply_delta_to_head_in_tx(
        tx: &rusqlite::Transaction<'_>,
        ref_name: &str,
        parent_snapshot_id: &str,
        new_snapshot_id: &str,
        delta_symbols: &BTreeMap<SymbolId, SymbolVersion>,
        delta_containers: &BTreeMap<ContainerId, Container>,
        deleted_containers: &BTreeSet<ContainerId>,
        blob_keys: &BTreeMap<SymbolId, String>,
    ) -> Result<(), StoreError> {
        let snap_err = |e: rusqlite::Error| StoreError::SnapshotNotFound(e.to_string());
        let body_inc =
            Self::body_fts_synced_snapshot(tx, ref_name)?.as_deref() == Some(parent_snapshot_id);
        let search_inc =
            Self::search_fts_synced_snapshot(tx, ref_name)?.as_deref() == Some(parent_snapshot_id);
        let mut path_changed: BTreeSet<&ContainerId> = BTreeSet::new();
        let mut old_ctrs: BTreeMap<&ContainerId, (String, String)> = BTreeMap::new();
        let mut old_ctr_paths: BTreeMap<ContainerId, String> = BTreeMap::new();
        if !delta_containers.is_empty() || (search_inc && !deleted_containers.is_empty()) {
            let mut old_ctr = tx.prepare_cached("SELECT container_hash, path_meta FROM head_containers WHERE ref_name = ?1 AND container_id = ?2").map_err(backend)?;
            for (cid, ctr) in delta_containers {
                if let Some((h, p)) = old_ctr
                    .query_row(params![ref_name, cid], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    })
                    .optional()
                    .map_err(backend)?
                {
                    if search_inc && p != ctr.path_meta {
                        path_changed.insert(cid);
                        old_ctr_paths.insert(cid.clone(), p.clone());
                    }
                    old_ctrs.insert(cid, (h, p));
                }
            }
            if search_inc {
                for cid in deleted_containers {
                    if let Some(p) = old_ctr
                        .query_row(params![ref_name, cid], |r| r.get::<_, String>(1))
                        .optional()
                        .map_err(backend)?
                    {
                        old_ctr_paths.insert(cid.clone(), p);
                    }
                }
            }
        }
        let mut prev_live_syms: BTreeMap<&SymbolId, SymbolVersion> = BTreeMap::new();
        {
            let mut sel_old = tx.prepare_cached("SELECT version_hash, display_name, namespace, container_id, alive FROM head_symbols WHERE ref_name = ?1 AND symbol_id = ?2").map_err(backend)?;
            let mut up_sym_full = tx.prepare_cached("INSERT INTO head_symbols(ref_name, symbol_id, version_hash, display_name, namespace, container_id, alive) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) ON CONFLICT(ref_name, symbol_id) DO UPDATE SET version_hash = excluded.version_hash, display_name = excluded.display_name, namespace = excluded.namespace, container_id = excluded.container_id, alive = excluded.alive").map_err(snap_err)?;
            let mut up_sym_ver = tx.prepare_cached("UPDATE head_symbols SET version_hash = ?3 WHERE ref_name = ?1 AND symbol_id = ?2").map_err(backend)?;
            let mut sel_edges = tx
                .prepare_cached("SELECT to_id FROM head_edges WHERE ref_name = ?1 AND from_id = ?2")
                .map_err(backend)?;
            let mut del_edge = tx
                .prepare_cached(
                    "DELETE FROM head_edges WHERE ref_name = ?1 AND from_id = ?2 AND to_id = ?3",
                )
                .map_err(snap_err)?;
            let mut ins_edge = tx.prepare_cached("INSERT OR IGNORE INTO head_edges(ref_name, from_id, to_id) VALUES (?1, ?2, ?3)").map_err(snap_err)?;
            let mut del_fts = tx
                .prepare_cached(
                    "DELETE FROM head_symbols_fts WHERE ref_name = ?1 AND symbol_id = ?2",
                )
                .map_err(snap_err)?;
            let mut ins_fts = tx.prepare_cached("INSERT INTO head_symbols_fts(ref_name, symbol_id, display_name) VALUES (?1, ?2, ?3)").map_err(snap_err)?;

            for (sym_id, sv) in delta_symbols {
                let key = blob_keys.get(sym_id).unwrap_or(&sv.version_hash);
                let prev = sel_old
                    .query_row(params![ref_name, sym_id], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, i64>(4)? != 0,
                        ))
                    })
                    .optional()
                    .map_err(backend)?;
                let was_live = prev.as_ref().is_some_and(|r| r.4);
                let prev_sv = if was_live && (body_inc || search_inc) {
                    prev.as_ref()
                        .map(|r| Self::load_sym_blob(tx, &r.0))
                        .transpose()?
                } else {
                    None
                };
                if body_inc {
                    if sv.alive {
                        if prev_sv.as_ref().is_none_or(|p| p.body != sv.body) {
                            Self::put_body_row(tx, ref_name, sym_id, &sv.body)?;
                        }
                    } else if was_live && Self::drop_body_row(tx, ref_name, sym_id)?.is_some() {
                        tx.prepare_cached("DELETE FROM head_bodies_fts_ids WHERE ref_name = ?1 AND symbol_id = ?2").map_err(backend)?.execute(params![ref_name, sym_id]).map_err(backend)?;
                    }
                }
                if search_inc && let Some(p) = prev_sv {
                    prev_live_syms.insert(sym_id, p);
                }
                match &prev {
                    Some((vh, name, ns, ctr, alive))
                        if name == &sv.display_name
                            && ns == &sv.namespace
                            && ctr == &sv.container_id
                            && *alive == sv.alive =>
                    {
                        if vh != key {
                            up_sym_ver
                                .execute(params![ref_name, sym_id, key])
                                .map_err(snap_err)?;
                        }
                    }
                    _ => {
                        up_sym_full
                            .execute(params![
                                ref_name,
                                sym_id,
                                key,
                                sv.display_name,
                                sv.namespace,
                                sv.container_id,
                                i64::from(sv.alive)
                            ])
                            .map_err(snap_err)?;
                    }
                }
                let mut new_edges: BTreeSet<&str> = BTreeSet::new();
                if sv.alive {
                    new_edges.extend(
                        sv.refs
                            .iter()
                            .filter(|e| e.kind != EdgeKind::Unresolved)
                            .map(|e| e.to.as_str()),
                    );
                    if let Some(pid) = &sv.parent_id {
                        new_edges.insert(pid.as_str());
                    }
                }
                let old_edges: BTreeSet<String> = if was_live {
                    sel_edges
                        .query_map(params![ref_name, sym_id], |r| r.get::<_, String>(0))
                        .map_err(backend)?
                        .collect::<Result<_, _>>()
                        .map_err(backend)?
                } else {
                    BTreeSet::new()
                };
                for to in &old_edges {
                    if !new_edges.contains(to.as_str()) {
                        del_edge
                            .execute(params![ref_name, sym_id, to])
                            .map_err(snap_err)?;
                    }
                }
                for to in &new_edges {
                    if !old_edges.contains(*to) {
                        let _ = ins_edge.execute(params![ref_name, sym_id, to]);
                    }
                }
                if !(was_live && sv.alive && prev.as_ref().is_some_and(|r| r.1 == sv.display_name))
                {
                    if was_live {
                        del_fts
                            .execute(params![ref_name, sym_id])
                            .map_err(snap_err)?;
                    }
                    if sv.alive {
                        ins_fts
                            .execute(params![ref_name, sym_id, sv.display_name])
                            .map_err(snap_err)?;
                    }
                }
            }
            if !delta_containers.is_empty() {
                let mut up_ctr = tx.prepare_cached("INSERT INTO head_containers(ref_name, container_id, container_hash, path_meta) VALUES (?1, ?2, ?3, ?4) ON CONFLICT(ref_name, container_id) DO UPDATE SET container_hash = excluded.container_hash, path_meta = excluded.path_meta").map_err(snap_err)?;
                let mut up_ctr_hash = tx.prepare_cached("UPDATE head_containers SET container_hash = ?3 WHERE ref_name = ?1 AND container_id = ?2").map_err(backend)?;
                for (ctr_id, ctr) in delta_containers {
                    match old_ctrs.get(ctr_id) {
                        Some((h, p)) if h == &ctr.container_hash && p == &ctr.path_meta => {}
                        Some((_, p)) if p == &ctr.path_meta => {
                            up_ctr_hash
                                .execute(params![ref_name, ctr_id, ctr.container_hash])
                                .map_err(snap_err)?;
                        }
                        _ => {
                            up_ctr
                                .execute(params![
                                    ref_name,
                                    ctr_id,
                                    ctr.container_hash,
                                    ctr.path_meta
                                ])
                                .map_err(snap_err)?;
                        }
                    }
                }
            }
            if !deleted_containers.is_empty() {
                let mut del_ctr = tx
                    .prepare_cached(
                        "DELETE FROM head_containers WHERE ref_name = ?1 AND container_id = ?2",
                    )
                    .map_err(snap_err)?;
                for ctr_id in deleted_containers {
                    del_ctr
                        .execute(params![ref_name, ctr_id])
                        .map_err(snap_err)?;
                }
            }
        }
        let updated = tx
            .prepare_cached("UPDATE head_refs_synced SET snapshot_id = ?2 WHERE ref_name = ?1")
            .map_err(snap_err)?
            .execute(params![ref_name, new_snapshot_id])
            .map_err(snap_err)?;
        if updated == 0 {
            tx.execute(
                "INSERT INTO head_refs_synced(ref_name, snapshot_id) VALUES (?1, ?2)",
                params![ref_name, new_snapshot_id],
            )
            .map_err(snap_err)?;
        }
        if body_inc {
            Self::mark_body_fts_synced(tx, ref_name, new_snapshot_id)?;
        } else {
            Self::rebuild_body_fts_in_tx(tx, ref_name, new_snapshot_id)?;
        }
        if search_inc {
            Self::apply_delta_to_search_in_tx(
                tx,
                ref_name,
                delta_symbols,
                &path_changed,
                &prev_live_syms,
                &old_ctr_paths,
            )?;
            Self::mark_search_fts_synced(tx, ref_name, new_snapshot_id)
        } else {
            Self::rebuild_search_fts_in_tx(tx, ref_name, new_snapshot_id)
        }
    }

    /// O(k) maintenance of `head_search_fts` after `head_symbols` / `head_containers` moved to
    /// the new snapshot: re-index every changed delta symbol (skipping unchanged search tokens,
    /// metadata, and unresolved edges), plus untouched members of containers whose path changed.
    pub(crate) fn apply_delta_to_search_in_tx(
        tx: &rusqlite::Transaction<'_>,
        ref_name: &str,
        delta_symbols: &BTreeMap<SymbolId, SymbolVersion>,
        path_changed: &BTreeSet<&ContainerId>,
        prev_live_syms: &BTreeMap<&SymbolId, SymbolVersion>,
        old_ctr_paths: &BTreeMap<ContainerId, String>,
    ) -> Result<(), StoreError> {
        let mut paths: BTreeMap<String, String> = BTreeMap::new();
        let mut path_of = |cid: &str| -> Result<String, StoreError> {
            if let Some(p) = paths.get(cid) {
                return Ok(p.clone());
            }
            let p: String = tx
                .prepare_cached("SELECT path_meta FROM head_containers WHERE ref_name = ?1 AND container_id = ?2")
                .map_err(backend)?
                .query_row(params![ref_name, cid], |r| r.get(0))
                .optional()
                .map_err(backend)?
                .unwrap_or_default();
            paths.insert(cid.to_string(), p.clone());
            Ok(p)
        };
        for (sym_id, sv) in delta_symbols {
            if !sv.alive {
                if prev_live_syms.contains_key(sym_id) {
                    Self::drop_search_row(tx, ref_name, sym_id)?;
                }
                continue;
            }
            let path = path_of(&sv.container_id)?;
            let Some(old_sv) = prev_live_syms.get(sym_id) else {
                Self::put_search_row(tx, ref_name, sv, &path)?;
                continue;
            };
            let old_path = if old_sv.container_id == sv.container_id
                && !path_changed.contains(&sv.container_id)
            {
                path.clone()
            } else if let Some(p) = old_ctr_paths.get(&old_sv.container_id) {
                p.clone()
            } else {
                path_of(&old_sv.container_id)?
            };
            let meta_same = old_sv.container_id == sv.container_id && old_sv.kind == sv.kind;
            let tokens_same = old_sv.display_name == sv.display_name
                && old_path == path
                && old_sv.contract.surface == sv.contract.surface
                && old_sv.doc == sv.doc;
            if !meta_same || !tokens_same {
                let existing_id: Option<i64> = tx
                    .prepare_cached(
                        "SELECT id FROM head_search_fts_ids WHERE ref_name = ?1 AND symbol_id = ?2",
                    )
                    .map_err(backend)?
                    .query_row(params![ref_name, sym_id], |r| r.get(0))
                    .optional()
                    .map_err(backend)?;
                let Some(id) = existing_id else {
                    Self::put_search_row(tx, ref_name, sv, &path)?;
                    continue;
                };
                if !meta_same {
                    if old_sv.container_id == sv.container_id {
                        tx.prepare_cached("UPDATE head_search_fts_ids SET kind = ?2 WHERE id = ?1")
                            .map_err(backend)?
                            .execute(params![id, sv.kind])
                            .map_err(backend)?;
                    } else {
                        tx.prepare_cached("UPDATE head_search_fts_ids SET container_id = ?2, kind = ?3 WHERE id = ?1")
                            .map_err(backend)?.execute(params![id, sv.container_id, sv.kind]).map_err(backend)?;
                    }
                }
                if !tokens_same {
                    tx.prepare_cached("DELETE FROM head_search_fts WHERE rowid = ?1")
                        .map_err(backend)?
                        .execute(params![id])
                        .map_err(backend)?;
                    let [name, path_toks, contract, doc] =
                        sace_engine::search::symbol_columns(sv, &path);
                    tx.prepare_cached(
                        "INSERT INTO head_search_fts(rowid, name_tokens, path_tokens, contract_tokens, doc_tokens) \
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                    )
                    .map_err(backend)?.execute(params![id, name, path_toks, contract, doc]).map_err(backend)?;
                }
            }
            let old_unres: BTreeSet<&str> = old_sv
                .refs
                .iter()
                .filter(|e| e.kind == EdgeKind::Unresolved)
                .map(|e| e.to.as_str())
                .collect();
            let new_unres: BTreeSet<&str> = sv
                .refs
                .iter()
                .filter(|e| e.kind == EdgeKind::Unresolved)
                .map(|e| e.to.as_str())
                .collect();
            if old_unres != new_unres {
                let mut del = tx.prepare_cached("DELETE FROM head_unresolved_edges WHERE ref_name = ?1 AND from_id = ?2 AND to_name = ?3").map_err(backend)?;
                for to in old_unres.difference(&new_unres) {
                    del.execute(params![ref_name, sym_id, to])
                        .map_err(backend)?;
                }
                let mut ins = tx.prepare_cached("INSERT OR IGNORE INTO head_unresolved_edges(ref_name, from_id, to_name) VALUES (?1, ?2, ?3)").map_err(backend)?;
                for to in new_unres.difference(&old_unres) {
                    ins.execute(params![ref_name, sym_id, to])
                        .map_err(backend)?;
                }
            }
        }
        for cid in path_changed {
            let members: Vec<String> = {
                let mut stmt = tx.prepare_cached("SELECT symbol_id FROM head_search_fts_ids WHERE ref_name = ?1 AND container_id = ?2").map_err(backend)?;
                stmt.query_map(params![ref_name, cid], |r| r.get(0))
                    .map_err(backend)?
                    .collect::<Result<_, _>>()
                    .map_err(backend)?
            };
            let path = path_of(cid)?;
            for sid in members {
                if delta_symbols.contains_key(&sid) {
                    continue;
                }
                let vh: Option<String> = tx
                    .prepare_cached("SELECT version_hash FROM head_symbols WHERE ref_name = ?1 AND symbol_id = ?2 AND alive = 1")
                    .map_err(backend)?.query_row(params![ref_name, sid], |r| r.get(0)).optional().map_err(backend)?;
                if let Some(vh) = vh {
                    let sv = Self::load_sym_blob(tx, &vh)?;
                    Self::put_search_row(tx, ref_name, &sv, &path)?;
                }
            }
        }
        Ok(())
    }

    /// Rebuild the `symbol_id -> version_hash` / `container_id -> container_hash` manifest of a
    /// snapshot from its delta chain `order` (base first, then deltas oldest -> newest), reading the
    /// indexed `snapshot_symbols` / `snapshot_containers` (base) and `snapshot_sym_deltas` /
    /// `snapshot_ctr_deltas` (delta) rows. Legacy JSON manifests (older builds) are merged first.
    pub(crate) fn manifest_from_index(
        conn: &Connection,
        order: &[&str],
    ) -> Result<SnapshotManifest, StoreError> {
        let sql_err = |e: rusqlite::Error| StoreError::SnapshotNotFound(e.to_string());
        let mut sym_hashes: BTreeMap<SymbolId, VersionHash> = BTreeMap::new();
        let mut ctr_hashes: BTreeMap<ContainerId, String> = BTreeMap::new();
        let mut legacy = conn
            .prepare_cached("SELECT sym_hashes, ctr_hashes FROM snapshots WHERE snapshot_id = ?1")
            .map_err(sql_err)?;
        for (pos, sid) in order.iter().enumerate() {
            let (sj, cj): (String, String) = legacy
                .query_row(params![sid], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(|_| StoreError::SnapshotNotFound(sid.to_string()))?;
            merge_legacy_manifest(&sj, &mut sym_hashes)?;
            merge_legacy_manifest(&cj, &mut ctr_hashes)?;

            let (sym_sql, ctr_sql) = if pos == 0 {
                (
                    "SELECT symbol_id, version_hash FROM snapshot_symbols WHERE snapshot_id = ?1",
                    "SELECT container_id, container_hash FROM snapshot_containers WHERE snapshot_id = ?1",
                )
            } else {
                (
                    "SELECT symbol_id, version_hash FROM snapshot_sym_deltas WHERE snapshot_id = ?1",
                    "SELECT container_id, container_hash FROM snapshot_ctr_deltas WHERE snapshot_id = ?1",
                )
            };
            let mut stmt = conn.prepare_cached(sym_sql).map_err(sql_err)?;
            let rows = stmt
                .query_map(params![sid], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
                .map_err(sql_err)?;
            for row in rows {
                let (k, v) = row.map_err(sql_err)?;
                sym_hashes.insert(k, v);
            }
            let mut stmt = conn.prepare_cached(ctr_sql).map_err(sql_err)?;
            let rows = stmt
                .query_map(params![sid], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
                .map_err(sql_err)?;
            for row in rows {
                let (k, v) = row.map_err(sql_err)?;
                if v == CTR_TOMBSTONE {
                    ctr_hashes.remove(&k);
                } else {
                    ctr_hashes.insert(k, v);
                }
            }
        }
        Ok((sym_hashes, ctr_hashes))
    }

    /// Every blob hash referenced by a surviving snapshot (base rows, delta rows, legacy manifests).
    pub(crate) fn live_blob_hashes(conn: &Connection) -> (BTreeSet<String>, BTreeSet<String>) {
        let collect = |sql: &str, out: &mut BTreeSet<String>| {
            if let Ok(mut stmt) = conn.prepare(sql)
                && let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0))
            {
                out.extend(rows.flatten());
            }
        };
        let mut live_sym = BTreeSet::new();
        let mut live_ctr = BTreeSet::new();
        collect(
            "SELECT version_hash FROM snapshot_symbols WHERE snapshot_id IN (SELECT snapshot_id FROM snapshots) \
             UNION SELECT version_hash FROM snapshot_sym_deltas WHERE snapshot_id IN (SELECT snapshot_id FROM snapshots)",
            &mut live_sym,
        );
        collect(
            "SELECT container_hash FROM snapshot_containers WHERE snapshot_id IN (SELECT snapshot_id FROM snapshots) \
             UNION SELECT container_hash FROM snapshot_ctr_deltas WHERE snapshot_id IN (SELECT snapshot_id FROM snapshots)",
            &mut live_ctr,
        );
        if let Ok(mut stmt) = conn.prepare(
            "SELECT sym_hashes, ctr_hashes FROM snapshots WHERE sym_hashes != ?1 OR ctr_hashes != ?1",
        ) && let Ok(rows) = stmt.query_map(params![EMPTY_MANIFEST], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        }) {
            for (sj, cj) in rows.flatten() {
                let mut m = BTreeMap::new();
                if merge_legacy_manifest(&sj, &mut m).is_ok() {
                    live_sym.extend(m.into_values());
                }
                let mut m = BTreeMap::new();
                if merge_legacy_manifest(&cj, &mut m).is_ok() {
                    live_ctr.extend(m.into_values());
                }
            }
        }
        (live_sym, live_ctr)
    }

    /// Case-insensitive display-name substring search at ANY snapshot, with `filter.kind` /
    /// `filter.path_prefix` applied BEFORE `filter.limit` (results in `symbol_id` order).
    pub(crate) fn search_exact(
        &self,
        snapshot_id: &str,
        query: &str,
        filter: &SearchFilter,
    ) -> Result<Vec<SymbolVersion>, StoreError> {
        let limit = filter.limit;
        if limit == 0 {
            return Ok(Vec::new());
        }
        let filtered = filter.kind.is_some() || filter.path_prefix.is_some();
        // Rows are decoded lazily; with filters the SQL LIMIT is lifted and applied in Rust.
        let sql_lim = if filtered { i64::MAX } else { sql_limit(limit) };
        let conn = self.read_conn();
        let mut paths: BTreeMap<String, String> = BTreeMap::new();
        let mut path_ok = |conn: &Connection, sv: &SymbolVersion| -> Result<bool, StoreError> {
            if !filtered {
                return Ok(true);
            }
            if !paths.contains_key(&sv.container_id) {
                let p = Self::resolve_ctr_hash(conn, snapshot_id, &sv.container_id)?
                    .map(|ch| Self::load_ctr_blob(conn, &ch).map(|c| c.path_meta))
                    .transpose()?
                    .unwrap_or_default();
                paths.insert(sv.container_id.clone(), p);
            }
            Ok(filter.accepts(sv, paths.get(&sv.container_id).map_or("", String::as_str)))
        };
        let like = format!(
            "%{}%",
            query
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_")
        );
        let trigram =
            (query.chars().count() >= 3).then(|| format!("\"{}\"", query.replace('"', "\"\"")));
        if let Some(idx) = Self::head_idx(&conn, snapshot_id)? {
            // Sub-millisecond SQLite FTS5 trigram index for queries >= 3 chars, else LIKE.
            let (sql, pattern) = if let Some(pattern) = &trigram {
                (
                    "SELECT b.payload FROM head_symbols_fts f \
                     CROSS JOIN head_symbols s ON s.ref_name = f.ref_name AND s.symbol_id = f.symbol_id \
                     CROSS JOIN symbol_blobs b ON b.version_hash = s.version_hash \
                     WHERE f.ref_name = ?1 AND f.display_name MATCH ?2 AND s.alive = 1 \
                     ORDER BY s.symbol_id ASC LIMIT ?3",
                    pattern,
                )
            } else {
                (
                    "SELECT b.payload FROM head_symbols s \
                     JOIN symbol_blobs b ON b.version_hash = s.version_hash \
                     WHERE s.ref_name = ?1 AND s.alive = 1 AND s.display_name LIKE ?2 ESCAPE '\\' \
                     ORDER BY s.symbol_id ASC LIMIT ?3",
                    &like,
                )
            };
            let masked = Self::masked_ids(&conn, &idx, MASK_SYM)?;
            let mut stmt = conn.prepare_cached(sql).map_err(backend)?;
            let ov_rows: Vec<SymbolVersion> = match idx.ov.as_deref() {
                Some(ov) => Self::decoded_rows(&mut stmt, params![ov, pattern, sql_lim])?,
                None => Vec::new(),
            };
            // The base LIMIT may count rows the overlay masks: over-fetch by that many.
            let base_lim = if filtered {
                sql_lim
            } else {
                sql_limit(limit.saturating_add(masked.len()))
            };
            let mut rows = stmt
                .query(params![idx.key, pattern, base_lim])
                .map_err(backend)?;
            let mut out = Vec::new();
            Self::merge_layers(
                || Self::next_decoded(&mut rows),
                ov_rows,
                Self::sym_id_of,
                &masked,
                |sv| {
                    if path_ok(&conn, &sv)? {
                        out.push(sv);
                    }
                    Ok(out.len() < limit)
                },
            )?;
            return Ok(out);
        }

        let q = query.to_lowercase();
        if let Some(pattern) = &trigram
            && let Some((key, chain, depth)) = Self::indexed_descendant(&conn, snapshot_id, false)?
        {
            let ids = Self::historical_symbol_candidates(
                &conn,
                "SELECT symbol_id FROM head_symbols_fts WHERE display_name MATCH ?1 AND ref_name = ?2",
                &key,
                pattern,
                &chain[..depth],
            )?;
            let mut out = Vec::new();
            for sid in ids {
                if let Some(vh) = Self::resolve_sym_hash_on_chain(&conn, &chain[depth..], &sid)?
                    && let Ok(sv) = Self::load_sym_blob(&conn, &vh)
                    && sv.alive
                    && sv.display_name.to_lowercase().contains(&q)
                    && path_ok(&conn, &sv)?
                {
                    out.push(sv);
                    if out.len() == limit {
                        break;
                    }
                }
            }
            return Ok(out);
        }

        // No indexed descendant: gather candidate IDs from structural metadata in each layer.
        let chain = Self::delta_chain(&conn, snapshot_id)?;
        let (base_id, deltas) = chain
            .split_last()
            .ok_or_else(|| StoreError::SnapshotNotFound(snapshot_id.to_string()))?;
        let mut ids: BTreeSet<String> = BTreeSet::new();
        {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT symbol_id FROM snapshot_symbols \
                     WHERE snapshot_id = ?1 AND alive = 1 AND display_name LIKE ?2 ESCAPE '\\'",
                )
                .map_err(backend)?;
            ids.extend(
                stmt.query_map(params![base_id, like], |r| r.get::<_, String>(0))
                    .map_err(backend)?
                    .flatten(),
            );
            let mut d_stmt = conn
                .prepare_cached(
                    "SELECT symbol_id FROM snapshot_sym_deltas \
                     WHERE snapshot_id = ?1 AND display_name LIKE ?2 ESCAPE '\\'",
                )
                .map_err(backend)?;
            for d in deltas {
                ids.extend(
                    d_stmt
                        .query_map(params![d, like], |r| r.get::<_, String>(0))
                        .map_err(backend)?
                        .flatten(),
                );
            }
        }
        let mut out = Vec::new();
        for sid in ids {
            if out.len() >= limit {
                break;
            }
            if let Some(vh) = Self::resolve_sym_hash_on_chain(&conn, &chain, &sid)?
                && let Ok(sv) = Self::load_sym_blob(&conn, &vh)
                && sv.alive
                && sv.display_name.to_lowercase().contains(&q)
                && path_ok(&conn, &sv)?
            {
                out.push(sv);
            }
        }
        Ok(out)
    }

    pub(crate) fn prefix_upper_bound(prefix: &str) -> Option<String> {
        for (index, ch) in prefix.char_indices().rev() {
            let next = u32::from(ch) + 1;
            if let Some(next) = char::from_u32(if next == 0xD800 { 0xE000 } else { next }) {
                let mut upper = prefix[..index].to_string();
                upper.push(next);
                return Some(upper);
            }
        }
        None
    }
}
