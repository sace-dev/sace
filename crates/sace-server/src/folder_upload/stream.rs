//! Raw binary chunked streaming uploads (#177): no Base64, no per-file size drop, no binary drop.
//!
//! A session lives in `<data_dir>/upload-stream/<upload_id>/`. `session.json` holds the session
//! header ([`StreamUploadSession`] without its `files`); every file keeps its own
//! [`StagedStreamFile`] record in `parts/<key>.json` and its bytes in `parts/<key>.part` (`key` =
//! SHA-256 of the case-folded relative path), so one chunk rewrites O(1) metadata however many
//! files the session holds. Different files stream concurrently (one lock per file); chunks of one
//! file must arrive in order (`offset == received_bytes`). A completed file is streamed into the
//! content-addressed blob store at once and its `.part` deleted, so staging never holds a file
//! twice. Finalizing materializes every blob into the checkout and writes `.sace-blobs.json` for
//! binary and large files.
//!
//! Blob GC (`crate::blob_store::gc`): a completed file record and a checkout's `.sace-blobs.json`
//! are the durable references that keep a blob alive. Every window that creates one (blob put /
//! dedup → `complete` record) or moves one (session records → checkout manifest) holds a
//! [`BlobLease`](crate::blob_store::gc::BlobLease) from the store's GC gate, so a sweep never
//! deletes a blob in between (`models/blob_gc.qnt`, `proofs/SACE/BlobGC.lean`).

use super::sanitize::{validate_rel_path, validate_upload_id};
use super::types::UploadError;
#[cfg(test)]
use crate::blob_store::BlobManifest;
use crate::blob_store::gc::GatedBlobStore;
use crate::blob_store::{AnyBlobStore, BLOB_MANIFEST_FILE, validate_sha256};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::OwnedMutexGuard;

/// Most files one streaming upload may declare.
pub(crate) const STREAM_MAX_FILES: usize = 200_000;

/// Largest single file a streaming upload accepts (2 GiB).
pub(crate) const STREAM_MAX_FILE_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Cumulative declared bytes one streaming upload may hold (10 GiB).
pub(crate) const STREAM_MAX_TOTAL_BYTES: u64 = 10 * 1024 * 1024 * 1024;

/// Streaming sessions idle for this long (server clock) are purged when a new one is created.
pub(crate) const STREAM_STALE_SESSION_MS: u64 = 60 * 60 * 1000;

const STREAM_STAGING_DIR: &str = "upload-stream";
const SESSION_STATE_FILE: &str = "session.json";
const PARTS_DIR: &str = "parts";

/// Leading bytes sniffed for a NUL to classify a completed file as binary.
const SNIFF_BYTES: u64 = 8 * 1024;

/// Caps enforced when a file is first declared in a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StreamLimits {
    /// Largest declared size of one file.
    pub per_file_bytes: u64,
    /// Largest sum of declared sizes across the session.
    pub session_bytes: u64,
    /// Most files one session may declare.
    pub files: usize,
}

impl StreamLimits {
    pub(crate) const DEFAULT: Self = Self {
        per_file_bytes: STREAM_MAX_FILE_BYTES,
        session_bytes: STREAM_MAX_TOTAL_BYTES,
        files: STREAM_MAX_FILES,
    };
}

/// State of one file of a streaming session (`parts/<key>.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StagedStreamFile {
    /// Normalized `/`-separated relative path inside the checkout.
    pub rel_path: String,
    pub expected_size: u64,
    pub received_bytes: u64,
    /// Content hash of the stored blob, set once the file is complete.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    pub complete: bool,
    pub is_binary: bool,
    pub content_type: String,
    /// Client-declared SHA-256 (any chunk's `sha256`), verified when the file completes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declared_sha256: Option<String>,
}

