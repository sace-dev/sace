use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use sha2::{Digest, Sha256};

use super::{
    AnyBlobStore, BLOB_MANIFEST_FILE, BlobManifest, GatedBlobStore, NewStreamSession, PARTS_DIR,
    StagedStreamFile, StreamChunk, StreamLimits, StreamUploadError, abort_stream_session,
    append_chunk_with_limits, append_stream_chunk, content_type_for, create_stream_session,
    finalize_stream_session, load_stream_session, load_stream_session_header,
    normalize_stream_path, purge_stale_stream_sessions, stream_session_references, to_hex,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const NOW_MS: u64 = 1_700_000_000_000;
const MIB: usize = 1024 * 1024;

fn len(n: usize) -> u64 {
    u64::try_from(n).unwrap_or(u64::MAX)
}

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> std::io::Result<Self> {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let parent = std::env::temp_dir();
        loop {
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let path = parent.join(format!("sace-upload-stream-{}-{id}", std::process::id()));
            match std::fs::create_dir(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err),
            }
        }
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _removed = std::fs::remove_dir_all(&self.0);
    }
}

struct Fixture {
    dir: TestDir,
    staging: PathBuf,
    blobs: GatedBlobStore,
}

impl Fixture {
    fn new() -> std::io::Result<Self> {
        let dir = TestDir::new()?;
        let staging = dir.0.join("upload-stream");
        let blobs = GatedBlobStore::new(AnyBlobStore::default_local(&dir.0));
        Ok(Self {
            dir,
            staging,
            blobs,
        })
    }

    fn checkout(&self) -> PathBuf {
        self.dir.0.join("checkouts").join("sample")
    }

    async fn session(&self, init_git: bool) -> Result<String, StreamUploadError> {
        let request = NewStreamSession {
            repo_id: "sample".to_owned(),
            init_git,
            auto_sync_interval_seconds: None,
            sync_deps: false,
        };
        create_stream_session(&self.staging, request, NOW_MS)
            .await
            .map(|session| session.upload_id)
    }

    async fn put(
        &self,
        upload_id: &str,
        path: &str,
        offset: u64,
        total: u64,
        bytes: &[u8],
        final_chunk: bool,
    ) -> Result<StagedStreamFile, StreamUploadError> {
        let chunk = StreamChunk {
            path,
            offset,
            total,
            final_chunk,
            sha256: None,
            bytes,
        };
        append_stream_chunk(&self.staging, &self.blobs, upload_id, chunk, NOW_MS).await
    }

    async fn upload(
        &self,
        upload_id: &str,
        path: &str,
        data: &[u8],
        chunk_size: usize,
    ) -> Result<StagedStreamFile, StreamUploadError> {
        upload_file(
            &self.staging,
            &self.blobs,
            upload_id,
            path,
            data,
            chunk_size,
        )
        .await
    }

    async fn finalize(
        &self,
        upload_id: &str,
    ) -> Result<super::StreamFinalizeSummary, StreamUploadError> {
        finalize_stream_session(&self.staging, &self.blobs, upload_id, &self.checkout()).await
    }

    fn session_dir(&self, upload_id: &str) -> PathBuf {
        self.staging.join(upload_id)
    }
}

async fn upload_file(
    staging: &Path,
    blobs: &GatedBlobStore,
    upload_id: &str,
    path: &str,
    data: &[u8],
    chunk_size: usize,
) -> Result<StagedStreamFile, StreamUploadError> {
    let total = len(data.len());
    let mut pieces: Vec<&[u8]> = data.chunks(chunk_size).collect();
    if pieces.is_empty() {
        pieces.push(&[]);
    }
    let mut offset = 0;
    let mut last = None;
    for piece in pieces {
        let end = offset + len(piece.len());
        let chunk = StreamChunk {
            path,
            offset,
            total,
            final_chunk: end == total,
            sha256: None,
            bytes: piece,
        };
        last = Some(append_stream_chunk(staging, blobs, upload_id, chunk, NOW_MS).await?);
        offset = end;
    }
    last.ok_or(StreamUploadError::EmptyUpload)
}

/// Deterministic printable ASCII (never NUL).
fn text_bytes(size: usize, seed: u64) -> Vec<u8> {
    let mut state = seed | 1;
    (0..size)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            b'a' + u8::try_from(state % 26).unwrap_or(0)
        })
        .collect()
}

