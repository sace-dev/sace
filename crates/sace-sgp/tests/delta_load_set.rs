//! A delta test workspace is narrowed to what the command loads only when that set is proven
//! complete: Node runs a linked directory from the checkout, ignoring every staged edit.

use sace_adapter_ts::TsAdapter;
use sace_engine::{LanguageAdapter, MemoryStore};
use sace_sgp::{SgpServer, ToolRequest};
use serde_json::{Value, json};
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};

type TestResult = Result<(), Box<dyn Error>>;

struct Repo(PathBuf);

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn tool_runs(program: &str) -> bool {
    sace_host::command(program)
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success())
}

fn write(root: &Path, rel: &str, text: &str) -> TestResult {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().ok_or("no parent")?)?;
    fs::write(path, text)?;
    Ok(())
}

/// `apps/web` loads `libs/shared`, which imports `libs/mid`, which imports `libs/core`; every
/// package has its own manifests. `entry` is the test, `extra` further files.
fn monorepo(label: &str, entry: &str, extra: &[(&str, &str)]) -> Result<Repo, Box<dyn Error>> {
    let root = std::env::temp_dir().join(format!("sace-load-set-{label}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let repo = Repo(root);
    write(
        &repo.0,
        "package.json",
        "{\"name\":\"mono\",\"private\":true}\n",
    )?;
    for package in ["apps/web", "libs/shared", "libs/mid", "libs/core"] {
        write(&repo.0, &format!("{package}/project.json"), "{}\n")?;
        write(&repo.0, &format!("{package}/package.json"), "{}\n")?;
    }
    write(&repo.0, "apps/web/main.test.mjs", entry)?;
    write(
        &repo.0,
        "libs/shared/f.mjs",
        "import { h } from '../mid/h.mjs';\nexport function call() {\n    return h();\n}\n",
    )?;
    write(
        &repo.0,
        "libs/mid/h.mjs",
        "import { g } from '../core/g.mjs';\nexport function h() {\n    return g();\n}\n",
    )?;
    write(
        &repo.0,
        "libs/core/g.mjs",
        "export function g() {\n    return 'old';\n}\n",
    )?;
    for (rel, text) in extra {
        write(&repo.0, rel, text)?;
    }
    for args in [&["init", "-q"][..], &["add", "-A"][..]] {
        let status = sace_host::command("git")
            .args(args)
            .current_dir(&repo.0)
            .status()?;
        assert!(status.success(), "git {args:?}");
    }
    Ok(repo)
}

/// Stage `g` returning `'BROKEN'`, run the test with a delta projection and return the report.
fn delta_run(repo: &Repo) -> Result<Value, Box<dyn Error>> {
    let adapter = TsAdapter::with_repo_root(repo.0.clone());
    let paths: Vec<String> = [
        "apps/web/main.test.mjs",
        "libs/shared/f.mjs",
        "libs/mid/h.mjs",
        "libs/core/g.mjs",
    ]
    .map(String::from)
    .to_vec();
    let snapshot = adapter.import_files(&repo.0.to_string_lossy(), &paths)?;
    let g = snapshot
        .symbols
        .values()
        .find(|s| s.display_name == "g" && s.kind == "function")
        .ok_or("no g")?
        .symbol_id
        .clone();
    let (mut store, _) = MemoryStore::init_with_root(snapshot, "main");
    let mut server = SgpServer::new(2, 100).with_repo_root(&repo.0);
    let mut call = |tool: &str, params: Value| {
        let request = ToolRequest {
            session_id: "load-set".into(),
            tool: tool.into(),
            params,
        };
        let reply = server.handle(&mut store, &adapter, &request);
        assert!(reply.ok, "{tool}: {}", reply.result);
        reply.result
    };
    let tx = call("begin_tx", json!({}))["tx_id"].clone();
    call(
        "replace_in_symbol",
        json!({"tx_id": tx, "symbol_id": g, "old": "'old'", "new": "'BROKEN'"}),
    );
    Ok(call(
        "run_tests",
        json!({
            "tx_id": tx, "command": "node", "args": ["apps/web/main.test.mjs"],
            "projection": "delta", "no_cache": true
        }),
    ))
}

const EXPECT_OLD: &str = "if (m.call() !== 'old') process.exit(1);\n";

#[test]
fn a_computed_import_never_lets_the_checkout_mask_a_staged_edit() -> TestResult {
    if !tool_runs("node") {
        return Ok(());
    }
    let repo = monorepo(
        "computed",
        &format!(
            "const name = 'shared';\n\
             const m = await import(`../../libs/${{name}}/f.mjs`);\n{EXPECT_OLD}"
        ),
        &[],
    )?;
    let report = delta_run(&repo)?;
    assert_eq!(report["passed"], false, "ran pre-edit code: {report}");
    let note = report["projection_note"].as_str().unwrap_or_default();
    assert!(note.contains("not proven complete"), "{report}");
    Ok(())
}

#[test]
fn an_unindexed_module_makes_the_load_set_unproven() -> TestResult {
    if !tool_runs("node") {
        return Ok(());
    }
    // `libs/shared/gen.mjs` is not indexed, so nothing scans what it imports.
    let repo = monorepo(
        "unindexed",
        &format!("const m = await import('../../libs/shared/gen.mjs');\n{EXPECT_OLD}"),
        &[("libs/shared/gen.mjs", "export { call } from './f.mjs';\n")],
    )?;
    let report = delta_run(&repo)?;
    assert_eq!(report["passed"], false, "ran pre-edit code: {report}");
    Ok(())
}

#[test]
fn static_imports_keep_the_narrow_workspace() -> TestResult {
    if !tool_runs("node") {
        return Ok(());
    }
    let repo = monorepo(
        "static",
        &format!("const m = await import('../../libs/shared/f.mjs');\n{EXPECT_OLD}"),
        &[],
    )?;
    let report = delta_run(&repo)?;
    assert_eq!(report["passed"], false, "ran pre-edit code: {report}");
    let note = report["projection_note"].as_str().unwrap_or_default();
    assert!(!note.contains("not proven complete"), "{report}");
    Ok(())
}
