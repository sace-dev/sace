use super::{GitListing, Rejection, RootGitignore, WorkspaceDiscovery, glob, under_skipped_dir};
use std::fs;
use std::path::{Path, PathBuf};

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("sace-host-discovery-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn write(&self, rel: &str, bytes: &[u8]) {
        let path = self.0.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    fn git(&self, args: &[&str]) {
        let status = crate::command("git")
            .arg("-C")
            .arg(&self.0)
            .args(args)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn txt(rel: &str) -> bool {
    Path::new(rel).extension().is_some_and(|e| e == "txt")
}

fn strings(paths: &[&str]) -> Vec<String> {
    paths.iter().map(ToString::to_string).collect()
}

#[test]
fn nested_repositories_are_rejected_in_every_mode() {
    let dir = Dir::new("nested");
    dir.write("a.txt", b"a");
    dir.write("sub/b.txt", b"b");
    dir.write("vendored/c.txt", b"c");
    fs::create_dir_all(dir.0.join("vendored/.git")).unwrap();
    let discovery = WorkspaceDiscovery::new(&dir.0).select(txt);
    // No work tree: the walk never enters the nested checkout and reports it.
    let listing = discovery.discover().unwrap();
    assert_eq!(listing.paths, ["a.txt", "sub/b.txt"]);
    assert_eq!(
        listing.rejected.get("vendored/"),
        Some(&Rejection::NestedRepository)
    );
    let explicit = strings(&["vendored/c.txt", "./sub/b.txt"]);
    let checked = discovery.check(&explicit);
    assert_eq!(checked.paths, ["sub/b.txt"]);
    assert_eq!(
        checked.rejected.get("vendored/c.txt"),
        Some(&Rejection::NestedRepository)
    );
    // A work tree (the nested `.git` is not a valid repository, so Git lists its files).
    dir.git(&["init", "-q"]);
    let listing = discovery.discover().unwrap();
    assert_eq!(listing.paths, ["a.txt", "sub/b.txt"]);
    assert_eq!(
        listing.rejected.get("vendored/c.txt"),
        Some(&Rejection::NestedRepository)
    );
    assert_eq!(discovery.check(&explicit).paths, ["sub/b.txt"]);
    // A submodule / worktree checkout holds a `.git` FILE (a gitlink).
    let gitlink = Dir::new("gitlink");
    gitlink.write("module/d.txt", b"d");
    gitlink.write("module/.git", b"gitdir: ../.git/modules/module\n");
    let discovery = WorkspaceDiscovery::new(&gitlink.0).select(txt);
    assert_eq!(
        discovery.check_path("module/d.txt"),
        Err(Rejection::NestedRepository)
    );
    assert!(discovery.discover().unwrap().paths.is_empty());
    assert_eq!(
        discovery.check_path(".GIT/config"),
        Err(Rejection::GitMetadata)
    );
}

#[cfg(unix)]
#[test]
fn symlinks_escaping_the_root_are_rejected() {
    let outside = Dir::new("outside");
    outside.write("secret.txt", b"secret");
    let dir = Dir::new("symlink");
    dir.write("real.txt", b"real");
    crate::link_any(&outside.0.join("secret.txt"), &dir.0.join("leak.txt")).unwrap();
    crate::link_any(&outside.0, &dir.0.join("linked")).unwrap();
    for git in [false, true] {
        if git {
            dir.git(&["init", "-q"]);
        }
        let discovery = WorkspaceDiscovery::new(&dir.0).select(txt);
        let listing = discovery.discover().unwrap();
        assert_eq!(listing.paths, ["real.txt"], "git={git}");
        assert_eq!(listing.rejected.get("leak.txt"), Some(&Rejection::Symlink));
        let loaded = discovery
            .load_files(&strings(&["leak.txt", "linked/secret.txt", "real.txt"]))
            .unwrap();
        assert_eq!(loaded.files, [("real.txt".to_string(), "real".to_string())]);
        assert_eq!(loaded.rejected.get("leak.txt"), Some(&Rejection::Symlink));
        assert_eq!(
            loaded.rejected.get("linked/secret.txt"),
            Some(&Rejection::Symlink)
        );
    }
}

#[test]
fn gitignore_filtering_in_git_and_fallback_modes() {
    let dir = Dir::new("ignore");
    dir.write(".gitignore", b"tmp/\nskip.txt\n!keep.txt\n");
    dir.write("keep.txt", b"k");
    dir.write("skip.txt", b"s");
    dir.write("tmp/t.txt", b"t");
    dir.write("node_modules/x.txt", b"x");
    dir.write("bootstrap/cache/c.txt", b"c");
    let discovery = || {
        WorkspaceDiscovery::new(&dir.0)
            .select(txt)
            .skip_dirs(&["node_modules", "bootstrap/cache"])
    };
    // No work tree yet: the root `.gitignore` fallback.
    assert_eq!(discovery().discover().unwrap().paths, ["keep.txt"]);
    assert_eq!(
        discovery().root_gitignore(false).discover().unwrap().paths,
        ["keep.txt", "skip.txt", "tmp/t.txt"]
    );
    let explicit = strings(&["skip.txt", "keep.txt", "tmp/t.txt", "node_modules/x.txt"]);
    assert_eq!(discovery().check(&explicit).paths, ["keep.txt"]);
    // A work tree: nested `.gitignore` and `.git/info/exclude` apply too; tracked files stay.
    dir.git(&["init", "-q"]);
    dir.write("sub/.gitignore", b"hidden.txt\n");
    dir.write("sub/hidden.txt", b"h");
    dir.write("sub/shown.txt", b"s");
    dir.write("excluded.txt", b"e");
    fs::write(dir.0.join(".git/info/exclude"), "excluded.txt\n").unwrap();
    dir.git(&["add", "-f", "skip.txt"]);
    assert_eq!(
        discovery().discover().unwrap().paths,
        ["keep.txt", "skip.txt", "sub/shown.txt"]
    );
    let explicit = strings(&[
        "sub/hidden.txt",
        "excluded.txt",
        "skip.txt",
        "sub/shown.txt",
    ]);
    assert_eq!(
        discovery().check(&explicit).paths,
        ["skip.txt", "sub/shown.txt"]
    );
    assert_eq!(
        discovery().filter_ignored(false).check(&explicit).paths,
        [
            "excluded.txt",
            "skip.txt",
            "sub/hidden.txt",
            "sub/shown.txt"
        ]
    );
}

#[test]
fn load_in_memory_matches_load_files_on_a_one_file_root() {
    let build = |root: &Path| {
        WorkspaceDiscovery::new(root)
            .select(|rel| txt(rel) || rel == ".gitignore")
            .skip_dirs(&["vendor"])
            .max_file_bytes(8)
    };
    for (n, (path, content)) in [
        ("sub/a.txt", "fine"),
        ("vendor/a.txt", "skipped"),
        ("./sub/b.txt", "dotted"),
        ("big.txt", "0123456789"),
        ("code.rs", "unselected"),
        (".gitignore", ".gitignore"),
        (".gitignore", "*.txt"),
    ]
    .into_iter()
    .enumerate()
    {
        let dir = Dir::new(&format!("in-memory-{n}"));
        dir.write(path.trim_start_matches("./"), content.as_bytes());
        let on_disk = build(&dir.0).load_files(&strings(&[path])).unwrap();
        let in_memory = build(&dir.0).load_in_memory(path, content);
        assert_eq!(in_memory, on_disk, "{path}");
    }
    for invalid in ["../x.txt", "/abs.txt", "a/.git/x.txt", ""] {
        let dir = Dir::new("in-memory-invalid");
        let on_disk = build(&dir.0).load_files(&strings(&[invalid])).unwrap();
        assert_eq!(
            build(&dir.0).load_in_memory(invalid, "x"),
            on_disk,
            "{invalid}"
        );
    }
}

#[test]
fn non_utf8_contents_and_names_are_reported_not_dropped() {
    let dir = Dir::new("utf8");
    dir.write("ok.txt", b"fine");
    dir.write("latin1.txt", b"caf\xe9");
    dir.write("big.txt", b"0123456789");
    let loaded = WorkspaceDiscovery::new(&dir.0)
        .select(txt)
        .max_file_bytes(5)
        .load_repo()
        .unwrap();
    assert_eq!(loaded.files, [("ok.txt".to_string(), "fine".to_string())]);
    assert_eq!(loaded.non_utf8, ["latin1.txt"]);
    assert_eq!(loaded.rejected.get("big.txt"), Some(&Rejection::TooLarge));
    let listing = GitListing::parse(b"ok.txt\0bad\xffname.txt\0also_ok.txt\0");
    assert_eq!(
        listing.paths.into_iter().collect::<Vec<_>>(),
        ["also_ok.txt", "ok.txt"]
    );
    assert_eq!(listing.non_utf8, 1);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt as _;
        let name = std::ffi::OsStr::from_bytes(b"bad\xffname.txt");
        fs::write(dir.0.join(name), b"x").unwrap();
        let listing = WorkspaceDiscovery::new(&dir.0)
            .select(txt)
            .discover()
            .unwrap();
        assert_eq!(listing.non_utf8_names, 1);
        assert_eq!(listing.paths, ["big.txt", "latin1.txt", "ok.txt"]);
    }
}

#[cfg(unix)]
#[test]
fn case_aliases_keep_the_first_spelling_and_distinct_files_stay() {
    let dir = Dir::new("case");
    dir.write("Notes.txt", b"one physical file");
    let alias = dir.0.join("notes.txt");
    if !alias.exists() {
        fs::hard_link(dir.0.join("Notes.txt"), &alias).unwrap();
    }
    let discovery = WorkspaceDiscovery::new(&dir.0).select(txt);
    let loaded = discovery
        .load(&strings(&["notes.txt", "Notes.txt"]))
        .unwrap();
    assert_eq!(loaded.files.len(), 1);
    assert_eq!(loaded.files[0].0, "Notes.txt");
    assert_eq!(
        loaded.rejected.get("notes.txt"),
        Some(&Rejection::CaseAlias("Notes.txt".into()))
    );
    let distinct = Dir::new("case-distinct");
    distinct.write("App.txt", b"upper");
    if distinct.0.join("app.txt").exists() {
        return;
    }
    distinct.write("app.txt", b"lower");
    let loaded = WorkspaceDiscovery::new(&distinct.0)
        .select(txt)
        .load_repo()
        .unwrap();
    assert_eq!(loaded.files.len(), 2);
    assert!(loaded.rejected.is_empty());
}

#[test]
fn invalid_paths_and_skip_rules() {
    let dir = Dir::new("shape");
    dir.write("x/y.txt", b"y");
    let discovery = WorkspaceDiscovery::new(&dir.0).skip_dirs(&["vendor", "public/build"]);
    for bad in [
        "",
        "/abs.txt",
        "../up.txt",
        "a//b.txt",
        "./a.txt",
        "c:x.txt",
        "a\\b",
    ] {
        assert_eq!(
            discovery.check_path(bad),
            Err(Rejection::InvalidPath),
            "{bad}"
        );
    }
    assert_eq!(discovery.check_path("x/y.txt"), Ok(()));
    assert_eq!(
        discovery.check_path("x/missing.txt"),
        Err(Rejection::Missing)
    );
    assert_eq!(discovery.check_path("x"), Err(Rejection::NotRegularFile));
    assert_eq!(
        discovery.check_path("a/vendor/b.txt"),
        Err(Rejection::SkippedDir)
    );
    assert_eq!(
        discovery.check_path("app/public/build/b.txt"),
        Err(Rejection::SkippedDir)
    );
    assert!(under_skipped_dir("a/vendor/b.md", &["vendor"]));
    assert!(under_skipped_dir("../b.md", &["vendor"]));
    assert!(!under_skipped_dir("vendor", &["vendor"]));
    assert!(!under_skipped_dir("mybuild/b.md", &["public/build"]));
    let hidden = WorkspaceDiscovery::new(&dir.0).skip_hidden_dirs(true);
    assert!(hidden.skips_dir("a/.venv"));
    assert!(!WorkspaceDiscovery::new(&dir.0).skips_dir("a/.venv"));
    assert!(
        WorkspaceDiscovery::new(&dir.0)
            .skip_dir_if(|_, rel| rel.ends_with("target"))
            .skips_dir("a/target")
    );
    assert!(
        WorkspaceDiscovery::new(dir.0.join("x/y.txt"))
            .discover()
            .is_err()
    );
}

#[test]
fn root_gitignore_globs() {
    assert!(glob(b"**/x/*.html", b"a/b/x/y.html"));
    assert!(glob(b"**/x/*.html", b"x/y.html"));
    assert!(!glob(b"**/x/*.html", b"ax/y.html"));
    assert!(!glob(b"*.html", b"a/y.html"));
    assert!(glob(b"docs/**", b"docs/a/b.md"));
    assert!(!glob(b"src/?.ts", b"src/ab.ts"));
    let rules = RootGitignore::parse("tmp/\na/b.txt");
    assert!(rules.ignores_path("x/tmp/y.txt"));
    assert!(!rules.ignores_path("x/tmp"));
    assert!(rules.ignored("a/b.txt", false));
    // The patterns the Markdown adapter's matcher was tested with (moved here with it).
    let file = |pattern: &str, path: &str| {
        let rules = RootGitignore::parse(pattern);
        rules.ignored(path, false)
    };
    assert!(file("crates/**/*.rs", "crates/a/src/lib.rs"));
    assert!(file("crates/**/*.rs", "crates/lib.rs"));
    assert!(!file("crates/*.rs", "crates/a/lib.rs"));
    assert!(file("*.php", "app/Http/Routes.php"));
    assert!(file("docs/**", "docs/a/b.md"));
    assert!(!file("src/?.ts", "src/ab.ts"));
    assert!(!rules.ignored("c/a/b.txt", false));
}

#[test]
fn shared_discovery_keeps_tracked_sources_and_applies_explicit_repo_ignore() {
    let dir = Dir::new("deterministic-import");
    dir.git(&["init", "-q"]);
    for file in [
        "src/build/a.ts",
        "node_modules/committed.ts",
        "node_modules/local.ts",
        "src/target/a.ts",
        "target/generated.ts",
        "fake-cache/legit.ts",
        "site/index.ts",
        "src/site/index.ts",
        "src/keep.min.js",
        "src/drop.min.js",
        "src/vendor/lib.go",
        "vendor/modules.txt",
        "vendor/dependency.go",
        ".hg/store/data",
    ] {
        dir.write(file, b"");
    }
    dir.write(
        "target/CACHEDIR.TAG",
        b"Signature: 8a477f597d28d172789f06886806bc55\n",
    );
    dir.write("fake-cache/CACHEDIR.TAG", b"this is not a cache marker\n");
    dir.write(".gitignore", b"node_modules/\nsrc/build/\n");
    dir.write(".saceignore", b"/site/\n**/*.min.js\n!src/keep.min.js\n");
    dir.git(&[
        "add",
        "-f",
        "node_modules/committed.ts",
        "src/build/a.ts",
        "site/index.ts",
    ]);
    let listing = WorkspaceDiscovery::new(&dir.0)
        .select(|p| {
            matches!(
                Path::new(p).extension().and_then(|ext| ext.to_str()),
                Some("ts" | "js" | "go")
            ) || p.starts_with(".hg/")
        })
        .discover()
        .unwrap();
    assert_eq!(
        listing.paths,
        [
            "fake-cache/legit.ts",
            "node_modules/committed.ts",
            "src/build/a.ts",
            "src/keep.min.js",
            "src/site/index.ts",
            "src/target/a.ts",
            "src/vendor/lib.go",
        ]
    );
}

#[test]
fn non_git_discovery_and_explain_use_nested_rules_and_negations() {
    let dir = Dir::new("non-git-explain");
    dir.write(".gitignore", b"*.txt\n");
    dir.write("nested/.gitignore", b"!keep.txt\n!sace.txt\n");
    dir.write("nested/keep.txt", b"keep");
    dir.write("nested/drop.txt", b"drop");
    dir.write("nested/sace.txt", b"sace");
    dir.write(".saceignore", b"# repo rules\n/nested/sace.txt\n");
    let listing = WorkspaceDiscovery::new(&dir.0)
        .select(txt)
        .discover()
        .unwrap();
    assert_eq!(listing.paths, ["nested/keep.txt"]);
    assert_eq!(
        listing.rejected.get("nested/drop.txt"),
        Some(&Rejection::Ignored)
    );
    let kept = crate::explain_path(&dir.0, "nested/keep.txt").unwrap();
    assert!(kept.included);
    let git_rule = kept.rule.unwrap();
    assert_eq!(git_rule.source, "nested/.gitignore");
    assert_eq!(git_rule.line, 1);
    let dropped = crate::explain_path(&dir.0, "nested/sace.txt").unwrap();
    assert!(!dropped.included);
    let sace_rule = dropped.rule.unwrap();
    assert_eq!(sace_rule.source, ".saceignore");
    assert_eq!(sace_rule.line, 2);
}

#[cfg(unix)]
#[test]
fn non_git_walk_does_not_open_ignored_directories() {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = Dir::new("pruned");
    dir.write(".gitignore", b"/hidden-by-git/\n");
    dir.write(".saceignore", b"/hidden-by-sace/\n");
    dir.write("hidden-by-git/file.txt", b"first");
    dir.write("hidden-by-sace/file.txt", b"second");
    dir.write("visible.txt", b"visible");
    for name in ["hidden-by-git", "hidden-by-sace"] {
        fs::set_permissions(dir.0.join(name), fs::Permissions::from_mode(0o000)).unwrap();
    }
    let listing = WorkspaceDiscovery::new(&dir.0).select(txt).discover();
    for name in ["hidden-by-git", "hidden-by-sace"] {
        fs::set_permissions(dir.0.join(name), fs::Permissions::from_mode(0o700)).unwrap();
    }
    let listing = listing.unwrap();
    assert_eq!(listing.paths, ["visible.txt"]);
    assert_eq!(
        listing.rejected.get("hidden-by-git/"),
        Some(&Rejection::Ignored)
    );
    assert!(matches!(
        listing.rejected.get("hidden-by-sace/"),
        Some(Rejection::SaceIgnored(_))
    ));
}

#[test]
fn native_ignore_rules_preserve_directory_and_negation_boundaries_without_git() {
    let dir = Dir::new("native-rules");
    dir.write(
        ".gitignore",
        b"*.txt\nclosed/\n!closed/kept.txt\n\\#scratch\nignored\\ \n",
    );
    dir.write("nested/.gitignore", b"!kept.txt\n");
    dir.write(
        ".saceignore",
        b"# shared rules\n/whole/\n**/drop[0-9].bin\n!nested/drop0.bin\n/reopen/**\n!/reopen/keep.rs\n",
    );
    for path in [
        "closed/kept.txt",
        "nested/kept.txt",
        "nested/excluded.txt",
        "nested/drop0.bin",
        "nested/drop2.bin",
        "nested/whole/a.rs",
        "whole/a.rs",
        "reopen/drop.rs",
        "reopen/keep.rs",
        "#scratch",
    ] {
        dir.write(path, b"content");
    }
    // Win32 strips the trailing space from a filename created through normal file APIs.
    #[cfg(not(windows))]
    dir.write("ignored ", b"content");
    let discovery = WorkspaceDiscovery::new(&dir.0).git(false);
    let listing = discovery.discover().unwrap();
    assert_eq!(
        listing.paths,
        [
            ".gitignore",
            ".saceignore",
            "nested/.gitignore",
            "nested/drop0.bin",
            "nested/kept.txt",
            "nested/whole/a.rs",
            "reopen/keep.rs",
        ]
    );
    assert_eq!(listing.rejected["closed/"], Rejection::Ignored);
    assert_eq!(listing.rejected["#scratch"], Rejection::Ignored);
    #[cfg(not(windows))]
    assert_eq!(listing.rejected["ignored "], Rejection::Ignored);
    let escaped_space = RootGitignore::parse("ignored\\ \n");
    assert!(escaped_space.ignored("ignored ", false));
    assert!(!escaped_space.ignored("ignored", false));
    let Rejection::SaceIgnored(rule) = &listing.rejected["nested/drop2.bin"] else {
        panic!("expected .saceignore match");
    };
    assert_eq!(rule.line, 3);
    assert_eq!(rule.pattern, "**/drop[0-9].bin");
    assert_eq!(
        discovery
            .try_check(&strings(&["closed/kept.txt", "nested/kept.txt"]))
            .unwrap()
            .paths,
        ["nested/kept.txt"]
    );
}

#[test]
fn native_ignore_engine_agrees_with_git_on_glob_semantics() {
    let dir = Dir::new("fallback-git-equivalence");
    dir.git(&["init", "-q"]);
    dir.write(
        ".gitignore",
        b"\\!literal\n/a?/abc[0-3].txt\n**/obj/*.o\ntail/**\n*.php\nignored\\ \n          cache/\n!cache/exception\n/some/*\n!/some/kept/\n",
    );
    dir.write("nested/.gitignore", b"!*.php\n*.cache\n");
    let paths = strings(&[
        "!literal",
        "ax/abc1.txt",
        "a/abc1.txt",
        "x/ax/abc2.txt",
        "ax/abc4.txt",
        "obj/a.o",
        "src/obj/a.o",
        "src/obj/x/a.o",
        "tail/s",
        "tail/s/t",
        "top.php",
        "nested/file.php",
        "nested/sub/file.cache",
        "ignored ",
        "ignored",
        "cache/exception",
        "some/kept/file",
        "some/dropped/file",
    ]);
    let expected = crate::git_check_ignore(&dir.0, &paths, super::DEFAULT_GIT_TIMEOUT).unwrap();
    let actual = super::gitignore_fallback::workspace_matches(&dir.0, &paths)
        .into_iter()
        .filter_map(|(path, rule)| (!rule.pattern.starts_with('!')).then_some(path))
        .collect();
    assert_eq!(expected, actual);
}

#[test]
fn source_inventory_read_is_byte_exact_and_rejects_changed_or_partial_files() {
    use std::io::Read as _;

    let dir = Dir::new("inventory-source-read");
    dir.write("data/raw.bin", b"\x00\xff\x90");
    dir.write("long.bin", b"12345");
    dir.write(".saceignore", b"/ignored/\n");
    dir.write("ignored/file.rs", b"some code");
    fs::create_dir(dir.0.join("empty")).unwrap();
    let discovery = WorkspaceDiscovery::new(&dir.0).git(false).max_file_bytes(4);
    let inventory = discovery.filesystem_inventory().unwrap();
    assert!(matches!(
        inventory.entries["empty"].kind,
        crate::FilesystemKind::Directory
    ));
    assert!(!inventory.entries.contains_key("ignored/file.rs"));
    assert!(matches!(
        inventory.entries["ignored"].rejection,
        Some(Rejection::SaceIgnored(_))
    ));
    assert_eq!(
        inventory.entries["long.bin"].rejection,
        Some(Rejection::TooLarge)
    );
    let expected = &inventory.entries["data/raw.bin"];
    let stream = discovery
        .open_inventory_file("data/raw.bin", expected)
        .unwrap();
    assert!(stream.verify_unchanged().is_err());
    let mut stream = discovery
        .open_inventory_file("data/raw.bin", expected)
        .unwrap();
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, b"\x00\xff\x90");
    stream.verify_unchanged().unwrap();

    let mut stream = discovery
        .open_inventory_file("data/raw.bin", expected)
        .unwrap();
    dir.write("data/raw.bin", b"changed bytes");
    let mut output = Vec::new();
    stream.read_to_end(&mut output).unwrap();
    assert_eq!(output.len(), 3, "inventory caps the in-flight read");
    assert!(stream.verify_unchanged().is_err());
    assert!(
        discovery
            .open_inventory_file("data/raw.bin", expected)
            .is_err()
    );
}

