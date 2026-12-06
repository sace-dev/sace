//! Cross-language end-to-end conformance tests for SACE's V1 refactor primitives:
//! - `op: "rename"` (`rename_symbol` with atomic caller + import rewriting, comment/string
//!   preservation, and rollback on error)
//! - `op: "split"` (`suggest_split` separating test symbols, clustering connected symbol
//!   components, and surfacing cross-cluster visibility boundaries)
//!
//! Verified across Rust (real `sace-adapter-rs`), Python, and TypeScript through
//! `sace_sgp::sgp::run`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration tests assert expected pipeline behavior directly"
)]

use sace_adapter_rs::RustAdapter;
use sace_engine::{
    CompatClass, LanguageAdapter, MemoryStore, ObjectStore, SoundnessMode, SymbolAnalysis,
};
use sace_model::{
    Container, ContainerId, Contract, DependencyEdge, Diagnostic, EdgeKind, ProjectedContainer,
    Snapshot, SymbolId, SymbolVersion,
};
use sace_sgp::{SgpServer, ToolRequest, ToolResponse, sgp};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

/// Lightweight multi-language adapter for testing Python and TypeScript through the exact same
/// `SgpServer` + `sace_engine::rename` + `sace_engine::split_suggest` pipeline as Rust.
struct MultiLangAdapter {
    language: &'static str,
}

impl LanguageAdapter for MultiLangAdapter {
    fn language(&self) -> &'static str {
        self.language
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
        if old == new {
            CompatClass::Compatible
        } else {
            CompatClass::Breaking
        }
    }

    fn impacted(&self, snapshot: &Snapshot, target: &SymbolId) -> BTreeSet<SymbolId> {
        snapshot
            .live_symbols()
            .filter(|(_, sv)| sv.refs.iter().any(|edge| edge.to == *target))
            .map(|(sid, _)| sid.clone())
            .collect()
    }

    fn validate_scoped(
        &self,
        _overlay: &Snapshot,
        _to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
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
            .ok_or_else(|| format!("missing container {container_id}"))?;
        let mut text = String::new();
        for imp in &ctr.external_imports {
            text.push_str(imp);
            text.push('\n');
        }
        for sid in &ctr.members {
            if let Some(sv) = snapshot.symbols.get(sid)
                && sv.alive
            {
                text.push_str(&sv.body);
                if !text.ends_with('\n') {
                    text.push('\n');
                }
            }
        }
        Ok(ProjectedContainer {
            files: BTreeMap::from([(ctr.path_meta.clone(), text)]),
            maps: BTreeMap::new(),
        })
    }

    fn analyze_symbol_with_doc(
        &self,
        overlay: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<SymbolAnalysis, String> {
        let mut refs = BTreeSet::new();
        for (other_id, other_sv) in overlay.live_symbols() {
            if other_id == &symbol.symbol_id {
                continue;
            }
            if contains_ident(&symbol.body, &other_sv.display_name) {
                refs.insert(DependencyEdge {
                    to: other_id.clone(),
                    kind: EdgeKind::Calls,
                });
            }
        }
        Ok(SymbolAnalysis {
            refs,
            contract: Contract::new(self.language, &symbol.display_name),
            doc: None,
        })
    }
}

