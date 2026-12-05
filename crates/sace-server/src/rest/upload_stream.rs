//! Raw binary streaming uploads over REST (#177), backed by [`crate::folder_upload::stream`]:
//!
//! - `POST /v1/repos/uploads` (`Admin`) opens a session: `201 { upload_id, chunk_size_bytes, ... }`.
//! - `PUT /v1/repos/uploads/{upload_id}/files?path=&offset=&total=&final=&sha256=` streams one raw
//!   chunk (`application/octet-stream`, at most `MAX_STREAM_CHUNK_BYTES`) of one file: `200`.
//! - `POST /v1/repos/uploads/{upload_id}/complete` checks every file is complete and answers `202`;
//!   a background task materializes the checkout, imports it and, with `sync_deps`, runs
//!   `install_packages` `sync` when a root manifest / lockfile was uploaded.
//! - `DELETE /v1/repos/uploads/{upload_id}` aborts the session: `200`.
//! - `GET /v1/blobs/status` (`Read`) reports the active blob store.
//! - `POST /v1/blobs/gc` (`Admin` on `*`) collects unreferenced blobs older than a grace period
//!   ([`crate::blob_store::gc`]); `{"dry_run": true}` only reports.

use super::deps::INSTALL_PACKAGES_TOOL;
use super::{
    RegisterRepoRequest, RestBackend, RestError, RestResult, authorize, canonical_repo_root,
    ensure_unique_repo_id, import_running, validate_repo_id,
};
use crate::AppState;
use crate::auth::{AgentClaims, Role};
use crate::blob_store::gc::{
    DEFAULT_GC_GRACE_SECS, GatedBlobStore, GcOptions, child_dirs, collect_garbage,
    manifest_references,
};
use crate::blob_store::{AnyBlobStore, DEFAULT_STREAM_CHUNK_BYTES, MAX_STREAM_CHUNK_BYTES};
use crate::folder_upload::stream::{
    NewStreamSession, STREAM_MAX_FILE_BYTES, STREAM_MAX_FILES, STREAM_MAX_TOTAL_BYTES, StreamChunk,
    StreamUploadError, StreamUploadSession, abort_stream_session, append_stream_chunk,
    create_stream_session, ensure_stream_session_complete, finalize_stream_session,
    load_stream_session, load_stream_session_header, stream_session_references,
    stream_staging_root,
};
use crate::git_clone::{CHECKOUTS_DIR, checkout_dir, discard_checkout};
use crate::repo_backend::{ImportPhase, ImportRunning, ImportSummary, ImportTicket};
use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use sace_sgp::deps::DEPS_FILES;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::PathBuf;

/// Body of `POST /v1/repos/uploads`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateStreamUploadRequest {
    pub repo_id: String,
    #[serde(default)]
    pub auto_sync_interval_seconds: Option<u64>,
    /// `git init` + commit the materialized checkout (default `true`).
    #[serde(default)]
    pub init_git: Option<bool>,
    /// After a successful import, run `install_packages` `sync` when a root manifest or lockfile
    /// was uploaded (default `false`: package managers run arbitrary install scripts).
    #[serde(default)]
    pub sync_deps: Option<bool>,
}

/// `201 Created` body of `POST /v1/repos/uploads`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CreateStreamUploadResponse {
    pub ok: bool,
    pub upload_id: String,
    pub repo_id: String,
    pub chunk_size_bytes: usize,
    pub max_chunk_bytes: usize,
    pub max_file_bytes: u64,
    pub max_total_bytes: u64,
    pub max_files: usize,
}

/// Query of `PUT /v1/repos/uploads/{upload_id}/files`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StreamChunkQuery {
    /// Relative path of the file inside the repo.
    pub path: String,
    /// Byte offset of this chunk; must equal the bytes received so far for `path`.
    pub offset: u64,
    /// Declared size of the whole file (identical on every chunk).
    pub total: u64,
    /// `final=true` marks the file's last chunk.
    #[serde(default, rename = "final")]
    pub final_chunk: Option<bool>,
    /// Optional SHA-256 of the whole file, verified on completion.
    #[serde(default)]
    pub sha256: Option<String>,
}

/// The server's configured blob store (local disk or S3-compatible).
fn active_blob_store(state: &AppState) -> AnyBlobStore {
    (*state.blobs).clone()
}

