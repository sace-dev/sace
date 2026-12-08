//! Fresh-store loading in one transaction, with single-write build and batched inserts.

use crate::codec::encode_blobs;
use crate::schema::INITIAL_IMPORT_INDEXES;
use crate::source_inventory::{SourceInput, record_initial_in_tx};
use crate::{EMPTY_MANIFEST, ReadPool, SqliteStore, backend, codec_err};
use rusqlite::types::{ToSql, ToSqlOutput, ValueRef};
use rusqlite::{Connection, Transaction, TransactionBehavior, params, params_from_iter};
use sace_engine::StoreError;
use sace_model::{Commit, CommitId, Container, EdgeKind, Snapshot, SnapshotId, SymbolVersion};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::Path;
use std::thread;

const DROP_INITIAL_IMPORT_INDEXES: &str = "
    DROP INDEX IF EXISTS idx_ss_ctr;
    DROP INDEX IF EXISTS idx_sc_path;
    DROP INDEX IF EXISTS idx_hs_ctr;
    DROP INDEX IF EXISTS idx_hs_scope;
    DROP INDEX IF EXISTS idx_hs_name;
    DROP INDEX IF EXISTS idx_hc_path;
    DROP INDEX IF EXISTS idx_he_rev;
";

/// Multi-row INSERT batch sizes (all stay far below `SQLITE_MAX_VARIABLE_NUMBER = 32766`).
const BLOB_BATCH: usize = 128;

const SYM_BATCH: usize = 128;
const CTR_BATCH: usize = 128;
const EDGE_BATCH: usize = 256;
const SEARCH_BATCH: usize = 128;
const BODY_BATCH: usize = 128;

impl SqliteStore {
    /// Initial imports above this symbol count skip synchronous `head_bodies_fts` trigram
    /// indexing so import latency stays bounded; `grep` transparently uses its exact streaming
    /// fallback until [`Self::warm_body_fts`] or a subsequent delta commit builds the index.
    pub const BULK_IMPORT_DEFER_BODY_FTS_THRESHOLD: usize = 5_000;

    /// Whether the store has no object graph or materialized HEAD.
    pub fn is_empty_for_initial_import(&self) -> Result<bool, StoreError> {
        is_empty(&self.conn())
    }

    /// Write the first snapshot, root commit and HEAD index in one transaction.
    /// Only publish the database once this call has restored WAL mode and verified a clean checkpoint.
    // @sace-calls db_main_file
    // @sace-calls try_enter_single_write_mode
    // @sace-calls restore_wal_mode
    // @sace-calls checkpoint_wal_truncate
    // @sace-calls prepare_search_columns
    // @sace-calls insert_symbol_blobs
    // @sace-calls insert_container_blobs
    pub fn bulk_initial_import(
        &mut self,
        snapshot: Snapshot,
        root_commit: Commit,
        primary_ref: &str,
    ) -> Result<(SnapshotId, CommitId), StoreError> {
        self.bulk_import_inner(
            snapshot,
            root_commit,
            primary_ref,
            None::<std::iter::Empty<_>>,
        )
    }

    /// Import the initial graph and the exact raw filesystem inventory in one transaction.
    pub fn bulk_initial_import_with_sources(
        &mut self,
        snapshot: Snapshot,
        root_commit: Commit,
        primary_ref: &str,
        entries: impl IntoIterator<Item = Result<SourceInput, StoreError>>,
    ) -> Result<(SnapshotId, CommitId), StoreError> {
        self.bulk_import_inner(snapshot, root_commit, primary_ref, Some(entries))
    }

    fn bulk_import_inner(
        &mut self,
        mut snapshot: Snapshot,
        root_commit: Commit,
        primary_ref: &str,
        entries: Option<impl IntoIterator<Item = Result<SourceInput, StoreError>>>,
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
                .entry(container.container_hash.as_str())
                .or_insert(container);
        }
        let container_blobs = encode_blobs(&containers.values().copied().collect::<Vec<_>>())?;
        let search_columns = prepare_search_columns(&snapshot)?;
        let caller_directives =
            sace_engine::graph_audit::collect_caller_directives(snapshot.symbols.values());
        let commit_json = serde_json::to_string(&root_commit).map_err(codec_err)?;
        let snapshot_id = snapshot.snapshot_id.clone();
        let commit_id = root_commit.commit_id;

