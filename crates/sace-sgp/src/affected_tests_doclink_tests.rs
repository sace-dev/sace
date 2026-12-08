#![allow(clippy::panic, clippy::unwrap_used, reason = "unit test suite")]

use super::compute;
use sace_engine::{MemoryStore, ObjectStore};
use sace_git::pr::PrExportRange;
use sace_model::{Commit, Container, Contract, DependencyEdge, EdgeKind, Snapshot, SymbolVersion};
use serde_json::json;
use std::collections::BTreeSet;

#[test]
fn large_impact_can_check_every_visited_name_for_unresolved_edges() {
    let mut fixture = base_doclink_fixture();
    let seeds: BTreeSet<String> = (0..600).map(|i| format!("independent_{i:03}")).collect();
    fixture.base_syms.extend(seeds.iter().map(|id| {
        sym(
            id,
            "c_pickup",
            "typescript",
            id,
            "export const value = 1;",
            &[],
        )
    }));
    let unrelated_edge = sym(
        "dynamic",
        "c_pickup",
        "typescript",
        "dynamicSource",
        "export function dynamicSource() { missing(); }",
        &[("missing", EdgeKind::Unresolved)],
    );
    fixture.base_syms.push(unrelated_edge);
    let baseline = snap(&fixture.ctrs, fixture.base_syms.clone());
    let (store, _) = MemoryStore::init_with_root(baseline.clone(), "main");
    let check = |store: &MemoryStore, snapshot: &Snapshot| {
        crate::runner_impact::find_impacted_tests(
            store,
            &crate::runner_impact::SidecarConventions,
            &snapshot.snapshot_id,
            &seeds,
            &BTreeSet::new(),
        )
        .unwrap()
    };
    let plan = check(&store, &baseline);
    assert!(!plan.fallback_to_full, "{plan:?}");
    fixture
        .base_syms
        .last_mut()
        .unwrap()
        .refs
        .insert(DependencyEdge {
            to: "independent_599".into(),
            kind: EdgeKind::Unresolved,
        });
    fixture.base_syms.last_mut().unwrap().rehash();
    let with_gap = snap(&fixture.ctrs, fixture.base_syms);
    let (store, _) = MemoryStore::init_with_root(with_gap.clone(), "main");
    assert!(
        check(&store, &with_gap)
            .fallback_reason
            .is_some_and(|reason| reason.contains("independent_599"))
    );
}

