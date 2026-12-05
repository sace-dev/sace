#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "unit tests assert expected split suggestions directly"
)]

use super::{SplitBoundarySymbol, suggest_split, to_snake_slug};
use sace_model::{Container, Contract, DependencyEdge, EdgeKind, Snapshot, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};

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

fn no_tests(_: &SymbolVersion, _: &str) -> bool {
    false
}

fn name_starts_with_test(sv: &SymbolVersion, _: &str) -> bool {
    sv.display_name.starts_with("test_") || sv.display_name == "tests"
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
