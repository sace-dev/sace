use sace_server::registry::{RegistryConfig, RepoHandle, RepoRegistry};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const APP: &str =
    "def target():\r\n    return 41\r\n\r\n\r\ndef untouched():\r\n    return target() + 1\r\n";

const README: &[u8] = b"# Layout fixture\r\n\r\nA checkout with Windows line endings.\r\n";
const CONFIG: &[u8] = b"[project]\r\nname = \"layout-fixture\"\r\nversion = \"1.0.0\"\r\n";

const TS_CONFIG: &[u8] =
    b"{\r\n  \"compilerOptions\": {\r\n    \"strict\": true,\r\n    \"noEmit\": true\r\n  },\r\n  \"include\": [\"src\"]\r\n}\r\n";

const TS_MATH: &str = "export function target(): number {\r\n    return 41;\r\n}\r\n";
const TS_CALLER: &str = "import { target } from './math';\r\n\r\nexport function untouched(): number {\r\n    return target() + 1;\r\n}\r\n";

struct Fixture(PathBuf);

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[allow(clippy::unwrap_used, reason = "integration test helper")]
fn git(root: &Path, args: &[&str]) -> Vec<u8> {
    let output = sace_host::command("git")
        .args(["-c", "color.ui=false", "-c", "core.hooksPath=/dev/null"])
        .args(args)
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

#[allow(clippy::panic, clippy::unwrap_used, reason = "integration test helper")]
fn mcp(repo: &RepoHandle, name: &str, arguments: Value) -> Value {
    let mut request = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": name },
    });
    request["params"]["arguments"] = arguments;
    let (response, _, _) =
        repo.mcp()
            .dispatch_runtime_rpc(repo.adapter().as_ref(), "crlf-corpus", &request);
    let response = response.unwrap();
    let content = response
        .pointer("/result/content/0/text")
        .unwrap_or_else(|| {
            panic!("{name}: {response}");
        });
    let envelope: Value = serde_json::from_str(content.as_str().unwrap()).unwrap();
    assert_eq!(envelope["ok"], true, "{name}: {envelope}");
    envelope["result"].clone()
}

#[allow(clippy::unwrap_used, reason = "integration test helper")]
fn init_crlf_checkout(checkout: &Path, files: &[(&str, &[u8])]) -> PathBuf {
    fs::create_dir_all(checkout).unwrap();
    let checkout = sace_host::canonical_plain(checkout).unwrap();
    git(&checkout, &["init", "-q"]);
    git(&checkout, &["config", "core.autocrlf", "true"]);
    git(&checkout, &["config", "user.name", "SACE Test"]);
    git(&checkout, &["config", "user.email", "sace@example.invalid"]);
    for &(rel, bytes) in files {
        let file = checkout.join(rel);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, bytes).unwrap();
    }
    git(&checkout, &["add", "--all"]);
    git(
        &checkout,
        &["-c", "commit.gpgsign=false", "commit", "-qm", "fixture"],
    );
    assert!(git(&checkout, &["status", "--porcelain=v1"]).is_empty());
    for &(rel, bytes) in files {
        assert_eq!(fs::read(checkout.join(rel)).unwrap(), bytes, "{rel}");
    }
    checkout
}

#[allow(clippy::unwrap_used, reason = "integration test helper")]
fn assert_diff_hunk(checkout: &Path, path: &str, expected_hunk: &[u8]) {
    let diff = git(
        checkout,
        &[
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-indent-heuristic",
            "-U0",
            "--",
            path,
        ],
    );
    let diff = String::from_utf8(diff).unwrap();
    let hunk = diff
        .lines()
        .position(|line| line.starts_with("@@"))
        .unwrap();
    let offset = diff
        .split_inclusive('\n')
        .take(hunk)
        .map(str::len)
        .sum::<usize>();
    assert_eq!(&diff.as_bytes()[offset..], expected_hunk);
}

