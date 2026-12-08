//! End-to-end integration tests driving BOTH the native Go TypeScript 7 compiler (`tsgo`)
//! AND TS 5.8 (`tsc`) from the Rust `sace-engine` engine + persistent `SqliteStore` + `sace-sgp`!

use sace_adapter_stdio::StdioAdapter;
use sace_engine::{
    CommitEngine, CommitError, LanguageAdapter, MemoryStore, MergeEngine, MergeOutcome,
    ObjectStore, SoundnessMode,
};
use sace_model::{Contract, DependencyEdge, EdgeKind, SymbolId, SymbolVersion};
use sace_store_sqlite::SqliteStore;
use std::collections::BTreeSet;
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

fn spawn_ts_adapter_with_engine(engine: &str) -> StdioAdapter {
    let script = workspace_root().join("adapters/ts/dist/index.js");
    assert!(
        script.exists(),
        "build adapters/ts first: missing {}",
        script.display()
    );
    // Pass engine via `env` cleanly!
    StdioAdapter::spawn(
        "typescript",
        SoundnessMode::StaticSound,
        "env",
        &[
            &format!("SACE_TS_ENGINE={engine}"),
            "node",
            script.to_str().unwrap(),
        ],
    )
    .expect("spawn TS adapter sidecar")
}

fn write_fixture_repo(dir: &Path) {
    fs::create_dir_all(dir.join("src/billing")).unwrap();

    fs::write(
        dir.join("src/money.ts"),
        r#"export interface Money {
  cents: number;
  currency: "USD" | "EUR";
}

export const Money = {
  usd(cents: number): Money {
    return { cents, currency: "USD" };
  },
};
"#,
    )
    .unwrap();

    fs::write(
        dir.join("src/billing/tax.ts"),
        r#"import { Money } from "../money.js";

export function calculateTax(amount: number, rate: number): Money {
  return Money.usd(Math.round(amount * rate));
}

export function applyDiscount(price: Money, pct: number): Money {
  return { cents: Math.round(price.cents * (1 - pct)), currency: price.currency };
}
"#,
    )
    .unwrap();

    fs::write(
        dir.join("src/checkout.ts"),
        r#"import { Money } from "./money.js";
import { applyDiscount, calculateTax } from "./billing/tax.js";

export function checkoutTotal(subtotalCents: number): Money {
  const base: Money = Money.usd(subtotalCents);
  const discounted: Money = applyDiscount(base, 0.1);
  const tax: Money = calculateTax(discounted.cents, 0.08);
  return { cents: discounted.cents + tax.cents, currency: base.currency };
}
"#,
    )
    .unwrap();
}

fn find_sym<'a>(snap: &'a sace_model::Snapshot, name: &str, ns: &str) -> &'a SymbolVersion {
    snap.live_symbols()
        .map(|(_, sv)| sv)
        .find(|sv| sv.display_name == name && sv.namespace == ns)
        .unwrap_or_else(|| panic!("symbol `{name}` ({ns}) not found"))
}