fn png_bytes() -> Vec<u8> {
    let mut png = vec![
        0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0x0d, b'I', b'H', b'D', b'R',
    ];
    png.extend((0..=255_u8).cycle().take(4096));
    png
}

fn wasm_bytes() -> Vec<u8> {
    let mut wasm = b"\0asm\x01\0\0\0".to_vec();
    wasm.extend((0..=255_u8).rev().cycle().take(3000));
    wasm
}

fn read_manifest(checkout: &Path) -> Result<BlobManifest, Box<dyn std::error::Error>> {
    let bytes = std::fs::read(checkout.join(BLOB_MANIFEST_FILE))?;
    Ok(serde_json::from_slice(&bytes)?)
}

fn part_files(session: &Path) -> std::io::Result<usize> {
    Ok(std::fs::read_dir(session.join(PARTS_DIR))?
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "part"))
        .count())
}

#[tokio::test]
async fn streams_multi_chunk_text_file_over_six_mib() -> TestResult {
    let fx = Fixture::new()?;
    let id = fx.session(false).await?;
    let data = text_bytes(6 * MIB + 12_345, 7);
    let file = fx.upload(&id, "data/big.txt", &data, 2 * MIB).await?;
    assert!(file.complete);
    assert!(!file.is_binary);
    assert_eq!(file.received_bytes, len(data.len()));
    assert_eq!(
        file.sha256.as_deref(),
        Some(to_hex(&Sha256::digest(&data)).as_str())
    );
    assert_eq!(file.content_type, "text/plain; charset=utf-8");
    assert_eq!(
        part_files(&fx.session_dir(&id))?,
        0,
        "completed parts are deleted"
    );

    let summary = fx.finalize(&id).await?;
    assert_eq!(summary.file_count, 1);
    assert_eq!(summary.total_bytes, len(data.len()));
    assert_eq!(summary.blob_entries, 1);
    assert_eq!(std::fs::read(fx.checkout().join("data/big.txt"))?, data);
    let manifest = read_manifest(&fx.checkout())?;
    assert_eq!(manifest.backend, "local");
    assert_eq!(manifest.entries.len(), 1);
    assert_eq!(manifest.entries[0].path, "data/big.txt");
    assert!(!manifest.entries[0].is_binary);
    assert!(!fx.session_dir(&id).exists());
    Ok(())
}

#[tokio::test]
async fn preserves_binary_png_and_wasm_and_writes_manifest() -> TestResult {
    let fx = Fixture::new()?;
    let id = fx.session(true).await?;
    let png = png_bytes();
    let wasm = wasm_bytes();
    let source = b"fn main() {}\n".to_vec();
    let logo = fx.upload(&id, "assets/logo.png", &png, 1000).await?;
    assert!(logo.is_binary);
    assert_eq!(logo.content_type, "image/png");
    let module = fx.upload(&id, "pkg\\app.wasm", &wasm, 4096).await?;
    assert!(module.is_binary);
    assert_eq!(module.content_type, "application/wasm");
    fx.upload(&id, "src/main.rs", &source, 4096).await?;

    let summary = fx.finalize(&id).await?;
    assert_eq!(summary.file_count, 3);
    assert_eq!(summary.blob_entries, 2);
    let checkout = fx.checkout();
    assert_eq!(std::fs::read(checkout.join("assets/logo.png"))?, png);
    assert_eq!(std::fs::read(checkout.join("pkg/app.wasm"))?, wasm);
    assert_eq!(std::fs::read(checkout.join("src/main.rs"))?, source);
    let manifest = read_manifest(&checkout)?;
    let entries: Vec<_> = manifest
        .entries
        .iter()
        .map(|entry| {
            (
                entry.path.as_str(),
                entry.is_binary,
                entry.content_type.as_str(),
            )
        })
        .collect();
    assert_eq!(
        entries,
        [
            ("assets/logo.png", true, "image/png"),
            ("pkg/app.wasm", true, "application/wasm"),
        ]
    );
    assert_eq!(manifest.entries[0].sha256, to_hex(&Sha256::digest(&png)));
    assert_eq!(manifest.bucket, None);
    assert!(checkout.join(".git/HEAD").is_file());
    Ok(())
}

