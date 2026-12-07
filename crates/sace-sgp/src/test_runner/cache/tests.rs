use super::{ClosureDigest, ExecContext, ToolchainVersionCache};
use crate::test_runner::TestRunSpec;
use sace_model::{Container, Contract, DependencyEdge, EdgeKind, Snapshot, SymbolVersion};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

struct CacheUnitDir(PathBuf);

impl CacheUnitDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "sace-cache-unit-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for CacheUnitDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run_git_cmd(dir: &Path, args: &[&str]) {
    let out = sace_host::command("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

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
fn blocker2_cargo_config_unstable_and_escaping_target_paths_fail_closed() {
    for bad_args in [
        vec!["test", "-p", "crate_a", "--config", "build.rustflags=[]"],
        vec!["test", "-p", "crate_a", "--config=custom.toml"],
        vec!["test", "-p", "crate_a", "-Z", "unstable-options"],
        vec!["test", "-p", "crate_a", "-Zunstable-options"],
    ] {
        let args: Vec<String> = bad_args.into_iter().map(String::from).collect();
        assert_eq!(
            ClosureDigest::parse_scoped_cargo_packages("cargo", &args),
            None,
            "cargo args {args:?} must fail closed"
        );
    }

    for manifest_body in [
        "[package]\nname = \"crate_a\"\nversion = \"0.1.0\"\n[lib]\npath = \"../shared/lib.rs\"\n",
        "[package]\nname = \"crate_a\"\nversion = \"0.1.0\"\n[[test]]\nname = \"ext\"\npath = \"../shared/ext_test.rs\"\n",
        "[package]\nname = \"crate_a\"\nversion = \"0.1.0\"\n[[bin]]\nname = \"cli\"\npath = \"../shared/main.rs\"\n",
        "[package]\nname = \"crate_a\"\nversion = \"0.1.0\"\n[[bench]]\nname = \"b\"\npath = \"../shared/bench.rs\"\n",
        "[package]\nname = \"crate_a\"\nversion = \"0.1.0\"\n[[example]]\nname = \"ex\"\npath = \"../shared/ex.rs\"\n",
    ] {
        let snap = make_snap(vec![
            (
                "ctr_ws",
                "Cargo.toml",
                vec![make_sym(
                    "sym_ws",
                    "ctr_ws",
                    "[workspace]\nmembers = [\"crates/crate_a\"]\n",
                    vec![],
                )],
            ),
            (
                "ctr_a_toml",
                "crates/crate_a/Cargo.toml",
                vec![make_sym("sym_a_toml", "ctr_a_toml", manifest_body, vec![])],
            ),
            (
                "ctr_a_lib",
                "crates/crate_a/src/lib.rs",
                vec![make_sym("sym_a_lib", "ctr_a_lib", "pub fn a() {}", vec![])],
            ),
        ]);
        let spec = TestRunSpec::new(
            "cargo",
            vec!["test".into(), "-p".into(), "crate_a".into()],
            None,
            None,
        );
        assert!(
            matches!(
                ClosureDigest::compute(&snap, false, None, &spec, false),
                ClosureDigest::FullSnapshot { .. }
            ),
            "escaping target path in manifest must fail closed to FullSnapshot:\n{manifest_body}"
        );
    }
}

#[test]
fn blocker2_pytest_flags_and_nested_conftest_invalidation() {
    for bad_args in [
        vec!["-c", "other.ini", "tests/test_a.py"],
        vec!["-cother.ini", "tests/test_a.py"],
        vec!["--rootdir", "sub", "tests/test_a.py"],
        vec!["--rootdir=sub", "tests/test_a.py"],
        vec!["--confcutdir", "tests", "tests/test_a.py"],
        vec!["--confcutdir=tests", "tests/test_a.py"],
        vec!["-o", "addopts=-x", "tests/test_a.py"],
        vec!["-oaddopts=-x", "tests/test_a.py"],
        vec!["--override-ini=addopts=-x", "tests/test_a.py"],
    ] {
        let args: Vec<String> = bad_args.into_iter().map(String::from).collect();
        assert_eq!(
            ClosureDigest::parse_scoped_path_targets("pytest", &args),
            None,
            "pytest args {args:?} must fail closed"
        );
    }

    let base = make_snap(vec![
        (
            "ctr_conftest",
            "tests/conftest.py",
            vec![make_sym("sym_cf", "ctr_conftest", "FIXTURE = 1", vec![])],
        ),
        (
            "ctr_init",
            "tests/sub/__init__.py",
            vec![make_sym("sym_init", "ctr_init", "INIT = 1", vec![])],
        ),
        (
            "ctr_test",
            "tests/sub/test_a.py",
            vec![make_sym("sym_t", "ctr_test", "def test_a(): pass", vec![])],
        ),
        (
            "ctr_other",
            "other/unrelated.py",
            vec![make_sym("sym_o", "ctr_other", "X = 1", vec![])],
        ),
    ]);
    let spec = TestRunSpec::new("pytest", vec!["tests/sub/test_a.py".into()], None, None);
    let d_base = ClosureDigest::compute(&base, false, None, &spec, false);
    assert!(matches!(d_base, ClosureDigest::Scoped { .. }));

    let mut mut_conftest = base.clone();
    mut_conftest.symbols.insert(
        "sym_cf".into(),
        make_sym("sym_cf", "ctr_conftest", "FIXTURE = 2", vec![]),
    );
    mut_conftest.compute_id();
    assert_ne!(
        ClosureDigest::compute(&mut_conftest, false, None, &spec, false),
        d_base,
        "mutating ancestor tests/conftest.py must invalidate pytest closure"
    );

    let mut mut_init = base.clone();
    mut_init.symbols.insert(
        "sym_init".into(),
        make_sym("sym_init", "ctr_init", "INIT = 2", vec![]),
    );
    mut_init.compute_id();
    assert_ne!(
        ClosureDigest::compute(&mut_init, false, None, &spec, false),
        d_base,
        "mutating ancestor __init__.py must invalidate pytest closure"
    );

    let mut mut_other = base;
    mut_other.symbols.insert(
        "sym_o".into(),
        make_sym("sym_o", "ctr_other", "X = 2", vec![]),
    );
    mut_other.compute_id();
    assert_eq!(
        ClosureDigest::compute(&mut_other, false, None, &spec, false),
        d_base
    );
}

#[test]
fn blocker2_node_preload_and_env_file_flags_fail_closed() {
    for bad_args in [
        vec!["-r", "./hook.js", "--test", "tests/a.test.js"],
        vec!["-r./hook.js", "--test", "tests/a.test.js"],
        vec!["--require", "./hook.js", "--test", "tests/a.test.js"],
        vec!["--require=./hook.js", "--test", "tests/a.test.js"],
        vec!["--import", "./hook.mjs", "--test", "tests/a.test.js"],
        vec!["--import=./hook.mjs", "--test", "tests/a.test.js"],
        vec!["--loader", "./loader.mjs", "--test", "tests/a.test.js"],
        vec!["--loader=./loader.mjs", "--test", "tests/a.test.js"],
        vec![
            "--experimental-loader",
            "./loader.mjs",
            "--test",
            "tests/a.test.js",
        ],
        vec![
            "--experimental-loader=./loader.mjs",
            "--test",
            "tests/a.test.js",
        ],
        vec!["--env-file", ".env.test", "--test", "tests/a.test.js"],
        vec!["--env-file=.env.test", "--test", "tests/a.test.js"],
        vec![
            "--env-file-if-exists",
            ".env.test",
            "--test",
            "tests/a.test.js",
        ],
        vec![
            "--env-file-if-exists=.env.test",
            "--test",
            "tests/a.test.js",
        ],
    ] {
        let args: Vec<String> = bad_args.into_iter().map(String::from).collect();
        assert_eq!(
            ClosureDigest::parse_scoped_path_targets("node", &args),
            None,
            "node args {args:?} must fail closed"
        );
    }
    assert_eq!(
        ClosureDigest::parse_scoped_path_targets(
            "node",
            &["--test".into(), "tests/a.test.js".into()]
        ),
        Some(vec!["tests/a.test.js".into()])
    );
}

#[test]
fn blocker2_vitest_flags_substring_collision_and_ancestor_configs() {
    for ok_args in [
        vec!["run", "-c", "alt.ts", "web/auth.test.ts"],
        vec!["run", "--config=alt.ts", "web/auth.test.ts"],
        vec!["run", "--config", "alt.ts", "web/auth.test.ts"],
    ] {
        let args: Vec<String> = ok_args.into_iter().map(String::from).collect();
        assert_eq!(
            ClosureDigest::parse_scoped_path_targets("vitest", &args),
            Some(vec!["web/auth.test.ts".to_string()]),
            "vitest config args {args:?} must parse scoped target"
        );
    }
    for bad_args in [
        vec!["run", "-r", "web", "web/auth.test.ts"],
        vec!["run", "--root", "web", "web/auth.test.ts"],
        vec!["run", "--root=web", "web/auth.test.ts"],
        vec!["run", "--setupFiles", "setup.ts", "web/auth.test.ts"],
        vec!["run", "--setupFiles=setup.ts", "web/auth.test.ts"],
    ] {
        let args: Vec<String> = bad_args.into_iter().map(String::from).collect();
        assert_eq!(
            ClosureDigest::parse_scoped_path_targets("vitest", &args),
            None,
            "vitest args {args:?} must fail closed"
        );
    }

    let snap = make_snap(vec![
        (
            "ctr_auth",
            "auth.test.ts",
            vec![make_sym("sym_auth", "ctr_auth", "test()", vec![])],
        ),
        (
            "ctr_billing_auth",
            "billing/auth.test.ts",
            vec![make_sym("sym_ba", "ctr_billing_auth", "test()", vec![])],
        ),
        (
            "ctr_web_pkg",
            "packages/web/package.json",
            vec![make_sym(
                "sym_wpkg",
                "ctr_web_pkg",
                "{\"name\":\"web\"}",
                vec![],
            )],
        ),
        (
            "ctr_web_cfg",
            "packages/web/vitest.config.ts",
            vec![make_sym(
                "sym_wcfg",
                "ctr_web_cfg",
                "export default {}",
                vec![],
            )],
        ),
        (
            "ctr_web_test",
            "packages/web/src/login.test.ts",
            vec![make_sym("sym_wtest", "ctr_web_test", "test()", vec![])],
        ),
    ]);

    // Substring filter `vitest run auth` MUST fail closed to FullSnapshot.
    let sub_spec = TestRunSpec::new("vitest", vec!["run".into(), "auth".into()], None, None);
    assert!(matches!(
        ClosureDigest::compute(&snap, false, None, &sub_spec, false),
        ClosureDigest::FullSnapshot { .. }
    ));

    // Even exact path `auth.test.ts` MUST fail closed when `billing/auth.test.ts` contains it!
    let coll_spec = TestRunSpec::new(
        "vitest",
        vec!["run".into(), "auth.test.ts".into()],
        None,
        None,
    );
    assert!(matches!(
        ClosureDigest::compute(&snap, false, None, &coll_spec, false),
        ClosureDigest::FullSnapshot { .. }
    ));

    // Unique exact path scopes cleanly AND hashes ancestor package.json / vitest.config.ts.
    let ok_spec = TestRunSpec::new(
        "vitest",
        vec!["run".into(), "packages/web/src/login.test.ts".into()],
        None,
        None,
    );
    let d_base = ClosureDigest::compute(&snap, false, None, &ok_spec, false);
    assert!(matches!(d_base, ClosureDigest::Scoped { .. }));

    let mut mut_cfg = snap;
    mut_cfg.symbols.insert(
        "sym_wcfg".into(),
        make_sym(
            "sym_wcfg",
            "ctr_web_cfg",
            "export default { test: { globals: true } }",
            vec![],
        ),
    );
    mut_cfg.compute_id();
    assert_ne!(
        ClosureDigest::compute(&mut_cfg, false, None, &ok_spec, false),
        d_base,
        "mutating ancestor vitest.config.ts must invalidate scoped vitest closure"
    );
}

#[test]
fn blocker2_go_closure_includes_package_siblings_and_testdata() {
    let base = make_snap(vec![
        (
            "ctr_foo",
            "pkg/foo/foo_test.go",
            vec![make_sym(
                "sym_foo",
                "ctr_foo",
                "func TestFoo() { bar.Call() }",
                vec![DependencyEdge {
                    to: "sym_bar".into(),
                    kind: EdgeKind::Calls,
                }],
            )],
        ),
        (
            "ctr_bar",
            "pkg/bar/bar.go",
            vec![make_sym("sym_bar", "ctr_bar", "func Call() {}", vec![])],
        ),
        (
            "ctr_bar_init",
            "pkg/bar/init.go",
            vec![make_sym(
                "sym_bar_init",
                "ctr_bar_init",
                "func init() { v = 1 }",
                vec![],
            )],
        ),
        (
            "ctr_bar_td",
            "pkg/bar/testdata/golden.txt",
            vec![make_sym("sym_bar_td", "ctr_bar_td", "v1", vec![])],
        ),
        (
            "ctr_other",
            "pkg/other/other.go",
            vec![make_sym(
                "sym_other",
                "ctr_other",
                "func Other() {}",
                vec![],
            )],
        ),
    ]);
    let spec = TestRunSpec::new("go", vec!["test".into(), "./pkg/foo".into()], None, None);
    let d_base = ClosureDigest::compute(&base, false, None, &spec, false);
    assert!(matches!(d_base, ClosureDigest::Scoped { .. }));

    // Mutating unreferenced sibling `pkg/bar/init.go` MUST change closure digest.
    let mut mut_init = base.clone();
    mut_init.symbols.insert(
        "sym_bar_init".into(),
        make_sym(
            "sym_bar_init",
            "ctr_bar_init",
            "func init() { v = 2 }",
            vec![],
        ),
    );
    mut_init.compute_id();
    assert_ne!(
        ClosureDigest::compute(&mut_init, false, None, &spec, false),
        d_base,
        "mutating sibling pkg/bar/init.go must invalidate go closure"
    );

    // Mutating `pkg/bar/testdata/golden.txt` MUST change closure digest.
    let mut mut_td = base.clone();
    mut_td.symbols.insert(
        "sym_bar_td".into(),
        make_sym("sym_bar_td", "ctr_bar_td", "v2", vec![]),
    );
    mut_td.compute_id();
    assert_ne!(
        ClosureDigest::compute(&mut_td, false, None, &spec, false),
        d_base,
        "mutating pkg/bar/testdata/golden.txt must invalidate go closure"
    );

    // Mutating unrelated `pkg/other/other.go` keeps closure identical.
    let mut mut_other = base;
    mut_other.symbols.insert(
        "sym_other".into(),
        make_sym("sym_other", "ctr_other", "func Other() { _ = 1 }", vec![]),
    );
    mut_other.compute_id();
    assert_eq!(
        ClosureDigest::compute(&mut_other, false, None, &spec, false),
        d_base
    );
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
fn blocker3_checkout_cleanliness_git_subdir_head_invalidation_and_goenv() {
    // No repo_root -> clean (pure in-store run).
    assert!(ExecContext::is_checkout_clean(None));

    // Non-Git directory -> MUST fail closed!
    let non_git = CacheUnitDir::new("non_git");
    std::fs::write(non_git.0.join("fixture.txt"), "data").unwrap();
    assert!(
        !ExecContext::is_checkout_clean(Some(&non_git.0)),
        "non-Git repo_root must fail closed"
    );

    // Git repo without commits (unborn HEAD) -> MUST fail closed!
    let git_dir = CacheUnitDir::new("git_subdir");
    run_git_cmd(&git_dir.0, &["init"]);
    assert!(
        !ExecContext::is_checkout_clean(Some(&git_dir.0)),
        "Git repo with no HEAD commit must fail closed"
    );

    // Clean Git repo + subdirectory inside it -> both clean.
    let subdir = git_dir.0.join("packages/app");
    std::fs::create_dir_all(&subdir).unwrap();
    std::fs::write(subdir.join("fixture.txt"), "v1").unwrap();
    run_git_cmd(&git_dir.0, &["add", "-A"]);
    run_git_cmd(
        &git_dir.0,
        &[
            "-c",
            "user.name=sace",
            "-c",
            "user.email=sace@example.com",
            "commit",
            "-m",
            "init",
        ],
    );
    assert!(ExecContext::is_checkout_clean(Some(&git_dir.0)));
    assert!(ExecContext::is_checkout_clean(Some(&subdir)));

    // Clean HEAD digest before vs after a clean commit that changes HEAD.
    let snap = make_snap(vec![(
        "ctr_a",
        "tests/test_a.py",
        vec![make_sym("sym_a", "ctr_a", "def test_a(): pass", vec![])],
    )]);
    let spec = TestRunSpec::new("pytest", vec!["tests/test_a.py".into()], None, None);
    let before_head = ClosureDigest::compute(&snap, false, Some(&subdir), &spec, false);
    let before_full = ClosureDigest::full_snapshot(snap.snapshot_id.clone(), Some(&subdir));

    // Dirtying a file in parent or subdir MUST make subdir dirty!
    std::fs::write(subdir.join("fixture.txt"), "v2").unwrap();
    assert!(
        !ExecContext::is_checkout_clean(Some(&subdir)),
        "Git subdirectory must detect dirty working tree"
    );

    // Committing restores cleanliness, AND changes HEAD -> MUST invalidate ClosureDigest!
    run_git_cmd(&git_dir.0, &["add", "-A"]);
    run_git_cmd(
        &git_dir.0,
        &[
            "-c",
            "user.name=sace",
            "-c",
            "user.email=sace@example.com",
            "commit",
            "-m",
            "update fixture",
        ],
    );
    assert!(ExecContext::is_checkout_clean(Some(&subdir)));
    let after_head = ClosureDigest::compute(&snap, false, Some(&subdir), &spec, false);
    let after_full = ClosureDigest::full_snapshot(snap.snapshot_id.clone(), Some(&subdir));
    assert_ne!(
        before_head, after_head,
        "advancing Git HEAD must invalidate scoped ClosureDigest"
    );
    assert_ne!(
        before_full, after_full,
        "advancing Git HEAD must invalidate full_snapshot ClosureDigest"
    );

    // GOENV MUST be retained in env_fingerprint (not dropped as ephemeral).
    let go_spec = TestRunSpec::new("go", vec!["test".into(), "./pkg/a".into()], None, None);
    let fp1 = ExecContext::env_fingerprint(
        vec![("GOENV".to_string(), "/tmp/goenv-a".to_string())],
        &go_spec,
    );
    let fp2 = ExecContext::env_fingerprint(
        vec![("GOENV".to_string(), "/tmp/goenv-b".to_string())],
        &go_spec,
    );
    assert_ne!(fp1, fp2, "GOENV change must change env_fingerprint");

    // ToolchainVersionCache probes safely with repo_root present.
    let tc_cache = ToolchainVersionCache::new();
    let mut py_spec = TestRunSpec::new("python3", vec!["tests/test_a.py".into()], None, None);
    py_spec
        .env
        .push(("RUSTUP_TOOLCHAIN".into(), "stable".into()));
    let _ = tc_cache.probe_for_spec(&py_spec, None, Some(&git_dir.0));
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

#[test]
fn go_double_dash_and_python_attached_short_flags_fail_closed() {
    let mut snap = Snapshot::default();
    for (id, lang, path) in [
        ("ctr_go", "go", "pkg/a/a_test.go"),
        ("ctr_py", "python", "tests/test_a.py"),
    ] {
        snap.containers.insert(
            id.into(),
            Container {
                container_id: id.into(),
                language: lang.into(),
                kind: "file".into(),
                path_meta: path.into(),
                members: Vec::new(),
                dep_order: Vec::new(),
                ordering_sensitive: false,
                order_ver: 0,
                external_imports: Vec::new(),
                container_hash: format!("h_{id}"),
            },
        );
    }
    snap.compute_id();

    for (program, args) in [
        ("go", vec!["test", "--overlay=ov.json", "./pkg/a"]),
        ("go", vec!["test", "--modfile=alt.mod", "./pkg/a"]),
        ("go", vec!["test", "--C=subdir", "./pkg/a"]),
        ("go", vec!["test", "--overlay", "ov.json", "./pkg/a"]),
        ("go", vec!["test", "--modfile", "alt.mod", "./pkg/a"]),
        ("go", vec!["test", "--C", "subdir", "./pkg/a"]),
        (
            "python3",
            vec!["-mpytest", "--rootdir=other", "tests/test_a.py"],
        ),
        (
            "python3",
            vec!["-mpytest", "-cother.ini", "tests/test_a.py"],
        ),
        ("python3", vec!["-cimport os", "tests/test_a.py"]),
        ("python3", vec!["-mcustom_runner", "tests/test_a.py"]),
    ] {
        let spec = TestRunSpec::new(
            program,
            args.into_iter().map(str::to_owned).collect(),
            None,
            None,
        );
        let d = ClosureDigest::compute(&snap, false, None, &spec, false);
        assert!(
            matches!(d, ClosureDigest::FullSnapshot { .. }),
            "expected FullSnapshot fail-closed for {program} {:?}, got {d:?}",
            spec.args
        );
    }
}
