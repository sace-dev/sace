//! `diff_tx` (issue #61): read-only unified diff of an open tx (edit, create, delete, import
//! change, new container, filters) through `SgpServer::handle` over a `MemoryStore`, plus
//! `unified_diff` edge cases.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test-crate helpers (not only #[test] fns) abort on setup failure by design; \
              clippy.toml's allow-*-in-tests only covers #[test]/#[cfg(test)] items"
)]

use sace_engine::{CompatClass, LanguageAdapter, MemoryStore, ParsedSymbol, SoundnessMode};
use sace_model::{
    Container, ContainerId, Contract, Diagnostic, ProjectedContainer, Snapshot, SymbolId,
    SymbolMapEntry, SymbolVersion,
};
use sace_sgp::tx_diff::unified_diff;
use sace_sgp::{SgpServer, ToolRequest};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// Projecting adapter: a container file is its import lines, a blank line, then its live
/// members' bodies (by `order_rank`) separated by blank lines.
#[derive(Debug)]
struct ProjectingAdapter;

impl LanguageAdapter for ProjectingAdapter {
    fn language(&self) -> &'static str {
        "mock"
    }
    fn soundness_mode(&self) -> SoundnessMode {
        SoundnessMode::StaticSound
    }
    fn compute_derived_writes(
        &self,
        _snapshot: &Snapshot,
        _writes: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        BTreeMap::new()
    }
    fn classify_compat(&self, old: &Contract, new: &Contract) -> CompatClass {
        if old.contract_hash == new.contract_hash {
            CompatClass::Identical
        } else {
            CompatClass::Compatible
        }
    }
    fn impacted(&self, _snapshot: &Snapshot, _target: &SymbolId) -> BTreeSet<SymbolId> {
        BTreeSet::new()
    }
    fn validate_scoped(
        &self,
        _snapshot: &Snapshot,
        _to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        Ok(())
    }
    fn parse_symbol(&self, body: &str) -> Result<ParsedSymbol, String> {
        let name = body
            .strip_prefix("fn ")
            .and_then(|rest| rest.split('(').next())
            .ok_or("not a fn")?;
        Ok(ParsedSymbol {
            ok: true,
            kind: Some("function".into()),
            namespace: Some("value".into()),
            display_name: Some(name.into()),
            visibility: Some("public".into()),
            contract: Some(Contract::new("mock", format!("fn {name}()"))),
            ..ParsedSymbol::default()
        })
    }
    fn project_container(
        &self,
        snapshot: &Snapshot,
        container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        let ctr = snapshot
            .containers
            .get(container_id)
            .ok_or("no container")?;
        let mut members: Vec<&SymbolVersion> = snapshot
            .symbols
            .values()
            .filter(|s| s.alive && &s.container_id == container_id)
            .collect();
        members.sort_by(|a, b| (a.order_rank, &a.symbol_id).cmp(&(b.order_rank, &b.symbol_id)));
        let mut text = String::new();
        if !ctr.external_imports.is_empty() {
            text.push_str(&ctr.external_imports.join("\n"));
            text.push_str("\n\n");
        }
        let mut map = Vec::new();
        for (i, sv) in members.iter().enumerate() {
            if i > 0 {
                text.push('\n');
            }
            let start = text.len();
            text.push_str(&sv.body);
            text.push('\n');
            map.push(SymbolMapEntry {
                start_byte: start,
                end_byte: text.len(),
                symbol_id: Some(sv.symbol_id.clone()),
                line_offset: 0,
            });
        }
        Ok(ProjectedContainer {
            files: BTreeMap::from([(ctr.path_meta.clone(), text)]),
            maps: BTreeMap::from([(ctr.path_meta.clone(), map)]),
        })
    }
}

/// Fixture builder and tool-call helpers.
struct Harness;

