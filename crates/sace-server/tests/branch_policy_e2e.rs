//! End-to-end HTTP REST and SGP tests for main-first `[policy.branches]` enforcement (#367).

#![allow(clippy::expect_used, reason = "integration test helper")]

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use http_body_util::BodyExt as _;
use sace_engine::{GitSyncLanding, ObjectStore as _};
use sace_server::auth::{ALL_REPOS, Role, TokenStore};
use sace_server::metrics::ServerMetrics;
use sace_server::registry::{RegistryConfig, RepoRegistry};
use sace_server::{AppState, ServerConfig, build_router};
use sace_sgp::SystemClock;
use sace_store_sqlite::SqliteStore;
use serde_json::{Value, json};
use std::sync::Arc;
use tower::ServiceExt as _;

struct BranchPolicyServer {
    router: Router,
    state: AppState,
    _scratch: sace_host::ScratchDir,
}

impl BranchPolicyServer {
    fn boot(sace_toml: Option<&str>) -> Self {
        let scratch = sace_host::ScratchDir::new("sace-branch-policy")
            .expect("create branch policy scratch dir");
        let data_dir = scratch.path().join("data");
        let mut registry_config = RegistryConfig::new(data_dir.clone());
        registry_config.compiler.max_workers = 1;
        let registry =
            RepoRegistry::open(registry_config, Arc::new(SystemClock)).expect("open test registry");
        let root = scratch.path().join("fixture");
        std::fs::create_dir(&root).expect("create fixture root");
        std::fs::write(root.join("notes.txt"), "seed\n").expect("write notes.txt");
        if let Some(cfg) = sace_toml {
            std::fs::write(root.join("sace.toml"), cfg).expect("write sace.toml");
        }
        registry
            .import_repo_with_adapters(
                "fixture",
                &root,
                "seed",
                vec![("text".to_owned(), vec!["builtin:**".to_owned()])],
            )
            .expect("import fixture repo");
        let state = AppState::new(
            ServerConfig {
                data_dir,
                ..ServerConfig::default()
            },
            Arc::new(TokenStore::new()),
            Arc::new(registry),
            Arc::new(ServerMetrics::new()),
        );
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
            .expect("mint token")
            .token
    }

    async fn call(
        &self,
        method: Method,
        uri: &str,
        token: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {token}"));
        let request = if let Some(payload) = body {
            builder
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(payload.to_string()))
                .expect("build json request")
        } else {
            builder = builder.header(header::ACCEPT, "application/json");
            builder.body(Body::empty()).expect("build empty request")
        };
        let response = self
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("dispatch request");
        let status = response.status();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("read body")
            .to_bytes();
        let parsed = serde_json::from_slice(&bytes).expect("parse json response");
        (status, parsed)
    }
}