        let pool_size = self.readers.len();
        let (db_file, auto_checkpoint, orig_journal_mode) = {
            let conn = self.conn();
            let db_file = db_main_file(&conn)?;
            let auto_checkpoint: i64 = conn
                .pragma_query_value(None, "wal_autocheckpoint", |row| row.get(0))
                .map_err(backend)?;
            let orig_journal_mode: String = conn
                .query_row("PRAGMA journal_mode", [], |row| row.get(0))
                .map_err(backend)?;
            (db_file, auto_checkpoint, orig_journal_mode)
        };
        let is_file_backed = !db_file.is_empty();
        // Temporarily close pooled read-only connections owned by `self` (`&mut self` guarantees
        // exclusivity) so the writer can acquire exclusive single-write journal mode on the empty DB.
        if pool_size > 0 && is_file_backed {
            self.readers = ReadPool::disabled();
        }

        let (restore_pragmas, restore_checkpoint, restore_journal, result, checkpoint_result) = {
            let mut conn = self.conn();
            let single_write = is_file_backed
                && orig_journal_mode.eq_ignore_ascii_case("wal")
                && try_enter_single_write_mode(&conn);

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
                insert_symbol_blobs(&tx, &symbol_blobs)?;
                insert_container_blobs(&tx, &containers, &container_blobs)?;
                insert_snapshot_rows(&tx, &snapshot, &symbol_keys)?;
                crate::caller_directives::save_initial_caller_directives(
                    &tx,
                    &snapshot_id,
                    &caller_directives,
                )?;
                tx.execute(
                    "INSERT INTO commits(commit_id, payload) VALUES (?1, ?2)",
                    params![commit_id, commit_json],
                )
                .map_err(backend)?;
                if let Some(entries) = entries {
                    record_initial_in_tx(&tx, &commit_id, entries)?;
                }
                tx.execute(
                    "INSERT INTO refs(name, commit_id) VALUES (?1, ?2)",
                    params![primary_ref, commit_id],
                )
                .map_err(backend)?;
                insert_head_rows(&tx, primary_ref, &snapshot, &search_columns)?;
                tx.execute_batch(INITIAL_IMPORT_INDEXES).map_err(backend)?;
                tx.commit().map_err(backend)
            })();

            let restore_pragmas =
                conn.execute_batch("PRAGMA synchronous = NORMAL; PRAGMA cache_size = -16384;");
            let restore_checkpoint =
                conn.pragma_update(None, "wal_autocheckpoint", auto_checkpoint);
            let restore_journal = if single_write {
                restore_wal_mode(&conn)
            } else {
                Ok(())
            };
            let checkpoint_result = if result.is_ok()
                && restore_pragmas.is_ok()
                && restore_checkpoint.is_ok()
                && restore_journal.is_ok()
            {
                checkpoint_wal_truncate(&conn)
            } else {
                Ok(())
            };
            (
                restore_pragmas,
                restore_checkpoint,
                restore_journal,
                result,
                checkpoint_result,
            )
        };

        let restore_pool = if pool_size > 0 && is_file_backed {
            match ReadPool::open(Path::new(&db_file), pool_size) {
                Ok(pool) => {
                    self.readers = pool;
                    Ok(())
                }
                Err(err) => Err(err),
            }
        } else {
            Ok(())
        };

        restore_pragmas.map_err(backend)?;
        restore_checkpoint.map_err(backend)?;
        restore_journal?;
        restore_pool?;
        result?;
        checkpoint_result?;

        self.cache().insert(snapshot_id.clone(), snapshot);
        Ok((snapshot_id, commit_id))
    }
}

