//! `POST /v1/repos/{repo}/deps` (#160): SACE-native dependency management over REST. The body is
//! an [`InstallPackagesRequest`] (`{ "action": "add", "packages": ["left-pad@^1.3.0"], "dev":
//! false, "manager": null, "branch": "main", "message": null }`); the handler validates it (`400`
//! before anything runs) and runs the `install_packages` MCP tool as the caller on the blocking
//! pool, like every other REST tool call.

use super::{
    RestBackend, RestError, RestResult, authorize, blocking, ok_json, parse_body, path_error,
};
use crate::AppState;
use crate::auth::{AgentClaims, Role};
use crate::registry::RepoHandle;
use axum::body::Bytes;
use axum::extract::rejection::PathRejection;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use sace_sgp::deps::{
    DEFAULT_DEPS_TIMEOUT, DepsContext, InstallPackagesRequest, ProcessRunner, default_work_dir,
    parse_install_packages_params, prepare_install, program_on_path, validate_request,
};
use serde_json::{Value, json};

/// MCP tool the endpoint runs.
pub(crate) const INSTALL_PACKAGES_TOOL: &str = "install_packages";

/// `POST /v1/repos/{repo}/deps` (`Commit` / `Admin`), body [`InstallPackagesRequest`]:
/// `200 { "ok": true, "repo", "result": InstallPackagesResult }`. An empty, non-object or invalid
/// body and every invalid package spec is `400` and never reaches the package manager; tool
/// failures map like every REST tool call (unknown branch `404`, branch moved / workspace busy
/// `409`, store failure `500`, a failing package manager `400`).
pub(crate) async fn manage_deps<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
    body: Bytes,
) -> RestResult {
    let Path(repo_id) = path.map_err(|e| path_error(&e))?;
    let claims = authorize(&backend, &headers, Role::Commit, Some(&repo_id))?;
    let fields = parse_body::<serde_json::Map<String, Value>>(&body, false)?;
    let request = serde_json::from_value::<InstallPackagesRequest>(Value::Object(fields))
        .map_err(|e| RestError::bad_request(format!("invalid JSON body: {e}")))?;
    validate_request(&request).map_err(|e| RestError::bad_request(e.to_string()))?;
    let params = serde_json::to_value(&request).map_err(|e| {
        RestError::internal(format!("cannot encode install_packages arguments: {e}"))
    })?;
    let repo = repo_id.clone();
    let result = blocking(backend, move |b| {
        b.call_tool(&repo, &claims, INSTALL_PACKAGES_TOOL, &params)
    })
    .await?;
    Ok(ok_json(
        StatusCode::OK,
        json!({ "ok": true, "repo": repo_id, "result": result }),
    ))
}

/// `install_packages` for [`AppState::call_tool`]: phases 1-2 (store reads and the
/// package-manager run, up to [`DEFAULT_DEPS_TIMEOUT`]) on the repo's shared read store with
/// no lock held, then phase 3 (the commit) on the repo's ONE writer connection under the MCP
/// runtime lock, so a minutes-long install never blocks other agents and no second writer
/// races the WAL.
pub(crate) fn install_packages_on_runtime(
    state: &AppState,
    handle: &RepoHandle,
    claims: &AgentClaims,
    params: &Value,
) -> Result<Value, RestError> {
    let request =
        parse_install_packages_params(params).map_err(|e| RestError::bad_request(e.to_string()))?;
    let runner = ProcessRunner::from_env();
    let work_dir = default_work_dir(handle.entry().repo_root.as_deref());
    let ctx = DepsContext {
        agent_id: &claims.agent_id,
        work_dir: &work_dir,
        timeout: DEFAULT_DEPS_TIMEOUT,
        timestamp_ms: Some(state.clock.now_ms()),
        uv_available: program_on_path("uv"),
        runner: &runner,
    };
    let adapter = handle.adapter().as_ref();
    let ran = prepare_install(handle.store().as_ref(), adapter, &request, &ctx)
        .and_then(|prepared| prepared.run(&ctx))
        .map_err(|e| RestError::from_tool_error(&e.to_string()))?;
    let result = handle
        .mcp()
        .with_writer_store(|store| {
            ran.commit_scoped(
                store,
                adapter,
                &ctx,
                &claims.policy_scope(),
                handle.entry().repo_root.as_deref(),
            )
        })
        .map_err(|error| {
            if let Some(violation) = &error.policy_violation {
                let mut refusal =
                    RestError::new(StatusCode::FORBIDDEN, "POLICY_DENIED", error.to_string());
                if let Ok(Value::Object(details)) = serde_json::to_value(violation) {
                    refusal = refusal.with_detail(details);
                }
                refusal
            } else {
                RestError::from_tool_error(&error.to_string())
            }
        })?;
    serde_json::to_value(result)
        .map_err(|e| RestError::internal(format!("cannot encode install_packages result: {e}")))
}

