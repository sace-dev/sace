//! HTTP end-to-end tests for raw binary streaming uploads and the blob store (#177): the exact
//! requests the dashboard's **Upload Local Folder** tab sends, through `build_router`.

#![allow(clippy::expect_used, reason = "integration test helper")]

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use http_body_util::BodyExt as _;
use sace_mcp::SystemClock;
use sace_server::auth::{ALL_REPOS, Role, TokenStore};
use sace_server::blob_store::{AnyBlobStore, BlobStoreConfig, S3Config};
use sace_server::metrics::ServerMetrics;
use sace_server::registry::{RegistryConfig, RepoRegistry};
use sace_server::{AppState, ServerConfig, build_router};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt as _;

const MIB: usize = 1024 * 1024;

/// Sentinel S3 credentials that must never appear in any HTTP response.
const ACCESS_KEY: &str = "AKIAE2ESENTINEL00001";

const SECRET_KEY: &str = "e2e-sentinel-secret-key-never-reported";

/// One file of a streamed folder upload.
struct UploadFile {
    path: &'static str,
    bytes: Vec<u8>,
    /// Slice size the client sends this file in.
    chunk_size: usize,
    /// Send `sha256=` so the server verifies the whole file on completion.
    declare_sha256: bool,
}

/// One `PUT /v1/repos/uploads/{upload_id}/files` call.
struct Chunk<'a> {
    path: &'a str,
    offset: usize,
    total: usize,
    /// Sent as `final=`: the file's last chunk.
    last: bool,
    sha256: Option<&'a str>,
    bytes: &'a [u8],
}

struct TestServer {
    router: Router,
    state: AppState,
    _scratch: sace_host::ScratchDir,
}

impl TestServer {
    /// Default server: the zero-daemon local blob store under `<data-dir>/blobs`.
    fn new() -> Self {
        Self::build(None)
    }

    fn with_blob_store(blobs: AnyBlobStore) -> Self {
        Self::build(Some(blobs))
    }

    fn build(blobs: Option<AnyBlobStore>) -> Self {
        let scratch = sace_host::ScratchDir::new("sace-blob-upload-e2e")
            .expect("create blob upload test directory");
        let data_dir = scratch.path().join("data");
        let mut registry_config = RegistryConfig::new(data_dir.clone());
        registry_config.compiler.max_workers = 1;
        let registry = RepoRegistry::open(registry_config, Arc::new(SystemClock))
            .expect("open blob upload test registry");
        let mut state = AppState::new(
            ServerConfig {
                data_dir,
                ..ServerConfig::default()
            },
            Arc::new(TokenStore::new()),
            Arc::new(registry),
            Arc::new(ServerMetrics::new()),
        );
        if let Some(blobs) = blobs {
            state = state.with_blob_store(Arc::new(blobs));
        }
        Self {
            router: build_router(state.clone()),
            state,
            _scratch: scratch,
        }
    }

    fn token(&self, name: &str, role: Role) -> String {
        self.state
            .auth
            .mint_token(name, role, vec![ALL_REPOS.to_owned()])
            .expect("mint test token")
            .token
    }

    async fn send(&self, request: Request<Body>) -> Response {
        self.router
            .clone()
            .oneshot(request)
            .await
            .expect("serve blob upload request")
    }

