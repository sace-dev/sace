//! End-to-end tests for the full authoring surface and the sandboxed test runner:
//! `create_container`, `delete_container`, `update_container_imports`, `create_symbol` and
//! `run_tests`, driven through the in-process `sace-sgp` `SgpServer` with the REAL TypeScript
//! (`tsgo`), Python and Rust adapters, on BOTH `MemoryStore` and `SqliteStore`.
//!
//! 1. Full lifecycle per language: create a file + symbols, wire imports, call the new symbol
//!    from an existing file, run the real test suite (`node --test` / `pytest` / `cargo test`)
//!    ON THE STAGED TX (catching a type-correct but runtime-wrong implementation first), commit,
//!    surgical `export_git`, then `delete_container` and export the deletion.
//! 2. Every Phase 2 authoring guard under real concurrency (two agents, one server).
//! 3. `run_tests` resource bounds: timeout + process-group kill, output cap, no shell, scratch
//!    cleanup, scaffolding rules, GC pins, zero mutation of `repo_root`.
//! 4. Seeded DST (32+ seeds per store) over random interleavings of every authoring op plus
//!    `gc_sweep`, asserting HEAD soundness after every commit.

use sace_adapter_stdio::StdioAdapter;
use sace_engine::{
    CommitEngine, CommitError, LanguageAdapter, MemoryStore, MergeConflict, MergeEngine,
    MergeOutcome, ObjectStore, SoundnessMode,
};
use sace_model::{Container, ContainerId, Snapshot, SymbolId, SymbolVersion};
use sace_sgp::{SgpServer, ToolRequest};
use sace_sim::{MockAdapter, MockBody, SplitMix64, make_symbol};
use sace_store_sqlite::SqliteStore;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

// ─────────────────────────────────────────────────────────────────────────────────────────
// Shared harness
// ─────────────────────────────────────────────────────────────────────────────────────────

pub(crate) fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

pub(crate) fn unique_tmp(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("sace_auth_{tag}_{}", crate::unique_suffix()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    sace_host::canonical_plain(&dir).unwrap()
}

pub(crate) fn write_files(dir: &Path, files: &[(&str, &str)]) {
    for (rel, text) in files {
        let p = dir.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }
}

/// Every file (and symlink target) under `dir`, for "`repo_root` is never mutated" checks.
pub(crate) fn tree_digest(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        let mut ents: Vec<_> = fs::read_dir(dir).unwrap().flatten().collect();
        ents.sort_by_key(fs::DirEntry::file_name);
        for e in ents {
            let p = e.path();
            let rel = p
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            let meta = fs::symlink_metadata(&p).unwrap();
            if meta.file_type().is_symlink() {
                out.insert(
                    format!("{rel} ->"),
                    fs::read_link(&p)
                        .unwrap()
                        .to_string_lossy()
                        .as_bytes()
                        .to_vec(),
                );
            } else if meta.is_dir() {
                out.insert(format!("{rel}/"), Vec::new());
                walk(root, &p, out);
            } else {
                out.insert(rel, fs::read(&p).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

/// Copy a fixture tree (regular files only; symlinks are recreated) into `dst`.
fn copy_tree(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for e in fs::read_dir(src).unwrap().flatten() {
        let p = e.path();
        let to = dst.join(e.file_name());
        let meta = fs::symlink_metadata(&p).unwrap();
        if meta.file_type().is_symlink() {
            crate::symlink(fs::read_link(&p).unwrap(), &to);
        } else if meta.is_dir() {
            copy_tree(&p, &to);
        } else {
            fs::copy(&p, &to).unwrap();
        }
    }
}

pub(crate) fn ts_adapter(repo: &Path) -> StdioAdapter {
    let script = workspace_root().join("adapters/ts/dist/index.js");
    assert!(
        script.exists(),
        "build adapters/ts first (npm ci && npm run build): missing {}",
        script.display()
    );
    StdioAdapter::spawn_with_env(
        "typescript",
        SoundnessMode::StaticSound,
        "node",
        &[script.to_str().unwrap()],
        &[
            ("SACE_REPO_ROOT", repo.to_str().unwrap()),
            ("SACE_TS_ENGINE", "tsgo"),
        ],
    )
    .expect("spawn TS adapter")
}

fn py_adapter() -> StdioAdapter {
    let script = workspace_root().join("adapters/py/sace_adapter_py.py");
    let python = std::env::var("SACE_PYTHON").unwrap_or_else(|_| crate::default_python());
    StdioAdapter::spawn(
        "python",
        SoundnessMode::DynamicPartial,
        &python,
        &["-B", script.to_str().unwrap()],
    )
    .expect("spawn Python adapter")
}

fn cargo() -> String {
    std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string())
}

/// Build `adapters/rs` (standalone workspace) once per test binary.
fn rs_adapter_bin() -> PathBuf {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let root = workspace_root();
        let status = sace_host::command(cargo())
            .args(["build", "--quiet", "--manifest-path"])
            .arg(root.join("adapters/rs/Cargo.toml"))
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("CARGO_BUILD_TARGET_DIR")
            .current_dir(root.join("adapters/rs"))
            .status()
            .expect("cargo build adapters/rs");
        assert!(status.success(), "cargo build adapters/rs failed");
        root.join("adapters/rs/target/debug")
            .join(format!("sace-adapter-rs{}", std::env::consts::EXE_SUFFIX))
    })
    .clone()
}

pub(crate) fn rs_adapter(scratch: &Path) -> StdioAdapter {
    let target = workspace_root().join("target").join("sace-rs-check");
    StdioAdapter::spawn_with_env(
        "rust",
        SoundnessMode::StaticSound,
        rs_adapter_bin().to_str().unwrap(),
        &[],
        &[
            ("SACE_RS_SCRATCH_DIR", scratch.to_str().unwrap()),
            ("SACE_RS_TARGET_DIR", target.to_str().unwrap()),
        ],
    )
    .expect("spawn Rust adapter")
}

/// A Python interpreter with `pytest` importable (`SACE_PYTEST_PYTHON`, else the first of a
/// few common names). Fails loudly when none exists: the Python lifecycle REQUIRES real pytest.
fn pytest_python() -> String {
    static PY: OnceLock<String> = OnceLock::new();
    PY.get_or_init(|| {
        let mut candidates: Vec<String> = Vec::new();
        if let Ok(p) = std::env::var("SACE_PYTEST_PYTHON") {
            candidates.push(p);
        }
        candidates.extend(
            sace_host::resolve_python(None)
                .into_iter()
                .chain(
                    ["python3.13", "python3.12", "python3.11", "python"]
                        .into_iter()
                        .filter_map(|name| sace_host::resolve_program(name, None)),
                )
                .map(|path| path.to_string_lossy().into_owned()),
        );
        candidates
            .into_iter()
            .find(|py| {
                sace_host::command(py)
                    .args(["-c", "import pytest"])
                    .output()
                    .is_ok_and(|o| o.status.success())
            })
            .expect(
                "no Python interpreter with pytest found (set SACE_PYTEST_PYTHON or `pip install pytest`)",
            )
    })
    .clone()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StoreKind {
    Memory,
    Sqlite,
}

fn open_store(kind: StoreKind, root: Snapshot, dir: &Path) -> Box<dyn ObjectStore> {
    match kind {
        StoreKind::Memory => Box::new(MemoryStore::init_with_root(root, "main").0),
        StoreKind::Sqlite => {
            let mut s =
                SqliteStore::open(dir.join(format!("{}.sace.db", crate::unique_suffix())), 16)
                    .unwrap();
            s.ensure_root(root, "main").unwrap();
            Box::new(s)
        }
    }
}

/// In-process `sace-sgp` server + store + adapter, called as named agents (sessions).
struct Sgp<'a> {
    server: SgpServer,
    store: Box<dyn ObjectStore>,
    adapter: &'a dyn LanguageAdapter,
}

impl<'a> Sgp<'a> {
    fn new(
        store: Box<dyn ObjectStore>,
        adapter: &'a dyn LanguageAdapter,
        repo: Option<&Path>,
    ) -> Self {
        let mut server = SgpServer::new(3, 64);
        if let Some(r) = repo {
            server = server.with_repo_root(r);
        }
        Self {
            server,
            store,
            adapter,
        }
    }

    fn call(&mut self, agent: &str, tool: &str, params: Value) -> (bool, Value) {
        let resp = self.server.handle(
            &mut *self.store,
            self.adapter,
            &ToolRequest {
                session_id: agent.to_string(),
                tool: tool.to_string(),
                params,
            },
        );
        (resp.ok, resp.result)
    }

    fn ok(&mut self, agent: &str, tool: &str, params: Value) -> Value {
        let (ok, r) = self.call(agent, tool, params);
        assert!(ok, "`{tool}` ({agent}) failed: {r:#}");
        r
    }

    fn err(&mut self, agent: &str, tool: &str, params: Value) -> String {
        let (ok, r) = self.call(agent, tool, params);
        assert!(!ok, "`{tool}` ({agent}) unexpectedly succeeded: {r:#}");
        format!("{} {}", r["error"].as_str().unwrap_or_default(), r)
    }

    fn begin(&mut self, agent: &str) -> u64 {
        self.ok(agent, "begin_tx", json!({}))["tx_id"]
            .as_u64()
            .unwrap()
    }

    fn head(&self) -> Snapshot {
        let cid = self.store.get_ref("main").unwrap();
        let c = self.store.get_commit(&cid).unwrap();
        self.store.get_snapshot(&c.snapshot_id).unwrap()
    }

    fn head_commit(&self) -> String {
        self.store.get_ref("main").unwrap()
    }
}

fn ctr_by_path<'s>(snap: &'s Snapshot, path: &str) -> &'s Container {
    snap.containers
        .values()
        .find(|c| c.path_meta == path)
        .unwrap_or_else(|| panic!("no container at `{path}`"))
}

fn live_named<'s>(snap: &'s Snapshot, name: &str) -> &'s SymbolVersion {
    snap.live_symbols()
        .map(|(_, sv)| sv)
        .find(|sv| sv.display_name == name)
        .unwrap_or_else(|| panic!("no live symbol `{name}`"))
}

/// HEAD soundness used by every suite: no ghost container / orphaned live symbol, exact
/// `members`, unique paths, unique scopes, no dangling resolved refs.
fn assert_head_sound(snap: &Snapshot, ctx: &str) {
    let mut by_ctr: BTreeMap<&ContainerId, BTreeSet<&SymbolId>> = BTreeMap::new();
    for (sid, sv) in snap.live_symbols() {
        assert!(
            snap.containers.contains_key(&sv.container_id),
            "{ctx}: live symbol `{sid}` sits in missing container `{}`",
            sv.container_id
        );
        by_ctr.entry(&sv.container_id).or_default().insert(sid);
        for dep in sv.resolved_deps() {
            assert!(
                snap.symbols.get(&dep).is_some_and(|d| d.alive),
                "{ctx}: `{sid}` has dangling ref `{dep}`"
            );
        }
    }
    let mut paths = BTreeSet::new();
    for (cid, c) in &snap.containers {
        assert!(
            paths.insert(&c.path_meta),
            "{ctx}: duplicate path `{}`",
            c.path_meta
        );
        let members: Vec<&SymbolId> = c.members.iter().collect();
        let set: BTreeSet<&SymbolId> = members.iter().copied().collect();
        assert_eq!(
            set.len(),
            members.len(),
            "{ctx}: duplicate members in `{cid}`"
        );
        let expected = by_ctr.remove(cid).unwrap_or_default();
        assert_eq!(set, expected, "{ctx}: inexact members of `{cid}`");
    }
    let mut scopes = BTreeSet::new();
    for (sid, sv) in snap.live_symbols() {
        assert!(
            scopes.insert(sv.scope_key()),
            "{ctx}: duplicate scope of `{sid}`"
        );
    }
}

// ─────────────────────────────────────────────────────────────────────────────────────────
// 1. Full lifecycle across TypeScript, Python and Rust
// ─────────────────────────────────────────────────────────────────────────────────────────

