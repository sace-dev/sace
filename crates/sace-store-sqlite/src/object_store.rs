//! `ObjectStore` method implementations for [`SqliteStore`].

use rusqlite::{Connection, OptionalExtension, params};
use sace_engine::{
    CommitPins, DeltaCommit, ExportProvenance, GitSyncLanding, ObjectStore, ScoredSymbol,
    SearchFilter, StoreError,
};
use sace_model::{
    Commit, CommitId, Container, ContainerId, EdgeKind, RefName, ScopeKey, Snapshot, SnapshotId,
    SymbolId, SymbolVersion, VersionHash,
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::Write as _;
use std::sync::Arc;
use std::thread;

use crate::codec::{
    CTR_TOMBSTONE, EMPTY_MANIFEST, MASK_CTR, MAX_CHANGED_DELTA_STEPS, codec_err, decode_blob,
    encode_blob, sql_limit, trigram_and_query,
};
use crate::head_index::HeadIdx;
use crate::{Dedupe, MASK_SYM, SqliteStore, backend};

const SYMBOL_BLOB_QUERIES: [&str; 2] = [
    "SELECT ss.symbol_id, ss.version_hash, sb.payload FROM snapshot_symbols ss
     LEFT JOIN symbol_blobs sb ON sb.version_hash = ss.version_hash WHERE ss.snapshot_id = ?1",
    "SELECT ss.symbol_id, ss.version_hash, sb.payload FROM snapshot_sym_deltas ss
     LEFT JOIN symbol_blobs sb ON sb.version_hash = ss.version_hash WHERE ss.snapshot_id = ?1",
];
const CONTAINER_BLOB_QUERIES: [&str; 2] = [
    "SELECT sc.container_id, sc.container_hash, cb.payload FROM snapshot_containers sc
     LEFT JOIN container_blobs cb ON cb.container_hash = sc.container_hash WHERE sc.snapshot_id = ?1",
    "SELECT sc.container_id, sc.container_hash, cb.payload FROM snapshot_ctr_deltas sc
     LEFT JOIN container_blobs cb ON cb.container_hash = sc.container_hash WHERE sc.snapshot_id = ?1",
];

#[expect(
    clippy::needless_pass_by_value,
    reason = "used directly by Result::map_err"
)]
fn snapshot_sql_error(error: rusqlite::Error) -> StoreError {
    StoreError::SnapshotNotFound(error.to_string())
}

fn decode_snapshot_blobs<T: serde::de::DeserializeOwned + Send>(
    blobs: Vec<(String, Vec<u8>)>,
) -> Result<Vec<(String, T)>, StoreError> {
    fn decode_chunk<T: serde::de::DeserializeOwned>(
        rows: &mut [(String, Vec<u8>)],
    ) -> Result<Vec<(String, T)>, StoreError> {
        rows.iter_mut()
            .map(|(id, payload)| {
                let payload = std::mem::take(payload);
                Ok((std::mem::take(id), decode_blob(&payload)?))
            })
            .collect()
    }

    let mut blobs = blobs;
    if blobs.len() < 256 {
        return decode_chunk(&mut blobs);
    }
    let workers = thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
    if workers == 1 {
        return decode_chunk(&mut blobs);
    }

    thread::scope(|scope| {
        let chunk_size = blobs.len().div_ceil(workers);
        let mut decoded = Vec::with_capacity(blobs.len());
        let mut jobs = Vec::new();
        for chunk in blobs.chunks_mut(chunk_size) {
            jobs.push(
                thread::Builder::new()
                    .spawn_scoped(scope, || decode_chunk(chunk))
                    .map_err(backend)?,
            );
        }
        for job in jobs {
            decoded
                .extend(job.join().map_err(|_| {
                    StoreError::Backend("snapshot decode worker panicked".into())
                })??);
        }
        Ok(decoded)
    })
}

fn load_snapshot_objects<T: Clone + serde::de::DeserializeOwned + Send>(
    conn: &Connection,
    base_id: &str,
    delta_ids: &[SnapshotId],
    cached: Option<&BTreeMap<String, T>>,
    [base_sql, delta_sql]: [&str; 2],
    tombstone: Option<&str>,
) -> Result<BTreeMap<String, T>, StoreError> {
    let mut overrides = BTreeSet::new();
    let mut deleted = Vec::new();
    let mut blobs = Vec::new();
    let mut delta_stmt = conn.prepare_cached(delta_sql).map_err(snapshot_sql_error)?;

    // Newest rows win, equivalent to applying deltas oldest to newest. Do not decode
    // superseded blobs: the legacy manifest resolver never read those payloads.
    for id in delta_ids {
        let mut rows = delta_stmt.query([id]).map_err(snapshot_sql_error)?;
        while let Some(row) = rows.next().map_err(snapshot_sql_error)? {
            let object_id: String = row.get(0).map_err(snapshot_sql_error)?;
            if overrides.insert(object_id.clone()) {
                collect_snapshot_blob(row, object_id, tombstone, &mut blobs, &mut deleted)?;
            }
        }
    }

    if cached.is_none() {
        let mut base_stmt = conn.prepare_cached(base_sql).map_err(snapshot_sql_error)?;
        let mut rows = base_stmt.query([base_id]).map_err(snapshot_sql_error)?;
        while let Some(row) = rows.next().map_err(snapshot_sql_error)? {
            let object_id: String = row.get(0).map_err(snapshot_sql_error)?;
            if !overrides.contains(&object_id) {
                collect_snapshot_blob(row, object_id, tombstone, &mut blobs, &mut deleted)?;
            }
        }
    }

    let decoded = decode_snapshot_blobs(blobs)?;
    let Some(cached) = cached else {
        return Ok(decoded.into_iter().collect());
    };
    let mut objects = cached.clone();
    for id in deleted {
        objects.remove(&id);
    }
    objects.extend(decoded);
    Ok(objects)
}

fn collect_snapshot_blob(
    row: &rusqlite::Row<'_>,
    id: String,
    tombstone: Option<&str>,
    blobs: &mut Vec<(String, Vec<u8>)>,
    deleted: &mut Vec<String>,
) -> Result<(), StoreError> {
    if let Some(marker) = tombstone {
        let hash = row.get_ref(1).map_err(snapshot_sql_error)?;
        if hash.as_str().is_ok_and(|text| text == marker) {
            deleted.push(id);
            return Ok(());
        }
    }
    let payload = row
        .get::<_, Option<Vec<u8>>>(2)
        .map_err(snapshot_sql_error)?;
    let Some(payload) = payload else {
        let hash: String = row.get(1).map_err(snapshot_sql_error)?;
        return Err(StoreError::SnapshotNotFound(format!(
            "missing snapshot blob {hash}"
        )));
    };
    blobs.push((id, payload));
    Ok(())
}

