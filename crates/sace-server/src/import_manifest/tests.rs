use super::{IgnoreSuggestion, ImportManifest, setup_suggestions, suggest_rule};
use crate::registry::{RegistryConfig, RepoRegistry};
use sace_engine::{ObjectStore as _, SimClock};
use sace_host::{ScratchDir, command};
use sace_model::Snapshot;
use std::fs;
use std::path::Path;
use std::sync::Arc;

fn fixture_file(root: &Path, rel: &str, contents: &[u8]) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

fn git(root: &Path, args: &[&str]) {
    let output = command("git")
        .args(args)
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn initial_import_manifest_counts_actual_paths_and_survives_registry_restart() {
    let checkout = ScratchDir::new("import-manifest-source").unwrap();
    let root = checkout.path();
    git(root, &["init", "-q"]);
    fixture_file(root, ".gitignore", b"/tmp/\n");
    fixture_file(root, ".saceignore", b"/site/\n");
    fixture_file(root, "site/filtered.ts", b"export const filtered = 1;\n");
    fixture_file(root, "libs/site/kept.ts", b"export const kept = 1;\n");
    fixture_file(root, "src/blob.dat", b"\0\xff");
    fixture_file(
        root,
        "src/unavailable.ts",
        b"export const unavailable = 1;\n",
    );
    let oversized = fs::File::create(root.join("large.txt")).unwrap();
    oversized
        .set_len(sace_adapter_text::TextAdapter::MAX_FILE_BYTES + 1)
        .unwrap();
    drop(oversized);
    git(root, &["add", "--force", "--all"]);
    fs::remove_file(root.join("src/unavailable.ts")).unwrap();
    fixture_file(root, "tmp/ignored.ts", b"export const ignored = 1;\n");
    fixture_file(
        root,
        "node_modules/untracked/index.ts",
        b"export const dep = 1;\n",
    );

    let data = ScratchDir::new("import-manifest-db").unwrap();
    let mut config = RegistryConfig::new(data.path());
    config.default_adapters = vec![
        ("typescript".into(), vec!["builtin".into()]),
        ("text".into(), vec!["builtin:.txt".into()]),
    ];
    let clock = Arc::new(SimClock::new(1_700_000_000_000));
    let registry = RepoRegistry::open(config.clone(), clock.clone()).unwrap();
    let result = registry.import_repo("fixture", root, "test").unwrap();
    let store = sace_store_sqlite::SqliteStore::open(&result.entry.db_path, 1).unwrap();
    let commit = store.get_commit(&result.commit_id).unwrap();
    let (_, policy) = commit
        .message
        .as_deref()
        .unwrap()
        .split_once("\n\nSace-Ignore-Rules-v1: ")
        .unwrap();
    assert_eq!(policy, "2f736974652f0a");
    drop(store);
    let manifest = result.entry.import_manifest.unwrap();
    assert_eq!(manifest.indexed_files, 1);
    assert_eq!(manifest.languages["typescript"].files, 1);
    assert!(manifest.languages["typescript"].symbols > 0);
    assert_eq!(manifest.gitignored.sample_paths, ["tmp/ignored.ts"]);
    assert_eq!(manifest.saceignored.sample_paths, ["site/filtered.ts"]);
    assert_eq!(
        manifest.structural.sample_paths,
        ["node_modules/untracked/index.ts"]
    );
    assert!(
        manifest
            .skipped_tracked
            .sample_paths
            .iter()
            .any(|path| path == "site/filtered.ts")
    );
    assert_eq!(
        manifest.binary_or_non_utf8_tracked.sample_paths,
        ["src/blob.dat"]
    );
    assert_eq!(manifest.over_limit_tracked.sample_paths, ["large.txt"]);
    assert_eq!(
        manifest.filesystem_rejected_tracked.sample_paths,
        ["src/unavailable.ts"]
    );
    assert_eq!(manifest.discovery_error, None);
    drop(registry);

    let reopened = RepoRegistry::open(config, clock).unwrap();
    assert_eq!(
        reopened.get_entry("fixture").unwrap().import_manifest,
        Some(manifest)
    );
}

#[test]
fn setup_suggestions_are_explicit_path_rules_and_skip_existing_exclusions() {
    let checkout = ScratchDir::new("import-manifest-suggestions").unwrap();
    let root = checkout.path();
    git(root, &["init", "-q"]);
    fixture_file(root, "vendor/modules.txt", b"# module example.invalid\n");
    fixture_file(root, "vendor/example.rs", b"pub fn vendor() {}\n");
    fixture_file(root, "src/vendor/example.rs", b"pub fn local() {}\n");
    fixture_file(root, "node_modules/owned.ts", b"export const owned = 1;\n");
    git(root, &["add", "--force", "--all"]);
    assert_eq!(
        setup_suggestions(root).unwrap(),
        vec![
            IgnoreSuggestion {
                pattern: "/vendor/".to_owned(),
                tracked_files: 2,
            },
            IgnoreSuggestion {
                pattern: "/node_modules/".to_owned(),
                tracked_files: 1,
            }
        ]
    );
    fixture_file(root, ".saceignore", b"/vendor/\n/node_modules/\n");
    assert!(setup_suggestions(root).unwrap().is_empty());
    assert_eq!(
        suggest_rule("path [x]/file*.min.js", false, 1)
            .unwrap()
            .pattern,
        r"/path\ \[x\]/file\*.min.js"
    );
    assert!(suggest_rule("invalid\nname", true, 1).is_none());
}

#[test]
fn non_git_imports_report_nested_gitignore_and_root_saceignore() {
    let folder = ScratchDir::new("non-git-manifest").unwrap();
    let root = folder.path();
    fixture_file(root, "sub/.gitignore", b"ignored.ts\n");
    fixture_file(root, "sub/ignored.ts", b"export const ignored = 1;\n");
    fixture_file(root, ".saceignore", b"/site/\n");
    fixture_file(root, "site/filtered.ts", b"export const filtered = 1;\n");
    let manifest = ImportManifest::census(root, &Snapshot::default(), None, |_| None);
    assert!(!manifest.tracked_inventory_available);
    assert_eq!(manifest.gitignored.sample_paths, ["sub/ignored.ts"]);
    assert_eq!(manifest.saceignored.sample_paths, ["site/"]);
    assert_eq!(manifest.discovery_error, None);
}
