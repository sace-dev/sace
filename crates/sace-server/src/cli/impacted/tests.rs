use super::cache::{lock_cache, sweep_scratch_trees, write_atomic};
use super::report::shell_words;
use super::select::{Context, local_crates, program_dirs};
use super::{Conventions, load_suites};
use sace_engine::LanguageAdapter;
use sace_sgp::repo_config::RepoConfig;
use sace_sgp::repo_config::ResolvedSuite;
use sace_sgp::test_runner::TestRunSpec;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

/// A fresh directory under the system temp dir, removed on drop.
struct Temp(PathBuf);

impl Temp {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("sace-impacted-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn write(&self, path: &str, text: &str) {
        let path = self.0.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn repo_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .unwrap()
}

/// Every file Git tracks in this checkout.
fn tracked_files(root: &Path) -> BTreeSet<String> {
    let out = sace_host::command("git")
        .current_dir(root)
        .args(["ls-files", "-z"])
        .output()
        .unwrap();
    assert!(out.status.success());
    String::from_utf8(out.stdout)
        .unwrap()
        .split('\0')
        .filter(|p| !p.is_empty())
        .map(str::to_owned)
        .collect()
}

#[test]
fn the_repos_own_sace_toml_parses_names_real_paths_and_matches_files() {
    let root = repo_root();
    let text = fs::read_to_string(root.join("sace.toml")).unwrap();
    let config = RepoConfig::parse(&text).unwrap();
    let files = tracked_files(root);
    assert_eq!(config.dangling_paths(&files), []);
    assert!(config.tests.contains_key("rust"), "{config:?}");
    for (name, suite) in &config.tests {
        for glob in &suite.matches {
            let pattern = sace_adapter_text::pattern::Pattern::parse(glob).unwrap();
            assert!(
                files.iter().any(|f| pattern.matches(f)),
                "suite `{name}` glob `{glob}` matches no tracked file"
            );
        }
    }
    let suites = load_suites(root, Some("rust")).unwrap();
    assert_eq!(
        suites[0].1.command,
        ["cargo", "nextest", "run", "--workspace"]
    );
    assert_eq!(
        sace_sgp::test_runner::test_runner_kind(&TestRunSpec::new(
            "cargo",
            suites[0].1.command[1..].to_vec(),
            None,
            None
        )),
        Some("nextest")
    );
    assert!(load_suites(root, Some("no-such-suite")).is_err());
}

#[test]
fn suites_are_discovered_without_declared_ones_and_declared_ones_win() {
    let repo = Temp::new("discover");
    repo.write("Cargo.toml", "[package]\nname = \"x\"\n");
    repo.write("go.mod", "module example.com/x\n");
    let names = |only: Option<&str>| -> Vec<String> {
        load_suites(&repo.0, only)
            .unwrap()
            .into_iter()
            .map(|(name, _)| name)
            .collect()
    };
    assert_eq!(names(None), ["rust", "go"]);
    assert_eq!(names(Some("go")), ["go"]);
    assert!(load_suites(&repo.0, Some("vitest")).is_err());

    // A sace.toml without suites still lets detection run; one with suites replaces it.
    repo.write("sace.toml", "[tests]\n");
    assert_eq!(names(None), ["rust", "go"]);
    repo.write(
        "sace.toml",
        "[tests.unit]\ncommand = [\"cargo\", \"test\", \"--lib\"]\n",
    );
    assert_eq!(names(None), ["unit"]);
    assert!(load_suites(&repo.0, Some("rust")).is_err());

    let empty = Temp::new("discover-empty");
    let error = load_suites(&empty.0, None).unwrap_err().to_string();
    assert!(error.contains("no test runner was detected"), "{error}");
}

#[test]
fn the_cache_lock_is_exclusive_and_released_on_drop() {
    let dir = Temp::new("lock");
    let held = lock_cache(&dir.0).unwrap();
    let other = fs::OpenOptions::new()
        .write(true)
        .open(dir.0.join("impact.lock"))
        .unwrap();
    assert!(matches!(
        other.try_lock(),
        Err(fs::TryLockError::WouldBlock)
    ));
    drop(held);
    other.try_lock().unwrap();
}

#[test]
fn stale_scratch_trees_are_swept_and_state_is_replaced_atomically() {
    let dir = Temp::new("sweep");
    dir.write("tree-4242/src/lib.rs", "fn main() {}");
    dir.write("tree-4242.index", "");
    dir.write("impact.json.tmp-4242", "{");
    dir.write("impact.db", "keep");
    dir.write(".gitignore", "*\n");
    sweep_scratch_trees(&dir.0).unwrap();
    let mut left: Vec<String> = fs::read_dir(&dir.0)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    left.sort();
    assert_eq!(left, [".gitignore", "impact.db"]);

    let state = dir.0.join("impact.json");
    write_atomic(&state, b"{\"version\":1}").unwrap();
    write_atomic(&state, b"{\"version\":2}").unwrap();
    assert_eq!(fs::read_to_string(&state).unwrap(), "{\"version\":2}");
    assert_eq!(
        fs::read_dir(&dir.0).unwrap().count(),
        3,
        "no temporary file is left"
    );
}

#[test]
fn a_cargo_suite_is_reached_through_its_workspaces_path_dependencies() {
    let root = super::select::canonical(repo_root());
    let crates = local_crates(&root.join("adapters/rs")).unwrap();
    for reached in ["adapters/rs", "crates/sace-adapter-rs", "crates/sace-model"] {
        assert!(
            crates.contains(&root.join(reached)),
            "{reached}: {crates:?}"
        );
    }
    assert!(
        !crates.contains(&root.join("crates/sace-sgp")),
        "{crates:?}"
    );

    let suite = ResolvedSuite {
        name: "rs-adapter".into(),
        matches: vec!["adapters/rs/**".into()],
        runner: None,
        narrow: None,
        command: ["cargo", "test", "--manifest-path", "Cargo.toml"]
            .map(String::from)
            .to_vec(),
        cwd: Some("adapters/rs".into()),
        env: Vec::new(),
        cacheable: true,
        timeout_secs: None,
    };
    let spec = TestRunSpec::new("cargo", suite.command[1..].to_vec(), None, None);
    let upstream = |changed: &[&str]| {
        let changed: BTreeSet<String> = changed.iter().map(|p| (*p).to_owned()).collect();
        Context {
            root: &root,
            changed: &changed,
            global: None,
            programs: BTreeSet::new(),
            graph: None,
            plan: None,
        }
        .upstream_change(&suite, &spec)
    };
    let reason = upstream(&["docs/x.md", "crates/sace-model/src/lib.rs"]).unwrap();
    assert!(reason.contains("`crates/sace-model`"), "{reason}");
    #[cfg(windows)]
    assert_eq!(
        upstream(&[r"crates\sace-model/src\lib.rs"]).as_deref(),
        Some(reason.as_str()),
    );
    assert_eq!(upstream(&["crates/sace-sgp/src/lib.rs"]), None);
    // Not a Cargo run: path dependencies are not consulted.
    let pytest = TestRunSpec::new("pytest", Vec::new(), None, None);
    let changed = BTreeSet::from(["crates/sace-model/src/lib.rs".to_owned()]);
    let context = Context {
        root: &root,
        changed: &changed,
        global: None,
        programs: BTreeSet::new(),
        graph: None,
        plan: None,
    };
    assert_eq!(context.upstream_change(&suite, &pytest), None);
    // A workspace Cargo cannot read fails closed.
    let broken = ResolvedSuite {
        cwd: Some("no/such/dir".into()),
        ..suite.clone()
    };
    assert!(context.upstream_change(&broken, &spec).is_some());
}

#[test]
fn program_dirs_are_suite_dirs_two_segments_deep() {
    let suite = |cwd: Option<&str>, matches: &[&str]| ResolvedSuite {
        name: "s".into(),
        matches: matches.iter().map(|m| (*m).to_owned()).collect(),
        runner: None,
        narrow: None,
        command: vec!["x".into()],
        cwd: cwd.map(str::to_owned),
        env: Vec::new(),
        cacheable: true,
        timeout_secs: None,
    };
    assert_eq!(
        program_dirs(&suite(
            None,
            &["adapters/py/**", "crates/**/*.rs", "models/**/*.qnt"]
        )),
        ["adapters/py"]
    );
    assert_eq!(
        program_dirs(&suite(Some("adapters/ts/"), &["adapters/ts/src/*.ts"])),
        ["adapters/ts", "adapters/ts/src"]
    );
    assert!(program_dirs(&suite(Some("."), &["*.py"])).is_empty());
}

#[test]
fn shell_words_quote_only_what_needs_it() {
    let spec = TestRunSpec::new(
        "cargo",
        [
            "nextest",
            "run",
            "-p",
            "sace-sgp",
            "-E",
            "test(/^(.*::)?(a|b)$/)",
            "it's",
        ]
        .map(String::from)
        .to_vec(),
        None,
        None,
    );
    assert_eq!(
        shell_words(&spec),
        r"cargo nextest run -p sace-sgp -E 'test(/^(.*::)?(a|b)$/)' 'it'\''s'"
    );
}

#[test]
fn conventions_probe_every_cached_language() {
    let markers = Conventions.test_probe_markers();
    assert!(!markers.is_empty());
    assert!(markers.iter().any(|m| m.contains("test")), "{markers:?}");
}