#[tokio::test]
async fn rest_and_sgp_default_deny_commit_role_and_allow_admin() {
    let srv = BranchPolicyServer::boot(None);
    let agent = srv.token("agent-1", Role::Commit);
    let admin = srv.token("admin-1", Role::Admin);

    let (status, denied) = srv
        .call(
            Method::POST,
            "/v1/repos/fixture/branches",
            &agent,
            Some(json!({ "name": "feat/nope" })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{denied}");
    assert_eq!(denied["error"]["code"], "policy_denied");
    assert_eq!(denied["error"]["rule_id"], "policy.main_first");
    assert!(
        denied["error"]["fix_hint"]
            .as_str()
            .expect("fix_hint")
            .contains("sgp pr")
    );

    let (sgp_status, sgp_denied) = srv
        .call(
            Method::POST,
            "/v1/repos/fixture/sgp",
            &agent,
            Some(json!({
                "steps": [{
                    "op": "branch",
                    "action": "create",
                    "name": "feat/nope-sgp",
                    "from_ref": "main",
                    "reason": "experiment"
                }]
            })),
        )
        .await;
    assert_eq!(sgp_status, StatusCode::FORBIDDEN, "{sgp_denied}");
    assert_eq!(sgp_denied["ok"], false, "{sgp_denied}");
    assert_eq!(sgp_denied["result"]["error"]["code"], "policy_denied");
    assert!(
        sgp_denied["result"]["error"]["fix_hint"]
            .as_str()
            .expect("sgp fix_hint")
            .contains("sgp pr"),
        "{sgp_denied}"
    );

    let (ok_status, created) = srv
        .call(
            Method::POST,
            "/v1/repos/fixture/branches",
            &admin,
            Some(json!({ "name": "release/v1", "reason": "release" })),
        )
        .await;
    assert_eq!(ok_status, StatusCode::CREATED, "{created}");
    assert_eq!(created["result"]["reason"], "release");
    assert_eq!(created["result"]["created_by"], "rest:admin-1");

    let (list_status, listed) = srv
        .call(Method::GET, "/v1/repos/fixture/branches", &agent, None)
        .await;
    assert_eq!(list_status, StatusCode::OK, "{listed}");
    let entry = listed["result"]["branches"]
        .as_array()
        .expect("branches array")
        .iter()
        .find(|b| b["name"] == "release/v1")
        .expect("release/v1 entry");
    assert_eq!(entry["reason"], "release");
    assert_eq!(entry["created_by"], "rest:admin-1");
}

#[tokio::test]
async fn rest_opt_in_agent_and_admin_reason_enforcement() {
    let cfg = r#"
[policy.branches]
allow_agent_create = true
require_reason_for_admin = true
allowed_reasons = ["experiment", "quarantine"]
"#;
    let srv = BranchPolicyServer::boot(Some(cfg));
    let agent = srv.token("agent-2", Role::Commit);
    let admin = srv.token("admin-2", Role::Admin);

    // Agent missing reason -> 403 policy_denied.
    let (status, missing) = srv
        .call(
            Method::POST,
            "/v1/repos/fixture/branches",
            &agent,
            Some(json!({ "name": "exp/no-reason" })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{missing}");
    assert_eq!(missing["error"]["code"], "policy_denied");
    assert_eq!(missing["error"]["rule_id"], "policy.main_first");

    // Agent disallowed reason -> 403 policy_denied.
    let (status, disallowed) = srv
        .call(
            Method::POST,
            "/v1/repos/fixture/branches",
            &agent,
            Some(json!({ "name": "rel/bad", "reason": "release" })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{disallowed}");
    assert_eq!(disallowed["error"]["code"], "policy_denied");
    assert_eq!(disallowed["error"]["rule_id"], "policy.main_first");

    // Agent invalid reason string -> 400 bad request naming valid reasons.
    let (status, invalid) = srv
        .call(
            Method::POST,
            "/v1/repos/fixture/branches",
            &agent,
            Some(json!({ "name": "exp/invalid", "reason": "feature" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{invalid}");
    let msg = invalid["error"]["message"].as_str().expect("error message");
    for expected in ["experiment", "breaking_migration", "release", "quarantine"] {
        assert!(msg.contains(expected), "{msg}");
    }

    // Agent allowed reason -> 201 Created.
    let (status, ok_agent) = srv
        .call(
            Method::POST,
            "/v1/repos/fixture/branches",
            &agent,
            Some(json!({ "name": "exp/ok", "reason": "experiment" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{ok_agent}");
    assert_eq!(ok_agent["result"]["reason"], "experiment");
    assert_eq!(ok_agent["result"]["created_by"], "rest:agent-2");

    // Admin missing reason when require_reason_for_admin = true -> 403 policy_denied.
    let (status, admin_missing) = srv
        .call(
            Method::POST,
            "/v1/repos/fixture/branches",
            &admin,
            Some(json!({ "name": "q/admin-no-reason" })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{admin_missing}");
    assert_eq!(admin_missing["error"]["code"], "policy_denied");
    assert_eq!(admin_missing["error"]["rule_id"], "policy.main_first");

    // Admin with allowed reason -> 201 Created.
    let (status, ok_admin) = srv
        .call(
            Method::POST,
            "/v1/repos/fixture/branches",
            &admin,
            Some(json!({ "name": "q/admin-ok", "reason": "quarantine" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{ok_admin}");
    assert_eq!(ok_admin["result"]["reason"], "quarantine");
    assert_eq!(ok_admin["result"]["created_by"], "rest:admin-2");
}

/// REST `DELETE .../branches/{name}` refuses the same Git anchors as the SGP tool.
#[tokio::test]
async fn rest_delete_refuses_tracking_and_cursor_refs() {
    let srv = BranchPolicyServer::boot(Some(
        "[bridges.git]\nremote = \"upstream\"\ntracking_ref = \"vendor-base\"\n",
    ));
    let admin = srv.token("admin-1", Role::Admin);
    for name in ["upstream-main", "vendor-base", "topic"] {
        let (status, body) = srv
            .call(
                Method::POST,
                "/v1/repos/fixture/branches",
                &admin,
                Some(json!({ "name": name })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    let database = srv
        .state
        .registry
        .db_path_for("fixture")
        .expect("database path");
    let mut store = SqliteStore::open(database, 64).expect("open repo store");
    let head = store.get_ref("main").expect("main head");
    store
        .commit_git_sync(
            GitSyncLanding::Ref {
                ref_name: "imported",
                expected: None,
                commit_id: &head,
            },
            "0123456789abcdef0123456789abcdef01234567",
        )
        .expect("record a sync cursor");

    for name in ["upstream-main", "vendor-base", "imported"] {
        let (status, body) = srv
            .call(
                Method::DELETE,
                &format!("/v1/repos/fixture/branches/{name}"),
                &admin,
                None,
            )
            .await;
        assert_ne!(status, StatusCode::OK, "deleted {name}: {body}");
        assert!(body.to_string().contains("protected ref"), "{body}");
        assert!(store.get_ref(name).is_ok(), "{name} is gone");
    }
    let (status, body) = srv
        .call(
            Method::DELETE,
            "/v1/repos/fixture/branches/topic",
            &admin,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}
