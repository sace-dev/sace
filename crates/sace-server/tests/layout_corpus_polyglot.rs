//! Multi-app repository round-trip corpus.

#![allow(clippy::unwrap_used, clippy::panic, reason = "integration test helper")]

use axum::{Router, body::Body};
use http::{Request, StatusCode};
use http_body_util::BodyExt as _;
use sace_server::{AppState, ServerConfig, auth, build_router, metrics, registry};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};
use tower_service::Service as _;

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn git(root: &Path, args: &[&str]) -> Vec<u8> {
    let output = sace_host::command("git")
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

async fn post(
    router: &mut Router,
    token: &str,
    session: &str,
    message: Value,
) -> (StatusCode, Value) {
    let request = Request::post("/v1/repos/layout/sgp")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .header("x-sace-session", session)
        .body(Body::from(message.to_string()))
        .unwrap();
    let response = router.call(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap())
}

async fn tool(
    router: &mut Router,
    token: &str,
    session: &str,
    name: &str,
    arguments: Value,
) -> Value {
    let pipeline = sgp_pipeline_for(name, &arguments);
    let (status, reply) = post(router, token, session, pipeline).await;
    assert_eq!(status, StatusCode::OK, "{name}: {reply}");
    sgp_extract(name, &reply)
}

fn layout_sgp_with_adapters(
    root: &Path,
    data: PathBuf,
    adapters: Vec<(String, Vec<String>)>,
) -> (Router, String, String) {
    let repo = registry::RepoRegistry::open(
        registry::RegistryConfig::new(data.clone()),
        Arc::new(sace_sgp::SystemClock),
    )
    .unwrap();
    repo.import_repo_with_adapters("layout", root, "seed", adapters)
        .unwrap();
    let tokens = auth::TokenStore::new();
    let token = tokens
        .mint_token("layout-editor", auth::Role::Admin, vec!["layout".into()])
        .unwrap()
        .token;
    let router = build_router(AppState::new(
        ServerConfig {
            data_dir: data,
            ..ServerConfig::default()
        },
        Arc::new(tokens),
        Arc::new(repo),
        Arc::new(metrics::ServerMetrics::new()),
    ));
    let session = "polyglot-sgp-session".to_owned();
    (router, token, session)
}

fn layout_sgp(root: &Path, data: PathBuf) -> (Router, String, String) {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../adapters/py/sace_adapter_py.py");
    layout_sgp_with_adapters(
        root,
        data,
        vec![
            (
                "python".into(),
                vec![
                    sace_host::resolve_python(None)
                        .unwrap()
                        .to_string_lossy()
                        .into_owned(),
                    "-B".into(),
                    script.display().to_string(),
                ],
            ),
            ("config".into(), vec!["builtin".into()]),
            ("markdown".into(), vec!["builtin".into()]),
        ],
    )
}

fn seed_checkout(root: &Path, files: &[(&str, &str)]) {
    for &(path, source) in files {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, source).unwrap();
    }
    git(root, &["init", "-q"]);
    git(root, &["add", "--force", "."]);
    git(
        root,
        &[
            "-c",
            "user.name=Corpus Test",
            "-c",
            "user.email=corpus@example.test",
            "commit",
            "-qm",
            "seed",
        ],
    );
}

fn seed_virtualenv(root: &Path, module: &str, source: &str) {
    let module = root.join(module);
    let library = module.parent().unwrap();
    let venv = library.parent().unwrap();
    fs::create_dir_all(library).unwrap();
    fs::write(
        venv.join("pyvenv.cfg"),
        "include-system-site-packages = false\n",
    )
    .unwrap();
    fs::write(module, source).unwrap();
}

async fn assert_comment_only_probe_clean(
    router: &mut Router,
    token: &str,
    session: &str,
    id: &Value,
    old: &str,
    new: &str,
) {
    let tx = tool(router, token, session, "begin_tx", json!({})).await;
    tool(
        router,
        token,
        session,
        "replace_in_symbol",
        json!({
            "tx_id": tx["tx_id"], "symbol_id": id, "old": old, "new": new
        }),
    )
    .await;
    let preview = tool(
        router,
        token,
        session,
        "preview_tx",
        json!({ "tx_id": tx["tx_id"] }),
    )
    .await;
    assert_eq!(preview["would_commit"], true, "{preview}");
    assert_eq!(preview["diagnostics"], json!([]), "{preview}");
    tool(
        router,
        token,
        session,
        "abort",
        json!({ "tx_id": tx["tx_id"] }),
    )
    .await;
}