#[cfg(unix)]
#[test]
fn filesystem_inventory_records_link_bytes_and_keeps_previous_alias_topology() {
    use crate::{FilesystemKind, PathResolution};

    let dir = Dir::new("inventory-link");
    dir.write("src/code.rs", b"fn live() {}");
    crate::link_any(Path::new("src"), &dir.0.join("alias")).unwrap();
    crate::link_any(Path::new("../outside"), &dir.0.join("external")).unwrap();
    crate::link_any(Path::new("alias"), &dir.0.join("chain")).unwrap();
    crate::link_any(Path::new("not-here"), &dir.0.join("dangling")).unwrap();

    let discovery = WorkspaceDiscovery::new(&dir.0).git(false);
    let old = discovery.filesystem_inventory().unwrap();
    assert_eq!(
        old.entries["alias"].kind,
        FilesystemKind::Symlink {
            target: b"src".to_vec()
        }
    );
    assert!(!old.entries.contains_key("alias/code.rs"));
    assert_eq!(
        old.resolve("chain/code.rs"),
        PathResolution::File("src/code.rs".into())
    );
    assert_eq!(old.resolve("external"), PathResolution::External);
    assert_eq!(
        old.resolve("dangling"),
        PathResolution::Missing("not-here".into())
    );

    fs::remove_file(dir.0.join("alias")).unwrap();
    crate::link_any(Path::new("chain"), &dir.0.join("alias")).unwrap();
    let newer = discovery.filesystem_inventory().unwrap();
    assert_eq!(
        newer.resolve("chain/code.rs"),
        PathResolution::Cycle("chain".into())
    );
    assert_eq!(
        old.resolve("chain/code.rs"),
        PathResolution::File("src/code.rs".into())
    );
    let expected = &old.entries["src/code.rs"];
    fs::remove_file(dir.0.join("src/code.rs")).unwrap();
    crate::link_any(Path::new("../../external.txt"), &dir.0.join("src/code.rs")).unwrap();
    assert!(
        discovery
            .open_inventory_file("src/code.rs", expected)
            .is_err()
    );
}

