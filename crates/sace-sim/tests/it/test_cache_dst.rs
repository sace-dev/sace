//! Deterministic Simulation Tests for SACE's formally proven content-addressed test result cache
//! (`models/test_cache.qnt`, `proofs/SACE/TestCache.lean`).
//!
//! Exercises all 6 proven soundness properties end-to-end against real `SqliteStore` + `SgpServer`:
//! 1. Identical rerun hits cache (`cached: true`, runner invocation count == 1).
//! 2. Disjoint rebase onto a concurrent commit touching an unrelated crate hits cache soundly
//!    (`cached: true`, `commit` passes `test_gate`).
//! 3. Mutation inside the tested crate OR its transitive workspace dependency OR a global root
//!    (`Cargo.lock` / `sace.toml`) strictly misses cache and re-executes.
//! 4. Unresolved dependency (`EdgeKind::Unresolved`) in closure falls back fail-closed to full
//!    snapshot (any unrelated edit misses).
//! 5. Argv / env / toolchain change strictly misses cache.
//! 6. Failed or timed-out run never enters cache, and `no_cache: true` / `cacheable: false`
//!    always bypasses lookup and store.

use sace_adapter_config::ConfigAdapter;
use sace_adapter_py::PyAdapter;
use sace_adapter_rs::RustAdapter;
use sace_adapter_text::TextAdapter;
use sace_engine::{LanguageAdapter, ObjectStore, RouterAdapter};
use sace_model::{Commit, Container, Contract, DependencyEdge, EdgeKind, Snapshot, SymbolVersion};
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