/// One streaming upload session. `session.json` stores everything but `files`, which live one
/// record per file under `parts/` and are only assembled by [`load_stream_session`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StreamUploadSession {
    pub upload_id: String,
    pub repo_id: String,
    pub init_git: bool,
    #[serde(default)]
    pub auto_sync_interval_seconds: Option<u64>,
    pub sync_deps: bool,
    pub created_ms: u64,
    pub updated_ms: u64,
    /// Files declared so far (cap accounting).
    #[serde(default)]
    pub file_count: usize,
    /// Sum of the declared sizes of every file (cap accounting).
    #[serde(default)]
    pub reserved_bytes: u64,
    /// Every file keyed by `rel_path`; empty when only the header was loaded.
    #[serde(skip)]
    pub files: BTreeMap<String, StagedStreamFile>,
}

/// Options of a new streaming session (`POST /v1/repos/uploads`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NewStreamSession {
    pub repo_id: String,
    pub init_git: bool,
    pub auto_sync_interval_seconds: Option<u64>,
    pub sync_deps: bool,
}

/// One raw chunk of one file: `bytes` land at `offset` of a file declared `total` bytes long.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StreamChunk<'a> {
    pub path: &'a str,
    pub offset: u64,
    pub total: u64,
    /// The client says this is the file's last chunk (`offset + len` must equal `total`).
    pub final_chunk: bool,
    pub sha256: Option<&'a str>,
    pub bytes: &'a [u8],
}

/// What [`finalize_stream_session`] materialized.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StreamFinalizeSummary {
    pub file_count: usize,
    pub total_bytes: u64,
    /// Entries written to `.sace-blobs.json` (binary or `>= BLOB_POINTER_MIN_BYTES` files).
    pub blob_entries: usize,
}

/// Failures of a streaming upload session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StreamUploadError {
    InvalidUploadId(String),
    InvalidPath(String),
    /// The path collides with a server-written file (`.sace-blobs.json`).
    ReservedPath(String),
    /// Another file of the session has the same case-folded path.
    DuplicatePath(String),
    InvalidChecksum(String),
    SessionNotFound(String),
    EmptyUpload,
    IncompleteFile {
        path: String,
        received: u64,
        expected: u64,
    },
    FileTooLarge {
        path: String,
        bytes: u64,
    },
    TooManyFiles(usize),
    TotalTooLarge(u64),
    /// `offset` is not the file's `received_bytes` (out-of-order or replayed chunk).
    OffsetMismatch {
        path: String,
        expected: u64,
        received: u64,
    },
    /// The chunk would end past the file's declared size.
    SizeOverflow {
        path: String,
        expected_size: u64,
        end: u64,
    },
    /// A later chunk declared a different `total` than the first one.
    TotalChanged {
        path: String,
        declared: u64,
        received: u64,
    },
    SizeMismatch {
        path: String,
        expected: u64,
        actual: u64,
    },
    ChecksumMismatch {
        path: String,
        expected: String,
        actual: String,
    },
    AlreadyComplete(String),
    DestinationExists(String),
    Blob(String),
    Io(String),
    GitInit(String),
}