fn contains_ident(body: &str, name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    let is_ident = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let mut rest = body;
    while let Some(pos) = rest.find(name) {
        let left_ok = rest[..pos].chars().next_back().is_none_or(|c| !is_ident(c));
        let right_ok = rest[pos + name.len()..]
            .chars()
            .next()
            .is_none_or(|c| !is_ident(c));
        if left_ok && right_ok {
            return true;
        }
        rest = &rest[pos + name.len()..];
    }
    false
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
                session_id: "refactor-test".into(),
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

fn make_container(
    id: &str,
    language: &str,
    path: &str,
    imports: &[&str],
    members: &[&str],
) -> Container {
    let mut c = Container::new(id, language, "module", path, false);
    c.external_imports = imports.iter().map(|s| (*s).to_owned()).collect();
    c.members = members.iter().map(|s| (*s).to_owned()).collect();
    c.rehash();
    c
}

#[expect(
    clippy::too_many_arguments,
    reason = "concise multi-language test fixture builder"
)]
fn make_symbol(
    id: &str,
    container_id: &str,
    language: &str,
    kind: &str,
    name: &str,
    order_rank: u64,
    body: &str,
    refs: &[(&str, EdgeKind)],
) -> SymbolVersion {
    let mut sv = SymbolVersion {
        symbol_id: id.into(),
        alive: true,
        language: language.into(),
        kind: kind.into(),
        display_name: name.into(),
        namespace: "value".into(),
        container_id: container_id.into(),
        parent_id: None,
        visibility: "exported".into(),
        body: body.into(),
        doc: String::new(),
        contract: Contract::new(language, name),
        refs: refs
            .iter()
            .map(|(to, kind)| DependencyEdge {
                to: (*to).into(),
                kind: kind.clone(),
            })
            .collect(),
        order_rank,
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

fn write_files(root: &Path, files: &[(&str, &str)]) {
    for (rel, body) in files {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, body).unwrap();
    }
}

#[test]
fn rust_real_adapter_rename_and_split_end_to_end() {
    let tmp = sace_host::ScratchDir::new("sace-refactor-rs").unwrap();
    let root = tmp.path().join("crate_demo");
    write_files(
        &root,
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"refactor_demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
            ),
            ("src/lib.rs", "pub mod math;\npub mod runner;\n"),
            (
                "src/math.rs",
                "\
pub fn compute_sum(a: i32, b: i32) -> i32 {
    // compute_sum comment must stay untouched
    let _label = \"compute_sum\";
    add_helper(a, b)
}

fn add_helper(x: i32, y: i32) -> i32 {
    x + y
}

pub fn format_badge(n: i32) -> String {
    format!(\"#{n}\")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sum() {
        assert_eq!(compute_sum(2, 3), 5);
    }
}
",
            ),
            (
                "src/runner.rs",
                "\
use crate::math::compute_sum;

pub fn run_total() -> i32 {
    // compute_sum in comment stays
    let _tag = \"compute_sum\";
    compute_sum(10, 20)
}
",
            ),
        ],
    );

    let scratch = tmp.path().join("rs-scratch");
    let target = tmp.path().join("rs-target");
    let adapter = RustAdapter::new(Some(&root), Some(scratch), Some(target));
    let imported = adapter
        .import_files(
            root.to_str().unwrap(),
            &[
                "src/lib.rs".to_owned(),
                "src/math.rs".to_owned(),
                "src/runner.rs".to_owned(),
            ],
        )
        .unwrap();
    let mut store = seed_snapshot(imported);
    let mut server = SgpServer::new(3, 20).with_repo_root(&root);

    // 1. `op: "split"` on `src/math.rs`: separates `mod tests`, clusters `compute_sum`+`add_helper`
    //    separately from `format_badge`, and reports `compute_sum` as a cross-cluster boundary
    //    referenced by `tests` AND externally called by `src/runner.rs::run_total`.
    let split_resp = run_sgp(
        &mut server,
        &mut store,
        &adapter,
        &json!({
            "steps": [{ "op": "split", "target": "src/math.rs" }]
        }),
    );
    assert!(split_resp.ok, "split failed: {split_resp:#?}");
    let split_res = &split_resp.result["steps"][0]["result"];
    assert_eq!(split_res["path"], "src/math.rs");
    let test_cluster = &split_res["test_cluster"];
    assert_eq!(test_cluster["suggested_name"], "tests");
    let clusters = split_res["clusters"].as_array().unwrap();
    assert_eq!(clusters.len(), 2, "expected 2 prod clusters: {split_res:#}");
    assert_eq!(clusters[0]["suggested_name"], "compute_sum");
    assert_eq!(clusters[0]["symbols"], json!(["compute_sum", "add_helper"]));
    assert!(
        !clusters[0]["external_callers"]
            .as_array()
            .unwrap()
            .is_empty(),
        "expected external caller from runner.rs: {split_res:#}"
    );
    assert_eq!(clusters[1]["suggested_name"], "format_badge");
    assert_eq!(clusters[1]["symbols"], json!(["format_badge"]));
    let boundaries = split_res["cross_cluster_exports"].as_array().unwrap();
    assert!(
        boundaries
            .iter()
            .any(|b| b["name"] == "compute_sum" && b["referenced_by_clusters"] == json!(["tests"])),
        "expected compute_sum boundary referenced by tests: {split_res:#}"
    );

    // 2. Invalid identifier rename fails and rolls back cleanly (auto-aborts tx).
    let bad_resp = run_sgp(
        &mut server,
        &mut store,
        &adapter,
        &json!({
            "steps": [
                { "op": "rename", "target": "src/math.rs::compute_sum", "new_name": "123-bad" }
            ]
        }),
    );
    assert!(!bad_resp.ok, "invalid identifier rename must fail");
    assert_eq!(bad_resp.result["tx_alive"], false);

    // 3. Atomic `op: "rename"` + `op: "commit"` rewrites definition, cross-file caller,
    //    `use crate::math::compute_sum`, and test caller, while preserving comments & strings.
    let rename_resp = run_sgp(
        &mut server,
        &mut store,
        &adapter,
        &json!({
            "steps": [
                { "op": "rename", "target": "src/math.rs::compute_sum", "new_name": "calculate_sum" },
                { "op": "commit", "message": "rename compute_sum -> calculate_sum" }
            ]
        }),
    );
    assert!(
        rename_resp.ok,
        "rust rename+commit failed: {rename_resp:#?}"
    );
    let rename_res = &rename_resp.result["steps"][0]["result"];
    assert_eq!(rename_res["old_name"], "compute_sum");
    assert_eq!(rename_res["new_name"], "calculate_sum");
    assert!(
        rename_res["updated_imports"]
            .as_array()
            .unwrap()
            .iter()
            .any(|imp| imp["path"] == "src/runner.rs"),
        "expected runner.rs import rewrite: {rename_res:#}"
    );

    // Verify projected source of both files after commit.
    let read_resp = run_sgp(
        &mut server,
        &mut store,
        &adapter,
        &json!({
            "steps": [
                { "op": "read", "scope": "file", "target": "src/math.rs", "bodies": true },
                { "op": "read", "scope": "file", "target": "src/runner.rs", "bodies": true }
            ]
        }),
    );
    assert!(read_resp.ok, "read failed: {read_resp:#?}");
    let math_src = read_resp.result["steps"][0]["result"]["files"]["src/math.rs"]
        .as_str()
        .unwrap();
    let runner_src = read_resp.result["steps"][1]["result"]["files"]["src/runner.rs"]
        .as_str()
        .unwrap();
    assert!(math_src.contains("pub fn calculate_sum("), "{math_src}");
    assert!(
        math_src.contains("// compute_sum comment must stay untouched"),
        "{math_src}"
    );
    assert!(
        math_src.contains("let _label = \"compute_sum\";"),
        "{math_src}"
    );
    assert!(math_src.contains("calculate_sum(2, 3)"), "{math_src}");
    assert!(
        runner_src.contains("use crate::math::calculate_sum;"),
        "{runner_src}"
    );
    assert!(runner_src.contains("calculate_sum(10, 20)"), "{runner_src}");
    assert!(
        runner_src.contains("// compute_sum in comment stays"),
        "{runner_src}"
    );
    assert!(
        runner_src.contains("let _tag = \"compute_sum\";"),
        "{runner_src}"
    );
}