#[cfg(target_os = "linux")]
#[test]
fn filesystem_inventory_preserves_non_utf8_names_as_raw_path_boundaries() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;

    let dir = Dir::new("inventory-raw-path");
    fs::create_dir(dir.0.join("src")).unwrap();
    let raw_name = OsStr::from_bytes(b"\xff.txt");
    fs::write(dir.0.join("src").join(raw_name), b"not a valid graph key").unwrap();
    let inventory = WorkspaceDiscovery::new(&dir.0)
        .filesystem_inventory()
        .unwrap();
    assert_eq!(inventory.non_utf8_names, 1);
    assert_eq!(
        inventory.non_utf8[b"src/\xff.txt".as_slice()].rejection,
        Some(Rejection::InvalidPath)
    );
}

#[test]
fn snapshot_aliases_follow_component_order_and_reject_malformed_targets() {
    use crate::{PathResolution, SnapshotPath, resolve_snapshot_path};

    let resolve = |path| {
        resolve_snapshot_path(path, |path| match path {
            "root" | "root/child" => Some(SnapshotPath::Directory),
            "root/file" => Some(SnapshotPath::File),
            "first" => Some(SnapshotPath::Symlink(b"root/child")),
            "second" => Some(SnapshotPath::Symlink(b"first/../file")),
            "third" => Some(SnapshotPath::Symlink(b"./first/../../first/../file")),
            "not_dir" => Some(SnapshotPath::Symlink(b"root/file/")),
            "malformed" => Some(SnapshotPath::Symlink(b"\xff")),
            "forbidden" => Some(SnapshotPath::Symlink(b".git/config")),
            "root_link" => Some(SnapshotPath::Symlink(b".")),
            _ => None,
        })
    };
    assert_eq!(resolve("second"), PathResolution::File("root/file".into()));
    assert_eq!(resolve("third"), PathResolution::File("root/file".into()));
    assert_eq!(
        resolve("root_link/root/child"),
        PathResolution::Directory("root/child".into())
    );
    assert_eq!(
        resolve("not_dir"),
        PathResolution::NotDirectory("root/file".into())
    );
    assert_eq!(resolve("malformed"), PathResolution::InvalidTarget);
    assert_eq!(resolve("forbidden"), PathResolution::InvalidTarget);
    assert_eq!(resolve("C:\\System"), PathResolution::External);
}