async fn commit_edit(
    router: &mut Router,
    token: &str,
    session: &str,
    path: &str,
    id: &Value,
    old: &str,
    new: &str,
) {
    let tx = tool(router, token, session, "begin_tx", json!({})).await;
    tool(
        router,
        token,
        session,
        "replace_in_symbol",
        json!({
            "tx_id": tx["tx_id"], "symbol_id": id, "old": old, "new": new
        }),
    )
    .await;
    let preview = tool(
        router,
        token,
        session,
        "preview_tx",
        json!({ "tx_id": tx["tx_id"] }),
    )
    .await;
    assert_eq!(preview["would_commit"], true, "{preview}");
    assert_eq!(preview["diagnostics"], json!([]), "{preview}");
    tool(
        router,
        token,
        session,
        "commit",
        json!({
            "tx_id": tx["tx_id"], "message": format!("Edit {path}")
        }),
    )
    .await;
}

#[tokio::test]
async fn multi_app_polyglot_round_trip() {
    let scratch =
        Scratch(std::env::temp_dir().join(format!("sace-layout-polyglot-{}", std::process::id())));
    let root = scratch.0.join("checkout");
    let data = scratch.0.join("data");
    let python = "backend/api/service.py";
    let venv = "backend/api/.venv/lib/ignored.py";
    let readme = "apps/portal/README.md";
    let files = [
        (
            python,
            "def greeting():\n    return 'hello'\n\n\ndef health():\n    return 'ok'\n",
        ),
        (
            "apps/billing/composer.json",
            "{\n  \"name\": \"example/billing\"\n}\n",
        ),
        (
            "apps/portal/composer.json",
            "{\n  \"name\": \"example/portal\"\n}\n",
        ),
        (
            "apps/billing/README.md",
            "# Billing\n\nInvoice processing.\n",
        ),
        (readme, "# Portal\n\nAccount dashboard.\n"),
    ];
    seed_checkout(&root, &files);
    seed_virtualenv(&root, venv, "def virtualenv_only():\n    return True\n");

    let (mut router, token, session) = layout_sgp(&root, data);
    let session = session.as_str();

    let base = tool(&mut router, &token, session, "head", json!({})).await;
    let imported = tool(&mut router, &token, session, "list_containers", json!({})).await;
    let containers = imported["containers"].as_array().unwrap();
    assert_eq!(containers.len(), files.len(), "{imported}");
    assert!(
        containers.iter().all(|entry| entry["path"] != venv),
        "{imported}"
    );
    let mut untouched = Vec::new();
    let mut staged_edits = Vec::new();
    let edits = [
        (python, "greeting", "'hello'", "'welcome'"),
        (
            readme,
            "Portal",
            "Account dashboard.",
            "Customer dashboard.",
        ),
    ];
    for (path, _) in files {
        let outline = tool(
            &mut router,
            &token,
            session,
            "read_container",
            json!({"path": path}),
        )
        .await;
        let symbols = outline["outline"].as_array().unwrap();
        assert!(!symbols.is_empty(), "{outline}");
        for symbol in symbols {
            let id = &symbol["symbol_id"];
            if let Some((_, _, old, new)) = edits
                .iter()
                .find(|(edited, name, _, _)| *edited == path && symbol["name"] == *name)
            {
                staged_edits.push((path, id.clone(), *old, *new));
            } else {
                let before = tool(
                    &mut router,
                    &token,
                    session,
                    "read_symbol",
                    json!({"symbol_id": id}),
                )
                .await;
                untouched.push((id.clone(), before["symbol"].clone()));
            }
        }
    }
    assert_eq!(staged_edits.len(), edits.len());
    for (path, id, old, new) in staged_edits {
        commit_edit(&mut router, &token, session, path, &id, old, new).await;
    }
    for (id, expected) in untouched {
        let current = tool(
            &mut router,
            &token,
            session,
            "read_symbol",
            json!({"symbol_id": id}),
        )
        .await;
        assert_eq!(current["symbol"], expected, "{id}");
    }

    assert_export(&mut router, &token, session, &root, &base, &files, &edits).await;
}

