//! `POST /v1/repos/new` (#160): zero-Git project creation. The body is a
//! [`NewProjectRequest`] (`{ "name": "demo", "template": "rust", "description": null,
//! "init_git": false }`); the server scaffolds the offline template into
//! `<data_dir>/projects/<name>` and imports it as the root `main` commit of a new repo, so agents
//! can use it over SGP immediately. A failed import removes the scaffolded directory again.

use super::{
    RegisterRepoRequest, RestBackend, RestError, RestResult, authorize, blocking,
    ensure_unique_repo_id, import_running, ok_json, parse_body,
};
use crate::AppState;
use crate::auth::Role;
use crate::project_new::{
    NewProjectRequest, NewProjectSummary, ProjectError, projects_dir, remove_project,
    scaffold_project, validate_request,
};
use crate::repo_backend::ImportRunning;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use serde_json::json;

/// HTTP mapping of a [`ProjectError`].
pub(crate) fn project_error(error: &ProjectError) -> RestError {
    let message = error.to_string();
    match error {
        ProjectError::InvalidName(_)
        | ProjectError::InvalidDescription(_)
        | ProjectError::UnknownTemplate(_) => RestError::bad_request(message),
        ProjectError::AlreadyExists(_) => RestError::conflict(message),
        ProjectError::Io(_) | ProjectError::Git(_) => RestError::internal(message),
    }
}

/// `POST /v1/repos/new` (`Admin` + ACL on the new name): `201 { "ok": true, "repo":
/// NewProjectSummary }`.
///
/// Fail-closed order like `POST /v1/repos`: `401` / `403` before the body is parsed, then `400`
/// for a malformed body, unknown field or template, bad name or description, `403` when the
/// admin token's ACL does not cover the name, and `409` when the name collides with a registered
/// repo (ignoring ASCII case), a running import or an existing project directory.
pub(crate) async fn create_new_project<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    body: Bytes,
) -> RestResult {
    let claims = authorize(&backend, &headers, Role::Admin, None)?;
    let request: NewProjectRequest = parse_body(&body, false)?;
    validate_request(&request).map_err(|e| project_error(&e))?;
    if !claims.can_access(&request.name, Role::Admin) {
        return Err(RestError::forbidden(format!(
            "token is not allowed to create repo `{}`",
            request.name
        )));
    }
    let summary = blocking(backend, move |b| {
        ensure_unique_repo_id(b, &request.name)?;
        b.create_project(&request, &claims.agent_id)
    })
    .await?;
    Ok(ok_json(
        StatusCode::CREATED,
        json!({ "ok": true, "repo": summary }),
    ))
}

/// [`RestBackend::create_project`] for [`AppState`]: claim the repo's import ticket (one import
/// per id), scaffold under `<data_dir>/projects`, then import with the server's default adapters
/// (plus the text fallback). Fail closed: a failed import leaves neither a registered repo nor
/// the project directory.
pub(crate) fn create_project_on_state(
    state: &AppState,
    request: &NewProjectRequest,
    agent_id: &str,
) -> Result<NewProjectSummary, RestError> {
    let ticket = state
        .imports
        .begin(&request.name)
        .map_err(|ImportRunning| import_running(&request.name))?;
    let projects = projects_dir(&state.registry.config().data_dir);
    let outcome = scaffold_project(&projects, request)
        .map_err(|e| project_error(&e))
        .and_then(|root| {
            let register = RegisterRepoRequest {
                repo_id: request.name.clone(),
                db_path: None,
                repo_root: Some(root.clone()),
                git_url: None,
                git_token: None,
                auto_sync_secs: None,
                adapters: Vec::new(),
                default_text_fallback: None,
                import: true,
                async_import: false,
            };
            match state.import_repo(&register, agent_id) {
                Ok(summary) => Ok((root, summary)),
                Err(error) => {
                    // Best effort: an undeletable directory still answers `409` on a retry.
                    let _ = remove_project(&projects, &request.name);
                    Err(error)
                }
            }
        });
    ticket.finish(
        outcome
            .as_ref()
            .map(|(_, summary)| summary.clone())
            .map_err(|e| e.message.clone()),
    );
    let (root, summary) = outcome?;
    Ok(NewProjectSummary {
        repo_id: request.name.clone(),
        template: request.template,
        repo_root: root.to_string_lossy().into_owned(),
        git: request.init_git,
        symbols: summary.symbols,
        containers: summary.containers,
        commit_id: summary.commit_id,
    })
}
