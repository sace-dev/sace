#![allow(clippy::wildcard_imports, reason = "unit test suite")]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::json;

use crate::extract::surface_for;
use crate::import;
use crate::model::{Snapshot, sha256_hex};
use crate::project::Projection;

use super::cargo_env::*;
use super::engines::*;
use super::manifest::*;
use super::mirror::*;
use super::snapshot_mirror::*;
use super::state::*;
use super::validate::*;
use super::*;

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("sace-rs-check-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    sace_host::canonical_plain(&dir).unwrap()
}

fn write(root: &Path, rel: &str, text: &str) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, text).unwrap();
}

#[test]
fn path_map_handles_manifest_above_and_below_the_import_root() {
    // Import root == manifest dir.
    let same = PathMap::new(Path::new("/r"), Path::new("/r"));
    assert_eq!(same.to_mirror("src/a.rs").as_deref(), Some("src/a.rs"));
    assert_eq!(same.to_snapshot("src/a.rs"), "src/a.rs");
    // Member-crate import: the workspace manifest is ABOVE the root.
    let member = PathMap::new(Path::new("/ws/crates/a"), Path::new("/ws"));
    assert_eq!(
        member.to_mirror("src/lib.rs").as_deref(),
        Some("crates/a/src/lib.rs")
    );
    assert_eq!(member.to_snapshot("crates/a/src/lib.rs"), "src/lib.rs");
    // Repo-root import, nested standalone workspace BELOW the root.
    let nested = PathMap::new(Path::new("/repo"), Path::new("/repo/tools/agent-context"));
    assert_eq!(
        nested
            .to_mirror("tools/agent-context/src/render.rs")
            .as_deref(),
        Some("src/render.rs")
    );
    assert_eq!(nested.to_mirror("crates/x/src/lib.rs"), None);
    assert_eq!(
        nested.to_mirror("tools/agent-context-other/src/lib.rs"),
        None,
        "prefix match is per path component"
    );
    assert_eq!(
        nested.to_snapshot("src/render.rs"),
        "tools/agent-context/src/render.rs"
    );
    assert_eq!(nested.to_snapshot("/abs/dep.rs"), "/abs/dep.rs");
}

#[test]
fn nested_workspace_manifest_dir_uses_native_separators() {
    let root = scratch("native-manifest-path");
    write(&root, "tools/x/Cargo.toml", "[workspace]\n");
    let native = root.join("tools").join("x");
    let found = find_manifest_dir(&root.join("tools/x/src")).unwrap();
    assert_eq!(found.as_os_str(), native.as_os_str());
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn detects_test_only_code() {
    for yes in [
        "#[cfg(test)]\nmod tests {}",
        "#[cfg(all(test, feature = \"x\"))]\nfn f() {}",
        "#[cfg_attr(test, derive(Debug))]\nstruct S;",
        "#[test]\nfn t() {}",
        "#[tokio::test]\nasync fn t() {}",
        "mod m {\n    #[cfg(test)]\n    fn helper() {}\n}",
    ] {
        assert!(mentions_test_cfg(yes), "{yes}");
    }
    for no in [
        "pub fn test() {}",
        "#[cfg(feature = \"testing\")]\nfn f() {}",
        "fn f() { let latest = 1; }",
        "#[cfg(not(target_os = \"windows\"))]\nfn f() {}",
    ] {
        assert!(!mentions_test_cfg(no), "{no}");
    }
}

#[cfg(unix)]
#[test]
fn mirror_preserves_exec_bits_and_repairs_stale_copies() {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch("perms");
    let src = dir.join("scripts/linker");
    write(&dir, "scripts/linker", "#!/bin/sh\nexec cc \"$@\"\n");
    fs::set_permissions(&src, fs::Permissions::from_mode(0o755)).unwrap();
    let dst = dir.join("mirror/scripts/linker");
    assert!(mirror_file(&src, &dst, UNIX_EPOCH).unwrap());
    let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&dst), 0o755);
    // A stale 0644 copy with identical bytes (an older adapter's scratch dir) is repaired
    // without rewriting the bytes.
    fs::set_permissions(&dst, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(
        !mirror_file(&src, &dst, UNIX_EPOCH).unwrap(),
        "bytes unchanged"
    );
    assert_eq!(mode(&dst), 0o755);
    // Read-only sources stay owner-writable in the mirror (overlays rewrite them in place).
    let ro = dir.join("ro.rs");
    write(&dir, "ro.rs", "fn a() {}\n");
    fs::set_permissions(&ro, fs::Permissions::from_mode(0o444)).unwrap();
    mirror_file(&ro, &dir.join("mirror/ro.rs"), UNIX_EPOCH).unwrap();
    assert_eq!(mode(&dir.join("mirror/ro.rs")), 0o644);
    write_if_changed(&dir.join("mirror/ro.rs"), b"fn b() {}\n", UNIX_EPOCH).unwrap();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn mirror_lists_tracked_target_sources_but_not_build_output() {
    let dir = scratch("mirror-list");
    write(&dir, "Cargo.toml", "[package]\nname = \"x\"\n");
    write(&dir, "src/lib.rs", "pub mod target;\n");
    write(&dir, "src/target/mod.rs", "pub fn native_basis() {}\n");
    write(&dir, "target/debug/junk.rs", "fn junk() {}\n");
    write(
        &dir,
        "target/CACHEDIR.TAG",
        "Signature: 8a477f597d28d172789f06886806bc55\n",
    );
    // Ignored: a big log dir (never mirrored), small generated build inputs (mirrored), and
    // secrets / vendor dirs (never mirrored).
    write(&dir, "traces/big.log", &"x".repeat(2 << 20));
    write(&dir, "generated/data.txt", "hello\n");
    write(&dir, "src/gen.rs", "pub fn generated() {}\n");
    write(&dir, ".env", "SECRET=1\n");
    write(&dir, "node_modules/x.js", "x\n");
    write(&dir, ".cargo/config.toml", "[build]\n");
    write(&dir, "Cargo.lock", "# lock\n");
    write(
        &dir,
        ".gitignore",
        "**/target/\ntraces/\nCargo.lock\ngenerated/\nsrc/gen.rs\n.env\nnode_modules/\n",
    );
    // Outside git: the walk skips only the build-output `target/`.
    let walked = mirror_base_files(&dir);
    assert!(
        walked.contains(&"src/target/mod.rs".to_string()),
        "{walked:?}"
    );
    assert!(
        !walked.iter().any(|f| f.starts_with("target/")),
        "{walked:?}"
    );
    let git = |args: &[&str]| {
        sace_host::command("git")
            .arg("-C")
            .arg(&dir)
            .args(args)
            .output()
            .unwrap()
    };
    if !git(&["init", "-q"]).status.success() {
        return;
    }
    assert!(git(&["add", "-f", "src/target/mod.rs"]).status.success());
    let listed = mirror_base_files(&dir);
    for want in [
        ".cargo/config.toml",
        ".gitignore",
        "Cargo.lock",
        "Cargo.toml",
        "src/lib.rs",
        "src/target/mod.rs",
        "generated/data.txt",
        "src/gen.rs",
    ] {
        assert!(listed.contains(&want.to_string()), "{want} in {listed:?}");
    }
    for never in [".env", "node_modules/x.js"] {
        assert!(
            !listed.contains(&never.to_string()),
            "{never} in {listed:?}"
        );
    }
    assert!(
        !listed.iter().any(|f| f.starts_with("target/")),
        "{listed:?}"
    );
    assert!(
        !listed.iter().any(|f| f.starts_with("traces/")),
        "{listed:?}"
    );
    // A tracked file deleted from the working tree is not mirrored (reading it would fail).
    fs::remove_file(dir.join("src/target/mod.rs")).unwrap();
    assert!(!mirror_base_files(&dir).contains(&"src/target/mod.rs".to_string()));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn out_of_line_cfg_test_modules_and_their_subtrees_are_test_only() {
    let list: Vec<(String, String)> = [
        ("src/lib.rs", "pub mod a;\npub mod b;\n\n#[cfg(test)]\nmod tests;\n\n#[cfg(test)]\n#[path = \"extra_tests.rs\"]\nmod extra;\n"),
        ("src/tests.rs", "pub mod deep;\n\npub fn t() {}\n"),
        ("src/tests/deep.rs", "pub fn d() {}\n"),
        ("src/extra_tests.rs", "pub fn e() {}\n"),
        ("src/a.rs", "#[cfg(test)]\nmod helpers;\n\npub fn real() {}\n"),
        ("src/a/helpers.rs", "pub fn h() {}\n"),
        ("src/b.rs", "pub fn b() {}\n"),
        ("tests/it/main.rs", "#[cfg(test)]\nmod common;\n"),
        ("tests/it/common.rs", "pub fn c() {}\n"),
    ]
    .iter()
    .map(|(p, t)| (p.to_string(), t.to_string()))
    .collect();
    let snap = import::build_snapshot(&list);
    let got: BTreeSet<String> = test_only_containers(&snap)
        .into_iter()
        .map(|c| snap.containers[&c].path_meta.clone())
        .collect();
    let want: BTreeSet<String> = [
        "src/tests.rs",
        "src/tests/deep.rs",
        "src/extra_tests.rs",
        "src/a/helpers.rs",
        "tests/it/common.rs",
    ]
    .iter()
    .map(ToString::to_string)
    .collect();
    assert_eq!(got, want);
}

/// A real crate on disk, imported through the adapter, with a `CheckState` rooted there.
fn real_crate(name: &str, files: &[(&str, &str)]) -> (PathBuf, Snapshot, CheckState) {
    let dir = scratch(name);
    for (rel, text) in files {
        write(&dir, rel, text);
    }
    let snap = import::import_repo(&dir).unwrap();
    let mut state = CheckState::default();
    state.note_root(&dir);
    (dir, snap, state)
}

fn sym_id(snap: &Snapshot, path: &str, name: &str) -> String {
    snap.symbols
        .values()
        .find(|s| s.display_name == name && snap.containers[&s.container_id].path_meta == path)
        .unwrap_or_else(|| panic!("no {name} in {path}"))
        .symbol_id
        .clone()
}

/// Stage a signature change the way `write_symbol` does (contract re-derived), and return
/// the engine's check set for it: the symbol plus everything `impacted` by it.
fn change_signature(snap: &mut Snapshot, sid: &str, body: &str) -> BTreeSet<String> {
    let sv = snap.symbols.get_mut(sid).unwrap();
    sv.body = body.to_string();
    sv.contract = crate::model::Contract::new("rust", surface_for(body));
    sv.rehash();
    let mut to_check = crate::resolve::impacted(snap, sid);
    to_check.insert(sid.to_string());
    to_check
}

const FOO_TWO_ARGS: &str = "pub fn foo(x: u32, y: u32) -> u32 {\n    x + y\n}";

fn assert_rejects_stale_test(v: &Validation, test_sym: &str) {
    assert!(
        v.all_targets,
        "test targets must be checked: {:?}",
        v.to_json()
    );
    assert!(
        v.diagnostics
            .iter()
            .any(|d| d.symbol_id == test_sym && d.message.contains("E0061")),
        "stale test caller rejected by rustc: {:?}",
        v.diagnostics
    );
}

/// Real toolchain: a lib signature change whose only caller sits in a file reached through
/// an out-of-line `#[cfg(test)] mod tests;` (no `cfg(test)` marker of its own) is checked
/// with `--all-targets` and rejected.
#[test]
fn compiler_diagnostics_select_the_child_when_items_share_a_line() {
    let (dir, snap, mut state) = real_crate(
        "impl-diagnostic",
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"impl-diagnostic\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace]\n",
            ),
            (
                "src/lib.rs",
                "pub struct Foo;\n\nimpl Foo { pub fn left() {} pub fn right() -> u8 { /* 😀 */ false } }\n",
            ),
        ],
    );
    let id = sym_id(&snap, "src/lib.rs", "right");
    let result = validate_scoped(&mut state, &snap, &only(&id), Engine::Cargo);
    assert!(
        result.diagnostics.iter().any(|diag| {
            diag.symbol_id == id && diag.line == 1 && diag.message.contains("E0308")
        }),
        "{:?}",
        result.diagnostics
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn out_of_line_cfg_test_caller_is_type_checked_by_cargo() {
    out_of_line_case("oolt", Engine::Cargo);
}

fn out_of_line_case(name: &str, engine: Engine) {
    let (dir, mut snap, mut state) = real_crate(
        name,
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"oolt\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
            ),
            (
                "src/lib.rs",
                "pub fn foo(x: u32) -> u32 {\n    x\n}\n\n#[cfg(test)]\nmod tests;\n",
            ),
            (
                "src/tests.rs",
                "use super::*;\n\n#[test]\nfn t() {\n    assert_eq!(foo(1), 1);\n}\n",
            ),
        ],
    );
    let foo = sym_id(&snap, "src/lib.rs", "foo");
    let t = sym_id(&snap, "src/tests.rs", "t");
    let to_check = change_signature(&mut snap, &foo, FOO_TWO_ARGS);
    assert!(to_check.contains(&t), "{to_check:?}");
    let v = validate_scoped(&mut state, &snap, &to_check, engine);
    assert_rejects_stale_test(&v, &t);
    // Editing the test file itself also checks the test targets.
    let mut only_test = BTreeSet::new();
    only_test.insert(t.clone());
    let v = validate_scoped(&mut state, &snap, &only_test, engine);
    assert!(v.all_targets);
    let _ = fs::remove_dir_all(&dir);
}