#[tokio::test]
async fn multi_app_python_builtin_round_trip() {
    let scratch = Scratch(std::env::temp_dir().join(format!(
        "sace-layout-polyglot-py-builtin-{}",
        std::process::id()
    )));
    let root = scratch.0.join("checkout");
    let data = scratch.0.join("data");
    let api_service = "backend/api/service.py";
    let api_helpers = "backend/api/helpers.py";
    let api_venv = "backend/api/.venv/lib/ignored.py";
    let worker_jobs = "backend/worker/jobs.py";
    let worker_venv = "backend/worker/.venv/lib/worker_ignored.py";
    let readme = "apps/portal/README.md";
    let files = [
        (
            api_service,
            "def greeting():\n    return 'hello'\n\n\ndef health():\n    return 'ok'\n",
        ),
        (
            api_helpers,
            "def format_tag(name: str) -> str:\n    return name.strip().lower()\n",
        ),
        (
            worker_jobs,
            "def run_job(job_id: int) -> int:\n    return job_id + 1\n",
        ),
        (
            "apps/billing/composer.json",
            "{\n  \"name\": \"example/billing\"\n}\n",
        ),
        (
            "apps/portal/composer.json",
            "{\n  \"name\": \"example/portal\"\n}\n",
        ),
        (
            "apps/billing/README.md",
            "# Billing\n\nInvoice processing.\n",
        ),
        (readme, "# Portal\n\nAccount dashboard.\n"),
    ];
    seed_checkout(&root, &files);
    seed_virtualenv(&root, api_venv, "def virtualenv_only():\n    return True\n");
    seed_virtualenv(
        &root,
        worker_venv,
        "def worker_venv_only():\n    return False\n",
    );

    let (mut router, token, session) = layout_sgp_with_adapters(
        &root,
        data,
        vec![
            ("python".into(), vec!["builtin".into()]),
            ("config".into(), vec!["builtin".into()]),
            ("markdown".into(), vec!["builtin".into()]),
        ],
    );
    let session = session.as_str();

    let base = tool(&mut router, &token, session, "head", json!({})).await;
    let imported = tool(&mut router, &token, session, "list_containers", json!({})).await;
    let containers = imported["containers"].as_array().unwrap();
    assert_eq!(containers.len(), files.len(), "{imported}");
    for path in [api_venv, worker_venv] {
        assert!(
            containers.iter().all(|entry| entry["path"] != path),
            "{imported}"
        );
    }

    let mut untouched = Vec::new();
    let mut staged_edits = Vec::new();
    let mut probe_symbol = None;
    let edits = [
        (api_service, "greeting", "'hello'", "'welcome'"),
        (
            readme,
            "Portal",
            "Account dashboard.",
            "Customer dashboard.",
        ),
    ];
    for (path, _) in files {
        let outline = tool(
            &mut router,
            &token,
            session,
            "read_container",
            json!({"path": path}),
        )
        .await;
        if Path::new(path)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("py"))
        {
            assert_eq!(outline["language"], "python", "{outline}");
        }
        let symbols = outline["outline"].as_array().unwrap();
        assert!(!symbols.is_empty(), "{outline}");
        for symbol in symbols {
            let id = &symbol["symbol_id"];
            if path == worker_jobs && symbol["name"] == "run_job" {
                probe_symbol = Some(id.clone());
            }
            if let Some((_, _, old, new)) = edits
                .iter()
                .find(|(edited, name, _, _)| *edited == path && symbol["name"] == *name)
            {
                staged_edits.push((path, id.clone(), *old, *new));
            } else {
                let before = tool(
                    &mut router,
                    &token,
                    session,
                    "read_symbol",
                    json!({"symbol_id": id}),
                )
                .await;
                untouched.push((id.clone(), before["symbol"].clone()));
            }
        }
    }

    assert_comment_only_probe_clean(
        &mut router,
        &token,
        session,
        probe_symbol.as_ref().unwrap(),
        "return job_id + 1",
        "# layout-corpus probe\n    return job_id + 1",
    )
    .await;

    assert_eq!(staged_edits.len(), edits.len());
    for (path, id, old, new) in staged_edits {
        commit_edit(&mut router, &token, session, path, &id, old, new).await;
    }
    for (id, expected) in untouched {
        let current = tool(
            &mut router,
            &token,
            session,
            "read_symbol",
            json!({"symbol_id": id}),
        )
        .await;
        assert_eq!(current["symbol"], expected, "{id}");
    }

    assert_export(&mut router, &token, session, &root, &base, &files, &edits).await;
}

