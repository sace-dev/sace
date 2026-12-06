//! Deterministic Simulation Tests for SACE's content-addressed test result cache
//! (`models/test_cache.qnt`, `proofs/SACE/TestCache.lean`).

use sace_adapter_config::ConfigAdapter;
use sace_adapter_py::PyAdapter;
use sace_adapter_rs::RustAdapter;
use sace_adapter_text::TextAdapter;
use sace_engine::{LanguageAdapter, ObjectStore, RouterAdapter};
use sace_model::{Commit, Container, Contract, DependencyEdge, EdgeKind, Snapshot, SymbolVersion};
use sace_sgp::test_runner::{ClosureDigest, ExecContext, TestRunSpec};
use sace_sgp::{SgpServer, ToolRequest};
use sace_sim::SplitMix64;
use sace_store_sqlite::{SqliteStore, TestGateCheck};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

struct TempArea(PathBuf);

impl TempArea {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "sace_test_cache_dst_{tag}_{}",
            crate::unique_suffix()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempArea {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct DstEnv {
    server: SgpServer,
    store: SqliteStore,
    adapter: RouterAdapter,
}

impl DstEnv {
    fn from_dir(db_path: &Path, repo_root: &Path) -> Self {
        let adapter = make_router();
        let snap = adapter.import_repo(repo_root.to_str().unwrap()).unwrap();
        let mut store = SqliteStore::open(db_path, 8).unwrap();
        let snap_id = store.put_snapshot(snap).unwrap();
        let cid = store
            .put_commit(Commit::new(vec![], snap_id, "init", 1, BTreeSet::new()))
            .unwrap();
        store.cas_ref("main", None, cid).unwrap();
        let server = SgpServer::new(4, 32).with_repo_root(repo_root);
        Self {
            server,
            store,
            adapter,
        }
    }

    fn call(&mut self, tool: &str, params: Value) -> Value {
        let resp = self.server.handle(
            &mut self.store,
            &self.adapter,
            &ToolRequest {
                session_id: "dst".into(),
                tool: tool.to_string(),
                params,
            },
        );
        assert!(resp.ok, "{tool} failed: {}", resp.result);
        resp.result
    }

    fn run_tests(&mut self, params: Value) -> Value {
        self.call("run_tests", params)
    }

    fn run_cmd(&mut self, cmd: &str, args: &[&str]) -> Value {
        self.run_tests(json!({"command": cmd, "args": args}))
    }

    fn assert_cmd(&mut self, cmd: &str, args: &[&str], cached: bool) {
        let r = self.run_cmd(cmd, args);
        assert_eq!(r["cached"], cached, "cmd={cmd} args={args:?}");
    }

    fn begin_tx(&mut self, agent_id: &str) -> u64 {
        self.call("begin_tx", json!({"agent_id": agent_id, "ref": "main"}))["tx_id"]
            .as_u64()
            .unwrap()
    }

    fn write_sym(&mut self, tx_id: u64, path: &str, name: &str, body: &str) {
        let sym = find_symbol_in_path(&self.store, path, name);
        self.call(
            "write_symbol",
            json!({"tx_id": tx_id, "symbol_id": sym, "body": body}),
        );
    }
}

fn write_tree(root: &Path, files: &[(&str, &str)]) {
    for (rel, body) in files {
        let dest = root.join(rel);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(dest, body).unwrap();
    }
}

fn git_commit_all(dir: &Path, init: bool, msg: &str) {
    let run = |args: &[&str]| {
        let out = sace_host::command("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    if init {
        run(&["init"]);
    }
    run(&["add", "-A"]);
    run(&[
        "-c",
        "user.name=sace",
        "-c",
        "user.email=sace@example.com",
        "commit",
        "-m",
        msg,
    ]);
}

fn count_lines(path: &Path) -> usize {
    fs::read_to_string(path).map_or(0, |s| s.lines().count())
}

fn make_router() -> RouterAdapter {
    let mut router = RouterAdapter::new()
        .with("rust", Box::new(RustAdapter::new(None, None, None)))
        .with("python", Box::new(PyAdapter::new()))
        .with("config", Box::new(ConfigAdapter::new()));
    router.register_fallback("text", Box::new(TextAdapter::with_patterns(["*"]).unwrap()));
    router
}

fn find_symbol_in_path(store: &SqliteStore, path: &str, name: &str) -> String {
    let (_, snap) = store.head_snapshot("main").unwrap();
    let cid = snap
        .containers
        .values()
        .find(|c| c.path_meta == path)
        .map_or_else(
            || panic!("container `{path}` not found"),
            |c| c.container_id.clone(),
        );
    snap.live_symbols()
        .find(|(_, sv)| sv.container_id == cid && (name.is_empty() || sv.display_name == name))
        .map_or_else(
            || panic!("symbol `{name}` in `{path}` not found"),
            |(id, _)| id.clone(),
        )
}

fn build_cargo_workspace_fixture(root: &Path, counter_file: &Path) {
    let counter_lit = counter_file.to_string_lossy().replace('\\', "\\\\");
    let crate_a_lib = format!(
        "pub fn val_a() -> i32 {{ crate_b::val_b() + 1 }}\n\
         #[cfg(test)]\nmod tests {{\nuse super::val_a;\nuse std::io::Write;\n\
         #[test]\nfn checks_val_a() {{\n\
         let mut f = std::fs::OpenOptions::new().create(true).append(true).open(\"{counter_lit}\").unwrap();\n\
         writeln!(f, \"run\").unwrap();\nassert!(val_a() >= 3);\n}}\n}}\n"
    );
    write_tree(
        root,
        &[
            (
                "Cargo.toml",
                "[workspace]\nmembers = [\"crates/crate_a\", \"crates/crate_b\", \"crates/crate_c\", \"crates/crate_d\"]\nresolver = \"2\"\n",
            ),
            ("Cargo.lock", "# lockfile v1\nversion = 3\n"),
            (
                "sace.toml",
                "[tests.unit_a]\ncommand = [\"cargo\", \"test\", \"-p\", \"crate_a\"]\n",
            ),
            (
                "crates/crate_a/Cargo.toml",
                "[package]\nname = \"crate_a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\ncrate_b = { path = \"../crate_b\" }\n",
            ),
            ("crates/crate_a/src/lib.rs", &crate_a_lib),
            (
                "crates/crate_b/Cargo.toml",
                "[package]\nname = \"crate_b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\ncrate_c = { path = \"../crate_c\" }\n",
            ),
            (
                "crates/crate_b/src/lib.rs",
                "pub fn val_b() -> i32 { crate_c::val_c() + 1 }\n",
            ),
            (
                "crates/crate_c/Cargo.toml",
                "[package]\nname = \"crate_c\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            ("crates/crate_c/src/lib.rs", "pub fn val_c() -> i32 { 1 }\n"),
            (
                "crates/crate_d/Cargo.toml",
                "[package]\nname = \"crate_d\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            (
                "crates/crate_d/src/lib.rs",
                "pub fn val_d() -> i32 { 10 }\n",
            ),
        ],
    );
    git_commit_all(root, true, "init");
}

#[test]
fn cargo_cache_hit_and_disjoint_rebase_with_test_gate() {
    let area = TempArea::new("cargo_rebase");
    let repo_dir = area.path().join("repo");
    let counter = area.path().join("invocations.log");
    build_cargo_workspace_fixture(&repo_dir, &counter);
    let mut env = DstEnv::from_dir(&area.path().join("sace.db"), &repo_dir);

    let r1 = env.run_cmd("cargo", &["test", "-p", "crate_a"]);
    assert_eq!(
        (
            r1["passed"].as_bool(),
            r1["cached"].as_bool(),
            count_lines(&counter)
        ),
        (Some(true), Some(false), 1)
    );
    let r2 = env.run_cmd("cargo", &["test", "-p", "crate_a"]);
    assert_eq!(
        (
            r2["passed"].as_bool(),
            r2["cached"].as_bool(),
            count_lines(&counter)
        ),
        (Some(true), Some(true), 1)
    );
    assert!(r2["original_duration_ms"].as_u64().is_some());

    let tx_a = env.begin_tx("agent-a");
    env.write_sym(
        tx_a,
        "crates/crate_a/src/lib.rs",
        "val_a",
        "pub fn val_a() -> i32 { crate_b::val_b() + 2 }",
    );
    let r_tx1 = env
        .run_tests(json!({"tx_id": tx_a, "command": "cargo", "args": ["test", "-p", "crate_a"]}));
    assert_eq!(
        (&r_tx1["cached"], count_lines(&counter)),
        (&json!(false), 2)
    );
    let old_base_snap = env.store.head_snapshot("main").unwrap().1.snapshot_id;
    env.store.set_tx_test_gate(tx_a, &old_base_snap).unwrap();

    let tx_d = env.begin_tx("agent-d");
    env.write_sym(
        tx_d,
        "crates/crate_d/src/lib.rs",
        "val_d",
        "pub fn val_d() -> i32 { 999 }",
    );
    env.call("commit", json!({"tx_id": tx_d, "message": "edit crate_d"}));

    env.call("rebase_tx", json!({"tx_id": tx_a}));
    let new_base_snap = env.store.head_snapshot("main").unwrap().1.snapshot_id;
    assert_ne!(old_base_snap, new_base_snap);
    assert!(matches!(
        env.store.check_tx_test_gate(tx_a, &new_base_snap).unwrap(),
        TestGateCheck::Moved { .. }
    ));
    let r_rebased = env
        .run_tests(json!({"tx_id": tx_a, "command": "cargo", "args": ["test", "-p", "crate_a"]}));
    assert_eq!(
        (
            &r_rebased["passed"],
            &r_rebased["cached"],
            count_lines(&counter)
        ),
        (&json!(true), &json!(true), 2)
    );
    env.store.set_tx_test_gate(tx_a, &new_base_snap).unwrap();
    assert_eq!(
        env.store.check_tx_test_gate(tx_a, &new_base_snap).unwrap(),
        TestGateCheck::Matches
    );
    env.call("commit", json!({"tx_id": tx_a, "message": "land crate_a"}));
}

#[test]
fn cargo_closure_mutation_invalidation_tested_transitive_and_global_roots() {
    let area = TempArea::new("cargo_invalidate");
    let repo_dir = area.path().join("repo");
    let counter = area.path().join("invocations.log");
    build_cargo_workspace_fixture(&repo_dir, &counter);
    let mut env = DstEnv::from_dir(&area.path().join("sace.db"), &repo_dir);

    env.assert_cmd("cargo", &["test", "-p", "crate_a"], false);
    assert_eq!(count_lines(&counter), 1);

    for (agent, path, sym, body, expected_runs) in [
        (
            "mut-a",
            "crates/crate_a/src/lib.rs",
            "val_a",
            "pub fn val_a() -> i32 { crate_b::val_b() + 5 }",
            2usize,
        ),
        (
            "mut-c",
            "crates/crate_c/src/lib.rs",
            "val_c",
            "pub fn val_c() -> i32 { 2 }",
            3usize,
        ),
    ] {
        let tx = env.begin_tx(agent);
        env.write_sym(tx, path, sym, body);
        let r = env
            .run_tests(json!({"tx_id": tx, "command": "cargo", "args": ["test", "-p", "crate_a"]}));
        assert_eq!(
            (&r["cached"], count_lines(&counter)),
            (&json!(false), expected_runs)
        );
        env.call("abort", json!({"tx_id": tx}));
    }

    for (root_file, content, expected_runs) in [
        ("Cargo.lock", "# lockfile v2\nversion = 3\n", 4usize),
        (
            "sace.toml",
            "[tests.unit_a]\ncommand = [\"cargo\", \"test\", \"-p\", \"crate_a\"]\n# edited\n",
            5usize,
        ),
    ] {
        let tx = env.begin_tx("mut-root");
        env.call(
            "write_file",
            json!({"tx_id": tx, "path": root_file, "content": content, "overwrite": true}),
        );
        let r = env
            .run_tests(json!({"tx_id": tx, "command": "cargo", "args": ["test", "-p", "crate_a"]}));
        assert_eq!(
            (&r["cached"], count_lines(&counter)),
            (&json!(false), expected_runs)
        );
        env.call("abort", json!({"tx_id": tx}));
    }
}

fn make_py_symbol(
    id: &str,
    ctr: &str,
    name: &str,
    body: &str,
    refs: Vec<DependencyEdge>,
) -> SymbolVersion {
    let mut sv = SymbolVersion {
        symbol_id: id.into(),
        alive: true,
        language: "python".into(),
        kind: "function".into(),
        display_name: name.into(),
        namespace: "value".into(),
        container_id: ctr.into(),
        parent_id: None,
        visibility: "pub".into(),
        body: body.into(),
        doc: String::new(),
        contract: Contract::new("python", format!("def {name}(): ...")),
        refs: refs.into_iter().collect(),
        order_rank: 1,
        body_hash: String::new(),
        version_hash: String::new(),
        body_commit: String::new(),
        meta_commit: String::new(),
        last_commit: String::new(),
        sym_ver: 0,
        source_line: None,
    };
    sv.rehash();
    sv
}

fn build_snap(entries: Vec<(&str, &str, SymbolVersion)>) -> Snapshot {
    let mut ctrs = BTreeMap::new();
    let mut syms = BTreeMap::new();
    for (cid, path, sv) in entries {
        let mut ctr = Container::new(cid, "python", "module", path, false);
        ctr.members.push(sv.symbol_id.clone());
        ctr.rehash();
        syms.insert(sv.symbol_id.clone(), sv);
        ctrs.insert(cid.to_string(), ctr);
    }
    Snapshot::from_maps(syms, ctrs)
}

fn build_py_graph_snapshot(counter_file: &Path, unresolved_in_b: bool, d_val: i32) -> Snapshot {
    let lit = counter_file.to_string_lossy().replace('\\', "\\\\");
    let test_body = format!(
        "import os, sys\ndef run_check():\n    with open(r\"{lit}\", \"a\") as f:\n        f.write(\"run\\n\")\n    print(\"ok\", os.environ.get(\"CACHE_ENV_MODE\", \"default\"), sys.argv[1:])\nrun_check()\n",
    );
    let b_refs = if unresolved_in_b {
        vec![DependencyEdge {
            to: "unresolved::dynamic_plugin".into(),
            kind: EdgeKind::Unresolved,
        }]
    } else {
        Vec::new()
    };
    build_snap(vec![
        (
            "ctr_test_a",
            "tests/test_a.py",
            make_py_symbol(
                "sym_test_a",
                "ctr_test_a",
                "run_check",
                &test_body,
                vec![DependencyEdge {
                    to: "sym_b".into(),
                    kind: EdgeKind::Calls,
                }],
            ),
        ),
        (
            "ctr_b",
            "pkg/b.py",
            make_py_symbol(
                "sym_b",
                "ctr_b",
                "helper_b",
                "def helper_b():\n    return 1\n",
                b_refs,
            ),
        ),
        (
            "ctr_d",
            "pkg/d.py",
            make_py_symbol(
                "sym_d",
                "ctr_d",
                "unrelated_d",
                &format!("def unrelated_d():\n    return {d_val}\n"),
                vec![],
            ),
        ),
    ])
}

fn commit_snapshot(
    store: &mut SqliteStore,
    snap: Snapshot,
    parent: Option<&str>,
    seq: u64,
) -> String {
    let snap_id = store.put_snapshot(snap).unwrap();
    let parents = parent.map(|p| vec![p.to_string()]).unwrap_or_default();
    let cid = store
        .put_commit(Commit::new(parents, snap_id, "dst", seq, BTreeSet::new()))
        .unwrap();
    store.cas_ref("main", parent, cid.clone()).unwrap();
    cid
}

fn setup_py_gate_fixture(area: &TempArea) -> (PathBuf, String, DstEnv) {
    let repo_dir = area.path().join("repo");
    let counter = area.path().join("gates.log");
    let py = crate::default_python();
    let py_cmd = Path::new(&py)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(&py);
    let lit = counter.to_string_lossy().replace('\\', "\\\\");
    let script = format!(
        "import os, sys, time\nwith open(r\"{lit}\", \"a\") as f:\n    f.write(\"run\\n\")\nif \"--fail\" in sys.argv:\n    sys.exit(2)\nif \"--sleep\" in sys.argv:\n    time.sleep(3)\nprint(\"ok\", os.environ.get(\"CACHE_ENV_MODE\", \"none\"), sys.argv[1:])\n",
    );
    let sace_toml = format!(
        "[tests.env_a]\ncommand = [\"{py_cmd}\", \"tests/check.py\"]\n[tests.env_a.env]\nCACHE_ENV_MODE = \"alpha\"\n\
         [tests.env_b]\ncommand = [\"{py_cmd}\", \"tests/check.py\"]\n[tests.env_b.env]\nCACHE_ENV_MODE = \"beta\"\n\
         [tests.uncacheable]\ncommand = [\"{py_cmd}\", \"tests/check.py\"]\ncacheable = false\n",
    );
    write_tree(
        &repo_dir,
        &[("sace.toml", &sace_toml), ("tests/check.py", &script)],
    );
    git_commit_all(&repo_dir, true, "init");
    (
        counter,
        py,
        DstEnv::from_dir(&area.path().join("sace.db"), &repo_dir),
    )
}

#[test]
fn unresolved_dep_falls_back_fail_closed_to_full_snapshot() {
    let area = TempArea::new("unresolved_fallback");
    let counter = area.path().join("py_invocations.log");
    let py = crate::default_python();
    let mut env = DstEnv {
        server: SgpServer::new(4, 32),
        store: SqliteStore::open(area.path().join("sace.db"), 8).unwrap(),
        adapter: make_router(),
    };
    let c1 = commit_snapshot(
        &mut env.store,
        build_py_graph_snapshot(&counter, false, 1),
        None,
        1,
    );
    env.assert_cmd(&py, &["tests/test_a.py"], false);
    assert_eq!(count_lines(&counter), 1);

    let c2 = commit_snapshot(
        &mut env.store,
        build_py_graph_snapshot(&counter, false, 2),
        Some(&c1),
        2,
    );
    env.assert_cmd(&py, &["tests/test_a.py"], true);
    assert_eq!(count_lines(&counter), 1);

    let c3 = commit_snapshot(
        &mut env.store,
        build_py_graph_snapshot(&counter, true, 2),
        Some(&c2),
        3,
    );
    env.assert_cmd(&py, &["tests/test_a.py"], false);
    assert_eq!(count_lines(&counter), 2);

    let _c4 = commit_snapshot(
        &mut env.store,
        build_py_graph_snapshot(&counter, true, 3),
        Some(&c3),
        4,
    );
    env.assert_cmd(&py, &["tests/test_a.py"], false);
    assert_eq!(count_lines(&counter), 3);
}

#[test]
fn argv_env_and_toolchain_change_strictly_misses_cache() {
    let area = TempArea::new("ctx_invalidation");
    let (counter, py, mut env) = setup_py_gate_fixture(&area);

    env.assert_cmd(&py, &["tests/check.py", "--tag", "one"], false);
    env.assert_cmd(&py, &["tests/check.py", "--tag", "one"], true);
    env.assert_cmd(&py, &["tests/check.py", "--tag", "two"], false);
    assert_eq!(env.run_tests(json!({"suite": "env_a"}))["cached"], false);
    assert_eq!(env.run_tests(json!({"suite": "env_a"}))["cached"], true);
    assert_eq!(env.run_tests(json!({"suite": "env_b"}))["cached"], false);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let shim_v1 = area.path().join("bin_v1/python3");
        let shim_v2 = area.path().join("bin_v2/python3");
        for (shim, ver) in [(&shim_v1, "Python 3.11.1"), (&shim_v2, "Python 3.12.2")] {
            fs::create_dir_all(shim.parent().unwrap()).unwrap();
            fs::write(shim, format!("#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo \"{ver}\"; exit 0; fi\nexec \"{py}\" \"$@\"\n")).unwrap();
            let mut perms = fs::metadata(shim).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(shim, perms).unwrap();
        }
        let before = count_lines(&counter);
        env.assert_cmd(&shim_v1.to_string_lossy(), &["tests/check.py"], false);
        assert_eq!(count_lines(&counter), before + 1);
        env.assert_cmd(&shim_v1.to_string_lossy(), &["tests/check.py"], true);
        env.assert_cmd(&shim_v2.to_string_lossy(), &["tests/check.py"], false);
        assert_eq!(count_lines(&counter), before + 2);
    }
}

#[test]
fn failure_timeout_nocache_and_uncacheable_never_cache_or_hit() {
    let area = TempArea::new("gates_nocache");
    let (counter, py, mut env) = setup_py_gate_fixture(&area);

    let fail1 = env.run_cmd(&py, &["tests/check.py", "--fail"]);
    assert_eq!(
        (
            &fail1["passed"],
            &fail1["cached"],
            env.store.test_cache_len().unwrap()
        ),
        (&json!(false), &json!(false), 0)
    );
    env.assert_cmd(&py, &["tests/check.py", "--fail"], false);
    assert_eq!(count_lines(&counter), 2);

    let timed = env.run_tests(
        json!({"command": py, "args": ["tests/check.py", "--sleep"], "timeout_ms": 1000}),
    );
    assert_eq!(
        (
            &timed["timed_out"],
            &timed["passed"],
            env.store.test_cache_len().unwrap()
        ),
        (&json!(true), &json!(false), 0)
    );

    for _ in 0..2 {
        let u = env.run_tests(json!({"suite": "uncacheable"}));
        assert_eq!(
            (
                &u["passed"],
                &u["cached"],
                env.store.test_cache_len().unwrap()
            ),
            (&json!(true), &json!(false), 0)
        );
    }

    let nc1 = env.run_tests(
        json!({"command": py, "args": ["tests/check.py", "--tag", "nc"], "no_cache": true}),
    );
    assert_eq!(
        (
            &nc1["passed"],
            &nc1["cached"],
            env.store.test_cache_len().unwrap()
        ),
        (&json!(true), &json!(false), 0)
    );
    env.assert_cmd(&py, &["tests/check.py", "--tag", "nc"], false);
    assert_eq!(env.store.test_cache_len().unwrap(), 1);
    env.assert_cmd(&py, &["tests/check.py", "--tag", "nc"], true);
    assert_eq!(
        env.run_tests(
            json!({"command": py, "args": ["tests/check.py", "--tag", "nc"], "no_cache": true})
        )["cached"],
        false
    );
}

#[test]
fn multi_suite_default_run_tests_never_caches_when_any_suite_uncacheable() {
    let area = TempArea::new("multi_suite_uncacheable");
    let repo_dir = area.path().join("repo");
    let counter = area.path().join("multi.log");
    let py = crate::default_python();
    let py_cmd = Path::new(&py)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(&py);
    let lit = counter.to_string_lossy().replace('\\', "\\\\");
    let script =
        format!("with open(r\"{lit}\", \"a\") as f:\n    f.write(\"run\\n\")\nprint(\"ok\")\n");
    let sace_toml = format!(
        "[tests.fast]\ncommand = [\"{py_cmd}\", \"tests/check.py\"]\n\
         [tests.live]\ncommand = [\"{py_cmd}\", \"tests/check.py\"]\ncacheable = false\n",
    );
    write_tree(
        &repo_dir,
        &[("sace.toml", &sace_toml), ("tests/check.py", &script)],
    );
    git_commit_all(&repo_dir, true, "init");
    let mut env = DstEnv::from_dir(&area.path().join("sace.db"), &repo_dir);

    for expected_runs in [2usize, 4usize] {
        let r = env.run_tests(json!({}));
        assert!(r["passed"] == true && r["cached"] == false);
        assert_eq!(env.store.test_cache_len().unwrap(), 0);
        assert_eq!(count_lines(&counter), expected_runs);
    }
}

#[test]
fn checkout_non_git_subdir_and_head_advance_gates() {
    let area = TempArea::new("checkout_gates");
    let py = crate::default_python();
    let py_cmd = Path::new(&py)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(&py);

    let non_git = area.path().join("non_git_repo");
    let ng_counter = area.path().join("non_git.log");
    let ng_lit = ng_counter.to_string_lossy().replace('\\', "\\\\");
    write_tree(
        &non_git,
        &[(
            "tests/check.py",
            &format!("with open(r\"{ng_lit}\", \"a\") as f:\n    f.write(\"run\\n\")\n"),
        )],
    );
    let mut ng_env = DstEnv::from_dir(&area.path().join("ng.db"), &non_git);
    for expected in [1usize, 2usize] {
        ng_env.assert_cmd(py_cmd, &["tests/check.py"], false);
        assert_eq!(
            (
                ng_env.store.test_cache_len().unwrap(),
                count_lines(&ng_counter)
            ),
            (0, expected)
        );
    }

    let git_parent = area.path().join("git_parent");
    let subdir = git_parent.join("sub");
    let sub_counter = area.path().join("sub.log");
    let sub_lit = sub_counter.to_string_lossy().replace('\\', "\\\\");
    write_tree(
        &subdir,
        &[
            (
                "tests/check.py",
                &format!("with open(r\"{sub_lit}\", \"a\") as f:\n    f.write(\"run\\n\")\n"),
            ),
            ("fixture.txt", "v1"),
        ],
    );
    git_commit_all(&git_parent, true, "init");
    let mut sub_env = DstEnv::from_dir(&area.path().join("sub.db"), &subdir);
    sub_env.assert_cmd(py_cmd, &["tests/check.py"], false);
    sub_env.assert_cmd(py_cmd, &["tests/check.py"], true);
    assert_eq!(count_lines(&sub_counter), 1);

    fs::write(git_parent.join("dirty.txt"), "dirty").unwrap();
    sub_env.assert_cmd(py_cmd, &["tests/check.py"], false);
    assert_eq!(count_lines(&sub_counter), 2);

    git_commit_all(&git_parent, false, "advance head");
    sub_env.assert_cmd(py_cmd, &["tests/check.py"], false);
    assert_eq!(count_lines(&sub_counter), 3);
    sub_env.assert_cmd(py_cmd, &["tests/check.py"], true);
}

#[test]
fn scoped_closure_counterexamples_fail_closed_and_invalidate() {
    let sym = |id: &str, ctr: &str, body: &str| make_py_symbol(id, ctr, id, body, vec![]);
    let is_full = |snap: &Snapshot, cmd: &str, args: &[&str]| {
        let a: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
        let spec = TestRunSpec::new(cmd, a, None, None);
        matches!(
            ClosureDigest::compute(snap, false, None, &spec, false),
            ClosureDigest::FullSnapshot { .. }
        )
    };
    let a_toml =
        "[package]\nname=\"a\"\nversion=\"0.1.0\"\n[[test]]\nname=\"t\"\npath=\"../shared/t.rs\"\n";
    let cargo_snap = build_snap(vec![
        (
            "ws",
            "Cargo.toml",
            sym("sws", "ws", "[workspace]\nmembers=[\"crates/a\"]\n"),
        ),
        ("ca", "crates/a/Cargo.toml", sym("sca", "ca", a_toml)),
        (
            "la",
            "crates/a/src/lib.rs",
            sym("sla", "la", "pub fn a() {}"),
        ),
    ]);
    assert!(is_full(&cargo_snap, "cargo", &["test", "-p", "a"]));
    assert!(is_full(
        &cargo_snap,
        "cargo",
        &["test", "-p", "a", "--config", "x=1"]
    ));

    let call_b = vec![DependencyEdge {
        to: "sgb".into(),
        kind: EdgeKind::Calls,
    }];
    let multi_snap = build_snap(vec![
        ("cf", "tests/conftest.py", sym("scf", "cf", "V=1")),
        (
            "pt",
            "tests/test_a.py",
            sym("spt", "pt", "def test_a(): pass"),
        ),
        ("va", "billing/auth.test.ts", sym("sva", "va", "test()")),
        (
            "gf",
            "pkg/foo/foo_test.go",
            make_py_symbol("sgf", "gf", "gf", "func TestFoo() {}", call_b),
        ),
        ("gb", "pkg/bar/bar.go", sym("sgb", "gb", "func Bar() {}")),
        (
            "gi",
            "pkg/bar/init.go",
            sym("sgi", "gi", "func init() { x = 1 }"),
        ),
    ]);
    assert!(is_full(
        &multi_snap,
        "pytest",
        &["-c", "alt.ini", "tests/test_a.py"]
    ));
    assert!(is_full(
        &multi_snap,
        "node",
        &["--import", "./h.mjs", "--test", "tests/test_a.py"]
    ));
    assert!(is_full(&multi_snap, "vitest", &["run", "auth"]));

    let py_spec = TestRunSpec::new("pytest", vec!["tests/test_a.py".into()], None, None);
    let go_spec = TestRunSpec::new("go", vec!["test".into(), "./pkg/foo".into()], None, None);
    let d_py1 = ClosureDigest::compute(&multi_snap, false, None, &py_spec, false);
    let d_go1 = ClosureDigest::compute(&multi_snap, false, None, &go_spec, false);
    let mut mut_snap = multi_snap;
    mut_snap
        .symbols
        .insert("scf".into(), sym("scf", "cf", "V=2"));
    mut_snap
        .symbols
        .insert("sgi".into(), sym("sgi", "gi", "func init() { x = 2 }"));
    mut_snap.compute_id();
    assert_ne!(
        ClosureDigest::compute(&mut_snap, false, None, &py_spec, false),
        d_py1
    );
    assert_ne!(
        ClosureDigest::compute(&mut_snap, false, None, &go_spec, false),
        d_go1
    );
}

#[test]
fn seeded_dst_trace_preserves_all_test_cache_invariants() {
    let area = TempArea::new("seeded_invariants");
    for seed in 0..8u64 {
        let mut store = SqliteStore::open(area.path().join(format!("dst_{seed}.db")), 8).unwrap();
        let mut rng = SplitMix64::new(seed + 40);
        let mut vers = [0i32; 5];
        let mut unresolved = false;
        let mut executed_passes: BTreeSet<String> = BTreeSet::new();

        for step in 0..30u64 {
            match rng.next_u64() % 5 {
                0 => vers[usize::try_from(rng.next_u64() % 5).unwrap()] += 1,
                1 => unresolved = !unresolved,
                _ => {
                    let eligible =
                        !rng.next_u64().is_multiple_of(4) && !rng.next_u64().is_multiple_of(5);
                    let (argv_tag, env_tag, tc_tag) =
                        (rng.next_u64() % 2, rng.next_u64() % 2, rng.next_u64() % 2);
                    let mut snap = build_py_graph_snapshot(
                        &area.path().join("unused.log"),
                        unresolved,
                        vers[4],
                    );
                    snap.symbols.insert(
                        "sym_root".into(),
                        make_py_symbol(
                            "sym_root",
                            "ctr_root",
                            "root",
                            &format!("r={}", vers[0]),
                            vec![],
                        ),
                    );
                    let mut root_ctr =
                        Container::new("ctr_root", "config", "file", "sace.toml", false);
                    root_ctr.members.push("sym_root".into());
                    root_ctr.rehash();
                    snap.containers.insert("ctr_root".into(), root_ctr);
                    if let Some(sv) = snap.symbols.get_mut("sym_b") {
                        sv.body =
                            format!("def helper_b():\n    return {} + {}\n", vers[2], vers[3]);
                        sv.rehash();
                    }
                    if let Some(sv) = snap.symbols.get_mut("sym_test_a") {
                        sv.body = format!("def run_check():\n    return {}\n", vers[1]);
                        sv.rehash();
                    }
                    snap.compute_id();

                    let mut spec = TestRunSpec::new(
                        "pytest",
                        vec!["tests/test_a.py".into(), format!("--v={argv_tag}")],
                        None,
                        None,
                    );
                    spec.env.push(("ENV_TAG".into(), env_tag.to_string()));
                    let closure = ClosureDigest::compute(&snap, false, None, &spec, false);
                    let ctx = ExecContext {
                        suite_name: Some("dst".into()),
                        command: spec.command.clone(),
                        args: spec.args.clone(),
                        batch: None,
                        fail_fast: None,
                        cwd: None,
                        env_fp: ExecContext::env_fingerprint(Vec::<(String, String)>::new(), &spec),
                        toolchain_version_digest: format!("tc-{tc_tag}"),
                    };
                    let key = ctx.cache_key(&closure);
                    if eligible && let Some(entry) = store.get_cached_test_result(&key).unwrap() {
                        assert_eq!(entry.exit_code, 0);
                        assert!(executed_passes.contains(&key));
                        continue;
                    }
                    let oracle_pass =
                        argv_tag == 0 && env_tag == 0 && tc_tag == 0 && vers[0] % 2 == 0;
                    if oracle_pass {
                        executed_passes.insert(key.clone());
                        let ok = sace_engine::CachedTestResult {
                            exit_code: 0,
                            stdout_tail: "ok".into(),
                            stderr_tail: String::new(),
                            duration_ms: 5,
                            created_at: step + 1,
                            last_used_at: step + 1,
                        };
                        if eligible {
                            store.put_cached_test_result(&key, &ok).unwrap();
                        }
                    } else if eligible {
                        let bad = sace_engine::CachedTestResult {
                            exit_code: 1,
                            stdout_tail: String::new(),
                            stderr_tail: "fail".into(),
                            duration_ms: 5,
                            created_at: step + 1,
                            last_used_at: step + 1,
                        };
                        assert!(store.put_cached_test_result(&key, &bad).is_err());
                    }
                }
            }
        }
    }
}

mod sidecar_budget;
