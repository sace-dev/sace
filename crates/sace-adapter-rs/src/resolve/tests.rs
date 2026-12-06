use super::*;
use crate::import::build_snapshot;
use std::fmt::Write as _;

fn files(list: &[(String, String)]) -> Snapshot {
    build_snapshot(list)
}

fn sym<'a>(snap: &'a Snapshot, path: &str, name: &str) -> &'a SymbolVersion {
    snap.symbols
        .values()
        .find(|s| s.display_name == name && snap.containers[&s.container_id].path_meta == path)
        .unwrap_or_else(|| panic!("no {name} in {path}"))
}

fn calls(sv: &SymbolVersion) -> BTreeSet<String> {
    sv.refs
        .iter()
        .filter(|e| e.kind == EdgeKind::Calls)
        .map(|e| e.to.clone())
        .collect()
}

/// Best of `n` runs, in milliseconds (debug builds under a parallel test runner are noisy).
fn best_ms(n: usize, mut f: impl FnMut()) -> f64 {
    (0..n)
        .map(|_| {
            let t = crate::check::monotonic_now();
            f();
            t.elapsed().as_secs_f64() * 1000.0
        })
        .fold(f64::INFINITY, f64::min)
}

#[test]
fn resolves_associated_calls_to_method_children() {
    let path = "src/lib.rs";
    let snap = files(&[(
        path.into(),
        concat!(
            "struct Foo;\n",
            "impl Foo { fn first(&self) { Self::second(); self.third(); } }\n",
            "impl Foo { fn second() {} fn third(&self) {} }\n",
            "fn second() {}\n",
            "fn caller() { Foo::first(&Foo); second(); }\n",
        )
        .into(),
    )]);
    let first = sym(&snap, path, "first");
    let third = sym(&snap, path, "third");
    let second = snap
        .symbols
        .values()
        .find(|sv| sv.display_name == "second" && sv.parent_id == third.parent_id)
        .unwrap();
    let free = snap
        .symbols
        .values()
        .find(|sv| sv.display_name == "second" && sv.parent_id.is_none())
        .unwrap();
    assert_eq!(
        calls(first),
        BTreeSet::from([second.symbol_id.clone(), third.symbol_id.clone()])
    );
    assert_eq!(
        calls(sym(&snap, path, "caller")),
        BTreeSet::from([first.symbol_id.clone(), free.symbol_id.clone()])
    );
    assert_eq!(
        impacted(&snap, &second.symbol_id),
        BTreeSet::from([first.symbol_id.clone()])
    );
}

#[test]
fn symbols_by_container_matches_container_symbols() {
    let snap = files(&[
        (
            "src/lib.rs".into(),
            "pub mod a;\nfn z() {}\nfn y() {}\n".into(),
        ),
        ("src/a.rs".into(), "pub fn b() {}\npub struct C;\n".into()),
    ]);
    let grouped = snap.live_symbols_by_container();
    for cid in snap.containers.keys() {
        let want: BTreeSet<&str> = snap
            .live_symbols_in_container(cid)
            .iter()
            .map(|s| s.symbol_id.as_str())
            .collect();
        let got: BTreeSet<&str> = grouped
            .get(cid.as_str())
            .into_iter()
            .flatten()
            .map(|s| s.symbol_id.as_str())
            .collect();
        assert_eq!(got, want, "{cid}");
    }
}

#[test]
fn cyclic_globs_terminate_with_exact_results() {
    let snap = files(&[
        (
            "src/lib.rs".into(),
            "pub mod a;\npub mod b;\npub mod user;\n".into(),
        ),
        (
            "src/a.rs".into(),
            "pub use super::b::*;\n\npub fn in_a() {}\n".into(),
        ),
        (
            "src/b.rs".into(),
            "pub use super::a::*;\n\npub fn in_b() {}\n".into(),
        ),
        (
            "src/user.rs".into(),
            "use crate::a::*;\n\npub fn f() {\n    in_a();\n    in_b();\n    not_anywhere();\n}\n"
                .into(),
        ),
    ]);
    let f = sym(&snap, "src/user.rs", "f");
    let want: BTreeSet<String> = [
        sym(&snap, "src/a.rs", "in_a").symbol_id.clone(),
        sym(&snap, "src/b.rs", "in_b").symbol_id.clone(),
    ]
    .into_iter()
    .collect();
    assert_eq!(calls(f), want);
    let idx = CrateIndex::build(&snap);
    let (_, unresolved) = idx.refs_for(f);
    assert_eq!(
        unresolved.into_iter().collect::<Vec<_>>(),
        vec!["not_anywhere".to_string()]
    );
}

