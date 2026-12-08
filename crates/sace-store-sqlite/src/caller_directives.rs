//! Sparse caller annotations independent of the optional full-text body index.

use crate::{MASK_SYM, SqliteStore, backend, decode_blob, lock};
use rusqlite::{Connection, OptionalExtension, Rows, params};
use sace_engine::graph_audit::{
    CallerDirectives, caller_directive_targets, collect_caller_directives,
};
use sace_engine::{ObjectStore, StoreError};
use sace_model::SnapshotId;
use serde::Deserialize;
use std::collections::VecDeque;

// Bump when the directive parser's output changes.
const DIRECTIVE_FORMAT: i64 = 1;
const MAX_CACHED_SNAPSHOTS: usize = 8;
const MAX_CACHE_ENTRY_BYTES: usize = 1024 * 1024;
const MAX_DELTA_DISTANCE: usize = 32;

pub(crate) struct CallerDirectiveCache {
    entries: VecDeque<(SnapshotId, CallerDirectives)>,
    has_seed_table: bool,
}

impl CallerDirectiveCache {
    pub(crate) fn new(has_seed_table: bool) -> Self {
        Self {
            entries: VecDeque::new(),
            has_seed_table,
        }
    }

    fn get(&mut self, snapshot_id: &str) -> Option<CallerDirectives> {
        let position = self.entries.iter().position(|(id, _)| id == snapshot_id)?;
        let entry = self.entries.remove(position)?;
        let directives = entry.1.clone();
        self.entries.push_front(entry);
        Some(directives)
    }

    fn insert(&mut self, snapshot_id: &str, directives: &CallerDirectives) {
        let content_bytes: usize = directives
            .iter()
            .map(|(id, targets)| {
                id.len() + targets.iter().map(|name| name.len() + 32).sum::<usize>() + 64
            })
            .sum();
        if content_bytes > MAX_CACHE_ENTRY_BYTES {
            return;
        }
        self.entries.retain(|(id, _)| id != snapshot_id);
        self.entries
            .push_front((snapshot_id.into(), directives.clone()));
        self.entries.truncate(MAX_CACHED_SNAPSHOTS);
    }
}

pub(crate) fn save_initial_caller_directives(
    conn: &Connection,
    snapshot_id: &str,
    directives: &CallerDirectives,
) -> Result<(), StoreError> {
    let payload = serde_json::to_string(directives).map_err(backend)?;
    conn.execute(
        "INSERT OR IGNORE INTO initial_caller_directives(snapshot_id, format, payload) VALUES (?1, ?2, ?3)",
        params![snapshot_id, DIRECTIVE_FORMAT, payload],
    ).map_err(backend)?;
    Ok(())
}

fn cached_directives(
    conn: &Connection,
    cache: &mut CallerDirectiveCache,
    snapshot_id: &str,
) -> Result<Option<CallerDirectives>, StoreError> {
    if let Some(directives) = cache.get(snapshot_id) {
        return Ok(Some(directives));
    }
    if !cache.has_seed_table {
        return Ok(None);
    }
    let payload: Option<String> = conn
        .prepare_cached(
            "SELECT payload FROM initial_caller_directives WHERE snapshot_id = ?1 AND format = ?2",
        )
        .map_err(backend)?
        .query_row(params![snapshot_id, DIRECTIVE_FORMAT], |row| row.get(0))
        .optional()
        .map_err(backend)?;
    Ok(payload.and_then(|json| serde_json::from_str(&json).ok()))
}

#[derive(Deserialize)]
struct DirectiveText {
    body: String,
    #[serde(default)]
    doc: String,
}

fn apply_directive_rows(
    rows: &mut Rows<'_>,
    directives: &mut CallerDirectives,
) -> Result<(), StoreError> {
    while let Some(row) = rows.next().map_err(backend)? {
        let id: String = row.get(0).map_err(backend)?;
        directives.remove(&id);
        if !row.get::<_, bool>(1).map_err(backend)? {
            continue;
        }
        let blob = row
            .get_ref(2)
            .map_err(backend)?
            .as_blob()
            .map_err(backend)?;
        let text: DirectiveText = decode_blob(blob)?;
        let targets = caller_directive_targets(&text.body, &text.doc);
        if !targets.is_empty() {
            directives.insert(id, targets.into_iter().map(str::to_owned).collect());
        }
    }
    Ok(())
}

