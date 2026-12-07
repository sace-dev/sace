#![allow(clippy::unwrap_used, reason = "unit test suite")]

use super::super::exec::package_root;
use super::super::warm_slot::{OverlayOpts, materialize, materialize_slot};
use super::super::{Materialization, Overlay, ScaffoldCaps, ScratchDir, WarmSlot};
use super::{relative_sandbox_target, rewrite_root_text};
use crate::repo_config::{RepoConfig, SandboxSection};
use sace_model::Snapshot;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

fn put(root: &Path, rel: &str, text: &str) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, text).unwrap();
}

#[test]
fn relative_sandbox_target_computes_minimal_paths() {
    assert_eq!(
        relative_sandbox_target("node_modules", "packages/core"),
        PathBuf::from("../packages/core")
    );
    assert_eq!(
        relative_sandbox_target("node_modules/@org", "packages/core"),
        PathBuf::from("../../packages/core")
    );
    assert_eq!(
        relative_sandbox_target("packages/app/node_modules/@org", "packages/core"),
        PathBuf::from("../../../core")
    );
    assert_eq!(
        relative_sandbox_target("node_modules", ""),
        PathBuf::from("..")
    );
}

#[test]
fn rewrite_root_text_respects_path_boundaries() {
    let prefixes = vec!["/tmp/repo".to_owned()];
    assert_eq!(
        rewrite_root_text("/tmp/repo/src\n/tmp/repo-other/src\n", &prefixes, "/ws"),
        Some("/ws/src\n/tmp/repo-other/src\n".to_owned())
    );
    assert_eq!(
        rewrite_root_text("/tmp/repo-other/src\n", &prefixes, "/ws"),
        None
    );
}

