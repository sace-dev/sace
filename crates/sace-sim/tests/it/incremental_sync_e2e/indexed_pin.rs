use super::{fs, git, git_output};
use sace_adapter_md::{MarkdownAdapter, MarkdownOverlay};
use sace_adapter_ts::TsAdapter;
use sace_engine::{LanguageAdapter, ObjectStore};
use sace_git::pr::GitTarget;
use sace_git::sync_from_git;
use sace_host::ScratchDir;
use sace_store_sqlite::SqliteStore;
use std::path::Path;

fn fresh_git_import(
    repo: &Path,
    revision: &str,
    adapter: &dyn LanguageAdapter,
) -> sace_model::Snapshot {
    sace_git::pr::with_import_baseline(repo, &GitTarget::default(), |root, pinned| {
        assert_eq!(pinned, Some(revision));
        adapter.import_repo(&root.to_string_lossy()).unwrap()
    })
    .unwrap()
}

fn init_repo(repo: &Path) {
    fs::create_dir(repo).unwrap();
    git(repo, &["init", "-q", "-b", "main", "--template="]);
    git(repo, &["config", "user.name", "SACE Test"]);
    git(repo, &["config", "user.email", "sace-test@localhost"]);
    git(repo, &["config", "commit.gpgsign", "false"]);
}

fn commit(repo: &Path, message: &str) -> String {
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", message]);
    git_output(repo, &["rev-parse", "HEAD"])
}

fn seed(store: &mut SqliteStore, repo: &Path, adapter: &dyn LanguageAdapter, git: &str) {
    let snapshot = adapter.import_repo(&repo.to_string_lossy()).unwrap();
    let commit = store.ensure_root(snapshot, "main").unwrap();
    store
        .record_git_checkout_provenance(&commit, git, "")
        .unwrap();
    store.record_git_sha(git, &commit).unwrap();
    store.record_git_ref_cursor("main", git, &commit).unwrap();
}

#[test]
fn indexed_sync_reads_the_pinned_git_file_when_the_checkout_looks_clean() {
    use std::time::{Duration, UNIX_EPOCH};

    let scratch = ScratchDir::new("git-sync-pinned-checkout").unwrap();
    let repo = scratch.path().join("repo");
    init_repo(&repo);
    git(&repo, &["config", "core.trustctime", "false"]);
    git(&repo, &["config", "core.checkStat", "minimal"]);
    let adapter = TsAdapter::default();
    let file = repo.join("provider.ts");
    let set_mtime = |seconds| {
        fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(seconds))
            .unwrap();
    };
    fs::write(&file, "export function base() { return 1; }\n").unwrap();
    let base = commit(&repo, "base");
    let mut store = SqliteStore::open_in_memory(4).unwrap();
    seed(&mut store, &repo, &adapter, &base);

    fs::write(&file, "export function good() { return 2; }\n").unwrap();
    set_mtime(1_600_000_000);
    let target = commit(&repo, "target");
    fs::write(&file, "export function evil() { return 3; }\n").unwrap();
    set_mtime(1_600_000_000);
    assert!(git_output(&repo, &["diff", "HEAD", "--", "."]).is_empty());

    let landed = sync_from_git(
        &mut store,
        &adapter,
        &repo,
        &base,
        Some(&target),
        "main",
        None,
    )
    .unwrap();
    assert!(landed.indexed_reconciliation);
    let graph = store.get_snapshot(&landed.snapshot_id).unwrap();
    assert!(
        graph
            .live_symbols()
            .any(|(_, symbol)| symbol.display_name == "good")
    );
    assert!(
        !graph
            .live_symbols()
            .any(|(_, symbol)| symbol.display_name == "evil")
    );

    fs::write(&file, "export function good() { return 4; }\n").unwrap();
    set_mtime(1_600_000_001);
    let body_edit = commit(&repo, "edit only the function body");
    fs::write(&file, "export function good() { return 5; }\n").unwrap();
    set_mtime(1_600_000_001);
    assert!(git_output(&repo, &["diff", "HEAD", "--", "."]).is_empty());
    let landed = sync_from_git(
        &mut store,
        &adapter,
        &repo,
        &target,
        Some(&body_edit),
        "main",
        None,
    )
    .unwrap();
    assert!(!landed.indexed_reconciliation);
    assert!(!landed.reconciled_entire_tree);
    let graph = store.get_snapshot(&landed.snapshot_id).unwrap();
    let good = graph
        .live_symbols()
        .find(|(_, symbol)| symbol.display_name == "good")
        .unwrap()
        .1;
    assert!(good.body.contains("return 4;"));
}