fn has_legacy_manifest(conn: &Connection, chain: &[SnapshotId]) -> Result<bool, StoreError> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT sym_hashes != ?2 OR ctr_hashes != ?2 FROM snapshots WHERE snapshot_id = ?1",
        )
        .map_err(snapshot_sql_error)?;
    for id in chain {
        if stmt
            .query_row(params![id, EMPTY_MANIFEST], |row| row.get(0))
            .map_err(snapshot_sql_error)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

#[expect(
    clippy::needless_pass_by_value,
    clippy::unused_self,
    clippy::too_many_arguments,
    reason = "delegated ObjectStore trait method implementations"
)]
impl SqliteStore {
    pub(crate) fn os_put_snapshot(
        &mut self,
        mut snapshot: Snapshot,
    ) -> Result<SnapshotId, StoreError> {
        if snapshot.snapshot_id.is_empty() {
            snapshot.compute_id();
        }
        let sid = snapshot.snapshot_id.clone();

        {
            let mut conn = self.conn();
            let tx = conn.transaction().map_err(backend)?;
            {
                let mut sym_stmt = tx
                    .prepare_cached(
                        "INSERT OR IGNORE INTO symbol_blobs(version_hash, payload) VALUES (?1, ?2)",
                    )
                    .map_err(backend)?;
                let mut sym_idx_stmt = tx
                    .prepare_cached(
                        "INSERT OR IGNORE INTO snapshot_symbols(snapshot_id, symbol_id, version_hash, display_name, namespace, container_id, alive) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    )
                    .map_err(backend)?;
                for (sym_id, sv) in &snapshot.symbols {
                    let bytes = encode_blob(sv)?;
                    let key = Self::symbol_blob_key(&tx, sv)?;
                    sym_stmt.execute(params![key, bytes]).map_err(backend)?;
                    sym_idx_stmt
                        .execute(params![
                            sid,
                            sym_id,
                            key,
                            sv.display_name,
                            sv.namespace,
                            sv.container_id,
                            i64::from(sv.alive)
                        ])
                        .map_err(backend)?;
                }

                let mut ctr_stmt = tx
                    .prepare_cached(
                        "INSERT OR IGNORE INTO container_blobs(container_hash, payload) VALUES (?1, ?2)",
                    )
                    .map_err(backend)?;
                let mut ctr_idx_stmt = tx
                    .prepare_cached(
                        "INSERT OR IGNORE INTO snapshot_containers(snapshot_id, container_id, container_hash, path_meta) VALUES (?1, ?2, ?3, ?4)",
                    )
                    .map_err(backend)?;
                for (ctr_id, ctr) in &snapshot.containers {
                    let bytes = encode_blob(ctr)?;
                    ctr_stmt
                        .execute(params![ctr.container_hash, bytes])
                        .map_err(backend)?;
                    ctr_idx_stmt
                        .execute(params![sid, ctr_id, ctr.container_hash, ctr.path_meta])
                        .map_err(backend)?;
                }
            }

            // The `snapshot_symbols` / `snapshot_containers` rows above ARE the manifest.
            tx.execute(
                "INSERT OR IGNORE INTO snapshots(snapshot_id, parent_snapshot_id, sym_hashes, ctr_hashes) VALUES (?1, NULL, ?2, ?2)",
                params![sid, EMPTY_MANIFEST],
            )
            .map_err(backend)?;
            tx.commit().map_err(backend)?;
        }

        self.cache().insert(sid.clone(), snapshot);
        Ok(sid)
    }

    pub(crate) fn os_get_snapshot(&self, id: &str) -> Result<Snapshot, StoreError> {
        let cached = self.cache().get(id);
        if let Some(hit) = cached {
            return Ok((*hit).clone());
        }

        let conn = self.read_conn();
        let chain = Self::delta_chain(&conn, id)?;
        let (base_id, cold_deltas) = chain
            .split_last()
            .ok_or_else(|| StoreError::SnapshotNotFound(id.to_string()))?;
        let ancestor = {
            let mut cache = self.cache();
            chain
                .iter()
                .enumerate()
                .skip(1)
                .find_map(|(index, key)| cache.get(key).map(|snap| (index, snap)))
        };
        let (delta_ids, cached_base, manifest_chain) = match &ancestor {
            Some((index, snap)) => (&chain[..*index], Some(snap.as_ref()), &chain[..*index]),
            None => (cold_deltas, None, chain.as_slice()),
        };

        let snapshot = if has_legacy_manifest(&conn, manifest_chain)? {
            Self::load_legacy_snapshot(&conn, id, &chain)?
        } else {
            Snapshot {
                snapshot_id: id.to_string(),
                symbols: load_snapshot_objects(
                    &conn,
                    base_id,
                    delta_ids,
                    cached_base.map(|snap| &snap.symbols),
                    SYMBOL_BLOB_QUERIES,
                    None,
                )?,
                containers: load_snapshot_objects(
                    &conn,
                    base_id,
                    delta_ids,
                    cached_base.map(|snap| &snap.containers),
                    CONTAINER_BLOB_QUERIES,
                    Some(CTR_TOMBSTONE),
                )?,
            }
        };
        drop(conn);
        drop(ancestor);
        let snapshot = Arc::new(snapshot);
        self.cache().insert(id.to_string(), Arc::clone(&snapshot));
        Ok(Arc::try_unwrap(snapshot).unwrap_or_else(|cached| (*cached).clone()))
    }

    // Old stores can still have hashes in the JSON manifests alongside indexed rows.
    fn load_legacy_snapshot(
        conn: &Connection,
        id: &str,
        chain: &[SnapshotId],
    ) -> Result<Snapshot, StoreError> {
        let order: Vec<&str> = chain.iter().rev().map(String::as_str).collect();
        let (sym_hashes, ctr_hashes) = Self::manifest_from_index(conn, &order)?;

        let mut symbols = BTreeMap::new();
        {
            let mut stmt = conn
                .prepare_cached("SELECT payload FROM symbol_blobs WHERE version_hash = ?1")
                .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
            for (sym_id, vh) in sym_hashes {
                let bytes: Vec<u8> = stmt.query_row(params![vh], |r| r.get(0)).map_err(|_| {
                    StoreError::SnapshotNotFound(format!("missing symbol blob {vh}"))
                })?;
                let sv: SymbolVersion = decode_blob(&bytes)?;
                symbols.insert(sym_id, sv);
            }
        }

        let mut containers = BTreeMap::new();
        {
            let mut stmt = conn
                .prepare_cached("SELECT payload FROM container_blobs WHERE container_hash = ?1")
                .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
            for (ctr_id, ch) in ctr_hashes {
                let bytes: Vec<u8> = stmt.query_row(params![ch], |r| r.get(0)).map_err(|_| {
                    StoreError::SnapshotNotFound(format!("missing container blob {ch}"))
                })?;
                let ctr: Container = decode_blob(&bytes)?;
                containers.insert(ctr_id, ctr);
            }
        }

        Ok(Snapshot {
            snapshot_id: id.to_string(),
            symbols,
            containers,
        })
    }

    pub(crate) fn os_has_snapshot(&self, id: &str) -> bool {
        if self.cache().contains(id) {
            return true;
        }
        let conn = self.read_conn();
        conn.query_row(
            "SELECT 1 FROM snapshots WHERE snapshot_id = ?1",
            params![id],
            |_| Ok(()),
        )
        .optional()
        .unwrap_or(None)
        .is_some()
    }

    pub(crate) fn os_put_commit(&mut self, commit: Commit) -> Result<CommitId, StoreError> {
        // `seq` is the commit generation number the bounded DAG walks rely on (#26).
        sace_engine::dag::check_commit_seq(self, &commit)?;
        let cid = commit.commit_id.clone();
        let json = serde_json::to_string(&commit).map_err(codec_err)?;
        let conn = self.conn();
        conn.execute(
            "INSERT OR IGNORE INTO commits(commit_id, payload) VALUES (?1, ?2)",
            params![cid, json],
        )
        .map_err(backend)?;
        Ok(cid)
    }

    pub(crate) fn os_get_commit(&self, id: &str) -> Result<Commit, StoreError> {
        let conn = self.read_conn();
        let json: Option<String> = conn
            .query_row(
                "SELECT payload FROM commits WHERE commit_id = ?1",
                params![id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| StoreError::CommitNotFound(e.to_string()))?;
        let Some(json) = json else {
            return Err(StoreError::CommitNotFound(id.to_string()));
        };
        serde_json::from_str(&json).map_err(|e| StoreError::CommitNotFound(e.to_string()))
    }

    pub(crate) fn os_get_ref(&self, name: &str) -> Result<CommitId, StoreError> {
        let conn = self.read_conn();
        let cid: Option<String> = conn
            .query_row(
                "SELECT commit_id FROM refs WHERE name = ?1",
                params![name],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| StoreError::RefNotFound(e.to_string()))?;
        cid.ok_or_else(|| StoreError::RefNotFound(name.to_string()))
    }

    pub(crate) fn os_delete_ref(&mut self, name: &str) -> Result<CommitId, StoreError> {
        let mut conn = self.conn();
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(backend)?;
        let previous: Option<String> = tx
            .query_row(
                "SELECT commit_id FROM refs WHERE name = ?1",
                params![name],
                |r| r.get(0),
            )
            .optional()
            .map_err(backend)?;
        let Some(previous) = previous else {
            return Err(StoreError::RefNotFound(name.to_string()));
        };
        let head = Self::commit_snapshot(&tx, &previous)?;
        tx.execute("DELETE FROM refs WHERE name = ?1", params![name])
            .map_err(backend)?;
        if let Some(head) = head {
            Self::prune_head_indexes_in_tx(&tx, Dedupe::At(&head))?;
        }
        tx.commit().map_err(backend)?;
        Ok(previous)
    }

    pub(crate) fn os_list_refs(&self) -> BTreeMap<RefName, CommitId> {
        let conn = self.read_conn();
        let mut out = BTreeMap::new();
        let Ok(mut stmt) = conn.prepare("SELECT name, commit_id FROM refs") else {
            return out;
        };
        if let Ok(rows) =
            stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        {
            for row in rows.flatten() {
                out.insert(row.0, row.1);
            }
        }
        out
    }

    pub(crate) fn os_cas_ref(
        &mut self,
        name: &str,
        expected: Option<&str>,
        new_commit: CommitId,
    ) -> Result<(), StoreError> {
        let mut conn = self.conn();
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| StoreError::RefNotFound(e.to_string()))?;
        Self::cas_ref_in(&tx, name, expected, &new_commit)?;
        tx.commit()
            .map_err(|e| StoreError::RefNotFound(e.to_string()))?;
        Ok(())
    }

    pub(crate) fn os_ancestors(&self, commit_id: &str) -> Result<BTreeSet<CommitId>, StoreError> {
        let mut visited = BTreeSet::new();
        let mut queue = VecDeque::new();
        let first = self.get_commit(commit_id)?;
        visited.insert(first.commit_id.clone());
        queue.push_back(first);

        while let Some(c) = queue.pop_front() {
            for p in &c.parents {
                if visited.insert(p.clone())
                    && let Ok(pc) = self.get_commit(p)
                {
                    queue.push_back(pc);
                }
            }
        }
        Ok(visited)
    }

    pub(crate) fn os_pin_snapshot(
        &mut self,
        pin_id: &str,
        snapshot_id: SnapshotId,
    ) -> Result<(), StoreError> {
        let conn = self.conn();
        conn.execute(
            "INSERT OR IGNORE INTO gc_pins(pin_id, snapshot_id) VALUES (?1, ?2)",
            params![pin_id, snapshot_id],
        )
        .map_err(backend)?;
        Ok(())
    }

    pub(crate) fn os_narrow_pin(
        &mut self,
        pin_id: &str,
        keep_snapshot: SnapshotId,
    ) -> Result<(), StoreError> {
        let mut conn = self.conn();
        // One transaction: on any error it rolls back and the previous (superset) pins survive.
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(backend)?;
        tx.execute(
            "INSERT OR IGNORE INTO gc_pins(pin_id, snapshot_id) VALUES (?1, ?2)",
            params![pin_id, keep_snapshot],
        )
        .map_err(backend)?;
        let released = tx
            .execute(
                "DELETE FROM gc_pins WHERE pin_id = ?1 AND snapshot_id != ?2",
                params![pin_id, keep_snapshot],
            )
            .map_err(backend)?;
        // A released pin may have been the last one keeping a pinned overlay alive (#284).
        if released > 0 {
            Self::prune_pinned_indexes_in_tx(&tx)?;
        }
        tx.commit().map_err(backend)
    }

    pub(crate) fn os_unpin(&mut self, pin_id: &str) {
        let mut conn = self.conn();
        // Pin and the overlays only it kept alive go together (#284). Should the prune fail, the
        // bare pin is still released: a leftover overlay only retains storage (the next prune
        // reclaims it), never serves a wrong read.
        if let Ok(tx) = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate) {
            let pruned = tx
                .execute("DELETE FROM gc_pins WHERE pin_id = ?1", params![pin_id])
                .map_err(backend)
                .and_then(|released| {
                    if released > 0 {
                        Self::prune_pinned_indexes_in_tx(&tx)?;
                    }
                    tx.commit().map_err(backend)
                });
            if pruned.is_ok() {
                return;
            }
        }
        let _ = conn.execute("DELETE FROM gc_pins WHERE pin_id = ?1", params![pin_id]);
    }

