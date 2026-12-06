//! End-to-end tests for the Quint (`.qnt`) `LanguageAdapter` sidecar (`adapters/quint`, a Node
//! package wrapping `@informalsystems/quint`) driven by the UNCHANGED `sace-engine` commit engine,
//! `SqliteStore` and in-process `sace-sgp` server (issue #9):
//!
//! 1. Import of every `models/*.qnt` specification: 0 diagnostics, a byte-identical projection
//!    that the real `quint typecheck` accepts.
//! 2. Two agents concurrently edit separate `action` / `val` / `run` symbols (and add a new `run`)
//!    inside the SAME `module`: both commits land with 0 conflicts.
//! 3. Commit validation rejects a Quint mode/effect violation (a `pure def` reading a `var`) and
//!    a type error, each attributed to the offending symbol; HEAD is never moved.
//! 4. Surgical `export_git` writes ONLY the edited `.qnt` file with a one-line `git diff`, and the
//!    exported tree re-imports to the same bodies (and passes `quint typecheck` / `quint test`).
//!
//! The sidecar is built on first use when `adapters/quint/dist/index.js` is missing
//! (`npm ci && npm run build`).

use sace_adapter_stdio::StdioAdapter;
use sace_engine::{LanguageAdapter, ObjectStore, SoundnessMode};
use sace_model::{Snapshot, SymbolId, SymbolVersion};
use sace_sgp::{SgpServer, ToolRequest};
use sace_store_sqlite::SqliteStore;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const LANG: &str = "quint";

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

/// The sidecar entry point, building `adapters/quint` once per test process when
/// `dist/index.js` is missing (a fresh checkout, e.g. CI's `rust` job, which only pre-builds
/// `adapters/ts`): `npm ci --no-audit --no-fund && npm run build`. Errors are reported cleanly
/// instead of as a spawn failure.
fn quint_sidecar_script() -> &'static Path {
    static SCRIPT: OnceLock<Result<PathBuf, String>> = OnceLock::new();
    match SCRIPT.get_or_init(|| {
        let dir = workspace_root().join("adapters/quint");
        let script = dir.join("dist/index.js");
        if !script.exists() {
            let npm = if cfg!(windows) { "npm.cmd" } else { "npm" };
            for args in [
                &["ci", "--no-audit", "--no-fund"][..],
                &["run", "build"][..],
            ] {
                let out = sace_host::command(npm)
                    .args(args)
                    .current_dir(&dir)
                    .output()
                    .map_err(|e| {
                        format!(
                            "cannot run `{npm} {}` (is Node/npm on PATH?): {e}",
                            args.join(" ")
                        )
                    })?;
                if !out.status.success() {
                    return Err(format!(
                        "`npm {}` in {} failed ({}):\n{}{}",
                        args.join(" "),
                        dir.display(),
                        out.status,
                        String::from_utf8_lossy(&out.stdout),
                        String::from_utf8_lossy(&out.stderr)
                    ));
                }
            }
            if !script.exists() {
                return Err(format!(
                    "`npm run build` did not produce {}",
                    script.display()
                ));
            }
        }
        Ok(script)
    }) {
        Ok(p) => p,
        Err(e) => panic!("adapters/quint sidecar unavailable: {e}"),
    }
}

fn spawn_quint_adapter() -> StdioAdapter {
    let script = quint_sidecar_script();
    StdioAdapter::spawn(
        LANG,
        SoundnessMode::StaticSound,
        "node",
        &[script.to_str().unwrap()],
    )
    .expect("spawn Quint adapter sidecar")
}

/// The real `quint` CLI used as an external oracle on exported trees: `SACE_QUINT_BIN`, else the
/// adapter's or `models/`' local install, else `quint` on `PATH`.
fn quint_bin() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("SACE_QUINT_BIN") {
        return Some(PathBuf::from(p));
    }
    let root = workspace_root();
    for rel in [
        "adapters/quint/node_modules/.bin/quint",
        "models/node_modules/.bin/quint",
    ] {
        let p = root.join(rel);
        if p.exists() {
            return Some(p);
        }
    }
    sace_host::command("quint")
        .arg("--version")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|_| PathBuf::from("quint"))
}

