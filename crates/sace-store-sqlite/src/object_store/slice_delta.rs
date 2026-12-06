//! O(|edits|) scoped snapshot diff loading for PR slicing, delta validation, and surgical export.

use super::has_legacy_manifest;
use crate::codec::{EMPTY_MANIFEST, MASK_CTR, MAX_CHANGED_DELTA_STEPS, decode_blob};
use crate::{HeadIdx, MASK_SYM, SqliteStore, backend};
use rusqlite::{Connection, OptionalExtension, params};
use sace_engine::StoreError;
use sace_model::{Container, ContainerId, EdgeKind, Snapshot, SnapshotId, SymbolId, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};

/// Upper bound on delta-touched symbols before falling back to full `get_snapshot`.
const MAX_DIFF_CHANGED_SYMBOLS: usize = 2_048;

/// Upper bound on active (changed + caller) containers before falling back to full `get_snapshot`.
const MAX_DIFF_CONTAINERS: usize = 512;

type DeltaBridge = (Vec<SnapshotId>, Vec<SnapshotId>);

struct SnapView {
    head_idx: Option<HeadIdx>,
    chain: Vec<SnapshotId>,
    masked_syms: BTreeSet<String>,
    masked_ctrs: BTreeSet<String>,
}

struct ScopedMaps {
    base_syms: BTreeMap<SymbolId, SymbolVersion>,
    target_syms: BTreeMap<SymbolId, SymbolVersion>,
    base_ctrs: BTreeMap<ContainerId, Container>,
    target_ctrs: BTreeMap<ContainerId, Container>,
    active_ctrs: BTreeSet<ContainerId>,
    changed_syms: BTreeSet<SymbolId>,
}

fn ensure_snapshot_exists(conn: &Connection, snapshot_id: &str) -> Result<(), StoreError> {
    let exists: bool = conn
        .prepare_cached("SELECT 1 FROM snapshots WHERE snapshot_id = ?1")
        .map_err(backend)?
        .exists(params![snapshot_id])
        .map_err(backend)?;
    if !exists {
        return Err(StoreError::SnapshotNotFound(snapshot_id.to_string()));
    }
    Ok(())
}

fn build_snap_view(conn: &Connection, snapshot_id: &str) -> Result<SnapView, StoreError> {
    if let Some(idx) = SqliteStore::head_idx(conn, snapshot_id)? {
        let masked_syms = SqliteStore::masked_ids(conn, &idx, MASK_SYM)?;
        let masked_ctrs = SqliteStore::masked_ids(conn, &idx, MASK_CTR)?;
        return Ok(SnapView {
            head_idx: Some(idx),
            chain: Vec::new(),
            masked_syms,
            masked_ctrs,
        });
    }
    let chain = SqliteStore::delta_chain(conn, snapshot_id)?;
    Ok(SnapView {
        head_idx: None,
        chain,
        masked_syms: BTreeSet::new(),
        masked_ctrs: BTreeSet::new(),
    })
}

fn resolve_sym(
    conn: &Connection,
    view: &SnapView,
    sid: &str,
) -> Result<Option<SymbolVersion>, StoreError> {
    if let Some(idx) = &view.head_idx {
        let key = match idx.ov.as_deref() {
            Some(ov) if view.masked_syms.contains(sid) => ov,
            _ => idx.key.as_str(),
        };
        let payload: Option<Vec<u8>> = conn
            .prepare_cached(
                "SELECT b.payload FROM head_symbols s \
                 JOIN symbol_blobs b ON b.version_hash = s.version_hash \
                 WHERE s.ref_name = ?1 AND s.symbol_id = ?2",
            )
            .map_err(backend)?
            .query_row(params![key, sid], |r| r.get(0))
            .optional()
            .map_err(backend)?;
        return payload.map(|bytes| decode_blob(&bytes)).transpose();
    }
    let Some(vh) = SqliteStore::resolve_sym_hash_on_chain(conn, &view.chain, sid)? else {
        return Ok(None);
    };
    Ok(Some(SqliteStore::load_sym_blob(conn, &vh)?))
}

fn resolve_ctr(
    conn: &Connection,
    view: &SnapView,
    cid: &str,
) -> Result<Option<Container>, StoreError> {
    if let Some(idx) = &view.head_idx {
        let key = match idx.ov.as_deref() {
            Some(ov) if view.masked_ctrs.contains(cid) => ov,
            _ => idx.key.as_str(),
        };
        let payload: Option<Vec<u8>> = conn
            .prepare_cached(
                "SELECT b.payload FROM head_containers c \
                 JOIN container_blobs b ON b.container_hash = c.container_hash \
                 WHERE c.ref_name = ?1 AND c.container_id = ?2",
            )
            .map_err(backend)?
            .query_row(params![key, cid], |r| r.get(0))
            .optional()
            .map_err(backend)?;
        return payload.map(|bytes| decode_blob(&bytes)).transpose();
    }
    let Some(ch) = SqliteStore::resolve_ctr_hash_on_chain(conn, &view.chain, cid)? else {
        return Ok(None);
    };
    Ok(Some(SqliteStore::load_ctr_blob(conn, &ch)?))
}

