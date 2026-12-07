//! Regression: a Git sync that moves or deletes a declaration must re-link the UNCHANGED files
//! importing it. They used to keep edges to the tombstoned `SymbolId`, so the next `export_pr` /
//! merge of `main` against the synced tracking ref failed with a cross-branch dangling ref.
//!
//! Hermetic: a bare local `origin`, a clone, the real Python adapter and a `MemoryStore`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test-crate helpers abort on setup failure by design"
)]

use sace_adapter_py::PyAdapter;
use sace_engine::merge::{MergeEngine, MergeOutcome};
use sace_engine::{ExportProvenance, LanguageAdapter, MemoryStore, ObjectStore};
use sace_git::pr::{ExportPrRequest, GitTarget, export_pr};
use sace_git::sync_from_git;
use sace_model::{Commit, DependencyEdge, EdgeKind, Snapshot, SymbolVersion};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static SEQ: AtomicU64 = AtomicU64::new(0);

const HELPER: &str = "def helper():\n    return 1\n";
const IMPORTER: &str = "from a import helper\n\n\ndef use():\n    return helper()\n";

struct Fixture {
    root: PathBuf,
    seed: PathBuf,
    work: PathBuf,
    base_sha: String,
    store: MemoryStore,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = sace_host::command("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(["-c", "commit.gpgsign=false", "-c", "core.autocrlf=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn commit_all(dir: &Path, message: &str) -> String {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", message]);
    git(dir, &["rev-parse", "HEAD"])
}

/// `a.py` declares `helper`, `c.py` imports it, and SACE `main` / `origin-main` hold that base.
fn fixture(tag: &str) -> Fixture {
    let pid = std::process::id();
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!("sace-git-moved-decl-{tag}-{pid}-{n}"));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q", "--bare", "-b", "main", "origin.git"]);
    git(&root, &["init", "-q", "-b", "main", "seed"]);
    let seed = root.join("seed");
    git(&seed, &["remote", "add", "origin", "../origin.git"]);
    fs::write(seed.join("a.py"), HELPER).unwrap();
    fs::write(seed.join("c.py"), IMPORTER).unwrap();
    fs::write(seed.join("d.py"), "def other():\n    return 0\n").unwrap();
    let base_sha = commit_all(&seed, "base");
    git(&seed, &["push", "-q", "origin", "main"]);
    git(&root, &["clone", "-q", "origin.git", "work"]);
    let work = root.join("work");

    let snapshot = PyAdapter::new()
        .import_repo(work.to_str().unwrap())
        .unwrap();
    let mut store = MemoryStore::new();
    let snapshot_id = store.put_snapshot(snapshot).unwrap();
    let commit = store
        .put_commit(Commit::new(
            vec![],
            snapshot_id,
            "import",
            0,
            BTreeSet::new(),
        ))
        .unwrap();
    for name in ["main", "origin-main"] {
        store.cas_ref(name, None, commit.clone()).unwrap();
    }
    store.record_git_sha(&base_sha, &commit).unwrap();
    store
        .record_git_ref_cursor("origin-main", &base_sha, &commit)
        .unwrap();
    Fixture {
        root,
        seed,
        work,
        base_sha,
        store,
    }
}

/// Upstream moves `helper` to `b.py`; `a.py` re-exports it and `c.py` is untouched.
fn move_upstream(fx: &Fixture) -> String {
    fs::write(fx.seed.join("b.py"), HELPER).unwrap();
    fs::write(fx.seed.join("a.py"), "from b import helper\n").unwrap();
    let sha = commit_all(&fx.seed, "move helper");
    git(&fx.seed, &["push", "-q", "origin", "main"]);
    git(&fx.work, &["fetch", "-q", "origin"]);
    sha
}

/// A local SACE commit on `main` in an unrelated file, so combining needs a real merge.
fn diverge_main(fx: &mut Fixture) {
    git(&fx.work, &["checkout", "-q", "-b", "local"]);
    fs::write(fx.work.join("d.py"), "def other():\n    return 2\n").unwrap();
    let sha = commit_all(&fx.work, "local");
    sync_from_git(
        &mut fx.store,
        &PyAdapter::new(),
        &fx.work,
        &fx.base_sha,
        Some(&sha),
        "main",
        None,
    )
    .unwrap();
    git(&fx.work, &["checkout", "-q", "main"]);
}

fn sync_upstream(fx: &mut Fixture, sha: &str) {
    sync_from_git(
        &mut fx.store,
        &PyAdapter::new(),
        &fx.work,
        &fx.base_sha,
        Some(sha),
        "origin-main",
        None,
    )
    .unwrap();
}

fn snapshot(store: &MemoryStore, name: &str) -> Snapshot {
    let commit = store.get_commit(&store.get_ref(name).unwrap()).unwrap();
    store.get_snapshot(&commit.snapshot_id).unwrap()
}

fn symbol<'a>(snap: &'a Snapshot, path: &str, name: &str) -> &'a SymbolVersion {
    snap.live_symbols()
        .map(|(_, symbol)| symbol)
        .find(|symbol| {
            symbol.display_name == name && snap.containers[&symbol.container_id].path_meta == path
        })
        .unwrap_or_else(|| panic!("no `{name}` in {path}"))
}

