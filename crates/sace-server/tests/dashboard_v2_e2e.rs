//! HTTP integration tests for the dashboard's repository workflows.

#![allow(clippy::expect_used, reason = "integration test helper")]

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use http_body_util::BodyExt as _;
use sace_engine::ObjectStore as _;
use sace_server::auth::{ALL_REPOS, Role, TokenStore};
use sace_server::metrics::ServerMetrics;
use sace_server::registry::{RegistryConfig, RepoRegistry};
use sace_server::{AppState, ServerConfig, build_router};
use sace_sgp::{SgpServer, SystemClock, ToolRequest};
use sace_store_sqlite::SqliteStore;
use serde_json::{Value, json};
#[cfg(feature = "experimental-ui")]
use sha2::{Digest as _, Sha256};
#[cfg(feature = "experimental-ui")]
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt as _;

struct TestServer {
    router: Router,
    state: AppState,
    scratch: sace_host::ScratchDir,
}

impl TestServer {
    fn new() -> Self {
        let scratch = sace_host::ScratchDir::new("sace-dashboard-v2")
            .expect("create dashboard test directory");
        let data_dir = scratch.path().join("data");
        let mut registry_config = RegistryConfig::new(data_dir.clone());
        registry_config.compiler.max_workers = 1;
        let registry = RepoRegistry::open(registry_config, Arc::new(SystemClock))
            .expect("open dashboard test registry");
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
            scratch,
        }
    }

    fn token(&self, name: &str, role: Role) -> String {
        self.state
            .auth
            .mint_token(name, role, vec![ALL_REPOS.to_owned()])
            .expect("mint test token")
            .token
    }

    fn seed_repo(&self) -> (SqliteStore, String) {
        let root = self.scratch.path().join("fixture");
        std::fs::create_dir(&root).expect("create fixture root");
        std::fs::write(root.join("README.md"), "# Original\n\nBase content.\n")
            .expect("write Markdown fixture");
        let imported = self
            .state
            .registry
            .import_repo_with_adapters(
                "fixture",
                &root,
                "seed",
                vec![("markdown".to_owned(), vec!["builtin".to_owned()])],
            )
            .expect("import fixture repo");
        let store = SqliteStore::open(imported.entry.db_path, 32).expect("open fixture store");
        let commit = store
            .get_commit(&imported.commit_id)
            .expect("read fixture commit");
        let snapshot = store
            .get_snapshot(&commit.snapshot_id)
            .expect("read fixture snapshot");
        let symbol = snapshot
            .symbols
            .values()
            .find(|symbol| symbol.display_name == "Original")
            .expect("find original section");
        (store, symbol.symbol_id.clone())
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> Response {
        let mut request = Request::builder().method(method).uri(path);
        if let Some(token) = token {
            request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let body = if let Some(body) = body {
            request = request.header(header::CONTENT_TYPE, "application/json");
            Body::from(body.to_string())
        } else {
            Body::empty()
        };
        self.router
            .clone()
            .oneshot(request.body(body).expect("build dashboard request"))
            .await
            .expect("serve dashboard request")
    }

    /// One raw `application/octet-stream` request (streaming upload chunks).
    async fn request_bytes(
        &self,
        method: Method,
        path: &str,
        token: &str,
        bytes: &[u8],
    ) -> Response {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .body(Body::from(bytes.to_vec()))
            .expect("build raw request");
        self.router
            .clone()
            .oneshot(request)
            .await
            .expect("serve raw request")
    }

    async fn repo_status(&self, repo_id: &str, token: &str) -> Value {
        let response = self
            .request(Method::GET, "/v1/status", Some(token), None)
            .await;
        json_response(response, StatusCode::OK).await["repos"]
            .as_array()
            .expect("status lists repositories")
            .iter()
            .find(|repo| repo["repo_id"] == repo_id)
            .expect("find fixture repo in status")
            .clone()
    }

    fn commit_changes(&self, store: &mut SqliteStore, branch: &str, changes: &Value) -> String {
        let repo = self
            .state
            .registry
            .open_or_get("fixture")
            .expect("open fixture repo");
        let mut sgp = SgpServer::new(4, 0);
        let mut call = |tool: &str, params| {
            let reply = sgp.handle(
                store,
                repo.adapter().as_ref(),
                &ToolRequest {
                    session_id: "dashboard-e2e".to_owned(),
                    tool: tool.to_owned(),
                    params,
                },
            );
            assert!(reply.ok, "{tool} failed: {}", reply.result);
            reply.result
        };
        let tx_id = call("begin_tx", json!({ "ref": branch }))["tx_id"]
            .as_u64()
            .expect("transaction ID");
        call("stage_batch", json!({ "tx_id": tx_id, "ops": changes }));
        call(
            "commit",
            json!({ "tx_id": tx_id, "message": "Change fixture" }),
        )["commit_id"]
            .as_str()
            .expect("fixture commit ID")
            .to_owned()
    }
}

async fn json_response(response: Response, expected: StatusCode) -> Value {
    let status = response.status();
    let body = response
        .into_body()
        .collect()
        .await
        .expect("collect JSON response")
        .to_bytes();
    assert_eq!(status, expected, "{}", String::from_utf8_lossy(&body));
    serde_json::from_slice(&body).expect("parse dashboard JSON response")
}

#[cfg(feature = "experimental-ui")]
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut encoded = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let first = usize::from(chunk[0]);
        let second = chunk.get(1).copied().map_or(0, usize::from);
        let third = chunk.get(2).copied().map_or(0, usize::from);
        encoded.push(char::from(ALPHABET[first >> 2]));
        encoded.push(char::from(ALPHABET[((first & 3) << 4) | (second >> 4)]));
        encoded.push(if chunk.len() >= 2 {
            char::from(ALPHABET[((second & 15) << 2) | (third >> 6)])
        } else {
            '='
        });
        encoded.push(if chunk.len() == 3 {
            char::from(ALPHABET[third & 63])
        } else {
            '='
        });
    }
    encoded
}