fn load_indexed_container_members(
    conn: &Connection,
    view: &SnapView,
    idx: &HeadIdx,
    cid: &str,
) -> Result<Vec<SymbolVersion>, StoreError> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT b.payload FROM head_symbols s INDEXED BY idx_hs_ctr \
             JOIN symbol_blobs b ON b.version_hash = s.version_hash \
             WHERE s.ref_name = ?1 AND s.container_id = ?2 AND s.alive = 1",
        )
        .map_err(backend)?;
    let mut out: Vec<SymbolVersion> = SqliteStore::decoded_rows(&mut stmt, params![idx.key, cid])?;
    if let Some(ov) = idx.ov.as_deref() {
        out.retain(|sv| !view.masked_syms.contains(&sv.symbol_id));
        out.extend(SqliteStore::decoded_rows::<SymbolVersion>(
            &mut stmt,
            params![ov, cid],
        )?);
    }
    Ok(out)
}

/// Find a common delta-chain ancestor between `base_id` and `target_id` within
/// `MAX_CHANGED_DELTA_STEPS` on each side, returning `(base_deltas, target_deltas)`.
fn find_delta_bridge(
    conn: &Connection,
    base_id: &str,
    target_id: &str,
) -> Result<Option<DeltaBridge>, StoreError> {
    let mut parent_stmt = conn
        .prepare_cached("SELECT parent_snapshot_id FROM snapshots WHERE snapshot_id = ?1")
        .map_err(backend)?;

    let mut base_walk = Vec::new();
    let mut base_pos = BTreeMap::new();
    let mut cur = base_id.to_string();
    for step in 0..=MAX_CHANGED_DELTA_STEPS {
        base_pos.insert(cur.clone(), step);
        base_walk.push(cur.clone());
        let parent: Option<Option<String>> = parent_stmt
            .query_row(params![cur], |r| r.get(0))
            .optional()
            .map_err(backend)?;
        match parent {
            Some(Some(next)) => cur = next,
            _ => break,
        }
    }

    let mut target_deltas = Vec::new();
    let mut tcur = target_id.to_string();
    for _ in 0..=MAX_CHANGED_DELTA_STEPS {
        if let Some(&pos) = base_pos.get(&tcur) {
            return Ok(Some((base_walk[..pos].to_vec(), target_deltas)));
        }
        let parent: Option<Option<String>> = parent_stmt
            .query_row(params![tcur], |r| r.get(0))
            .optional()
            .map_err(backend)?;
        let Some(Some(next)) = parent else {
            break;
        };
        target_deltas.push(std::mem::replace(&mut tcur, next));
    }
    Ok(None)
}

