//! Multi-app PHP/Laravel monorepo layout corpus (#136 / #40).
//!
//! Models a repository with two sibling Laravel applications (`apps/billing/` and `apps/admin/`),
//! each with its own `composer.json` PSR-4 autoload map, `bootstrap/app.php`, `routes/api.php`,
//! distinct domain namespaces (`Billing\` vs `Admin\`), Blade templates, and an identically named
//! `App\Http\Controllers\ProjectController` (#40), plus git-ignored Laravel cache outputs.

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

const BILLING_CONTROLLER: &str = "apps/billing/app/Http/Controllers/ProjectController.php";
const ADMIN_CONTROLLER: &str = "apps/admin/app/Http/Controllers/ProjectController.php";
const BILLING_ROUTES: &str = "apps/billing/routes/api.php";
const ADMIN_ROUTES: &str = "apps/admin/routes/api.php";
const ADMIN_AUDIT: &str = "apps/admin/src/AuditLog.php";
const ADMIN_VIEW: &str = "apps/admin/resources/views/dashboard.blade.php";
const BILLING_COMPILED_CACHE: &str = "apps/billing/storage/framework/views/compiled.php";
const ADMIN_BOOTSTRAP_CACHE: &str = "apps/admin/bootstrap/cache/packages.php";

const TRACKED_FILES: &[(&str, &str)] = &[
    (
        ".gitignore",
        "apps/*/storage/framework/views/\napps/*/bootstrap/cache/\n",
    ),
    (
        "apps/billing/composer.json",
        "{\n  \"name\": \"example/billing\",\n  \"require\": {\n    \"laravel/framework\": \"^11.0\"\n  },\n  \"autoload\": {\n    \"psr-4\": {\n      \"App\\\\\": \"app/\",\n      \"Billing\\\\\": \"src/\"\n    }\n  }\n}\n",
    ),
    (
        "apps/billing/bootstrap/app.php",
        "<?php\n\nuse Illuminate\\Foundation\\Application;\n\nreturn Application::configure(basePath: dirname(__DIR__))\n    ->withRouting(\n        api: __DIR__.'/../routes/api.php',\n    )->create();\n",
    ),
    (
        BILLING_ROUTES,
        "<?php\n\nuse App\\Http\\Controllers\\ProjectController;\nuse Illuminate\\Support\\Facades\\Route;\n\nRoute::get('/projects', [ProjectController::class, 'index'])->name('billing.projects.index');\n",
    ),
    (
        BILLING_CONTROLLER,
        "<?php\n\nnamespace App\\Http\\Controllers;\n\nclass ProjectController\n{\n    public function index(): string\n    {\n        return 'billing-v1';\n    }\n}\n",
    ),
    (
        "apps/billing/src/Ledger.php",
        "<?php\n\nnamespace Billing;\n\nclass Ledger\n{\n    public function currency(): string\n    {\n        return 'USD';\n    }\n}\n",
    ),
    (
        "apps/billing/resources/views/invoice.blade.php",
        "@extends('layouts.billing')\n@section('content')\n<section>\n  <h1>Billing</h1>\n  <p>Invoice ready</p>\n</section>\n@endsection\n",
    ),
    (
        "apps/admin/composer.json",
        "{\n  \"name\": \"example/admin\",\n  \"require\": {\n    \"laravel/framework\": \"^11.0\"\n  },\n  \"autoload\": {\n    \"psr-4\": {\n      \"App\\\\\": \"app/\",\n      \"Admin\\\\\": \"src/\"\n    }\n  }\n}\n",
    ),
    (
        "apps/admin/bootstrap/app.php",
        "<?php\n\nuse Illuminate\\Foundation\\Application;\n\nreturn Application::configure(basePath: dirname(__DIR__))\n    ->withRouting(\n        api: __DIR__.'/../routes/api.php',\n        apiPrefix: 'admin/v2',\n    )->create();\n",
    ),
    (
        ADMIN_ROUTES,
        "<?php\n\nuse App\\Http\\Controllers\\ProjectController;\nuse Illuminate\\Support\\Facades\\Route;\n\nRoute::get('/projects', [ProjectController::class, 'index'])->name('admin.projects.index');\n",
    ),
    (
        ADMIN_CONTROLLER,
        "<?php\n\nnamespace App\\Http\\Controllers;\n\nclass ProjectController\n{\n    public function index(): string\n    {\n        return 'admin-v1';\n    }\n}\n",
    ),
    (
        ADMIN_AUDIT,
        "<?php\n\nnamespace Admin;\n\nclass AuditLog\n{\n    public function channel(): string\n    {\n        return 'audit';\n    }\n}\n",
    ),
    (
        ADMIN_VIEW,
        "@extends('layouts.admin')\n@section('content')\n<section>\n  <h1>Admin</h1>\n  <p>Operations view</p>\n</section>\n@endsection\n",
    ),
];