fn db_main_file(conn: &Connection) -> Result<String, StoreError> {
    conn.query_row(
        "SELECT file FROM pragma_database_list WHERE name = 'main'",
        [],
        |row| row.get(0),
    )
    .map_err(backend)
}

/// Switch a file-backed empty WAL store to `locking_mode = EXCLUSIVE` + `journal_mode = MEMORY`
/// so newly allocated pages are written once directly to `.db` (zero WAL double-write) while
/// still preserving atomic `ROLLBACK` on SQL errors via the tiny in-RAM schema rollback journal.
/// Returns `false` (leaving WAL active) if an external reader prevents exclusive mode.
fn try_enter_single_write_mode(conn: &Connection) -> bool {
    if conn
        .execute_batch("PRAGMA locking_mode = EXCLUSIVE;")
        .is_err()
    {
        return false;
    }
    let switched = conn
        .query_row("PRAGMA journal_mode = MEMORY;", [], |row| {
            row.get::<_, String>(0)
        })
        .is_ok_and(|mode| mode.eq_ignore_ascii_case("memory"));
    if !switched {
        let _ = conn.execute_batch("PRAGMA locking_mode = NORMAL;");
        return false;
    }
    true
}

fn restore_wal_mode(conn: &Connection) -> Result<(), StoreError> {
    conn.execute_batch("PRAGMA locking_mode = NORMAL;")
        .map_err(backend)?;
    let mode: String = conn
        .query_row("PRAGMA journal_mode = WAL;", [], |row| row.get(0))
        .map_err(backend)?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Err(StoreError::Backend(format!(
            "failed to restore WAL journal mode after initial import (got {mode})"
        )));
    }
    // Conclude a normal-mode read transaction so SQLite releases the prior EXCLUSIVE file lock
    // immediately even when no pooled readers are reopened (pool_size == 0).
    let _: i64 = conn
        .query_row("SELECT 1 FROM sqlite_schema LIMIT 1", [], |row| row.get(0))
        .map_err(backend)?;
    Ok(())
}

fn checkpoint_wal_truncate(conn: &Connection) -> Result<(), StoreError> {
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
    Ok(())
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

fn multi_row_insert_sql(prefix: &str, cols: usize, rows: usize) -> String {
    let mut sql = String::with_capacity(prefix.len() + 8 + rows * (cols * 2 + 3));
    sql.push_str(prefix);
    sql.push_str(" VALUES ");
    for r in 0..rows {
        if r > 0 {
            sql.push(',');
        }
        sql.push('(');
        for c in 0..cols {
            if c > 0 {
                sql.push(',');
            }
            sql.push('?');
        }
        sql.push(')');
    }
    sql
}

pub(crate) enum SqlArg<'a> {
    Text(&'a str),
    Blob(&'a [u8]),
    Int(i64),
}

impl ToSql for SqlArg<'_> {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        match *self {
            Self::Text(s) => Ok(ToSqlOutput::Borrowed(ValueRef::Text(s.as_bytes()))),
            Self::Blob(b) => Ok(ToSqlOutput::Borrowed(ValueRef::Blob(b))),
            Self::Int(i) => Ok(ToSqlOutput::Borrowed(ValueRef::Integer(i))),
        }
    }
}