impl fmt::Display for StreamUploadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidUploadId(id) => write!(
                f,
                "Invalid upload_id {id:?}: expected 8-64 characters of [A-Za-z0-9_-]"
            ),
            Self::InvalidPath(path) => write!(f, "Invalid upload path: {path:?}"),
            Self::ReservedPath(path) => {
                write!(f, "Upload path {path:?} is reserved for the server")
            }
            Self::DuplicatePath(path) => write!(f, "Duplicate upload path: {path:?}"),
            Self::InvalidChecksum(hash) => {
                write!(f, "Invalid sha256 {hash:?}: expected 64 hex characters")
            }
            Self::SessionNotFound(id) => {
                write!(f, "Upload session {id:?} was not found or has expired")
            }
            Self::EmptyUpload => f.write_str("Upload contains no files"),
            Self::IncompleteFile {
                path,
                received,
                expected,
            } => write!(
                f,
                "File {path:?} is incomplete ({received} of {expected} bytes received)"
            ),
            Self::FileTooLarge { path, bytes } => write!(
                f,
                "File {path:?} is {bytes} bytes (limit: {STREAM_MAX_FILE_BYTES})"
            ),
            Self::TooManyFiles(count) => write!(
                f,
                "Upload contains {count} files (limit: {STREAM_MAX_FILES})"
            ),
            Self::TotalTooLarge(bytes) => write!(
                f,
                "Upload totals {bytes} bytes (limit: {STREAM_MAX_TOTAL_BYTES})"
            ),
            Self::OffsetMismatch {
                path,
                expected,
                received,
            } => write!(
                f,
                "Chunk of {path:?} starts at offset {received}, expected {expected}"
            ),
            Self::SizeOverflow {
                path,
                expected_size,
                end,
            } => write!(
                f,
                "Chunk of {path:?} ends at byte {end}, past its declared size {expected_size}"
            ),
            Self::TotalChanged {
                path,
                declared,
                received,
            } => write!(
                f,
                "File {path:?} was declared {declared} bytes, chunk says {received}"
            ),
            Self::SizeMismatch {
                path,
                expected,
                actual,
            } => write!(f, "File {path:?} has {actual} bytes, expected {expected}"),
            Self::ChecksumMismatch {
                path,
                expected,
                actual,
            } => write!(
                f,
                "File {path:?} has sha256 {actual}, client declared {expected}"
            ),
            Self::AlreadyComplete(path) => write!(f, "File {path:?} is already complete"),
            Self::DestinationExists(path) => {
                write!(f, "Upload destination already exists: {path:?}")
            }
            Self::Blob(message) => write!(f, "Blob store error: {message}"),
            Self::Io(message) => write!(f, "Upload I/O error: {message}"),
            Self::GitInit(message) => write!(f, "Git initialization failed: {message}"),
        }
    }
}

impl std::error::Error for StreamUploadError {}

fn from_upload_error(error: &UploadError) -> StreamUploadError {
    match error {
        UploadError::InvalidUploadId(id) => StreamUploadError::InvalidUploadId(id.clone()),
        UploadError::InvalidPath(path) => StreamUploadError::InvalidPath(path.clone()),
    }
}

fn io_error(action: &str, path: &Path, error: &std::io::Error) -> StreamUploadError {
    StreamUploadError::Io(format!("{action} {}: {error}", path.display()))
}

/// In-process async locks keyed by session / file, dropped from the table once unused.
static KEYED_LOCKS: LazyLock<Mutex<BTreeMap<String, Arc<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

/// Held [`KEYED_LOCKS`] entry; dropping it releases the lock and prunes an idle entry.
#[derive(Debug)]
struct KeyedGuard {
    key: String,
    guard: Option<OwnedMutexGuard<()>>,
}

impl Drop for KeyedGuard {
    fn drop(&mut self) {
        drop(self.guard.take());
        let mut locks = KEYED_LOCKS.lock().unwrap_or_else(PoisonError::into_inner);
        // Only the table still references the lock: nobody holds or waits for it.
        if locks
            .get(&self.key)
            .is_some_and(|lock| Arc::strong_count(lock) == 1)
        {
            locks.remove(&self.key);
        }
    }
}

async fn lock_key(key: String) -> KeyedGuard {
    let lock = {
        let mut locks = KEYED_LOCKS.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(locks.entry(key.clone()).or_default())
    };
    let guard = lock.lock_owned().await;
    KeyedGuard {
        key,
        guard: Some(guard),
    }
}

fn session_lock_key(session: &Path) -> String {
    format!("stream-session:{}", session.display())
}

/// Root directory holding every streaming upload session of a server.
pub(crate) fn stream_staging_root(data_dir: &Path) -> PathBuf {
    data_dir.join(STREAM_STAGING_DIR)
}

