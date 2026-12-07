//! Gate 3 metamorphic tests for `rename_symbol` and staged `search_symbols` overlays (#373):
//!
//! 1. Renaming a TypeScript class updates its child method names (`Class.method`), staged
//!    `search_symbols` (`exact` / `semantic` / `hybrid`) immediately reflects the rename and hides
//!    the stale base name, `read ...::NewClass.method` resolves in-tx, and exporting + re-importing
//!    from scratch produces an equivalent symbol graph (`mutated_graph == fresh_import_graph`).
//! 2. Renaming a Rust struct reconciles `impl_Old` -> `impl_New` while keeping method child
//!    names (`method`) and `parent_id` links identical to a fresh import.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration tests assert expected pipeline behavior directly"
)]

use sace_adapter_rs::RustAdapter;
use sace_adapter_ts::TsAdapter;
use sace_engine::{LanguageAdapter, MemoryStore, ObjectStore, ValidationHints};
use sace_model::{Diagnostic, Snapshot, SymbolId};
use sace_sgp::{SgpServer, ToolRequest, ToolResponse, sgp};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

/// Real [`TsAdapter`] wrapper that still exercises AST/contract validation when `tsc`/`tsgo`
/// binaries are absent from the sandboxed test `PATH`.
struct TestTsAdapter(TsAdapter);

