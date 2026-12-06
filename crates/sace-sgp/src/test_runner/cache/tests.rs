use super::{ClosureDigest, ExecContext};
use crate::test_runner::TestRunSpec;
use sace_model::{Container, Contract, DependencyEdge, EdgeKind, Snapshot, SymbolVersion};
use std::collections::BTreeMap;

fn make_sym(id: &str, ctr: &str, body: &str, refs: Vec<DependencyEdge>) -> SymbolVersion {
    let mut sv = SymbolVersion {
        symbol_id: id.into(),
        alive: true,
        language: "python".into(),
        kind: "function".into(),
        display_name: id.into(),
        namespace: "value".into(),
        container_id: ctr.into(),
        parent_id: None,
        visibility: "pub".into(),
        body: body.into(),
        doc: String::new(),
        contract: Contract::new("python", format!("def {id}(): ...")),
        refs: refs.into_iter().collect(),
        order_rank: 1,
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

fn make_snap(entries: Vec<(&str, &str, Vec<SymbolVersion>)>) -> Snapshot {
    let mut syms = BTreeMap::new();
    let mut ctrs = BTreeMap::new();
    for (cid, path, members) in entries {
        let mut ctr = Container::new(cid, "python", "module", path, false);
        for sv in members {
            ctr.members.push(sv.symbol_id.clone());
            syms.insert(sv.symbol_id.clone(), sv);
        }
        ctr.rehash();
        ctrs.insert(cid.to_string(), ctr);
    }
    Snapshot::from_maps(syms, ctrs)
}

#[test]
fn scoped_cargo_and_path_parsers_fail_closed_on_unscoped() {
    assert_eq!(
        ClosureDigest::parse_scoped_cargo_packages(
            "cargo",
            &["test".into(), "-p".into(), "crate-a".into()]
        ),
        Some(vec!["crate-a".into()])
    );
    assert_eq!(
        ClosureDigest::parse_scoped_cargo_packages("cargo", &["test".into(), "--workspace".into()]),
        None
    );
    assert_eq!(
        ClosureDigest::parse_scoped_cargo_packages("cargo", &["test".into()]),
        None
    );
    assert_eq!(
        ClosureDigest::parse_scoped_path_targets(
            "pytest",
            &["-q".into(), "tests/test_a.py::test_x".into()]
        ),
        Some(vec!["tests/test_a.py".into()])
    );
    assert_eq!(
        ClosureDigest::parse_scoped_path_targets("python3", &["-c".into(), "print(1)".into()]),
        None
    );
    assert_eq!(
        ClosureDigest::parse_scoped_path_targets("go", &["test".into(), "./...".into()]),
        None
    );
    assert_eq!(
        ClosureDigest::parse_scoped_path_targets("go", &["test".into(), "./pkg/a/...".into()]),
        Some(vec!["pkg/a/...".into()])
    );
    assert!(ClosureDigest::is_global_root("Cargo.lock"));
    assert!(ClosureDigest::is_global_root("sace.toml"));
    assert!(ClosureDigest::is_global_root(".cargo/config.toml"));
    assert!(!ClosureDigest::is_global_root("crates/foo/src/lib.rs"));
}

#[test]
fn graph_closure_handles_disjoint_edit_transitive_dep_and_unresolved_fallback() {
    let base = make_snap(vec![
        (
            "ctr_root",
            "sace.toml",
            vec![make_sym("sym_root", "ctr_root", "[repo]", vec![])],
        ),
        (
            "ctr_a",
            "tests/test_a.py",
            vec![make_sym(
                "sym_a",
                "ctr_a",
                "def test_a(): b()",
                vec![DependencyEdge {
                    to: "sym_b".into(),
                    kind: EdgeKind::Calls,
                }],
            )],
        ),
        (
            "ctr_b",
            "pkg/b.py",
            vec![make_sym("sym_b", "ctr_b", "def b(): return 1", vec![])],
        ),
        (
            "ctr_d",
            "pkg/d.py",
            vec![make_sym("sym_d", "ctr_d", "def d(): return 1", vec![])],
        ),
    ]);
    let spec = TestRunSpec::new("pytest", vec!["tests/test_a.py".into()], None, None);
    let d_base = ClosureDigest::compute(&base, false, None, &spec, false);
    assert!(matches!(d_base, ClosureDigest::Scoped { .. }));

    let mut disjoint = base.clone();
    disjoint.symbols.insert(
        "sym_d".into(),
        make_sym("sym_d", "ctr_d", "def d(): return 2", vec![]),
    );
    disjoint.compute_id();
    assert_eq!(
        ClosureDigest::compute(&disjoint, false, None, &spec, false),
        d_base
    );

    let mut dep_mut = base.clone();
    dep_mut.symbols.insert(
        "sym_b".into(),
        make_sym("sym_b", "ctr_b", "def b(): return 99", vec![]),
    );
    dep_mut.compute_id();
    assert_ne!(
        ClosureDigest::compute(&dep_mut, false, None, &spec, false),
        d_base
    );

    let mut unres = base;
    unres.symbols.insert(
        "sym_b".into(),
        make_sym(
            "sym_b",
            "ctr_b",
            "def b(): dyn_call()",
            vec![DependencyEdge {
                to: "unresolved::dyn_call".into(),
                kind: EdgeKind::Unresolved,
            }],
        ),
    );
    unres.compute_id();
    assert!(matches!(
        ClosureDigest::compute(&unres, false, None, &spec, false),
        ClosureDigest::FullSnapshot { .. }
    ));
}

#[test]
fn env_and_context_changes_invalidate_cache_key() {
    let mut spec1 = TestRunSpec::new(
        "cargo",
        vec!["test".into(), "-p".into(), "a".into()],
        None,
        None,
    );
    let mut spec2 = spec1.clone();
    spec1.env.push(("MY_FLAG".into(), "1".into()));
    spec2.env.push(("MY_FLAG".into(), "2".into()));
    let fp1 = ExecContext::env_fingerprint(Vec::<(String, String)>::new(), &spec1);
    let fp2 = ExecContext::env_fingerprint(Vec::<(String, String)>::new(), &spec2);
    assert_ne!(fp1, fp2);

    let closure = ClosureDigest::FullSnapshot {
        snapshot_id: "snap1".into(),
        disk_roots_digest: String::new(),
    };
    let ctx1 = ExecContext {
        suite_name: None,
        command: "cargo".into(),
        args: vec!["test".into(), "-p".into(), "a".into()],
        batch: None,
        fail_fast: None,
        cwd: None,
        env_fp: fp1,
        toolchain_version_digest: "tc1".into(),
    };
    let mut ctx2 = ctx1.clone();
    ctx2.toolchain_version_digest = "tc2".into();
    assert_ne!(ctx1.cache_key(&closure), ctx2.cache_key(&closure));
}