/// Every blob hash named by a completed file record of a session under `staging_root`: the
/// references staging holds until a session is finalized, aborted or purged. A session or record
/// that vanishes while being read references nothing; an unreadable or corrupt record is an
/// error, so blob GC fails closed. Callers hold the GC gate's exclusive side, under which no
/// record gains a hash.
pub(crate) async fn stream_session_references(
    staging_root: &Path,
) -> Result<BTreeSet<String>, StreamUploadError> {
    let mut live = BTreeSet::new();
    let mut sessions = match tokio::fs::read_dir(staging_root).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(live),
        Err(error) => return Err(io_error("read", staging_root, &error)),
    };
    while let Some(entry) = sessions
        .next_entry()
        .await
        .map_err(|error| io_error("read", staging_root, &error))?
    {
        let parts = entry.path().join(PARTS_DIR);
        let mut records = match tokio::fs::read_dir(&parts).await {
            Ok(records) => records,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(io_error("read", &parts, &error)),
        };
        while let Some(record) = records
            .next_entry()
            .await
            .map_err(|error| io_error("read", &parts, &error))?
        {
            let path = record.path();
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            if let Some(file) = read_json::<StagedStreamFile>(&path).await?
                && file.complete
                && let Some(sha256) = file.sha256
            {
                validate_sha256(&sha256).map_err(|error| {
                    StreamUploadError::Io(format!("{}: {error}", path.display()))
                })?;
                live.insert(sha256);
            }
        }
    }
    Ok(live)
}

/// `<staging_root>/<upload_id>`, with `upload_id` re-validated against traversal.
fn session_dir(staging_root: &Path, upload_id: &str) -> Result<PathBuf, StreamUploadError> {
    validate_upload_id(upload_id).map_err(|error| from_upload_error(&error))?;
    Ok(staging_root.join(upload_id))
}

/// Validate a client path (no traversal, absolute paths, `.git`, control characters, ...) and
/// normalize it to `/`-separated components. The root `.sace-blobs.json` is reserved.
pub(crate) fn normalize_stream_path(raw: &str) -> Result<String, StreamUploadError> {
    validate_rel_path(raw).map_err(|error| from_upload_error(&error))?;
    let normalized = raw
        .replace('\\', "/")
        .split('/')
        .filter(|component| !component.is_empty())
        .collect::<Vec<_>>()
        .join("/");
    if normalized.is_empty() {
        return Err(StreamUploadError::InvalidPath(raw.to_owned()));
    }
    if normalized.eq_ignore_ascii_case(BLOB_MANIFEST_FILE) {
        return Err(StreamUploadError::ReservedPath(raw.to_owned()));
    }
    Ok(normalized)
}

/// File key: SHA-256 of the case-folded path, so case variants collide on one record.
fn path_key(rel_path: &str) -> String {
    to_hex(&Sha256::digest(rel_path.to_ascii_lowercase().as_bytes()))
}

fn to_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut out, byte| {
            let _infallible = write!(out, "{byte:02x}");
            out
        })
}

/// Lower-case and validate a client-declared SHA-256.
fn normalize_sha256(raw: &str) -> Result<String, StreamUploadError> {
    let lower = raw.to_ascii_lowercase();
    validate_sha256(&lower)
        .map_err(|_| StreamUploadError::InvalidChecksum(raw.chars().take(80).collect()))?;
    Ok(lower)
}

/// Fresh 128-bit upload id (32 hex characters) from the OS CSPRNG via `rustls`' `aws-lc-rs` provider.
fn new_upload_id() -> Result<String, StreamUploadError> {
    let mut buf = [0u8; 16];
    crate::tls::default_crypto_provider()
        .secure_random
        .fill(&mut buf)
        .map_err(|_| {
            StreamUploadError::Io("the OS random number generator is unavailable".to_owned())
        })?;
    Ok(to_hex(&buf))
}