#[tokio::test]
async fn records_large_lockfile_over_three_mib_in_manifest() -> TestResult {
    let fx = Fixture::new()?;
    let id = fx.session(false).await?;
    let lockfile = text_bytes(3 * MIB + 512, 11);
    fx.upload(&id, "package-lock.json", &lockfile, 2 * MIB)
        .await?;
    fx.upload(&id, "package.json", b"{\"name\":\"demo\"}", 1024)
        .await?;

    let summary = fx.finalize(&id).await?;
    assert_eq!(summary.blob_entries, 1);
    assert_eq!(
        std::fs::read(fx.checkout().join("package-lock.json"))?,
        lockfile
    );
    let manifest = read_manifest(&fx.checkout())?;
    assert_eq!(manifest.entries.len(), 1);
    let entry = &manifest.entries[0];
    assert_eq!(entry.path, "package-lock.json");
    assert_eq!(entry.size_bytes, len(lockfile.len()));
    assert!(!entry.is_binary);
    assert_eq!(entry.content_type, "application/json");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn streams_different_files_concurrently() -> TestResult {
    let fx = Fixture::new()?;
    let id = fx.session(false).await?;
    let files: Vec<(String, Vec<u8>)> = (0..8_u64)
        .map(|index| {
            let size = 200_000 + usize::try_from(index).unwrap_or(0) * 7_919;
            (
                format!("dir{index}/file{index}.txt"),
                text_bytes(size, index + 1),
            )
        })
        .collect();
    let mut tasks = Vec::new();
    for (path, data) in files.clone() {
        let staging = fx.staging.clone();
        let blobs = fx.blobs.clone();
        let upload_id = id.clone();
        tasks.push(tokio::spawn(async move {
            upload_file(&staging, &blobs, &upload_id, &path, &data, 64 * 1024).await
        }));
    }
    for task in tasks {
        assert!(task.await??.complete);
    }
    let session = load_stream_session(&fx.staging, &id).await?;
    assert_eq!(session.files.len(), files.len());
    assert!(session.files.values().all(|file| file.complete));

    let summary = fx.finalize(&id).await?;
    assert_eq!(summary.file_count, files.len());
    for (path, data) in &files {
        assert_eq!(&std::fs::read(fx.checkout().join(path))?, data, "{path}");
    }
    assert!(!fx.checkout().join(BLOB_MANIFEST_FILE).exists());
    Ok(())
}

#[tokio::test]
async fn zero_byte_files_complete_and_materialize() -> TestResult {
    let fx = Fixture::new()?;
    let id = fx.session(false).await?;
    let file = fx.put(&id, "empty/.gitkeep", 0, 0, &[], true).await?;
    assert!(file.complete);
    assert!(!file.is_binary);
    fx.finalize(&id).await?;
    assert_eq!(std::fs::read(fx.checkout().join("empty/.gitkeep"))?, b"");
    Ok(())
}

#[tokio::test]
async fn rejects_traversal_and_reserved_paths() -> TestResult {
    let fx = Fixture::new()?;
    let id = fx.session(false).await?;
    for path in [
        "../etc/passwd",
        "/abs/file",
        "\\\\host\\share",
        "a/../b",
        "./x",
        ".git/config",
        "dir/.GIT/HEAD",
        "C:\\evil",
        "",
        "bad\u{0}name",
    ] {
        assert!(
            matches!(
                fx.put(&id, path, 0, 1, b"x", true).await,
                Err(StreamUploadError::InvalidPath(_))
            ),
            "{path:?}"
        );
    }
    for path in [".sace-blobs.json", ".SACE-BLOBS.JSON"] {
        assert!(matches!(
            fx.put(&id, path, 0, 1, b"x", true).await,
            Err(StreamUploadError::ReservedPath(_))
        ));
    }
    assert!(
        load_stream_session(&fx.staging, &id)
            .await?
            .files
            .is_empty()
    );
    assert_eq!(part_files(&fx.session_dir(&id))?, 0);
    assert_eq!(normalize_stream_path("src\\\\lib.rs")?, "src/lib.rs");
    assert_eq!(
        normalize_stream_path("nested/.sace-blobs.json")?,
        "nested/.sace-blobs.json"
    );
    Ok(())
}

#[tokio::test]
async fn enforces_offsets_sizes_and_totals() -> TestResult {
    let fx = Fixture::new()?;
    let id = fx.session(false).await?;
    let path = "a.bin";
    assert_eq!(
        fx.put(&id, path, 5, 10, b"x", false).await,
        Err(StreamUploadError::OffsetMismatch {
            path: path.to_owned(),
            expected: 0,
            received: 5
        })
    );
    assert_eq!(
        fx.put(&id, path, 0, 10, b"0123", false)
            .await?
            .received_bytes,
        4
    );
    assert_eq!(
        fx.put(&id, path, 0, 10, b"0123", false).await,
        Err(StreamUploadError::OffsetMismatch {
            path: path.to_owned(),
            expected: 4,
            received: 0
        })
    );
    assert_eq!(
        fx.put(&id, path, 4, 12, b"45", false).await,
        Err(StreamUploadError::TotalChanged {
            path: path.to_owned(),
            declared: 10,
            received: 12
        })
    );
    assert_eq!(
        fx.put(&id, path, 4, 10, b"4567890", false).await,
        Err(StreamUploadError::SizeOverflow {
            path: path.to_owned(),
            expected_size: 10,
            end: 11
        })
    );
    assert_eq!(
        fx.put(&id, path, 4, 10, b"456", true).await,
        Err(StreamUploadError::SizeMismatch {
            path: path.to_owned(),
            expected: 10,
            actual: 7
        })
    );
    assert_eq!(
        fx.put(&id, "A.BIN", 0, 10, b"x", false).await,
        Err(StreamUploadError::DuplicatePath("A.BIN".to_owned()))
    );
    let session = load_stream_session(&fx.staging, &id).await?;
    assert_eq!(session.files.len(), 1);
    assert_eq!(
        session.files[path].received_bytes, 4,
        "rejected chunks wrote nothing"
    );
    assert_eq!(session.file_count, 1);
    assert_eq!(session.reserved_bytes, 10);
    Ok(())
}

#[tokio::test]
async fn completes_file_and_refuses_further_chunks() -> TestResult {
    let fx = Fixture::new()?;
    let id = fx.session(false).await?;
    fx.put(&id, "a.bin", 0, 10, b"0123", false).await?;
    let file = fx.put(&id, "a.bin", 4, 10, b"456789", true).await?;
    assert!(file.complete);
    assert_eq!(
        file.sha256.as_deref(),
        Some(to_hex(&Sha256::digest(b"0123456789")).as_str())
    );
    assert_eq!(
        fx.put(&id, "a.bin", 10, 10, b"", true).await,
        Err(StreamUploadError::AlreadyComplete("a.bin".to_owned()))
    );
    Ok(())
}

#[tokio::test]
async fn verifies_client_checksum_and_restarts_corrupt_file() -> TestResult {
    let fx = Fixture::new()?;
    let id = fx.session(false).await?;
    let data = b"hello streamed world";
    let total = len(data.len());
    let wrong = "0".repeat(64);
    let put = |sha256: Option<String>| {
        let staging = fx.staging.clone();
        let blobs = fx.blobs.clone();
        let id = id.clone();
        async move {
            let chunk = StreamChunk {
                path: "greeting.txt",
                offset: 0,
                total,
                final_chunk: true,
                sha256: sha256.as_deref(),
                bytes: data,
            };
            append_stream_chunk(&staging, &blobs, &id, chunk, NOW_MS).await
        }
    };
    assert!(matches!(
        put(Some("xyz".to_owned())).await,
        Err(StreamUploadError::InvalidChecksum(_))
    ));
    assert!(matches!(
        put(Some(wrong)).await,
        Err(StreamUploadError::ChecksumMismatch { .. })
    ));
    let session = load_stream_session(&fx.staging, &id).await?;
    assert_eq!(
        session.files["greeting.txt"].received_bytes, 0,
        "corrupt file restarts"
    );
    assert!(!session.files["greeting.txt"].complete);

    let expected = to_hex(&Sha256::digest(data));
    let file = put(Some(expected.to_ascii_uppercase())).await?;
    assert!(file.complete);
    assert_eq!(file.sha256, Some(expected));
    Ok(())
}

#[tokio::test]
async fn enforces_declaration_limits() -> TestResult {
    let fx = Fixture::new()?;
    let id = fx.session(false).await?;
    let limits = StreamLimits {
        per_file_bytes: 8,
        session_bytes: 12,
        files: 2,
    };
    let declare = |path: &'static str, total: u64| {
        let staging = fx.staging.clone();
        let blobs = fx.blobs.clone();
        let id = id.clone();
        async move {
            let chunk = StreamChunk {
                path,
                offset: 0,
                total,
                final_chunk: false,
                sha256: None,
                bytes: &[],
            };
            append_chunk_with_limits(&staging, &blobs, &id, chunk, NOW_MS, limits).await
        }
    };
    assert_eq!(
        declare("a.bin", 9).await,
        Err(StreamUploadError::FileTooLarge {
            path: "a.bin".to_owned(),
            bytes: 9
        })
    );
    declare("a.bin", 8).await?;
    assert_eq!(
        declare("b.bin", 5).await,
        Err(StreamUploadError::TotalTooLarge(13))
    );
    declare("b.bin", 4).await?;
    assert_eq!(
        declare("c.bin", 0).await,
        Err(StreamUploadError::TooManyFiles(3))
    );
    let header = load_stream_session_header(&fx.staging, &id).await?;
    assert_eq!((header.file_count, header.reserved_bytes), (2, 12));
    Ok(())
}

