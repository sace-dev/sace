//! Commit-keyed filesystem inventories and deduplicated raw source bytes.

mod census;
mod layout;
mod projected_chain;
mod projection;
mod queries;

#[cfg(test)]
mod tests;

use crate::{SqliteStore, backend};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use sace_engine::{DeltaCommit, ObjectStore, StoreError};
use sace_model::{Commit, CommitId};
use serde::{Deserialize, Serialize};
use std::io::{self, Read};

pub(crate) const DDL: &str = "
CREATE TABLE IF NOT EXISTS source_revisions (
    commit_id TEXT PRIMARY KEY REFERENCES commits(commit_id),
    parent_id TEXT REFERENCES source_revisions(commit_id)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS source_chunks (
    chunk_id TEXT PRIMARY KEY,
    payload BLOB NOT NULL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS source_blobs (
    blob_id TEXT PRIMARY KEY,
    size INTEGER NOT NULL CHECK (size >= 0)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS source_blob_chunks (
    blob_id TEXT NOT NULL REFERENCES source_blobs(blob_id),
    ordinal INTEGER NOT NULL,
    chunk_id TEXT NOT NULL REFERENCES source_chunks(chunk_id),
    PRIMARY KEY (blob_id, ordinal)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS source_entries (
    commit_id TEXT NOT NULL REFERENCES source_revisions(commit_id),
    path BLOB NOT NULL,
    kind INTEGER NOT NULL,
    size INTEGER,
    status INTEGER,
    reason TEXT,
    blob_id TEXT REFERENCES source_blobs(blob_id),
    PRIMARY KEY (commit_id, path)
) WITHOUT ROWID;
";

const CHUNK_BYTES: usize = 1024 * 1024;

/// A directory entry's physical kind. A link's raw target is its blob payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    File { executable: bool },
    Directory,
    Symlink,
    Other,
    Unknown,
}

impl SourceKind {
    fn code(self) -> i64 {
        match self {
            Self::File { executable: false } => 1,
            Self::File { executable: true } => 2,
            Self::Directory => 3,
            Self::Symlink => 4,
            Self::Other => 5,
            Self::Unknown => 6,
        }
    }

    fn from_code(code: i64) -> Result<Self, StoreError> {
        match code {
            1 => Ok(Self::File { executable: false }),
            2 => Ok(Self::File { executable: true }),
            3 => Ok(Self::Directory),
            4 => Ok(Self::Symlink),
            5 => Ok(Self::Other),
            6 => Ok(Self::Unknown),
            _ => Err(backend(format!("invalid source kind {code}"))),
        }
    }
}

/// Result of classifying a physical path for graph indexing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceStatus {
    Indexed,
    Opaque,
    Unsupported,
    Excluded,
    Unreadable,
    Oversized,
    Directory,
    Alias,
}

impl SourceStatus {
    fn code(self) -> i64 {
        match self {
            Self::Indexed => 1,
            Self::Opaque => 2,
            Self::Unsupported => 3,
            Self::Excluded => 4,
            Self::Unreadable => 5,
            Self::Oversized => 6,
            Self::Directory => 7,
            Self::Alias => 8,
        }
    }

    fn from_code(code: i64) -> Result<Self, StoreError> {
        match code {
            1 => Ok(Self::Indexed),
            2 => Ok(Self::Opaque),
            3 => Ok(Self::Unsupported),
            4 => Ok(Self::Excluded),
            5 => Ok(Self::Unreadable),
            6 => Ok(Self::Oversized),
            7 => Ok(Self::Directory),
            8 => Ok(Self::Alias),
            _ => Err(backend(format!("invalid source status {code}"))),
        }
    }
}

/// One entry in an immutable source revision. Paths are repository-relative bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceRecord {
    pub path: Vec<u8>,
    pub kind: SourceKind,
    pub size: Option<u64>,
    pub status: SourceStatus,
    pub reason: Option<String>,
    pub blob_id: Option<String>,
}

/// Input for one path. The caller supplies a reader from the same source that produced the graph.
pub struct SourceInput {
    pub path: Vec<u8>,
    pub kind: SourceKind,
    pub size: Option<u64>,
    pub status: SourceStatus,
    pub reason: Option<String>,
    pub content: Option<Box<dyn Read>>,
}

impl std::fmt::Debug for SourceInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SourceInput")
            .field("path", &self.path)
            .field("kind", &self.kind)
            .field("size", &self.size)
            .field("status", &self.status)
            .field("reason", &self.reason)
            .finish_non_exhaustive()
    }
}

/// Sparse changes against the exact source revision of a delta's first parent.
#[derive(Debug)]
pub enum SourceChange {
    Upsert(SourceInput),
    Remove(Vec<u8>),
}