async fn read_json<T: DeserializeOwned>(path: &Path) -> Result<Option<T>, StreamUploadError> {
    match tokio::fs::read(path).await {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|error| StreamUploadError::Io(format!("parse {}: {error}", path.display()))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io_error("read", path, &error)),
    }
}

/// Write-then-rename so a crash never leaves a torn record.
async fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), StreamUploadError> {
    let bytes = serde_json::to_vec(value)
        .map_err(|error| StreamUploadError::Io(format!("encode {}: {error}", path.display())))?;
    let staged = path.with_extension("json.tmp");
    tokio::fs::write(&staged, bytes)
        .await
        .map_err(|error| io_error("write", &staged, &error))?;
    tokio::fs::rename(&staged, path)
        .await
        .map_err(|error| io_error("write", path, &error))
}

async fn remove_dir_quietly(path: &Path) {
    let _removed = tokio::fs::remove_dir_all(path).await;
}

async fn load_header(
    session: &Path,
    upload_id: &str,
) -> Result<StreamUploadSession, StreamUploadError> {
    read_json::<StreamUploadSession>(&session.join(SESSION_STATE_FILE))
        .await?
        .filter(|header| header.upload_id == upload_id)
        .ok_or_else(|| StreamUploadError::SessionNotFound(upload_id.to_owned()))
}

async fn load_full(
    session: &Path,
    upload_id: &str,
) -> Result<StreamUploadSession, StreamUploadError> {
    let mut header = load_header(session, upload_id).await?;
    let parts = session.join(PARTS_DIR);
    let mut entries = tokio::fs::read_dir(&parts)
        .await
        .map_err(|error| io_error("read", &parts, &error))?;
    while let Some(entry) = entries
        .next_entry()
        .await
        .map_err(|error| io_error("read", &parts, &error))?
    {
        let path = entry.path();
        if path.extension().is_some_and(|ext| ext == "json")
            && let Some(file) = read_json::<StagedStreamFile>(&path).await?
        {
            header.files.insert(file.rel_path.clone(), file);
        }
    }
    Ok(header)
}

/// Session header only (`files` empty): enough for ACL checks on every request.
pub(crate) async fn load_stream_session_header(
    staging_root: &Path,
    upload_id: &str,
) -> Result<StreamUploadSession, StreamUploadError> {
    let session = session_dir(staging_root, upload_id)?;
    load_header(&session, upload_id).await
}

/// Session header plus every file record.
pub(crate) async fn load_stream_session(
    staging_root: &Path,
    upload_id: &str,
) -> Result<StreamUploadSession, StreamUploadError> {
    let session = session_dir(staging_root, upload_id)?;
    let _guard = lock_key(session_lock_key(&session)).await;
    load_full(&session, upload_id).await
}

/// A session is ready to finalize once it has at least one file and every file is complete.
pub(crate) fn ensure_stream_session_complete(
    session: &StreamUploadSession,
) -> Result<(), StreamUploadError> {
    if session.files.is_empty() {
        return Err(StreamUploadError::EmptyUpload);
    }
    match session.files.values().find(|file| !file.complete) {
        Some(file) => Err(StreamUploadError::IncompleteFile {
            path: file.rel_path.clone(),
            received: file.received_bytes,
            expected: file.expected_size,
        }),
        None => Ok(()),
    }
}