#[test]
fn h1_node_modules_workspace_symlinks_point_into_sandbox() {
    let repo = ScratchDir::create().unwrap();
    let root = repo.path();
    put(
        root,
        "package.json",
        r#"{"private":true,"workspaces":["packages/*"]}"#,
    );
    put(
        root,
        "packages/core/package.json",
        r#"{"name":"@org/core"}"#,
    );
    put(
        root,
        "packages/core/index.js",
        "module.exports = 'unedited';\n",
    );
    put(root, "packages/app/package.json", r#"{"name":"app"}"#);
    put(
        root,
        "packages/app/index.js",
        "module.exports = require('@org/core');\n",
    );
    put(
        root,
        "node_modules/ext-pkg/index.js",
        "module.exports = 1;\n",
    );
    put(
        root,
        "node_modules/@org/ext-scoped/index.js",
        "module.exports = 2;\n",
    );

    fs::create_dir_all(root.join("node_modules/@org")).unwrap();
    sace_host::link_any(
        Path::new("../packages/core"),
        &root.join("node_modules/core"),
    )
    .unwrap();
    sace_host::link_any(
        &root.join("packages/core"),
        &root.join("node_modules/@org/core"),
    )
    .unwrap();

    let files = BTreeMap::from([(
        "packages/core/index.js".to_owned(),
        "module.exports = 'edited';\n".to_owned(),
    )]);
    let deleted = BTreeSet::new();
    let plan = Materialization {
        snapshot: Snapshot::default(),
        project: None,
        deleted_paths: BTreeSet::new(),
        source_paths: BTreeSet::from([
            "packages/core/index.js".to_owned(),
            "packages/app/index.js".to_owned(),
        ]),
        load: crate::test_runner::LoadSet::default(),
        delta: false,
        note: None,
    };

    let check_ws = |ws: &Path| {
        assert_eq!(
            fs::read_to_string(ws.join("node_modules/core/index.js")).unwrap(),
            "module.exports = 'edited';\n"
        );
        assert_eq!(
            fs::read_to_string(ws.join("node_modules/@org/core/index.js")).unwrap(),
            "module.exports = 'edited';\n"
        );
        assert!(
            fs::symlink_metadata(ws.join("node_modules/ext-pkg"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(
            fs::symlink_metadata(ws.join("node_modules/@org/ext-scoped"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::read_to_string(root.join("packages/core/index.js")).unwrap(),
            "module.exports = 'unedited';\n"
        );
    };

    let ws = ScratchDir::create().unwrap();
    materialize(
        Some(root),
        &plan,
        &files,
        &deleted,
        ws.path(),
        &BTreeSet::new(),
        Overlay::default(),
    )
    .unwrap();
    check_ws(ws.path());

    let slot = ScratchDir::create().unwrap();
    let warm = WarmSlot::default();
    let sandbox = SandboxSection::default();
    let opts = OverlayOpts {
        caps: ScaffoldCaps::default(),
        sandbox: &sandbox,
        deps_workspace: None,
        adapter: None,
    };
    let cold = materialize_slot(
        slot.path(),
        Some(root),
        &plan,
        &files,
        &deleted,
        opts,
        Some(&warm),
    )
    .unwrap();
    assert_eq!(cold.sync.state, "cold");
    check_ws(&cold.workspace);
    let warm_run = materialize_slot(
        slot.path(),
        Some(root),
        &plan,
        &files,
        &deleted,
        opts,
        Some(&warm),
    )
    .unwrap();
    assert_eq!(warm_run.sync.state, "warm");
    check_ws(&warm_run.workspace);
}

#[test]
fn h1_python_venv_editable_pth_and_shebang_point_into_sandbox() {
    let repo = ScratchDir::create().unwrap();
    let root = repo.path();
    let root_str = root.display().to_string();
    put(root, "pyproject.toml", "[project]\nname = \"mypkg\"\n");
    put(root, "src/mypkg/__init__.py", "VALUE = 'unedited'\n");
    put(root, ".venv/pyvenv.cfg", "home = /usr/bin\n");
    let pytest_bin = root.join(".venv/bin/pytest");
    put(
        root,
        ".venv/bin/pytest",
        &format!("#!{root_str}/.venv/bin/python\nimport sys\n"),
    );
    fs::set_permissions(&pytest_bin, fs::Permissions::from_mode(0o755)).unwrap();
    put(
        root,
        ".venv/lib/python3.12/site-packages/mypkg.pth",
        &format!("{root_str}/src\n"),
    );
    put(
        root,
        ".venv/lib/python3.12/site-packages/__editable___mypkg_0_1_0_finder.py",
        &format!("MAPPING = {{'mypkg': '{root_str}/src/mypkg'}}\n"),
    );
    put(
        root,
        ".venv/lib/python3.12/site-packages/third_party/__init__.py",
        "OK = True\n",
    );

    let files = BTreeMap::from([(
        "src/mypkg/__init__.py".to_owned(),
        "VALUE = 'edited'\n".to_owned(),
    )]);
    let deleted = BTreeSet::new();
    let plan = Materialization {
        snapshot: Snapshot::default(),
        project: None,
        deleted_paths: BTreeSet::new(),
        source_paths: BTreeSet::from(["src/mypkg/__init__.py".to_owned()]),
        load: crate::test_runner::LoadSet::default(),
        delta: false,
        note: None,
    };

    let check_ws = |ws: &Path| {
        let ws_str = ws.display().to_string();
        let pth =
            fs::read_to_string(ws.join(".venv/lib/python3.12/site-packages/mypkg.pth")).unwrap();
        assert_eq!(pth, format!("{ws_str}/src\n"));
        assert!(!pth.contains(&root_str));
        let finder = fs::read_to_string(
            ws.join(".venv/lib/python3.12/site-packages/__editable___mypkg_0_1_0_finder.py"),
        )
        .unwrap();
        assert!(finder.contains(&format!("{ws_str}/src/mypkg")));
        assert!(!finder.contains(&root_str));
        let shebang = fs::read_to_string(ws.join(".venv/bin/pytest")).unwrap();
        assert!(shebang.starts_with(&format!("#!{ws_str}/.venv/bin/python")));
        assert_ne!(
            fs::metadata(ws.join(".venv/bin/pytest"))
                .unwrap()
                .permissions()
                .mode()
                & 0o111,
            0
        );
        assert!(
            fs::symlink_metadata(ws.join(".venv/lib/python3.12/site-packages/third_party"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::read_to_string(root.join(".venv/lib/python3.12/site-packages/mypkg.pth")).unwrap(),
            format!("{root_str}/src\n")
        );
    };

    let ws = ScratchDir::create().unwrap();
    materialize(
        Some(root),
        &plan,
        &files,
        &deleted,
        ws.path(),
        &BTreeSet::new(),
        Overlay::default(),
    )
    .unwrap();
    check_ws(ws.path());

    let slot = ScratchDir::create().unwrap();
    let warm = WarmSlot::default();
    let sandbox = SandboxSection::default();
    let opts = OverlayOpts {
        caps: ScaffoldCaps::default(),
        sandbox: &sandbox,
        deps_workspace: None,
        adapter: None,
    };
    let cold = materialize_slot(
        slot.path(),
        Some(root),
        &plan,
        &files,
        &deleted,
        opts,
        Some(&warm),
    )
    .unwrap();
    check_ws(&cold.workspace);
    let warm_run = materialize_slot(
        slot.path(),
        Some(root),
        &plan,
        &files,
        &deleted,
        opts,
        Some(&warm),
    )
    .unwrap();
    assert_eq!(warm_run.sync.state, "warm");
    check_ws(&warm_run.workspace);
}

#[test]
fn l3_test_tsconfig_does_not_split_package_root() {
    let repo = ScratchDir::create().unwrap();
    let root = repo.path();
    put(root, "pkg/package.json", r#"{"name":"pkg"}"#);
    put(root, "pkg/src/mod.ts", "export const x = 1;\n");
    put(
        root,
        "pkg/test/tsconfig.json",
        r#"{"extends":"../tsconfig.json"}"#,
    );
    put(
        root,
        "pkg/test/mod.test.ts",
        "import { x } from '../src/mod';\n",
    );

    assert_eq!(
        package_root(root, "pkg/test/mod.test.ts").as_deref(),
        Some("pkg")
    );

    let files = BTreeMap::from([(
        "pkg/test/mod.test.ts".to_owned(),
        "import { x } from '../src/mod'; // edited\n".to_owned(),
    )]);
    let plan = Materialization {
        snapshot: Snapshot::default(),
        project: None,
        deleted_paths: BTreeSet::new(),
        source_paths: BTreeSet::from([
            "pkg/src/mod.ts".to_owned(),
            "pkg/test/mod.test.ts".to_owned(),
        ]),
        load: crate::test_runner::LoadSet::default(),
        delta: false,
        note: None,
    };
    let ws = ScratchDir::create().unwrap();
    materialize(
        Some(root),
        &plan,
        &files,
        &BTreeSet::new(),
        ws.path(),
        &BTreeSet::new(),
        Overlay::default(),
    )
    .unwrap();
    assert!(
        fs::symlink_metadata(ws.path().join("pkg/src"))
            .unwrap()
            .is_dir(),
        "pkg/src must be mirrored as a real dir, not symlinked back to repo_root"
    );
}

#[test]
fn m5_and_m7_sandbox_reuse_and_isolate_are_honored() {
    let cfg = RepoConfig::parse(
        r#"
[sandbox]
reuse = ["packages/a/dist"]
isolate = ["var/cache", ".svelte-kit"]
"#,
    )
    .unwrap();
    assert_eq!(cfg.sandbox.reuse, ["packages/a/dist"]);
    assert_eq!(cfg.sandbox.isolate, ["var/cache", ".svelte-kit"]);

    let repo = ScratchDir::create().unwrap();
    let root = repo.path();
    put(root, "packages/a/package.json", r#"{"name":"a"}"#);
    put(root, "packages/a/src/index.ts", "export const a = 1;\n");
    put(root, "packages/a/dist/bundle.js", "prebuilt\n");
    put(root, "packages/a/.svelte-kit/gen.js", "generated\n");
    put(root, "packages/b/package.json", r#"{"name":"b"}"#);
    put(root, "packages/b/src/index.ts", "export const b = 1;\n");
    put(root, "packages/b/dist/bundle.js", "isolated\n");
    put(root, "var/cache/state.bin", "cached\n");

    let files = BTreeMap::from([
        (
            "packages/a/src/index.ts".to_owned(),
            "export const a = 2;\n".to_owned(),
        ),
        (
            "packages/b/src/index.ts".to_owned(),
            "export const b = 2;\n".to_owned(),
        ),
    ]);
    let plan = Materialization {
        snapshot: Snapshot::default(),
        project: None,
        deleted_paths: BTreeSet::new(),
        source_paths: BTreeSet::from([
            "packages/a/src/index.ts".to_owned(),
            "packages/b/src/index.ts".to_owned(),
        ]),
        load: crate::test_runner::LoadSet::default(),
        delta: false,
        note: None,
    };
    let ws = ScratchDir::create().unwrap();
    materialize(
        Some(root),
        &plan,
        &files,
        &BTreeSet::new(),
        ws.path(),
        &BTreeSet::new(),
        Overlay::default().with_sandbox(&cfg.sandbox),
    )
    .unwrap();

    assert!(
        fs::symlink_metadata(ws.path().join("packages/a/dist"))
            .unwrap()
            .file_type()
            .is_symlink(),
        "[sandbox] reuse must link packages/a/dist instead of isolating it"
    );
    assert!(
        fs::symlink_metadata(ws.path().join("packages/b/dist")).is_err(),
        "non-reused packages/b/dist must stay isolated"
    );
    assert!(
        fs::symlink_metadata(ws.path().join("var/cache")).is_err(),
        "[sandbox] isolate nested path var/cache must be isolated"
    );
    assert!(
        fs::symlink_metadata(ws.path().join("packages/a/.svelte-kit")).is_err(),
        "[sandbox] isolate single-segment .svelte-kit must be isolated"
    );
}

#[test]
fn h2_deps_workspace_overrides_repo_root_node_modules_and_venv() {
    let repo = ScratchDir::create().unwrap();
    let root = repo.path();
    put(root, "package.json", r#"{"name":"app"}"#);
    put(root, "packages/core/package.json", r#"{"name":"core"}"#);
    put(
        root,
        "packages/core/index.js",
        "module.exports = 'repo-old';\n",
    );
    put(
        root,
        "node_modules/pkg/index.js",
        "module.exports = 'from-repo-root';\n",
    );

    let deps = ScratchDir::create().unwrap();
    let deps_root = deps.path();
    put(
        deps_root,
        "packages/core/index.js",
        "module.exports = 'deps-old';\n",
    );
    put(
        deps_root,
        "node_modules/pkg/index.js",
        "module.exports = 'from-branch-deps';\n",
    );
    sace_host::link_any(
        Path::new("../packages/core"),
        &deps_root.join("node_modules/core"),
    )
    .unwrap();
    // `.venv` exists ONLY in `deps_workspace`, not in `repo_root`.
    let deps_str = deps_root.display().to_string();
    put(deps_root, ".venv/pyvenv.cfg", "home = /usr/bin\n");
    put(
        deps_root,
        ".venv/lib/python3.12/site-packages/app.pth",
        &format!("{deps_str}/src\n"),
    );

    let files = BTreeMap::from([(
        "packages/core/index.js".to_owned(),
        "module.exports = 'sandbox-edited';\n".to_owned(),
    )]);
    let plan = Materialization {
        snapshot: Snapshot::default(),
        project: None,
        deleted_paths: BTreeSet::new(),
        source_paths: BTreeSet::from(["packages/core/index.js".to_owned()]),
        load: crate::test_runner::LoadSet::default(),
        delta: false,
        note: None,
    };
    let ws = ScratchDir::create().unwrap();
    materialize(
        Some(root),
        &plan,
        &files,
        &BTreeSet::new(),
        ws.path(),
        &BTreeSet::new(),
        Overlay {
            deps_workspace: Some(deps_root.to_path_buf()),
            ..Overlay::default()
        },
    )
    .unwrap();

    assert_eq!(
        fs::read_to_string(ws.path().join("node_modules/pkg/index.js")).unwrap(),
        "module.exports = 'from-branch-deps';\n",
        "branch deps-workspace node_modules must override repo_root node_modules"
    );
    assert_eq!(
        fs::read_to_string(ws.path().join("node_modules/core/index.js")).unwrap(),
        "module.exports = 'sandbox-edited';\n",
        "workspace symlink inside deps-workspace node_modules must point into sandbox"
    );
    let pth =
        fs::read_to_string(ws.path().join(".venv/lib/python3.12/site-packages/app.pth")).unwrap();
    assert_eq!(
        pth,
        format!("{}/src\n", ws.path().display()),
        "deps-workspace .venv must be linked even when absent in repo_root, with .pth rewritten"
    );
}
