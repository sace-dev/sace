use super::{Revision, read_git_inventory, resolve_commit};
use crate::registry::RepoRegistry;
use sace_host::ScratchDir;
use sace_store_sqlite::SqliteStore;
use std::fs;
use std::path::Path;

mod native_commit;

fn import(registry: &RepoRegistry, root: &Path) -> crate::registry::ImportOutcome {
    registry
        .import_repo_with_adapters(
            "workspace",
            root,
            "test",
            vec![("text".into(), vec!["builtin".into()])],
        )
        .unwrap()
}

#[test]
fn native_initial_inventory_keeps_original_bytes_and_reports_disposition() {
    let scratch = ScratchDir::new("source-native").unwrap();
    let root = scratch.path().join("work");
    fs::create_dir(&root).unwrap();
    let original = b"Ticket #4\nCaf\xe9\r\n";
    fs::write(root.join("ticket.txt"), original).unwrap();
    let mut opaque = vec![b'x'; 8200];
    opaque.push(0);
    fs::write(root.join("image.bin"), &opaque).unwrap();
    fs::write(root.join("skip.txt"), "outside graph").unwrap();
    fs::write(root.join(".saceignore"), "/skip.txt\n").unwrap();
    fs::write(root.join(".sace-encodings"), "latin-1 ticket.txt\n").unwrap();
    #[cfg(unix)]
    sace_host::link_any(Path::new("ticket.txt"), &root.join("alias.txt")).unwrap();
    #[cfg(unix)]
    sace_host::link_any(Path::new("../outside"), &root.join("outside.txt")).unwrap();

    let registry = RepoRegistry::open_at(scratch.path().join("data")).unwrap();
    let imported = import(&registry, &root);
    let store = SqliteStore::open(&imported.entry.db_path, 1).unwrap();
    let commit = resolve_commit(&store, "main").unwrap();
    let revision = Revision::Native {
        store: &store,
        commit: &commit,
    };
    let rows = revision.rows("").unwrap();
    assert!(
        rows.iter()
            .any(|row| row.path == "ticket.txt" && row.status == "indexed")
    );
    assert!(
        rows.iter()
            .any(|row| row.path == "image.bin" && row.status == "opaque")
    );
    assert!(
        rows.iter()
            .any(|row| row.path == "skip.txt" && row.status == "excluded")
    );
    #[cfg(unix)]
    assert!(rows.iter().any(|row| {
        row.path == "outside.txt" && matches!(row.resolution, Some(super::Resolution::External))
    }));

    fs::write(root.join("ticket.txt"), "checkout edit").unwrap();
    let mut observed = Vec::new();
    revision
        .read(b"ticket.txt", false, 64, &mut observed)
        .unwrap();
    assert_eq!(observed, original);
    observed.clear();
    revision
        .read(b"image.bin", false, 16 * 1024, &mut observed)
        .unwrap();
    assert_eq!(observed, opaque);
    assert!(
        revision
            .read(b"skip.txt", false, 64, &mut Vec::new())
            .is_err()
    );

    #[cfg(unix)]
    {
        fs::remove_file(root.join("alias.txt")).unwrap();
        sace_host::link_any(Path::new("skip.txt"), &root.join("alias.txt")).unwrap();
        observed.clear();
        revision
            .read(b"alias.txt", false, 64, &mut observed)
            .unwrap();
        assert_eq!(observed, b"ticket.txt");
        observed.clear();
        revision
            .read(b"alias.txt", true, 64, &mut observed)
            .unwrap();
        assert_eq!(observed, original);
        assert!(
            revision
                .read(b"outside.txt", true, 64, &mut Vec::new())
                .is_err()
        );
    }
}

