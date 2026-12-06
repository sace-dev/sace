//! Issue #39 end to end: the downward unresolved-edge ratchet on both commit paths
//! (`MemoryStore` full-snapshot, `SqliteStore` delta), `graph_health` / `list_unresolved`,
//! observed-runtime and directive-declared callers in `callers` and `find_impacted_tests`, and
//! `run_tests(record_runtime_edges: true)` harvesting a dynamic `getattr` call through the real
//! Python adapter.

use proptest::prelude::*;
use sace_adapter_stdio::StdioAdapter;
use sace_engine::graph_audit::counted_unresolved;
use sace_engine::{
    CompatClass, LanguageAdapter, MemoryStore, ObjectStore, SoundnessMode, UnresolvedRatchet,
};
use sace_model::{
    Container, ContainerId, Contract, DependencyEdge, Diagnostic, EdgeKind, ProjectedContainer,
    RuntimeEdge, Snapshot, SymbolId, SymbolMapEntry, SymbolVersion,
};
use sace_sgp::{SgpServer, ToolRequest};
use sace_store_sqlite::SqliteStore;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

/// Toy language: `call(x)` binds to the live symbol named `x` (else `Unresolved x`), `ext(x)`
/// is always `Unresolved x`. Bodies are projected one per line block with exact symbol maps.
struct WordAdapter;

impl WordAdapter {
    fn args<'a>(body: &'a str, head: &str) -> Vec<&'a str> {
        let mut out = Vec::new();
        let mut rest = body;
        while let Some(i) = rest.find(head) {
            rest = &rest[i + head.len()..];
            if let Some(end) = rest.find(')') {
                out.push(&rest[..end]);
                rest = &rest[end..];
            }
        }
        out
    }

    fn refs(snap: &Snapshot, body: &str) -> BTreeSet<DependencyEdge> {
        let mut refs = BTreeSet::new();
        for name in Self::args(body, "call(") {
            let to = snap
                .live_symbols()
                .find(|(_, s)| s.display_name == name)
                .map(|(id, _)| id.clone());
            refs.insert(match to {
                Some(id) => DependencyEdge {
                    to: id,
                    kind: EdgeKind::Calls,
                },
                None => DependencyEdge {
                    to: name.to_string(),
                    kind: EdgeKind::Unresolved,
                },
            });
        }
        for name in Self::args(body, "ext(") {
            refs.insert(DependencyEdge {
                to: name.to_string(),
                kind: EdgeKind::Unresolved,
            });
        }
        refs
    }
}

impl LanguageAdapter for WordAdapter {
    fn language(&self) -> &'static str {
        "word"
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
            CompatClass::Breaking
        }
    }
    fn impacted(&self, snapshot: &Snapshot, target: &SymbolId) -> BTreeSet<SymbolId> {
        snapshot
            .live_symbols()
            .filter(|(_, sv)| sv.resolved_deps().contains(target))
            .map(|(id, _)| id.clone())
            .collect()
    }
    fn validate_scoped(&self, _: &Snapshot, _: &BTreeSet<SymbolId>) -> Result<(), Vec<Diagnostic>> {
        Ok(())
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
            .live_symbols()
            .filter(|(_, s)| &s.container_id == container_id)
            .map(|(_, s)| s)
            .collect();
        members.sort_by_key(|s| (s.order_rank, s.symbol_id.clone()));
        let mut text = String::new();
        let mut map = Vec::new();
        for s in members {
            let start = text.len();
            text.push_str(&s.body);
            map.push(SymbolMapEntry {
                start_byte: start,
                end_byte: text.len(),
                symbol_id: Some(s.symbol_id.clone()),
                line_offset: 0,
            });
            text.push_str("\n\n");
        }
        Ok(ProjectedContainer {
            files: BTreeMap::from([(ctr.path_meta.clone(), text)]),
            maps: BTreeMap::from([(ctr.path_meta.clone(), map)]),
        })
    }
    fn analyze_symbol(
        &self,
        overlay: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<(BTreeSet<DependencyEdge>, Contract), String> {
        Ok((
            Self::refs(overlay, &symbol.body),
            Contract::new("word", &symbol.display_name),
        ))
    }
}