impl SqliteStore {
    /// Record the first immutable manifest for a root commit in an unpublished store.
    /// Prefer the combined import transaction for newly created stores.
    pub fn record_initial_sources(
        &mut self,
        commit_id: &str,
        entries: impl IntoIterator<Item = Result<SourceInput, StoreError>>,
    ) -> Result<(), StoreError> {
        if !self.get_commit(commit_id)?.parents.is_empty() {
            return Err(backend("initial source inventory requires a root commit"));
        }
        let mut conn = self.conn();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(backend)?;
        let has_refs: bool = tx
            .query_row("SELECT EXISTS(SELECT 1 FROM refs)", [], |row| row.get(0))
            .map_err(backend)?;
        if has_refs {
            return Err(backend(
                "initial source inventory requires an unpublished store",
            ));
        }
        record_initial_in_tx(&tx, commit_id, entries)?;
        tx.commit().map_err(backend)
    }

    /// Write sparse graph and source deltas, then publish the paired revision via one CAS.
    /// The commit must carry an ID that distinguishes its source-only changes.
    pub fn commit_delta_with_sources(
        &mut self,
        delta: DeltaCommit<'_>,
        changes: impl IntoIterator<Item = Result<SourceChange, StoreError>>,
    ) -> Result<CommitId, StoreError> {
        sace_engine::dag::check_commit_seq(self, delta.commit)?;
        let parent = self.get_commit(delta.expected_parent_commit)?;
        let mut conn = self.conn();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(backend)?;
        Self::check_delta_ref_in_tx(&tx, delta)?;
        check_source_delta_identity(&tx, delta, &parent)?;
        require_revision(&tx, delta.expected_parent_commit)?;
        let blob_keys = Self::write_delta_objects_in_tx(&tx, delta)?;
        let commit_id = delta.commit.commit_id.clone();
        insert_revision(&tx, &commit_id, Some(delta.expected_parent_commit), changes)?;
        Self::publish_delta_ref_in_tx(&tx, delta, &blob_keys)?;
        tx.commit().map_err(backend)?;
        Ok(commit_id)
    }
}

fn check_source_delta_identity(
    conn: &Connection,
    delta: DeltaCommit<'_>,
    parent: &Commit,
) -> Result<(), StoreError> {
    if parent.commit_id != delta.expected_parent_commit
        || delta.commit.parents.first() != Some(&parent.commit_id)
    {
        return Err(backend("source delta requires the expected first parent"));
    }
    if parent.seq >= delta.commit.seq
        || parent.snapshot_id != delta.parent_snapshot_id
        || delta.commit.snapshot_id != delta.new_snapshot_id
        || delta.new_snapshot_id == delta.parent_snapshot_id
    {
        return Err(backend("invalid graph snapshot identity for source delta"));
    }
    let destination_exists: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM snapshots WHERE snapshot_id = ?1)
             OR EXISTS(SELECT 1 FROM commits WHERE commit_id = ?2)",
            params![delta.new_snapshot_id, delta.commit.commit_id],
            |row| row.get(0),
        )
        .map_err(backend)?;
    if destination_exists {
        return Err(backend(
            "source delta would overwrite an immutable revision",
        ));
    }
    Ok(())
}

pub(crate) fn record_initial_in_tx(
    tx: &Transaction<'_>,
    commit_id: &str,
    entries: impl IntoIterator<Item = Result<SourceInput, StoreError>>,
) -> Result<(), StoreError> {
    insert_revision(
        tx,
        commit_id,
        None,
        entries
            .into_iter()
            .map(|entry| entry.map(SourceChange::Upsert)),
    )
}

fn insert_revision(
    tx: &Transaction<'_>,
    commit_id: &str,
    parent_id: Option<&str>,
    changes: impl IntoIterator<Item = Result<SourceChange, StoreError>>,
) -> Result<(), StoreError> {
    tx.execute(
        "INSERT INTO source_revisions(commit_id, parent_id) VALUES (?1, ?2)",
        params![commit_id, parent_id],
    )
    .map_err(backend)?;
    let mut chunk = vec![0; CHUNK_BYTES];
    for change in changes {
        match change? {
            SourceChange::Upsert(input) => {
                let record = prepare_entry(tx, input, &mut chunk)?;
                insert_record(tx, commit_id, &record)?;
            }
            SourceChange::Remove(path) => insert_tombstone(tx, commit_id, &path)?,
        }
    }
    Ok(())
}

fn validate_path(path: &[u8]) -> Result<(), StoreError> {
    if path.contains(&0)
        || path
            .split(|byte| *byte == b'/')
            .any(|p| p.is_empty() || p == b"." || p == b"..")
    {
        return Err(backend(
            "source inventory requires a repository-relative path",
        ));
    }
    Ok(())
}