/// The blob store plus the server's GC gate, for windows that create blob references.
fn gated_blob_store(state: &AppState) -> GatedBlobStore {
    GatedBlobStore {
        store: active_blob_store(state),
        gate: state.blob_gc.clone(),
    }
}

fn staging_root(state: &AppState) -> PathBuf {
    stream_staging_root(&state.registry.config().data_dir)
}

fn respond(result: RestResult) -> Response {
    result.unwrap_or_else(IntoResponse::into_response)
}

/// `POST /v1/repos/uploads` (`Admin`): open a streaming upload session (`201 Created`).
pub(crate) async fn create_upload(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<CreateStreamUploadRequest>,
) -> Response {
    respond(handle_create(state, &headers, req).await)
}

async fn handle_create(
    state: AppState,
    headers: &HeaderMap,
    req: CreateStreamUploadRequest,
) -> RestResult {
    let claims = authorize(&state, headers, Role::Admin, None)?;
    validate_repo_id(&req.repo_id)?;
    if req.repo_id.len() > 64 {
        return Err(RestError::bad_request(
            "repo_id must be at most 64 characters",
        ));
    }
    if !claims.can_access(&req.repo_id, Role::Admin) {
        return Err(RestError::forbidden(format!(
            "token is not allowed to register repo `{}`",
            req.repo_id
        )));
    }
    if req
        .auto_sync_interval_seconds
        .is_some_and(|seconds| !(1..=86_400).contains(&seconds))
    {
        return Err(RestError::bad_request(
            "auto_sync_interval_seconds must be between 1 and 86400",
        ));
    }
    ensure_unique_repo_id(&state, &req.repo_id)?;
    if state.imports.is_running(&req.repo_id) {
        return Err(import_running(&req.repo_id));
    }
    active_blob_store(&state)
        .ensure_ready()
        .await
        .map_err(|error| RestError::unavailable(format!("blob store is not ready: {error}")))?;
    let request = NewStreamSession {
        repo_id: req.repo_id,
        init_git: req.init_git.unwrap_or(true),
        auto_sync_interval_seconds: req.auto_sync_interval_seconds,
        sync_deps: req.sync_deps.unwrap_or(false),
    };
    let session = create_stream_session(&staging_root(&state), request, state.clock.now_ms())
        .await
        .map_err(|error| stream_error(&error))?;
    let body = CreateStreamUploadResponse {
        ok: true,
        upload_id: session.upload_id,
        repo_id: session.repo_id,
        chunk_size_bytes: DEFAULT_STREAM_CHUNK_BYTES,
        max_chunk_bytes: MAX_STREAM_CHUNK_BYTES,
        max_file_bytes: STREAM_MAX_FILE_BYTES,
        max_total_bytes: STREAM_MAX_TOTAL_BYTES,
        max_files: STREAM_MAX_FILES,
    };
    Ok((StatusCode::CREATED, Json(body)).into_response())
}

/// `Admin` caller whose ACL covers the session's repo, plus the session header.
async fn authorize_session(
    state: &AppState,
    headers: &HeaderMap,
    upload_id: &str,
) -> Result<(AgentClaims, StreamUploadSession), RestError> {
    let claims = authorize(state, headers, Role::Admin, None)?;
    let session = load_stream_session_header(&staging_root(state), upload_id)
        .await
        .map_err(|error| stream_error(&error))?;
    if !claims.can_access(&session.repo_id, Role::Admin) {
        return Err(RestError::forbidden(format!(
            "token is not allowed to register repo `{}`",
            session.repo_id
        )));
    }
    Ok((claims, session))
}

/// `PUT /v1/repos/uploads/{upload_id}/files?path=&offset=&total=&final=&sha256=` (`Admin`):
/// append one raw chunk (`200 { ok, upload_id, file }`).
pub(crate) async fn put_file_chunk(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(upload_id): Path<String>,
    Query(query): Query<StreamChunkQuery>,
    body: Bytes,
) -> Response {
    respond(handle_chunk(state, &headers, upload_id, query, body).await)
}