fn write_tree(root: &Path, files: &[(&str, &str)]) {
    for (rel, body) in files {
        let dest = root.join(rel);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(dest, body).unwrap();
    }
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

fn call_tool(
    server: &mut SgpServer,
    store: &mut SqliteStore,
    adapter: &dyn LanguageAdapter,
    tool: &str,
    params: Value,
) -> Value {
    let resp = server.handle(
        store,
        adapter,
        &ToolRequest {
            session_id: "dst".into(),
            tool: tool.to_string(),
            params,
        },
    );
    assert!(resp.ok, "{tool} failed: {}", resp.result);
    resp.result
}

fn init_sqlite_from_dir(
    db_path: &Path,
    repo_root: &Path,
    adapter: &dyn LanguageAdapter,
) -> SqliteStore {
    let snap = adapter.import_repo(repo_root.to_str().unwrap()).unwrap();
    let mut store = SqliteStore::open(db_path, 8).unwrap();
    let snap_id = store.put_snapshot(snap).unwrap();
    let root = Commit::new(vec![], snap_id, "init", 1, BTreeSet::new());
    let cid = store.put_commit(root).unwrap();
    store.cas_ref("main", None, cid).unwrap();
    store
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
         \n\
         #[cfg(test)]\n\
         mod tests {{\n\
             use super::val_a;\n\
             use std::io::Write;\n\
             #[test]\n\
             fn checks_val_a() {{\n\
                 let mut f = std::fs::OpenOptions::new()\n\
                     .create(true)\n\
                     .append(true)\n\
                     .open(\"{counter_lit}\")\n\
                     .unwrap();\n\
                 writeln!(f, \"run\").unwrap();\n\
                 assert!(val_a() >= 3);\n\
             }}\n\
         }}\n"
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
                "[package]\nname = \"crate_a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ncrate_b = { path = \"../crate_b\" }\n",
            ),
            ("crates/crate_a/src/lib.rs", &crate_a_lib),
            (
                "crates/crate_b/Cargo.toml",
                "[package]\nname = \"crate_b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ncrate_c = { path = \"../crate_c\" }\n",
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
}

#[test]
fn cargo_cache_hit_and_disjoint_rebase_with_test_gate() {
    let area = TempArea::new("cargo_rebase");
    let repo_dir = area.path().join("repo");
    let counter = area.path().join("invocations.log");
    let db_path = area.path().join("sace.db");
    build_cargo_workspace_fixture(&repo_dir, &counter);

    let adapter = make_router();
    let mut store = init_sqlite_from_dir(&db_path, &repo_dir, &adapter);
    let mut server = SgpServer::new(4, 32).with_repo_root(&repo_dir);

    // Property 1: Identical rerun hits cache (cached: true, runner invocation count == 1).
    let run_args = json!({"command": "cargo", "args": ["test", "-p", "crate_a"]});
    let r1 = call_tool(
        &mut server,
        &mut store,
        &adapter,
        "run_tests",
        run_args.clone(),
    );
    assert_eq!(r1["passed"], true);
    assert_eq!(r1["cached"], false);
    assert_eq!(count_lines(&counter), 1);

    let r2 = call_tool(&mut server, &mut store, &adapter, "run_tests", run_args);
    assert_eq!(r2["passed"], true);
    assert_eq!(r2["cached"], true);
    assert!(r2["original_duration_ms"].as_u64().is_some());
    assert_eq!(count_lines(&counter), 1, "cache hit must not spawn cargo");

    // Property 2: Disjoint rebase onto a concurrent commit touching unrelated `crate_d` hits
    // cache soundly and satisfies `test_gate` for commit.
    let tx_a = call_tool(
        &mut server,
        &mut store,
        &adapter,
        "begin_tx",
        json!({"agent_id": "agent-a", "ref": "main"}),
    )["tx_id"]
        .as_u64()
        .unwrap();
    let sym_a = find_symbol_in_path(&store, "crates/crate_a/src/lib.rs", "val_a");
    call_tool(
        &mut server,
        &mut store,
        &adapter,
        "write_symbol",
        json!({
            "tx_id": tx_a,
            "symbol_id": sym_a,
            "body": "pub fn val_a() -> i32 { crate_b::val_b() + 2 }",
        }),
    );
    let r_tx1 = call_tool(
        &mut server,
        &mut store,
        &adapter,
        "run_tests",
        json!({"tx_id": tx_a, "command": "cargo", "args": ["test", "-p", "crate_a"]}),
    );
    assert_eq!(r_tx1["cached"], false);
    assert_eq!(count_lines(&counter), 2);
    let old_base_snap = store.head_snapshot("main").unwrap().1.snapshot_id;
    store.set_tx_test_gate(tx_a, &old_base_snap).unwrap();

    // Concurrent commit modifies unrelated `crate_d`.
    let tx_d = call_tool(
        &mut server,
        &mut store,
        &adapter,
        "begin_tx",
        json!({"agent_id": "agent-d", "ref": "main"}),
    )["tx_id"]
        .as_u64()
        .unwrap();
    let sym_d = find_symbol_in_path(&store, "crates/crate_d/src/lib.rs", "val_d");
    call_tool(
        &mut server,
        &mut store,
        &adapter,
        "write_symbol",
        json!({"tx_id": tx_d, "symbol_id": sym_d, "body": "pub fn val_d() -> i32 { 999 }"}),
    );
    call_tool(
        &mut server,
        &mut store,
        &adapter,
        "commit",
        json!({"tx_id": tx_d, "message": "edit unrelated crate_d"}),
    );

    // Rebase `tx_a`, rerun tests -> cache HIT, gate updated, commit succeeds.
    call_tool(
        &mut server,
        &mut store,
        &adapter,
        "rebase_tx",
        json!({"tx_id": tx_a}),
    );
    let new_base_snap = store.head_snapshot("main").unwrap().1.snapshot_id;
    assert_ne!(old_base_snap, new_base_snap);
    assert!(matches!(
        store.check_tx_test_gate(tx_a, &new_base_snap).unwrap(),
        TestGateCheck::Moved { .. }
    ));
    let r_rebased = call_tool(
        &mut server,
        &mut store,
        &adapter,
        "run_tests",
        json!({"tx_id": tx_a, "command": "cargo", "args": ["test", "-p", "crate_a"]}),
    );
    assert_eq!(r_rebased["passed"], true);
    assert_eq!(r_rebased["cached"], true);
    assert_eq!(count_lines(&counter), 2, "disjoint rebase must hit cache");
    store.set_tx_test_gate(tx_a, &new_base_snap).unwrap();
    assert_eq!(
        store.check_tx_test_gate(tx_a, &new_base_snap).unwrap(),
        TestGateCheck::Matches
    );
    call_tool(
        &mut server,
        &mut store,
        &adapter,
        "commit",
        json!({"tx_id": tx_a, "message": "land crate_a after cached rebase"}),
    );
}

#[test]
fn cargo_closure_mutation_invalidation_tested_transitive_and_global_roots() {
    let area = TempArea::new("cargo_invalidate");
    let repo_dir = area.path().join("repo");
    let counter = area.path().join("invocations.log");
    let db_path = area.path().join("sace.db");
    build_cargo_workspace_fixture(&repo_dir, &counter);

    let adapter = make_router();
    let mut store = init_sqlite_from_dir(&db_path, &repo_dir, &adapter);
    let mut server = SgpServer::new(4, 32).with_repo_root(&repo_dir);

    let warm = call_tool(
        &mut server,
        &mut store,
        &adapter,
        "run_tests",
        json!({"command": "cargo", "args": ["test", "-p", "crate_a"]}),
    );
    assert_eq!(warm["cached"], false);
    assert_eq!(count_lines(&counter), 1);

    // Property 3a: Mutation inside tested crate (`crate_a`) strictly misses.
    let tx_a = call_tool(
        &mut server,
        &mut store,
        &adapter,
        "begin_tx",
        json!({"agent_id": "mut-a", "ref": "main"}),
    )["tx_id"]
        .as_u64()
        .unwrap();
    let sym_a = find_symbol_in_path(&store, "crates/crate_a/src/lib.rs", "val_a");
    call_tool(
        &mut server,
        &mut store,
        &adapter,
        "write_symbol",
        json!({"tx_id": tx_a, "symbol_id": sym_a, "body": "pub fn val_a() -> i32 { crate_b::val_b() + 5 }"}),
    );
    let r_a = call_tool(
        &mut server,
        &mut store,
        &adapter,
        "run_tests",
        json!({"tx_id": tx_a, "command": "cargo", "args": ["test", "-p", "crate_a"]}),
    );
    assert_eq!(r_a["cached"], false);
    assert_eq!(count_lines(&counter), 2);
    call_tool(
        &mut server,
        &mut store,
        &adapter,
        "abort",
        json!({"tx_id": tx_a}),
    );

    // Property 3b: Mutation inside transitive workspace dep (`crate_c`: A -> B -> C) strictly misses.
    let tx_c = call_tool(
        &mut server,
        &mut store,
        &adapter,
        "begin_tx",
        json!({"agent_id": "mut-c", "ref": "main"}),
    )["tx_id"]
        .as_u64()
        .unwrap();
    let sym_c = find_symbol_in_path(&store, "crates/crate_c/src/lib.rs", "val_c");
    call_tool(
        &mut server,
        &mut store,
        &adapter,
        "write_symbol",
        json!({"tx_id": tx_c, "symbol_id": sym_c, "body": "pub fn val_c() -> i32 { 2 }"}),
    );
    let r_c = call_tool(
        &mut server,
        &mut store,
        &adapter,
        "run_tests",
        json!({"tx_id": tx_c, "command": "cargo", "args": ["test", "-p", "crate_a"]}),
    );
    assert_eq!(r_c["cached"], false);
    assert_eq!(count_lines(&counter), 3);
    call_tool(
        &mut server,
        &mut store,
        &adapter,
        "abort",
        json!({"tx_id": tx_c}),
    );

    // Property 3c & 3d: Mutation in global roots (`Cargo.lock` and `sace.toml`) strictly misses.
    for (root_file, content, expected_runs) in [
        ("Cargo.lock", "# lockfile v2\nversion = 3\n", 4usize),
        (
            "sace.toml",
            "[tests.unit_a]\ncommand = [\"cargo\", \"test\", \"-p\", \"crate_a\"]\n# edited\n",
            5usize,
        ),
    ] {
        let tx_root = call_tool(
            &mut server,
            &mut store,
            &adapter,
            "begin_tx",
            json!({"agent_id": "mut-root", "ref": "main"}),
        )["tx_id"]
            .as_u64()
            .unwrap();
        call_tool(
            &mut server,
            &mut store,
            &adapter,
            "write_file",
            json!({"tx_id": tx_root, "path": root_file, "content": content, "overwrite": true}),
        );
        let r_root = call_tool(
            &mut server,
            &mut store,
            &adapter,
            "run_tests",
            json!({"tx_id": tx_root, "command": "cargo", "args": ["test", "-p", "crate_a"]}),
        );
        assert_eq!(r_root["cached"], false, "mutating {root_file} must miss");
        assert_eq!(count_lines(&counter), expected_runs);
        call_tool(
            &mut server,
            &mut store,
            &adapter,
            "abort",
            json!({"tx_id": tx_root}),
        );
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

fn build_py_graph_snapshot(counter_file: &Path, unresolved_in_b: bool, d_val: i32) -> Snapshot {
    let counter_lit = counter_file.to_string_lossy().replace('\\', "\\\\");
    let test_body = format!(
        concat!(
            "import os, sys\n",
            "def run_check():\n",
            "    with open(r\"{counter_lit}\", \"a\") as f:\n",
            "        f.write(\"run\\n\")\n",
            "    print(\"ok\", os.environ.get(\"CACHE_ENV_MODE\", \"default\"), sys.argv[1:])\n",
            "run_check()\n",
        ),
        counter_lit = counter_lit,
    );
    let mut b_refs = Vec::new();
    if unresolved_in_b {
        b_refs.push(DependencyEdge {
            to: "unresolved::dynamic_plugin".into(),
            kind: EdgeKind::Unresolved,
        });
    }
    let sym_a = make_py_symbol(
        "sym_test_a",
        "ctr_test_a",
        "run_check",
        &test_body,
        vec![DependencyEdge {
            to: "sym_b".into(),
            kind: EdgeKind::Calls,
        }],
    );
    let sym_b = make_py_symbol(
        "sym_b",
        "ctr_b",
        "helper_b",
        "def helper_b():\n    return 1\n",
        b_refs,
    );
    let sym_d = make_py_symbol(
        "sym_d",
        "ctr_d",
        "unrelated_d",
        &format!("def unrelated_d():\n    return {d_val}\n"),
        vec![],
    );
    let mut ctrs = BTreeMap::new();
    let mut syms = BTreeMap::new();
    for (cid, path, sv) in [
        ("ctr_test_a", "tests/test_a.py", sym_a),
        ("ctr_b", "pkg/b.py", sym_b),
        ("ctr_d", "pkg/d.py", sym_d),
    ] {
        let mut ctr = Container::new(cid, "python", "module", path, false);
        ctr.members.push(sv.symbol_id.clone());
        ctr.rehash();
        syms.insert(sv.symbol_id.clone(), sv);
        ctrs.insert(cid.to_string(), ctr);
    }
    Snapshot::from_maps(syms, ctrs)
}

fn commit_snapshot(
    store: &mut SqliteStore,
    snap: Snapshot,
    parent: Option<&str>,
    seq: u64,
) -> String {
    let snap_id = store.put_snapshot(snap).unwrap();
    let parents = parent.map(|p| vec![p.to_string()]).unwrap_or_default();
    let commit = Commit::new(parents, snap_id, "dst", seq, BTreeSet::new());
    let cid = store.put_commit(commit).unwrap();
    store.cas_ref("main", parent, cid.clone()).unwrap();
    cid
}

fn setup_py_gate_fixture(
    area: &TempArea,
) -> (
    PathBuf,
    PathBuf,
    String,
    RouterAdapter,
    SqliteStore,
    SgpServer,
) {
    let repo_dir = area.path().join("repo");
    let counter = area.path().join("gates.log");
    let db_path = area.path().join("sace.db");
    let py = crate::default_python();
    let py_cmd = Path::new(&py)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(&py)
        .to_string();
    let counter_lit = counter.to_string_lossy().replace('\\', "\\\\");
    let script = format!(
        concat!(
            "import os, sys, time\n",
            "with open(r\"{counter_lit}\", \"a\") as f:\n",
            "    f.write(\"run\\n\")\n",
            "if \"--fail\" in sys.argv:\n",
            "    sys.exit(2)\n",
            "if \"--sleep\" in sys.argv:\n",
            "    time.sleep(3)\n",
            "print(\"ok\", os.environ.get(\"CACHE_ENV_MODE\", \"none\"), sys.argv[1:])\n",
        ),
        counter_lit = counter_lit,
    );
    let sace_toml = format!(
        concat!(
            "[tests.env_a]\n",
            "command = [\"{py_cmd}\", \"tests/check.py\"]\n",
            "[tests.env_a.env]\n",
            "CACHE_ENV_MODE = \"alpha\"\n",
            "\n",
            "[tests.env_b]\n",
            "command = [\"{py_cmd}\", \"tests/check.py\"]\n",
            "[tests.env_b.env]\n",
            "CACHE_ENV_MODE = \"beta\"\n",
            "\n",
            "[tests.uncacheable]\n",
            "command = [\"{py_cmd}\", \"tests/check.py\"]\n",
            "cacheable = false\n",
        ),
        py_cmd = py_cmd,
    );
    write_tree(
        &repo_dir,
        &[("sace.toml", &sace_toml), ("tests/check.py", &script)],
    );
    let adapter = make_router();
    let store = init_sqlite_from_dir(&db_path, &repo_dir, &adapter);
    let server = SgpServer::new(4, 32).with_repo_root(&repo_dir);
    (repo_dir, counter, py, adapter, store, server)
}

#[test]
fn unresolved_dep_falls_back_fail_closed_to_full_snapshot() {
    let area = TempArea::new("unresolved_fallback");
    let counter = area.path().join("py_invocations.log");
    let db_path = area.path().join("sace.db");
    let py = crate::default_python();
    let adapter = make_router();

    let mut store = SqliteStore::open(&db_path, 8).unwrap();
    let c1 = commit_snapshot(
        &mut store,
        build_py_graph_snapshot(&counter, false, 1),
        None,
        1,
    );
    let mut server = SgpServer::new(4, 32);

    let r1 = call_tool(
        &mut server,
        &mut store,
        &adapter,
        "run_tests",
        json!({"command": py, "args": ["tests/test_a.py"]}),
    );
    assert_eq!(r1["passed"], true);
    assert_eq!(r1["cached"], false);
    assert_eq!(count_lines(&counter), 1);

    let c2 = commit_snapshot(
        &mut store,
        build_py_graph_snapshot(&counter, false, 2),
        Some(&c1),
        2,
    );
    let r2 = call_tool(
        &mut server,
        &mut store,
        &adapter,
        "run_tests",
        json!({"command": py, "args": ["tests/test_a.py"]}),
    );
    assert_eq!(
        r2["cached"], true,
        "resolved graph ignores unrelated pkg/d.py"
    );
    assert_eq!(count_lines(&counter), 1);

    // Property 4: Unresolved edge in closure forces fail-closed FullSnapshot fallback.
    let c3 = commit_snapshot(
        &mut store,
        build_py_graph_snapshot(&counter, true, 2),
        Some(&c2),
        3,
    );
    let r3 = call_tool(
        &mut server,
        &mut store,
        &adapter,
        "run_tests",
        json!({"command": py, "args": ["tests/test_a.py"]}),
    );
    assert_eq!(r3["cached"], false);
    assert_eq!(count_lines(&counter), 2);

    let _c4 = commit_snapshot(
        &mut store,
        build_py_graph_snapshot(&counter, true, 3),
        Some(&c3),
        4,
    );
    let r4 = call_tool(
        &mut server,
        &mut store,
        &adapter,
        "run_tests",
        json!({"command": py, "args": ["tests/test_a.py"]}),
    );
    assert_eq!(
        r4["cached"], false,
        "unresolved dependency in closure must fail closed to full snapshot"
    );
    assert_eq!(count_lines(&counter), 3);
}

#[test]
fn argv_env_and_toolchain_change_strictly_misses_cache() {
    let area = TempArea::new("ctx_invalidation");
    let (_repo_dir, counter, py, adapter, mut store, mut server) = setup_py_gate_fixture(&area);

    // Property 5a: Argv change strictly misses.
    let a1 = call_tool(
        &mut server,
        &mut store,
        &adapter,
        "run_tests",
        json!({"command": py, "args": ["tests/check.py", "--tag", "one"]}),
    );
    assert_eq!(a1["cached"], false);
    let a1_hit = call_tool(
        &mut server,
        &mut store,
        &adapter,
        "run_tests",
        json!({"command": py, "args": ["tests/check.py", "--tag", "one"]}),
    );
    assert_eq!(a1_hit["cached"], true);
    let a2 = call_tool(
        &mut server,
        &mut store,
        &adapter,
        "run_tests",
        json!({"command": py, "args": ["tests/check.py", "--tag", "two"]}),
    );
    assert_eq!(a2["cached"], false);

    // Property 5b: Env change (`env_a` vs `env_b`) strictly misses.
    let env_a1 = call_tool(
        &mut server,
        &mut store,
        &adapter,
        "run_tests",
        json!({"suite": "env_a"}),
    );
    assert_eq!(env_a1["cached"], false);
    let env_a2 = call_tool(
        &mut server,
        &mut store,
        &adapter,
        "run_tests",
        json!({"suite": "env_a"}),
    );
    assert_eq!(env_a2["cached"], true);
    let env_b = call_tool(
        &mut server,
        &mut store,
        &adapter,
        "run_tests",
        json!({"suite": "env_b"}),
    );
    assert_eq!(env_b["cached"], false);

    // Property 5c: Toolchain version change strictly misses.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let shim_v1 = area.path().join("bin_v1/python3");
        let shim_v2 = area.path().join("bin_v2/python3");
        for (shim, ver) in [(&shim_v1, "Python 3.11.1"), (&shim_v2, "Python 3.12.2")] {
            fs::create_dir_all(shim.parent().unwrap()).unwrap();
            fs::write(
                shim,
                format!(
                    "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo \"{ver}\"; exit 0; fi\nexec \"{py}\" \"$@\"\n"
                ),
            )
            .unwrap();
            let mut perms = fs::metadata(shim).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(shim, perms).unwrap();
        }
        let before = count_lines(&counter);
        let t1 = call_tool(
            &mut server,
            &mut store,
            &adapter,
            "run_tests",
            json!({"command": shim_v1.to_string_lossy(), "args": ["tests/check.py"]}),
        );
        assert_eq!(t1["cached"], false);
        assert_eq!(count_lines(&counter), before + 1);
        let t1_hit = call_tool(
            &mut server,
            &mut store,
            &adapter,
            "run_tests",
            json!({"command": shim_v1.to_string_lossy(), "args": ["tests/check.py"]}),
        );
        assert_eq!(t1_hit["cached"], true);
        assert_eq!(count_lines(&counter), before + 1);
        let t2 = call_tool(
            &mut server,
            &mut store,
            &adapter,
            "run_tests",
            json!({"command": shim_v2.to_string_lossy(), "args": ["tests/check.py"]}),
        );
        assert_eq!(t2["cached"], false, "toolchain version change must miss");
        assert_eq!(count_lines(&counter), before + 2);
    }
}

#[test]
fn failure_timeout_nocache_and_uncacheable_never_cache_or_hit() {
    let area = TempArea::new("gates_nocache");
    let (_repo_dir, counter, py, adapter, mut store, mut server) = setup_py_gate_fixture(&area);

    // Property 6a: Failed run NEVER enters cache.
    let fail1 = call_tool(
        &mut server,
        &mut store,
        &adapter,
        "run_tests",
        json!({"command": py, "args": ["tests/check.py", "--fail"]}),
    );
    assert_eq!(fail1["passed"], false);
    assert_eq!(fail1["cached"], false);
    assert_eq!(store.test_cache_len().unwrap(), 0);
    let fail2 = call_tool(
        &mut server,
        &mut store,
        &adapter,
        "run_tests",
        json!({"command": py, "args": ["tests/check.py", "--fail"]}),
    );
    assert_eq!(fail2["cached"], false);
    assert_eq!(count_lines(&counter), 2);
    assert_eq!(store.test_cache_len().unwrap(), 0);

    // Property 6b: Timed-out run NEVER enters cache.
    let timed = call_tool(
        &mut server,
        &mut store,
        &adapter,
        "run_tests",
        json!({"command": py, "args": ["tests/check.py", "--sleep"], "timeout_ms": 1000}),
    );
    assert_eq!(timed["timed_out"], true);
    assert_eq!(timed["passed"], false);
    assert_eq!(store.test_cache_len().unwrap(), 0);

    // Property 6c: `cacheable = false` suite bypasses both lookup AND store.
    let u1 = call_tool(
        &mut server,
        &mut store,
        &adapter,
        "run_tests",
        json!({"suite": "uncacheable"}),
    );
    assert_eq!(u1["passed"], true);
    assert_eq!(u1["cached"], false);
    assert_eq!(store.test_cache_len().unwrap(), 0);
    let u2 = call_tool(
        &mut server,
        &mut store,
        &adapter,
        "run_tests",
        json!({"suite": "uncacheable"}),
    );
    assert_eq!(u2["cached"], false);
    assert_eq!(store.test_cache_len().unwrap(), 0);

    // Property 6d: `no_cache: true` bypasses both store (when cold) AND lookup (when warm).
    let nc1 = call_tool(
        &mut server,
        &mut store,
        &adapter,
        "run_tests",
        json!({"command": py, "args": ["tests/check.py", "--tag", "nc"], "no_cache": true}),
    );
    assert_eq!(nc1["passed"], true);
    assert_eq!(nc1["cached"], false);
    assert_eq!(store.test_cache_len().unwrap(), 0);

    let warm = call_tool(
        &mut server,
        &mut store,
        &adapter,
        "run_tests",
        json!({"command": py, "args": ["tests/check.py", "--tag", "nc"]}),
    );
    assert_eq!(warm["cached"], false);
    assert_eq!(store.test_cache_len().unwrap(), 1);
    let hit = call_tool(
        &mut server,
        &mut store,
        &adapter,
        "run_tests",
        json!({"command": py, "args": ["tests/check.py", "--tag", "nc"]}),
    );
    assert_eq!(hit["cached"], true);
    let nc2 = call_tool(
        &mut server,
        &mut store,
        &adapter,
        "run_tests",
        json!({"command": py, "args": ["tests/check.py", "--tag", "nc"], "no_cache": true}),
    );
    assert_eq!(
        nc2["cached"], false,
        "no_cache: true must bypass warm cache"
    );
}

#[test]
fn seeded_dst_trace_preserves_all_test_cache_invariants() {
    use sace_sgp::test_runner::{ClosureDigest, ExecContext, TestRunSpec};

    let area = TempArea::new("seeded_invariants");

    for seed in 0..8u64 {
        let db_path = area.path().join(format!("dst_{seed}.db"));
        let mut store = SqliteStore::open(&db_path, 8).unwrap();
        let mut rng = SplitMix64::new(seed + 40);
        let mut vers = [0i32; 5];
        let mut unresolved = false;
        let mut executed_passes: BTreeSet<String> = BTreeSet::new();

        for step in 0..30u64 {
            match rng.next_u64() % 5 {
                0 => {
                    let pkg = usize::try_from(rng.next_u64() % 5).unwrap();
                    vers[pkg] += 1;
                }
                1 => unresolved = !unresolved,
                _ => {
                    let no_cache = rng.next_u64().is_multiple_of(4);
                    let suite_cacheable = !rng.next_u64().is_multiple_of(5);
                    let argv_tag = rng.next_u64() % 2;
                    let env_tag = rng.next_u64() % 2;
                    let tc_tag = rng.next_u64() % 2;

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
                    let eligible = !no_cache && suite_cacheable;
                    if eligible && let Some(entry) = store.get_cached_test_result(&key).unwrap() {
                        assert_eq!(entry.exit_code, 0);
                        assert!(
                            executed_passes.contains(&key),
                            "seed={seed} step={step}: cache hit without prior real passing run"
                        );
                        continue;
                    }
                    let oracle_pass =
                        argv_tag == 0 && env_tag == 0 && tc_tag == 0 && vers[0] % 2 == 0;
                    if oracle_pass {
                        executed_passes.insert(key.clone());
                        if eligible {
                            store
                                .put_cached_test_result(
                                    &key,
                                    &sace_engine::CachedTestResult {
                                        exit_code: 0,
                                        stdout_tail: "ok".into(),
                                        stderr_tail: String::new(),
                                        duration_ms: 5,
                                        created_at: step + 1,
                                        last_used_at: step + 1,
                                    },
                                )
                                .unwrap();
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