/// One language's lifecycle script (see `run_lifecycle`).
struct LangCase {
    name: &'static str,
    fixture: Vec<(&'static str, String)>,
    /// Extra symlinks created in the fixture (`rel -> absolute target`).
    links: Vec<(&'static str, PathBuf)>,
    new_path: &'static str,
    new_symbol_buggy: &'static str,
    new_symbol_fixed: &'static str,
    /// Extra symbols created in existing containers (e.g. Rust `pub mod strings;`).
    extra_symbols: Vec<(&'static str, &'static str)>,
    caller_path: &'static str,
    caller_name: &'static str,
    import_line: &'static str,
    caller_body_new: &'static str,
    caller_body_old: &'static str,
    test_cmd: (String, Vec<String>),
    /// Exact surgically exported caller file after the first commit.
    expected_caller_file: &'static str,
    /// Exact (banner-free) exported new file after the first commit.
    expected_new_file: &'static str,
}

fn run_lifecycle(case: &LangCase, adapter: &StdioAdapter, repo: &Path, kind: StoreKind) {
    let ctx = format!("[{} / {kind:?}]", case.name);
    let tmp = unique_tmp(&format!("life_{}", case.name));
    let root = adapter
        .import_repo(repo.to_str().unwrap())
        .expect("import fixture repo");
    let digest0 = tree_digest(repo);
    let store = open_store(kind, root.clone(), &tmp);
    let mut sgp = Sgp::new(store, adapter, Some(repo));
    let root_commit = sgp.head_commit();
    let (prog, args) = (&case.test_cmd.0, &case.test_cmd.1);

    // TDD: the committed base fails the (already written) test.
    let base_run = sgp.ok(
        "agent",
        "run_tests",
        json!({ "command": prog, "args": args, "timeout_ms": 240_000 }),
    );
    assert_eq!(
        base_run["passed"], false,
        "{ctx} base must fail its test first: {base_run:#}"
    );
    assert_eq!(base_run["tx_id"], Value::Null);
    assert!(
        !Path::new(base_run["workspace"].as_str().unwrap()).exists(),
        "{ctx} scratch leaked"
    );

    // Author: new file + symbol (type-correct but WRONG at runtime), imports, caller edit.
    let tx = sgp.begin("agent");
    let created = sgp.ok(
        "agent",
        "create_container",
        json!({ "tx_id": tx, "path": case.new_path }),
    );
    let new_cid = created["container_id"].as_str().unwrap().to_string();
    // A just-created container with ZERO symbols projects cleanly through the real adapter.
    let empty = sgp.ok(
        "agent",
        "run_tests",
        json!({ "tx_id": tx, "command": "test", "args": ["-f", case.new_path] }),
    );
    assert_eq!(
        empty["passed"], true,
        "{ctx} empty new container must project: {empty:#}"
    );
    let sym = sgp.ok(
        "agent",
        "create_symbol",
        json!({ "tx_id": tx, "container_id": new_cid, "body": case.new_symbol_buggy }),
    );
    assert_eq!(
        sym["display_name"], "shout",
        "{ctx} parse_symbol name: {sym:#}"
    );
    assert_eq!(
        sym["advisory_diagnostics"],
        json!([]),
        "{ctx} buggy shout still type-checks: {sym:#}"
    );
    let shout_id = sym["symbol_id"].as_str().unwrap().to_string();
    for (path, body) in &case.extra_symbols {
        let r = sgp.ok(
            "agent",
            "create_symbol",
            json!({ "tx_id": tx, "path": path, "body": body }),
        );
        assert_eq!(
            r["advisory_diagnostics"],
            json!([]),
            "{ctx} extra symbol: {r:#}"
        );
    }
    let imp = sgp.ok(
        "agent",
        "update_container_imports",
        json!({ "tx_id": tx, "path": case.caller_path, "add": [case.import_line] }),
    );
    assert!(
        imp["external_imports"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l == case.import_line)
    );
    let caller_id = live_named(&root, case.caller_name).symbol_id.clone();
    let w = sgp.ok(
        "agent",
        "write_symbol",
        json!({ "tx_id": tx, "symbol_id": caller_id, "body": case.caller_body_new, "include_refs": true }),
    );
    assert_eq!(
        w["advisory_diagnostics"],
        json!([]),
        "{ctx} caller edit: {w:#}"
    );
    assert!(
        w["refs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["to"] == shout_id.as_str()),
        "{ctx} caller must gain a resolved edge to the new symbol: {w:#}"
    );

    // run_tests on the STAGED tx catches the runtime bug before commit.
    let red = sgp.ok(
        "agent",
        "run_tests",
        json!({ "tx_id": tx, "command": prog, "args": args, "timeout_ms": 240_000 }),
    );
    assert_eq!(
        red["passed"], false,
        "{ctx} buggy staged impl must fail: {red:#}"
    );
    assert_eq!(red["timed_out"], false);
    assert_ne!(red["exit_code"], json!(0));
    assert_eq!(red["tx_id"], json!(tx));
    assert!(
        !Path::new(red["workspace"].as_str().unwrap()).exists(),
        "{ctx} scratch leaked"
    );

    // Fix the new symbol in the same tx; the staged suite goes green.
    let fix = sgp.ok(
        "agent",
        "write_symbol",
        json!({ "tx_id": tx, "symbol_id": shout_id, "body": case.new_symbol_fixed }),
    );
    assert_eq!(fix["advisory_diagnostics"], json!([]), "{ctx} fix: {fix:#}");
    let green = sgp.ok(
        "agent",
        "run_tests",
        json!({ "tx_id": tx, "command": prog, "args": args, "timeout_ms": 240_000 }),
    );
    assert_eq!(
        green["passed"], true,
        "{ctx} fixed staged impl must pass: {green:#}"
    );
    assert_eq!(green["exit_code"], json!(0));

    let c1 = sgp.ok("agent", "commit", json!({ "tx_id": tx }));
    let c1_id = c1["commit_id"].as_str().unwrap().to_string();
    let head = sgp.head();
    assert_head_sound(&head, &ctx);
    let new_ctr = ctr_by_path(&head, case.new_path);
    assert_eq!(
        new_ctr.members,
        vec![shout_id.clone()],
        "{ctx} members of the new container"
    );
    assert!(
        ctr_by_path(&head, case.caller_path)
            .external_imports
            .iter()
            .any(|l| l == case.import_line)
    );

    // Surgical export onto a copy of the original files: exact, banner-free files.
    let out = tmp.join("out");
    copy_tree(repo, &out);
    let export1 = sgp.ok(
        "agent",
        "export_git",
        json!({ "out_dir": out.to_str().unwrap(), "surgical": true, "base_ref": root_commit }),
    );
    let written: Vec<&str> = export1["files_written"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(
        written.contains(&case.new_path) && written.contains(&case.caller_path),
        "{ctx} {export1:#}"
    );
    let caller_text = fs::read_to_string(out.join(case.caller_path)).unwrap();
    assert_eq!(
        caller_text, case.expected_caller_file,
        "{ctx} exported caller file"
    );
    let new_text = fs::read_to_string(out.join(case.new_path)).unwrap();
    assert!(
        !new_text.contains(sace_engine::slice::GENERATED_BANNER_MARKER),
        "{ctx} banner leaked: {new_text}"
    );
    assert_eq!(new_text, case.expected_new_file, "{ctx} exported new file");
    // The exported tree passes the real test suite natively, outside SACE.
    let mut native = sace_host::command(prog);
    native.args(args).current_dir(&out);
    if prog == "cargo" {
        native.env("CARGO_TARGET_DIR", tmp.join("native-target"));
        for (k, _) in std::env::vars_os() {
            let k = k.to_string_lossy().to_string();
            if k.starts_with("CARGO_") && k != "CARGO_HOME" {
                native.env_remove(&k);
            }
        }
        native.env("CARGO_TARGET_DIR", tmp.join("native-target"));
    }
    let native = native.output().unwrap();
    assert!(
        native.status.success(),
        "{ctx} exported tree fails natively: {}{}",
        String::from_utf8_lossy(&native.stdout),
        String::from_utf8_lossy(&native.stderr)
    );

    // Delete the file again: un-wire the caller, then delete_container.
    let tx2 = sgp.begin("agent");
    sgp.ok(
        "agent",
        "update_container_imports",
        json!({ "tx_id": tx2, "path": case.caller_path, "remove": [case.import_line] }),
    );
    sgp.ok(
        "agent",
        "write_symbol",
        json!({ "tx_id": tx2, "symbol_id": caller_id, "body": case.caller_body_old }),
    );
    for (path, _) in &case.extra_symbols {
        let ctr = ctr_by_path(&head, path);
        let extra = head
            .live_symbols()
            .map(|(_, sv)| sv)
            .find(|sv| {
                sv.container_id == ctr.container_id && !root.symbols.contains_key(&sv.symbol_id)
            })
            .unwrap();
        sgp.ok(
            "agent",
            "delete_symbol",
            json!({ "tx_id": tx2, "symbol_id": extra.symbol_id }),
        );
    }
    let not_empty = sgp.err(
        "agent",
        "delete_container",
        json!({ "tx_id": tx2, "path": case.new_path }),
    );
    assert!(
        not_empty.contains("still has 1 live symbols"),
        "{ctx} {not_empty}"
    );
    let del = sgp.ok(
        "agent",
        "delete_container",
        json!({ "tx_id": tx2, "path": case.new_path, "cascade_symbols": true }),
    );
    assert_eq!(del["tombstoned"], json!([shout_id]), "{ctx} {del:#}");
    assert_eq!(
        del["advisory_diagnostics"],
        json!([]),
        "{ctx} caller was un-wired: {del:#}"
    );
    // The deleted file is absent from the staged scratch workspace.
    let absent = sgp.ok(
        "agent",
        "run_tests",
        json!({ "tx_id": tx2, "command": "test", "args": ["!", "-e", case.new_path] }),
    );
    assert_eq!(
        absent["passed"], true,
        "{ctx} deleted file leaked into scratch: {absent:#}"
    );
    sgp.ok("agent", "commit", json!({ "tx_id": tx2 }));
    let head2 = sgp.head();
    assert_head_sound(&head2, &ctx);
    assert!(
        head2
            .containers
            .values()
            .all(|c| c.path_meta != case.new_path),
        "{ctx} ghost container"
    );
    assert!(!head2.symbols[&shout_id].alive);

    let export2 = sgp.ok(
        "agent",
        "export_git",
        json!({ "out_dir": out.to_str().unwrap(), "surgical": true, "base_ref": c1_id }),
    );
    assert!(
        export2["files_deleted"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p == case.new_path),
        "{ctx} {export2:#}"
    );
    assert!(!out.join(case.new_path).exists(), "{ctx} exported deletion");
    assert_eq!(
        fs::read_to_string(out.join(case.caller_path)).unwrap(),
        fs::read_to_string(repo.join(case.caller_path)).unwrap(),
        "{ctx} caller file restored byte-for-byte"
    );

    assert_eq!(tree_digest(repo), digest0, "{ctx} repo_root was mutated");
    let _ = fs::remove_dir_all(&tmp);
}

pub(crate) const TS_RESOLVE_HOOK: &str = r#"// Map `./x.js` specifiers to `./x.ts` sources so `node --test` runs TypeScript directly.
import { registerHooks } from "node:module";
import { existsSync } from "node:fs";
import { fileURLToPath } from "node:url";

registerHooks({
  resolve(specifier, context, nextResolve) {
    if (specifier.startsWith(".") && specifier.endsWith(".js") && context.parentURL) {
      const ts = new URL(specifier.slice(0, -3) + ".ts", context.parentURL);
      if (existsSync(fileURLToPath(ts))) return nextResolve(ts.href, context);
    }
    return nextResolve(specifier, context);
  },
});
"#;

pub(crate) const TS_CONFIG: &str = r#"{
  "compilerOptions": {
    "target": "ES2022",
    "module": "NodeNext",
    "moduleResolution": "NodeNext",
    "strict": true,
    "noEmit": true,
    "skipLibCheck": true,
    "types": ["node"]
  },
  "include": ["src", "test"]
}
"#;

fn ts_case() -> LangCase {
    LangCase {
        name: "ts",
        fixture: vec![
            ("package.json", "{ \"name\": \"fx\", \"private\": true, \"type\": \"module\" }\n".into()),
            ("tsconfig.json", TS_CONFIG.into()),
            ("ts-resolve.mjs", TS_RESOLVE_HOOK.into()),
            (
                "src/greet.ts",
                "export function greet(name: string): string {\n  return \"hello \" + name;\n}\n".into(),
            ),
            (
                "test/greet.test.ts",
                "import { test } from \"node:test\";\nimport assert from \"node:assert/strict\";\nimport { greet } from \"../src/greet.js\";\n\ntest(\"greet shouts the name\", () => {\n  assert.equal(greet(\"bob\"), \"hello BOB!\");\n});\n".into(),
            ),
        ],
        links: vec![("node_modules", workspace_root().join("adapters/ts/node_modules"))],
        new_path: "src/strings.ts",
        new_symbol_buggy: "export function shout(s: string): string {\n  return s.toLowerCase() + \"!\";\n}",
        new_symbol_fixed: "export function shout(s: string): string {\n  return s.toUpperCase() + \"!\";\n}",
        extra_symbols: vec![],
        caller_path: "src/greet.ts",
        caller_name: "greet",
        import_line: "import { shout } from \"./strings.js\";",
        caller_body_new: "export function greet(name: string): string {\n  return \"hello \" + shout(name);\n}",
        caller_body_old: "export function greet(name: string): string {\n  return \"hello \" + name;\n}",
        test_cmd: (
            "node".into(),
            vec!["--import".into(), "./ts-resolve.mjs".into(), "--test".into(), "test/greet.test.ts".into()],
        ),
        expected_caller_file: "import { shout } from \"./strings.js\";\n\nexport function greet(name: string): string {\n  return \"hello \" + shout(name);\n}\n",
        expected_new_file: "export function shout(s: string): string {\n  return s.toUpperCase() + \"!\";\n}\n\n",
    }
}

fn py_case() -> LangCase {
    LangCase {
        name: "py",
        fixture: vec![
            (
                "pyproject.toml",
                "[project]\nname = \"calc\"\nversion = \"0.1.0\"\n\n[tool.pytest.ini_options]\ntestpaths = [\"tests\"]\n".into(),
            ),
            ("calc/__init__.py", "\"\"\"Tiny calc package.\"\"\"\n".into()),
            ("calc/greet.py", "def greet(name: str) -> str:\n    return \"hello \" + name\n".into()),
            (
                "tests/test_greet.py",
                "from calc.greet import greet\n\n\ndef test_greet_shouts():\n    assert greet(\"bob\") == \"hello BOB!\"\n".into(),
            ),
        ],
        links: vec![],
        new_path: "calc/strings.py",
        new_symbol_buggy: "def shout(s: str) -> str:\n    return s.lower() + \"!\"",
        new_symbol_fixed: "def shout(s: str) -> str:\n    return s.upper() + \"!\"",
        extra_symbols: vec![],
        caller_path: "calc/greet.py",
        caller_name: "greet",
        import_line: "from .strings import shout",
        caller_body_new: "def greet(name: str) -> str:\n    return \"hello \" + shout(name)",
        caller_body_old: "def greet(name: str) -> str:\n    return \"hello \" + name",
        test_cmd: (
            pytest_python(),
            vec!["-m".into(), "pytest".into(), "-q".into(), "-p".into(), "no:cacheprovider".into()],
        ),
        expected_caller_file: "from .strings import shout\n\ndef greet(name: str) -> str:\n    return \"hello \" + shout(name)\n",
        expected_new_file: "def shout(s: str) -> str:\n    return s.upper() + \"!\"\n",
    }
}

fn rs_case() -> LangCase {
    LangCase {
        name: "rs",
        fixture: vec![
            (
                "Cargo.toml",
                "[package]\nname = \"calc\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\n".into(),
            ),
            ("src/lib.rs", "//! Tiny calc crate.\n\npub mod greet;\n".into()),
            ("src/greet.rs", "pub fn greet(name: &str) -> String {\n    format!(\"hello {name}\")\n}\n".into()),
            (
                "tests/greet.rs",
                "#[test]\nfn greet_shouts() {\n    assert_eq!(calc::greet::greet(\"bob\"), \"hello BOB!\");\n}\n".into(),
            ),
        ],
        links: vec![],
        new_path: "src/strings.rs",
        new_symbol_buggy: "pub fn shout(s: &str) -> String {\n    format!(\"{}!\", s.to_lowercase())\n}",
        new_symbol_fixed: "pub fn shout(s: &str) -> String {\n    format!(\"{}!\", s.to_uppercase())\n}",
        extra_symbols: vec![("src/lib.rs", "pub mod strings;")],
        caller_path: "src/greet.rs",
        caller_name: "greet",
        import_line: "use crate::strings::shout;",
        caller_body_new: "pub fn greet(name: &str) -> String {\n    format!(\"hello {}\", shout(name))\n}",
        caller_body_old: "pub fn greet(name: &str) -> String {\n    format!(\"hello {name}\")\n}",
        test_cmd: ("cargo".into(), vec!["test".into(), "-q".into()]),
        expected_caller_file: "use crate::strings::shout;\n\npub fn greet(name: &str) -> String {\n    format!(\"hello {}\", shout(name))\n}\n",
        expected_new_file: "pub fn shout(s: &str) -> String {\n    format!(\"{}!\", s.to_uppercase())\n}\n",
    }
}

fn materialize(case: &LangCase) -> PathBuf {
    let repo = unique_tmp(&format!("repo_{}", case.name));
    let files: Vec<(&str, &str)> = case.fixture.iter().map(|(p, t)| (*p, t.as_str())).collect();
    write_files(&repo, &files);
    for (rel, target) in &case.links {
        crate::symlink(target, repo.join(rel));
    }
    repo
}

#[test]
fn lifecycle_typescript_tsgo_node_test_on_staged_tx() {
    let case = ts_case();
    let repo = materialize(&case);
    let adapter = ts_adapter(&repo);
    run_lifecycle(&case, &adapter, &repo, StoreKind::Sqlite);
    run_lifecycle(&case, &adapter, &repo, StoreKind::Memory);
    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn lifecycle_python_pytest_on_staged_tx() {
    let case = py_case();
    let repo = materialize(&case);
    let adapter = py_adapter();
    run_lifecycle(&case, &adapter, &repo, StoreKind::Sqlite);
    run_lifecycle(&case, &adapter, &repo, StoreKind::Memory);
    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn lifecycle_rust_cargo_test_on_staged_tx() {
    let case = rs_case();
    let repo = materialize(&case);
    let scratch = unique_tmp("rs_adapter_scratch");
    let adapter = rs_adapter(&scratch);
    run_lifecycle(&case, &adapter, &repo, StoreKind::Sqlite);
    run_lifecycle(&case, &adapter, &repo, StoreKind::Memory);
    // `run_tests` keeps a persistent per-repo CARGO_TARGET_DIR for incremental builds; this
    // repo is throwaway, so remove its target dir too.
    let _ = fs::remove_dir_all(sace_sgp::test_runner::per_process_target_dir(
        Some(Path::new(&repo)),
        std::process::id(),
    ));
    let _ = fs::remove_dir_all(&repo);
    let _ = fs::remove_dir_all(&scratch);
}

// ─────────────────────────────────────────────────────────────────────────────────────────
// 2. Phase 2 authoring guards under concurrency (TypeScript, both stores)
// ─────────────────────────────────────────────────────────────────────────────────────────

fn guard_fixture() -> PathBuf {
    let repo = unique_tmp("guards_repo");
    write_files(
        &repo,
        &[
            (
                "package.json",
                "{ \"name\": \"guards\", \"private\": true, \"type\": \"module\" }\n",
            ),
            (
                "tsconfig.json",
                "{ \"compilerOptions\": { \"target\": \"ES2022\", \"module\": \"NodeNext\", \"moduleResolution\": \"NodeNext\", \"strict\": true, \"noEmit\": true, \"skipLibCheck\": true }, \"include\": [\"src\"] }\n",
            ),
            (
                "node_modules/fmtlib/package.json",
                "{ \"name\": \"fmtlib\", \"version\": \"1.0.0\", \"type\": \"module\", \"main\": \"index.js\", \"types\": \"index.d.ts\" }\n",
            ),
            (
                "node_modules/fmtlib/index.d.ts",
                "export declare function pad(s: string, n: number): string;\n",
            ),
            (
                "node_modules/fmtlib/index.js",
                "export function pad(s, n) { return s.padStart(n); }\n",
            ),
            (
                "src/a.ts",
                "export function base(): number {\n  return 1;\n}\n",
            ),
            (
                "src/io.ts",
                "import { pad } from \"fmtlib\";\n\nexport function label(s: string): string {\n  return pad(s, 8);\n}\n",
            ),
        ],
    );
    repo
}

fn guards_suite(kind: StoreKind) {
    let repo = guard_fixture();
    let tmp = unique_tmp(&format!("guards_{kind:?}"));
    let ad = ts_adapter(&repo);
    let root = ad.import_repo(repo.to_str().unwrap()).unwrap();
    let fresh = || Sgp::new(open_store(kind, root.clone(), &tmp), &ad, Some(&repo));
    let a_ts = ctr_by_path(&root, "src/a.ts").container_id.clone();
    let io_ts = ctr_by_path(&root, "src/io.ts").container_id.clone();
    let label = live_named(&root, "label").symbol_id.clone();
    let pad_import = "import { pad } from \"fmtlib\";";

    // G1: two agents create DIFFERENT symbols in the SAME container -> both land.
    {
        let mut m = fresh();
        let (a, b) = (m.begin("A"), m.begin("B"));
        let first_sym = m.ok("A", "create_symbol", json!({ "tx_id": a, "container_id": a_ts, "body": "export function foo(): number {\n  return base() + 1;\n}" }));
        let second_sym = m.ok("B", "create_symbol", json!({ "tx_id": b, "container_id": a_ts, "body": "export function bar(): number {\n  return base() + 2;\n}" }));
        m.ok("A", "commit", json!({ "tx_id": a }));
        m.ok("B", "commit", json!({ "tx_id": b }));
        let head = m.head();
        assert_head_sound(&head, "G1");
        let members = &head.containers[&a_ts].members;
        for id in [&first_sym["symbol_id"], &second_sym["symbol_id"]] {
            assert!(
                members.iter().any(|mm| mm == id.as_str().unwrap()),
                "G1 members {members:?}"
            );
        }
        assert_eq!(members.len(), 3, "G1 members {members:?}");
        let proj = m.ok(
            "A",
            "read_container",
            json!({ "container_id": a_ts, "bodies": true }),
        );
        let text = proj["files"]["src/a.ts"].as_str().unwrap();
        assert!(
            text.contains("function foo")
                && text.contains("function bar")
                && text.contains("function base"),
            "{text}"
        );
    }

    // G2: same (container, parent, namespace, display_name) -> second commit ScopeCollision.
    {
        let mut m = fresh();
        let (a, b) = (m.begin("A"), m.begin("B"));
        let dup = "export function dup(): number {\n  return 2;\n}";
        m.ok(
            "A",
            "create_symbol",
            json!({ "tx_id": a, "container_id": a_ts, "body": dup }),
        );
        m.ok(
            "B",
            "create_symbol",
            json!({ "tx_id": b, "container_id": a_ts, "body": dup }),
        );
        // Same-tx duplicates and collisions with a base symbol are rejected at stage time.
        let same_tx = m.err(
            "A",
            "create_symbol",
            json!({ "tx_id": a, "container_id": a_ts, "body": dup }),
        );
        assert!(same_tx.contains("scope collision"), "{same_tx}");
        let vs_base = m.err("A", "create_symbol", json!({ "tx_id": a, "container_id": a_ts, "body": "export function base(): number {\n  return 9;\n}" }));
        assert!(vs_base.contains("scope collision"), "{vs_base}");
        m.ok("A", "commit", json!({ "tx_id": a }));
        let err = m.err("B", "commit", json!({ "tx_id": b }));
        assert!(err.contains("scope collision"), "G2: {err}");
        assert_head_sound(&m.head(), "G2");
    }

    // G3: two agents create the SAME path -> second ContainerConflict (same id and distinct ids).
    {
        let mut m = fresh();
        let (a, b) = (m.begin("A"), m.begin("B"));
        m.ok(
            "A",
            "create_container",
            json!({ "tx_id": a, "path": "src/new.ts" }),
        );
        m.ok(
            "B",
            "create_container",
            json!({ "tx_id": b, "path": "src/new.ts" }),
        );
        let (a2, b2) = (m.begin("A"), m.begin("B"));
        m.ok(
            "A",
            "create_container",
            json!({ "tx_id": a2, "path": "src/other.ts", "container_id": "ctr_a_other" }),
        );
        m.ok(
            "B",
            "create_container",
            json!({ "tx_id": b2, "path": "src/other.ts", "container_id": "ctr_b_other" }),
        );
        m.ok("A", "commit", json!({ "tx_id": a }));
        let err = m.err("B", "commit", json!({ "tx_id": b }));
        assert!(err.contains("container conflict"), "G3 same id: {err}");
        m.ok("A", "commit", json!({ "tx_id": a2 }));
        let err2 = m.err("B", "commit", json!({ "tx_id": b2 }));
        assert!(err2.contains("container conflict"), "G3 same path: {err2}");
        let head = m.head();
        assert_head_sound(&head, "G3");
        assert!(
            head.containers.contains_key("ctr_a_other")
                && !head.containers.contains_key("ctr_b_other")
        );
        // A later tx sees the path as taken at stage time.
        let c = m.begin("C");
        let err3 = m.err(
            "C",
            "create_container",
            json!({ "tx_id": c, "path": "src/new.ts", "container_id": "ctr_c_new" }),
        );
        assert!(err3.contains("container conflict"), "{err3}");
    }

    // G4: create_symbol in C vs concurrent delete_container(C), both commit orders.
    for delete_first in [true, false] {
        let mut m = fresh();
        let setup = m.begin("S");
        m.ok(
            "S",
            "create_container",
            json!({ "tx_id": setup, "path": "src/c.ts" }),
        );
        m.ok("S", "commit", json!({ "tx_id": setup }));
        let (a, b) = (m.begin("A"), m.begin("B"));
        m.ok("A", "create_symbol", json!({ "tx_id": a, "path": "src/c.ts", "body": "export function inC(): number {\n  return 3;\n}" }));
        m.ok(
            "B",
            "delete_container",
            json!({ "tx_id": b, "path": "src/c.ts" }),
        );
        if delete_first {
            m.ok("B", "commit", json!({ "tx_id": b }));
            let err = m.err("A", "commit", json!({ "tx_id": a }));
            assert!(err.contains("container conflict"), "G4 delete-first: {err}");
            let head = m.head();
            assert!(head.containers.values().all(|c| c.path_meta != "src/c.ts"));
        } else {
            m.ok("A", "commit", json!({ "tx_id": a }));
            let err = m.err("B", "commit", json!({ "tx_id": b }));
            assert!(
                err.contains("still has 1 live symbols"),
                "G4 create-first: {err}"
            );
            let head = m.head();
            assert_eq!(ctr_by_path(&head, "src/c.ts").members.len(), 1);
        }
        assert_head_sound(&m.head(), "G4");
    }

    // G5: update_container_imports (removing `pad`) vs a concurrent new user of `pad`, both orders.
    for imports_first in [true, false] {
        let mut m = fresh();
        let (a, b) = (m.begin("A"), m.begin("B"));
        m.ok(
            "A",
            "update_container_imports",
            json!({ "tx_id": a, "container_id": io_ts, "remove": [pad_import] }),
        );
        let fixed = m.ok("A", "write_symbol", json!({ "tx_id": a, "symbol_id": label, "body": "export function label(s: string): string {\n  return s.padStart(8);\n}" }));
        assert_eq!(fixed["advisory_diagnostics"], json!([]), "{fixed:#}");
        let user = m.ok("B", "create_symbol", json!({ "tx_id": b, "container_id": io_ts, "body": "export function wide(s: string): string {\n  return pad(s, 16);\n}" }));
        assert_eq!(
            user["advisory_diagnostics"],
            json!([]),
            "B is valid against its own base: {user:#}"
        );
        let (first, second, t1, t2) = if imports_first {
            ("A", "B", a, b)
        } else {
            ("B", "A", b, a)
        };
        m.ok(first, "commit", json!({ "tx_id": t1 }));
        let err = m.err(second, "commit", json!({ "tx_id": t2 }));
        assert!(
            err.contains("TS2304") && err.contains("pad"),
            "G5 imports_first={imports_first}: {err}"
        );
        let head = m.head();
        assert_head_sound(&head, "G5");
        let imports = &ctr_by_path(&head, "src/io.ts").external_imports;
        assert_eq!(
            imports.is_empty(),
            imports_first,
            "G5 HEAD imports {imports:?}"
        );
    }

    // G6: delete_container on a non-empty container without cascade_symbols.
    {
        let mut m = fresh();
        let tx = m.begin("A");
        let err = m.err(
            "A",
            "delete_container",
            json!({ "tx_id": tx, "container_id": a_ts }),
        );
        assert!(err.contains("still has 1 live symbols"), "G6: {err}");
    }

    // G7: concurrent import edits of one container. Without a rebase the second commit is a
    // ContainerConflict (never a lost update); `rebase_tx` 3-way merges both edits; a rebase
    // over a concurrent delete stays a conflict (no resurrected container).
    {
        let pad_a = "import { pad as padA } from \"fmtlib\";";
        let pad_b = "import { pad as padB } from \"fmtlib\";";
        let mut m = fresh();
        let (a, b) = (m.begin("A"), m.begin("B"));
        m.ok(
            "A",
            "update_container_imports",
            json!({ "tx_id": a, "container_id": io_ts, "add": [pad_a] }),
        );
        m.ok(
            "B",
            "update_container_imports",
            json!({ "tx_id": b, "container_id": io_ts, "add": [pad_b] }),
        );
        m.ok("A", "commit", json!({ "tx_id": a }));
        let err = m.err("B", "commit", json!({ "tx_id": b }));
        assert!(err.contains("container conflict"), "G7 no-rebase: {err}");

        let mut m = fresh();
        let (a, b) = (m.begin("A"), m.begin("B"));
        m.ok(
            "A",
            "update_container_imports",
            json!({ "tx_id": a, "container_id": io_ts, "add": [pad_a] }),
        );
        m.ok(
            "B",
            "update_container_imports",
            json!({ "tx_id": b, "container_id": io_ts, "add": [pad_b] }),
        );
        m.ok("A", "commit", json!({ "tx_id": a }));
        let rb = m.ok("B", "rebase_tx", json!({ "tx_id": b }));
        assert_eq!(rb["merged_containers"], json!([io_ts]), "G7 merge: {rb:#}");
        assert_eq!(rb["conflicting_containers"], json!([]), "G7 merge: {rb:#}");
        m.ok("B", "commit", json!({ "tx_id": b }));
        let head = m.head();
        assert_eq!(
            head.containers[&io_ts].external_imports,
            vec![pad_import.to_string(), pad_a.to_string(), pad_b.to_string()],
            "G7: both agents' imports survive"
        );
        assert_head_sound(&head, "G7");

        let mut m = fresh();
        let setup = m.begin("S");
        let gone = m.ok(
            "S",
            "create_container",
            json!({ "tx_id": setup, "path": "src/gone.ts" }),
        )["container_id"]
            .clone();
        m.ok("S", "commit", json!({ "tx_id": setup }));
        let (a, b) = (m.begin("A"), m.begin("B"));
        m.ok(
            "A",
            "delete_container",
            json!({ "tx_id": a, "path": "src/gone.ts" }),
        );
        m.ok(
            "B",
            "update_container_imports",
            json!({ "tx_id": b, "path": "src/gone.ts", "add": [pad_b] }),
        );
        m.ok("A", "commit", json!({ "tx_id": a }));
        let rb = m.ok("B", "rebase_tx", json!({ "tx_id": b }));
        assert_eq!(
            rb["conflicting_containers"],
            json!([gone]),
            "G7 delete: {rb:#}"
        );
        let err = m.err("B", "commit", json!({ "tx_id": b }));
        assert!(err.contains("container conflict"), "G7 delete: {err}");
        assert!(
            m.head()
                .containers
                .values()
                .all(|c| c.path_meta != "src/gone.ts"),
            "resurrected"
        );
    }

    // G8: unsafe paths, unknown containers, and moves into a staged-deleted container.
    {
        let mut m = fresh();
        let tx = m.begin("A");
        for bad in [
            "../escape.ts",
            "/abs.ts",
            "src/../../x.ts",
            "",
            "src//x.ts",
            "a\u{0}b.ts",
            "C:/win.ts",
        ] {
            let err = m.err("A", "create_container", json!({ "tx_id": tx, "path": bad }));
            assert!(err.contains("invalid container path"), "G8 `{bad}`: {err}");
        }
        let err = m.err(
            "A",
            "create_symbol",
            json!({ "tx_id": tx, "container_id": "ctr_missing", "body": "export const z = 1;" }),
        );
        assert!(err.contains("container not found"), "{err}");
        let tmp_ctr = m.ok(
            "A",
            "create_container",
            json!({ "tx_id": tx, "path": "src/tmp.ts" }),
        )["container_id"]
            .clone();
        m.ok(
            "A",
            "delete_container",
            json!({ "tx_id": tx, "path": "src/tmp.ts" }),
        );
        let err = m.err(
            "A",
            "move_symbol",
            json!({ "tx_id": tx, "symbol_id": label, "container_id": tmp_ctr }),
        );
        assert!(err.contains("container not found"), "{err}");
        m.ok("A", "abort", json!({ "tx_id": tx }));
    }

    let _ = fs::remove_dir_all(&tmp);
    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn authoring_guards_under_concurrency_memory_store() {
    guards_suite(StoreKind::Memory);
}

#[test]
fn authoring_guards_under_concurrency_sqlite_store() {
    guards_suite(StoreKind::Sqlite);
}

// ─────────────────────────────────────────────────────────────────────────────────────────
// 3. run_tests bounds, isolation and scaffolding
// ─────────────────────────────────────────────────────────────────────────────────────────

fn mock_root() -> Snapshot {
    let mut syms = BTreeMap::new();
    let mut ctrs = BTreeMap::new();
    for i in 0..2 {
        let cid = format!("m{i}");
        let sid = format!("s{i}");
        syms.insert(
            sid.clone(),
            make_symbol(
                &sid,
                &sid,
                "value",
                &cid,
                "1.0",
                &MockBody::default(),
                0,
                None,
            ),
        );
        let mut c = Container::new(&cid, "mock", "module", format!("src/m{i}.mock"), false);
        c.members = vec![sid];
        c.rehash();
        ctrs.insert(cid, c);
    }
    Snapshot::from_maps(syms, ctrs)
}

// POSIX `echo` / `sh` / `sleep` semantics (Git for Windows' `echo.exe` expands `*` itself);
// the Windows process-tree kill is covered by `sace-sgp`'s `windows_kill_tests`.
#[cfg(unix)]
#[test]
fn run_tests_timeout_truncation_no_shell_scaffolding_and_cleanup() {
    let repo = unique_tmp("bounds_repo");
    write_files(
        &repo,
        &[
            ("config.json", "{\"k\":1}\n"),
            ("nested/data.txt", "data\n"),
            ("src/m0.mock", "STALE ON DISK\n"),
            ("src/m1.mock", "OLD FILE OF A CONTAINER DELETED LATER\n"),
            (".git/HEAD", "ref: refs/heads/main\n"),
            ("target/junk.bin", "junk"),
            ("node_modules/dep/index.js", "module.exports = 1;\n"),
        ],
    );
    let digest0 = tree_digest(&repo);
    let ad = MockAdapter::sound();
    let mut store = SqliteStore::open_in_memory(8).unwrap();
    store.ensure_root(mock_root(), "main").unwrap();
    let mut server = SgpServer::new(3, 16).with_repo_root(&repo);
    let mut workspaces: Vec<String> = Vec::new();
    let mut call = |server: &mut SgpServer, store: &mut SqliteStore, tool: &str, params: Value| {
        let r = server.handle(
            store,
            &ad,
            &ToolRequest {
                session_id: "t".into(),
                tool: tool.into(),
                params,
            },
        );
        if let Some(ws) = r.result.get("workspace").and_then(Value::as_str) {
            workspaces.push(ws.to_string());
        }
        (r.ok, r.result)
    };

    // No shell: metacharacters reach the program verbatim.
    let (ok, r) = call(
        &mut server,
        &mut store,
        "run_tests",
        json!({ "command": "echo", "args": ["$HOME", "a;b", "`id`", "*"] }),
    );
    assert!(ok, "{r:#}");
    assert_eq!(r["stdout"], "$HOME a;b `id` *\n");
    assert_eq!(r["passed"], true);

    // Hard timeout kills the WHOLE process group (the `sleep` grandchild holds the pipes).
    let (ok, r) = call(
        &mut server,
        &mut store,
        "run_tests",
        json!({ "command": "sh", "args": ["-c", "pwd; sleep 30"], "timeout_ms": 1000 }),
    );
    assert!(ok, "{r:#}");
    assert_eq!(r["timed_out"], true, "{r:#}");
    assert_eq!(r["passed"], false);
    assert_eq!(r["exit_code"], Value::Null);
    assert!(r["duration_ms"].as_u64().unwrap() < 10_000, "{r:#}");
    assert_eq!(
        r["stdout"].as_str().unwrap().trim(),
        r["workspace"].as_str().unwrap(),
        "{r:#}"
    );
    assert_eq!(
        r["truncated"], false,
        "readers must reach EOF after the group kill: {r:#}"
    );
    // Timeouts below the floor are clamped to 1s.
    let (_, r) = call(
        &mut server,
        &mut store,
        "run_tests",
        json!({ "command": "sleep", "args": ["5"], "timeout_ms": 1 }),
    );
    assert_eq!(r["timed_out"], true);
    assert!(r["duration_ms"].as_u64().unwrap() >= 1000, "{r:#}");

    // Output cap: bounded capture, flagged truncated, child still drained to completion.
    let (_, r) = call(
        &mut server,
        &mut store,
        "run_tests",
        json!({ "command": "sh", "args": ["-c", "yes x | head -c 100000; echo done >&2"], "max_output_bytes": 2048 }),
    );
    assert_eq!(r["passed"], true, "{r:#}");
    assert_eq!(r["truncated"], true);
    assert_eq!(r["stdout"].as_str().unwrap().len(), 2048);
    assert_eq!(r["stderr"], "done\n");
    let (_, r) = call(
        &mut server,
        &mut store,
        "run_tests",
        json!({ "command": "sh", "args": ["-c", "yes x | head -c 5000"], "max_output_bytes": 10 }),
    );
    assert_eq!(
        r["stdout"].as_str().unwrap().len(),
        1024,
        "cap clamps to the 1 KiB floor"
    );

    // Scaffolding: copied configs, symlinked node_modules, skipped .git/target, projected
    // sources (banner stripped) instead of the stale on-disk copies.
    let script = "cat config.json nested/data.txt; test -L node_modules && echo LINKED; \
                  test -e node_modules/dep/index.js && echo DEP; test ! -e .git && echo NOGIT; \
                  test ! -e target && echo NOTARGET; cat src/m0.mock; ! grep -q GENERATED src/m0.mock && echo NOBANNER";
    let (_, r) = call(
        &mut server,
        &mut store,
        "run_tests",
        json!({ "command": "sh", "args": ["-c", script] }),
    );
    let out = r["stdout"].as_str().unwrap();
    for needle in [
        "{\"k\":1}",
        "data",
        "LINKED",
        "DEP",
        "NOGIT",
        "NOTARGET",
        "// @sym s0 (value:s0) 1.0",
        "NOBANNER",
    ] {
        assert!(
            out.contains(needle),
            "missing `{needle}` in scaffold run: {r:#}"
        );
    }
    assert!(!out.contains("STALE ON DISK"), "{r:#}");

    // A staged delete_container: its file is absent from the STAGED workspace, and stays
    // absent for the committed ref afterwards (repo_root still holds the old file).
    let tx = call(&mut server, &mut store, "begin_tx", json!({})).1["tx_id"]
        .as_u64()
        .unwrap();
    let (ok, r) = call(
        &mut server,
        &mut store,
        "delete_container",
        json!({ "tx_id": tx, "container_id": "m1", "cascade_symbols": true }),
    );
    assert!(ok, "{r:#}");
    let (_, r) = call(
        &mut server,
        &mut store,
        "run_tests",
        json!({ "tx_id": tx, "command": "test", "args": ["!", "-e", "src/m1.mock"] }),
    );
    assert_eq!(r["passed"], true, "staged deleted file leaked: {r:#}");
    assert_eq!(r["tx_id"], json!(tx));
    let (ok, r) = call(&mut server, &mut store, "commit", json!({ "tx_id": tx }));
    assert!(ok, "{r:#}");
    let (_, r) = call(
        &mut server,
        &mut store,
        "run_tests",
        json!({ "command": "test", "args": ["!", "-e", "src/m1.mock"] }),
    );
    assert_eq!(r["passed"], true, "committed deleted file leaked: {r:#}");
    let (_, r) = call(
        &mut server,
        &mut store,
        "run_tests",
        json!({ "command": "test", "args": ["-e", "src/m0.mock"] }),
    );
    assert_eq!(r["passed"], true);

    // Failures are reported, not swallowed.
    let (ok, r) = call(
        &mut server,
        &mut store,
        "run_tests",
        json!({ "command": "definitely-not-a-binary-sace" }),
    );
    assert!(
        !ok && r["error"].as_str().unwrap().contains("failed to spawn"),
        "{r:#}"
    );
    let (ok, _) = call(
        &mut server,
        &mut store,
        "run_tests",
        json!({ "command": "" }),
    );
    assert!(!ok);
    let (_, r) = call(
        &mut server,
        &mut store,
        "run_tests",
        json!({ "command": "false" }),
    );
    assert_eq!(
        (r["passed"].clone(), r["exit_code"].clone()),
        (json!(false), json!(1))
    );

    // Every scratch workspace is gone, every temporary GC pin released, repo_root untouched.
    assert!(workspaces.len() >= 10, "{workspaces:?}");
    for ws in &workspaces {
        assert!(!Path::new(ws).exists(), "leaked scratch dir {ws}");
    }
    assert_eq!(store.stats().active_pins, 0, "run_tests leaked a GC pin");
    assert_eq!(tree_digest(&repo), digest0, "repo_root was mutated");
    let _ = fs::remove_dir_all(&repo);
}

// ─────────────────────────────────────────────────────────────────────────────────────────
// 4. Seeded DST over every authoring op + gc_sweep (MemoryStore and SqliteStore)
// ─────────────────────────────────────────────────────────────────────────────────────────

fn dst_root() -> Snapshot {
    let mut syms = BTreeMap::new();
    let mut ctrs = BTreeMap::new();
    for i in 0..3 {
        let cid = format!("m{i}");
        let mut c = Container::new(&cid, "mock", "module", format!("src/m{i}.mock"), i == 2);
        for j in 0..2 {
            let sid = format!("s{i}_{j}");
            let mut body = MockBody::default();
            if i > 0 && j == 1 {
                body.expected_contracts
                    .insert(format!("s{}_0", i - 1), "1.0".into());
            }
            syms.insert(
                sid.clone(),
                make_symbol(
                    &sid,
                    &format!("n{i}_{j}"),
                    "value",
                    &cid,
                    "1.0",
                    &body,
                    j,
                    None,
                ),
            );
            c.members.push(sid);
        }
        c.rehash();
        ctrs.insert(cid, c);
    }
    Snapshot::from_maps(syms, ctrs)
}

#[derive(Debug, Default)]
struct DstStats {
    commits: usize,
    rejects: usize,
    stage_rejects: usize,
    containers_created: usize,
    containers_deleted: usize,
    symbols_created: usize,
    imports_updated: usize,
    gc_sweeps: usize,
    rebases: usize,
    trace: Vec<String>,
}

fn is_allowed_stage_err(e: &CommitError) -> bool {
    matches!(
        e,
        CommitError::ContainerNotFound(_)
            | CommitError::ContainerConflict(_)
            | CommitError::ContainerNotEmpty { .. }
            | CommitError::ScopeCollision { .. }
            | CommitError::SymbolExists(_)
            | CommitError::StageLimitExceeded { .. }
            | CommitError::InvalidPath(_)
    )
}

fn is_allowed_commit_err(e: &CommitError) -> bool {
    matches!(
        e,
        CommitError::WriteConflict(_)
            | CommitError::ScopeCollision { .. }
            | CommitError::ContainerConflict(_)
            | CommitError::ContainerNotFound(_)
            | CommitError::ContainerNotEmpty { .. }
            | CommitError::ValidationFailed(_)
            | CommitError::RetriesExhausted { .. }
    )
}

/// HEAD soundness plus index coherence: every indexed query agrees with the full snapshot.
fn check_dst_head(store: &dyn ObjectStore, ad: &MockAdapter, ctx: &str) {
    let cid = store.get_ref("main").unwrap();
    let snap_id = store.get_commit(&cid).unwrap().snapshot_id;
    let snap = store.get_snapshot(&snap_id).unwrap();
    assert_head_sound(&snap, ctx);
    assert!(
        ad.assert_global_valid(&snap).is_ok(),
        "{ctx}: global oracle rejects HEAD"
    );
    let listed: BTreeSet<String> = store
        .list_containers_in_snapshot(&snap_id, "")
        .unwrap()
        .into_iter()
        .map(|c| c.container_id)
        .collect();
    let want: BTreeSet<String> = snap.containers.keys().cloned().collect();
    assert_eq!(listed, want, "{ctx}: list_containers vs snapshot");
    for (id, c) in &snap.containers {
        assert_eq!(
            store
                .find_container_by_path_in_snapshot(&snap_id, &c.path_meta)
                .unwrap()
                .as_ref(),
            Some(id),
            "{ctx}: path index"
        );
        let live: BTreeSet<String> = store
            .container_members_in_snapshot(&snap_id, id)
            .unwrap()
            .into_iter()
            .map(|sv| sv.symbol_id)
            .collect();
        let members: BTreeSet<String> = c.members.iter().cloned().collect();
        assert_eq!(live, members, "{ctx}: member index of `{id}`");
    }
}

fn run_authoring_dst(kind: StoreKind, seed: u64, steps: usize, stats: &mut DstStats) {
    let ad = MockAdapter::sound();
    let mut store: Box<dyn ObjectStore> = match kind {
        StoreKind::Memory => Box::new(MemoryStore::init_with_root(dst_root(), "main").0),
        StoreKind::Sqlite => {
            let mut s = SqliteStore::open_in_memory(4).unwrap();
            s.ensure_root(dst_root(), "main").unwrap();
            Box::new(s)
        }
    };
    let store: &mut dyn ObjectStore = &mut *store;
    let mut eng = CommitEngine::with_limits(2, 24);
    let mut rng = SplitMix64::new(seed);
    let mut open: Vec<u64> = Vec::new();
    let mut created_paths: Vec<String> = Vec::new();
    let names = ["alpha", "beta", "gamma", "delta"];
    let imports = ["import a", "import b", "import c"];
    let mut n = 0u64;

    for step in 0..steps {
        let ctx = format!("{kind:?} seed={seed} step={step}");
        n += 1;
        let op = rng.gen_range(13);
        if op == 0 || open.is_empty() {
            if open.len() < 3 {
                open.push(
                    eng.begin_tx(store, format!("agent{}", rng.gen_range(3)), "main")
                        .unwrap(),
                );
            }
            continue;
        }
        let tx = open[rng.gen_range(open.len())];
        let view = eng.tx_overlay_snapshot(store, tx).unwrap();
        let live: Vec<&SymbolVersion> = view.live_symbols().map(|(_, sv)| sv).collect();
        let ctr_ids: Vec<&ContainerId> = view.containers.keys().collect();
        let staged: Result<(), CommitError> = match op {
            1 => {
                let path = if !created_paths.is_empty() && rng.gen_bool() {
                    created_paths[rng.gen_range(created_paths.len())].clone()
                } else if rng.gen_range(4) == 0 {
                    format!("src/m{}.mock", rng.gen_range(3))
                } else {
                    format!("src/d{n}.mock")
                };
                let id = if rng.gen_range(5) == 0 {
                    "dctr_shared".to_string()
                } else {
                    format!("dctr{n}")
                };
                let r = eng.stage_create_container(
                    store,
                    tx,
                    Container::new(id, "mock", "module", path.clone(), rng.gen_bool()),
                );
                if r.is_ok() {
                    created_paths.push(path);
                    stats.containers_created += 1;
                }
                r
            }
            2 if !ctr_ids.is_empty() => {
                let cid = ctr_ids[rng.gen_range(ctr_ids.len())].clone();
                let mut body = MockBody::default();
                if !live.is_empty() && rng.gen_bool() {
                    body.expected_contracts.insert(
                        live[rng.gen_range(live.len())].symbol_id.clone(),
                        "1.0".into(),
                    );
                }
                let rank = eng.next_order_rank(store, tx, &cid).unwrap();
                let name = names[rng.gen_range(names.len())];
                let sv = make_symbol(
                    &format!("dsym{n}"),
                    name,
                    "value",
                    &cid,
                    "1.0",
                    &body,
                    rank,
                    None,
                );
                let r = eng
                    .stage_create_symbol(store, &ad, tx, sv, None)
                    .map(|_| ());
                if r.is_ok() {
                    stats.symbols_created += 1;
                }
                r
            }
            3 if !live.is_empty() => {
                let sv = live[rng.gen_range(live.len())];
                let mut body = MockBody::decode(&sv.body);
                body.locals.insert(format!("l{n}"));
                if !live.is_empty() && rng.gen_range(3) == 0 {
                    body.expected_contracts.insert(
                        live[rng.gen_range(live.len())].symbol_id.clone(),
                        "1.0".into(),
                    );
                }
                body.expected_contracts.remove(&sv.symbol_id);
                let next = make_symbol(
                    &sv.symbol_id,
                    &sv.display_name,
                    &sv.namespace,
                    &sv.container_id,
                    "1.0",
                    &body,
                    sv.order_rank,
                    None,
                );
                eng.stage_write(store, &ad, tx, next, BTreeSet::new())
                    .map(|_| ())
            }
            4 if !live.is_empty() && !ctr_ids.is_empty() => {
                let sv = live[rng.gen_range(live.len())];
                let dst = ctr_ids[rng.gen_range(ctr_ids.len())].clone();
                let touched: BTreeSet<ContainerId> = [sv.container_id.clone(), dst.clone()].into();
                eng.stage_write(store, &ad, tx, sv.moved(dst), touched)
                    .map(|_| ())
            }
            5 if !live.is_empty() => {
                let sv = live[rng.gen_range(live.len())];
                let touched: BTreeSet<ContainerId> = [sv.container_id.clone()].into();
                eng.stage_write(store, &ad, tx, sv.deleted(), touched)
                    .map(|_| ())
            }
            6 if !ctr_ids.is_empty() => {
                let cid = ctr_ids[rng.gen_range(ctr_ids.len())].clone();
                let r = eng
                    .stage_delete_container(store, &ad, tx, cid, rng.gen_bool())
                    .map(|_| ());
                if r.is_ok() {
                    stats.containers_deleted += 1;
                }
                r
            }
            7 if !ctr_ids.is_empty() => {
                let cid = ctr_ids[rng.gen_range(ctr_ids.len())].clone();
                let picked: Vec<String> = imports
                    .iter()
                    .filter(|_| rng.gen_bool())
                    .map(ToString::to_string)
                    .collect();
                let r = eng
                    .stage_update_container_imports(store, &ad, tx, cid, picked)
                    .map(|_| ());
                if r.is_ok() {
                    stats.imports_updated += 1;
                }
                r
            }
            8 | 9 => {
                open.retain(|t| *t != tx);
                let res = eng.commit(store, &ad, tx);
                stats.trace.push(format!(
                    "{step} COMMIT tx{tx} {:?}",
                    res.as_ref()
                        .map(|_| ())
                        .map_err(|e| format!("{e:?}").chars().take(300).collect::<String>())
                ));
                match res {
                    Ok(_) => {
                        stats.commits += 1;
                        check_dst_head(store, &ad, &ctx);
                    }
                    // Nothing staged: refused with HEAD unchanged and the tx left open.
                    Err(CommitError::EmptyTransaction(_)) => {
                        eng.abort(store, tx).unwrap();
                        stats.rejects += 1;
                    }
                    // A rejected tx stays open (tx survival): this agent gives up on it.
                    Err(e) if is_allowed_commit_err(&e) => {
                        eng.abort(store, tx).unwrap();
                        stats.rejects += 1;
                    }
                    Err(e) => panic!("{ctx}: unexpected commit error {e:?}"),
                }
                Ok(())
            }
            10 => {
                open.retain(|t| *t != tx);
                eng.abort(store, tx).unwrap();
                Ok(())
            }
            11 => {
                store.gc_sweep();
                stats.gc_sweeps += 1;
                // GC never reclaims an open tx's pinned base (or its delta ancestors).
                for t in &open {
                    let base = eng.active_tx(*t).unwrap().base_snapshot_id.clone();
                    let snap = store
                        .get_snapshot(&base)
                        .unwrap_or_else(|e| panic!("{ctx}: base GC'd: {e}"));
                    let listed: BTreeSet<String> = store
                        .list_containers_in_snapshot(&base, "")
                        .unwrap()
                        .into_iter()
                        .map(|c| c.container_id)
                        .collect();
                    assert_eq!(
                        listed,
                        snap.containers.keys().cloned().collect(),
                        "{ctx}: historical listing"
                    );
                }
                check_dst_head(store, &ad, &ctx);
                Ok(())
            }
            12 => {
                let before = eng.checkpoint_tx(tx).unwrap();
                match eng.rebase_tx(store, &ad, tx) {
                    Ok(_) => {
                        stats.rebases += 1;
                        Ok(())
                    }
                    // Issue #63: a genuine concurrent double edit fails the rebase closed and
                    // leaves the tx exactly as it was (its commit is rejected later as well).
                    Err(CommitError::WriteConflict(ids)) => {
                        let after = eng.active_tx(tx).unwrap();
                        assert!(
                            after.base_commit == before.base_commit
                                && after.base_snapshot_id == before.base_snapshot_id
                                && after.writes == before.writes,
                            "{ctx}: fail-closed rebase mutated tx {tx} ({ids:?})"
                        );
                        stats.stage_rejects += 1;
                        Ok(())
                    }
                    Err(e) => Err(e),
                }
            }
            _ => Ok(()),
        };
        stats.trace.push(format!(
            "{step} op{op} tx{tx} {}",
            match &staged {
                Ok(()) => "ok".to_string(),
                Err(e) => format!("{e:?}").chars().take(160).collect(),
            }
        ));
        match staged {
            Ok(()) => {}
            Err(e) if is_allowed_stage_err(&e) => stats.stage_rejects += 1,
            Err(e) => panic!("{ctx}: unexpected stage error {e:?}"),
        }
    }
    for t in open {
        match eng.commit(store, &ad, t) {
            Ok(_) => {
                stats.commits += 1;
                check_dst_head(store, &ad, &format!("{kind:?} seed={seed} drain"));
            }
            Err(CommitError::EmptyTransaction(_)) => {
                eng.abort(store, t).unwrap();
                stats.rejects += 1;
            }
            Err(e) if is_allowed_commit_err(&e) => {
                eng.abort(store, t).unwrap();
                stats.rejects += 1;
            }
            Err(e) => panic!("seed={seed}: unexpected drain commit error {e:?}"),
        }
    }
}

fn dst_suite(kind: StoreKind) {
    let mut stats = DstStats::default();
    for seed in 0..40u64 {
        run_authoring_dst(kind, 0xA17D_0000 + seed, 160, &mut stats);
    }
    eprintln!(
        "[authoring-dst {kind:?}] commits={} rejects={} stage_rejects={} containers +{}/-{} symbols+{} imports~{} gc={} rebases={}",
        stats.commits,
        stats.rejects,
        stats.stage_rejects,
        stats.containers_created,
        stats.containers_deleted,
        stats.symbols_created,
        stats.imports_updated,
        stats.gc_sweeps,
        stats.rebases
    );
    assert!(stats.commits >= 100, "{stats:?}");
    assert!(stats.rejects >= 10, "{stats:?}");
    assert!(
        stats.containers_created >= 40 && stats.containers_deleted >= 20,
        "{stats:?}"
    );
    assert!(
        stats.symbols_created >= 40 && stats.imports_updated >= 40,
        "{stats:?}"
    );
    assert!(stats.gc_sweeps >= 40 && stats.rebases >= 40, "{stats:?}");
}

#[test]
fn authoring_dst_memory_store_40_seeds() {
    dst_suite(StoreKind::Memory);
}

#[test]
fn authoring_dst_sqlite_store_40_seeds() {
    dst_suite(StoreKind::Sqlite);
}

// ─────────────────────────────────────────────────────────────────────────────────────────
// 5. N-way merge of authoring ops (MemoryStore and SqliteStore)
// ─────────────────────────────────────────────────────────────────────────────────────────

/// Open a store on `mock_root()` with branches `b1`, `b2` forked from `main`.
fn merge_store(kind: StoreKind) -> Box<dyn ObjectStore> {
    let mut store: Box<dyn ObjectStore> = match kind {
        StoreKind::Memory => Box::new(MemoryStore::init_with_root(mock_root(), "main").0),
        StoreKind::Sqlite => {
            let mut s = SqliteStore::open_in_memory(4).unwrap();
            s.ensure_root(mock_root(), "main").unwrap();
            Box::new(s)
        }
    };
    let root = store.get_ref("main").unwrap();
    for b in ["b1", "b2"] {
        store.cas_ref(b, None, root.clone()).unwrap();
    }
    store
}

/// Run `stage` in a fresh tx on `branch` and commit it.
fn on_branch(
    store: &mut dyn ObjectStore,
    eng: &mut CommitEngine,
    branch: &str,
    stage: impl FnOnce(&mut CommitEngine, &mut dyn ObjectStore, u64),
) -> String {
    let ad = MockAdapter::sound();
    let tx = eng.begin_tx(store, branch, branch).unwrap();
    stage(eng, store, tx);
    eng.commit(store, &ad, tx).unwrap().commit_id
}

fn new_mock_symbol(sid: &str, cid: &str, rank: u64) -> SymbolVersion {
    make_symbol(
        sid,
        sid,
        "value",
        cid,
        "1.0",
        &MockBody::default(),
        rank,
        None,
    )
}

/// N-way container merge suite: created containers, concurrent import edits and a deleted
/// container, merged through `merge_into_ref` (target HEAD first, every merge base agreeing).
fn merge_suite(kind: StoreKind) {
    let ad = MockAdapter::sound();

    // Created containers on both branches + concurrent import edits of one container.
    let mut store = merge_store(kind);
    let st: &mut dyn ObjectStore = &mut *store;
    let mut eng = CommitEngine::new(2);
    let c1 = on_branch(st, &mut eng, "b1", |e, s, tx| {
        e.stage_create_container(
            s,
            tx,
            Container::new("x", "mock", "module", "src/x.mock", false),
        )
        .unwrap();
        e.stage_create_symbol(s, &ad, tx, new_mock_symbol("sx", "x", 0), None)
            .unwrap();
        e.stage_update_container_imports(s, &ad, tx, "m0".into(), vec!["import a".into()])
            .unwrap();
    });
    let c2 = on_branch(st, &mut eng, "b2", |e, s, tx| {
        e.stage_create_container(
            s,
            tx,
            Container::new("y", "mock", "module", "src/y.mock", false),
        )
        .unwrap();
        e.stage_create_symbol(s, &ad, tx, new_mock_symbol("sy", "y", 0), None)
            .unwrap();
        e.stage_update_container_imports(s, &ad, tx, "m0".into(), vec!["import b".into()])
            .unwrap();
    });
    let fwd = MergeEngine::merge_commits(st, &ad, &[c1.clone(), c2.clone()]).unwrap();
    let rev = MergeEngine::merge_commits(st, &ad, &[c2.clone(), c1.clone(), c2.clone()]).unwrap();
    assert_eq!(
        fwd, rev,
        "{kind:?}: merge must be permutation- and duplicate-invariant"
    );
    let MergeOutcome::Merged(merged) = fwd else {
        panic!("{kind:?}: {fwd:?}")
    };
    assert_head_sound(&merged, "merge/create");
    assert_eq!(merged.containers["x"].members, vec!["sx".to_string()]);
    assert_eq!(merged.containers["y"].members, vec!["sy".to_string()]);
    assert_eq!(
        merged.containers["m0"].external_imports,
        vec!["import a".to_string(), "import b".to_string()]
    );
    let merge_commit = MergeEngine::merge_into_ref(
        st,
        &ad,
        &[c1, c2],
        "main",
        "merger",
        &sace_engine::PolicyContext::TrustedImport,
    )
    .unwrap()
    .unwrap();
    let head = st.get_snapshot(&merge_commit.snapshot_id).unwrap();
    assert_head_sound(&head, "merge/into_ref");
    assert!(head.containers.contains_key("x") && head.containers.contains_key("y"));

    // A container deleted on one branch is NOT resurrected by an untouched sibling branch.
    let mut store = merge_store(kind);
    let st: &mut dyn ObjectStore = &mut *store;
    let d1 = on_branch(st, &mut eng, "b1", |e, s, tx| {
        e.stage_delete_container(s, &ad, tx, "m1".into(), true)
            .unwrap();
    });
    let d2 = on_branch(st, &mut eng, "b2", |e, s, tx| {
        e.stage_create_symbol(s, &ad, tx, new_mock_symbol("s0b", "m0", 1), None)
            .unwrap();
    });
    let MergeOutcome::Merged(merged) = MergeEngine::merge_commits(st, &ad, &[d1, d2]).unwrap()
    else {
        panic!("{kind:?}: delete + unrelated create must merge")
    };
    assert_head_sound(&merged, "merge/delete");
    assert!(
        !merged.containers.contains_key("m1"),
        "{kind:?}: deleted container resurrected"
    );
    assert!(!merged.symbols["s1"].alive);
    assert_eq!(
        merged.containers["m0"].members,
        vec!["s0".to_string(), "s0b".to_string()]
    );

    // Delete on one branch vs a new live symbol in it on the other -> semantic conflict.
    let mut store = merge_store(kind);
    let st: &mut dyn ObjectStore = &mut *store;
    let e1 = on_branch(st, &mut eng, "b1", |e, s, tx| {
        e.stage_delete_container(s, &ad, tx, "m1".into(), true)
            .unwrap();
    });
    let e2 = on_branch(st, &mut eng, "b2", |e, s, tx| {
        e.stage_create_symbol(s, &ad, tx, new_mock_symbol("s1b", "m1", 1), None)
            .unwrap();
    });
    match MergeEngine::merge_commits(st, &ad, &[e1, e2]).unwrap() {
        MergeOutcome::Conflicts(c) => assert!(
            matches!(&c[0], MergeConflict::SemanticConflict(d) if d.iter().any(|x| x.symbol_id == "s1b")),
            "{kind:?}: {c:?}"
        ),
        MergeOutcome::Merged(_) => panic!("{kind:?}: orphaned live symbol merged"),
    }

    // Two branches creating different containers at the same path -> semantic conflict.
    let mut store = merge_store(kind);
    let st: &mut dyn ObjectStore = &mut *store;
    let p1 = on_branch(st, &mut eng, "b1", |e, s, tx| {
        e.stage_create_container(
            s,
            tx,
            Container::new("p1", "mock", "module", "src/same.mock", false),
        )
        .unwrap();
    });
    let p2 = on_branch(st, &mut eng, "b2", |e, s, tx| {
        e.stage_create_container(
            s,
            tx,
            Container::new("p2", "mock", "module", "src/same.mock", false),
        )
        .unwrap();
    });
    assert!(
        matches!(
            MergeEngine::merge_commits(st, &ad, &[p1, p2]).unwrap(),
            MergeOutcome::Conflicts(_)
        ),
        "{kind:?}: duplicate path merged"
    );
}

#[test]
fn nway_merge_of_container_ops_memory_store() {
    merge_suite(StoreKind::Memory);
}

#[test]
fn nway_merge_of_container_ops_sqlite_store() {
    merge_suite(StoreKind::Sqlite);
}

// ─────────────────────────────────────────────────────────────────────────────────────────
// 6. Authored ids line up with re-import; imports edits re-extract untouched members' edges
// ─────────────────────────────────────────────────────────────────────────────────────────

fn git(dir: &Path, args: &[&str]) -> String {
    let out = sace_host::command("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=SACE Test",
            "-c",
            "user.email=sace@localhost",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A created container / symbol gets exactly the ids the adapter's importer assigns, so
/// exporting the authored file to git, editing it there and `sync_from_git` keeps ONE container
/// per path and every untouched caller resolving.
#[test]
fn authored_ids_survive_export_edit_and_sync_from_git() {
    let case = ts_case();
    let repo = materialize(&case);
    fs::write(repo.join(".gitignore"), "node_modules\n").unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "base"]);
    let adapter = ts_adapter(&repo);
    let root = adapter.import_repo(repo.to_str().unwrap()).unwrap();
    let tmp = unique_tmp("sync_ids");
    let mut sgp = Sgp::new(
        open_store(StoreKind::Sqlite, root.clone(), &tmp),
        &adapter,
        Some(&repo),
    );
    let root_commit = sgp.head_commit();

    let tx = sgp.begin("agent");
    let cid = sgp.ok(
        "agent",
        "create_container",
        json!({ "tx_id": tx, "path": case.new_path }),
    )["container_id"]
        .as_str()
        .unwrap()
        .to_string();
    let sid = sgp.ok(
        "agent",
        "create_symbol",
        json!({ "tx_id": tx, "container_id": cid, "body": case.new_symbol_fixed }),
    )["symbol_id"]
        .as_str()
        .unwrap()
        .to_string();
    sgp.ok(
        "agent",
        "update_container_imports",
        json!({ "tx_id": tx, "path": case.caller_path, "add": [case.import_line] }),
    );
    let caller = live_named(&root, case.caller_name).symbol_id.clone();
    sgp.ok(
        "agent",
        "write_symbol",
        json!({ "tx_id": tx, "symbol_id": caller, "body": case.caller_body_new }),
    );
    sgp.ok("agent", "commit", json!({ "tx_id": tx }));

    // Export into the git working tree and commit it there.
    sgp.ok(
        "agent",
        "export_git",
        json!({ "out_dir": repo.to_str().unwrap(), "surgical": true, "base_ref": root_commit }),
    );
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "authored via SACE"]);
    let authored = git(&repo, &["rev-parse", "HEAD"]);

    // A fresh re-import of the exported file reproduces the authored ids exactly.
    let reimported = adapter
        .import_files(repo.to_str().unwrap(), &[case.new_path.to_string()])
        .unwrap();
    assert!(
        reimported.containers.contains_key(&cid),
        "container id drift: {:?}",
        reimported.containers.keys()
    );
    assert!(
        reimported.symbols.contains_key(&sid),
        "symbol id drift: {:?}",
        reimported.symbols.keys()
    );

    // A human edits the authored file in git; sync it back.
    let edited = case.new_symbol_fixed.replace("+ \"!\"", "+ \"!!\"");
    fs::write(repo.join(case.new_path), format!("{edited}\n")).unwrap();
    git(&repo, &["commit", "-q", "-am", "human edit"]);
    let rep = sgp.ok(
        "agent",
        "sync_from_git",
        json!({ "repo": repo.to_str().unwrap(), "from": authored, "to": "HEAD" }),
    );
    assert!(
        rep["commit"].is_object(),
        "sync produced no commit: {rep:#}"
    );
    let head = sgp.head();
    assert_head_sound(&head, "sync");
    assert_eq!(
        head.containers
            .values()
            .filter(|c| c.path_meta == case.new_path)
            .count(),
        1
    );
    assert!(head.containers.contains_key(&cid));
    assert!(
        head.symbols[&sid].alive && head.symbols[&sid].body.contains("\"!!\""),
        "{:?}",
        head.symbols[&sid]
    );
    assert!(
        head.symbols[&caller].resolved_deps().contains(&sid),
        "caller lost its edge"
    );
    let _ = fs::remove_dir_all(&tmp);
    let _ = fs::remove_dir_all(&repo);
}

/// Adding an import re-extracts an UNTOUCHED member's refs (`restaged_symbols`), so deleting the
/// newly bound target is caught as a dangling reference instead of landing a broken commit.
#[test]
fn import_update_restages_untouched_members_and_guards_their_new_edges() {
    restage_on_import_update("py_restage", "from .strings import shout");
}

/// The same through a wildcard import, whose bound names the line does not spell out: the
/// O(k) delta store must still put the imported module in the re-analysis slice.
#[test]
fn wildcard_import_update_restages_untouched_members() {
    restage_on_import_update("py_restage_glob", "from .strings import *");
}

fn restage_on_import_update(tag: &str, line: &str) {
    let repo = unique_tmp(tag);
    write_files(
        &repo,
        &[
            ("calc/__init__.py", ""),
            (
                "calc/strings.py",
                "def shout(s: str) -> str:\n    return s.upper()\n",
            ),
            (
                "calc/greet.py",
                "def greet(name: str) -> str:\n    return \"hello \" + shout(name)\n",
            ),
        ],
    );
    let adapter = py_adapter();
    let root = adapter.import_repo(repo.to_str().unwrap()).unwrap();
    let greet = live_named(&root, "greet").clone();
    let shout = live_named(&root, "shout").symbol_id.clone();
    assert!(
        !greet.resolved_deps().contains(&shout),
        "fixture: `shout` must start unbound"
    );
    let tmp = unique_tmp(&format!("{tag}_db"));
    for kind in [StoreKind::Sqlite, StoreKind::Memory] {
        let mut sgp = Sgp::new(open_store(kind, root.clone(), &tmp), &adapter, Some(&repo));
        let tx = sgp.begin("agent");
        let r = sgp.ok(
            "agent",
            "update_container_imports",
            json!({ "tx_id": tx, "path": "calc/greet.py", "add": [line] }),
        );
        assert_eq!(
            r["restaged_symbols"],
            json!([greet.symbol_id]),
            "{kind:?}: {r:#}"
        );
        sgp.ok("agent", "commit", json!({ "tx_id": tx }));
        let head = sgp.head();
        assert!(
            head.symbols[&greet.symbol_id]
                .resolved_deps()
                .contains(&shout),
            "{kind:?}"
        );
        assert_head_sound(&head, "restage");

        let tx2 = sgp.begin("agent");
        sgp.ok(
            "agent",
            "delete_symbol",
            json!({ "tx_id": tx2, "symbol_id": shout }),
        );
        let err = sgp.err("agent", "commit", json!({ "tx_id": tx2 }));
        assert!(
            err.contains("dangling") && err.contains(&shout),
            "{kind:?}: {err}"
        );
    }
    let _ = fs::remove_dir_all(&tmp);
    let _ = fs::remove_dir_all(&repo);
}

/// The full-snapshot (`MemoryStore`) and O(k) delta (`SqliteStore`) commit paths make the SAME
/// decision at every step of every seed (regression: `SqliteStore` used to drop a re-committed
/// record whose only change was `refs` / `sym_ver`, so the stores drifted apart).
#[test]
fn authoring_dst_memory_and_sqlite_agree_step_for_step() {
    for seed in 0..40u64 {
        let mut mem = DstStats::default();
        let mut sql = DstStats::default();
        run_authoring_dst(StoreKind::Memory, 0xA17D_0000 + seed, 160, &mut mem);
        run_authoring_dst(StoreKind::Sqlite, 0xA17D_0000 + seed, 160, &mut sql);
        if let Some(i) = (0..mem.trace.len().max(sql.trace.len()))
            .find(|i| mem.trace.get(*i) != sql.trace.get(*i))
        {
            panic!(
                "seed {seed}: stores diverge at event {i}:\n  memory: {:?}\n  sqlite: {:?}",
                mem.trace.get(i),
                sql.trace.get(i)
            );
        }
    }
}

/// Rust crate for the `create_symbol` placement tests: `src/lib.rs` has a slot import between
/// items and a trailing re-export (both packed into `order_rank` high bits by the Rust adapter),
/// and `src/shapes.rs` ends in a `#[cfg(test)] mod tests`.
fn placement_fixture() -> PathBuf {
    let repo = unique_tmp("placement_rs");
    write_files(
        &repo,
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"place\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\n",
            ),
            (
                "src/lib.rs",
                "//! Placement fixture.\n\npub mod shapes;\n\npub use shapes::Square;\n\npub fn base() -> u32 {\n    Square(1).0\n}\n\npub use shapes::Circle;\n",
            ),
            (
                "src/shapes.rs",
                "pub struct Square(pub u32);\npub struct Circle(pub u32);\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n\n    #[test]\n    fn square_side() {\n        assert_eq!(Square(2).0 + Circle(0).0, 2);\n    }\n}\n",
            ),
        ],
    );
    repo
}

/// Projected text of the container at `path` in `snap` through the real adapter.
fn projected_file(adapter: &StdioAdapter, snap: &Snapshot, path: &str) -> String {
    let cid = ctr_by_path(snap, path).container_id.clone();
    let proj = adapter.project_container(snap, &cid).unwrap();
    proj.files
        .get(path)
        .cloned()
        .unwrap_or_else(|| panic!("projection of `{path}` missing: {:?}", proj.files.keys()))
}

/// `create_symbol` with `before_symbol_id` / `after_symbol_id` on one store: exact projected
/// slots (import slots and trailing re-exports untouched), deterministic `members`, and real
/// `cargo clippy -D warnings` on the staged tx (default append after `mod tests` trips
/// `items_after_test_module`; `before_symbol_id: <mod tests>` is clean).
fn placement_suite(kind: StoreKind, adapter: &StdioAdapter, repo: &Path) {
    let ctx = format!("[placement / {kind:?}]");
    let tmp = unique_tmp("placement_store");
    let root = adapter.import_repo(repo.to_str().unwrap()).unwrap();
    let mut sgp = Sgp::new(open_store(kind, root.clone(), &tmp), adapter, Some(repo));
    let tests_mod = live_named(&root, "tests").symbol_id.clone();
    let base = live_named(&root, "base").symbol_id.clone();
    let clippy = json!({
        "command": cargo(),
        "args": ["clippy", "--all-targets", "-q", "--", "-D", "warnings"],
        "timeout_ms": 300_000,
    });
    let area = "pub fn area(s: &Square) -> u32 {\n    s.0 * s.0\n}";

    // Control: the default placement appends after `mod tests` and clippy rejects it.
    if kind == StoreKind::Sqlite {
        let tx = sgp.begin("agent");
        sgp.ok(
            "agent",
            "create_symbol",
            json!({ "tx_id": tx, "path": "src/shapes.rs", "body": area }),
        );
        let mut args = clippy.clone();
        args["tx_id"] = json!(tx);
        let red = sgp.ok("agent", "run_tests", args);
        assert_eq!(red["passed"], false, "{ctx} append after tests: {red:#}");
        assert!(
            format!("{}{}", red["stdout"], red["stderr"]).contains("items_after_test_module"),
            "{ctx} expected items_after_test_module: {red:#}"
        );
        sgp.ok("agent", "abort", json!({ "tx_id": tx }));
    }

    let tx = sgp.begin("agent");
    let placed = sgp.ok(
        "agent",
        "create_symbol",
        json!({ "tx_id": tx, "path": "src/shapes.rs", "body": area, "before_symbol_id": tests_mod }),
    );
    assert_eq!(
        placed["advisory_diagnostics"],
        json!([]),
        "{ctx} {placed:#}"
    );
    let area_id = placed["symbol_id"].as_str().unwrap().to_string();
    let zero = sgp.ok(
        "agent",
        "create_symbol",
        json!({ "tx_id": tx, "path": "src/lib.rs", "body": "pub fn zero() -> u32 {\n    0\n}", "before_symbol_id": base }),
    );
    let double = sgp.ok(
        "agent",
        "create_symbol",
        json!({ "tx_id": tx, "path": "src/lib.rs", "body": "pub fn double() -> u32 {\n    base() * 2\n}", "after_symbol_id": base }),
    );
    assert!(
        zero["order_rank"].as_u64().unwrap() < double["order_rank"].as_u64().unwrap(),
        "{ctx} staged ranks: {zero:#} {double:#}"
    );
    let mut args = clippy.clone();
    args["tx_id"] = json!(tx);
    let green = sgp.ok("agent", "run_tests", args);
    assert_eq!(
        green["passed"], true,
        "{ctx} placed before tests: {green:#}"
    );
    sgp.ok("agent", "commit", json!({ "tx_id": tx }));

    let head = sgp.head();
    assert_head_sound(&head, &ctx);
    assert_eq!(
        projected_file(adapter, &head, "src/shapes.rs"),
        "pub struct Square(pub u32);\npub struct Circle(pub u32);\n\npub fn area(s: &Square) -> u32 {\n    s.0 * s.0\n}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n\n    #[test]\n    fn square_side() {\n        assert_eq!(Square(2).0 + Circle(0).0, 2);\n    }\n}\n",
        "{ctx} shapes.rs"
    );
    assert_eq!(
        projected_file(adapter, &head, "src/lib.rs"),
        "//! Placement fixture.\n\npub mod shapes;\n\npub use shapes::Square;\n\npub fn zero() -> u32 {\n    0\n}\n\npub fn base() -> u32 {\n    Square(1).0\n}\n\npub fn double() -> u32 {\n    base() * 2\n}\n\npub use shapes::Circle;\n",
        "{ctx} lib.rs (slot import and trailing re-export must not move)"
    );
    let shapes = ctr_by_path(&head, "src/shapes.rs");
    let names: Vec<&str> = shapes
        .members
        .iter()
        .map(|m| head.symbols[m].display_name.as_str())
        .collect();
    assert_eq!(
        names,
        ["Square", "Circle", "area", "tests"],
        "{ctx} members"
    );
    assert!(shapes.members.contains(&area_id));
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn create_symbol_placement_before_tests_module_passes_clippy() {
    let repo = placement_fixture();
    let scratch = unique_tmp("placement_rs_scratch");
    let adapter = rs_adapter(&scratch);
    placement_suite(StoreKind::Sqlite, &adapter, &repo);
    placement_suite(StoreKind::Memory, &adapter, &repo);
    let _ = fs::remove_dir_all(sace_sgp::test_runner::per_process_target_dir(
        Some(Path::new(&repo)),
        std::process::id(),
    ));
    let _ = fs::remove_dir_all(&repo);
    let _ = fs::remove_dir_all(&scratch);
}

#[test]
fn create_symbol_placement_rejects_bad_anchors_without_stray_writes() {
    let repo = placement_fixture();
    let scratch = unique_tmp("placement_err_scratch");
    let adapter = rs_adapter(&scratch);
    let tmp = unique_tmp("placement_err_store");
    let root = adapter.import_repo(repo.to_str().unwrap()).unwrap();
    let mut sgp = Sgp::new(
        open_store(StoreKind::Sqlite, root.clone(), &tmp),
        &adapter,
        Some(repo.as_path()),
    );
    let tests_mod = live_named(&root, "tests").symbol_id.clone();
    let base = live_named(&root, "base").symbol_id.clone();
    let body = "pub fn area(s: &Square) -> u32 {\n    s.0 * s.0\n}";
    let cases = [
        json!({ "before_symbol_id": tests_mod, "after_symbol_id": tests_mod }),
        json!({ "before_symbol_id": "sym_does_not_exist" }),
        json!({ "after_symbol_id": base }),
    ];
    for extra in cases {
        let tx = sgp.begin("agent");
        let mut args = json!({ "tx_id": tx, "path": "src/shapes.rs", "body": body });
        for (k, v) in extra.as_object().unwrap() {
            args[k.as_str()] = v.clone();
        }
        let e = sgp.err("agent", "create_symbol", args);
        assert!(e.contains("invalid placement"), "{extra}: {e}");
        let empty = sgp.err("agent", "commit", json!({ "tx_id": tx }));
        assert!(
            empty.contains("no staged changes"),
            "{extra} left staged writes: {empty}"
        );
        sgp.ok("agent", "abort", json!({ "tx_id": tx }));
    }

    // An anchor tombstoned earlier in the same tx is not live: rejected, and only the delete
    // stays staged (no re-ranked sibling, no new symbol).
    let tx = sgp.begin("agent");
    sgp.ok(
        "agent",
        "delete_symbol",
        json!({ "tx_id": tx, "symbol_id": tests_mod }),
    );
    let e = sgp.err(
        "agent",
        "create_symbol",
        json!({ "tx_id": tx, "path": "src/shapes.rs", "body": body, "before_symbol_id": tests_mod }),
    );
    assert!(e.contains("invalid placement"), "{e}");
    sgp.ok("agent", "commit", json!({ "tx_id": tx }));
    let head = sgp.head();
    for (sid, sv) in &root.symbols {
        let now = &head.symbols[sid];
        assert_eq!(
            now.order_rank, sv.order_rank,
            "{sid} re-ranked by a rejected create"
        );
        assert_eq!(now.alive, sv.alive && *sid != tests_mod, "{sid}");
    }
    assert!(
        head.live_symbols().all(|(_, sv)| sv.display_name != "area"),
        "rejected create leaked"
    );

    let schema = SgpServer::tool_schemas();
    let create = schema
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "create_symbol")
        .unwrap();
    for key in ["before_symbol_id", "after_symbol_id"] {
        assert!(
            create["inputSchema"]["properties"].get(key).is_some(),
            "create_symbol schema lacks {key}"
        );
    }
    let _ = fs::remove_dir_all(&tmp);
    let _ = fs::remove_dir_all(&repo);
    let _ = fs::remove_dir_all(&scratch);
}

#[test]
fn placement_ranks_bump_only_followers_and_keep_high_bits() {
    use sace_engine::commit::placement_ranks;
    let slot = 1u64 << 32;
    let trailing = 1u64 << 44;
    let mut members = BTreeMap::new();
    for (sid, rank) in [("a", 0), ("b", 1 | slot), ("c", 2 | slot | trailing)] {
        members.insert(sid.to_string(), new_mock_symbol(sid, "ctr", rank));
    }
    let bumped = |v: &[SymbolVersion]| -> Vec<(String, u64)> {
        v.iter()
            .map(|s| (s.symbol_id.clone(), s.order_rank))
            .collect()
    };
    // Before `c` (the last member, carrying the trailing count): inherits c's bits; c moves +1.
    let (r, b) = placement_ranks(&members, "ctr", "c", false).unwrap();
    assert_eq!(r, 2 | slot | trailing);
    assert_eq!(bumped(&b), [("c".to_string(), 3 | slot | trailing)]);
    // After `a`: one past a; b keeps its higher import-slot bits, nothing is bumped.
    let (r, b) = placement_ranks(&members, "ctr", "a", true).unwrap();
    assert_eq!((r, b.len()), (1, 0));
    // Before `b`: inherits b's slot bits (stays after the slot import); only b shifts, since
    // c already sorts after it.
    let (r, b) = placement_ranks(&members, "ctr", "b", false).unwrap();
    assert_eq!(r, 1 | slot);
    assert_eq!(bumped(&b), [("b".to_string(), 2 | slot)]);
    // After the last member: new max, carries the trailing count; nothing else changes.
    let (r, b) = placement_ranks(&members, "ctr", "c", true).unwrap();
    assert_eq!((r, b.len()), (3 | slot | trailing, 0));
    assert!(matches!(
        placement_ranks(&members, "ctr", "zz", false),
        Err(CommitError::InvalidPlacement(_))
    ));
}

/// Rust crate with two independent module/test pairs for impact-scoped `run_tests` (Issue #13):
/// `math_a` (with an inline `#[cfg(test)] mod test_a`) and `math_b` (tested by the integration
/// test `tests/test_b.rs`).
fn impact_fixture() -> PathBuf {
    let repo = unique_tmp("impact_rs");
    write_files(
        &repo,
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"impactfx\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\n",
            ),
            (
                "src/lib.rs",
                "//! Impact fixture.\n\npub mod math_a;\npub mod math_b;\n",
            ),
            (
                "src/math_a.rs",
                "pub fn add_a(x: u32, y: u32) -> u32 {\n    x + y\n}\n\n#[cfg(test)]\nmod test_a {\n    use super::*;\n\n    #[test]\n    fn test_a_adds() {\n        assert_eq!(add_a(2, 3), 5);\n    }\n}\n",
            ),
            (
                "src/math_b.rs",
                "pub fn mul_b(x: u32, y: u32) -> u32 {\n    x * y\n}\n",
            ),
            (
                "tests/test_b.rs",
                "use impactfx::math_b::mul_b;\n\n#[test]\nfn test_b_multiplies() {\n    assert_eq!(mul_b(2, 3), 6);\n}\n",
            ),
        ],
    );
    repo
}