fn prepare_entry(
    tx: &Transaction<'_>,
    mut input: SourceInput,
    chunk: &mut [u8],
) -> Result<SourceRecord, StoreError> {
    validate_path(&input.path)?;
    let blob_id = if let Some(mut reader) = input.content.take() {
        if !matches!(input.kind, SourceKind::File { .. } | SourceKind::Symlink) {
            return Err(backend("only regular files and links have source bytes"));
        }
        let read_limit = input.size.map_or(u64::MAX, |size| size.saturating_add(1));
        let (blob_id, size) = insert_blob(tx, &mut reader.by_ref().take(read_limit), chunk)?;
        if input.size.is_some_and(|expected| expected != size) {
            return Err(backend("file size changed during source import"));
        }
        input.size = Some(size);
        Some(blob_id)
    } else {
        None
    };
    Ok(SourceRecord {
        path: input.path,
        kind: input.kind,
        size: input.size,
        status: input.status,
        reason: input.reason,
        blob_id,
    })
}

fn insert_record(
    tx: &Transaction<'_>,
    commit_id: &str,
    record: &SourceRecord,
) -> Result<(), StoreError> {
    tx.prepare_cached(
        "INSERT INTO source_entries(commit_id, path, kind, size, status, reason, blob_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )
    .map_err(backend)?
    .execute(params![
        commit_id,
        record.path,
        record.kind.code(),
        record
            .size
            .map(i64::try_from)
            .transpose()
            .map_err(backend)?,
        record.status.code(),
        record.reason,
        record.blob_id,
    ])
    .map_err(backend)?;
    Ok(())
}

fn insert_tombstone(tx: &Transaction<'_>, commit_id: &str, path: &[u8]) -> Result<(), StoreError> {
    validate_path(path)?;
    tx.prepare_cached("INSERT INTO source_entries(commit_id, path, kind) VALUES (?1, ?2, 0)")
        .map_err(backend)?
        .execute(params![commit_id, path])
        .map_err(backend)?;
    Ok(())
}

fn insert_blob(
    tx: &Transaction<'_>,
    reader: &mut dyn Read,
    chunk: &mut [u8],
) -> Result<(String, u64), StoreError> {
    let mut chunks = Vec::new();
    let mut size = 0_u64;
    let mut insert_chunk = tx
        .prepare_cached("INSERT OR IGNORE INTO source_chunks(chunk_id, payload) VALUES (?1, ?2)")
        .map_err(backend)?;
    while let Some(bytes) = read_chunk(reader, chunk).map_err(backend)? {
        let chunk_id = sace_model::sha256_hex(bytes);
        size = size
            .checked_add(bytes.len() as u64)
            .ok_or_else(|| backend("source size exceeds supported range"))?;
        insert_chunk
            .execute(params![chunk_id, bytes])
            .map_err(backend)?;
        chunks.push(chunk_id);
    }

    // Fixed-size chunks make this content address independent of the input reader's boundaries.
    let blob_id = sace_model::content_hash(&("sace-source-chunks-v1", &chunks));
    let inserted = tx
        .prepare_cached("INSERT OR IGNORE INTO source_blobs(blob_id, size) VALUES (?1, ?2)")
        .map_err(backend)?
        .execute(params![blob_id, i64::try_from(size).map_err(backend)?])
        .map_err(backend)?;
    if inserted != 0 {
        let mut link = tx
            .prepare_cached(
                "INSERT INTO source_blob_chunks(blob_id, ordinal, chunk_id) VALUES (?1, ?2, ?3)",
            )
            .map_err(backend)?;
        for (ordinal, chunk_id) in chunks.iter().enumerate() {
            link.execute(params![
                blob_id,
                i64::try_from(ordinal).map_err(backend)?,
                chunk_id
            ])
            .map_err(backend)?;
        }
    }

    Ok((blob_id, size))
}

fn read_chunk<'a>(reader: &mut dyn Read, chunk: &'a mut [u8]) -> io::Result<Option<&'a [u8]>> {
    let mut filled = 0;
    while filled < chunk.len() {
        match reader.read(&mut chunk[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok((filled != 0).then_some(&chunk[..filled]))
}

fn has_revision(conn: &Connection, commit_id: &str) -> Result<bool, StoreError> {
    // The read-only opener can still open pre-inventory databases without mutating their schema.
    let has_table: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = 'source_revisions' AND type = 'table')",
            [],
            |row| row.get(0),
        )
        .map_err(backend)?;
    if !has_table {
        return Ok(false);
    }
    conn.query_row(
        "SELECT 1 FROM source_revisions WHERE commit_id = ?1",
        params![commit_id],
        |_| Ok(()),
    )
    .optional()
    .map(|row| row.is_some())
    .map_err(backend)
}

fn require_revision(conn: &Connection, commit_id: &str) -> Result<(), StoreError> {
    if !has_revision(conn, commit_id)? {
        return Err(backend(format!(
            "source inventory is unavailable at commit '{commit_id}'"
        )));
    }
    Ok(())
}
