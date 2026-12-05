//! VM-local `run_tests` delta bundles: ship ONLY the `O(k)` changed / added / deleted projected
//! files between two snapshots (or a tx base and its staged overlay) to a VM, and apply them there
//! safely (`GET /v1/repos/{repo}/snapshots/{target}/delta?base={base}`,
//! `GET /v1/repos/{repo}/tx/{tx_id}/delta`).

use crate::AppState;
use crate::auth::{AgentClaims, AuthAgent, Role, TokenStore};
use axum::extract::{Extension, FromRef, Path as UrlPath, Query};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use sace_engine::slice::{MemberIndex, text_changed_indexed};
use sace_engine::{ContainerOps, LanguageAdapter, ObjectStore, StoreError, apply_overlay_full};
use sace_model::{ContainerId, SymbolId, SymbolVersion, sha256_hex};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io::{ErrorKind, Write as _};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

/// One projected file in a delta bundle shipped to a VM for local test execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeltaFile {
    /// Repo-relative path (`/`-separated, never absolute, never containing `..`).
    pub path: String,
    /// Lowercase hex SHA-256 of `content`'s UTF-8 bytes.
    pub sha256: String,
    /// Full projected file text.
    pub content: String,
}

/// Minimal `O(k)` delta payload for a transaction or snapshot pair.
///
/// `files_written` and `files_deleted` are sorted by path and disjoint; `etag` is the SHA-256 of
/// every other field (see [`DeltaBundle::compute_etag`]) and doubles as the HTTP `ETag`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeltaBundle {
    pub base_snapshot_id: String,
    pub target_snapshot_id: String,
    pub files_written: Vec<DeltaFile>,
    pub files_deleted: Vec<String>,
    pub etag: String,
}

/// Mount VM delta bundle routes.
///
/// Empty until `AppState` can resolve a [`DeltaBackend`] (repo stores + adapters in `registry`,
/// staged txs in `tx_store`; authentication already comes from `auth::AuthAgent`);
/// `build_router` then merges [`routes_with`]. Mounting it earlier would answer every request
/// with a 500.
pub fn routes() -> Router<AppState> {
    Router::new()
}

impl DeltaBundle {
    /// Build a bundle and stamp its `etag`.
    pub fn new(
        base_snapshot_id: impl Into<String>,
        target_snapshot_id: impl Into<String>,
        files_written: Vec<DeltaFile>,
        files_deleted: Vec<String>,
    ) -> Self {
        let mut bundle = Self {
            base_snapshot_id: base_snapshot_id.into(),
            target_snapshot_id: target_snapshot_id.into(),
            files_written,
            files_deleted,
            etag: String::new(),
        };
        bundle.etag = bundle.compute_etag();
        bundle
    }

    /// SHA-256 over a length-prefixed canonical encoding of every field except `etag` (file
    /// contents are covered through their `sha256`, which `apply_delta_to_dir` re-verifies).
    pub fn compute_etag(&self) -> String {
        fn field(buf: &mut String, value: &str) {
            buf.push_str(&value.len().to_string());
            buf.push(':');
            buf.push_str(value);
        }
        let mut buf = String::from("sace-delta-v1\n");
        field(&mut buf, &self.base_snapshot_id);
        field(&mut buf, &self.target_snapshot_id);
        for f in &self.files_written {
            buf.push('W');
            field(&mut buf, &f.path);
            field(&mut buf, &f.sha256);
        }
        for path in &self.files_deleted {
            buf.push('D');
            field(&mut buf, path);
        }
        sha256_hex(buf.as_bytes())
    }

    /// No file to write or delete.
    pub fn is_empty(&self) -> bool {
        self.files_written.is_empty() && self.files_deleted.is_empty()
    }
}

/// What [`apply_delta_to_dir`] did to the VM-side directory.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplyDeltaReport {
    pub etag: String,
    pub files_written: usize,
    pub files_deleted: usize,
    /// `files_deleted` entries that were already absent (re-applying a bundle is idempotent).
    pub files_already_absent: usize,
    pub bytes_written: u64,
}

