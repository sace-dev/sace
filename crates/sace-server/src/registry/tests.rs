#![allow(clippy::wildcard_imports, reason = "unit test suite")]

use super::adapters::*;
use super::import::*;
use super::persistence::*;
use super::promote::create_promote_scratch;
use super::*;
use crate::promote::{self, AdapterSpec, PromotionError, PromotionJournal};
use crate::repo_layout::RepoLayout;
use sace_engine::ObjectStore;
use sace_model::Snapshot;
use sace_sgp::adapter_catalog;
use sace_store_sqlite::SqliteStore;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::events::RepoEvent;
use sace_engine::SimClock;

/// Fresh, empty per-test directory (no wall clock: pid + test name make it unique).
fn test_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir()
        .join("sace-registry-tests")
        .join(format!("{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn registry(dir: &Path, max_open: usize) -> RepoRegistry {
    let mut config = RegistryConfig::new(dir);
    config.max_open_repos = max_open;
    RepoRegistry::open(config, Arc::new(SimClock::new(1_700_000_000_000))).unwrap()
}

fn register(reg: &RepoRegistry, repo_id: &str) {
    reg.register_repo(reg.new_entry(repo_id, None, Vec::new()).unwrap())
        .unwrap();
}

fn assert_no_import_files(path: &Path) {
    let sidecar = sace_store_sqlite::sidecar_path_for(path);
    for base in [path, sidecar.as_path()] {
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let file = PathBuf::from(format!("{}{suffix}", base.display()));
            assert!(!file.exists(), "leftover SQLite file: {file:?}");
        }
    }
}