#[tokio::test]
async fn abort_removes_session_and_staged_parts() -> TestResult {
    let fx = Fixture::new()?;
    let id = fx.session(false).await?;
    fx.put(&id, "big.bin", 0, 100, &[0; 40], false).await?;
    assert_eq!(part_files(&fx.session_dir(&id))?, 1);

    assert!(abort_stream_session(&fx.staging, &id).await?);
    assert!(!fx.session_dir(&id).exists());
    assert!(!abort_stream_session(&fx.staging, &id).await?);
    assert_eq!(
        fx.put(&id, "big.bin", 40, 100, &[0; 60], true).await,
        Err(StreamUploadError::SessionNotFound(id.clone()))
    );
    assert_eq!(
        fx.finalize(&id).await,
        Err(StreamUploadError::SessionNotFound(id.clone()))
    );
    assert!(!fx.checkout().exists());
    Ok(())
}

#[tokio::test]
async fn finalize_rejects_empty_and_incomplete_sessions() -> TestResult {
    let fx = Fixture::new()?;
    let empty = fx.session(false).await?;
    assert_eq!(
        fx.finalize(&empty).await,
        Err(StreamUploadError::EmptyUpload)
    );
    assert!(
        !fx.session_dir(&empty).exists(),
        "failed finalize drops the session"
    );

    let partial = fx.session(false).await?;
    fx.put(&partial, "a.txt", 0, 10, b"abc", false).await?;
    assert_eq!(
        fx.finalize(&partial).await,
        Err(StreamUploadError::IncompleteFile {
            path: "a.txt".to_owned(),
            received: 3,
            expected: 10
        })
    );
    assert!(!fx.checkout().exists());
    assert!(!fx.session_dir(&partial).exists());
    Ok(())
}

