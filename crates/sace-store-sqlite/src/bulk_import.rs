//! Fresh-store loading in one transaction, with the WAL checkpoint before publication.

use crate::codec::encode_blobs;
use crate::schema::INITIAL_IMPORT_INDEXES;
use crate::{EMPTY_MANIFEST, SqliteStore, backend, codec_err};
use rusqlite::{Connection, Transaction, TransactionBehavior, params};
use sace_engine::StoreError;
use sace_model::{Commit, CommitId, EdgeKind, Snapshot, SnapshotId, SymbolVersion};
use std::collections::BTreeMap;

const DROP_INITIAL_IMPORT_INDEXES: &str = "
    DROP INDEX IF EXISTS idx_ss_ctr;
    DROP INDEX IF EXISTS idx_sc_path;
    DROP INDEX IF EXISTS idx_hs_ctr;
    DROP INDEX IF EXISTS idx_hs_scope;
    DROP INDEX IF EXISTS idx_hs_name;
    DROP INDEX IF EXISTS idx_hc_path;
    DROP INDEX IF EXISTS idx_he_rev;
";

impl SqliteStore {
    /// Whether the store has no object graph or materialized HEAD.
    pub fn is_empty_for_initial_import(&self) -> Result<bool, StoreError> {
        is_empty(&self.conn())
    }

    /// Write the first snapshot, root commit and HEAD index in one transaction.
    /// Only publish the database once this call has successfully checkpointed the WAL.
    pub fn bulk_initial_import(
        &mut self,
        mut snapshot: Snapshot,
        root_commit: Commit,
        primary_ref: &str,
    ) -> Result<(SnapshotId, CommitId), StoreError> {
        require_empty(&self.conn())?;
        if snapshot.snapshot_id.is_empty() {
            snapshot.compute_id();
        }
        if root_commit.snapshot_id != snapshot.snapshot_id || !root_commit.parents.is_empty() {
            return Err(StoreError::Backend(
                "initial import requires a root commit for the supplied snapshot".into(),
            ));
        }

        let (symbol_keys, symbol_blobs) = prepare_symbols(&snapshot)?;
        let mut containers = BTreeMap::new();
        for container in snapshot.containers.values() {
            containers
                .entry(&container.container_hash)
                .or_insert(container);
        }
        let container_blobs = encode_blobs(&containers.values().copied().collect::<Vec<_>>())?;
        let commit_json = serde_json::to_string(&root_commit).map_err(codec_err)?;
        let snapshot_id = snapshot.snapshot_id.clone();
        let commit_id = root_commit.commit_id;

        {
            let mut conn = self.conn();
            let auto_checkpoint: i64 = conn
                .pragma_query_value(None, "wal_autocheckpoint", |row| row.get(0))
                .map_err(backend)?;
            let result = (|| {
                conn.execute_batch(
                    "PRAGMA synchronous = OFF; PRAGMA cache_size = -256000;
                     PRAGMA temp_store = MEMORY; PRAGMA wal_autocheckpoint = 0;",
                )
                .map_err(backend)?;
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(backend)?;
                require_empty(&tx)?;
                tx.execute_batch(DROP_INITIAL_IMPORT_INDEXES)
                    .map_err(backend)?;
                insert_blobs(
                    &tx,
                    "INSERT INTO symbol_blobs VALUES (?1, ?2)",
                    symbol_blobs,
                )?;
                insert_blobs(
                    &tx,
                    "INSERT INTO container_blobs VALUES (?1, ?2)",
                    containers
                        .keys()
                        .map(|key| key.as_str())
                        .zip(container_blobs),
                )?;
                insert_snapshot_rows(&tx, &snapshot, &symbol_keys)?;
                tx.execute(
                    "INSERT INTO commits(commit_id, payload) VALUES (?1, ?2)",
                    params![commit_id, commit_json],
                )
                .map_err(backend)?;
                tx.execute(
                    "INSERT INTO refs(name, commit_id) VALUES (?1, ?2)",
                    params![primary_ref, commit_id],
                )
                .map_err(backend)?;
                insert_head_rows(&tx, primary_ref, &snapshot, &symbol_keys)?;
                tx.execute_batch(INITIAL_IMPORT_INDEXES).map_err(backend)?;
                tx.commit().map_err(backend)
            })();
            let restore =
                conn.execute_batch("PRAGMA synchronous = NORMAL; PRAGMA cache_size = -16384;");
            let restore_checkpoint =
                conn.pragma_update(None, "wal_autocheckpoint", auto_checkpoint);
            restore.map_err(backend)?;
            restore_checkpoint.map_err(backend)?;
            result?;

            // A successful query alone does not guarantee a successful checkpoint.
            let (busy, frames, copied): (i64, i64, i64) = conn
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })
                .map_err(backend)?;
            if busy != 0 || frames != copied {
                return Err(StoreError::Backend(
                    "initial import WAL checkpoint incomplete".into(),
                ));
            }
        }

        self.cache().insert(snapshot_id.clone(), snapshot);
        Ok((snapshot_id, commit_id))
    }
}