#[test]
fn registry_failed_import_persist_removes_fresh_db_and_all_sidecars() {
    let dir = test_dir("bulk-persist-failure");
    let registry = registry(&dir, 1);
    let entry = registry.new_entry("bulk", None, Vec::new()).unwrap();
    fs::create_dir(registry.registry_path()).unwrap();
    let snapshot = Snapshot::from_maps(BTreeMap::new(), BTreeMap::new());
    let error = registry
        .finish_import(entry.clone(), "agent", snapshot.clone(), None, None, None)
        .unwrap_err();
    assert!(matches!(error, RegistryError::Io { path, .. } if path == registry.registry_path()));
    assert!(registry.get_entry("bulk").is_none());
    assert_no_import_files(&entry.db_path);

    fs::remove_dir(registry.registry_path()).unwrap();
    registry
        .import_snapshot(entry.clone(), "agent", snapshot.clone())
        .unwrap();
    let store = SqliteStore::open(&entry.db_path, 0).unwrap();
    assert_eq!(store.get_snapshot(&snapshot.snapshot_id).unwrap(), snapshot);
    drop(store);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn registry_restart_recovers_unpublished_import_files() {
    let dir = test_dir("bulk-interrupted-import");
    let initial = registry(&dir, 1);
    let path = initial.db_path_for("interrupted").unwrap();
    let marker = initial.import_lock("interrupted").unwrap().unwrap();
    let mut db = FreshImportDb::reserve(&path, Some(&marker))
        .unwrap()
        .unwrap();
    let sc = sace_store_sqlite::sidecar_path_for(&path);
    for s in ["", "-wal", "-shm", "-journal"] {
        if !s.is_empty() {
            fs::write(format!("{}{s}", path.display()), "x").unwrap();
        }
        fs::write(format!("{}{s}", sc.display()), "x").unwrap();
    }
    assert!(registry(&dir, 1).get_entry("interrupted").is_none() && path.exists());
    (db.marker, db.published) = (None, true);
    drop(db);
    drop((marker, initial));

    let recovered = registry(&dir, 1);
    assert!(recovered.get_entry("interrupted").is_none());
    assert_no_import_files(&path);

    let entry = recovered
        .new_entry("interrupted", None, Vec::new())
        .unwrap();
    let snapshot = Snapshot::from_maps(BTreeMap::new(), BTreeMap::new());
    let imported = recovered.import_snapshot(entry, "agent", snapshot).unwrap();
    // Emulate a crash immediately after publication but before clearing the marker.
    let marker = recovered.import_lock("interrupted").unwrap().unwrap();
    marker.set_len(1).unwrap();
    drop((marker, recovered));

    let recovered = registry(&dir, 1);
    assert!(recovered.get_entry("interrupted").is_some());
    let store = SqliteStore::open(&path, 0).unwrap();
    assert_eq!(store.get_ref("main").unwrap(), imported.commit_id);
    drop(store);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn preexisting_empty_db_stays_on_durable_incremental_path_and_is_never_deleted() {
    let dir = test_dir("preexisting-empty-db");
    let reg = registry(&dir, 1);
    let entry = reg.new_entry("preexisting", None, Vec::new()).unwrap();
    // Pre-create an empty SQLite store before onboarding so `FreshImportDb::reserve` returns
    // `None` (unowned DB).
    let existing = SqliteStore::open(&entry.db_path, 0).unwrap();
    assert!(existing.is_empty_for_initial_import().unwrap());
    drop(existing);

    let snapshot = Snapshot::from_maps(BTreeMap::new(), BTreeMap::new());
    // Persist failure must NOT delete the pre-existing DB or arm the recovery marker.
    fs::create_dir(reg.registry_path()).unwrap();
    let error = reg
        .finish_import(entry.clone(), "agent", snapshot.clone(), None, None, None)
        .unwrap_err();
    assert!(matches!(error, RegistryError::Io { path, .. } if path == reg.registry_path()));
    assert!(
        entry.db_path.exists(),
        "pre-existing DB must not be deleted"
    );
    let marker_path = dir
        .join(INITIAL_IMPORTS_DIR)
        .join(format!("preexisting{INITIAL_IMPORT_SUFFIX}"));
    assert_eq!(fs::metadata(&marker_path).unwrap().len(), 0);

    // Fresh empty pre-existing DB succeeds cleanly through the durable incremental path.
    fs::remove_dir(reg.registry_path()).unwrap();
    let entry2 = reg.new_entry("preexisting2", None, Vec::new()).unwrap();
    let existing2 = SqliteStore::open(&entry2.db_path, 0).unwrap();
    assert!(existing2.is_empty_for_initial_import().unwrap());
    drop(existing2);
    let imported = reg
        .import_snapshot(entry2.clone(), "agent", snapshot.clone())
        .unwrap();
    let store = SqliteStore::open(&entry2.db_path, 0).unwrap();
    assert_eq!(store.get_ref("main").unwrap(), imported.commit_id);
    assert_eq!(store.get_snapshot(&snapshot.snapshot_id).unwrap(), snapshot);
    drop(store);
    fs::remove_dir_all(dir).unwrap();
}

/// #258 / #264: `[adapters.typescript] checker` reaches the built-in TypeScript adapter:
/// `tsc` validates with the project's own `tsc` although a project `tsgo` is installed (and
/// would win under the default `auto`); an unknown value is refused when adapters spawn.
#[cfg(unix)]
#[test]
fn the_typescript_checker_of_sace_toml_selects_the_compiler() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = test_dir("ts-checker");
    let bin = dir.join("node_modules/.bin");
    fs::create_dir_all(&bin).unwrap();
    fs::write(
        dir.join("fixture.ts"),
        "export function checked(): number {\n    return 1;\n}\n",
    )
    .unwrap();
    for (tool, code) in [("tsgo", "9998"), ("tsc", "9999")] {
        let path = bin.join(tool);
        fs::write(
            &path,
            format!("#!/bin/sh\nprobe=$(grep -o '[^\"]*\\.sace-validate\\.probe\\.ts' \"$5\" | head -n 1)\necho \"$probe(1,14): error TS2322: probe\"\necho 'fixture.ts(2,5): error TS{code}: project {tool}'\nexit 2\n"),
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let adapters = vec![("typescript".to_owned(), vec!["builtin".to_owned()])];
    let verdict = |toml: Option<&str>| {
        let config = toml.map(|text| sace_sgp::repo_config::RepoConfig::parse(text).unwrap());
        let adapter =
            spawn_adapters_with_layout(&adapters, Some(&dir), &RepoLayout::new(config)).unwrap();
        let snapshot = adapter
            .import_files(&dir.to_string_lossy(), &["fixture.ts".to_owned()])
            .unwrap();
        let checked = snapshot
            .live_symbols()
            .find(|(_, symbol)| symbol.display_name == "checked")
            .map(|(id, _)| id.clone())
            .unwrap();
        let diagnostics = adapter
            .validate_scoped(&snapshot, &BTreeSet::from([checked]))
            .unwrap_err();
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        diagnostics[0].message.clone()
    };
    assert!(verdict(None).contains("TS9998: project tsgo"));
    let pinned = verdict(Some("[adapters.typescript]\nchecker = \"tsc\"\n"));
    assert!(pinned.contains("TS9999: project tsc"), "{pinned}");
    let array = verdict(Some(
        "[[adapters]]\nlang = \"typescript\"\nchecker = \"tsgo\"\n",
    ));
    assert!(array.contains("TS9998: project tsgo"), "{array}");
    assert_eq!(
        sace_sgp::repo_config::TYPESCRIPT_CHECKERS,
        sace_adapter_ts::Checker::NAMES,
        "sace.toml accepts exactly the adapter's checkers"
    );
    for name in sace_adapter_ts::Checker::NAMES {
        assert_eq!(
            name.parse::<sace_adapter_ts::Checker>().unwrap().as_str(),
            name
        );
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn git_import_uses_configured_merge_base_from_a_feature_checkout() {
    let dir = test_dir("feature-import");
    let repo = dir.join("repo");
    fs::create_dir(&repo).unwrap();
    let git = |args: &[&str]| {
        let output = sace_host::command("git")
            .current_dir(&repo)
            .args(["-c", "user.name=SACE", "-c", "user.email=test@sace.invalid"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    git(&["init", "-qb", "develop"]);
    fs::write(repo.join("base.md"), "# Base\n").unwrap();
    fs::write(
        repo.join("sace.toml"),
        "[bridges.git]\nbranch = \"develop\"\ntracking_ref = \"mirror\"\n",
    )
    .unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "base"]);
    let baseline = git(&["rev-parse", "HEAD"]);
    git(&["switch", "-qc", "feature"]);
    fs::write(repo.join("feature.md"), "# Feature\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "feature"]);

    let reg = registry(&dir.join("store"), 1);
    let imported = reg
        .import_repo_with_adapters(
            "demo",
            &repo,
            "agent",
            vec![
                ("markdown".into(), argv(&[BUILTIN_ADAPTER])),
                ("config".into(), argv(&[BUILTIN_ADAPTER])),
            ],
        )
        .unwrap();
    let store = open_store(&imported.entry, 8).unwrap();
    assert_eq!(
        store.get_git_ref_cursor("mirror").unwrap(),
        Some((baseline, imported.commit_id.clone()))
    );
    let commit = store.get_commit(&imported.commit_id).unwrap();
    let paths = store
        .container_paths_in_snapshot(&commit.snapshot_id)
        .unwrap();
    assert!(paths.contains("base.md"));
    assert!(!paths.contains("feature.md"));
    assert_eq!(git(&["branch", "--show-current"]), "feature");
    drop(store);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn git_import_seeds_tracking_ref_when_default_branch_is_master() {
    let dir = test_dir("master-only-import");
    let repo = dir.join("repo");
    fs::create_dir(&repo).unwrap();
    let git = |args: &[&str]| {
        let output = sace_host::command("git")
            .current_dir(&repo)
            .args(["-c", "user.name=SACE", "-c", "user.email=test@sace.invalid"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    git(&["init", "-qb", "master"]);
    fs::write(repo.join("notes.txt"), "hello\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "seed"]);
    let head = git(&["rev-parse", "HEAD"]);

    let reg = registry(&dir.join("store"), 1);
    let imported = reg
        .import_repo_with_adapters(
            "demo",
            &repo,
            "agent",
            vec![("text".into(), argv(&[BUILTIN_ADAPTER]))],
        )
        .unwrap();
    let store = open_store(&imported.entry, 8).unwrap();
    assert_eq!(store.get_ref("origin-main").unwrap(), imported.commit_id);
    assert_eq!(
        store.get_git_ref_cursor("origin-main").unwrap(),
        Some((head, imported.commit_id))
    );
    drop(store);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn failed_cold_open_can_be_retried() {
    let dir = test_dir("cold-open-retry");
    let reg = registry(&dir, 1);
    register(&reg, "repo");
    let db_path = reg.db_path_for("repo").unwrap();
    fs::create_dir(&db_path).unwrap();
    assert!(matches!(
        reg.open_or_get("repo"),
        Err(RegistryError::Store { .. })
    ));
    assert!(!reg.state().in_flight.contains_key("repo"));
    fs::remove_dir(&db_path).unwrap();
    assert!(reg.open_or_get("repo").is_ok());
}

#[test]
fn aborted_cold_open_releases_followers_and_clears_the_slot() {
    let dir = test_dir("cold-open-unwind");
    let reg = registry(&dir, 1);
    register(&reg, "repo");
    let pending = Arc::new(PendingOpen::new());
    reg.state()
        .in_flight
        .insert("repo".to_string(), Arc::clone(&pending));
    let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _flight = OpenFlight {
            registry: &reg,
            repo_id: "repo",
            pending: &pending,
            outcome: None,
        };
        std::panic::resume_unwind(Box::new("opener panicked"));
    }));
    assert!(unwind.is_err());
    assert!(matches!(
        pending.get(),
        Some(Err(RegistryError::OpenInterrupted(repo))) if repo == "repo"
    ));
    assert!(!reg.state().in_flight.contains_key("repo"));
    assert!(reg.open_or_get("repo").is_ok());
}

fn event(commit_id: &str) -> RepoEvent {
    RepoEvent::commit(commit_id, "agent", Vec::new())
}

/// Names of the `*.tmp` files left in `dir`, sorted.
fn temp_files(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| Path::new(name).extension().is_some_and(|ext| ext == "tmp"))
        .collect();
    names.sort();
    names
}

fn argv(parts: &[&str]) -> Vec<String> {
    parts.iter().map(ToString::to_string).collect()
}

#[test]
fn adapter_specs_parse_builtins_csv_and_json_argv() {
    for language in ["markdown", "css", "html", "config", "sql"] {
        let parsed = parse_adapter_spec(&format!("{language}={BUILTIN_ADAPTER}")).unwrap();
        assert_eq!(
            parsed,
            (language.to_string(), argv(&[BUILTIN_ADAPTER])),
            "{language}"
        );
        assert!(is_builtin_adapter(&parsed.1), "{language}");
    }
    let rust = parse_adapter_spec("rust=sace-rust-adapter").unwrap();
    assert_eq!(rust, ("rust".to_string(), argv(&["sace-rust-adapter"])));
    assert!(!is_builtin_adapter(&rust.1));
    // `builtin` with arguments is a stdio program literally named `builtin`.
    assert!(!is_builtin_adapter(
        &parse_adapter_spec("css=builtin,x").unwrap().1
    ));
    assert_eq!(
        parse_adapter_spec(" typescript = node,adapters/ts/dist/index.js,--stdio ").unwrap(),
        (
            "typescript".to_string(),
            argv(&["node", "adapters/ts/dist/index.js", "--stdio"])
        )
    );
    // JSON argv keeps arguments containing `,` and `=` intact.
    assert_eq!(
        parse_adapter_spec(r#"python=["python3","-m","sace_py","--flags=a,b"]"#).unwrap(),
        (
            "python".to_string(),
            argv(&["python3", "-m", "sace_py", "--flags=a,b"])
        )
    );
    for bad in [
        "",
        "markdown",
        "=builtin",
        "  =node",
        "rust=",
        "rust= ",
        "rust=,arg",
        "go=[]",
        r#"go=[""]"#,
        "go=[not json",
        r#"go=["sace-go",1]"#,
    ] {
        assert!(
            matches!(
                parse_adapter_spec(bad),
                Err(RegistryError::InvalidAdapterSpec { .. })
            ),
            "{bad:?} must be rejected"
        );
    }
}

#[test]
fn adapter_spec_lists_keep_order_and_refuse_duplicate_languages() {
    let parsed =
        parse_adapter_specs(&["markdown=builtin", "rust=sace-rust", "sql=builtin"]).unwrap();
    let languages: Vec<&str> = parsed.iter().map(|(l, _)| l.as_str()).collect();
    assert_eq!(languages, ["markdown", "rust", "sql"]);
    assert_eq!(parse_adapter_specs::<&str>(&[]).unwrap(), Vec::new());
    let err = parse_adapter_specs(&["css=builtin", "css=sace-css"]).unwrap_err();
    assert!(
        matches!(&err, RegistryError::InvalidAdapterSpec { spec, .. } if spec == "css=sace-css"),
        "{err}"
    );
    assert!(err.to_string().contains("routed more than once"), "{err}");
}

#[test]
fn persisted_registry_is_private_atomic_and_round_trips_adapters() {
    let dir = test_dir("adapter-persist");
    let adapters = parse_adapter_specs(&[
        "markdown=builtin",
        r#"go=["sace-go","--stdio"]"#,
        "rust=sace-rust,--x",
    ])
    .unwrap();
    let reg = registry(&dir, 4);
    reg.register_repo(reg.new_entry("svc", None, adapters.clone()).unwrap())
        .unwrap();
    // Live immediately: no restart, no reload needed.
    assert_eq!(reg.get_entry("svc").unwrap().adapters, adapters);
    assert_eq!(temp_files(&dir), Vec::<String>::new(), "no temp file left");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(dir.join(REGISTRY_FILE))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "registry.json must be owner-only");
    }
    let raw: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.join(REGISTRY_FILE)).unwrap()).unwrap();
    assert_eq!(
        raw["repos"][0]["adapters"],
        serde_json::json!([
            ["markdown", ["builtin"]],
            ["go", ["sace-go", "--stdio"]],
            ["rust", ["sace-rust", "--x"]]
        ])
    );
    assert_eq!(
        registry(&dir, 4).get_entry("svc").unwrap().adapters,
        adapters
    );

    // A crashed writer's leftover temp file (same pid + sequence) never blocks a write.
    let stale = dir.join("stale.json.tmp");
    fs::write(&stale, b"torn").unwrap();
    write_synced_private(&stale, b"fresh").unwrap();
    assert_eq!(fs::read(&stale).unwrap(), b"fresh");
    fs::remove_file(&stale).unwrap();
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn registering_merges_out_of_process_registrations_instead_of_clobbering_them() {
    let dir = test_dir("merge-before-persist");
    let server = registry(&dir, 4);
    register(&server, "served");
    // `sace-server repo register` from another process while the server runs.
    let cli = registry(&dir, 4);
    register(&cli, "from-cli");
    // The server's next write (e.g. `POST /v1/repos`) keeps the CLI's repo on disk and live.
    register(&server, "from-rest");
    let ids =
        |reg: &RepoRegistry| -> Vec<String> { reg.list().into_iter().map(|e| e.repo_id).collect() };
    assert_eq!(ids(&server), ["from-cli", "from-rest", "served"]);
    assert_eq!(ids(&registry(&dir, 4)), ["from-cli", "from-rest", "served"]);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn rejects_invalid_repo_ids_without_touching_disk() {
    let dir = test_dir("invalid-ids");
    let reg = registry(&dir.join("data"), 4);
    let long = "a".repeat(MAX_REPO_ID_LEN + 1);
    for bad in [
        "../escape",
        "..",
        ".",
        "",
        ".hidden",
        "a/b",
        "a\\b",
        "/abs",
        "nul\0byte",
        "spa ce",
        "répo",
        long.as_str(),
    ] {
        assert!(
            matches!(validate_repo_id(bad), Err(RegistryError::InvalidRepoId(_))),
            "{bad:?} must be rejected"
        );
        assert!(matches!(
            reg.new_entry(bad, None, Vec::new()),
            Err(RegistryError::InvalidRepoId(_))
        ));
        assert!(matches!(
            reg.open_or_get(bad),
            Err(RegistryError::InvalidRepoId(_))
        ));
        assert!(matches!(
            reg.unregister_repo(bad),
            Err(RegistryError::InvalidRepoId(_))
        ));
    }
    // A hand-built entry smuggling a traversal id (or a foreign db_path) is refused too.
    let smuggled = RepoEntry {
        repo_id: "../escape".to_string(),
        db_path: dir.join("escape.sace.db"),
        repo_root: None,
        auto_sync_secs: None,
        import_manifest: None,
        adapters: Vec::new(),
        pins: BTreeMap::new(),
    };
    assert!(matches!(
        reg.register_repo(smuggled.clone()),
        Err(RegistryError::InvalidRepoId(_))
    ));
    assert!(matches!(
        reg.import_snapshot(smuggled, "agent", Snapshot::default()),
        Err(RegistryError::InvalidRepoId(_))
    ));
    let mut redirected = reg.new_entry("ok", None, Vec::new()).unwrap();
    redirected.db_path = dir.join("elsewhere.sace.db");
    assert!(matches!(
        reg.register_repo(redirected),
        Err(RegistryError::DbPathMismatch { .. })
    ));
    assert!(!dir.join("escape.sace.db").exists());
    assert!(!dir.join("elsewhere.sace.db").exists());
    assert!(reg.list().is_empty());
    for good in ["acme-api_v2.1", "A", "repo..dots", "-dash"] {
        validate_repo_id(good).unwrap();
    }
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn two_repos_use_isolated_databases_and_never_contend() {
    let dir = test_dir("isolation");
    let reg = registry(&dir, 8);
    let alpha = reg
        .import_snapshot(
            reg.new_entry("alpha", None, Vec::new()).unwrap(),
            "agent-a",
            Snapshot::default(),
        )
        .unwrap();
    let beta = reg
        .import_snapshot(
            reg.new_entry("beta", None, Vec::new()).unwrap(),
            "agent-b",
            Snapshot::default(),
        )
        .unwrap();
    assert_ne!(alpha.commit_id, beta.commit_id);
    assert_eq!(alpha.entry.db_path, dir.join("alpha.sace.db"));
    assert_eq!(beta.entry.db_path, dir.join("beta.sace.db"));

    let ha = reg.open_or_get("alpha").unwrap();
    let hb = reg.open_or_get("beta").unwrap();
    assert!(Arc::ptr_eq(&ha, &reg.open_or_get("alpha").unwrap()));
    assert!(!Arc::ptr_eq(ha.store(), hb.store()));
    assert!(!Arc::ptr_eq(ha.tx_store(), hb.tx_store()));
    assert!(!Arc::ptr_eq(ha.compiler_pool(), hb.compiler_pool()));
    assert_eq!(ha.store().get_ref("main").unwrap(), alpha.commit_id);
    assert_eq!(hb.store().get_ref("main").unwrap(), beta.commit_id);
    let (alpha_root, _) = ha.store().head_snapshot("main").unwrap();
    assert_eq!(alpha_root.agent_id, "agent-a");

    // Event buses are per repo.
    assert!(!Arc::ptr_eq(ha.events(), hb.events()));
    assert_eq!(ha.events().publish(event("c1")), 1);
    let (seen_a, _) = ha.events().replay_since(0);
    assert_eq!(seen_a.len(), 1);
    assert_eq!(seen_a[0].repo_id, "alpha");
    assert_eq!(hb.events().head_seq(), 0);
    assert!(hb.events().replay_since(0).0.is_empty());

    // Concurrent writers on the two repos: separate DB files, so no SQLITE_BUSY ever.
    std::thread::scope(|s| {
        for (entry, head) in [
            (&alpha.entry, &alpha.commit_id),
            (&beta.entry, &beta.commit_id),
        ] {
            s.spawn(move || {
                let mut writer = SqliteStore::open(&entry.db_path, 4).unwrap();
                for i in 0..50 {
                    writer
                        .cas_ref(&format!("{}/{i}", entry.repo_id), None, head.clone())
                        .unwrap();
                }
            });
        }
    });
    assert!(ha.store().get_ref("alpha/49").is_ok());
    assert!(hb.store().get_ref("beta/49").is_ok());
    assert!(ha.store().get_ref("beta/0").is_err());
    assert!(hb.store().get_ref("alpha/0").is_err());

    // Re-importing or re-registering an existing repo is refused.
    assert!(matches!(
        reg.import_snapshot(
            reg.new_entry("alpha", None, Vec::new()).unwrap(),
            "x",
            Snapshot::default()
        ),
        Err(RegistryError::AlreadyRegistered(_))
    ));
    drop((ha, hb));
    reg.unregister_repo("alpha").unwrap();
    assert!(matches!(
        reg.import_snapshot(
            reg.new_entry("alpha", None, Vec::new()).unwrap(),
            "x",
            Snapshot::default()
        ),
        Err(RegistryError::AlreadyImported(_))
    ));
    assert!(reg.get_entry("alpha").is_none());
    // Close every store before removing their files (Windows refuses to delete open files).
    drop(reg);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn registry_metadata_survives_restart() {
    let dir = test_dir("persistence");
    let adapters = vec![(
        "typescript".to_string(),
        vec!["node".to_string(), "dist/index.js".to_string()],
    )];
    let expected = {
        let reg = registry(&dir, 4);
        reg.register_repo(
            reg.new_entry("web", Some(dir.join("src/web")), adapters.clone())
                .unwrap(),
        )
        .unwrap();
        register(&reg, "api");
        register(&reg, "gone");
        assert!(matches!(
            reg.register_repo(reg.new_entry("api", None, Vec::new()).unwrap()),
            Err(RegistryError::AlreadyRegistered(_))
        ));
        reg.unregister_repo("gone").unwrap();
        assert!(matches!(
            reg.unregister_repo("gone"),
            Err(RegistryError::NotFound(_))
        ));
        reg.list()
    };
    assert!(dir.join(REGISTRY_FILE).exists());
    assert_eq!(temp_files(&dir), Vec::<String>::new(), "no temp file left");

    let reopened = registry(&dir, 4);
    assert_eq!(reopened.list(), expected);
    let ids: Vec<String> = expected.iter().map(|e| e.repo_id.clone()).collect();
    assert_eq!(ids, ["api", "web"]);
    let web = reopened.get_entry("web").unwrap();
    assert_eq!(web.repo_root, Some(dir.join("src/web")));
    assert_eq!(web.adapters, adapters);
    assert_eq!(web.db_path, dir.join("web.sace.db"));
    reopened.open_or_get("web").unwrap();

    // The ephemeral registry never writes metadata.
    let ephemeral = RepoRegistry::default();
    register(&ephemeral, "scratch");
    let scratch = ephemeral.open_or_get("scratch").unwrap();
    assert!(scratch.entry().db_path.exists());
    assert!(!ephemeral.registry_path().exists());
    let ephemeral_dir = ephemeral.config().data_dir.clone();
    drop((scratch, ephemeral));
    fs::remove_dir_all(ephemeral_dir).unwrap();

    // Corrupt or tampered metadata fails loudly instead of silently dropping repos.
    fs::write(dir.join(REGISTRY_FILE), b"{not json").unwrap();
    assert!(matches!(
        RepoRegistry::open(RegistryConfig::new(&dir), Arc::new(SimClock::new(0))),
        Err(RegistryError::Metadata { .. })
    ));
    fs::write(
        dir.join(REGISTRY_FILE),
        br#"{"version":1,"repos":[{"repo_id":"../escape"}]}"#,
    )
    .unwrap();
    assert!(matches!(
        RepoRegistry::open(RegistryConfig::new(&dir), Arc::new(SimClock::new(0))),
        Err(RegistryError::Metadata { .. })
    ));
    drop(reopened);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn bounded_lru_evicts_only_idle_handles() {
    let dir = test_dir("lru");
    let reg = registry(&dir, 2);
    for id in ["r1", "r2"] {
        register(&reg, id);
    }
    reg.import_snapshot(
        reg.new_entry("r3", None, Vec::new()).unwrap(),
        "agent",
        Snapshot::default(),
    )
    .unwrap();
    assert!(reg.open_repo_ids().is_empty());
    drop(reg.open_or_get("r1").unwrap());
    let r2 = reg.open_or_get("r2").unwrap();
    assert_eq!(r2.events().publish(event("c1")), 1);
    drop(r2);
    drop(reg.open_or_get("r1").unwrap()); // r2 is now least recently used
    drop(reg.open_or_get("r3").unwrap());
    assert_eq!(reg.open_repo_ids(), ["r1", "r3"]);

    // r1 held by a caller, r3 has an open durable tx: neither may be evicted.
    let held = reg.open_or_get("r1").unwrap();
    let r3 = reg.open_or_get("r3").unwrap();
    let (_, base) = r3.store().head_snapshot("main").unwrap();
    let durable = r3
        .tx_store()
        .begin_tx_default("agent", &base.snapshot_id)
        .unwrap();
    drop(r3);
    assert!(matches!(
        reg.open_or_get("r2"),
        Err(RegistryError::Saturated { max_open: 2 })
    ));
    assert!(matches!(
        reg.unregister_repo("r3"),
        Err(RegistryError::Busy(_))
    ));
    assert!(matches!(
        reg.unregister_repo("r1"),
        Err(RegistryError::Busy(_))
    ));
    assert_eq!(reg.open_repo_ids(), ["r1", "r3"]);

    // An in-flight (request-scoped) tx also pins the handle.
    let r3 = reg.open_or_get("r3").unwrap();
    r3.tx_store().abort_tx(&durable.tx_id, "agent").unwrap();
    r3.tx_opened();
    drop(r3);
    assert!(matches!(
        reg.open_or_get("r2"),
        Err(RegistryError::Saturated { max_open: 2 })
    ));

    // Once r3's txs close it becomes the only idle victim.
    let r3 = reg.open_or_get("r3").unwrap();
    r3.tx_closed();
    r3.tx_closed(); // saturates at zero
    assert_eq!(r3.active_txs(), 0);
    drop(r3);
    let r2 = reg.open_or_get("r2").unwrap();
    assert_eq!(reg.open_repo_ids(), ["r1", "r2"]);
    assert_eq!(r2.repo_id(), "r2");
    // r2's event bus outlived its evicted handle: seq numbering continues.
    assert_eq!(r2.events().head_seq(), 1);
    assert_eq!(r2.events().publish(event("c2")), 2);
    assert!(Arc::ptr_eq(&held, &reg.open_or_get("r1").unwrap()));
    assert!(matches!(
        reg.open_or_get("missing"),
        Err(RegistryError::NotFound(_))
    ));
    drop((held, r2, reg));
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn live_reload_picks_up_out_of_process_registrations_without_wiping_state() {
    let dir = test_dir("reload");
    let hub = Arc::new(EventHub::new());
    let server = RepoRegistry::open_with_events(
        RegistryConfig::new(&dir),
        Arc::new(SimClock::new(0)),
        Arc::clone(&hub),
    )
    .unwrap();
    assert!(Arc::ptr_eq(server.event_hub(), &hub));
    register(&server, "live");
    let live = server.open_or_get("live").unwrap();
    assert!(
        Arc::ptr_eq(live.events(), &hub.bus("live")),
        "one shared hub"
    );
    drop(live);
    // Our own persist is not an external change.
    assert_eq!(server.reload_if_changed().unwrap(), None);

    // `sace-server repo register` from another process (a second registry on the dir).
    let cli = registry(&dir, 4);
    register(&cli, "fresh");
    // A repo-not-found miss reloads on demand: served on its very first request.
    let fresh = server.open_or_get("fresh").unwrap();
    assert_eq!(fresh.repo_id(), "fresh");
    drop(fresh);
    assert_eq!(server.reload_if_changed().unwrap(), None, "already applied");

    // Unregistered on disk while busy: deferred, never yanked from under its users.
    let busy = server.open_or_get("live").unwrap();
    cli.unregister_repo("live").unwrap();
    let report = server.reload_if_changed().unwrap().unwrap();
    assert_eq!(report.deferred, ["live"]);
    assert!(report.removed.is_empty());
    assert!(server.get_entry("live").is_some());
    drop(busy);
    let report = server.reload_from_disk().unwrap();
    assert_eq!(
        (report.removed.clone(), report.repo_count),
        (vec!["live".to_string()], 1)
    );
    assert!(server.open_repo_ids().iter().all(|id| id != "live"));

    // Corrupt metadata first seen by a repo miss is rejected AND recorded; the live
    // registry is kept.
    fs::write(dir.join(REGISTRY_FILE), b"{torn").unwrap();
    assert!(matches!(
        server.open_or_get("nope"),
        Err(RegistryError::NotFound(_))
    ));
    assert!(
        server.last_reload_error().is_some(),
        "miss-path rejection recorded"
    );
    assert_eq!(server.reload_if_changed().unwrap(), None, "logged once");
    fs::write(dir.join(REGISTRY_FILE), b"{torn again").unwrap();
    assert!(matches!(
        server.reload_if_changed(),
        Err(RegistryError::Metadata { .. })
    ));
    assert_eq!(server.list().len(), 1);
    assert!(server.open_or_get("fresh").is_ok());
    // The ephemeral registry never reloads.
    assert_eq!(RepoRegistry::new().reload_if_changed().unwrap(), None);
    drop((server, cli));
    fs::remove_dir_all(&dir).unwrap();
}

/// `(language, [python, passthrough_adapter.py, --language, language, (--mangle)])`.
fn passthrough(language: &str, mangle: bool) -> AdapterSpec {
    let script =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/passthrough_adapter.py");
    let python = sace_host::resolve_python(None)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let mut argv = vec![
        python,
        script.display().to_string(),
        "--language".to_string(),
        language.to_string(),
    ];
    if mangle {
        argv.push("--mangle".to_string());
    }
    (language.to_string(), argv)
}

/// A registry whose repo `live` tracks `db/schema.sql` + `notes.txt` as opaque `text`.
fn day0_repo(dir: &Path) -> RepoRegistry {
    let mut config = RegistryConfig::new(dir);
    config.compiler.max_workers = 1;
    let reg = RepoRegistry::open(config, Arc::new(SimClock::new(1_700_000_000_000))).unwrap();
    let files = vec![
        (
            "db/schema.sql".to_string(),
            promote::tests::SCHEMA.to_string(),
        ),
        ("notes.txt".to_string(), "keep me\n".to_string()),
    ];
    reg.import_snapshot(
        reg.new_entry("live", None, vec![passthrough("text", false)])
            .unwrap(),
        "seed",
        promote::tests::opaque_snapshot("text", &files),
    )
    .unwrap();
    reg
}

fn add(
    reg: &RepoRegistry,
    repo: &str,
    specs: &[&str],
) -> Result<AddAdaptersOutcome, PromotionError> {
    reg.add_adapters(
        repo,
        AddAdaptersRequest {
            adapters: promote::parse_adapter_specs(specs)?,
            promote: true,
            agent_id: "promoter".into(),
        },
    )
}

fn spec_string((language, argv): &AdapterSpec) -> String {
    format!("{language}={}", serde_json::to_string(argv).unwrap())
}

#[test]
fn add_adapters_fails_closed_then_promotes_live_and_persists() {
    let dir = test_dir("add-adapters");
    let reg = day0_repo(&dir);
    let handle = reg.open_or_get("live").unwrap();
    let base = handle.store().get_ref("main").unwrap();
    let registry_before = fs::read(reg.registry_path()).unwrap();
    let journal = promote::journal_path(&dir, "live");

    assert!(matches!(
        add(&reg, "nope", &["sql=builtin"]),
        Err(PromotionError::RepoNotFound(_))
    ));
    let err = add(&reg, "live", &[&spec_string(&passthrough("text", false))]).unwrap_err();
    assert_eq!(err.http_status(), 409, "{err}");
    let err = add(&reg, "live", &["go=/nonexistent/sace-adapter-go"]).unwrap_err();
    let PromotionError::Failed { path, .. } = &err else {
        panic!("{err}")
    };
    assert_eq!(path, "adapter:go");
    let err = add(&reg, "live", &[&spec_string(&passthrough("sql", true))]).unwrap_err();
    let PromotionError::Failed { path, reason } = &err else {
        panic!("{err}")
    };
    assert_eq!(path, "db/schema.sql");
    assert!(reason.contains("byte-exact"), "{reason}");
    {
        let _busy = reg.reserve_promotion("live").unwrap();
        assert!(matches!(
            add(&reg, "live", &["sql=builtin"]),
            Err(PromotionError::InProgress(_))
        ));
    }
    // Every refusal left main, registry.json, the live router and the journal untouched.
    assert_eq!(handle.store().get_ref("main").unwrap(), base);
    assert_eq!(fs::read(reg.registry_path()).unwrap(), registry_before);
    assert_eq!(handle.adapter_specs(), vec![passthrough("text", false)]);
    assert_eq!(handle.adapter().language_for_path("db/schema.sql"), None);
    assert!(!journal.exists());

    let outcome = add(&reg, "live", &["sql=builtin"]).unwrap();
    assert_eq!(outcome.promoted_containers.len(), 1);
    assert_eq!(outcome.promoted_containers[0].path, "db/schema.sql");
    assert!(outcome.symbols_created >= 2);
    let commit_id = outcome.commit_id.clone().unwrap();
    assert_eq!(handle.store().get_ref("main").unwrap(), commit_id);
    // Hot-swapped in place: the SAME handle now routes `.sql` to the new adapter.
    assert!(Arc::ptr_eq(&handle, &reg.open_or_get("live").unwrap()));
    assert_eq!(
        handle
            .adapter()
            .language_for_path("db/schema.sql")
            .as_deref(),
        Some("sql")
    );
    assert_eq!(handle.entry().adapters, outcome.adapters);
    let (_, snap) = {
        let c = handle.store().get_commit(&commit_id).unwrap();
        let s = handle.store().get_snapshot(&c.snapshot_id).unwrap();
        (c, s)
    };
    let ctr = snap
        .containers
        .values()
        .find(|c| c.path_meta == "db/schema.sql")
        .unwrap();
    assert_eq!(ctr.language, "sql");
    let bytes = handle
        .adapter()
        .project_container(&snap, &ctr.container_id)
        .unwrap();
    assert_eq!(bytes.files["db/schema.sql"], promote::tests::SCHEMA);
    assert!(!journal.exists());
    assert!(
        handle.events().head_seq() >= 1,
        "promotion commit published"
    );
    // A second promotion of the same language is a 409; reopening keeps the adapter set.
    assert_eq!(
        add(&reg, "live", &["sql=builtin"])
            .unwrap_err()
            .http_status(),
        409
    );
    drop(handle);
    drop(reg);
    let reopened = day0_reopen(&dir);
    assert_eq!(
        reopened.get_entry("live").unwrap().adapters,
        outcome.adapters
    );
    drop(reopened);
    fs::remove_dir_all(&dir).unwrap();
}

fn day0_reopen(dir: &Path) -> RepoRegistry {
    let mut config = RegistryConfig::new(dir);
    config.compiler.max_workers = 1;
    RepoRegistry::open(config, Arc::new(SimClock::new(0))).unwrap()
}

#[test]
fn crash_between_commit_and_registry_rolls_forward_or_discards() {
    let dir = test_dir("promotion-crash");
    let reg = day0_repo(&dir);
    let entry = reg.get_entry("live").unwrap();
    let journal_path = promote::journal_path(&dir, "live");
    let mut combined = entry.adapters.clone();
    combined.push(("sql".to_string(), vec!["builtin".to_string()]));
    // Land the promotion commit + journal, then "crash" before registry.json is updated.
    {
        let mut store = open_store(&entry, 4).unwrap();
        let commit = store.get_commit(&store.get_ref("main").unwrap()).unwrap();
        let snap = store.get_snapshot(&commit.snapshot_id).unwrap();
        let (routers, _) =
            spawn_live_routers(&combined, None, None, 1, &RepoLayout::default()).unwrap();
        let added = spawn_adapters_checked(&combined[1..], None, true).unwrap();
        let scratch = create_promote_scratch("live").unwrap();
        let plan = promote::plan_promotion(
            (commit, snap),
            routers.guard.as_ref(),
            added.as_ref(),
            &BTreeSet::from(["sql".to_string()]),
            scratch.path(),
        )
        .unwrap();
        promote::commit_promotion(&mut store, &plan, "p", "m", None, &mut |c| {
            let j = PromotionJournal {
                version: promote::JOURNAL_FORMAT_VERSION,
                repo_id: "live".into(),
                adapters: combined.clone(),
                commit_id: c.commit_id.clone(),
                seq: c.seq,
                pins: BTreeMap::new(),
            };
            write_atomic(&journal_path, &serde_json::to_vec(&j).unwrap())
                .map_err(|e| PromotionError::Registry(e.to_string()))
        })
        .unwrap();
    }
    assert_eq!(reg.get_entry("live").unwrap().adapters, entry.adapters);
    drop(reg);
    // Restart: the landed commit is rolled forward into registry.json.
    let reg = day0_reopen(&dir);
    assert_eq!(reg.get_entry("live").unwrap().adapters, combined);
    assert!(!journal_path.exists());
    drop(reg);

    // A journal whose commit never landed is discarded: the adapter set stays.
    let ghost = PromotionJournal {
        version: promote::JOURNAL_FORMAT_VERSION,
        repo_id: "live".into(),
        adapters: vec![passthrough("text", false)],
        commit_id: "never-landed".into(),
        seq: 99,
        pins: BTreeMap::new(),
    };
    write_atomic(&journal_path, &serde_json::to_vec(&ghost).unwrap()).unwrap();
    let reg = day0_reopen(&dir);
    assert_eq!(reg.get_entry("live").unwrap().adapters, combined);
    assert!(!journal_path.exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(reg.registry_path())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "registry.json is owner-only");
    }
    drop(reg);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn out_of_process_add_adapter_hot_swaps_the_open_handle_on_reload() {
    let dir = test_dir("promotion-reload");
    let server = day0_repo(&dir);
    let live = server.open_or_get("live").unwrap();
    assert_eq!(live.adapter().language_for_path("db/schema.sql"), None);
    // `sace-server repo add-adapter` in another process (a second registry on the dir).
    let cli = day0_reopen(&dir);
    let outcome = add(&cli, "live", &["sql=builtin"]).unwrap();
    drop(cli);
    let report = server.reload_if_changed().unwrap().unwrap();
    assert_eq!(report.changed, ["live"]);
    assert_eq!(live.adapter_specs(), outcome.adapters);
    assert_eq!(
        live.adapter().language_for_path("db/schema.sql").as_deref(),
        Some("sql")
    );
    assert_eq!(
        live.store().get_ref("main").unwrap(),
        outcome.commit_id.unwrap()
    );
    drop((live, server));
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn reaper_snapshot_does_not_touch_lru_order() {
    let dir = test_dir("snapshot-lru");
    let reg = registry(&dir, 2);
    for id in ["a", "b", "c"] {
        register(&reg, id);
    }
    drop(reg.open_or_get("a").unwrap());
    drop(reg.open_or_get("b").unwrap()); // `a` is now least recently used
    // A background pass over every open handle must not make `a` look fresh.
    let snapshot = reg.open_repo_handles_snapshot();
    assert_eq!(snapshot.len(), 2);
    drop(snapshot);
    drop(reg.open_or_get("c").unwrap());
    assert_eq!(reg.open_repo_ids(), ["b", "c"], "`a` stayed the LRU victim");
    drop(reg);
    fs::remove_dir_all(&dir).unwrap();
}

/// `lang=program[,arg...]` split exactly as the `--adapter` CLI flag splits it.
fn adapters(raw: &[&str]) -> Vec<(String, Vec<String>)> {
    raw.iter()
        .map(|r| {
            let (lang, cmd) = r.split_once('=').unwrap();
            (
                lang.to_string(),
                cmd.split(',').map(str::to_string).collect(),
            )
        })
        .collect()
}

#[test]
fn text_builtin_is_a_fallback_and_its_absence_fails_closed() {
    let router = spawn_adapters(
        &adapters(&[
            "text=builtin:.toml,.sql,.lean",
            "config=builtin",
            "sql=builtin",
        ]),
        None,
    )
    .unwrap();
    assert_eq!(
        router.language_for_path("Cargo.toml").as_deref(),
        Some("config")
    );
    assert_eq!(router.language_for_path("db/1.sql").as_deref(), Some("sql"));
    assert_eq!(
        router.language_for_path("proofs/A.lean").as_deref(),
        Some("text")
    );
    assert_eq!(
        router.language_for_path("flake.nix"),
        None,
        "not in the list"
    );

    let without = spawn_adapters(&adapters(&["config=builtin"]), None).unwrap();
    for path in ["proofs/A.lean", "notes.txt", "flake.nix"] {
        assert_eq!(without.language_for_path(path), None, "{path}");
    }
    assert!(without.parse_symbol_in_language("text", "x\n").is_err());

    for bad in [
        &["text=builtin:"][..],
        &["text=builtin,.lean"][..],
        &["css=builtin:.scss"][..],
    ] {
        assert!(spawn_adapters(&adapters(bad), None).is_err(), "{bad:?}");
    }
}

#[test]
fn text_fallback_and_markdown_overlay_import_disjoint_files() {
    let dir = test_dir("text-fallback-import");
    fs::create_dir_all(dir.join("proofs")).unwrap();
    fs::write(dir.join("README.md"), "# Title\n\nBody.\n").unwrap();
    fs::write(dir.join("proofs/A.lean"), "theorem a : True := trivial\n").unwrap();
    fs::write(dir.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
    fs::write(dir.join("notes.txt"), "plain\n").unwrap();
    // The text route also selects `.md`: the overlay keeps README.md, no duplicate path.
    let router = spawn_adapters(
        &adapters(&["markdown=builtin", "text=builtin:+.md,.lean,.toml"]),
        Some(&dir),
    )
    .unwrap();
    let snap = router.import_repo(&dir.to_string_lossy()).unwrap();
    let owners: BTreeMap<&str, &str> = snap
        .containers
        .values()
        .map(|c| (c.path_meta.as_str(), c.language.as_str()))
        .collect();
    assert_eq!(
        owners,
        BTreeMap::from([
            ("Cargo.toml", "text"),
            ("README.md", "markdown"),
            ("notes.txt", "text"),
            ("proofs/A.lean", "text"),
        ])
    );
    drop(router);
    fs::remove_dir_all(&dir).unwrap();
}

#[cfg(test)]
mod sfc_registry_tests {
    use super::{register_sfc, spawn_adapters};
    use sace_engine::RouterAdapter;

    #[test]
    fn builtin_sfc_claims_all_three_framework_extensions() {
        let adapter = spawn_adapters(&[("sfc".into(), vec!["builtin".into()])], None)
            .expect("SFC is a built-in adapter");
        for (path, language) in [
            ("App.vue", "vue"),
            ("App.svelte", "svelte"),
            ("App.astro", "astro"),
        ] {
            assert_eq!(adapter.language_for_path(path).as_deref(), Some(language));
        }
    }

    #[test]
    fn explicit_dialect_route_wins_over_sfc_builtin() {
        let mut router =
            RouterAdapter::new().with("vue", Box::new(sace_adapter_html::HtmlAdapter::new()));
        let configured = [("vue".into(), vec!["external-vue-adapter".into()])];
        register_sfc(&mut router, &configured, None);
        assert_eq!(
            router
                .adapter_for("vue")
                .map(sace_engine::LanguageAdapter::language),
            Some("html")
        );
        assert_eq!(
            router
                .adapter_for("svelte")
                .map(sace_engine::LanguageAdapter::language),
            Some("svelte"),
        );
    }
}

#[test]
fn typescript_builtin_routes_ts_and_js_in_process_and_keeps_explicit_stdio() {
    let builtin = parse_adapter_specs(&["typescript=builtin"]).unwrap();
    let native = spawn_adapters_checked(&builtin, None, true).unwrap();
    for path in [
        "src/index.ts",
        "src/app.tsx",
        "src/script.mjs",
        "src/helper.cjs",
    ] {
        assert_eq!(
            native.language_for_path(path).as_deref(),
            Some("typescript")
        );
    }
    assert!(
        native
            .validation_auxiliary_files()
            .iter()
            .any(|file| file == "tsconfig.*.json")
    );
    let missing =
        parse_adapter_specs(&["typescript=sace-test-missing-typescript-stdio-command"]).unwrap();
    let error = spawn_adapters_checked(&missing, None, true).err().unwrap();
    assert!(error.to_string().contains("failed to spawn"));
}

#[cfg(test)]
mod python_route_tests {
    use super::{RegistryError, parse_adapter_specs, probe_adapters};

    #[test]
    fn python_builtin_routes_in_process() -> Result<(), RegistryError> {
        let adapters = parse_adapter_specs(&["python=builtin"])?;
        probe_adapters(&adapters, None)
    }

    #[test]
    fn explicit_python_stdio_command_takes_precedence() -> Result<(), RegistryError> {
        let adapters = parse_adapter_specs(&["python=sace-test-nonexistent-python-sidecar"])?;
        let result = probe_adapters(&adapters, None);
        assert!(
            matches!(result, Err(RegistryError::Adapter(message)) if message.contains("failed to spawn"))
        );
        Ok(())
    }
}

/// #248 / #200: detection, `<lang>=builtin` validation (registration and live promotion) and
/// registry wiring all read the ONE `sace_sgp::adapter_catalog`, so they cannot drift.
#[cfg(test)]
mod catalog_consistency_tests {
    use super::{
        BUILTIN_ADAPTER, RegistryError, adapter_catalog, parse_adapter_spec, spawn_adapters,
        spawn_live_routers,
    };
    use crate::repo_layout::RepoLayout;
    use sace_engine::{LanguageAdapter, SoundnessMode};
    use std::collections::BTreeSet;

    #[test]
    fn catalog_languages_and_detection_extensions_are_unique() {
        let mut languages = BTreeSet::new();
        let mut extensions = BTreeSet::new();
        for spec in adapter_catalog::CATALOG {
            assert!(languages.insert(spec.language), "{} twice", spec.language);
            for ext in spec.extensions {
                assert!(extensions.insert(*ext), "extension `{ext}` claimed twice");
                assert!(!ext.starts_with('.'), "{ext}");
            }
            match spec.detection {
                adapter_catalog::Detection::Always => {
                    assert!(spec.builtin.is_some(), "{}", spec.language);
                }
                adapter_catalog::Detection::OnExtensions => {
                    assert!(!spec.extensions.is_empty(), "{}", spec.language);
                    assert!(
                        spec.builtin.is_some() || spec.sidecar.is_some(),
                        "{} is detected but has nothing to register",
                        spec.language
                    );
                }
                adapter_catalog::Detection::Explicit => {
                    assert!(spec.extensions.is_empty(), "{}", spec.language);
                }
            }
        }
    }

    #[test]
    fn every_catalog_builtin_is_accepted_by_promotion_and_spawned_by_the_registry() {
        let builtins: Vec<&str> = adapter_catalog::builtin_languages().collect();
        assert_eq!(
            builtins.iter().copied().collect::<BTreeSet<_>>(),
            BTreeSet::from([
                "markdown",
                "css",
                "html",
                "config",
                "sql",
                "hcl",
                "sfc",
                "python",
                "typescript",
                "rust",
            ]),
        );
        for language in builtins {
            let raw = format!("{language}={BUILTIN_ADAPTER}");
            let registered = parse_adapter_spec(&raw).unwrap();
            let promoted = crate::promote::parse_adapter_spec(&raw).unwrap();
            assert_eq!(registered, promoted, "{language}");
            assert!(
                spawn_adapters(&[promoted], None).is_ok(),
                "registry cannot wire catalog builtin `{language}`"
            );
        }
    }

    #[test]
    fn non_builtin_languages_are_refused_with_the_catalog_list() {
        let supported = adapter_catalog::builtin_languages_list();
        for language in ["lean", "quint", "go", "lua"] {
            let raw = format!("{language}={BUILTIN_ADAPTER}");
            let err = crate::promote::parse_adapter_spec(&raw).unwrap_err();
            assert!(err.to_string().contains(&supported), "{err}");
            let spec = (language.to_owned(), vec![BUILTIN_ADAPTER.to_owned()]);
            match spawn_adapters(&[spec], None).err() {
                Some(RegistryError::Adapter(message)) => {
                    assert!(message.contains(&supported), "{message}");
                }
                other => panic!("`{language}=builtin` must be refused, got {other:?}"),
            }
        }
    }

    /// Lightweight (shared) sidecars and their soundness come from the catalog: a shared
    /// language keeps ONE process for guard + fast lane + workers' slots, an unshared one gets
    /// a process per slot.
    #[test]
    fn sidecar_sharing_and_soundness_follow_the_catalog() {
        let missing = "sace-test-nonexistent-sidecar".to_owned();
        let specs: Vec<(String, Vec<String>)> = ["php", "rust", "go", "lean"]
            .iter()
            .map(|language| ((*language).to_owned(), vec![missing.clone()]))
            .collect();
        let (_routers, workers) =
            spawn_live_routers(&specs, None, None, 3, &RepoLayout::default()).unwrap();
        for (language, slots) in &workers {
            let expected = if adapter_catalog::shared_across_workers(language) {
                2 // guard + fast lane; workers reuse the guard
            } else {
                5 // guard + fast lane + 3 workers
            };
            assert_eq!(slots.len(), expected, "{language}");
            for slot in slots {
                assert_eq!(
                    slot.soundness_mode(),
                    adapter_catalog::soundness(language),
                    "{language}"
                );
            }
        }
        assert_eq!(
            adapter_catalog::soundness("php"),
            SoundnessMode::DynamicPartial
        );
        assert_eq!(
            adapter_catalog::soundness("rust"),
            SoundnessMode::StaticSound
        );
        assert_eq!(
            adapter_catalog::soundness("unknown-lang"),
            SoundnessMode::StaticSound
        );
        assert!(adapter_catalog::auxiliary_files("rust").contains(&"Cargo.toml"));
        assert!(adapter_catalog::auxiliary_files("go").is_empty());
    }
}
