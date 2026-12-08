//! Git sync endpoints (#58): `GET /v1/repos/{repo}/git/status` and
//! `POST /v1/repos/{repo}/git/pull`, generic over [`RestBackend`] like the rest of the REST layer.

use super::{
    RestBackend, RestError, RestResult, authorize, blocking, blocking_heavy, ok_json, parse_body,
    path_error, query_error,
};
use crate::AppState;
use crate::auth::AgentClaims;
use crate::auth::Role;
use axum::body::Bytes;
use axum::extract::rejection::{PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use sace_engine::ObjectStore;
use sace_engine::StoreError;
use sace_git::GitBridgeError;
use sace_sgp::repo_config::GitBridge;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;

/// Default active SACE branch.
const DEFAULT_TARGET_REF: &str = "main";

/// Default SACE mirror ref of `origin/main`.
const DEFAULT_TRACKING_REF: &str = "origin-main";

/// Default Git remote.
const DEFAULT_REMOTE: &str = "origin";

/// Default Git branch on the remote.
const DEFAULT_BRANCH: &str = "main";

/// Longest accepted ref / remote / branch / revision name.
const MAX_NAME_LEN: usize = 255;

/// `?target_ref=main&tracking_ref=origin-main` (`GET /v1/repos/{repo}/git/status`).
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GitStatusQuery {
    /// Active SACE branch (default `main`).
    pub target_ref: Option<String>,
    /// SACE mirror of the Git remote branch (default `origin-main`).
    pub tracking_ref: Option<String>,
}

/// `GET /v1/repos/{repo}/git/status` result. `tracking_commit_id`, `last_synced_git_sha` and the
/// ancestry fields are `null` when the tracking ref (or its Git cursor) does not exist yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GitStatus {
    pub target_ref: String,
    pub target_commit_id: String,
    pub tracking_ref: String,
    pub tracking_commit_id: Option<String>,
    /// Git SHA the tracking ref was last synced from (its persisted Git cursor).
    pub last_synced_git_sha: Option<String>,
    /// Whether every tracking-ref commit is already merged into `target_ref`.
    pub tracking_is_ancestor_of_target: Option<bool>,
    /// Commits reachable from `target_ref` but not from `tracking_ref` (not yet on the remote).
    pub target_ahead_commits: Option<u64>,
}

/// `POST /v1/repos/{repo}/git/pull` body; every field is optional (an empty body means all
/// defaults): `{ "remote": "origin", "branch": "main", "tracking_ref": "origin-main",
/// "target_ref": "main", "from": null, "fetch": true }`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GitPullRequest {
    pub remote: Option<String>,
    pub branch: Option<String>,
    pub tracking_ref: Option<String>,
    pub target_ref: Option<String>,
    /// Git revision to sync from instead of the tracking ref's recorded cursor.
    pub from: Option<String>,
    pub fetch: Option<bool>,
}

/// [`GitPullRequest`] with defaults applied and every name validated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GitPullParams {
    pub remote: String,
    pub branch: String,
    pub tracking_ref: String,
    pub target_ref: String,
    pub from: Option<String>,
    pub fetch: bool,
}

impl GitPullRequest {
    /// Apply defaults (`origin`, `main`, `origin-main`, `main`, no `from`, `fetch: true`).
    ///
    /// # Errors
    ///
    /// `400` for a blank, over-long, control-character or option-like (`-x`) name, and when
    /// `tracking_ref` equals `target_ref` (the mirror must never be the active branch).
    pub fn resolve(self) -> Result<GitPullParams, RestError> {
        self.resolve_with(&GitBridge::default())
    }