#[test]
fn python_rename_and_split_end_to_end() {
    let adapter = MultiLangAdapter { language: "python" };
    let ctr_tax = make_container(
        "ctr_tax",
        "python",
        "tests/test_billing.py",
        &["import math"],
        &["py_tax", "py_round", "py_label", "py_test_tax"],
    );
    let ctr_inv = make_container(
        "ctr_inv",
        "python",
        "billing/invoice.py",
        &["from tests.test_billing import compute_tax"],
        &["py_invoice"],
    );
    let sym_tax = make_symbol(
        "py_tax",
        "ctr_tax",
        "python",
        "function",
        "compute_tax",
        10,
        "def compute_tax(amount):\n    # compute_tax stays in comment\n    tag = 'compute_tax'\n    return round_cents(amount * 0.1)\n",
        &[("py_round", EdgeKind::Calls)],
    );
    let sym_round = make_symbol(
        "py_round",
        "ctr_tax",
        "python",
        "function",
        "round_cents",
        20,
        "def round_cents(v):\n    return round(v, 2)\n",
        &[],
    );
    let sym_label = make_symbol(
        "py_label",
        "ctr_tax",
        "python",
        "function",
        "format_label",
        30,
        "def format_label(code):\n    return f'[{code}]'\n",
        &[],
    );
    let sym_test = make_symbol(
        "py_test_tax",
        "ctr_tax",
        "python",
        "function",
        "test_compute_tax",
        40,
        "def test_compute_tax():\n    assert compute_tax(100) == 10.0\n",
        &[("py_tax", EdgeKind::Calls)],
    );
    let sym_inv = make_symbol(
        "py_invoice",
        "ctr_inv",
        "python",
        "function",
        "render_invoice",
        10,
        "def render_invoice(total):\n    # compute_tax comment\n    return f'tax={compute_tax(total)} name=\"compute_tax\"'\n",
        &[("py_tax", EdgeKind::Calls)],
    );

    let snap = Snapshot::from_maps(
        BTreeMap::from([
            ("py_tax".into(), sym_tax),
            ("py_round".into(), sym_round),
            ("py_label".into(), sym_label),
            ("py_test_tax".into(), sym_test),
            ("py_invoice".into(), sym_inv),
        ]),
        BTreeMap::from([("ctr_tax".into(), ctr_tax), ("ctr_inv".into(), ctr_inv)]),
    );
    let mut store = seed_snapshot(snap);
    let mut server = SgpServer::new(3, 20);

    // 1. `op: "split"` on Python container.
    let split_resp = run_sgp(
        &mut server,
        &mut store,
        &adapter,
        &json!({ "steps": [{ "op": "split", "target": "tests/test_billing.py" }] }),
    );
    assert!(split_resp.ok, "python split failed: {split_resp:#?}");
    let split_res = &split_resp.result["steps"][0]["result"];
    assert_eq!(split_res["test_cluster"]["suggested_name"], "tests");
    assert_eq!(
        split_res["test_cluster"]["symbols"],
        json!(["test_compute_tax"])
    );
    let clusters = split_res["clusters"].as_array().unwrap();
    assert_eq!(clusters.len(), 2);
    assert_eq!(clusters[0]["suggested_name"], "compute_tax");
    assert_eq!(
        clusters[0]["symbols"],
        json!(["compute_tax", "round_cents"])
    );
    assert_eq!(clusters[0]["external_callers"], json!(["py_invoice"]));
    assert_eq!(clusters[1]["suggested_name"], "format_label");
    assert_eq!(
        split_res["cross_cluster_exports"],
        json!([{
            "symbol_id": "py_tax",
            "name": "compute_tax",
            "from_cluster": "compute_tax",
            "referenced_by_clusters": ["tests"]
        }])
    );

    // 2. `op: "rename"` + `op: "commit"` on Python: updates def, f-string expr, caller, and
    //    `from ... import ...`, while preserving `# comment` and string literals.
    let rename_resp = run_sgp(
        &mut server,
        &mut store,
        &adapter,
        &json!({
            "steps": [
                { "op": "rename", "target": "tests/test_billing.py::compute_tax", "new_name": "calculate_tax" },
                { "op": "commit", "message": "rename compute_tax -> calculate_tax" }
            ]
        }),
    );
    assert!(rename_resp.ok, "python rename failed: {rename_resp:#?}");
    let read_resp = run_sgp(
        &mut server,
        &mut store,
        &adapter,
        &json!({
            "steps": [
                { "op": "read", "scope": "file", "target": "tests/test_billing.py", "bodies": true },
                { "op": "read", "scope": "file", "target": "billing/invoice.py", "bodies": true }
            ]
        }),
    );
    let tax_src = read_resp.result["steps"][0]["result"]["files"]["tests/test_billing.py"]
        .as_str()
        .unwrap();
    let inv_src = read_resp.result["steps"][1]["result"]["files"]["billing/invoice.py"]
        .as_str()
        .unwrap();
    assert!(tax_src.contains("def calculate_tax(amount):"), "{tax_src}");
    assert!(
        tax_src.contains("# compute_tax stays in comment"),
        "{tax_src}"
    );
    assert!(tax_src.contains("tag = 'compute_tax'"), "{tax_src}");
    assert!(tax_src.contains("assert calculate_tax(100)"), "{tax_src}");
    assert!(
        inv_src.contains("from tests.test_billing import calculate_tax"),
        "{inv_src}"
    );
    assert!(
        inv_src.contains("f'tax={calculate_tax(total)}"),
        "{inv_src}"
    );
    assert!(inv_src.contains("# compute_tax comment"), "{inv_src}");
    assert!(inv_src.contains("name=\"compute_tax\""), "{inv_src}");
}