/// Run `quint <args> <file>` in `dir` and assert it succeeds (skipped, loudly, without a CLI).
fn quint_ok(dir: &Path, args: &[&str], file: &str) {
    let Some(bin) = quint_bin() else {
        eprintln!("[quint-e2e] quint CLI unavailable: skipping `quint {args:?} {file}` oracle");
        return;
    };
    let out = sace_host::command(&bin)
        .args(args)
        .arg(file)
        .current_dir(dir)
        .output()
        .expect("run quint");
    assert!(
        out.status.success(),
        "`quint {args:?} {file}` failed in {}:\n{}{}",
        dir.display(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn unique_tmp(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("sace_quint_{tag}_{}", crate::unique_suffix()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    sace_host::canonical_plain(&dir).unwrap()
}

/// Run git hermetically (no global hooks, no signing, fixed identity).
fn git(dir: &Path, args: &[&str]) -> String {
    let out = sace_host::command("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

const BANK_QNT: &str = r#"// -*- mode: Bluespec; -*-

/// Bank fixture for the SACE Quint adapter E2E tests.
module bank {
  /// Accounts in the bank.
  pure val ACCOUNTS = Set("alice", "bob")

  type Balances = str -> int

  var balances: Balances

  /// Credit `amt` (may be negative) to account `a`.
  pure def credit(b: Balances, a: str, amt: int): Balances = b.set(a, b.get(a) + amt)

  action init = balances' = ACCOUNTS.mapBy(_ => 0)

  action deposit(a: str, amt: int): bool = all {
    amt > 0,
    balances' = credit(balances, a, amt),
  }

  action withdraw(a: str, amt: int): bool = all {
    amt > 0,
    balances.get(a) >= amt,
    balances' = credit(balances, a, 0 - amt),
  }

  action step = nondet a = ACCOUNTS.oneOf()
    any { deposit(a, 1), withdraw(a, 1) }

  val noNegative = ACCOUNTS.forall(a => balances.get(a) >= 0)

  run depositTest = init.then(deposit("alice", 5)).then(all { assert(balances.get("alice") == 5), balances' = balances })
}
"#;

const BANK_TESTS_QNT: &str = r#"// Cross-file import of the bank module.
module bankTests {
  import bank.* from "./bank"

  run depositThenWithdrawTest = init.then(deposit("bob", 4)).then(withdraw("bob", 3)).then(all { assert(balances.get("bob") == 1), balances' = balances })
}
"#;

fn write_bank_fixture(dir: &Path) {
    fs::write(dir.join("bank.qnt"), BANK_QNT).unwrap();
    fs::write(dir.join("bank_tests.qnt"), BANK_TESTS_QNT).unwrap();
}

/// The ONE live Quint declaration with bare display name `name` in container `path` (module
/// qualification lives in `namespace`, e.g. `bank::value`).
fn decl<'a>(snap: &'a Snapshot, path: &str, name: &str) -> &'a SymbolVersion {
    let hits: Vec<&SymbolVersion> = snap
        .live_symbols()
        .map(|(_, sv)| sv)
        .filter(|sv| {
            sv.language == LANG
                && sv.display_name == name
                && sv.kind != "module"
                && snap
                    .containers
                    .get(&sv.container_id)
                    .is_some_and(|c| c.path_meta == path)
        })
        .collect();
    assert_eq!(
        hits.len(),
        1,
        "expected exactly one quint decl `{name}` in {path}, got {:?}",
        hits.iter()
            .map(|s| (&s.symbol_id, &s.namespace, &s.kind))
            .collect::<Vec<_>>()
    );
    hits[0]
}

fn live_body_hashes(snap: &Snapshot) -> BTreeMap<SymbolId, String> {
    snap.live_symbols()
        .map(|(id, sv)| (id.clone(), sv.body_hash.clone()))
        .collect()
}

/// Project every container of `snap` into `out_dir` via the adapter's `project_container`.
fn project_all(
    adapter: &StdioAdapter,
    snap: &Snapshot,
    out_dir: &Path,
) -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    for ctr_id in snap.containers.keys() {
        let proj = adapter.project_container(snap, ctr_id).unwrap();
        for (rel, text) in proj.files {
            let dest = out_dir.join(&rel);
            fs::create_dir_all(dest.parent().unwrap()).unwrap();
            fs::write(&dest, &text).unwrap();
            files.insert(rel, text);
        }
    }
    files
}

/// In-process `sace-sgp` server over a persistent `SqliteStore`, called as named agents.
struct Sgp<'a> {
    server: SgpServer,
    store: SqliteStore,
    adapter: &'a StdioAdapter,
}

impl<'a> Sgp<'a> {
    fn new(adapter: &'a StdioAdapter, root: Snapshot, db_dir: &Path) -> (Self, String) {
        let mut store = SqliteStore::open(db_dir.join("sace.db"), 8).expect("open sqlite store");
        let root_commit = store.ensure_root(root, "main").unwrap();
        let sgp = Self {
            server: SgpServer::new(3, 64),
            store,
            adapter,
        };
        (sgp, root_commit)
    }

    fn call(&mut self, agent: &str, tool: &str, params: Value) -> (bool, Value) {
        let resp = self.server.handle(
            &mut self.store,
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

    fn begin(&mut self, agent: &str) -> u64 {
        self.ok(agent, "begin_tx", json!({ "agent_id": agent }))["tx_id"]
            .as_u64()
            .unwrap()
    }

    fn head_commit(&self) -> String {
        self.store.get_ref("main").unwrap()
    }

    fn head(&self) -> Snapshot {
        self.store.head_snapshot("main").unwrap().1
    }
}

/// Every top-level `models/*.qnt` (not `parked/`, not `node_modules/`), sorted.
fn model_files() -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = fs::read_dir(workspace_root().join("models"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().is_some_and(|x| x == "qnt"))
        .collect();
    files.sort();
    files
}

// ───────────────────────────────────────────────────────────────────────────────────────
// 1. Import of every models/*.qnt: 0 diagnostics, lossless projection
// ───────────────────────────────────────────────────────────────────────────────────────

#[test]
fn quint_adapter_imports_every_model_with_zero_diagnostics_and_lossless_projection() {
    let adapter = spawn_quint_adapter();
    let tmp = unique_tmp("models");
    let repo = tmp.join("models");
    fs::create_dir_all(&repo).unwrap();
    let mut originals = BTreeMap::new();
    for src in model_files() {
        let name = src.file_name().unwrap().to_string_lossy().to_string();
        let text = fs::read_to_string(&src).unwrap();
        fs::write(repo.join(&name), &text).unwrap();
        originals.insert(name, text);
    }
    assert!(
        originals.len() >= 18,
        "expected the 18 SACE models, found {:?}",
        originals.keys()
    );

    let snap = adapter.import_repo(repo.to_str().unwrap()).unwrap();

    // One quint container per .qnt file.
    let paths: BTreeSet<String> = snap
        .containers
        .values()
        .map(|c| c.path_meta.clone())
        .collect();
    assert_eq!(
        paths,
        originals.keys().cloned().collect::<BTreeSet<_>>(),
        "one container per models/*.qnt"
    );
    for c in snap.containers.values() {
        assert_eq!(c.language, LANG, "{} language", c.path_meta);
    }

    // Declaration-level symbols of every major Quint kind were extracted.
    let kinds: BTreeSet<String> = snap.live_symbols().map(|(_, sv)| sv.kind.clone()).collect();
    eprintln!(
        "[quint-e2e] imported {} containers / {} symbols, kinds = {kinds:?}",
        snap.containers.len(),
        snap.live_symbols().count()
    );
    for want in ["action", "var", "const", "type"] {
        assert!(kinds.contains(want), "missing kind `{want}` in {kinds:?}");
    }
    let gc_step = decl(&snap, "gc.qnt", "landCommit");
    assert_eq!(gc_step.kind, "action");
    assert!(gc_step.body.contains("refs' = refs.set(r, nextSnap)"));

    // 0 diagnostics: every live symbol of every model validates.
    let all_ids: BTreeSet<SymbolId> = snap.live_symbols().map(|(id, _)| id.clone()).collect();
    adapter
        .validate_scoped(&snap, &all_ids)
        .expect("all models/*.qnt validate with 0 diagnostics");

    // Lossless, byte-identical projection of every model.
    let out = tmp.join("projected");
    let projected = project_all(&adapter, &snap, &out);
    for (name, text) in &originals {
        assert_eq!(
            projected.get(name),
            Some(text),
            "projection of {name} is not byte-identical"
        );
    }

    // External oracle: the real quint CLI typechecks every projected model.
    for name in originals.keys() {
        quint_ok(&out, &["typecheck"], name);
    }
    let _ = fs::remove_dir_all(&tmp);
}

// ───────────────────────────────────────────────────────────────────────────────────────
// 2. Two agents, same module, separate action / val / run symbols: 0 conflicts
// ───────────────────────────────────────────────────────────────────────────────────────

const NEW_RUN: &str = r#"run overdraftFailsTest = init.then(withdraw("alice", 1)).fail()"#;

#[test]
fn quint_concurrent_same_module_edits_land_with_zero_conflicts() {
    let adapter = spawn_quint_adapter();
    let tmp = unique_tmp("concurrent");
    let repo = tmp.join("repo");
    fs::create_dir_all(&repo).unwrap();
    write_bank_fixture(&repo);
    let root = adapter.import_repo(repo.to_str().unwrap()).unwrap();
    let (mut sgp, root_commit) = Sgp::new(&adapter, root.clone(), &tmp);

    let withdraw = decl(&root, "bank.qnt", "withdraw").clone();
    let no_negative = decl(&root, "bank.qnt", "noNegative").clone();
    let deposit_test = decl(&root, "bank.qnt", "depositTest").clone();
    assert_eq!(withdraw.kind, "action");
    assert_eq!(deposit_test.kind, "run");
    assert_eq!(
        withdraw.container_id, no_negative.container_id,
        "same module, same file"
    );

    // Both agents open their tx on the SAME base before either commits.
    let tx_a = sgp.begin("agent-A");
    let tx_b = sgp.begin("agent-B");

    // Agent A: edits `action withdraw` and adds a new `run` inside `module bank`.
    sgp.ok(
        "agent-A",
        "replace_in_symbol",
        json!({ "tx_id": tx_a, "symbol_id": withdraw.symbol_id,
                "old": "balances.get(a) >= amt,", "new": "amt <= balances.get(a)," }),
    );
    let created = sgp.ok(
        "agent-A",
        "create_symbol",
        json!({ "tx_id": tx_a, "container_id": withdraw.container_id,
                "after_symbol_id": deposit_test.symbol_id, "body": NEW_RUN }),
    );
    let new_run_id = created["symbol_id"].as_str().unwrap().to_string();

    // Agent B: edits `val noNegative` and the existing `run depositTest` in the same module.
    sgp.ok(
        "agent-B",
        "replace_in_symbol",
        json!({ "tx_id": tx_b, "symbol_id": no_negative.symbol_id,
                "old": "ACCOUNTS.forall(", "new": "balances.keys().forall(" }),
    );
    sgp.ok(
        "agent-B",
        "write_symbol",
        json!({ "tx_id": tx_b, "symbol_id": deposit_test.symbol_id,
                "body": deposit_test.body.replace('5', "7") }),
    );

    let ca = sgp.ok(
        "agent-A",
        "commit",
        json!({ "tx_id": tx_a, "message": "A: withdraw + run" }),
    );
    let cb = sgp.ok(
        "agent-B",
        "commit",
        json!({ "tx_id": tx_b, "message": "B: val + run" }),
    );
    eprintln!(
        "[quint-e2e] A = {}, B = {}",
        ca["commit_id"], cb["commit_id"]
    );
    assert_ne!(sgp.head_commit(), root_commit);

    // Every edit from both agents is on HEAD.
    let head = sgp.head();
    assert!(
        head.symbols[&withdraw.symbol_id]
            .body
            .contains("amt <= balances.get(a),")
    );
    assert!(
        head.symbols[&no_negative.symbol_id]
            .body
            .contains("balances.keys().forall(")
    );
    assert!(
        head.symbols[&deposit_test.symbol_id]
            .body
            .contains("deposit(\"alice\", 7)")
    );
    let new_run = &head.symbols[&new_run_id];
    assert!(new_run.alive);
    assert_eq!(new_run.kind, "run");
    assert_eq!(new_run.container_id, withdraw.container_id);

    // HEAD is globally valid and the projection is real Quint that passes typecheck + tests.
    let all_ids: BTreeSet<SymbolId> = head.live_symbols().map(|(id, _)| id.clone()).collect();
    adapter
        .validate_scoped(&head, &all_ids)
        .expect("HEAD validates");
    let out = tmp.join("head");
    let files = project_all(&adapter, &head, &out);
    let bank = &files["bank.qnt"];
    let run_at = bank
        .find("run overdraftFailsTest")
        .expect("new run projected");
    let close_at = bank.rfind('}').unwrap();
    assert!(
        bank.find("run depositTest").unwrap() < run_at && run_at < close_at,
        "new run lands after depositTest, inside `module bank`:\n{bank}"
    );
    quint_ok(&out, &["typecheck"], "bank.qnt");
    quint_ok(&out, &["test"], "bank.qnt");
    quint_ok(&out, &["test"], "bank_tests.qnt");
    let _ = fs::remove_dir_all(&tmp);
}

// ───────────────────────────────────────────────────────────────────────────────────────
// 3. Type / mode-effect violations are rejected with symbol-attributed diagnostics
// ───────────────────────────────────────────────────────────────────────────────────────

/// Stage `body` for `sym` in a fresh tx, commit, and return the rejection's diagnostics.
fn rejected_diagnostics(
    sgp: &mut Sgp<'_>,
    agent: &str,
    sym: &SymbolVersion,
    body: &str,
) -> Vec<Value> {
    let before = sgp.head_commit();
    let tx = sgp.begin(agent);
    sgp.ok(
        agent,
        "write_symbol",
        json!({ "tx_id": tx, "symbol_id": sym.symbol_id, "body": body }),
    );
    let (ok, r) = sgp.call(agent, "commit", json!({ "tx_id": tx }));
    assert!(
        !ok,
        "{agent}: invalid Quint must be rejected, committed: {r:#}"
    );
    assert_eq!(
        sgp.head_commit(),
        before,
        "{agent}: rejected commit moved HEAD"
    );
    assert_eq!(
        r["tx_alive"],
        json!(true),
        "{agent}: rejected tx stays open: {r:#}"
    );
    sgp.ok(agent, "abort", json!({ "tx_id": tx }));
    r["diagnostics"].as_array().cloned().unwrap_or_default()
}

#[test]
fn quint_commit_rejects_type_and_effect_errors_with_symbol_attribution() {
    let adapter = spawn_quint_adapter();
    let tmp = unique_tmp("reject");
    let repo = tmp.join("repo");
    fs::create_dir_all(&repo).unwrap();
    write_bank_fixture(&repo);
    let root = adapter.import_repo(repo.to_str().unwrap()).unwrap();
    let (mut sgp, _) = Sgp::new(&adapter, root.clone(), &tmp);

    let credit = decl(&root, "bank.qnt", "credit").clone();
    let no_negative = decl(&root, "bank.qnt", "noNegative").clone();
    assert_eq!(credit.kind, "pure_def");

    // Mode/effect violation: a `pure def` reading the state variable `balances`.
    let effect_bad = credit
        .body
        .replace("b.get(a) + amt", "balances.get(a) + amt");
    assert_ne!(effect_bad, credit.body);
    let diags = rejected_diagnostics(&mut sgp, "agent-effect", &credit, &effect_bad);
    eprintln!("[quint-e2e] effect diagnostics: {diags:#?}");
    let hit = diags
        .iter()
        .find(|d| d["symbol_id"] == json!(credit.symbol_id))
        .unwrap_or_else(|| panic!("no diagnostic on `credit`: {diags:#?}"));
    let msg = hit["message"].as_str().unwrap_or_default();
    assert!(
        msg.contains("QNT200") || msg.contains("pure def"),
        "expected a pure-def/state effect diagnostic, got: {hit}"
    );

    // Type error: comparing an int with a string inside a `val` invariant.
    let type_bad = no_negative.body.replace(">= 0", ">= \"zero\"");
    assert_ne!(type_bad, no_negative.body);
    let diags = rejected_diagnostics(&mut sgp, "agent-type", &no_negative, &type_bad);
    eprintln!("[quint-e2e] type diagnostics: {diags:#?}");
    let hit = diags
        .iter()
        .find(|d| d["symbol_id"] == json!(no_negative.symbol_id))
        .unwrap_or_else(|| panic!("no diagnostic on `noNegative`: {diags:#?}"));
    let msg = hit["message"].as_str().unwrap_or_default();
    assert!(
        msg.contains("QNT000") || msg.to_lowercase().contains("unify"),
        "expected a type-unification diagnostic, got: {hit}"
    );

    // A valid edit still lands afterwards: the rejected attempts left nothing behind.
    let tx = sgp.begin("agent-ok");
    sgp.ok(
        "agent-ok",
        "replace_in_symbol",
        json!({ "tx_id": tx, "symbol_id": no_negative.symbol_id, "old": ">= 0", "new": ">= 0 - 0" }),
    );
    sgp.ok("agent-ok", "commit", json!({ "tx_id": tx }));
    let head = sgp.head();
    assert_eq!(head.symbols[&credit.symbol_id].body, credit.body);
    let _ = fs::remove_dir_all(&tmp);
}

// ───────────────────────────────────────────────────────────────────────────────────────
// 4. Surgical export_git round trip
// ───────────────────────────────────────────────────────────────────────────────────────

#[test]
fn quint_surgical_export_git_touches_only_the_edited_file() {
    let adapter = spawn_quint_adapter();
    let tmp = unique_tmp("surgical");
    let repo = tmp.join("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.name", "SACE Test"]);
    git(&repo, &["config", "user.email", "sace-test@localhost"]);
    git(&repo, &["config", "commit.gpgsign", "false"]);
    git(&repo, &["config", "core.hooksPath", "/dev/null"]);
    write_bank_fixture(&repo);
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "base"]);

    let root = adapter.import_repo(repo.to_str().unwrap()).unwrap();
    let (mut sgp, root_commit) = Sgp::new(&adapter, root.clone(), &tmp);
    let withdraw = decl(&root, "bank.qnt", "withdraw").clone();

    let tx = sgp.begin("agent-S");
    sgp.ok(
        "agent-S",
        "replace_in_symbol",
        json!({ "tx_id": tx, "symbol_id": withdraw.symbol_id,
                "old": "balances.get(a) >= amt,", "new": "amt <= balances.get(a)," }),
    );
    sgp.ok("agent-S", "commit", json!({ "tx_id": tx }));

    let rep = sgp.ok(
        "agent-S",
        "export_git",
        json!({ "out_dir": repo.to_str().unwrap(), "surgical": true, "base_ref": root_commit }),
    );
    eprintln!("[quint-e2e] surgical report = {rep}");
    assert_eq!(rep["files_written"], json!(["bank.qnt"]));
    assert_eq!(rep["files_deleted"], json!([]));
    // Quint module bodies wrap their members (`module bank { /* sace:members */ }`), so the
    // engine's text splicer cannot locate them verbatim and the changed container is written
    // from its projection instead. That projection is lossless (byte-identical for unchanged
    // declarations), so the result is still surgical: asserted byte-for-byte below.
    let mut routes: Vec<Value> = Vec::new();
    for key in ["spliced", "full_projection"] {
        routes.extend(rep[key].as_array().cloned().unwrap_or_default());
    }
    assert_eq!(
        routes,
        [json!("bank.qnt")],
        "exactly one export route: {rep}"
    );

    // Exactly one file, exactly one line changed; comments and layout preserved verbatim.
    assert_eq!(git(&repo, &["status", "--porcelain"]).trim(), "M bank.qnt");
    assert_eq!(git(&repo, &["diff", "--numstat"]).trim(), "1\t1\tbank.qnt");
    assert_eq!(
        fs::read_to_string(repo.join("bank.qnt")).unwrap(),
        BANK_QNT.replace("balances.get(a) >= amt,", "amt <= balances.get(a),")
    );
    assert_eq!(
        fs::read_to_string(repo.join("bank_tests.qnt")).unwrap(),
        BANK_TESTS_QNT
    );
    assert!(
        !fs::read_to_string(repo.join("bank.qnt"))
            .unwrap()
            .contains(sace_engine::slice::GENERATED_BANNER_MARKER),
        "surgical export must not emit a SACE banner"
    );

    // Oracle: re-importing the exported tree reproduces the SACE HEAD bodies exactly, and the
    // real quint CLI accepts it.
    let oracle = adapter.import_repo(repo.to_str().unwrap()).unwrap();
    assert_eq!(live_body_hashes(&oracle), live_body_hashes(&sgp.head()));
    quint_ok(&repo, &["typecheck"], "bank.qnt");
    quint_ok(&repo, &["test"], "bank.qnt");
    quint_ok(&repo, &["test"], "bank_tests.qnt");

    // Idempotent: re-running from the new base writes nothing.
    git(&repo, &["commit", "-qam", "agent edit"]);
    let second_base = sgp.head_commit();
    let rerun = sgp.ok(
        "agent-S",
        "export_git",
        json!({ "out_dir": repo.to_str().unwrap(), "surgical": true, "base_ref": second_base }),
    );
    assert_eq!(rerun["files_written"], json!([]));
    assert_eq!(git(&repo, &["status", "--porcelain"]).trim(), "");
    let _ = fs::remove_dir_all(&tmp);
}
