use super::{RestError, authorize, blocking, repo_handle};
use crate::AppState;
use crate::auth::Role;
use crate::git_resolve::{GitResolveRequest, resolve_git_sync};
use crate::sgp_http::SgpEnv;
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use sace_engine::{ObjectStore, StoreError};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
pub(crate) struct BranchDiffQuery {
    pub branch: String,
    #[serde(default)]
    pub base: Option<String>,
    #[serde(default)]
    pub max_symbols: Option<usize>,
}

pub(crate) async fn resolve_git_conflicts(
    State(state): State<AppState>,
    Path(repo_id): Path<String>,
    headers: HeaderMap,
    Json(req): Json<GitResolveRequest>,
) -> Response {
    let claims = match authorize(&state, &headers, Role::Commit, Some(&repo_id)) {
        Ok(claims) => claims,
        Err(error) => return error.into_response(),
    };

    blocking(state, move |state| {
        let handle = repo_handle(state, &repo_id)?;
        handle.sgp().with_writer_store(|store| {
            let report = resolve_git_sync(store, handle.adapter().as_ref(), &req, &claims.agent_id)
                .map_err(RestError::bad_request)?;

            state
                .status
                .record_git_conflicts(&repo_id, &report.new_head, 0);
            if let Ok(tracking_head) = store.get_ref(&report.tracking_ref) {
                state
                    .status
                    .record_git_conflicts(&repo_id, &tracking_head, 0);
            }
            if report.new_head != report.old_head {
                let changed_symbols = store.get_commit(&report.new_head).map_or_else(
                    |_| Vec::new(),
                    |commit| commit.written_symbols.into_iter().collect(),
                );
                SgpEnv::publish_commit(
                    state,
                    &repo_id,
                    &report.new_head,
                    &claims.agent_id,
                    changed_symbols,
                );
            }
            Ok(report)
        })
    })
    .await
    .map(Json)
    .into_response()
}

pub(crate) async fn branch_diff(
    State(state): State<AppState>,
    Path(repo_id): Path<String>,
    Query(query): Query<BranchDiffQuery>,
    headers: HeaderMap,
) -> Response {
    if let Err(error) = authorize(&state, &headers, Role::Read, Some(&repo_id)) {
        return error.into_response();
    }

    blocking(state, move |state| {
        let handle = repo_handle(state, &repo_id)?;
        let store = handle.store().as_ref();
        let base = query.base.as_deref().unwrap_or("main");
        let read_ref = |name: &str| {
            store.get_ref(name).map_err(|error| match error {
                StoreError::RefNotFound(_) => {
                    RestError::not_found(format!("cannot resolve ref `{name}`"))
                }
                _ => RestError::internal(format!("cannot read ref `{name}`: {error}")),
            })
        };
        let branch_commit = read_ref(&query.branch)?;
        let base_commit = read_ref(base)?;
        crate::branch_stats::compute_branch_diff(
            store,
            &query.branch,
            base,
            &base_commit,
            &branch_commit,
            query.max_symbols.unwrap_or(80).min(200),
        )
        .map_err(|error| RestError::internal(format!("cannot compute branch diff: {error}")))
    })
    .await
    .map(Json)
    .into_response()
}