/// Failure computing, serving or applying a delta bundle.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DeltaError {
    #[error("forbidden: {0}")]
    Forbidden(String),
    #[error("bad request: {0}")]
    BadRequest(String),
    #[error("repository not found: {0}")]
    RepoNotFound(String),
    #[error("snapshot not found: {0}")]
    SnapshotNotFound(String),
    #[error("transaction not found: {0}")]
    TxNotFound(String),
    #[error("store error: {0}")]
    Store(String),
    #[error("projection of container `{container}` failed: {message}")]
    Projection { container: String, message: String },
    #[error("unsafe delta path `{path}`: {reason}")]
    UnsafePath { path: String, reason: String },
    #[error("delta path `{0}` is listed more than once")]
    DuplicatePath(String),
    #[error("sha256 mismatch for `{path}`: expected {expected}, got {actual}")]
    DigestMismatch {
        path: String,
        expected: String,
        actual: String,
    },
    #[error("bundle etag mismatch: bundle says {expected}, content hashes to {actual}")]
    EtagMismatch { expected: String, actual: String },
    #[error("i/o error on `{path}`: {message}")]
    Io { path: String, message: String },
    #[error("internal error: {0}")]
    Internal(String),
}

impl From<StoreError> for DeltaError {
    fn from(e: StoreError) -> Self {
        match e {
            StoreError::SnapshotNotFound(id) => Self::SnapshotNotFound(id),
            other => Self::Store(other.to_string()),
        }
    }
}

impl DeltaError {
    /// HTTP status this error maps to.
    pub fn status(&self) -> StatusCode {
        match self {
            Self::Forbidden(_) => StatusCode::FORBIDDEN,
            Self::BadRequest(_)
            | Self::UnsafePath { .. }
            | Self::DuplicatePath(_)
            | Self::DigestMismatch { .. }
            | Self::EtagMismatch { .. } => StatusCode::BAD_REQUEST,
            Self::RepoNotFound(_) | Self::SnapshotNotFound(_) | Self::TxNotFound(_) => {
                StatusCode::NOT_FOUND
            }
            Self::Store(_) | Self::Projection { .. } | Self::Io { .. } | Self::Internal(_) => {
                StatusCode::INTERNAL_SERVER_ERROR
            }
        }
    }

    /// Stable machine-readable error code.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Forbidden(_) => "forbidden",
            Self::BadRequest(_) => "bad_request",
            Self::RepoNotFound(_) => "repo_not_found",
            Self::SnapshotNotFound(_) => "snapshot_not_found",
            Self::TxNotFound(_) => "tx_not_found",
            Self::Store(_) => "store_error",
            Self::Projection { .. } => "projection_failed",
            Self::UnsafePath { .. } => "unsafe_path",
            Self::DuplicatePath(_) => "duplicate_path",
            Self::DigestMismatch { .. } => "digest_mismatch",
            Self::EtagMismatch { .. } => "etag_mismatch",
            Self::Io { .. } => "io_error",
            Self::Internal(_) => "internal",
        }
    }
}

impl IntoResponse for DeltaError {
    fn into_response(self) -> Response {
        let status = self.status();
        let body = serde_json::json!({
            "ok": false,
            "error": { "code": self.code(), "message": self.to_string() },
        });
        (status, Json(body)).into_response()
    }
}

/// Delta between two committed snapshots: ONLY the files whose projected text differs.
///
/// `O(k)`: when the store bounds the changed containers from its delta chain
/// (`ObjectStore::changed_containers_between`), only those `k` containers (plus their dependency
/// closure) are loaded, re-checked with `text_changed_indexed` (the bound is a superset) and
/// projected; otherwise both snapshots are diffed in full.
pub fn compute_snapshot_delta(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    base_snapshot_id: &str,
    target_snapshot_id: &str,
) -> Result<DeltaBundle, DeltaError> {
    for id in [base_snapshot_id, target_snapshot_id] {
        if !store.has_snapshot(id) {
            return Err(DeltaError::SnapshotNotFound(id.to_string()));
        }
    }
    if base_snapshot_id == target_snapshot_id {
        return Ok(DeltaBundle::new(
            base_snapshot_id,
            target_snapshot_id,
            Vec::new(),
            Vec::new(),
        ));
    }
    let candidates = store.changed_containers_between(base_snapshot_id, target_snapshot_id)?;
    let (base, target) = match &candidates {
        Some(c) => (
            store.get_closure_snapshot(base_snapshot_id, c)?,
            store.get_closure_snapshot(target_snapshot_id, c)?,
        ),
        None => (
            store.get_snapshot(base_snapshot_id)?,
            store.get_snapshot(target_snapshot_id)?,
        ),
    };
    let base_idx = MemberIndex::new(&base);
    let target_idx = MemberIndex::new(&target);
    let changed = text_changed_indexed(&base_idx, &target_idx, candidates.as_ref());
    let (written, deleted) = diff_projections(adapter, &base_idx, &target_idx, &changed)?;
    Ok(DeltaBundle::new(
        base_snapshot_id,
        target_snapshot_id,
        written,
        deleted,
    ))
}