fn word_symbol(id: &str, ctr: &str, rank: u64, body: &str) -> SymbolVersion {
    SymbolVersion {
        symbol_id: id.into(),
        alive: true,
        language: "word".into(),
        kind: "function".into(),
        display_name: id.into(),
        namespace: "value".into(),
        container_id: ctr.into(),
        parent_id: None,
        visibility: "pub".into(),
        body: body.into(),
        doc: String::new(),
        contract: Contract::new("word", id),
        refs: BTreeSet::new(),
        order_rank: rank,
        body_hash: String::new(),
        version_hash: String::new(),
        body_commit: String::new(),
        meta_commit: String::new(),
        last_commit: String::new(),
        sym_ver: 0,
        source_line: None,
    }
}

/// A snapshot of toy `files` whose refs match the bodies.
/// `(container id, path, [(symbol id, body)])` of one toy file.
type WordFile<'a> = (&'a str, &'a str, &'a [(&'a str, &'a str)]);

fn word_snapshot(files: &[WordFile<'_>]) -> Snapshot {
    let mut syms = BTreeMap::new();
    let mut ctrs = BTreeMap::new();
    for (cid, path, members) in files {
        let mut c = Container::new(*cid, "word", "module", *path, false);
        for (rank, (id, body)) in (1u64..).zip(members.iter()) {
            c.members.push((*id).to_string());
            syms.insert((*id).to_string(), word_symbol(id, cid, rank, body));
        }
        c.rehash();
        ctrs.insert((*cid).to_string(), c);
    }
    let mut snap = Snapshot::from_maps(syms, ctrs);
    let ids: Vec<SymbolId> = snap.symbols.keys().cloned().collect();
    for id in ids {
        let refs = WordAdapter::refs(&snap, &snap.symbols[&id].body);
        if let Some(sv) = snap.symbols.get_mut(&id) {
            sv.refs = refs;
            sv.rehash();
        }
    }
    snap.compute_id();
    snap
}

fn new_store(sqlite: bool, root: Snapshot) -> Box<dyn ObjectStore> {
    if sqlite {
        let mut store = SqliteStore::open_in_memory(8).unwrap();
        store.ensure_root(root, "main").unwrap();
        Box::new(store)
    } else {
        Box::new(MemoryStore::init_with_root(root, "main").0)
    }
}

fn tool(
    sgp: &mut SgpServer,
    store: &mut dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    name: &str,
    params: Value,
) -> (bool, Value) {
    let resp = sgp.handle(
        store,
        adapter,
        &ToolRequest {
            session_id: "s".into(),
            tool: name.into(),
            params,
        },
    );
    (resp.ok, resp.result)
}

/// Stage `body` on symbol `a` and commit; returns the commit result.
fn edit_and_commit(sgp: &mut SgpServer, store: &mut dyn ObjectStore, body: &str) -> (bool, Value) {
    let adapter = WordAdapter;
    let (ok, tx) = tool(sgp, store, &adapter, "begin_tx", json!({ "ref": "main" }));
    assert!(ok, "{tx}");
    let tx_id = tx["tx_id"].as_u64().unwrap();
    let (ok, w) = tool(
        sgp,
        store,
        &adapter,
        "write_symbol",
        json!({ "tx_id": tx_id, "symbol_id": "a", "body": body }),
    );
    assert!(ok, "{w}");
    let (ok, res) = tool(sgp, store, &adapter, "commit", json!({ "tx_id": tx_id }));
    if !ok {
        let (aborted, _) = tool(sgp, store, &adapter, "abort", json!({ "tx_id": tx_id }));
        assert!(aborted, "a refused commit keeps the tx open until abort");
    }
    (ok, res)
}

#[test]
fn downward_ratchet_rejects_new_unresolved_edges_on_both_commit_paths() {
    for sqlite in [false, true] {
        let root = word_snapshot(&[(
            "m1",
            "src/m1.word",
            &[("a", "call(b) call(ghost_one)"), ("b", "noop")],
        )]);
        let mut store = new_store(sqlite, root);
        let store = store.as_mut();
        let mut sgp = SgpServer::new(3, 64).with_unresolved_ratchet(UnresolvedRatchet::Downward);

        // Growth: a brand-new unresolved edge is refused with a clear diagnostic.
        let (ok, res) = edit_and_commit(&mut sgp, store, "call(b) call(ghost_one) call(ghost_two)");
        assert!(!ok, "sqlite={sqlite}: growth must be rejected: {res}");
        let text = res.to_string();
        assert!(
            text.contains("unresolved-edge ratchet (downward)") && text.contains("ghost_two"),
            "sqlite={sqlite}: {text}"
        );

        // Preserve: same unresolved set, different body.
        let (ok, res) = edit_and_commit(&mut sgp, store, "call(ghost_one) call(b)");
        assert!(ok, "sqlite={sqlite}: preserving must commit: {res}");

        // A declared dynamic boundary never counts.
        let declared = format!(
            "call(b) call(ghost_one) call(late_bound) # @sace-dynamic {}",
            "late_bound"
        );
        let (ok, res) = edit_and_commit(&mut sgp, store, &declared);
        assert!(ok, "sqlite={sqlite}: declared boundary must commit: {res}");

        // Fix: fewer unresolved edges.
        let (ok, res) = edit_and_commit(&mut sgp, store, "call(b)");
        assert!(ok, "sqlite={sqlite}: fixing must commit: {res}");

        // Off (the default) never rejects.
        let mut off = SgpServer::new(3, 64);
        let (ok, res) = edit_and_commit(&mut off, store, "call(b) ext(anything)");
        assert!(ok, "sqlite={sqlite}: ratchet off must commit: {res}");
    }
}

/// Total undeclared, non-marker unresolved edges of HEAD.
fn head_unresolved(store: &dyn ObjectStore) -> usize {
    let cid = store.get_ref("main").unwrap();
    let snap = store
        .get_snapshot(&store.get_commit(&cid).unwrap().snapshot_id)
        .unwrap();
    snap.live_symbols()
        .map(|(_, sv)| counted_unresolved(sv).len())
        .sum()
}

/// One random body for `a`: resolved calls, unresolved names, markers and declarations.
fn token() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("call(b)".to_string()),
        (0u8..4).prop_map(|k| format!("call(ghost_{k})")),
        (0u8..3).prop_map(|k| format!("ext(md-broken-link:{k}.md)")),
        (0u8..4).prop_map(|k| format!("# @sace-dynamic ghost_{k}")),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    /// DST: under `downward`, HEAD's undeclared unresolved-edge count never increases, a
    /// refused commit leaves HEAD untouched, and a commit is refused EXACTLY when the written
    /// symbol's count would grow (the same oracle on both commit paths).
    #[test]
    fn prop_downward_ratchet_is_monotone_on_both_stores(
        edits in prop::collection::vec(prop::collection::vec(token(), 0..5), 1..6),
        sqlite in any::<bool>(),
    ) {
        let root = word_snapshot(&[("m1", "src/m1.word", &[("a", "call(ghost_0)"), ("b", "noop")])]);
        let mut store = new_store(sqlite, root);
        let store = store.as_mut();
        let mut sgp = SgpServer::new(3, 64).with_unresolved_ratchet(UnresolvedRatchet::Downward);
        for (i, tokens) in edits.iter().enumerate() {
            let body = format!("{} # edit {i}", tokens.join(" "));
            let before = head_unresolved(store);
            let head_before = store.get_ref("main").unwrap();
            let mut probe = word_symbol("a", "m1", 1, &body);
            let cid = store.get_ref("main").unwrap();
            let snap = store.get_snapshot(&store.get_commit(&cid).unwrap().snapshot_id).unwrap();
            probe.refs = WordAdapter::refs(&snap, &body);
            let grows = counted_unresolved(&probe).len() > counted_unresolved(&snap.symbols["a"]).len();
            let (ok, res) = edit_and_commit(&mut sgp, store, &body);
            prop_assert_eq!(ok, !grows, "sqlite={} body={:?}: {}", sqlite, body, res);
            if ok {
                prop_assert!(head_unresolved(store) <= before);
            } else {
                prop_assert_eq!(store.get_ref("main").unwrap(), head_before);
            }
        }
    }
}