#[tokio::test]
async fn folder_upload_creates_git_repo_and_imports_symbols() {
    let server = TestServer::new();
    let admin = server.token("upload-admin", Role::Admin);
    let committer = server.token("upload-committer", Role::Commit);
    let open = json!({ "repo_id": "uploaded", "init_git": true });
    let manifest =
        b"[package]\nname = \"upload-fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n";
    let source = b"pub fn answer() -> u32 { 42 }\n";

    // The legacy Base64 JSON upload was removed: only the streaming API creates repos.
    let legacy = server
        .request(
            Method::POST,
            "/v1/repos/upload",
            Some(&admin),
            Some(json!({ "repo_id": "uploaded", "files": [] })),
        )
        .await;
    assert!(
        matches!(
            legacy.status(),
            StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED
        ),
        "legacy upload route still answers {}",
        legacy.status()
    );
    let reserved = server
        .request(
            Method::POST,
            "/v1/repos/uploads",
            Some(&admin),
            Some(json!({ "repo_id": "upload" })),
        )
        .await;
    assert_eq!(reserved.status(), StatusCode::BAD_REQUEST);

    let denied = server
        .request(
            Method::POST,
            "/v1/repos/uploads",
            Some(&committer),
            Some(open.clone()),
        )
        .await;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);

    let opened = server
        .request(Method::POST, "/v1/repos/uploads", Some(&admin), Some(open))
        .await;
    let session = json_response(opened, StatusCode::CREATED).await;
    let upload_id = session["upload_id"].as_str().expect("upload_id").to_owned();
    let files = format!("/v1/repos/uploads/{upload_id}/files");
    let put = |path: &str, bytes: &[u8]| {
        format!(
            "{files}?path={path}&offset=0&total={}&final=true",
            bytes.len()
        )
    };

    let rejected = server
        .request_bytes(Method::PUT, &put("../escape.rs", source), &admin, source)
        .await;
    assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
    let denied = server
        .request_bytes(Method::PUT, &put("src/lib.rs", source), &committer, source)
        .await;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);

    for (path, bytes) in [("Cargo.toml", &manifest[..]), ("src/lib.rs", &source[..])] {
        let staged = server
            .request_bytes(Method::PUT, &put(path, bytes), &admin, bytes)
            .await;
        let receipt = json_response(staged, StatusCode::OK).await;
        assert_eq!(receipt["file"]["complete"], true, "{path}: {receipt}");
    }
    let completed = server
        .request(
            Method::POST,
            &format!("/v1/repos/uploads/{upload_id}/complete"),
            Some(&admin),
            Some(json!({})),
        )
        .await;
    let receipt = json_response(completed, StatusCode::ACCEPTED).await;
    assert_eq!(receipt["file_count"], 2, "{receipt}");
    assert_eq!(receipt["import_started"], true, "{receipt}");
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let response = server
                .request(
                    Method::GET,
                    "/v1/repos/uploaded/import-status",
                    Some(&admin),
                    None,
                )
                .await;
            let progress = json_response(response, StatusCode::OK).await;
            match progress["import"]["state"].as_str() {
                Some("succeeded") => break,
                Some("running") => tokio::time::sleep(Duration::from_millis(25)).await,
                _ => assert_eq!(progress["import"]["state"], "succeeded", "{progress}"),
            }
        }
    })
    .await
    .expect("upload import timed out");

    let root = server
        .state
        .registry
        .get_entry("uploaded")
        .expect("registered uploaded repo")
        .repo_root
        .expect("uploaded repo root");
    assert!(root.join(".git").join("HEAD").is_file());
    assert_eq!(
        std::fs::read(root.join("Cargo.toml")).expect("uploaded manifest"),
        manifest
    );
    assert_eq!(
        std::fs::read(root.join("src/lib.rs")).expect("uploaded source"),
        source
    );
    let status = server.repo_status("uploaded", &admin).await;
    assert!(
        status["symbol_count"]
            .as_u64()
            .is_some_and(|count| count > 0),
        "{status}"
    );
}