fn collect_delta_ids(
    conn: &Connection,
    layers: &[SnapshotId],
    sym_ids: &mut BTreeSet<SymbolId>,
    ctr_ids: &mut BTreeSet<ContainerId>,
) -> Result<bool, StoreError> {
    let mut legacy_stmt = conn
        .prepare_cached(
            "SELECT sym_hashes != ?2 OR ctr_hashes != ?2 FROM snapshots WHERE snapshot_id = ?1",
        )
        .map_err(backend)?;
    let mut sym_stmt = conn
        .prepare_cached("SELECT symbol_id FROM snapshot_sym_deltas WHERE snapshot_id = ?1")
        .map_err(backend)?;
    let mut ctr_stmt = conn
        .prepare_cached("SELECT container_id FROM snapshot_ctr_deltas WHERE snapshot_id = ?1")
        .map_err(backend)?;

    for layer in layers {
        let is_legacy: bool = legacy_stmt
            .query_row(params![layer, EMPTY_MANIFEST], |r| r.get(0))
            .map_err(backend)?;
        if is_legacy {
            return Ok(false);
        }
        let srows = sym_stmt
            .query_map(params![layer], |r| r.get::<_, String>(0))
            .map_err(backend)?;
        for row in srows {
            sym_ids.insert(row.map_err(backend)?);
            if sym_ids.len() > MAX_DIFF_CHANGED_SYMBOLS {
                return Ok(false);
            }
        }
        let crows = ctr_stmt
            .query_map(params![layer], |r| r.get::<_, String>(0))
            .map_err(backend)?;
        for row in crows {
            ctr_ids.insert(row.map_err(backend)?);
            if ctr_ids.len() > MAX_DIFF_CONTAINERS {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

fn resolve_delta_endpoints(
    conn: &Connection,
    base_view: &SnapView,
    target_view: &SnapView,
    delta_sym_ids: &BTreeSet<SymbolId>,
    delta_ctr_ids: &BTreeSet<ContainerId>,
) -> Result<Option<ScopedMaps>, StoreError> {
    let mut maps = ScopedMaps {
        base_syms: BTreeMap::new(),
        target_syms: BTreeMap::new(),
        base_ctrs: BTreeMap::new(),
        target_ctrs: BTreeMap::new(),
        active_ctrs: BTreeSet::new(),
        changed_syms: BTreeSet::new(),
    };
    for cid in delta_ctr_ids {
        let b_ctr = resolve_ctr(conn, base_view, cid)?;
        let t_ctr = resolve_ctr(conn, target_view, cid)?;
        match (&b_ctr, &t_ctr) {
            (Some(b), Some(t)) if b.path_meta != t.path_meta || b.language != t.language => {
                return Ok(None);
            }
            (Some(_), None) => return Ok(None),
            _ => {}
        }
        if b_ctr != t_ctr {
            maps.active_ctrs.insert(cid.clone());
            if let Some(b) = b_ctr {
                maps.base_ctrs.insert(cid.clone(), b);
            }
            if let Some(t) = t_ctr {
                maps.target_ctrs.insert(cid.clone(), t);
            }
        }
    }
    for sid in delta_sym_ids {
        let b_sv = resolve_sym(conn, base_view, sid)?;
        let t_sv = resolve_sym(conn, target_view, sid)?;
        if b_sv == t_sv {
            continue;
        }
        maps.changed_syms.insert(sid.clone());
        if let Some(b) = b_sv {
            maps.active_ctrs.insert(b.container_id.clone());
            maps.base_syms.insert(sid.clone(), b);
        }
        if let Some(t) = t_sv {
            maps.active_ctrs.insert(t.container_id.clone());
            maps.target_syms.insert(sid.clone(), t);
        }
    }
    Ok(Some(maps))
}

fn load_callers_and_siblings(
    conn: &Connection,
    indexed_view: &SnapView,
    edge_idx: &HeadIdx,
    maps: &mut ScopedMaps,
) -> Result<bool, StoreError> {
    for sid in &maps.changed_syms {
        for caller_id in SqliteStore::head_callers(conn, edge_idx, sid)? {
            if maps.base_syms.contains_key(&caller_id) || maps.target_syms.contains_key(&caller_id)
            {
                continue;
            }
            if let Some(sv) = resolve_sym(conn, indexed_view, &caller_id)? {
                if sv.alive {
                    maps.active_ctrs.insert(sv.container_id.clone());
                }
                maps.base_syms.insert(caller_id.clone(), sv.clone());
                maps.target_syms.insert(caller_id, sv);
            }
        }
    }
    if maps.active_ctrs.len() > MAX_DIFF_CONTAINERS {
        return Ok(false);
    }
    for cid in &maps.active_ctrs {
        if !maps.base_ctrs.contains_key(cid)
            && !maps.target_ctrs.contains_key(cid)
            && let Some(ctr) = resolve_ctr(conn, indexed_view, cid)?
        {
            maps.base_ctrs.insert(cid.clone(), ctr.clone());
            maps.target_ctrs.insert(cid.clone(), ctr);
        }
        for sv in load_indexed_container_members(conn, indexed_view, edge_idx, cid)? {
            if !maps.base_syms.contains_key(&sv.symbol_id)
                && !maps.target_syms.contains_key(&sv.symbol_id)
            {
                maps.base_syms.insert(sv.symbol_id.clone(), sv.clone());
                maps.target_syms.insert(sv.symbol_id.clone(), sv);
            }
        }
    }
    Ok(true)
}

fn load_forward_context(
    conn: &Connection,
    indexed_view: &SnapView,
    maps: &mut ScopedMaps,
) -> Result<(), StoreError> {
    let mut ref_frontier: Vec<SymbolId> = Vec::new();
    let mut seen_refs: BTreeSet<SymbolId> = BTreeSet::new();
    for sv in maps.base_syms.values().chain(maps.target_syms.values()) {
        if !sv.alive {
            continue;
        }
        for to in sv.parent_id.iter().chain(
            sv.refs
                .iter()
                .filter(|e| e.kind != EdgeKind::Unresolved)
                .map(|e| &e.to),
        ) {
            if !maps.base_syms.contains_key(to)
                && !maps.target_syms.contains_key(to)
                && seen_refs.insert(to.clone())
            {
                ref_frontier.push(to.clone());
            }
        }
    }

    let mut stub_ctr_ids: BTreeSet<ContainerId> = BTreeSet::new();
    while let Some(sid) = ref_frontier.pop() {
        let Some(sv) = resolve_sym(conn, indexed_view, &sid)? else {
            continue;
        };
        if !maps.base_ctrs.contains_key(&sv.container_id)
            && !maps.target_ctrs.contains_key(&sv.container_id)
        {
            stub_ctr_ids.insert(sv.container_id.clone());
        }
        if let Some(pid) = &sv.parent_id
            && !maps.base_syms.contains_key(pid)
            && !maps.target_syms.contains_key(pid)
            && seen_refs.insert(pid.clone())
        {
            ref_frontier.push(pid.clone());
        }
        maps.base_syms.insert(sid.clone(), sv.clone());
        maps.target_syms.insert(sid, sv);
    }

    for ctr in maps.base_ctrs.values().chain(maps.target_ctrs.values()) {
        for dep in &ctr.dep_order {
            if !maps.base_ctrs.contains_key(&dep.container_id)
                && !maps.target_ctrs.contains_key(&dep.container_id)
            {
                stub_ctr_ids.insert(dep.container_id.clone());
            }
        }
    }

    for cid in stub_ctr_ids {
        if let Some(mut stub) = resolve_ctr(conn, indexed_view, &cid)? {
            // Stub containers supply exact path/language/kind metadata for cross-container
            // imports and `dep_order` targets without pulling in transitive closure containers.
            stub.dep_order.clear();
            stub.members.clear();
            stub.rehash();
            maps.base_ctrs.insert(cid.clone(), stub.clone());
            maps.target_ctrs.insert(cid, stub);
        }
    }
    Ok(())
}

impl SqliteStore {
    /// Load a matched pair of scoped snapshots `(scoped_base, scoped_target)` in `O(|edits|)`
    /// using `SQLite`'s delta layers and `head_*` B-tree indexes.
    pub fn os_load_diff_snapshots(
        &self,
        base_snapshot_id: &str,
        target_snapshot_id: &str,
    ) -> Result<Option<(Snapshot, Snapshot)>, StoreError> {
        let conn = self.read_conn();
        ensure_snapshot_exists(&conn, base_snapshot_id)?;
        ensure_snapshot_exists(&conn, target_snapshot_id)?;
        if base_snapshot_id == target_snapshot_id {
            return Ok(Some((
                Snapshot {
                    snapshot_id: base_snapshot_id.to_string(),
                    symbols: BTreeMap::new(),
                    containers: BTreeMap::new(),
                },
                Snapshot {
                    snapshot_id: target_snapshot_id.to_string(),
                    symbols: BTreeMap::new(),
                    containers: BTreeMap::new(),
                },
            )));
        }

        let Some((base_deltas, target_deltas)) =
            find_delta_bridge(&conn, base_snapshot_id, target_snapshot_id)?
        else {
            return Ok(None);
        };

        let base_view = build_snap_view(&conn, base_snapshot_id)?;
        let target_view = build_snap_view(&conn, target_snapshot_id)?;
        let (indexed_view, edge_idx) = match (&target_view.head_idx, &base_view.head_idx) {
            (Some(idx), _) => (&target_view, idx),
            (None, Some(idx)) => (&base_view, idx),
            (None, None) => return Ok(None),
        };

        if (!base_view.chain.is_empty() && has_legacy_manifest(&conn, &base_view.chain)?)
            || (!target_view.chain.is_empty() && has_legacy_manifest(&conn, &target_view.chain)?)
        {
            return Ok(None);
        }

        let mut delta_sym_ids = BTreeSet::new();
        let mut delta_ctr_ids = BTreeSet::new();
        if !collect_delta_ids(&conn, &base_deltas, &mut delta_sym_ids, &mut delta_ctr_ids)?
            || !collect_delta_ids(
                &conn,
                &target_deltas,
                &mut delta_sym_ids,
                &mut delta_ctr_ids,
            )?
        {
            return Ok(None);
        }

        let Some(mut maps) = resolve_delta_endpoints(
            &conn,
            &base_view,
            &target_view,
            &delta_sym_ids,
            &delta_ctr_ids,
        )?
        else {
            return Ok(None);
        };

        if !load_callers_and_siblings(&conn, indexed_view, edge_idx, &mut maps)? {
            return Ok(None);
        }
        load_forward_context(&conn, indexed_view, &mut maps)?;

        Ok(Some((
            Snapshot {
                snapshot_id: base_snapshot_id.to_string(),
                symbols: maps.base_syms,
                containers: maps.base_ctrs,
            },
            Snapshot {
                snapshot_id: target_snapshot_id.to_string(),
                symbols: maps.target_syms,
                containers: maps.target_ctrs,
            },
        )))
    }
}