#[test]
fn typescript_rename_split_and_tx_overlay_end_to_end() {
    let adapter = MultiLangAdapter {
        language: "typescript",
    };
    let ctr_price = make_container(
        "ctr_price",
        "typescript",
        "src/price.test.ts",
        &[],
        &["ts_fmt", "ts_currency", "ts_slug", "ts_test"],
    );
    let ctr_cart = make_container(
        "ctr_cart",
        "typescript",
        "src/cart.ts",
        &["import { formatPrice } from \"./price.test.js\";"],
        &["ts_cart"],
    );
    let sym_fmt = make_symbol(
        "ts_fmt",
        "ctr_price",
        "typescript",
        "function",
        "formatPrice",
        10,
        "export function formatPrice(n: number): string {\n  // formatPrice stays in comment\n  const label = \"formatPrice\";\n  return currencySymbol() + n;\n}\n",
        &[("ts_currency", EdgeKind::Calls)],
    );
    let sym_currency = make_symbol(
        "ts_currency",
        "ctr_price",
        "typescript",
        "function",
        "currencySymbol",
        20,
        "function currencySymbol(): string { return \"$\"; }\n",
        &[],
    );
    let sym_slug = make_symbol(
        "ts_slug",
        "ctr_price",
        "typescript",
        "function",
        "slugifyTitle",
        30,
        "export function slugifyTitle(s: string): string { return s.toLowerCase(); }\n",
        &[],
    );
    let sym_test = make_symbol(
        "ts_test",
        "ctr_price",
        "typescript",
        "test",
        "formats price",
        40,
        "test(\"formats price\", () => { expect(formatPrice(5)).toBe(\"$5\"); });\n",
        &[("ts_fmt", EdgeKind::Calls)],
    );
    let sym_cart = make_symbol(
        "ts_cart",
        "ctr_cart",
        "typescript",
        "function",
        "cartSummary",
        10,
        "export function cartSummary(n: number): string {\n  return `total: ${formatPrice(n)} (formatPrice)`;\n}\n",
        &[("ts_fmt", EdgeKind::Calls)],
    );

    let snap = Snapshot::from_maps(
        BTreeMap::from([
            ("ts_fmt".into(), sym_fmt),
            ("ts_currency".into(), sym_currency),
            ("ts_slug".into(), sym_slug),
            ("ts_test".into(), sym_test),
            ("ts_cart".into(), sym_cart),
        ]),
        BTreeMap::from([
            ("ctr_price".into(), ctr_price),
            ("ctr_cart".into(), ctr_cart),
        ]),
    );
    let mut store = seed_snapshot(snap);
    let mut server = SgpServer::new(3, 20);

    // 1. Multi-step tx: `rename` then `split` in the SAME open transaction sees the renamed symbol!
    let pipeline_resp = run_sgp(
        &mut server,
        &mut store,
        &adapter,
        &json!({
            "steps": [
                { "op": "rename", "target": "src/price.test.ts::formatPrice", "new_name": "renderPrice" },
                { "op": "split", "target": "src/price.test.ts" },
                { "op": "commit", "message": "rename formatPrice -> renderPrice" }
            ]
        }),
    );
    assert!(
        pipeline_resp.ok,
        "ts rename+split+commit failed: {pipeline_resp:#?}"
    );
    let split_in_tx = &pipeline_resp.result["steps"][1]["result"];
    assert!(split_in_tx["tx_id"].is_u64(), "expected tx_id on tx split");
    assert_eq!(split_in_tx["test_cluster"]["suggested_name"], "tests");
    let clusters = split_in_tx["clusters"].as_array().unwrap();
    assert_eq!(clusters.len(), 2);
    assert_eq!(clusters[0]["suggested_name"], "render_price");
    assert_eq!(
        clusters[0]["symbols"],
        json!(["renderPrice", "currencySymbol"])
    );
    assert_eq!(clusters[0]["external_callers"], json!(["ts_cart"]));
    assert_eq!(clusters[1]["suggested_name"], "slugify_title");
    assert_eq!(
        split_in_tx["cross_cluster_exports"],
        json!([{
            "symbol_id": "ts_fmt",
            "name": "renderPrice",
            "from_cluster": "render_price",
            "referenced_by_clusters": ["tests"]
        }])
    );

    // Verify TypeScript template-literal interpolation was rewritten while literal text stayed intact.
    let read_resp = run_sgp(
        &mut server,
        &mut store,
        &adapter,
        &json!({
            "steps": [
                { "op": "read", "scope": "file", "target": "src/cart.ts", "bodies": true }
            ]
        }),
    );
    let cart_src = read_resp.result["steps"][0]["result"]["files"]["src/cart.ts"]
        .as_str()
        .unwrap();
    assert!(
        cart_src.contains("import { renderPrice } from \"./price.test.js\";"),
        "{cart_src}"
    );
    assert!(
        cart_src.contains("return `total: ${renderPrice(n)} (formatPrice)`;"),
        "{cart_src}"
    );

    // 2. Metadata-only rename leaves body and callers untouched.
    let meta_resp = run_sgp(
        &mut server,
        &mut store,
        &adapter,
        &json!({
            "steps": [
                { "op": "rename", "target": "src/price.test.ts::slugifyTitle", "new_name": "slugify", "update_references": false },
                { "op": "commit", "message": "metadata-only rename" }
            ]
        }),
    );
    assert!(meta_resp.ok, "metadata-only rename failed: {meta_resp:#?}");
    let meta_res = &meta_resp.result["steps"][0]["result"];
    assert_eq!(meta_res["old_name"], "slugifyTitle");
    assert_eq!(meta_res["new_name"], "slugify");
    assert_eq!(meta_res["update_references"], false);

    // 3. `suggest_split` schema forbids additional properties and rejects unknown parameters fail-closed.
    let schemas = SgpServer::tool_schemas();
    let tools = schemas.as_array().expect("tool schemas must be an array");
    let split_schema = tools
        .iter()
        .find(|t| t["name"] == "suggest_split")
        .expect("suggest_split schema must be registered");
    assert_eq!(
        split_schema["inputSchema"]["additionalProperties"],
        json!(false)
    );
    let err_resp = server.handle(
        &mut store,
        &adapter,
        &ToolRequest {
            session_id: "ts-test".into(),
            tool: "suggest_split".into(),
            params: json!({ "path": "src/price.test.ts", "txid": 5 }),
        },
    );
    assert!(!err_resp.ok, "unknown parameter `txid` must be rejected");
    let err = err_resp.result["error"].as_str().unwrap_or("");
    assert!(err.contains("unknown parameter `txid`"), "{err_resp:#?}");
}