impl Harness {
    fn sym(id: &str, rank: u64, body: &str) -> SymbolVersion {
        let name = body
            .strip_prefix("fn ")
            .and_then(|r| r.split('(').next())
            .unwrap();
        let mut sv = SymbolVersion {
            symbol_id: id.into(),
            alive: true,
            language: "mock".into(),
            kind: "function".into(),
            display_name: name.into(),
            namespace: "value".into(),
            container_id: "ctr_demo".into(),
            parent_id: None,
            visibility: "public".into(),
            body: body.into(),
            doc: String::new(),
            contract: Contract::new("mock", format!("fn {name}()")),
            refs: BTreeSet::new(),
            order_rank: rank,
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

    /// `main`: `src/demo.mock` (import `use std;`) holding `alpha`, `beta`, `gamma`.
    fn boot() -> (SgpServer, MemoryStore) {
        let syms = [
            Self::sym("sym_alpha", 0, "fn alpha() {\n    1\n}"),
            Self::sym("sym_beta", 1, "fn beta() {\n    let x = 2;\n    x\n}"),
            Self::sym("sym_gamma", 2, "fn gamma() {\n    3\n}"),
        ];
        let mut ctr = Container::new("ctr_demo", "mock", "module", "src/demo.mock", false);
        ctr.external_imports = vec!["use std;".into()];
        ctr.members = syms.iter().map(|s| s.symbol_id.clone()).collect();
        ctr.rehash();
        let snap = Snapshot::from_maps(
            syms.iter()
                .map(|s| (s.symbol_id.clone(), s.clone()))
                .collect(),
            BTreeMap::from([("ctr_demo".into(), ctr)]),
        );
        let (store, _root) = MemoryStore::init_with_root(snap, "main");
        (SgpServer::new(2, 10), store)
    }

    fn raw(
        server: &mut SgpServer,
        store: &mut MemoryStore,
        tool: &str,
        params: Value,
    ) -> (bool, Value) {
        let req = ToolRequest {
            session_id: "s".into(),
            tool: tool.into(),
            params,
        };
        let resp = server.handle(store, &ProjectingAdapter, &req);
        (resp.ok, resp.result)
    }

    fn call(server: &mut SgpServer, store: &mut MemoryStore, tool: &str, params: Value) -> Value {
        let (ok, result) = Self::raw(server, store, tool, params);
        assert!(ok, "{tool} failed: {result:#}");
        result
    }

    fn begin(server: &mut SgpServer, store: &mut MemoryStore) -> u64 {
        Self::call(server, store, "begin_tx", json!({}))["tx_id"]
            .as_u64()
            .unwrap()
    }

    /// `diff_tx` that must leave the tx and `main` exactly as they were.
    fn diff(server: &mut SgpServer, store: &mut MemoryStore, params: Value) -> Value {
        let tx_id = params["tx_id"].as_u64().unwrap();
        let before = format!("{:?}", server.commit_engine().active_tx(tx_id));
        let head = Self::call(server, store, "head", json!({}))["commit_id"].clone();
        let out = Self::call(server, store, "diff_tx", params);
        assert_eq!(
            format!("{:?}", server.commit_engine().active_tx(tx_id)),
            before
        );
        assert_eq!(
            Self::call(server, store, "head", json!({}))["commit_id"],
            head
        );
        out
    }
}

#[test]
fn unified_diff_hunks_context_and_newline_markers() {
    assert_eq!(unified_diff("a\nb\n", "a\nb\n", "a/x", "b/x", 3), "");
    assert_eq!(
        unified_diff("a\nb\nc\n", "a\nB\nc\n", "a/x", "b/x", 3),
        "--- a/x\n+++ b/x\n@@ -1,3 +1,3 @@\n a\n-b\n+B\n c\n"
    );
    assert_eq!(
        unified_diff("a\nb\nc\n", "a\nB\nc\n", "a/x", "b/x", 0),
        "--- a/x\n+++ b/x\n@@ -2,1 +2,1 @@\n-b\n+B\n"
    );
    assert_eq!(
        unified_diff("", "x\ny\n", "/dev/null", "b/n", 3),
        "--- /dev/null\n+++ b/n\n@@ -0,0 +1,2 @@\n+x\n+y\n"
    );
    assert_eq!(
        unified_diff("x\n", "", "a/n", "/dev/null", 3),
        "--- a/n\n+++ /dev/null\n@@ -1,1 +0,0 @@\n-x\n"
    );
    assert_eq!(
        unified_diff("a\nb", "a\nc", "a/x", "b/x", 1),
        "--- a/x\n+++ b/x\n@@ -1,2 +1,2 @@\n a\n-b\n\\ No newline at end of file\n+c\n\\ No newline at end of file\n"
    );
    // Two changes 10 lines apart: separate hunks with context 2, one hunk with context 5.
    let old = (1..=12).fold(String::new(), |acc, i| acc + "l" + &i.to_string() + "\n");
    let new = old.replace("l2\n", "L2\n").replace("l11\n", "L11\n");
    let two = unified_diff(&old, &new, "a/x", "b/x", 2);
    assert_eq!(two.matches("@@ -").count(), 2, "{two}");
    assert!(
        two.contains("@@ -1,4 +1,4 @@\n l1\n-l2\n+L2\n l3\n l4\n"),
        "{two}"
    );
    assert!(
        two.contains("@@ -9,4 +9,4 @@\n l9\n l10\n-l11\n+L11\n l12\n"),
        "{two}"
    );
    let one = unified_diff(&old, &new, "a/x", "b/x", 5);
    assert_eq!(one.matches("@@ -").count(), 1, "{one}");
    // Pure insertion in the middle with no context.
    assert_eq!(
        unified_diff("a\nc\n", "a\nb\nc\n", "a/x", "b/x", 0),
        "--- a/x\n+++ b/x\n@@ -1,0 +2,1 @@\n+b\n"
    );
}

#[test]
fn diff_tx_reports_edit_create_and_delete_per_symbol_and_per_file() {
    let (mut server, mut store) = Harness::boot();
    let tx = Harness::begin(&mut server, &mut store);
    Harness::call(
        &mut server,
        &mut store,
        "write_symbol",
        json!({ "tx_id": tx, "symbol_id": "sym_beta", "body": "fn beta() {\n    let x = 20;\n    x\n}" }),
    );
    Harness::call(
        &mut server,
        &mut store,
        "create_symbol",
        json!({ "tx_id": tx, "path": "src/demo.mock", "body": "fn delta() {\n    4\n}" }),
    );
    Harness::call(
        &mut server,
        &mut store,
        "delete_symbol",
        json!({ "tx_id": tx, "symbol_id": "sym_alpha" }),
    );
    let d = Harness::diff(&mut server, &mut store, json!({ "tx_id": tx }));
    let summary = &d["summary"];
    assert_eq!(summary["symbols_modified"], 1, "{d:#}");
    assert_eq!(summary["symbols_created"], 1, "{d:#}");
    assert_eq!(summary["symbols_deleted"], 1, "{d:#}");
    assert_eq!(summary["containers_modified"], 1, "{d:#}");
    assert_eq!(summary["files_changed"], 1, "{d:#}");
    let by_status = |status: &str| -> Value {
        d["symbols"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["status"] == status)
            .cloned()
            .unwrap_or_else(|| panic!("no {status} symbol in {d:#}"))
    };
    let modified = by_status("modified");
    assert_eq!(modified["symbol_id"], "sym_beta");
    assert_eq!(modified["changes"], json!(["body"]));
    assert_eq!(
        modified["diff"],
        "--- a/src/demo.mock::beta\n+++ b/src/demo.mock::beta\n@@ -1,4 +1,4 @@\n fn beta() {\n-    let x = 2;\n+    let x = 20;\n     x\n }\n"
    );
    let created = by_status("created");
    assert_eq!(created["name"], "delta");
    assert!(
        created["diff"]
            .as_str()
            .unwrap()
            .starts_with("--- /dev/null\n+++ b/src/demo.mock::delta\n"),
        "{created:#}"
    );
    let deleted = by_status("deleted");
    assert_eq!(deleted["symbol_id"], "sym_alpha");
    assert!(
        deleted["diff"]
            .as_str()
            .unwrap()
            .contains("+++ /dev/null\n")
    );

    let ctr = &d["containers"][0];
    assert_eq!(ctr["status"], "modified");
    assert_eq!(ctr["members_removed"], json!(["sym_alpha"]));
    assert_eq!(ctr["members_added"].as_array().unwrap().len(), 1);
    let file = ctr["files"][0]["diff"].as_str().unwrap();
    assert!(
        file.starts_with("--- a/src/demo.mock\n+++ b/src/demo.mock\n"),
        "{file}"
    );
    for line in [
        "-fn alpha() {",
        "-    let x = 2;",
        "+    let x = 20;",
        "+fn delta() {",
    ] {
        assert!(
            file.contains(&format!("{line}\n")),
            "missing {line:?} in\n{file}"
        );
    }
    let unified = d["unified_diff"].as_str().unwrap();
    assert!(
        unified.starts_with("diff --git a/src/demo.mock b/src/demo.mock\n"),
        "{unified}"
    );
    assert!(unified.ends_with(file), "{unified}");
    assert_eq!(d["truncated"], false);

    // Filters: one symbol, or a non-matching path.
    let only = Harness::diff(
        &mut server,
        &mut store,
        json!({ "tx_id": tx, "symbol_id": "sym_beta", "context_lines": 0 }),
    );
    assert_eq!(only["symbols"].as_array().unwrap().len(), 1, "{only:#}");
    assert_eq!(
        only["symbols"][0]["diff"],
        "--- a/src/demo.mock::beta\n+++ b/src/demo.mock::beta\n@@ -2,1 +2,1 @@\n-    let x = 2;\n+    let x = 20;\n"
    );
    assert_eq!(only["containers"].as_array().unwrap().len(), 1);
    let none = Harness::diff(
        &mut server,
        &mut store,
        json!({ "tx_id": tx, "path": "lib/" }),
    );
    assert_eq!(none["symbols"], json!([]));
    assert_eq!(none["containers"], json!([]));
    assert_eq!(none["unified_diff"], "");
    let by_dir = Harness::diff(
        &mut server,
        &mut store,
        json!({ "tx_id": tx, "path": "src/" }),
    );
    assert_eq!(by_dir["symbols"].as_array().unwrap().len(), 3);

    // The tx is still open and commits exactly what was diffed.
    let commit = Harness::call(&mut server, &mut store, "commit", json!({ "tx_id": tx }));
    assert!(commit["commit_id"].is_string(), "{commit:#}");
}

#[test]
fn diff_tx_reports_import_edits_new_containers_and_skips_rerank_only_writes() {
    let (mut server, mut store) = Harness::boot();
    let tx = Harness::begin(&mut server, &mut store);
    Harness::call(
        &mut server,
        &mut store,
        "update_container_imports",
        json!({ "tx_id": tx, "path": "src/demo.mock", "add": ["use io;"] }),
    );
    // A create BEFORE the first member re-ranks alpha / beta / gamma (staged, but unchanged).
    Harness::call(
        &mut server,
        &mut store,
        "create_symbol",
        json!({ "tx_id": tx, "path": "src/demo.mock", "body": "fn first() {}", "before_symbol_id": "sym_alpha" }),
    );
    Harness::call(
        &mut server,
        &mut store,
        "create_container",
        json!({ "tx_id": tx, "path": "src/extra.mock", "language": "mock" }),
    );
    Harness::call(
        &mut server,
        &mut store,
        "create_symbol",
        json!({ "tx_id": tx, "path": "src/extra.mock", "body": "fn extra() {}" }),
    );
    let d = Harness::diff(&mut server, &mut store, json!({ "tx_id": tx }));
    let names: Vec<&str> = d["symbols"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names.len(),
        2,
        "re-ranked siblings must not be listed: {d:#}"
    );
    assert!(
        names.contains(&"first") && names.contains(&"extra"),
        "{names:?}"
    );
    assert!(
        d["summary"]["staged_writes_without_changes"]
            .as_u64()
            .unwrap()
            >= 1,
        "{d:#}"
    );
    assert_eq!(d["summary"]["containers_created"], 1, "{d:#}");
    assert_eq!(d["summary"]["containers_modified"], 1, "{d:#}");

    let ctrs = d["containers"].as_array().unwrap();
    let demo = ctrs.iter().find(|c| c["path"] == "src/demo.mock").unwrap();
    assert_eq!(demo["imports_added"], json!(["use io;"]));
    assert_eq!(demo["imports_removed"], json!([]));
    let demo_file = demo["files"][0]["diff"].as_str().unwrap();
    assert!(demo_file.contains("\n use std;\n+use io;\n"), "{demo_file}");
    assert!(demo_file.contains("+fn first() {}\n"), "{demo_file}");

    let extra = ctrs.iter().find(|c| c["path"] == "src/extra.mock").unwrap();
    assert_eq!(extra["status"], "created");
    assert_eq!(extra["files"][0]["status"], "created");
    assert_eq!(
        extra["files"][0]["diff"],
        "--- /dev/null\n+++ b/src/extra.mock\n@@ -0,0 +1,1 @@\n+fn extra() {}\n"
    );
    Harness::call(&mut server, &mut store, "abort", json!({ "tx_id": tx }));
}

#[test]
fn diff_tx_rejects_unknown_tx_and_bad_context() {
    let (mut server, mut store) = Harness::boot();
    let (ok, err) = Harness::raw(&mut server, &mut store, "diff_tx", json!({ "tx_id": 99 }));
    assert!(!ok);
    assert!(
        err["error"].as_str().unwrap().contains("tx not found"),
        "{err:#}"
    );
    let tx = Harness::begin(&mut server, &mut store);
    let (ok, err) = Harness::raw(
        &mut server,
        &mut store,
        "diff_tx",
        json!({ "tx_id": tx, "context_lines": -1 }),
    );
    assert!(!ok);
    assert!(
        err["error"].as_str().unwrap().contains("context_lines"),
        "{err:#}"
    );
    let empty = Harness::diff(&mut server, &mut store, json!({ "tx_id": tx }));
    assert_eq!(empty["symbols"], json!([]));
    assert_eq!(empty["unified_diff"], "");
    let listed = Harness::call(&mut server, &mut store, "abort", json!({ "tx_id": tx }));
    assert!(listed.is_object());
    let tools = SgpServer::tool_schemas();
    let schema = tools
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "diff_tx")
        .expect("diff_tx is listed");
    assert_eq!(schema["inputSchema"]["required"], json!(["tx_id"]));
}

#[test]
fn committed_ref_diff_filters_rank_shifts_and_flags_contract_changes() {
    use sace_engine::ObjectStore as _;
    use sace_model::Commit;

    let (mut server, mut store) = Harness::boot();
    let (parent, mut next) = store.head_snapshot("main").unwrap();
    store
        .cas_ref("origin-main", None, parent.commit_id.clone())
        .unwrap();
    let alpha = next.symbols.get_mut("sym_alpha").unwrap();
    alpha.order_rank += 10;
    alpha.rehash();
    let beta = next.symbols.get_mut("sym_beta").unwrap();
    beta.body = beta.body.replace("let x = 2", "let x = 20");
    beta.rehash();
    let gamma = next.symbols.get_mut("sym_gamma").unwrap();
    gamma.contract = Contract::new("mock", "fn gamma() -> i64");
    gamma.rehash();
    let container = next.containers.get_mut("ctr_demo").unwrap();
    container.external_imports.push("use extra;".into());
    container.rehash();
    next.compute_id();
    let snapshot_id = store.put_snapshot(next).unwrap();
    let target = Commit::new(
        vec![parent.commit_id.clone()],
        snapshot_id,
        "diff-test",
        1,
        ["sym_alpha", "sym_beta", "sym_gamma"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
    );
    let target_id = store.put_commit(target).unwrap();
    store
        .cas_ref("main", Some(&parent.commit_id), target_id.clone())
        .unwrap();

    let result = Harness::call(&mut server, &mut store, "diff_refs", json!({}));
    assert_eq!(result["from"], parent.commit_id);
    assert_eq!(result["to"], target_id);
    let symbols = result["symbols"].as_array().unwrap();
    assert_eq!(symbols.len(), 2, "{result}");
    assert_eq!(symbols[0]["symbol_id"], "sym_beta");
    assert_eq!(symbols[0]["contract_changed"], false);
    assert!(
        symbols[0]["diff"]
            .as_str()
            .unwrap()
            .contains("-    let x = 2;\n+    let x = 20;\n")
    );
    assert_eq!(symbols[1]["symbol_id"], "sym_gamma");
    assert_eq!(symbols[1]["contract_changed"], true);
    assert_eq!(symbols[1]["diff"], "");
    assert!(
        result["imports"][0]["diff"]
            .as_str()
            .unwrap()
            .contains("+use extra;\n")
    );

    let by_commit = Harness::call(
        &mut server,
        &mut store,
        "diff_refs",
        json!({ "commit_id": target_id, "path_prefix": "./src/" }),
    );
    assert_eq!(by_commit, result);
    let tiny = Harness::call(
        &mut server,
        &mut store,
        "diff_refs",
        json!({ "max_bytes": 0 }),
    );
    assert_eq!(tiny["truncated"], true);
    assert_eq!(tiny["symbols"], json!([]));
    assert_eq!(tiny["imports"], json!([]));
    let root = Harness::call(
        &mut server,
        &mut store,
        "diff_refs",
        json!({ "commit_id": parent.commit_id }),
    );
    assert_eq!(root["from"], Value::Null);
    assert_eq!(root["symbols"].as_array().unwrap().len(), 3);
    assert_eq!(root["symbols"][0]["status"], "created");

    let cap = 400;
    assert!(result.to_string().len() > cap);
    let budget = sace_sgp::token_budget::TokenBudget::with_hard_bytes(cap).unwrap();
    let mut server = server.with_response_budget(Some(budget));
    let capped = Harness::call(&mut server, &mut store, "diff_refs", json!({}));
    assert!(capped.to_string().len() <= cap, "{capped}");
    assert_eq!(capped["truncated"], true);
    assert!(
        capped["continuation_hint"]
            .as_str()
            .unwrap()
            .contains("path_prefix")
    );
}