// @sace-calls multi_row_insert_sql
// @sace-calls to_sql
pub(crate) fn exec_batched<'a, T, F>(
    tx: &Transaction<'_>,
    prefix: &str,
    cols: usize,
    batch_size: usize,
    items: &'a [T],
    mut push_row: F,
) -> Result<(), StoreError>
where
    F: FnMut(&'a T, &mut Vec<SqlArg<'a>>),
{
    if items.is_empty() {
        return Ok(());
    }
    let full_chunks = items.len() / batch_size;
    let remainder = items.len() % batch_size;
    let mut params_buf: Vec<SqlArg<'a>> = Vec::with_capacity(batch_size * cols);
    if full_chunks > 0 {
        let sql = multi_row_insert_sql(prefix, cols, batch_size);
        let mut stmt = tx.prepare(&sql).map_err(backend)?;
        for chunk in items[..full_chunks * batch_size].chunks_exact(batch_size) {
            params_buf.clear();
            for item in chunk {
                push_row(item, &mut params_buf);
            }
            stmt.execute(params_from_iter(params_buf.iter()))
                .map_err(backend)?;
        }
    }
    if remainder > 0 {
        let sql = multi_row_insert_sql(prefix, cols, remainder);
        let mut stmt = tx.prepare(&sql).map_err(backend)?;
        params_buf.clear();
        for item in &items[full_chunks * batch_size..] {
            push_row(item, &mut params_buf);
        }
        stmt.execute(params_from_iter(params_buf.iter()))
            .map_err(backend)?;
    }
    Ok(())
}

type EncodedSymbols<'a> = (Vec<Cow<'a, str>>, Vec<(Cow<'a, str>, Vec<u8>)>);

fn prepare_symbols(snapshot: &Snapshot) -> Result<EncodedSymbols<'_>, StoreError> {
    // Snapshot maps have deterministic symbol-ID order. The first payload owns the
    // plain version hash, including when an identical payload appears under another ID.
    let mut unique = BTreeMap::<Cow<'_, str>, &SymbolVersion>::new();
    let mut keys = Vec::with_capacity(snapshot.symbols.len());
    for symbol in snapshot.symbols.values() {
        let key: Cow<'_, str> = match unique.get(symbol.version_hash.as_str()) {
            Some(first) if *first != symbol => {
                Cow::Owned(SqliteStore::colliding_symbol_blob_key(symbol))
            }
            _ => Cow::Borrowed(symbol.version_hash.as_str()),
        };
        if let Some(stored) = unique.get(&key) {
            if *stored != symbol {
                return Err(StoreError::Backend(format!(
                    "multiple symbol payloads for blob key {key}"
                )));
            }
        } else {
            unique.insert(key.clone(), symbol);
        }
        keys.push(key);
    }
    let encoded = encode_blobs(&unique.values().copied().collect::<Vec<_>>())?;
    Ok((keys, unique.into_keys().zip(encoded).collect()))
}

struct PreparedSearchRow<'a> {
    sv: &'a SymbolVersion,
    columns: [String; 4],
}

fn prepare_search_columns(snapshot: &Snapshot) -> Result<Vec<PreparedSearchRow<'_>>, StoreError> {
    let mut live: Vec<(&SymbolVersion, &str)> = Vec::with_capacity(snapshot.symbols.len());
    for sv in snapshot.symbols.values() {
        if !sv.alive {
            continue;
        }
        let path = snapshot
            .containers
            .get(&sv.container_id)
            .filter(|ctr| !ctr.container_hash.is_empty())
            .map_or("", |ctr| ctr.path_meta.as_str());
        live.push((sv, path));
    }
    if live.is_empty() {
        return Ok(Vec::new());
    }
    let compute_chunk = |chunk: &[(&SymbolVersion, &str)]| -> Vec<[String; 4]> {
        chunk
            .iter()
            .map(|(sv, path)| sace_engine::search::symbol_columns(sv, path))
            .collect()
    };
    let workers = thread::available_parallelism().map_or(1, std::num::NonZero::get);
    let chunk_size = live.len().div_ceil(workers).max(256);
    let columns: Vec<[String; 4]> = if live.len() <= chunk_size {
        compute_chunk(&live)
    } else {
        let mut chunks = live.chunks(chunk_size);
        let Some(first_chunk) = chunks.next() else {
            return Ok(Vec::new());
        };
        thread::scope(|scope| {
            let mut handles = Vec::new();
            let mut failure = None;
            for chunk in chunks {
                match thread::Builder::new().spawn_scoped(scope, move || compute_chunk(chunk)) {
                    Ok(handle) => handles.push(handle),
                    Err(error) => {
                        failure = Some(StoreError::Backend(error.to_string()));
                        break;
                    }
                }
            }
            let mut out = Vec::with_capacity(live.len());
            out.extend(compute_chunk(first_chunk));
            for handle in handles {
                match handle.join() {
                    Ok(mut chunk) => out.append(&mut chunk),
                    Err(_) => {
                        if failure.is_none() {
                            failure = Some(StoreError::Backend(
                                "search tokenization worker panicked".into(),
                            ));
                        }
                    }
                }
            }
            failure.map_or(Ok(out), Err)
        })?
    };
    Ok(live
        .into_iter()
        .zip(columns)
        .map(|((sv, _), columns)| PreparedSearchRow { sv, columns })
        .collect())
}

