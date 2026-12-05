//! Honest `callers` coverage and bounded multi-hop `depth` tracing (issue #61), on a committed
//! ref and on an open tx, through the public `SgpServer::handle` API over a `MemoryStore`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test-crate helpers (not only #[test] fns) abort on setup failure by design; \
              clippy.toml's allow-*-in-tests only covers #[test]/#[cfg(test)] items"
)]

use sace_engine::{CompatClass, LanguageAdapter, MemoryStore, SoundnessMode};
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