fn inherited_directives(
    conn: &Connection,
    cache: &mut CallerDirectiveCache,
    snapshot_id: &str,
) -> Result<Option<CallerDirectives>, StoreError> {
    let mut ancestry = conn
        .prepare_cached(
            "SELECT parent_snapshot_id, sym_hashes = ?2 FROM snapshots WHERE snapshot_id = ?1",
        )
        .map_err(backend)?;
    let mut deltas = Vec::new();
    let mut current = snapshot_id.to_owned();
    for _ in 0..MAX_DELTA_DISTANCE {
        if let Some(mut directives) = cached_directives(conn, cache, &current)? {
            // Deltas contain full versions (including dead symbols), so newest replaces oldest.
            let mut stmt = conn
                .prepare_cached(
                    "SELECT d.symbol_id, d.alive, b.payload FROM snapshot_sym_deltas d
                     LEFT JOIN symbol_blobs b ON b.version_hash = d.version_hash
                     WHERE d.snapshot_id = ?1",
                )
                .map_err(backend)?;
            for snapshot in deltas.iter().rev() {
                apply_directive_rows(
                    &mut stmt.query([snapshot]).map_err(backend)?,
                    &mut directives,
                )?;
            }
            return Ok(Some(directives));
        }
        let link: Option<(Option<String>, bool)> = ancestry
            .query_row(params![current, crate::EMPTY_MANIFEST], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .optional()
            .map_err(backend)?;
        // Older snapshots can store additional changes in their JSON manifests. Only the
        // authoritative snapshot resolver can combine those links with the indexed deltas.
        let Some((Some(parent), true)) = link else {
            break;
        };
        deltas.push(current);
        current = parent;
    }
    Ok(None)
}

fn scan_head(conn: &Connection, key: &str) -> Result<CallerDirectives, StoreError> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT s.symbol_id, s.alive, b.payload FROM head_symbols s
             LEFT JOIN symbol_blobs b ON b.version_hash = s.version_hash
             WHERE s.ref_name = ?1 AND s.alive = 1 ORDER BY s.symbol_id",
        )
        .map_err(backend)?;
    let mut directives = CallerDirectives::new();
    apply_directive_rows(&mut stmt.query([key]).map_err(backend)?, &mut directives)?;
    Ok(directives)
}

impl SqliteStore {
    pub(crate) fn read_caller_directives(
        &self,
        snapshot_id: &str,
    ) -> Result<CallerDirectives, StoreError> {
        // Acquire the cache before leasing SQLite so queued misses do not occupy the read pool.
        // No other operation acquires this cache.
        let mut cache = lock(&self.caller_directive_cache);
        let mut conn = self.read_conn();
        conn.pin_transaction()?;
        if let Some(directives) = cache.get(snapshot_id) {
            // Cached results do not keep the snapshot alive after GC.
            if !conn
                .prepare_cached("SELECT 1 FROM snapshots WHERE snapshot_id = ?1")
                .map_err(backend)?
                .exists([snapshot_id])
                .map_err(backend)?
            {
                return Err(StoreError::SnapshotNotFound(snapshot_id.into()));
            }
            return Ok(directives);
        }
        let directives = if let Some(index) = Self::head_idx(&conn, snapshot_id)? {
            let base = if index.ov.is_some() {
                Self::index_snapshot(&conn, &index.key)?
                    .ok_or_else(|| StoreError::SnapshotNotFound(index.key.clone()))?
            } else {
                snapshot_id.to_owned()
            };
            let mut directives = match inherited_directives(&conn, &mut cache, &base)? {
                Some(found) => found,
                None => scan_head(&conn, &index.key)?,
            };
            if let Some(overlay) = &index.ov {
                cache.insert(&base, &directives);
                for id in Self::masked_ids(&conn, &index, MASK_SYM)? {
                    directives.remove(&id);
                }
                directives.extend(scan_head(&conn, overlay)?);
            }
            directives
        } else if let Some(found) = inherited_directives(&conn, &mut cache, snapshot_id)? {
            found
        } else {
            drop(conn);
            let snapshot = self.get_snapshot_shared(snapshot_id)?;
            collect_caller_directives(snapshot.symbols.values())
        };
        cache.insert(snapshot_id, &directives);
        Ok(directives)
    }
}