#[test]
fn explicit_use_cycles_are_cut_not_followed() {
    let snap = files(&[
        ("src/lib.rs".into(), "pub mod a;\npub mod b;\n".into()),
        (
            "src/a.rs".into(),
            "pub use crate::b::X;\n\npub fn fa() { X(); }\n".into(),
        ),
        (
            "src/b.rs".into(),
            "pub use crate::a::X;\n\npub fn fb() { X(); }\n".into(),
        ),
    ]);
    let idx = CrateIndex::build(&snap);
    let (edges, _) = idx.refs_for(sym(&snap, "src/a.rs", "fa"));
    assert!(edges.is_empty(), "{edges:?}");
}

/// 15 modules that each glob-import all 14 others: the old resolver explored up to 14^12
/// paths per failed lookup.
#[test]
fn dense_glob_mesh_resolves_fast_and_exactly() {
    const N: usize = 15;
    let mut list = vec![(
        "src/lib.rs".to_string(),
        (0..N).fold(String::new(), |mut lib, i| {
            _ = writeln!(lib, "pub mod m{i};");
            lib
        }) + "pub mod user;\n",
    )];
    for i in 0..N {
        let globs = (0..N)
            .filter(|j| *j != i)
            .fold(String::new(), |mut globs, j| {
                _ = writeln!(globs, "pub use super::m{j}::*;");
                globs
            });
        list.push((
            format!("src/m{i}.rs"),
            format!("{globs}\npub fn f{i}() {{}}\n"),
        ));
    }
    let mut body = String::from("use crate::m0::*;\n\npub fn user() {\n");
    for i in 0..N {
        _ = writeln!(body, "    f{i}();");
    }
    for k in 0..20 {
        _ = writeln!(body, "    missing_{k}();\n    let _ = String::new();");
    }
    body.push_str("}\n");
    list.push(("src/user.rs".into(), body));
    let snap = files(&list);
    let user = sym(&snap, "src/user.rs", "user");
    let want: BTreeSet<String> = (0..N)
        .map(|i| {
            sym(&snap, &format!("src/m{i}.rs"), &format!("f{i}"))
                .symbol_id
                .clone()
        })
        .collect();
    assert_eq!(calls(user), want, "every f_i resolved through the mesh");

    let idx = CrateIndex::build(&snap);
    idx.probes.set(0);
    let (edges, unresolved) = idx.refs_for(user);
    assert_eq!(edges.len(), N);
    assert_eq!(unresolved.len(), 20, "{unresolved:?}"); // missing_0..19
    // Each distinct name visits each of the N+2 modules at most once.
    assert!(
        idx.probes.get() <= (N + 2) * (N + 21),
        "probes {}",
        idx.probes.get()
    );
    // A second pass is answered from the memo: zero module visits.
    idx.probes.set(0);
    let _ = idx.refs_for(user);
    assert_eq!(idx.probes.get(), 0, "memoized");

    // Cold resolution (fresh index, empty memo) of every name in `user`.
    let indexes: Vec<CrateIndex> = (0..7).map(|_| CrateIndex::build(&snap)).collect();
    let mut it = indexes.iter();
    let ms = best_ms(7, || {
        let _ = it.next().unwrap().refs_for(user);
    });
    eprintln!("dense glob mesh: cold refs_for {ms:.3} ms");
    // The probe bound above is the exact algorithmic guard. Wall clock only catches gross
    // blowups (the old resolver took seconds). Hosted CI is noisy: best-of-7 was 5.8 ms on
    // GitHub's Ubuntu runner and ~4.4 ms on a dev laptop in debug, so a 5 ms ceiling flaked
    // (issue #76).
    assert!(ms < 50.0, "dense glob mesh resolution took {ms:.2} ms");
    let build_ms = best_ms(5, || {
        let _ = CrateIndex::build(&snap);
    });
    eprintln!("dense glob mesh: CrateIndex::build {build_ms:.3} ms");
    assert!(
        build_ms < 50.0,
        "dense glob mesh index build took {build_ms:.2} ms"
    );
}

