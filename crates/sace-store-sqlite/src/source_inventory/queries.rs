use super::{
    SourceKind, SourceRecord, SourceStatus, has_revision, require_revision, validate_path,
};
use crate::{SqliteStore, backend};
use rusqlite::{Connection, OptionalExtension, Row, params};
use sace_engine::StoreError;
use std::io::Write;

const REVISION_CHAIN: &str = "
WITH RECURSIVE revisions(commit_id, depth) AS (
    SELECT ?1, 0
    UNION ALL
    SELECT s.parent_id, depth + 1
    FROM source_revisions s JOIN revisions r ON s.commit_id = r.commit_id
    WHERE s.parent_id IS NOT NULL
)";

impl SqliteStore {
    /// Whether this commit has a recorded, exact source revision.
    pub fn has_source_revision(&self, commit_id: &str) -> Result<bool, StoreError> {
        has_revision(&self.read_conn(), commit_id)
    }

    /// List the effective inventory at this exact commit. Legacy commits without recorded
    /// filesystem state return `None`; they are never resolved against a mutable checkout.
    pub fn source_records(&self, commit_id: &str) -> Result<Option<Vec<SourceRecord>>, StoreError> {
        let conn = self.read_conn();
        if !has_revision(&conn, commit_id)? {
            return Ok(None);
        }
        records_at(&conn, commit_id).map(Some)
    }

    /// Resolve one path's nearest source entry at this exact commit.
    pub fn source_record(
        &self,
        commit_id: &str,
        path: &[u8],
    ) -> Result<Option<SourceRecord>, StoreError> {
        let conn = self.read_conn();
        require_revision(&conn, commit_id)?;
        record_at(&conn, commit_id, path)
    }

    /// Read original bytes up to the caller's explicit response limit. Use
    /// [`Self::write_source`] when serving potentially large payloads.
    pub fn read_source(
        &self,
        commit_id: &str,
        path: &[u8],
        max_bytes: u64,
    ) -> Result<Vec<u8>, StoreError> {
        read_source_in(&self.read_conn(), commit_id, path, max_bytes)
    }

    /// Stream the exact bytes of a file or link target to `destination`, including non-text
    /// data. Noncaptured paths have no blob and return an error.
    pub fn write_source(
        &self,
        commit_id: &str,
        path: &[u8],
        max_bytes: u64,
        destination: &mut dyn Write,
    ) -> Result<(), StoreError> {
        let conn = self.read_conn();
        write_source_in(&conn, commit_id, path, max_bytes, destination)
    }
}

pub(super) fn read_source_in(
    conn: &Connection,
    commit_id: &str,
    path: &[u8],
    max_bytes: u64,
) -> Result<Vec<u8>, StoreError> {
    let mut bytes = Vec::new();
    write_source_in(conn, commit_id, path, max_bytes, &mut bytes)?;
    Ok(bytes)
}

fn write_source_in(
    conn: &Connection,
    commit_id: &str,
    path: &[u8],
    max_bytes: u64,
    destination: &mut dyn Write,
) -> Result<(), StoreError> {
    require_revision(conn, commit_id)?;
    let record = record_at(conn, commit_id, path)?
        .ok_or_else(|| backend("source path is absent from this revision"))?;
    let blob_id = record
        .blob_id
        .ok_or_else(|| backend("raw bytes were not captured for this source path"))?;
    let size = record
        .size
        .ok_or_else(|| backend("stored source blob is missing its size"))?;
    if size > max_bytes {
        return Err(backend(format!(
            "source size {size} exceeds read limit {max_bytes}"
        )));
    }

    let mut stmt = conn
        .prepare_cached(
            "SELECT c.payload FROM source_blob_chunks b
             JOIN source_chunks c ON c.chunk_id = b.chunk_id
             WHERE b.blob_id = ?1 ORDER BY b.ordinal",
        )
        .map_err(backend)?;
    let mut rows = stmt.query(params![blob_id]).map_err(backend)?;
    let mut written = 0_u64;
    while let Some(row) = rows.next().map_err(backend)? {
        let bytes = row
            .get_ref(0)
            .map_err(backend)?
            .as_blob()
            .map_err(backend)?;
        written = written
            .checked_add(bytes.len() as u64)
            .filter(|written| *written <= size)
            .ok_or_else(|| backend("source payload is larger than its manifest"))?;
        destination.write_all(bytes).map_err(backend)?;
    }
    if written != size {
        return Err(backend("source payload is shorter than its manifest"));
    }
    Ok(())
}

pub(super) fn records_at(
    conn: &Connection,
    commit_id: &str,
) -> Result<Vec<SourceRecord>, StoreError> {
    let sql = format!(
        "{REVISION_CHAIN}
            , ordered AS (
                SELECT e.*, row_number() OVER (PARTITION BY e.path ORDER BY depth) AS rank
                FROM revisions r JOIN source_entries e ON e.commit_id = r.commit_id
            )
            SELECT path, kind, size, status, reason, blob_id FROM ordered
            WHERE rank = 1 AND kind <> 0 ORDER BY path"
    );
    let mut stmt = conn.prepare_cached(&sql).map_err(backend)?;
    let rows = stmt
        .query_map(params![commit_id], read_record)
        .map_err(backend)?;
    rows.map(|row| {
        row.map_err(backend)?
            .ok_or_else(|| backend("unexpected source tombstone"))
    })
    .collect::<Result<Vec<_>, _>>()
}

pub(super) fn record_at(
    conn: &Connection,
    commit_id: &str,
    path: &[u8],
) -> Result<Option<SourceRecord>, StoreError> {
    validate_path(path)?;
    let sql = format!(
        "{REVISION_CHAIN}
        SELECT path, kind, size, status, reason, blob_id
        FROM revisions r JOIN source_entries e ON e.commit_id = r.commit_id
        WHERE e.path = ?2 ORDER BY depth LIMIT 1"
    );
    conn.prepare_cached(&sql)
        .map_err(backend)?
        .query_row(params![commit_id, path], read_record)
        .optional()
        .map(Option::flatten)
        .map_err(backend)
}

fn read_record(row: &Row<'_>) -> rusqlite::Result<Option<SourceRecord>> {
    let kind = row.get(1)?;
    if kind == 0 {
        return Ok(None);
    }
    let error = |index, e: StoreError| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Integer,
            Box::new(e),
        )
    };
    Ok(Some(SourceRecord {
        path: row.get(0)?,
        kind: SourceKind::from_code(kind).map_err(|e| error(1, e))?,
        size: row
            .get::<_, Option<i64>>(2)?
            .map(u64::try_from)
            .transpose()
            .map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    2,
                    rusqlite::types::Type::Integer,
                    Box::new(e),
                )
            })?,
        status: SourceStatus::from_code(row.get(3)?).map_err(|e| error(3, e))?,
        reason: row.get(4)?,
        blob_id: row.get(5)?,
    }))
}