// @sace-calls exec_batched
fn insert_symbol_blobs(
    tx: &Transaction<'_>,
    blobs: &[(Cow<'_, str>, Vec<u8>)],
) -> Result<(), StoreError> {
    exec_batched(
        tx,
        "INSERT INTO symbol_blobs(version_hash, payload)",
        2,
        BLOB_BATCH,
        blobs,
        |(key, payload), out| {
            out.push(SqlArg::Text(key.as_ref()));
            out.push(SqlArg::Blob(payload.as_slice()));
        },
    )
}

fn insert_container_blobs(
    tx: &Transaction<'_>,
    containers: &BTreeMap<&str, &Container>,
    encoded: &[Vec<u8>],
) -> Result<(), StoreError> {
    let pairs: Vec<(&str, &[u8])> = containers
        .keys()
        .copied()
        .zip(encoded.iter().map(Vec::as_slice))
        .collect();
    exec_batched(
        tx,
        "INSERT INTO container_blobs(container_hash, payload)",
        2,
        BLOB_BATCH,
        &pairs,
        |(key, payload), out| {
            out.push(SqlArg::Text(key));
            out.push(SqlArg::Blob(payload));
        },
    )
}

fn insert_snapshot_rows(
    tx: &Transaction<'_>,
    snapshot: &Snapshot,
    symbol_keys: &[Cow<'_, str>],
) -> Result<(), StoreError> {
    let sid = snapshot.snapshot_id.as_str();
    let sym_rows: Vec<(&str, &SymbolVersion, &str)> = snapshot
        .symbols
        .iter()
        .zip(symbol_keys)
        .map(|((id, sv), key)| (id.as_str(), sv, key.as_ref()))
        .collect();
    exec_batched(
        tx,
        "INSERT INTO snapshot_symbols(snapshot_id, symbol_id, version_hash, display_name, namespace, container_id, alive)",
        7,
        SYM_BATCH,
        &sym_rows,
        |(id, sv, key), out| {
            out.push(SqlArg::Text(sid));
            out.push(SqlArg::Text(id));
            out.push(SqlArg::Text(key));
            out.push(SqlArg::Text(&sv.display_name));
            out.push(SqlArg::Text(&sv.namespace));
            out.push(SqlArg::Text(&sv.container_id));
            out.push(SqlArg::Int(i64::from(sv.alive)));
        },
    )?;

    let ctr_rows: Vec<(&str, &Container)> = snapshot
        .containers
        .iter()
        .map(|(id, ctr)| (id.as_str(), ctr))
        .collect();
    exec_batched(
        tx,
        "INSERT INTO snapshot_containers(snapshot_id, container_id, container_hash, path_meta)",
        4,
        CTR_BATCH,
        &ctr_rows,
        |(id, ctr), out| {
            out.push(SqlArg::Text(sid));
            out.push(SqlArg::Text(id));
            out.push(SqlArg::Text(&ctr.container_hash));
            out.push(SqlArg::Text(&ctr.path_meta));
        },
    )?;

    tx.execute(
        "INSERT INTO snapshots(snapshot_id, parent_snapshot_id, sym_hashes, ctr_hashes) VALUES (?1, NULL, ?2, ?2)",
        params![snapshot.snapshot_id, EMPTY_MANIFEST],
    )
    .map_err(backend)?;
    Ok(())
}

// @sace-calls insert_head_edges
// @sace-calls insert_head_search_fts
// @sace-calls insert_head_body_fts
fn insert_head_rows(
    tx: &Transaction<'_>,
    primary_ref: &str,
    snapshot: &Snapshot,
    search_rows: &[PreparedSearchRow<'_>],
) -> Result<(), StoreError> {
    // Bulk copy structural HEAD rows directly inside SQLite from the just-inserted snapshot rows.
    tx.execute(
        "INSERT INTO head_symbols(ref_name, symbol_id, version_hash, display_name, namespace, container_id, alive) \
         SELECT ?1, symbol_id, version_hash, display_name, namespace, container_id, alive \
         FROM snapshot_symbols WHERE snapshot_id = ?2",
        params![primary_ref, snapshot.snapshot_id],
    )
    .map_err(backend)?;
    tx.execute(
        "INSERT INTO head_containers(ref_name, container_id, container_hash, path_meta) \
         SELECT ?1, container_id, container_hash, path_meta \
         FROM snapshot_containers WHERE snapshot_id = ?2 AND container_hash != ''",
        params![primary_ref, snapshot.snapshot_id],
    )
    .map_err(backend)?;
    // Populate display-name trigram FTS5 index in one SQLite C-loop.
    tx.execute(
        "INSERT INTO head_symbols_fts(ref_name, symbol_id, display_name) \
         SELECT ref_name, symbol_id, display_name FROM head_symbols \
         WHERE ref_name = ?1 AND alive = 1",
        params![primary_ref],
    )
    .map_err(backend)?;

    insert_head_edges(tx, primary_ref, search_rows)?;
    insert_head_search_fts(tx, primary_ref, search_rows)?;

    // Defer full-body trigram FTS5 indexing on large repositories; small imports stay synchronous.
    if snapshot.symbols.len() <= SqliteStore::BULK_IMPORT_DEFER_BODY_FTS_THRESHOLD {
        insert_head_body_fts(tx, primary_ref, &snapshot.snapshot_id, search_rows)?;
    }

    tx.execute(
        "INSERT INTO head_refs_synced(ref_name, snapshot_id) VALUES (?1, ?2)",
        params![primary_ref, snapshot.snapshot_id],
    )
    .map_err(backend)?;
    SqliteStore::mark_search_fts_synced(tx, primary_ref, &snapshot.snapshot_id)
}

// @sace-calls exec_batched
fn insert_head_edges(
    tx: &Transaction<'_>,
    primary_ref: &str,
    search_rows: &[PreparedSearchRow<'_>],
) -> Result<(), StoreError> {
    let mut resolved_edges: Vec<(&str, &str)> = Vec::new();
    let mut unresolved_edges: Vec<(&str, &str)> = Vec::new();
    for row in search_rows {
        let sv = row.sv;
        let from = sv.symbol_id.as_str();
        for edge in &sv.refs {
            if edge.kind == EdgeKind::Unresolved {
                unresolved_edges.push((from, edge.to.as_str()));
            } else {
                resolved_edges.push((from, edge.to.as_str()));
            }
        }
        if let Some(parent) = sv.parent_id.as_deref() {
            resolved_edges.push((from, parent));
        }
    }
    exec_batched(
        tx,
        "INSERT OR IGNORE INTO head_edges(ref_name, from_id, to_id)",
        3,
        EDGE_BATCH,
        &resolved_edges,
        |(from, to), out| {
            out.push(SqlArg::Text(primary_ref));
            out.push(SqlArg::Text(from));
            out.push(SqlArg::Text(to));
        },
    )?;
    exec_batched(
        tx,
        "INSERT OR IGNORE INTO head_unresolved_edges(ref_name, from_id, to_name)",
        3,
        EDGE_BATCH,
        &unresolved_edges,
        |(from, to), out| {
            out.push(SqlArg::Text(primary_ref));
            out.push(SqlArg::Text(from));
            out.push(SqlArg::Text(to));
        },
    )
}

// @sace-calls exec_batched
fn insert_head_search_fts(
    tx: &Transaction<'_>,
    primary_ref: &str,
    search_rows: &[PreparedSearchRow<'_>],
) -> Result<(), StoreError> {
    let next_search_id: i64 = tx
        .query_row(
            "SELECT COALESCE(MAX(id), 0) + 1 FROM head_search_fts_ids",
            [],
            |row| row.get(0),
        )
        .map_err(backend)?;
    let search_with_ids: Vec<(i64, &PreparedSearchRow<'_>)> = search_rows
        .iter()
        .enumerate()
        .map(|(offset, row)| {
            let offset_i64 = i64::try_from(offset).map_err(backend)?;
            let id = next_search_id
                .checked_add(offset_i64)
                .ok_or_else(|| StoreError::Backend("search fts id overflow".into()))?;
            Ok((id, row))
        })
        .collect::<Result<_, StoreError>>()?;
    exec_batched(
        tx,
        "INSERT INTO head_search_fts_ids(id, ref_name, symbol_id, container_id, kind)",
        5,
        SEARCH_BATCH,
        &search_with_ids,
        |(id, row), out| {
            out.push(SqlArg::Int(*id));
            out.push(SqlArg::Text(primary_ref));
            out.push(SqlArg::Text(&row.sv.symbol_id));
            out.push(SqlArg::Text(&row.sv.container_id));
            out.push(SqlArg::Text(&row.sv.kind));
        },
    )?;
    exec_batched(
        tx,
        "INSERT INTO head_search_fts(rowid, name_tokens, path_tokens, contract_tokens, doc_tokens)",
        5,
        SEARCH_BATCH,
        &search_with_ids,
        |(id, row), out| {
            out.push(SqlArg::Int(*id));
            out.push(SqlArg::Text(&row.columns[0]));
            out.push(SqlArg::Text(&row.columns[1]));
            out.push(SqlArg::Text(&row.columns[2]));
            out.push(SqlArg::Text(&row.columns[3]));
        },
    )
}

// @sace-calls exec_batched
fn insert_head_body_fts(
    tx: &Transaction<'_>,
    primary_ref: &str,
    snapshot_id: &str,
    search_rows: &[PreparedSearchRow<'_>],
) -> Result<(), StoreError> {
    let next_body_id: i64 = tx
        .query_row(
            "SELECT COALESCE(MAX(id), 0) + 1 FROM head_bodies_fts_ids",
            [],
            |row| row.get(0),
        )
        .map_err(backend)?;
    let body_with_ids: Vec<(i64, &SymbolVersion)> = search_rows
        .iter()
        .enumerate()
        .map(|(offset, row)| {
            let offset_i64 = i64::try_from(offset).map_err(backend)?;
            let id = next_body_id
                .checked_add(offset_i64)
                .ok_or_else(|| StoreError::Backend("body fts id overflow".into()))?;
            Ok((id, row.sv))
        })
        .collect::<Result<_, StoreError>>()?;
    exec_batched(
        tx,
        "INSERT INTO head_bodies_fts_ids(id, ref_name, symbol_id)",
        3,
        BODY_BATCH,
        &body_with_ids,
        |(id, sv), out| {
            out.push(SqlArg::Int(*id));
            out.push(SqlArg::Text(primary_ref));
            out.push(SqlArg::Text(&sv.symbol_id));
        },
    )?;
    exec_batched(
        tx,
        "INSERT INTO head_bodies_fts(rowid, body)",
        2,
        BODY_BATCH,
        &body_with_ids,
        |(id, sv), out| {
            out.push(SqlArg::Int(*id));
            out.push(SqlArg::Text(&sv.body));
        },
    )?;
    SqliteStore::mark_body_fts_synced(tx, primary_ref, snapshot_id)
}
