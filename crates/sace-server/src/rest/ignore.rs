use super::{RestError, RestResult, authorize, ok_json, parse_body, path_error, repo_handle};
use crate::{AppState, auth::Role};
use axum::body::Bytes;
use axum::extract::rejection::PathRejection;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use sace_engine::{ObjectStore as _, StoreError};
use sace_git::{GitBridgeError, IgnoreSyncPlan};
use sace_sgp::repo_config::{CONFIG_PATH, render_issues, snapshot};
use serde::Deserialize;

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct SyncRequest {
    apply: bool,
    prune: bool,
}

pub(super) async fn sync(
    State(state): State<AppState>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
    body: Bytes,
) -> RestResult {
    let Path(repo) = path.map_err(|error| path_error(&error))?;
    let claims = authorize(&state, &headers, Role::Admin, Some(&repo))?;
    let request: SyncRequest = parse_body(&body, true)?;
    crate::heavy_lane::blocking(true, move || {
        let handle = repo_handle(&state, &repo)?;
        let entry = handle.entry();
        let root = entry
            .repo_root
            .as_deref()
            .ok_or_else(|| RestError::conflict("repository has no registered checkout"))?;
        let plan = IgnoreSyncPlan::prepare(
            handle.store().as_ref(),
            handle.adapter().as_ref(),
            root,
            request.apply,
        )
        .map_err(sync_error)?;
        if request.apply {
            check_config(handle.store().as_ref(), &plan)?;
        }
        let report = if request.apply || request.prune {
            handle.sgp().with_writer_store(|store| {
                let mut report = if request.apply {
                    plan.apply(store, &claims.agent_id).map_err(sync_error)?
                } else {
                    plan.preview()
                };
                if request.prune {
                    report.reclaimed_snapshots = Some(store.gc_sweep());
                }
                Ok::<_, RestError>(report)
            })?
        } else {
            plan.preview()
        };
        if let Some(commit) = &report.commit {
            crate::sgp_http::SgpEnv::publish_commit(
                &state,
                &repo,
                &commit.commit_id,
                &commit.agent_id,
                commit.written_symbols.iter().cloned().collect(),
            );
        }
        Ok(ok_json(
            StatusCode::OK,
            serde_json::json!({ "ok": true, "report": report }),
        ))
    })
    .await
    .map_err(RestError::internal)?
}

fn check_config(
    store: &dyn sace_engine::ObjectStore,
    plan: &IgnoreSyncPlan,
) -> Result<(), RestError> {
    if plan.drops_path(CONFIG_PATH) {
        return Err(RestError::bad_request(format!(
            ".saceignore cannot remove active {CONFIG_PATH}; narrow the ignore rule"
        )));
    }
    let imported = plan.added_path(CONFIG_PATH);
    let config = match &imported {
        Some(config) => snapshot::load_from(config),
        None => snapshot::load(store, plan.base_snapshot_id()),
    }
    .map_err(|error| RestError::bad_request(error.to_string()))?;
    if let Some(config) = config {
        let (before, after) = plan.path_sets();
        let preexisting: std::collections::BTreeSet<_> = if imported.is_some() {
            std::collections::BTreeSet::new()
        } else {
            config
                .dangling_paths(&before)
                .into_iter()
                .map(|issue| issue.key)
                .collect()
        };
        let introduced: Vec<_> = config
            .dangling_paths(&after)
            .into_iter()
            .filter(|issue| !preexisting.contains(&issue.key))
            .collect();
        if !introduced.is_empty() {
            return Err(RestError::bad_request(render_issues(
                CONFIG_PATH,
                &introduced,
            )));
        }
    }
    Ok(())
}

fn sync_error(error: GitBridgeError) -> RestError {
    match error {
        stale @ GitBridgeError::Store(StoreError::CasFailed { .. }) => {
            RestError::conflict(stale.to_string())
        }
        GitBridgeError::Invalid(message) => RestError::bad_request(message),
        error => RestError::internal(error.to_string()),
    }
}