/// Delta between an open transaction's base snapshot and its staged overlay: ONLY the files of
/// containers the tx touches (staged symbols at both their base and staged container, created /
/// updated / deleted containers) or whose rendered references it changes (containers of the
/// base-snapshot callers of every staged symbol and of every member of a touched container),
/// built on the `O(k)` closure of those containers.
///
/// `target_snapshot_id` is `tx-overlay:<id>`, the content id of the staged closure overlay (equal
/// staged states yield equal ids, hence equal `etag`s).
pub fn compute_tx_delta(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    tx_base_snapshot_id: &str,
    staged_writes: &BTreeMap<SymbolId, SymbolVersion>,
    staged_containers: ContainerOps<'_>,
) -> Result<DeltaBundle, DeltaError> {
    if !store.has_snapshot(tx_base_snapshot_id) {
        return Err(DeltaError::SnapshotNotFound(
            tx_base_snapshot_id.to_string(),
        ));
    }
    let op_touched = staged_containers.touched();
    let mut seeds: BTreeSet<ContainerId> = op_touched.clone();
    seeds.extend(staged_writes.values().map(|sv| sv.container_id.clone()));
    let written_ids: BTreeSet<SymbolId> = staged_writes.keys().cloned().collect();
    for sv in store
        .get_symbols_in_snapshot(tx_base_snapshot_id, &written_ids)?
        .values()
    {
        seeds.insert(sv.container_id.clone());
    }
    // A projection also renders what its members reference elsewhere (name, namespace,
    // liveness, container path), so containers calling a staged symbol, or any member of a
    // created / updated / deleted container, can change text without being written. Seed their
    // containers too (the same caller closure the staged `run_tests` delta projects).
    let mut referenced = written_ids;
    for ctr in store
        .get_containers_in_snapshot(tx_base_snapshot_id, &op_touched)?
        .values()
    {
        referenced.extend(ctr.members.iter().cloned());
    }
    let mut callers: BTreeSet<SymbolId> = BTreeSet::new();
    for sid in &referenced {
        callers.extend(store.reverse_callers_in_snapshot(tx_base_snapshot_id, sid)?);
    }
    for sv in store
        .get_symbols_in_snapshot(tx_base_snapshot_id, &callers)?
        .values()
    {
        seeds.insert(sv.container_id.clone());
    }
    if seeds.is_empty() {
        return Ok(DeltaBundle::new(
            tx_base_snapshot_id,
            tx_base_snapshot_id,
            Vec::new(),
            Vec::new(),
        ));
    }
    let base = store.get_closure_snapshot(tx_base_snapshot_id, &seeds)?;
    let overlay = apply_overlay_full(
        &base,
        staged_writes,
        &BTreeMap::new(),
        staged_containers,
        &BTreeSet::new(),
        0,
        None,
    );
    let base_idx = MemberIndex::new(&base);
    let overlay_idx = MemberIndex::new(&overlay);
    let changed = text_changed_indexed(&base_idx, &overlay_idx, Some(&seeds));
    let (written, deleted) = diff_projections(adapter, &base_idx, &overlay_idx, &changed)?;
    Ok(DeltaBundle::new(
        tx_base_snapshot_id,
        format!("tx-overlay:{}", overlay.snapshot_id),
        written,
        deleted,
    ))
}

