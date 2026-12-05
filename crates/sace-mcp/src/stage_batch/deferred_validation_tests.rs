//! #296: every multi-step staging tool (`write_file`, `stage_batch`, `rename_symbol`) stages
//! inside ONE deferred unit: no per-step (compiler-backed) check, the repository policy
//! admits the finished write set once, and the tx is validated at most once.

use crate::{McpServer, ToolRequest, ToolResponse};
use sace_adapter_text::TextAdapter;
use sace_engine::{CompatClass, LanguageAdapter, MemoryStore, SoundnessMode, ValidationHints};
use sace_model::{
    CallerPolicyScope, Container, ContainerId, Contract, DependencyEdge, Diagnostic, EdgeKind,
    ProjectedContainer, Snapshot, SymbolId, SymbolVersion,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};

/// Counts every scoped check its inner adapter is asked for.
struct Counting {
    inner: Box<dyn LanguageAdapter>,
    checks: AtomicUsize,
}

sace_engine::delegate_language_adapter! {
    impl LanguageAdapter for Counting => |this| this.inner;
    fn validate_scoped(
        &self,
        overlay_snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        self.checks.fetch_add(1, Ordering::SeqCst);
        self.inner.validate_scoped(overlay_snapshot, to_check)
    }
    fn validate_scoped_with_hints(
        &self,
        overlay_snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
        hints: ValidationHints,
    ) -> Result<(), Vec<Diagnostic>> {
        self.checks.fetch_add(1, Ordering::SeqCst);
        self.inner
            .validate_scoped_with_hints(overlay_snapshot, to_check, hints)
    }
}

impl Counting {
    fn new(inner: impl LanguageAdapter + 'static) -> Self {
        Self {
            inner: Box::new(inner),
            checks: AtomicUsize::new(0),
        }
    }

    fn checks(&self) -> usize {
        self.checks.load(Ordering::SeqCst)
    }
}

/// Body-agnostic adapter whose `refs` are the stored ones (default `analyze_symbol`).
struct Mock;

