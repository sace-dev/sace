//! Checkout materialization, blob manifest writing, and Git initialization for streaming uploads.

use super::super::sanitize::validate_rel_path;
use super::{
    StreamFinalizeSummary, StreamUploadError, StreamUploadSession, ensure_stream_session_complete,
    from_upload_error, io_error, load_full, lock_key, remove_dir_quietly, session_dir,
    session_lock_key,
};
use crate::blob_store::gc::GatedBlobStore;
use crate::blob_store::{
    AnyBlobStore, BLOB_MANIFEST_FILE, BLOB_POINTER_MIN_BYTES, BlobManifest, BlobManifestEntry,
};
use std::path::Path;

/// MIME type inferred from the file extension (`application/octet-stream` / `text/plain` when
/// unknown, by the binary sniff).
pub(crate) fn content_type_for(rel_path: &str, is_binary: bool) -> &'static str {
    let extension = rel_path
        .rsplit('/')
        .next()
        .and_then(|name| name.rsplit_once('.'))
        .map(|(_, ext)| ext.to_ascii_lowercase());
    let known = match extension.as_deref() {
        Some("png") => Some("image/png"),
        Some("jpg" | "jpeg") => Some("image/jpeg"),
        Some("gif") => Some("image/gif"),
        Some("webp") => Some("image/webp"),
        Some("avif") => Some("image/avif"),
        Some("bmp") => Some("image/bmp"),
        Some("ico") => Some("image/x-icon"),
        Some("svg") => Some("image/svg+xml"),
        Some("pdf") => Some("application/pdf"),
        Some("wasm") => Some("application/wasm"),
        Some("zip") => Some("application/zip"),
        Some("gz" | "tgz") => Some("application/gzip"),
        Some("tar") => Some("application/x-tar"),
        Some("json") => Some("application/json"),
        Some("js" | "mjs" | "cjs") => Some("text/javascript"),
        Some("html" | "htm") => Some("text/html"),
        Some("css") => Some("text/css"),
        Some("md") => Some("text/markdown"),
        Some("csv") => Some("text/csv"),
        Some("xml") => Some("application/xml"),
        Some("yaml" | "yml") => Some("application/yaml"),
        Some("toml") => Some("application/toml"),
        Some("mp3") => Some("audio/mpeg"),
        Some("wav") => Some("audio/wav"),
        Some("ogg") => Some("audio/ogg"),
        Some("mp4") => Some("video/mp4"),
        Some("webm") => Some("video/webm"),
        Some("woff") => Some("font/woff"),
        Some("woff2") => Some("font/woff2"),
        Some("ttf") => Some("font/ttf"),
        Some("otf") => Some("font/otf"),
        _ => None,
    };
    known.unwrap_or(if is_binary {
        "application/octet-stream"
    } else {
        "text/plain; charset=utf-8"
    })
}

/// Materialize a complete session into `checkout_dir`, write `.sace-blobs.json` and optionally
/// `git init` it.
///
/// The session directory is always removed. `checkout_dir` is claimed atomically (failing when it
/// exists) and removed again when materialization fails.
///
/// The whole move of references from the session records to the checkout manifest (including the
/// session's removal) holds a GC lease.
pub(crate) async fn finalize_stream_session(
    staging_root: &Path,
    blobs: &GatedBlobStore,
    upload_id: &str,
    checkout_dir: &Path,
) -> Result<StreamFinalizeSummary, StreamUploadError> {
    let session = session_dir(staging_root, upload_id)?;
    let guard = lock_key(session_lock_key(&session)).await;
    let lease = blobs.gate.lease().await;
    let result = promote_stream_session(&session, &blobs.store, upload_id, checkout_dir).await;
    remove_dir_quietly(&session).await;
    drop(lease);
    drop(guard);
    result
}

async fn promote_stream_session(
    session: &Path,
    blobs: &AnyBlobStore,
    upload_id: &str,
    checkout_dir: &Path,
) -> Result<StreamFinalizeSummary, StreamUploadError> {
    let loaded = load_full(session, upload_id).await?;
    ensure_stream_session_complete(&loaded)?;
    claim_checkout(checkout_dir).await?;
    let result = materialize_checkout(&loaded, blobs, checkout_dir).await;
    if result.is_err() {
        remove_dir_quietly(checkout_dir).await;
    }
    result
}