/// `symbol_id`s of a `find_impacted_tests` plan's tests.
fn plan_test_ids(plan: &Value) -> Vec<String> {
    plan["tests"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["symbol_id"].as_str().unwrap().to_string())
        .collect()
}

/// Impact-scoped selection on one store: editing `math_a` selects ONLY `test_a` (never
/// `test_b`), `run_tests(impacted_only)` runs only `test_a_adds` (green on a valid edit, red on
/// a regression, `test_b_multiplies` never executed), and every non-narrowable run is a full run
/// with an explaining `impact_note`.
fn impact_suite(kind: StoreKind, adapter: &StdioAdapter, repo: &Path) {
    let ctx = format!("[impact / {kind:?}]");
    let tmp = unique_tmp("impact_store");
    let root = adapter.import_repo(repo.to_str().unwrap()).unwrap();
    let mut sgp = Sgp::new(open_store(kind, root.clone(), &tmp), adapter, Some(repo));
    let add_a = live_named(&root, "add_a").symbol_id.clone();
    let mod_a = live_named(&root, "test_a").symbol_id.clone();
    let mul_b = live_named(&root, "mul_b").symbol_id.clone();
    let fn_b = live_named(&root, "test_b_multiplies").symbol_id.clone();

    // Committed ref + explicit seeds.
    let plan_b = sgp.ok(
        "reader",
        "find_impacted_tests",
        json!({ "symbol_ids": [mul_b] }),
    );
    assert_eq!(plan_test_ids(&plan_b), [fn_b], "{ctx} {plan_b:#}");
    assert_eq!(
        plan_b["suggested_filters"]["cargo"],
        json!(["--", "test_b_multiplies"])
    );
    let no_seed = sgp.err("reader", "find_impacted_tests", json!({}));
    assert!(no_seed.contains("symbol_ids"), "{ctx} {no_seed}");

    let impacted = |tx: u64, args: &[&str]| {
        json!({
            "tx_id": tx,
            "command": cargo(),
            "args": args,
            "impacted_only": true,
            "timeout_ms": 300_000,
        })
    };

    // 1. Valid edit of `math_a`: only `test_a` is impacted, and only it runs (green).
    let tx = sgp.begin("agent");
    sgp.ok(
        "agent",
        "write_symbol",
        json!({ "tx_id": tx, "symbol_id": add_a, "body": "pub fn add_a(x: u32, y: u32) -> u32 {\n    y + x\n}" }),
    );
    let plan = sgp.ok("agent", "find_impacted_tests", json!({ "tx_id": tx }));
    assert_eq!(plan["fallback_to_full"], false, "{ctx} {plan:#}");
    assert_eq!(plan_test_ids(&plan), [mod_a], "{ctx} NOT test_b: {plan:#}");
    assert_eq!(plan["tests"][0]["filters"], json!(["test_a_adds"]), "{ctx}");
    assert_eq!(
        plan["suggested_filters"],
        json!({ "cargo": ["--", "test_a_adds"] }),
        "{ctx}"
    );
    let green = sgp.ok("agent", "run_tests", impacted(tx, &["test"]));
    let out = format!("{}{}", green["stdout"], green["stderr"]);
    assert_eq!(green["passed"], true, "{ctx} impacted green: {green:#}");
    assert_eq!(
        green["impacted_tests"],
        json!(["test_a_adds"]),
        "{ctx} {green:#}"
    );
    assert!(out.contains("test_a_adds ... ok"), "{ctx} {out}");
    assert!(
        !out.contains("test test_b_multiplies"),
        "{ctx} test_b ran: {out}"
    );
    assert!(
        green["impact_note"]
            .as_str()
            .unwrap()
            .contains("running 1 impacted `cargo`"),
        "{ctx} {green:#}"
    );

    // Control: the same tx without impacted_only runs BOTH tests (the filter did the skipping).
    let mut full_args = impacted(tx, &["test"]);
    full_args["impacted_only"] = json!(false);
    let full = sgp.ok("agent", "run_tests", full_args);
    let full_out = format!("{}{}", full["stdout"], full["stderr"]);
    assert_eq!(full["passed"], true, "{ctx} full: {full:#}");
    assert!(
        full_out.contains("test_a_adds ... ok") && full_out.contains("test_b_multiplies ... ok")
    );
    assert_eq!(green["impact_selection"], "narrowed");
    assert!(full.get("impact_selection").is_none());
    assert!(full.get("impacted_tests").is_none() && full.get("impact_note").is_none());

    // Not a recognized test runner: full command, explained.
    let other = sgp.ok("agent", "run_tests", impacted(tx, &["check", "-q"]));
    assert_eq!(other["passed"], true, "{ctx} {other:#}");
    assert!(other.get("impacted_tests").is_none());
    assert_eq!(other["impact_selection"], "full_run");
    assert!(
        other["impact_note"]
            .as_str()
            .unwrap()
            .contains("not a recognized test runner"),
        "{ctx} {other:#}"
    );
    sgp.ok("agent", "abort", json!({ "tx_id": tx }));

    // 2. Regression in `math_a`: caught by the impacted run alone, `test_b` never executed.
    let tx = sgp.begin("agent");
    sgp.ok(
        "agent",
        "write_symbol",
        json!({ "tx_id": tx, "symbol_id": add_a, "body": "pub fn add_a(x: u32, y: u32) -> u32 {\n    x * y\n}" }),
    );
    let red = sgp.ok("agent", "run_tests", impacted(tx, &["test"]));
    let red_out = format!("{}{}", red["stdout"], red["stderr"]);
    assert_eq!(red["passed"], false, "{ctx} impacted red: {red:#}");
    assert!(
        red_out.contains("test_a_adds ... FAILED"),
        "{ctx} {red_out}"
    );
    assert!(
        !red_out.contains("test test_b_multiplies"),
        "{ctx} test_b ran: {red_out}"
    );
    sgp.ok("agent", "abort", json!({ "tx_id": tx }));

    // 3. `impacted_only` needs a tx.
    let mut no_tx = impacted(0, &["test"]);
    no_tx.as_object_mut().unwrap().remove("tx_id");
    let e = sgp.err("agent", "run_tests", no_tx);
    assert!(e.contains("requires `tx_id`"), "{ctx} {e}");
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn impacted_only_run_tests_selects_only_reverse_reachable_rust_tests() {
    let repo = impact_fixture();
    let scratch = unique_tmp("impact_rs_scratch");
    let adapter = rs_adapter(&scratch);
    impact_suite(StoreKind::Sqlite, &adapter, &repo);
    impact_suite(StoreKind::Memory, &adapter, &repo);
    let _ = fs::remove_dir_all(sace_sgp::test_runner::per_process_target_dir(
        Some(Path::new(&repo)),
        std::process::id(),
    ));
    let _ = fs::remove_dir_all(&repo);
    let _ = fs::remove_dir_all(&scratch);
}

/// A `run_tests` spec for the impact runner unit tests.
fn runner_spec(cmd: &str, args: &[&str]) -> sace_sgp::test_runner::TestRunSpec {
    sace_sgp::test_runner::TestRunSpec::new(
        cmd,
        args.iter().map(ToString::to_string).collect(),
        None,
        None,
    )
}

/// A one-test impact plan for `runner` selecting `names`.
fn single_test_plan(runner: &str, names: &[&str]) -> sace_sgp::runner_impact::ImpactTestPlan {
    let mut p = sace_sgp::runner_impact::ImpactTestPlan {
        visited_symbols: 3,
        ..sace_sgp::runner_impact::ImpactTestPlan::default()
    };
    let names: Vec<String> = names.iter().map(ToString::to_string).collect();
    p.tests.push(sace_sgp::runner_impact::ImpactedTest {
        symbol_id: "t".into(),
        name: "t".into(),
        kind: "function".into(),
        language: "rust".into(),
        container_id: "c".into(),
        path: "tests/t.rs".into(),
        runner: runner.into(),
        filters: names.clone(),
        depth: 1,
    });
    let set = names.into_iter().collect();
    p.suggested_filters.insert(
        runner.to_string(),
        sace_sgp::runner_impact::runner_filter_args(runner, &set),
    );
    p
}

#[test]
fn impact_runner_recognizes_test_runners() {
    assert_eq!(
        sace_sgp::test_runner::test_runner_kind(&runner_spec("cargo", &["test", "-q"])),
        Some("cargo")
    );
    assert_eq!(
        sace_sgp::test_runner::test_runner_kind(&runner_spec("/x/cargo", &["+nightly", "test"])),
        Some("cargo")
    );
    assert_eq!(
        sace_sgp::test_runner::test_runner_kind(&runner_spec("cargo", &["clippy"])),
        None
    );
    assert_eq!(
        sace_sgp::test_runner::test_runner_kind(&runner_spec("python3", &["-m", "pytest", "-q"])),
        Some("pytest")
    );
    assert_eq!(
        sace_sgp::test_runner::test_runner_kind(&runner_spec("pytest", &[])),
        Some("pytest")
    );
    assert_eq!(
        sace_sgp::test_runner::test_runner_kind(&runner_spec("node", &["--test", "dist/"])),
        Some("node")
    );
    assert_eq!(
        sace_sgp::test_runner::test_runner_kind(&runner_spec("node", &["main.js"])),
        None
    );
    assert_eq!(
        sace_sgp::test_runner::test_runner_kind(&runner_spec("vendor/bin/phpunit", &[])),
        Some("phpunit")
    );
    assert_eq!(
        sace_sgp::test_runner::test_runner_kind(&runner_spec("php", &["vendor/bin/phpunit"])),
        Some("phpunit")
    );
    assert_eq!(
        sace_sgp::test_runner::test_runner_kind(&runner_spec("sh", &["-c", "cargo test"])),
        None
    );
}

#[test]
fn impact_runner_appends_filters_or_runs_full_with_a_note() {
    let (s, run) = sace_sgp::test_runner::apply_impact_plan(
        runner_spec("cargo", &["test"]),
        &single_test_plan("cargo", &["test_a"]),
    );
    assert_eq!(s.args, ["test", "--", "test_a"]);
    assert_eq!(run.tests.as_deref(), Some(&["test_a".to_string()][..]));
    let (s, _) = sace_sgp::test_runner::apply_impact_plan(
        runner_spec("cargo", &["test", "--", "--nocapture"]),
        &single_test_plan("cargo", &["a", "b"]),
    );
    assert_eq!(s.args, ["test", "--", "--nocapture", "a", "b"]);
    let (s, _) = sace_sgp::test_runner::apply_impact_plan(
        runner_spec("pytest", &["-q"]),
        &single_test_plan("pytest", &["test_x"]),
    );
    assert_eq!(s.args, ["-q", "-k", "test_x"]);

    // Wrong runner, unknown command, fallback: the full command, and the note says why.
    let (s, run) = sace_sgp::test_runner::apply_impact_plan(
        runner_spec("pytest", &[]),
        &single_test_plan("cargo", &["a"]),
    );
    assert!(s.args.is_empty() && run.tests.is_none());
    assert!(run.note.unwrap().contains("no impacted `pytest` tests"));
    let (s, run) = sace_sgp::test_runner::apply_impact_plan(
        runner_spec("make", &["test"]),
        &single_test_plan("cargo", &["a"]),
    );
    assert_eq!(s.args, ["test"]);
    assert!(run.note.unwrap().contains("not a recognized test runner"));
    let mut fb = single_test_plan("cargo", &["a"]);
    fb.fallback_to_full = true;
    fb.fallback_reason = Some("touched `Cargo.toml`".into());
    let (s, run) = sace_sgp::test_runner::apply_impact_plan(runner_spec("cargo", &["test"]), &fb);
    assert_eq!(s.args, ["test"]);
    assert!(run.tests.is_none() && run.note.unwrap().contains("Cargo.toml"));
}

#[test]
fn run_tests_fast_rust_flags_are_opt_in_and_allow_listed() {
    assert_eq!(
        sace_sgp::test_runner::fast_rust_flags(None, None, Some("-Dwarnings")),
        None
    );
    assert_eq!(
        sace_sgp::test_runner::fast_rust_flags(Some("bogus; rm -rf"), Some("llvm"), None),
        None
    );
    assert_eq!(
        sace_sgp::test_runner::fast_rust_flags(Some("lld"), None, None).as_deref(),
        Some("-C link-arg=-fuse-ld=lld")
    );
    assert_eq!(
        sace_sgp::test_runner::fast_rust_flags(
            Some("wild"),
            Some("cranelift"),
            Some(" -Dwarnings ")
        )
        .as_deref(),
        Some("-Dwarnings -C link-arg=--ld-path=wild -Zcodegen-backend=cranelift")
    );
    assert_eq!(
        sace_sgp::test_runner::fast_rust_flags(Some("mold"), None, Some("")).as_deref(),
        Some("-C link-arg=-fuse-ld=mold")
    );
}