#[tokio::test]
async fn git_resolve_use_git_creates_backup_and_clears_conflicts() {
    let server = TestServer::new();
    let admin = server.token("resolve-admin", Role::Admin);
    let (mut store, symbol) = server.seed_repo();
    let base = store.get_ref("main").expect("main before divergence");
    store
        .cas_ref("origin-main", None, base)
        .expect("create Git tracking ref");
    let main = server.commit_changes(
        &mut store,
        "main",
        &json!([{ "op": "write_symbol", "symbol_id": symbol, "body": "# Original\n\nSACE content.\n" }]),
    );
    let tracking = server.commit_changes(
        &mut store,
        "origin-main",
        &json!([{ "op": "write_symbol", "symbol_id": symbol, "body": "# Original\n\nGit content.\n" }]),
    );
    assert_ne!(main, tracking);
    let before = server.repo_status("fixture", &admin).await;
    assert_eq!(before["git_sync"]["ahead"], 1, "{before}");
    assert_eq!(before["git_sync"]["behind"], 1, "{before}");

    let response = server
        .request(
            Method::POST,
            "/v1/repos/fixture/git/resolve",
            Some(&admin),
            Some(json!({ "strategy": "use_git" })),
        )
        .await;
    json_response(response, StatusCode::OK).await;
    let refs = store.list_refs();
    assert!(
        refs.iter()
            .any(|(name, commit)| name.starts_with("backup/main-") && commit == &main),
        "{refs:?}"
    );
    assert_eq!(refs.get("origin-main"), Some(&tracking));
    assert_eq!(refs.get("main"), Some(&tracking));
    let status = server.repo_status("fixture", &admin).await;
    assert_eq!(status["git_sync"]["state"], "up_to_date", "{status}");
    let conflicts = status["git_sync"].get("conflicts").expect("conflict count");
    assert!(
        conflicts.is_null() || conflicts.as_u64() == Some(0),
        "{status}"
    );
}