/// Project `changed` on both sides: a target file is written unless its text is identical at
/// base; a base file is deleted only when no target file of the same path exists (so a moved
/// container's old path survives when another container now writes it, and no path is ever both
/// written and deleted).
fn diff_projections(
    adapter: &dyn LanguageAdapter,
    base: &MemberIndex<'_>,
    target: &MemberIndex<'_>,
    changed: &BTreeSet<ContainerId>,
) -> Result<(Vec<DeltaFile>, Vec<String>), DeltaError> {
    let mut old: BTreeMap<String, String> = BTreeMap::new();
    let mut new: BTreeMap<String, String> = BTreeMap::new();
    for cid in changed {
        project_files(adapter, base, cid, &mut old)?;
        project_files(adapter, target, cid, &mut new)?;
    }
    let deleted: Vec<String> = old
        .keys()
        .filter(|path| !new.contains_key(*path))
        .cloned()
        .collect();
    let written: Vec<DeltaFile> = new
        .into_iter()
        .filter(|(path, content)| old.get(path) != Some(content))
        .map(|(path, content)| DeltaFile {
            sha256: sha256_hex(content.as_bytes()),
            path,
            content,
        })
        .collect();
    Ok((written, deleted))
}

/// Add `cid`'s projected files to `out` (nothing when `cid` is absent from `index`).
fn project_files(
    adapter: &dyn LanguageAdapter,
    index: &MemberIndex<'_>,
    cid: &ContainerId,
    out: &mut BTreeMap<String, String>,
) -> Result<(), DeltaError> {
    if !index.snapshot.containers.contains_key(cid) {
        return Ok(());
    }
    let projected = index
        .project(adapter, cid)
        .map_err(|message| DeltaError::Projection {
            container: cid.clone(),
            message,
        })?;
    out.extend(projected.files);
    Ok(())
}

/// Safe VM-side applicator.
///
/// Validates EVERYTHING before touching disk: the `etag`, every path (relative, no `..` / `.` /
/// absolute / backslash / NUL components, listed once), every `sha256`, and that no existing
/// ancestor directory is a symlink (writing through one would mutate the base checkout). Then it
/// removes `files_deleted` (missing ones are counted, not errors) and writes each file as a fresh
/// inode: a same-directory temp file renamed over the destination, so a hard-linked or symlinked
/// base file is unlinked and never mutated. Each written file is read back and re-verified.
pub fn apply_delta_to_dir(
    bundle: &DeltaBundle,
    target_dir: &Path,
) -> Result<ApplyDeltaReport, DeltaError> {
    let actual = bundle.compute_etag();
    if actual != bundle.etag {
        return Err(DeltaError::EtagMismatch {
            expected: bundle.etag.clone(),
            actual,
        });
    }
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let mut writes: Vec<(&DeltaFile, PathBuf)> = Vec::with_capacity(bundle.files_written.len());
    for file in &bundle.files_written {
        let rel = validate_relative_path(&file.path)?;
        if !seen.insert(file.path.as_str()) {
            return Err(DeltaError::DuplicatePath(file.path.clone()));
        }
        let digest = sha256_hex(file.content.as_bytes());
        if digest != file.sha256 {
            return Err(DeltaError::DigestMismatch {
                path: file.path.clone(),
                expected: file.sha256.clone(),
                actual: digest,
            });
        }
        ensure_no_symlink_ancestor(target_dir, &rel, &file.path)?;
        writes.push((file, target_dir.join(rel)));
    }
    let mut deletes: Vec<(&str, PathBuf)> = Vec::with_capacity(bundle.files_deleted.len());
    for path in &bundle.files_deleted {
        let rel = validate_relative_path(path)?;
        if !seen.insert(path.as_str()) {
            return Err(DeltaError::DuplicatePath(path.clone()));
        }
        ensure_no_symlink_ancestor(target_dir, &rel, path)?;
        deletes.push((path.as_str(), target_dir.join(rel)));
    }

    let mut report = ApplyDeltaReport {
        etag: bundle.etag.clone(),
        ..ApplyDeltaReport::default()
    };
    for (path, abs) in &deletes {
        match fs::symlink_metadata(abs) {
            Err(e) if e.kind() == ErrorKind::NotFound => report.files_already_absent += 1,
            Err(e) => return Err(io_error(path, &e)),
            Ok(meta) if meta.is_dir() => {
                return Err(DeltaError::Io {
                    path: (*path).to_string(),
                    message: "refusing to delete a directory".to_string(),
                });
            }
            Ok(_) => {
                fs::remove_file(abs).map_err(|e| io_error(path, &e))?;
                report.files_deleted += 1;
            }
        }
    }
    for (file, abs) in &writes {
        write_file_atomically(abs, file)?;
        report.files_written += 1;
        report.bytes_written = report
            .bytes_written
            .saturating_add(u64::try_from(file.content.len()).unwrap_or(u64::MAX));
    }
    Ok(report)
}

