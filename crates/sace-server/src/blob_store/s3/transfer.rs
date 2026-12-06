use super::super::{BlobError, DEFAULT_STREAM_CHUNK_BYTES, sigv4};
use super::transport::{PooledBody, RESPONSE_TIMEOUT};
use http_body_util::BodyExt;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Read size used while hashing and streaming local files (64 KiB).
const HASH_CHUNK_BYTES: usize = 64 * 1024;

/// S3's limit on parts per multipart upload.
const MAX_MULTIPART_PARTS: u64 = 10_000;

/// Uniquifier for download temp files within this process.
static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

pub(super) fn io_error(action: &str, path: &Path, err: &std::io::Error) -> BlobError {
    BlobError::Io(format!("{action} {}: {err}", path.display()))
}

/// Part size for a multipart upload of `size_bytes`: 5 MiB, grown so the part count stays within
/// S3's 10,000-part limit.
pub(super) fn multipart_part_size(size_bytes: u64) -> u64 {
    let min_part = u64::try_from(DEFAULT_STREAM_CHUNK_BYTES).unwrap_or(u64::MAX);
    min_part.max(size_bytes.div_ceil(MAX_MULTIPART_PARTS))
}

/// Content address of a file plus the SHA-256 of each multipart part, from one read pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct FileDigest {
    pub(super) sha256: String,
    pub(super) size_bytes: u64,
    pub(super) part_size: u64,
    /// Hex SHA-256 of each `part_size` slice (the last one may be shorter).
    pub(super) parts: Vec<String>,
}

impl FileDigest {
    /// Length of part `index` (every part is `part_size` bytes except a shorter last one).
    pub(super) fn part_len(&self, index: usize) -> u64 {
        let start = u64::try_from(index)
            .unwrap_or(u64::MAX)
            .saturating_mul(self.part_size);
        self.size_bytes.saturating_sub(start).min(self.part_size)
    }
}

/// One streaming pass over `src` in 64 KiB reads computing the whole-file SHA-256 and the SHA-256
/// of every [`multipart_part_size`] part (sized from the file's length when the pass starts; a
/// file whose length changes during the pass is refused).
pub(super) async fn digest_parts(src: &Path) -> Result<FileDigest, BlobError> {
    let mut file = tokio::fs::File::open(src)
        .await
        .map_err(|e| io_error("opening", src, &e))?;
    let expected_len = file
        .metadata()
        .await
        .map_err(|e| io_error("inspecting", src, &e))?
        .len();
    let part_size = multipart_part_size(expected_len);
    let mut whole = Sha256::new();
    let mut part = Sha256::new();
    let mut part_filled: u64 = 0;
    let mut parts = Vec::new();
    let mut chunk = vec![0u8; HASH_CHUNK_BYTES];
    let mut size_bytes: u64 = 0;
    loop {
        let read = file
            .read(&mut chunk)
            .await
            .map_err(|e| io_error("reading", src, &e))?;
        if read == 0 {
            break;
        }
        let mut data = &chunk[..read];
        whole.update(data);
        size_bytes = size_bytes.saturating_add(u64::try_from(read).unwrap_or(u64::MAX));
        while !data.is_empty() {
            let room = usize::try_from(part_size - part_filled).unwrap_or(usize::MAX);
            let (now, rest) = data.split_at(room.min(data.len()));
            part.update(now);
            part_filled += u64::try_from(now.len()).unwrap_or(u64::MAX);
            data = rest;
            if part_filled == part_size {
                parts.push(sigv4::hex_encode(
                    std::mem::take(&mut part).finalize().as_slice(),
                ));
                part_filled = 0;
            }
        }
    }
    if part_filled > 0 {
        parts.push(sigv4::hex_encode(part.finalize().as_slice()));
    }
    if size_bytes != expected_len
        || u64::try_from(parts.len()).unwrap_or(u64::MAX) > MAX_MULTIPART_PARTS
    {
        return Err(BlobError::Io(format!(
            "{} changed while it was being hashed",
            src.display()
        )));
    }
    Ok(FileDigest {
        sha256: sigv4::hex_encode(whole.finalize().as_slice()),
        size_bytes,
        part_size,
        parts,
    })
}

/// Hidden, process-unique temp file name in the same directory as `dest` (so the final rename is
/// atomic on one filesystem).
pub(super) fn temp_path_beside(dest: &Path) -> PathBuf {
    let name = dest.file_name().map_or_else(
        || "blob".to_string(),
        |name| name.to_string_lossy().into_owned(),
    );
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    dest.with_file_name(format!(".{name}.sace-tmp-{}-{seq}", std::process::id()))
}

/// Stream a response body into `temp` while hashing; fails with [`BlobError::Corrupt`] when the
/// SHA-256 of the received bytes differs from `sha256`.
pub(super) async fn stream_to_file(
    mut body: PooledBody,
    temp: &Path,
    sha256: &str,
) -> Result<u64, BlobError> {
    let mut file = tokio::fs::File::create(temp)
        .await
        .map_err(|e| io_error("creating", temp, &e))?;
    let mut hasher = Sha256::new();
    let mut written: u64 = 0;
    loop {
        let next = tokio::time::timeout(RESPONSE_TIMEOUT, body.frame())
            .await
            .map_err(|_| BlobError::Io(format!("GetObject {sha256}: response body stalled")))?;
        let Some(frame) = next else {
            break;
        };
        let frame = frame.map_err(|e| BlobError::Io(format!("GetObject {sha256}: {e}")))?;
        if let Ok(data) = frame.into_data() {
            hasher.update(&data);
            file.write_all(&data)
                .await
                .map_err(|e| io_error("writing", temp, &e))?;
            written = written.saturating_add(u64::try_from(data.len()).unwrap_or(u64::MAX));
        }
    }
    file.flush()
        .await
        .map_err(|e| io_error("flushing", temp, &e))?;
    file.sync_all()
        .await
        .map_err(|e| io_error("syncing", temp, &e))?;
    drop(file);
    let actual = sigv4::hex_encode(hasher.finalize().as_slice());
    if actual != sha256 {
        return Err(BlobError::Corrupt {
            expected: sha256.to_string(),
            actual,
        });
    }
    Ok(written)
}