#[test]
fn dirty_git_inventory_respects_index_visibility_and_reads_worktree_bytes() {
    use std::io::Read as _;

    let dir = Dir::new("dirty-worktree-inventory");
    dir.git(&["init", "-q"]);
    dir.write(".gitignore", b"/ignored/\n/node_modules/\n");
    dir.write(".saceignore", b"/node_modules/excluded.ts\n");
    dir.write("ignored/children/a.rs", b"ignored");
    dir.write("node_modules/tracked.ts", b"index version");
    dir.write("node_modules/excluded.ts", b"tracked but graph-excluded");
    dir.write("node_modules/ignored.ts", b"untracked and ignored");
    dir.write("gone.rs", b"delete me");
    dir.git(&[
        "add",
        "-f",
        "--",
        "node_modules/tracked.ts",
        "node_modules/excluded.ts",
        "gone.rs",
    ]);
    dir.write("node_modules/tracked.ts", b"worktree version");
    dir.write("visible.rs", b"untracked but visible");
    fs::remove_file(dir.0.join("gone.rs")).unwrap();

    let workspace = WorkspaceDiscovery::new(&dir.0);
    let inventory = workspace.git_worktree_inventory().unwrap();
    let tracked = &inventory.entries["node_modules/tracked.ts"];
    assert_eq!(tracked.rejection, None);
    assert!(matches!(
        inventory.entries["node_modules/excluded.ts"].rejection,
        Some(Rejection::SaceIgnored(_))
    ));
    assert_eq!(
        inventory.entries["node_modules/ignored.ts"].rejection,
        Some(Rejection::Ignored)
    );
    assert_eq!(
        inventory.entries["gone.rs"].rejection,
        Some(Rejection::Missing)
    );
    assert_eq!(inventory.entries["visible.rs"].rejection, None);
    assert_eq!(
        inventory.entries["ignored"].rejection,
        Some(Rejection::Ignored)
    );
    assert!(!inventory.entries.contains_key("ignored/children/a.rs"));

    let mut stream = workspace
        .open_inventory_file("node_modules/tracked.ts", tracked)
        .unwrap();
    let mut worktree = Vec::new();
    stream.read_to_end(&mut worktree).unwrap();
    stream.verify_unchanged().unwrap();
    assert_eq!(worktree, b"worktree version");
}