#[allow(clippy::unwrap_used, reason = "integration test helper")]
fn assert_comment_only_probe_clean(repo: &RepoHandle, symbol_id: &Value, old: &str, new: &str) {
    let tx = mcp(repo, "begin_tx", json!({}))["tx_id"].clone();
    mcp(
        repo,
        "replace_in_symbol",
        json!({ "tx_id": tx, "symbol_id": symbol_id, "old": old, "new": new }),
    );
    let preview = mcp(repo, "preview_tx", json!({ "tx_id": tx }));
    assert_eq!(preview["would_commit"], true, "{preview}");
    assert_eq!(preview["diagnostics"], json!([]), "{preview}");
    mcp(repo, "abort", json!({ "tx_id": tx }));
}

fn has_ts_checker_on_path() -> bool {
    ["tsgo", "tsc"]
        .into_iter()
        .any(|bin| sace_host::resolve_program(bin, None).is_some())
}

#[test]
fn crlf_checkout_import_edit_and_surgical_export() {
    let fixture =
        Fixture(std::env::temp_dir().join(format!("sace-layout-crlf-{}", std::process::id())));
    let checkout = init_crlf_checkout(
        &fixture.0.join("checkout"),
        &[
            ("app.py", APP.as_bytes()),
            ("README.md", README),
            ("pyproject.toml", CONFIG),
        ],
    );

    let mut config = RegistryConfig::new(fixture.0.join("data"));
    config.compiler.max_workers = 1;
    let registry = RepoRegistry::open(config, Arc::new(sace_mcp::SystemClock)).unwrap();
    let adapter =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../adapters/py/sace_adapter_py.py");
    registry
        .import_repo_with_adapters(
            "fixture",
            &checkout,
            "seed",
            vec![
                (
                    "python".to_owned(),
                    vec![
                        sace_host::resolve_python(None)
                            .unwrap()
                            .to_string_lossy()
                            .into_owned(),
                        "-B".to_owned(),
                        adapter.to_string_lossy().into_owned(),
                    ],
                ),
                ("markdown".to_owned(), vec!["builtin".to_owned()]),
                ("config".to_owned(), vec!["builtin".to_owned()]),
            ],
        )
        .unwrap();
    let repo = registry.open_or_get("fixture").unwrap();
    let base = mcp(&repo, "head", json!({}))["commit_id"].clone();
    let outline = mcp(&repo, "read_container", json!({ "path": "app.py" }));
    let symbols = outline["outline"].as_array().unwrap();
    let symbol_id = |name: &str| {
        symbols
            .iter()
            .find(|symbol| symbol["name"] == name)
            .unwrap()["symbol_id"]
            .clone()
    };
    let target = symbol_id("target");
    let untouched = json!({ "symbol_id": symbol_id("untouched") });
    let before = mcp(&repo, "read_symbol", untouched.clone())["symbol"]["body"].clone();
    assert!(before.as_str().unwrap().contains("return target() + 1"));
    let tx = mcp(&repo, "begin_tx", json!({}))["tx_id"].clone();
    mcp(
        &repo,
        "replace_in_symbol",
        json!({ "tx_id": tx, "symbol_id": target, "old": "return 41", "new": "return 42" }),
    );
    mcp(
        &repo,
        "commit",
        json!({ "tx_id": tx, "message": "Edit target" }),
    );
    assert_eq!(
        mcp(&repo, "read_symbol", untouched)["symbol"]["body"],
        before
    );
    mcp(
        &repo,
        "export_git",
        json!({ "out_dir": checkout, "base_ref": base, "surgical": true }),
    );

    let expected = APP.replace("return 41", "return 42");
    assert_eq!(
        fs::read(checkout.join("app.py")).unwrap(),
        expected.as_bytes()
    );
    assert_eq!(fs::read(checkout.join("README.md")).unwrap(), README);
    assert_eq!(fs::read(checkout.join("pyproject.toml")).unwrap(), CONFIG);
    assert_eq!(
        git(&checkout, &["status", "--porcelain=v1"]),
        b" M app.py\n"
    );
    assert_diff_hunk(
        &checkout,
        "app.py",
        b"@@ -2 +2 @@ def target():\n-    return 41\n+    return 42\n",
    );
}