    /// A JSON (or body-less) request, as the dashboard's `request()` helper sends it.
    async fn call(
        &self,
        method: Method,
        path: &str,
        token: Option<&str>,
        body: Option<&Value>,
    ) -> Response {
        let mut request = Request::builder().method(method).uri(path);
        if let Some(token) = token {
            request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let body = match body {
            Some(body) => {
                request = request.header(header::CONTENT_TYPE, "application/json");
                Body::from(body.to_string())
            }
            None => Body::empty(),
        };
        self.send(request.body(body).expect("build blob upload request"))
            .await
    }

    /// One raw binary chunk, as the dashboard's `putChunk()` sends it.
    async fn put_chunk(&self, token: &str, upload_id: &str, chunk: &Chunk<'_>) -> Response {
        let mut uri = format!(
            "/v1/repos/uploads/{upload_id}/files?path={}&offset={}&total={}&final={}",
            encode_component(chunk.path),
            chunk.offset,
            chunk.total,
            chunk.last
        );
        if let Some(sha256) = chunk.sha256 {
            write!(uri, "&sha256={sha256}").expect("append sha256 query");
        }
        let request = Request::builder()
            .method(Method::PUT)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .body(Body::from(chunk.bytes.to_vec()))
            .expect("build chunk request");
        self.send(request).await
    }

    /// Stream `file` in `file.chunk_size` slices (a 0-byte file sends one empty final chunk)
    /// and return the server's view of the completed file.
    async fn stream_file(&self, token: &str, upload_id: &str, file: &UploadFile) -> Value {
        let total = file.bytes.len();
        let sha256 = sha256_hex(&file.bytes);
        let mut offset = 0;
        loop {
            let end = (offset + file.chunk_size).min(total);
            let chunk = Chunk {
                path: file.path,
                offset,
                total,
                last: end == total,
                sha256: file.declare_sha256.then_some(sha256.as_str()),
                bytes: &file.bytes[offset..end],
            };
            let response = self.put_chunk(token, upload_id, &chunk).await;
            let body = read_json(response, StatusCode::OK).await;
            assert_eq!(body["upload_id"], upload_id, "{body}");
            assert_eq!(body["file"]["received_bytes"], json!(end), "{body}");
            if chunk.last {
                return body["file"].clone();
            }
            offset = end;
        }
    }
}

async fn body_text(response: Response) -> (StatusCode, String) {
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("collect response body")
        .to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

async fn read_json(response: Response, expected: StatusCode) -> Value {
    let (status, text) = body_text(response).await;
    assert_eq!(status, expected, "{text}");
    serde_json::from_str(&text).expect("parse JSON response")
}

/// Lowercase hex SHA-256, the blob store's content address.
fn sha256_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut hex = String::with_capacity(64);
    for byte in Sha256::digest(bytes) {
        hex.push(char::from(HEX[usize::from(byte >> 4)]));
        hex.push(char::from(HEX[usize::from(byte & 15)]));
    }
    hex
}

/// Percent-encode a query value like the browser's `encodeURIComponent`.
fn encode_component(raw: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(char::from(byte));
        } else {
            encoded.push('%');
            encoded.push(char::from(HEX[usize::from(byte >> 4)]));
            encoded.push(char::from(HEX[usize::from(byte & 15)]));
        }
    }
    encoded
}

/// Deterministic xorshift bytes, dense in NUL and high bytes like a real binary asset.
fn binary_bytes(len: usize, seed: u64) -> Vec<u8> {
    let mut state = seed | 1;
    let mut bytes = Vec::with_capacity(len + 8);
    while bytes.len() < len {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        bytes.extend_from_slice(&state.to_le_bytes());
    }
    bytes.truncate(len);
    // A NUL in the sniffed head marks the file binary whatever the random stream holds.
    if let Some(byte) = bytes.get_mut(1) {
        *byte = 0;
    }
    bytes
}

/// A PNG-shaped asset: signature, `IHDR`, pseudo-random payload and `IEND`.
fn png_bytes() -> Vec<u8> {
    let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x40\0\0\0\x40\x08\x06\0\0\0".to_vec();
    png.extend(binary_bytes(48 * 1024, 7));
    png.extend_from_slice(b"\0\0\0\0IEND\xaeB`\x82");
    png
}

