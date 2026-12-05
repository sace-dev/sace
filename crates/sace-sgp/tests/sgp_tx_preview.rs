//! `preview_tx` (issue #61): the pre-commit validation dry run of an open tx (clean, broken,
//! stale base, write conflict, concurrent create, empty) through `SgpServer::handle` over a
//! `MemoryStore`. Every preview must leave the tx and `main` untouched.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test-crate helpers (not only #[test] fns) abort on setup failure by design; \
              clippy.toml's allow-*-in-tests only covers #[test]/#[cfg(test)] items"
)]

use sace_engine::{CompatClass, LanguageAdapter, MemoryStore, ParsedSymbol, SoundnessMode};
use sace_model::{
    Container, ContainerId, Contract, DependencyEdge, Diagnostic, EdgeKind, ProjectedContainer,
    Snapshot, SymbolId, SymbolVersion,
};
use sace_sgp::{SgpServer, ToolRequest};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// Validating adapter: any checked body containing `BROKEN` fails `validate_scoped`; `Calls`
/// edges are re-extracted from identifiers naming live symbol ids; `fn name(` parses.
#[derive(Debug)]
struct ValidatingAdapter;

impl LanguageAdapter for ValidatingAdapter {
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
            CompatClass::Breaking
        }
    }
    fn impacted(&self, snapshot: &Snapshot, target: &SymbolId) -> BTreeSet<SymbolId> {
        snapshot
            .live_symbols()
            .filter(|(_, sv)| sv.refs.iter().any(|e| &e.to == target))
            .map(|(id, _)| id.clone())
            .collect()
    }
    fn validate_scoped(
        &self,
        snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        let diags: Vec<Diagnostic> = to_check
            .iter()
            .filter_map(|id| snapshot.symbols.get(id))
            .filter(|sv| sv.alive && sv.body.contains("BROKEN"))
            .map(|sv| Diagnostic {
                symbol_id: sv.symbol_id.clone(),
                line: 1,
                message: "BROKEN marker in body".into(),
                suggestion: Some("remove BROKEN".into()),
            })
            .collect();
        if diags.is_empty() { Ok(()) } else { Err(diags) }
    }
    fn analyze_symbol(
        &self,
        overlay: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<(BTreeSet<DependencyEdge>, Contract), String> {
        let refs = symbol
            .body
            .split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .filter(|w| *w != symbol.symbol_id && overlay.symbols.get(*w).is_some_and(|s| s.alive))
            .map(|w| DependencyEdge {
                to: w.to_string(),
                kind: EdgeKind::Calls,
            })
            .collect();
        Ok((refs, symbol.contract.clone()))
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
        _snapshot: &Snapshot,
        _container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        Err("projection not needed".into())
    }
}

/// Fixture builder and tool-call helpers.
struct Harness;