#[test]
fn crlf_checkout_python_builtin_round_trip() {
    let fixture = Fixture(std::env::temp_dir().join(format!(
        "sace-layout-crlf-py-builtin-{}",
        std::process::id()
    )));
    let checkout = init_crlf_checkout(
        &fixture.0.join("checkout"),
        &[
            ("app.py", APP.as_bytes()),
            ("README.md", README),
            ("pyproject.toml", CONFIG),
        ],
    );

    let mut config = RegistryConfig::new(fixture.0.join("data"));
    config.compiler.max_workers = 1;
    let registry = RepoRegistry::open(config, Arc::new(sace_mcp::SystemClock)).unwrap();
    registry
        .import_repo_with_adapters(
            "fixture",
            &checkout,
            "seed",
            vec![
                ("python".to_owned(), vec!["builtin".to_owned()]),
                ("markdown".to_owned(), vec!["builtin".to_owned()]),
                ("config".to_owned(), vec!["builtin".to_owned()]),
            ],
        )
        .unwrap();
    let repo = registry.open_or_get("fixture").unwrap();
    let base = mcp(&repo, "head", json!({}))["commit_id"].clone();
    let outline = mcp(&repo, "read_container", json!({ "path": "app.py" }));
    assert_eq!(outline["language"], "python", "{outline}");
    let symbols = outline["outline"].as_array().unwrap();
    let symbol_id = |name: &str| {
        symbols
            .iter()
            .find(|symbol| symbol["name"] == name)
            .unwrap()["symbol_id"]
            .clone()
    };
    let target = symbol_id("target");
    let untouched_id = symbol_id("untouched");
    let before =
        mcp(&repo, "read_symbol", json!({ "symbol_id": untouched_id }))["symbol"]["body"].clone();
    assert!(before.as_str().unwrap().contains("return target() + 1"));

    assert_comment_only_probe_clean(
        &repo,
        &untouched_id,
        "return target() + 1",
        "# layout-corpus probe\r\n    return target() + 1",
    );

    let tx = mcp(&repo, "begin_tx", json!({}))["tx_id"].clone();
    mcp(
        &repo,
        "replace_in_symbol",
        json!({ "tx_id": tx, "symbol_id": target, "old": "return 41", "new": "return 42" }),
    );
    let preview = mcp(&repo, "preview_tx", json!({ "tx_id": tx }));
    assert_eq!(preview["would_commit"], true, "{preview}");
    assert_eq!(preview["diagnostics"], json!([]), "{preview}");
    mcp(
        &repo,
        "commit",
        json!({ "tx_id": tx, "message": "Edit target (python=builtin)" }),
    );
    assert_eq!(
        mcp(&repo, "read_symbol", json!({ "symbol_id": untouched_id }))["symbol"]["body"],
        before
    );
    let export = mcp(
        &repo,
        "export_git",
        json!({ "out_dir": checkout, "base_ref": base, "surgical": true }),
    );
    assert_eq!(export["files_written"], json!(["app.py"]), "{export}");

    let expected = APP.replace("return 41", "return 42");
    assert_eq!(
        fs::read(checkout.join("app.py")).unwrap(),
        expected.as_bytes()
    );
    assert_eq!(fs::read(checkout.join("README.md")).unwrap(), README);
    assert_eq!(fs::read(checkout.join("pyproject.toml")).unwrap(), CONFIG);
    assert_eq!(
        git(&checkout, &["status", "--porcelain=v1"]),
        b" M app.py\n"
    );
    assert_diff_hunk(
        &checkout,
        "app.py",
        b"@@ -2 +2 @@ def target():\n-    return 41\n+    return 42\n",
    );
}