async fn handle_chunk(
    state: AppState,
    headers: &HeaderMap,
    upload_id: String,
    query: StreamChunkQuery,
    body: Bytes,
) -> RestResult {
    authorize_session(&state, headers, &upload_id).await?;
    if body.len() > MAX_STREAM_CHUNK_BYTES {
        return Err(RestError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
            format!(
                "chunk is {} bytes (limit: {MAX_STREAM_CHUNK_BYTES})",
                body.len()
            ),
        ));
    }
    let staging_root = staging_root(&state);
    let blobs = gated_blob_store(&state);
    let now_ms = state.clock.now_ms();
    let session_id = upload_id.clone();
    // A spawned task finishes the chunk (and any blob upload) even if the client disconnects.
    let task = tokio::spawn(async move {
        let chunk = StreamChunk {
            path: &query.path,
            offset: query.offset,
            total: query.total,
            final_chunk: query.final_chunk.unwrap_or(false),
            sha256: query.sha256.as_deref(),
            bytes: &body,
        };
        append_stream_chunk(&staging_root, &blobs, &session_id, chunk, now_ms).await
    });
    let file = task
        .await
        .map_err(|_| RestError::internal("upload chunk task stopped"))?
        .map_err(|error| stream_error(&error))?;
    let body = json!({ "ok": true, "upload_id": upload_id, "file": file });
    Ok((StatusCode::OK, Json(body)).into_response())
}

/// `POST /v1/repos/uploads/{upload_id}/complete` (`Admin`): every file must be complete; answers
/// `202 Accepted` and materializes + imports the checkout in the background (progress at
/// `GET /v1/repos/{repo}/import-status`).
pub(crate) async fn complete_upload(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(upload_id): Path<String>,
) -> Response {
    respond(handle_complete(state, &headers, upload_id).await)
}

async fn handle_complete(state: AppState, headers: &HeaderMap, upload_id: String) -> RestResult {
    let (claims, header) = authorize_session(&state, headers, &upload_id).await?;
    ensure_unique_repo_id(&state, &header.repo_id)?;
    // Fail fast instead of queueing behind a running completion's materialization.
    if state.imports.is_running(&header.repo_id) {
        return Err(import_running(&header.repo_id));
    }
    let staging_root = staging_root(&state);
    let session = load_stream_session(&staging_root, &upload_id)
        .await
        .map_err(|error| stream_error(&error))?;
    ensure_stream_session_complete(&session).map_err(|error| stream_error(&error))?;
    let ticket = state
        .imports
        .begin(&header.repo_id)
        .map_err(|ImportRunning| import_running(&header.repo_id))?;
    let file_count = session.files.len();
    let total_bytes = session
        .files
        .values()
        .fold(0_u64, |sum, file| sum.saturating_add(file.expected_size));
    let sync_deps = header.sync_deps
        && session
            .files
            .keys()
            .any(|path| DEPS_FILES.contains(&path.as_str()));
    drop(session);
    let job = CompleteJob {
        state,
        claims,
        upload_id: upload_id.clone(),
        repo_id: header.repo_id.clone(),
        auto_sync_secs: header.auto_sync_interval_seconds,
        sync_deps,
        staging_root,
    };
    drop(tokio::spawn(run_complete_job(job, ticket)));
    let body = json!({
        "ok": true,
        "upload_id": upload_id,
        "repo_id": header.repo_id,
        "file_count": file_count,
        "total_bytes": total_bytes,
        "import_started": true,
        "sync_deps": sync_deps,
    });
    Ok((StatusCode::ACCEPTED, Json(body)).into_response())
}

/// Everything the background completion task owns.
#[derive(Debug)]
struct CompleteJob {
    state: AppState,
    claims: AgentClaims,
    upload_id: String,
    repo_id: String,
    auto_sync_secs: Option<u64>,
    sync_deps: bool,
    staging_root: PathBuf,
}

/// Materialize, import, record the outcome on `ticket`, then best-effort sync dependencies.
async fn run_complete_job(job: CompleteJob, ticket: ImportTicket) {
    match import_completed_session(&job, &ticket).await {
        Ok(summary) => {
            ticket.finish(Ok(summary));
            if job.sync_deps {
                sync_dependencies(&job).await;
            }
        }
        Err(message) => ticket.finish(Err(message)),
    }
}