/// Worth's `freshness.rs`: `#[cfg(test)] mod tests` referencing the enclosing module's fn via
/// `use super::*;` and via `use super::normalize_newlines;` (inside `assert_eq!` too).
#[test]
fn inline_test_modules_resolve_super_imports_and_globs() {
    let freshness = "pub fn normalize_newlines(s: &str) -> String {\n    s.replace(\"\\r\\n\", \"\\n\")\n}\n\n\
        pub fn check_freshness() -> String {\n    normalize_newlines(\"x\")\n}\n\n\
        #[cfg(test)]\nmod tests {\n    use super::*;\n\n    #[test]\n    fn glob() {\n        \
        assert_eq!(normalize_newlines(\"a\"), \"a\");\n    }\n}\n\n\
        #[cfg(test)]\nmod named {\n    use super::normalize_newlines;\n\n    #[test]\n    fn direct() {\n        \
        let _ = normalize_newlines(\"a\");\n    }\n\n    mod deeper {\n        \
        pub fn f() {\n            super::super::normalize_newlines(\"b\");\n        }\n    }\n}\n";
    let snap = files(&[
        ("src/lib.rs".into(), "pub mod freshness;\n".into()),
        ("src/freshness.rs".into(), freshness.into()),
    ]);
    let target = sym(&snap, "src/freshness.rs", "normalize_newlines")
        .symbol_id
        .clone();
    for m in ["tests", "named"] {
        let sv = sym(&snap, "src/freshness.rs", m);
        assert!(
            calls(sv).contains(&target),
            "{m} calls normalize_newlines: {:?}",
            sv.refs
        );
    }
    let named = sym(&snap, "src/freshness.rs", "named");
    assert!(
        named
            .refs
            .iter()
            .any(|e| e.to == target && e.kind == EdgeKind::References),
        "`use super::normalize_newlines;` is itself a reference"
    );
    let impacted = impacted(&snap, &target);
    for m in ["tests", "named", "check_freshness"] {
        assert!(
            impacted.contains(&sym(&snap, "src/freshness.rs", m).symbol_id),
            "{m} impacted by normalize_newlines: {impacted:?}"
        );
    }
    // An inline module's imports stay inside it: the file module still resolves its own
    // names, and nothing from `tests` is left unresolved.
    let idx = CrateIndex::build(&snap);
    let (_, unresolved) = idx.refs_for(sym(&snap, "src/freshness.rs", "tests"));
    assert!(!unresolved.contains("normalize_newlines"), "{unresolved:?}");
}

/// `n` modules: each globs a shared prelude, imports its predecessor, and calls into both.
fn synthetic_crate(n: usize) -> Snapshot {
    let mut lib = String::from("pub mod prelude;\n");
    for i in 0..n {
        _ = writeln!(lib, "pub mod m{i};");
    }
    let mut list = vec![
        ("src/lib.rs".to_string(), lib),
        (
            "src/prelude.rs".to_string(),
            "pub use crate::m0::*;\n\npub struct Shared;\n\npub fn shared() {}\n".into(),
        ),
    ];
    for i in 0..n {
        let prev = i.saturating_sub(1);
        list.push((
            format!("src/m{i}.rs"),
            format!(
                "use crate::prelude::*;\nuse crate::m{prev}::g{prev};\n\n\
                 pub struct S{i}(Shared);\n\n\
                 pub fn g{i}() -> Option<String> {{\n    shared();\n    g{prev}();\n    \
                 let _ = Vec::<u8>::new();\n    missing_{i}();\n    None\n}}\n\n\
                 impl S{i} {{\n    pub fn new() -> Self {{\n        S{i}(Shared)\n    }}\n}}\n"
            ),
        ));
    }
    files(&list)
}

#[test]
fn crate_index_build_and_refs_stay_linear() {
    let work = |snap: &Snapshot| {
        let idx = CrateIndex::build(snap);
        let mut edges = 0;
        for sv in snap.symbols.values() {
            edges += idx.refs_for(sv).0.len();
        }
        (idx.probes.get(), edges)
    };
    let small = synthetic_crate(500);
    let large = synthetic_crate(2000);
    let (p_small, e_small) = work(&small);
    let (p_large, e_large) = work(&large);
    assert!(e_large >= 4 * e_small - 16, "edges {e_small} -> {e_large}");
    // Deterministic work bound: 4x the crate is (about) 4x the lookups, never 16x.
    assert!(
        p_large <= 5 * p_small,
        "module visits {p_small} -> {p_large}: super-linear"
    );
    let t_small = best_ms(3, || {
        work(&small);
    });
    let t_large = best_ms(3, || {
        work(&large);
    });
    assert!(
        t_large < 8.0 * t_small.max(1.0),
        "build + refs_for: {t_small:.1} ms -> {t_large:.1} ms for 4x the containers"
    );
}

fn calls_target(snap: &Snapshot, from_path: &str, from: &str, to_path: &str, to: &str) -> bool {
    calls(sym(snap, from_path, from)).contains(&sym(snap, to_path, to).symbol_id)
}