/// A valid npm `package-lock.json` (pure ASCII, no NUL) of at least `min_len` bytes.
fn lockfile_bytes(min_len: usize) -> Vec<u8> {
    let mut text = String::from(
        "{\n  \"name\": \"streamed\",\n  \"lockfileVersion\": 3,\n  \"packages\": {\n",
    );
    let mut index = 0_u32;
    while text.len() < min_len {
        if index > 0 {
            text.push_str(",\n");
        }
        write!(
            text,
            "    \"node_modules/pkg-{index}\": {{ \"version\": \"1.{index}.0\", \"resolved\": \
             \"https://registry.npmjs.org/pkg-{index}/-/pkg-{index}-1.{index}.0.tgz\", \
             \"integrity\": \"sha512-{index:0>40}\" }}"
        )
        .expect("write lockfile entry");
        index += 1;
    }
    text.push_str("\n  }\n}\n");
    text.into_bytes()
}

/// A folder with a multi-chunk binary over 6 MiB, a lockfile over 3 MiB, a PNG, source and text
/// files and an empty file.
fn fixture_files() -> Vec<UploadFile> {
    let file = |path, bytes, chunk_size, declare_sha256| UploadFile {
        path,
        bytes,
        chunk_size,
        declare_sha256,
    };
    vec![
        file(
            "assets/model.bin",
            binary_bytes(6 * MIB + 12_345, 0x9E37_79B9_7F4A_7C15),
            5 * MIB,
            true,
        ),
        file(
            "package-lock.json",
            lockfile_bytes(3 * MIB + 4_096),
            MIB,
            false,
        ),
        file("assets/logo.png", png_bytes(), 5 * MIB, false),
        file(
            "src/lib.rs",
            b"pub fn answer() -> u32 {\n    42\n}\n".to_vec(),
            5 * MIB,
            true,
        ),
        file(
            "README.txt",
            b"Streamed upload fixture.\n".to_vec(),
            5 * MIB,
            false,
        ),
        file("empty.txt", Vec::new(), 5 * MIB, false),
    ]
}

/// `POST /v1/repos/uploads` with the dashboard's exact body.
async fn open_session(server: &TestServer, token: &str, repo_id: &str) -> Value {
    let body = json!({
        "repo_id": repo_id,
        "auto_sync_interval_seconds": null,
        "init_git": true,
        "sync_deps": false,
    });
    let response = server
        .call(Method::POST, "/v1/repos/uploads", Some(token), Some(&body))
        .await;
    let session = read_json(response, StatusCode::CREATED).await;
    assert_eq!(session["ok"], true, "{session}");
    assert_eq!(session["repo_id"], repo_id, "{session}");
    assert!(session["upload_id"].is_string(), "{session}");
    session
}

/// Poll `GET /v1/repos/{repo}/import-status` until the import succeeds.
async fn wait_for_import(server: &TestServer, token: &str, repo_id: &str) {
    let path = format!("/v1/repos/{repo_id}/import-status");
    tokio::time::timeout(Duration::from_mins(2), async {
        loop {
            let response = server.call(Method::GET, &path, Some(token), None).await;
            let progress = read_json(response, StatusCode::OK).await;
            match progress["import"]["state"].as_str() {
                Some("succeeded") => break,
                Some("running") => tokio::time::sleep(Duration::from_millis(50)).await,
                _ => assert_eq!(progress["import"]["state"], "succeeded", "{progress}"),
            }
        }
    })
    .await
    .expect("streamed upload import timed out");
}