#[test]
fn tsgo_vs_tsc_differential_check_and_latency_benchmark() {
    let tsgo = spawn_ts_adapter_with_engine("tsgo");
    let tsc = spawn_ts_adapter_with_engine("tsc");

    let tmp = std::env::temp_dir().join(format!("sace_tsgo_diff_{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    write_fixture_repo(&tmp);

    let snap = tsgo.import_repo(tmp.to_str().unwrap()).unwrap();
    let all_ids: BTreeSet<SymbolId> = snap.live_symbols().map(|(id, _)| id.clone()).collect();

    // Warmup + measure `tsgo` (Go TypeScript 7) vs `tsc` (JS TypeScript 5.8)
    tsgo.validate_scoped(&snap, &all_ids)
        .expect("tsgo warm pass");
    tsc.validate_scoped(&snap, &all_ids).expect("tsc warm pass");

    let t_tsgo = crate::bench_timer();
    for _ in 0..3 {
        tsgo.validate_scoped(&snap, &all_ids).unwrap();
    }
    let avg_tsgo_ms = t_tsgo.elapsed().as_millis() / 3;

    let t_tsc = crate::bench_timer();
    for _ in 0..3 {
        tsc.validate_scoped(&snap, &all_ids).unwrap();
    }
    let avg_tsc_ms = t_tsc.elapsed().as_millis() / 3;

    eprintln!(
        "[BENCH] validate_scoped avg: tsgo (Go TS7) = {avg_tsgo_ms} ms vs tsc (JS TS5) = {avg_tsc_ms} ms"
    );

    // Differential check on a BROKEN symbol: BOTH tsgo and tsc must reject and anchor to the exact symbol_id!
    let mut broken = snap.clone();
    let tax_id = find_sym(&snap, "calculateTax", "value").symbol_id.clone();
    broken.symbols.get_mut(&tax_id).unwrap().body =
        r#"export function calculateTax(amount: number, rate: number): Money {
  return "not-money";
}"#
        .into();
    broken.symbols.get_mut(&tax_id).unwrap().rehash();
    broken.compute_id();

    let mut check_tax = BTreeSet::new();
    check_tax.insert(tax_id.clone());

    let err_tsgo = tsgo
        .validate_scoped(&broken, &check_tax)
        .expect_err("tsgo must catch type error");
    let err_tsc = tsc
        .validate_scoped(&broken, &check_tax)
        .expect_err("tsc must catch type error");
    assert!(
        err_tsgo.iter().any(|d| d.symbol_id == tax_id),
        "tsgo diags: {err_tsgo:?}"
    );
    assert!(
        err_tsc.iter().any(|d| d.symbol_id == tax_id),
        "tsc diags: {err_tsc:?}"
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn tsgo_import_project_roundtrip_on_persistent_sqlite_store() {
    let adapter = spawn_ts_adapter_with_engine("tsgo");
    let tmp = std::env::temp_dir().join(format!("sace_tsgo_rt_{}", std::process::id()));
    let repo_dir = tmp.join("repo");
    let proj_dir = tmp.join("projected");
    let db_path = tmp.join("sace.db");
    let _ = fs::remove_dir_all(&tmp);
    write_fixture_repo(&repo_dir);

    let snap1 = adapter.import_repo(repo_dir.to_str().unwrap()).unwrap();
    assert_eq!(snap1.containers.len(), 3);

    // Persist into real SQLite WAL store with small cache cap = 2, then reload from disk!
    {
        let mut store = SqliteStore::open(&db_path, 2).unwrap();
        store.ensure_root(snap1.clone(), "main").unwrap();
    }
    let store = SqliteStore::open(&db_path, 2).unwrap();
    let (_, reloaded) = store.head_snapshot("main").unwrap();
    assert_eq!(reloaded.snapshot_id, snap1.snapshot_id);

    // Value+type coexistence (`const Money` + `interface Money`)
    let money_val = find_sym(&reloaded, "Money", "value");
    let money_type = find_sym(&reloaded, "Money", "type");
    assert_ne!(money_val.scope_key(), money_type.scope_key());

    // Project every container one-way to disk & re-import (round-trip oracle!)
    for ctr_id in reloaded.containers.keys() {
        let proj = adapter.project_container(&reloaded, ctr_id).unwrap();
        for (rel_path, content) in proj.files {
            let out_path = proj_dir.join(&rel_path);
            fs::create_dir_all(out_path.parent().unwrap()).unwrap();
            fs::write(&out_path, &content).unwrap();
        }
    }

    let snap2 = adapter.import_repo(proj_dir.to_str().unwrap()).unwrap();
    assert_eq!(reloaded.symbols.len(), snap2.symbols.len());
    for (sid, sv1) in &reloaded.symbols {
        let sv2 = &snap2.symbols[sid];
        assert_eq!(sv1.body_hash, sv2.body_hash);
        assert_eq!(sv1.refs, sv2.refs);
    }

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn tsgo_concurrent_same_file_edits_and_breaking_contract_skew_caught() {
    let adapter = spawn_ts_adapter_with_engine("tsgo");
    let tmp = std::env::temp_dir().join(format!("sace_tsgo_conc_{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    write_fixture_repo(&tmp);

    let root_snap = adapter.import_repo(tmp.to_str().unwrap()).unwrap();
    let mut store = SqliteStore::open_in_memory(4).unwrap();
    store.ensure_root(root_snap.clone(), "main").unwrap();
    let mut engine = CommitEngine::new(1);

    let tax_id = find_sym(&root_snap, "calculateTax", "value")
        .symbol_id
        .clone();
    let disc_id = find_sym(&root_snap, "applyDiscount", "value")
        .symbol_id
        .clone();
    let checkout_id = find_sym(&root_snap, "checkoutTotal", "value")
        .symbol_id
        .clone();

    // Part A: Two agents concurrently edit DIFFERENT functions in `src/billing/tax.ts`
    let tx_a = engine.begin_tx(&mut store, "agent-A", "main").unwrap();
    let tx_b = engine.begin_tx(&mut store, "agent-B", "main").unwrap();

    let mut tax_v2 = root_snap.symbols[&tax_id].clone();
    tax_v2.body = r"export function calculateTax(amount: number, rate: number): Money {
  const raw = amount * rate;
  return Money.usd(Math.ceil(raw));
}"
    .into();
    engine
        .stage_write(&store, &adapter, tx_a, tax_v2, BTreeSet::new())
        .unwrap();

    let mut disc_v2 = root_snap.symbols[&disc_id].clone();
    disc_v2.body = r"export function applyDiscount(price: Money, pct: number): Money {
  const factor = Math.max(0, 1 - pct);
  return { cents: Math.round(price.cents * factor), currency: price.currency };
}"
    .into();
    engine
        .stage_write(&store, &adapter, tx_b, disc_v2, BTreeSet::new())
        .unwrap();

    engine
        .commit(&mut store, &adapter, tx_a)
        .expect("Agent A edit in tax.ts lands");
    engine
        .commit(&mut store, &adapter, tx_b)
        .expect("Agent B concurrent edit in tax.ts lands");

    // Part B: Breaking contract skew caught by Phase 2 + real `tsgo`!
    let (_, snap_mid) = store.head_snapshot("main").unwrap();
    let tx_c = engine.begin_tx(&mut store, "agent-C", "main").unwrap();
    let tx_d = engine.begin_tx(&mut store, "agent-D", "main").unwrap();

    let mut tax_break = snap_mid.symbols[&tax_id].clone();
    tax_break.body = r"export function calculateTax(amount: Money, rate: number): Money {
  return Money.usd(Math.round(amount.cents * rate));
}"
    .into();
    tax_break.contract = Contract::new(
        "typescript",
        "function calculateTax: (amount: Money, rate: number) => Money",
    );

    let mut checkout_fixed = snap_mid.symbols[&checkout_id].clone();
    checkout_fixed.body = r"export function checkoutTotal(subtotalCents: number): Money {
  const base: Money = Money.usd(subtotalCents);
  const discounted: Money = applyDiscount(base, 0.1);
  const tax: Money = calculateTax(discounted, 0.08);
  return { cents: discounted.cents + tax.cents, currency: base.currency };
}"
    .into();
    engine
        .stage_write(&store, &adapter, tx_c, tax_break, BTreeSet::new())
        .unwrap();
    engine
        .stage_write(&store, &adapter, tx_c, checkout_fixed, BTreeSet::new())
        .unwrap();

    let checkout_ctr = snap_mid.symbols[&checkout_id].container_id.clone();
    let mut quote_refs = BTreeSet::new();
    quote_refs.insert(DependencyEdge {
        to: tax_id.clone(),
        kind: EdgeKind::Calls,
    });
    quote_refs.insert(DependencyEdge {
        to: find_sym(&snap_mid, "Money", "type").symbol_id.clone(),
        kind: EdgeKind::TypeRef,
    });
    let mut quick_quote = SymbolVersion {
        symbol_id: "sym_quick_quote".into(),
        alive: true,
        language: "typescript".into(),
        kind: "function".into(),
        display_name: "quickQuote".into(),
        namespace: "value".into(),
        container_id: checkout_ctr.clone(),
        parent_id: None,
        visibility: "exported".into(),
        body: r"export function quickQuote(cents: number): Money {
  return calculateTax(cents, 0.05);
}"
        .into(),
        doc: String::new(),
        contract: Contract::new(
            "typescript",
            "function quickQuote: (cents: number) => Money",
        ),
        refs: quote_refs,
        order_rank: 99,
        body_hash: String::new(),
        version_hash: String::new(),
        body_commit: String::new(),
        meta_commit: String::new(),
        last_commit: String::new(),
        sym_ver: 0,
        source_line: None,
    };
    quick_quote.rehash();
    engine
        .stage_write(
            &store,
            &adapter,
            tx_d,
            quick_quote,
            [checkout_ctr].into_iter().collect(),
        )
        .unwrap();

    engine
        .commit(&mut store, &adapter, tx_c)
        .expect("Agent C breaking change + caller fix lands");

    let err = engine
        .commit(&mut store, &adapter, tx_d)
        .expect_err("Agent D stale caller MUST be rejected by real tsgo!");
    match err {
        CommitError::ValidationFailed(diags) => {
            assert!(
                diags
                    .iter()
                    .any(|d| d.symbol_id == "sym_quick_quote" && d.message.contains("Money")),
                "expected tsgo diagnostic anchored to `sym_quick_quote`, got: {diags:?}"
            );
        }
        other => panic!("expected ValidationFailed from real tsgo, got: {other:?}"),
    }

    let (_, head_snap) = store.head_snapshot("main").unwrap();
    let all_ids: BTreeSet<SymbolId> = head_snap.live_symbols().map(|(id, _)| id.clone()).collect();
    adapter.validate_scoped(&head_snap, &all_ids).unwrap();

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn tsgo_three_way_merge_succeeds_cleanly() {
    let adapter = spawn_ts_adapter_with_engine("tsgo");
    let tmp = std::env::temp_dir().join(format!("sace_tsgo_merge_{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    write_fixture_repo(&tmp);

    let root_snap = adapter.import_repo(tmp.to_str().unwrap()).unwrap();
    let (mut store, root_cid) = MemoryStore::init_with_root(root_snap.clone(), "main");
    for b in ["b1", "b2", "b3"] {
        store.cas_ref(b, None, root_cid.clone()).unwrap();
    }
    let mut engine = CommitEngine::new(1);

    let tax_id = find_sym(&root_snap, "calculateTax", "value")
        .symbol_id
        .clone();
    let disc_id = find_sym(&root_snap, "applyDiscount", "value")
        .symbol_id
        .clone();
    let checkout_id = find_sym(&root_snap, "checkoutTotal", "value")
        .symbol_id
        .clone();

    let tx1 = engine.begin_tx(&mut store, "a1", "b1").unwrap();
    let mut s1 = root_snap.symbols[&tax_id].clone();
    s1.body = "export function calculateTax(amount: number, rate: number): Money {\n  return Money.usd(Math.floor(amount * rate));\n}".into();
    engine
        .stage_write(&store, &adapter, tx1, s1, BTreeSet::new())
        .unwrap();
    let c1 = engine.commit(&mut store, &adapter, tx1).unwrap().commit_id;

    let tx2 = engine.begin_tx(&mut store, "a2", "b2").unwrap();
    let mut s2 = root_snap.symbols[&disc_id].clone();
    s2.body = "export function applyDiscount(price: Money, pct: number): Money {\n  return { cents: Math.floor(price.cents * (1 - pct)), currency: price.currency };\n}".into();
    engine
        .stage_write(&store, &adapter, tx2, s2, BTreeSet::new())
        .unwrap();
    let c2 = engine.commit(&mut store, &adapter, tx2).unwrap().commit_id;

    let tx3 = engine.begin_tx(&mut store, "a3", "b3").unwrap();
    let mut s3 = root_snap.symbols[&checkout_id].clone();
    s3.body = "export function checkoutTotal(subtotalCents: number): Money {\n  const base: Money = Money.usd(subtotalCents);\n  const d: Money = applyDiscount(base, 0.15);\n  const t: Money = calculateTax(d.cents, 0.07);\n  return { cents: d.cents + t.cents, currency: base.currency };\n}".into();
    engine
        .stage_write(&store, &adapter, tx3, s3, BTreeSet::new())
        .unwrap();
    let c3 = engine.commit(&mut store, &adapter, tx3).unwrap().commit_id;

    let merged = MergeEngine::merge_commits(&store, &adapter, &[c1, c2, c3]).unwrap();
    assert!(
        matches!(merged, MergeOutcome::Merged(_)),
        "expected clean 3-way tsgo merge, got: {merged:?}"
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn imported_typescript_layout_keeps_preexisting_error_out_of_merge_preview() {
    let scratch = sace_host::ScratchDir::new("sace-ts-merge-layout").unwrap();
    let root = scratch.path().join("repo");
    fs::create_dir(&root).unwrap();
    fs::write(
        root.join("tsconfig.json"),
        r#"{"compilerOptions":{"strict":true,"target":"ES2022"},"include":["*.ts"]}"#,
    )
    .unwrap();
    let edits = "export function left(): number { return 1; }\n\nexport function right(): number { return 2; }\n";
    let untouched = "export class Untouched {\n    getValue(): number {\n        return 'baseline';\n    }\n}\n";
    fs::write(root.join("edits.ts"), edits).unwrap();
    fs::write(root.join("untouched.ts"), untouched).unwrap();
    let modules = workspace_root().join("adapters/ts/node_modules");
    if modules.is_dir() {
        crate::symlink(&modules, root.join("node_modules"));
    }
    let adapter = sace_adapter_ts::TsAdapter::with_repo_root(root.clone());
    let initial = adapter.import_repo(root.to_str().unwrap()).unwrap();
    let method = find_sym(&initial, "Untouched.getValue", "value");
    let untouched_id = &method.container_id;
    let baseline = adapter
        .validate_scoped(&initial, &BTreeSet::from([method.symbol_id.clone()]))
        .expect_err("the untouched file must contain a real baseline type error");
    assert!(
        baseline.iter().any(|diag| diag.message.contains("TS2322")),
        "{baseline:?}"
    );

    let mut store = SqliteStore::open(scratch.path().join("merge.db"), 2).unwrap();
    store.ensure_root(initial.clone(), "main").unwrap();
    let base = store.get_ref("main").unwrap();
    let mut engine = CommitEngine::new(1);
    let mut commits = Vec::new();
    for (name, old, new) in [
        ("left", "return 1;", "return 3;"),
        ("right", "return 2;", "return 4;"),
    ] {
        store.cas_ref(name, None, base.clone()).unwrap();
        let tx = engine.begin_tx(&mut store, name, name).unwrap();
        let mut edit = find_sym(&initial, name, "value").clone();
        edit.body = edit.body.replace(old, new);
        engine
            .stage_write(&store, &adapter, tx, edit, BTreeSet::new())
            .unwrap();
        commits.push(engine.commit(&mut store, &adapter, tx).unwrap().commit_id);
    }

    let outcome = MergeEngine::merge_commits(&store, &adapter, &commits).unwrap();
    let MergeOutcome::Merged(merged) = outcome else {
        panic!("the preview should accept both edits, got {outcome:?}");
    };
    assert_eq!(
        merged.containers[untouched_id],
        initial.containers[untouched_id]
    );
    let untouched_projection = adapter.project_container(&merged, untouched_id).unwrap();
    assert_eq!(untouched_projection.files["untouched.ts"], untouched);
    let left = find_sym(&merged, "left", "value");
    let edited = adapter
        .project_container(&merged, &left.container_id)
        .unwrap();
    assert_eq!(
        edited.files["edits.ts"],
        edits
            .replace("return 1;", "return 3;")
            .replace("return 2;", "return 4;"),
    );
    assert_eq!(store.get_ref("main").unwrap(), base);
}

/// Angular templates <-> TypeScript `@Component` classes (#64), polyglot, on one `SqliteStore`
/// and one `SgpServer`: `callers` on a component class finds the template blocks binding to it
/// (`(click)="onSave()"`) and rendering it (`<app-asset-card>`), and a template block created
/// and committed through SGP links to the component its new child tag names.
mod angular_bridge {
    use sace_engine::{
        CompatClass, LanguageAdapter, ObjectStore, ParsedSymbol, RouterAdapter, SoundnessMode,
    };
    use sace_model::{
        Container, ContainerId, Contract, DependencyEdge, Diagnostic, EdgeKind, ProjectedContainer,
        Snapshot, SymbolId, SymbolVersion,
    };
    use sace_sgp::{SgpServer, ToolRequest};
    use sace_store_sqlite::SqliteStore;
    use serde_json::{Value, json};
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs;
    use std::path::PathBuf;

    const TPL: &str = "src/app/asset-list/asset-list.component.html";

    fn unique_tmp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("sace_ng_{tag}_{}", crate::unique_suffix()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        sace_host::canonical_plain(&dir).unwrap()
    }

    fn tagged(id: &str, language: &str, container: &str, body: &str) -> SymbolVersion {
        let mut sv = SymbolVersion {
            symbol_id: id.into(),
            alive: true,
            language: language.into(),
            kind: "class".into(),
            display_name: id.into(),
            namespace: "both".into(),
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

    fn contract_edge_targets(sv: &SymbolVersion) -> BTreeSet<SymbolId> {
        sv.refs
            .iter()
            .filter(|e| e.kind == EdgeKind::CrossLangContract)
            .map(|e| e.to.clone())
            .collect()
    }

    /// TypeScript child stand-in: refs kept as staged, contract = body, always valid.
    #[derive(Debug)]
    struct TsPlain;

    impl LanguageAdapter for TsPlain {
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
        fn classify_compat(&self, old: &Contract, new: &Contract) -> CompatClass {
            if old.contract_hash == new.contract_hash {
                CompatClass::Identical
            } else {
                CompatClass::Breaking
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
            Ok((
                symbol.refs.clone(),
                Contract::new("typescript", symbol.body.clone()),
            ))
        }
    }

    struct Sgp<'a> {
        server: SgpServer,
        store: SqliteStore,
        adapter: &'a RouterAdapter,
    }

    impl Sgp<'_> {
        fn ok(&mut self, agent: &str, tool: &str, params: Value) -> Value {
            let resp = self.server.handle(
                &mut self.store,
                self.adapter,
                &ToolRequest {
                    session_id: agent.into(),
                    tool: tool.into(),
                    params,
                },
            );
            assert!(resp.ok, "`{tool}` failed: {}", resp.result);
            resp.result
        }

        fn head(&self) -> Snapshot {
            let c = self
                .store
                .get_commit(&self.store.get_ref("main").unwrap())
                .unwrap();
            self.store.get_snapshot(&c.snapshot_id).unwrap()
        }
    }

    /// HTML child stand-in emitting the HTML adapter's Angular keys (`ng-selector:<tag>` per
    /// hyphenated tag, `ng-member:<path>:<handler>` per `(event)="handler(...)"`).
    #[derive(Debug)]
    struct NgHtmlStub {
        seeds: bool,
    }

    fn keys(path: &str, body: &str) -> BTreeSet<DependencyEdge> {
        let unresolved = |to: String| DependencyEdge {
            to,
            kind: EdgeKind::Unresolved,
        };
        let mut out = BTreeSet::new();
        for (i, _) in body.match_indices('<') {
            let tag: String = body[i + 1..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '-')
                .collect();
            if tag.contains('-') {
                out.insert(unresolved(format!("ng-selector:{tag}")));
            }
        }
        for (i, _) in body.match_indices(")=\"") {
            let name: String = body[i + 3..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if !name.is_empty() {
                out.insert(unresolved(format!("ng-member:{path}:{name}")));
            }
        }
        out
    }

    impl LanguageAdapter for NgHtmlStub {
        fn language(&self) -> &'static str {
            "html"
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
            _snapshot: &Snapshot,
            _to_check: &BTreeSet<SymbolId>,
        ) -> Result<(), Vec<Diagnostic>> {
            Ok(())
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
            overlay: &Snapshot,
            symbol: &SymbolVersion,
        ) -> Result<(BTreeSet<DependencyEdge>, Contract), String> {
            let path = overlay
                .containers
                .get(&symbol.container_id)
                .map_or("", |c| c.path_meta.as_str());
            Ok((keys(path, &symbol.body), Contract::new("html", "element")))
        }
        fn parse_symbol(&self, body: &str) -> Result<ParsedSymbol, String> {
            let tag: String = body
                .trim_start()
                .trim_start_matches('<')
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '-')
                .collect();
            Ok(ParsedSymbol {
                ok: true,
                kind: Some("element".into()),
                display_name: Some(tag),
                ..ParsedSymbol::default()
            })
        }
        fn analysis_seed_patterns(&self, symbol: &SymbolVersion) -> Vec<String> {
            if !self.seeds {
                return Vec::new();
            }
            keys("", &symbol.body)
                .into_iter()
                .filter_map(|e| e.to.strip_prefix("ng-selector:").map(|t| format!("'{t}'")))
                .collect()
        }
    }

    fn container(cid: &str, lang: &str, path: &str, members: &[&SymbolVersion]) -> Container {
        let mut c = Container::new(cid, lang, "module", path, false);
        c.members = members.iter().map(|s| s.symbol_id.clone()).collect();
        c.rehash();
        c
    }

    fn part(lang: &str, items: Vec<(Container, Vec<SymbolVersion>)>) -> (String, Snapshot) {
        let mut s = Snapshot::default();
        for (c, syms) in items {
            for sv in syms {
                s.symbols.insert(sv.symbol_id.clone(), sv);
            }
            s.containers.insert(c.container_id.clone(), c);
        }
        s.compute_id();
        (lang.to_string(), s)
    }

    fn fixture() -> Snapshot {
        let list = tagged(
            "ts_asset_list",
            "typescript",
            "ctr_ts_list",
            "@Component({\n  selector: 'app-asset-list',\n  templateUrl: './asset-list.component.html',\n})\nexport class AssetListComponent {\n  onSave(): void {}\n}",
        );
        let card = tagged(
            "ts_asset_card",
            "typescript",
            "ctr_ts_card",
            "@Component({ selector: 'app-asset-card', template: '<p>{{ asset.name }}</p>' })\nexport class AssetCardComponent {\n  @Input() asset!: Asset;\n}",
        );
        let badge = tagged(
            "ts_badge",
            "typescript",
            "ctr_ts_badge",
            "@Component({ selector: 'app-badge', template: '{{ count }}' })\nexport class BadgeComponent {\n  @Input() count = 0;\n}",
        );
        let body = "<section class=\"assets\">\n  <button (click)=\"onSave()\">Save</button>\n  <app-asset-card [asset]=\"current\" />\n</section>\n";
        let mut section = tagged("html_section", "html", "ctr_html_tpl", body);
        section.kind = "element".into();
        section.display_name = "section".into();
        section.namespace = TPL.into();
        section.contract = Contract::new("html", "element");
        section.refs = keys(TPL, body);
        section.rehash();
        let ts = part(
            "typescript",
            vec![
                (
                    container(
                        "ctr_ts_list",
                        "typescript",
                        "src/app/asset-list/asset-list.component.ts",
                        &[&list],
                    ),
                    vec![list.clone()],
                ),
                (
                    container(
                        "ctr_ts_card",
                        "typescript",
                        "src/app/asset-card/asset-card.component.ts",
                        &[&card],
                    ),
                    vec![card.clone()],
                ),
                (
                    container(
                        "ctr_ts_badge",
                        "typescript",
                        "src/app/badge/badge.component.ts",
                        &[&badge],
                    ),
                    vec![badge.clone()],
                ),
            ],
        );
        let html = part(
            "html",
            vec![(
                container("ctr_html_tpl", "html", TPL, &[&section]),
                vec![section.clone()],
            )],
        );
        RouterAdapter::merge_language_snapshots(vec![html, ts]).unwrap()
    }

    fn router(seeds: bool) -> RouterAdapter {
        RouterAdapter::new()
            .with("html", Box::new(NgHtmlStub { seeds }))
            .with("typescript", Box::new(TsPlain))
    }

    fn callers(sgp: &mut Sgp<'_>, target: &str) -> BTreeMap<String, Vec<String>> {
        let res = sgp.ok("agent-ng", "callers", json!({ "symbol_id": target }));
        res["callers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| {
                let kinds = c["edge_kinds"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .map(|k| k.as_str().unwrap_or_default().to_string())
                            .collect()
                    })
                    .unwrap_or_default();
                (c["symbol_id"].as_str().unwrap().to_string(), kinds)
            })
            .collect()
    }

    /// Creates `<app-badge>` in the template through SGP and returns `callers(BadgeComponent)`.
    fn run(seeds: bool) -> BTreeMap<String, Vec<String>> {
        let tmp = unique_tmp(if seeds { "ng_seeds" } else { "ng_noseeds" });
        let router = router(seeds);
        let mut store = SqliteStore::open(tmp.join("ng.sace.db"), 16).unwrap();
        store.ensure_root(fixture(), "main").unwrap();
        let mut sgp = Sgp {
            server: SgpServer::new(2, 10).with_repo_root(&tmp),
            store,
            adapter: &router,
        };

        // ── `callers` on the component classes finds the template block ──
        let list = callers(&mut sgp, "ts_asset_list");
        assert_eq!(
            list.get("html_section").map(Vec::as_slice),
            Some(&["CrossLangContract".to_string()][..]),
            "callers(AssetListComponent) = {list:?}"
        );
        let card = callers(&mut sgp, "ts_asset_card");
        assert!(
            card.contains_key("html_section"),
            "callers(AssetCardComponent) = {card:?}"
        );
        assert!(callers(&mut sgp, "ts_badge").is_empty());

        // ── A new template block rendering `<app-badge>`, staged + committed through SGP ──
        let tx = sgp.ok("agent-ng", "begin_tx", json!({}))["tx_id"]
            .as_u64()
            .unwrap();
        sgp.ok(
            "agent-ng",
            "create_symbol",
            json!({ "tx_id": tx, "path": TPL, "body": "<app-badge [count]=\"total\" (cleared)=\"onSave()\" />\n", "symbol_id": "html_badge" }),
        );
        sgp.ok("agent-ng", "commit", json!({ "tx_id": tx }));
        let badge_tag = sgp.head().symbols["html_badge"].clone();
        assert!(
            contract_edge_targets(&badge_tag).contains("ts_asset_list"),
            "the block binds `onSave` of its own component: {:?}",
            badge_tag.refs
        );
        let out = callers(&mut sgp, "ts_badge");
        let _ = fs::remove_dir_all(&tmp);
        out
    }

    #[test]
    fn angular_template_callers_on_sqlite_and_sgp() {
        let badge = run(true);
        assert_eq!(
            badge.get("html_badge").map(Vec::as_slice),
            Some(&["CrossLangContract".to_string()][..]),
            "callers(BadgeComponent) = {badge:?}"
        );
    }
}