/// Create `checkout_dir` (and its parents), failing when it already exists.
async fn claim_checkout(checkout_dir: &Path) -> Result<(), StreamUploadError> {
    if let Some(parent) = checkout_dir.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|error| io_error("create", parent, &error))?;
    }
    match tokio::fs::create_dir(checkout_dir).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Err(
            StreamUploadError::DestinationExists(checkout_dir.display().to_string()),
        ),
        Err(error) => Err(io_error("create", checkout_dir, &error)),
    }
}

async fn materialize_checkout(
    session: &StreamUploadSession,
    blobs: &AnyBlobStore,
    checkout_dir: &Path,
) -> Result<StreamFinalizeSummary, StreamUploadError> {
    let mut entries = Vec::new();
    let mut total_bytes: u64 = 0;
    for file in session.files.values() {
        let Some(sha256) = file.sha256.as_deref() else {
            return Err(StreamUploadError::IncompleteFile {
                path: file.rel_path.clone(),
                received: file.received_bytes,
                expected: file.expected_size,
            });
        };
        let rel_path =
            validate_rel_path(&file.rel_path).map_err(|error| from_upload_error(&error))?;
        let dest = checkout_dir.join(rel_path);
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|error| io_error("create", parent, &error))?;
        }
        let written = blobs
            .materialize_to_path(sha256, &dest)
            .await
            .map_err(|error| StreamUploadError::Blob(error.to_string()))?;
        if written != file.expected_size {
            return Err(StreamUploadError::SizeMismatch {
                path: file.rel_path.clone(),
                expected: file.expected_size,
                actual: written,
            });
        }
        total_bytes = total_bytes.saturating_add(written);
        if file.is_binary || file.expected_size >= BLOB_POINTER_MIN_BYTES {
            entries.push(BlobManifestEntry {
                path: file.rel_path.clone(),
                sha256: sha256.to_owned(),
                size_bytes: file.expected_size,
                is_binary: file.is_binary,
                content_type: file.content_type.clone(),
            });
        }
    }
    let blob_entries = entries.len();
    if !entries.is_empty() {
        write_manifest(blobs, entries, checkout_dir).await?;
    }
    if session.init_git {
        let dir = checkout_dir.to_path_buf();
        tokio::task::spawn_blocking(move || initialize_git(&dir))
            .await
            .map_err(|error| StreamUploadError::GitInit(format!("git task stopped: {error}")))??;
    }
    Ok(StreamFinalizeSummary {
        file_count: session.files.len(),
        total_bytes,
        blob_entries,
    })
}

/// Write `.sace-blobs.json` at the checkout root.
async fn write_manifest(
    blobs: &AnyBlobStore,
    entries: Vec<BlobManifestEntry>,
    checkout_dir: &Path,
) -> Result<(), StreamUploadError> {
    let manifest = BlobManifest {
        version: 1,
        backend: blobs.kind().as_str().to_owned(),
        bucket: blobs.bucket().map(str::to_owned),
        entries,
    };
    let path = checkout_dir.join(BLOB_MANIFEST_FILE);
    let mut bytes = serde_json::to_vec_pretty(&manifest)
        .map_err(|error| StreamUploadError::Io(format!("encode {}: {error}", path.display())))?;
    bytes.push(b'\n');
    tokio::fs::write(&path, bytes)
        .await
        .map_err(|error| io_error("write", &path, &error))
}

fn initialize_git(dest_dir: &Path) -> Result<(), StreamUploadError> {
    if run_git(dest_dir, &["init", "-b", "main", "--template="]).is_err() {
        run_git(dest_dir, &["init", "--template="])?;
    }
    run_git(dest_dir, &["add", "-A"])?;
    run_git(
        dest_dir,
        &[
            "-c",
            "user.name=SACE",
            "-c",
            "user.email=sace@local",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--quiet",
            "-m",
            "Initial import from streamed upload",
        ],
    )
}

fn run_git(dest_dir: &Path, args: &[&str]) -> Result<(), StreamUploadError> {
    let output = sace_host::command("git")
        .args(args)
        .current_dir(dest_dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .map_err(|error| StreamUploadError::GitInit(format!("git {}: {error}", args.join(" "))))?;
    if output.status.success() {
        return Ok(());
    }
    Err(StreamUploadError::GitInit(format!(
        "git {} exited with {}: {}",
        args.join(" "),
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    )))
}