    /// [`Self::resolve`] where the repo's `[bridges.git]` (#142) replaces the built-in defaults
    /// of the fields the request omits.
    pub fn resolve_with(self, bridge: &GitBridge) -> Result<GitPullParams, RestError> {
        let or = |v: &Option<String>, builtin: &str| v.clone().unwrap_or_else(|| builtin.into());
        let remote = name_param(self.remote, "remote", &or(&bridge.remote, DEFAULT_REMOTE))?;
        let branch = name_param(self.branch, "branch", &or(&bridge.branch, DEFAULT_BRANCH))?;
        let default_tracking = bridge.tracking_ref.clone().unwrap_or_else(|| {
            if remote == DEFAULT_REMOTE && branch == DEFAULT_BRANCH {
                DEFAULT_TRACKING_REF.into()
            } else {
                format!("{remote}-{branch}")
            }
        });
        let params = GitPullParams {
            remote,
            branch,
            tracking_ref: name_param(self.tracking_ref, "tracking_ref", &default_tracking)?,
            target_ref: name_param(self.target_ref, "target_ref", DEFAULT_TARGET_REF)?,
            from: self
                .from
                .map(|from| name_param(Some(from), "from", ""))
                .transpose()?,
            fetch: self.fetch.unwrap_or(true),
        };
        if params.tracking_ref == params.target_ref {
            return Err(RestError::bad_request(format!(
                "tracking_ref and target_ref must differ (both `{}`)",
                params.target_ref
            )));
        }
        Ok(params)
    }

    /// [`Self::resolve_with`] with unset `remote` and `branch` resolved against the Git checkout
    /// at `repo_root` when present (#319).
    ///
    /// # Errors
    ///
    /// Same validation errors as [`Self::resolve`].
    pub fn resolve_with_repo(
        self,
        bridge: &GitBridge,
        repo_root: Option<&std::path::Path>,
    ) -> Result<GitPullParams, RestError> {
        let Some(root) = repo_root else {
            return self.resolve_with(bridge);
        };
        let target = bridge.export_target_for_repo(root);
        let explicit_remote = self.remote.is_some();
        let explicit_branch = self.branch.is_some();
        let remote = name_param(self.remote, "remote", &target.remote)?;
        let branch = name_param(self.branch, "branch", &target.branch)?;
        let default_tracking = bridge.tracking_ref.clone().unwrap_or_else(|| {
            if explicit_remote || explicit_branch {
                format!("{remote}-{branch}")
            } else {
                target.tracking_ref
            }
        });
        let params = GitPullParams {
            remote,
            branch,
            tracking_ref: name_param(self.tracking_ref, "tracking_ref", &default_tracking)?,
            target_ref: name_param(self.target_ref, "target_ref", DEFAULT_TARGET_REF)?,
            from: self
                .from
                .map(|from| name_param(Some(from), "from", ""))
                .transpose()?,
            fetch: self.fetch.unwrap_or(true),
        };
        if params.tracking_ref == params.target_ref {
            return Err(RestError::bad_request(format!(
                "tracking_ref and target_ref must differ (both `{}`)",
                params.target_ref
            )));
        }
        Ok(params)
    }
}

/// A ref / remote / branch / revision name, `default` when absent. Blank, over-long,
/// control-character and option-like (`-x`) names are `400`: they reach `git` argv and ref
/// lookups.
fn name_param(value: Option<String>, field: &str, default: &str) -> Result<String, RestError> {
    let Some(value) = value else {
        return Ok(default.to_string());
    };
    let value = value.trim();
    if value.is_empty()
        || value.len() > MAX_NAME_LEN
        || value.starts_with('-')
        || value.chars().any(char::is_control)
    {
        return Err(RestError::bad_request(format!(
            "`{field}` must be a non-blank name of at most {MAX_NAME_LEN} bytes that does not \
             start with `-`"
        )));
    }
    Ok(value.to_string())
}