fn is_empty(conn: &Connection) -> Result<bool, StoreError> {
    conn.query_row(
        "SELECT NOT (EXISTS(SELECT 1 FROM snapshots) OR EXISTS(SELECT 1 FROM commits)
            OR EXISTS(SELECT 1 FROM refs) OR EXISTS(SELECT 1 FROM head_refs_synced)
            OR EXISTS(SELECT 1 FROM symbol_blobs) OR EXISTS(SELECT 1 FROM container_blobs)
            OR EXISTS(SELECT 1 FROM snapshot_symbols) OR EXISTS(SELECT 1 FROM snapshot_containers))",
        [],
        |row| row.get(0),
    )
    .map_err(backend)
}

fn require_empty(conn: &Connection) -> Result<(), StoreError> {
    if is_empty(conn)? {
        return Ok(());
    }
    Err(StoreError::Backend(
        "initial import requires an empty store".into(),
    ))
}

type EncodedSymbols = (Vec<String>, Vec<(String, Vec<u8>)>);

fn prepare_symbols(snapshot: &Snapshot) -> Result<EncodedSymbols, StoreError> {
    // Snapshot maps have deterministic symbol-ID order. The first payload owns the
    // plain version hash, including when an identical payload appears under another ID.
    let mut unique = BTreeMap::<String, &SymbolVersion>::new();
    let mut keys = Vec::with_capacity(snapshot.symbols.len());
    for symbol in snapshot.symbols.values() {
        let key = match unique.get(&symbol.version_hash) {
            Some(first) if *first != symbol => SqliteStore::colliding_symbol_blob_key(symbol),
            _ => symbol.version_hash.clone(),
        };
        let stored = unique.entry(key.clone()).or_insert(symbol);
        if *stored != symbol {
            return Err(StoreError::Backend(format!(
                "multiple symbol payloads for blob key {key}"
            )));
        }
        keys.push(key);
    }
    let encoded = encode_blobs(&unique.values().copied().collect::<Vec<_>>())?;
    Ok((keys, unique.into_keys().zip(encoded).collect()))
}

fn insert_blobs(
    tx: &Transaction<'_>,
    sql: &str,
    blobs: impl IntoIterator<Item = (impl AsRef<str>, Vec<u8>)>,
) -> Result<(), StoreError> {
    let mut insert = tx.prepare(sql).map_err(backend)?;
    for (key, payload) in blobs {
        insert
            .execute(params![key.as_ref(), payload])
            .map_err(backend)?;
    }
    Ok(())
}