fn audit_root() -> Snapshot {
    let router = format!("call(dispatch) # @sace-calls {}", "helper");
    let handlers: &[(&str, &str)] = &[
        ("target_fn", "return 1"),
        ("helper", "return 2"),
        ("dispatch", "noop"),
        ("router", router.as_str()),
        (
            "caller_a",
            "call(target_fn) ext(helper) ext(self.run) ext(getattr(mod, name)) ext(on_event) # @sace-dynamic on_event",
        ),
    ];
    word_snapshot(&[
        ("c_h", "app/handlers.py", handlers),
        (
            "c_t",
            "tests/test_dyn.py",
            &[("test_dynamic", "getattr dispatch")],
        ),
    ])
}

fn caller_entry<'a>(res: &'a Value, id: &str) -> Option<&'a Value> {
    res["callers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["symbol_id"] == id)
}

#[test]
fn observed_and_declared_callers_reach_callers_impact_and_audit_tools() {
    for sqlite in [false, true] {
        let mut store = new_store(sqlite, audit_root());
        let store = store.as_mut();
        let adapter = WordAdapter;
        let mut sgp = SgpServer::new(3, 64);
        let call = |sgp: &mut SgpServer, store: &mut dyn ObjectStore, name: &str, p: Value| {
            let (ok, res) = tool(sgp, store, &adapter, name, p);
            assert!(ok, "sqlite={sqlite} {name}: {res}");
            res
        };

        // Static view: the getattr test is invisible.
        let res = call(
            &mut sgp,
            store,
            "callers",
            json!({ "symbol_id": "target_fn" }),
        );
        assert!(caller_entry(&res, "test_dynamic").is_none(), "{res}");
        let plan = call(
            &mut sgp,
            store,
            "find_impacted_tests",
            json!({ "symbol_ids": ["target_fn"] }),
        );
        assert!(
            !plan.to_string().contains("\"test_dynamic\""),
            "sqlite={sqlite}: {plan}"
        );

        let head = call(&mut sgp, store, "head", json!({}))["commit_id"]
            .as_str()
            .unwrap()
            .to_string();
        store
            .record_runtime_edges(&[RuntimeEdge {
                from: "test_dynamic".into(),
                to: "target_fn".into(),
                observed_by: "run_tests: pytest".into(),
                commit_id: head,
            }])
            .unwrap();

        let res = call(
            &mut sgp,
            store,
            "callers",
            json!({ "symbol_id": "target_fn" }),
        );
        let entry = caller_entry(&res, "test_dynamic").expect("observed caller");
        assert_eq!(entry["edge_kinds"], json!(["ObservedRuntime"]), "{res}");
        assert_eq!(entry["provenance"], json!(["observed_runtime"]), "{res}");
        let stat = caller_entry(&res, "caller_a").expect("static caller kept");
        assert_eq!(stat["provenance"], json!(["static"]), "{res}");

        let plan = call(
            &mut sgp,
            store,
            "find_impacted_tests",
            json!({ "symbol_ids": ["target_fn"] }),
        );
        let names: Vec<&str> = plan["tests"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"test_dynamic"), "sqlite={sqlite}: {plan}");

        // `@sace-calls helper` keeps `helper` reachable from `router`.
        let res = call(&mut sgp, store, "callers", json!({ "symbol_id": "helper" }));
        let entry = caller_entry(&res, "router").expect("declared caller");
        assert_eq!(entry["edge_kinds"], json!(["Calls"]), "{res}");
        assert_eq!(entry["provenance"], json!(["directive"]), "{res}");

        // graph_health: 4 non-marker unresolved edges, all on caller_a.
        let h = call(&mut sgp, store, "graph_health", json!({}));
        assert_eq!(h["overall"]["unresolved"], 4, "sqlite={sqlite}: {h}");
        assert_eq!(h["observed_runtime_edges"], 1, "{h}");
        assert_eq!(h["hotspots"][0]["path"], "app/handlers.py", "{h}");
        assert!(
            h["by_directory"]["tests"]["score"].as_f64().unwrap() > 0.99,
            "{h}"
        );
        assert!(h["by_language"]["word"].is_object(), "{h}");

        // list_unresolved: every edge classified, candidates for the repo name.
        let l = call(
            &mut sgp,
            store,
            "list_unresolved",
            json!({ "path_prefix": "app/" }),
        );
        assert_eq!(l["total_unresolved"], 4, "{l}");
        let by_name: BTreeMap<&str, &Value> = l["unresolved"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| (r["to_name"].as_str().unwrap(), r))
            .collect();
        assert_eq!(by_name["helper"]["category"], "likely_broken", "{l}");
        assert_eq!(
            by_name["helper"]["candidates"][0]["symbol_id"], "helper",
            "{l}"
        );
        assert_eq!(
            by_name["self.run"]["category"], "untyped_or_missing_annotation",
            "{l}"
        );
        assert_eq!(
            by_name["getattr(mod, name"]["category"], "dynamic_dispatch",
            "{l}"
        );
        assert_eq!(by_name["on_event"]["category"], "dynamic_dispatch", "{l}");
        assert_eq!(by_name["on_event"]["declared"], true, "{l}");
        let only = call(
            &mut sgp,
            store,
            "list_unresolved",
            json!({ "category": "likely_broken", "limit": 10 }),
        );
        assert_eq!(only["returned"], 1, "{only}");
        let none = call(
            &mut sgp,
            store,
            "list_unresolved",
            json!({ "path_prefix": "tests/" }),
        );
        assert_eq!(none["total_unresolved"], 0, "{none}");
    }
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

