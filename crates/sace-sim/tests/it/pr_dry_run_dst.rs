//! Deterministic simulation of stacked PR exports while upstream and agents both move
//! (`models/pr_dry_run.qnt`): over a real `SqliteStore`, a dry run leaves every ref, Git cursor
//! and stored row as it found them, and reports the slices the real export then produces.

use sace_adapter_text::TextAdapter;
use sace_engine::{LanguageAdapter, ObjectStore, ValidationHints};
use sace_git::pr::{ExportPrReport, ExportPrRequest, GitTarget, export_pr};
use sace_model::{Commit, Diagnostic, Snapshot, SymbolId};
use sace_store_sqlite::SqliteStore;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

const FILES: u64 = 3;

fn git(dir: &Path, args: &[&str]) -> String {
    let output = sace_host::command("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=dst",
            "-c",
            "user.email=dst@example.invalid",
        ])
        .args(["-c", "commit.gpgsign=false", "-c", "core.autocrlf=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}

struct World {
    root: PathBuf,
    repo: PathBuf,
    upstream: PathBuf,
    db: PathBuf,
    store: SqliteStore,
    adapter: TextAdapter,
    seq: u64,
    agent_files: BTreeSet<String>,
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl World {
    /// A bare remote, the local checkout and a store imported from it, plus a second clone
    /// that plays the teammates pushing upstream.
    fn new(seed: u64) -> Self {
        let root = std::env::temp_dir().join(format!("sace-dry-dst-{}-{seed}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (remote, repo, upstream) =
            (root.join("remote.git"), root.join("repo"), root.join("up"));
        fs::create_dir_all(&remote).unwrap();
        fs::create_dir_all(&repo).unwrap();
        git(&remote, &["init", "-q", "--bare", "-b", "main"]);
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "core.autocrlf", "false"]);
        for i in 0..FILES {
            fs::write(repo.join(format!("agent_{i}.txt")), "base\n").unwrap();
            fs::write(repo.join(format!("up_{i}.txt")), "base\n").unwrap();
        }
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", "base"]);
        git(
            &repo,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        git(&repo, &["push", "-q", "origin", "main"]);
        git(
            &root,
            &[
                "clone",
                "-q",
                remote.to_str().unwrap(),
                upstream.to_str().unwrap(),
            ],
        );

        let adapter = TextAdapter::new();
        let db = root.join("sace.db");
        let mut store = SqliteStore::open(&db, 64).unwrap();
        let base = adapter.import_repo(repo.to_str().unwrap()).unwrap();
        let snapshot_id = store.put_snapshot(base).unwrap();
        let commit = store
            .put_commit(Commit::new(
                vec![],
                snapshot_id,
                "import",
                0,
                BTreeSet::new(),
            ))
            .unwrap();
        let sha = git(&repo, &["rev-parse", "HEAD"]);
        for name in ["main", "origin-main"] {
            store.cas_ref(name, None, commit.clone()).unwrap();
        }
        store.record_git_sha(&sha, &commit).unwrap();
        store
            .record_git_ref_cursor("origin-main", &sha, &commit)
            .unwrap();
        Self {
            root,
            repo,
            upstream,
            db,
            store,
            adapter,
            seq: 0,
            agent_files: BTreeSet::new(),
        }
    }

    fn upstream_push(&mut self, file: u64) {
        self.seq += 1;
        let path = self.upstream.join(format!("up_{file}.txt"));
        fs::write(path, format!("upstream {}\n", self.seq)).unwrap();
        git(&self.upstream, &["commit", "-qam", "teammate"]);
        git(&self.upstream, &["push", "-q", "origin", "main"]);
    }

    fn agent_commit(&mut self, file: u64) {
        self.seq += 1;
        let path = format!("agent_{file}.txt");
        let head = self.store.get_ref("main").unwrap();
        let parent = self.store.get_commit(&head).unwrap();
        let mut snapshot = self.store.get_snapshot(&parent.snapshot_id).unwrap();
        let container = snapshot
            .containers
            .values()
            .find(|c| c.path_meta == path)
            .unwrap();
        let id = container.members[0].clone();
        let symbol = snapshot.symbols.get_mut(&id).unwrap();
        symbol.body = format!("agent {}\n", self.seq);
        symbol.sym_ver += 1;
        symbol.rehash();
        snapshot.compute_id();
        let provisional = Commit::new(
            vec![head.clone()],
            snapshot.snapshot_id.clone(),
            "agent",
            parent.seq + 1,
            BTreeSet::from([id.clone()]),
        );
        let symbol = snapshot.symbols.get_mut(&id).unwrap();
        symbol.body_commit.clone_from(&provisional.commit_id);
        symbol.meta_commit.clone_from(&provisional.commit_id);
        symbol.last_commit.clone_from(&provisional.commit_id);
        symbol.rehash();
        snapshot.compute_id();
        let snapshot_id = self.store.put_snapshot(snapshot).unwrap();
        let commit = self
            .store
            .put_commit(Commit {
                snapshot_id,
                ..provisional
            })
            .unwrap();
        self.store.cas_ref("main", Some(&head), commit).unwrap();
        self.agent_files.insert(path);
    }

    /// Everything persistent a PR export could change.
    fn fingerprint(&self) -> (BTreeMap<String, String>, String, Vec<i64>, String) {
        let db = rusqlite::Connection::open(&self.db).unwrap();
        let rows = [
            "commits",
            "snapshots",
            "git_commits",
            "git_checkout_provenance",
            "git_ref_cursors",
            "export_receipts",
        ]
        .iter()
        .map(|table| {
            db.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap()
        })
        .collect();
        let cursor = format!(
            "{:?}",
            self.store.get_git_ref_cursor("origin-main").unwrap()
        );
        (
            self.store.list_refs(),
            cursor,
            rows,
            git(&self.repo, &["for-each-ref", "refs/heads"]),
        )
    }

    fn export(&mut self, dry_run: bool) -> ExportPrReport {
        export_pr(
            &mut self.store,
            &self.adapter,
            &self.repo,
            &stacked(dry_run),
            &GitTarget::default(),
        )
        .unwrap()
    }
}

fn stacked(dry_run: bool) -> ExportPrRequest {
    ExportPrRequest {
        stack: true,
        dry_run,
        ..ExportPrRequest::default()
    }
}

fn files(report: &ExportPrReport) -> BTreeSet<String> {
    report
        .slices
        .iter()
        .flat_map(|slice| slice.files_written.iter().cloned())
        .collect()
}

/// `main` is three commits behind `origin/main` and carries its own edit. The stacked dry run
/// imports upstream to plan against it but keeps that in memory: it used to move the persistent
/// `origin-main` ref and its Git cursor. The same export for real does move them.
#[test]
fn stacked_dry_run_across_diverged_history_leaves_origin_main_untouched() {
    let mut world = World::new(100);
    for file in [0, 1, 0] {
        world.upstream_push(file);
    }
    world.agent_commit(0);
    let tracked = world.store.get_ref("origin-main").unwrap();
    let before = world.fingerprint();

    let dry = world.export(true);

    assert_eq!(world.fingerprint(), before);
    assert_eq!(
        dry.base_git_sha,
        git(&world.upstream, &["rev-parse", "HEAD"]),
        "planned against upstream"
    );
    assert_eq!(files(&dry), world.agent_files);
    assert_eq!(dry.receipts_recorded, 0);
    assert!(world.store.get_commit(&dry.base_commit_id).is_err());

    let real = world.export(false);
    assert_ne!(real.base_commit_id, tracked);
    assert_eq!(
        world.store.get_ref("origin-main").unwrap(),
        real.base_commit_id
    );
}

#[test]
fn dry_runs_interleaved_with_upstream_and_agent_commits_change_nothing() {
    for seed in 1u64..=6 {
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut next = move |bound: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % bound
        };
        let mut world = World::new(seed);
        world.agent_commit(next(FILES));
        for step in 0..10 {
            match next(4) {
                0 => world.upstream_push(next(FILES)),
                1 => world.agent_commit(next(FILES)),
                choice => {
                    let before = world.fingerprint();
                    let dry = world.export(true);
                    assert_eq!(world.fingerprint(), before, "seed {seed} step {step}");
                    assert_eq!(files(&dry), world.agent_files, "seed {seed} step {step}");
                    assert_eq!(
                        dry.base_git_sha,
                        git(&world.upstream, &["rev-parse", "HEAD"]),
                        "seed {seed} step {step}: planned against upstream"
                    );
                    if choice == 3 {
                        let real = world.export(false);
                        assert_eq!(files(&real), files(&dry), "seed {seed} step {step}");
                        assert_eq!(real.base_git_sha, dry.base_git_sha);
                        assert_eq!(
                            world.store.get_ref("origin-main").unwrap(),
                            real.base_commit_id
                        );
                    }
                }
            }
        }
    }
}

/// A checker whose findings upstream already has. Sometimes it is refused admission, and
/// sometimes it stops early after reporting only those findings.
struct Refusing {
    inner: TextAdapter,
    state: AtomicU64,
    refused: AtomicBool,
    stopped: AtomicBool,
}

impl Refusing {
    fn answer(&self, to_check: &BTreeSet<SymbolId>) -> Result<(), Vec<Diagnostic>> {
        let mut state = self.state.load(Ordering::Relaxed);
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        self.state.store(state, Ordering::Relaxed);
        if state.is_multiple_of(5) {
            self.refused.store(true, Ordering::Relaxed);
            let first = to_check.first().cloned().unwrap_or_default();
            return Err(vec![Diagnostic::not_run(first, 0, "refused".into(), None)]);
        }
        let findings = to_check.iter().map(|id| Diagnostic {
            symbol_id: id.clone(),
            line: 1,
            message: "finding upstream already has".into(),
            suggestion: None,
        });
        if state % 5 == 1 {
            self.stopped.store(true, Ordering::Relaxed);
            return Err(findings.map(Diagnostic::incomplete).collect());
        }
        Err(findings.collect())
    }
}

sace_engine::delegate_language_adapter! {
    impl LanguageAdapter for Refusing => |this| this.inner;
    fn validate_scoped(
        &self,
        _: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        self.answer(to_check)
    }
    fn validate_scoped_with_hints(
        &self,
        _: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
        _: ValidationHints,
    ) -> Result<(), Vec<Diagnostic>> {
        self.answer(to_check)
    }
}

/// Stacked dry runs over diverged history (the merge leaves its check to the final slice)
/// while the checker is refused or stops early at seeded points: a run passes exactly when
/// every check it made finished, whether that hit a slice or the baseline excusing it, and no
/// run changes anything.
#[test]
fn an_unfinished_check_never_passes_or_excuses_a_stacked_dry_run() {
    let mut world = World::new(200);
    world.upstream_push(0);
    for file in 0..FILES {
        world.agent_commit(file);
    }
    let before = world.fingerprint();
    let adapter = Refusing {
        inner: TextAdapter::new(),
        state: AtomicU64::new(0x9E37_79B9_7F4A_7C15),
        refused: AtomicBool::new(false),
        stopped: AtomicBool::new(false),
    };
    let mut outcomes = BTreeSet::new();
    for run in 0..24 {
        adapter.refused.store(false, Ordering::Relaxed);
        adapter.stopped.store(false, Ordering::Relaxed);
        let result = export_pr(
            &mut world.store,
            &adapter,
            &world.repo,
            &stacked(true),
            &GitTarget::default(),
        );
        let refused = adapter.refused.load(Ordering::Relaxed);
        let stopped = adapter.stopped.load(Ordering::Relaxed);
        match &result {
            Ok(report) => {
                assert!(!refused && !stopped, "run {run} passed over unchecked code");
                assert_eq!(files(report), world.agent_files, "run {run}");
            }
            Err(error) => assert!(refused || stopped, "run {run}: {error}"),
        }
        assert_eq!(world.fingerprint(), before, "run {run}");
        outcomes.insert((refused, stopped));
    }
    for expected in [(false, false), (true, false), (false, true)] {
        assert!(outcomes.contains(&expected), "{expected:?} never occurred");
    }
}