#[test]
fn a_failed_resolver_memo_insert_does_not_block_git_landing() {
    let scratch = ScratchDir::new("git-sync-optional-memo").unwrap();
    let repo = scratch.path().join("repo");
    init_repo(&repo);
    fs::write(repo.join("caller.ts"), "export const caller = 1;\n").unwrap();
    let base = commit(&repo, "base");
    let path = scratch.path().join("sace.db");
    let mut store = SqliteStore::open(&path, 4).unwrap();
    let adapter = TsAdapter::default();
    seed(&mut store, &repo, &adapter, &base);
    rusqlite::Connection::open(path)
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER reject_analysis_fact BEFORE INSERT ON incremental_semantics_entries
             BEGIN SELECT RAISE(ABORT, 'memo persistence failed'); END;",
        )
        .unwrap();

    fs::write(repo.join("new.ts"), "export const added = 2;\n").unwrap();
    let target = commit(&repo, "target");
    let landed = sync_from_git(
        &mut store,
        &adapter,
        &repo,
        &base,
        Some(&target),
        "main",
        None,
    )
    .unwrap();
    assert!(landed.indexed_reconciliation);
    assert_eq!(store.get_ref("main").unwrap(), landed.head_commit_id);
    assert_eq!(
        store.get_git_ref_cursor("main").unwrap(),
        Some((target, landed.head_commit_id))
    );
    let graph = store.get_snapshot(&landed.snapshot_id).unwrap();
    assert!(
        graph
            .live_symbols()
            .any(|(_, symbol)| symbol.display_name == "added")
    );
}

#[test]
fn indexed_and_fresh_pinned_markdown_use_the_exact_git_spelling() {
    let scratch = ScratchDir::new("git-sync-markdown-link-case").unwrap();
    let repo = scratch.path().join("repo");
    init_repo(&repo);
    fs::create_dir(repo.join("assets")).unwrap();
    fs::write(repo.join("assets/logo.dat"), b"logo").unwrap();
    fs::write(repo.join(".gitignore"), "local.dat\n").unwrap();
    fs::write(
        repo.join("README.md"),
        "# Guide\n\n[logo](assets/LOGO.dat) [local](local.dat)\n",
    )
    .unwrap();
    let base = commit(&repo, "base");
    let adapter = MarkdownOverlay::markdown_only(MarkdownAdapter::new());
    let mut store = SqliteStore::open_in_memory(4).unwrap();
    seed(&mut store, &repo, &adapter, &base);

    fs::write(repo.join("next.md"), "# Next\n").unwrap();
    let target = commit(&repo, "target");
    fs::write(repo.join("local.dat"), b"not in Git").unwrap();
    let fresh = fresh_git_import(&repo, &target, &adapter);
    assert!(fresh.live_symbols().any(|(_, symbol)| {
        symbol
            .refs
            .iter()
            .map(|edge| edge.to.as_str())
            .eq(["md-broken-link:assets/LOGO.dat", "md-broken-link:local.dat"])
    }));
    let landed = sync_from_git(
        &mut store,
        &adapter,
        &repo,
        &base,
        Some(&target),
        "main",
        None,
    )
    .unwrap();
    assert!(landed.indexed_reconciliation);
    let graph = store.get_snapshot(&landed.snapshot_id).unwrap();
    for (id, expected) in fresh.live_symbols() {
        assert_eq!(graph.symbols[id].refs, expected.refs, "{id}");
    }
}