#[tokio::test]
async fn finalize_keeps_an_existing_destination() -> TestResult {
    let fx = Fixture::new()?;
    let id = fx.session(false).await?;
    fx.upload(&id, "a.txt", b"abc", 16).await?;
    std::fs::create_dir_all(fx.checkout())?;
    std::fs::write(fx.checkout().join("keep.txt"), b"original")?;
    assert_eq!(
        fx.finalize(&id).await,
        Err(StreamUploadError::DestinationExists(
            fx.checkout().display().to_string()
        ))
    );
    assert_eq!(std::fs::read(fx.checkout().join("keep.txt"))?, b"original");
    assert!(!fx.checkout().join("a.txt").exists());
    Ok(())
}

#[tokio::test]
async fn rejects_invalid_upload_ids_without_touching_disk() -> TestResult {
    let fx = Fixture::new()?;
    for id in ["../../etc", "..", "abcdefgh/..", "short"] {
        assert!(matches!(
            fx.put(id, "a.txt", 0, 1, b"x", true).await,
            Err(StreamUploadError::InvalidUploadId(_))
        ));
        assert!(matches!(
            abort_stream_session(&fx.staging, id).await,
            Err(StreamUploadError::InvalidUploadId(_))
        ));
        assert!(matches!(
            fx.finalize(id).await,
            Err(StreamUploadError::InvalidUploadId(_))
        ));
    }
    assert!(!fx.staging.exists());
    assert!(!fx.checkout().exists());
    Ok(())
}