/// `.sace-blobs.json` lists exactly the binary and >= 2 MiB files, each by its content address,
/// and every listed blob is stored once in the blob store.
async fn assert_blob_manifest(server: &TestServer, root: &Path, files: &[UploadFile]) {
    let raw = std::fs::read(root.join(".sace-blobs.json")).expect("read .sace-blobs.json");
    let manifest: Value = serde_json::from_slice(&raw).expect("parse .sace-blobs.json");
    assert_eq!(manifest["version"], 1, "{manifest}");
    assert_eq!(manifest["backend"], "local", "{manifest}");
    let entries = manifest["entries"].as_array().expect("manifest entries");
    let expected = [
        ("assets/model.bin", true, "application/octet-stream"),
        ("package-lock.json", false, "application/json"),
        ("assets/logo.png", true, "image/png"),
    ];
    assert_eq!(entries.len(), expected.len(), "{manifest}");
    for (path, is_binary, content_type) in expected {
        let file = files
            .iter()
            .find(|file| file.path == path)
            .expect("fixture file");
        let sha256 = sha256_hex(&file.bytes);
        let entry = entries
            .iter()
            .find(|entry| entry["path"] == path)
            .unwrap_or(&Value::Null);
        assert_eq!(entry["sha256"], sha256, "{path}: {manifest}");
        assert_eq!(entry["size_bytes"], json!(file.bytes.len()), "{path}");
        assert_eq!(entry["is_binary"], is_binary, "{path}: {manifest}");
        assert_eq!(entry["content_type"], content_type, "{path}: {manifest}");
        let stored = server.state.blobs.head(&sha256).await.expect("head blob");
        let size = u64::try_from(file.bytes.len()).expect("file size fits u64");
        assert_eq!(stored.map(|meta| meta.size_bytes), Some(size), "{path}");
    }
    for small in ["src/lib.rs", "README.txt", "empty.txt"] {
        assert!(
            entries.iter().all(|entry| entry["path"] != small),
            "{small} is neither binary nor large: {manifest}"
        );
    }
}

#[tokio::test]
async fn blob_status_reports_the_local_store() {
    let server = TestServer::new();
    server
        .state
        .blobs
        .ensure_ready()
        .await
        .expect("local blob store ready");
    let reader = server.token("status-reader", Role::Read);
    let response = server
        .call(Method::GET, "/v1/blobs/status", Some(&reader), None)
        .await;
    let status = read_json(response, StatusCode::OK).await;
    assert_eq!(status["kind"], "local", "{status}");
    assert_eq!(status["healthy"], true, "{status}");
    assert_eq!(status["chunk_size_bytes"], json!(5 * MIB), "{status}");
    assert_eq!(status["max_chunk_bytes"], json!(16 * MIB), "{status}");
    assert!(status.get("bucket").is_none(), "{status}");

    let anonymous = server
        .call(Method::GET, "/v1/blobs/status", None, None)
        .await;
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn s3_status_and_errors_never_leak_credentials() {
    // A loopback port nothing listens on: the S3 store is configured but unreachable.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .expect("bind probe port")
        .local_addr()
        .expect("probe address")
        .port();
    let blobs = AnyBlobStore::from_config(&BlobStoreConfig::S3(S3Config {
        endpoint: format!("http://127.0.0.1:{port}"),
        public_endpoint: None,
        bucket: "sace-e2e-blobs".to_owned(),
        region: "us-east-1".to_owned(),
        access_key: ACCESS_KEY.to_owned(),
        secret_key: SECRET_KEY.to_owned(),
        create_bucket: false,
        prefix: String::new(),
    }))
    .expect("build S3 blob store");
    let server = TestServer::with_blob_store(blobs);
    let reader = server.token("s3-reader", Role::Read);
    let response = tokio::time::timeout(
        Duration::from_mins(1),
        server.call(Method::GET, "/v1/blobs/status", Some(&reader), None),
    )
    .await
    .expect("blob status answers while S3 is down");
    let (code, text) = body_text(response).await;
    assert_eq!(code, StatusCode::OK, "{text}");
    for secret in [SECRET_KEY, ACCESS_KEY] {
        assert!(!text.contains(secret), "status leaked a credential: {text}");
    }
    let status: Value = serde_json::from_str(&text).expect("parse blob status");
    assert_eq!(status["kind"], "s3", "{status}");
    assert_eq!(status["healthy"], false, "{status}");
    assert_eq!(status["bucket"], "sace-e2e-blobs", "{status}");
    assert!(
        status["endpoint"]
            .as_str()
            .is_some_and(|endpoint| endpoint.contains(&port.to_string())),
        "{status}"
    );

    // Opening a session needs a ready store: 503, and the error names no credential either.
    let admin = server.token("s3-admin", Role::Admin);
    let body = json!({ "repo_id": "s3-down" });
    let response = tokio::time::timeout(
        Duration::from_mins(1),
        server.call(Method::POST, "/v1/repos/uploads", Some(&admin), Some(&body)),
    )
    .await
    .expect("session open answers while S3 is down");
    let (code, text) = body_text(response).await;
    assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE, "{text}");
    for secret in [SECRET_KEY, ACCESS_KEY] {
        assert!(!text.contains(secret), "error leaked a credential: {text}");
    }
}

