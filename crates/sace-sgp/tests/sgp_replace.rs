//! End-to-end integration tests for `replace_in_graph` and SGP `op: "replace"` (#353).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration test helpers abort on setup failure by design"
)]

use sace_engine::{CompatClass, LanguageAdapter, MemoryStore, ObjectStore, SoundnessMode};
use sace_model::{
    Container, ContainerId, Contract, Diagnostic, ProjectedContainer, Snapshot, SymbolId,
    SymbolVersion,
};
use sace_sgp::tool_registry::SgpTool;
use sace_sgp::{SgpServer, ToolRequest};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

struct ToyAdapter {
    validations: Arc<AtomicUsize>,
}

impl LanguageAdapter for ToyAdapter {
    fn language(&self) -> &'static str {
        "toy"
    }

    fn soundness_mode(&self) -> SoundnessMode {
        SoundnessMode::StaticSound
    }

    fn compute_derived_writes(
        &self,
        _: &Snapshot,
        _: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        BTreeMap::new()
    }

    fn classify_compat(&self, a: &Contract, b: &Contract) -> CompatClass {
        if a == b {
            CompatClass::Identical
        } else {
            CompatClass::Compatible
        }
    }

    fn impacted(&self, _: &Snapshot, _: &SymbolId) -> BTreeSet<SymbolId> {
        BTreeSet::new()
    }

    fn validate_scoped(&self, _: &Snapshot, _: &BTreeSet<SymbolId>) -> Result<(), Vec<Diagnostic>> {
        self.validations.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn project_container(
        &self,
        snapshot: &Snapshot,
        cid: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        let ctr = snapshot.containers.get(cid).ok_or("missing container")?;
        let mut text = String::new();
        for sv in snapshot
            .symbols
            .values()
            .filter(|s| s.alive && &s.container_id == cid)
        {
            text.push_str(&sv.body);
            text.push('\n');
        }
        Ok(ProjectedContainer {
            files: BTreeMap::from([(ctr.path_meta.clone(), text)]),
            maps: BTreeMap::new(),
        })
    }
}

struct Harness {
    store: MemoryStore,
    adapter: ToyAdapter,
    server: SgpServer,
    validations: Arc<AtomicUsize>,
}

impl Harness {
    fn with_max_staged(max_staged_per_tx: usize) -> Self {
        let specs = [
            (
                "ctr_src_api",
                "src/api.toy",
                vec![
                    ("sym_lower", "fn legacy_call() { legacy }"),
                    ("sym_upper", "const LEGACY_MAX = LEGACY;"),
                    ("sym_pascal", "struct LegacyClient { field: LegacyConfig }"),
                    (
                        "sym_camel",
                        "fn make() { let legacyPort = oldWidget; let x = OldWidget; }",
                    ),
                ],
            ),
            (
                "ctr_src_gen",
                "src/generated/out.toy",
                vec![("sym_gen", "const LEGACY_GEN = legacy;")],
            ),
            (
                "ctr_docs_guide",
                "docs/guide.toy",
                vec![("sym_doc", "use legacy-mode and Legacy and LEGACY")],
            ),
        ];

        let mut containers = BTreeMap::new();
        let mut symbols = BTreeMap::new();
        for (cid, path, members) in specs {
            let mut ctr = Container::new(cid, "toy", "module", path, false);
            for (rank, (sid, body)) in members.into_iter().enumerate() {
                let mut sv = SymbolVersion {
                    symbol_id: sid.into(),
                    alive: true,
                    language: "toy".into(),
                    kind: "function".into(),
                    display_name: sid.into(),
                    namespace: "value".into(),
                    container_id: cid.into(),
                    parent_id: None,
                    visibility: "pub".into(),
                    body: body.into(),
                    doc: String::new(),
                    contract: Contract::new("toy", format!("fn {sid}()")),
                    refs: BTreeSet::new(),
                    order_rank: rank as u64,
                    body_hash: String::new(),
                    version_hash: String::new(),
                    body_commit: String::new(),
                    meta_commit: String::new(),
                    last_commit: String::new(),
                    sym_ver: 0,
                    source_line: None,
                };
                sv.rehash();
                ctr.members.push(sid.into());
                symbols.insert(sid.into(), sv);
            }
            ctr.rehash();
            containers.insert(cid.into(), ctr);
        }
        let snap = Snapshot::from_maps(symbols, containers);
        let store = MemoryStore::init_with_root(snap, "main").0;

        let validations = Arc::new(AtomicUsize::new(0));
        let mut server = SgpServer::with_limits(4, 32, 16, max_staged_per_tx);
        if max_staged_per_tx == 512 {
            server = SgpServer::new(4, 32);
        }
        Self {
            store,
            adapter: ToyAdapter {
                validations: Arc::clone(&validations),
            },
            server,
            validations,
        }
    }