const IGNORED_CACHE_FILES: &[(&str, &str)] = &[
    (BILLING_COMPILED_CACHE, "<?php echo 'compiled view';\n"),
    (ADMIN_BOOTSTRAP_CACHE, "<?php return [];\n"),
];

fn git(root: &Path, args: &[&str]) -> Vec<u8> {
    let output = sace_host::command("git")
        .current_dir(root)
        .args(["-c", "core.autocrlf=false", "-c", "commit.gpgsign=false"])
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

fn seed_laravel_monorepo(root: &Path) {
    for &(path, source) in TRACKED_FILES {
        let file = root.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, source).unwrap();
    }
    for &(path, source) in IGNORED_CACHE_FILES {
        let file = root.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, source).unwrap();
    }
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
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
    assert!(git(root, &["status", "--porcelain=v1"]).is_empty());
}

struct McpClient {
    router: Router,
    token: String,
    session: String,
}

impl McpClient {
    fn start(root: &Path, data: PathBuf, adapters: Vec<(String, Vec<String>)>) -> Self {
        let repo = registry::RepoRegistry::open(
            registry::RegistryConfig::new(data.clone()),
            Arc::new(sace_sgp::SystemClock),
        )
        .unwrap();
        repo.import_repo_with_adapters("laravel", root, "seed", adapters)
            .unwrap();
        let tokens = auth::TokenStore::new();
        let token = tokens
            .mint_token("laravel-editor", auth::Role::Admin, vec!["laravel".into()])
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
        let session = "laravel-sgp-session".to_owned();
        Self {
            router,
            token,
            session,
        }
    }