    pub(crate) fn os_gc_sweep(&mut self) -> usize {
        let refs_map = self.list_refs();
        let mut ref_heads: Vec<(RefName, SnapshotId)> = Vec::new();
        let mut roots: BTreeSet<SnapshotId> = BTreeSet::new();
        for (rname, cid) in refs_map {
            if let Ok(c) = self.get_commit(&cid) {
                roots.insert(c.snapshot_id.clone());
                ref_heads.push((rname, c.snapshot_id));
            }
        }

        let mut conn = self.conn();

        // Step 0 (#74, #77): one HEAD index per ref-HEAD snapshot. Drops indexes (and overlays)
        // no ref's HEAD is at anymore and the identical per-branch copies written before #74.
        if let Ok(tx) = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate) {
            let _ = Self::prune_head_indexes_in_tx(&tx, Dedupe::Everywhere)
                .and_then(|()| tx.commit().map_err(backend));
        }
        // A materialized base that outlived its refs (overlays layered on it, #77) is a root
        // too: its `head_*` rows reference blobs only its snapshot keeps alive.
        if let Ok(mut stmt) = conn.prepare("SELECT snapshot_id FROM head_refs_synced")
            && let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0))
        {
            for sid in rows.flatten() {
                if roots.insert(sid.clone()) {
                    ref_heads.push((String::new(), sid));
                }
            }
        }

        // Step 1: Compact synced delta HEAD snapshots in-place into standalone base snapshots
        for (_, head_sid) in &ref_heads {
            let is_delta: bool = conn
                .query_row(
                    "SELECT parent_snapshot_id IS NOT NULL FROM snapshots WHERE snapshot_id = ?1",
                    params![head_sid],
                    |r| r.get::<_, i64>(0),
                )
                .optional()
                .unwrap_or(None)
                .unwrap_or(0)
                != 0;
            // The index of `head_sid` may be keyed by another ref sharing it (#74).
            let synced_key = Self::find_synced_head_ref(&conn, head_sid);

            if is_delta && let Ok(tx) = conn.transaction() {
                let compacted = if let Some(rname) = synced_key.as_ref() {
                    let _ = tx.execute(
                        "INSERT OR REPLACE INTO snapshot_symbols(snapshot_id, symbol_id, version_hash, display_name, namespace, container_id, alive) \
                         SELECT ?1, symbol_id, version_hash, display_name, namespace, container_id, alive \
                         FROM head_symbols WHERE ref_name = ?2",
                        params![head_sid, rname],
                    );
                    let _ = tx.execute(
                        "INSERT OR REPLACE INTO snapshot_containers(snapshot_id, container_id, container_hash, path_meta) \
                         SELECT ?1, container_id, container_hash, path_meta \
                         FROM head_containers WHERE ref_name = ?2",
                        params![head_sid, rname],
                    );
                    true
                } else {
                    // A ref left behind without an index (#74): compact from its delta chain.
                    Self::materialize_base_rows_in_tx(&tx, head_sid).unwrap_or(false)
                };
                if !compacted {
                    continue;
                }

                // The `snapshot_symbols` / `snapshot_containers` rows just copied ARE the full manifest.
                let _ = tx.execute(
                    "UPDATE snapshots SET parent_snapshot_id = NULL, sym_hashes = ?1, ctr_hashes = ?1 WHERE snapshot_id = ?2",
                    params![EMPTY_MANIFEST, head_sid],
                );
                let _ = tx.execute(
                    "DELETE FROM snapshot_sym_deltas WHERE snapshot_id = ?1",
                    params![head_sid],
                );
                let _ = tx.execute(
                    "DELETE FROM snapshot_ctr_deltas WHERE snapshot_id = ?1",
                    params![head_sid],
                );
                let _ = tx.commit();
            }
        }

        {
            if let Ok(mut stmt) = conn.prepare("SELECT snapshot_id FROM gc_pins")
                && let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0))
            {
                for sid in rows.flatten() {
                    roots.insert(sid);
                }
            }
        }

        // Expand `keep` by walking `parent_snapshot_id` transitively (`delta_gc_closure_preserves_chain`)!
        let mut keep: BTreeSet<SnapshotId> = BTreeSet::new();
        for r in &roots {
            if let Ok(chain) = Self::delta_chain(&conn, r) {
                for anc in chain {
                    keep.insert(anc);
                }
            } else {
                keep.insert(r.clone());
            }
        }

        let mut all_snaps: Vec<SnapshotId> = Vec::new();
        {
            if let Ok(mut stmt) = conn.prepare("SELECT snapshot_id FROM snapshots")
                && let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0))
            {
                for sid in rows.flatten() {
                    all_snaps.push(sid);
                }
            }
        }

        let dead_snaps: Vec<SnapshotId> = all_snaps
            .into_iter()
            .filter(|s| !keep.contains(s))
            .collect();
        let reclaimed = dead_snaps.len();

        if !dead_snaps.is_empty()
            && let Ok(tx) = conn.transaction()
        {
            for sid in &dead_snaps {
                let _ = tx.execute("DELETE FROM snapshots WHERE snapshot_id = ?1", params![sid]);
                let _ = tx.execute(
                    "DELETE FROM snapshot_symbols WHERE snapshot_id = ?1",
                    params![sid],
                );
                let _ = tx.execute(
                    "DELETE FROM snapshot_containers WHERE snapshot_id = ?1",
                    params![sid],
                );
                let _ = tx.execute(
                    "DELETE FROM snapshot_sym_deltas WHERE snapshot_id = ?1",
                    params![sid],
                );
                let _ = tx.execute(
                    "DELETE FROM snapshot_ctr_deltas WHERE snapshot_id = ?1",
                    params![sid],
                );
            }

            // Reclaim blobs unreferenced by any surviving snapshot (base or delta)
            let (live_sym_hashes, live_ctr_hashes) = Self::live_blob_hashes(&tx);

            let mut dead_sym_blobs = Vec::new();
            if let Ok(mut stmt) = tx.prepare("SELECT version_hash FROM symbol_blobs")
                && let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0))
            {
                for h in rows.flatten() {
                    if !live_sym_hashes.contains(&h) {
                        dead_sym_blobs.push(h);
                    }
                }
            }
            for h in dead_sym_blobs {
                let _ = tx.execute(
                    "DELETE FROM symbol_blobs WHERE version_hash = ?1",
                    params![h],
                );
            }

            let mut dead_ctr_blobs = Vec::new();
            if let Ok(mut stmt) = tx.prepare("SELECT container_hash FROM container_blobs")
                && let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0))
            {
                for h in rows.flatten() {
                    if !live_ctr_hashes.contains(&h) {
                        dead_ctr_blobs.push(h);
                    }
                }
            }
            for h in dead_ctr_blobs {
                let _ = tx.execute(
                    "DELETE FROM container_blobs WHERE container_hash = ?1",
                    params![h],
                );
            }

            let _ = tx.commit();
        }

        drop(conn);
        self.cache().retain_only(&keep);
        reclaimed
    }

    pub(crate) fn os_get_symbol_in_snapshot(
        &self,
        snapshot_id: &str,
        symbol_id: &str,
    ) -> Result<Option<SymbolVersion>, StoreError> {
        let conn = self.read_conn();
        match Self::resolve_sym_hash(&conn, snapshot_id, symbol_id)? {
            Some(vh) => Ok(Some(Self::load_sym_blob(&conn, &vh)?)),
            None => Ok(None),
        }
    }

    pub(crate) fn os_get_symbols_in_snapshot(
        &self,
        snapshot_id: &str,
        symbol_ids: &BTreeSet<SymbolId>,
    ) -> Result<BTreeMap<SymbolId, SymbolVersion>, StoreError> {
        if symbol_ids.is_empty() {
            return Ok(BTreeMap::new());
        }
        let conn = self.read_conn();
        let mut out = BTreeMap::new();
        for sid in symbol_ids {
            if let Some(vh) = Self::resolve_sym_hash(&conn, snapshot_id, sid)? {
                out.insert(sid.clone(), Self::load_sym_blob(&conn, &vh)?);
            }
        }
        Ok(out)
    }

    pub(crate) fn os_symbol_versions_in_snapshot(
        &self,
        snapshot_id: &str,
        symbol_ids: &BTreeSet<SymbolId>,
    ) -> Result<BTreeMap<SymbolId, VersionHash>, StoreError> {
        if symbol_ids.is_empty() {
            return Ok(BTreeMap::new());
        }
        let conn = self.read_conn();
        let mut out = BTreeMap::new();
        for sid in symbol_ids {
            if let Some(vh) = Self::resolve_sym_hash(&conn, snapshot_id, sid)? {
                out.insert(sid.clone(), vh);
            }
        }
        Ok(out)
    }

    pub(crate) fn os_search_symbols_in_snapshot(
        &self,
        snapshot_id: &str,
        query: &str,
        limit: usize,
    ) -> Result<Vec<SymbolVersion>, StoreError> {
        self.search_exact(snapshot_id, query, &SearchFilter::new(limit))
    }

    pub(crate) fn os_search_symbols_filtered_in_snapshot(
        &self,
        snapshot_id: &str,
        query: &str,
        filter: &SearchFilter,
    ) -> Result<Vec<SymbolVersion>, StoreError> {
        self.search_exact(snapshot_id, query, filter)
    }

    pub(crate) fn os_search_symbols_bm25_in_snapshot(
        &self,
        snapshot_id: &str,
        query: &str,
        filter: &SearchFilter,
    ) -> Result<Vec<ScoredSymbol>, StoreError> {
        if filter.limit == 0 {
            return Ok(Vec::new());
        }
        let Some(match_q) = sace_engine::search::fts5_match_query(query) else {
            return Ok(Vec::new());
        };
        let Some((conn, idx)) = self.leased_head_idx(snapshot_id)? else {
            // Historical snapshot: rank it in memory (same columns and weights).
            let snap = self.get_snapshot(snapshot_id)?;
            return Ok(sace_engine::search::bm25_rank_snapshot(
                &snap, query, filter,
            ));
        };
        let [w_name, w_path, w_contract, w_doc] = sace_engine::search::BM25_WEIGHTS;
        // Phase 1: rank ids only (integer-keyed joins, no blob decoding) with every filter
        // applied before LIMIT. Phase 2: decode just the top `limit` blobs.
        let mut sql = format!(
            "SELECT m.symbol_id, bm25(head_search_fts, {w_name:.1}, {w_path:.1}, {w_contract:.1}, {w_doc:.1}) AS score \
             FROM head_search_fts \
             JOIN head_search_fts_ids m ON m.id = head_search_fts.rowid"
        );
        let mut args: Vec<rusqlite::types::Value> = vec![match_q.into(), idx.key.clone().into()];
        if let Some(prefix) = filter.path_prefix.as_deref().filter(|p| !p.is_empty()) {
            sql.push_str(
                " JOIN head_containers c ON c.ref_name = m.ref_name AND c.container_id = m.container_id \
                 AND c.path_meta >= ?3",
            );
            args.push(prefix.to_string().into());
            if let Some(hi) = Self::prefix_upper_bound(prefix) {
                sql.push_str(" AND c.path_meta < ?4");
                args.push(hi.into());
            }
        }
        sql.push_str(" WHERE head_search_fts MATCH ?1 AND m.ref_name = ?2");
        if !sace_engine::search::query_wants_stmt_symbols(query) {
            // Hide `__stmt_N` statement pseudo-symbols (pure noise for BM25) unless the query
            // asks for them. `substr`, never `LIKE`: `_` is a LIKE wildcard.
            let prefix = sace_engine::search::STMT_PSEUDO_PREFIX;
            let _ = write!(
                sql,
                " AND NOT EXISTS (SELECT 1 FROM head_symbols hs \
                 WHERE hs.ref_name = m.ref_name AND hs.symbol_id = m.symbol_id \
                 AND substr(hs.display_name, 1, {}) = '{prefix}')",
                prefix.len()
            );
        }
        if let Some(kind) = filter.kind.as_deref() {
            args.push(kind.to_string().into());
            let _ = write!(sql, " AND m.kind = ?{}", args.len());
        }
        args.push(sql_limit(filter.limit).into());
        let _ = write!(
            sql,
            " ORDER BY score ASC, m.symbol_id ASC LIMIT ?{}",
            args.len()
        );
        // Rank each layer with the same SQL (key in `?2`): one FTS5 table, so `bm25()` scores of
        // base and overlay rows are directly comparable. The base drops masked ids (over-fetched
        // by that many) and the layers are merged on (score, symbol_id) like the SQL order.
        let masked = Self::masked_ids(&conn, &idx, MASK_SYM)?;
        let mut ranked: Vec<(String, f64, &str)> = Vec::new();
        {
            let mut stmt = conn.prepare_cached(&sql).map_err(backend)?;
            let last = args.len() - 1;
            for (key, is_base) in std::iter::once((idx.key.as_str(), true))
                .chain(idx.ov.as_deref().map(|ov| (ov, false)))
            {
                args[1] = key.to_string().into();
                if is_base {
                    args[last] = sql_limit(filter.limit.saturating_add(masked.len())).into();
                }
                let rows = stmt
                    .query_map(rusqlite::params_from_iter(args.iter()), |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?))
                    })
                    .map_err(backend)?;
                for row in rows {
                    let (sid, score) = row.map_err(backend)?;
                    if !(is_base && masked.contains(&sid)) {
                        ranked.push((sid, score, key));
                    }
                }
            }
        }
        if idx.ov.is_some() {
            ranked.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
            ranked.truncate(filter.limit);
        }
        let mut blob = conn
            .prepare_cached(
                "SELECT b.payload FROM head_symbols s \
                 JOIN symbol_blobs b ON b.version_hash = s.version_hash \
                 WHERE s.ref_name = ?1 AND s.symbol_id = ?2 AND s.alive = 1",
            )
            .map_err(backend)?;
        let mut out = Vec::with_capacity(ranked.len());
        for (sid, score, key) in ranked {
            let bytes: Option<Vec<u8>> = blob
                .query_row(params![key, sid], |r| r.get(0))
                .optional()
                .map_err(backend)?;
            if let Some(bytes) = bytes {
                out.push(ScoredSymbol {
                    symbol: decode_blob(&bytes)?,
                    // FTS5 `bm25()` is "lower is better"; expose "higher is better".
                    score: -score,
                });
            }
        }
        Ok(out)
    }

    pub(crate) fn os_unresolved_edge_stats_in_snapshot(
        &self,
        snapshot_id: &str,
        target_name: &str,
    ) -> Result<(usize, usize), StoreError> {
        let Some((conn, idx)) = self.leased_head_idx(snapshot_id)? else {
            let snap = self.get_snapshot(snapshot_id)?;
            let mut total = 0;
            let mut matching = 0;
            for (_, sv) in snap.live_symbols() {
                for e in sv.refs.iter().filter(|e| e.kind == EdgeKind::Unresolved) {
                    total += 1;
                    if sace_engine::search::unresolved_names_target(&e.to, target_name) {
                        matching += 1;
                    }
                }
            }
            return Ok((total, matching));
        };
        let mut total: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM head_unresolved_edges WHERE ref_name = ?1",
                params![idx.key],
                |r| r.get(0),
            )
            .map_err(backend)?;
        if let Some(ov) = idx.ov.as_deref() {
            // Minus the base edges of masked symbols, plus the overlay's own edges.
            let hidden: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM head_overlay_masks k \
                     JOIN head_unresolved_edges e ON e.ref_name = ?1 AND e.from_id = k.id \
                     WHERE k.ov_key = ?2 AND k.kind = ?3",
                    params![idx.key, ov, MASK_SYM],
                    |r| r.get(0),
                )
                .map_err(backend)?;
            let own: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM head_unresolved_edges WHERE ref_name = ?1",
                    params![ov],
                    |r| r.get(0),
                )
                .map_err(backend)?;
            total = total - hidden + own;
        }
        let mut matching = 0usize;
        if !target_name.is_empty() {
            let pat = format!(
                "%{}%",
                target_name
                    .replace('\\', "\\\\")
                    .replace('%', "\\%")
                    .replace('_', "\\_")
            );
            let mut stmt = conn
                .prepare_cached(
                    "SELECT from_id, to_name FROM head_unresolved_edges \
                     WHERE ref_name = ?1 AND to_name LIKE ?2 ESCAPE '\\'",
                )
                .map_err(backend)?;
            let masked = Self::masked_ids(&conn, &idx, MASK_SYM)?;
            for (key, is_base) in std::iter::once((idx.key.as_str(), true))
                .chain(idx.ov.as_deref().map(|ov| (ov, false)))
            {
                let rows = stmt
                    .query_map(params![key, pat], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    })
                    .map_err(backend)?;
                for row in rows {
                    let (from, to) = row.map_err(backend)?;
                    if !(is_base && masked.contains(&from))
                        && sace_engine::search::unresolved_names_target(&to, target_name)
                    {
                        matching += 1;
                    }
                }
            }
        }
        Ok((usize::try_from(total).unwrap_or(0), matching))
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
        if let Some(idx) = Self::head_idx(&conn, snapshot_id)? {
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
            let masked = Self::masked_ids(&conn, &idx, MASK_CTR)?;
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

        Self::historical_containers(&conn, snapshot_id, prefix, usize::MAX)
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
        if let Some(idx) = Self::head_idx(&conn, snapshot_id)? {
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
                let masked = Self::masked_ids(&conn, &idx, MASK_SYM)?;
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
        let chain = Self::delta_chain(&conn, snapshot_id)?;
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
            if let Some(vh) = Self::resolve_sym_hash_on_chain(&conn, &chain, &sid)?
                && let Ok(sv) = Self::load_sym_blob(&conn, &vh)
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
        let mut out = BTreeMap::new();
        for cid in container_ids {
            if let Some(ch) = Self::resolve_ctr_hash(&conn, snapshot_id, cid)? {
                out.insert(cid.clone(), Self::load_ctr_blob(&conn, &ch)?);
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

    pub(crate) fn os_grep_in_snapshot(
        &self,
        snapshot_id: &str,
        pattern: &str,
        limit: usize,
    ) -> Result<Vec<SymbolVersion>, StoreError> {
        self.grep_filtered_in_snapshot(snapshot_id, pattern, "", limit)
    }

    pub(crate) fn os_grep_filtered_in_snapshot(
        &self,
        snapshot_id: &str,
        pattern: &str,
        prefix: &str,
        limit: usize,
    ) -> Result<Vec<SymbolVersion>, StoreError> {
        let conn = self.read_conn();
        if limit == 0 {
            return Ok(Vec::new());
        }
        let idx = Self::head_idx(&conn, snapshot_id)?;
        // Trigram index path: patterns of >= 3 chars on a HEAD whose body index is synced (for an
        // overlay: its base's; the overlay's own body rows move with every write). The FTS5
        // phrase query narrows candidates; `contains` re-checks every hit so results are
        // byte-for-byte the streaming scan's (`symbol_id` order, exact case-sensitive substring).
        let fts_idx = if pattern.chars().count() < 3 {
            None
        } else if let Some(over) = idx.as_ref().filter(|i| i.ov.is_some()) {
            match Self::index_snapshot(&conn, &over.key)? {
                Some(base_sid) => Self::find_body_fts_ref(&conn, &base_sid)?
                    .filter(|k| *k == over.key)
                    .map(|_| over.clone()),
                None => None,
            }
        } else {
            Self::find_body_fts_ref(&conn, snapshot_id)?.map(|key| HeadIdx { key, ov: None })
        };
        let plan = match (fts_idx, idx) {
            (Some(fi), _) => Some((
                fi,
                // Body index rows of the layer, newest record per symbol via `head_symbols`.
                "SELECT b.payload FROM head_bodies_fts f \
                 CROSS JOIN head_bodies_fts_ids m ON m.id = f.rowid \
                 CROSS JOIN head_symbols s ON s.ref_name = m.ref_name AND s.symbol_id = m.symbol_id \
                 CROSS JOIN symbol_blobs b ON b.version_hash = s.version_hash \
                 WHERE head_bodies_fts MATCH ?2 AND m.ref_name = ?1 AND s.alive = 1 \
                 AND (?3 = '' OR EXISTS (SELECT 1 FROM head_containers c \
                     WHERE c.ref_name = s.ref_name AND c.container_id = s.container_id \
                     AND c.path_meta >= ?3 AND (?4 IS NULL OR c.path_meta < ?4))) \
                 ORDER BY s.symbol_id ASC",
                trigram_and_query(pattern),
            )),
            // Blob payloads are zstd-compressed, so SQL `LIKE` cannot see into them: stream live
            // HEAD blobs row-by-row in `symbol_id` order, decode, and match in Rust (O(1) RAM).
            (None, Some(i)) if prefix.is_empty() => Some((
                i,
                "SELECT b.payload FROM head_symbols s \
                 JOIN symbol_blobs b ON b.version_hash = s.version_hash \
                 WHERE s.ref_name = ?1 AND s.alive = 1 AND ?2 = '' AND ?3 = '' AND ?4 IS NULL \
                 ORDER BY s.symbol_id ASC",
                String::new(),
            )),
            (None, Some(i)) => Some((
                i,
                "SELECT b.payload FROM head_containers c INDEXED BY idx_hc_path \
                 CROSS JOIN head_symbols s INDEXED BY idx_hs_ctr \
                 ON s.ref_name = c.ref_name AND s.container_id = c.container_id \
                 CROSS JOIN symbol_blobs b ON b.version_hash = s.version_hash \
                 WHERE c.ref_name = ?1 AND ?2 = '' AND c.path_meta >= ?3 \
                 AND (?4 IS NULL OR c.path_meta < ?4) AND s.alive = 1 \
                 ORDER BY s.symbol_id ASC",
                String::new(),
            )),
            (None, None) => None,
        };
        if let Some((idx, sql, query)) = plan {
            let hi = Self::prefix_upper_bound(prefix);
            let mut stmt = conn.prepare_cached(sql).map_err(backend)?;
            let mut ov_rows: Vec<SymbolVersion> = Vec::new();
            if let Some(ov) = idx.ov.as_deref() {
                let mut rows = stmt
                    .query(params![ov, query, prefix, hi])
                    .map_err(backend)?;
                while let Some(sv) = Self::next_blob_strict(&mut rows)? {
                    ov_rows.push(sv);
                }
            }
            let masked = Self::masked_ids(&conn, &idx, MASK_SYM)?;
            let mut rows = stmt
                .query(params![idx.key, query, prefix, hi])
                .map_err(backend)?;
            let mut out = Vec::new();
            Self::merge_layers(
                || Self::next_blob_strict(&mut rows),
                ov_rows,
                Self::sym_id_of,
                &masked,
                |sv| {
                    if sv.body.contains(pattern) {
                        out.push(sv);
                    }
                    Ok(out.len() < limit)
                },
            )?;
            return Ok(out);
        }
        if pattern.chars().count() >= 3
            && let Some(hits) = Self::grep_ancestor(&conn, snapshot_id, pattern, prefix, limit)?
        {
            return Ok(hits);
        }
        if !prefix.is_empty() {
            drop(conn);
            let containers = self.list_containers_in_snapshot(snapshot_id, prefix)?;
            let ids = containers.into_iter().map(|c| c.container_id).collect();
            return Ok(self
                .get_container_slice(snapshot_id, &ids)?
                .symbols
                .into_values()
                .filter(|sv| sv.body.contains(pattern))
                .take(limit)
                .collect());
        }
        Self::grep_unindexed_history(&conn, snapshot_id, pattern, limit)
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
                        if edge.kind == EdgeKind::Unresolved
                            || !seen_edge_targets.insert(edge.to.clone())
                        {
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
                                if edge.kind == EdgeKind::Unresolved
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

    pub(crate) fn os_record_runtime_edges(
        &mut self,
        edges: &[sace_model::RuntimeEdge],
    ) -> Result<usize, StoreError> {
        self.record_runtime_edges_impl(edges)
    }

    pub(crate) fn os_runtime_edges_to(
        &self,
        target_id: &str,
    ) -> Result<Vec<sace_model::RuntimeEdge>, StoreError> {
        self.runtime_edges_to_impl(target_id)
    }

    pub(crate) fn os_runtime_edge_count(&self) -> Result<usize, StoreError> {
        self.runtime_edge_count_impl()
    }

    pub(crate) fn os_edge_tallies_in_snapshot(
        &self,
        snapshot_id: &str,
    ) -> Result<Vec<sace_engine::ContainerTally>, StoreError> {
        self.edge_tallies_impl(snapshot_id)
    }

    pub(crate) fn os_unresolved_edges_in_snapshot(
        &self,
        snapshot_id: &str,
        path_prefix: &str,
    ) -> Result<Vec<sace_engine::UnresolvedEdge>, StoreError> {
        self.unresolved_edges_impl(snapshot_id, path_prefix)
    }

    pub(crate) fn os_supports_delta_commit(&self) -> bool {
        true
    }

    pub(crate) fn os_record_export_provenance(
        &mut self,
        receipts: &[(SymbolId, VersionHash, ExportProvenance)],
    ) -> Result<(), StoreError> {
        if receipts.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn();
        let tx = conn.transaction().map_err(backend)?;
        {
            let mut stmt = tx
                .prepare_cached(
                    "INSERT INTO export_receipts(symbol_id, version_hash, body_commit, \
                     meta_commit, last_commit) VALUES (?1, ?2, ?3, ?4, ?5) \
                     ON CONFLICT(symbol_id, version_hash) DO UPDATE SET \
                     body_commit = excluded.body_commit, meta_commit = excluded.meta_commit, \
                     last_commit = excluded.last_commit",
                )
                .map_err(backend)?;
            for (sid, vh, p) in receipts {
                stmt.execute(params![
                    sid,
                    vh,
                    p.body_commit,
                    p.meta_commit,
                    p.last_commit
                ])
                .map_err(backend)?;
            }
        }
        tx.commit().map_err(backend)
    }

    pub(crate) fn os_lookup_export_provenance(
        &self,
        symbol_id: &str,
        version_hash: &str,
    ) -> Result<Option<ExportProvenance>, StoreError> {
        let conn = self.read_conn();
        let mut stmt = conn
            .prepare_cached(
                "SELECT body_commit, meta_commit, last_commit FROM export_receipts \
                 WHERE symbol_id = ?1 AND version_hash = ?2",
            )
            .map_err(backend)?;
        stmt.query_row(params![symbol_id, version_hash], |r| {
            Ok(ExportProvenance {
                body_commit: r.get(0)?,
                meta_commit: r.get(1)?,
                last_commit: r.get(2)?,
            })
        })
        .optional()
        .map_err(backend)
    }

    pub(crate) fn os_record_git_sha(
        &mut self,
        git_sha: &str,
        commit_id: &str,
    ) -> Result<(), StoreError> {
        let sha = sace_engine::normalized_git_sha(git_sha)?;
        Self::record_git_sha_in(&self.conn(), &sha, commit_id)
    }

    pub(crate) fn os_resolve_git_sha(
        &self,
        sha_or_prefix: &str,
    ) -> Result<Option<CommitId>, StoreError> {
        let prefix = sha_or_prefix.trim().to_ascii_lowercase();
        if prefix.is_empty() || !prefix.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(None);
        }
        let conn = self.read_conn();
        // Prefix range scan on the primary key (hex never needs LIKE escaping).
        let hi = Self::prefix_upper_bound(&prefix).unwrap_or_else(|| format!("{prefix}~"));
        let mut stmt = conn
            .prepare_cached(
                "SELECT git_sha, commit_id FROM git_commits \
                 WHERE git_sha >= ?1 AND git_sha < ?2 ORDER BY git_sha LIMIT 3",
            )
            .map_err(backend)?;
        let hits: Vec<(String, String)> = stmt
            .query_map(params![prefix, hi], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(backend)?
            .collect::<Result<_, _>>()
            .map_err(backend)?;
        match hits.as_slice() {
            [] => Ok(None),
            [(_, cid)] => Ok(Some(cid.clone())),
            many => Err(StoreError::Backend(format!(
                "ambiguous git SHA prefix `{prefix}`: matches {}",
                many.iter()
                    .map(|(sha, _)| sha.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ))),
        }
    }

    pub(crate) fn os_git_shas_for_commit(
        &self,
        commit_id: &str,
    ) -> Result<Vec<String>, StoreError> {
        let conn = self.read_conn();
        let mut stmt = conn
            .prepare_cached("SELECT git_sha FROM git_commits WHERE commit_id = ?1 ORDER BY git_sha")
            .map_err(backend)?;
        let rows = stmt
            .query_map(params![commit_id], |r| r.get::<_, String>(0))
            .map_err(backend)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(backend)
    }

    pub(crate) fn os_record_git_ref_cursor(
        &mut self,
        ref_name: &str,
        git_sha: &str,
        commit_id: &str,
    ) -> Result<(), StoreError> {
        let sha = sace_engine::normalized_git_sha(git_sha)?;
        Self::record_git_ref_cursor_in(&self.conn(), ref_name, &sha, commit_id)
    }

    pub(crate) fn os_get_git_ref_cursor(
        &self,
        ref_name: &str,
    ) -> Result<Option<(String, CommitId)>, StoreError> {
        self.read_conn()
            .query_row(
                "SELECT git_sha, commit_id FROM git_ref_cursors WHERE ref_name = ?1",
                params![ref_name],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()
            .map_err(backend)
    }

    pub(crate) fn os_record_git_checkout_provenance(
        &mut self,
        commit_id: &str,
        git_sha: &str,
        prefix: &str,
    ) -> Result<(), StoreError> {
        let sha = sace_engine::normalized_git_sha(git_sha)?;
        self.conn()
            .execute(
                "INSERT INTO git_checkout_provenance(commit_id, git_sha, prefix) VALUES (?1, ?2, ?3) \
                 ON CONFLICT(commit_id) DO UPDATE SET git_sha = excluded.git_sha, prefix = excluded.prefix",
                params![commit_id, sha, prefix],
            )
            .map_err(backend)?;
        Ok(())
    }

    pub(crate) fn os_git_checkout_provenance(
        &self,
        commit_id: &str,
    ) -> Result<Option<(String, String)>, StoreError> {
        self.read_conn()
            .query_row(
                "SELECT git_sha, prefix FROM git_checkout_provenance WHERE commit_id = ?1",
                params![commit_id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()
            .map_err(backend)
    }

    pub(crate) fn os_commit_delta(
        &mut self,
        ref_name: &str,
        expected_parent_commit: &str,
        parent_snapshot_id: &str,
        new_snapshot_id: SnapshotId,
        commit: Commit,
        delta_symbols: &BTreeMap<SymbolId, SymbolVersion>,
        delta_containers: &BTreeMap<ContainerId, Container>,
    ) -> Result<CommitId, StoreError> {
        self.commit_delta_full(DeltaCommit {
            ref_name,
            expected_parent_commit,
            parent_snapshot_id,
            new_snapshot_id: &new_snapshot_id,
            commit: &commit,
            delta_symbols,
            delta_containers,
            deleted_containers: &BTreeSet::new(),
            pins: CommitPins::NONE,
        })
    }

    pub(crate) fn os_commit_delta_full(
        &mut self,
        delta: DeltaCommit<'_>,
    ) -> Result<CommitId, StoreError> {
        // `seq` is the commit generation number the bounded DAG walks rely on (#26).
        sace_engine::dag::check_commit_seq(self, delta.commit)?;
        let mut conn = self.conn();
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
        let cid = Self::commit_delta_in_tx(&tx, delta)?;
        tx.commit()
            .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
        Ok(cid)
    }

    pub(crate) fn os_commit_git_sync(
        &mut self,
        landing: GitSyncLanding<'_>,
        git_sha: &str,
    ) -> Result<CommitId, StoreError> {
        let sha = sace_engine::normalized_git_sha(git_sha)?;
        if let GitSyncLanding::Delta(delta) = landing {
            sace_engine::dag::check_commit_seq(self, delta.commit)?;
        }
        let mut conn = self.conn();
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(backend)?;
        let commit_id = match landing {
            GitSyncLanding::Delta(delta) => Self::commit_delta_in_tx(&tx, delta)?,
            GitSyncLanding::Ref {
                ref_name,
                expected,
                commit_id,
            } => {
                Self::cas_ref_in(&tx, ref_name, expected, commit_id)?;
                commit_id.to_owned()
            }
        };
        Self::record_git_sha_in(&tx, &sha, &commit_id)?;
        Self::record_git_ref_cursor_in(&tx, landing.ref_name(), &sha, &commit_id)?;
        tx.commit().map_err(backend)?;
        Ok(commit_id)
    }
}