#[test]
fn checkout_without_symlink_privilege_keeps_aliases_out_of_source_discovery() {
    use crate::{FilesystemKind, PathResolution};
    use std::process::Stdio;

    let dir = Dir::new("checkout-emulated-symlinks");
    dir.git(&["init", "-q"]);
    dir.git(&["config", "core.symlinks", "false"]);
    let alias = "alias[a].ts";
    let oversized = "oversized.ts";
    for path in [alias, oversized] {
        dir.write(path, b"real.ts");
        dir.git(&["--literal-pathspecs", "add", "--", path]);
        let output = crate::command("git")
            .arg("-C")
            .arg(&dir.0)
            .args(["rev-parse", &format!(":{path}")])
            .stderr(Stdio::null())
            .output()
            .unwrap();
        assert!(output.status.success());
        let oid = std::str::from_utf8(&output.stdout).unwrap().trim();
        dir.git(&[
            "update-index",
            "--cacheinfo",
            &format!("120000,{oid},{path}"),
        ]);
        fs::remove_file(dir.0.join(path)).unwrap();
        dir.git(&["checkout-index", "--", path]);
        assert!(fs::symlink_metadata(dir.0.join(path)).unwrap().is_file());
    }
    dir.write(oversized, &vec![b'a'; 65_537]);
    dir.write("real.ts", b"export const real = 1;");
    dir.write("aliasa.ts", b"export const similarly_named = 1;");

    let workspace = WorkspaceDiscovery::new(&dir.0);
    let listed = workspace.discover().unwrap();
    assert_eq!(listed.paths, ["aliasa.ts", "real.ts"]);
    assert_eq!(listed.rejected[alias], Rejection::Symlink);
    assert_eq!(listed.rejected[oversized], Rejection::Symlink);

    let explicit = workspace
        .try_check(&strings(&[alias, "aliasa.ts"]))
        .unwrap();
    assert_eq!(explicit.paths, ["aliasa.ts"]);
    assert_eq!(explicit.rejected[alias], Rejection::Symlink);
    let uppercase_alias = alias.to_ascii_uppercase();
    if dir.0.join(&uppercase_alias).is_file() {
        let explicit = workspace
            .try_check(std::slice::from_ref(&uppercase_alias))
            .unwrap();
        assert_eq!(explicit.rejected[&uppercase_alias], Rejection::Symlink);
    }
    assert!(
        workspace
            .load_files(&strings(&[alias]))
            .unwrap()
            .files
            .is_empty()
    );

    let inventory = workspace.git_worktree_inventory().unwrap();
    assert_eq!(
        inventory.entries[alias].kind,
        FilesystemKind::Symlink {
            target: b"real.ts".to_vec()
        }
    );
    assert_eq!(
        inventory.resolve(alias),
        PathResolution::File("real.ts".into())
    );
    assert_eq!(inventory.entries[oversized].size, Some(65_537));
    assert_eq!(
        inventory.entries[oversized].rejection,
        Some(Rejection::TooLarge)
    );
    let aliases = inventory.source_aliases();
    assert_eq!(aliases.target(alias), Some(b"real.ts".as_slice()));
    assert_eq!(aliases.target(oversized), Some(b"".as_slice()));

    // In a checkout that supports symlinks these regular files are genuine worktree
    // type changes. The filesystem takes precedence over the old tracked mode.
    dir.git(&["config", "core.symlinks", "true"]);
    let changed = workspace.try_check(&strings(&[alias])).unwrap();
    assert_eq!(changed.paths, [alias]);
}

#[cfg(unix)]
#[test]
fn inventoried_permissions_are_distinguished_from_replaced_files() {
    use crate::InventoryOpenError;
    use std::os::unix::fs::PermissionsExt as _;

    let dir = Dir::new("unreadable-source");
    let file = dir.0.join("unreadable.bin");
    dir.write("unreadable.bin", b"private data");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
    let workspace = WorkspaceDiscovery::new(&dir.0).git(false);
    let inventory = workspace.filesystem_inventory().unwrap();
    let original = &inventory.entries["unreadable.bin"];
    let os_denied = fs::File::open(&file)
        .is_err_and(|error| error.kind() == std::io::ErrorKind::PermissionDenied);
    let result = workspace.open_inventory_file("unreadable.bin", original);
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    if os_denied {
        assert!(matches!(result, Err(InventoryOpenError::Unreadable(_))));
    } else {
        assert!(
            result.is_ok(),
            "a privileged process can read mode-000 files"
        );
    }

    // A file disappearing or becoming readable is a stale snapshot, even when the original
    // capture was unreadable and the new file still has the same length.
    assert!(matches!(
        workspace.open_inventory_file("unreadable.bin", original),
        Err(InventoryOpenError::Changed(_))
    ));
}