#[test]
fn ts_symbol_backed_imports_and_reexports_rename_end_to_end() {
    let adapter = MultiLangAdapter {
        language: "typescript",
    };
    let mut containers = BTreeMap::new();
    for (id, p, m) in [
        ("c_lbl", "src/labels.ts", &["s_fimp", "s_def"][..]),
        ("c_oth", "src/other.ts", &["s_oth"][..]),
        ("c_use", "src/consumer.ts", &["s_imp", "s_fn"][..]),
        ("c_als", "src/aliased.ts", &["s_aimp", "s_afn"][..]),
        ("c_idx", "src/index.ts", &["s_re", "s_ore"][..]),
    ] {
        containers.insert(id.into(), make_container(id, "typescript", p, &[], m));
    }
    let call_def = [("s_def", EdgeKind::Calls)];
    let ref_def = [("s_def", EdgeKind::References)];
    let ref_oth = [("s_oth", EdgeKind::References)];
    let mut symbols = BTreeMap::new();
    let mut add = |id: &str, c, k, n, b, refs| {
        let rank = if k == "import" { 0 } else { 10 };
        symbols.insert(
            id.into(),
            make_symbol(id, c, "typescript", k, n, rank, b, refs),
        );
    };
    let ext_use = "import { makeLabel as foreign } from './other';";
    let lbl_def = "export function makeLabel(x: string) { return x; }";
    let sib_def = "export function makeLabel() { return 'other'; }";
    let dir_use = "import { makeLabel } from './labels';";
    let call_fn = "export function renderBadge(s: string) { return makeLabel(s); }";
    let als_use = "import { makeLabel as lbl } from './labels';";
    let tag_fn = "export function renderTag(s: string) { return lbl(s); }";
    let bar_exp = "export { makeLabel } from './labels';";
    let dup_exp = "export { makeLabel as otherLabel } from './other';";
    add("s_fimp", "c_lbl", "import", "__import_0", ext_use, &[]);
    add("s_def", "c_lbl", "function", "makeLabel", lbl_def, &[]);
    add("s_oth", "c_oth", "function", "makeLabel", sib_def, &[]);
    add("s_imp", "c_use", "import", "__import_0", dir_use, &[]);
    add(
        "s_fn",
        "c_use",
        "function",
        "renderBadge",
        call_fn,
        &call_def,
    );
    add("s_aimp", "c_als", "import", "__import_0", als_use, &[]);
    add("s_afn", "c_als", "function", "renderTag", tag_fn, &call_def);
    add("s_re", "c_idx", "reexport", "__init_0", bar_exp, &ref_def);
    add("s_ore", "c_idx", "reexport", "__init_1", dup_exp, &ref_oth);
    let mut store = seed_snapshot(Snapshot::from_maps(symbols, containers));
    let mut server = SgpServer::new(3, 20);
    let resp = run_sgp(
        &mut server,
        &mut store,
        &adapter,
        &json!({ "steps": [
            { "op": "rename", "target": "src/labels.ts::makeLabel", "new_name": "formatLabel" },
            { "op": "commit", "message": "rename makeLabel -> formatLabel" }
        ]}),
    );
    assert!(resp.ok, "ts symbol-backed import rename failed: {resp:#?}");
    let res = &resp.result["steps"][0]["result"];
    let paths: BTreeSet<&str> = res["updated_imports"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|imp| imp["path"].as_str())
        .collect();
    let expected = BTreeSet::from(["src/consumer.ts", "src/aliased.ts", "src/index.ts"]);
    assert_eq!(paths, expected, "{res:#}");
    let unchanged = res["unchanged_callers"].as_array().unwrap();
    assert!(
        unchanged.iter().any(|c| c["name"] == "renderTag"),
        "{res:#}"
    );
    let read = run_sgp(
        &mut server,
        &mut store,
        &adapter,
        &json!({ "steps": [
            { "op": "read", "scope": "file", "target": "src/consumer.ts", "bodies": true },
            { "op": "read", "scope": "file", "target": "src/aliased.ts", "bodies": true },
            { "op": "read", "scope": "file", "target": "src/index.ts", "bodies": true },
            { "op": "read", "scope": "file", "target": "src/labels.ts", "bodies": true }
        ]}),
    );
    assert!(read.ok, "read after rename failed: {read:#?}");
    let src = |i: usize, p: &str| {
        read.result["steps"][i]["result"]["files"][p]
            .as_str()
            .unwrap()
    };
    let (use_s, als_s) = (src(0, "src/consumer.ts"), src(1, "src/aliased.ts"));
    let (idx_s, lbl_s) = (src(2, "src/index.ts"), src(3, "src/labels.ts"));
    assert!(
        use_s.contains("import { formatLabel } from './labels';"),
        "{use_s}"
    );
    assert!(use_s.contains("return formatLabel(s);"), "{use_s}");
    assert!(
        als_s.contains("import { formatLabel as lbl } from './labels';"),
        "{als_s}"
    );
    assert!(als_s.contains("return lbl(s);"), "{als_s}");
    assert!(
        idx_s.contains("export { formatLabel } from './labels';"),
        "{idx_s}"
    );
    assert!(
        idx_s.contains("export { makeLabel as otherLabel } from './other';"),
        "{idx_s}"
    );
    assert!(lbl_s.contains("export function formatLabel("), "{lbl_s}");
    assert!(
        lbl_s.contains("import { makeLabel as foreign } from './other';"),
        "{lbl_s}"
    );
}