async fn import_completed_session(
    job: &CompleteJob,
    ticket: &ImportTicket,
) -> Result<ImportSummary, String> {
    let data_dir = &job.state.registry.config().data_dir;
    let checkout = std::path::absolute(checkout_dir(data_dir, &job.repo_id))
        .map_err(|error| format!("cannot resolve checkout path: {error}"))?;
    let blobs = gated_blob_store(&job.state);
    finalize_stream_session(&job.staging_root, &blobs, &job.upload_id, &checkout)
        .await
        .map_err(|error| error.to_string())?;
    let repo_root = canonical_repo_root(&checkout).map_err(|error| {
        discard_checkout(&checkout);
        error.message
    })?;
    let request = RegisterRepoRequest {
        repo_id: job.repo_id.clone(),
        db_path: None,
        repo_root: Some(repo_root),
        auto_sync_secs: job.auto_sync_secs,
        adapters: Vec::new(),
        default_text_fallback: None,
        import: true,
        async_import: true,
        git_url: None,
        git_token: None,
    };
    ticket.set_phase(ImportPhase::Importing);
    let state = job.state.clone();
    let agent_id = job.claims.agent_id.clone();
    let result =
        match tokio::task::spawn_blocking(move || state.import_repo(&request, &agent_id)).await {
            Ok(result) => result.map_err(|error| error.message),
            Err(error) => Err(format!("import task stopped: {error}")),
        };
    if result.is_err() {
        discard_checkout(&checkout);
    }
    result
}

/// Best-effort `install_packages` `{"action":"sync"}` on the freshly imported repo.
async fn sync_dependencies(job: &CompleteJob) {
    let state = job.state.clone();
    let repo_id = job.repo_id.clone();
    let claims = job.claims.clone();
    let outcome = tokio::task::spawn_blocking(move || {
        let params: Value = json!({ "action": "sync" });
        state.call_tool(&repo_id, &claims, INSTALL_PACKAGES_TOOL, &params)
    })
    .await;
    let failure = match outcome {
        Ok(Ok(_)) => return,
        Ok(Err(error)) => error.message,
        Err(error) => format!("task stopped: {error}"),
    };
    eprintln!(
        "sace-server: dependency sync after streamed upload of `{}` failed: {failure}",
        job.repo_id
    );
}

/// `DELETE /v1/repos/uploads/{upload_id}` (`Admin`): abort the session and delete its parts.
pub(crate) async fn abort_upload(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(upload_id): Path<String>,
) -> Response {
    respond(handle_abort(state, &headers, upload_id).await)
}

async fn handle_abort(state: AppState, headers: &HeaderMap, upload_id: String) -> RestResult {
    authorize_session(&state, headers, &upload_id).await?;
    let cancelled = abort_stream_session(&staging_root(&state), &upload_id)
        .await
        .map_err(|error| stream_error(&error))?;
    let body = json!({ "ok": true, "cancelled": cancelled, "upload_id": upload_id });
    Ok((StatusCode::OK, Json(body)).into_response())
}

/// `GET /v1/blobs/status` (`Read`): the active blob store (`BlobStoreStatus`, never credentials).
pub(crate) async fn blob_status(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(error) = authorize(&state, &headers, Role::Read, None) {
        return error.into_response();
    }
    let status = active_blob_store(&state).status().await;
    (StatusCode::OK, Json(status)).into_response()
}

/// Body of `POST /v1/blobs/gc` (every field optional).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BlobGcRequest {
    /// Report what would be deleted without deleting anything (default `false`).
    #[serde(default)]
    pub dry_run: bool,
    /// Keep unreferenced blobs younger than this (default [`DEFAULT_GC_GRACE_SECS`]).
    #[serde(default)]
    pub grace_secs: Option<u64>,
}

/// `POST /v1/blobs/gc` (`Admin` with a `*` grant: the store is shared by every repo): delete
/// every stored blob that no checkout manifest or staged upload record references and that is
/// older than the grace period. Runs under the GC gate's exclusive side, so it waits for (and
/// then holds off) uploads creating blob references. Fails closed on any unreadable reference.
pub(crate) async fn collect_blob_garbage(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Option<Json<BlobGcRequest>>,
) -> Response {
    let request = body.map(|Json(request)| request).unwrap_or_default();
    respond(handle_blob_gc(state, &headers, request).await)
}