fn assert_no_dangling(snap: &Snapshot) {
    for (id, symbol) in snap.live_symbols() {
        for dep in symbol.resolved_deps() {
            assert!(
                snap.symbols.get(&dep).is_some_and(|target| target.alive),
                "dangling ref {id} -> {dep}"
            );
        }
    }
}

fn assert_combines(store: &MemoryStore) {
    let commits = [
        store.get_ref("origin-main").unwrap(),
        store.get_ref("main").unwrap(),
    ];
    match MergeEngine::merge_commits(store, &PyAdapter::new(), &commits).unwrap() {
        MergeOutcome::Merged(merged) => assert_no_dangling(&merged),
        MergeOutcome::Conflicts(conflicts) => panic!("cannot combine: {conflicts:?}"),
    }
}

fn push_upstream(fx: &Fixture, message: &str) -> String {
    let sha = commit_all(&fx.seed, message);
    git(&fx.seed, &["push", "-q", "origin", "main"]);
    git(&fx.work, &["fetch", "-q", "origin"]);
    sha
}

/// Upstream moves `helper` to another file that `from a import helper` still names.
fn move_into_package(fx: &Fixture) -> String {
    fs::remove_file(fx.seed.join("a.py")).unwrap();
    fs::create_dir(fx.seed.join("a")).unwrap();
    fs::write(fx.seed.join("a/__init__.py"), HELPER).unwrap();
    push_upstream(fx, "a.py becomes a package")
}

fn use_deps(snap: &Snapshot) -> BTreeSet<String> {
    symbol(snap, "c.py", "use").resolved_deps()
}

#[test]
fn moved_declaration_relinks_the_untouched_importer() {
    let mut fx = fixture("move");
    let before = snapshot(&fx.store, "origin-main");
    let old = symbol(&before, "a.py", "helper").symbol_id.clone();
    assert!(
        use_deps(&before).contains(&old),
        "fixture: `use` must start with a resolved edge to a.py's helper"
    );
    let sha = move_into_package(&fx);
    diverge_main(&mut fx);
    sync_upstream(&mut fx, &sha);

    let synced = snapshot(&fx.store, "origin-main");
    assert_no_dangling(&synced);
    let moved = symbol(&synced, "a/__init__.py", "helper").symbol_id.clone();
    assert_ne!(moved, old);
    assert_eq!(use_deps(&synced), BTreeSet::from([moved]));
    assert_combines(&fx.store);
}

/// The declaration moves to `b.py` and `a.py` only re-exports it.
#[test]
fn move_behind_a_reexport_leaves_no_dangling_ref() {
    let mut fx = fixture("reexport");
    let sha = move_upstream(&fx);
    diverge_main(&mut fx);
    sync_upstream(&mut fx, &sha);
    assert_no_dangling(&snapshot(&fx.store, "origin-main"));
    assert_combines(&fx.store);
}

/// An export receipt for the importer's (unchanged) text must not restore its old provenance:
/// the stale edge on `main` would then tie with, or beat, the re-linked one in the merge.
#[test]
fn relinked_importer_does_not_take_back_exported_provenance() {
    let mut fx = fixture("receipt");
    let base = fx.store.get_ref("main").unwrap();
    let before = snapshot(&fx.store, "main");
    let importer = symbol(&before, "c.py", "use");
    let receipt = ExportProvenance {
        body_commit: String::new(),
        meta_commit: String::new(),
        last_commit: base.clone(),
    };
    fx.store
        .record_export_provenance(&[(
            importer.symbol_id.clone(),
            importer.version_hash.clone(),
            receipt,
        )])
        .unwrap();
    let sha = move_into_package(&fx);
    diverge_main(&mut fx);
    sync_upstream(&mut fx, &sha);

    let synced = snapshot(&fx.store, "origin-main");
    assert_ne!(symbol(&synced, "c.py", "use").last_commit, base);
    assert_combines(&fx.store);
}