#[tokio::test]
async fn only_admins_open_or_touch_upload_sessions() {
    let server = TestServer::new();
    let body = json!({ "repo_id": "denied" });
    for (name, role) in [("reader", Role::Read), ("committer", Role::Commit)] {
        let token = server.token(name, role);
        let response = server
            .call(Method::POST, "/v1/repos/uploads", Some(&token), Some(&body))
            .await;
        let denied = read_json(response, StatusCode::FORBIDDEN).await;
        assert_eq!(denied["ok"], false, "{denied}");
    }
    let anonymous = server
        .call(Method::POST, "/v1/repos/uploads", None, Some(&body))
        .await;
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);

    let admin = server.token("owner", Role::Admin);
    // The upload routes' own path segments cannot become repo ids that they would shadow.
    for reserved in ["upload", "uploads"] {
        let body = json!({ "repo_id": reserved });
        let response = server
            .call(Method::POST, "/v1/repos/uploads", Some(&admin), Some(&body))
            .await;
        let rejected = read_json(response, StatusCode::BAD_REQUEST).await;
        assert_eq!(rejected["ok"], false, "{rejected}");
    }
    let session = open_session(&server, &admin, "owned").await;
    let upload_id = session["upload_id"].as_str().expect("upload_id");
    let reader = server.token("session-reader", Role::Read);
    let chunk = Chunk {
        path: "a.txt",
        offset: 0,
        total: 1,
        last: true,
        sha256: None,
        bytes: b"a",
    };
    let response = server.put_chunk(&reader, upload_id, &chunk).await;
    read_json(response, StatusCode::FORBIDDEN).await;
    let session_path = format!("/v1/repos/uploads/{upload_id}");
    let response = server
        .call(Method::DELETE, &session_path, Some(&reader), None)
        .await;
    read_json(response, StatusCode::FORBIDDEN).await;
}

#[tokio::test]
async fn streams_binary_and_large_files_then_imports_byte_exact() {
    let server = TestServer::new();
    let admin = server.token("upload-admin", Role::Admin);
    let files = fixture_files();
    let session = open_session(&server, &admin, "streamed").await;
    let upload_id = session["upload_id"].as_str().expect("upload_id");
    assert_eq!(session["chunk_size_bytes"], json!(5 * MIB), "{session}");
    assert_eq!(session["max_chunk_bytes"], json!(16 * MIB), "{session}");

    for file in &files {
        let staged = server.stream_file(&admin, upload_id, file).await;
        assert_eq!(staged["complete"], true, "{}: {staged}", file.path);
        assert_eq!(staged["sha256"], sha256_hex(&file.bytes), "{}", file.path);
        assert_eq!(
            staged["expected_size"],
            json!(file.bytes.len()),
            "{}",
            file.path
        );
    }

    // The dashboard posts `{}` to complete.
    let complete = format!("/v1/repos/uploads/{upload_id}/complete");
    let response = server
        .call(Method::POST, &complete, Some(&admin), Some(&json!({})))
        .await;
    let receipt = read_json(response, StatusCode::ACCEPTED).await;
    let total_bytes: usize = files.iter().map(|file| file.bytes.len()).sum();
    assert_eq!(receipt["repo_id"], "streamed", "{receipt}");
    assert_eq!(receipt["file_count"], json!(files.len()), "{receipt}");
    assert_eq!(receipt["total_bytes"], json!(total_bytes), "{receipt}");
    assert_eq!(receipt["import_started"], true, "{receipt}");
    assert_eq!(receipt["sync_deps"], false, "{receipt}");

    wait_for_import(&server, &admin, "streamed").await;
    let root = server
        .state
        .registry
        .get_entry("streamed")
        .expect("registered streamed repo")
        .repo_root
        .expect("streamed repo root");
    for file in &files {
        let on_disk = std::fs::read(root.join(file.path)).expect("read materialized file");
        assert!(
            on_disk == file.bytes,
            "{} differs after materialization ({} vs {} bytes)",
            file.path,
            on_disk.len(),
            file.bytes.len()
        );
    }
    assert_blob_manifest(&server, &root, &files).await;

    // The finalized session is gone.
    let session_path = format!("/v1/repos/uploads/{upload_id}");
    let response = server
        .call(Method::DELETE, &session_path, Some(&admin), None)
        .await;
    read_json(response, StatusCode::NOT_FOUND).await;
}