impl Harness {
    fn sym(id: &str, rank: u64, body: &str, calls: &[&str]) -> SymbolVersion {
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
            refs: calls
                .iter()
                .map(|c| DependencyEdge {
                    to: (*c).to_string(),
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

    /// `main`: `src/demo.mock` with `sym_alpha` (calls `sym_beta`), `sym_beta`, `sym_gamma`.
    fn boot() -> (SgpServer, MemoryStore) {
        let syms = [
            Self::sym("sym_alpha", 0, "fn alpha() { sym_beta() }", &["sym_beta"]),
            Self::sym("sym_beta", 1, "fn beta() { 2 }", &[]),
            Self::sym("sym_gamma", 2, "fn gamma() { 3 }", &[]),
        ];
        let mut ctr = Container::new("ctr_demo", "mock", "module", "src/demo.mock", false);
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
        let resp = server.handle(store, &ValidatingAdapter, &req);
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

    fn write(server: &mut SgpServer, store: &mut MemoryStore, tx: u64, sid: &str, body: &str) {
        Self::call(
            server,
            store,
            "write_symbol",
            json!({ "tx_id": tx, "symbol_id": sid, "body": body }),
        );
    }

    /// `preview_tx` that must leave the tx and `main` exactly as they were.
    fn preview(server: &mut SgpServer, store: &mut MemoryStore, tx: u64) -> Value {
        let before = format!("{:?}", server.commit_engine().active_tx(tx));
        let head = Self::call(server, store, "head", json!({}))["commit_id"].clone();
        let out = Self::call(server, store, "preview_tx", json!({ "tx_id": tx }));
        assert_eq!(
            format!("{:?}", server.commit_engine().active_tx(tx)),
            before
        );
        assert!(server.commit_engine().active_tx(tx).is_some(), "tx closed");
        assert_eq!(
            Self::call(server, store, "head", json!({}))["commit_id"],
            head
        );
        assert_eq!(out["tx_alive"], true);
        out
    }

    /// Commit a one-symbol edit on `main` from a separate tx (a concurrent agent).
    fn land(server: &mut SgpServer, store: &mut MemoryStore, sid: &str, body: &str) {
        let tx = Self::begin(server, store);
        Self::write(server, store, tx, sid, body);
        let c = Self::call(server, store, "commit", json!({ "tx_id": tx }));
        assert!(c["commit_id"].is_string(), "{c:#}");
    }
}

#[test]
fn clean_tx_would_commit_and_then_commits() {
    let (mut server, mut store) = Harness::boot();
    let tx = Harness::begin(&mut server, &mut store);
    Harness::write(
        &mut server,
        &mut store,
        tx,
        "sym_gamma",
        "fn gamma() { 33 }",
    );
    let p = Harness::preview(&mut server, &mut store, tx);
    assert_eq!(p["would_commit"], true, "{p:#}");
    assert_eq!(p["base_stale"], false);
    assert_eq!(p["needs_rebase"], false);
    assert_eq!(p["diagnostics"], json!([]));
    assert_eq!(p["head_diagnostics"], Value::Null);
    assert_eq!(p["scope_collisions"], json!([]));
    assert_eq!(p["stale_contracts"], json!([]));
    assert_eq!(p["blockers"], json!([]));
    assert!(p["impacted_tests_count"].is_u64(), "{p:#}");
    assert!(p["impacted_tests_fallback_to_full"].is_boolean());
    assert_eq!(p["staged"]["symbol_writes"], 1);
    assert_eq!(p["staged"]["symbols_modified"], 1);
    assert_eq!(p["base_commit"], p["head_commit"]);
    let c = Harness::call(&mut server, &mut store, "commit", json!({ "tx_id": tx }));
    assert!(c["commit_id"].is_string(), "{c:#}");
}

#[test]
fn broken_tx_reports_diagnostics_stays_open_and_commits_once_fixed() {
    let (mut server, mut store) = Harness::boot();
    let tx = Harness::begin(&mut server, &mut store);
    Harness::write(
        &mut server,
        &mut store,
        tx,
        "sym_beta",
        "fn beta() { BROKEN }",
    );
    let p = Harness::preview(&mut server, &mut store, tx);
    assert_eq!(p["would_commit"], false, "{p:#}");
    let diags = p["diagnostics"].as_array().unwrap();
    assert!(
        diags
            .iter()
            .any(|d| d["symbol_id"] == "sym_beta" && d["message"] == "BROKEN marker in body"),
        "{p:#}"
    );
    assert_eq!(p["blockers"], json!([]));
    // The real commit agrees, and keeps the tx open too.
    let (ok, refused) = Harness::raw(&mut server, &mut store, "commit", json!({ "tx_id": tx }));
    assert!(!ok, "{refused:#}");
    Harness::write(&mut server, &mut store, tx, "sym_beta", "fn beta() { 22 }");
    let fixed = Harness::preview(&mut server, &mut store, tx);
    assert_eq!(fixed["would_commit"], true, "{fixed:#}");
    let c = Harness::call(&mut server, &mut store, "commit", json!({ "tx_id": tx }));
    assert!(c["commit_id"].is_string(), "{c:#}");
}

#[test]
fn stale_base_reports_head_moves_stale_contracts_and_head_diagnostics() {
    let (mut server, mut store) = Harness::boot();
    let tx = Harness::begin(&mut server, &mut store);
    Harness::write(
        &mut server,
        &mut store,
        tx,
        "sym_alpha",
        "fn alpha() { sym_beta() + 1 }",
    );
    // Another agent changes `beta` (a dependency of the staged `alpha`) on main.
    Harness::land(&mut server, &mut store, "sym_beta", "fn beta(x: u8) { 2 }");
    let p = Harness::preview(&mut server, &mut store, tx);
    assert_eq!(p["base_stale"], true, "{p:#}");
    assert_ne!(p["base_commit"], p["head_commit"]);
    assert_eq!(p["needs_rebase"], false, "{p:#}");
    assert_eq!(p["write_conflicts"], json!([]));
    let stale = p["stale_contracts"].as_array().unwrap();
    assert_eq!(stale.len(), 1, "{p:#}");
    assert_eq!(stale[0]["symbol_id"], "sym_beta");
    assert_eq!(stale[0]["referenced_by"], json!(["sym_alpha"]));
    assert_eq!(stale[0]["alive_at_head"], true);
    assert_ne!(stale[0]["previous_version"], stale[0]["current_version"]);
    assert_eq!(p["head_diagnostics"], json!([]), "{p:#}");
    assert_eq!(p["would_commit"], true, "{p:#}");

    let c = Harness::call(&mut server, &mut store, "commit", json!({ "tx_id": tx }));
    assert!(c["commit_id"].is_string(), "{c:#}");
}

#[test]
fn head_change_breaking_the_staged_write_shows_in_head_diagnostics() {
    let (mut server, mut store) = Harness::boot();
    let tx = Harness::begin(&mut server, &mut store);
    Harness::write(
        &mut server,
        &mut store,
        tx,
        "sym_beta",
        "fn beta() { sym_gamma() }",
    );
    // Another agent deletes `gamma`, which the staged `beta` now calls.
    let other = Harness::begin(&mut server, &mut store);
    Harness::call(
        &mut server,
        &mut store,
        "delete_symbol",
        json!({ "tx_id": other, "symbol_id": "sym_gamma" }),
    );
    Harness::call(&mut server, &mut store, "commit", json!({ "tx_id": other }));
    let p = Harness::preview(&mut server, &mut store, tx);
    assert_eq!(p["base_stale"], true, "{p:#}");
    assert_eq!(p["diagnostics"], json!([]), "valid at the tx base: {p:#}");
    let head_diags = p["head_diagnostics"].as_array().unwrap();
    assert!(
        head_diags.iter().any(|d| d["symbol_id"] == "sym_beta"
            && d["message"].as_str().unwrap().contains("sym_gamma")),
        "{p:#}"
    );
    assert_eq!(p["stale_contracts"][0]["symbol_id"], "sym_gamma", "{p:#}");
    assert_eq!(p["stale_contracts"][0]["alive_at_head"], false);
    assert_eq!(p["would_commit"], false);
    let (ok, refused) = Harness::raw(&mut server, &mut store, "commit", json!({ "tx_id": tx }));
    assert!(
        !ok,
        "commit must refuse what preview predicted: {refused:#}"
    );
    Harness::call(&mut server, &mut store, "abort", json!({ "tx_id": tx }));
}

#[test]
fn concurrent_create_of_the_same_scope_key_is_a_scope_collision() {
    let (mut server, mut store) = Harness::boot();
    let tx = Harness::begin(&mut server, &mut store);
    Harness::call(
        &mut server,
        &mut store,
        "create_symbol",
        json!({ "tx_id": tx, "path": "src/demo.mock", "body": "fn zeta() { 1 }", "symbol_id": "sym_zeta_a" }),
    );
    let other = Harness::begin(&mut server, &mut store);
    Harness::call(
        &mut server,
        &mut store,
        "create_symbol",
        json!({ "tx_id": other, "path": "src/demo.mock", "body": "fn zeta() { 2 }", "symbol_id": "sym_zeta_b" }),
    );
    Harness::call(&mut server, &mut store, "commit", json!({ "tx_id": other }));
    let p = Harness::preview(&mut server, &mut store, tx);
    assert_eq!(p["base_stale"], true);
    assert_eq!(p["would_commit"], false, "{p:#}");
    let hit = &p["scope_collisions"][0];
    assert_eq!(hit["symbol_id"], "sym_zeta_a", "{p:#}");
    assert_eq!(hit["existing"], "sym_zeta_b");
    assert_eq!(hit["key"]["display_name"], "zeta");
    assert_eq!(p["staged"]["symbols_created"], 1);
    Harness::call(&mut server, &mut store, "abort", json!({ "tx_id": tx }));
}

#[test]
fn empty_and_unknown_txs() {
    let (mut server, mut store) = Harness::boot();
    let tx = Harness::begin(&mut server, &mut store);
    let p = Harness::preview(&mut server, &mut store, tx);
    assert_eq!(p["would_commit"], false);
    assert!(
        p["blockers"][0]
            .as_str()
            .unwrap()
            .contains("nothing staged"),
        "{p:#}"
    );
    Harness::call(&mut server, &mut store, "abort", json!({ "tx_id": tx }));
    let (ok, err) = Harness::raw(
        &mut server,
        &mut store,
        "preview_tx",
        json!({ "tx_id": tx }),
    );
    assert!(!ok);
    assert!(
        err["error"].as_str().unwrap().contains("tx not found"),
        "{err:#}"
    );
    let tools = SgpServer::tool_schemas();
    assert!(
        tools
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == "preview_tx"),
        "preview_tx is listed"
    );
}

/// A genuine double edit: `preview_tx` reports the write conflict, `commit` refuses, and (issue
/// #63) `rebase_tx` fails closed instead of advancing the base past HEAD's concurrent edit. The tx
/// stays open and unchanged; aborting and redoing the edit on top of HEAD commits.
#[test]
fn write_conflict_fails_rebase_closed_and_redo_on_head_commits() {
    let (mut server, mut store) = Harness::boot();
    let tx = Harness::begin(&mut server, &mut store);
    Harness::write(&mut server, &mut store, tx, "sym_beta", "fn beta() { 200 }");
    Harness::land(&mut server, &mut store, "sym_beta", "fn beta() { 100 }");
    let p = Harness::preview(&mut server, &mut store, tx);
    assert_eq!(p["base_stale"], true, "{p:#}");
    assert_eq!(p["needs_rebase"], true, "{p:#}");
    assert_eq!(p["write_conflicts"], json!(["sym_beta"]));
    assert_eq!(p["would_commit"], false);
    assert_eq!(
        p["head_diagnostics"],
        Value::Null,
        "no HEAD rerun under conflicts"
    );
    let (ok, refused) = Harness::raw(&mut server, &mut store, "commit", json!({ "tx_id": tx }));
    assert!(!ok, "{refused:#}");

    let (ok, refused) = Harness::raw(&mut server, &mut store, "rebase_tx", json!({ "tx_id": tx }));
    let message = refused.to_string();
    assert!(
        !ok && message.contains("write conflict") && message.contains("sym_beta"),
        "a double edit must fail the rebase closed: {refused:#}"
    );
    let still = Harness::preview(&mut server, &mut store, tx);
    assert_eq!(
        still["base_stale"], true,
        "the rejected rebase left the base alone: {still:#}"
    );
    assert_eq!(still["write_conflicts"], json!(["sym_beta"]));
    let (ok, refused) = Harness::raw(&mut server, &mut store, "commit", json!({ "tx_id": tx }));
    assert!(!ok, "commit must not overwrite HEAD's edit: {refused:#}");

    Harness::call(&mut server, &mut store, "abort", json!({ "tx_id": tx }));
    let redo = Harness::begin(&mut server, &mut store);
    Harness::write(
        &mut server,
        &mut store,
        redo,
        "sym_beta",
        "fn beta() { 300 }",
    );
    let p = Harness::preview(&mut server, &mut store, redo);
    assert_eq!(p["would_commit"], true, "{p:#}");
    let c = Harness::call(&mut server, &mut store, "commit", json!({ "tx_id": redo }));
    assert!(c["commit_id"].is_string(), "{c:#}");
}
