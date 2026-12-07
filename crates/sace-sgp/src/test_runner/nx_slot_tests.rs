//! Warm-slot and result-cache behaviour of `run_tests` on an Nx-style monorepo.

#![allow(clippy::unwrap_used, reason = "unit test suite")]

use super::nx_scope_tests::{File, NO_REFS, put, snapshot};
use super::{
    ProjectionMode, RunTarget, ScratchDir, TestCacheCodec, TestRunReport, TestRunSpec, WarmSlot,
    prepare_tests,
};
use crate::SgpServer;
use sace_engine::{MemoryStore, ObjectStore};
use sace_model::{EdgeKind, Snapshot};
use std::fs;
use std::path::Path;

fn put_exec(root: &Path, rel: &str, text: &str) {
    use std::os::unix::fs::PermissionsExt as _;
    put(root, rel, text);
    fs::set_permissions(root.join(rel), fs::Permissions::from_mode(0o755)).unwrap();
}

fn commit(store: &mut MemoryStore, next: Snapshot) -> sace_model::Commit {
    let head = store.get_ref("main").unwrap();
    let seq = store.get_commit(&head).unwrap().seq + 1;
    let commit = sace_model::Commit {
        commit_id: format!("c_{}_{seq}", next.snapshot_id),
        parents: vec![head.clone()],
        snapshot_id: next.snapshot_id.clone(),
        agent_id: "test".to_string(),
        seq,
        written_symbols: std::collections::BTreeSet::new(),
        message: None,
        timestamp_ms: None,
    };
    store.put_snapshot(next).unwrap();
    store.put_commit(commit.clone()).unwrap();
    store
        .cas_ref("main", Some(&head), commit.commit_id.clone())
        .unwrap();
    commit
}

/// An Nx workspace: `libs/dep` (edited), `libs/app` (holds the test), `libs/mid` between
/// them, and unrelated projects. Only the root has a `package.json`.
fn nx_files(dep: &str) -> Vec<(String, String)> {
    let mut files = vec![
        ("package.json".to_string(), "{}\n".to_string()),
        ("libs/dep/project.json".into(), "{}\n".into()),
        ("libs/dep/src/dep.ts".into(), dep.into()),
        ("libs/app/project.json".into(), "{}\n".into()),
        (
            "libs/app/vitest.config.mts".into(),
            "export default {};\n".into(),
        ),
        (
            "libs/app/src/app.test.ts".into(),
            "import { mid } from '../../mid/src/mid';\n".into(),
        ),
        ("libs/mid/project.json".into(), "{}\n".into()),
        (
            "libs/mid/src/mid.ts".into(),
            "export { dep as mid } from '../../dep/src/dep';\n".into(),
        ),
    ];
    for i in 0..30 {
        files.push((format!("libs/other{i}/project.json"), "{}\n".into()));
        files.push((format!("libs/other{i}/src/o.ts"), "export {};\n".into()));
    }
    files
}

fn nx_snapshot(dep: &str) -> Snapshot {
    let files = nx_files(dep);
    let refs: Vec<File<'_>> = files
        .iter()
        .map(|(path, body)| (path.as_str(), body.as_str(), NO_REFS))
        .collect();
    snapshot(&refs)
}