fn git(root: &Path, args: &[&str]) {
    let output = sace_host::command("git")
        .current_dir(root)
        .args([
            "-c",
            "user.name=SACE Test",
            "-c",
            "user.email=sace@example.invalid",
        ])
        .args(["-c", "commit.gpgsign=false", "-c", "core.autocrlf=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn git_inventory_reads_historical_blob_after_checkout_changes() {
    let scratch = ScratchDir::new("source-git").unwrap();
    let root = scratch.path().join("work");
    fs::create_dir(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    let original = b"pinned\r\n";
    fs::write(root.join("readme.txt"), original).unwrap();
    git(&root, &["add", "--", "readme.txt"]);
    git(&root, &["commit", "--quiet", "-m", "baseline"]);
    let registry = RepoRegistry::open_at(scratch.path().join("data")).unwrap();
    let imported = import(&registry, &root);
    let store = SqliteStore::open(&imported.entry.db_path, 1).unwrap();
    let commit = resolve_commit(&store, "main").unwrap();
    fs::write(root.join("readme.txt"), "later checkout").unwrap();
    fs::write(
        root.join("untracked.txt"),
        "never part of the pinned revision",
    )
    .unwrap();

    let inventory = read_git_inventory(&store, &root, &commit, "main").unwrap();
    let source = Revision::Git {
        store: &store,
        commit: &commit,
        root: &root,
        inventory,
    };
    let rows = source.rows("").unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].path, "readme.txt");
    assert_eq!(rows[0].status, "indexed");
    let mut observed = Vec::new();
    source
        .read(b"readme.txt", false, 64, &mut observed)
        .unwrap();
    assert_eq!(observed, original);
}

#[test]
fn dirty_git_inventory_keeps_forced_tracked_paths_and_uses_worktree_bytes() {
    let scratch = ScratchDir::new("source-dirty-git").unwrap();
    let root = scratch.path().join("work");
    fs::create_dir(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    fs::write(root.join(".gitignore"), "/hidden/\n").unwrap();
    fs::create_dir(root.join("hidden")).unwrap();
    let tracked = root.join("hidden/tracked.txt");
    fs::write(&tracked, "base").unwrap();
    git(
        &root,
        &["add", "-f", "--", ".gitignore", "hidden/tracked.txt"],
    );
    git(&root, &["commit", "--quiet", "-m", "baseline"]);
    fs::write(&tracked, "uncommitted source").unwrap();
    fs::write(root.join("hidden/untracked.txt"), "ignored output").unwrap();

    let registry = RepoRegistry::open_at(scratch.path().join("data")).unwrap();
    let imported = import(&registry, &root);
    let store = SqliteStore::open(&imported.entry.db_path, 1).unwrap();
    let commit = resolve_commit(&store, "main").unwrap();
    let revision = Revision::Native {
        store: &store,
        commit: &commit,
    };
    let rows = revision.rows("").unwrap();
    assert!(
        rows.iter()
            .any(|row| row.path == "hidden/tracked.txt" && row.status == "indexed")
    );
    let mut observed = Vec::new();
    revision
        .read(b"hidden/tracked.txt", false, 64, &mut observed)
        .unwrap();
    assert_eq!(observed, b"uncommitted source");
    assert!(
        revision
            .read(b"hidden/untracked.txt", false, 64, &mut Vec::new())
            .is_err()
    );
}

#[cfg(unix)]
#[test]
fn native_refresh_relinks_a_typescript_import_after_a_directory_alias_retarget() {
    use sace_engine::ObjectStore as _;

    let scratch = ScratchDir::new("native-link-retarget").unwrap();
    let root = scratch.path().join("work");
    fs::create_dir_all(root.join("first")).unwrap();
    fs::create_dir_all(root.join("second")).unwrap();
    fs::write(
        root.join("first/values.ts"),
        "export function value() { return 1; }\n",
    )
    .unwrap();
    fs::write(
        root.join("second/values.ts"),
        "export function value() { return 2; }\n",
    )
    .unwrap();
    fs::write(
        root.join("consumer.ts"),
        "import { value } from './alias/values';\nexport function run() { return value(); }\n",
    )
    .unwrap();
    let alias = root.join("alias");
    sace_host::link_any(Path::new("first"), &alias).unwrap();

    let registry = RepoRegistry::open_at(scratch.path().join("data")).unwrap();
    let imported = registry
        .import_repo_with_adapters(
            "workspace",
            &root,
            "test",
            vec![(sace_adapter_ts::LANGUAGE.into(), vec!["builtin".into()])],
        )
        .unwrap();
    let store = SqliteStore::open(&imported.entry.db_path, 1).unwrap();
    let first = store.get_commit(&imported.commit_id).unwrap().snapshot_id;

    let resolves_to = |snapshot: &str, path: &str| {
        let caller = store
            .find_container_by_path_in_snapshot(snapshot, "consumer.ts")
            .unwrap()
            .unwrap();
        let run = store
            .container_members_in_snapshot(snapshot, &caller)
            .unwrap()
            .into_iter()
            .find(|symbol| symbol.display_name == "run")
            .unwrap();
        let target = store
            .find_container_by_path_in_snapshot(snapshot, path)
            .unwrap()
            .unwrap();
        let value = store
            .container_members_in_snapshot(snapshot, &target)
            .unwrap()
            .into_iter()
            .find(|symbol| symbol.display_name == "value")
            .unwrap();
        run.refs
            .iter()
            .any(|edge| edge.to == value.symbol_id && edge.kind.is_resolved())
    };
    assert!(resolves_to(&first, "first/values.ts"));

    fs::remove_file(&alias).unwrap();
    sace_host::link_any(Path::new("second"), &alias).unwrap();
    let refreshed = registry
        .refresh_native_sources("workspace", "main", "test")
        .unwrap()
        .unwrap();
    let second = store.get_commit(&refreshed).unwrap().snapshot_id;
    assert!(resolves_to(&second, "second/values.ts"));
    assert!(!resolves_to(&second, "first/values.ts"));
    assert!(resolves_to(&first, "first/values.ts"));
}
