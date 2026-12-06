//! Polyglot router + cross-language contracts + instant body grep, end to end:
//!
//! 1. ONE `SqliteStore` + ONE in-process `SgpServer` + ONE `RouterAdapter` over the REAL Rust
//!    (`adapters/rs`, real `rustc`), TypeScript (`adapters/ts`, real `tsgo`) and Python
//!    (`adapters/py`, real `python3`) sidecars, managing a Rust backend, a TS frontend and a
//!    Python analytics script bound by `@sace-contract QuoteResponse`.
//! 2. `head_bodies_fts` (`SqliteStore::grep_in_snapshot`) parity with `MemoryStore` through
//!    creates / edits / deletes / GC, plus a 5,000-symbol latency + size benchmark.
//! 3. A 32-seed polyglot DST on `MemoryStore` AND `SqliteStore`: every committed HEAD satisfies
//!    every cross-language contract, both stores agree step by step, and body grep matches.

use sace_adapter_stdio::StdioAdapter;
use sace_engine::cross_lang::{self, CanonicalType};
use sace_engine::{
    CommitEngine, CommitError, CompatClass, LanguageAdapter, MemoryStore, ObjectStore,
    RouterAdapter, SoundnessMode,
};
use sace_model::{
    Container, ContainerId, Contract, DependencyEdge, Diagnostic, EdgeKind, ProjectedContainer,
    Snapshot, SymbolId, SymbolVersion,
};
use sace_sgp::{SgpServer, ToolRequest};
use sace_sim::SplitMix64;
use sace_store_sqlite::SqliteStore;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn unique_tmp(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("sace_poly_{tag}_{}", crate::unique_suffix()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    sace_host::canonical_plain(&dir).unwrap()
}

// ── Real polyglot fixture ───────────────────────────────────────────────────────────────────

const ROOT_CARGO_TOML: &str = "[workspace]\nmembers = [\"backend\"]\nresolver = \"2\"\n";

const BACKEND_CARGO_TOML: &str =
    "[package]\nname = \"quotes\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\n";

const BACKEND_LIB_RS: &str = r"//! Pricing backend (Rust): the producer of the `QuoteResponse` wire contract.

// @sace-contract QuoteResponse producer
/// Quote returned by the pricing API.
#[derive(Debug, Clone, PartialEq)]
pub struct QuoteResponse {
    pub quote_id: String,
    pub total_cents: i64,
    pub currency: String,
    pub tags: Vec<String>,
    pub discount_code: Option<String>,
}

/// Currency of a quote.
pub fn currency_of(q: &QuoteResponse) -> &str {
    &q.currency
}
";

const WEB_API_TS: &str = r"export interface QuoteResponse {
  // @sace-contract QuoteResponse consumer
  quote_id: string;
  total_cents: number;
  currency: string;
  tags: string[];
  discount_code?: string | null;
}

export function formatTotal(q: QuoteResponse): string {
  return `${q.currency} ${(q.total_cents / 100).toFixed(2)}`;
}
";

const ANALYTICS_PY: &str = r"from dataclasses import dataclass
from typing import Optional


# @sace-contract QuoteResponse consumer
@dataclass
class QuoteResponse:
    quote_id: str
    total_cents: int
    currency: str
    tags: list[str]
    discount_code: Optional[str] = None


def revenue(quotes: list[QuoteResponse]) -> int:
    return sum(q.total_cents for q in quotes)
";

fn write_polyglot_repo(root: &Path) {
    for (rel, text) in [
        ("Cargo.toml", ROOT_CARGO_TOML),
        ("backend/Cargo.toml", BACKEND_CARGO_TOML),
        ("backend/src/lib.rs", BACKEND_LIB_RS),
        ("web/src/api.ts", WEB_API_TS),
        ("analytics/report.py", ANALYTICS_PY),
    ] {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }
}

fn spawn_polyglot_router(root: &Path, scratch: &Path) -> RouterAdapter {
    let root_s = root.to_str().unwrap().to_string();
    let scratch_s = scratch.to_str().unwrap().to_string();
    let target_s = crate::rs_adapter_e2e::check_target_dir()
        .to_str()
        .unwrap()
        .to_string();
    let rs_bin = crate::rs_adapter_e2e::adapter_bin();
    let rust = StdioAdapter::spawn_with_env(
        "rust",
        SoundnessMode::StaticSound,
        rs_bin.to_str().unwrap(),
        &[],
        &[
            ("SACE_REPO_ROOT", &root_s),
            ("SACE_RS_SCRATCH_DIR", &scratch_s),
            ("SACE_RS_TARGET_DIR", &target_s),
        ],
    )
    .expect("spawn Rust adapter");
    let ts_script = workspace_root().join("adapters/ts/dist/index.js");
    assert!(ts_script.exists(), "build adapters/ts first");
    let typescript = StdioAdapter::spawn_with_env(
        "typescript",
        SoundnessMode::StaticSound,
        "node",
        &[ts_script.to_str().unwrap()],
        &[("SACE_REPO_ROOT", &root_s), ("SACE_TS_ENGINE", "tsgo")],
    )
    .expect("spawn TS adapter");
    let py_script = workspace_root().join("adapters/py/sace_adapter_py.py");
    let python_bin = std::env::var("SACE_PYTHON").unwrap_or_else(|_| crate::default_python());
    let python = StdioAdapter::spawn_with_env(
        "python",
        SoundnessMode::DynamicPartial,
        &python_bin,
        &["-B", py_script.to_str().unwrap()],
        &[("SACE_REPO_ROOT", &root_s)],
    )
    .expect("spawn Python adapter");
    let mut router = RouterAdapter::new();
    router.register("rust", Box::new(rust));
    router.register("typescript", Box::new(typescript));
    router.register_with_mode("python", Box::new(python), SoundnessMode::DynamicPartial);
    router
}

fn find_sym<'a>(snap: &'a Snapshot, lang: &str, name: &str) -> &'a SymbolVersion {
    snap.live_symbols()
        .map(|(_, sv)| sv)
        .find(|sv| sv.language == lang && sv.display_name == name)
        .unwrap_or_else(|| panic!("no live {lang} symbol `{name}`"))
}

fn contract_edge_targets(sv: &SymbolVersion) -> BTreeSet<SymbolId> {
    sv.refs
        .iter()
        .filter(|e| e.kind == EdgeKind::CrossLangContract)
        .map(|e| e.to.clone())
        .collect()
}

struct Sgp<'a> {
    server: SgpServer,
    store: SqliteStore,
    adapter: &'a RouterAdapter,
}

impl Sgp<'_> {
    fn tool(&mut self, agent: &str, tool: &str, params: Value) -> (bool, Value) {
        let resp = self.server.handle(
            &mut self.store,
            self.adapter,
            &ToolRequest {
                session_id: agent.into(),
                tool: tool.into(),
                params,
            },
        );
        (resp.ok, resp.result)
    }

    fn ok(&mut self, agent: &str, tool: &str, params: Value) -> Value {
        let (ok, result) = self.tool(agent, tool, params);
        assert!(ok, "`{tool}` failed: {result}");
        result
    }

    fn head(&self) -> Snapshot {
        self.store.head_snapshot("main").unwrap().1
    }
}

fn diags_of(result: &Value) -> Vec<Diagnostic> {
    serde_json::from_value(result["diagnostics"].clone()).unwrap_or_default()
}