/// Sync status of `target_ref` against `tracking_ref` read from `store`.
///
/// A missing `tracking_ref` is not an error: its commit and the ancestry fields are `None`;
/// `last_synced_git_sha` is the ref's recorded Git cursor (`ObjectStore::get_git_ref_cursor`).
///
/// # Errors
///
/// `404` when `target_ref` does not resolve; `500` when the commit DAG cannot be walked.
pub(super) fn status_from_store<S: ObjectStore + ?Sized>(
    store: &S,
    target_ref: &str,
    tracking_ref: &str,
) -> Result<GitStatus, RestError> {
    let target_commit_id = store
        .get_ref(target_ref)
        .map_err(|e| RestError::not_found(format!("cannot resolve ref `{target_ref}`: {e}")))?;
    let tracking_commit_id = store.get_ref(tracking_ref).ok();
    // The Git cursor (#55) is informational: an unreadable cursor reports `null`, not `500`.
    let last_synced_git_sha = store
        .get_git_ref_cursor(tracking_ref)
        .ok()
        .flatten()
        .map(|(git_sha, _commit_id)| git_sha);
    let history = |commit_id: &str| {
        store.ancestors(commit_id).map_err(|e| {
            RestError::internal(format!("cannot walk the history of `{commit_id}`: {e}"))
        })
    };
    let (tracking_is_ancestor_of_target, target_ahead_commits) = match &tracking_commit_id {
        None => (None, None),
        Some(tracking) => {
            let target_history = history(&target_commit_id)?;
            let tracking_history = history(tracking)?;
            let ahead = target_history.difference(&tracking_history).count();
            (
                Some(target_history.contains(tracking)),
                Some(u64::try_from(ahead).unwrap_or(u64::MAX)),
            )
        }
    };
    Ok(GitStatus {
        target_ref: target_ref.to_string(),
        target_commit_id,
        tracking_ref: tracking_ref.to_string(),
        tracking_commit_id,
        last_synced_git_sha,
        tracking_is_ancestor_of_target,
        target_ahead_commits,
    })
}

/// `GET /v1/repos/{repo}/git/status` (`Read`): `{ "ok": true, "repo", ...GitStatus }`; `404`
/// when `target_ref` does not exist, `null` tracking fields when `tracking_ref` does not.
pub(super) async fn git_status<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
    query: Result<Query<GitStatusQuery>, QueryRejection>,
) -> RestResult {
    let Path(repo_id) = path.map_err(|e| path_error(&e))?;
    authorize(&backend, &headers, Role::Read, Some(&repo_id))?;
    let Query(query) = query.map_err(|e| query_error(&e))?;
    let target_ref = name_param(query.target_ref, "target_ref", DEFAULT_TARGET_REF)?;
    let repo = repo_id.clone();
    let status = blocking(backend, move |b| {
        let (bridge, repo_root) = b.git_defaults(&repo)?;
        let default_tracking = repo_root
            .as_deref()
            .map_or_else(
                || bridge.export_target(),
                |root| bridge.export_target_for_repo(root),
            )
            .tracking_ref;
        let tracking_ref = name_param(query.tracking_ref, "tracking_ref", &default_tracking)?;
        b.git_status(&repo, &target_ref, &tracking_ref)
    })
    .await?;
    let mut body = serde_json::to_value(&status)
        .map_err(|e| RestError::internal(format!("cannot encode git status: {e}")))?;
    if let Some(fields) = body.as_object_mut() {
        fields.insert("ok".to_string(), Value::Bool(true));
        fields.insert("repo".to_string(), Value::String(repo_id));
    }
    Ok(ok_json(StatusCode::OK, body))
}

/// `POST /v1/repos/{repo}/git/pull` (`Commit` / `Admin`), body [`GitPullRequest`]: runs
/// `pull_from_git` as the caller's `agent_id` on the heavy-work thread (other repos keep serving).
/// Answers with [`pull_response`].
pub(super) async fn git_pull<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
    body: Bytes,
) -> RestResult {
    let Path(repo_id) = path.map_err(|e| path_error(&e))?;
    let claims = authorize(&backend, &headers, Role::Commit, Some(&repo_id))?;
    let request = parse_body::<GitPullRequest>(&body, true)?;
    let repo = repo_id.clone();
    let report = blocking_heavy(backend, move |b| {
        let (bridge, repo_root) = b.git_defaults(&repo)?;
        let params = request.resolve_with_repo(&bridge, repo_root.as_deref())?;
        b.git_pull(&repo, &claims, &params)
    })
    .await?;
    Ok(pull_response(&repo_id, &report))
}