struct DoclinkFixture {
    ctrs: Vec<(&'static str, &'static str, &'static str)>,
    base_syms: Vec<SymbolVersion>,
}

fn sym(
    id: &str,
    ctr: &str,
    lang: &str,
    name: &str,
    body: &str,
    edges: &[(&str, EdgeKind)],
) -> SymbolVersion {
    let mut sv = SymbolVersion {
        symbol_id: id.into(),
        alive: true,
        language: lang.into(),
        kind: if lang == "markdown" {
            "section"
        } else {
            "function"
        }
        .into(),
        display_name: name.into(),
        namespace: "value".into(),
        container_id: ctr.into(),
        parent_id: None,
        visibility: "public".into(),
        contract: Contract::new(lang, name),
        body: body.into(),
        doc: String::new(),
        refs: edges
            .iter()
            .map(|(to, kind)| DependencyEdge {
                to: (*to).into(),
                kind: kind.clone(),
            })
            .collect(),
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

fn snap(ctrs: &[(&str, &str, &str)], syms: Vec<SymbolVersion>) -> Snapshot {
    let mut s = Snapshot::default();
    for (cid, lang, path) in ctrs {
        let mut c = Container::new(*cid, *lang, "module", *path, false);
        c.members = syms
            .iter()
            .filter(|v| v.container_id == *cid)
            .map(|v| v.symbol_id.clone())
            .collect();
        c.rehash();
        s.containers.insert((*cid).into(), c);
    }
    for v in syms {
        s.symbols.insert(v.symbol_id.clone(), v);
    }
    s.compute_id();
    s
}

fn base_doclink_fixture() -> DoclinkFixture {
    let ctrs = vec![
        (
            "c_main",
            "typescript",
            "apps/command/api/server/src/main.ts",
        ),
        (
            "c_pickup",
            "typescript",
            "apps/command/api/server/src/pickup.ts",
        ),
        (
            "c_pickup_test",
            "typescript",
            "apps/command/api/server/src/pickup.test.ts",
        ),
        (
            "c_other_test",
            "typescript",
            "apps/command/api/server/src/other.test.ts",
        ),
        ("c_md", "markdown", "docs/USING.md"),
        ("c_html", "html", "apps/command/web/index.html"),
    ];
    let base_syms = vec![
        sym(
            "ts_bootstrap",
            "c_main",
            "typescript",
            "bootstrap",
            "export async function bootstrap() {}",
            &[],
        ),
        sym(
            "ts_pickup",
            "c_pickup",
            "typescript",
            "pickupWindow",
            "export function pickupWindow() { return bootstrap(); }",
            &[("ts_bootstrap", EdgeKind::Calls)],
        ),
        sym(
            "ts_pickup_test",
            "c_pickup_test",
            "typescript",
            "pickup_test",
            "test('pickup window', () => { pickupWindow(); });",
            &[("ts_pickup", EdgeKind::Calls)],
        ),
        sym(
            "ts_other_test",
            "c_other_test",
            "typescript",
            "other_test",
            "test('other', () => {});",
            &[],
        ),
        sym(
            "md_using",
            "c_md",
            "markdown",
            "Using",
            "## Using\nSee [identity](../architecture/identity.md#bootstrap-the-first-operator).",
            &[
                ("ts_bootstrap", EdgeKind::DocLink),
                (
                    "md-broken:../architecture/identity.md#bootstrap-the-first-operator",
                    EdgeKind::Unresolved,
                ),
                (
                    "md-broken-link:../architecture/identity.md#bootstrap-the-first-operator",
                    EdgeKind::Unresolved,
                ),
                (
                    "../architecture/identity.md#bootstrap-the-first-operator",
                    EdgeKind::Unresolved,
                ),
                ("bootstrap", EdgeKind::Unresolved),
            ],
        ),
        sym(
            "html_page",
            "c_html",
            "html",
            "page",
            "<div id='bootstrap'></div>",
            &[
                ("html-id:bootstrap", EdgeKind::Unresolved),
                ("bootstrap", EdgeKind::Unresolved),
            ],
        ),
    ];
    DoclinkFixture { ctrs, base_syms }
}

#[test]
fn broken_markdown_links_and_doc_links_do_not_poison_ts_impact() {
    let DoclinkFixture { ctrs, base_syms } = base_doclink_fixture();
    let base = snap(&ctrs, base_syms.clone());
    let mut head = base.clone();
    let edit = head.symbols.get_mut("ts_pickup").unwrap();
    edit.body = "export function pickupWindow() { return bootstrap(/* edited */); }".into();
    edit.rehash();
    head.compute_id();

    let (mut store, base_commit) = MemoryStore::init_with_root(base.clone(), "main");
    let sid = store.put_snapshot(head.clone()).unwrap();
    let head_commit = store
        .put_commit(Commit::new(
            vec![base_commit.clone()],
            sid.clone(),
            "agent",
            1,
            BTreeSet::new(),
        ))
        .unwrap();
    let manifest = compute(
        &store,
        &crate::runner_impact::SidecarConventions,
        &PrExportRange {
            base_commit: &base_commit,
            head_commit: &head_commit,
            base: &base,
            head: &head,
        },
    );
    assert!(!manifest.fallback_to_full_suite, "{manifest:?}");
    assert_eq!(
        manifest.test_containers,
        vec!["apps/command/api/server/src/pickup.test.ts"]
    );

    let plan = crate::runner_impact::find_impacted_tests(
        &store,
        &crate::runner_impact::SidecarConventions,
        &sid,
        &BTreeSet::from(["ts_bootstrap".into()]),
        &BTreeSet::new(),
    )
    .unwrap();
    assert!(!plan.fallback_to_full, "{plan:?}");
    assert_eq!(
        plan.tests
            .iter()
            .map(|t| t.path.as_str())
            .collect::<Vec<_>>(),
        vec!["apps/command/api/server/src/pickup.test.ts"]
    );

    let mut ts_ctrs = ctrs;
    ts_ctrs.push((
        "c_dyn",
        "typescript",
        "apps/command/api/server/src/dynamic.ts",
    ));
    let mut ts_syms = base_syms;
    ts_syms.push(sym(
        "ts_dyn",
        "c_dyn",
        "typescript",
        "runDynamic",
        "export function runDynamic() { bootstrap(); }",
        &[("bootstrap", EdgeKind::Unresolved)],
    ));
    let ts_snap = snap(&ts_ctrs, ts_syms);
    let (ts_store, _) = MemoryStore::init_with_root(ts_snap.clone(), "main");
    let ts_plan = crate::runner_impact::find_impacted_tests(
        &ts_store,
        &crate::runner_impact::SidecarConventions,
        &ts_snap.snapshot_id,
        &BTreeSet::from(["ts_bootstrap".into()]),
        &BTreeSet::new(),
    )
    .unwrap();
    assert!(ts_plan.fallback_to_full, "{ts_plan:?}");
    let reason = ts_plan.fallback_reason.unwrap();
    assert!(
        reason.contains("apps/command/api/server/src/dynamic.ts")
            && reason.contains("`bootstrap`")
            && reason.contains("1 unresolved edge(s)"),
        "{reason}"
    );
    assert_eq!(
        json!(manifest.test_containers),
        json!(["apps/command/api/server/src/pickup.test.ts"])
    );
}