/// Stands in for Vitest: fails when a file it would load resolves outside the workspace.
const FAKE_VITEST: &str = r#"#!/bin/sh
ws=$(pwd -P)
for f in libs/app/vitest.config.mts libs/app/src/app.test.ts libs/mid/src/mid.ts libs/dep/src/dep.ts; do
  real=$(cd "$(dirname "$f")" && pwd -P)/$(basename "$f")
  case "$real" in "$ws"/*) ;; *) echo "ESCAPED $f -> $real"; exit 1 ;; esac
  if [ -L "$f" ]; then echo "LINK $f"; exit 1; fi
done
cat libs/dep/src/dep.ts
"#;

/// Run `args` over [`nx_files`] in a warm slot: unchanged, then with `libs/dep` edited.
fn run_nx(args: &[&str]) -> (TestRunReport, TestRunReport) {
    let repo = ScratchDir::create().unwrap();
    let root = repo.path();
    for (rel, body) in nx_files("export const dep = 1;\n") {
        put(root, &rel, &body);
    }
    put_exec(root, "node_modules/.bin/vitest", FAKE_VITEST);
    let (mut store, _) =
        MemoryStore::init_with_root(nx_snapshot("export const dep = 1;\n"), "main");
    let slots = ScratchDir::create().unwrap();
    let warm = WarmSlot::default();
    let args = args.iter().map(|a| (*a).to_string()).collect();
    let spec = TestRunSpec::new("vitest", args, None, None);
    let run = |store: &mut MemoryStore, commit: sace_model::Commit| -> TestRunReport {
        let adapter = sace_adapter_text::TextAdapter::new();
        prepare_tests(
            store,
            Some(root),
            RunTarget::Committed {
                commit,
                mode: ProjectionMode::Delta,
            },
            spec.clone(),
        )
        .unwrap()
        .with_warm_workspace_slot(&slots.path().join("slot"), &warm)
        .run(&adapter)
        .unwrap()
    };
    let head = store.get_ref("main").unwrap();
    let head = store.get_commit(&head).unwrap();
    let cold = run(&mut store, head);
    let next = commit(&mut store, nx_snapshot("export const dep = 2;\n"));
    let edited = run(&mut store, next);
    assert!(edited.passed, "{}{}", edited.stdout, edited.stderr);
    assert!(edited.stdout.contains("dep = 2"), "{}", edited.stdout);
    let other = Path::new(&edited.workspace).join("libs/other0");
    let linked = fs::symlink_metadata(other)
        .unwrap()
        .file_type()
        .is_symlink();
    assert_eq!(linked, args_name_a_project(&spec.args), "libs/other0");
    (cold, edited)
}

fn args_name_a_project(args: &[String]) -> bool {
    args.iter().any(|arg| arg.starts_with("libs/"))
}

#[test]
fn command_inputs_stay_inside_the_slot_and_one_edit_clones_at_most_one_file() {
    let (cold, edited) = run_nx(&[
        "run",
        "--config",
        "libs/app/vitest.config.mts",
        "libs/app/src/app.test.ts",
    ]);
    assert!(cold.passed, "{}{}", cold.stdout, cold.stderr);
    assert!(
        cold.cloned_files <= 8,
        "only the loaded projects are cloned, got {}",
        cold.cloned_files
    );
    assert!(
        edited.cloned_files <= 1,
        "warm single-file edit cloned {}",
        edited.cloned_files
    );
}

#[test]
fn a_project_run_loads_its_imports_from_the_slot_and_an_unscoped_one_mirrors_all() {
    let (cold, _) = run_nx(&["run", "--config", "libs/app/vitest.config.mts"]);
    assert!(cold.passed, "{}{}", cold.stdout, cold.stderr);
    // Nothing says what a bare `vitest run` loads: the edit mirrors every root-owned file.
    run_nx(&["run"]);
}

const SACE_TOML: &str =
    "[tests.unit]\ncommand = [\"vitest\", \"run\", \"libs/a/src/window.test.ts\"]\n";

fn large_snapshot(window: &str, note: &str) -> Snapshot {
    let filler: Vec<String> = (0..=super::FULL_PROJECTION_MAX_CONTAINERS)
        .map(|i| format!("libs/filler/src/f{i}.ts"))
        .collect();
    let call: &[(&str, EdgeKind)] = &[
        ("s:libs/a/src/window.ts", EdgeKind::Calls),
        ("toBe/1", EdgeKind::UnresolvedMemberCall),
    ];
    let mut files: Vec<File<'_>> = vec![
        ("sace.toml", SACE_TOML, &[]),
        (
            "libs/a/src/window.test.ts",
            "import { window } from './window';\nexpect(window()).toBe(true);",
            call,
        ),
        ("libs/a/src/window.ts", window, &[]),
        ("docs/canary-cache-note.md", note, &[]),
    ];
    files.extend(
        filler
            .iter()
            .map(|path| (path.as_str(), "export {};", NO_REFS)),
    );
    snapshot(&files)
}

#[test]
fn large_repo_vitest_cache_survives_an_unrelated_doc_commit() {
    let repo = ScratchDir::create().unwrap();
    let local = ScratchDir::create().unwrap();
    let root = repo.path();
    put(root, "sace.toml", SACE_TOML);
    put(root, ".gitignore", "node_modules/\n");
    put(
        root,
        "libs/a/src/window.ts",
        "export const window = () => true;\n",
    );
    put(root, "libs/a/src/window.test.ts", "import './window';\n");
    put_exec(root, "node_modules/.bin/vitest", "#!/bin/sh\necho ok\n");
    put_exec(local.path(), "bin/node", "#!/bin/sh\necho v22.0.0\n");
    put(
        local.path(),
        "local.toml",
        &format!("[env]\nPATH = \"{}\"\n", local.path().join("bin").display()),
    );
    for args in [
        &["init", "-q"][..],
        &["add", "-A"],
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "i",
        ],
    ] {
        let done = sace_host::command("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .status()
            .unwrap();
        assert!(done.success(), "git {args:?}");
    }
    let v1 = "export const window = () => true;";
    let (mut store, _) = MemoryStore::init_with_root(large_snapshot(v1, "# 1"), "main");
    let mut server = SgpServer::new(3, 64)
        .with_repo_root(root)
        .with_local_config_path(local.path().join("local.toml"))
        .with_clock(std::sync::Arc::new(sace_engine::SimClock::default()));
    let mut run = |store: &mut MemoryStore| {
        let adapter = sace_adapter_text::TextAdapter::new();
        let call = server.begin_run_tests(
            store,
            &adapter,
            "worker",
            &serde_json::json!({"suite": "unit"}),
        );
        let key = call.cache_key().map(str::to_owned);
        let response = call.finish(&adapter);
        assert!(response.ok, "{}", response.result);
        if let Some(key) = key
            && response.result["cached"] != true
        {
            TestCacheCodec::store_json_result(store, &key, &response.result, 1_000);
        }
        response.result
    };

    let cold = run(&mut store);
    assert_eq!(cold["passed"], true, "{cold}");
    assert_eq!(run(&mut store)["cached"], true);
    commit(&mut store, large_snapshot(v1, "# 2"));
    let docs = run(&mut store);
    assert_eq!(docs["cached"], true, "{docs}");
    commit(
        &mut store,
        large_snapshot("export const window = () => 1 < 2;", "# 2"),
    );
    let edited = run(&mut store);
    assert_eq!(edited["cached"], false);
    assert_eq!(edited["cache_miss_reason"], "closure_changed");
}