/// `POST /v1/repos/{repo}/git/pr` (`Commit` / `Admin`), exporting from this repo's registered root.
pub(super) async fn git_pr<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
    body: Bytes,
) -> RestResult {
    let Path(repo_id) = path.map_err(|e| path_error(&e))?;
    let claims = authorize(&backend, &headers, Role::Commit, Some(&repo_id))?;
    let params = parse_body::<serde_json::Map<String, Value>>(&body, true)?;
    let mut request =
        serde_json::from_value::<sace_git::pr::ExportPrRequest>(Value::Object(params))
            .map_err(|e| RestError::bad_request(format!("invalid JSON body: {e}")))?;
    if request.export_dir.is_some() && claims.role != Role::Admin {
        return Err(RestError::forbidden(
            "export_dir writes to the server filesystem and requires Admin role",
        ));
    }
    request.authenticated_exporter = Some(claims.agent_id);
    let repo = repo_id.clone();
    let report = blocking_heavy(backend, move |b| b.git_pr(&repo, &request)).await?;
    Ok(ok_json(
        StatusCode::OK,
        json!({ "ok": true, "repo": repo_id, "report": report }),
    ))
}

/// `200 { "ok": true, "repo", "report": PullReport }`, or `409 { "ok": false, "error": {
/// "code": "merge_conflict", "message" }, "repo", "report" }` when the merge stopped on
/// symbol conflicts (`merged == false`, non-empty `conflicts`): the tracking ref is synced,
/// `target_ref` is untouched, and `report.conflicts` lists what to resolve with
/// `merge_branches(resolutions)`.
fn pull_response(repo_id: &str, report: &Value) -> Response {
    let conflicts = report
        .get("conflicts")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let merged = report
        .get("merged")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !merged && conflicts > 0 {
        ok_json(
            StatusCode::CONFLICT,
            json!({
                "ok": false,
                "error": {
                    "code": "merge_conflict",
                    "message": format!(
                        "{conflicts} conflict(s) merging the tracking ref; target_ref is \
                         unchanged (resolve with merge_branches resolutions)"
                    ),
                },
                "repo": repo_id,
                "report": report,
            }),
        )
    } else {
        ok_json(
            StatusCode::OK,
            json!({ "ok": true, "repo": repo_id, "report": report }),
        )
    }
}

/// Merge retries after losing a CAS race on `target_ref` to concurrent agents.
const PULL_MAX_CAS_RETRIES: usize = 8;

/// [`sace_git::pull_from_git_advancing_worktree`] into the registered `repo_root`, which backs
/// [`DEFAULT_TARGET_REF`] (#95): after the pull that checkout is fast-forwarded to the pulled Git
/// commit, so `run_tests` never overlays the pulled symbols onto stale unmodelled files
/// (`.lean`, `.qnt`, fixtures, `Cargo.lock`). Runs under the repo's writer lock, so concurrent
/// pulls never race on the checkout.
fn pull_into_repo_root(
    store: &mut dyn ObjectStore,
    adapter: &dyn sace_engine::LanguageAdapter,
    repo_root: &std::path::Path,
    opts: &sace_git::PullOptions<'_>,
) -> Result<sace_git::PullReport, GitBridgeError> {
    sace_git::pull_from_git_advancing_worktree(store, adapter, repo_root, opts, DEFAULT_TARGET_REF)
}