fn insert_snapshot_rows(
    tx: &Transaction<'_>,
    snapshot: &Snapshot,
    symbol_keys: &[String],
) -> Result<(), StoreError> {
    let sid = &snapshot.snapshot_id;
    let mut symbols = tx.prepare(
        "INSERT INTO snapshot_symbols(snapshot_id, symbol_id, version_hash, display_name, namespace, container_id, alive)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    ).map_err(backend)?;
    for ((id, sv), key) in snapshot.symbols.iter().zip(symbol_keys) {
        symbols
            .execute(params![
                sid,
                id,
                key,
                sv.display_name,
                sv.namespace,
                sv.container_id,
                sv.alive
            ])
            .map_err(backend)?;
    }
    let mut containers = tx.prepare(
        "INSERT INTO snapshot_containers(snapshot_id, container_id, container_hash, path_meta) VALUES (?1, ?2, ?3, ?4)",
    ).map_err(backend)?;
    for (id, ctr) in &snapshot.containers {
        containers
            .execute(params![sid, id, ctr.container_hash, ctr.path_meta])
            .map_err(backend)?;
    }
    tx.execute(
        "INSERT INTO snapshots(snapshot_id, parent_snapshot_id, sym_hashes, ctr_hashes) VALUES (?1, NULL, ?2, ?2)",
        params![sid, EMPTY_MANIFEST],
    ).map_err(backend)?;
    Ok(())
}

fn insert_head_rows(
    tx: &Transaction<'_>,
    primary_ref: &str,
    snapshot: &Snapshot,
    symbol_keys: &[String],
) -> Result<(), StoreError> {
    let mut symbols = tx.prepare(
        "INSERT INTO head_symbols(ref_name, symbol_id, version_hash, display_name, namespace, container_id, alive)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    ).map_err(backend)?;
    let mut containers = tx.prepare(
        "INSERT INTO head_containers(ref_name, container_id, container_hash, path_meta) VALUES (?1, ?2, ?3, ?4)",
    ).map_err(backend)?;
    let mut edges = tx
        .prepare("INSERT OR IGNORE INTO head_edges(ref_name, from_id, to_id) VALUES (?1, ?2, ?3)")
        .map_err(backend)?;
    let mut names = tx
        .prepare(
            "INSERT INTO head_symbols_fts(ref_name, symbol_id, display_name) VALUES (?1, ?2, ?3)",
        )
        .map_err(backend)?;
    let mut body_ids = tx
        .prepare(
            "INSERT INTO head_bodies_fts_ids(ref_name, symbol_id) VALUES (?1, ?2) RETURNING id",
        )
        .map_err(backend)?;
    let mut bodies = tx
        .prepare("INSERT INTO head_bodies_fts(rowid, body) VALUES (?1, ?2)")
        .map_err(backend)?;

    for (id, ctr) in &snapshot.containers {
        // The legacy HEAD rebuild filters the container tombstone.
        if !ctr.container_hash.is_empty() {
            containers
                .execute(params![primary_ref, id, ctr.container_hash, ctr.path_meta])
                .map_err(backend)?;
        }
    }
    for ((id, sv), key) in snapshot.symbols.iter().zip(symbol_keys) {
        symbols
            .execute(params![
                primary_ref,
                id,
                key,
                sv.display_name,
                sv.namespace,
                sv.container_id,
                sv.alive
            ])
            .map_err(backend)?;
        if !sv.alive {
            continue;
        }
        names
            .execute(params![primary_ref, id, sv.display_name])
            .map_err(backend)?;
        for target in sv
            .refs
            .iter()
            .filter(|edge| edge.kind != EdgeKind::Unresolved)
            .map(|edge| &edge.to)
            .chain(sv.parent_id.iter())
        {
            edges
                .execute(params![primary_ref, id, target])
                .map_err(backend)?;
        }
        let body_id: i64 = body_ids
            .query_row(params![primary_ref, id], |row| row.get(0))
            .map_err(backend)?;
        bodies.execute(params![body_id, sv.body]).map_err(backend)?;
        let path = snapshot
            .containers
            .get(&sv.container_id)
            .filter(|ctr| !ctr.container_hash.is_empty())
            .map_or("", |ctr| ctr.path_meta.as_str());
        SqliteStore::insert_search_row(tx, primary_ref, sv, path)?;
    }

    tx.execute(
        "INSERT INTO head_refs_synced(ref_name, snapshot_id) VALUES (?1, ?2)",
        params![primary_ref, snapshot.snapshot_id],
    )
    .map_err(backend)?;
    SqliteStore::mark_body_fts_synced(tx, primary_ref, &snapshot.snapshot_id)?;
    SqliteStore::mark_search_fts_synced(tx, primary_ref, &snapshot.snapshot_id)
}
