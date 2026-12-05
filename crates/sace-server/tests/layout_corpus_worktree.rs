#![allow(clippy::unwrap_used, clippy::panic, reason = "integration test helper")]

use sace_server::registry::{self, RegistryConfig, RepoHandle, RepoRegistry};
use sace_server::sgp_http::SgpBackend as _;
use serde_json::{Value, json};
use std::{fs, path::Path, sync::Arc};

struct Scratch(std::path::PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn git(root: &Path, args: &[&str]) -> String {
    let output = sace_host::command("git")
        .arg("-C")
        .arg(root)
        .args([
            "-c",
            "core.autocrlf=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn call(repo: &RepoHandle, name: &str, arguments: &Value) -> Value {
    let reply = repo
        // via SgpBackend
        .handle_jsonrpc(
            "worktree-corpus",
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": { "name": name, "arguments": arguments },
            }),
        )
        .unwrap();
    let envelope: Value = serde_json::from_str(
        reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("{name}: {reply}")),
    )
    .unwrap();
    assert_eq!(envelope["ok"], true, "{name}: {envelope}");
    envelope["result"].clone()
}

fn run_worktree_round_trip(label: &str, python_adapter: Vec<String>) {
    let scratch = Scratch(std::env::temp_dir().join(format!(
        "sace-layout-worktree-{label}-{}",
        std::process::id()
    )));
    fs::create_dir(&scratch.0).unwrap();
    let primary = scratch.0.join("primary");
    let worktree = scratch.0.join("linked");
    fs::create_dir(&primary).unwrap();
    git(&primary, &["init", "-q"]);
    let original = "def edited():\n    return 1\n\n\ndef untouched():\n    return edited()\n";
    fs::write(primary.join("app.py"), original).unwrap();
    fs::write(primary.join("README.md"), "# Worktree fixture\n").unwrap();
    fs::write(primary.join("settings.json"), "{\"enabled\": true}\n").unwrap();
    git(
        &primary,
        &["add", "--", "app.py", "README.md", "settings.json"],
    );
    git(
        &primary,
        &[
            "-c",
            "user.name=Corpus",
            "-c",
            "user.email=corpus@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "seed",
        ],
    );
    git(
        &primary,
        &[
            "worktree",
            "add",
            "-qb",
            "feature-wt",
            worktree.to_str().unwrap(),
        ],
    );
    let marker = worktree.join(".git");
    let marker_bytes = fs::read(&marker).unwrap();
    assert!(marker_bytes.starts_with(b"gitdir: "));

    let registry = RepoRegistry::open(
        RegistryConfig::new(scratch.0.join("data")),
        Arc::new(sace_mcp::SystemClock),
    )
    .unwrap();
    let adapters =
        registry::registration_adapters(vec![("python".into(), python_adapter)], &[], true);
    let imported = registry
        .import_repo_with_adapters("linked", &worktree, "seed", adapters)
        .unwrap();
    let repo = registry.open_or_get("linked").unwrap();
    for path in ["README.md", "settings.json"] {
        call(&repo, "read_container", &json!({ "path": path }));
    }
    let outline = call(&repo, "read_container", &json!({ "path": "app.py" }));
    assert_eq!(outline["language"], "python", "{outline}");
    let symbol = |name: &str| {
        outline["outline"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["name"] == name)
            .unwrap()["symbol_id"]
            .clone()
    };
    let edited = symbol("edited");
    let untouched = symbol("untouched");
    let read_untouched = || call(&repo, "read_symbol", &json!({ "symbol_id": untouched }));
    let before = read_untouched();

    let probe_tx = call(&repo, "begin_tx", &json!({}));
    call(
        &repo,
        "replace_in_symbol",
        &json!({
            "tx_id": probe_tx["tx_id"],
            "symbol_id": untouched,
            "old": "return edited()",
            "new": "# layout-corpus probe\n    return edited()",
        }),
    );
    let probe_preview = call(&repo, "preview_tx", &json!({ "tx_id": probe_tx["tx_id"] }));
    assert_eq!(probe_preview["would_commit"], true, "{probe_preview}");
    assert_eq!(probe_preview["diagnostics"], json!([]), "{probe_preview}");
    call(&repo, "abort", &json!({ "tx_id": probe_tx["tx_id"] }));

    let tx = call(&repo, "begin_tx", &json!({}));
    let tx_id = &tx["tx_id"];
    call(
        &repo,
        "replace_in_symbol",
        &json!({
            "tx_id": tx_id, "symbol_id": edited, "old": "return 1", "new": "return 2",
        }),
    );
    let preview = call(&repo, "preview_tx", &json!({ "tx_id": tx_id }));
    assert_eq!(preview["would_commit"], true, "{preview}");
    assert_eq!(preview["diagnostics"], json!([]), "{preview}");
    call(
        &repo,
        "commit",
        &json!({ "tx_id": tx_id, "message": "Edit worktree fixture" }),
    );
    assert_eq!(read_untouched()["symbol"], before["symbol"]);
    call(
        &repo,
        "export_git",
        &json!({
            "out_dir": worktree, "surgical": true, "base_ref": imported.commit_id,
        }),
    );

    assert_surgical_diff(&worktree, &marker, &marker_bytes, original);
}

#[test]
fn git_worktree_round_trip() {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../adapters/py/sace_adapter_py.py");
    run_worktree_round_trip(
        "stdio",
        vec![
            sace_host::resolve_python(None)
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            "-B".into(),
            script.to_str().unwrap().into(),
        ],
    );
}

#[test]
fn git_worktree_python_builtin_round_trip() {
    run_worktree_round_trip("py-builtin", vec!["builtin".into()]);
}

fn assert_surgical_diff(worktree: &Path, marker: &Path, marker_bytes: &[u8], original: &str) {
    assert!(fs::symlink_metadata(marker).unwrap().file_type().is_file());
    assert_eq!(fs::read(marker).unwrap(), marker_bytes);
    assert_eq!(git(worktree, &["status", "--porcelain"]), " M app.py\n");
    assert_eq!(
        fs::read_to_string(worktree.join("app.py")).unwrap(),
        original.replace("return 1", "return 2")
    );
    let old_blob = git(worktree, &["rev-parse", "HEAD:app.py"]);
    let new_blob = git(worktree, &["hash-object", "app.py"]);
    let expected = format!(
        "diff --git a/app.py b/app.py\nindex {}..{} 100644\n--- a/app.py\n+++ b/app.py\n@@ -1,5 +1,5 @@\n def edited():\n-    return 1\n+    return 2\n \n \n def untouched():\n",
        old_blob.trim(),
        new_blob.trim(),
    );
    assert_eq!(
        git(
            worktree,
            &[
                "diff",
                "--full-index",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                "--no-indent-heuristic",
                "HEAD",
            ],
        ),
        expected
    );
}
