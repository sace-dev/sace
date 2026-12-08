//! Honest `callers` coverage and bounded multi-hop `depth` tracing (issue #61), on a committed
//! ref and on an open tx, through the public `SgpServer::handle` API over a `MemoryStore`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test-crate helpers (not only #[test] fns) abort on setup failure by design; \
              clippy.toml's allow-*-in-tests only covers #[test]/#[cfg(test)] items"
)]

#[path = "sgp_callers_trace/refs.rs"]
mod refs;

use sace_adapter_ts::TsAdapter;
use sace_engine::{CompatClass, LanguageAdapter, MemoryStore, ObjectStore, SoundnessMode};
use sace_model::{
    Container, ContainerId, Contract, DependencyEdge, Diagnostic, EdgeKind, ProjectedContainer,
    Snapshot, SymbolId, SymbolVersion,
};
use sace_sgp::{SgpServer, ToolRequest, ToolResponse};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// Accept-everything adapter whose `analyze_symbol` re-extracts `Calls` edges from the body:
/// every identifier naming another live symbol id (ids equal display names here).
#[derive(Debug)]
struct CallsAdapter;

impl LanguageAdapter for CallsAdapter {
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
    fn analyze_symbol(
        &self,
        overlay: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<(BTreeSet<DependencyEdge>, Contract), String> {
        let mut refs: BTreeSet<DependencyEdge> = symbol
            .refs
            .iter()
            .filter(|e| e.kind == EdgeKind::Unresolved)
            .cloned()
            .collect();
        for word in symbol
            .body
            .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        {
            if word != symbol.symbol_id && overlay.symbols.get(word).is_some_and(|s| s.alive) {
                refs.insert(DependencyEdge {
                    to: word.to_string(),
                    kind: EdgeKind::Calls,
                });
            }
        }
        Ok((refs, symbol.contract.clone()))
    }
    fn project_container(
        &self,
        _snapshot: &Snapshot,
        _container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        Err("projection not needed".into())
    }
}

/// Fixture builder and tool-call helpers.
struct Harness;

impl Harness {
    /// Symbol `id` (= display name) of `language` in `ctr` calling `calls`, with `Unresolved`
    /// edges to `unresolved`.
    fn sym(
        id: &str,
        language: &str,
        ctr: &str,
        rank: u64,
        calls: &[&str],
        unresolved: &[&str],
    ) -> SymbolVersion {
        let body_calls = calls.iter().fold(String::new(), |mut acc, c| {
            acc.push_str("\n    ");
            acc.push_str(c);
            acc.push_str("();");
            acc
        });
        let mut refs: BTreeSet<DependencyEdge> = calls
            .iter()
            .map(|c| DependencyEdge {
                to: (*c).to_string(),
                kind: EdgeKind::Calls,
            })
            .collect();
        refs.extend(unresolved.iter().map(|u| DependencyEdge {
            to: (*u).to_string(),
            kind: EdgeKind::Unresolved,
        }));
        let mut sv = SymbolVersion {
            symbol_id: id.into(),
            alive: true,
            language: language.into(),
            kind: "function".into(),
            display_name: id.into(),
            namespace: "value".into(),
            container_id: ctr.into(),
            parent_id: None,
            visibility: "public".into(),
            body: format!("fn {id}() {{{body_calls}\n}}"),
            doc: String::new(),
            contract: Contract::new(language, format!("fn {id}()")),
            refs,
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

    /// `main`: Rust `target` <- c1 <- c2 <- c3 <- c1 (a cycle back to c1), self-recursive
    /// `selfrec`, `ghostcallee` <- `ghosted` (named by an unresolved edge), `other` (an
    /// unresolved edge naming nothing here), `bridged` (called only from Python); Python
    /// `pytarget` <- `pycaller`, `pybridge` -> `bridged`.
    fn boot() -> (SgpServer, MemoryStore) {
        let rs = [
            Self::sym("target", "rust", "ctr_rs", 0, &[], &[]),
            Self::sym("c1", "rust", "ctr_rs", 1, &["target", "c3"], &[]),
            Self::sym("c2", "rust", "ctr_rs", 2, &["c1"], &[]),
            Self::sym("c3", "rust", "ctr_rs", 3, &["c2"], &[]),
            Self::sym("selfrec", "rust", "ctr_rs", 4, &["selfrec"], &[]),
            Self::sym("ghosted", "rust", "ctr_rs", 5, &["ghostcallee"], &[]),
            Self::sym(
                "other",
                "rust",
                "ctr_rs",
                6,
                &[],
                &["crate::m::ghosted", "elsewhere"],
            ),
            Self::sym("bridged", "rust", "ctr_rs", 7, &[], &[]),
            Self::sym("ghostcallee", "rust", "ctr_rs", 8, &[], &[]),
        ];
        let py = [
            Self::sym("pytarget", "python", "ctr_py", 0, &[], &[]),
            Self::sym("pycaller", "python", "ctr_py", 1, &["pytarget"], &[]),
            Self::sym("pybridge", "python", "ctr_py", 2, &["bridged"], &[]),
        ];
        let mut containers = BTreeMap::new();
        for (cid, lang, path, syms) in [
            ("ctr_rs", "rust", "src/lib.rs", &rs[..]),
            ("ctr_py", "python", "app/main.py", &py[..]),
        ] {
            let mut ctr = Container::new(cid, lang, "module", path, false);
            ctr.members = syms.iter().map(|s| s.symbol_id.clone()).collect();
            ctr.rehash();
            containers.insert(cid.to_string(), ctr);
        }
        let symbols = rs
            .iter()
            .chain(py.iter())
            .map(|s| (s.symbol_id.clone(), s.clone()))
            .collect();
        let (store, _root) =
            MemoryStore::init_with_root(Snapshot::from_maps(symbols, containers), "main");
        (SgpServer::new(2, 10), store)
    }

    fn call(server: &mut SgpServer, store: &mut MemoryStore, tool: &str, params: Value) -> Value {
        let req = ToolRequest {
            session_id: "s".into(),
            tool: tool.into(),
            params,
        };
        let resp: ToolResponse = server.handle(store, &CallsAdapter, &req);
        assert!(resp.ok, "{tool} failed: {:#}", resp.result);
        resp.result
    }

    fn err(server: &mut SgpServer, store: &mut MemoryStore, tool: &str, params: Value) -> String {
        let req = ToolRequest {
            session_id: "s".into(),
            tool: tool.into(),
            params,
        };
        let resp = server.handle(store, &CallsAdapter, &req);
        assert!(!resp.ok, "{tool} unexpectedly succeeded: {:#}", resp.result);
        resp.result["error"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }

    /// `(symbol_id, hop)` of every listed caller, in output order.
    fn hops(result: &Value) -> Vec<(String, u64)> {
        result["callers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| {
                (
                    c["symbol_id"].as_str().unwrap().to_string(),
                    c["hop"].as_u64().unwrap(),
                )
            })
            .collect()
    }
}

#[test]
fn direct_callers_carry_provenance_and_static_complete_coverage() {
    let (mut server, mut store) = Harness::boot();
    let r = Harness::call(
        &mut server,
        &mut store,
        "callers",
        json!({ "symbol_id": "target" }),
    );
    assert_eq!(Harness::hops(&r), vec![("c1".to_string(), 1)], "{r:#}");
    let c1 = &r["callers"][0];
    assert_eq!(c1["path"], "src/lib.rs");
    assert_eq!(c1["edge_kinds"], json!(["Calls"]));
    assert_eq!(c1["via"], "target");
    assert_eq!(c1["call_path"], json!(["c1", "target"]));
    assert_eq!(c1["call_site"]["line"], 2, "{r:#}");
    assert_eq!(c1["call_site"]["text"], "target();");
    assert!(c1["source_line"].is_u64(), "{r:#}");
    assert_eq!(r["depth"], 1);
    assert_eq!(r["truncated"], false);
    let cov = &r["coverage"];
    assert_eq!(cov["status"], "static_complete", "{cov:#}");
    assert_eq!(cov["target_language"], "rust");
    assert_eq!(cov["dynamic_dispatch"], false);
    assert_eq!(cov["unresolved_matching_target_name"], 0);
    assert!(
        cov["scope"]
            .as_str()
            .unwrap()
            .contains("RESOLVED edges only"),
        "{cov:#}"
    );
    assert!(cov["note"].as_str().is_some_and(|n| !n.is_empty()));
}

#[test]
fn depth_two_and_three_trace_transitively_and_stop_at_the_cycle() {
    let (mut server, mut store) = Harness::boot();
    let d2 = Harness::call(
        &mut server,
        &mut store,
        "callers",
        json!({ "symbol_id": "target", "depth": 2 }),
    );
    assert_eq!(
        Harness::hops(&d2),
        vec![("c1".to_string(), 1), ("c2".to_string(), 2)],
        "{d2:#}"
    );
    assert_eq!(d2["callers"][1]["via"], "c1");
    assert_eq!(d2["callers"][1]["call_path"], json!(["c2", "c1", "target"]));
    assert_eq!(d2["callers"][1]["call_site"]["text"], "c1();");

    let d3 = Harness::call(
        &mut server,
        &mut store,
        "callers",
        json!({ "symbol_id": "target", "depth": 3 }),
    );
    let expected = vec![
        ("c1".to_string(), 1),
        ("c2".to_string(), 2),
        ("c3".to_string(), 3),
    ];
    assert_eq!(Harness::hops(&d3), expected, "{d3:#}");
    assert_eq!(
        d3["callers"][2]["call_path"],
        json!(["c3", "c2", "c1", "target"])
    );
    // c3 is called by c1 (already listed at hop 1): the cycle ends the walk, depth 5 adds nothing.
    let d5 = Harness::call(
        &mut server,
        &mut store,
        "callers",
        json!({ "symbol_id": "target", "depth": 5 }),
    );
    assert_eq!(Harness::hops(&d5), expected, "{d5:#}");
    assert_eq!(d5["depth"], 5);
    assert_eq!(d5["truncated"], false);

    for bad in [json!(0), json!(6), json!("2"), json!(-1)] {
        let e = Harness::err(
            &mut server,
            &mut store,
            "callers",
            json!({ "symbol_id": "target", "depth": bad }),
        );
        assert!(e.contains("depth"), "{e}");
    }
}

#[test]
fn self_recursive_target_lists_itself_once_and_terminates() {
    let (mut server, mut store) = Harness::boot();
    let r = Harness::call(
        &mut server,
        &mut store,
        "callers",
        json!({ "symbol_id": "selfrec", "depth": 3 }),
    );
    assert_eq!(Harness::hops(&r), vec![("selfrec".to_string(), 1)], "{r:#}");
}

#[test]
fn dynamic_language_and_unresolved_targets_are_not_reported_complete() {
    let (mut server, mut store) = Harness::boot();
    let py = Harness::call(
        &mut server,
        &mut store,
        "callers",
        json!({ "symbol_id": "pytarget" }),
    );
    assert_eq!(Harness::hops(&py), vec![("pycaller".to_string(), 1)]);
    let cov = &py["coverage"];
    assert_eq!(cov["status"], "partial_dynamic", "{cov:#}");
    assert_eq!(cov["target_language"], "python");
    assert_eq!(cov["dynamic_dispatch"], true);
    assert!(cov["note"].as_str().unwrap().contains("dynamic"), "{cov:#}");

    let ghost = Harness::call(
        &mut server,
        &mut store,
        "callers",
        json!({ "symbol_id": "ghosted" }),
    );
    assert_eq!(ghost["callers"], json!([]));
    assert_eq!(ghost["coverage"]["status"], "incomplete", "{ghost:#}");
    assert_eq!(ghost["coverage"]["unresolved_matching_target_name"], 1);
}

#[test]
fn tx_callers_trace_the_staged_overlay_with_depth() {
    let (mut server, mut store) = Harness::boot();
    let tx_id = Harness::call(&mut server, &mut store, "begin_tx", json!({}))["tx_id"]
        .as_u64()
        .unwrap();
    // c2 stops calling c1 (cutting the c2 <- c3 chain); c3 now calls `target` directly.
    Harness::call(
        &mut server,
        &mut store,
        "write_symbol",
        json!({ "tx_id": tx_id, "symbol_id": "c2", "body": "fn c2() {\n}" }),
    );
    Harness::call(
        &mut server,
        &mut store,
        "write_symbol",
        json!({ "tx_id": tx_id, "symbol_id": "c3", "body": "fn c3() {\n    c2();\n    target();\n}" }),
    );
    let r = Harness::call(
        &mut server,
        &mut store,
        "callers",
        json!({ "tx_id": tx_id, "symbol_id": "target", "depth": 3 }),
    );
    assert_eq!(
        Harness::hops(&r),
        vec![("c1".to_string(), 1), ("c3".to_string(), 1)],
        "{r:#}"
    );
    assert_eq!(r["callers"][1]["staged"], true);
    assert_eq!(r["callers"][1]["call_site"]["line"], 3, "{r:#}");
    assert_eq!(r["coverage"]["status"], "static_complete");
    assert_eq!(r["depth"], 3);
    // `main` is untouched: the committed chain is still c1 <- c2 <- c3.
    let main = Harness::call(
        &mut server,
        &mut store,
        "callers",
        json!({ "symbol_id": "target", "depth": 3 }),
    );
    assert_eq!(Harness::hops(&main).len(), 3, "{main:#}");
    Harness::call(&mut server, &mut store, "abort", json!({ "tx_id": tx_id }));
}

#[test]
fn static_target_traced_through_a_dynamic_hop_is_partial_and_missing_target_is_reported() {
    let (mut server, mut store) = Harness::boot();
    let direct = Harness::call(
        &mut server,
        &mut store,
        "callers",
        json!({ "symbol_id": "bridged" }),
    );
    assert_eq!(Harness::hops(&direct), vec![("pybridge".to_string(), 1)]);
    assert_eq!(
        direct["coverage"]["status"], "static_complete",
        "{direct:#}"
    );
    assert_eq!(direct["coverage"]["dynamic_expanded_callers"], json!([]));
    // depth 2 walks the callers OF the Python caller: that hop is dynamic dispatch.
    let deep = Harness::call(
        &mut server,
        &mut store,
        "callers",
        json!({ "symbol_id": "bridged", "depth": 2 }),
    );
    let cov = &deep["coverage"];
    assert_eq!(cov["status"], "partial_dynamic", "{cov:#}");
    assert_eq!(cov["target_language"], "rust");
    assert_eq!(cov["dynamic_expanded_callers"], json!(["pybridge"]));
    assert!(
        cov["note"].as_str().unwrap().contains("statically typed"),
        "{cov:#}"
    );

    // An unresolved edge naming an EXPANDED hop (`ghosted`) makes the deep trace incomplete.
    let shallow = Harness::call(
        &mut server,
        &mut store,
        "callers",
        json!({ "symbol_id": "ghostcallee" }),
    );
    assert_eq!(
        shallow["coverage"]["status"], "static_complete",
        "{shallow:#}"
    );
    let deep = Harness::call(
        &mut server,
        &mut store,
        "callers",
        json!({ "symbol_id": "ghostcallee", "depth": 2 }),
    );
    assert_eq!(deep["coverage"]["status"], "incomplete", "{deep:#}");
    assert_eq!(deep["coverage"]["unresolved_matching_expanded_callers"], 1);
    assert_eq!(deep["coverage"]["unresolved_matching_target_name"], 0);

    let missing = Harness::call(
        &mut server,
        &mut store,
        "callers",
        json!({ "symbol_id": "no_such_symbol", "depth": 3 }),
    );
    assert_eq!(missing["callers"], json!([]));
    assert_eq!(
        missing["coverage"]["status"], "target_not_found",
        "{missing:#}"
    );
}

struct MockLspCallsAdapter {
    main_defs: BTreeMap<(String, usize), (String, usize)>,
    resolve_calls: std::sync::atomic::AtomicUsize,
}

impl LanguageAdapter for MockLspCallsAdapter {
    fn language(&self) -> &'static str {
        "typescript"
    }
    fn soundness_mode(&self) -> SoundnessMode {
        SoundnessMode::DynamicPartial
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
        snapshot: &Snapshot,
        container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        let ctr = snapshot.containers.get(container_id).unwrap();
        let mut syms: Vec<&SymbolVersion> = ctr
            .members
            .iter()
            .filter_map(|id| snapshot.symbols.get(id))
            .filter(|s| s.alive)
            .collect();
        syms.sort_by_key(|s| s.order_rank);
        let text = syms
            .iter()
            .map(|s| s.body.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        Ok(ProjectedContainer {
            files: BTreeMap::from([(ctr.path_meta.clone(), text)]),
            maps: BTreeMap::new(),
        })
    }
    fn resolve_definition_on_main(
        &self,
        _language: &str,
        container_path: &str,
        line_1_based: usize,
        _character_0_based: usize,
    ) -> Option<(String, usize)> {
        self.resolve_calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.main_defs
            .get(&(container_path.to_owned(), line_1_based))
            .cloned()
    }
}

#[test]
fn ts_repro_candidate_callers_respects_package_arity_and_tx_overlay() {
    let ts = TsAdapter::default();
    let files = [
        (
            "packages/mesh/src/session.ts",
            "export class MeshSession {\n  isOpen(): boolean {\n    return true;\n  }\n  speaks(proto: string): boolean {\n    return proto.length > 0;\n  }\n  update(peer: string, force?: boolean): void {}\n}\n",
        ),
        (
            "packages/mesh/src/hub.ts",
            "export function checkMesh(sessions: Set<any>, items: any[], deps: any) {\n  for (const s of sessions) {\n    if (s.isOpen()) {\n      s.speaks(\"tcp\");\n    }\n  }\n  items.forEach((it) => it.speaks(\"udp\"));\n  deps.orders.editNotes();\n}\n",
        ),
        (
            "packages/app/src/use_mesh.ts",
            "export function appCheck(dialer: any) {\n  if (dialer.isOpen()) {\n    dialer.dialerFor(\"p\").update(\"p\", true);\n  }\n}\n",
        ),
        (
            "packages/app/src/wrong_arity.ts",
            "export function wrongArityCheck(x: any) {\n  x.speaks(\"a\", \"b\");\n  x.isOpen(123);\n}\n",
        ),
        (
            "packages/unrelated/src/other.ts",
            "export function unrelatedCheck(s: any) {\n  if (s.isOpen()) { s.speaks(\"http\"); }\n}\n",
        ),
    ];
    let (mut all_syms, mut all_ctrs) = (BTreeMap::new(), BTreeMap::new());
    for (path, src) in files {
        let parsed = ts.parse_in_memory(path, src).unwrap();
        all_syms.extend(parsed.symbols);
        all_ctrs.extend(parsed.containers);
    }
    add_pkg_manifests(
        &mut all_ctrs,
        &mut all_syms,
        &[
            ("packages/mesh/package.json", r#"{"name":"@mesh/core"}"#),
            (
                "packages/app/package.json",
                r#"{"name":"@mesh/app","dependencies":{"@mesh/core":"workspace:*"}}"#,
            ),
            (
                "packages/unrelated/package.json",
                r#"{"name":"@mesh/unrelated"}"#,
            ),
        ],
    );

    let find_sym = |name: &str| {
        all_syms
            .values()
            .find(|sv| sv.display_name == name)
            .unwrap()
            .symbol_id
            .clone()
    };
    let (is_open_id, speaks_id) = (
        find_sym("MeshSession.isOpen"),
        find_sym("MeshSession.speaks"),
    );
    let mut h = TsHarness::new(Snapshot::from_maps(all_syms, all_ctrs), 2, ts);
    let cand_names = |v: &Value| -> Vec<String> {
        v["candidate_callers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["name"].as_str().unwrap().to_owned())
            .collect()
    };

    let mut cands =
        cand_names(&h.call("callers", json!({ "symbol_id": is_open_id, "ref": "main" })));
    cands.sort_unstable();
    assert_eq!(cands, vec!["appCheck", "checkMesh"]);

    let res_speaks = h.call("callers", json!({ "symbol_id": speaks_id, "ref": "main" }));
    assert_eq!(cand_names(&res_speaks), vec!["checkMesh"]);

    let tx_id = h.call("begin_tx", json!({}))["tx_id"].as_u64().unwrap();
    h.call(
        "create_symbol",
        json!({
            "tx_id": tx_id,
            "path": "packages/mesh/src/hub.ts",
            "body": "export function stagedCheck(x: any) { return x.isOpen(); }",
            "validate": false,
        }),
    );
    let tx_cands = cand_names(&h.call(
        "callers",
        json!({ "symbol_id": is_open_id, "tx_id": tx_id }),
    ));
    assert!(tx_cands.iter().any(|n| n == "stagedCheck"), "{tx_cands:?}");
}

#[test]
fn callers_on_main_lsp_promotes_confirmed_and_discards_different_class_method() {
    use std::sync::atomic::Ordering::Relaxed;
    let (mut store, root_commit, adapter, files) = build_lsp_callers_fixture(true);
    let (mut server, _checkout) = refs::verified_server(&mut store, &files);
    let req = |r: &str| ToolRequest {
        session_id: "t".into(),
        tool: "callers".into(),
        params: json!({ "symbol_id": "sym_session_is_open", "ref": r }),
    };

    let main_reply = server.handle(&mut store, &adapter, &req("main")).result;
    assert!(adapter.resolve_calls.load(Relaxed) >= 2);
    let ids = |key: &str| -> Vec<&str> {
        main_reply[key]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["symbol_id"].as_str().unwrap())
            .collect()
    };
    assert_eq!(ids("callers"), vec!["confirmedCaller"]);
    assert_eq!(main_reply["callers"][0]["provenance"], json!(["lsp"]));
    assert_eq!(ids("candidate_callers"), vec!["inconclusiveCaller"]);

    let sha_reply = server
        .handle(&mut store, &adapter, &req(&root_commit))
        .result;
    assert_eq!(sha_reply["callers"], main_reply["callers"]);
    assert_eq!(
        sha_reply["candidate_callers"],
        main_reply["candidate_callers"]
    );
}

#[test]
fn audit_bloat_suppresses_orphan_for_package_scoped_unresolved_member_call() {
    let (mut syms, mut ctrs) = (BTreeMap::new(), BTreeMap::new());
    let mut toml_sv = mk_ts_sym(
        "sym_sace_toml",
        "ctr_sace_toml",
        "config",
        "sace.toml",
        "[policy]\nenforcement = \"error\"\norphan_symbols = true\nduplicate_helpers = false\n",
        "toml",
    );
    toml_sv.language = "text".into();
    toml_sv.contract = Contract::new("text", "toml");
    toml_sv.order_rank = 0;
    toml_sv.rehash();
    syms.insert("sym_sace_toml".into(), toml_sv);
    ctrs.insert(
        "ctr_sace_toml".into(),
        mk_test_ctr(
            "ctr_sace_toml",
            "text",
            "module",
            "sace.toml",
            "sym_sace_toml",
        ),
    );
    for (id, cid, path, name, body, surface, callee) in [
        (
            "sym_hub_check",
            "ctr_hub",
            "packages/mesh/src/hub.ts",
            "checkHub",
            "export function checkHub(sessions: any) { return sessions.isOpen(); }",
            "() => boolean",
            "isOpen",
        ),
        (
            "sym_unrel_use",
            "ctr_unrel",
            "packages/unrelated/src/use.ts",
            "unrelClose",
            "export function unrelClose(x: any) { x.close(); }",
            "() => void",
            "close",
        ),
    ] {
        let mut sv = mk_ts_sym(id, cid, "function", name, body, surface);
        sv.refs = BTreeSet::from([DependencyEdge::unresolved_member_call(callee, 0)]);
        sv.order_rank = 0;
        sv.rehash();
        syms.insert(id.into(), sv);
        ctrs.insert(
            cid.into(),
            mk_test_ctr(cid, "typescript", "module", path, id),
        );
    }
    add_pkg_manifests(
        &mut ctrs,
        &mut syms,
        &[
            ("packages/mesh/package.json", r#"{"name":"@mesh/core"}"#),
            ("packages/other/package.json", r#"{"name":"@mesh/other"}"#),
            (
                "packages/unrelated/package.json",
                r#"{"name":"@mesh/unrelated"}"#,
            ),
        ],
    );
    let mut h = TsHarness::new(Snapshot::from_maps(syms, ctrs), 1, TsAdapter::default());
    let tx_id = h.call("begin_tx", json!({}))["tx_id"].as_u64().unwrap();
    for (path, content) in [
        (
            "packages/mesh/src/session.ts",
            "export class MeshSession {\n  private isOpen(): boolean { return true; }\n}\n",
        ),
        (
            "packages/other/src/closeable.ts",
            "export class Other {\n  private close(): void {}\n}\n",
        ),
    ] {
        h.call(
            "write_file",
            json!({ "tx_id": tx_id, "path": path, "content": content, "validate": false }),
        );
    }

    let report = h.call("audit_bloat", json!({ "tx_id": tx_id }));
    let orphans: Vec<String> = report["signals"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["kind"] == "orphan_symbol")
        .map(|s| s["summary"].as_str().unwrap().to_owned())
        .collect();
    assert!(
        !orphans.iter().any(|s| s.contains("isOpen")),
        "isOpen should NOT be reported orphan: {report}"
    );
    assert!(
        orphans.iter().any(|s| s.contains("close")),
        "close (unrelated pkg) should still be reported orphan: {report}"
    );
}

#[test]
fn callers_on_main_skips_lsp_when_disk_differs_from_snapshot() {
    use std::sync::atomic::Ordering::SeqCst;
    let (mut store, main, adapter, files) = build_lsp_callers_fixture(false);
    let (dir, sha) = refs::committed_checkout(&files);
    store
        .record_git_checkout_provenance(&main, &sha, "")
        .unwrap();
    let set_index_flag = |flag| {
        refs::git(
            dir.path(),
            &[
                "update-index",
                flag,
                "--",
                "src/session.ts",
                "src/c1.ts",
                "src/door.ts",
            ],
        )
    };
    // The checkout must stay unverified when Git can hide tracked endpoint changes.
    set_index_flag("--assume-unchanged");
    let mut server = SgpServer::new(2, 32).with_repo_root(dir.path());
    let req = ToolRequest {
        session_id: "t".into(),
        tool: "callers".into(),
        params: json!({ "symbol_id": "sym_session_is_open" }),
    };
    let write_all = |dirty: &[&str], tag: &str| {
        for (p, t) in &files {
            std::fs::write(
                dir.path().join(p),
                if dirty.contains(p) { tag } else { t.as_str() },
            )
            .unwrap();
        }
    };

    // 1. Target diverges on disk -> LSP skipped completely.
    write_all(&["src/session.ts"], "// dirty\n");
    let r = server.handle(&mut store, &adapter, &req);
    assert!(r.ok && adapter.resolve_calls.load(SeqCst) == 0);
    assert_eq!(r.result["candidate_callers"].as_array().unwrap().len(), 2);

    // 2. Caller and resolved other-method files diverge -> neither promoted nor discarded.
    write_all(&["src/c1.ts", "src/door.ts"], "// stale\n");
    let r = server.handle(&mut store, &adapter, &req);
    assert!(r.ok && r.result["callers"].as_array().unwrap().is_empty());
    assert_eq!(r.result["candidate_callers"].as_array().unwrap().len(), 2);

    // 3. All files match and Git reports their changes -> confirms c1, discards doorCaller.
    write_all(&[], "");
    set_index_flag("--no-assume-unchanged");
    let r = server.handle(&mut store, &adapter, &req);
    assert!(r.ok && r.result["candidate_callers"].as_array().unwrap().is_empty());
    assert_eq!(r.result["callers"][0]["symbol_id"], "confirmedCaller");
}

fn mk_ts_sym(
    id: &str,
    cid: &str,
    kind: &str,
    name: &str,
    body: &str,
    surface: &str,
) -> SymbolVersion {
    let mut sv = SymbolVersion {
        symbol_id: id.into(),
        alive: true,
        language: "typescript".into(),
        kind: kind.into(),
        display_name: name.into(),
        namespace: "value".into(),
        container_id: cid.into(),
        parent_id: None,
        visibility: "public".into(),
        body: body.into(),
        doc: String::new(),
        contract: Contract::new("typescript", surface),
        refs: BTreeSet::new(),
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

fn mk_test_ctr(cid: &str, lang: &str, kind: &str, path: &str, sid: &str) -> Container {
    let mut ctr = Container::new(cid, lang, kind, path, false);
    ctr.members = vec![sid.into()];
    ctr.rehash();
    ctr
}

fn add_pkg_manifests(
    ctrs: &mut BTreeMap<ContainerId, Container>,
    syms: &mut BTreeMap<SymbolId, SymbolVersion>,
    entries: &[(&str, &str)],
) {
    for &(path, json_body) in entries {
        let cid = format!("ctr_{}", path.replace(['/', '.'], "_"));
        let sid = format!("sym_{cid}__pkg");
        let mut sv = mk_ts_sym(&sid, &cid, "document", "package", json_body, "{}");
        sv.language = "json".into();
        sv.contract = Contract::new("json", "{}");
        sv.order_rank = 0;
        sv.rehash();
        syms.insert(sid.clone(), sv);
        ctrs.insert(cid.clone(), mk_test_ctr(&cid, "json", "file", path, &sid));
    }
}

struct TsHarness {
    server: SgpServer,
    store: MemoryStore,
    ts: TsAdapter,
}

impl TsHarness {
    fn new(snap: Snapshot, max_tx: u32, ts: TsAdapter) -> Self {
        let (store, _) = MemoryStore::init_with_root(snap, "main");
        Self {
            server: SgpServer::new(max_tx, 32),
            store,
            ts,
        }
    }

    fn call(&mut self, tool: &str, params: Value) -> Value {
        let req = ToolRequest {
            session_id: "s".into(),
            tool: tool.into(),
            params,
        };
        let resp = self.server.handle(&mut self.store, &self.ts, &req);
        assert!(resp.ok, "{tool} failed: {:#}", resp.result);
        resp.result
    }
}

fn build_lsp_callers_fixture(
    include_cold: bool,
) -> (
    MemoryStore,
    String,
    MockLspCallsAdapter,
    Vec<(&'static str, String)>,
) {
    let edge = BTreeSet::from([DependencyEdge::unresolved_member_call("isOpen", 0)]);
    let (mut files, mut ctrs, mut syms) = (Vec::new(), BTreeMap::new(), BTreeMap::new());
    let mut push = |cid: &str, path: &'static str, sv: SymbolVersion| {
        files.push((path, sv.body.clone()));
        ctrs.insert(
            cid.into(),
            mk_test_ctr(cid, "typescript", "module", path, &sv.symbol_id),
        );
        syms.insert(sv.symbol_id.clone(), sv);
    };
    for (cid, path, id, name, parent, ret) in [
        (
            "ctr_session",
            "src/session.ts",
            "sym_session_is_open",
            "MeshSession.isOpen",
            "sym_session",
            "true",
        ),
        (
            "ctr_door",
            "src/door.ts",
            "sym_door_is_open",
            "Door.isOpen",
            "sym_door",
            "false",
        ),
    ] {
        let body = format!("  isOpen(): boolean {{\n    return {ret};\n  }}");
        let mut sv = mk_ts_sym(
            id,
            cid,
            "method",
            name,
            &body,
            "method isOpen: () => boolean",
        );
        sv.parent_id = Some(parent.into());
        sv.rehash();
        push(cid, path, sv);
    }
    let callers: &[(&str, &str, &str, &str)] = if include_cold {
        &[
            ("ctr_c1", "src/c1.ts", "confirmedCaller", "s"),
            ("ctr_c2", "src/c2.ts", "doorCaller", "d"),
            ("ctr_c3", "src/c3.ts", "inconclusiveCaller", "x"),
        ]
    } else {
        &[
            ("ctr_c1", "src/c1.ts", "confirmedCaller", "s"),
            ("ctr_c2", "src/c2.ts", "doorCaller", "d"),
        ]
    };
    for &(cid, path, id, arg) in callers {
        let body = format!("export function {id}({arg}: any) {{\n  return {arg}.isOpen();\n}}");
        let mut sv = mk_ts_sym(
            id,
            cid,
            "function",
            id,
            &body,
            &format!("function {id}: () => void"),
        );
        sv.refs.clone_from(&edge);
        sv.rehash();
        push(cid, path, sv);
    }
    let (store, root_commit) = MemoryStore::init_with_root(Snapshot::from_maps(syms, ctrs), "main");
    let adapter = MockLspCallsAdapter {
        main_defs: BTreeMap::from([
            (("src/c1.ts".into(), 2), ("src/session.ts".into(), 1)),
            (("src/c2.ts".into(), 2), ("src/door.ts".into(), 1)),
        ]),
        resolve_calls: std::sync::atomic::AtomicUsize::new(0),
    };
    (store, root_commit, adapter, files)
}