/// Real toolchain: `tests/api.rs` calls the lib by its crate name (`-` -> `_`); the lib
/// signature change reaches it through a real edge and is rejected under `--all-targets`.
#[test]
fn integration_test_caller_by_crate_name_is_type_checked_by_cargo() {
    let (dir, mut snap, mut state) = real_crate(
        "crate-name",
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"crate-name-fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
            ),
            ("src/lib.rs", "pub fn foo(x: u32) -> u32 {\n    x\n}\n"),
            (
                "tests/api.rs",
                "use crate_name_fixture::foo;\n\n#[test]\nfn t() {\n    assert_eq!(foo(1), 1);\n    assert_eq!(crate_name_fixture::foo(2), 2);\n}\n",
            ),
        ],
    );
    let foo = sym_id(&snap, "src/lib.rs", "foo");
    let t = sym_id(&snap, "tests/api.rs", "t");
    let to_check = change_signature(&mut snap, &foo, FOO_TWO_ARGS);
    assert!(
        to_check.contains(&t),
        "callers(foo) includes the integration test: {to_check:?}"
    );
    let v = validate_scoped(&mut state, &snap, &to_check, Engine::Cargo);
    assert_rejects_stale_test(&v, &t);
    let _ = fs::remove_dir_all(&dir);
}

fn git_init(dir: &Path) -> bool {
    let ok = |args: &[&str]| {
        sace_host::command("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .is_ok_and(|o| o.status.success())
    };
    ok(&["init", "-q"]) && ok(&["add", "-A"])
}

fn only(sid: &str) -> BTreeSet<String> {
    [sid.to_string()].into_iter().collect()
}

/// Real toolchain: a crate that `include_str!`s a gitignored generated file validates.
#[test]
fn gitignored_generated_input_is_mirrored_for_include_str() {
    let (dir, snap, mut state) = real_crate(
        "ignored-input",
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"ignored-input\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
            ),
            (
                "src/lib.rs",
                "pub const DATA: &str = include_str!(\"../generated/data.txt\");\n",
            ),
            ("generated/data.txt", "hello\n"),
            (".gitignore", "generated/\n"),
        ],
    );
    if !git_init(&dir) {
        return;
    }
    let data = sym_id(&snap, "src/lib.rs", "DATA");
    let v = validate_scoped(&mut state, &snap, &only(&data), Engine::Cargo);
    assert!(v.diagnostics.is_empty(), "{:?}", v.diagnostics);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn ancestor_cargo_config_is_found_and_its_paths_made_absolute() {
    let root = scratch("ancestor-unit");
    write(&root, ".cargo/config.toml", "[build]\n");
    write(&root, "scripts/macos_linker", "#!/bin/sh\n");
    write(&root, "vendor/dep/Cargo.toml", "[package]\n");
    write(&root, "tools/x/Cargo.toml", "[package]\nname = \"x\"\n");
    let nested = root.join("tools/x");
    assert_eq!(
        ancestor_cargo_config(&root, &nested),
        Some(root.join(".cargo/config.toml"))
    );
    assert_eq!(
        ancestor_cargo_config(&root, &root),
        None,
        "the mirror has its own"
    );
    let text = "[target.aarch64-apple-darwin]\nlinker = \"scripts/macos_linker\"\nrunner = 'cc'\n\
        [target.'cfg(unix)']\nrustflags = [\"-C\", \"link-arg=-Wl,-x\"]\n# don't touch \"missing/path\"\n";
    let out = rewrite_config_paths(text, &root);
    let abs = toml_str(&root.join("scripts/macos_linker").to_string_lossy());
    assert!(out.contains(&format!("linker = {abs}\n")), "{out}");
    assert_eq!(
        out.replace(&abs, "\"scripts/macos_linker\""),
        text,
        "everything else byte-for-byte"
    );
    // A vendored source dir has no `/` but is a directory; `[env]` values are not paths.
    let vendored = "[source.vendored-sources]\ndirectory = \"vendor\"\n\n[env]\nDIR = \"vendor\"\n";
    let out = rewrite_config_paths(vendored, &root);
    let vendor_abs = toml_str(&root.join("vendor").to_string_lossy());
    assert_eq!(
        out,
        format!("[source.vendored-sources]\ndirectory = {vendor_abs}\n\n[env]\nDIR = \"vendor\"\n")
    );
    let parent = root.join("scratch-parent");
    sync_ancestor_config(&parent, &root, &nested, UNIX_EPOCH).unwrap();
    assert!(parent.join(".cargo/config.toml").is_file());
    sync_ancestor_config(&parent, &root, &root, UNIX_EPOCH).unwrap();
    assert!(
        !parent.join(".cargo/config.toml").exists(),
        "stale config removed"
    );
    let _ = fs::remove_dir_all(&root);
}

/// Real toolchain: a nested standalone workspace imported from the repo root sees the repo's
/// `.cargo/config.toml` (here a `--cfg` the crate refuses to build without).
#[test]
fn nested_workspace_inherits_ancestor_cargo_config() {
    if std::env::var_os("RUSTFLAGS").is_some()
        || std::env::var_os("CARGO_BUILD_RUSTFLAGS").is_some()
    {
        return; // an environment RUSTFLAGS outranks every config file
    }
    let (dir, snap, mut state) = real_crate(
        "ancestor-cfg",
        &[
            (
                ".cargo/config.toml",
                "[build]\nrustflags = [\"--cfg\", \"sace_ancestor\"]\n",
            ),
            (
                "tools/x/Cargo.toml",
                "[package]\nname = \"x\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n\n[lints.rust]\nunexpected_cfgs = \"allow\"\n",
            ),
            (
                "tools/x/src/lib.rs",
                "#[cfg(not(sace_ancestor))]\ncompile_error!(\"ancestor cargo config was not applied\");\n\npub fn f() {}\n",
            ),
        ],
    );
    let f = sym_id(&snap, "tools/x/src/lib.rs", "f");
    let v = validate_scoped(&mut state, &snap, &only(&f), Engine::Cargo);
    assert!(v.diagnostics.is_empty(), "{:?}", v.diagnostics);
    assert_eq!(
        v.manifest_dirs,
        vec![dir.join("tools").join("x").to_string_lossy().into_owned()]
    );
    let _ = fs::remove_dir_all(&dir);
}

/// Real toolchain: `delete_container` leaves tombstones whose container is gone. The delete
/// is routed to its manifest and the file is removed from the mirror, so a dangling
/// `mod gone;` is rejected (`E0583`) instead of compiling against the copy on disk; deleting
/// the declaration too is accepted; and the next unrelated check restores the file.
#[test]
fn whole_file_delete_is_routed_and_removed_from_the_mirror() {
    // `Engine::Cargo` only: `auto` captures through the adapter binary as `RUSTC_WRAPPER`,
    // which a unit-test harness is not (covered through the real binary instead).
    whole_file_delete_case("delete-file", Engine::Cargo);
}

fn whole_file_delete_case(name: &str, engine: Engine) {
    let (dir, snap, mut state) = real_crate(
        name,
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"delete-file\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
            ),
            ("src/lib.rs", "pub mod gone;\n\npub fn keep() {}\n"),
            ("src/gone.rs", "pub fn g() {}\n"),
        ],
    );
    let keep = sym_id(&snap, "src/lib.rs", "keep");
    let decl = sym_id(&snap, "src/lib.rs", "gone");
    let g = sym_id(&snap, "src/gone.rs", "g");
    let gone_ctr = snap.symbols[&g].container_id.clone();
    let delete_file = |snap: &Snapshot| {
        let mut s = snap.clone();
        s.containers.remove(&gone_ctr);
        s.symbols.get_mut(&g).unwrap().alive = false;
        s
    };
    // A fresh adapter (no memo) finds the deleted container's path on disk.
    let mut fresh = CheckState::default();
    fresh.note_root(&dir);
    assert_eq!(
        deleted_container_path(&fresh, &dir, &gone_ctr).as_deref(),
        Some("src/gone.rs")
    );
    let v = validate_scoped(&mut state, &snap, &only(&keep), engine);
    assert!(v.diagnostics.is_empty(), "{:?}", v.diagnostics);
    let dangling = delete_file(&snap);
    let v = validate_scoped(&mut state, &dangling, &only(&g), engine);
    assert!(
        v.diagnostics
            .iter()
            .any(|d| d.symbol_id == decl && d.message.contains("E0583")),
        "dangling `mod gone;` rejected: {:?}",
        v.diagnostics
    );
    let mut clean = delete_file(&snap);
    clean.symbols.get_mut(&decl).unwrap().alive = false;
    let both: BTreeSet<String> = [g.clone(), decl.clone()].into_iter().collect();
    let v = validate_scoped(&mut state, &clean, &both, engine);
    assert!(v.diagnostics.is_empty(), "{:?}", v.diagnostics);
    let v = validate_scoped(&mut state, &snap, &only(&keep), engine);
    assert!(
        v.diagnostics.is_empty(),
        "file restored in the mirror: {:?}",
        v.diagnostics
    );
    let _ = fs::remove_dir_all(&dir);
}

