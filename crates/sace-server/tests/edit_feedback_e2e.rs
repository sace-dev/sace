//! What an agent sees through `/v1/repos/{repo}/sgp` when an edit quotes the file view, and when
//! a commit has several problems at once.

#![allow(clippy::expect_used, reason = "integration test helper")]

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt as _;
use sace_server::auth::{ALL_REPOS, Role, TokenStore};
use sace_server::metrics::ServerMetrics;
use sace_server::registry::{RegistryConfig, RepoRegistry};
use sace_server::{AppState, ServerConfig, build_router};
use sace_sgp::SystemClock;
use serde_json::{Value, json};
use std::sync::Arc;
use tower::ServiceExt as _;

const CONFIG: &str = "[policy]\nenforcement = \"error\"\norphan_symbols = true\n\
                      duplicate_helpers = false\n";

const APP: &str = "\
class App:
    def text(self):
        first = \"\"\"
        kept
    \"\"\"
        return first

    def other(self):
        return 1
";

struct Server {
    router: Router,
    token: String,
    _scratch: sace_host::ScratchDir,
}

impl Server {
    fn boot() -> Self {
        let scratch = sace_host::ScratchDir::new("sace-edit-feedback").expect("scratch dir");
        let data_dir = scratch.path().join("data");
        let root = scratch.path().join("fixture");
        std::fs::create_dir(&root).expect("fixture root");
        std::fs::write(root.join("sace.toml"), CONFIG).expect("sace.toml");
        std::fs::write(root.join("app.py"), APP).expect("app.py");
        let mut config = RegistryConfig::new(data_dir.clone());
        config.compiler.max_workers = 1;
        let registry = RepoRegistry::open(config, Arc::new(SystemClock)).expect("registry");
        let adapters = [("python", "builtin"), ("text", "builtin:**")]
            .map(|(language, command)| (language.to_owned(), vec![command.to_owned()]));
        registry
            .import_repo_with_adapters("fixture", &root, "seed", adapters.to_vec())
            .expect("import");
        let state = AppState::new(
            ServerConfig {
                data_dir,
                ..ServerConfig::default()
            },
            Arc::new(TokenStore::new()),
            Arc::new(registry),
            Arc::new(ServerMetrics::new()),
        );
        let token = state
            .auth
            .mint_token("agent", Role::Admin, vec![ALL_REPOS.to_owned()])
            .expect("token")
            .token;
        Self {
            router: build_router(state),
            token,
            _scratch: scratch,
        }
    }

    /// Run `steps`, keeping the transaction when one fails.
    async fn run(&self, tx: &Value, steps: Value) -> (StatusCode, Value) {
        let mut block = json!({ "auto_abort_on_error": false });
        if !tx.is_null() {
            block["tx_id"] = tx.clone();
        }
        let request = Request::post("/v1/repos/fixture/sgp")
            .header(header::AUTHORIZATION, format!("Bearer {}", self.token))
            .header(header::CONTENT_TYPE, "application/json")
            .header("X-Sace-Session", "edit-feedback")
            .body(Body::from(
                json!({ "tx": block, "steps": steps }).to_string(),
            ))
            .expect("request");
        let reply = self.router.clone().oneshot(request).await.expect("reply");
        let status = reply.status();
        let bytes = reply.into_body().collect().await.expect("body").to_bytes();
        (status, serde_json::from_slice(&bytes).expect("json"))
    }

    /// The result of one edit of `app.py`, and the file when it was made.
    async fn edit(&self, old: &str, new: &str) -> Result<String, String> {
        let edit = json!({ "op": "edit", "path": "app.py", "old": old, "new": new });
        let (_, staged) = self.run(&Value::Null, json!([edit])).await;
        if staged["ok"] != true {
            return Err(staged.to_string());
        }
        let tx = &staged["result"]["tx_id"];
        let commit = json!([{ "op": "commit", "message": "edit" }]);
        let (_, landed) = self.run(tx, commit).await;
        assert_eq!(landed["ok"], true, "{landed}");
        let read = json!([{ "op": "read", "target": "sym_py_app__App__text" }]);
        let (_, body) = self.run(&Value::Null, read).await;
        Ok(body.to_string())
    }
}

