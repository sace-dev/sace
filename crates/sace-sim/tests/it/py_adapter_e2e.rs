//! End-to-end tests for Adapter #2: the real Python `LanguageAdapter` sidecar
//! (`adapters/py/sace_adapter_py.py`, pure Python 3 stdlib) driven by the UNCHANGED `sace-engine`
//! engine (`CommitEngine`, `MergeEngine`, `SqliteStore`, `MemoryStore`) and the UNCHANGED
//! `sace-sgp` server binary. The in-process adapter declares `SoundnessMode::DynamicPartial`
//! (`sace-sgp` hard-codes `StaticSound` for its own sidecar; core does not branch on the mode).

use sace_adapter_stdio::StdioAdapter;
use sace_engine::{
    CommitEngine, CommitError, LanguageAdapter, MemoryStore, MergeConflict, MergeEngine,
    MergeOutcome, ObjectStore, SoundnessMode,
};
use sace_model::{Contract, DependencyEdge, EdgeKind, Snapshot, SymbolId, SymbolVersion};
use sace_sgp::{SgpServer, ToolRequest};
use sace_store_sqlite::SqliteStore;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

const ADAPTER_REL_PATH: &str = "adapters/py/sace_adapter_py.py";
const EXPECTED_RECEIPT: &str = "TOTAL 97.20 USD (pi=3.14)";

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn python_bin() -> String {
    std::env::var("SACE_PYTHON").unwrap_or_else(|_| crate::default_python())
}

fn spawn_py_adapter() -> StdioAdapter {
    let script = workspace_root().join(ADAPTER_REL_PATH);
    assert!(
        script.exists(),
        "missing Python adapter: {}",
        script.display()
    );
    StdioAdapter::spawn(
        "python",
        SoundnessMode::DynamicPartial,
        &python_bin(),
        &["-B", script.to_str().unwrap()],
    )
    .expect("spawn Python adapter sidecar")
}

fn unique_tmp(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("sace_py_{tag}_{}", crate::unique_suffix()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

const PKG_INIT: &str = r#""""Tiny checkout package used by the SACE Python adapter E2E tests."""

from .money import Money

__all__ = ["Money"]
"#;

const PKG_MONEY: &str = r#"import math
from dataclasses import dataclass

CURRENCY = "USD"


# Integer cents — never floats! (€ £ ¥ ✓)
@dataclass(frozen=True)
class Money:
    """Money in integer cents (€ £ ¥ ✓)."""

    cents: int
    currency: str = CURRENCY

    def add(self, other: "Money") -> "Money":
        return Money(self.cents + other.cents, self.currency)


def usd(amount: float) -> Money:
    return Money(math.floor(amount * 100))
"#;

const PKG_TAX: &str = r"import math
from typing import Optional

from .money import Money, usd

DEFAULT_RATE: float = 0.08


def calculate_tax(amount: float, rate: float) -> Money:
    return usd(math.ceil(amount * rate * 100) / 100)


def apply_discount(price: Money, pct: float) -> Money:
    return Money(round(price.cents * (1 - pct)), price.currency)
";

const PKG_CHECKOUT: &str = r#"from __future__ import annotations

import math as m
from . import tax
from .money import Money, usd
from .tax import apply_discount, calculate_tax


def checkout_total(subtotal: float) -> Money:
    base = usd(subtotal)
    discounted = apply_discount(base, 0.1)
    tax_due = calculate_tax(discounted.cents / 100, tax.DEFAULT_RATE)
    return discounted.add(tax_due)


class Receipt:
    def __init__(self, total: Money) -> None:
        self.total = total

    def render(self) -> str:
        return f"TOTAL {self.total.cents / 100:.2f} {self.total.currency} (pi={m.pi:.2f})"
"#;

/// Breaking change: `calculate_tax` now REQUIRES a third positional argument.
const TAX_3_ARGS: &str = r#"def calculate_tax(amount: float, rate: float, region: str) -> Money:
    surcharge = 0.01 if region == "EU" else 0.0
    return usd(math.ceil(amount * (rate + surcharge) * 100) / 100)"#;

/// `checkout_total` updated for the 3-arg `calculate_tax`.
const CHECKOUT_3_ARGS: &str = r#"def checkout_total(subtotal: float) -> Money:
    base = usd(subtotal)
    discounted = apply_discount(base, 0.1)
    tax_due = calculate_tax(discounted.cents / 100, tax.DEFAULT_RATE, "US")
    return discounted.add(tax_due)"#;

/// A stale caller still written against the OLD 2-arg signature (the bad call is on line 2).
const STALE_QUICK_QUOTE: &str = r"def quick_quote(amount: float) -> Money:
    return calculate_tax(amount, 0.05)";

fn write_fixture_repo(dir: &Path) {
    fs::create_dir_all(dir.join("pkg")).unwrap();
    fs::write(dir.join("pkg/__init__.py"), PKG_INIT).unwrap();
    fs::write(dir.join("pkg/money.py"), PKG_MONEY).unwrap();
    fs::write(dir.join("pkg/tax.py"), PKG_TAX).unwrap();
    fs::write(dir.join("pkg/checkout.py"), PKG_CHECKOUT).unwrap();
}

fn find_sym<'a>(snap: &'a Snapshot, name: &str) -> &'a SymbolVersion {
    snap.live_symbols()
        .map(|(_, sv)| sv)
        .find(|sv| sv.display_name == name && sv.language == "python")
        .unwrap_or_else(|| panic!("python symbol `{name}` not found"))
}