/// Parse a bundle path into a strictly relative, `..`-free path.
fn validate_relative_path(path: &str) -> Result<PathBuf, DeltaError> {
    let unsafe_path = |reason: &str| DeltaError::UnsafePath {
        path: path.to_string(),
        reason: reason.to_string(),
    };
    if path.is_empty() {
        return Err(unsafe_path("empty path"));
    }
    if path.contains('\0') || path.contains('\\') {
        return Err(unsafe_path("NUL or backslash in path"));
    }
    let parsed = Path::new(path);
    if path.starts_with('/') || parsed.is_absolute() || parsed.has_root() {
        return Err(unsafe_path("absolute path"));
    }
    for component in parsed.components() {
        match component {
            Component::Normal(_) => {}
            Component::ParentDir => return Err(unsafe_path("parent-directory (`..`) component")),
            Component::CurDir => return Err(unsafe_path("current-directory (`.`) component")),
            Component::RootDir | Component::Prefix(_) => {
                return Err(unsafe_path("absolute path"));
            }
        }
    }
    Ok(parsed.to_path_buf())
}

/// Refuse `rel` when an EXISTING ancestor directory under `root` is a symlink or not a directory.
fn ensure_no_symlink_ancestor(root: &Path, rel: &Path, path: &str) -> Result<(), DeltaError> {
    let components: Vec<Component<'_>> = rel.components().collect();
    let mut cur = root.to_path_buf();
    for component in components.iter().take(components.len().saturating_sub(1)) {
        cur.push(component);
        match fs::symlink_metadata(&cur) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(io_error(path, &e)),
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(DeltaError::UnsafePath {
                    path: path.to_string(),
                    reason: "an ancestor directory is a symlink".to_string(),
                });
            }
            Ok(meta) if !meta.is_dir() => {
                return Err(DeltaError::UnsafePath {
                    path: path.to_string(),
                    reason: "an ancestor path is not a directory".to_string(),
                });
            }
            Ok(_) => {}
        }
    }
    Ok(())
}

/// Write `file` to `dest` as a brand-new inode (temp file + rename), then re-verify its digest.
fn write_file_atomically(dest: &Path, file: &DeltaFile) -> Result<(), DeltaError> {
    let (Some(parent), Some(name)) = (dest.parent(), dest.file_name()) else {
        return Err(DeltaError::UnsafePath {
            path: file.path.clone(),
            reason: "path has no file name".to_string(),
        });
    };
    fs::create_dir_all(parent).map_err(|e| io_error(&file.path, &e))?;
    let mut tmp_name = OsString::from(".");
    tmp_name.push(name);
    tmp_name.push(".sace-delta.tmp");
    let tmp = parent.join(tmp_name);
    match fs::remove_file(&tmp) {
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(io_error(&file.path, &e)),
        _ => {}
    }
    let staged =
        write_new_file(&tmp, file.content.as_bytes()).and_then(|()| fs::rename(&tmp, dest));
    if let Err(e) = staged {
        let _ = fs::remove_file(&tmp);
        return Err(io_error(&file.path, &e));
    }
    let on_disk = fs::read(dest).map_err(|e| io_error(&file.path, &e))?;
    let actual = sha256_hex(&on_disk);
    if actual != file.sha256 {
        return Err(DeltaError::DigestMismatch {
            path: file.path.clone(),
            expected: file.sha256.clone(),
            actual,
        });
    }
    Ok(())
}

/// Create `path` (which must not exist), write `bytes` and fsync it.
fn write_new_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    f.write_all(bytes)?;
    f.sync_all()
}

/// [`DeltaError::Io`] for bundle path `path`.
fn io_error(path: &str, e: &std::io::Error) -> DeltaError {
    DeltaError::Io {
        path: path.to_string(),
        message: e.to_string(),
    }
}

/// Server-side seam the delta routes call through: repo → store / adapter and tx → staged-state
/// resolution (authentication is `auth::AuthAgent`'s job and has already passed, together with
/// `Role::Read` on `repo_id`). The production implementation wraps `registry::RepoRegistry` and
/// `tx_store::DurableTxStore`; implementations typically delegate to [`compute_snapshot_delta`] /
/// [`compute_tx_delta`]. Called on a blocking worker thread (`spawn_blocking`), never on the
/// async executor.
pub trait DeltaBackend: Send + Sync + fmt::Debug {
    /// Snapshot delta for `repo_id`.
    fn snapshot_delta(
        &self,
        claims: &AgentClaims,
        repo_id: &str,
        base_snapshot_id: &str,
        target_snapshot_id: &str,
    ) -> Result<DeltaBundle, DeltaError>;