async fn assert_export(
    router: &mut Router,
    token: &str,
    session: &str,
    root: &Path,
    base: &Value,
    files: &[(&str, &str)],
    edits: &[(&str, &str, &str, &str); 2],
) {
    let diff_args = ["diff", "--no-ext-diff", "--no-color", "HEAD", "--"];
    for &(path, _, old, new) in edits {
        let source = fs::read_to_string(root.join(path)).unwrap();
        fs::write(root.join(path), source.replace(old, new)).unwrap();
    }
    let expected_diff = git(root, &diff_args);
    for &(path, source) in files {
        fs::write(root.join(path), source).unwrap();
    }
    let result = tool(
        router,
        token,
        session,
        "export_git",
        json!({
            "out_dir": root, "surgical": true, "base_ref": base["commit_id"]
        }),
    )
    .await;
    let mut written = result["files_written"].as_array().unwrap().clone();
    written.sort_by(|left, right| left.as_str().cmp(&right.as_str()));
    let mut expected_paths = edits.map(|(path, _, _, _)| json!(path));
    expected_paths.sort_by(|left, right| left.as_str().cmp(&right.as_str()));
    assert_eq!(written, expected_paths, "{result}");
    assert_eq!(git(root, &diff_args), expected_diff);
    for &(path, source) in files {
        if edits.iter().all(|(edited, _, _, _)| *edited != path) {
            assert_eq!(
                fs::read(root.join(path)).unwrap(),
                source.as_bytes(),
                "{path}"
            );
        }
    }
}

fn sgp_pipeline_for(name: &str, args: &Value) -> Value {
    let tx_id = args.get("tx_id").and_then(Value::as_u64);
    let tx_block = |id: Option<u64>| match id {
        Some(t) => json!({ "tx_id": t, "keep_tx_on_error": true }),
        None => json!({ "ref": "main", "keep_tx_on_error": true }),
    };
    match name {
        "head" => json!({ "steps": [{ "op": "head" }] }),
        "list_containers" => json!({ "steps": [{ "op": "list" }] }),
        "read_container" => {
            let mut step = json!({
                "op": "read",
                "targets": [args["path"]],
                "scope": "file",
            });
            if args
                .get("include_bodies")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                step["bodies"] = json!(true);
            }
            json!({ "steps": [step] })
        }
        "read_symbol" => json!({ "steps": [{ "op": "read", "targets": [args["symbol_id"]] }] }),
        "begin_tx" => json!({
            "tx": { "ref": args.get("ref").and_then(Value::as_str).unwrap_or("main"), "keep_tx_on_error": true },
            "steps": [{ "op": "preview" }]
        }),
        "replace_in_symbol" => json!({
            "tx": tx_block(tx_id),
            "steps": [{
                "op": "edit",
                "target": args["symbol_id"],
                "old": args["old"],
                "new": args["new"],
            }]
        }),
        "preview_tx" => json!({
            "tx": tx_block(tx_id),
            "steps": [{ "op": "preview" }]
        }),
        "commit" => json!({
            "tx": tx_block(tx_id),
            "steps": [{ "op": "commit", "message": args.get("message").and_then(Value::as_str).unwrap_or("commit") }]
        }),
        "abort" => json!({
            "tx": tx_block(tx_id),
            "steps": [{ "op": "abort" }]
        }),
        "export_git" => {
            let mut step = args.as_object().cloned().unwrap_or_default();
            step.insert("op".into(), json!("export_git"));
            json!({ "steps": [Value::Object(step)] })
        }
        other => panic!("unexpected corpus op: {other} ({args})"),
    }
}

fn sgp_extract(name: &str, reply: &Value) -> Value {
    assert_eq!(reply["ok"], true, "{name}: {reply}");
    if name == "begin_tx" {
        return json!({ "tx_id": reply["result"]["tx_id"] });
    }
    let step = &reply["result"]["steps"][0]["result"];
    match name {
        "read_container" => step["containers"][0].clone(),
        "read_symbol" => step["symbols"][0].clone(),
        _ => step.clone(),
    }
}
