//! REST API endpoints and health/readiness probes.
//!
//! Every non-2xx response uses the envelope `{ "ok": false, "error": { "code", "message" } }`.
//! Handlers are generic over [`RestBackend`] so they are unit-tested against a fake backend.

use crate::AppState;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};

mod app_backend;
mod deps;
mod diagnostics;
mod git;
mod handlers;
mod ignore;

#[cfg(test)]
pub(crate) mod mock;

mod new_project;
mod resolve;
mod tx_handlers;
mod types;
mod upload_stream;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod tx_handoff_tests;

pub use git::{GitPullParams, GitPullRequest, GitStatus, GitStatusQuery};
pub use handlers::can_access;
pub use tx_handlers::{promotion_error, router};
pub use types::{
    AddAdaptersBody, AdoptTxRequest, BeginTxRequest, CallersQuery, CommitsQuery,
    CreateBranchRequest, GraphHealthQuery, GrepQuery, MAX_AGENT_ID_LEN, MAX_LEASE_MS, Readiness,
    RefQuery, RegisterRepoRequest, RepoSummary, RestBackend, RestError, SearchQuery, SymbolQuery,
    TxAdminBackend, TxDiffQuery, UnresolvedQuery,
};

#[cfg(test)]
use crate::registry::{AddAdaptersOutcome, AddAdaptersRequest};
#[cfg(test)]
use crate::repo_backend::{ImportSummary, ImportTracker};
use app_backend::repo_handle;
use diagnostics::health_diagnostics;
#[cfg(test)]
use handlers::import_unsupported;
pub(crate) use handlers::{authorize, commits};
use handlers::{
    blocking, blocking_heavy, canonical_repo_root, commit_diff, ensure_unique_repo_id,
    import_running, ok_json, parse_body, path_error, query_error, validate_repo_id,
};
use tx_handlers::delete_diff_branch;
use types::RestResult;

async fn healthz() -> Json<Value> {
    Json(json!({ "ok": true, "service": "sace-server" }))
}

/// Mount REST routes and `/healthz` + `/readyz`.
pub fn routes() -> Router<AppState> {
    router::<AppState>()
        .route("/v1/health/diagnostics", get(health_diagnostics))
        .route(
            "/v1/repos/{repo}/commits/{commit_id}/diff",
            get(commit_diff),
        )
        .route("/v1/repos/uploads", post(upload_stream::create_upload))
        .route(
            "/v1/repos/uploads/{upload_id}/files",
            axum::routing::put(upload_stream::put_file_chunk).layer(
                axum::extract::DefaultBodyLimit::max(
                    crate::blob_store::MAX_STREAM_CHUNK_BYTES + 64 * 1024,
                ),
            ),
        )
        .route(
            "/v1/repos/uploads/{upload_id}/complete",
            post(upload_stream::complete_upload),
        )
        .route(
            "/v1/repos/uploads/{upload_id}",
            axum::routing::delete(upload_stream::abort_upload),
        )
        .route("/v1/blobs/status", get(upload_stream::blob_status))
        .route("/v1/blobs/gc", post(upload_stream::collect_blob_garbage))
        .route("/v1/repos/{repo}/ignore/sync", post(ignore::sync))
        .route(
            "/v1/repos/{repo}/git/resolve",
            post(resolve::resolve_git_conflicts),
        )
        .route(
            "/v1/repos/{repo}/branches/diff",
            get(resolve::branch_diff).delete(delete_diff_branch),
        )
        .route(
            "/v1/repos/{repo}/merge/propose",
            post(review_merge::propose_merge),
        )
        .route(
            "/v1/repos/{repo}/merge/approve",
            post(review_merge::approve_merge),
        )
}

mod review_merge;