    async fn post(
        router: &mut Router,
        token: &str,
        session: &str,
        message: Value,
    ) -> (StatusCode, Value) {
        let request = Request::post("/v1/repos/laravel/sgp")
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

    async fn call(&mut self, name: &str, arguments: Value) -> Value {
        let pipeline = sgp_pipeline_for(name, &arguments);
        let (status, reply) =
            Self::post(&mut self.router, &self.token, &self.session, pipeline).await;
        assert_eq!(status, StatusCode::OK, "{name}: {reply}");
        sgp_extract(name, &reply)
    }

    async fn symbol_containing(&mut self, path: &str, needle: &str) -> String {
        let outline = self.call("read_container", json!({ "path": path })).await;
        let mut found = None;
        for entry in outline["outline"].as_array().unwrap() {
            let id = entry["symbol_id"].as_str().unwrap();
            let read = self.call("read_symbol", json!({ "symbol_id": id })).await;
            if read["symbol"]["body"].as_str().unwrap().contains(needle) {
                assert!(found.replace(id.to_owned()).is_none(), "{outline}");
            }
        }
        found.unwrap_or_else(|| panic!("symbol containing `{needle}` not found in {path}"))
    }

    async fn assert_comment_probe_clean(&mut self, symbol_id: &str, old: &str, new: &str) {
        let tx = self.call("begin_tx", json!({})).await["tx_id"].clone();
        self.call(
            "replace_in_symbol",
            json!({ "tx_id": tx, "symbol_id": symbol_id, "old": old, "new": new }),
        )
        .await;
        let preview = self.call("preview_tx", json!({ "tx_id": tx })).await;
        assert_eq!(preview["would_commit"], true, "{preview}");
        assert_eq!(preview["diagnostics"], json!([]), "{preview}");
        self.call("abort", json!({ "tx_id": tx })).await;
    }

    async fn commit_replace(&mut self, path: &str, symbol_id: &str, old: &str, new: &str) {
        let tx = self.call("begin_tx", json!({})).await["tx_id"].clone();
        self.call(
            "replace_in_symbol",
            json!({ "tx_id": tx, "symbol_id": symbol_id, "old": old, "new": new }),
        )
        .await;
        let preview = self.call("preview_tx", json!({ "tx_id": tx })).await;
        assert_eq!(preview["would_commit"], true, "{preview}");
        assert_eq!(preview["diagnostics"], json!([]), "{preview}");
        self.call(
            "commit",
            json!({ "tx_id": tx, "message": format!("Edit {path}") }),
        )
        .await;
    }

    async fn assert_surgical_export(
        &mut self,
        root: &Path,
        base: &Value,
        edits: &[(&str, &str, &str)],
    ) {
        let diff_args = [
            "diff",
            "--no-ext-diff",
            "--no-color",
            "--binary",
            "HEAD",
            "--",
        ];
        for &(path, old, new) in edits {
            let source = fs::read_to_string(root.join(path)).unwrap();
            assert_eq!(source.matches(old).count(), 1, "{path}");
            fs::write(root.join(path), source.replacen(old, new, 1)).unwrap();
        }
        let expected_diff = git(root, &diff_args);
        assert!(!expected_diff.is_empty());
        for &(path, source) in TRACKED_FILES {
            fs::write(root.join(path), source).unwrap();
        }

        let export = self
            .call(
                "export_git",
                json!({
                    "out_dir": root,
                    "surgical": true,
                    "base_ref": base["commit_id"],
                }),
            )
            .await;
        let mut written = export["files_written"].as_array().unwrap().clone();
        written.sort_by(|left, right| left.as_str().cmp(&right.as_str()));
        let mut expected_paths: Vec<Value> = edits.iter().map(|(path, _, _)| json!(path)).collect();
        expected_paths.sort_by(|left, right| left.as_str().cmp(&right.as_str()));
        assert_eq!(written, expected_paths, "{export}");
        assert_eq!(git(root, &diff_args), expected_diff);

        for &(path, source) in TRACKED_FILES {
            if edits.iter().all(|(edited, _, _)| *edited != path) {
                assert_eq!(
                    fs::read(root.join(path)).unwrap(),
                    source.as_bytes(),
                    "untouched tracked file changed: {path}"
                );
            }
        }
        for &(path, source) in IGNORED_CACHE_FILES {
            assert_eq!(
                fs::read(root.join(path)).unwrap(),
                source.as_bytes(),
                "ignored Laravel cache file changed: {path}"
            );
        }
    }
}

#[tokio::test]
async fn laravel_multi_app_builtin_round_trip() {
    let scratch = Scratch(std::env::temp_dir().join(format!(
        "sace-layout-laravel-builtin-{}",
        std::process::id()
    )));
    let root = scratch.0.join("checkout");
    let data = scratch.0.join("data");
    seed_laravel_monorepo(&root);

    let adapters =
        registry::parse_adapter_specs(&["config=builtin", "html=builtin", "text=builtin:.php"])
            .unwrap();
    let mut mcp = McpClient::start(&root, data, adapters);
    let base = mcp.call("head", json!({})).await;

    let listed = mcp.call("list_containers", json!({})).await;
    let containers = listed["containers"].as_array().unwrap();
    for &(ignored, _) in IGNORED_CACHE_FILES {
        assert!(
            containers.iter().all(|entry| entry["path"] != ignored),
            "ignored cache should not be imported: {ignored}"
        );
    }

    assert_eq!(
        mcp.call(
            "read_container",
            json!({ "path": "apps/billing/composer.json" })
        )
        .await["language"],
        "config"
    );
    assert_eq!(
        mcp.call(
            "read_container",
            json!({ "path": "apps/admin/composer.json" })
        )
        .await["language"],
        "config"
    );
    assert_eq!(
        mcp.call("read_container", json!({ "path": ADMIN_VIEW }))
            .await["language"],
        "html"
    );
    assert_eq!(
        mcp.call("read_container", json!({ "path": BILLING_CONTROLLER }))
            .await["language"],
        "text"
    );

    let admin_ctrl_sym = mcp
        .symbol_containing(ADMIN_CONTROLLER, "return 'admin-v1';")
        .await;
    let admin_ctrl_before = mcp
        .call("read_symbol", json!({ "symbol_id": admin_ctrl_sym }))
        .await["symbol"]
        .clone();
    mcp.assert_comment_probe_clean(
        &admin_ctrl_sym,
        "return 'admin-v1';",
        "// layout-corpus probe\n        return 'admin-v1';",
    )
    .await;

    let billing_ctrl_sym = mcp
        .symbol_containing(BILLING_CONTROLLER, "return 'billing-v1';")
        .await;
    let admin_view_sym = mcp.symbol_containing(ADMIN_VIEW, "Operations view").await;
    mcp.assert_comment_probe_clean(
        &admin_view_sym,
        "<p>Operations view</p>",
        "<!-- layout-corpus probe -->\n  <p>Operations view</p>",
    )
    .await;

    mcp.commit_replace(
        BILLING_CONTROLLER,
        &billing_ctrl_sym,
        "return 'billing-v1';",
        "return 'billing-v2';",
    )
    .await;
    mcp.commit_replace(
        ADMIN_VIEW,
        &admin_view_sym,
        "Operations view",
        "Admin operations view",
    )
    .await;

    assert_eq!(
        mcp.call("read_symbol", json!({ "symbol_id": admin_ctrl_sym }))
            .await["symbol"],
        admin_ctrl_before
    );

    mcp.assert_surgical_export(
        &root,
        &base,
        &[
            (
                BILLING_CONTROLLER,
                "return 'billing-v1';",
                "return 'billing-v2';",
            ),
            (ADMIN_VIEW, "Operations view", "Admin operations view"),
        ],
    )
    .await;
}

fn php_runtime_and_adapter() -> Option<(PathBuf, PathBuf)> {
    let php = sace_host::resolve_program("php", None)?;
    let adapter_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../adapters/php");
    if !adapter_dir.join("vendor/autoload.php").is_file() {
        return None;
    }
    let bin = adapter_dir.join("bin/sace-adapter-php");
    if !bin.is_file() {
        return None;
    }
    let version = sace_host::command(&php)
        .args(["-r", "echo PHP_VERSION_ID >= 80100 ? 'ok' : 'old';"])
        .output()
        .ok()?;
    if !version.status.success() || version.stdout != b"ok" {
        return None;
    }
    Some((php, bin))
}

#[tokio::test]
async fn laravel_multi_app_php_adapter_round_trip() {
    let Some((php, adapter_bin)) = php_runtime_and_adapter() else {
        eprintln!(
            "skipping laravel-php-adapter: requires php >= 8.1 on PATH and adapters/php/vendor/autoload.php"
        );
        return;
    };

    let scratch = Scratch(
        std::env::temp_dir().join(format!("sace-layout-laravel-php-{}", std::process::id())),
    );
    let root = scratch.0.join("checkout");
    let data = scratch.0.join("data");
    seed_laravel_monorepo(&root);

    let adapters = vec![
        (
            "php".to_owned(),
            vec![
                php.to_string_lossy().into_owned(),
                adapter_bin.to_string_lossy().into_owned(),
            ],
        ),
        ("config".to_owned(), vec!["builtin".to_owned()]),
        ("html".to_owned(), vec!["builtin".to_owned()]),
    ];
    let mut mcp = McpClient::start(&root, data, adapters);
    let base = mcp.call("head", json!({})).await;

    let billing_outline = mcp
        .call("read_container", json!({ "path": BILLING_CONTROLLER }))
        .await;
    assert_eq!(billing_outline["language"], "php", "{billing_outline}");
    let admin_outline = mcp
        .call("read_container", json!({ "path": ADMIN_CONTROLLER }))
        .await;
    assert_eq!(admin_outline["language"], "php", "{admin_outline}");

    // #40 regression check: sibling Laravel apps declaring the same controller FQCN must
    // resolve route edges to their own app's controller symbol, never across app roots.
    let billing_route_sym = mcp.symbol_containing(BILLING_ROUTES, "/projects").await;
    let admin_route_sym = mcp.symbol_containing(ADMIN_ROUTES, "/projects").await;
    let billing_route_deps = mcp
        .call("read_symbol", json!({ "symbol_id": billing_route_sym }))
        .await["symbol"]["dependencies"]
        .clone();
    let admin_route_deps = mcp
        .call("read_symbol", json!({ "symbol_id": admin_route_sym }))
        .await["symbol"]["dependencies"]
        .clone();
    assert!(
        billing_route_deps.to_string().contains("apps_billing")
            && !billing_route_deps.to_string().contains("apps_admin"),
        "billing route must resolve inside apps/billing (#40): {billing_route_deps}"
    );
    assert!(
        admin_route_deps.to_string().contains("apps_admin")
            && !admin_route_deps.to_string().contains("apps_billing"),
        "admin route must resolve inside apps/admin (#40): {admin_route_deps}"
    );

    let audit_sym = mcp.symbol_containing(ADMIN_AUDIT, "return 'audit';").await;
    mcp.assert_comment_probe_clean(
        &audit_sym,
        "return 'audit';",
        "// layout-corpus probe\n        return 'audit';",
    )
    .await;

    let billing_ctrl_sym = mcp
        .symbol_containing(BILLING_CONTROLLER, "return 'billing-v1';")
        .await;
    mcp.commit_replace(
        BILLING_CONTROLLER,
        &billing_ctrl_sym,
        "return 'billing-v1';",
        "return 'billing-v2';",
    )
    .await;

    mcp.assert_surgical_export(
        &root,
        &base,
        &[(
            BILLING_CONTROLLER,
            "return 'billing-v1';",
            "return 'billing-v2';",
        )],
    )
    .await;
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