/// The whole real-sidecar story in one test (one set of warm sidecars, one DB).
#[test]
fn polyglot_rust_ts_python_contracts_in_one_db_and_one_sgp_server() {
    let tmp = unique_tmp("e2e");
    let repo = tmp.join("repo");
    write_polyglot_repo(&repo);
    let router = spawn_polyglot_router(&repo, &tmp.join("rs_scratch"));
    assert_eq!(router.language(), "polyglot");
    assert_eq!(router.soundness_mode(), SoundnessMode::DynamicPartial);
    assert_eq!(router.languages(), vec!["python", "rust", "typescript"]);

    // ── Import the whole polyglot repo into ONE snapshot ──
    let snap = router.import_repo(repo.to_str().unwrap()).unwrap();
    let langs: BTreeSet<&str> = snap
        .containers
        .values()
        .map(|c| c.language.as_str())
        .collect();
    assert_eq!(langs, BTreeSet::from(["python", "rust", "typescript"]));
    let rs_q = find_sym(&snap, "rust", "QuoteResponse").symbol_id.clone();
    let ts_q = find_sym(&snap, "typescript", "QuoteResponse")
        .symbol_id
        .clone();
    let py_q = find_sym(&snap, "python", "QuoteResponse").symbol_id.clone();
    for consumer in [&ts_q, &py_q] {
        assert_eq!(
            contract_edge_targets(&snap.symbols[consumer]),
            BTreeSet::from([rs_q.clone()]),
            "consumer `{consumer}` must carry a CrossLangContract edge to the Rust producer from commit 0"
        );
    }
    // Every tagged contract carries its canonical schema (face changes with any field change).
    assert!(
        snap.symbols[&rs_q]
            .contract
            .surface
            .contains("@sace-contract-schema [QuoteResponse:producer] { currency: String; discount_code?: String; quote_id: String; tags: Array<String>; total_cents: Int }"),
        "{}",
        snap.symbols[&rs_q].contract.surface
    );
    // Validates cleanly end to end (real rustc + tsgo + python + contract checker).
    let all: BTreeSet<SymbolId> = snap.live_symbols().map(|(id, _)| id.clone()).collect();
    router
        .validate_scoped(&snap, &all)
        .expect("fixture is valid");

    let db = tmp.join("poly.sace.db");
    let mut store = SqliteStore::open(&db, 16).unwrap();
    store.ensure_root(snap, "main").unwrap();
    let mut sgp = Sgp {
        server: SgpServer::new(2, 10).with_repo_root(&repo),
        store,
        adapter: &router,
    };

    // ── `callers` on the Rust struct returns its TypeScript AND Python consumers ──
    let callers = sgp.ok("agent-a", "callers", json!({ "symbol_id": rs_q }));
    let caller_ids: BTreeSet<String> = callers["callers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["symbol_id"].as_str().unwrap().to_string())
        .collect();
    assert!(
        caller_ids.contains(&ts_q) && caller_ids.contains(&py_q),
        "callers({rs_q}) = {caller_ids:?}"
    );
    eprintln!("[POLYGLOT] callers(rust QuoteResponse) = {caller_ids:?}");

    // ── Breaking backend change (rename) rejected although rustc alone accepts it ──
    let tx = sgp.ok("agent-a", "begin_tx", json!({}))["tx_id"]
        .as_u64()
        .unwrap();
    sgp.ok(
        "agent-a",
        "replace_in_symbol",
        json!({ "tx_id": tx, "symbol_id": rs_q, "old": "pub total_cents: i64", "new": "pub amount_cents: i64" }),
    );
    {
        // Rust on its own: real rustc accepts the renamed struct.
        let mut overlay = sgp.head();
        let mut renamed = overlay.symbols[&rs_q].clone();
        renamed.body = renamed
            .body
            .replace("pub total_cents: i64", "pub amount_cents: i64");
        let (refs, contract) = router.analyze_symbol(&overlay, &renamed).unwrap();
        renamed.refs = refs;
        renamed.contract = contract;
        renamed.rehash();
        overlay.symbols.insert(rs_q.clone(), renamed);
        let rust_only = RouterAdapter::language_slice(&overlay, "rust");
        router
            .adapter_for("rust")
            .unwrap()
            .validate_scoped(&rust_only, &BTreeSet::from([rs_q.clone()]))
            .expect("rustc alone accepts the rename");
    }
    let (ok, res) = sgp.tool("agent-a", "commit", json!({ "tx_id": tx }));
    assert!(!ok, "cross-language break must be rejected: {res}");
    let diags = diags_of(&res);
    eprintln!("[POLYGLOT] rename rejected with: {diags:#?}");
    let ts_body = sgp.head().symbols[&ts_q].body.clone();
    let py_body = sgp.head().symbols[&py_q].body.clone();
    let line_of = |body: &str, needle: &str| {
        u32::try_from(body.lines().position(|l| l.contains(needle)).unwrap() + 1).unwrap()
    };
    for (consumer, lang, body) in [(&ts_q, "typescript", &ts_body), (&py_q, "python", &py_body)] {
        let d = diags
            .iter()
            .find(|d| &d.symbol_id == consumer)
            .unwrap_or_else(|| panic!("no diagnostic on {lang} consumer: {diags:?}"));
        assert!(
            d.message.contains("has no field `total_cents`") && d.message.contains("(rust)"),
            "{d:?}"
        );
        assert_eq!(
            d.line,
            line_of(body, "total_cents"),
            "anchored at the field line: {d:?}"
        );
    }
    assert!(
        diags
            .iter()
            .all(|d| d.symbol_id == ts_q || d.symbol_id == py_q),
        "only the consumers are blamed (rustc and tsgo are clean): {diags:?}"
    );

    // ── Type change i64 -> String rejected with exact mismatch diagnostics ──
    let tx = sgp.ok("agent-a", "begin_tx", json!({}))["tx_id"]
        .as_u64()
        .unwrap();
    sgp.ok(
        "agent-a",
        "replace_in_symbol",
        json!({ "tx_id": tx, "symbol_id": rs_q, "old": "pub total_cents: i64", "new": "pub total_cents: String" }),
    );
    let (ok, res) = sgp.tool("agent-a", "commit", json!({ "tx_id": tx }));
    assert!(!ok, "type change must be rejected: {res}");
    let diags = diags_of(&res);
    assert!(
        diags.iter().any(|d| d.symbol_id == ts_q
            && d.message.contains("producer `")
            && d.message.contains("has String, consumer")
            && d.message.contains("expects Number")),
        "{diags:?}"
    );
    assert!(
        diags.iter().any(|d| d.symbol_id == py_q
            && d.message.contains("has String")
            && d.message.contains("expects Int")),
        "{diags:?}"
    );

    // ── The real native compilers still gate polyglot commits ──
    let fmt_id = find_sym(&sgp.head(), "typescript", "formatTotal")
        .symbol_id
        .clone();
    let rev_id = find_sym(&sgp.head(), "python", "revenue").symbol_id.clone();
    // Contract-consistent migration that forgets `formatTotal`: tsgo rejects `q.total_cents`.
    let tx = sgp.ok("agent-a", "begin_tx", json!({}))["tx_id"]
        .as_u64()
        .unwrap();
    for (sid, old, new) in [
        (&rs_q, "pub total_cents: i64", "pub amount_cents: i64"),
        (&ts_q, "total_cents: number", "amount_cents: number"),
        (&py_q, "total_cents: int", "amount_cents: int"),
    ] {
        sgp.ok(
            "agent-a",
            "replace_in_symbol",
            json!({ "tx_id": tx, "symbol_id": sid, "old": old, "new": new }),
        );
    }
    let (ok, res) = sgp.tool("agent-a", "commit", json!({ "tx_id": tx }));
    assert!(!ok, "tsgo must reject the stale `q.total_cents`: {res}");
    let diags = diags_of(&res);
    assert!(
        diags
            .iter()
            .any(|d| d.symbol_id == fmt_id && d.message.contains("total_cents")),
        "real tsgo diagnostic on formatTotal expected: {diags:?}"
    );
    eprintln!(
        "[POLYGLOT] tsgo rejected the half-migrated frontend: {}",
        diags[0].message
    );
    // A Rust type error: real rustc rejects it (and the contract checker sees an unknown type).
    let tx = sgp.ok("agent-a", "begin_tx", json!({}))["tx_id"]
        .as_u64()
        .unwrap();
    sgp.ok(
        "agent-a",
        "replace_in_symbol",
        json!({ "tx_id": tx, "symbol_id": rs_q, "old": "pub tags: Vec<String>", "new": "pub tags: Vec<Strng>" }),
    );
    let (ok, res) = sgp.tool("agent-a", "commit", json!({ "tx_id": tx }));
    assert!(!ok, "rustc must reject `Strng`: {res}");
    let diags = diags_of(&res);
    assert!(
        diags
            .iter()
            .any(|d| d.symbol_id == rs_q && d.message.contains("Strng")),
        "real rustc diagnostic on the struct expected: {diags:?}"
    );

    // ── Concurrent cross-language race: B adds a consumer of the OLD shape while A migrates ──
    let tx_a = sgp.ok("agent-a", "begin_tx", json!({}))["tx_id"]
        .as_u64()
        .unwrap();
    let tx_b = sgp.ok("agent-b", "begin_tx", json!({}))["tx_id"]
        .as_u64()
        .unwrap();
    let ts_ctr = sgp.head().symbols[&ts_q].container_id.clone();
    let card = sgp.ok(
        "agent-b",
        "create_symbol",
        json!({
            "tx_id": tx_b,
            "container_id": ts_ctr,
            "include_refs": true,
            // Keep the fixture directive opaque to the Rust source scanner.
            "body": concat!(
                "export interface QuoteCard {\n  // @sace-",
                "contract QuoteResponse consumer\n  quote_id: string;\n  total_cents: number;\n}"
            ),
        }),
    );
    let card_id = card["symbol_id"].as_str().unwrap().to_string();
    let card_refs: Vec<DependencyEdge> = serde_json::from_value(card["refs"].clone()).unwrap();
    assert!(
        card_refs
            .iter()
            .any(|e| e.kind == EdgeKind::CrossLangContract && e.to == rs_q),
        "the brand-new TS consumer is linked to the Rust producer at stage time: {card_refs:?}"
    );
    assert_eq!(
        card["advisory_diagnostics"],
        json!([]),
        "B is valid against its base"
    );

    // A: ONE atomic cross-language commit (Rust producer + TS consumer + TS user + Py consumer + Py user).
    for (sid, old, new) in [
        (&rs_q, "pub total_cents: i64", "pub amount_cents: i64"),
        (&ts_q, "total_cents: number", "amount_cents: number"),
        (&fmt_id, "q.total_cents", "q.amount_cents"),
        (&py_q, "total_cents: int", "amount_cents: int"),
        (&rev_id, "q.total_cents", "q.amount_cents"),
    ] {
        sgp.ok(
            "agent-a",
            "replace_in_symbol",
            json!({ "tx_id": tx_a, "symbol_id": sid, "old": old, "new": new }),
        );
    }
    let t0 = crate::bench_timer();
    let landed = sgp.ok("agent-a", "commit", json!({ "tx_id": tx_a }));
    eprintln!(
        "[POLYGLOT] atomic Rust+TS+Python commit landed in {} ms (rustc + tsgo + python + contracts): {}",
        t0.elapsed().as_millis(),
        landed["commit_id"]
    );
    let head = sgp.head();
    assert!(head.symbols[&rs_q].body.contains("pub amount_cents: i64"));
    assert!(head.symbols[&ts_q].body.contains("amount_cents: number"));
    assert!(head.symbols[&py_q].body.contains("amount_cents: int"));
    for consumer in [&ts_q, &py_q] {
        assert_eq!(
            contract_edge_targets(&head.symbols[consumer]),
            BTreeSet::from([rs_q.clone()])
        );
    }

    // B's stale commit: Phase 2 sees the producer's face moved, re-checks against HEAD -> rejected.
    let (ok, res) = sgp.tool("agent-b", "commit", json!({ "tx_id": tx_b }));
    assert!(!ok, "Agent B's stale consumer must be rejected: {res}");
    let diags = diags_of(&res);
    assert!(
        diags
            .iter()
            .any(|d| d.symbol_id == card_id && d.message.contains("has no field `total_cents`")),
        "{diags:?}"
    );
    eprintln!(
        "[POLYGLOT] concurrent stale consumer rejected: {:?}",
        diags[0].message
    );
    assert!(!sgp.head().symbols.contains_key(&card_id));

    // Instant body grep over the polyglot HEAD (FTS5 trigram path): all three languages.
    let hits = sgp.ok(
        "agent-a",
        "grep_graph",
        json!({ "pattern": "amount_cents" }),
    );
    let hit_ids: BTreeSet<String> = hits["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["symbol_id"].as_str().unwrap().to_string())
        .collect();
    assert!(
        [&rs_q, &ts_q, &py_q, &fmt_id, &rev_id]
            .iter()
            .all(|s| hit_ids.contains(*s)),
        "{hit_ids:?}"
    );
    let stale = sgp.ok("agent-a", "grep_graph", json!({ "pattern": "total_cents" }));
    assert_eq!(
        stale["hits"],
        json!([]),
        "old body text is gone from the index"
    );

    // ── Unknown language fails closed ──
    let tx = sgp.ok("agent-c", "begin_tx", json!({}))["tx_id"]
        .as_u64()
        .unwrap();
    let ctr = sgp.ok(
        "agent-c",
        "create_container",
        json!({ "tx_id": tx, "path": "legacy/PAYROLL.cbl", "language": "cobol" }),
    );
    let (ok, res) = sgp.tool(
        "agent-c",
        "create_symbol",
        json!({
            "tx_id": tx,
            "container_id": ctr["container_id"],
            "body": "PROCEDURE DIVISION.\n    DISPLAY 'PAY'.",
            "display_name": "PAYROLL",
        }),
    );
    assert!(!ok, "a cobol symbol must not be staged unchecked: {res}");
    assert!(
        res.to_string()
            .contains("no language adapter registered for `cobol`"),
        "{res}"
    );
    let mut cobol = head.symbols[&rs_q].clone();
    cobol.symbol_id = "sym_cobol_payroll".into();
    cobol.language = "cobol".into();
    cobol.rehash();
    let mut with_cobol = head.clone();
    with_cobol.symbols.insert(cobol.symbol_id.clone(), cobol);
    let err = router
        .validate_scoped(
            &with_cobol,
            &BTreeSet::from(["sym_cobol_payroll".to_string()]),
        )
        .expect_err("unknown language must fail closed");
    assert!(err[0].message.contains("no registered adapter"), "{err:?}");

    // New containers get their language from the path; polyglot parse routes by language.
    assert_eq!(
        router.language_for_path("web/src/new.tsx").as_deref(),
        Some("typescript")
    );
    assert_eq!(
        router.language_for_path("analytics/x.py").as_deref(),
        Some("python")
    );
    assert_eq!(router.language_for_path("legacy/PAYROLL.cbl"), None);
    assert!(
        router.parse_symbol("pub fn f() {}").is_err(),
        "ambiguous without a language"
    );
    let parsed = router
        .parse_symbol_in_language("rust", "pub fn f() -> i64 { 1 }")
        .unwrap();
    assert!(
        parsed.ok && parsed.display_name.as_deref() == Some("f"),
        "{parsed:?}"
    );

    // Incremental polyglot import keeps cross-language edges to producers outside the partial.
    let mut partial = router
        .import_files(
            repo.to_str().unwrap(),
            &["web/src/api.ts".to_string(), "README.md".to_string()],
        )
        .unwrap();
    assert!(
        partial
            .containers
            .values()
            .all(|c| c.language == "typescript")
    );
    router
        .link_partial_import(&sgp.head(), &mut partial)
        .unwrap();
    let re_ts = find_sym(&partial, "typescript", "QuoteResponse");
    assert_eq!(contract_edge_targets(re_ts), BTreeSet::from([rs_q.clone()]));

    let _ = fs::remove_dir_all(&tmp);
}

// ── Pure contract-engine unit checks (parsers + rules) ───────────────────────────────────────

fn tagged(id: &str, language: &str, container: &str, body: &str) -> SymbolVersion {
    let mut sv = SymbolVersion {
        symbol_id: id.into(),
        alive: true,
        language: language.into(),
        kind: "type".into(),
        display_name: id.into(),
        namespace: "type".into(),
        container_id: container.into(),
        parent_id: None,
        visibility: "exported".into(),
        body: body.into(),
        doc: String::new(),
        contract: Contract::new(language, body),
        refs: BTreeSet::new(),
        order_rank: 0,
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

fn snapshot_of(syms: Vec<SymbolVersion>) -> Snapshot {
    let mut containers = BTreeMap::new();
    let mut symbols = BTreeMap::new();
    for sv in syms {
        containers
            .entry(sv.container_id.clone())
            .or_insert_with(|| {
                let mut c = Container::new(
                    sv.container_id.clone(),
                    sv.language.clone(),
                    "module",
                    format!("{}.src", sv.container_id),
                    false,
                );
                c.members.clear();
                c
            })
            .members
            .push(sv.symbol_id.clone());
        symbols.insert(sv.symbol_id.clone(), sv);
    }
    for c in containers.values_mut() {
        c.rehash();
    }
    let mut s = Snapshot::from_maps(symbols, containers);
    cross_lang::link_all_contract_edges(&mut s);
    s.compute_id();
    s
}

#[test]
fn canonical_schema_parsers_and_compatibility_rules() {
    let rs = tagged(
        "rs",
        "rust",
        "c_rs",
        "// @sace-contract Order producer\n#[derive(Serialize)]\n#[serde(rename_all = \"camelCase\")]\npub struct Order<'a> {\n    pub order_id: u64,\n    /// note: `//` and \"#\" inside docs\n    pub line_items: Vec<Box<LineItem>>,\n    #[serde(rename = \"meta\")]\n    pub metadata: BTreeMap<String, f64>,\n    pub label: &'a str,\n    #[serde(skip)]\n    pub cache: Option<Vec<u8>>,\n    pub(crate) note: Option<String>,\n}",
    );
    let s = cross_lang::extract_schema(&rs).unwrap();
    let names: Vec<&str> = s.fields.keys().map(String::as_str).collect();
    assert_eq!(names, vec!["label", "lineItems", "meta", "note", "orderId"]);
    assert_eq!(s.fields["orderId"].ty, CanonicalType::Int);
    assert_eq!(s.fields["orderId"].line, 5);
    assert_eq!(
        s.fields["lineItems"].ty,
        CanonicalType::Array(Box::new(CanonicalType::Named("LineItem".into())))
    );
    assert_eq!(
        s.fields["meta"].ty,
        CanonicalType::Map(
            Box::new(CanonicalType::String),
            Box::new(CanonicalType::Float)
        )
    );
    assert!(s.fields["note"].optional && !s.fields["label"].optional);

    let ts = tagged(
        "ts",
        "typescript",
        "c_ts",
        "export interface Order {\n  /* @sace-contract Order consumer */\n  orderId: number;\n  readonly lineItems: Array<LineItem>;\n  meta: Record<string, number>;\n  label: string;\n  note?: string | null;\n  status:\n    | \"open\"\n    | \"closed\";\n}",
    );
    let t = cross_lang::extract_schema(&ts).unwrap();
    assert_eq!(t.fields["orderId"].ty, CanonicalType::Number);
    assert_eq!(t.fields["status"].ty, CanonicalType::String);
    assert_eq!(t.fields["status"].line, 8);
    assert!(t.fields["note"].optional);

    let py = tagged(
        "py",
        "python",
        "c_py",
        "# @sace-contract Order consumer\nclass Order(TypedDict):\n    \"\"\"An order.\"\"\"\n    order_id: int\n    tags: \"list[str]\"\n    extra: NotRequired[dict[str, Any]]\n    LIMIT: ClassVar[int] = 3\n\n    def total(self) -> int:\n        x: int = 1\n        return x\n",
    );
    let p = cross_lang::extract_schema(&py).unwrap();
    let names: Vec<&str> = p.fields.keys().map(String::as_str).collect();
    assert_eq!(names, vec!["extra", "order_id", "tags"]);
    assert!(p.fields["extra"].optional);
    assert_eq!(p.fields["order_id"].line, 4);

    // Compatibility table.
    assert!(cross_lang::types_compatible(
        &CanonicalType::Int,
        &CanonicalType::Number
    ));
    assert!(cross_lang::types_compatible(
        &CanonicalType::Number,
        &CanonicalType::Int
    ));
    assert!(cross_lang::types_compatible(
        &CanonicalType::Int,
        &CanonicalType::Float
    ));
    assert!(!cross_lang::types_compatible(
        &CanonicalType::Float,
        &CanonicalType::Int
    ));
    assert!(!cross_lang::types_compatible(
        &CanonicalType::Int,
        &CanonicalType::String
    ));
    assert!(!cross_lang::types_compatible(
        &CanonicalType::Array(Box::new(CanonicalType::Int)),
        &CanonicalType::Array(Box::new(CanonicalType::String))
    ));
    assert!(cross_lang::types_compatible(
        &CanonicalType::Named("X".into()),
        &CanonicalType::Unknown("any".into())
    ));

    // Rules: nullability, dangling, duplicate, unparseable, malformed.
    let producer = tagged(
        "p",
        "rust",
        "c1",
        "// @sace-contract Q producer\npub struct Q { pub a: Option<i64>, pub b: String }",
    );
    let consumer = tagged(
        "c",
        "typescript",
        "c2",
        "interface Q {\n  // @sace-contract Q consumer\n  a: number;\n  b: string;\n}",
    );
    let snap = snapshot_of(vec![producer.clone(), consumer.clone()]);
    let err = cross_lang::validate_cross_lang_contracts(&snap, &BTreeSet::from(["p".to_string()]))
        .unwrap_err();
    assert!(
        err.iter().any(|d| d.symbol_id == "c"
            && d.line == 3
            && d.message.contains("nullability mismatch")),
        "{err:?}"
    );

    let dangling = snapshot_of(vec![consumer.clone()]);
    let err =
        cross_lang::validate_cross_lang_contracts(&dangling, &BTreeSet::from(["c".to_string()]))
            .unwrap_err();
    assert!(
        err[0]
            .message
            .contains("dangling cross-language contract `Q`"),
        "{err:?}"
    );

    let mut dup = producer.clone();
    dup.symbol_id = "p2".into();
    dup.container_id = "c3".into();
    dup.rehash();
    let two = snapshot_of(vec![producer.clone(), dup, consumer.clone()]);
    let err = cross_lang::validate_cross_lang_contracts(&two, &BTreeSet::from(["p2".to_string()]))
        .unwrap_err();
    assert!(
        err.iter()
            .any(|d| d.symbol_id == "p2" && d.message.contains("duplicate producers")),
        "{err:?}"
    );

    let tuple = tagged(
        "t",
        "rust",
        "c4",
        "// @sace-contract T producer\npub struct T(i64);",
    );
    let tc = tagged(
        "tc",
        "python",
        "c5",
        "# @sace-contract T consumer\nclass T:\n    x: int\n",
    );
    let snap = snapshot_of(vec![tuple, tc]);
    let err = cross_lang::validate_cross_lang_contracts(&snap, &BTreeSet::from(["t".to_string()]))
        .unwrap_err();
    assert!(
        err[0].message.contains("cannot derive a canonical schema"),
        "{err:?}"
    );

    let bad = tagged(
        "bad",
        "rust",
        "c6",
        "// @sace-contract Q consmer\npub struct Q { pub a: i64 }",
    );
    let snap = snapshot_of(vec![bad]);
    let err =
        cross_lang::validate_cross_lang_contracts(&snap, &BTreeSet::from(["bad".to_string()]))
            .unwrap_err();
    assert!(err[0].message.contains("unknown role `consmer`"), "{err:?}");

    // Spacing is strict (the store-side peer lookup greps the literal `@sace-contract <Name>`),
    // and `doc` directives are rejected (the body index never sees `doc`).
    let spaced = tagged(
        "w",
        "rust",
        "c8",
        "// @sace-contract  Q producer\npub struct Q { pub a: i64 }",
    );
    let (bound, bad) = cross_lang::parse_bindings(&spaced);
    assert!(
        bound.is_empty() && bad[0].message.contains("exactly one space"),
        "{bad:?}"
    );
    let tabbed = tagged(
        "w2",
        "rust",
        "c8",
        "// @sace-contract\tQ producer\npub struct Q { pub a: i64 }",
    );
    assert!(cross_lang::parse_bindings(&tabbed).0.is_empty());
    let mut in_doc = tagged("d", "rust", "c9", "pub struct Q { pub a: i64 }");
    in_doc.doc = "@sace-contract Q producer".into();
    let (bound, bad) = cross_lang::parse_bindings(&in_doc);
    assert!(
        bound.is_empty() && bad[0].message.contains("not in `doc`"),
        "{bad:?}"
    );

    // An explicit `contract_surface` override still carries the cross-language schema, so a
    // producer's field change always moves its face.
    let router = plain_router();
    let finalized = router.finalize_contract(&producer, &Contract::new("rust", "custom surface"));
    assert!(
        finalized
            .surface
            .starts_with("custom surface\n// @sace-contract-schema [Q:producer]"),
        "{}",
        finalized.surface
    );

    // A directive inside a string literal is not a binding.
    let s = tagged(
        "s",
        "rust",
        "c7",
        "pub const X: &str = \"@sace-contract Nope producer\";",
    );
    assert!(cross_lang::contract_bindings(&s).is_empty());
}

// ── Pure in-process child adapter for parity + DST ──────────────────────────────────────────

/// Accepts any body; contract = body (so any edit changes the face), refs kept from the record.
#[derive(Debug)]
struct PlainAdapter {
    lang: &'static str,
}

impl LanguageAdapter for PlainAdapter {
    fn language(&self) -> &str {
        self.lang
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
    fn validate_scoped(
        &self,
        snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        // The router must never hand a child a foreign-language symbol.
        let foreign: Vec<Diagnostic> = to_check
            .iter()
            .filter_map(|s| snapshot.symbols.get(s))
            .filter(|sv| sv.language != self.lang)
            .map(|sv| Diagnostic {
                symbol_id: sv.symbol_id.clone(),
                line: 1,
                message: "foreign language leaked into child".into(),
                suggestion: None,
            })
            .collect();
        if foreign.is_empty() {
            Ok(())
        } else {
            Err(foreign)
        }
    }
    fn project_container(
        &self,
        _s: &Snapshot,
        _c: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        Err("not needed".into())
    }
    fn analyze_symbol(
        &self,
        _overlay: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<(BTreeSet<DependencyEdge>, Contract), String> {
        assert!(
            symbol
                .refs
                .iter()
                .all(|e| e.kind != EdgeKind::CrossLangContract),
            "router must strip contract edges before calling a child"
        );
        Ok((
            symbol.refs.clone(),
            Contract::new(self.lang, symbol.body.clone()),
        ))
    }
}

fn plain_router() -> RouterAdapter {
    RouterAdapter::new()
        .with("rust", Box::new(PlainAdapter { lang: "rust" }))
        .with("typescript", Box::new(PlainAdapter { lang: "typescript" }))
        .with("python", Box::new(PlainAdapter { lang: "python" }))
}

// ── Instant body grep: parity + benchmark ───────────────────────────────────────────────────

const GREP_PATTERNS: &[&str] = &[
    "",
    "a",
    "Zq",
    "fn ",
    "amount",
    "AMOUNT",
    "let total = amount",
    "\"foo\"",
    "\"\"",
    "€ü",
    "€üñ",
    "naïve café",
    "x AND y",
    "NEAR(",
    "*",
    "ghost_marker_zz",
    "edited_marker_42",
    "line one\nline two",
    "quote's",
];

fn grep_ids(store: &dyn ObjectStore, snap_id: &str, pattern: &str, limit: usize) -> Vec<SymbolId> {
    store
        .grep_in_snapshot(snap_id, pattern, limit)
        .unwrap()
        .into_iter()
        .map(|sv| sv.symbol_id)
        .collect()
}

fn assert_grep_parity(mem: &MemoryStore, sql: &SqliteStore, step: &str) {
    let (mc, ms) = (mem.get_ref("main").unwrap(), sql.get_ref("main").unwrap());
    let m_snap = mem.get_commit(&mc).unwrap().snapshot_id;
    let s_snap = sql.get_commit(&ms).unwrap().snapshot_id;
    // Snapshot ids differ by construction (full vs O(k) delta snapshots); live content must not.
    let live = |snap: Snapshot| -> BTreeMap<SymbolId, (String, BTreeSet<DependencyEdge>)> {
        snap.live_symbols()
            .map(|(id, sv)| (id.clone(), (sv.body.clone(), sv.refs.clone())))
            .collect()
    };
    assert_eq!(
        live(sql.get_snapshot(&s_snap).unwrap()),
        live(mem.get_snapshot(&m_snap).unwrap()),
        "{step}: stores diverged"
    );
    for p in GREP_PATTERNS {
        for limit in [usize::MAX, 3] {
            assert_eq!(
                grep_ids(sql, &s_snap, p, limit),
                grep_ids(mem, &m_snap, p, limit),
                "{step}: grep parity for {p:?} (limit {limit})"
            );
        }
    }
}

fn body_for(i: usize) -> String {
    let flavour = match i % 6 {
        0 => format!("fn f{i}() {{ let total = amount_{i} * 2; }}"),
        1 => format!("const s{i} = \"foo\" + \"\"; // quote's {i}"),
        2 => format!("def p{i}(): return 'naïve café {i}'"),
        3 => format!("€üñ symbol {i} x AND y NEAR( *"),
        4 => format!("line one\nline two {i}\nAMOUNT{i}"),
        _ => format!("Zq{i} plain body a"),
    };
    format!("{flavour}\n// filler {}", "lorem ipsum ".repeat(i % 7))
}

fn grep_root(n: usize) -> Snapshot {
    let langs = ["rust", "typescript", "python"];
    let mut syms = Vec::new();
    for i in 0..n {
        let lang = langs[i % 3];
        let mut sv = tagged(
            &format!("sym_{i:05}"),
            lang,
            &format!("ctr_{lang}_{}", i / 50),
            &body_for(i),
        );
        sv.display_name = format!("s{i}");
        sv.rehash();
        syms.push(sv);
    }
    snapshot_of(syms)
}

fn commit_on_both(
    engines: &mut [CommitEngine; 2],
    mem: &mut MemoryStore,
    sql: &mut SqliteStore,
    router: &RouterAdapter,
    writes: &[SymbolVersion],
) -> [Result<(), String>; 2] {
    let mut out: [Result<(), String>; 2] = [Ok(()), Ok(())];
    let stores: [&mut dyn ObjectStore; 2] = [mem, sql];
    for (k, store) in stores.into_iter().enumerate() {
        let engine = &mut engines[k];
        let tx = engine.begin_tx(store, "agent", "main").unwrap();
        let mut res = Ok(());
        for w in writes {
            let base = engine.active_tx(tx).unwrap().base_snapshot_id.clone();
            let fresh = store
                .get_symbol_in_snapshot(&base, &w.symbol_id)
                .unwrap()
                .is_none();
            let r = if fresh && w.alive {
                engine
                    .stage_create_symbol(store, router, tx, w.clone(), None)
                    .map(|_| ())
            } else {
                engine
                    .stage_write(store, router, tx, w.clone(), BTreeSet::new())
                    .map(|_| ())
            };
            if let Err(e) = r {
                res = Err(e.to_string());
                break;
            }
        }
        out[k] = match res {
            Ok(()) => engine
                .commit(store, router, tx)
                .map(|_| ())
                .map_err(|e: CommitError| e.to_string()),
            Err(e) => {
                let _ = engine.abort(store, tx);
                Err(e)
            }
        };
    }
    out
}

/// Two txs from the same base on each store: stage `a` in tx1 and `b` in tx2, then commit tx1,
/// then tx2. Returns `(tx1, tx2)` outcomes per store (`[memory, sqlite]`).
fn race_on_both(
    engines: &mut [CommitEngine; 2],
    mem: &mut MemoryStore,
    sql: &mut SqliteStore,
    router: &RouterAdapter,
    a: &SymbolVersion,
    b: &SymbolVersion,
) -> [(Result<(), String>, Result<(), String>); 2] {
    let stores: [&mut dyn ObjectStore; 2] = [mem, sql];
    let mut out: [(Result<(), String>, Result<(), String>); 2] =
        [(Ok(()), Ok(())), (Ok(()), Ok(()))];
    for (k, store) in stores.into_iter().enumerate() {
        let engine = &mut engines[k];
        let t1 = engine.begin_tx(store, "racer-1", "main").unwrap();
        let t2 = engine.begin_tx(store, "racer-2", "main").unwrap();
        engine
            .stage_create_symbol(store, router, t1, a.clone(), None)
            .unwrap();
        engine
            .stage_create_symbol(store, router, t2, b.clone(), None)
            .unwrap();
        let r1 = engine
            .commit(store, router, t1)
            .map(|_| ())
            .map_err(|e| e.to_string());
        let r2 = engine
            .commit(store, router, t2)
            .map(|_| ())
            .map_err(|e| e.to_string());
        out[k] = (r1, r2);
    }
    out
}

#[test]
fn body_fts_grep_parity_with_memory_store_through_edits_deletes_and_gc() {
    let router = plain_router();
    let root = grep_root(600);
    let (mut mem, _) = MemoryStore::init_with_root(root.clone(), "main");
    let mut sql = SqliteStore::open_in_memory(0).unwrap(); // no LRU: real closure slices
    sql.ensure_root(root.clone(), "main").unwrap();
    assert_grep_parity(&mem, &sql, "ensure_root");
    let mut engines = [CommitEngine::new(2), CommitEngine::new(2)];

    // Edit: the OLD body text must disappear from the index.
    let mut edited = root.symbols["sym_00000"].clone();
    edited.body = "fn edited() { edited_marker_42 }".into();
    edited.rehash();
    let r = commit_on_both(&mut engines, &mut mem, &mut sql, &router, &[edited]);
    assert!(r.iter().all(Result::is_ok), "{r:?}");
    assert_grep_parity(&mem, &sql, "edit");
    let head = sql.head_snapshot("main").unwrap().1;
    assert!(
        !grep_ids(&sql, &head.snapshot_id, "amount_0 ", usize::MAX)
            .contains(&"sym_00000".to_string()),
        "old body still indexed"
    );
    assert_eq!(
        grep_ids(&sql, &head.snapshot_id, "edited_marker_42", 10),
        vec!["sym_00000"]
    );

    // Create + delete in one commit: no ghost hits for the tombstone.
    let mut created = tagged(
        "sym_new_ghostless",
        "python",
        "ctr_python_0",
        "# fresh\nghost_marker_zz = \"€üñ\"",
    );
    created.display_name = "fresh".into();
    created.rehash();
    let deleted = root.symbols["sym_00006"].deleted();
    let r = commit_on_both(
        &mut engines,
        &mut mem,
        &mut sql,
        &router,
        &[created, deleted],
    );
    assert!(r.iter().all(Result::is_ok), "{r:?}");
    assert_grep_parity(&mem, &sql, "create+delete");
    let head = sql.head_snapshot("main").unwrap().1;
    assert!(
        !grep_ids(&sql, &head.snapshot_id, "f6()", usize::MAX).contains(&"sym_00006".to_string())
    );

    // GC compaction keeps the index coherent, and later O(k) commits keep working on it.
    sql.gc_sweep();
    mem.gc_sweep();
    assert_grep_parity(&mem, &sql, "gc_sweep");
    let mut again = root.symbols["sym_00003"].clone();
    again.body = "€üñ re-edited after gc".into();
    again.rehash();
    let r = commit_on_both(&mut engines, &mut mem, &mut sql, &router, &[again]);
    assert!(r.iter().all(Result::is_ok), "{r:?}");
    assert_grep_parity(&mem, &sql, "post-gc edit");
}

/// `VACUUM` may renumber implicit rowids; the body index keys rows by its own INTEGER PRIMARY
/// KEY, so grep stays exact after an in-place `VACUUM` + reopen, and O(k) commits continue.
#[test]
fn body_fts_survives_vacuum_and_reopen() {
    let router = plain_router();
    let root = grep_root(300);
    let dir = unique_tmp("fts_vacuum");
    let db = dir.join("vacuum.db");
    let (mut mem, _) = MemoryStore::init_with_root(root.clone(), "main");
    let mut sql = SqliteStore::open(&db, 0).unwrap();
    sql.ensure_root(root.clone(), "main").unwrap();
    let mut engines = [CommitEngine::new(2), CommitEngine::new(2)];
    let dels: Vec<SymbolVersion> = (0..40)
        .map(|i| root.symbols[&format!("sym_{i:05}")].deleted())
        .collect();
    let r = commit_on_both(&mut engines, &mut mem, &mut sql, &router, &dels);
    assert!(r.iter().all(Result::is_ok), "{r:?}");
    assert_grep_parity(&mem, &sql, "before VACUUM");
    drop(sql);
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute_batch("VACUUM")
        .unwrap();
    let mut sql = SqliteStore::open(&db, 0).unwrap();
    assert_grep_parity(&mem, &sql, "after VACUUM + reopen");
    let mut edited = root.symbols["sym_00100"].clone();
    edited.body = "after vacuum: edited_marker_42 €üñ".into();
    edited.rehash();
    let r = commit_on_both(&mut engines, &mut mem, &mut sql, &router, &[edited]);
    assert!(r.iter().all(Result::is_ok), "{r:?}");
    assert_grep_parity(&mem, &sql, "O(k) commit after VACUUM");
    let _ = fs::remove_dir_all(&dir);
}

const FRAGMENTS: &[&str] = &[
    "struct",
    "interface",
    "class",
    "type",
    "pub",
    "{",
    "}",
    "<",
    ">",
    "(",
    ")",
    "[",
    "]",
    ":",
    ";",
    ",",
    "\n",
    "'a",
    "'",
    "\"",
    "`",
    "//",
    "/*",
    "*/",
    "#",
    "#[serde(",
    "rename = \"",
    "@sace-contract",
    " ",
    "Q",
    "x",
    "Option<",
    "Vec<",
    "|",
    "?",
    "=",
    "->",
    "é",
    "€",
    "\\",
    "consumer",
    "producer",
    "@dataclass",
    "def ",
    "    ",
];

proptest::proptest! {
    #![proptest_config(proptest::prelude::ProptestConfig::with_cases(256))]

    /// The pure schema / directive readers never panic (byte-offset slicing over arbitrary,
    /// including multi-byte, input) and are deterministic.
    #[test]
    fn contract_parsers_never_panic_and_are_deterministic(
        raw in "\\PC{0,160}",
        parts in proptest::collection::vec(0..FRAGMENTS.len(), 0..64),
        lang in 0..3usize,
    ) {
        let language = ["rust", "typescript", "python"][lang];
        let structured: String = parts.iter().map(|i| FRAGMENTS[*i]).collect();
        for body in [raw.as_str(), structured.as_str()] {
            let sv = tagged("fuzz", language, "c", body);
            let first = (cross_lang::parse_bindings(&sv), cross_lang::extract_schema(&sv));
            let again = (cross_lang::parse_bindings(&sv), cross_lang::extract_schema(&sv));
            proptest::prop_assert_eq!(first, again);
            let _ = cross_lang::contract_with_schema(&sv, &sv.contract);
        }
    }
}

#[test]
fn body_fts_grep_benchmark_on_5000_symbols() {
    let router = plain_router();
    let root = grep_root(5000);
    let dir = unique_tmp("fts_bench");
    let db = dir.join("bench.db");
    let mut sql = SqliteStore::open(&db, 4).unwrap();
    sql.ensure_root(root.clone(), "main").unwrap();
    let mut engine = CommitEngine::new(2);
    // A few O(k) delta commits so HEAD is a delta snapshot (the common case).
    for i in 0..5 {
        let tx = engine.begin_tx(&mut sql, "bench", "main").unwrap();
        let mut sv = root.symbols[&format!("sym_{:05}", i * 7)].clone();
        sv.body = format!("fn bench_edit_{i}() {{ unique_needle_{i} }}");
        sv.rehash();
        engine
            .stage_write(&sql, &router, tx, sv, BTreeSet::new())
            .unwrap();
        engine.commit(&mut sql, &router, tx).unwrap();
    }
    let head = sql.head_snapshot("main").unwrap().1;
    let mem_snap = head.clone();
    let (mem, _) = MemoryStore::init_with_root(mem_snap, "main");

    let measure = |store: &dyn ObjectStore, pattern: &str, iters: u32| {
        let _ = store
            .grep_in_snapshot(&head.snapshot_id, pattern, 100)
            .unwrap();
        let t0 = crate::bench_timer();
        let mut n = 0;
        for _ in 0..iters {
            n = store
                .grep_in_snapshot(&head.snapshot_id, pattern, 100)
                .unwrap()
                .len();
        }
        (t0.elapsed().as_secs_f64() * 1000.0 / f64::from(iters), n)
    };
    for pattern in ["unique_needle_3", "naïve café 4", "AMOUNT1", "Zq4999"] {
        let (fts_ms, n) = measure(&sql, pattern, 50);
        let (mem_ms, m) = measure(&mem, pattern, 5);
        assert_eq!(n, m, "parity for {pattern:?}");
        eprintln!(
            "[BENCH] grep_in_snapshot 5,000 symbols pattern={pattern:?} hits={n}: SqliteStore FTS5 = {fts_ms:.3} ms/query vs MemoryStore scan = {mem_ms:.3} ms/query"
        );
    }
    // Two-char pattern: falls back to the streaming scan (trigrams need >= 3 chars).
    let (scan_ms, _) = measure(&sql, "Zq", 5);
    eprintln!(
        "[BENCH] grep_in_snapshot 5,000 symbols pattern=\"Zq\" (2 chars, streaming fallback) = {scan_ms:.3} ms/query"
    );

    // End to end through the SGP `grep_graph` tool (JSON + matching-line extraction included).
    let mut server = SgpServer::new(2, 10);
    for pattern in ["unique_needle_3", "AMOUNT1"] {
        let req = ToolRequest {
            session_id: "bench".into(),
            tool: "grep_graph".into(),
            params: json!({ "pattern": pattern }),
        };
        assert!(server.handle(&mut sql, &router, &req).ok);
        let t0 = crate::bench_timer();
        let mut hits = 0;
        for _ in 0..50 {
            hits = server.handle(&mut sql, &router, &req).result["hits"]
                .as_array()
                .map_or(0, Vec::len);
        }
        let ms = t0.elapsed().as_secs_f64() * 1000.0 / 50.0;
        eprintln!(
            "[BENCH] SGP grep_graph tool, 5,000 symbols, pattern={pattern:?} hits={hits}: {ms:.3} ms/call"
        );
    }

    drop(sql);
    let conn = rusqlite::Connection::open(&db).unwrap();
    let fts: i64 = conn
        .query_row(
            "SELECT (SELECT COALESCE(SUM(length(block)), 0) FROM head_bodies_fts_data) + \
                    (SELECT COUNT(*) * 16 FROM head_bodies_fts_docsize)",
            [],
            |r| r.get(0),
        )
        .unwrap_or_else(|_| {
            conn.query_row(
                "SELECT COALESCE(SUM(length(block)), 0) FROM head_bodies_fts_data",
                [],
                |r| r.get(0),
            )
            .unwrap()
        });
    let total: i64 = conn
        .query_row(
            "SELECT page_count * page_size FROM pragma_page_count(), pragma_page_size()",
            [],
            |r| r.get(0),
        )
        .unwrap();
    eprintln!(
        "[BENCH] head_bodies_fts on 5,000 symbols: ~{} KiB of a {} KiB DB (~{}%)",
        fts / 1024,
        total / 1024,
        fts * 100 / total.max(1)
    );
    let _ = fs::remove_dir_all(&dir);
}

// ── Seeded polyglot + FTS5 DST ──────────────────────────────────────────────────────────────

const FIELD_POOL: &[(&str, &str, &str, &str)] = &[
    // (name, rust, typescript, python)
    ("id", "String", "string", "str"),
    ("total", "i64", "number", "int"),
    ("ratio", "f64", "number", "float"),
    ("paid", "bool", "boolean", "bool"),
    ("tags", "Vec<String>", "string[]", "list[str]"),
    ("note", "Option<String>", "string | null", "Optional[str]"),
];

fn rust_producer(contract: &str, fields: &[(usize, bool)]) -> String {
    let mut s = format!("// @sace-contract {contract} producer\npub struct {contract} {{\n");
    for (f, wrong) in fields {
        let (name, ty, _, _) = FIELD_POOL[*f];
        let ty = if *wrong { "Vec<bool>" } else { ty };
        let _ = writeln!(s, "    pub {name}: {ty},");
    }
    s + "}"
}

fn consumer_body(lang: &str, contract: &str, fields: &[(usize, bool)]) -> String {
    let mut s = if lang == "typescript" {
        format!("export interface {contract}View {{\n  // @sace-contract {contract} consumer\n")
    } else {
        format!("# @sace-contract {contract} consumer\n@dataclass\nclass {contract}View:\n")
    };
    for (f, wrong) in fields {
        let (name, _, ts, py) = FIELD_POOL[*f];
        if lang == "typescript" {
            let ty = if *wrong { "boolean[]" } else { ts };
            let _ = writeln!(s, "  {name}: {ty};");
        } else {
            let ty = if *wrong { "list[bool]" } else { py };
            let _ = writeln!(s, "    {name}: {ty}");
        }
    }
    if lang == "typescript" {
        s.push('}');
    }
    s
}

fn pick_fields(rng: &mut SplitMix64) -> Vec<(usize, bool)> {
    let mut out: Vec<(usize, bool)> = Vec::new();
    for f in 0..FIELD_POOL.len() {
        if rng.gen_range(3) != 0 {
            out.push((f, rng.gen_range(9) == 0));
        }
    }
    if out.is_empty() {
        out.push((0, false));
    }
    out
}

#[test]
fn seeded_polyglot_contract_and_fts_dst_on_memory_and_sqlite() {
    let router = plain_router();
    let contracts = ["Quote", "Invoice", "User"];
    let mut totals = (0usize, 0usize);
    let mut races = 0usize;
    for seed in 0..32u64 {
        let mut rng = SplitMix64::new(0x5ac9_0000 + seed);
        // Root: one Rust producer + one TS and one Python consumer per contract, all valid.
        let mut syms = Vec::new();
        for c in contracts {
            let fields: Vec<(usize, bool)> = (0..4).map(|f| (f, false)).collect();
            syms.push(tagged(
                &format!("rs_{c}"),
                "rust",
                &format!("rs_{c}_ctr"),
                &rust_producer(c, &fields),
            ));
            for lang in ["typescript", "python"] {
                let mut sub: Vec<(usize, bool)> =
                    fields.iter().copied().filter(|_| rng.gen_bool()).collect();
                if sub.is_empty() {
                    sub.push((0, false));
                }
                syms.push(tagged(
                    &format!("{lang}_{c}_0"),
                    lang,
                    &format!("{lang}_{c}_ctr"),
                    &consumer_body(lang, c, &sub),
                ));
            }
        }
        // Untagged "landing" files: a consumer created there has NO stored edge path to its
        // producer, so only the engine's contract peer seeds can bring the producer into the slice.
        for lang in ["rust", "typescript", "python"] {
            syms.push(tagged(
                &format!("{lang}_landing"),
                lang,
                &format!("{lang}_landing_ctr"),
                "plain = 1",
            ));
        }
        let root = snapshot_of(syms);
        let all: BTreeSet<SymbolId> = root.live_symbols().map(|(id, _)| id.clone()).collect();
        router.validate_scoped(&root, &all).expect("root valid");

        let (mut mem, _) = MemoryStore::init_with_root(root.clone(), "main");
        let mut sql = SqliteStore::open_in_memory(0).unwrap(); // no LRU: real closure slices
        sql.ensure_root(root, "main").unwrap();
        let mut engines = [CommitEngine::new(2), CommitEngine::new(2)];
        let mut next_id = 1;

        for step in 0..12 {
            // Interleaved race: two txs from the same base each create the FIRST producer of a
            // brand-new contract in different files (no shared edge, dep or scope). Exactly one
            // may land; the other must be rejected on BOTH stores (Phase 2 guard (f)).
            if rng.gen_range(3) == 0 {
                let name = format!("New{seed}x{step}");
                let fields = vec![(0, false), (1, false)];
                let a = tagged(
                    &format!("rs_new{step}a"),
                    "rust",
                    "rust_landing_ctr",
                    &rust_producer(&name, &fields),
                );
                let b = tagged(
                    &format!("rs_new{step}b"),
                    "rust",
                    "rs_Quote_ctr",
                    &rust_producer(&name, &fields),
                );
                let outcomes = race_on_both(&mut engines, &mut mem, &mut sql, &router, &a, &b);
                for (k, (ra, rb)) in outcomes.iter().enumerate() {
                    assert!(
                        ra.is_ok(),
                        "seed {seed} step {step} store {k}: first producer must land: {ra:?}"
                    );
                    assert!(
                        rb.as_ref().is_err_and(|e| e.contains("validation failed")),
                        "seed {seed} step {step} store {k}: concurrent duplicate producer must be rejected: {rb:?}"
                    );
                }
                races += 1;
            }
            let head = mem.head_snapshot_for_test();
            let c = contracts[rng.gen_range(contracts.len())];
            let writes: Vec<SymbolVersion> = match rng.gen_range(6) {
                // A brand-new contract: producer AND consumer created together in one tx, each in
                // a file with no edge to the other.
                5 => {
                    let name = format!("Pair{seed}x{step}");
                    let fields = pick_fields(&mut rng);
                    let p = tagged(
                        &format!("rs_pair{step}"),
                        "rust",
                        "rust_landing_ctr",
                        &rust_producer(&name, &fields),
                    );
                    let mut c2 = tagged(
                        &format!("python_pair{step}"),
                        "python",
                        "python_landing_ctr",
                        &consumer_body("python", &name, &fields),
                    );
                    c2.display_name = format!("{name}View");
                    vec![p, c2]
                }
                // Producer edit (possibly breaking).
                0 | 1 => {
                    let mut p = head.symbols[&format!("rs_{c}")].clone();
                    p.body = rust_producer(c, &pick_fields(&mut rng));
                    vec![p]
                }
                // Consumer edit (possibly asking for absent / wrongly typed fields).
                2 => {
                    let ids: Vec<&SymbolId> = head
                        .live_symbols()
                        .filter(|(id, _)| id.contains(&format!("_{c}_")) && !id.starts_with("rs_"))
                        .map(|(id, _)| id)
                        .collect();
                    if ids.is_empty() {
                        continue;
                    }
                    let mut sv = head.symbols[ids[rng.gen_range(ids.len())]].clone();
                    sv.body = consumer_body(&sv.language.clone(), c, &pick_fields(&mut rng));
                    vec![sv]
                }
                // Brand-new consumer (must be linked to the producer through peer seeds).
                3 => {
                    let lang = if rng.gen_bool() {
                        "typescript"
                    } else {
                        "python"
                    };
                    let ctr = if rng.gen_bool() {
                        format!("{lang}_landing_ctr")
                    } else {
                        format!("{lang}_{c}_ctr")
                    };
                    let mut sv = tagged(
                        &format!("{lang}_{c}_{next_id}"),
                        lang,
                        &ctr,
                        &consumer_body(lang, c, &pick_fields(&mut rng)),
                    );
                    sv.display_name = format!("{c}View{next_id}");
                    sv.rehash();
                    next_id += 1;
                    vec![sv]
                }
                // Atomic migration: producer + every consumer to one new shape (always valid).
                _ => {
                    let fields: Vec<(usize, bool)> = pick_fields(&mut rng)
                        .into_iter()
                        .map(|(f, _)| (f, false))
                        .collect();
                    let mut out = Vec::new();
                    let mut p = head.symbols[&format!("rs_{c}")].clone();
                    p.body = rust_producer(c, &fields);
                    out.push(p);
                    for (id, sv) in head.live_symbols() {
                        if id.contains(&format!("_{c}_")) && !id.starts_with("rs_") {
                            let mut s = sv.clone();
                            s.body = consumer_body(&sv.language, c, &fields);
                            out.push(s);
                        }
                    }
                    out
                }
            };
            let writes: Vec<SymbolVersion> = writes
                .into_iter()
                .map(|mut w| {
                    w.rehash();
                    w
                })
                .collect();
            let [rm, rs] = commit_on_both(&mut engines, &mut mem, &mut sql, &router, &writes);
            assert_eq!(
                rm.is_ok(),
                rs.is_ok(),
                "seed {seed} step {step}: stores disagree: {rm:?} vs {rs:?}"
            );
            if rm.is_ok() {
                totals.0 += 1;
            } else {
                totals.1 += 1;
            }
            // Soundness: every committed HEAD satisfies every cross-language contract globally.
            let head = mem.head_snapshot_for_test();
            let live: BTreeSet<SymbolId> = head.live_symbols().map(|(id, _)| id.clone()).collect();
            if let Err(d) = cross_lang::validate_cross_lang_contracts(&head, &live) {
                panic!("seed {seed} step {step}: committed HEAD violates a contract: {d:?}");
            }
            // Linking: every live consumer points at exactly its contract's live producer.
            for sv in head.live_symbols().map(|(_, sv)| sv) {
                if let Some(b) = cross_lang::contract_bindings(sv)
                    .into_iter()
                    .find(|b| b.role == cross_lang::ContractRole::Consumer)
                {
                    let producers: BTreeSet<SymbolId> = head
                        .live_symbols()
                        .filter(|(_, p)| {
                            cross_lang::contract_bindings(p).iter().any(|pb| {
                                pb.name == b.name && pb.role == cross_lang::ContractRole::Producer
                            })
                        })
                        .map(|(id, _)| id.clone())
                        .collect();
                    assert_eq!(producers.len(), 1, "seed {seed} step {step}: {}", b.name);
                    assert_eq!(contract_edge_targets(sv), producers);
                }
            }
            assert_grep_parity(&mem, &sql, &format!("seed {seed} step {step}"));
        }
    }
    eprintln!(
        "[DST] polyglot contracts: 32 seeds x 12 steps: {} commits landed, {} rejected, {races} interleaved duplicate-producer races caught",
        totals.0, totals.1
    );
    assert!(races > 0);
    assert!(
        totals.0 > 0 && totals.1 > 0,
        "DST must exercise both outcomes: {totals:?}"
    );
}

/// `MemoryStore` HEAD of `main` (test convenience).
trait HeadSnapshot {
    fn head_snapshot_for_test(&self) -> Snapshot;
}

impl HeadSnapshot for MemoryStore {
    fn head_snapshot_for_test(&self) -> Snapshot {
        let c = self.get_commit(&self.get_ref("main").unwrap()).unwrap();
        self.get_snapshot(&c.snapshot_id).unwrap()
    }
}
