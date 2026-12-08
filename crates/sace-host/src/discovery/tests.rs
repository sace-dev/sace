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
    let rules = RootGitignore {
        rules: vec![("tmp".into(), false, true), ("a/b.txt".into(), true, false)],
    };
    assert!(rules.ignores_path("x/tmp/y.txt"));
    assert!(!rules.ignores_path("x/tmp"));
    assert!(rules.ignored("a/b.txt", false));
    // The patterns the Markdown adapter's matcher was tested with (moved here with it).
    let file = |pattern: &str, path: &str| {
        let rules = RootGitignore {
            rules: vec![(pattern.into(), pattern.contains('/'), false)],
        };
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