#[test]
fn crlf_checkout_typescript_builtin_round_trip() {
    let shared_node_modules =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../adapters/ts/node_modules");
    if !has_ts_checker_on_path() && !shared_node_modules.is_dir() {
        eprintln!(
            "skipping crlf-ts-builtin: neither tsgo/tsc on PATH nor {}",
            shared_node_modules.display()
        );
        return;
    }
    let fixture = Fixture(std::env::temp_dir().join(format!(
        "sace-layout-crlf-ts-builtin-{}",
        std::process::id()
    )));
    let checkout = init_crlf_checkout(
        &fixture.0.join("checkout"),
        &[
            ("tsconfig.json", TS_CONFIG),
            ("src/math.ts", TS_MATH.as_bytes()),
            ("src/caller.ts", TS_CALLER.as_bytes()),
            ("README.md", README),
        ],
    );
    if !has_ts_checker_on_path() && shared_node_modules.is_dir() {
        let exclude = checkout.join(".git/info/exclude");
        let mut body = fs::read_to_string(&exclude).unwrap_or_default();
        body.push_str("\nnode_modules/\n");
        fs::write(&exclude, body).unwrap();
        sace_host::link_any(&shared_node_modules, &checkout.join("node_modules")).unwrap();
    }

    let mut config = RegistryConfig::new(fixture.0.join("data"));
    config.compiler.max_workers = 1;
    let registry = RepoRegistry::open(config, Arc::new(sace_mcp::SystemClock)).unwrap();
    registry
        .import_repo_with_adapters(
            "fixture",
            &checkout,
            "seed",
            vec![
                ("typescript".to_owned(), vec!["builtin".to_owned()]),
                ("markdown".to_owned(), vec!["builtin".to_owned()]),
                ("config".to_owned(), vec!["builtin".to_owned()]),
            ],
        )
        .unwrap();
    let repo = registry.open_or_get("fixture").unwrap();
    let base = mcp(&repo, "head", json!({}))["commit_id"].clone();

    let caller_outline = mcp(&repo, "read_container", json!({ "path": "src/caller.ts" }));
    assert_eq!(caller_outline["language"], "typescript", "{caller_outline}");
    let untouched_id = caller_outline["outline"]
        .as_array()
        .unwrap()
        .iter()
        .find(|symbol| symbol["name"] == "untouched")
        .unwrap()["symbol_id"]
        .clone();
    let before =
        mcp(&repo, "read_symbol", json!({ "symbol_id": untouched_id }))["symbol"]["body"].clone();
    assert_comment_only_probe_clean(
        &repo,
        &untouched_id,
        "return target() + 1;",
        "/* layout-corpus probe */ return target() + 1;",
    );

    let math_outline = mcp(&repo, "read_container", json!({ "path": "src/math.ts" }));
    assert_eq!(math_outline["language"], "typescript", "{math_outline}");
    let target = math_outline["outline"]
        .as_array()
        .unwrap()
        .iter()
        .find(|symbol| symbol["name"] == "target")
        .unwrap()["symbol_id"]
        .clone();

    let tx = mcp(&repo, "begin_tx", json!({}))["tx_id"].clone();
    mcp(
        &repo,
        "replace_in_symbol",
        json!({ "tx_id": tx, "symbol_id": target, "old": "return 41;", "new": "return 42;" }),
    );
    let preview = mcp(&repo, "preview_tx", json!({ "tx_id": tx }));
    assert_eq!(preview["would_commit"], true, "{preview}");
    assert_eq!(preview["diagnostics"], json!([]), "{preview}");
    mcp(
        &repo,
        "commit",
        json!({ "tx_id": tx, "message": "Edit target (typescript=builtin)" }),
    );
    assert_eq!(
        mcp(&repo, "read_symbol", json!({ "symbol_id": untouched_id }))["symbol"]["body"],
        before
    );
    let export = mcp(
        &repo,
        "export_git",
        json!({ "out_dir": checkout, "base_ref": base, "surgical": true }),
    );
    assert_eq!(export["files_written"], json!(["src/math.ts"]), "{export}");

    let expected = TS_MATH.replace("return 41;", "return 42;");
    assert_eq!(
        fs::read(checkout.join("src/math.ts")).unwrap(),
        expected.as_bytes()
    );
    assert_eq!(
        fs::read(checkout.join("src/caller.ts")).unwrap(),
        TS_CALLER.as_bytes()
    );
    assert_eq!(fs::read(checkout.join("tsconfig.json")).unwrap(), TS_CONFIG);
    assert_eq!(fs::read(checkout.join("README.md")).unwrap(), README);
    assert_eq!(
        git(&checkout, &["status", "--porcelain=v1"]),
        b" M src/math.ts\n"
    );
    assert_diff_hunk(
        &checkout,
        "src/math.ts",
        b"@@ -2 +2 @@ export function target(): number {\n-    return 41;\n+    return 42;\n",
    );
}