async fn handle_blob_gc(state: AppState, headers: &HeaderMap, req: BlobGcRequest) -> RestResult {
    let claims = authorize(&state, headers, Role::Admin, None)?;
    if !claims
        .repos
        .iter()
        .any(|repo| repo == crate::auth::ALL_REPOS)
    {
        return Err(RestError::forbidden(
            "blob GC requires a token granted on every repo (`*`)",
        ));
    }
    let options = GcOptions {
        now_unix_secs: state.clock.now_ms() / 1000,
        grace_secs: req.grace_secs.unwrap_or(DEFAULT_GC_GRACE_SECS),
        dry_run: req.dry_run,
    };
    let exclusive = state.blob_gc.exclusive().await;
    let data_dir = state.registry.config().data_dir.clone();
    let gc_error = |message: String| RestError::internal(format!("blob GC aborted: {message}"));
    // Uploaded checkouts live under `<data_dir>/checkouts`; registered repos elsewhere may hold a
    // manifest too.
    let mut roots: BTreeSet<PathBuf> = child_dirs(&data_dir.join(CHECKOUTS_DIR))
        .await
        .map_err(|error| gc_error(error.to_string()))?
        .into_iter()
        .collect();
    roots.extend(
        state
            .registry
            .list()
            .into_iter()
            .filter_map(|entry| entry.repo_root),
    );
    let roots: Vec<PathBuf> = roots.into_iter().collect();
    let mut live = manifest_references(&roots)
        .await
        .map_err(|error| gc_error(error.to_string()))?;
    live.extend(
        stream_session_references(&staging_root(&state))
            .await
            .map_err(|error| gc_error(error.to_string()))?,
    );
    let report = collect_garbage(&state.blobs, &exclusive, &live, options)
        .await
        .map_err(|error| gc_error(error.to_string()))?;
    drop(exclusive);
    Ok((StatusCode::OK, Json(json!({ "ok": true, "gc": report }))).into_response())
}

fn stream_error(error: &StreamUploadError) -> RestError {
    let message = error.to_string();
    match error {
        StreamUploadError::InvalidUploadId(_)
        | StreamUploadError::InvalidPath(_)
        | StreamUploadError::ReservedPath(_)
        | StreamUploadError::DuplicatePath(_)
        | StreamUploadError::InvalidChecksum(_)
        | StreamUploadError::EmptyUpload
        | StreamUploadError::SizeOverflow { .. }
        | StreamUploadError::SizeMismatch { .. } => RestError::bad_request(message),
        StreamUploadError::FileTooLarge { .. }
        | StreamUploadError::TooManyFiles(_)
        | StreamUploadError::TotalTooLarge(_) => {
            RestError::new(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large", message)
        }
        StreamUploadError::SessionNotFound(_) => {
            RestError::new(StatusCode::NOT_FOUND, "upload_session_not_found", message)
        }
        StreamUploadError::OffsetMismatch { expected, .. } => {
            let mut detail = serde_json::Map::new();
            detail.insert("expected_offset".to_owned(), json!(expected));
            RestError::conflict(message).with_detail(detail)
        }
        StreamUploadError::IncompleteFile { .. }
        | StreamUploadError::TotalChanged { .. }
        | StreamUploadError::AlreadyComplete(_)
        | StreamUploadError::DestinationExists(_) => RestError::conflict(message),
        StreamUploadError::ChecksumMismatch { .. } => RestError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "checksum_mismatch",
            message,
        ),
        StreamUploadError::Blob(_) => {
            RestError::new(StatusCode::BAD_GATEWAY, "blob_store_error", message)
        }
        StreamUploadError::Io(_) | StreamUploadError::GitInit(_) => RestError::internal(message),
    }
}

#[cfg(test)]
mod tests {
    use axum::extract::Query;
    use axum::http::{StatusCode, Uri};

    use super::{CreateStreamUploadRequest, StreamChunkQuery, stream_error};
    use crate::folder_upload::stream::StreamUploadError;

    fn query(uri: &str) -> Result<StreamChunkQuery, String> {
        let uri: Uri = uri.parse().map_err(|error| format!("{error}"))?;
        Query::<StreamChunkQuery>::try_from_uri(&uri)
            .map(|Query(query)| query)
            .map_err(|error| error.to_string())
    }

