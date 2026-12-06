//! End-to-end tests for SGP `suggest_split` / `op: "split"` fragment suppression,
//! import association (`associated_imports`, `shared_imports`, `omitted_fragments`),
//! and the `include_fragments` opt-in parameter across real TypeScript and Rust adapters.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration tests assert expected pipeline behavior directly"
)]

use sace_adapter_rs::RustAdapter;
use sace_adapter_ts::TsAdapter;
use sace_engine::{LanguageAdapter, MemoryStore, ObjectStore};
use sace_model::Snapshot;
use sace_sgp::{SgpServer, ToolRequest, ToolResponse, sgp};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT_SCRATCH: AtomicUsize = AtomicUsize::new(0);

const TS_ORDERS_MODULE: &str = r#"// Order lifecycle handlers.
import { auditLog } from "./audit";
import { reserveInventory } from "./inventory";
import { refundPayment } from "./payments";
import { unlockDraft } from "./drafts";

// --- Open order ---

export interface OpenOrderInput {
  orderId: string;
  sku: string;
}

function validateOpenOrder(input: OpenOrderInput): string {
  return `${input.orderId}:${input.sku}`;
}

export function openOrder(input: OpenOrderInput): string {
  const key = validateOpenOrder(input);
  reserveInventory(key);
  auditLog("open", key);
  return key;
}

// --- Cancel order ---

export interface CancelOrderInput {
  orderId: string;
  reason: string;
}

function formatCancelReason(input: CancelOrderInput): string {
  return `${input.orderId} (${input.reason})`;
}

export function cancelOrder(input: CancelOrderInput): string {
  const note = formatCancelReason(input);
  refundPayment(note);
  auditLog("cancel", note);
  return note;
}

// --- Return order to draft ---

export interface ReturnToDraftInput {
  orderId: string;
  actor: string;
}

function buildDraftTicket(input: ReturnToDraftInput): string {
  return `${input.orderId}@${input.actor}`;
}

export function returnOrderToDraft(input: ReturnToDraftInput): string {
  const ticket = buildDraftTicket(input);
  unlockDraft(ticket);
  auditLog("return", ticket);
  return ticket;
}
"#;

const RUST_ORDERS_MODULE: &str = r#"//! Order lifecycle module.

use std::fmt::Write as _;

// --- Open order ---

pub struct OpenOrder {
    pub id: String,
}

fn format_open_order(order: &OpenOrder) -> String {
    let mut out = String::new();
    let _ = write!(out, "open:{}", order.id);
    out
}

pub fn open_order(order: &OpenOrder) -> String {
    format_open_order(order)
}

// --- Cancel order ---

pub struct CancelOrder {
    pub id: String,
}

fn format_cancel_order(order: &CancelOrder) -> String {
    let mut out = String::new();
    let _ = write!(out, "cancel:{}", order.id);
    out
}

pub fn cancel_order(order: &CancelOrder) -> String {
    format_cancel_order(order)
}

// --- Return order to draft ---

pub struct ReturnOrderToDraft {
    pub id: String,
}

pub fn return_order_to_draft(order: &ReturnOrderToDraft) -> String {
    format!("draft:{}", order.id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opens_order() {
        let order = OpenOrder { id: "o1".into() };
        assert_eq!(open_order(&order), "open:o1");
    }
}
"#;

fn seed_snapshot(snap: Snapshot) -> MemoryStore {
    let (store, _) = MemoryStore::init_with_root(snap, "main");
    store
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
                session_id: "sgp-split-defaults".into(),
                tool: tool.into(),
                params,
            },
        )
    })
}

fn write_files(root: &Path, files: &[(&str, &str)]) {
    for (rel, body) in files {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&path, body).unwrap();
    }
}

#[test]
fn suggest_split_schema_and_param_validation() {
    let schemas = SgpServer::tool_schemas();
    let split_schema = schemas
        .as_array()
        .expect("tool schemas array")
        .iter()
        .find(|t| t["name"] == "suggest_split")
        .expect("suggest_split schema registered");
    assert_eq!(
        split_schema["inputSchema"]["properties"]["include_fragments"]["type"],
        json!("boolean")
    );
    assert_eq!(
        split_schema["inputSchema"]["additionalProperties"],
        json!(false)
    );

    let adapter = TsAdapter::default();
    let snap = adapter
        .parse_in_memory("src/orders.ts", TS_ORDERS_MODULE)
        .unwrap();
    let mut store = seed_snapshot(snap);
    let mut server = SgpServer::new(3, 20);

    let bad_type = server.handle(
        &mut store,
        &adapter,
        &ToolRequest {
            session_id: "validation".into(),
            tool: "suggest_split".into(),
            params: json!({
                "path": "src/orders.ts",
                "include_fragments": "yes"
            }),
        },
    );
    assert!(!bad_type.ok, "non-boolean include_fragments must fail");
    let err = bad_type.result["error"].as_str().unwrap_or("");
    assert!(
        err.contains("include_fragments") && err.contains("boolean"),
        "{bad_type:#?}"
    );

    let unknown = server.handle(
        &mut store,
        &adapter,
        &ToolRequest {
            session_id: "validation".into(),
            tool: "suggest_split".into(),
            params: json!({
                "path": "src/orders.ts",
                "bogus_flag": true
            }),
        },
    );
    assert!(!unknown.ok, "unknown parameter must fail");
    assert!(
        unknown.result["error"]
            .as_str()
            .unwrap_or("")
            .contains("unknown parameter `bogus_flag`"),
        "{unknown:#?}"
    );
}