/// Real toolchain: editing a workspace's `members` / `exclude` is picked up by the next
/// check without restarting the adapter.
#[test]
fn workspace_membership_cache_follows_cargo_toml_edits() {
    let (dir, _snap, mut state) = real_crate(
        "membership",
        &[
            (
                "Cargo.toml",
                "[workspace]\nmembers = [\"a\", \"b\"]\nresolver = \"2\"\n",
            ),
            (
                "a/Cargo.toml",
                "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            ("a/src/lib.rs", "pub fn a() {}\n"),
            (
                "b/Cargo.toml",
                "[package]\nname = \"b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            ("b/src/lib.rs", "pub fn b() {}\n"),
        ],
    );
    let (a, b) = (dir.join("a"), dir.join("b"));
    assert_eq!(workspace_root_of(&mut state.meta, &a).unwrap(), dir);
    assert_eq!(workspace_root_of(&mut state.meta, &b).unwrap(), dir);
    write(
        &dir,
        "Cargo.toml",
        "[workspace]\nmembers = [\"a\"]\nexclude = [\"b\"]\nresolver = \"2\"\n",
    );
    write(
        &dir,
        "b/Cargo.toml",
        "[package]\nname = \"b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
    );
    assert_eq!(
        workspace_root_of(&mut state.meta, &b).unwrap(),
        b,
        "stale membership dropped"
    );
    assert_eq!(workspace_root_of(&mut state.meta, &a).unwrap(), dir);
    let meta = metadata(&mut state.meta, &b).unwrap();
    assert_eq!(
        sace_host::canonical_plain(Path::new(meta["workspace_root"].as_str().unwrap())).unwrap(),
        b
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn pick_root_falls_back_to_manifest_ancestor_for_new_sace_only_files() {
    let (dir, orig, state) = real_crate(
        "pick_root_new_only",
        &[
            (
                "Cargo.toml",
                "[workspace]\nmembers = [\"crates/new_crate\"]\nresolver = \"2\"\n",
            ),
            (
                "crates/new_crate/Cargo.toml",
                "[package]\nname = \"new_crate\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            ("crates/new_crate/src/lib.rs", "pub fn existing() {}\n"),
        ],
    );
    let mut ctr = orig.containers.values().next().unwrap().clone();
    ctr.container_id = "ctr_new_mod".into();
    ctr.path_meta = "crates/new_crate/src/brand_new.rs".into();
    let mut snap = Snapshot::default();
    snap.containers.insert(ctr.container_id.clone(), ctr);
    assert_eq!(
        pick_root(&state.meta.roots, &snap),
        Some(dir.clone()),
        "snapshot containing only newly created SACE-only files must still locate its Cargo root"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[cfg(test)]
mod budget_tests {
    use super::*;

    #[test]
    fn build_jobs_default_to_a_third_of_the_cores_clamped_to_two_through_six() {
        let jobs = |cores| default_build_jobs(None, None, cores);
        assert_eq!(jobs(1).as_deref(), Some("2"));
        assert_eq!(jobs(8).as_deref(), Some("2"));
        assert_eq!(jobs(15).as_deref(), Some("5"));
        assert_eq!(jobs(64).as_deref(), Some("6"));
        assert_eq!(default_build_jobs(Some(""), None, 15).as_deref(), Some("5"));
    }

    #[test]
    fn sace_cargo_jobs_overrides_the_default_but_never_an_explicit_cargo_build_jobs() {
        assert_eq!(
            default_build_jobs(None, Some("12"), 15).as_deref(),
            Some("12")
        );
        assert_eq!(
            default_build_jobs(None, Some(" 1 "), 15).as_deref(),
            Some("1")
        );
        for junk in ["0", "-2", "many", ""] {
            assert_eq!(
                default_build_jobs(None, Some(junk), 15).as_deref(),
                Some("5"),
                "SACE_CARGO_JOBS={junk:?} is ignored"
            );
        }
        assert_eq!(default_build_jobs(Some("3"), Some("12"), 15), None);
        assert_eq!(default_build_jobs(Some("3"), None, 64), None);
    }

    #[test]
    fn build_niceness_defaults_to_ten_and_zero_disables() {
        assert_eq!(build_niceness(None), Some(10));
        assert_eq!(build_niceness(Some("")), Some(10));
        assert_eq!(build_niceness(Some("x")), Some(10));
        assert_eq!(build_niceness(Some("5")), Some(5));
        assert_eq!(build_niceness(Some("40")), Some(19));
        assert_eq!(build_niceness(Some("0")), None);
        assert_eq!(build_niceness(Some("-5")), None);
    }

    #[test]
    fn niced_command_wraps_only_when_enabled_and_nice_exists() {
        let nice = Path::new(NICE_BIN);
        let plain = niced_command("cargo", None, nice);
        assert_eq!(plain.get_program(), "cargo");
        assert_eq!(plain.get_args().count(), 0);
        let missing = niced_command("cargo", Some(10), Path::new("/nonexistent/nice"));
        assert_eq!(missing.get_program(), "cargo", "absent nice is skipped");
        if cfg!(unix) && nice.is_file() {
            let wrapped = niced_command("cargo", Some(10), nice);
            assert_eq!(wrapped.get_program(), nice.as_os_str());
            let args: Vec<_> = wrapped.get_args().collect();
            assert_eq!(args, ["-n", "10", "cargo"]);
        }
    }

    #[test]
    fn niced_child_keeps_exit_code_output_and_runs_at_lower_priority() {
        let nice = Path::new(NICE_BIN);
        if !(cfg!(unix) && nice.is_file()) {
            return;
        }
        let out = niced_command("sh", Some(10), nice)
            .args(["-c", "echo out; echo err >&2; exit 3"])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(3));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "out\n");
        assert_eq!(String::from_utf8_lossy(&out.stderr), "err\n");
        // The niceness `ps` reports for the shell it runs in (`nice` without a utility is not
        // portable: macOS prints its usage).
        let level = |cmd: &mut Command| -> i64 {
            let o = cmd
                .args(["-c", "ps -o nice= -p $$"])
                .stdin(Stdio::null())
                .output()
                .unwrap();
            String::from_utf8_lossy(&o.stdout).trim().parse().unwrap()
        };
        let base = level(&mut sace_host::command("sh"));
        let lowered = level(&mut niced_command("sh", Some(7), nice));
        // The kernel clamps at its maximum niceness (19 on Linux, 20 on macOS).
        assert!(
            lowered == base + 7 || (base + 7 >= 19 && lowered >= 19),
            "the child inherits the niceness: {lowered}, parent {base}"
        );
    }
}

#[cfg(test)]
mod scope_tests {
    use super::*;

    fn write(root: &Path, rel: &str, text: &str) {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }

    fn set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|n| (*n).to_string()).collect()
    }

    fn package(name: &str, deps: &str) -> String {
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n{deps}")
    }

    /// `base` <- `mid` (renamed dependency `basis`) <- `leaf`; `tool` dev-depends on `base`;
    /// `other` is independent.
    fn workspace(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("sace_rs_scope_{name}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        write(
            &dir,
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"2\"\n",
        );
        write(&dir, "crates/base/Cargo.toml", &package("base", ""));
        write(
            &dir,
            "crates/base/src/lib.rs",
            "pub fn base() -> u32 {\n    1\n}\n",
        );
        write(
            &dir,
            "crates/mid/Cargo.toml",
            &package(
                "mid",
                "[dependencies]\nbasis = { package = \"base\", path = \"../base\" }\n",
            ),
        );
        write(
            &dir,
            "crates/mid/src/lib.rs",
            "pub fn mid() -> u32 {\n    basis::base() + 1\n}\n",
        );
        write(
            &dir,
            "crates/leaf/Cargo.toml",
            &package("leaf", "[dependencies]\nmid = { path = \"../mid\" }\n"),
        );
        write(
            &dir,
            "crates/leaf/src/lib.rs",
            "pub fn leaf() -> u32 {\n    mid::mid() + 1\n}\n",
        );
        write(
            &dir,
            "crates/tool/Cargo.toml",
            &package(
                "tool",
                "[dev-dependencies]\nbase = { path = \"../base\" }\n",
            ),
        );
        write(&dir, "crates/tool/src/lib.rs", "pub fn tool() {}\n");
        write(&dir, "crates/other/Cargo.toml", &package("other", ""));
        write(&dir, "crates/other/src/lib.rs", "pub fn other() {}\n");
        dir
    }

    fn state_for(dir: &Path) -> CheckState {
        let mut state = CheckState::default();
        state.note_root(dir);
        state
    }

    /// A SACE-only file as the router materializes it (#188): one `text` container holding one
    /// live `verbatim_file` symbol. Re-adding a path replaces its text.
    fn add_input(snap: &mut Snapshot, path: &str, text: &str) {
        let cid = format!("ctr_input_{path}");
        let sid = format!("{cid}::validation_input");
        let mut ctr = snap.containers.values().next().unwrap().clone();
        ctr.container_id = cid.clone();
        ctr.path_meta = path.into();
        ctr.language = "text".into();
        ctr.kind = "validation_input".into();
        ctr.members = vec![sid.clone()];
        ctr.external_imports.clear();
        ctr.dep_order.clear();
        ctr.rehash();
        let mut sv = snap.symbols.values().next().unwrap().clone();
        sv.symbol_id = sid.clone();
        sv.container_id = cid.clone();
        sv.language = "text".into();
        sv.kind = "verbatim_file".into();
        sv.body = text.into();
        sv.refs.clear();
        sv.parent_id = None;
        sv.alive = true;
        sv.sym_ver = 1;
        sv.rehash();
        snap.containers.insert(cid, ctr);
        snap.symbols.insert(sid, sv);
    }

    /// #191: rust-analyzer is unsuitable only for a compile-time input that differs from its
    /// on-disk view (SACE-only, edited, or outside the mirror); identical inputs, Rust sources and
    /// build configuration never disable it.
    #[test]
    fn rust_analyzer_is_bypassed_only_for_inputs_that_differ_from_disk() {
        let dir = std::env::temp_dir().join(format!(
            "sace-rs-ra-inputs-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("assets")).unwrap();
        fs::write(dir.join("assets/banner.txt"), "hello\n").unwrap();
        let projection = |path: &str, text: &str| {
            (
                path.to_string(),
                Projection {
                    path: path.to_string(),
                    text: text.to_string(),
                    map: Vec::new(),
                },
            )
        };
        let paths = PathMap::new(&dir, &dir);
        let mut projections: BTreeMap<String, Projection> = [
            projection("src/lib.rs", "pub fn edited() {}\n"),
            projection("Cargo.toml", "[package]\nname = \"edited\"\n"),
            projection("assets/banner.txt", "hello\n"),
        ]
        .into_iter()
        .collect();
        assert_eq!(stale_compile_time_input(&projections, &paths, &dir), None);
        projections.extend([projection("assets/banner.txt", "edited\n")]);
        assert_eq!(
            stale_compile_time_input(&projections, &paths, &dir).as_deref(),
            Some("assets/banner.txt")
        );
        projections.extend([
            projection("assets/banner.txt", "hello\n"),
            projection("assets/sace_only.txt", "new\n"),
        ]);
        assert_eq!(
            stale_compile_time_input(&projections, &paths, &dir).as_deref(),
            Some("assets/sace_only.txt")
        );
        let nested = PathMap::new(&dir, &dir.join("crates/a"));
        let outside: BTreeMap<String, Projection> = [projection("assets/banner.txt", "hello\n")]
            .into_iter()
            .collect();
        assert_eq!(
            stale_compile_time_input(&outside, &nested, &dir).as_deref(),
            Some("assets/banner.txt"),
            "an input outside the mirror is never trusted"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// Real toolchain (#188): `include_str!` and `include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"),
    /// ..))` targets that exist ONLY in the snapshot validate under Cargo; an edit of the asset is
    /// what rustc sees; a missing asset fails closed; and an asset never widens `-p leaf` to
    /// `--workspace`.
    #[test]
    fn sace_only_include_targets_are_materialized_and_keep_package_scoping() {
        if std::env::var("SACE_RS_SCOPE").is_ok_and(|v| v.trim() == "0") {
            return;
        }
        let dir = workspace("include");
        let mut snap = import::import_repo(&dir).unwrap();
        let mut state = state_for(&dir);
        let leaf = sym(&snap, "crates/leaf/src/lib.rs", "leaf");
        let to_check = edit(
            &mut snap,
            &leaf,
            "pub fn leaf() -> u32 {\n    let banner: &str = include_str!(\"../assets/banner.txt\");\n    let info: &[u8; 4] =\n        include_bytes!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/assets/info.txt\"));\n    mid::mid() + banner.len() as u32 + u32::from(info[0])\n}",
        );
        assert_eq!(
            crate::includes::referenced_paths(&snap, Some(&dir)),
            set(&[
                "crates/leaf/assets/banner.txt",
                "crates/leaf/assets/info.txt"
            ])
        );
        assert!(!dir.join("crates/leaf/assets").exists(), "SACE-only assets");

        let v = validate_scoped(&mut state, &snap, &to_check, Engine::Cargo);
        assert!(
            !v.diagnostics.is_empty(),
            "an include target missing everywhere fails closed"
        );

        add_input(&mut snap, "crates/leaf/assets/banner.txt", "hello\n");
        add_input(&mut snap, "crates/leaf/assets/info.txt", "abcd");
        let v = validate_scoped(&mut state, &snap, &to_check, Engine::Cargo);
        assert!(v.diagnostics.is_empty(), "{:?}", v.diagnostics);
        assert_eq!(
            v.packages,
            Some(vec!["leaf".to_string()]),
            "an asset never widens the check: {:?}",
            v.to_json()
        );

        // The edited asset is what rustc reads: 5 bytes no longer fit `&[u8; 4]`. (Direct-rustc
        // capture / replay is covered by `tests/scope_e2e.rs`, where the binary is its own
        // `RUSTC_WRAPPER`.)
        add_input(&mut snap, "crates/leaf/assets/info.txt", "abcde");
        let v = validate_scoped(&mut state, &snap, &to_check, Engine::Cargo);
        assert!(
            v.diagnostics.iter().any(|d| d.message.contains("E0308")),
            "the edited asset must be checked: {:?}",
            v.diagnostics
        );
        add_input(&mut snap, "crates/leaf/assets/info.txt", "wxyz");
        let v = validate_scoped(&mut state, &snap, &to_check, Engine::Cargo);
        assert!(v.diagnostics.is_empty(), "{:?}", v.diagnostics);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn affected_subgraph_is_the_touched_packages_plus_reverse_dependents() {
        let dir = workspace("graph");
        let dir = sace_host::canonical_plain(&dir).unwrap();
        let mut state = state_for(&dir);
        let meta = metadata(&mut state.meta, &dir).unwrap();
        let members = PackageScope::workspace_members(&meta, &dir).unwrap();
        assert_eq!(members.len(), 5);
        let dirs: Vec<_> = members
            .iter()
            .map(|m| (m.dir.clone(), m.name.clone()))
            .collect();
        let affected = |paths: &[&str]| PackageScope::affected(&dirs, &members, &set(paths), false);
        assert_eq!(affected(&["crates/leaf/src/lib.rs"]), Some(set(&["leaf"])));
        assert_eq!(
            affected(&["crates/mid/src/lib.rs"]),
            Some(set(&["leaf", "mid"])),
            "a renamed path dependency is still an edge"
        );
        assert_eq!(
            affected(&["crates/base/src/lib.rs"]),
            Some(set(&["base", "leaf", "mid", "tool"])),
            "dev-dependents are checked too"
        );
        assert_eq!(
            affected(&["crates/leaf/src/lib.rs", "crates/other/src/lib.rs"]),
            Some(set(&["leaf", "other"]))
        );
        for unscoped in [
            &["Cargo.toml"][..],
            &["Cargo.lock"],
            &["crates/mid/Cargo.toml"],
            &[".cargo/config.toml"],
            &["crates/leaf/src/lib.rs", "stray/x.rs"],
            &[],
        ] {
            assert_eq!(
                affected(unscoped),
                None,
                "{unscoped:?} checks the workspace"
            );
            assert_eq!(
                PackageScope::affected(&dirs, &members, &set(unscoped), true),
                None
            );
        }

        // A new edge on disk (other -> leaf) refreshes the cached package graph.
        write(
            &dir,
            "crates/other/Cargo.toml",
            &package("other", "[dependencies]\nleaf = { path = \"../leaf\" }\n"),
        );
        let meta = metadata(&mut state.meta, &dir).unwrap();
        let members = PackageScope::workspace_members(&meta, &dir).unwrap();
        assert_eq!(
            PackageScope::affected(&dirs, &members, &set(&["crates/leaf/src/lib.rs"]), false),
            Some(set(&["leaf", "other"]))
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn scoped_fingerprint_tracks_files_outside_the_selection_only() {
        let projections = |mid: &str, leaf: &str| -> BTreeMap<String, Projection> {
            [
                ("crates/mid/src/lib.rs", mid),
                ("crates/leaf/src/lib.rs", leaf),
            ]
            .into_iter()
            .map(|(path, text)| {
                (
                    path.to_string(),
                    Projection {
                        path: path.to_string(),
                        text: text.to_string(),
                        map: Vec::new(),
                    },
                )
            })
            .collect()
        };
        let mirror = Mirror {
            scratch: std::env::temp_dir().join("sace_rs_scope_fp_absent"),
            paths: PathMap::default(),
            workspace_mode: true,
            layout: None,
            external: BTreeSet::new(),
            scope: Some(PackageScope {
                selected: vec!["leaf".into()],
                members: vec![
                    ("crates/leaf".into(), "leaf".into()),
                    ("crates/mid".into(), "mid".into()),
                ],
            }),
        };
        let (ctr, deleted) = (BTreeMap::new(), BTreeSet::new());
        let fp = |p: &BTreeMap<String, Projection>, m: &Mirror| {
            let ctx = Ctx {
                root: PathBuf::new(),
                manifest_dir: PathBuf::new(),
                scratch_parent: PathBuf::new(),
                target_dir: PathBuf::new(),
                projections: p,
                ctr_of_path: &ctr,
                deleted: &deleted,
                all_targets: false,
                touched: None,
                hints: ValidateHints::default(),
            };
            scoped_fingerprint(m, &ctx, &[], &BTreeSet::new())
        };
        let base = fp(&projections("mid v1", "leaf v1"), &mirror);
        assert_eq!(
            base,
            fp(&projections("mid v1", "leaf v2"), &mirror),
            "edits inside the selection are what replay checks"
        );
        assert_ne!(
            base,
            fp(&projections("mid v2", "leaf v1"), &mirror),
            "an unselected dependency's edit forces a re-capture"
        );
        let unscoped = Mirror {
            scope: None,
            ..mirror
        };
        assert_eq!(
            fp(&projections("mid v1", "leaf v1"), &unscoped),
            fp(&projections("mid v2", "leaf v2"), &unscoped),
            "--workspace replays every member from source"
        );
    }

    fn sym(snap: &Snapshot, path: &str, name: &str) -> String {
        snap.symbols
            .values()
            .find(|s| s.display_name == name && snap.containers[&s.container_id].path_meta == path)
            .map(|s| s.symbol_id.clone())
            .unwrap()
    }

    fn edit(snap: &mut Snapshot, sid: &str, body: &str) -> BTreeSet<String> {
        let sv = snap.symbols.get_mut(sid).unwrap();
        sv.body = body.to_string();
        sv.contract = crate::model::Contract::new("rust", surface_for(body));
        sv.rehash();
        set(&[sid])
    }

    #[test]
    fn certified_body_edits_check_only_explicit_packages() {
        if std::env::var("SACE_RS_SCOPE").is_ok_and(|v| v.trim() == "0") {
            return;
        }
        let dir = workspace("direct");
        let mut snap = import::import_repo(&dir).unwrap();
        let mut state = state_for(&dir);
        let base = sym(&snap, "crates/base/src/lib.rs", "base");
        let mid = sym(&snap, "crates/mid/src/lib.rs", "mid");
        let to_check = edit(&mut snap, &base, "pub fn base() -> u32 { 2 }");
        let hints = ValidateHints {
            direct_packages_only: true,
            advisory: false,
        };
        let direct = validate_scoped_with_hints(&mut state, &snap, &to_check, Engine::Cargo, hints);
        assert!(direct.diagnostics.is_empty(), "{:?}", direct.to_json());
        assert_eq!(direct.to_json()["packages"], json!(["base"]));
        let explicit = validate_scoped_with_hints(
            &mut state,
            &snap,
            &set(&[&base, &mid]),
            Engine::Cargo,
            hints,
        );
        assert!(explicit.diagnostics.is_empty(), "{:?}", explicit.to_json());
        assert_eq!(explicit.to_json()["packages"], json!(["base", "mid"]));

        let fallback = validate_scoped(&mut state, &snap, &to_check, Engine::Cargo);
        assert!(fallback.diagnostics.is_empty(), "{:?}", fallback.to_json());
        assert_eq!(
            fallback.to_json()["packages"],
            json!(["base", "leaf", "mid", "tool"])
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn direct_only_fails_closed_for_build_scripts_proc_macros_and_non_rust_inputs() {
        if std::env::var("SACE_RS_SCOPE").is_ok_and(|v| v.trim() == "0") {
            return;
        }
        // 1. Package graph checks: proc-macro crate and custom-build targets expand to reverse
        // dependents even when `direct_only == true`.
        let members = vec![
            ("crates/macro_crate".to_string(), "macro_crate".to_string()),
            ("crates/gen".to_string(), "gen".to_string()),
            ("crates/app".to_string(), "app".to_string()),
            ("crates/other".to_string(), "other".to_string()),
        ];
        let graph = vec![
            Member {
                name: "macro_crate".into(),
                dir: "crates/macro_crate".into(),
                deps: BTreeSet::new(),
                is_proc_macro: true,
                build_scripts: BTreeSet::new(),
            },
            Member {
                name: "gen".into(),
                dir: "crates/gen".into(),
                deps: BTreeSet::new(),
                is_proc_macro: false,
                build_scripts: set(&["crates/gen/custom_build.rs"]),
            },
            Member {
                name: "app".into(),
                dir: "crates/app".into(),
                deps: set(&["macro_crate", "gen"]),
                is_proc_macro: false,
                build_scripts: BTreeSet::new(),
            },
            Member {
                name: "other".into(),
                dir: "crates/other".into(),
                deps: BTreeSet::new(),
                is_proc_macro: false,
                build_scripts: BTreeSet::new(),
            },
        ];
        assert_eq!(
            PackageScope::affected(
                &members,
                &graph,
                &set(&["crates/macro_crate/src/lib.rs"]),
                true
            ),
            Some(set(&["app", "macro_crate"])),
            "proc-macro crate must always expand to reverse dependents"
        );
        assert_eq!(
            PackageScope::affected(
                &members,
                &graph,
                &set(&["crates/gen/custom_build.rs"]),
                true
            ),
            Some(set(&["app", "gen"])),
            "custom-build target must expand to reverse dependents"
        );
        assert_eq!(
            PackageScope::affected(
                &members,
                &graph,
                &set(&["crates/gen/build_helper.rs"]),
                true
            ),
            Some(set(&["app", "gen"])),
            "non-src helper in a crate with a build script must expand to reverse dependents"
        );
        assert_eq!(
            PackageScope::affected(&members, &graph, &set(&["crates/gen/src/lib.rs"]), true),
            Some(set(&["gen"])),
            "regular src/ file inside a crate with a build script keeps direct-only"
        );

        // 2. Real workspace with non-`.rs` compile-time input in `projections`: `direct_packages_only`
        // must fail closed to reverse dependents of `base`.
        let dir = workspace("direct_non_rs");
        let mut snap = import::import_repo(&dir).unwrap();
        let mut state = state_for(&dir);
        let base = sym(&snap, "crates/base/src/lib.rs", "base");
        let to_check = edit(&mut snap, &base, "pub fn base() -> u32 { 3 }");
        add_input(&mut snap, "crates/base/assets/data.txt", "abc");
        let v = validate_scoped_with_hints(
            &mut state,
            &snap,
            &to_check,
            Engine::Cargo,
            ValidateHints {
                direct_packages_only: true,
                advisory: false,
            },
        );
        assert!(v.diagnostics.is_empty(), "{:?}", v.to_json());
        assert_eq!(
            v.to_json()["packages"],
            json!(["base", "leaf", "mid", "tool"]),
            "non-`.rs` compile-time projection must disable direct-only narrowing"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn direct_only_symbol_guardrails_reject_contract_blind_spots() {
        let dir = workspace("direct_ast");
        write(
            &dir,
            "crates/base/src/lib.rs",
            concat!(
                "pub fn plain() -> u32 { 1 }\n",
                "pub const fn cfn() -> u32 { 1 }\n",
                "pub async fn afn() -> u32 { 1 }\n",
                "pub fn rpit() -> impl Copy { 1u32 }\n",
                "pub fn nested_rpit() -> Option<impl Copy> { Some(1u32) }\n",
                "pub const LIMIT: usize = 4;\n",
                "pub mod inline_mod { pub fn inner() -> u32 { 1 } }\n",
                "pub struct S;\n",
                "impl S { pub fn method(&self) -> u32 { 1 } }\n",
                "pub trait Tr { fn default_m(&self) -> u32 { 1 } }\n",
            ),
        );
        let snap = import::import_repo(&dir).unwrap();
        let is_safe = |name: &str| {
            let sid = sym(&snap, "crates/base/src/lib.rs", name);
            is_direct_only_safe_rust_symbol(&snap, &snap.symbols[&sid])
        };
        assert!(
            is_safe("plain"),
            "plain fn body edit is safe for direct-only"
        );
        assert!(
            is_safe("method"),
            "plain inherent impl method body edit is safe for direct-only"
        );
        for unsafe_sym in [
            "cfn",
            "afn",
            "rpit",
            "nested_rpit",
            "LIMIT",
            "inline_mod",
            "Tr",
        ] {
            assert!(
                !is_safe(unsafe_sym),
                "{unsafe_sym} must fail closed (cannot use direct-only narrowing)"
            );
        }
        // A child method whose parent is a `trait` (not an `impl`) must also fail closed.
        let mut trait_child = snap.symbols[&sym(&snap, "crates/base/src/lib.rs", "method")].clone();
        trait_child.parent_id = Some(sym(&snap, "crates/base/src/lib.rs", "Tr"));
        assert!(
            !is_direct_only_safe_rust_symbol(&snap, &trait_child),
            "trait default method must fail closed"
        );
        // A `#[proc_macro]` function must fail closed even in a non-proc-macro test snapshot.
        let mut pm_fn = snap.symbols[&sym(&snap, "crates/base/src/lib.rs", "plain")].clone();
        pm_fn.body = "#[proc_macro]\npub fn pm(ts: u32) -> u32 { ts }".into();
        assert!(
            !is_direct_only_safe_rust_symbol(&snap, &pm_fn),
            "#[proc_macro] function must fail closed"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// #281: an ADVISORY check of a crate-private edit (a private `async fn`, a private
    /// `struct`) checks only its own crate; the same edit's commit-time check and an advisory
    /// `pub` signature change still check every reverse dependent.
    #[test]
    fn advisory_private_edits_check_only_their_own_crate() {
        if std::env::var("SACE_RS_SCOPE").is_ok_and(|v| v.trim() == "0") {
            return;
        }
        let dir = workspace("private");
        let lib = "crates/base/src/lib.rs";
        write(
            &dir,
            lib,
            "pub fn base() -> u32 {\n    1\n}\n\nasync fn helper() -> u32 {\n    1\n}\n\n\
             struct Inner {\n    v: u32,\n}\n\npub struct S;\n\ntrait Tr {\n    fn m(&self);\n}\n\n\
             impl Tr for S {\n    fn m(&self) {}\n}\n\nimpl S {\n    pub(crate) fn own(&self) {}\n}\n",
        );
        let mut snap = import::import_repo(&dir).unwrap();
        let mut state = state_for(&dir);
        let advisory = ValidateHints {
            direct_packages_only: false,
            advisory: true,
        };
        let downstream = json!(["base", "leaf", "mid", "tool"]);

        let helper = sym(&snap, lib, "helper");
        let to_check = edit(&mut snap, &helper, "async fn helper() -> u64 {\n    2\n}");
        let v = validate_scoped_with_hints(&mut state, &snap, &to_check, Engine::Cargo, advisory);
        assert!(v.diagnostics.is_empty(), "{:?}", v.to_json());
        assert_eq!(v.to_json()["packages"], json!(["base"]), "private async fn");

        let inner = sym(&snap, lib, "Inner");
        let to_check = edit(&mut snap, &inner, "struct Inner {\n    v: u64,\n}");
        let v = validate_scoped_with_hints(&mut state, &snap, &to_check, Engine::Cargo, advisory);
        assert!(v.diagnostics.is_empty(), "{:?}", v.to_json());
        assert_eq!(v.to_json()["packages"], json!(["base"]), "private struct");

        // `commit` repeats the check without `advisory`: the reverse dependents stay checked.
        let full = validate_scoped(&mut state, &snap, &to_check, Engine::Cargo);
        assert!(full.diagnostics.is_empty(), "{:?}", full.to_json());
        assert_eq!(full.to_json()["packages"], downstream);

        // A `pub` signature change is visible downstream even in an advisory check.
        let base = sym(&snap, lib, "base");
        let to_check = edit(&mut snap, &base, "pub fn base(x: u32) -> u32 {\n    x\n}");
        let v = validate_scoped_with_hints(&mut state, &snap, &to_check, Engine::Cargo, advisory);
        assert_eq!(v.to_json()["packages"], downstream);
        assert!(
            v.diagnostics.iter().any(|d| d.message.contains("E0061")),
            "the reverse dependent's stale call is still checked: {:?}",
            v.diagnostics
        );

        // Visible through a trait or by kind: never crate-private.
        let own = &snap.symbols[&sym(&snap, lib, "own")];
        assert!(
            is_crate_private_rust_symbol(&snap, own),
            "pub(crate) inherent method"
        );
        assert!(
            snap.symbols
                .values()
                .filter(|sv| sv.display_name == "m")
                .all(|sv| !is_crate_private_rust_symbol(&snap, sv)),
            "trait and trait-impl members are public through the trait"
        );
        let mut exported = snap.symbols[&helper].clone();
        exported.body = "#[no_mangle]\nfn helper() -> u32 { 2 }".into();
        assert!(!is_crate_private_rust_symbol(&snap, &exported));
        let mut constant = snap.symbols[&helper].clone();
        constant.kind = "const".into();
        assert!(!is_crate_private_rust_symbol(&snap, &constant));
        assert!(!is_crate_private_rust_symbol(&snap, &snap.symbols[&base]));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn package_scope_drops_direct_hint_for_deleted_and_external_inputs() {
        if std::env::var("SACE_RS_SCOPE").is_ok_and(|v| v.trim() == "0") {
            return;
        }
        let dir = workspace("scope_fallback");
        let dir = sace_host::canonical_plain(&dir).unwrap();
        let mut state = state_for(&dir);
        let mut mirror = Mirror {
            scratch: dir.clone(),
            paths: PathMap::default(),
            workspace_mode: true,
            scope: None,
            layout: Some(dir.clone()),
            external: set(&["outside"]),
        };
        let outside = "outside/src/lib.rs";
        let touched = set(&["crates/base/src/lib.rs"]);
        let projections = BTreeMap::from([(
            outside.to_owned(),
            Projection {
                path: outside.into(),
                text: "pub fn outside() {}".into(),
                map: Vec::new(),
            },
        )]);
        let deleted = set(&["crates/base/src/gone.rs"]);
        let ctx = Ctx {
            root: dir.clone(),
            manifest_dir: dir.clone(),
            scratch_parent: PathBuf::new(),
            target_dir: PathBuf::new(),
            projections: &projections,
            ctr_of_path: &BTreeMap::new(),
            deleted: &deleted,
            all_targets: false,
            touched: Some(&touched),
            hints: ValidateHints {
                direct_packages_only: true,
                advisory: false,
            },
        };
        assert!(PackageScope::for_check(&mut state, &ctx, &mirror).is_none());
        mirror.external.clear();
        let scope = PackageScope::for_check(&mut state, &ctx, &mirror).unwrap();
        assert_eq!(scope.selected, ["base", "leaf", "mid", "tool"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn target_cache_uses_the_same_directory_for_manifest_aliases() {
        let dir = workspace("target_alias");
        let canonical = sace_host::canonical_plain(&dir).unwrap();
        let state = CheckState::default();
        let target = target_dir_for(&state, &dir);
        assert_eq!(target, target_dir_for(&state, &canonical));
        assert_eq!(target, target_dir_for(&state, &dir.join("crates/..")));
        assert_ne!(target, target_dir_for(&state, &dir.join("crates/base")));
        let existing_key = sha256_hex(cache_path(&canonical).as_bytes());
        assert!(target.ends_with(&existing_key[..16]));
        let _ = fs::remove_dir_all(&dir);
    }

    /// #284: Windows verbatim (`\\?\C:\…`), lower-case-drive and ordinary spellings of one
    /// directory normalize to one cache spelling, canonicalized first; aliases of a real
    /// directory share one cache key.
    #[test]
    fn cache_keys_normalize_after_canonicalize() {
        for spelling in [
            r"\\?\C:\repo\crates\a",
            "C:/repo/crates/a",
            r"c:\repo\crates\a",
        ] {
            assert_eq!(
                normalize_cache_path(spelling, true),
                "C:/repo/crates/a",
                "{spelling}"
            );
        }
        assert_eq!(
            normalize_cache_path(r"\\?\UNC\server\share\x", true),
            "//server/share/x"
        );
        assert_eq!(normalize_cache_path("/repo/a", false), "/repo/a");

        let dir = workspace("cache_key");
        let canonical = sace_host::canonical_plain(&dir).unwrap();
        assert_eq!(cache_path_key(&dir), cache_path(&canonical));
        assert_eq!(
            cache_path_key(&dir.join("crates/..")),
            cache_path(&canonical)
        );
        assert_eq!(
            manifest_cache_key(&dir.join("crates/..")),
            manifest_cache_key(&canonical)
        );
        #[cfg(unix)]
        {
            let link = dir.with_extension("alias");
            let _ = fs::remove_file(&link);
            sace_host::link_any(&canonical, &link).unwrap();
            assert_eq!(manifest_cache_key(&link), manifest_cache_key(&dir));
            let _ = fs::remove_file(&link);
        }
        let missing = dir.join("not/yet/created");
        assert_eq!(cache_path_key(&missing), cache_path(&missing));
        let _ = fs::remove_dir_all(&dir);
    }

    /// #284: a warm mirror re-sync leaves unchanged files' mtimes alone (cargo keeps their
    /// fingerprints fresh), while a changed file's mtime ALWAYS ends strictly past its previous
    /// mtime and the last cargo start, even when the clock (or a coarse filesystem) would not
    /// advance it: otherwise cargo replays the old content's verdict.
    #[test]
    fn capture_keeps_a_warm_cargo_mirror_fresh() {
        let dir = workspace("warm_fresh");
        let path = dir.join("crates/base/src/lib.rs");
        let modified = |p: &Path| fs::metadata(p).unwrap().modified().unwrap();
        let old = UNIX_EPOCH + Duration::from_secs(1_600_000_000);
        assert!(set_mtime(&path, old));

        // Unchanged bytes: no write, no new mtime.
        let same = fs::read(&path).unwrap();
        assert!(!write_if_changed(&path, &same, UNIX_EPOCH).unwrap());
        assert_eq!(
            modified(&path),
            old,
            "an unchanged mirror file keeps its mtime"
        );

        // A previous mtime the clock has not reached yet (coarse granularity, a clock step).
        let ahead = wall_now() + Duration::from_hours(1);
        assert!(set_mtime(&path, ahead));
        assert!(
            write_if_changed(&path, b"pub fn base() -> u32 {\n    2\n}\n", UNIX_EPOCH).unwrap()
        );
        assert!(
            modified(&path) > ahead,
            "a changed file must advance past its previous mtime"
        );

        // A watermark (the last cargo start) at or past the new mtime.
        let fresh = dir.join("crates/base/src/fresh.rs");
        fs::write(&fresh, "pub fn f() {}\n").unwrap();
        let watermark = modified(&fresh) + Duration::from_hours(2);
        advance_mtime_past(&fresh, None, watermark);
        assert!(modified(&fresh) > watermark, "must land past the watermark");
        let settled = modified(&fresh);
        advance_mtime_past(&fresh, None, watermark);
        assert_eq!(modified(&fresh), settled, "already past: left alone");

        // A capture's touch of a selected overlay file advances it too.
        let base = "crates/base/src/lib.rs";
        let projections = BTreeMap::from([(
            base.to_owned(),
            Projection {
                path: base.into(),
                text: fs::read_to_string(&path).unwrap(),
                map: Vec::new(),
            },
        )]);
        let mirror = Mirror {
            scratch: sace_host::canonical_plain(&dir).unwrap(),
            paths: PathMap::default(),
            workspace_mode: true,
            scope: None,
            layout: None,
            external: BTreeSet::new(),
        };
        let before_touch = modified(&path);
        touch_overlay(&mirror, &projections, None, UNIX_EPOCH);
        assert!(
            modified(&path) > before_touch,
            "a capture touch never leaves an overlay file's mtime behind"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn recapture_keeps_unselected_dependencies_fresh_in_the_same_mirror() {
        use std::time::SystemTime;

        let dir = workspace("target_warm");
        let base = "crates/base/src/lib.rs";
        let mid = "crates/mid/src/lib.rs";
        let projections = [base, mid]
            .into_iter()
            .map(|path| {
                (
                    path.to_owned(),
                    Projection {
                        path: path.into(),
                        text: fs::read_to_string(dir.join(path)).unwrap(),
                        map: Vec::new(),
                    },
                )
            })
            .collect();
        let old_time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
        for path in [base, mid] {
            fs::File::options()
                .write(true)
                .open(dir.join(path))
                .unwrap()
                .set_modified(old_time)
                .unwrap();
        }
        let mirror = Mirror {
            scratch: sace_host::canonical_plain(&dir).unwrap(),
            paths: PathMap::default(),
            workspace_mode: true,
            scope: Some(PackageScope {
                selected: vec!["mid".into()],
                members: vec![
                    ("crates/base".into(), "base".into()),
                    ("crates/mid".into(), "mid".into()),
                ],
            }),
            layout: None,
            external: BTreeSet::new(),
        };
        let ctx = Ctx {
            root: dir.clone(),
            manifest_dir: dir.clone(),
            scratch_parent: PathBuf::new(),
            target_dir: dir.clone(),
            projections: &projections,
            ctr_of_path: &BTreeMap::new(),
            deleted: &BTreeSet::new(),
            all_targets: false,
            touched: None,
            hints: ValidateHints::default(),
        };
        // On Windows the old marker may use an ordinary drive path while the live mirror
        // comes from canonicalize (a verbatim drive path).
        fs::write(dir.join(LAST_MIRROR_MARKER), cache_path(&dir)).unwrap();
        let modified = |path| fs::metadata(dir.join(path)).unwrap().modified().unwrap();
        let previous_base = modified(base);
        let previous_mid = modified(mid);
        prepare_shared_target(&mirror, &ctx, false);
        assert_eq!(modified(base), previous_base);
        assert_eq!(modified(mid), previous_mid);
        prepare_shared_target(&mirror, &ctx, true);
        assert_eq!(modified(base), previous_base);
        assert!(modified(mid) > previous_mid);
        fs::write(dir.join(LAST_MIRROR_MARKER), "another mirror").unwrap();
        prepare_shared_target(&mirror, &ctx, false);
        assert!(modified(base) > previous_base);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Real toolchain: a leaf edit checks only `-p leaf`; a mid signature change checks `mid` and
    /// its reverse-dependent `leaf`, whose stale call is rejected; a manifest container in the
    /// check set falls back to `--workspace`.
    #[test]
    fn workspace_checks_are_scoped_to_the_affected_packages() {
        if std::env::var("SACE_RS_SCOPE").is_ok_and(|v| v.trim() == "0") {
            return;
        }
        let dir = workspace("cargo");
        let mut snap = import::import_repo(&dir).unwrap();
        let mut state = state_for(&dir);
        let leaf = sym(&snap, "crates/leaf/src/lib.rs", "leaf");
        let mid = sym(&snap, "crates/mid/src/lib.rs", "mid");

        let to_check = edit(
            &mut snap,
            &leaf,
            "pub fn leaf() -> u32 {\n    mid::mid() + 2\n}",
        );
        let v = validate_scoped(&mut state, &snap, &to_check, Engine::Cargo);
        assert!(v.diagnostics.is_empty(), "{:?}", v.diagnostics);
        assert_eq!(v.packages, Some(vec!["leaf".to_string()]));
        assert_eq!(v.to_json()["packages"], json!(["leaf"]));

        let to_check = edit(
            &mut snap,
            &mid,
            "pub fn mid(x: u32) -> u32 {\n    basis::base() + x\n}",
        );
        let v = validate_scoped(&mut state, &snap, &to_check, Engine::Cargo);
        assert_eq!(
            v.packages,
            Some(vec!["leaf".to_string(), "mid".to_string()])
        );
        assert!(
            v.diagnostics
                .iter()
                .any(|d| d.symbol_id == leaf && d.message.contains("E0061")),
            "the reverse-dependent's stale call is checked: {:?}",
            v.diagnostics
        );

        let to_check = edit(
            &mut snap,
            &mid,
            "pub fn mid() -> u32 {\n    basis::base() + 1\n}",
        );
        let v = validate_scoped(&mut state, &snap, &to_check, Engine::Cargo);
        assert!(v.diagnostics.is_empty(), "{:?}", v.diagnostics);

        // A `Cargo.toml` container in the check set (another adapter's file) keeps `--workspace`.
        let cid = snap.symbols[&leaf].container_id.clone();
        let mut manifest = snap.containers[&cid].clone();
        manifest.container_id = "ctr_leaf_manifest".into();
        manifest.path_meta = "crates/leaf/Cargo.toml".into();
        manifest.language = "toml".into();
        manifest.members = vec!["sym_leaf_manifest".into()];
        let mut entry = snap.symbols[&leaf].clone();
        entry.symbol_id = "sym_leaf_manifest".into();
        entry.container_id = manifest.container_id.clone();
        entry.language = "toml".into();
        snap.containers
            .insert(manifest.container_id.clone(), manifest);
        snap.symbols.insert(entry.symbol_id.clone(), entry);
        let v = validate_scoped_with_hints(
            &mut state,
            &snap,
            &set(&[leaf.as_str(), "sym_leaf_manifest"]),
            Engine::Cargo,
            ValidateHints {
                direct_packages_only: true,
                advisory: false,
            },
        );
        assert!(v.diagnostics.is_empty(), "{:?}", v.diagnostics);
        assert_eq!(v.packages, None, "{:?}", v.to_json());
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod mirror_watermark_tests {
    use super::{CheckState, mirror_watermark_path, read_watermark, wall_now, write_if_changed};
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, UNIX_EPOCH};

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("sace-rs-watermark-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn mkdirs(dirs: &[&Path]) {
        for dir in dirs {
            fs::create_dir_all(dir).unwrap();
        }
    }

    /// #296: a build over one mirror raises only THAT mirror's watermark (never another
    /// mirror's, slot's or repository's, as the old process-global did), the watermark survives
    /// a restart (a fresh `CheckState`) through the file persisted beside the mirror, and it
    /// never moves backwards.
    #[test]
    fn mirror_watermarks_are_per_mirror_persisted_and_monotonic() {
        let dir = scratch("per_mirror");
        let (a, b) = (dir.join("a/crate"), dir.join("b/crate"));
        mkdirs(&[&a, &b]);
        let built = UNIX_EPOCH + Duration::from_secs(1_900_000_000);
        let mut state = CheckState::default();
        assert_eq!(state.mirror_mtime_floor(&a), UNIX_EPOCH);
        state.note_mirror_build(&a, built);
        assert_eq!(state.mirror_mtime_floor(&a), built);
        assert_eq!(
            state.mirror_mtime_floor(&b),
            UNIX_EPOCH,
            "another mirror's build never moves this one"
        );
        state.note_mirror_build(&a, built - Duration::from_secs(5));
        assert_eq!(state.mirror_mtime_floor(&a), built, "never moves backwards");
        assert_eq!(mirror_watermark_path(&a), dir.join("a/crate.sace-mtime"));
        assert_eq!(read_watermark(&mirror_watermark_path(&a)), Some(built));

        let mut restarted = CheckState::default();
        assert_eq!(
            restarted.mirror_mtime_floor(&a),
            built,
            "persisted across a restart"
        );
        assert_eq!(restarted.mirror_mtime_floor(&b), UNIX_EPOCH);
        let _ = fs::remove_dir_all(&dir);
    }

    /// #296: a changed file lands just past ITS mirror's last build (a coarse filesystem or a
    /// clock step left the write at or before it), never dragged forward to another mirror's
    /// later build.
    #[test]
    fn a_changed_file_lands_just_past_its_own_mirrors_watermark() {
        let dir = scratch("own_floor");
        let (a, b) = (dir.join("a"), dir.join("b"));
        mkdirs(&[&a, &b]);
        let now = wall_now();
        let a_built = now + Duration::from_secs(30);
        let b_built = now + Duration::from_hours(1);
        let mut state = CheckState::default();
        state.note_mirror_build(&a, a_built);
        state.note_mirror_build(&b, b_built);

        let file = a.join("src/lib.rs");
        let floor = state.mirror_mtime_floor(&a);
        assert!(write_if_changed(&file, b"pub fn a() {}\n", floor).unwrap());
        let mtime = fs::metadata(&file).unwrap().modified().unwrap();
        assert!(mtime > a_built, "must land past its mirror's last build");
        assert!(
            mtime <= a_built + Duration::from_secs(1),
            "at most one second past its own mirror's build: {mtime:?}"
        );
        assert!(
            mtime < b_built,
            "another mirror's later build never drags it forward"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod nested_path_dep_tests {
    //! #92: a nested Cargo workspace whose members reach `path` packages elsewhere in the repo
    //! (`../../../../crates/dep`), transitively and through workspace inheritance.
    use super::*;

    const APP_LIB: &str = "pub fn app() -> u32 {\n    dep::dep()\n}\n";
    const DEP_LIB: &str = "pub fn dep() -> u32 {\n    leaf::leaf() + 1\n}\n";

    /// A repo whose root virtual workspace owns `crates/{dep,leaf}` (inheriting `version` /
    /// `edition`, `dep -> ../leaf`), plus a nested standalone workspace `workspaces/wq` whose
    /// member `crates/app` depends on `dep` two workspace levels up. `extra` adds files.
    fn repo(name: &str, extra: &[(&str, &str)]) -> (PathBuf, Snapshot, CheckState) {
        let dir =
            std::env::temp_dir().join(format!("sace-rs-nested-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let base = [
            (
                "Cargo.toml",
                "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"2\"\n\n[workspace.package]\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            (
                "crates/leaf/Cargo.toml",
                "[package]\nname = \"leaf\"\nversion.workspace = true\nedition.workspace = true\n",
            ),
            (
                "crates/leaf/src/lib.rs",
                "pub fn leaf() -> u32 {\n    1\n}\n",
            ),
            (
                "crates/dep/Cargo.toml",
                "[package]\nname = \"dep\"\nversion.workspace = true\nedition.workspace = true\n\n[dependencies]\nleaf = { path = \"../leaf\" }\n",
            ),
            ("crates/dep/src/lib.rs", DEP_LIB),
            (
                "workspaces/wq/Cargo.toml",
                "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"2\"\n",
            ),
            (
                "workspaces/wq/crates/app/Cargo.toml",
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ndep = { path = \"../../../../crates/dep\" }\n",
            ),
            ("workspaces/wq/crates/app/src/lib.rs", APP_LIB),
        ];
        for (rel, text) in base.iter().chain(extra) {
            let p = dir.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, text).unwrap();
        }
        let dir = sace_host::canonical_plain(&dir).unwrap();
        let snap = import::import_repo(&dir).unwrap();
        let mut state = CheckState::default();
        state.note_root(&dir);
        (dir, snap, state)
    }

    fn sym(snap: &Snapshot, path: &str, name: &str) -> String {
        snap.symbols
            .values()
            .find(|s| s.display_name == name && snap.containers[&s.container_id].path_meta == path)
            .unwrap_or_else(|| panic!("no {name} in {path}"))
            .symbol_id
            .clone()
    }

    fn set(ids: &[&str]) -> BTreeSet<String> {
        ids.iter().map(|s| (*s).to_string()).collect()
    }

    /// Stage a new body the way `write_symbol` does (contract re-derived).
    fn edit(snap: &mut Snapshot, sid: &str, body: &str) {
        let sv = snap.symbols.get_mut(sid).unwrap();
        sv.body = body.to_string();
        sv.contract = crate::model::Contract::new("rust", surface_for(body));
        sv.rehash();
    }

    /// Replay is keyed on the files of every external path package (built as a prebuilt
    /// dependency of the replayed units): an edit or whole-file delete of one forces a
    /// re-capture; a file outside the mirror that is not external does not.
    #[test]
    fn scoped_fingerprint_tracks_external_path_package_edits() {
        let absent = std::env::temp_dir().join("sace_rs_ext_fp_absent");
        let mirror = Mirror {
            scratch: absent.join("workspaces/wq"),
            paths: PathMap::new(Path::new("/repo"), Path::new("/repo/workspaces/wq")),
            workspace_mode: true,
            scope: None,
            layout: Some(absent),
            external: set(&["crates/dep"]),
        };
        let projections = |dep: &str, other: &str| -> BTreeMap<String, Projection> {
            [
                ("crates/dep/src/lib.rs", dep),
                ("crates/other/src/lib.rs", other),
            ]
            .into_iter()
            .map(|(path, text)| {
                (
                    path.to_string(),
                    Projection {
                        path: path.to_string(),
                        text: text.to_string(),
                        map: Vec::new(),
                    },
                )
            })
            .collect()
        };
        let ctr = BTreeMap::new();
        let fp = |p: &BTreeMap<String, Projection>, deleted: &BTreeSet<String>| {
            let ctx = Ctx {
                root: PathBuf::new(),
                manifest_dir: PathBuf::new(),
                scratch_parent: PathBuf::new(),
                target_dir: PathBuf::new(),
                projections: p,
                ctr_of_path: &ctr,
                deleted,
                all_targets: false,
                touched: None,
                hints: ValidateHints::default(),
            };
            scoped_fingerprint(&mirror, &ctx, &[], &BTreeSet::new())
        };
        let none = BTreeSet::new();
        let base = fp(&projections("dep v1", "other v1"), &none);
        assert_ne!(
            base,
            fp(&projections("dep v2", "other v1"), &none),
            "an external package edit forces a re-capture"
        );
        assert_ne!(
            base,
            fp(
                &projections("dep v1", "other v1"),
                &set(&["crates/dep/src/gone.rs"])
            ),
            "an external package file delete forces a re-capture"
        );
        assert_eq!(
            base,
            fp(&projections("dep v1", "other v2"), &none),
            "a non-external file outside the mirror is not an input"
        );
    }

    #[test]
    fn external_path_packages_are_the_transitive_closure_outside_the_nested_workspace() {
        let (dir, _snap, mut state) = repo("closure", &[]);
        let nested = dir.join("workspaces/wq");
        let meta = metadata(&mut state.meta, &nested).unwrap();
        let ext = external_path_packages(&mut state, &dir, &nested, &meta).unwrap();
        assert_eq!(ext, set(&["crates/dep", "crates/leaf"]));
        let _ = fs::remove_dir_all(&dir);
    }

    // `Engine::Cargo` only: `auto` / `rustc` capture through the adapter binary as
    // `RUSTC_WRAPPER`, which a unit-test harness is not. Direct-rustc replay of the #92 shape is
    // covered through the real binary in `tests/nested_workspace_parent_deps.rs`.

    /// Real toolchain: the #92 shape (inherited `version` / `edition`, a transitive `../leaf`)
    /// type-checks, routed to the nested workspace.
    #[test]
    fn nested_workspace_with_parent_repo_path_deps_validates() {
        let (dir, snap, mut state) = repo("ok", &[]);
        let app = sym(&snap, "workspaces/wq/crates/app/src/lib.rs", "app");
        let v = validate_scoped(&mut state, &snap, &set(&[&app]), Engine::Cargo);
        assert!(v.diagnostics.is_empty(), "{:?}", v.to_json());
        assert_eq!(
            v.manifest_dirs,
            vec![
                dir.join("workspaces")
                    .join("wq")
                    .to_string_lossy()
                    .into_owned()
            ]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// Real toolchain: the snapshot's edit of a parent-repo crate is overlaid in the scratch
    /// mirror (never on disk), so a nested caller left stale is rejected; the unchanged snapshot
    /// then checks clean again (overlay restored).
    #[test]
    fn edited_parent_crate_is_overlaid_and_rejects_a_stale_nested_caller() {
        let (dir, snap, mut state) = repo("edit", &[]);
        let app = sym(&snap, "workspaces/wq/crates/app/src/lib.rs", "app");
        let dep = sym(&snap, "crates/dep/src/lib.rs", "dep");
        let v = validate_scoped(&mut state, &snap, &set(&[&app]), Engine::Cargo);
        assert!(v.diagnostics.is_empty(), "{:?}", v.to_json());
        let mut edited = snap.clone();
        edit(
            &mut edited,
            &dep,
            "pub fn dep(x: u32) -> u32 {\n    leaf::leaf() + x\n}",
        );
        let v = validate_scoped(&mut state, &edited, &set(&[&dep, &app]), Engine::Cargo);
        assert!(
            v.diagnostics
                .iter()
                .any(|d| d.symbol_id == app && d.message.contains("E0061")),
            "stale nested caller rejected: {:?}",
            v.diagnostics
        );
        assert_eq!(
            fs::read_to_string(dir.join("crates/dep/src/lib.rs")).unwrap(),
            DEP_LIB,
            "repo root is never written"
        );
        let v = validate_scoped(&mut state, &snap, &set(&[&app]), Engine::Cargo);
        assert!(v.diagnostics.is_empty(), "{:?}", v.to_json());
        let _ = fs::remove_dir_all(&dir);
    }

    /// A relative path dependency that climbs above the import root fails closed with an
    /// explicit diagnostic instead of an `ENOENT` from cargo.
    #[test]
    fn path_dependency_escaping_the_repo_root_is_rejected() {
        let outside_name = format!("sace-rs-nested-outside-{}", std::process::id());
        let outside = std::env::temp_dir().join(&outside_name);
        let _ = fs::remove_dir_all(&outside);
        fs::create_dir_all(outside.join("src")).unwrap();
        fs::write(
            outside.join("Cargo.toml"),
            "[package]\nname = \"far\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
        )
        .unwrap();
        fs::write(outside.join("src/lib.rs"), "pub fn far() {}\n").unwrap();
        let manifest = format!(
            "[package]\nname = \"esc\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nfar = {{ path = \"../../../../../{outside_name}\" }}\n"
        );
        let (dir, snap, mut state) = repo(
            "escape",
            &[
                ("workspaces/wq/crates/esc/Cargo.toml", manifest.as_str()),
                ("workspaces/wq/crates/esc/src/lib.rs", "pub fn esc() {}\n"),
            ],
        );
        let esc = sym(&snap, "workspaces/wq/crates/esc/src/lib.rs", "esc");
        let v = validate_scoped(&mut state, &snap, &set(&[&esc]), Engine::Cargo);
        assert!(
            v.diagnostics
                .iter()
                .any(|d| d.message.contains("resolves outside the repo root")),
            "{:?}",
            v.diagnostics
        );
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&outside);
    }
    #[test]
    fn nested_workspace_can_use_the_repo_root_package() {
        let (dir, snap, mut state) = repo(
            "root-package",
            &[
                (
                    "Cargo.toml",
                    "[package]\nname = \"anchor\"\nversion.workspace = true\nedition.workspace = true\n\n[workspace]\nmembers = [\"crates/*\"]\nresolver = \"2\"\n\n[workspace.package]\nversion = \"0.1.0\"\nedition = \"2021\"\n",
                ),
                ("src/lib.rs", "pub fn value() -> u32 { 42 }\n"),
                (
                    "workspaces/wq/crates/app/Cargo.toml",
                    "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nanchor = { path = \"../../../..\" }\n",
                ),
                (
                    "workspaces/wq/crates/app/src/lib.rs",
                    "pub fn app() -> u32 { anchor::value() }\n",
                ),
            ],
        );
        let app = sym(&snap, "workspaces/wq/crates/app/src/lib.rs", "app");
        let result = validate_scoped(&mut state, &snap, &set(&[&app]), Engine::Cargo);
        assert!(result.diagnostics.is_empty(), "{:?}", result.to_json());
        assert!(!dir.join("Cargo.lock").exists());
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
#[test]
fn windows_diagnostic_paths_resolve_on_every_host() {
    let paths = PathMap {
        root_prefix: String::new(),
        sub_prefix: "tools/check".into(),
    };
    assert_eq!(paths.to_snapshot(r"src\lib.rs"), "tools/check/src/lib.rs");
    assert_eq!(paths.to_snapshot(r"C:\repo\lib.rs"), "C:/repo/lib.rs");
    assert_eq!(
        paths.to_snapshot(r"\\server\share\lib.rs"),
        "//server/share/lib.rs"
    );
    assert_eq!(
        paths.to_mirror(r"tools\check\src\removed.rs").as_deref(),
        Some("src/removed.rs"),
    );
    let mirror = Mirror {
        scratch: PathBuf::from(r"C:\mirror\tools\check"),
        paths,
        workspace_mode: true,
        scope: None,
        layout: Some(PathBuf::from(r"\\?\C:\mirror")),
        external: BTreeSet::new(),
    };
    let projection = Projection {
        path: "tools/check/src/lib.rs".into(),
        text: "fn f() {}\n".into(),
        map: Vec::new(),
    };
    let rel = projection.path.clone();
    let projections = BTreeMap::from([(rel.clone(), projection)]);
    let containers = BTreeMap::from([(rel, "ctr_lib".into())]);
    let message = json!({
        "level": "error",
        "message": "file not found for module",
        "code": {"code": "E0583"},
        "spans": [{"file_name": r"C:\mirror\tools\check\src\lib.rs", "line_start": 1}]
    });
    let diagnostic = rustc_to_diag(&message, &mirror, &projections, &containers).unwrap();
    assert_eq!(diagnostic.symbol_id, "ctr_lib");
}

#[cfg(test)]
mod cache_bounds_tests {
    use super::{
        BoundedLru, CheckState, MAX_META_CACHE_ENTRIES, MAX_MIRROR_CACHE_ENTRIES,
        MAX_PARSE_MEMO_ENTRIES, MAX_WS_OF_ENTRIES, MetaCache, Path, PathBuf, json, sha256_bytes,
    };

    #[test]
    fn bounded_lru_evicts_least_recently_used_and_never_exceeds_cap() {
        let mut lru: BoundedLru<String, u32> = BoundedLru::new(3);
        lru.insert("a".into(), 1);
        lru.insert("b".into(), 2);
        lru.insert("c".into(), 3);
        assert_eq!(lru.len(), 3);

        // Touch `a` so `b` becomes least recently used.
        assert_eq!(lru.get("a"), Some(&1));
        lru.insert("d".into(), 4);
        assert_eq!(lru.len(), 3);
        assert_eq!(lru.peek("b"), None);
        assert_eq!(lru.peek("a"), Some(&1));
        assert_eq!(lru.peek("c"), Some(&3));
        assert_eq!(lru.peek("d"), Some(&4));

        // Updating an existing key keeps len bounded and refreshes its recency.
        lru.insert("c".into(), 30);
        lru.insert("e".into(), 5);
        assert_eq!(lru.len(), 3);
        assert_eq!(lru.peek("a"), None);
        assert_eq!(lru.peek("c"), Some(&30));
        assert_eq!(lru.peek("d"), Some(&4));
        assert_eq!(lru.peek("e"), Some(&5));
    }

    #[test]
    fn parse_memo_stores_32_byte_sha256_digests_and_bounds_entries() {
        let mut state = CheckState::default();
        assert_eq!(state.parse_memo.max_entries, MAX_PARSE_MEMO_ENTRIES);
        let big_source = "pub fn f() -> u32 { 42 }
"
        .repeat(4000);
        let digest = sha256_bytes(big_source.as_bytes());
        assert_eq!(size_of_val(&digest), 32);

        state
            .parse_memo
            .insert("src/big.rs".to_string(), (digest, None));
        assert_eq!(state.parse_memo.get("src/big.rs"), Some(&(digest, None)));

        let modified = format!(
            "{big_source}
pub fn g() {{}}
"
        );
        let modified_digest = sha256_bytes(modified.as_bytes());
        assert_ne!(digest, modified_digest);
        assert_ne!(
            state.parse_memo.get("src/big.rs").map(|(d, _)| *d),
            Some(modified_digest)
        );

        // Saturate well past MAX_PARSE_MEMO_ENTRIES and prove upper bound holds strictly.
        for i in 0..(MAX_PARSE_MEMO_ENTRIES + 128) {
            let key = format!("src/f_{i}.rs");
            let d = sha256_bytes(key.as_bytes());
            state.parse_memo.insert(key, (d, None));
        }
        assert_eq!(state.parse_memo.len(), MAX_PARSE_MEMO_ENTRIES);
        assert_eq!(state.parse_memo.peek("src/big.rs"), None);
    }

    #[test]
    fn meta_cache_shares_arc_metadata_and_enforces_upper_bounds() {
        let mut cache = MetaCache::default();
        assert_eq!(cache.metadata.max_entries, MAX_META_CACHE_ENTRIES);
        assert_eq!(cache.ws_of.max_entries, MAX_WS_OF_ENTRIES);
        assert_eq!(cache.mirror_keys.max_entries, MAX_MIRROR_CACHE_ENTRIES);

        let shared = std::sync::Arc::new(json!({"workspace_root": "/tmp/ws", "packages": []}));
        cache.metadata.insert(
            PathBuf::from("/tmp/ws"),
            ("k0".to_string(), std::sync::Arc::clone(&shared)),
        );
        let hit = cache
            .metadata
            .get(Path::new("/tmp/ws"))
            .map(|(_, v)| std::sync::Arc::clone(v))
            .unwrap();
        assert!(std::sync::Arc::ptr_eq(&shared, &hit));

        for i in 0..(MAX_META_CACHE_ENTRIES + 32) {
            cache.metadata.insert(
                PathBuf::from(format!("/tmp/ws-{i}")),
                (format!("k{i}"), std::sync::Arc::new(json!({"i": i}))),
            );
        }
        assert_eq!(cache.metadata.len(), MAX_META_CACHE_ENTRIES);
        assert_eq!(cache.metadata.peek(Path::new("/tmp/ws")), None);
    }
}

#[cfg(test)]
mod snapshot_boundary_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, reason = "unit test setup")]

    use super::{
        BTreeMap, BTreeSet, CheckState, Projection, fs, is_snapshot_owned_source,
        snapshot_package_scope, sync_snapshot_mirror,
    };

    #[test]
    fn snapshot_owned_source_excludes_untracked_rs_in_projected_packages_only() {
        let overlay = BTreeMap::from([
            ("Cargo.toml".to_string(), Some("h0".to_string())),
            ("crates/a/Cargo.toml".to_string(), Some("h1".to_string())),
            ("crates/a/src/lib.rs".to_string(), Some("h2".to_string())),
            ("crates/b/Cargo.toml".to_string(), Some("h3".to_string())),
        ]);
        let (manifests, projected) = snapshot_package_scope(&overlay);
        assert!(is_snapshot_owned_source(
            "Cargo.toml",
            &manifests,
            &projected
        ));
        assert!(is_snapshot_owned_source(
            "crates/a/Cargo.toml",
            &manifests,
            &projected
        ));
        assert!(is_snapshot_owned_source(
            "crates/a/src/bin/broken.rs",
            &manifests,
            &projected
        ));
        assert!(is_snapshot_owned_source(
            "crates/a/tests/broken.rs",
            &manifests,
            &projected
        ));
        // Unprojected sibling package and host build inputs stay mirrored from disk.
        assert!(!is_snapshot_owned_source(
            "crates/b/src/lib.rs",
            &manifests,
            &projected
        ));
        assert!(!is_snapshot_owned_source(
            "Cargo.lock",
            &manifests,
            &projected
        ));
        assert!(!is_snapshot_owned_source(
            "crates/a/build.rs",
            &manifests,
            &projected
        ));
    }

    #[test]
    fn snapshot_mirror_excludes_untracked_rs_and_corrupted_manifest_while_keeping_lockfile() {
        let root = std::env::temp_dir().join(format!("sace-rs-snap-bound-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("src/bin")).unwrap();
        fs::write(root.join("Cargo.toml"), "CORRUPTED TOML {{{{").unwrap();
        fs::write(root.join("Cargo.lock"), "# lockfile\nversion = 3\n").unwrap();
        fs::write(root.join("src/lib.rs"), "BROKEN ON DISK {{{").unwrap();
        fs::write(root.join("src/bin/rogue.rs"), "fn main() { bad syntax {").unwrap();

        let mut state = CheckState::default();
        let mut projections = BTreeMap::new();
        projections.insert(
            "Cargo.toml".to_string(),
            Projection {
                path: "Cargo.toml".to_string(),
                text: "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"
                    .to_string(),
                map: Vec::new(),
            },
        );
        projections.insert(
            "src/lib.rs".to_string(),
            Projection {
                path: "src/lib.rs".to_string(),
                text: "pub fn ok() -> u32 { 1 }\n".to_string(),
                map: Vec::new(),
            },
        );
        let mirror =
            sync_snapshot_mirror(&mut state, &root, &projections, &BTreeSet::new()).unwrap();
        assert_eq!(
            fs::read_to_string(mirror.root.join("Cargo.toml")).unwrap(),
            projections["Cargo.toml"].text
        );
        assert_eq!(
            fs::read_to_string(mirror.root.join("src/lib.rs")).unwrap(),
            projections["src/lib.rs"].text
        );
        assert!(
            !mirror.root.join("src/bin/rogue.rs").exists(),
            "untracked broken .rs file must not leak into snapshot mirror"
        );
        assert_eq!(
            fs::read_to_string(mirror.root.join("Cargo.lock")).unwrap(),
            "# lockfile\nversion = 3\n"
        );
        drop(mirror);
        drop(state);
        let _ = fs::remove_dir_all(&root);
    }
}