/// `tests/*.rs`, `examples/`, `src/bin/` and a `src/main.rs` next to `src/lib.rs` reach the
/// library by the crate name of `Cargo.toml` (`-` -> `_`), including re-exports.
#[test]
fn integration_tests_examples_and_bins_resolve_the_library_by_crate_name() {
    let root = std::env::temp_dir().join(format!("sace-rs-crate-name-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"my-crate\"\n").unwrap();
    let list: Vec<(String, String)> = [
        ("src/lib.rs", "pub mod util;\npub use util::helper;\n\npub fn foo(x: u32) -> u32 {\n    x\n}\n"),
        ("src/util.rs", "pub fn helper() {}\n"),
        ("src/main.rs", "fn main() {\n    my_crate::foo(4);\n}\n"),
        ("src/bin/tool.rs", "fn main() {\n    my_crate::foo(3);\n}\n"),
        ("examples/demo.rs", "fn main() {\n    my_crate::foo(2);\n}\n"),
        (
            "tests/api.rs",
            "use my_crate::foo;\n\n#[test]\nfn t() {\n    assert_eq!(foo(1), 1);\n    my_crate::helper();\n    my_crate::util::helper();\n}\n",
        ),
    ]
    .iter()
    .map(|(p, t)| (p.to_string(), t.to_string()))
    .collect();
    let snap = crate::import::build_snapshot_in(&list, Some(&root));
    for (path, f) in [
        ("tests/api.rs", "t"),
        ("examples/demo.rs", "main"),
        ("src/bin/tool.rs", "main"),
        ("src/main.rs", "main"),
    ] {
        assert!(
            calls_target(&snap, path, f, "src/lib.rs", "foo"),
            "{path}: {:?}",
            sym(&snap, path, f).refs
        );
    }
    assert!(
        calls_target(&snap, "tests/api.rs", "t", "src/util.rs", "helper"),
        "re-export + module path"
    );
    let foo = sym(&snap, "src/lib.rs", "foo").symbol_id.clone();
    let hit = impacted(&snap, &foo);
    assert!(
        hit.contains(&sym(&snap, "tests/api.rs", "t").symbol_id),
        "{hit:?}"
    );
    let api = &snap.containers[&sym(&snap, "tests/api.rs", "t").container_id];
    assert!(
        api.dep_order
            .iter()
            .any(|d| d.container_id == "ctr_src_lib"),
        "{:?}",
        api.dep_order
    );
    // Without the manifest (and a root package), the name is unknown: no guessed edges.
    let blind = build_snapshot(&list);
    assert!(!calls_target(
        &blind,
        "tests/api.rs",
        "t",
        "src/lib.rs",
        "foo"
    ));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn nested_packages_take_the_crate_name_from_the_dir_or_the_lib_section() {
    let snap = files(&[
        (
            "crates/widget-kit/src/lib.rs".into(),
            "pub fn w() {}\n".into(),
        ),
        (
            "crates/widget-kit/tests/it.rs".into(),
            "#[test]\nfn t() {\n    widget_kit::w();\n}\n".into(),
        ),
    ]);
    assert!(calls_target(
        &snap,
        "crates/widget-kit/tests/it.rs",
        "t",
        "crates/widget-kit/src/lib.rs",
        "w"
    ));
    assert_eq!(
        manifest_lib_name(
            "[package]\nname = \"a-b\"\n\n[lib]\nname = \"custom\"\npath = \"src/x.rs\"\n"
        )
        .as_deref(),
        Some("custom")
    );
    assert_eq!(
        manifest_lib_name("[package]\nname = \"x-y\" # comment\n").as_deref(),
        Some("x_y")
    );
    assert_eq!(manifest_lib_name("[dependencies]\nname = \"z\"\n"), None);
    let key = |p: &str| module_key_for_path(p);
    assert_eq!(key("crates/x/tests/api.rs").krate, "crates/x/tests/api.rs");
    assert_eq!(key("crates/x/tests/it/main.rs").krate, "crates/x/tests/it");
    assert!(key("crates/x/tests/it/main.rs").path.is_empty());
    assert_eq!(
        key("crates/x/tests/it/common.rs").path,
        vec!["common".to_string()]
    );
    assert_eq!(
        aux_package("crates/x/tests/api.rs").as_deref(),
        Some("crates/x")
    );
    assert_eq!(aux_package("src/bin/tool.rs").as_deref(), Some(""));
    assert_eq!(aux_package("crates/x/src"), None);
}

/// A file reached through an out-of-line `#[cfg(test)] mod tests;` resolves `super::*`,
/// `super::x` and `crate::x` back to the enclosing module.
#[test]
fn out_of_line_cfg_test_module_resolves_super_glob_and_crate_paths() {
    let snap = files(&[
        (
            "src/lib.rs".into(),
            "pub fn foo() {}\n\npub fn bar() {}\n\n#[cfg(test)]\nmod tests;\n".into(),
        ),
        (
            "src/tests.rs".into(),
            "use super::*;\n\n#[test]\nfn t() {\n    foo();\n    super::bar();\n    crate::foo();\n}\n".into(),
        ),
    ]);
    assert!(calls_target(
        &snap,
        "src/tests.rs",
        "t",
        "src/lib.rs",
        "foo"
    ));
    assert!(calls_target(
        &snap,
        "src/tests.rs",
        "t",
        "src/lib.rs",
        "bar"
    ));
}

#[test]
fn trait_impl_edges_distinguish_multiline_trait_impls_from_inherent_impls_with_for_text() {
    use sace_engine::bloat_guard::{BloatPolicyOptions, analyze_snapshots};
    use sace_model::PolicyEnforcement;

    let base_src = r"
pub struct Foo;
pub struct Bar<F>(pub F);
pub trait LocalTrait {
    fn compute_digest(&self, buf: &[u8]) -> u64;
}
pub fn compute_digest(buf: &[u8]) -> u64 {
    let acc = buf.len() as u64;
    acc.wrapping_mul(31)
}
";
    let before = build_snapshot(&[("src/lib.rs".into(), base_src.into())]);

    let after_src = format!(
        "{base_src}\n{}",
        r"
/// Helper for Foo
impl Foo {
    pub fn compute_digest(&self, buf: &[u8]) -> u64 {
        let acc = buf.len() as u64;
        acc.wrapping_mul(31)
    }
}

impl<F> Bar<F>
where
    F: for<'a> Fn(&'a str),
{
    pub fn compute_digest(&self, buf: &[u8]) -> u64 {
        let acc = buf.len() as u64;
        acc.wrapping_mul(31)
    }
}

impl ExternalTrait
for Foo {
    fn compute_digest(&self, buf: &[u8]) -> u64 {
        let acc = buf.len() as u64;
        acc.wrapping_mul(31)
    }
}

impl LocalTrait
for Foo {
    fn compute_digest(&self, buf: &[u8]) -> u64 {
        let acc = buf.len() as u64;
        acc.wrapping_mul(31)
    }
}
"
    );
    let after = build_snapshot(&[("src/lib.rs".into(), after_src)]);

    let find = |name: &str| {
        after
            .symbols
            .values()
            .find(|sv| sv.display_name == name)
            .unwrap_or_else(|| panic!("missing symbol {name}"))
    };
    let doc_impl = find("impl_Foo");
    let hrtb_impl = find("impl_Bar");
    let ext_trait_impl = find("impl_ExternalTrait_for_Foo");
    let local_trait_impl = find("impl_LocalTrait_for_Foo");

    assert!(
        !doc_impl
            .refs
            .iter()
            .any(|e| matches!(e.kind, EdgeKind::TraitImpl | EdgeKind::Implements)),
        "inherent impl with `for` in doc comment must not emit trait-impl edge: {:?}",
        doc_impl.refs
    );
    assert!(
        !hrtb_impl
            .refs
            .iter()
            .any(|e| matches!(e.kind, EdgeKind::TraitImpl | EdgeKind::Implements)),
        "inherent impl with HRTB `for<'a>` must not emit trait-impl edge: {:?}",
        hrtb_impl.refs
    );
    assert!(
        ext_trait_impl
            .refs
            .iter()
            .any(|e| e.kind == EdgeKind::TraitImpl),
        "external multi-line trait impl must emit EdgeKind::TraitImpl: {:?}",
        ext_trait_impl.refs
    );
    assert!(
        local_trait_impl
            .refs
            .iter()
            .any(|e| e.kind == EdgeKind::Implements),
        "local multi-line trait impl must emit EdgeKind::Implements: {:?}",
        local_trait_impl.refs
    );

    let options = BloatPolicyOptions {
        enforcement: PolicyEnforcement::Error,
        duplicate_helpers: true,
        ..BloatPolicyOptions::default()
    };
    let report = analyze_snapshots(&before, &after, None, &options);
    assert!(report.blocked, "{report:?}");
    let flagged_parents: BTreeSet<&str> = report
        .signals
        .iter()
        .flat_map(|s| s.symbol_ids.iter())
        .filter_map(|sid| after.symbols.get(sid)?.parent_id.as_deref())
        .collect();
    assert_eq!(
        flagged_parents,
        BTreeSet::from([doc_impl.symbol_id.as_str(), hrtb_impl.symbol_id.as_str()])
    );
}