#[cfg(unix)]
#[test]
fn indexed_markdown_and_fresh_import_follow_internal_links_and_reject_external_links() {
    use std::os::unix::fs::symlink;

    let scratch = ScratchDir::new("git-sync-markdown-symlink-boundary").unwrap();
    let repo = scratch.path().join("repo");
    init_repo(&repo);
    let external = scratch.path().join("outside.dat");
    fs::write(&external, b"outside").unwrap();
    fs::write(repo.join("inside.dat"), b"inside").unwrap();
    symlink("inside.dat", repo.join("internal.dat")).unwrap();
    symlink(&external, repo.join("external.dat")).unwrap();
    fs::write(repo.join(".saceignore"), b"internal.dat\n").unwrap();
    fs::write(
        repo.join("README.md"),
        "# Guide\n\n[inside](internal.dat) [outside](external.dat)\n",
    )
    .unwrap();
    let base = commit(&repo, "base");
    let adapter = MarkdownOverlay::markdown_only(MarkdownAdapter::new());
    let mut store = SqliteStore::open_in_memory(4).unwrap();
    seed(&mut store, &repo, &adapter, &base);

    fs::write(repo.join("next.md"), "# Next\n").unwrap();
    let target = commit(&repo, "target");
    git(&repo, &["config", "core.symlinks", "false"]);
    fs::remove_file(repo.join("external.dat")).unwrap();
    git(&repo, &["checkout-index", "--force", "--", "external.dat"]);
    assert!(
        repo.join("external.dat")
            .symlink_metadata()
            .unwrap()
            .is_file()
    );
    let fresh = fresh_git_import(&repo, &target, &adapter);
    let guide = fresh
        .live_symbols()
        .find(|(_, symbol)| symbol.display_name == "Guide")
        .unwrap()
        .1;
    assert_eq!(
        guide
            .refs
            .iter()
            .map(|edge| edge.to.as_str())
            .collect::<Vec<_>>(),
        ["md-broken-link:external.dat"]
    );
    let landed = sync_from_git(
        &mut store,
        &adapter,
        &repo,
        &base,
        Some(&target),
        "main",
        None,
    )
    .unwrap();
    assert!(landed.indexed_reconciliation);
    let graph = store.get_snapshot(&landed.snapshot_id).unwrap();
    assert_eq!(graph.symbols[&guide.symbol_id].refs, guide.refs);
}

#[test]
fn git_replace_does_not_change_the_source_selected_by_sync() {
    let scratch = ScratchDir::new("git-sync-replacement-ref").unwrap();
    let repo = scratch.path().join("repo");
    init_repo(&repo);
    let file = repo.join("provider.ts");
    fs::write(&file, "export const base = 1;\n").unwrap();
    let base = commit(&repo, "base");
    let adapter = TsAdapter::default();
    let mut store = SqliteStore::open_in_memory(4).unwrap();
    seed(&mut store, &repo, &adapter, &base);

    fs::write(&file, "export const good = 2;\n").unwrap();
    let target = commit(&repo, "target");
    git(&repo, &["checkout", "-q", "--detach", &base]);
    fs::remove_file(&file).unwrap();
    fs::write(repo.join("different.ts"), "export const evil = 3;\n").unwrap();
    let replacement = commit(&repo, "replacement");
    git(&repo, &["replace", &target, &replacement]);
    assert!(git_output(&repo, &["show", &format!("{target}:different.ts")]).contains("evil"));

    let landed = sync_from_git(
        &mut store,
        &adapter,
        &repo,
        &base,
        Some(&target),
        "main",
        None,
    )
    .unwrap();
    assert!(landed.indexed_reconciliation);
    assert_eq!(landed.reimported_files, ["provider.ts"]);
    let graph = store.get_snapshot(&landed.snapshot_id).unwrap();
    assert!(
        graph
            .live_symbols()
            .any(|(_, symbol)| symbol.display_name == "good")
    );
    assert!(
        !graph
            .live_symbols()
            .any(|(_, symbol)| symbol.display_name == "evil")
    );
    git(&repo, &["checkout", "-q", "-b", "local-base", &base]);
    assert_eq!(
        sace_git::advance_worktree(&repo, &target, "origin", "local-base"),
        sace_git::WorktreeSync::Advanced {
            from: base,
            to: target
        }
    );
    assert!(fs::read_to_string(file).unwrap().contains("good"));
    assert!(!repo.join("different.ts").exists());
}