/// Production [`RestBackend::git_pull`]: `git fetch` outside every lock (a slow remote never
/// stalls this repo's writers), then `sace_git::pull_from_git` on the repo's ONE writer
/// connection from its registered `repo_root`, authored by the caller, then that checkout is
/// fast-forwarded to the pulled commit ([`pull_into_repo_root`], #95). A merge / fast-forward
/// that moved `target_ref` is published as a `commit` event so SSE subscribers see the new HEAD.
pub(super) fn pull_on_runtime(
    state: &AppState,
    repo_id: &str,
    claims: &AgentClaims,
    params: &GitPullParams,
) -> Result<Value, RestError> {
    let handle = super::repo_handle(state, repo_id)?;
    let repo_root = handle.entry().repo_root.clone().ok_or_else(|| {
        RestError::conflict(format!(
            "repo `{repo_id}` has no registered repo_root to pull Git into"
        ))
    })?;
    let (bridge, _) = state.git_defaults(repo_id)?;
    let mut remote_branch = params.branch.clone();
    let fetch = if params.fetch {
        let allow_remote_fallback = bridge.branch.is_none()
            && params.branch == bridge.export_target_for_repo(&repo_root).branch;
        git_fetch(
            &repo_root,
            &params.remote,
            &mut remote_branch,
            allow_remote_fallback,
        )
        .map(Some)
    } else {
        Ok(None)
    };
    let opts = sace_git::PullOptions {
        remote: &params.remote,
        remote_branch: &remote_branch,
        tracking_ref: &params.tracking_ref,
        target_ref: &params.target_ref,
        from: params.from.as_deref(),
        fetch: params.fetch,
        agent: &claims.agent_id,
        max_cas_retries: PULL_MAX_CAS_RETRIES,
    };
    let adapter = Arc::clone(handle.adapter());
    let pull = fetch.and_then(|tip| {
        let permit = reserve_source_sync(state)?;
        let _batch_scope = permit.source_sync_scope();
        let report = if let Some(tip) = tip {
            sace_git::pr::apply_fetched_branch(
                &mut crate::cli::git::RepoGitHost(&handle),
                adapter.as_ref(),
                &repo_root,
                &opts,
                &tip,
                Some(DEFAULT_TARGET_REF),
            )
        } else {
            handle.sgp().with_writer_store(|store| {
                pull_into_repo_root(store, adapter.as_ref(), &repo_root, &opts)
            })
        };
        report.map_err(|error| git_bridge_error(&error))
    });
    let now_ms = sace_engine::Clock::now_ms(&sace_sgp::SystemClock);
    state.status.record_git_pull(repo_id, now_ms);
    let mut report = pull?;
    report.fetched = params.fetch;
    if params.target_ref == "main" && params.tracking_ref == crate::registry::TRACKING_REF {
        state.status.record_git_conflicts(
            repo_id,
            &report.tracking_commit_id,
            report.conflicts.len(),
        );
    }
    if let Some(commit) = &report.merge_commit {
        crate::sgp_http::SgpEnv::publish_commit(
            state,
            repo_id,
            &commit.commit_id,
            &claims.agent_id,
            commit.written_symbols.iter().cloned().collect(),
        );
    }
    serde_json::to_value(&report)
        .map_err(|e| RestError::internal(format!("cannot encode pull report: {e}")))
}

/// Fetch the configured branch without the writer. A remote transport failure is a 502.
fn git_fetch(
    repo_root: &std::path::Path,
    remote: &str,
    branch: &mut String,
    allow_remote_fallback: bool,
) -> Result<String, RestError> {
    let map_err = |error: GitBridgeError| {
        RestError::new(
            StatusCode::BAD_GATEWAY,
            "git_fetch_failed",
            error.to_string(),
        )
    };
    match sace_git::pr::fetch_branch(
        repo_root,
        remote,
        branch,
        crate::cli::git::configure_daemon_git,
    ) {
        Ok(tip) => Ok(tip),
        Err(error)
            if allow_remote_fallback
                && sace_git::is_missing_remote_ref_error(&error.to_string()) =>
        {
            if let Ok(Some(remote_default)) = sace_git::detect_remote_default_branch(
                repo_root,
                remote,
                crate::cli::git::configure_daemon_git,
            ) && remote_default != *branch
            {
                *branch = remote_default;
                return sace_git::pr::fetch_branch(
                    repo_root,
                    remote,
                    branch,
                    crate::cli::git::configure_daemon_git,
                )
                .map_err(map_err);
            }
            Err(map_err(error))
        }
        Err(error) => Err(map_err(error)),
    }
}