    /// The five handlers satisfy axum's `Handler` bound on the real `AppState` router, with the
    /// per-route body limit the chunk `PUT` needs (axum's default is ~2 MiB).
    #[test]
    fn handlers_mount_on_the_app_router() {
        use axum::Router;
        use axum::extract::DefaultBodyLimit;
        use axum::routing::{delete, get, post, put};

        let _router: Router<crate::AppState> = Router::new()
            .route("/v1/repos/uploads", post(super::create_upload))
            .route(
                "/v1/repos/uploads/{upload_id}/files",
                put(super::put_file_chunk).layer(DefaultBodyLimit::max(
                    crate::blob_store::MAX_STREAM_CHUNK_BYTES + 64 * 1024,
                )),
            )
            .route(
                "/v1/repos/uploads/{upload_id}/complete",
                post(super::complete_upload),
            )
            .route("/v1/repos/uploads/{upload_id}", delete(super::abort_upload))
            .route("/v1/blobs/status", get(super::blob_status))
            .route("/v1/blobs/gc", post(super::collect_blob_garbage));
    }

    #[test]
    fn parses_chunk_query_with_final_keyword() -> Result<(), String> {
        let parsed = query(
            "/v1/repos/uploads/0123abcd/files?path=assets%2Flogo.png&offset=5242880&total=6000000&final=true&sha256=AB",
        )?;
        assert_eq!(
            parsed,
            StreamChunkQuery {
                path: "assets/logo.png".to_owned(),
                offset: 5_242_880,
                total: 6_000_000,
                final_chunk: Some(true),
                sha256: Some("AB".to_owned()),
            }
        );
        let minimal = query("/x?path=a.txt&offset=0&total=0")?;
        assert_eq!(minimal.final_chunk, None);
        assert_eq!(minimal.sha256, None);
        assert!(query("/x?path=a.txt&offset=-1&total=0").is_err());
        assert!(query("/x?path=a.txt&offset=0").is_err());
        assert!(query("/x?path=a.txt&offset=0&total=1&extra=1").is_err());
        Ok(())
    }

    #[test]
    fn create_request_defaults_and_rejects_unknown_fields() -> Result<(), serde_json::Error> {
        let minimal: CreateStreamUploadRequest = serde_json::from_str(r#"{"repo_id":"sample"}"#)?;
        assert_eq!(minimal.init_git, None);
        assert_eq!(minimal.sync_deps, None);
        assert_eq!(minimal.auto_sync_interval_seconds, None);
        assert!(
            serde_json::from_str::<CreateStreamUploadRequest>(r#"{"repo_id":"sample","files":[]}"#)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn maps_stream_errors_to_http_statuses() {
        let path = || "a.bin".to_owned();
        for (error, expected) in [
            (
                StreamUploadError::InvalidPath(path()),
                StatusCode::BAD_REQUEST,
            ),
            (
                StreamUploadError::ReservedPath(path()),
                StatusCode::BAD_REQUEST,
            ),
            (StreamUploadError::EmptyUpload, StatusCode::BAD_REQUEST),
            (
                StreamUploadError::FileTooLarge {
                    path: path(),
                    bytes: 1,
                },
                StatusCode::PAYLOAD_TOO_LARGE,
            ),
            (
                StreamUploadError::TotalTooLarge(1),
                StatusCode::PAYLOAD_TOO_LARGE,
            ),
            (
                StreamUploadError::SessionNotFound("0123abcd".to_owned()),
                StatusCode::NOT_FOUND,
            ),
            (
                StreamUploadError::OffsetMismatch {
                    path: path(),
                    expected: 4,
                    received: 0,
                },
                StatusCode::CONFLICT,
            ),
            (
                StreamUploadError::IncompleteFile {
                    path: path(),
                    received: 1,
                    expected: 2,
                },
                StatusCode::CONFLICT,
            ),
            (
                StreamUploadError::ChecksumMismatch {
                    path: path(),
                    expected: "a".to_owned(),
                    actual: "b".to_owned(),
                },
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                StreamUploadError::Blob("down".to_owned()),
                StatusCode::BAD_GATEWAY,
            ),
            (
                StreamUploadError::Io("disk".to_owned()),
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
        ] {
            assert_eq!(stream_error(&error).status, expected, "{error}");
        }
        let conflict = stream_error(&StreamUploadError::OffsetMismatch {
            path: path(),
            expected: 4,
            received: 0,
        });
        assert_eq!(
            conflict
                .detail
                .as_ref()
                .and_then(|detail| detail.get("expected_offset"))
                .and_then(serde_json::Value::as_u64),
            Some(4)
        );
    }
}