    fn new() -> Self {
        Self::with_max_staged(512)
    }

    fn call(&mut self, tool: &str, params: Value) -> (bool, Value) {
        let resp = self.server.handle(
            &mut self.store,
            &self.adapter,
            &ToolRequest {
                session_id: "test-agent".into(),
                tool: tool.into(),
                params,
            },
        );
        (resp.ok, resp.result)
    }

    fn ok(&mut self, tool: &str, params: Value) -> Value {
        let (ok, result) = self.call(tool, params);
        assert!(ok, "{tool} failed: {result}");
        result
    }

    fn head_snapshot(&self) -> Snapshot {
        let cid = self.store.get_ref("main").unwrap();
        let commit = self.store.get_commit(&cid).unwrap();
        self.store.get_snapshot(&commit.snapshot_id).unwrap()
    }
}

#[test]
fn exact_mode_only_replaces_matching_case_and_commits_cleanly() {
    let mut h = Harness::new();
    let res = h.ok(
        "sgp",
        json!({
            "steps": [
                { "op": "replace", "from": "legacy", "to": "modern" },
                { "op": "commit", "message": "exact replace" }
            ]
        }),
    );
    let step = &res["steps"][0]["result"];
    assert_eq!(step["staged"], json!(true));
    assert_eq!(step["matched_files"], json!(3));
    assert_eq!(step["staged_symbols"], json!(4));
    assert_eq!(step["replacements"], json!(5));
    assert!(res["steps"][1]["result"]["commit_id"].is_string());

    let snap = h.head_snapshot();
    assert_eq!(
        snap.symbols["sym_lower"].body,
        "fn modern_call() { modern }"
    );
    assert_eq!(snap.symbols["sym_upper"].body, "const LEGACY_MAX = LEGACY;");
    assert_eq!(
        snap.symbols["sym_pascal"].body,
        "struct LegacyClient { field: LegacyConfig }"
    );
    assert_eq!(
        snap.symbols["sym_camel"].body,
        "fn make() { let modernPort = oldWidget; let x = OldWidget; }"
    );
    assert_eq!(
        snap.symbols["sym_doc"].body,
        "use modern-mode and Legacy and LEGACY"
    );
}

#[test]
fn preserve_case_handles_lower_upper_pascal_camel_snake_and_kebab() {
    let mut h = Harness::new();
    let res = h.ok(
        "sgp",
        json!({
            "steps": [
                {
                    "op": "replace",
                    "from": "legacy",
                    "to": "modern",
                    "preserve_case": true
                },
                {
                    "op": "replace",
                    "from": "oldWidget",
                    "to": "newGadget",
                    "preserve_case": true
                },
                { "op": "commit", "message": "case-preserving replace" }
            ]
        }),
    );
    assert_eq!(res["steps"][0]["result"]["staged_symbols"], json!(6));
    assert_eq!(res["steps"][0]["result"]["replacements"], json!(12));
    assert_eq!(res["steps"][1]["result"]["staged_symbols"], json!(1));
    assert_eq!(res["steps"][1]["result"]["replacements"], json!(2));

    let snap = h.head_snapshot();
    assert_eq!(
        snap.symbols["sym_lower"].body,
        "fn modern_call() { modern }"
    );
    assert_eq!(snap.symbols["sym_upper"].body, "const MODERN_MAX = MODERN;");
    assert_eq!(
        snap.symbols["sym_pascal"].body,
        "struct ModernClient { field: ModernConfig }"
    );
    assert_eq!(
        snap.symbols["sym_camel"].body,
        "fn make() { let modernPort = newGadget; let x = NewGadget; }"
    );
    assert_eq!(snap.symbols["sym_gen"].body, "const MODERN_GEN = modern;");
    assert_eq!(
        snap.symbols["sym_doc"].body,
        "use modern-mode and Modern and MODERN"
    );
}

