//! HTTP integration tests for the v3 dashboard and commit impact.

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
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tower::ServiceExt as _;

struct TestServer {
    router: Router,
    state: AppState,
    scratch: sace_host::ScratchDir,
}

impl TestServer {
    fn new() -> Self {
        let scratch = sace_host::ScratchDir::new("sace-dashboard-v3")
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

    fn commit_changes(&self, store: &mut SqliteStore, branch: &str, changes: &Value) -> String {
        let repo = self
            .state
            .registry
            .open_or_get("fixture")
            .expect("open fixture repo");
        let mut mcp = SgpServer::new(4, 0);
        let mut call = |tool: &str, params| {
            let reply = mcp.handle(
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

fn rust_adapter_bin() -> PathBuf {
    if let Some(bin) = std::env::var_os("SACE_RS_ADAPTER_BIN") {
        return PathBuf::from(bin);
    }
    let adapter_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../adapters/rs");
    let status = sace_host::command(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
        .args(["build", "--quiet", "--locked"])
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("CARGO_BUILD_TARGET_DIR")
        .current_dir(&adapter_dir)
        .status()
        .expect("build Rust fixture adapter");
    assert!(status.success(), "Rust fixture adapter build failed");
    adapter_dir
        .join("target/debug")
        .join(format!("sace-adapter-rs{}", std::env::consts::EXE_SUFFIX))
}

fn seed_rust_repo(server: &TestServer) -> (SqliteStore, String, String) {
    seed_rust_repo_with_source(
        server,
        "pub fn caller_fn() -> u64 { u64::from(helper_fn()) }\n\
         pub fn helper_fn() -> u32 { 42 }\n",
    )
}

#[cfg(feature = "experimental-ui")]
#[tokio::test]
async fn ui_v3_serves_apollo_workbench_with_sticky_graph_and_strict_csp() {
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
    assert_eq!(html.matches("<script>").count(), 1);
    let (_, script) = html
        .split_once("<script>")
        .expect("inline dashboard script");
    let (script, _) = script.split_once("</script>").expect("close inline script");
    assert_eq!(script, include_str!("../ui/dist/app.js"));
    assert!(html.contains(include_str!("../ui/graph.css")));
    assert_eq!(
        configured, rendered,
        "script-src must contain only exact script hashes"
    );

    let tokens_css = include_str!("../../../assets/design-tokens/tokens.css");
    let (before_tokens, after_tokens) = html.split_once(tokens_css).expect("canonical tokens CSS");
    for outside_tokens in [before_tokens, after_tokens] {
        for (offset, _) in outside_tokens.match_indices('#') {
            let suffix = &outside_tokens[offset + 1..];
            let digits = suffix.bytes().take_while(u8::is_ascii_hexdigit).count();
            // Count only standalone hex tokens.
            let ends_token = suffix
                .as_bytes()
                .get(digits)
                .is_none_or(|next| !next.is_ascii_alphanumeric() && !matches!(next, b'-' | b'_'));
            assert!(
                !matches!(digits, 3 | 4 | 6 | 8) || !ends_token,
                "raw hex color outside tokens CSS: #{}",
                &suffix[..digits]
            );
        }
    }

    assert!(!html.contains(".feed-live::before"));

    for hook in [
        r#"id="apollo-ribbon""#,
        r#"id="sidebar-repos""#,
        r#"id="commits-slideover""#,
        r#"aria-selected="true" aria-controls="panel-graph""#,
        r#"id="panel-graph" role="tabpanel" aria-labelledby="tab-graph">"#,
        r#"aria-controls="panel-merge""#,
        r#"role="tabpanel" aria-labelledby="tab-merge" hidden"#,
        r#"aria-controls="panel-policy""#,
        r#"role="tabpanel" aria-labelledby="tab-policy" hidden"#,
        "Login to SACE",
        r#"<label for="gate-token">Access key</label>"#,
        r#"aria-controls="auth">Login</button>"#,
        r#"? "Sign out" : "Login""#,
        "tab-activity",
        "tab-server",
        "Activity",
        "Coordination &amp; SGP Scorecard",
        "coordination-unique-sessions",
        "coordination-in-flight-overlap-warnings",
        "Server",
        "graph-rail-lanes",
        "graph-main-sticky",
        "graph-main-svg",
        "origin-main",
        "rail-lane-git",
        "rail-sync-badge",
        "dag-rail-git",
        "dag-commit-git",
        "ahead of Git",
        "minimap-track",
        "graph-jump-latest",
        "commit-drawer",
        "drawer-impact-strip",
        r#"<header class="drawer-head">"#,
        r#"<div class="drawer-head-top">"#,
        r#"<div class="drawer-breadcrumb">"#,
        r#"<div class="drawer-toolbar">"#,
        r#"<div class="drawer-headline-row">"#,
        "dialog:not([open]) { display: none !important; }",
        ".feed-list {\n  list-style: none;\n  margin: 0;",
        ".repo-trigger {\n  width: 100%;\n  border: 0;\n  background: transparent;",
        "outline-list",
        "folder-dropzone",
        "resolve-dialog",
        "branches-drawer",
        "export-pr-dialog",
        "export-pr-form",
        "export-pr-ref",
        "export-pr-result",
        "/git/pr",
    ] {
        assert!(html.contains(hook), "dashboard is missing {hook}");
    }
}

#[tokio::test]
async fn commit_diff_returns_high_signal_impact_and_callers() {
    let server = TestServer::new();
    let reader = server.token("impact-reader", Role::Read);
    let (mut store, helper_id, caller_id) = seed_rust_repo(&server);
    let commit_id = server.commit_changes(
        &mut store,
        "main",
        &json!([
            {
                "op": "write_symbol",
                "symbol_id": caller_id,
                "body": "pub fn caller_fn() -> u64 { u64::from(helper_fn()) + 1 }",
            },
            {
                "op": "write_symbol",
                "symbol_id": helper_id,
                "body": "pub fn helper_fn() -> u16 { 42 }",
            },
        ]),
    );
    let response = server
        .request(
            Method::GET,
            &format!("/v1/repos/fixture/commits/{commit_id}/diff"),
            Some(&reader),
            None,
        )
        .await;
    let diff = json_response(response, StatusCode::OK).await;
    assert!(
        diff["impact_summary"]["contracts_changed"]
            .as_u64()
            .is_some_and(|count| count >= 1),
        "{diff}"
    );
    let changes = diff["changes"].as_array().expect("list changed symbols");
    assert_eq!(changes.len(), 2, "{diff}");
    let helper = &changes[0];
    assert_eq!(helper["symbol_id"], helper_id, "{diff}");
    assert_eq!(helper["category"], "public_api", "{diff}");
    assert_eq!(helper["caller_count"], 1, "{diff}");
    assert_eq!(helper["callers"], json!(["caller_fn"]), "{diff}");
    assert_eq!(changes[1]["category"], "logic", "{diff}");
    assert!(
        diff["impact_summary"]["public_api_changed"]
            .as_u64()
            .is_some_and(|count| count >= 1),
        "{diff}"
    );
    assert!(diff["refactors"].is_object(), "{diff}");

    // SACE-native body diff: typed rows, never unified-diff `@@` hunk headers.
    let lines = helper["diff_lines"].as_array().expect("helper diff_lines");
    assert!(!lines.is_empty(), "{diff}");
    assert!(
        lines
            .iter()
            .all(|line| !line["text"].as_str().unwrap_or_default().starts_with("@@")),
        "{diff}"
    );
    for kind in ["del", "add"] {
        assert!(lines.iter().any(|line| line["kind"] == kind), "{diff}");
    }

    // The caller edited in the same commit is an adapted caller with its own inline diff.
    let adapted = helper["adapted_callers"]
        .as_array()
        .expect("helper adapted_callers");
    let caller = adapted
        .iter()
        .find(|caller| caller["symbol_id"] == caller_id.as_str())
        .expect("caller_fn is an adapted caller");
    assert_eq!(caller["name"], "caller_fn", "{diff}");
    assert!(
        caller["diff_lines"]
            .as_array()
            .is_some_and(|lines| !lines.is_empty()),
        "{diff}"
    );
    assert!(helper["unchanged_callers"].is_array(), "{diff}");
}

#[tokio::test]
async fn commit_history_dag_view_and_git_log_contracts() {
    let server = TestServer::new();
    let reader = server.token("history-reader", Role::Read);
    let (mut store, helper_id, _caller_id) = seed_rust_repo(&server);
    let tracking = store.get_ref("main").expect("fixture main");
    store
        .cas_ref("origin-main", None, tracking.clone())
        .expect("seed the Git tracking ref");
    let main = server.commit_changes(
        &mut store,
        "main",
        &json!([{
            "op": "write_symbol",
            "symbol_id": helper_id,
            "body": "pub fn helper_fn() -> u32 { 43 }",
        }]),
    );

    // The dashboard's first page: the full SACE DAG view with merged-branch detection.
    let commits_url = "/v1/repos/fixture/commits?limit=100&include_merged=true";
    let page = get_json(&server, &reader, commits_url).await;
    let commits = page["commits"].as_array().expect("DAG commits");
    assert!(commits.len() >= 2, "{page}");
    assert_eq!(page["total_commits"], json!(commits.len()), "{page}");
    assert_eq!(page["has_more"], false, "{page}");
    assert!(page["next_cursor"].is_null(), "{page}");
    assert!(page["merged_branches"].is_array(), "{page}");

    let refs = page["refs"].as_array().expect("graph refs");
    assert!(refs.contains(&json!({ "name": "origin-main", "commit_id": tracking })));
    assert!(refs.contains(&json!({ "name": "main", "commit_id": main })));

    let status = get_json(&server, &reader, "/v1/status").await;
    let fixture = status["repos"]
        .as_array()
        .expect("status repositories")
        .iter()
        .find(|repo| repo["repo_id"] == "fixture")
        .expect("status includes fixture");
    assert_eq!(
        fixture["git_sync"]["tracking_ref"], "origin-main",
        "{fixture}"
    );
    // #194: the resolved `[bridges.git]` target (built-in defaults here) is part of the status.
    assert_eq!(fixture["git_sync"]["remote"], "origin", "{fixture}");
    assert_eq!(fixture["git_sync"]["branch"], "main", "{fixture}");
    assert!(
        fixture["git_sync"].get("config_error").is_none(),
        "{fixture}"
    );
    assert_eq!(fixture["git_sync"]["ahead"], 1, "{fixture}");
    assert_eq!(fixture["git_sync"]["behind"], 0, "{fixture}");
    assert_eq!(fixture.get("policy"), Some(&Value::Null), "{fixture}");
    assert_eq!(
        status["auth_summary"],
        json!({
            "caller_agent_id": "history-reader",
            "caller_role": "read",
            "active_tokens_count": 1,
            "tokens": [{
                "agent_id": "history-reader",
                "role": "read",
                "repos": [ALL_REPOS],
                "allowed_paths": [],
                "denied_paths": [],
            }],
        })
    );

    // `Load older` pages through `next_cursor` without repeating a row.
    let first_url = "/v1/repos/fixture/commits?limit=1&include_merged=true";
    let first = get_json(&server, &reader, first_url).await;
    assert_eq!(first["has_more"], true, "{first}");
    let cursor = first["next_cursor"].as_str().expect("next_cursor");
    let second = get_json(&server, &reader, &format!("{first_url}&cursor={cursor}")).await;
    assert_eq!(second["total_commits"], page["total_commits"], "{second}");
    assert_ne!(
        second["commits"][0]["commit_id"], first["commits"][0]["commit_id"],
        "{second}"
    );

    // Without a DAG key the legacy `log_commits` reply is preserved.
    let legacy = get_json(&server, &reader, "/v1/repos/fixture/commits?limit=5").await;
    assert!(legacy["total_commits"].is_null(), "{legacy}");

    let git = get_json(&server, &reader, "/v1/repos/fixture/git/commits?limit=20").await;
    assert!(git["has_git"].is_boolean(), "{git}");
}

/// `GET path` as `token`, asserting `200 OK`, parsed as JSON.
async fn get_json(server: &TestServer, token: &str, path: &str) -> Value {
    let response = server.request(Method::GET, path, Some(token), None).await;
    json_response(response, StatusCode::OK).await
}

#[tokio::test]
async fn status_reports_ram_breakdown_and_windowed_telemetry() {
    let server = TestServer::new();
    let reader = server.token("status-reader", Role::Read);
    let status = get_json(&server, &reader, "/v1/status?window=1h").await;
    let ram = status["server"].as_object().expect("server RAM breakdown");
    for key in ["server_rss_bytes", "adapters_rss_bytes"] {
        assert!(ram.contains_key(key), "missing server.{key}: {status}");
    }
    assert!(status["server"]["adapter_groups"].is_array(), "{status}");
    let telemetry = &status["telemetry"];
    assert_eq!(telemetry["window"], "1h", "{status}");
    assert!(telemetry["session_count"].is_u64(), "{status}");
    assert!(telemetry["buckets"].is_array(), "{status}");

    let coordination = status["coordination"]
        .as_object()
        .expect("coordination scorecard");
    let fields = [
        "unique_sessions",
        "ttfc_p50_ms",
        "clean_rebase_rate",
        "sibling_reuse_rate",
        "written_symbols_p50",
        "sgp_calls",
        "sgp_first_try_valid_rate",
        "auto_rebase_saves",
        "seam_smell_rate",
        "in_flight_overlap_warnings",
    ];
    assert_eq!(coordination.len(), fields.len());
    for field in fields {
        assert!(
            coordination.contains_key(field),
            "missing coordination.{field}"
        );
    }
    assert_eq!(coordination["unique_sessions"], 0);
}

#[tokio::test]
async fn streamed_folder_upload_resumes_chunks_then_finalizes() {
    let server = TestServer::new();
    let admin = server.token("chunk-admin", Role::Admin);
    let manifest =
        b"[package]\nname = \"chunk-fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n";
    let source = b"pub fn answer() -> u32 { 42 }\n";

    let opened = server
        .request(
            Method::POST,
            "/v1/repos/uploads",
            Some(&admin),
            Some(json!({ "repo_id": "chunked", "init_git": true })),
        )
        .await;
    let session = json_response(opened, StatusCode::CREATED).await;
    let upload_id = session["upload_id"].as_str().expect("upload_id").to_owned();
    let files = format!("/v1/repos/uploads/{upload_id}/files");

    // The manifest arrives in two chunks; the first leaves the file incomplete.
    let split = manifest.len() / 2;
    let total = manifest.len();
    let staged = server
        .request_bytes(
            Method::PUT,
            &format!("{files}?path=Cargo.toml&offset=0&total={total}&final=false"),
            &admin,
            &manifest[..split],
        )
        .await;
    let receipt = json_response(staged, StatusCode::OK).await;
    assert_eq!(receipt["upload_id"], upload_id.as_str(), "{receipt}");
    assert_eq!(receipt["file"]["received_bytes"], split, "{receipt}");
    assert_eq!(receipt["file"]["complete"], false, "{receipt}");

    // A chunk at the wrong offset is refused with the offset to resume from.
    let skipped = server
        .request_bytes(
            Method::PUT,
            &format!("{files}?path=Cargo.toml&offset={total}&total={total}&final=true"),
            &admin,
            b"",
        )
        .await;
    let conflict = json_response(skipped, StatusCode::CONFLICT).await;
    assert_eq!(conflict["error"]["expected_offset"], split, "{conflict}");

    for (path, offset, bytes) in [
        ("Cargo.toml", split, &manifest[split..]),
        ("src/lib.rs", 0, &source[..]),
    ] {
        let total = offset + bytes.len();
        let staged = server
            .request_bytes(
                Method::PUT,
                &format!("{files}?path={path}&offset={offset}&total={total}&final=true"),
                &admin,
                bytes,
            )
            .await;
        let receipt = json_response(staged, StatusCode::OK).await;
        assert_eq!(receipt["file"]["complete"], true, "{path}: {receipt}");
    }

    let finished = server
        .request(
            Method::POST,
            &format!("/v1/repos/uploads/{upload_id}/complete"),
            Some(&admin),
            Some(json!({})),
        )
        .await;
    let receipt = json_response(finished, StatusCode::ACCEPTED).await;
    assert_eq!(receipt["repo_id"], "chunked", "{receipt}");
    assert_eq!(receipt["file_count"], 2, "{receipt}");
    assert_eq!(receipt["import_started"], true, "{receipt}");

    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        loop {
            let progress = get_json(&server, &admin, "/v1/repos/chunked/import-status").await;
            match progress["import"]["state"].as_str() {
                Some("succeeded") => break,
                Some("running") => {
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                }
                _ => assert_eq!(progress["import"]["state"], "succeeded", "{progress}"),
            }
        }
    })
    .await
    .expect("chunked upload import timed out");
    let root = server
        .state
        .registry
        .get_entry("chunked")
        .expect("registered chunked repo")
        .repo_root
        .expect("chunked repo root");
    assert_eq!(
        std::fs::read(root.join("Cargo.toml")).expect("chunked manifest"),
        manifest
    );
    assert_eq!(
        std::fs::read(root.join("src/lib.rs")).expect("chunked source"),
        source
    );
}

fn seed_rust_repo_with_source(server: &TestServer, source: &str) -> (SqliteStore, String, String) {
    let root = server.scratch.path().join("fixture");
    std::fs::create_dir_all(root.join("src")).expect("create Rust fixture source directory");
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"impact-fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .expect("write Rust fixture manifest");
    std::fs::write(root.join("src/lib.rs"), source).expect("write Rust fixture source");
    let imported = server
        .state
        .registry
        .import_repo_with_adapters(
            "fixture",
            &root,
            "seed",
            vec![(
                "rust".to_owned(),
                vec![
                    rust_adapter_bin()
                        .to_str()
                        .expect("Rust adapter path")
                        .to_owned(),
                ],
            )],
        )
        .expect("import Rust fixture");
    let store = SqliteStore::open(imported.entry.db_path, 32).expect("open fixture store");
    let commit = store
        .get_commit(&imported.commit_id)
        .expect("read fixture commit");
    let snapshot = store
        .get_snapshot(&commit.snapshot_id)
        .expect("read fixture snapshot");
    let symbol_id = |name| {
        snapshot
            .symbols
            .values()
            .find(|symbol| symbol.display_name == name)
            .expect("find fixture function")
            .symbol_id
            .clone()
    };
    (store, symbol_id("helper_fn"), symbol_id("caller_fn"))
}

#[tokio::test]
async fn commit_diff_classifies_graph_native_rust_impl_scope_move() {
    let server = TestServer::new();
    let reader = server.token("scope-reader", Role::Read);
    let source = concat!(
        "pub struct Foo;\n\n",
        "impl Foo {\n",
        "    pub fn existing() -> u32 { 1 }\n",
        "}\n\n",
        "pub fn helper_fn() -> u32 { 42 }\n\n",
        "pub fn caller_fn() -> u32 { helper_fn() }\n",
    );
    let (mut store, helper_id, caller_id) = seed_rust_repo_with_source(&server, source);
    let (_, base) = store.head_snapshot("main").expect("read scope move base");
    let parent = base
        .live_symbols()
        .map(|(_, symbol)| symbol)
        .find(|symbol| symbol.display_name == "impl_Foo")
        .expect("find impl Foo");
    let mut helper = base.symbols[&helper_id].clone();
    assert_eq!(helper.parent_id, None);
    helper.parent_id = Some(parent.symbol_id.clone());
    let mut caller = base.symbols[&caller_id].clone();
    caller.body = caller.body.replace("helper_fn()", "Foo::helper_fn()");

    let repo = server
        .state
        .registry
        .open_or_get("fixture")
        .expect("open Rust fixture");
    let adapter = repo.adapter();
    let mut engine = sace_engine::CommitEngine::new(2);
    let tx = engine
        .begin_tx(&mut store, "scope-mover", "main")
        .expect("begin scope move");
    engine
        .stage_write(&store, adapter.as_ref(), tx, helper, BTreeSet::new())
        .expect("stage the formerly free function under the impl");
    let diagnostics = engine
        .stage_write(&store, adapter.as_ref(), tx, caller, BTreeSet::new())
        .expect("stage the adapted caller");
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    let commit = engine
        .commit(&mut store, adapter.as_ref(), tx)
        .expect("commit scope move");

    let diff = get_json(
        &server,
        &reader,
        &format!("/v1/repos/fixture/commits/{}/diff", commit.commit_id),
    )
    .await;
    let scopes = diff["refactors"]["scope_moves"]
        .as_array()
        .expect("scope move list");
    assert_eq!(scopes.len(), 1, "{diff}");
    assert_eq!(scopes[0]["symbol_id"], helper_id);
    assert!(scopes[0]["old_parent"].is_null());
    assert_eq!(scopes[0]["new_parent"], parent.symbol_id);
    let helper = diff["changes"]
        .as_array()
        .expect("commit diff changes")
        .iter()
        .find(|row| row["symbol_id"] == helper_id)
        .expect("scope move row");
    assert_eq!(helper["move_info"]["kind"], "scope_moved");
    assert_eq!(helper["adapted_callers"][0]["symbol_id"], caller_id);
}

#[tokio::test]
async fn export_pr_endpoint_enforces_commit_role_and_returns_report_for_ui() {
    let server = TestServer::new();
    let reader = server.token("ui-reader", Role::Read);
    let committer = server.token("ui-committer", Role::Commit);

    let remote = server.scratch.path().join("origin.git");
    let root = server.scratch.path().join("fixture");
    std::fs::create_dir(&root).expect("create git fixture root");
    let git = |dir: &Path, args: &[&str]| {
        let out = sace_host::command("git")
            .current_dir(dir)
            .args(args)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout)
            .expect("git stdout utf8")
            .trim()
            .to_owned()
    };
    git(
        server.scratch.path(),
        &["init", "--bare", "-b", "main", "origin.git"],
    );
    git(&root, &["init", "-b", "main"]);
    std::fs::write(root.join("README.md"), "# Original\n\nInitial text.\n")
        .expect("write README.md");
    git(&root, &["add", "--all"]);
    git(
        &root,
        &[
            "-c",
            "user.name=SACE Test",
            "-c",
            "user.email=sace@example.invalid",
            "commit",
            "-m",
            "initial",
        ],
    );
    let remote_str = remote.to_str().expect("remote path");
    git(&root, &["remote", "add", "origin", remote_str]);
    git(&root, &["push", "-u", "origin", "main"]);

    let imported = server
        .state
        .registry
        .import_repo_with_adapters(
            "fixture",
            &root,
            "seed",
            vec![("markdown".to_owned(), vec!["builtin".to_owned()])],
        )
        .expect("import markdown fixture");
    let mut store = SqliteStore::open(imported.entry.db_path, 32).expect("open fixture store");

    let commit = store
        .get_commit(&imported.commit_id)
        .expect("read seed commit");
    let snapshot = store
        .get_snapshot(&commit.snapshot_id)
        .expect("read seed snapshot");
    let section_id = snapshot
        .symbols
        .values()
        .find(|symbol| symbol.display_name == "Original")
        .expect("find Original section")
        .symbol_id
        .clone();
    store
        .cas_ref("feat/export-ui", None, imported.commit_id.clone())
        .expect("create feature branch");
    server.commit_changes(
        &mut store,
        "feat/export-ui",
        &json!([{
            "op": "write_symbol",
            "symbol_id": section_id,
            "body": "# Original\n\nUpdated from UI test.\n",
        }]),
    );

    let payload = json!({
        "ref": "feat/export-ui",
        "title": "UI export smoke test",
        "draft": true,
        "stack": false,
        "dry_run": true,
        "push": false,
        "open_pr": false,
    });

    // Read-only UI tokens get a clean 403 Forbidden envelope.
    let denied = server
        .request(
            Method::POST,
            "/v1/repos/fixture/git/pr",
            Some(&reader),
            Some(payload.clone()),
        )
        .await;
    let denied_body = json_response(denied, StatusCode::FORBIDDEN).await;
    assert_eq!(denied_body["ok"], false, "{denied_body}");
    assert_eq!(denied_body["error"]["code"], "forbidden", "{denied_body}");

    // Commit tokens succeed and return the ExportPrReport consumed by the Export PR modal.
    let ok = server
        .request(
            Method::POST,
            "/v1/repos/fixture/git/pr",
            Some(&committer),
            Some(payload),
        )
        .await;
    let body = json_response(ok, StatusCode::OK).await;
    assert_eq!(body["ok"], true, "{body}");
    assert_eq!(body["repo"], "fixture", "{body}");
    assert_eq!(body["report"]["dry_run"], true, "{body}");
    assert_eq!(body["report"]["pushed"], false, "{body}");
    let slices = body["report"]["slices"]
        .as_array()
        .expect("export PR slices");
    assert_eq!(slices.len(), 1, "{body}");
    assert_eq!(slices[0]["base_branch"], "main", "{body}");
    assert_eq!(slices[0]["files_written"], json!(["README.md"]), "{body}");
    assert!(
        slices[0]["instructions"]
            .as_str()
            .is_some_and(|text| text.contains("Dry run")),
        "{body}"
    );
}

/// #193 / #194: `/v1/status` reports the repo's resolved `[bridges.git]` (the same strict resolver
/// as `export_pr` and `git pull`), so the dashboard's Git row follows `upstream/master` instead of
/// a hard-coded `origin-main`; an invalid `local.toml` is reported, never silently ignored.
#[tokio::test]
async fn status_reports_the_resolved_bridges_git_target() {
    let server = TestServer::new();
    let reader = server.token("target-reader", Role::Read);
    let (mut store, _helper_id, _caller_id) = seed_rust_repo(&server);
    let tracking = store.get_ref("main").expect("fixture main");
    store
        .cas_ref("upstream-master", None, tracking)
        .expect("seed the configured tracking ref");
    let local = server
        .scratch
        .path()
        .join("data")
        .join(sace_sgp::repo_config::local_file_name("fixture"));
    std::fs::write(
        &local,
        "[bridges.git]\nremote = \"upstream\"\nbranch = \"master\"\n",
    )
    .expect("write local.toml");

    let git_sync = |status: &Value| {
        status["repos"]
            .as_array()
            .expect("status repositories")
            .iter()
            .find(|repo| repo["repo_id"] == "fixture")
            .expect("status includes fixture")["git_sync"]
            .clone()
    };
    let status = get_json(&server, &reader, "/v1/status").await;
    let sync = git_sync(&status);
    assert_eq!(sync["remote"], "upstream", "{sync}");
    assert_eq!(sync["branch"], "master", "{sync}");
    assert_eq!(sync["tracking_ref"], "upstream-master", "{sync}");
    assert!(sync.get("config_error").is_none(), "{sync}");
    let branches = status["repos"]
        .as_array()
        .and_then(|repos| repos.iter().find(|repo| repo["repo_id"] == "fixture"))
        .map(|repo| repo["branches"].clone())
        .expect("fixture branches");
    let tracked: Vec<&str> = branches
        .as_array()
        .expect("branch list")
        .iter()
        .filter(|branch| branch["is_tracking"] == true)
        .filter_map(|branch| branch["name"].as_str())
        .collect();
    assert_eq!(tracked, ["upstream-master"], "{branches}");

    std::fs::write(&local, "[bridges.git\n").expect("break local.toml");
    let status = get_json(&server, &reader, "/v1/status").await;
    let sync = git_sync(&status);
    assert_eq!(sync["tracking_ref"], "origin-main", "{sync}");
    assert!(
        sync["config_error"]
            .as_str()
            .is_some_and(|error| error.contains("local.toml")),
        "{sync}"
    );
}