/// `pull_from_git` failures: bad input / Git state (unknown revision, missing cursor, clobber
/// guard) is `422`, a CAS race that outlived every retry is `409`, the rest `500`.
fn git_bridge_error(err: &GitBridgeError) -> RestError {
    let message = err.to_string();
    match err {
        GitBridgeError::Invalid(_) | GitBridgeError::Git(_) => {
            RestError::new(StatusCode::UNPROCESSABLE_ENTITY, "pull_rejected", message)
        }
        GitBridgeError::Store(StoreError::CasFailed { .. }) => RestError::conflict(message),
        _ => RestError::internal(message),
    }
}

/// Export through the repo's existing writer, like `git_pull`, to serialize tracking-ref
/// and provenance changes with other Git operations.
pub(super) fn export_pr_on_runtime(
    state: &AppState,
    repo_id: &str,
    request: &sace_git::pr::ExportPrRequest,
) -> Result<sace_git::pr::ExportPrReport, RestError> {
    let handle = super::repo_handle(state, repo_id)?;
    let entry = handle.entry();
    // `[bridges.git]` (#142, overlaid by local.toml); an invalid local.toml refuses the export
    // rather than pushing to the built-in branch.
    let (bridge, _) = state.git_defaults(repo_id)?;
    let (root, defaults) = match entry.repo_root.as_deref() {
        Some(root) => (
            root,
            bridge
                .export_target_for_pr(root, request.export_dir.is_some())
                .map_err(|error| export_pr_error(&error))?,
        ),
        None if request.export_dir.is_some() => (std::path::Path::new(""), bridge.export_target()),
        None => {
            return Err(RestError::conflict(format!(
                "repo `{repo_id}` has no registered repo_root for PR export"
            )));
        }
    };
    let permit = reserve_source_sync(state)?;
    let _batch_scope = permit.source_sync_scope();
    let report = sace_sgp::SgpServer::export_pr_checked(
        &mut crate::cli::git::RepoGitHost(&handle),
        handle.adapter().as_ref(),
        root,
        request,
        &defaults,
        request.authenticated_exporter.as_deref(),
        |_, _| Ok(((), None)),
    );
    report
        .map(|(report, ())| report)
        .map_err(|error| export_pr_error(&error))
}

fn reserve_source_sync(state: &AppState) -> Result<crate::scheduler::BudgetPermit, RestError> {
    state
        .registry
        .config()
        .scheduler
        .try_admit_source_sync()
        .map_err(|error| {
            let detail = error.data().as_object().cloned().unwrap_or_default();
            RestError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "overloaded",
                error.to_string(),
            )
            .with_detail(detail)
        })
}

fn export_pr_error(error: &GitBridgeError) -> RestError {
    let message = error.to_string();
    match error {
        GitBridgeError::Invalid(_) | GitBridgeError::Adapter(_) => RestError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "export_pr_rejected",
            message,
        ),
        GitBridgeError::Git(_) => {
            RestError::new(StatusCode::BAD_GATEWAY, "export_pr_git_failed", message)
        }
        GitBridgeError::Store(StoreError::RefNotFound(_)) => RestError::not_found(message),
        GitBridgeError::Store(StoreError::CasFailed { .. }) => RestError::conflict(message),
        GitBridgeError::Store(_) | GitBridgeError::Io(_) => RestError::internal(message),
    }
}

#[cfg(test)]
mod tests;
