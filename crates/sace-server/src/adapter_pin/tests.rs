use super::*;

fn test_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir()
        .join("sace-adapter-pin-tests")
        .join(format!("{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write(path: &Path, body: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(ToString::to_string).collect()
}

/// `adapters/ts`-shaped package: manifest, build output, installed dependency, sources.
fn node_package(root: &Path) -> PathBuf {
    write(&root.join("package.json"), r#"{"type":"module"}"#);
    write(&root.join("dist/index.js"), "import 'dep';\n");
    write(&root.join("node_modules/dep/index.js"), "export {};\n");
    write(&root.join("src/index.ts"), "export {};\n");
    write(&root.join(".git/HEAD"), "ref: refs/heads/main\n");
    root.join("dist/index.js")
}

#[test]
fn script_inside_a_node_package_pins_the_package_root_with_node_modules() {
    let dir = test_dir("node-package");
    let entry = node_package(&dir.join("src-tree/ts"));
    let command = s(&["node", &entry.to_string_lossy()]);
    let (pinned, pin) = pin_command(&dir.join("data"), "typescript", &command)
        .unwrap()
        .unwrap();
    assert_eq!(pinned[0], "node", "the interpreter is never copied");
    let pinned_entry = PathBuf::from(&pinned[1]);
    assert!(pinned_entry.starts_with(pins_root(&dir.join("data"))));
    assert!(pinned_entry.ends_with("dist/index.js"));
    assert!(pin.bundle.join("node_modules/dep/index.js").is_file());
    assert!(pin.bundle.join("package.json").is_file());
    assert!(!pin.bundle.join(".git").exists(), ".git is never pinned");
    assert_eq!(pin.source_command, command);
    assert_eq!(pin.source, absolute(&dir.join("src-tree/ts")));
    let name = pin
        .bundle
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    assert_eq!(name, format!("typescript@{}", &pin.hash[..DIR_HASH_LEN]));
}

#[test]
fn standalone_script_pins_only_the_script_file() {
    let dir = test_dir("standalone-script");
    let script = dir.join("src-tree/adapters/py/sace_adapter_py.py");
    write(&script, "print('hi')\n");
    write(
        &dir.join("src-tree/adapters/py/test_sace_adapter_py.py"),
        "x\n",
    );
    let command = s(&["python", "-B", &script.to_string_lossy()]);
    let source = locate_bundle(&command).unwrap();
    assert_eq!((source.arg_index, source.kind), (2, BundleKind::File));
    let (pinned, pin) = pin_command(&dir.join("data"), "python", &command)
        .unwrap()
        .unwrap();
    assert_eq!(&pinned[..2], &s(&["python", "-B"])[..]);
    assert_eq!(
        fs::read_dir(&pin.bundle).unwrap().count(),
        1,
        "siblings of a standalone script are not copied"
    );
    assert_eq!(fs::read_to_string(&pinned[2]).unwrap(), "print('hi')\n");
}

#[test]
fn explicit_binary_path_pins_the_binary_and_keeps_its_arguments() {
    let dir = test_dir("binary");
    let binary = dir.join("bin/sace-adapter-go");
    write(&binary, "#!/bin/sh\n");
    let command = s(&[&binary.to_string_lossy(), "--stdio"]);
    let (pinned, pin) = pin_command(&dir.join("data"), "go", &command)
        .unwrap()
        .unwrap();
    assert_eq!(pinned[1], "--stdio");
    assert_eq!(
        PathBuf::from(&pinned[0]),
        pin.bundle.join("sace-adapter-go")
    );
}

#[test]
fn builtin_routes_and_path_programs_have_nothing_to_pin() {
    let dir = test_dir("nothing");
    for command in [
        s(&["builtin"]),
        s(&["builtin:.lean", ".qnt"]),
        s(&["sace-adapter-rs"]),
        s(&["node", "--version"]),
    ] {
        assert!(
            pin_command(&dir, "x", &command).unwrap().is_none(),
            "{command:?}"
        );
    }
    assert!(!pins_root(&dir).exists(), "nothing was written");
}

#[test]
fn identical_bundles_share_one_content_addressed_pin() {
    let dir = test_dir("dedupe");
    let entry = node_package(&dir.join("a/ts"));
    let twin = node_package(&dir.join("b/ts"));
    let data = dir.join("data");
    let (_, first) = pin_command(&data, "typescript", &s(&["node", &entry.to_string_lossy()]))
        .unwrap()
        .unwrap();
    let (_, second) = pin_command(&data, "typescript", &s(&["node", &twin.to_string_lossy()]))
        .unwrap()
        .unwrap();
    assert_eq!(first.hash, second.hash);
    assert_eq!(first.bundle, second.bundle);
    let leftovers: Vec<_> = fs::read_dir(pins_root(&data))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(leftovers.len(), 1, "no temp dirs remain: {leftovers:?}");
}

#[test]
fn rebuilding_the_source_leaves_the_pinned_bundle_unchanged() {
    let dir = test_dir("rebuild");
    let entry = node_package(&dir.join("src-tree/ts"));
    let command = s(&["node", &entry.to_string_lossy()]);
    let (pinned, pin) = pin_command(&dir.join("data"), "typescript", &command)
        .unwrap()
        .unwrap();
    assert_eq!(
        pin_status("r", "typescript", &pinned, Some(&pin)).state,
        PinState::Pinned
    );
    // A rebuild / branch switch in the checkout.
    write(&entry, "throw new Error('half-built');\n");
    assert_eq!(fs::read_to_string(&pinned[1]).unwrap(), "import 'dep';\n");
    let report = pin_status("r", "typescript", &pinned, Some(&pin));
    assert_eq!(report.state, PinState::SourceChanged);
    assert!(report.hint.unwrap().contains("repo pin"));
    assert_ne!(report.source_hash.as_deref(), Some(pin.hash.as_str()));

    // Promoting is explicit: re-pinning from the source command yields a NEW pin beside the
    // old one, which stays intact for any process still running it.
    let (repinned, repin) = pin_command(&dir.join("data"), "typescript", &pin.source_command)
        .unwrap()
        .unwrap();
    assert_ne!(repin.hash, pin.hash);
    assert_ne!(repinned[1], pinned[1]);
    assert_eq!(fs::read_to_string(&pinned[1]).unwrap(), "import 'dep';\n");
    assert_eq!(
        fs::read_to_string(&repinned[1]).unwrap(),
        "throw new Error('half-built');\n"
    );
}

#[test]
fn pin_status_reports_missing_sources_and_tampered_or_missing_pins() {
    let dir = test_dir("status");
    let entry = node_package(&dir.join("src-tree/ts"));
    let command = s(&["node", &entry.to_string_lossy()]);
    let (pinned, pin) = pin_command(&dir.join("data"), "typescript", &command)
        .unwrap()
        .unwrap();
    fs::remove_dir_all(dir.join("src-tree")).unwrap();
    assert_eq!(
        pin_status("r", "typescript", &pinned, Some(&pin)).state,
        PinState::SourceMissing
    );
    write(&pin.bundle.join("dist/index.js"), "tampered\n");
    let tampered = pin_status("r", "typescript", &pinned, Some(&pin));
    assert_eq!(tampered.state, PinState::PinModified);
    assert!(tampered.state.is_failure());
    fs::remove_dir_all(&pin.bundle).unwrap();
    assert_eq!(
        pin_status("r", "typescript", &pinned, Some(&pin)).state,
        PinState::PinMissing
    );
    assert_eq!(
        pin_status("r", "typescript", &command, None).state,
        PinState::NotPinnable,
        "a deleted source has no bundle left to pin"
    );
    let unpinned = node_package(&dir.join("again/ts"));
    let report = pin_status(
        "r",
        "typescript",
        &s(&["node", &unpinned.to_string_lossy()]),
        None,
    );
    assert_eq!(report.state, PinState::Unpinned);
    assert!(report.state.is_warning());
    assert_eq!(
        pin_status("r", "sql", &s(&["builtin"]), None).state,
        PinState::Builtin
    );
}

/// Link `link` -> `target` as a directory junction on Windows (no privilege needed, the way
/// `npm link` and many dev setups wire `node_modules`) and a symlink elsewhere.
fn link_dir(target: &Path, link: &Path) {
    #[cfg(windows)]
    {
        // `mklink` reads a `/` inside a path as a switch: hand it backslashes only.
        let native = |p: &Path| p.to_string_lossy().replace('/', "\\");
        let out = sace_host::command("cmd")
            .args(["/C", "mklink", "/J", &native(link), &native(target)])
            .output()
            .unwrap();
        assert!(out.status.success(), "mklink /J failed: {out:?}");
    }
    #[cfg(unix)]
    sace_host::link_any(target, link).unwrap();
}

#[test]
fn linked_node_modules_are_copied_as_real_files_and_link_cycles_are_skipped() {
    let dir = test_dir("links");
    let root = dir.join("src-tree/ts");
    write(&root.join("package.json"), "{}");
    write(&root.join("dist/index.js"), "x\n");
    let shared = dir.join("shared-node-modules");
    write(&shared.join("dep/index.js"), "dep\n");
    link_dir(&shared, &root.join("node_modules"));
    // A link back to an ancestor must not recurse forever.
    link_dir(&root, &root.join("dist").join("loop"));
    let command = s(&["node", &root.join("dist/index.js").to_string_lossy()]);
    let (_, pin) = pin_command(&dir.join("data"), "typescript", &command)
        .unwrap()
        .unwrap();
    let copied = pin.bundle.join("node_modules");
    assert!(
        !fs::symlink_metadata(&copied)
            .unwrap()
            .file_type()
            .is_symlink(),
        "the pin must not point back into the mutable tree"
    );
    assert_eq!(
        fs::read_to_string(copied.join("dep/index.js")).unwrap(),
        "dep\n"
    );
    // Changing the linked dependency is a source change, never a pin change.
    write(&shared.join("dep/index.js"), "dep v2\n");
    assert_eq!(
        fs::read_to_string(copied.join("dep/index.js")).unwrap(),
        "dep\n"
    );
    assert_eq!(
        pin_status("r", "typescript", &command, Some(&pin)).state,
        PinState::SourceChanged
    );
}

#[test]
fn oversized_bundles_are_refused_with_a_no_pin_hint() {
    let dir = test_dir("too-large");
    let root = dir.join("ts");
    write(&root.join("package.json"), "{}");
    write(&root.join("dist/index.js"), "0123456789");
    let tight = |files, bytes| bundle_files(&root, BundleKind::Package, Limits { files, bytes });
    assert_eq!(tight(2, 1024).unwrap().len(), 2, "within budget");
    for err in [tight(1, 1024).unwrap_err(), tight(2, 4).unwrap_err()] {
        assert!(matches!(err, PinError::TooLarge { .. }), "{err}");
        assert!(err.to_string().contains("--no-pin"));
    }
}

#[test]
fn m11_locate_bundle_walks_deep_ancestors_and_skips_flag_values() {
    let dir = test_dir("m11-deep-and-flags");
    let pkg = dir.join("adapters/ts");
    write(&pkg.join("package.json"), r#"{"type":"module"}"#);
    let deep_entry = pkg.join("dist/esm/cli/index.js");
    write(&deep_entry, "export {};\n");
    let hooks = dir.join("hooks.mjs");
    write(&hooks, "export async function resolve() {}\n");

    // 3+ levels below package.json + `--loader ./hooks.mjs` before the entry script.
    let command = s(&[
        "node",
        "--loader",
        &hooks.to_string_lossy(),
        &deep_entry.to_string_lossy(),
    ]);
    let found = locate_bundle(&command).unwrap();
    assert_eq!(found.arg_index, 3, "must skip `--loader <file>` value");
    assert_eq!(found.kind, BundleKind::Package);
    assert_eq!(found.root, absolute(&pkg));
    assert_eq!(found.entry, absolute(&deep_entry));

    // Standalone script inside a git repo without a manifest stops at `.git`.
    let git_repo = dir.join("standalone-repo");
    fs::create_dir_all(git_repo.join(".git")).unwrap();
    write(&dir.join("package.json"), r#"{"name":"unrelated-parent"}"#);
    let standalone = git_repo.join("scripts/sub/adapter.py");
    write(&standalone, "print(1)\n");
    let standalone_cmd = s(&["python", "-W", "ignore", &standalone.to_string_lossy()]);
    let found = locate_bundle(&standalone_cmd).unwrap();
    assert_eq!(found.arg_index, 3);
    assert_eq!(found.kind, BundleKind::File);
    assert_eq!(found.root, absolute(&standalone));
}