#[tokio::test]
async fn aborted_session_discards_parts_and_rejects_later_chunks() {
    let server = TestServer::new();
    let admin = server.token("abort-admin", Role::Admin);
    let session = open_session(&server, &admin, "aborted").await;
    let upload_id = session["upload_id"].as_str().expect("upload_id");
    let first = Chunk {
        path: "assets/partial.bin",
        offset: 0,
        total: 10,
        last: false,
        sha256: None,
        bytes: b"\0\x01\x02\x03",
    };
    let response = server.put_chunk(&admin, upload_id, &first).await;
    let staged = read_json(response, StatusCode::OK).await;
    assert_eq!(staged["file"]["received_bytes"], 4, "{staged}");
    assert_eq!(staged["file"]["complete"], false, "{staged}");

    // A replayed chunk is refused with the offset the server expects next.
    let response = server.put_chunk(&admin, upload_id, &first).await;
    let replay = read_json(response, StatusCode::CONFLICT).await;
    assert_eq!(replay["error"]["expected_offset"], 4, "{replay}");

    let session_path = format!("/v1/repos/uploads/{upload_id}");
    let response = server
        .call(Method::DELETE, &session_path, Some(&admin), None)
        .await;
    let aborted = read_json(response, StatusCode::OK).await;
    assert_eq!(aborted["ok"], true, "{aborted}");
    assert_eq!(aborted["cancelled"], true, "{aborted}");
    assert_eq!(aborted["upload_id"], upload_id, "{aborted}");

    let rest = Chunk {
        offset: 4,
        last: true,
        bytes: b"\x04\x05\x06\x07\x08\x09",
        ..first
    };
    let response = server.put_chunk(&admin, upload_id, &rest).await;
    let late = read_json(response, StatusCode::NOT_FOUND).await;
    assert_eq!(late["error"]["code"], "upload_session_not_found", "{late}");

    let complete = format!("{session_path}/complete");
    let response = server
        .call(Method::POST, &complete, Some(&admin), Some(&json!({})))
        .await;
    read_json(response, StatusCode::NOT_FOUND).await;
    assert!(server.state.registry.get_entry("aborted").is_none());
}