/// Create a streaming session with a fresh `upload_id`, purging sessions idle for over an hour.
///
/// The session is assembled under a dot-prefixed temporary name (never a valid `upload_id`, so
/// purging ignores it) and renamed into place, so it never appears without its header.
pub(crate) async fn create_stream_session(
    staging_root: &Path,
    request: NewStreamSession,
    now_ms: u64,
) -> Result<StreamUploadSession, StreamUploadError> {
    purge_stale_stream_sessions(staging_root, now_ms, STREAM_STALE_SESSION_MS).await;
    let upload_id = new_upload_id()?;
    let session = session_dir(staging_root, &upload_id)?;
    let building = staging_root.join(format!(".new-{upload_id}"));
    let header = StreamUploadSession {
        upload_id,
        repo_id: request.repo_id,
        init_git: request.init_git,
        auto_sync_interval_seconds: request.auto_sync_interval_seconds,
        sync_deps: request.sync_deps,
        created_ms: now_ms,
        updated_ms: now_ms,
        file_count: 0,
        reserved_bytes: 0,
        files: BTreeMap::new(),
    };
    let parts = building.join(PARTS_DIR);
    let built = async {
        tokio::fs::create_dir_all(&parts)
            .await
            .map_err(|error| io_error("create", &parts, &error))?;
        write_json(&building.join(SESSION_STATE_FILE), &header).await?;
        tokio::fs::rename(&building, &session)
            .await
            .map_err(|error| io_error("create", &session, &error))
    }
    .await;
    if let Err(error) = built {
        remove_dir_quietly(&building).await;
        return Err(error);
    }
    Ok(header)
}

/// Best-effort removal of sessions whose header is at least `max_age_ms` older than `now_ms`
/// (a session directory without a readable header counts as stale). Only directories named like
/// an `upload_id` are touched.
pub(crate) async fn purge_stale_stream_sessions(
    staging_root: &Path,
    now_ms: u64,
    max_age_ms: u64,
) -> usize {
    let Ok(mut entries) = tokio::fs::read_dir(staging_root).await else {
        return 0;
    };
    let mut removed = 0;
    while let Ok(Some(entry)) = entries.next_entry().await {
        let is_session = entry
            .file_name()
            .to_str()
            .is_some_and(|name| validate_upload_id(name).is_ok());
        if !is_session || !entry.file_type().await.is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let path = entry.path();
        let updated_ms = read_json::<StreamUploadSession>(&path.join(SESSION_STATE_FILE))
            .await
            .ok()
            .flatten()
            .map_or(0, |header| header.updated_ms);
        if now_ms.saturating_sub(updated_ms) >= max_age_ms {
            let _guard = lock_key(session_lock_key(&path)).await;
            remove_dir_quietly(&path).await;
            removed += 1;
        }
    }
    removed
}

/// Delete a streaming session and every staged part; returns whether it existed.
pub(crate) async fn abort_stream_session(
    staging_root: &Path,
    upload_id: &str,
) -> Result<bool, StreamUploadError> {
    let session = session_dir(staging_root, upload_id)?;
    let _guard = lock_key(session_lock_key(&session)).await;
    let existed = tokio::fs::symlink_metadata(&session).await.is_ok();
    remove_dir_quietly(&session).await;
    Ok(existed)
}

/// Append one raw chunk to a file of a streaming session and return the file's new state.
///
/// Chunks of one file are serialized and must arrive in order (`offset == received_bytes`);
/// chunks of different files proceed concurrently. When the file reaches its declared size it is
/// streamed into `blobs`, classified (binary sniff, MIME type) and its `.part` deleted.
pub(crate) async fn append_stream_chunk(
    staging_root: &Path,
    blobs: &GatedBlobStore,
    upload_id: &str,
    chunk: StreamChunk<'_>,
    now_ms: u64,
) -> Result<StagedStreamFile, StreamUploadError> {
    append_chunk_with_limits(
        staging_root,
        blobs,
        upload_id,
        chunk,
        now_ms,
        StreamLimits::DEFAULT,
    )
    .await
}