#[tokio::test]
async fn status_reports_branch_diff_stats_and_branch_diff_endpoint() {
    let server = TestServer::new();
    let admin = server.token("branch-admin", Role::Admin);
    let reader = server.token("branch-reader", Role::Read);
    let (mut store, symbol) = server.seed_repo();
    let created = server
        .request(
            Method::POST,
            "/v1/repos/fixture/branches",
            Some(&admin),
            Some(json!({ "name": "feature", "from_ref": "main", "reason": "experiment" })),
        )
        .await;
    json_response(created, StatusCode::CREATED).await;
    server.commit_changes(
        &mut store,
        "feature",
        &json!([
            { "op": "write_symbol", "symbol_id": symbol, "body": "# Original\n\nRevised content.\n" },
            { "op": "create_symbol", "path": "README.md", "body": "# Added\n\nNew content.\n",
              "symbol_id": "sym_dashboard_v2_added" },
        ]),
    );

    let status = server.repo_status("fixture", &reader).await;
    let feature = status["branches"]
        .as_array()
        .expect("list branches")
        .iter()
        .find(|branch| branch["name"] == "feature")
        .expect("find feature branch");
    assert_eq!(feature["symbols_added"], 1, "{feature}");
    assert_eq!(feature["symbols_modified"], 1, "{feature}");
    assert_eq!(feature["commits_ahead"], 1, "{feature}");
    assert_eq!(feature["reason"], "experiment", "{feature}");
    assert_eq!(feature["created_by"], "rest:branch-admin", "{feature}");
    let warning = status["branch_warnings"]
        .as_array()
        .expect("branch_warnings array")
        .iter()
        .find(|item| item["branch"] == "feature")
        .expect("non-main warning for feature");
    assert_eq!(warning["reason"], "experiment", "{warning}");
    assert!(
        warning["warning"]
            .as_str()
            .expect("warning text")
            .contains("main-first"),
        "{warning}"
    );

    let response = server
        .request(
            Method::GET,
            "/v1/repos/fixture/branches/diff?branch=feature&base=main",
            Some(&reader),
            None,
        )
        .await;
    let diff = json_response(response, StatusCode::OK).await;
    assert_eq!(diff["branch"], "feature");
    assert_eq!(diff["base"], "main");
    assert_eq!(diff["total_changes"], 2);
    assert_eq!(diff["truncated"], false);
    let changes = diff["changes"].as_array().expect("list changed symbols");
    let modified = changes
        .iter()
        .find(|change| change["symbol_id"] == symbol)
        .expect("find revised section");
    assert_eq!(modified["status"], "modified");
    let patch = modified["diff"]
        .as_str()
        .expect("unified diff for revised section");
    assert!(patch.contains("-Base content."), "{patch}");
    assert!(patch.contains("+Revised content."), "{patch}");
    assert!(
        changes.iter().any(|change| {
            change["symbol_id"] == "sym_dashboard_v2_added" && change["status"] == "created"
        }),
        "{diff}"
    );
}

#[cfg(feature = "experimental-ui")]
#[tokio::test]
async fn dashboard_html_includes_v2_assets_and_valid_csp() {
    let server = TestServer::new();
    let response = server.request(Method::GET, "/", None, None).await;
    assert_eq!(response.status(), StatusCode::OK);
    let policy = response.headers()[header::CONTENT_SECURITY_POLICY].clone();
    let script_sources = policy
        .to_str()
        .expect("read CSP")
        .split(';')
        .find_map(|directive| directive.trim().strip_prefix("script-src "))
        .expect("script-src directive");
    let configured: BTreeSet<_> = script_sources
        .split_whitespace()
        .map(str::to_owned)
        .collect();

    let body = response
        .into_body()
        .collect()
        .await
        .expect("collect HTML")
        .to_bytes();
    let html = std::str::from_utf8(&body).expect("dashboard is UTF-8");
    let rendered: BTreeSet<_> = html
        .split("<script>")
        .skip(1)
        .map(|tail| {
            let (script, _) = tail.split_once("</script>").expect("close inline script");
            format!("'sha256-{}'", base64(&Sha256::digest(script.as_bytes())))
        })
        .collect();
    assert!(!rendered.is_empty(), "dashboard has an inline script");
    assert_eq!(configured, rendered);
    for hook in [
        "webkitdirectory",
        "/git/resolve",
        "All branches",
        "commit-drawer",
    ] {
        assert!(html.contains(hook), "dashboard is missing {hook}");
    }
}