#[cfg(test)]
mod tests {
    //! RBAC, validation and tool dispatch against a fake backend that records `call_tool`.
    use super::*;
    use crate::rest::mock::MockRestBackend;
    use axum::Router;
    use axum::body::Body;
    use axum::http::{Request, header};
    use axum::routing::post;
    use http_body_util::BodyExt;
    use std::sync::{Arc, Mutex};
    use tower::ServiceExt;

    type ToolCall = (String, String, String, Value);

    fn deps_backend() -> (MockRestBackend, Arc<Mutex<Vec<ToolCall>>>) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&calls);
        let fake = MockRestBackend::default();
        fake.with(|s| {
            for (tok, agent, role) in [
                ("reader-tok", "reader", Role::Read),
                ("committer-tok", "agent-a", Role::Commit),
                ("admin-tok", "admin", Role::Admin),
            ] {
                s.tokens
                    .insert(tok.to_string(), MockRestBackend::claims(agent, role, &["alpha"]));
            }
            s.on_call_tool = Some(Arc::new(move |_b, repo_id, claims, tool, params| {
                recorded.lock().unwrap().push((
                    repo_id.to_string(),
                    claims.agent_id.clone(),
                    tool.to_string(),
                    params.clone(),
                ));
                if params.get("branch").and_then(Value::as_str) == Some("missing") {
                    return Err(RestError::from_tool_error(
                        "install_packages branch_not_found: SACE ref `missing` not found",
                    ));
                }
                Ok(json!({ "manager": "npm", "commit_id": "c1", "updated_files": ["package.json"] }))
            }));
        });
        (fake, calls)
    }

    fn app(fake: &MockRestBackend) -> Router {
        Router::new()
            .route(
                "/v1/repos/{repo}/deps",
                post(manage_deps::<MockRestBackend>),
            )
            .with_state(fake.clone())
    }

    async fn send(app: &Router, uri: &str, token: Option<&str>, body: &str) -> (StatusCode, Value) {
        let mut request = Request::builder().method("POST").uri(uri);
        if let Some(token) = token {
            request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let response = app
            .clone()
            .oneshot(request.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    #[tokio::test]
    async fn deps_route_needs_commit_validates_and_runs_install_packages() {
        let (fake, calls) = deps_backend();
        let app = app(&fake);
        let uri = "/v1/repos/alpha/deps";
        let body = r#"{"action":"add","packages":["left-pad@^1.3.0"],"dev":true}"#;
        assert_eq!(
            send(&app, uri, None, body).await.0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            send(&app, uri, Some("reader-tok"), body).await.0,
            StatusCode::FORBIDDEN
        );
        let other_repo = send(&app, "/v1/repos/beta/deps", Some("committer-tok"), body).await;
        assert_eq!(other_repo.0, StatusCode::FORBIDDEN);
        for invalid in [
            "",
            "[]",
            r#"{"action":"add"}"#,
            r#"{"action":"add","packages":["--registry=https://evil.example"]}"#,
            r#"{"action":"add","packages":["foo; rm -rf /"]}"#,
            r#"{"action":"add","packages":["$(id)"]}"#,
            r#"{"action":"sync","shell":"sh -c id"}"#,
            r#"{"action":"sync","branch":"-x"}"#,
            r#"{"action":"sync","manager":"gem"}"#,
        ] {
            let (status, reply) = send(&app, uri, Some("committer-tok"), invalid).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{invalid}: {reply}");
            assert_eq!(reply["ok"], false);
        }
        assert!(
            calls.lock().unwrap().is_empty(),
            "nothing invalid reaches the tool"
        );

        let (status, reply) = send(&app, uri, Some("committer-tok"), body).await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        assert_eq!(reply["ok"], true);
        assert_eq!(reply["repo"], "alpha");
        assert_eq!(reply["result"]["commit_id"], "c1");
        let calls = calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 1);
        let (repo, agent, tool, params) = &calls[0];
        assert_eq!(
            (repo.as_str(), agent.as_str(), tool.as_str()),
            ("alpha", "agent-a", INSTALL_PACKAGES_TOOL)
        );
        assert_eq!(params["action"], "add");
        assert_eq!(params["packages"], json!(["left-pad@^1.3.0"]));
        assert_eq!(params["dev"], true);

        let missing = r#"{"action":"sync","branch":"missing"}"#;
        let (status, reply) = send(&app, uri, Some("admin-tok"), missing).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{reply}");
        assert_eq!(reply["ok"], false);
    }
}
