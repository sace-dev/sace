#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "unit tests assert expected split suggestions directly"
)]

use super::{
    SplitBoundarySymbol, SplitOptions, suggest_split, suggest_split_with_options, to_snake_slug,
};
use sace_model::{Container, Contract, DependencyEdge, EdgeKind, Snapshot, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

fn make_container(id: &str, path: &str, imports: &[&str], members: &[&str]) -> Container {
    let mut c = Container::new(id, "generic", "module", path, false);
    c.external_imports = imports.iter().map(|s| (*s).to_owned()).collect();
    c.members = members.iter().map(|s| (*s).to_owned()).collect();
    c.rehash();
    c
}

fn make_sym(
    id: &str,
    container_id: &str,
    name: &str,
    parent_id: Option<&str>,
    order_rank: u64,
    body: &str,
    refs: &[(&str, EdgeKind)],
) -> SymbolVersion {
    let mut sv = SymbolVersion {
        symbol_id: id.to_owned(),
        alive: true,
        language: "generic".to_owned(),
        kind: "function".to_owned(),
        display_name: name.to_owned(),
        namespace: "value".to_owned(),
        container_id: container_id.to_owned(),
        parent_id: parent_id.map(str::to_owned),
        visibility: "exported".to_owned(),
        body: body.to_owned(),
        doc: String::new(),
        contract: Contract::new("generic", name),
        refs: refs
            .iter()
            .map(|(to, kind)| DependencyEdge {
                to: (*to).to_owned(),
                kind: kind.clone(),
            })
            .collect::<BTreeSet<_>>(),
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

fn with_kind_ns(mut sv: SymbolVersion, kind: &str, namespace: &str) -> SymbolVersion {
    sv.kind = kind.to_owned();
    sv.namespace = namespace.to_owned();
    sv.rehash();
    sv
}

fn no_tests(_: &SymbolVersion, _: &str) -> bool {
    false
}

fn name_starts_with_test(sv: &SymbolVersion, _: &str) -> bool {
    sv.display_name.starts_with("test_") || sv.display_name == "tests"
}

fn pad_lines(header: &str, extra_lines: usize) -> String {
    let mut out = String::from(header);
    for idx in 0..extra_lines {
        let _ = write!(out, "\n  const step_{idx} = {idx};");
    }
    out.push_str("\n}");
    out
}

#[test]
fn missing_container_returns_error() {
    let snap = Snapshot::default();
    let err = suggest_split(&snap, "ctr_missing", no_tests).unwrap_err();
    assert!(err.contains("container not found"), "{err}");
}

#[test]
fn empty_and_single_symbol_containers() {
    let c_empty = make_container("ctr_empty", "src/empty.x", &["import a"], &[]);
    let snap_empty = Snapshot::from_maps(
        BTreeMap::new(),
        BTreeMap::from([("ctr_empty".into(), c_empty)]),
    );
    let res = suggest_split(&snap_empty, "ctr_empty", no_tests).unwrap();
    assert_eq!(res.container_id, "ctr_empty");
    assert_eq!(res.path, "src/empty.x");
    assert_eq!(res.total_lines, 1);
    assert!(res.test_cluster.is_none());
    assert!(res.clusters.is_empty());
    assert!(res.cross_cluster_exports.is_empty());
    assert!(res.shared_imports.is_empty());
    assert_eq!(res.omitted_fragments, 0);

    let s1 = make_sym("s1", "ctr_one", "onlyFunc", None, 10, "line1\nline2", &[]);
    let c_one = make_container("ctr_one", "src/one.x", &[], &["s1"]);
    let snap_one = Snapshot::from_maps(
        BTreeMap::from([("s1".into(), s1)]),
        BTreeMap::from([("ctr_one".into(), c_one)]),
    );
    let res = suggest_split(&snap_one, "ctr_one", no_tests).unwrap();
    assert_eq!(res.total_lines, 2);
    assert_eq!(res.clusters.len(), 1);
    assert_eq!(res.clusters[0].suggested_name, "only_func");
    assert_eq!(res.clusters[0].line_count, 2);
    assert_eq!(res.clusters[0].symbol_ids, vec!["s1"]);
    assert_eq!(res.clusters[0].symbols, vec!["onlyFunc"]);
    assert_eq!(res.clusters[0].internal_edges, 0);
    assert!(res.clusters[0].external_callers.is_empty());
    assert!(res.clusters[0].associated_imports.is_empty());
    assert!(res.shared_imports.is_empty());
    assert_eq!(res.omitted_fragments, 0);
}

#[test]
fn connected_components_and_anchor_naming_are_deterministic() {
    // Cluster 1: hub `parser` has degree 2 (edges to `lex` and `ast`), even though `lex` has lower rank.
    // Cluster 2: `render` -> `escape` (equal degree 1, so lowest rank `render` wins).
    // External caller in `ctr_main` calls `parser`.
    let lex = make_sym("s_lex", "ctr_big", "lexToken", None, 10, "l1\nl2", &[]);
    let parser = make_sym(
        "s_parse",
        "ctr_big",
        "parseExpr",
        None,
        20,
        "p1\np2\np3",
        &[
            ("s_lex", EdgeKind::Calls),
            ("s_ast", EdgeKind::TypeRef),
            ("s_unresolved", EdgeKind::Unresolved),
        ],
    );
    let ast = make_sym("s_ast", "ctr_big", "AstNode", None, 30, "a1", &[]);
    let render = make_sym(
        "s_render",
        "ctr_big",
        "renderHtml",
        None,
        40,
        "r1\nr2",
        &[("s_escape", EdgeKind::Calls)],
    );
    let escape = make_sym("s_escape", "ctr_big", "escapeText", None, 50, "e1", &[]);
    let ext = make_sym(
        "s_main",
        "ctr_main",
        "main",
        None,
        10,
        "m1",
        &[("s_parse", EdgeKind::Calls)],
    );

    let ctr_big = make_container(
        "ctr_big",
        "src/big.x",
        &["import std"],
        &["s_lex", "s_parse", "s_ast", "s_render", "s_escape"],
    );
    let ctr_main = make_container("ctr_main", "src/main.x", &[], &["s_main"]);
    let snap = Snapshot::from_maps(
        BTreeMap::from([
            ("s_lex".into(), lex),
            ("s_parse".into(), parser),
            ("s_ast".into(), ast),
            ("s_render".into(), render),
            ("s_escape".into(), escape),
            ("s_main".into(), ext),
        ]),
        BTreeMap::from([("ctr_big".into(), ctr_big), ("ctr_main".into(), ctr_main)]),
    );

    let res = suggest_split(&snap, "ctr_big", no_tests).unwrap();
    assert_eq!(res.total_lines, 1 + 2 + 3 + 1 + 2 + 1);
    assert!(res.test_cluster.is_none());
    assert_eq!(res.clusters.len(), 2);

    // Component 1 sorted first because min order_rank = 10 (`s_lex`), named by hub `parseExpr`.
    let c0 = &res.clusters[0];
    assert_eq!(c0.suggested_name, "parse_expr");
    assert_eq!(c0.line_count, 6);
    assert_eq!(c0.symbol_ids, vec!["s_lex", "s_parse", "s_ast"]);
    assert_eq!(c0.symbols, vec!["lexToken", "parseExpr", "AstNode"]);
    assert_eq!(c0.internal_edges, 2);
    assert_eq!(c0.external_callers, vec!["s_main"]);

    // Component 2 sorted second (min order_rank = 40), named by lowest-rank anchor `renderHtml`.
    let c1 = &res.clusters[1];
    assert_eq!(c1.suggested_name, "render_html");
    assert_eq!(c1.line_count, 3);
    assert_eq!(c1.symbol_ids, vec!["s_render", "s_escape"]);
    assert_eq!(c1.internal_edges, 1);
    assert!(c1.external_callers.is_empty());
    assert!(res.cross_cluster_exports.is_empty());
}

#[test]
fn parent_and_children_never_split_apart_and_propagate_edges() {
    // Parent `Engine` has two children `Engine::start` and `Engine::stop` (no edges between them).
    // `Engine::stop` calls top-level `flush`. All 4 must stay in one cluster.
    let engine = make_sym("s_eng", "ctr_a", "Engine", None, 10, "e1", &[]);
    let start = make_sym("s_start", "ctr_a", "start", Some("s_eng"), 11, "s1", &[]);
    let stop = make_sym(
        "s_stop",
        "ctr_a",
        "stop",
        Some("s_eng"),
        12,
        "t1",
        &[("s_flush", EdgeKind::Calls)],
    );
    let flush = make_sym("s_flush", "ctr_a", "flush", None, 20, "f1", &[]);
    let other = make_sym("s_other", "ctr_a", "unrelated", None, 30, "o1", &[]);

    let ctr = make_container(
        "ctr_a",
        "src/a.x",
        &[],
        &["s_eng", "s_start", "s_stop", "s_flush", "s_other"],
    );
    let snap = Snapshot::from_maps(
        BTreeMap::from([
            ("s_eng".into(), engine),
            ("s_start".into(), start),
            ("s_stop".into(), stop),
            ("s_flush".into(), flush),
            ("s_other".into(), other),
        ]),
        BTreeMap::from([("ctr_a".into(), ctr)]),
    );

    let res = suggest_split(&snap, "ctr_a", no_tests).unwrap();
    assert_eq!(res.clusters.len(), 2);
    assert_eq!(res.clusters[0].suggested_name, "engine");
    assert_eq!(
        res.clusters[0].symbol_ids,
        vec!["s_eng", "s_start", "s_stop", "s_flush"]
    );
    assert_eq!(res.clusters[1].suggested_name, "unrelated");
    assert_eq!(res.clusters[1].symbol_ids, vec!["s_other"]);
}

#[test]
fn separates_tests_and_detects_cross_cluster_visibility_boundaries() {
    let alpha = make_sym("s_alpha", "ctr_m", "alpha", None, 10, "a1\na2", &[]);
    let beta = make_sym("s_beta", "ctr_m", "beta", None, 20, "b1", &[]);
    let t_mod = make_sym("s_tests", "ctr_m", "tests", None, 30, "t0", &[]);
    let t1 = make_sym(
        "s_t1",
        "ctr_m",
        "test_alpha_and_beta",
        Some("s_tests"),
        31,
        "t1\nt2",
        &[("s_alpha", EdgeKind::Calls), ("s_beta", EdgeKind::Calls)],
    );

    let ctr = make_container(
        "ctr_m",
        "src/m.x",
        &[],
        &["s_alpha", "s_beta", "s_tests", "s_t1"],
    );
    let snap = Snapshot::from_maps(
        BTreeMap::from([
            ("s_alpha".into(), alpha),
            ("s_beta".into(), beta),
            ("s_tests".into(), t_mod),
            ("s_t1".into(), t1),
        ]),
        BTreeMap::from([("ctr_m".into(), ctr)]),
    );

    let res = suggest_split(&snap, "ctr_m", name_starts_with_test).unwrap();
    let tc = res.test_cluster.expect("test cluster must be present");
    assert_eq!(tc.suggested_name, "tests");
    assert_eq!(tc.symbol_ids, vec!["s_tests", "s_t1"]);
    assert_eq!(tc.line_count, 3);

    // `alpha` and `beta` stay separate (test edges must NOT merge production clusters!).
    assert_eq!(res.clusters.len(), 2);
    assert_eq!(res.clusters[0].suggested_name, "alpha");
    assert_eq!(res.clusters[1].suggested_name, "beta");

    // Both `alpha` and `beta` are referenced by `tests` -> appear in cross_cluster_exports.
    assert_eq!(
        res.cross_cluster_exports,
        vec![
            SplitBoundarySymbol {
                symbol_id: "s_alpha".into(),
                name: "alpha".into(),
                from_cluster: "alpha".into(),
                referenced_by_clusters: vec!["tests".into()],
            },
            SplitBoundarySymbol {
                symbol_id: "s_beta".into(),
                name: "beta".into(),
                from_cluster: "beta".into(),
                referenced_by_clusters: vec!["tests".into()],
            },
        ]
    );
}

#[test]
fn deduplicates_identical_cluster_slugs() {
    let s1 = make_sym("s1", "ctr_d", "FooBar", None, 10, "a", &[]);
    let s2 = make_sym("s2", "ctr_d", "foo_bar", None, 20, "b", &[]);
    let s3 = make_sym("s3", "ctr_d", "FOO::BAR", None, 30, "c", &[]);
    let ctr = make_container("ctr_d", "src/d.x", &[], &["s1", "s2", "s3"]);
    let snap = Snapshot::from_maps(
        BTreeMap::from([("s1".into(), s1), ("s2".into(), s2), ("s3".into(), s3)]),
        BTreeMap::from([("ctr_d".into(), ctr)]),
    );

    let res = suggest_split(&snap, "ctr_d", no_tests).unwrap();
    let names: Vec<&str> = res
        .clusters
        .iter()
        .map(|c| c.suggested_name.as_str())
        .collect();
    assert_eq!(names, vec!["foo_bar", "foo_bar_2", "foo_bar_3"]);
}

#[test]
fn snake_slug_handles_camel_pascal_acronyms_and_punctuation() {
    assert_eq!(to_snake_slug("parseConfig"), "parse_config");
    assert_eq!(to_snake_slug("HTTPServer"), "http_server");
    assert_eq!(to_snake_slug("parseURL"), "parse_url");
    assert_eq!(to_snake_slug("MyMod::run_now"), "my_mod_run_now");
    assert_eq!(to_snake_slug("___"), "cluster");
}

#[test]
fn parent_cycle_keeps_lexicographically_smaller_child_in_cycle_group() {
    // s_b <-> s_c form a parent_id cycle; s_a is a child of s_b whose id sorts before s_b.
    // All three must resolve to the same cycle root (`s_b`), never splitting s_a away.
    let s_b = make_sym("s_b", "ctr_cyc", "test_cycle", Some("s_c"), 10, "b", &[]);
    let s_c = make_sym("s_c", "ctr_cyc", "cycle_peer", Some("s_b"), 20, "c", &[]);
    let s_a = make_sym("s_a", "ctr_cyc", "helper", Some("s_b"), 30, "a", &[]);
    let ctr = make_container("ctr_cyc", "src/cyc.x", &[], &["s_b", "s_c", "s_a"]);
    let snap = Snapshot::from_maps(
        BTreeMap::from([
            ("s_b".into(), s_b),
            ("s_c".into(), s_c),
            ("s_a".into(), s_a),
        ]),
        BTreeMap::from([("ctr_cyc".into(), ctr)]),
    );

    // With test classifier: all three belong to the test cycle group, with zero prod clusters
    // and zero spurious cross_cluster_exports.
    let with_tests = suggest_split(&snap, "ctr_cyc", name_starts_with_test).unwrap();
    let tc = with_tests
        .test_cluster
        .expect("cycle with test root must land in test_cluster");
    assert_eq!(tc.symbol_ids, vec!["s_b", "s_c", "s_a"]);
    assert!(with_tests.clusters.is_empty());
    assert!(with_tests.cross_cluster_exports.is_empty());

    // Without test classifier: all three stay together in one production cluster anchored at s_b.
    let prod_only = suggest_split(&snap, "ctr_cyc", no_tests).unwrap();
    assert!(prod_only.test_cluster.is_none());
    assert_eq!(prod_only.clusters.len(), 1);
    assert_eq!(prod_only.clusters[0].symbol_ids, vec!["s_b", "s_c", "s_a"]);
    assert!(prod_only.cross_cluster_exports.is_empty());
}

#[test]
fn suppresses_fragments_and_associates_imports_in_large_lifecycle_module() {
    let cid = "ctr_orders";
    let mut syms: BTreeMap<String, SymbolVersion> = BTreeMap::new();
    let mut member_ids: Vec<String> = Vec::new();
    let mut rank = 1u64;

    let import_bodies = [
        (
            "imp_00",
            "import { OpenOrderValidator } from \"./open-validator\";",
        ),
        (
            "imp_01",
            "import type { OpenOrderInput, OpenOrderResult } from \"./open-types\";",
        ),
        (
            "imp_02",
            "import { reserveInventory as holdStock } from \"../inventory\";",
        ),
        ("imp_03", "import OpenOrderAudit from \"./open-audit\";"),
        (
            "imp_04",
            "import { RefundGateway } from \"../payments/refund\";",
        ),
        (
            "imp_05",
            "import type { CancelReasonCode } from \"./cancel-types\";",
        ),
        (
            "imp_06",
            "import * as CancelNotifier from \"./cancel-notifier\";",
        ),
        (
            "imp_07",
            "import { enforceCancelWindow } from \"./cancel-policy\";",
        ),
        (
            "imp_08",
            "import { DraftSnapshotStore } from \"./draft-store\";",
        ),
        (
            "imp_09",
            "import type { DraftTransitionGuard } from \"./draft-guard\";",
        ),
        (
            "imp_10",
            "import { emitDraftReopened } from \"./draft-events\";",
        ),
        (
            "imp_11",
            "import type { Order, OrderStatus } from \"./order-model\";",
        ),
        (
            "imp_12",
            "import { OrderRepository } from \"./order-repo\";",
        ),
        ("imp_13", "import { AuditLogger } from \"../logging\";"),
        ("imp_14", "import \"./orders-telemetry\";"),
    ];
    for (idx, (id, body)) in import_bodies.iter().enumerate() {
        let sv = with_kind_ns(
            make_sym(id, cid, &format!("__import_{idx}"), None, rank, body, &[]),
            "import",
            "layout",
        );
        rank += 1;
        member_ids.push((*id).to_owned());
        syms.insert((*id).to_owned(), sv);
    }

    for idx in 0..20usize {
        let id = format!("triv_{idx:02}");
        let body = match idx % 4 {
            0 => "\n\n",
            1 => "   \n  ",
            2 => "// --- lifecycle section divider ---\n",
            _ => "/* layout trivia comment */\n",
        };
        let sv = with_kind_ns(
            make_sym(&id, cid, &format!("__trivia_{idx}"), None, rank, body, &[]),
            "trivia",
            "layout",
        );
        rank += 1;
        member_ids.push(id.clone());
        syms.insert(id, sv);
    }

    // 3 cohesive domain clusters totaling 400+ lines.
    let domain_specs = [
        (
            "s_open",
            "OpenOrder",
            pad_lines(
                "export function OpenOrder(input: OpenOrderInput): OpenOrderResult {\n  const order: Order = OrderRepository.load(input.id);\n  AuditLogger.info(order.status as OrderStatus);\n  return OpenOrderAudit.record(validateOpenOrder(order), reserveOrderItems(order));",
                60,
            ),
            vec![
                ("s_open_val", EdgeKind::Calls),
                ("s_open_res", EdgeKind::Calls),
            ],
        ),
        (
            "s_open_val",
            "validateOpenOrder",
            pad_lines(
                "function validateOpenOrder(o: Order) {\n  return OpenOrderValidator.check(o);",
                45,
            ),
            vec![],
        ),
        (
            "s_open_res",
            "reserveOrderItems",
            pad_lines(
                "function reserveOrderItems(o: Order) {\n  return holdStock(o.items);",
                45,
            ),
            vec![],
        ),
        (
            "s_cancel",
            "CancelOrder",
            pad_lines(
                "export function CancelOrder(o: Order, reason: CancelReasonCode) {\n  enforceCancelWindow(o);\n  AuditLogger.warn(reason);\n  OrderRepository.save(o);\n  processOrderRefund(o);\n  notifyCancellation(o);",
                60,
            ),
            vec![
                ("s_cancel_ref", EdgeKind::Calls),
                ("s_cancel_not", EdgeKind::Calls),
            ],
        ),
        (
            "s_cancel_ref",
            "processOrderRefund",
            pad_lines(
                "function processOrderRefund(o: Order) {\n  return RefundGateway.refund(o.id);",
                45,
            ),
            vec![],
        ),
        (
            "s_cancel_not",
            "notifyCancellation",
            pad_lines(
                "function notifyCancellation(o: Order) {\n  return CancelNotifier.send(o.id);",
                45,
            ),
            vec![],
        ),
        (
            "s_draft",
            "ReturnOrderToDraft",
            pad_lines(
                "export function ReturnOrderToDraft(o: Order, guard: DraftTransitionGuard) {\n  guard.verify(o);\n  OrderRepository.save(o);\n  emitDraftReopened(buildDraftSnapshot(o));",
                60,
            ),
            vec![("s_draft_snap", EdgeKind::Calls)],
        ),
        (
            "s_draft_snap",
            "buildDraftSnapshot",
            pad_lines(
                "function buildDraftSnapshot(o: Order) {\n  return DraftSnapshotStore.create(o);",
                45,
            ),
            vec![],
        ),
    ];
    for (id, name, body, refs) in domain_specs {
        let sv = make_sym(id, cid, name, None, rank, &body, &refs);
        rank += 1;
        member_ids.push(id.to_owned());
        syms.insert(id.to_owned(), sv);
    }

    let member_refs: Vec<&str> = member_ids.iter().map(String::as_str).collect();
    let ctr = make_container(cid, "src/orders/lifecycle.ts", &[], &member_refs);
    let snap = Snapshot::from_maps(syms, BTreeMap::from([(cid.into(), ctr)]));

    let res = suggest_split(&snap, cid, no_tests).unwrap();
    assert!(
        res.total_lines >= 400,
        "expected >= 400 lines, got {}",
        res.total_lines
    );
    assert_eq!(res.omitted_fragments, 35);
    assert_eq!(res.clusters.len(), 3);
    let names: Vec<&str> = res
        .clusters
        .iter()
        .map(|c| c.suggested_name.as_str())
        .collect();
    assert_eq!(
        names,
        vec!["open_order", "cancel_order", "return_order_to_draft"]
    );
    assert_eq!(
        res.clusters[0].associated_imports,
        vec!["imp_00", "imp_01", "imp_02", "imp_03"]
    );
    assert_eq!(
        res.clusters[1].associated_imports,
        vec!["imp_04", "imp_05", "imp_06", "imp_07"]
    );
    assert_eq!(
        res.clusters[2].associated_imports,
        vec!["imp_08", "imp_09", "imp_10"]
    );
    assert_eq!(
        res.shared_imports,
        vec!["imp_11", "imp_12", "imp_13", "imp_14"]
    );

    let raw = suggest_split_with_options(
        &snap,
        cid,
        no_tests,
        SplitOptions {
            include_fragments: true,
        },
    )
    .unwrap();
    assert_eq!(raw.clusters.len(), 38);
    assert_eq!(raw.omitted_fragments, 0);
    assert!(raw.shared_imports.is_empty());
    assert!(raw.clusters.iter().all(|c| c.associated_imports.is_empty()));
}

#[test]
fn import_association_handles_direct_edges_shared_targets_aliases_and_tests() {
    let cid = "ctr_mix";
    let imp_direct = with_kind_ns(
        make_sym(
            "imp_direct",
            cid,
            "__import_0",
            None,
            1,
            "import \"./opaque\";",
            &[],
        ),
        "import",
        "layout",
    );
    let imp_ext = with_kind_ns(
        make_sym(
            "imp_ext",
            cid,
            "__import_1",
            None,
            2,
            "import \"./external\";",
            &[("ext_a", EdgeKind::References)],
        ),
        "import",
        "layout",
    );
    let imp_py = with_kind_ns(
        make_sym(
            "imp_py",
            cid,
            "__import_2",
            None,
            3,
            "from pkg.mod import RawName as AliasedName",
            &[],
        ),
        "import",
        "layout",
    );
    let imp_rs = with_kind_ns(
        make_sym(
            "imp_rs",
            cid,
            "__import_3",
            None,
            4,
            "use crate::orders::OrderToken;",
            &[],
        ),
        "import",
        "layout",
    );
    let imp_test_only = with_kind_ns(
        make_sym(
            "imp_test_only",
            cid,
            "__import_4",
            None,
            5,
            "import { expect } from \"vitest\";",
            &[],
        ),
        "import",
        "layout",
    );
    let imp_shared_test = with_kind_ns(
        make_sym(
            "imp_shared_test",
            cid,
            "__import_5",
            None,
            6,
            "import { SharedFixture } from \"./fixture\";",
            &[],
        ),
        "import",
        "layout",
    );

    let ext_a = make_sym(
        "ext_a",
        "ctr_other",
        "ExternalA",
        None,
        1,
        "fn ExternalA() {}",
        &[],
    );
    let fn_a = make_sym(
        "s_a",
        cid,
        "alphaHandler",
        None,
        10,
        "fn alphaHandler() { let from = 1; let RawName = 0; let orders = 2; return SharedFixture; }",
        &[
            ("imp_direct", EdgeKind::References),
            ("ext_a", EdgeKind::Calls),
        ],
    );
    let fn_b = make_sym(
        "s_b",
        cid,
        "betaHandler",
        None,
        20,
        "fn betaHandler() { return AliasedName(OrderToken); }",
        &[],
    );
    let fn_test = make_sym(
        "s_t",
        cid,
        "test_alpha",
        None,
        30,
        "fn test_alpha() { expect(SharedFixture); }",
        &[("s_a", EdgeKind::Calls)],
    );

    let ctr = make_container(
        cid,
        "src/mix.x",
        &[],
        &[
            "imp_direct",
            "imp_ext",
            "imp_py",
            "imp_rs",
            "imp_test_only",
            "imp_shared_test",
            "s_a",
            "s_b",
            "s_t",
        ],
    );
    let ctr_other = make_container("ctr_other", "src/other.x", &[], &["ext_a"]);
    let snap = Snapshot::from_maps(
        BTreeMap::from([
            ("imp_direct".into(), imp_direct),
            ("imp_ext".into(), imp_ext),
            ("imp_py".into(), imp_py),
            ("imp_rs".into(), imp_rs),
            ("imp_test_only".into(), imp_test_only),
            ("imp_shared_test".into(), imp_shared_test),
            ("ext_a".into(), ext_a),
            ("s_a".into(), fn_a),
            ("s_b".into(), fn_b),
            ("s_t".into(), fn_test),
        ]),
        BTreeMap::from([(cid.into(), ctr), ("ctr_other".into(), ctr_other)]),
    );

    let res = suggest_split(&snap, cid, name_starts_with_test).unwrap();
    assert_eq!(res.omitted_fragments, 6);
    assert_eq!(res.clusters.len(), 2);
    assert_eq!(res.clusters[0].suggested_name, "alpha_handler");
    assert_eq!(
        res.clusters[0].associated_imports,
        vec!["imp_direct", "imp_ext"]
    );
    assert_eq!(res.clusters[1].suggested_name, "beta_handler");
    assert_eq!(res.clusters[1].associated_imports, vec!["imp_py", "imp_rs"]);
    let tc = res.test_cluster.expect("test cluster must exist");
    assert_eq!(tc.associated_imports, vec!["imp_test_only"]);
    assert_eq!(res.shared_imports, vec!["imp_shared_test"]);
}

#[test]
fn fragment_suppression_preserves_semantic_declarations_and_default_options() {
    assert!(!SplitOptions::default().include_fragments);
    let cid = "ctr_edge";
    let blank = make_sym("f_blank", cid, "blankNode", None, 1, "   \n\t  ", &[]);
    let comments = make_sym(
        "f_comments",
        cid,
        "headerNote",
        None,
        2,
        "// line\n/* block */\n# py note\n-- sql note\n",
        &[],
    );
    let glue = with_kind_ns(
        make_sym("f_glue", cid, "__glue_0", None, 3, ";", &[]),
        "statement",
        "value",
    );
    let bg_parent = with_kind_ns(
        make_sym(
            "s_bg",
            cid,
            "__bindings_0",
            None,
            4,
            "const A = 1, B = 2;",
            &[],
        ),
        "binding_group",
        "layout",
    );
    let bg_child = with_kind_ns(
        make_sym("s_bg_a", cid, "A", Some("s_bg"), 5, "A = 1", &[]),
        "const",
        "value",
    );
    let default_exp = with_kind_ns(
        make_sym(
            "s_def",
            cid,
            "__init_1",
            None,
            6,
            "export default { ok: true };",
            &[],
        ),
        "default_export",
        "value",
    );
    let refd_anon = with_kind_ns(
        make_sym("s_refd", cid, "__stmt_2", None, 7, "initRuntime();", &[]),
        "statement",
        "value",
    );
    let caller = make_sym(
        "s_caller",
        cid,
        "bootApp",
        None,
        8,
        "fn bootApp() {}",
        &[("s_refd", EdgeKind::References)],
    );

    let ctr = make_container(
        cid,
        "src/edge.x",
        &[],
        &[
            "f_blank",
            "f_comments",
            "f_glue",
            "s_bg",
            "s_bg_a",
            "s_def",
            "s_refd",
            "s_caller",
        ],
    );
    let snap = Snapshot::from_maps(
        BTreeMap::from([
            ("f_blank".into(), blank),
            ("f_comments".into(), comments),
            ("f_glue".into(), glue),
            ("s_bg".into(), bg_parent),
            ("s_bg_a".into(), bg_child),
            ("s_def".into(), default_exp),
            ("s_refd".into(), refd_anon),
            ("s_caller".into(), caller),
        ]),
        BTreeMap::from([(cid.into(), ctr)]),
    );

    let res = suggest_split(&snap, cid, no_tests).unwrap();
    assert_eq!(res.omitted_fragments, 3);
    assert_eq!(res.clusters.len(), 3);
    let all_ids: BTreeSet<&str> = res
        .clusters
        .iter()
        .flat_map(|c| c.symbol_ids.iter().map(String::as_str))
        .collect();
    assert!(all_ids.contains("s_bg") && all_ids.contains("s_bg_a"));
    assert!(all_ids.contains("s_def"));
    assert!(all_ids.contains("s_refd") && all_ids.contains("s_caller"));
    assert!(
        !all_ids.contains("f_blank")
            && !all_ids.contains("f_comments")
            && !all_ids.contains("f_glue")
    );

    let raw = suggest_split_with_options(
        &snap,
        cid,
        no_tests,
        SplitOptions {
            include_fragments: true,
        },
    )
    .unwrap();
    assert_eq!(raw.omitted_fragments, 0);
    assert_eq!(raw.clusters.len(), 6);
}