/// `POST /v1/blobs/gc`: Admin on `*` only; collects unreferenced old blobs while keeping every
/// blob a checkout manifest or a staged (not yet finalized) upload record references.
#[tokio::test]
async fn blob_gc_keeps_referenced_blobs_and_collects_orphans() {
    let server = TestServer::new();
    let admin = server.token("gc-admin", Role::Admin);
    let files = fixture_files();
    let session = open_session(&server, &admin, "collected").await;
    let upload_id = session["upload_id"].as_str().expect("upload_id");
    for file in &files {
        server.stream_file(&admin, upload_id, file).await;
    }
    let complete = format!("/v1/repos/uploads/{upload_id}/complete");
    let response = server
        .call(Method::POST, &complete, Some(&admin), Some(&json!({})))
        .await;
    read_json(response, StatusCode::ACCEPTED).await;
    wait_for_import(&server, &admin, "collected").await;

    // A second session staged but never finalized: its completed record is a live reference.
    let pending = open_session(&server, &admin, "pending").await;
    let pending_id = pending["upload_id"].as_str().expect("upload_id");
    let staged = UploadFile {
        path: "assets/staged.bin",
        bytes: vec![0, 7, 7, 7, 0, 9],
        chunk_size: MIB,
        declare_sha256: false,
    };
    server.stream_file(&admin, pending_id, &staged).await;

    let orphan = server
        .state
        .blobs
        .put_bytes(b"\0orphaned upload bytes")
        .await
        .expect("store orphan blob");

    // Authorization: no token, a Commit token and a repo-scoped Admin are all refused.
    let gc = "/v1/blobs/gc";
    let body = json!({ "grace_secs": 0 });
    let response = server.call(Method::POST, gc, None, Some(&body)).await;
    read_json(response, StatusCode::UNAUTHORIZED).await;
    let committer = server.token("gc-committer", Role::Commit);
    let response = server
        .call(Method::POST, gc, Some(&committer), Some(&body))
        .await;
    read_json(response, StatusCode::FORBIDDEN).await;
    let scoped = server
        .state
        .auth
        .mint_token("gc-scoped", Role::Admin, vec!["collected".to_owned()])
        .expect("mint scoped token")
        .token;
    let response = server
        .call(Method::POST, gc, Some(&scoped), Some(&body))
        .await;
    read_json(response, StatusCode::FORBIDDEN).await;
    assert!(
        server
            .state
            .blobs
            .head(&orphan.sha256)
            .await
            .expect("head")
            .is_some()
    );

    // Default grace period: every blob is younger than a day, so nothing is collected.
    let response = server.call(Method::POST, gc, Some(&admin), None).await;
    let report = read_json(response, StatusCode::OK).await;
    assert_eq!(report["gc"]["deleted"], 0, "{report}");

    // Dry run with no grace: reports the orphan without deleting it.
    let dry = json!({ "dry_run": true, "grace_secs": 0 });
    let response = server
        .call(Method::POST, gc, Some(&admin), Some(&dry))
        .await;
    let report = read_json(response, StatusCode::OK).await;
    assert_eq!(report["gc"]["dry_run"], true, "{report}");
    let would_delete = report["gc"]["deleted_sha256"].clone();
    assert!(
        would_delete
            .as_array()
            .expect("deleted_sha256")
            .contains(&json!(orphan.sha256)),
        "{report}"
    );
    assert!(
        server
            .state
            .blobs
            .head(&orphan.sha256)
            .await
            .expect("head")
            .is_some()
    );

    // Real run: the orphan (and the small files' blobs, now materialized and unreferenced) go;
    // every manifest blob and the staged session's blob stay.
    let response = server
        .call(Method::POST, gc, Some(&admin), Some(&body))
        .await;
    let report = read_json(response, StatusCode::OK).await;
    assert_eq!(report["gc"]["deleted_sha256"], would_delete, "{report}");
    assert!(
        server
            .state
            .blobs
            .head(&orphan.sha256)
            .await
            .expect("head")
            .is_none()
    );
    let root = server
        .state
        .registry
        .get_entry("collected")
        .expect("registered repo")
        .repo_root
        .expect("repo root");
    assert_blob_manifest(&server, &root, &files).await;
    let staged_sha = sha256_hex(&staged.bytes);
    assert!(
        server
            .state
            .blobs
            .head(&staged_sha)
            .await
            .expect("head")
            .is_some(),
        "a staged upload record keeps its blob"
    );

    // The staged session still finalizes byte-exact after the sweep.
    let complete = format!("/v1/repos/uploads/{pending_id}/complete");
    let response = server
        .call(Method::POST, &complete, Some(&admin), Some(&json!({})))
        .await;
    read_json(response, StatusCode::ACCEPTED).await;
    wait_for_import(&server, &admin, "pending").await;
    let pending_root = server
        .state
        .registry
        .get_entry("pending")
        .expect("registered pending repo")
        .repo_root
        .expect("pending repo root");
    assert_eq!(
        std::fs::read(pending_root.join(staged.path)).expect("read staged file"),
        staged.bytes
    );
}