    /// Delta of open transaction `tx_id` in `repo_id`.
    fn tx_delta(
        &self,
        claims: &AgentClaims,
        repo_id: &str,
        tx_id: &str,
    ) -> Result<DeltaBundle, DeltaError>;
}

/// Query string of `GET /v1/repos/{repo}/snapshots/{target}/delta`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct SnapshotDeltaQuery {
    pub base: Option<String>,
}

/// `GET /v1/repos/{repo}/snapshots/{target}/delta?base={base}` (`Role::Read` + repo ACL).
async fn snapshot_delta_handler(
    auth: AuthAgent,
    Extension(backend): Extension<Arc<dyn DeltaBackend>>,
    UrlPath((repo, target)): UrlPath<(String, String)>,
    Query(query): Query<SnapshotDeltaQuery>,
    headers: HeaderMap,
) -> Response {
    if let Err(rejection) = auth.require(&repo, Role::Read) {
        return rejection.into_response();
    }
    let Some(base) = query.base.filter(|b| !b.is_empty()) else {
        return DeltaError::BadRequest("missing `base` query parameter".to_string())
            .into_response();
    };
    let AuthAgent(claims) = auth;
    let job = move || backend.snapshot_delta(&claims, &repo, &base, &target);
    bundle_response(tokio::task::spawn_blocking(job).await, &headers, true)
}

/// `GET /v1/repos/{repo}/tx/{tx_id}/delta` (`Role::Read` + repo ACL).
async fn tx_delta_handler(
    auth: AuthAgent,
    Extension(backend): Extension<Arc<dyn DeltaBackend>>,
    UrlPath((repo, tx_id)): UrlPath<(String, String)>,
    headers: HeaderMap,
) -> Response {
    if let Err(rejection) = auth.require(&repo, Role::Read) {
        return rejection.into_response();
    }
    let AuthAgent(claims) = auth;
    let job = move || backend.tx_delta(&claims, &repo, &tx_id);
    bundle_response(tokio::task::spawn_blocking(job).await, &headers, false)
}

/// JSON `DeltaBundle` with a strong `ETag` (`304 Not Modified` on a matching `If-None-Match`).
/// Snapshot deltas are content-addressed, hence `immutable`; tx deltas must be revalidated.
fn bundle_response(
    joined: Result<Result<DeltaBundle, DeltaError>, tokio::task::JoinError>,
    headers: &HeaderMap,
    immutable: bool,
) -> Response {
    let bundle = match joined {
        Ok(Ok(bundle)) => bundle,
        Ok(Err(e)) => return e.into_response(),
        Err(e) => return DeltaError::Internal(format!("delta worker failed: {e}")).into_response(),
    };
    let etag = format!("\"{}\"", bundle.etag);
    let matches = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(',')
                .map(|t| t.trim().trim_start_matches("W/"))
                .any(|t| t == "*" || t == etag)
        });
    let mut resp = if matches {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        (StatusCode::OK, Json(bundle)).into_response()
    };
    let cache = if immutable {
        "private, max-age=31536000, immutable"
    } else {
        "private, no-cache"
    };
    if let Ok(v) = HeaderValue::from_str(&etag) {
        resp.headers_mut().insert(header::ETAG, v);
    }
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    resp
}

/// Mount the authenticated delta routes over `backend` (bearer token verified by
/// `auth::AuthAgent` against the state's `TokenStore`, then `Role::Read` + repo ACL):
/// `GET /v1/repos/{repo}/snapshots/{target}/delta?base={base}` and
/// `GET /v1/repos/{repo}/tx/{tx_id}/delta`.
pub fn routes_with<S>(backend: Arc<dyn DeltaBackend>) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
    Arc<TokenStore>: FromRef<S>,
{
    Router::new()
        .route(
            "/v1/repos/{repo}/snapshots/{target}/delta",
            get(snapshot_delta_handler),
        )
        .route("/v1/repos/{repo}/tx/{tx_id}/delta", get(tx_delta_handler))
        .layer(Extension(backend))
}

#[cfg(test)]
mod tests;