async fn append_chunk_with_limits(
    staging_root: &Path,
    blobs: &GatedBlobStore,
    upload_id: &str,
    chunk: StreamChunk<'_>,
    now_ms: u64,
    limits: StreamLimits,
) -> Result<StagedStreamFile, StreamUploadError> {
    let session = session_dir(staging_root, upload_id)?;
    let rel_path = normalize_stream_path(chunk.path)?;
    let declared_sha256 = chunk.sha256.map(normalize_sha256).transpose()?;
    let chunk_len = u64::try_from(chunk.bytes.len())
        .map_err(|_| StreamUploadError::Io("chunk length exceeds u64".to_owned()))?;
    let key = path_key(&rel_path);
    let _file_guard = lock_key(format!("stream-file:{}#{key}", session.display())).await;

    let declaration = FileDeclaration {
        rel_path: &rel_path,
        key: &key,
        total: chunk.total,
    };
    let mut file = declare_file(&session, upload_id, declaration, now_ms, limits).await?;
    if file.complete {
        return Err(StreamUploadError::AlreadyComplete(rel_path));
    }
    if chunk.offset != file.received_bytes {
        return Err(StreamUploadError::OffsetMismatch {
            path: rel_path,
            expected: file.received_bytes,
            received: chunk.offset,
        });
    }
    let end = chunk.offset.saturating_add(chunk_len);
    if end > file.expected_size {
        return Err(StreamUploadError::SizeOverflow {
            path: rel_path,
            expected_size: file.expected_size,
            end,
        });
    }
    if chunk.final_chunk && end != file.expected_size {
        return Err(StreamUploadError::SizeMismatch {
            path: rel_path,
            expected: file.expected_size,
            actual: end,
        });
    }
    if declared_sha256.is_some() {
        file.declared_sha256 = declared_sha256;
    }

    let parts = session.join(PARTS_DIR);
    let part = parts.join(format!("{key}.part"));
    let record = parts.join(format!("{key}.json"));
    write_part(&part, chunk.offset, chunk.bytes).await?;
    file.received_bytes = end;
    // The last chunk creates a blob reference: put / dedup the blob and record it under a GC
    // lease, so no sweep runs between the store answering and the `complete` record landing.
    let lease = if end == file.expected_size {
        Some(blobs.gate.lease().await)
    } else {
        None
    };
    let completed = if lease.is_some() {
        complete_file(&blobs.store, &part, &mut file).await
    } else {
        Ok(())
    };
    if matches!(completed, Err(StreamUploadError::ChecksumMismatch { .. })) {
        // The staged bytes are corrupt: restart this file from offset 0.
        file.received_bytes = 0;
        file.declared_sha256 = None;
        let _removed = tokio::fs::remove_file(&part).await;
    }
    write_json(&record, &file).await?;
    drop(lease);
    completed?;
    if file.complete {
        // Only after the record says `complete`: a crash in between can never resurrect an
        // empty `.part` for a file that still needs its bytes.
        let _removed = tokio::fs::remove_file(&part).await;
    }
    Ok(file)
}

/// The file a chunk addresses.
#[derive(Debug, Clone, Copy)]
struct FileDeclaration<'a> {
    rel_path: &'a str,
    key: &'a str,
    total: u64,
}