#[tokio::test]
async fn purges_only_stale_sessions() -> TestResult {
    let fx = Fixture::new()?;
    let id = fx.session(false).await?;
    let unrelated = fx.staging.join(".new-inflight");
    std::fs::create_dir_all(&unrelated)?;
    let hour = 60 * 60 * 1000;
    assert_eq!(
        purge_stale_stream_sessions(&fx.staging, NOW_MS + hour / 2, hour).await,
        0
    );
    assert!(fx.session_dir(&id).is_dir());
    assert_eq!(
        purge_stale_stream_sessions(&fx.staging, NOW_MS + hour, hour).await,
        1
    );
    assert!(!fx.session_dir(&id).exists());
    assert!(unrelated.is_dir());
    Ok(())
}

#[test]
fn infers_content_types() {
    assert_eq!(content_type_for("a/b/Logo.PNG", true), "image/png");
    assert_eq!(content_type_for("app.wasm", true), "application/wasm");
    assert_eq!(
        content_type_for("package-lock.json", false),
        "application/json"
    );
    assert_eq!(content_type_for("blob", true), "application/octet-stream");
    assert_eq!(
        content_type_for("src/lib.rs", false),
        "text/plain; charset=utf-8"
    );
    assert_eq!(
        content_type_for(".dir.d/Makefile", false),
        "text/plain; charset=utf-8"
    );
}

#[tokio::test]
async fn completed_records_are_blob_references_until_the_session_ends() -> TestResult {
    let fx = Fixture::new()?;
    assert!(stream_session_references(&fx.staging).await?.is_empty());
    let id = fx.session(false).await?;
    fx.put(&id, "assets/partial.bin", 0, 8, b"\0\x01", false)
        .await?;
    assert!(
        stream_session_references(&fx.staging).await?.is_empty(),
        "an incomplete file references nothing"
    );
    let done = fx.upload(&id, "assets/done.bin", b"\0done", 4).await?;
    let sha = done.sha256.clone().ok_or("completed file has a hash")?;
    assert_eq!(
        stream_session_references(&fx.staging).await?,
        std::collections::BTreeSet::from([sha.clone()])
    );

    // A corrupt record fails closed.
    let bad = fx.session_dir(&id).join(PARTS_DIR).join("corrupt.json");
    std::fs::write(&bad, b"{ not json")?;
    assert!(stream_session_references(&fx.staging).await.is_err());
    std::fs::remove_file(&bad)?;

    abort_stream_session(&fx.staging, &id).await?;
    assert!(stream_session_references(&fx.staging).await?.is_empty());
    Ok(())
}

/// The final chunk (blob put/dedup + `complete` record) and finalization wait for a running
/// sweep: they lease the GC gate.
#[tokio::test]
async fn completing_and_finalizing_wait_for_a_running_sweep() -> TestResult {
    let fx = Fixture::new()?;
    let id = fx.session(false).await?;
    fx.put(&id, "a.bin", 0, 4, b"\0a", false).await?;

    let exclusive = fx.blobs.gate.exclusive().await;
    // A non-final chunk needs no lease.
    fx.put(&id, "a.bin", 2, 4, b"b", false).await?;
    let finishing = {
        let (staging, blobs, id) = (fx.staging.clone(), fx.blobs.clone(), id.clone());
        tokio::spawn(async move {
            let chunk = StreamChunk {
                path: "a.bin",
                offset: 3,
                total: 4,
                final_chunk: true,
                sha256: None,
                bytes: b"c",
            };
            append_stream_chunk(&staging, &blobs, &id, chunk, NOW_MS).await
        })
    };
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    assert!(!finishing.is_finished(), "final chunk ran during a sweep");
    assert!(stream_session_references(&fx.staging).await?.is_empty());
    drop(exclusive);
    let file = finishing.await??;
    assert!(file.complete);

    let exclusive = fx.blobs.gate.exclusive().await;
    let finalizing = {
        let (staging, blobs, id, checkout) = (
            fx.staging.clone(),
            fx.blobs.clone(),
            id.clone(),
            fx.checkout(),
        );
        tokio::spawn(async move { finalize_stream_session(&staging, &blobs, &id, &checkout).await })
    };
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    assert!(!finalizing.is_finished(), "finalize ran during a sweep");
    assert!(!fx.checkout().exists());
    drop(exclusive);
    finalizing.await??;
    assert_eq!(std::fs::read(fx.checkout().join("a.bin"))?, b"\0abc");
    Ok(())
}