sace_engine::delegate_language_adapter! {
    impl LanguageAdapter for TestTsAdapter => |this| &this.0;

    fn validate_scoped(
        &self,
        snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        self.validate_scoped_with_hints(snapshot, to_check, ValidationHints::default())
    }

    fn validate_scoped_with_hints(
        &self,
        snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
        hints: ValidationHints,
    ) -> Result<(), Vec<Diagnostic>> {
        match self.0.validate_scoped_with_hints(snapshot, to_check, hints) {
            Ok(()) => Ok(()),
            Err(diags)
                if diags
                    .iter()
                    .all(|d| d.message.contains("none of tsgo, tsc is installed")) =>
            {
                for sid in to_check {
                    if let Some(sv) = snapshot.symbols.get(sid).filter(|s| s.alive)
                        && let Err(err) = self.0.analyze_symbol_with_doc(snapshot, sv)
                    {
                        return Err(vec![Diagnostic {
                            symbol_id: sid.clone(),
                            line: 1,
                            message: err,
                            suggestion: None,
                        }]);
                    }
                }
                Ok(())
            }
            Err(diags) => Err(diags),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct NormalizedSymbol {
    path: String,
    display_name: String,
    kind: String,
    namespace: String,
    parent_name: Option<String>,
    body: String,
    contract: String,
}

fn write_files(root: &Path, files: &[(&str, &str)]) {
    for (rel, content) in files {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }
}

fn run_sgp(
    server: &mut SgpServer,
    store: &mut dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    pipeline: &Value,
) -> ToolResponse {
    sgp::run(pipeline, |tool, params| {
        server.handle(
            store,
            adapter,
            &ToolRequest {
                session_id: "rename-metamorphic".into(),
                tool: tool.into(),
                params,
            },
        )
    })
}

fn seed_snapshot(snap: Snapshot) -> MemoryStore {
    let (store, _) = MemoryStore::init_with_root(snap, "main");
    store
}

fn head_snapshot(store: &MemoryStore) -> Snapshot {
    let cid = store.get_ref("main").unwrap();
    let commit = store.get_commit(&cid).unwrap();
    store.get_snapshot(&commit.snapshot_id).unwrap()
}

fn normalize_graph(snap: &Snapshot) -> BTreeSet<NormalizedSymbol> {
    snap.live_symbols()
        .map(|(_, sv)| {
            let path = snap
                .containers
                .get(&sv.container_id)
                .map_or_else(String::new, |c| c.path_meta.clone());
            let parent_name = sv
                .parent_id
                .as_ref()
                .and_then(|pid| snap.symbols.get(pid))
                .map(|p| p.display_name.clone());
            NormalizedSymbol {
                path,
                display_name: sv.display_name.clone(),
                kind: sv.kind.clone(),
                namespace: sv.namespace.clone(),
                parent_name,
                body: sv.body.clone(),
                contract: sv.contract.surface.clone(),
            }
        })
        .collect()
}

fn search_names(
    server: &mut SgpServer,
    store: &mut dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    query: &str,
    mode: &str,
) -> BTreeSet<(String, String)> {
    let resp = run_sgp(
        server,
        store,
        adapter,
        &json!({
            "steps": [{ "op": "search", "query": query, "mode": mode }]
        }),
    );
    assert!(resp.ok, "search `{query}` ({mode}) failed: {resp:#?}");
    resp.result["steps"][0]["result"]["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            (
                m["path"].as_str().unwrap_or_default().to_owned(),
                m["name"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

fn export_containers_to(
    snap: &Snapshot,
    adapter: &dyn LanguageAdapter,
    out_dir: &Path,
    paths: &[&str],
) {
    let by_path: BTreeMap<&str, &str> = snap
        .containers
        .values()
        .map(|c| (c.path_meta.as_str(), c.container_id.as_str()))
        .collect();
    for rel in paths {
        let cid = by_path[rel];
        let projected = adapter.project_container(snap, &cid.to_owned()).unwrap();
        let text = &projected.files[*rel];
        let target = out_dir.join(rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(target, text).unwrap();
    }
}

fn assert_staged_ts_search_results(steps: &[Value]) {
    let extract_names = |idx: usize| -> BTreeSet<String> {
        steps[idx]["result"]["matches"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["name"].as_str().unwrap().to_owned())
            .collect()
    };
    for (mode, idx) in [("exact", 1), ("semantic", 3), ("hybrid", 5)] {
        let new_hits = extract_names(idx);
        assert!(
            new_hits.contains("NoOpOrderReleaseUsageRefresh"),
            "staged {mode} search missed renamed class: {new_hits:?}"
        );
        assert!(
            new_hits.contains("NoOpOrderReleaseUsageRefresh.refreshOrders"),
            "staged {mode} search missed renamed child method: {new_hits:?}"
        );
        assert!(
            new_hits.contains("NoOpOrderReleaseUsageRefresh.describe"),
            "staged {mode} search missed renamed caller child method: {new_hits:?}"
        );
    }
    assert!(
        extract_names(2).is_empty(),
        "staged exact search for old name must return 0 hits"
    );
    for (mode, idx) in [("semantic", 4), ("hybrid", 6)] {
        let old_hits = extract_names(idx);
        assert!(
            old_hits
                .iter()
                .all(|n| n != "NoOpReleaseUsageRefresh"
                    && !n.starts_with("NoOpReleaseUsageRefresh.")),
            "staged {mode} search leaked stale unrenamed entries: {old_hits:?}"
        );
    }
}

#[test]
fn ts_class_rename_updates_child_methods_staged_search_and_matches_fresh_import() {
    let tmp = sace_host::ScratchDir::new("sace-rename-meta-ts").unwrap();
    let src_root = tmp.path().join("src_repo");
    let fresh_root = tmp.path().join("fresh_repo");
    let tsconfig = "{\"compilerOptions\":{\"target\":\"ES2022\",\"module\":\"NodeNext\",\"moduleResolution\":\"NodeNext\",\"strict\":true}}\n";
    let files = [
        ("tsconfig.json", tsconfig),
        (
            "src/refresh.ts",
            "\
export class NoOpReleaseUsageRefresh {
  async refreshOrders(): Promise<void> {}

  describe(): string {
    return NoOpReleaseUsageRefresh.name;
  }
}
",
        ),
        (
            "src/index.ts",
            "export { NoOpReleaseUsageRefresh } from \"./refresh.js\";\n",
        ),
        (
            "src/consumer.ts",
            "\
import { NoOpReleaseUsageRefresh } from \"./index.js\";

export async function runRefresh(): Promise<string> {
  const service = new NoOpReleaseUsageRefresh();
  await service.refreshOrders();
  return service.describe();
}
",
        ),
    ];
    write_files(&src_root, &files);

    let tracked = [
        "src/refresh.ts".to_owned(),
        "src/index.ts".to_owned(),
        "src/consumer.ts".to_owned(),
    ];
    let adapter = TestTsAdapter(TsAdapter::with_repo_root(src_root.clone()));
    let initial = adapter
        .import_files(src_root.to_str().unwrap(), &tracked)
        .unwrap();
    let mut store = seed_snapshot(initial);
    let mut server = SgpServer::new(3, 20).with_repo_root(&src_root);

    let resp = run_sgp(
        &mut server,
        &mut store,
        &adapter,
        &json!({
            "steps": [
                {
                    "op": "rename",
                    "target": "src/refresh.ts::NoOpReleaseUsageRefresh",
                    "new_name": "NoOpOrderReleaseUsageRefresh"
                },
                { "op": "search", "query": "NoOpOrderReleaseUsageRefresh", "mode": "exact" },
                { "op": "search", "query": "NoOpReleaseUsageRefresh", "mode": "exact" },
                { "op": "search", "query": "NoOpOrderReleaseUsageRefresh", "mode": "semantic" },
                { "op": "search", "query": "NoOpReleaseUsageRefresh", "mode": "semantic" },
                { "op": "search", "query": "NoOpOrderReleaseUsageRefresh", "mode": "hybrid" },
                { "op": "search", "query": "NoOpReleaseUsageRefresh", "mode": "hybrid" },
                { "op": "read", "target": "src/refresh.ts::NoOpOrderReleaseUsageRefresh.refreshOrders" },
                { "op": "read", "target": "src/refresh.ts::NoOpOrderReleaseUsageRefresh.describe" },
                { "op": "commit", "message": "rename NoOpReleaseUsageRefresh -> NoOpOrderReleaseUsageRefresh" }
            ]
        }),
    );
    assert!(resp.ok, "TS rename pipeline failed: {resp:#?}");

    let steps = resp.result["steps"].as_array().unwrap();
    assert_staged_ts_search_results(steps);
    let child_sym = &steps[7]["result"]["symbols"][0]["symbol"];
    assert_eq!(
        child_sym["display_name"],
        "NoOpOrderReleaseUsageRefresh.refreshOrders"
    );
    let caller_child_sym = &steps[8]["result"]["symbols"][0]["symbol"];
    assert_eq!(
        caller_child_sym["display_name"],
        "NoOpOrderReleaseUsageRefresh.describe"
    );
    assert!(
        caller_child_sym["body"]
            .as_str()
            .unwrap()
            .contains("NoOpOrderReleaseUsageRefresh.name")
    );

    let mutated_snap = head_snapshot(&store);
    write_files(&fresh_root, &[files[0]]);
    export_containers_to(
        &mutated_snap,
        &adapter,
        &fresh_root,
        &["src/refresh.ts", "src/index.ts", "src/consumer.ts"],
    );

    let fresh_adapter = TestTsAdapter(TsAdapter::with_repo_root(fresh_root.clone()));
    let fresh_snap = fresh_adapter
        .import_files(fresh_root.to_str().unwrap(), &tracked)
        .unwrap();

    assert_eq!(
        normalize_graph(&mutated_snap),
        normalize_graph(&fresh_snap),
        "mutated TS graph must match a fresh import from scratch"
    );

    let mut fresh_store = seed_snapshot(fresh_snap);
    let mut fresh_server = SgpServer::new(3, 20).with_repo_root(&fresh_root);
    for mode in ["exact", "semantic", "hybrid"] {
        assert_eq!(
            search_names(
                &mut server,
                &mut store,
                &adapter,
                "NoOpOrderReleaseUsageRefresh",
                mode
            ),
            search_names(
                &mut fresh_server,
                &mut fresh_store,
                &fresh_adapter,
                "NoOpOrderReleaseUsageRefresh",
                mode
            ),
            "post-commit {mode} search diverged from fresh import"
        );
        assert!(
            search_names(
                &mut server,
                &mut store,
                &adapter,
                "NoOpReleaseUsageRefresh",
                mode
            )
            .iter()
            .all(|(_, n)| n != "NoOpReleaseUsageRefresh"
                && !n.starts_with("NoOpReleaseUsageRefresh.")),
            "post-commit {mode} search still returned stale old name"
        );
    }
}

#[test]
fn rust_struct_rename_reconciles_impl_name_and_matches_fresh_import() {
    let tmp = sace_host::ScratchDir::new("sace-rename-meta-rs").unwrap();
    let src_root = tmp.path().join("src_crate");
    let fresh_root = tmp.path().join("fresh_crate");
    let manifest =
        "[package]\nname = \"rename_meta_rs\"\nversion = \"0.1.0\"\nedition = \"2024\"\n";
    write_files(
        &src_root,
        &[
            ("Cargo.toml", manifest),
            ("src/lib.rs", "pub mod model;\npub mod service;\n"),
            (
                "src/model.rs",
                "\
pub struct OrderState {
    pub count: usize,
}

impl OrderState {
    pub fn total(&self) -> usize {
        self.count
    }
}
",
            ),
            (
                "src/service.rs",
                "\
use crate::model::OrderState;

pub fn read_total(state: &OrderState) -> usize {
    state.total()
}
",
            ),
        ],
    );

    let tracked = [
        "src/lib.rs".to_owned(),
        "src/model.rs".to_owned(),
        "src/service.rs".to_owned(),
    ];
    let adapter = RustAdapter::new(
        Some(&src_root),
        Some(tmp.path().join("rs-scratch-1")),
        Some(tmp.path().join("rs-target-1")),
    );
    let initial = adapter
        .import_files(src_root.to_str().unwrap(), &tracked)
        .unwrap();
    let mut store = seed_snapshot(initial);
    let mut server = SgpServer::new(3, 20).with_repo_root(&src_root);

    let resp = run_sgp(
        &mut server,
        &mut store,
        &adapter,
        &json!({
            "steps": [
                { "op": "rename", "target": "src/model.rs::OrderState", "new_name": "OrderLedgerState" },
                { "op": "search", "query": "OrderLedgerState", "mode": "exact" },
                { "op": "search", "query": "OrderState", "mode": "exact" },
                { "op": "read", "target": "src/model.rs::impl_OrderLedgerState::total" },
                { "op": "commit", "message": "rename OrderState -> OrderLedgerState" }
            ]
        }),
    );
    assert!(resp.ok, "Rust rename pipeline failed: {resp:#?}");

    let steps = resp.result["steps"].as_array().unwrap();
    let new_hits: BTreeSet<String> = steps[1]["result"]["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["name"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        new_hits,
        BTreeSet::from(["OrderLedgerState".into(), "impl_OrderLedgerState".into()]),
        "staged search must reflect both renamed struct and reconciled impl: {new_hits:?}"
    );
    assert!(
        steps[2]["result"]["matches"].as_array().unwrap().is_empty(),
        "staged search must not return stale OrderState entries: {steps:#?}"
    );
    assert_eq!(
        steps[3]["result"]["symbols"][0]["symbol"]["display_name"],
        "total"
    );

    let mutated_snap = head_snapshot(&store);
    write_files(&fresh_root, &[("Cargo.toml", manifest)]);
    export_containers_to(
        &mutated_snap,
        &adapter,
        &fresh_root,
        &["src/lib.rs", "src/model.rs", "src/service.rs"],
    );

    let fresh_adapter = RustAdapter::new(
        Some(&fresh_root),
        Some(tmp.path().join("rs-scratch-2")),
        Some(tmp.path().join("rs-target-2")),
    );
    let fresh_snap = fresh_adapter
        .import_files(fresh_root.to_str().unwrap(), &tracked)
        .unwrap();

    assert_eq!(
        normalize_graph(&mutated_snap),
        normalize_graph(&fresh_snap),
        "mutated Rust graph must match a fresh import from scratch"
    );
}