fn ctr_by_path<'a>(snap: &'a Snapshot, path: &str) -> &'a sace_model::Container {
    snap.containers
        .values()
        .find(|c| c.path_meta == path)
        .unwrap_or_else(|| panic!("container `{path}` not found"))
}

fn has_edge(sv: &SymbolVersion, to: &str, kind: EdgeKind) -> bool {
    sv.refs.contains(&DependencyEdge {
        to: to.to_string(),
        kind,
    })
}

/// Ask the adapter for the exact contract of a function body by importing a scratch module,
/// instead of hand-typing the contract surface.
fn contract_of(adapter: &StdioAdapter, body: &str, name: &str) -> Contract {
    let dir = unique_tmp("contract");
    fs::write(dir.join("scratch_mod.py"), format!("{body}\n")).unwrap();
    let snap = adapter.import_repo(dir.to_str().unwrap()).unwrap();
    let contract = find_sym(&snap, name).contract.clone();
    let _ = fs::remove_dir_all(&dir);
    contract
}

/// Project every container of `snap` to `out_dir` via the adapter's `project_container`.
fn project_all(adapter: &StdioAdapter, snap: &Snapshot, out_dir: &Path) {
    for ctr_id in snap.containers.keys() {
        let proj = adapter.project_container(snap, ctr_id).unwrap();
        for (rel_path, content) in &proj.files {
            let dest = out_dir.join(rel_path);
            fs::create_dir_all(dest.parent().unwrap()).unwrap();
            fs::write(&dest, content).unwrap();

            // SymbolMap byte ranges must slice exactly each symbol's body out of the UTF-8 file.
            let bytes = content.as_bytes();
            for entry in &proj.maps[rel_path] {
                let Some(sid) = &entry.symbol_id else {
                    continue;
                };
                let body = snap.symbols[sid].body.as_bytes();
                let chunk = &bytes[entry.start_byte..entry.end_byte];
                assert_eq!(
                    &chunk[..body.len()],
                    body,
                    "SymbolMap range for {sid} in {rel_path}"
                );
                assert!(
                    chunk[body.len()..].iter().all(|b| *b == b'\n'),
                    "SymbolMap tail for {sid}"
                );
            }
        }
    }
}