#[test]
fn rename_symbol_budget_accounts_for_symbol_backed_imports() {
    let adapter = MultiLangAdapter {
        language: "typescript",
    };
    let call_def = [("s_def", EdgeKind::Calls)];
    let mut syms = BTreeMap::new();
    let mut add = |id: &str, c, k, n, b, refs| {
        let rank = if k == "import" { 0 } else { 10 };
        syms.insert(
            id.into(),
            make_symbol(id, c, "typescript", k, n, rank, b, refs),
        );
    };
    add(
        "s_def",
        "c_l",
        "function",
        "makeLabel",
        "export function makeLabel() { return 1; }",
        &[],
    );
    add(
        "s_imp",
        "c_u",
        "import",
        "__import_0",
        "import { makeLabel } from './labels';",
        &[],
    );
    add(
        "s_fn",
        "c_u",
        "function",
        "useLabel",
        "export function useLabel() { return makeLabel(); }",
        &call_def,
    );
    let ctrs = BTreeMap::from([
        (
            "c_l".into(),
            make_container("c_l", "typescript", "src/labels.ts", &[], &["s_def"]),
        ),
        (
            "c_u".into(),
            make_container(
                "c_u",
                "typescript",
                "src/consumer.ts",
                &[],
                &["s_imp", "s_fn"],
            ),
        ),
    ]);
    let mut store = seed_snapshot(Snapshot::from_maps(syms, ctrs));
    let mut tight = SgpServer::with_limits(3, 20, 8, 2);
    let step =
        json!({ "op": "rename", "target": "src/labels.ts::makeLabel", "new_name": "formatLabel" });
    let err_resp = run_sgp(
        &mut tight,
        &mut store,
        &adapter,
        &json!({ "steps": [step] }),
    );
    assert!(!err_resp.ok, "stage limit overflow must fail");
    let err = err_resp.result["error"]["reason"].as_str().unwrap_or("");
    assert!(
        err.contains("exceed the per-tx limit of 2"),
        "{err_resp:#?}"
    );
    let mut exact = SgpServer::with_limits(3, 20, 8, 3);
    let ok_resp = run_sgp(
        &mut exact,
        &mut store,
        &adapter,
        &json!({ "steps": [step, { "op": "commit", "message": "rename within budget" }] }),
    );
    assert!(ok_resp.ok, "exact stage budget must succeed: {ok_resp:#?}");
}