#[test]
fn typescript_suggest_split_suppresses_fragments_and_classifies_imports() {
    let adapter = TsAdapter::default();
    let snap = adapter
        .parse_in_memory("src/orders.ts", TS_ORDERS_MODULE)
        .unwrap();
    let mut store = seed_snapshot(snap);
    let mut server = SgpServer::new(3, 20);

    // Default call suppresses import/trivia/whitespace fragments and groups the 3 cohesive handlers.
    let default_resp = run_sgp(
        &mut server,
        &mut store,
        &adapter,
        &json!({
            "steps": [{ "op": "split", "target": "src/orders.ts" }]
        }),
    );
    assert!(default_resp.ok, "default split failed: {default_resp:#?}");
    let default_res = &default_resp.result["steps"][0]["result"];
    assert_eq!(default_res["path"], "src/orders.ts");

    let omitted = default_res["omitted_fragments"]
        .as_u64()
        .expect("omitted_fragments must be a number");
    assert!(
        omitted > 0,
        "default split must suppress import/trivia fragments: {default_res:#}"
    );

    let default_clusters = default_res["clusters"].as_array().unwrap();
    assert_eq!(
        default_clusters.len(),
        3,
        "expected exactly 3 domain clusters (open/cancel/return): {default_res:#}"
    );

    let mut all_cluster_syms = BTreeSet::new();
    let mut total_associated_imports = 0usize;
    for cluster in default_clusters {
        let syms = cluster["symbols"].as_array().unwrap();
        for sym in syms {
            let name = sym.as_str().unwrap();
            assert!(
                !name.starts_with("__import_") && !name.starts_with("__trivia_"),
                "fragment `{name}` leaked into default cluster: {cluster:#}"
            );
            all_cluster_syms.insert(name.to_string());
        }
        total_associated_imports += cluster["associated_imports"].as_array().map_or(0, Vec::len);
    }
    for expected in ["openOrder", "cancelOrder", "returnOrderToDraft"] {
        assert!(
            all_cluster_syms.contains(expected),
            "missing expected domain symbol `{expected}`: {all_cluster_syms:?}"
        );
    }

    let shared_imports = default_res["shared_imports"].as_array().map_or(0, Vec::len);
    assert!(
        total_associated_imports > 0 || shared_imports > 0,
        "expected associated_imports or shared_imports to be populated: {default_res:#}"
    );

    // Opt-in `include_fragments: true` returns the raw ungrouped fragments.
    let raw_resp = run_sgp(
        &mut server,
        &mut store,
        &adapter,
        &json!({
            "steps": [{ "op": "split", "target": "src/orders.ts", "include_fragments": true }]
        }),
    );
    assert!(raw_resp.ok, "raw split failed: {raw_resp:#?}");
    let raw_res = &raw_resp.result["steps"][0]["result"];
    assert_eq!(raw_res["omitted_fragments"].as_u64().unwrap_or(0), 0);
    let raw_clusters = raw_res["clusters"].as_array().unwrap();
    assert!(
        raw_clusters.len() > default_clusters.len(),
        "include_fragments: true must return more clusters than default ({} vs {}): {raw_res:#}",
        raw_clusters.len(),
        default_clusters.len()
    );
    let has_fragment_cluster = raw_clusters.iter().any(|c| {
        c["symbols"].as_array().is_some_and(|syms| {
            syms.iter().any(|s| {
                s.as_str()
                    .is_some_and(|n| n.starts_with("__import_") || n.starts_with("__trivia_"))
            })
        })
    });
    assert!(
        has_fragment_cluster,
        "include_fragments: true must surface raw import/trivia clusters: {raw_res:#}"
    );
}

#[test]
fn rust_suggest_split_clusters_domain_groups_and_respects_include_fragments() {
    let root = std::env::temp_dir().join(format!(
        "sace-split-defaults-rs-{}-{}",
        std::process::id(),
        NEXT_SCRATCH.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&root);
    write_files(
        &root,
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"orders-demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
            ),
            ("src/lib.rs", "pub mod orders;\n"),
            ("src/orders.rs", RUST_ORDERS_MODULE),
        ],
    );

    let adapter = RustAdapter::default();
    let imported = adapter
        .import_files(
            &root.to_string_lossy(),
            &["src/lib.rs".into(), "src/orders.rs".into()],
        )
        .unwrap();
    let mut store = seed_snapshot(imported);
    let mut server = SgpServer::new(3, 20).with_repo_root(&root);

    let default_resp = run_sgp(
        &mut server,
        &mut store,
        &adapter,
        &json!({
            "steps": [{ "op": "split", "target": "src/orders.rs" }]
        }),
    );
    assert!(
        default_resp.ok,
        "rust default split failed: {default_resp:#?}"
    );
    let default_res = &default_resp.result["steps"][0]["result"];
    assert_eq!(default_res["test_cluster"]["suggested_name"], "tests");
    let clusters = default_res["clusters"].as_array().unwrap();
    assert_eq!(
        clusters.len(),
        3,
        "expected 3 cohesive Rust domain clusters: {default_res:#}"
    );

    let raw_resp = run_sgp(
        &mut server,
        &mut store,
        &adapter,
        &json!({
            "steps": [{ "op": "split", "target": "src/orders.rs", "include_fragments": true }]
        }),
    );
    assert!(raw_resp.ok, "rust raw split failed: {raw_resp:#?}");
    let raw_res = &raw_resp.result["steps"][0]["result"];
    assert_eq!(raw_res["omitted_fragments"].as_u64().unwrap_or(0), 0);
    assert!(
        raw_res["clusters"].as_array().unwrap().len() >= clusters.len(),
        "raw split must have at least as many clusters as default: {raw_res:#}"
    );

    let _ = fs::remove_dir_all(&root);
}