/// Under the session lock: load (or declare, enforcing every cap) the file record and bump the
/// session's `updated_ms`. The caller holds the file's lock.
async fn declare_file(
    session: &Path,
    upload_id: &str,
    declaration: FileDeclaration<'_>,
    now_ms: u64,
    limits: StreamLimits,
) -> Result<StagedStreamFile, StreamUploadError> {
    let FileDeclaration {
        rel_path,
        key,
        total,
    } = declaration;
    let _guard = lock_key(session_lock_key(session)).await;
    let mut header = load_header(session, upload_id).await?;
    let record = session.join(PARTS_DIR).join(format!("{key}.json"));
    let file = match read_json::<StagedStreamFile>(&record).await? {
        Some(file) if file.rel_path != rel_path => {
            return Err(StreamUploadError::DuplicatePath(rel_path.to_owned()));
        }
        Some(file) if file.expected_size != total => {
            return Err(StreamUploadError::TotalChanged {
                path: rel_path.to_owned(),
                declared: file.expected_size,
                received: total,
            });
        }
        Some(file) => file,
        None => {
            if total > limits.per_file_bytes {
                return Err(StreamUploadError::FileTooLarge {
                    path: rel_path.to_owned(),
                    bytes: total,
                });
            }
            let file_count = header.file_count.saturating_add(1);
            if file_count > limits.files {
                return Err(StreamUploadError::TooManyFiles(file_count));
            }
            let reserved_bytes = header.reserved_bytes.saturating_add(total);
            if reserved_bytes > limits.session_bytes {
                return Err(StreamUploadError::TotalTooLarge(reserved_bytes));
            }
            header.file_count = file_count;
            header.reserved_bytes = reserved_bytes;
            let file = StagedStreamFile {
                rel_path: rel_path.to_owned(),
                expected_size: total,
                received_bytes: 0,
                sha256: None,
                complete: false,
                is_binary: false,
                content_type: String::new(),
                declared_sha256: None,
            };
            write_json(&record, &file).await?;
            file
        }
    };
    header.updated_ms = header.updated_ms.max(now_ms);
    write_json(&session.join(SESSION_STATE_FILE), &header).await?;
    Ok(file)
}

/// Write `bytes` at `offset` of `part` (created when missing), dropping any torn tail past
/// `offset` left by an interrupted earlier write. A part shorter than `offset` is never padded.
async fn write_part(part: &Path, offset: u64, bytes: &[u8]) -> Result<(), StreamUploadError> {
    let io = |error: std::io::Error| io_error("write", part, &error);
    let mut file = tokio::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(part)
        .await
        .map_err(io)?;
    let len = file.metadata().await.map_err(io)?.len();
    if len < offset {
        return Err(StreamUploadError::Io(format!(
            "staged part {} holds {len} bytes, chunk starts at {offset}",
            part.display()
        )));
    }
    file.set_len(offset).await.map_err(io)?;
    file.seek(SeekFrom::Start(offset)).await.map_err(io)?;
    file.write_all(bytes).await.map_err(io)?;
    file.flush().await.map_err(io)
}

/// Stream a fully received `.part` into the blob store and record its hash, binary flag and MIME
/// type. The caller deletes the `.part` once the record is saved.
async fn complete_file(
    blobs: &AnyBlobStore,
    part: &Path,
    file: &mut StagedStreamFile,
) -> Result<(), StreamUploadError> {
    let is_binary = sniff_binary(part).await?;
    let meta = blobs
        .put_file_from_path(part)
        .await
        .map_err(|error| StreamUploadError::Blob(error.to_string()))?;
    if meta.size_bytes != file.expected_size {
        return Err(StreamUploadError::SizeMismatch {
            path: file.rel_path.clone(),
            expected: file.expected_size,
            actual: meta.size_bytes,
        });
    }
    if let Some(expected) = &file.declared_sha256
        && *expected != meta.sha256
    {
        return Err(StreamUploadError::ChecksumMismatch {
            path: file.rel_path.clone(),
            expected: expected.clone(),
            actual: meta.sha256,
        });
    }
    content_type_for(&file.rel_path, is_binary).clone_into(&mut file.content_type);
    file.is_binary = is_binary;
    file.sha256 = Some(meta.sha256);
    file.complete = true;
    Ok(())
}

/// `true` when the first [`SNIFF_BYTES`] of `path` contain a NUL byte.
async fn sniff_binary(path: &Path) -> Result<bool, StreamUploadError> {
    let io = |error: std::io::Error| io_error("read", path, &error);
    let file = tokio::fs::File::open(path).await.map_err(io)?;
    let mut head = Vec::new();
    file.take(SNIFF_BYTES)
        .read_to_end(&mut head)
        .await
        .map_err(io)?;
    Ok(head.contains(&0))
}

mod finalize;

#[cfg(test)]
mod tests;

pub(crate) use finalize::{content_type_for, finalize_stream_session};