/// A tracking ref that an earlier sync already left dangling heals on the next real sync.
#[test]
fn ref_to_an_existing_tombstone_is_repaired() {
    let mut fx = fixture("heal");
    let mut broken = snapshot(&fx.store, "origin-main");
    let helper = symbol(&broken, "a.py", "helper").clone();
    let mut tombstone = helper.deleted();
    tombstone.symbol_id = "sym_py_gone__helper".into();
    tombstone.rehash();
    let importer = symbol(&broken, "c.py", "use").symbol_id.clone();
    broken
        .symbols
        .get_mut(&importer)
        .unwrap()
        .refs
        .insert(DependencyEdge {
            to: tombstone.symbol_id.clone(),
            kind: EdgeKind::Calls,
        });
    broken
        .symbols
        .insert(tombstone.symbol_id.clone(), tombstone);
    broken.compute_id();
    let parent = fx.store.get_ref("origin-main").unwrap();
    let snapshot_id = fx.store.put_snapshot(broken).unwrap();
    let commit = fx
        .store
        .put_commit(Commit::new(
            vec![parent.clone()],
            snapshot_id,
            "broken sync",
            1,
            BTreeSet::new(),
        ))
        .unwrap();
    fx.store
        .cas_ref("origin-main", Some(&parent), commit.clone())
        .unwrap();
    fx.store
        .record_git_ref_cursor("origin-main", &fx.base_sha, &commit)
        .unwrap();
    fx.store.record_git_sha(&fx.base_sha, &commit).unwrap();

    fs::write(fx.seed.join("d.py"), "def other():\n    return 3\n").unwrap();
    let sha = push_upstream(&fx, "unrelated");
    sync_upstream(&mut fx, &sha);

    let synced = snapshot(&fx.store, "origin-main");
    assert_no_dangling(&synced);
    assert!(use_deps(&synced).contains(&helper.symbol_id));
}

/// An adapter that never links partial imports still must not leave dangling ids behind.
struct UnlinkedPy(PyAdapter);

sace_engine::delegate_language_adapter! {
    impl LanguageAdapter for UnlinkedPy => |this| &this.0;
    fn link_partial_import_at(
        &self,
        _context: &Snapshot,
        _partial: &mut Snapshot,
        _repo_root: Option<&Path>,
    ) -> Result<(), String> {
        Ok(())
    }
}

#[test]
fn adapter_without_linking_downgrades_the_edge_to_unresolved() {
    let mut fx = fixture("unlinked");
    let sha = move_into_package(&fx);
    sync_from_git(
        &mut fx.store,
        &UnlinkedPy(PyAdapter::new()),
        &fx.work,
        &fx.base_sha,
        Some(&sha),
        "origin-main",
        None,
    )
    .unwrap();
    let synced = snapshot(&fx.store, "origin-main");
    assert_no_dangling(&synced);
    assert!(
        symbol(&synced, "c.py", "use")
            .refs
            .contains(&DependencyEdge {
                to: "helper".into(),
                kind: EdgeKind::Unresolved,
            })
    );
}

/// A deletion-only sync re-imports nothing, yet the importer must still be re-linked.
#[test]
fn deleted_declaration_leaves_the_importer_unresolved() {
    let mut fx = fixture("delete");
    fs::remove_file(fx.seed.join("a.py")).unwrap();
    let sha = commit_all(&fx.seed, "delete a.py");
    git(&fx.seed, &["push", "-q", "origin", "main"]);
    git(&fx.work, &["fetch", "-q", "origin"]);
    diverge_main(&mut fx);
    sync_upstream(&mut fx, &sha);

    let synced = snapshot(&fx.store, "origin-main");
    assert_no_dangling(&synced);
    let use_symbol = symbol(&synced, "c.py", "use");
    assert!(
        use_symbol
            .refs
            .iter()
            .all(|edge| edge.kind == EdgeKind::Unresolved || synced.symbols.contains_key(&edge.to)),
        "{:?}",
        use_symbol.refs
    );
    assert_combines(&fx.store);
}

/// The `sgp pr --stack --dry-run` path: the export itself refreshes the tracking ref.
#[test]
fn export_pr_dry_run_succeeds_after_an_upstream_move() {
    let mut fx = fixture("export");
    diverge_main(&mut fx);
    move_upstream(&fx);
    let request = ExportPrRequest {
        stack: true,
        dry_run: true,
        ..ExportPrRequest::default()
    };
    for _ in 0..2 {
        let report = export_pr(
            &mut fx.store,
            &PyAdapter::new(),
            &fx.work,
            &request,
            &GitTarget::default(),
        )
        .unwrap_or_else(|error| panic!("export_pr: {error}"));
        assert!(!report.slices.is_empty(), "the local edit must be exported");
        assert_no_dangling(&snapshot(&fx.store, "origin-main"));
    }
}
