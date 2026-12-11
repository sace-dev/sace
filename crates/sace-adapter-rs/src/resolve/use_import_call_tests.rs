//! Regression: unqualified calls to `use`-imported fns (`use super::m::f; f()`) must produce
//! `EdgeKind::Calls` edges, so the bloat guard's orphan detector never flags the callee.

use super::*;
use crate::import::build_snapshot;

const LIB: &str = "mod emit;\n";

const EMIT_MOD: &str = "mod p112;\nmod p112_views;\nmod other;\n\n\
    use self::p112_views::via_self;\n\n\
    pub(crate) fn run() {\n    via_self();\n}\n";

const VIEWS: &str = "pub(super) fn render_view() {}\n\
    pub(super) fn generic_view<T>() {}\n\
    pub(super) fn g1() {}\n\
    pub(super) fn g2() {}\n\
    pub(super) fn in_method() {}\n\
    pub(super) fn in_closure() {}\n\
    pub(super) fn in_assert() -> u32 {\n    1\n}\n\
    pub(super) fn in_format() -> u32 {\n    2\n}\n\
    pub(super) fn via_crate() {}\n\
    pub(super) fn via_self() {}\n\
    pub(super) fn via_glob() {}\n";

const P112: &str = "use super::p112_views::render_view;\n\
    use super::p112_views::{g1, g2 as gg};\n\
    use super::p112_views::{generic_view, in_assert, in_closure, in_format, in_method};\n\
    use crate::emit::p112_views::via_crate;\n\n\
    pub(super) struct S;\n\n\
    impl S {\n    pub(super) fn m(&self) {\n        in_method();\n    }\n}\n\n\
    pub(super) fn caller() {\n    render_view();\n    generic_view::<u8>();\n    g1();\n    gg();\n    \
    let f = || in_closure();\n    f();\n    assert!(in_assert() > 0);\n    \
    let _ = format!(\"{}\", in_format());\n    via_crate();\n}\n";

const OTHER: &str = "use super::p112_views::*;\n\npub(super) fn o() {\n    via_glob();\n}\n";

fn snapshot(list: &[(&str, &str)]) -> Snapshot {
    let owned: Vec<(String, String)> = list
        .iter()
        .map(|(p, s)| ((*p).to_owned(), (*s).to_owned()))
        .collect();
    build_snapshot(&owned)
}

fn sid(snap: &Snapshot, path: &str, name: &str) -> String {
    snap.symbols
        .values()
        .find(|s| s.display_name == name && snap.containers[&s.container_id].path_meta == path)
        .unwrap_or_else(|| panic!("no {name} in {path}"))
        .symbol_id
        .clone()
}

fn has_call(snap: &Snapshot, from: (&str, &str), to: &str) -> bool {
    let from_id = sid(snap, from.0, from.1);
    snap.symbols[&from_id]
        .refs
        .iter()
        .any(|e| e.kind == EdgeKind::Calls && e.to == to)
}

#[test]
fn use_imported_unqualified_calls_produce_call_edges() {
    let snap = snapshot(&[
        ("src/lib.rs", LIB),
        ("src/emit/mod.rs", EMIT_MOD),
        ("src/emit/p112_views.rs", VIEWS),
        ("src/emit/p112.rs", P112),
        ("src/emit/other.rs", OTHER),
    ]);
    let views = "src/emit/p112_views.rs";
    let cases = [
        (("src/emit/p112.rs", "caller"), "render_view"),
        (("src/emit/p112.rs", "caller"), "generic_view"),
        (("src/emit/p112.rs", "caller"), "g1"),
        (("src/emit/p112.rs", "caller"), "g2"),
        (("src/emit/p112.rs", "m"), "in_method"),
        (("src/emit/p112.rs", "caller"), "in_closure"),
        (("src/emit/p112.rs", "caller"), "in_assert"),
        (("src/emit/p112.rs", "caller"), "in_format"),
        (("src/emit/p112.rs", "caller"), "via_crate"),
        (("src/emit/mod.rs", "run"), "via_self"),
        (("src/emit/other.rs", "o"), "via_glob"),
    ];
    let missing: Vec<String> = cases
        .iter()
        .filter(|(from, to)| !has_call(&snap, *from, &sid(&snap, views, to)))
        .map(|(from, to)| format!("{}::{} -> {to}", from.0, from.1))
        .collect();
    assert!(missing.is_empty(), "missing Calls edges: {missing:?}");
}

#[test]
fn orphan_guard_does_not_flag_use_imported_helper() {
    use sace_engine::bloat_guard::{BloatPolicyOptions, BloatSignalKind, analyze_snapshots};
    use sace_model::PolicyEnforcement;

    let before = snapshot(&[
        ("src/lib.rs", "mod emit;\n"),
        ("src/emit/mod.rs", "mod p112;\nmod p112_views;\n"),
        ("src/emit/p112_views.rs", "pub(super) fn existing() {}\n"),
        (
            "src/emit/p112.rs",
            "use super::p112_views::existing;\n\npub(super) fn caller() {\n    existing();\n}\n",
        ),
    ]);
    let after = snapshot(&[
        ("src/lib.rs", "mod emit;\n"),
        ("src/emit/mod.rs", "mod p112;\nmod p112_views;\n"),
        (
            "src/emit/p112_views.rs",
            "pub(super) fn existing() {}\n\npub(super) fn render_view() {}\n\n\
             pub(super) fn truly_dead() {}\n",
        ),
        (
            "src/emit/p112.rs",
            "use super::p112_views::{existing, render_view};\n\n\
             pub(super) fn caller() {\n    existing();\n    render_view();\n}\n",
        ),
    ]);
    let options = BloatPolicyOptions {
        enforcement: PolicyEnforcement::Error,
        orphan_symbols: true,
        ..BloatPolicyOptions::default()
    };
    let report = analyze_snapshots(&before, &after, None, &options);
    let orphans: BTreeSet<&str> = report
        .signals
        .iter()
        .filter(|s| s.kind == BloatSignalKind::OrphanSymbol)
        .flat_map(|s| s.symbol_ids.iter())
        .filter_map(|id| after.symbols.get(id).map(|sv| sv.display_name.as_str()))
        .collect();
    assert!(
        orphans.contains("truly_dead"),
        "detector inactive: {report:?}"
    );
    assert!(!orphans.contains("render_view"), "{report:?}");
}