/// `text` as it appears inside a serialized JSON reply.
fn quoted(text: &str) -> String {
    let json = Value::from(text).to_string();
    json.trim_matches('"').to_owned()
}

#[tokio::test]
async fn an_edit_copied_from_the_file_view_keeps_the_spaces_of_literals() {
    let server = Server::boot();
    let read = server
        .edit(
            "    def text(self):\n        first = \"\"\"\n        kept\n",
            "    def text(self):\n        first = \"\"\"\n        kept\n  two\n            twelve\n",
        )
        .await
        .expect("the text is in the file view once");
    assert!(
        read.contains(&quoted("        kept\n  two\n            twelve\n")),
        "{read}"
    );
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "times the search for a deeply indented `old`, which must stay linear"
)]
async fn an_edit_with_an_indentation_the_file_does_not_have_quotes_the_stored_text() {
    let server = Server::boot();
    let deep = " ".repeat(100_000);
    for (old, new) in [
        // Four columns too far right, and four too far left.
        ("            kept\n        \"\"\"\n", "            lost\n"),
        ("    kept\n\"\"\"\n    return first", "    return 2"),
        (&format!("{deep}kept\n{deep}\"\"\""), "lost"),
    ] {
        let started = std::time::Instant::now();
        let refused = server
            .edit(old, new)
            .await
            .expect_err("must not be guessed");
        assert!(
            refused.contains("copy `old` from the stored text") && refused.contains("        kept"),
            "{refused:.2000}"
        );
        let elapsed = started.elapsed();
        assert!(elapsed.as_secs() < 5, "refused after {elapsed:?}");
    }
}

/// The `problems` in `reply` name each of `wanted`.
fn assert_problems(problems: &Value, wanted: &[&str]) {
    let listed: Vec<&str> = problems
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    for part in wanted {
        assert!(
            listed.iter().any(|problem| problem.contains(part)),
            "`{part}` in {listed:#?}"
        );
    }
}

#[tokio::test]
async fn a_refused_commit_lists_every_problem() {
    let server = Server::boot();
    let write = json!([
        { "op": "write_file", "path": "one.py", "content": "def _alone():\n    return 1\n" },
        { "op": "write_file", "path": "two.py", "content": "def _also_alone():\n    return 2\n" },
    ]);
    let (_, staged) = server.run(&Value::Null, write).await;
    assert_eq!(staged["ok"], true, "{staged}");
    let tx = &staged["result"]["tx_id"];
    let preview = json!([{ "op": "preview" }]);
    let commit = json!([{ "op": "commit", "message": "refused" }]);
    let orphans = ["[orphan_symbol] one.py", "[orphan_symbol] two.py"];

    let (_, previewed) = server.run(tx, preview).await;
    assert_eq!(previewed["ok"], true, "not a denial: {previewed}");
    let report = &previewed["result"]["steps"][0]["result"];
    assert_eq!(report["would_commit"], false, "{report}");
    assert_problems(&report["problems"], &orphans);

    let (status, refused) = server.run(tx, commit.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
    let error = &refused["result"]["error"];
    assert_eq!(error["code"], "policy_denied", "{refused}");
    assert_eq!(refused["result"]["tx_alive"], true, "{refused}");
    assert_problems(&error["detail"]["problems"], &orphans);

    // With an invalid `sace.toml` as well, one refusal names all three.
    let config = format!("{CONFIG}\n[nonsense]\n");
    let write = json!([
        { "op": "write_file", "path": "sace.toml", "overwrite": true, "content": config },
    ]);
    let (_, staged) = server.run(tx, write).await;
    assert_eq!(staged["ok"], true, "{staged}");
    let (_, refused) = server.run(tx, commit).await;
    let problems = &refused["result"]["error"]["detail"]["problems"];
    assert_problems(problems, &[orphans[0], orphans[1], "nonsense"]);
}
