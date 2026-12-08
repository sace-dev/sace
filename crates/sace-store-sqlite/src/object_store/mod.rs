//! `ObjectStore` snapshot, commit, ref, pin, and GC implementations for [`SqliteStore`].

mod bulk_reads;
pub(crate) use bulk_reads::QUALIFIED_NAME_INDEXES;
mod commit_ops;
mod graph_queries;
mod search_grep;
mod slice_delta;
mod snapshot_digest;

#[cfg(test)]
mod delta_chain_tests;

use crate::codec::{CTR_TOMBSTONE, EMPTY_MANIFEST, codec_err, decode_blob, encode_blob};
use crate::{Dedupe, SqliteStore, backend};
use rusqlite::{Connection, OptionalExtension, params};
use sace_engine::{ObjectStore, StoreError};
use sace_model::{Commit, CommitId, Container, RefName, Snapshot, SnapshotId, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;
use std::thread;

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

    pub(crate) fn os_get_snapshot_shared(&self, id: &str) -> Result<Arc<Snapshot>, StoreError> {
        let cached = self.cache().get(id);
        if let Some(hit) = cached {
            return Ok(hit);
        }

        let mut conn = self.read_conn();
        conn.pin_transaction()?;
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

        let snapshot = Self::load_snapshot_from_chain(
            &conn,
            id,
            &chain,
            base_id,
            delta_ids,
            cached_base,
            manifest_chain,
        )?;
        drop(conn);
        drop(ancestor);
        let snapshot = Arc::new(snapshot);
        self.cache().insert(id.to_string(), Arc::clone(&snapshot));
        Ok(snapshot)
    }

    pub(crate) fn load_snapshot_at(conn: &Connection, id: &str) -> Result<Snapshot, StoreError> {
        let chain = Self::delta_chain(conn, id)?;
        let (base_id, deltas) = chain
            .split_last()
            .ok_or_else(|| StoreError::SnapshotNotFound(id.to_owned()))?;
        Self::load_snapshot_from_chain(conn, id, &chain, base_id, deltas, None, &chain)
    }

    fn load_snapshot_from_chain(
        conn: &Connection,
        id: &str,
        chain: &[SnapshotId],
        base_id: &str,
        delta_ids: &[SnapshotId],
        cached_base: Option<&Snapshot>,
        manifest_chain: &[SnapshotId],
    ) -> Result<Snapshot, StoreError> {
        if has_legacy_manifest(conn, manifest_chain)? {
            return Self::load_legacy_snapshot(conn, id, chain);
        }
        Ok(Snapshot {
            snapshot_id: id.to_owned(),
            symbols: load_snapshot_objects(
                conn,
                base_id,
                delta_ids,
                cached_base.map(|snap| &snap.symbols),
                SYMBOL_BLOB_QUERIES,
                None,
            )?,
            containers: load_snapshot_objects(
                conn,
                base_id,
                delta_ids,
                cached_base.map(|snap| &snap.containers),
                CONTAINER_BLOB_QUERIES,
                Some(CTR_TOMBSTONE),
            )?,
        })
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
        Self::commit_at(&conn, id)
    }

    pub(crate) fn commit_at(conn: &Connection, id: &str) -> Result<Commit, StoreError> {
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
}