const HANDLERS_PY: &str = "def target_fn():\n    return \"hit\"\n\n\ndef unused():\n    return 0\n";
const TEST_DYN_PY: &str = "import handlers\n\n\ndef test_dynamic_dispatch():\n    name = \"target\" + \"_fn\"\n    assert getattr(handlers, name)() == \"hit\"\n\n\nif __name__ == \"__main__\":\n    test_dynamic_dispatch()\n";

#[test]
fn python_run_tests_records_a_getattr_runtime_edge() {
    let python = std::env::var("SACE_PYTHON").unwrap_or_else(|_| crate::default_python());
    let script = workspace_root().join("adapters/py/sace_adapter_py.py");
    let adapter = StdioAdapter::spawn(
        "python",
        SoundnessMode::DynamicPartial,
        &python,
        &["-B", script.to_str().unwrap()],
    )
    .expect("spawn Python adapter sidecar");
    let dir = std::env::temp_dir().join(format!("sace_rt_{}", crate::unique_suffix()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("handlers.py"), HANDLERS_PY).unwrap();
    fs::write(dir.join("test_dyn.py"), TEST_DYN_PY).unwrap();

    let snap = adapter.import_repo(dir.to_str().unwrap()).unwrap();
    let id_of = |name: &str| {
        snap.live_symbols()
            .find(|(_, s)| s.display_name == name)
            .map_or_else(|| panic!("no symbol {name}"), |(id, _)| id.clone())
    };
    let (target, test_fn) = (id_of("target_fn"), id_of("test_dynamic_dispatch"));
    let mut store = MemoryStore::init_with_root(snap, "main").0;
    let mut sgp = SgpServer::new(3, 64).with_repo_root(&dir);

    let (ok, res) = tool(
        &mut sgp,
        &mut store,
        &adapter,
        "callers",
        json!({ "symbol_id": target }),
    );
    assert!(ok && caller_entry(&res, &test_fn).is_none(), "{res}");

    let (ok, run) = tool(
        &mut sgp,
        &mut store,
        &adapter,
        "run_tests",
        json!({
            "command": python,
            "args": ["test_dyn.py"],
            "record_runtime_edges": true,
            "timeout_ms": 120_000,
        }),
    );
    assert!(ok && run["passed"] == true, "{run}");
    let rt = &run["runtime_edges"];
    assert!(rt["recorded"].as_u64().unwrap() >= 1, "{run}");
    assert!(
        rt["edges"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["from"] == test_fn.as_str() && e["to"] == target.as_str()),
        "{run}"
    );

    let (ok, res) = tool(
        &mut sgp,
        &mut store,
        &adapter,
        "callers",
        json!({ "symbol_id": target }),
    );
    let entry = caller_entry(&res, &test_fn).expect("runtime caller");
    assert!(ok, "{res}");
    assert_eq!(entry["edge_kinds"], json!(["ObservedRuntime"]), "{res}");

    let (ok, plan) = tool(
        &mut sgp,
        &mut store,
        &adapter,
        "find_impacted_tests",
        json!({ "symbol_ids": [target] }),
    );
    assert!(ok, "{plan}");
    assert!(
        plan["tests"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["symbol_id"] == test_fn.as_str()),
        "{plan}"
    );

    // A tx run cannot record (edges attach to committed symbols only).
    let (ok, tx) = tool(&mut sgp, &mut store, &adapter, "begin_tx", json!({}));
    assert!(ok);
    let tx_id = tx["tx_id"].as_u64().unwrap();
    let (ok, err) = tool(
        &mut sgp,
        &mut store,
        &adapter,
        "run_tests",
        json!({ "command": python, "args": ["-c", "pass"], "tx_id": tx_id, "record_runtime_edges": true }),
    );
    assert!(!ok && err.to_string().contains("committed"), "{err}");
    let (ok, _) = tool(
        &mut sgp,
        &mut store,
        &adapter,
        "abort",
        json!({ "tx_id": tx_id }),
    );
    assert!(ok);
    drop(sgp);
    let _ = fs::remove_dir_all(&dir);
}