/// Run a snippet of Python against a directory (proves projections are real, runnable Python).
fn run_python(dir: &Path, code: &str) -> String {
    let out = sace_host::command(python_bin())
        .args(["-B", "-c", code])
        .current_dir(dir)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("run python3");
    assert!(
        out.status.success(),
        "python failed in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

const RECEIPT_SNIPPET: &str = "from pkg.checkout import Receipt, checkout_total; print(Receipt(checkout_total(100.0)).render())";

fn new_python_symbol(
    symbol_id: &str,
    name: &str,
    container_id: &str,
    body: &str,
    contract: Contract,
    refs: BTreeSet<DependencyEdge>,
) -> SymbolVersion {
    let mut sv = SymbolVersion {
        symbol_id: symbol_id.into(),
        alive: true,
        language: "python".into(),
        kind: "function".into(),
        display_name: name.into(),
        namespace: "value".into(),
        container_id: container_id.into(),
        parent_id: None,
        visibility: "exported".into(),
        body: body.into(),
        doc: String::new(),
        contract,
        refs,
        order_rank: 99,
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

fn stale_quick_quote(adapter: &StdioAdapter, snap: &Snapshot) -> SymbolVersion {
    let tax_id = find_sym(snap, "calculate_tax").symbol_id.clone();
    let money_id = find_sym(snap, "Money").symbol_id.clone();
    let checkout_ctr = find_sym(snap, "checkout_total").container_id.clone();
    let refs: BTreeSet<DependencyEdge> = [
        DependencyEdge {
            to: tax_id,
            kind: EdgeKind::Calls,
        },
        DependencyEdge {
            to: money_id,
            kind: EdgeKind::TypeRef,
        },
    ]
    .into_iter()
    .collect();
    new_python_symbol(
        "sym_quick_quote",
        "quick_quote",
        &checkout_ctr,
        STALE_QUICK_QUOTE,
        contract_of(adapter, STALE_QUICK_QUOTE, "quick_quote"),
        refs,
    )
}

#[test]
fn python_import_project_roundtrip_on_sqlite_store() {
    let adapter = spawn_py_adapter();
    assert_eq!(adapter.language(), "python");
    assert_eq!(adapter.soundness_mode(), SoundnessMode::DynamicPartial);

    let tmp = unique_tmp("roundtrip");
    let repo_dir = tmp.join("repo");
    let proj_dir = tmp.join("projected");
    let db_path = tmp.join("sace.db");
    write_fixture_repo(&repo_dir);

    let snap1 = adapter.import_repo(repo_dir.to_str().unwrap()).unwrap();
    assert_eq!(snap1.containers.len(), 4);
    assert!(snap1.symbols.values().all(|sv| sv.language == "python"));

    // Every hash the Python sidecar computed must match `sace-engine`'s Rust hashing exactly.
    for sv in snap1.symbols.values() {
        let mut re = sv.clone();
        re.rehash();
        assert_eq!(
            re.body_hash, sv.body_hash,
            "body_hash mismatch for {}",
            sv.symbol_id
        );
        assert_eq!(
            re.version_hash, sv.version_hash,
            "version_hash mismatch for {}",
            sv.symbol_id
        );
        assert_eq!(
            re.contract,
            Contract::new("python", sv.contract.surface.clone()),
            "contract_hash mismatch for {}",
            sv.symbol_id
        );
    }
    for c in snap1.containers.values() {
        let mut re = c.clone();
        re.rehash();
        assert_eq!(
            re.container_hash, c.container_hash,
            "container_hash mismatch for {}",
            c.path_meta
        );
    }
    let mut recomputed = snap1.clone();
    recomputed.compute_id();
    assert_eq!(
        recomputed.snapshot_id, snap1.snapshot_id,
        "snapshot_id mismatch"
    );

    // stdlib / third-party / aliased imports stay verbatim; derivable intra-repo imports become edges.
    let tax_ctr = ctr_by_path(&snap1, "pkg/tax.py");
    assert_eq!(
        tax_ctr.external_imports,
        vec!["import math", "from typing import Optional"]
    );
    let checkout_ctr = ctr_by_path(&snap1, "pkg/checkout.py");
    assert_eq!(
        checkout_ctr.external_imports,
        vec![
            "from __future__ import annotations",
            "import math as m",
            "from . import tax"
        ]
    );
    let init_ctr = ctr_by_path(&snap1, "pkg/__init__.py");
    assert_eq!(init_ctr.kind, "package");
    assert!(
        init_ctr
            .external_imports
            .iter()
            .any(|l| l == "from .money import Money"),
        "re-export stays"
    );
    let money_ctr = ctr_by_path(&snap1, "pkg/money.py");

    // dep_order: the parent package runs first, then the intra-repo modules this file imports.
    let deps: Vec<(&str, bool)> = checkout_ctr
        .dep_order
        .iter()
        .map(|d| {
            (
                snap1.containers[&d.container_id].path_meta.as_str(),
                d.side_effect_only,
            )
        })
        .collect();
    assert_eq!(
        deps,
        vec![
            ("pkg/__init__.py", true),
            ("pkg/tax.py", false),
            ("pkg/money.py", false)
        ]
    );

    let money = find_sym(&snap1, "Money");
    let usd = find_sym(&snap1, "usd");
    let tax = find_sym(&snap1, "calculate_tax");
    let disc = find_sym(&snap1, "apply_discount");
    let rate = find_sym(&snap1, "DEFAULT_RATE");
    let checkout = find_sym(&snap1, "checkout_total");
    assert_eq!(money.container_id, money_ctr.container_id);
    assert!(has_edge(tax, &usd.symbol_id, EdgeKind::Calls));
    assert!(has_edge(tax, &money.symbol_id, EdgeKind::TypeRef));
    assert!(has_edge(disc, &money.symbol_id, EdgeKind::Calls));
    assert!(has_edge(checkout, &tax.symbol_id, EdgeKind::Calls));
    assert!(has_edge(checkout, &disc.symbol_id, EdgeKind::Calls));
    assert!(
        has_edge(checkout, &rate.symbol_id, EdgeKind::References),
        "`tax.DEFAULT_RATE` module attribute edge"
    );
    assert_eq!(
        tax.contract.surface,
        "def calculate_tax(amount: float, rate: float) -> Money: ..."
    );

    // Persist into a real SQLite WAL store (cache cap 2), reopen from disk.
    {
        let mut store = SqliteStore::open(&db_path, 2).unwrap();
        store.ensure_root(snap1.clone(), "main").unwrap();
    }
    let store = SqliteStore::open(&db_path, 2).unwrap();
    let (_, reloaded) = store.head_snapshot("main").unwrap();
    assert_eq!(reloaded.snapshot_id, snap1.snapshot_id);

    let all_ids: BTreeSet<SymbolId> = reloaded.live_symbols().map(|(id, _)| id.clone()).collect();
    adapter
        .validate_scoped(&reloaded, &all_ids)
        .expect("clean fixture validates");

    // One-way projection to disk, then re-import: the round-trip oracle.
    project_all(&adapter, &reloaded, &proj_dir);
    let projected_tax = fs::read_to_string(proj_dir.join("pkg/tax.py")).unwrap();
    assert!(
        projected_tax
            .contains("import math\nfrom typing import Optional\nfrom .money import Money, usd\n")
    );

    let snap2 = adapter.import_repo(proj_dir.to_str().unwrap()).unwrap();
    assert_eq!(reloaded.symbols.len(), snap2.symbols.len());
    for (sid, sv1) in &reloaded.symbols {
        let sv2 = &snap2.symbols[sid];
        assert_eq!(
            sv1.body_hash, sv2.body_hash,
            "body_hash round-trip for {sid}"
        );
        assert_eq!(sv1.refs, sv2.refs, "refs round-trip for {sid}");
        assert_eq!(sv1.contract, sv2.contract, "contract round-trip for {sid}");
    }
    assert_eq!(
        reloaded.containers, snap2.containers,
        "containers round-trip"
    );
    assert_eq!(
        reloaded.snapshot_id, snap2.snapshot_id,
        "projection is a fixed point"
    );

    // Both the original and the projected package run and agree.
    assert_eq!(run_python(&repo_dir, RECEIPT_SNIPPET), EXPECTED_RECEIPT);
    assert_eq!(run_python(&proj_dir, RECEIPT_SNIPPET), EXPECTED_RECEIPT);

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn python_concurrent_same_file_edits_and_breaking_signature_skew_caught() {
    let adapter = spawn_py_adapter();
    let tmp = unique_tmp("concurrent");
    let repo_dir = tmp.join("repo");
    write_fixture_repo(&repo_dir);

    let root_snap = adapter.import_repo(repo_dir.to_str().unwrap()).unwrap();
    let mut store = SqliteStore::open_in_memory(4).unwrap();
    store.ensure_root(root_snap.clone(), "main").unwrap();
    let mut engine = CommitEngine::new(1);

    let tax_id = find_sym(&root_snap, "calculate_tax").symbol_id.clone();
    let disc_id = find_sym(&root_snap, "apply_discount").symbol_id.clone();
    let checkout_id = find_sym(&root_snap, "checkout_total").symbol_id.clone();

    // Part A: two agents concurrently edit DIFFERENT functions in the same file `pkg/tax.py`.
    let tx_a = engine.begin_tx(&mut store, "agent-A", "main").unwrap();
    let tx_b = engine.begin_tx(&mut store, "agent-B", "main").unwrap();

    let mut tax_v2 = root_snap.symbols[&tax_id].clone();
    tax_v2.body = "def calculate_tax(amount: float, rate: float) -> Money:\n    raw = amount * rate\n    return usd(math.ceil(raw * 100) / 100)".into();
    let diags = engine
        .stage_write(&store, &adapter, tx_a, tax_v2, BTreeSet::new())
        .unwrap();
    assert!(
        diags.is_empty(),
        "valid edit has no advisory diagnostics: {diags:?}"
    );

    let mut disc_v2 = root_snap.symbols[&disc_id].clone();
    disc_v2.body = "def apply_discount(price: Money, pct: float) -> Money:\n    factor = max(0.0, 1 - pct)\n    return Money(round(price.cents * factor), price.currency)".into();
    let diags = engine
        .stage_write(&store, &adapter, tx_b, disc_v2, BTreeSet::new())
        .unwrap();
    assert!(
        diags.is_empty(),
        "valid edit has no advisory diagnostics: {diags:?}"
    );

    engine
        .commit(&mut store, &adapter, tx_a)
        .expect("Agent A edit in tax.py lands");
    engine
        .commit(&mut store, &adapter, tx_b)
        .expect("Agent B concurrent edit in tax.py lands");

    let (_, after_ab) = store.head_snapshot("main").unwrap();
    assert!(
        after_ab.symbols[&tax_id]
            .body
            .contains("raw = amount * rate")
    );
    assert!(
        after_ab.symbols[&disc_id]
            .body
            .contains("factor = max(0.0, 1 - pct)")
    );

    // Part B: Agent C makes `calculate_tax` require 3 args (and fixes its caller) while Agent D
    // concurrently adds a caller still written against the old 2-arg signature.
    let (_, snap_mid) = store.head_snapshot("main").unwrap();
    let tx_c = engine.begin_tx(&mut store, "agent-C", "main").unwrap();
    let tx_d = engine.begin_tx(&mut store, "agent-D", "main").unwrap();

    let mut tax_break = snap_mid.symbols[&tax_id].clone();
    tax_break.body = TAX_3_ARGS.into();
    tax_break.contract = contract_of(&adapter, TAX_3_ARGS, "calculate_tax");
    assert_ne!(tax_break.contract, snap_mid.symbols[&tax_id].contract);
    assert_eq!(
        adapter.classify_compat(&snap_mid.symbols[&tax_id].contract, &tax_break.contract),
        sace_engine::CompatClass::Breaking
    );
    let mut checkout_fixed = snap_mid.symbols[&checkout_id].clone();
    checkout_fixed.body = CHECKOUT_3_ARGS.into();
    engine
        .stage_write(&store, &adapter, tx_c, tax_break, BTreeSet::new())
        .unwrap();
    engine
        .stage_write(&store, &adapter, tx_c, checkout_fixed, BTreeSet::new())
        .unwrap();

    let quick_quote = stale_quick_quote(&adapter, &snap_mid);
    let checkout_ctr = quick_quote.container_id.clone();
    let diags = engine
        .stage_write(
            &store,
            &adapter,
            tx_d,
            quick_quote,
            [checkout_ctr].into_iter().collect(),
        )
        .unwrap();
    assert!(
        diags.is_empty(),
        "stale caller is valid against D's own base: {diags:?}"
    );

    engine
        .commit(&mut store, &adapter, tx_c)
        .expect("Agent C breaking change + caller fix lands");

    let err = engine
        .commit(&mut store, &adapter, tx_d)
        .expect_err("Agent D's stale 2-arg caller MUST be rejected");
    match err {
        CommitError::ValidationFailed(diags) => {
            let hit = diags
                .iter()
                .find(|d| d.symbol_id == "sym_quick_quote")
                .unwrap_or_else(|| {
                    panic!("expected diagnostic on sym_quick_quote, got: {diags:?}")
                });
            assert_eq!(
                hit.line, 2,
                "the stale call is on line 2 of quick_quote: {hit:?}"
            );
            assert!(
                hit.message
                    .contains("missing 1 required positional argument: 'region'"),
                "expected an arity diagnostic, got: {hit:?}"
            );
            assert!(
                hit.message.contains(&tax_id),
                "diagnostic names the callee symbol: {hit:?}"
            );
            eprintln!(
                "[py-e2e] Agent D rejected: {}:{} {}",
                hit.symbol_id, hit.line, hit.message
            );
        }
        other => panic!("expected ValidationFailed from the Python adapter, got: {other:?}"),
    }

    // HEAD is still globally valid and runnable with the new 3-arg signature.
    let (_, head) = store.head_snapshot("main").unwrap();
    assert!(!head.symbols.contains_key("sym_quick_quote"));
    let all_ids: BTreeSet<SymbolId> = head.live_symbols().map(|(id, _)| id.clone()).collect();
    adapter
        .validate_scoped(&head, &all_ids)
        .expect("HEAD validates");
    let head_dir = tmp.join("head");
    project_all(&adapter, &head, &head_dir);
    assert!(run_python(&head_dir, RECEIPT_SNIPPET).starts_with("TOTAL "));

    // Part C: undefined names, syntax errors, and stale contracts are caught with exact lines.
    let tx_e = engine.begin_tx(&mut store, "agent-E", "main").unwrap();
    let mut typo = head.symbols[&checkout_id].clone();
    typo.body = CHECKOUT_3_ARGS.replace("tax_due = calculate_tax", "tax_due = calcualte_tax");
    let diags = engine
        .stage_write(&store, &adapter, tx_e, typo, BTreeSet::new())
        .unwrap();
    let d = diags
        .iter()
        .find(|d| d.message.contains("undefined name `calcualte_tax`"))
        .unwrap_or_else(|| panic!("expected undefined-name diagnostic, got {diags:?}"));
    assert_eq!((d.symbol_id.as_str(), d.line), (checkout_id.as_str(), 4));
    assert!(
        d.suggestion
            .as_deref()
            .unwrap_or("")
            .contains("calculate_tax"),
        "did-you-mean: {d:?}"
    );
    assert!(matches!(
        engine.commit(&mut store, &adapter, tx_e),
        Err(CommitError::ValidationFailed(_))
    ));

    let tx_f = engine.begin_tx(&mut store, "agent-F", "main").unwrap();
    let mut broken = head.symbols[&disc_id].clone();
    broken.body = "def apply_discount(price: Money, pct: float) -> Money:\n    factor = 1 - pct\n    return Money(round(price.cents * factor), price.currency".into();
    let diags = engine
        .stage_write(&store, &adapter, tx_f, broken, BTreeSet::new())
        .unwrap();
    assert!(
        diags
            .iter()
            .any(|d| d.symbol_id == disc_id && d.line == 3 && d.message.starts_with("SyntaxError")),
        "expected SyntaxError at {disc_id}:3, got {diags:?}"
    );
    engine.abort(&mut store, tx_f).unwrap();

    let tx_g = engine.begin_tx(&mut store, "agent-G", "main").unwrap();
    let mut sneaky = head.symbols[&disc_id].clone();
    sneaky.body = "def apply_discount(price: Money) -> Money:\n    return price".into(); // contract NOT updated by the agent
    let diags = engine
        .stage_write(&store, &adapter, tx_g, sneaky, BTreeSet::new())
        .unwrap();
    // `stage_write` re-extracts the contract from the new body, so it can no longer go stale...
    assert!(
        !diags.iter().any(|d| d.message.contains("stale contract")),
        "contract must be re-extracted automatically: {diags:?}"
    );
    let staged = &engine.active_tx(tx_g).unwrap().writes[&disc_id];
    assert_eq!(
        staged.contract.surface,
        "def apply_discount(price: Money) -> Money: ..."
    );
    // ...and the changed face re-validates every caller still passing `pct`, so the commit is rejected.
    match engine.commit(&mut store, &adapter, tx_g) {
        Err(CommitError::ValidationFailed(diags)) => assert!(
            diags
                .iter()
                .any(|d| d.symbol_id == checkout_id && d.message.contains("apply_discount")),
            "expected a caller arity diagnostic on {checkout_id}, got {diags:?}"
        ),
        other => panic!("signature change with stale callers must be rejected, got {other:?}"),
    }

    let _ = fs::remove_dir_all(&tmp);
}

// ── In-process SACE server client over persistent SQLite WAL DB ──────────────────────────────

struct InProcessPyServer {
    server: SgpServer,
    store: SqliteStore,
    adapter: StdioAdapter,
}

impl InProcessPyServer {
    /// Opens `db_path` (importing `import_dir` on first boot) and serves requests through the
    /// in-process `sace_sgp::SgpServer` over the real Python `StdioAdapter`.
    fn open(db_path: &Path, import_dir: &Path) -> Self {
        let adapter = spawn_py_adapter();
        let mut store = SqliteStore::open(db_path, 8).expect("open sqlite store");
        if store.get_ref("main").is_err() {
            let snap = adapter
                .import_repo(import_dir.to_str().unwrap())
                .expect("import python fixture repo");
            store.ensure_root(snap, "main").expect("seed main root");
        }
        Self {
            server: SgpServer::new(3, 8),
            store,
            adapter,
        }
    }

    fn tool(&mut self, name: &str, arguments: &Value) -> Value {
        let resp = self.server.handle(
            &mut self.store,
            &self.adapter,
            &ToolRequest {
                session_id: "py-e2e".into(),
                tool: name.into(),
                params: arguments.clone(),
            },
        );
        json!({ "ok": resp.ok, "result": resp.result })
    }

    fn tool_ok(&mut self, name: &str, arguments: &Value) -> Value {
        let resp = self.tool(name, arguments);
        assert!(
            resp["ok"].as_bool().unwrap_or(false),
            "`{name}` failed: {resp}"
        );
        resp["result"].clone()
    }
}

#[test]
fn python_three_way_merge_and_live_sace_sgp_server() {
    let adapter = spawn_py_adapter();
    let tmp = unique_tmp("merge_mcp");
    let repo_dir = tmp.join("repo");
    write_fixture_repo(&repo_dir);

    // Part A: 3-way causal merge of three Python branches.
    let root_snap = adapter.import_repo(repo_dir.to_str().unwrap()).unwrap();
    let (mut store, root_cid) = MemoryStore::init_with_root(root_snap.clone(), "main");
    for b in ["b1", "b2", "b3", "b4", "b5"] {
        store.cas_ref(b, None, root_cid.clone()).unwrap();
    }
    let mut engine = CommitEngine::new(1);

    let tax_id = find_sym(&root_snap, "calculate_tax").symbol_id.clone();
    let disc_id = find_sym(&root_snap, "apply_discount").symbol_id.clone();
    let checkout_id = find_sym(&root_snap, "checkout_total").symbol_id.clone();

    let mut commit_on = |store: &mut MemoryStore, branch: &str, writes: Vec<SymbolVersion>| {
        let tx = engine.begin_tx(store, branch, branch).unwrap();
        for sv in writes {
            let touched: BTreeSet<String> = if root_snap.symbols.contains_key(&sv.symbol_id) {
                BTreeSet::new()
            } else {
                [sv.container_id.clone()].into_iter().collect()
            };
            engine
                .stage_write(&*store, &adapter, tx, sv, touched)
                .unwrap();
        }
        engine.commit(store, &adapter, tx).unwrap().commit_id
    };

    let mut s1 = root_snap.symbols[&tax_id].clone();
    s1.body = "def calculate_tax(amount: float, rate: float) -> Money:\n    return usd(math.floor(amount * rate * 100) / 100)".into();
    let c1 = commit_on(&mut store, "b1", vec![s1]);

    let mut s2 = root_snap.symbols[&disc_id].clone();
    s2.body = "def apply_discount(price: Money, pct: float) -> Money:\n    return Money(int(price.cents * (1 - pct)), price.currency)".into();
    let c2 = commit_on(&mut store, "b2", vec![s2]);

    let mut s3 = root_snap.symbols[&checkout_id].clone();
    s3.body = "def checkout_total(subtotal: float) -> Money:\n    base = usd(subtotal)\n    discounted = apply_discount(base, 0.15)\n    tax_due = calculate_tax(discounted.cents / 100, 0.07)\n    return discounted.add(tax_due)".into();
    let c3 = commit_on(&mut store, "b3", vec![s3]);

    let merged = MergeEngine::merge_commits(&store, &adapter, &[c1, c2, c3]).unwrap();
    let MergeOutcome::Merged(merged_snap) = merged else {
        panic!("expected a clean 3-way Python merge, got: {merged:?}");
    };
    assert!(merged_snap.symbols[&tax_id].body.contains("math.floor"));
    assert!(
        merged_snap.symbols[&disc_id]
            .body
            .contains("int(price.cents")
    );
    assert!(
        merged_snap.symbols[&checkout_id]
            .body
            .contains("apply_discount(base, 0.15)")
    );
    let merged_dir = tmp.join("merged");
    project_all(&adapter, &merged_snap, &merged_dir);
    let merged_out = run_python(&merged_dir, RECEIPT_SNIPPET);
    assert!(
        merged_out.starts_with("TOTAL ") && merged_out != EXPECTED_RECEIPT,
        "merged code runs: {merged_out}"
    );

    // Part B: two branches that are each valid but semantically conflict once merged.
    let mut tax_break = root_snap.symbols[&tax_id].clone();
    tax_break.body = TAX_3_ARGS.into();
    tax_break.contract = contract_of(&adapter, TAX_3_ARGS, "calculate_tax");
    let mut checkout_fixed = root_snap.symbols[&checkout_id].clone();
    checkout_fixed.body = CHECKOUT_3_ARGS.into();
    let c4 = commit_on(&mut store, "b4", vec![tax_break, checkout_fixed]);
    let c5 = commit_on(
        &mut store,
        "b5",
        vec![stale_quick_quote(&adapter, &root_snap)],
    );

    match MergeEngine::merge_commits(&store, &adapter, &[c4, c5]).unwrap() {
        MergeOutcome::Conflicts(conflicts) => {
            let semantic: Vec<_> = conflicts
                .iter()
                .filter_map(|c| match c {
                    MergeConflict::SemanticConflict(d) => Some(d),
                    MergeConflict::SymbolConflict { .. }
                    | MergeConflict::PreviouslyUndoneMerge { .. }
                    | MergeConflict::PolicyDenied(_) => None,
                })
                .flatten()
                .collect();
            assert!(
                semantic.iter().any(|d| d.symbol_id == "sym_quick_quote"
                    && d.line == 2
                    && d.message
                        .contains("missing 1 required positional argument: 'region'")),
                "expected cross-branch arity conflict, got: {conflicts:?}"
            );
        }
        other @ MergeOutcome::Merged(_) => {
            panic!("expected a semantic merge conflict, got: {other:?}")
        }
    }

    // Part C: the in-process SACE server serving a persistent SQLite Python repo out of the box.
    let db_path = tmp.join("py.sace.db");
    let export_dir = tmp.join("export");
    let committed = {
        let mut client = InProcessPyServer::open(&db_path, &repo_dir);

        let head1 = client.tool_ok("head", &json!({}));
        let initial_commit = head1["commit_id"].as_str().unwrap().to_string();

        let search = client.tool_ok("search_symbols", &json!({ "query": "calculate_tax" }));
        let hit = &search["matches"][0];
        assert_eq!(hit["name"], "calculate_tax");
        let mcp_tax_id = hit["symbol_id"].as_str().unwrap().to_string();
        assert_eq!(
            mcp_tax_id, tax_id,
            "same deterministic symbol_id through sace-sgp"
        );

        let read = client.tool_ok("read_symbol", &json!({ "symbol_id": mcp_tax_id }));
        assert!(
            read["symbol"]["body"]
                .as_str()
                .unwrap()
                .contains("def calculate_tax(amount: float, rate: float)")
        );

        // Valid edit through MCP: validated by the Python adapter, zero advisory diagnostics.
        let tx = client.tool_ok("begin_tx", &json!({}))["tx_id"]
            .as_u64()
            .unwrap();
        let edit = client.tool_ok(
            "replace_in_symbol",
            &json!({ "tx_id": tx, "symbol_id": mcp_tax_id, "old": "math.ceil", "new": "math.floor" }),
        );
        assert_eq!(
            edit["advisory_diagnostics"].as_array().unwrap().len(),
            0,
            "edit: {edit}"
        );
        let commit = client.tool_ok("commit", &json!({ "tx_id": tx }));
        let new_commit = commit["commit_id"].as_str().unwrap().to_string();
        assert_ne!(new_commit, initial_commit);

        // Broken edit through MCP: undefined name flagged at stage time, commit rejected.
        let tx2 = client.tool_ok("begin_tx", &json!({}))["tx_id"]
            .as_u64()
            .unwrap();
        let bad_body = CHECKOUT_3_ARGS
            .replace(", \"US\")", ")")
            .replace("0.1)", "discount_rate)");
        let staged = client.tool_ok(
            "write_symbol",
            &json!({ "tx_id": tx2, "symbol_id": checkout_id, "body": bad_body }),
        );
        let advisory = staged["advisory_diagnostics"].as_array().unwrap();
        assert!(
            advisory.iter().any(|d| d["message"]
                .as_str()
                .unwrap()
                .contains("undefined name `discount_rate`")
                && d["line"] == 3),
            "advisory: {staged}"
        );
        let rejected = client.tool("commit", &json!({ "tx_id": tx2 }));
        assert!(
            !rejected["ok"].as_bool().unwrap(),
            "commit must be rejected: {rejected}"
        );
        assert!(
            rejected["result"]["error"]
                .as_str()
                .unwrap()
                .contains("validation failed"),
            "{rejected}"
        );
        // Tx survival: the rejected tx stays open until it is explicitly aborted.
        assert_eq!(rejected["result"]["tx_alive"], true, "{rejected}");
        client.tool_ok("abort", &json!({ "tx_id": tx2 }));

        // One-way export: real, runnable Python on disk.
        client.tool_ok(
            "export_git",
            &json!({ "out_dir": export_dir.to_str().unwrap() }),
        );
        let exported_tax = fs::read_to_string(export_dir.join("pkg/tax.py")).unwrap();
        assert!(exported_tax.contains("math.floor(amount * rate * 100)"));
        assert!(exported_tax.contains("from .money import Money, usd"));
        assert!(run_python(&export_dir, RECEIPT_SNIPPET).starts_with("TOTAL "));

        let gc = client.tool_ok("gc_sweep", &json!({}));
        assert_eq!(gc["active_txs"], 0);
        new_commit
    };

    // Restart the server on the same SQLite WAL DB: HEAD survives.
    {
        let mut client = InProcessPyServer::open(&db_path, &repo_dir);
        let head2 = client.tool_ok("head", &json!({}));
        assert_eq!(head2["commit_id"].as_str().unwrap(), committed);
        let read2 = client.tool_ok("read_symbol", &json!({ "symbol_id": tax_id }));
        assert!(
            read2["symbol"]["body"]
                .as_str()
                .unwrap()
                .contains("math.floor")
        );
    }

    let _ = fs::remove_dir_all(&tmp);
}

/// `write_symbol` / `create_symbol` re-sync `SymbolVersion::doc` from the body through the REAL
/// Python adapter behind the polyglot router (the `sace-sgp` path), and the `SqliteStore`
/// `head_search_fts` doc column follows on commit: adding, editing or removing a docstring is
/// searchable immediately, with no re-import.
#[test]
fn python_docstring_edits_resync_doc_and_sqlite_bm25() {
    let adapter = spawn_py_adapter();
    let tmp = unique_tmp("docsync");
    let repo_dir = tmp.join("repo");
    write_fixture_repo(&repo_dir);
    let snap = adapter.import_repo(repo_dir.to_str().unwrap()).unwrap();
    let router = sace_engine::RouterAdapter::new().with("python", Box::new(adapter));
    let mut store = SqliteStore::open_in_memory(4).unwrap();
    store.ensure_root(snap.clone(), "main").unwrap();
    let head_sid = |store: &SqliteStore| {
        let cid = store.get_ref("main").unwrap();
        store.get_commit(&cid).unwrap().snapshot_id
    };
    let bm25 = |store: &SqliteStore, q: &str| -> Vec<String> {
        store
            .search_symbols_bm25_in_snapshot(
                &head_sid(store),
                q,
                &sace_engine::SearchFilter::new(10),
            )
            .unwrap()
            .into_iter()
            .map(|h| h.symbol.symbol_id)
            .collect()
    };
    let head_sym = |store: &SqliteStore, id: &str| {
        store
            .get_symbol_in_snapshot(&head_sid(store), id)
            .unwrap()
            .unwrap()
    };
    let tax = find_sym(&snap, "calculate_tax").clone();
    assert_eq!(tax.doc, "");
    let mut engine = CommitEngine::new(2);
    let mut write = |store: &mut SqliteStore, body: &str| {
        let tx = engine.begin_tx(store, "doc-agent", "main").unwrap();
        let mut next = head_sym(store, &tax.symbol_id);
        next.body = body.into();
        engine
            .stage_write(&*store, &router, tx, next, BTreeSet::new())
            .unwrap();
        engine.commit(store, &router, tx).unwrap();
    };

    // Add a docstring via `write_symbol`: doc + BM25 doc column update, contract unchanged.
    let documented = tax.body.replacen(
        "-> Money:\n",
        "-> Money:\n    \"\"\"Applies the zebrafish levy.\"\"\"\n",
        1,
    );
    assert_ne!(documented, tax.body);
    write(&mut store, &documented);
    let sv = head_sym(&store, &tax.symbol_id);
    assert_eq!(sv.doc, "Applies the zebrafish levy.");
    assert_eq!(
        sv.contract, tax.contract,
        "a docstring never moves the face"
    );
    assert_eq!(bm25(&store, "zebrafish"), vec![tax.symbol_id.clone()]);

    // Edit it: the old term disappears from the FTS index, the new one appears.
    write(&mut store, &documented.replace("zebrafish", "quokka"));
    assert_eq!(
        head_sym(&store, &tax.symbol_id).doc,
        "Applies the quokka levy."
    );
    assert!(bm25(&store, "zebrafish").is_empty());
    assert_eq!(bm25(&store, "quokka"), vec![tax.symbol_id.clone()]);

    // Remove it: doc is cleared (never left stale).
    write(&mut store, &tax.body);
    assert_eq!(head_sym(&store, &tax.symbol_id).doc, "");
    assert!(bm25(&store, "quokka").is_empty());

    // `create_symbol` (doc left empty by the caller): analysis fills it from the body.
    let created_body =
        "def narwhal_rate() -> float:\n    \"\"\"Reconciles narwhal ledgers.\"\"\"\n    return 0.1";
    let created = new_python_symbol(
        "sym_py_docsync_narwhal_rate",
        "narwhal_rate",
        &tax.container_id,
        created_body,
        // Placeholder face: `analyze_symbol_with_doc` re-extracts contract + doc from the body.
        Contract::new("python", "placeholder"),
        BTreeSet::new(),
    );
    let tx = engine.begin_tx(&mut store, "doc-agent", "main").unwrap();
    engine
        .stage_create_symbol(&store, &router, tx, created, None)
        .unwrap();
    engine.commit(&mut store, &router, tx).unwrap();
    assert_eq!(
        head_sym(&store, "sym_py_docsync_narwhal_rate").doc,
        "Reconciles narwhal ledgers."
    );
    assert_eq!(
        bm25(&store, "narwhal"),
        vec!["sym_py_docsync_narwhal_rate".to_string()]
    );

    let _ = fs::remove_dir_all(&tmp);
}