impl LanguageAdapter for Mock {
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
    fn classify_compat(&self, _old: &Contract, _new: &Contract) -> CompatClass {
        CompatClass::Compatible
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
    fn project_container(
        &self,
        _snapshot: &Snapshot,
        _container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        Err("projection not needed".into())
    }
}

fn call(
    server: &mut McpServer,
    store: &mut MemoryStore,
    adapter: &Counting,
    tool: &str,
    params: Value,
) -> ToolResponse {
    let req = ToolRequest {
        session_id: "s".into(),
        tool: tool.into(),
        params,
    };
    server.handle(store, adapter, &req)
}

fn begin(server: &mut McpServer, store: &mut MemoryStore, adapter: &Counting) -> u64 {
    let begun = call(server, store, adapter, "begin_tx", json!({}));
    begun.result["tx_id"].as_u64().unwrap_or_default()
}

fn staged(server: &McpServer, tx_id: u64) -> BTreeMap<SymbolId, SymbolVersion> {
    server
        .commit_engine()
        .active_tx(tx_id)
        .map(|tx| tx.writes.clone())
        .unwrap_or_default()
}

/// Callers may write everything but `protected/**`.
fn deny_protected() -> CallerPolicyScope {
    CallerPolicyScope {
        agent_id: "test-actor".into(),
        allow_paths: vec!["**".into()],
        deny_paths: vec!["protected/**".into()],
        ..CallerPolicyScope::default()
    }
}

/// `main` of plain-text files `src/{a,b,c}.txt` and `protected/rules.txt`.
fn text_repo() -> MemoryStore {
    let mut containers = BTreeMap::new();
    let mut symbols = BTreeMap::new();
    for (path, slug) in [
        ("src/a.txt", "a"),
        ("src/b.txt", "b"),
        ("src/c.txt", "c"),
        ("protected/rules.txt", "protected"),
    ] {
        let (container, members) = TextAdapter::build_file(path, "text\n", slug);
        containers.insert(container.container_id.clone(), container);
        symbols.extend(members.into_iter().map(|sv| (sv.symbol_id.clone(), sv)));
    }
    MemoryStore::init_with_root(Snapshot::from_maps(symbols, containers), "main").0
}

#[test]
fn write_file_validates_at_most_once_and_checks_policy_once() {
    let mut store = text_repo();
    let mut server = McpServer::new(2, 10);
    let adapter = Counting::new(TextAdapter::new());
    let tx = begin(&mut server, &mut store, &adapter);
    let plain = call(
        &mut server,
        &mut store,
        &adapter,
        "write_file",
        json!({"tx_id": tx, "path": "notes/a.txt", "content": "one\ntwo\n"}),
    );
    assert!(plain.ok, "{}", plain.result);
    assert_eq!(plain.result["validated"], false);
    assert_eq!(adapter.checks(), 0, "no per-step check");
    let validated = call(
        &mut server,
        &mut store,
        &adapter,
        "write_file",
        json!({"tx_id": tx, "path": "src/a.txt", "content": "new\n", "overwrite": true, "validate": true}),
    );
    assert!(validated.ok, "{}", validated.result);
    assert_eq!(validated.result["validated"], true);
    assert_eq!(validated.result["advisory_diagnostics"], json!([]));
    assert_eq!(adapter.checks(), 1, "the finished file is checked once");

    // A denial only the staged write set reveals (an overwrite of a protected file) rolls
    // the whole call back before any check runs.
    server.set_caller_policy_scope(deny_protected());
    let before = staged(&server, tx);
    let denied = call(
        &mut server,
        &mut store,
        &adapter,
        "write_file",
        json!({"tx_id": tx, "path": "protected/rules.txt", "content": "edited\n", "overwrite": true, "validate": true}),
    );
    assert!(!denied.ok, "{}", denied.result);
    assert_eq!(denied.result["code"], "policy_denied", "{}", denied.result);
    assert_eq!(denied.result["policy_violation"]["code"], "path_denied");
    assert_eq!(adapter.checks(), 1, "denied before any check");
    assert_eq!(staged(&server, tx), before, "the tx is exactly as before");
}

#[test]
fn stage_batch_validates_once_and_attributes_a_policy_denial() {
    let mut store = text_repo();
    let mut server = McpServer::new(2, 10);
    let adapter = Counting::new(TextAdapter::new());
    let tx = begin(&mut server, &mut store, &adapter);
    let ops: Vec<Value> = ["sym_txt_a", "sym_txt_b", "sym_txt_c"]
        .iter()
        .map(|sid| json!({"op": "write_symbol", "symbol_id": sid, "body": "edited\n"}))
        .collect();
    let batch = call(
        &mut server,
        &mut store,
        &adapter,
        "stage_batch",
        json!({"tx_id": tx, "ops": ops}),
    );
    assert!(batch.ok, "{}", batch.result);
    assert_eq!(batch.result["op_count"], 3);
    assert_eq!(
        adapter.checks(),
        1,
        "one check for the whole batch, not one per op"
    );

    server.set_caller_policy_scope(deny_protected());
    let before = staged(&server, tx);
    let denied = call(
        &mut server,
        &mut store,
        &adapter,
        "stage_batch",
        json!({"tx_id": tx, "ops": [
            {"op": "write_symbol", "symbol_id": "sym_txt_a", "body": "again\n"},
            {"op": "write_symbol", "symbol_id": "sym_txt_protected", "body": "edited\n"},
            {"op": "write_symbol", "symbol_id": "sym_txt_b", "body": "again\n"},
        ]}),
    );
    assert!(!denied.ok, "{}", denied.result);
    assert_eq!(denied.result["op_index"], 1, "{}", denied.result);
    assert_eq!(
        denied.result["op_error"]["policy_violation"]["code"],
        "path_denied"
    );
    assert_eq!(
        denied.result["policy_violation"]["symbol_id"],
        "sym_txt_protected"
    );
    assert_eq!(denied.result["tx_alive"], true);
    assert_eq!(adapter.checks(), 1, "denied before any check");
    assert_eq!(staged(&server, tx), before, "all ops rolled back");
}

fn mock_symbol(id: &str, name: &str, body: &str, calls: &[&str], rank: u64) -> SymbolVersion {
    let mut sv = SymbolVersion {
        symbol_id: id.into(),
        alive: true,
        language: "mock".into(),
        kind: "function".into(),
        display_name: name.into(),
        namespace: "value".into(),
        container_id: "ctr_m".into(),
        parent_id: None,
        visibility: "exported".into(),
        body: body.into(),
        doc: String::new(),
        contract: Contract::new("mock", format!("fn {name}()")),
        refs: calls
            .iter()
            .map(|to| DependencyEdge {
                to: (*to).into(),
                kind: EdgeKind::Calls,
            })
            .collect(),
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

/// `main` holds `ctr_m` at `path` with `a` and its two callers `b` and `c`.
fn mock_repo(path: &str) -> MemoryStore {
    let mut ctr = Container::new("ctr_m", "mock", "module", path, false);
    ctr.members = vec!["m::a".into(), "m::b".into(), "m::c".into()];
    ctr.rehash();
    let symbols = [
        mock_symbol("m::a", "a", "fn a() {}", &[], 0),
        mock_symbol("m::b", "b", "fn b() { a() }", &["m::a"], 1),
        mock_symbol("m::c", "c", "fn c() { a(); a() }", &["m::a"], 2),
    ];
    let snap = Snapshot::from_maps(
        symbols
            .into_iter()
            .map(|sv| (sv.symbol_id.clone(), sv))
            .collect(),
        BTreeMap::from([("ctr_m".into(), ctr)]),
    );
    MemoryStore::init_with_root(snap, "main").0
}

#[test]
fn rename_symbol_validates_once_for_the_definition_and_every_caller() {
    let mut store = mock_repo("src/m.mock");
    let mut server = McpServer::new(2, 10);
    let adapter = Counting::new(Mock);
    let tx = begin(&mut server, &mut store, &adapter);
    let renamed = call(
        &mut server,
        &mut store,
        &adapter,
        "rename_symbol",
        json!({"tx_id": tx, "symbol_id": "m::a", "new_name": "z", "update_references": true}),
    );
    assert!(renamed.ok, "{}", renamed.result);
    assert_eq!(
        renamed.result["updated_callers"].as_array().map(Vec::len),
        Some(2)
    );
    assert_eq!(renamed.result["advisory_diagnostics"], json!([]));
    assert_eq!(renamed.result["intermediate_step_diagnostics"], 0);
    assert_eq!(adapter.checks(), 1, "three staged symbols, one check");
    let writes = staged(&server, tx);
    assert_eq!(writes["m::a"].display_name, "z");
    assert_eq!(writes["m::c"].body, "fn c() { z(); z() }");
}

#[test]
fn rename_symbol_policy_denial_rolls_back_before_any_check() {
    let mut store = mock_repo("protected/m.mock");
    let mut server = McpServer::new(2, 10);
    let adapter = Counting::new(Mock);
    let tx = begin(&mut server, &mut store, &adapter);
    server.set_caller_policy_scope(deny_protected());
    let denied = call(
        &mut server,
        &mut store,
        &adapter,
        "rename_symbol",
        json!({"tx_id": tx, "symbol_id": "m::a", "new_name": "z", "update_references": true}),
    );
    assert!(!denied.ok, "{}", denied.result);
    assert_eq!(denied.result["policy_violation"]["code"], "path_denied");
    assert_eq!(adapter.checks(), 0, "denied before any check");
    assert!(staged(&server, tx).is_empty(), "nothing stays staged");
}