#[test]
fn prefix_exclude_and_limit_scope_replacements_deterministically() {
    let mut h = Harness::new();
    let res = h.ok(
        "sgp",
        json!({
            "steps": [
                {
                    "op": "replace",
                    "from": "legacy",
                    "to": "modern",
                    "preserve_case": true,
                    "prefix": "src/",
                    "exclude": ["**/generated/**"],
                    "limit": 2
                },
                { "op": "commit", "message": "scoped limited replace" }
            ]
        }),
    );
    let step = &res["steps"][0]["result"];
    assert_eq!(step["staged"], json!(true));
    assert_eq!(step["matched_files"], json!(1));
    assert_eq!(step["staged_symbols"], json!(2));
    assert_eq!(step["total_matched_symbols"], json!(4));
    assert_eq!(step["total_matched_files"], json!(1));
    assert_eq!(step["truncated"], json!(true));

    let snap = h.head_snapshot();
    assert_eq!(
        snap.symbols["sym_lower"].body,
        "fn modern_call() { modern }"
    );
    assert_eq!(snap.symbols["sym_upper"].body, "const MODERN_MAX = MODERN;");
    // Untouched: past limit, excluded, or outside prefix.
    assert_eq!(
        snap.symbols["sym_pascal"].body,
        "struct LegacyClient { field: LegacyConfig }"
    );
    assert_eq!(snap.symbols["sym_gen"].body, "const LEGACY_GEN = legacy;");
    assert_eq!(
        snap.symbols["sym_doc"].body,
        "use legacy-mode and Legacy and LEGACY"
    );
}

#[test]
fn dry_run_stages_nothing_and_previews_handles_without_opening_tx() {
    let mut h = Harness::new();
    let preview = h.ok(
        "sgp",
        json!({
            "steps": [{
                "op": "replace",
                "from": "legacy",
                "to": "modern",
                "preserve_case": true,
                "dry_run": true
            }]
        }),
    );
    assert_eq!(preview["tx_alive"], json!(false));
    let step = &preview["steps"][0]["result"];
    assert_eq!(step["dry_run"], json!(true));
    assert_eq!(step["staged"], json!(false));
    assert_eq!(step["staged_symbols"], json!(0));
    assert_eq!(step["matched_files"], json!(3));
    assert_eq!(step["matched_symbols"], json!(6));
    assert_eq!(step["replacements"], json!(12));
    assert!(
        step["matches"][0]["handle"]
            .as_str()
            .is_some_and(|handle| handle.starts_with("@s"))
    );

    // Dry run inside an active tx still stages zero writes and keeps the tx clean.
    let tx = h.ok("begin_tx", json!({}))["tx_id"].as_u64().unwrap();
    let in_tx = h.ok(
        "replace_in_graph",
        json!({
            "tx_id": tx,
            "from": "legacy",
            "to": "modern",
            "preserve_case": true,
            "dry_run": true
        }),
    );
    assert_eq!(in_tx["staged"], json!(false));
    assert_eq!(in_tx["staged_symbols"], json!(0));
    assert!(
        h.server
            .commit_engine()
            .active_tx(tx)
            .unwrap()
            .writes
            .is_empty(),
        "dry run must stage zero writes"
    );
    assert_eq!(h.validations.load(Ordering::SeqCst), 0);
}

#[test]
fn replace_rolls_back_atomically_on_stage_limit_and_validates_inputs() {
    let mut h = Harness::with_max_staged(2);
    let tx = h.ok("begin_tx", json!({}))["tx_id"].as_u64().unwrap();
    let (ok, err) = h.call(
        "replace_in_graph",
        json!({
            "tx_id": tx,
            "from": "legacy",
            "to": "modern",
            "preserve_case": true
        }),
    );
    assert!(!ok, "exceeding max_staged_per_tx must fail: {err}");
    assert!(err["error"].as_str().unwrap().contains("rolled back"));
    assert!(
        h.server
            .commit_engine()
            .active_tx(tx)
            .unwrap()
            .writes
            .is_empty(),
        "failed replace must roll back all prior staged writes"
    );

    let (ok_empty, _) = h.call(
        "replace_in_graph",
        json!({ "tx_id": tx, "from": "", "to": "x" }),
    );
    assert!(!ok_empty);

    let (ok_no_tx, _) = h.call(
        "replace_in_graph",
        json!({ "from": "legacy", "to": "modern" }),
    );
    assert!(!ok_no_tx);

    let (ok_zero_limit, _) = h.call(
        "replace_in_graph",
        json!({ "tx_id": tx, "from": "legacy", "to": "modern", "limit": 0 }),
    );
    assert!(!ok_zero_limit);

    assert!(SgpTool::from_name("replace_in_graph").is_some());
    let schemas = SgpServer::tool_schemas();
    assert!(
        schemas
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == "replace_in_graph")
    );
}
