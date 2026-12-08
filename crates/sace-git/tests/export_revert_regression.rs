//! Regression suite for issue #94: repeated surgical `export_git` into ONE Git checkout must not
//! leave stale SACE output on disk when a file returns to its base (`base_ref`) state.
//!
//! The issue's workflow: every export diffs against the ORIGINAL base snapshot (`base_ref` = the
//! import commit) and uses the checkout itself as both `base_dir` and `out_dir`. Before the fix a
//! container whose target projection equals the base is skipped, so:
//!
//! 1. a file edited in SACE commit 1 and reverted to base in commit 2 stays dirty on disk,
//! 2. a brand-new file created in commit 1 and deleted in commit 2 stays behind untracked,
//! 3. a base file deleted in commit 1 and restored in commit 2 stays deleted on disk,
//!
//! while unrelated human edits (files SACE never changed) must survive every export byte for
//! byte, and the exporter must leave no tracking metadata visible to `git status`.
//!
//! Hermetic: a tiny test-local `WholeFileAdapter` (one whole-file symbol per `.txt` file,
//! byte-exact projection, mirroring the built-in text adapter) stands in for any language, and
//! each "SACE commit" is the snapshot it imports from a scratch tree holding exactly that
//! commit's files: no store, no sidecar, no extra dependency.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test-crate helpers (not only #[test] fns) abort on setup failure by design"
)]

use sace_engine::slice::text_changed_containers;
use sace_engine::{CompatClass, LanguageAdapter, ParsedSymbol, SoundnessMode};
use sace_git::{SurgicalExportReport, export_surgical};
use sace_model::{
    Container, ContainerId, Contract, DependencyEdge, Diagnostic, ProjectedContainer, Snapshot,
    SymbolId, SymbolMapEntry, SymbolVersion,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

const A_BASE: &str = "alpha\nshared line\nend of a\n";
const C_BASE: &str = "charlie\nowned by a human\n";
const D_BASE: &str = "delta\nbase file SACE may delete and restore\n";

/// Uncommitted human edit to `c.txt`, a file no SACE commit ever changes.
const C_HUMAN: &str = "charlie\nowned by a human\nUNCOMMITTED HUMAN EDIT\n";

/// Untracked human file the text adapter WOULD select, but that is in no SACE snapshot.
const HUMAN_FILE: &str = "human/untracked.txt";

const HUMAN_UNTRACKED: &str = "scratch notes a human keeps out of SACE\n";

/// Brand-new file (in a brand-new nested directory) that SACE creates and later deletes.
const B_PATH: &str = "notes/new/b.txt";

static SEQ: AtomicU64 = AtomicU64::new(0);

/// The committed base tree (and the SACE base snapshot's files).
fn base_files() -> Vec<(&'static str, &'static str)> {
    vec![("a.txt", A_BASE), ("c.txt", C_BASE), ("d.txt", D_BASE)]
}

/// The base tree with `edits` added or replaced and the `removed` paths dropped.
fn tree<'a>(edits: &[(&'a str, &'a str)], removed: &[&str]) -> Vec<(&'a str, &'a str)> {
    let mut files: BTreeMap<&'a str, &'a str> = base_files().into_iter().collect();
    files.retain(|rel, _| !removed.iter().any(|gone| gone == rel));
    for &(rel, text) in edits {
        files.insert(rel, text);
    }
    files.into_iter().collect()
}

fn scratch(tag: &str) -> PathBuf {
    let pid = std::process::id();
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("sace-git-94-{tag}-{pid}-{n}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("create {}: {e}", dir.display()));
    dir
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = sace_host::command("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=sace-test",
            "-c",
            "user.email=sace-test@example.invalid",
        ])
        .args(["-c", "commit.gpgsign=false", "-c", "core.autocrlf=false"])
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("spawn git {args:?}: {e}"));
    assert!(
        out.status.success(),
        "git {args:?} in {} failed: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn write_files(root: &Path, files: &[(&str, &str)]) {
    for (rel, text) in files {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap_or_else(|e| panic!("write {}: {e}", path.display()));
    }
}

/// Minimal hermetic stand-in for the built-in text adapter: every `.txt` file is ONE container
/// holding ONE whole-file symbol whose body is the file's exact text (byte-exact projection).
/// Uses only `sace-engine` / `sace-model`, which `sace-git` already depends on.
#[derive(Debug)]
struct WholeFileAdapter;

impl WholeFileAdapter {
    const LANGUAGE: &'static str = "wholefile";

    fn contract() -> Contract {
        Contract::new(Self::LANGUAGE, "text: document")
    }

    /// Snapshot of `files` (repo-relative `/`-separated path, exact text); ids derive from the
    /// path only, so the same file imports to the same symbol in every snapshot.
    fn build(files: &[(String, String)]) -> Snapshot {
        let mut snap = Snapshot::default();
        for (rel, text) in files {
            let slug: String = rel
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() {
                        c.to_ascii_lowercase()
                    } else {
                        '_'
                    }
                })
                .collect();
            let cid = format!("ctr_wf_{slug}");
            let mut sv = SymbolVersion {
                symbol_id: format!("sym_wf_{slug}"),
                alive: true,
                language: Self::LANGUAGE.into(),
                kind: "document".into(),
                display_name: "document".into(),
                namespace: "value".into(),
                container_id: cid.clone(),
                parent_id: None,
                visibility: "public".into(),
                doc: String::new(),
                body: text.clone(),
                contract: Self::contract(),
                refs: BTreeSet::new(),
                order_rank: 1024,
                body_hash: String::new(),
                version_hash: String::new(),
                body_commit: String::new(),
                meta_commit: String::new(),
                last_commit: String::new(),
                sym_ver: 0,
                source_line: Some(1),
            };
            sv.rehash();
            let mut ctr = Container::new(cid, Self::LANGUAGE, Self::LANGUAGE, rel, true);
            ctr.members = vec![sv.symbol_id.clone()];
            ctr.rehash();
            snap.symbols.insert(sv.symbol_id.clone(), sv);
            snap.containers.insert(ctr.container_id.clone(), ctr);
        }
        snap.compute_id();
        snap
    }

    /// Every `.txt` file under `dir` (skipping `.git`) as `(repo-relative path, text)`.
    fn discover(root: &Path, dir: &Path, out: &mut Vec<(String, String)>) -> Result<(), String> {
        let entries = fs::read_dir(dir).map_err(|e| format!("list {}: {e}", dir.display()))?;
        for entry in entries {
            let path = entry.map_err(|e| e.to_string())?.path();
            if path.is_dir() {
                if !path.ends_with(".git") {
                    Self::discover(root, &path, out)?;
                }
            } else if path.extension().is_some_and(|ext| ext == "txt") {
                let rel = path
                    .strip_prefix(root)
                    .map_err(|e| e.to_string())?
                    .to_string_lossy()
                    .replace('\\', "/");
                let text = fs::read_to_string(&path).map_err(|e| format!("read {rel}: {e}"))?;
                out.push((rel, text));
            }
        }
        Ok(())
    }
}

impl LanguageAdapter for WholeFileAdapter {
    fn language(&self) -> &str {
        Self::LANGUAGE
    }

    fn soundness_mode(&self) -> SoundnessMode {
        SoundnessMode::StaticSound
    }

    fn compute_derived_writes(
        &self,
        _snapshot: &Snapshot,
        _writes: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        BTreeMap::new()
    }

    fn classify_compat(&self, old: &Contract, new: &Contract) -> CompatClass {
        if old.contract_hash == new.contract_hash {
            CompatClass::Identical
        } else {
            CompatClass::Breaking
        }
    }

    fn impacted(&self, _snapshot: &Snapshot, _target: &SymbolId) -> BTreeSet<SymbolId> {
        BTreeSet::new()
    }

    fn validate_scoped(
        &self,
        _snapshot: &Snapshot,
        _to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        Ok(())
    }

    /// The live member bodies concatenated verbatim (exactly one member per container).
    fn project_container(
        &self,
        snapshot: &Snapshot,
        container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        let ctr = snapshot
            .containers
            .get(container_id)
            .ok_or_else(|| format!("container `{container_id}` not found"))?;
        let mut text = String::new();
        let mut map = Vec::new();
        for sv in ctr
            .members
            .iter()
            .filter_map(|id| snapshot.symbols.get(id))
            .filter(|sv| sv.alive)
        {
            let start = text.len();
            text.push_str(&sv.body);
            map.push(SymbolMapEntry {
                start_byte: start,
                end_byte: text.len(),
                symbol_id: Some(sv.symbol_id.clone()),
                line_offset: 1,
            });
        }
        Ok(ProjectedContainer {
            files: BTreeMap::from([(ctr.path_meta.clone(), text)]),
            maps: BTreeMap::from([(ctr.path_meta.clone(), map)]),
        })
    }

    fn analyze_symbol(
        &self,
        _overlay: &Snapshot,
        _symbol: &SymbolVersion,
    ) -> Result<(BTreeSet<DependencyEdge>, Contract), String> {
        Ok((BTreeSet::new(), Self::contract()))
    }

    fn parse_symbol(&self, _body: &str) -> Result<ParsedSymbol, String> {
        Ok(ParsedSymbol {
            ok: true,
            kind: Some("document".into()),
            namespace: Some("value".into()),
            display_name: Some("document".into()),
            visibility: Some("public".into()),
            contract: Some(Self::contract()),
            ..ParsedSymbol::default()
        })
    }

    fn import_repo(&self, repo_root: &str) -> Result<Snapshot, String> {
        let root = Path::new(repo_root);
        let mut files = Vec::new();
        Self::discover(root, root, &mut files)?;
        files.sort();
        Ok(Self::build(&files))
    }

    fn import_files(&self, repo_root: &str, rel_paths: &[String]) -> Result<Snapshot, String> {
        let files = rel_paths
            .iter()
            .filter_map(|path| {
                fs::read_to_string(Path::new(repo_root).join(path))
                    .ok()
                    .map(|text| (path.clone(), text))
            })
            .collect::<Vec<_>>();
        Ok(Self::build(&files))
    }

    fn language_for_path(&self, path: &str) -> Option<String> {
        Path::new(path)
            .extension()
            .is_some_and(|ext| ext == "txt")
            .then(|| Self::LANGUAGE.to_owned())
    }
}

/// One Git checkout that every surgical export of a test writes into, plus the SACE base snapshot
/// imported from its committed files.
struct Checkout {
    root: PathBuf,
    repo: PathBuf,
    adapter: WholeFileAdapter,
    base: Snapshot,
    commits: u32,
}

impl Checkout {
    /// A fresh Git checkout holding the committed base files, and the base snapshot imported from it.
    fn new(tag: &str) -> Self {
        let root = scratch(tag);
        let repo = root.join("checkout");
        write_files(&repo, &base_files());
        git(&repo, &["init", "-q"]);
        git(&repo, &["config", "core.autocrlf", "false"]);
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "--no-verify", "-m", "base"]);
        let adapter = WholeFileAdapter;
        let base = adapter.import_repo(repo.to_str().unwrap()).unwrap();
        assert_eq!(
            base.containers.len(),
            base_files().len(),
            "every base file must be one text container"
        );
        Self {
            root,
            repo,
            adapter,
            base,
            commits: 0,
        }
    }

    /// The snapshot of a SACE commit whose tree is exactly `files`.
    fn sace_commit(&mut self, files: &[(&str, &str)]) -> Snapshot {
        self.commits += 1;
        let dir = self.root.join(format!("sace-commit-{}", self.commits));
        write_files(&dir, files);
        self.adapter.import_repo(dir.to_str().unwrap()).unwrap()
    }

    /// #94's flow: surgical export of `target` against the ORIGINAL base, into the checkout itself.
    fn export(&self, target: &Snapshot) -> SurgicalExportReport {
        self.export_from(&self.base, target)
    }

    fn export_from(&self, base: &Snapshot, target: &Snapshot) -> SurgicalExportReport {
        export_surgical(&self.adapter, base, target, &self.repo, &self.repo)
            .unwrap_or_else(|e| panic!("surgical export failed: {e}"))
    }

    /// Sorted `git status --porcelain` lines, untracked files listed individually.
    fn status(&self) -> Vec<String> {
        let mut lines: Vec<String> = git(
            &self.repo,
            &["status", "--porcelain", "--untracked-files=all"],
        )
        .lines()
        .map(str::to_owned)
        .collect();
        lines.sort();
        lines
    }

    fn read(&self, rel: &str) -> String {
        fs::read_to_string(self.repo.join(rel)).unwrap_or_else(|e| panic!("read `{rel}`: {e}"))
    }

    fn exists(&self, rel: &str) -> bool {
        self.repo.join(rel).exists()
    }

    /// Precondition of every revert step: the SACE commit really matches base in SACE.
    fn assert_equals_base_in_sace(&self, snap: &Snapshot, ctx: &str) {
        let changed = text_changed_containers(&self.base, snap);
        assert!(
            changed.is_empty(),
            "{ctx}: the SACE commit must match base, changed: {changed:?}"
        );
    }

    /// The checkout is byte-identical to the base commit: clean status, base bytes, no `b.txt`.
    fn assert_matches_base(&self, ctx: &str) {
        assert_eq!(
            self.status(),
            Vec::<String>::new(),
            "{ctx}: `git status --porcelain` must be empty"
        );
        for (rel, text) in base_files() {
            assert_eq!(
                self.read(rel),
                text,
                "{ctx}: `{rel}` must match base byte for byte"
            );
        }
        assert!(!self.exists(B_PATH), "{ctx}: `{B_PATH}` must be gone");
    }

    fn assert_human_edits_intact(&self, ctx: &str) {
        assert_eq!(
            self.read("c.txt"),
            C_HUMAN,
            "{ctx}: the human edit to `c.txt` was clobbered"
        );
        assert_eq!(
            self.read(HUMAN_FILE),
            HUMAN_UNTRACKED,
            "{ctx}: the untracked human file was clobbered"
        );
    }
}

impl Drop for Checkout {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// (1) Edit `a.txt` in SACE commit 1 -> export -> revert it to base in commit 2 -> export: the
/// checkout is clean and `a.txt` holds the base bytes again (the exact #94 repro).
#[test]
fn edited_file_reverted_to_base_is_restored_on_disk() {
    let mut co = Checkout::new("revert-edit");
    let a_edit = "alpha\nshared line EDITED IN SACE\nend of a\n";
    let edited = co.sace_commit(&tree(&[("a.txt", a_edit)], &[]));
    let report = co.export(&edited);
    assert_eq!(report.files_written, ["a.txt"], "{report:?}");
    assert_eq!(co.status(), [" M a.txt"]);
    assert_eq!(co.read("a.txt"), a_edit);

    // Re-exporting the same commit changes nothing.
    co.export(&edited);
    assert_eq!(co.status(), [" M a.txt"]);
    assert_eq!(co.read("a.txt"), a_edit);

    let reverted = co.sace_commit(&base_files());
    co.assert_equals_base_in_sace(&reverted, "revert");
    co.export(&reverted);
    co.assert_matches_base("export of the revert");

    // Exporting the revert again stays clean.
    co.export(&reverted);
    co.assert_matches_base("re-export of the revert");
}

/// (2) Create `notes/new/b.txt` in SACE commit 1 -> export -> delete it in commit 2 -> export: the
/// file is removed and `git status` is clean.
#[test]
fn new_file_deleted_in_a_later_commit_is_removed_from_disk() {
    let mut co = Checkout::new("delete-new");
    let b_text = "bravo\nbrand-new file created in SACE\n";
    let created = co.sace_commit(&tree(&[(B_PATH, b_text)], &[]));
    let report = co.export(&created);
    assert_eq!(report.files_written, [B_PATH], "{report:?}");
    assert_eq!(co.status(), ["?? notes/new/b.txt"]);
    assert_eq!(co.read(B_PATH), b_text);

    let deleted = co.sace_commit(&base_files());
    co.assert_equals_base_in_sace(&deleted, "delete");
    co.export(&deleted);
    co.assert_matches_base("export of the delete");
}

/// (2b) Delete base file `d.txt` in SACE commit 1 -> export -> restore it to base in commit 2 ->
/// export: `d.txt` is back with its base bytes and `git status` is clean.
#[test]
fn base_file_deleted_then_restored_in_sace_is_restored_on_disk() {
    let mut co = Checkout::new("restore-deleted");
    let removed = co.sace_commit(&tree(&[], &["d.txt"]));
    let report = co.export(&removed);
    assert_eq!(report.files_deleted, ["d.txt"], "{report:?}");
    assert_eq!(co.status(), [" D d.txt"]);
    assert!(!co.exists("d.txt"));

    let restored = co.sace_commit(&base_files());
    co.assert_equals_base_in_sace(&restored, "restore");
    co.export(&restored);
    co.assert_matches_base("export of the restore");
}

/// (3) An uncommitted human edit to `c.txt` and an untracked human `.txt` file, neither ever
/// touched by SACE, survive repeated surgical export + revert of `a.txt` byte for byte.
#[test]
fn unrelated_human_edits_survive_repeated_export_and_revert() {
    let mut co = Checkout::new("human-edits");
    write_files(
        &co.repo,
        &[("c.txt", C_HUMAN), (HUMAN_FILE, HUMAN_UNTRACKED)],
    );
    co.assert_human_edits_intact("before any export");
    for round in 1..=3 {
        let ctx = format!("round {round}");
        let a_edit = format!("alpha\nshared line, round {round}\nend of a\n");
        let edited = co.sace_commit(&tree(&[("a.txt", a_edit.as_str())], &[]));
        co.export(&edited);
        assert_eq!(
            co.status(),
            [" M a.txt", " M c.txt", "?? human/untracked.txt"],
            "{ctx}: edit"
        );
        assert_eq!(co.read("a.txt"), a_edit, "{ctx}: edit");
        co.assert_human_edits_intact(&ctx);

        let reverted = co.sace_commit(&base_files());
        co.assert_equals_base_in_sace(&reverted, &ctx);
        co.export(&reverted);
        assert_eq!(
            co.status(),
            [" M c.txt", "?? human/untracked.txt"],
            "{ctx}: only the human edits may remain after the revert"
        );
        assert_eq!(co.read("a.txt"), A_BASE, "{ctx}: revert");
        assert_eq!(co.read("d.txt"), D_BASE, "{ctx}: revert");
        co.assert_human_edits_intact(&ctx);
    }
}

/// (4) Several edit -> export -> re-edit -> export -> revert -> export cycles (edits, a new file
/// and a deleted base file together) stay consistent and leave no untracked metadata behind.
#[test]
fn edit_reedit_revert_cycles_stay_consistent_and_leave_no_metadata() {
    let mut co = Checkout::new("cycles");
    for round in 1..=4 {
        let ctx = format!("round {round}");
        let a_first = format!("alpha\nround {round} first edit\nend of a\n");
        let b_text = format!("bravo, round {round}\n");
        let first = co.sace_commit(&tree(
            &[("a.txt", a_first.as_str()), (B_PATH, b_text.as_str())],
            &["d.txt"],
        ));
        co.export(&first);
        assert_eq!(
            co.status(),
            [" D d.txt", " M a.txt", "?? notes/new/b.txt"],
            "{ctx}: first edit"
        );
        assert_eq!(co.read("a.txt"), a_first, "{ctx}: first edit");
        assert_eq!(co.read(B_PATH), b_text, "{ctx}: first edit");
        assert!(!co.exists("d.txt"), "{ctx}: first edit");

        // Re-edit on top, no revert in between: new `a.txt`, `b.txt` kept, `d.txt` back to base.
        let a_second = format!("alpha\nround {round} SECOND edit\nend of a\n");
        let second = co.sace_commit(&tree(
            &[("a.txt", a_second.as_str()), (B_PATH, b_text.as_str())],
            &[],
        ));
        co.export(&second);
        assert_eq!(
            co.status(),
            [" M a.txt", "?? notes/new/b.txt"],
            "{ctx}: second edit"
        );
        assert_eq!(co.read("a.txt"), a_second, "{ctx}: second edit");
        assert_eq!(co.read(B_PATH), b_text, "{ctx}: second edit");
        assert_eq!(co.read("d.txt"), D_BASE, "{ctx}: second edit");

        // Full revert to base.
        let reverted = co.sace_commit(&base_files());
        co.assert_equals_base_in_sace(&reverted, &ctx);
        co.export(&reverted);
        co.assert_matches_base(&format!("{ctx}: revert"));
    }
}

/// Guard for the documented contract: advancing `base_ref` to the last exported commit (so
/// `base_dir` matches it) already restored reverts before #94 and must keep doing so.
#[test]
fn advancing_base_to_the_last_exported_commit_still_restores_reverts() {
    let mut co = Checkout::new("advancing-base");
    let a_edit = "alpha\nedited, then exported with an advancing base\nend of a\n";
    let edited = co.sace_commit(&tree(&[("a.txt", a_edit), (B_PATH, "bravo\n")], &["d.txt"]));
    co.export(&edited);
    assert_eq!(co.status(), [" D d.txt", " M a.txt", "?? notes/new/b.txt"]);

    let reverted = co.sace_commit(&base_files());
    co.export_from(&edited, &reverted);
    co.assert_matches_base("advancing-base revert");
}

#[test]
fn pull_only_advances_the_configured_git_checkout() {
    use sace_engine::{MemoryStore, ObjectStore};
    use sace_git::{PullOptions, WorktreeSync, pull_from_git_advancing_worktree};

    let co = Checkout::new("pull-branch");
    git(&co.repo, &["branch", "-M", "main"]);
    git(
        &co.repo,
        &[
            "remote",
            "add",
            "origin",
            "https://example.invalid/repo.git",
        ],
    );
    let base = git(&co.repo, &["rev-parse", "HEAD"]);
    git(&co.repo, &["commit", "--allow-empty", "-qm", "upstream"]);
    let upstream = git(&co.repo, &["rev-parse", "HEAD"]);
    git(
        &co.repo,
        &["update-ref", "refs/remotes/origin/main", upstream.trim()],
    );
    git(&co.repo, &["reset", "--hard", base.trim()]);
    git(&co.repo, &["switch", "-qc", "feature"]);

    let mut store = MemoryStore::default();
    let snapshot = store.put_snapshot(co.base.clone()).unwrap();
    let root = store
        .put_commit(sace_model::Commit::new(
            vec![],
            snapshot,
            "import",
            0,
            BTreeSet::new(),
        ))
        .unwrap();
    store.cas_ref("main", None, root.clone()).unwrap();
    store.record_git_sha(base.trim(), &root).unwrap();
    let opts = PullOptions {
        from: Some(base.trim()),
        fetch: false,
        ..PullOptions::default()
    };
    let pull =
        pull_from_git_advancing_worktree(&mut store, &co.adapter, &co.repo, &opts, "main").unwrap();
    assert!(pull.merged);
    assert!(matches!(pull.worktree, Some(WorktreeSync::Skipped { .. })));
    assert_eq!(git(&co.repo, &["rev-parse", "HEAD"]), base);

    git(&co.repo, &["tag", "main", base.trim()]);
    git(&co.repo, &["switch", "-q", "main"]);
    let pull =
        pull_from_git_advancing_worktree(&mut store, &co.adapter, &co.repo, &opts, "main").unwrap();
    assert!(matches!(pull.worktree, Some(WorktreeSync::Advanced { .. })));
    assert_eq!(git(&co.repo, &["rev-parse", "HEAD"]), upstream);
}

#[test]
fn local_pr_reexport_replaces_only_its_own_branch() {
    use sace_engine::{MemoryStore, ObjectStore};
    use sace_git::pr::{ExportPrRequest, GitTarget, export_pr};
    use sace_model::Commit;

    let mut co = Checkout::new("local-pr");
    let remote = co.root.join("remote.git");
    fs::create_dir(&remote).unwrap();
    git(&remote, &["init", "-q", "--bare"]);
    git(
        &co.repo,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(&co.repo, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    git(&co.repo, &["branch", "-M", "main"]);
    let base = git(&co.repo, &["rev-parse", "HEAD"]);
    let branch = "sace/test-pr";
    let request = ExportPrRequest {
        branch_prefix: Some(branch.into()),
        ..ExportPrRequest::default()
    };

    let mut store = MemoryStore::default();
    let snapshot = store.put_snapshot(co.base.clone()).unwrap();
    let root = store
        .put_commit(Commit::new(vec![], snapshot, "import", 0, BTreeSet::new()))
        .unwrap();
    store.cas_ref("main", None, root.clone()).unwrap();
    store.record_git_sha(base.trim(), &root).unwrap();
    let mut last = root;
    let mut default_branches = BTreeSet::new();
    for (sequence, text) in ["first export\n", "second export\n"]
        .into_iter()
        .enumerate()
    {
        let selected = co.sace_commit(&tree(&[("a.txt", text)], &[]));
        let symbol = selected.symbols.get("sym_wf_a_txt").unwrap().clone();
        let snapshot = store.put_snapshot(selected).unwrap();
        let next = store
            .put_commit(Commit::new(
                vec![last.clone()],
                snapshot,
                "agent",
                u64::try_from(sequence).unwrap() + 1,
                BTreeSet::from([symbol.symbol_id.clone()]),
            ))
            .unwrap();
        store.cas_ref("main", Some(&last), next.clone()).unwrap();
        last = next;
        if sequence == 0 {
            git(&co.repo, &["switch", "-qc", branch]);
            git(
                &co.repo,
                &["commit", "--allow-empty", "-qm", "foreign branch"],
            );
            let foreign = git(&co.repo, &["rev-parse", "HEAD"]);
            git(&co.repo, &["switch", "-q", "main"]);
            assert!(
                export_pr(
                    &mut store,
                    &co.adapter,
                    &co.repo,
                    &request,
                    &GitTarget::default()
                )
                .is_err()
            );
            assert!(
                store
                    .lookup_export_provenance(&symbol.symbol_id, &symbol.version_hash)
                    .unwrap()
                    .is_none()
            );
            assert_eq!(git(&co.repo, &["rev-parse", branch]), foreign);
            git(&co.repo, &["branch", "-D", branch]);
        }
        let report = export_pr(
            &mut store,
            &co.adapter,
            &co.repo,
            &request,
            &GitTarget::default(),
        )
        .unwrap();
        assert_eq!(report.slices.len(), 1);
        let dry_run = ExportPrRequest {
            dry_run: true,
            ..ExportPrRequest::default()
        };
        let default = export_pr(
            &mut store,
            &co.adapter,
            &co.repo,
            &dry_run,
            &GitTarget::default(),
        )
        .unwrap();
        assert!(default_branches.insert(default.slices[0].branch.clone()));
        assert_eq!(git(&co.repo, &["show", &format!("{branch}:a.txt")]), text);
        assert!(report.receipts_recorded > 0);
        assert_eq!(git(&co.repo, &["rev-parse", "HEAD"]), base);
    }
}

#[test]
fn bridge_git_ignores_inherited_checkout_environment() {
    const TEST_ROOT: &str = "SACE_TEST_219_GIT_ENV_ROOT";
    if let Some(root) = std::env::var_os(TEST_ROOT) {
        let changes = sace_git::git_changed_files(Path::new(&root), "HEAD", None).unwrap();
        assert_eq!(changes.modified, ["a.txt"]);
        return;
    }

    let co = Checkout::new("hostile-git-env");
    write_files(&co.repo, &[("a.txt", "modified\n")]);
    let output = sace_host::command(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "bridge_git_ignores_inherited_checkout_environment",
            "--nocapture",
        ])
        .env(TEST_ROOT, &co.repo)
        .env("GIT_DIR", co.root.join("missing-git-dir"))
        .env("GIT_WORK_TREE", &co.root)
        .env("GIT_INDEX_FILE", co.root.join("outer-index"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn export_honors_the_source_identity_and_signing_config() {
    use sace_engine::{MemoryStore, ObjectStore};
    use sace_git::pr::{ExportPrRequest, GitTarget, export_pr};
    use sace_model::Commit;

    let mut co = Checkout::new("source-config");
    let remote = co.root.join("remote.git");
    fs::create_dir(&remote).unwrap();
    git(&remote, &["init", "-q", "--bare"]);
    git(
        &co.repo,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(&co.repo, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    git(&co.repo, &["config", "user.name", "Source Identity"]);
    git(
        &co.repo,
        &["config", "user.email", "source@example.invalid"],
    );
    let base = git(&co.repo, &["rev-parse", "HEAD"]);

    let mut store = MemoryStore::default();
    let snapshot = store.put_snapshot(co.base.clone()).unwrap();
    let root = store
        .put_commit(Commit::new(vec![], snapshot, "import", 0, BTreeSet::new()))
        .unwrap();
    store.record_git_sha(base.trim(), &root).unwrap();
    let snapshot = co.sace_commit(&tree(&[("a.txt", "exported change\n")], &[]));
    let id = store.put_snapshot(snapshot).unwrap();
    let head = store
        .put_commit(Commit::new(vec![root], id, "agent", 1, BTreeSet::new()))
        .unwrap();
    store.cas_ref("main", None, head).unwrap();

    let request = ExportPrRequest::default();
    let target = GitTarget::default();
    let export = export_pr(&mut store, &co.adapter, &co.repo, &request, &target).unwrap();
    assert_eq!(
        git(
            &co.repo,
            &[
                "show",
                "-s",
                "--format=%an <%ae>",
                &export.slices[0].git_sha
            ]
        )
        .trim(),
        "Source Identity <source@example.invalid>"
    );

    git(&co.repo, &["config", "commit.gpgSign", "true"]);
    git(
        &co.repo,
        &["config", "gpg.program", "nonexistent-test-signer"],
    );
    let error = export_pr(&mut store, &co.adapter, &co.repo, &request, &target)
        .expect_err("the configured signer could not sign");
    assert!(
        error.to_string().contains("nonexistent-test-signer"),
        "{error}"
    );
}

#[test]
fn pull_fetches_the_exact_branch_without_rewriting_remote_tracking_refs() {
    use sace_engine::{MemoryStore, ObjectStore};
    use sace_git::{PullOptions, pull_from_git};

    let co = Checkout::new("narrow-fetch");
    let remote = co.root.join("remote.git");
    fs::create_dir(&remote).unwrap();
    git(&remote, &["init", "-q", "--bare"]);
    git(
        &co.repo,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(
        &co.repo,
        &[
            "push",
            "-q",
            "origin",
            "HEAD:refs/heads/main",
            "HEAD:refs/heads/other",
        ],
    );
    let base = git(&co.repo, &["rev-parse", "HEAD"]);
    git(
        &co.repo,
        &[
            "config",
            "remote.origin.fetch",
            "+refs/heads/other:refs/remotes/origin/other",
        ],
    );
    git(&co.repo, &["commit", "--allow-empty", "-qm", "teammate"]);
    git(&co.repo, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    let upstream = git(&co.repo, &["rev-parse", "HEAD"]);
    assert_eq!(git(&co.repo, &["rev-parse", "origin/main"]), base);

    let mut store = MemoryStore::default();
    let snapshot = store.put_snapshot(co.base.clone()).unwrap();
    let root = store
        .put_commit(sace_model::Commit::new(
            vec![],
            snapshot,
            "import",
            0,
            BTreeSet::new(),
        ))
        .unwrap();
    store.cas_ref("main", None, root.clone()).unwrap();
    store.record_git_sha(base.trim(), &root).unwrap();
    let opts = PullOptions {
        from: Some(base.trim()),
        ..PullOptions::default()
    };

    let report = pull_from_git(&mut store, &co.adapter, &co.repo, &opts).unwrap();
    assert_eq!(report.sync.git_to, upstream.trim());
    assert_eq!(git(&co.repo, &["rev-parse", "origin/main"]), base);

    let stale = PullOptions {
        from: None,
        fetch: false,
        ..opts
    };
    let error = pull_from_git(&mut store, &co.adapter, &co.repo, &stale).unwrap_err();
    assert!(
        error.to_string().contains("older than the cursor"),
        "{error}"
    );
}

#[test]
fn git_changes_exclude_submodule_pointers_and_tombstone_replaced_files() {
    let co = Checkout::new("gitlink-diff");
    let base = git(&co.repo, &["rev-parse", "HEAD"]);
    for path in ["submodule", "a.txt"] {
        git(
            &co.repo,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{},{}", base.trim(), path),
            ],
        );
    }
    git(&co.repo, &["commit", "-qm", "record gitlinks"]);
    let changes = sace_git::git_changed_files(&co.repo, base.trim(), Some("HEAD")).unwrap();
    assert!(changes.added.is_empty());
    assert!(changes.modified.is_empty());
    assert_eq!(changes.deleted, ["a.txt"]);
}

#[test]
fn pr_reexport_checks_the_push_url_when_it_differs_from_fetch() {
    use sace_engine::{MemoryStore, ObjectStore};
    use sace_git::GitBridgeError;
    use sace_git::pr::{ExportPrRequest, GitTarget, PrExportHost, export_pr_with_host};
    use std::cell::RefCell;

    struct Host {
        store: MemoryStore,
        in_store: bool,
        credentials_requested: RefCell<Vec<String>>,
    }
    impl PrExportHost for Host {
        fn with_store<R>(&mut self, operation: impl FnOnce(&mut dyn ObjectStore) -> R) -> R {
            assert!(!self.in_store);
            self.in_store = true;
            let result = operation(&mut self.store);
            self.in_store = false;
            result
        }

        fn configure_git(&self, url: &str, _command: &mut Command) -> Result<(), GitBridgeError> {
            assert!(
                !self.in_store,
                "transport for {url} ran while the store was held"
            );
            self.credentials_requested.borrow_mut().push(url.to_owned());
            Ok(())
        }
    }
    use sace_model::Commit;

    let mut co = Checkout::new("triangular-export");
    let remote = co.root.join("remote.git");
    let fork = co.root.join("fork.git");
    for bare in [&remote, &fork] {
        fs::create_dir(bare).unwrap();
        git(bare, &["init", "-q", "--bare"]);
    }
    git(
        &co.repo,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(&co.repo, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    git(
        &co.repo,
        &[
            "remote",
            "set-url",
            "--push",
            "origin",
            fork.to_str().unwrap(),
        ],
    );
    let base = git(&co.repo, &["rev-parse", "HEAD"]);
    let mut store = MemoryStore::default();
    let snapshot = store.put_snapshot(co.base.clone()).unwrap();
    let root = store
        .put_commit(Commit::new(vec![], snapshot, "import", 0, BTreeSet::new()))
        .unwrap();
    store.record_git_sha(base.trim(), &root).unwrap();
    let snapshot = co.sace_commit(&tree(&[("a.txt", "exported change\n")], &[]));
    let id = store.put_snapshot(snapshot).unwrap();
    let head = store
        .put_commit(Commit::new(vec![root], id, "agent", 1, BTreeSet::new()))
        .unwrap();
    store.cas_ref("main", None, head).unwrap();

    let request = ExportPrRequest {
        push: true,
        ..ExportPrRequest::default()
    };
    let target = GitTarget::default();
    let mut host = Host {
        store,
        in_store: false,
        credentials_requested: RefCell::new(Vec::new()),
    };
    let (first, ()) = export_pr_with_host(
        &mut host,
        &co.adapter,
        &co.repo,
        &request,
        &target,
        None,
        |_, _| Ok(((), None)),
    )
    .unwrap();
    let update = ExportPrRequest {
        title: Some("Updated export".into()),
        ..request
    };
    let (second, ()) = export_pr_with_host(
        &mut host,
        &co.adapter,
        &co.repo,
        &update,
        &target,
        None,
        |_, _| Ok(((), None)),
    )
    .unwrap();
    let urls = host.credentials_requested.into_inner();
    assert!(urls.iter().any(|url| Path::new(url) == remote));
    assert!(urls.iter().any(|url| Path::new(url) == fork));
    let branch = &second.slices[0].branch;
    assert_eq!(&first.slices[0].branch, branch);
    assert_ne!(first.slices[0].git_sha, second.slices[0].git_sha);
    assert_eq!(
        git(&fork, &["rev-parse", branch]).trim(),
        second.slices[0].git_sha
    );
    assert!(!git(&remote, &["show-ref", "--heads"]).contains(branch));
}

#[test]
fn git_normalized_pr_export_reports_no_slices_or_receipts() {
    use sace_engine::{MemoryStore, ObjectStore};
    use sace_git::pr::{ExportPrRequest, GitTarget, export_pr};
    use sace_model::Commit;

    let mut co = Checkout::new("normalized-export");
    write_files(
        &co.repo,
        &[(".gitattributes", "a.txt ident\n"), ("a.txt", "$Id$\n")],
    );
    git(&co.repo, &["add", "-A"]);
    git(&co.repo, &["commit", "-qm", "set ident attributes"]);
    let remote = co.root.join("remote.git");
    fs::create_dir(&remote).unwrap();
    git(&remote, &["init", "-q", "--bare"]);
    git(
        &co.repo,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(&co.repo, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    let base = git(&co.repo, &["rev-parse", "HEAD"]);

    let mut store = MemoryStore::default();
    let imported = co.adapter.import_repo(co.repo.to_str().unwrap()).unwrap();
    let snapshot = store.put_snapshot(imported).unwrap();
    let root = store
        .put_commit(Commit::new(vec![], snapshot, "import", 0, BTreeSet::new()))
        .unwrap();
    store.record_git_sha(base.trim(), &root).unwrap();
    let snapshot = co.sace_commit(&tree(&[("a.txt", "$Id: exported $\n")], &[]));
    let id = store.put_snapshot(snapshot).unwrap();
    let head = store
        .put_commit(Commit::new(vec![root], id, "agent", 1, BTreeSet::new()))
        .unwrap();
    store.cas_ref("main", None, head).unwrap();

    let export = export_pr(
        &mut store,
        &co.adapter,
        &co.repo,
        &ExportPrRequest::default(),
        &GitTarget::default(),
    )
    .unwrap();
    assert!(export.slices.is_empty());
    assert_eq!(export.receipts_recorded, 0);
}

#[test]
fn sync_rejects_an_id_already_owned_by_another_path() {
    use sace_engine::{MemoryStore, ObjectStore};

    let checkout = Checkout::new("sync-collision");
    let mut store = MemoryStore::new();
    let baseline = WholeFileAdapter::build(&[("a/b.txt".into(), "original\n".into())]);
    let snapshot = store.put_snapshot(baseline).unwrap();
    let commit = sace_model::Commit::new(vec![], snapshot, "seed", 0, BTreeSet::new());
    let commit_id = store.put_commit(commit).unwrap();
    store.cas_ref("main", None, commit_id).unwrap();
    let original = store.get_ref("main").unwrap();
    write_files(&checkout.repo, &[("a_b.txt", "collides with a/b.txt\n")]);
    let error = sace_git::sync_from_git(
        &mut store,
        &checkout.adapter,
        &checkout.repo,
        "HEAD",
        None,
        "main",
        None,
    )
    .unwrap_err();
    assert!(error.to_string().contains("already belongs to `a/b.txt`"));
    assert_eq!(store.get_ref("main").unwrap(), original);
}

#[test]
fn sync_preserves_skipped_files_but_retires_git_deletions() {
    use sace_engine::{MemoryStore, ObjectStore};

    let checkout = Checkout::new("sync-skipped");
    let mut store = MemoryStore::new();
    let snapshot = store.put_snapshot(checkout.base.clone()).unwrap();
    let commit = sace_model::Commit::new(vec![], snapshot, "seed", 0, BTreeSet::new());
    let commit_id = store.put_commit(commit).unwrap();
    store.cas_ref("main", None, commit_id).unwrap();
    fs::write(checkout.repo.join("a.txt"), [0xff]).unwrap();
    git(&checkout.repo, &["rm", "-q", "d.txt"]);

    let report = sace_git::sync_from_git(
        &mut store,
        &checkout.adapter,
        &checkout.repo,
        "HEAD",
        None,
        "main",
        None,
    )
    .unwrap();
    let commit = store.get_commit(&store.get_ref("main").unwrap()).unwrap();
    let synced = store.get_snapshot(&commit.snapshot_id).unwrap();
    assert_eq!(report.changes.modified, ["a.txt"]);
    assert_eq!(report.changes.deleted, ["d.txt"]);
    assert_eq!(
        synced.containers["ctr_wf_a_txt"],
        checkout.base.containers["ctr_wf_a_txt"]
    );
    assert_eq!(
        synced.symbols["sym_wf_a_txt"],
        checkout.base.symbols["sym_wf_a_txt"]
    );
    assert!(!synced.containers.contains_key("ctr_wf_d_txt"));
    assert!(!synced.symbols["sym_wf_d_txt"].alive);
}

#[test]
fn pinned_sync_matches_a_fresh_import_when_a_text_file_becomes_opaque() {
    use sace_engine::{MemoryStore, ObjectStore};

    let checkout = Checkout::new("sync-pinned-opaque");
    let from = git(&checkout.repo, &["rev-parse", "HEAD"]);
    let mut store = MemoryStore::new();
    let snapshot = store.put_snapshot(checkout.base.clone()).unwrap();
    let commit = sace_model::Commit::new(vec![], snapshot, "seed", 0, BTreeSet::new());
    let commit_id = store.put_commit(commit).unwrap();
    store.record_git_sha(&from, &commit_id).unwrap();
    store
        .record_git_checkout_provenance(&commit_id, &from, "")
        .unwrap();
    store.cas_ref("main", None, commit_id).unwrap();

    fs::write(checkout.repo.join("a.txt"), [0xff]).unwrap();
    git(&checkout.repo, &["add", "a.txt"]);
    git(
        &checkout.repo,
        &["commit", "-qm", "replace text with opaque bytes"],
    );
    let to = git(&checkout.repo, &["rev-parse", "HEAD"]);
    let fresh = checkout
        .adapter
        .import_files(
            checkout.repo.to_str().unwrap(),
            &["a.txt".into(), "c.txt".into(), "d.txt".into()],
        )
        .unwrap();

    let report = sace_git::sync_from_git(
        &mut store,
        &checkout.adapter,
        &checkout.repo,
        from.trim(),
        Some(to.trim()),
        "main",
        None,
    )
    .unwrap();
    let synced = store.get_snapshot(&report.snapshot_id).unwrap();
    assert_eq!(
        report.containers_removed,
        BTreeSet::from(["ctr_wf_a_txt".into()])
    );
    assert_eq!(synced.containers, fresh.containers);
    assert_eq!(
        synced.live_symbols().collect::<Vec<_>>(),
        fresh.live_symbols().collect::<Vec<_>>()
    );
    assert!(sace_git::checkout_matches_commit(
        &checkout.repo,
        &store,
        &report.head_commit_id,
        Some(to.trim()),
    ));
}

#[test]
fn pinned_nested_sync_reconciles_ancestor_attributes() {
    use sace_adapter_md::MarkdownAdapter;
    use sace_engine::{MemoryStore, ObjectStore};

    let scratch = sace_host::ScratchDir::new("sync-ancestor-attributes").unwrap();
    let repo = scratch.path();
    let registered = repo.join("parent/nested");
    let registered_str = registered.to_str().unwrap();
    let file = "parent/nested/a.md";
    let adapter = MarkdownAdapter::new();
    git(repo, &["init", "-q", "--template="]);
    git(repo, &["config", "core.autocrlf", "false"]);
    write_files(repo, &[(file, "# Guide\n")]);
    git(repo, &["add", "--", file]);
    git(repo, &["commit", "-qm", "baseline"]);

    let mut previous = git(repo, &["rev-parse", "HEAD"]).trim().to_owned();
    let mut store = MemoryStore::new();
    let baseline = adapter.import_repo(registered_str).unwrap();
    assert_eq!(baseline.containers.len(), 1);
    let snapshot = store.put_snapshot(baseline).unwrap();
    let commit = store
        .put_commit(sace_model::Commit::new(
            vec![],
            snapshot,
            "seed",
            0,
            BTreeSet::new(),
        ))
        .unwrap();
    store.record_git_sha(&previous, &commit).unwrap();
    store
        .record_git_checkout_provenance(&commit, &previous, "parent/nested/")
        .unwrap();
    store.cas_ref("main", None, commit).unwrap();

    let mut check_sync = |message, has_source, expected_full_reconcile, expected_containers| {
        git(repo, &["commit", "-qm", message]);
        if has_source {
            // Recreate the file with the current attributes and refresh its index stat record.
            fs::remove_file(repo.join(file)).unwrap();
            git(repo, &["checkout-index", "--index", "--", file]);
        } else {
            // Registration keeps a real working directory even when the pin contains none.
            fs::create_dir_all(&registered).unwrap();
        }
        let target = git(repo, &["rev-parse", "HEAD"]).trim().to_owned();
        let fresh = adapter.import_repo(registered_str).unwrap();
        assert_eq!(fresh.containers.len(), expected_containers, "{message}");
        let report = sace_git::sync_from_git(
            &mut store,
            &adapter,
            &registered,
            &previous,
            Some(&target),
            "main",
            None,
        )
        .unwrap();
        let synced = store.get_snapshot(&report.snapshot_id).unwrap();
        assert_eq!(
            synced.containers.keys().collect::<Vec<_>>(),
            fresh.containers.keys().collect::<Vec<_>>(),
            "{message}"
        );
        assert_eq!(
            report.reconciled_entire_tree, expected_full_reconcile,
            "{message}"
        );
        assert!(
            sace_git::checkout_matches_commit(
                &registered,
                &store,
                &report.head_commit_id,
                Some(&target),
            ),
            "{message}: status {:?}, provenance {:?}, expected Git {target}",
            git(
                repo,
                &[
                    "status",
                    "--porcelain",
                    "--untracked-files=normal",
                    "--no-renames"
                ]
            ),
            store
                .git_checkout_provenance(&report.head_commit_id)
                .unwrap(),
        );
        previous = target;
    };

    write_files(repo, &[("sibling/.gitattributes", "*.md text eol=crlf\n")]);
    git(repo, &["add", "--", "sibling/.gitattributes"]);
    check_sync("add unrelated rules", true, false, 1);
    write_files(
        repo,
        &[(
            ".gitattributes",
            "parent/nested/a.md working-tree-encoding=UTF-16LE\n",
        )],
    );
    git(repo, &["add", "--", ".gitattributes"]);
    check_sync("add root rules", true, true, 0);
    git(repo, &["mv", ".gitattributes", "parent/.gitattributes"]);
    write_files(
        repo,
        &[(
            "parent/.gitattributes",
            "nested/a.md working-tree-encoding=UTF-16LE\n",
        )],
    );
    git(repo, &["add", "--", "parent/.gitattributes"]);
    check_sync("move rules to intermediate ancestor", true, true, 0);
    git(repo, &["rm", "parent/.gitattributes"]);
    check_sync("remove intermediate rules", true, true, 1);

    git(repo, &["rm", "--", file]);
    write_files(repo, &[(".gitattributes", "*.md text eol=lf\n")]);
    git(repo, &["add", "--", ".gitattributes"]);
    check_sync("change rules and remove the last source", false, true, 0);
}

#[test]
fn clean_head_ignores_untracked_files_outside_registration_only() {
    let checkout = Checkout::new("clean-head");
    let registered = checkout.repo.join("project");
    fs::create_dir(&registered).unwrap();
    write_files(
        &checkout.repo,
        &[("scratch.txt", "outside the registration\n")],
    );

    assert!(sace_git::clean_head_sha(&checkout.repo).is_none());
    assert!(sace_git::clean_head_sha(&registered).is_some());
    write_files(&registered, &[("notes.txt", "would be imported\n")]);
    assert!(sace_git::clean_head_sha(&registered).is_none());
}

#[test]
fn subdirectory_slices_and_revert_ledger_use_the_registration_prefix() {
    let checkout = Checkout::new("subdir");
    let registered = checkout.repo.join("project");
    write_files(&registered, &[("a.txt", A_BASE)]);
    git(&checkout.repo, &["add", "project/a.txt"]);
    git(&checkout.repo, &["commit", "-qm", "subdirectory fixture"]);
    let base = WholeFileAdapter::build(&[("a.txt".into(), A_BASE.into())]);
    let target = WholeFileAdapter::build(&[("a.txt".into(), "changed\n".into())]);
    let plan = sace_engine::slice::plan_slices(&checkout.adapter, &base, &target, None).unwrap();

    let slices = sace_git::materialize_slices_git(
        &checkout.adapter,
        &plan,
        &base,
        &registered,
        "HEAD",
        "test-slice",
        "Subdirectory",
    )
    .unwrap();
    assert_eq!(slices.len(), 1);
    assert_eq!(
        git(&checkout.repo, &["show", "test-slice/1:project/a.txt"]),
        "changed\n"
    );
    assert_eq!(git(&checkout.repo, &["show", "test-slice/1:a.txt"]), A_BASE);

    export_surgical(&checkout.adapter, &base, &target, &registered, &registered).unwrap();
    let reverted =
        export_surgical(&checkout.adapter, &base, &base, &registered, &registered).unwrap();
    assert_eq!(reverted.files_restored, ["a.txt"]);
    assert_eq!(
        fs::read_to_string(registered.join("a.txt")).unwrap(),
        A_BASE
    );
}

#[test]
fn sync_uses_registration_line_endings_for_detached_commits() {
    use sace_engine::{MemoryStore, ObjectStore};

    let checkout = Checkout::new("sync-crlf");
    git(&checkout.repo, &["config", "core.autocrlf", "true"]);
    for text in ["first\r\n", "second\r\n"] {
        write_files(&checkout.repo, &[("a.txt", text)]);
        git(
            &checkout.repo,
            &["-c", "core.autocrlf=true", "add", "a.txt"],
        );
        git(&checkout.repo, &["commit", "-qm", "update CRLF file"]);
    }
    let (mut store, _) = MemoryStore::init_with_root(checkout.base.clone(), "main");
    for (from, to, body) in [
        ("HEAD~2", "HEAD~1", "first\r\n"),
        ("HEAD~1", "HEAD", "second\r\n"),
    ] {
        sace_git::sync_from_git(
            &mut store,
            &checkout.adapter,
            &checkout.repo,
            from,
            Some(to),
            "main",
            None,
        )
        .unwrap();
        let commit = store.get_commit(&store.get_ref("main").unwrap()).unwrap();
        let imported = store.get_snapshot(&commit.snapshot_id).unwrap();
        assert_eq!(imported.symbols["sym_wf_a_txt"].body, body);
    }
}

#[test]
fn full_projection_keeps_the_base_checkout_line_endings() {
    struct WholeProjectionWholeFile(WholeFileAdapter);
    impl LanguageAdapter for WholeProjectionWholeFile {
        fn language(&self) -> &str {
            self.0.language()
        }
        fn soundness_mode(&self) -> SoundnessMode {
            self.0.soundness_mode()
        }
        fn compute_derived_writes(
            &self,
            s: &Snapshot,
            w: &BTreeMap<SymbolId, SymbolVersion>,
        ) -> BTreeMap<SymbolId, SymbolVersion> {
            self.0.compute_derived_writes(s, w)
        }
        fn classify_compat(&self, old: &Contract, new: &Contract) -> CompatClass {
            self.0.classify_compat(old, new)
        }
        fn impacted(&self, s: &Snapshot, t: &SymbolId) -> BTreeSet<SymbolId> {
            self.0.impacted(s, t)
        }
        fn validate_scoped(
            &self,
            s: &Snapshot,
            c: &BTreeSet<SymbolId>,
        ) -> Result<(), Vec<Diagnostic>> {
            self.0.validate_scoped(s, c)
        }
        fn project_container(
            &self,
            s: &Snapshot,
            c: &ContainerId,
        ) -> Result<ProjectedContainer, String> {
            self.0.project_container(s, c)
        }
        fn splice_policy(&self, _language: &str) -> sace_engine::SplicePolicy {
            sace_engine::SplicePolicy::WholeProjection
        }
    }

    // #307: a drifted base snapshot must fail closed on splice miss instead of silently
    // overwriting the existing file via full projection.
    let checkout = Checkout::new("projection-eol");
    let target = WholeFileAdapter::build(&[("a.txt".into(), "changed\r\nlast\r\n".into())]);
    let drifted_base =
        WholeFileAdapter::build(&[("a.txt".into(), "different snapshot\r\n".into())]);
    let err = export_surgical(
        &checkout.adapter,
        &drifted_base,
        &target,
        &checkout.repo,
        &checkout.repo,
    )
    .expect_err("drifted base must fail closed instead of clobbering a.txt");
    assert!(err.to_string().contains("a.txt"), "{err}");
    assert_eq!(checkout.read("a.txt"), A_BASE);

    // Non-drifted WholeProjection adapter preserves checkout line endings (LF on disk vs CRLF
    // in projected snapshot) cleanly.
    let crlf_base = WholeFileAdapter::build(&[("a.txt".into(), A_BASE.replace('\n', "\r\n"))]);
    let report = export_surgical(
        &WholeProjectionWholeFile(WholeFileAdapter),
        &crlf_base,
        &target,
        &checkout.repo,
        &checkout.repo,
    )
    .expect("matching WholeProjection preserves checkout line endings");
    assert_eq!(report.full_projection, ["a.txt"]);
    assert_eq!(checkout.read("a.txt"), "changed\nlast\n");
}

#[test]
fn worktree_file_list_obeys_nested_ignore_exclude_and_repo_boundaries() {
    let checkout = Checkout::new("file-list");
    write_files(
        &checkout.repo,
        &[
            ("pkg/.gitignore", "*.css\n!keep.css\n"),
            ("pkg/discard.css", "ignored\n"),
            ("pkg/keep.css", "listed\n"),
            ("pkg/private.json", "ignored\n"),
            ("pkg/nested/untouched.md", "# Nested\n"),
        ],
    );
    fs::write(checkout.repo.join(".git/info/exclude"), "private.json\n").unwrap();
    git(&checkout.repo.join("pkg/nested"), &["init", "-q"]);
    let paths = sace_git::worktree_file_list(&checkout.repo.join("pkg"))
        .unwrap()
        .unwrap();
    assert_eq!(paths, [".gitignore", "keep.css"]);
}

#[cfg(unix)]
#[test]
fn network_git_enforces_the_configured_deadline() {
    const TEST_ROOT: &str = "SACE_TEST_219_GIT_TIMEOUT_ROOT";
    if let Some(root) = std::env::var_os(TEST_ROOT) {
        let error = sace_git::pr::fetch_branch(Path::new(&root), "origin", "main", |_, _| Ok(()))
            .expect_err("the test SSH process does not finish by the deadline");
        assert!(
            error.to_string().contains("timed out after 35 ms"),
            "{error}"
        );
        return;
    }

    let co = Checkout::new("git-timeout");
    git(
        &co.repo,
        &["remote", "add", "origin", "ssh://example.invalid/repo"],
    );
    let output = sace_host::command(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "network_git_enforces_the_configured_deadline",
            "--nocapture",
        ])
        .env(TEST_ROOT, &co.repo)
        .env("SACE_GIT_TIMEOUT_MS", "35")
        .env("GIT_SSH_COMMAND", "sleep 2 #")
        .env("GIT_SSH_VARIANT", "simple")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(unix)]
#[test]
fn surgical_export_refuses_symlinks_in_the_destination() {
    let checkout = Checkout::new("export-symlink");
    let outside = checkout.root.join("outside.txt");
    fs::write(&outside, A_BASE).unwrap();
    let link = checkout.repo.join("a.txt");
    fs::remove_file(&link).unwrap();
    sace_host::link_any(&outside, &link).unwrap();
    let mut target = checkout.base.clone();
    let changed = target.symbols.get_mut("sym_wf_a_txt").unwrap();
    changed.body = "changed\n".into();
    changed.rehash();
    target.compute_id();

    let result = export_surgical(
        &checkout.adapter,
        &checkout.base,
        &target,
        &checkout.repo,
        &checkout.repo,
    );
    assert!(result.unwrap_err().to_string().contains("symlink"));
    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read_to_string(&outside).unwrap(), A_BASE);
}

#[cfg(windows)]
#[test]
fn windows_slice_materialization_accepts_long_paths() {
    let checkout = Checkout::new("long-path");
    let path = format!("{}a.txt", "directory-with-a-long-name-segment/".repeat(8));
    write_files(&checkout.repo, &[(&path, A_BASE)]);
    git(
        &checkout.repo,
        &["-c", "core.longpaths=true", "add", "--", &path],
    );
    git(
        &checkout.repo,
        &[
            "-c",
            "core.longpaths=true",
            "commit",
            "-qm",
            "long path fixture",
        ],
    );
    let base = WholeFileAdapter::build(&[(path.clone(), A_BASE.into())]);
    let target = WholeFileAdapter::build(&[(path.clone(), "changed\n".into())]);
    let plan = sace_engine::slice::plan_slices(&checkout.adapter, &base, &target, None).unwrap();

    let slices = sace_git::materialize_slices_git(
        &checkout.adapter,
        &plan,
        &base,
        &checkout.repo,
        "HEAD",
        "test-longpath",
        "Long path",
    )
    .unwrap();
    assert_eq!(slices[0].files_written, [path]);
}

#[test]
fn pr_export_requires_explicit_recovery_after_an_upstream_rewrite() {
    use sace_engine::{MemoryStore, ObjectStore};
    use sace_git::pr::{ExportPrRequest, GitTarget, export_pr};
    use sace_git::{PullOptions, pull_from_git};
    use sace_model::Commit;

    let co = Checkout::new("rewritten-pr-base");
    let remote = co.root.join("remote.git");
    fs::create_dir(&remote).unwrap();
    git(&remote, &["init", "-q", "--bare"]);
    git(
        &co.repo,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(
        &co.repo,
        &["commit", "--allow-empty", "-qm", "old upstream"],
    );
    let old_base = git(&co.repo, &["rev-parse", "HEAD"]);
    git(&co.repo, &["push", "-q", "origin", "HEAD:refs/heads/main"]);

    let mut store = MemoryStore::default();
    let snapshot = store.put_snapshot(co.base.clone()).unwrap();
    let root = store
        .put_commit(Commit::new(vec![], snapshot, "import", 0, BTreeSet::new()))
        .unwrap();
    store.cas_ref("main", None, root.clone()).unwrap();
    store.cas_ref("origin-main", None, root.clone()).unwrap();
    store
        .record_git_ref_cursor("origin-main", old_base.trim(), &root)
        .unwrap();

    git(&co.repo, &["reset", "--hard", "HEAD^"]);
    git(
        &co.repo,
        &["commit", "--allow-empty", "-qm", "rewritten upstream"],
    );
    git(
        &co.repo,
        &["push", "-q", "--force", "origin", "HEAD:refs/heads/main"],
    );
    let rewritten = git(&co.repo, &["rev-parse", "HEAD"]);
    let request = ExportPrRequest {
        dry_run: true,
        ..ExportPrRequest::default()
    };
    let target = GitTarget::default();
    let error = export_pr(&mut store, &co.adapter, &co.repo, &request, &target)
        .unwrap_err()
        .to_string();
    assert!(error.contains("pull_from_git"), "{error}");
    assert!(error.contains(old_base.trim()), "{error}");
    assert_eq!(store.get_ref("origin-main").unwrap(), root);
    assert_eq!(
        store.get_git_ref_cursor("origin-main").unwrap(),
        Some((old_base.trim().to_owned(), root))
    );

    let opts = PullOptions {
        from: Some(old_base.trim()),
        ..PullOptions::default()
    };
    pull_from_git(&mut store, &co.adapter, &co.repo, &opts).unwrap();
    let report = export_pr(&mut store, &co.adapter, &co.repo, &request, &target).unwrap();
    assert_eq!(report.base_git_sha, rewritten.trim());
}

#[test]
fn initial_pull_seeds_from_the_target_merge_base_on_a_feature_checkout() {
    use sace_engine::{MemoryStore, ObjectStore};
    use sace_git::{PullOptions, pull_from_git};
    use sace_model::Commit;

    let co = Checkout::new("initial-pull-on-feature");
    let branch_point = git(&co.repo, &["rev-parse", "HEAD"]);
    git(&co.repo, &["branch", "-M", "main"]);
    git(
        &co.repo,
        &[
            "remote",
            "add",
            "origin",
            "https://example.invalid/repo.git",
        ],
    );
    write_files(&co.repo, &[("upstream.txt", "upstream only\n")]);
    git(&co.repo, &["add", "upstream.txt"]);
    git(&co.repo, &["commit", "-qm", "upstream"]);
    let tip = git(&co.repo, &["rev-parse", "HEAD"]);
    git(
        &co.repo,
        &["update-ref", "refs/remotes/origin/main", tip.trim()],
    );
    git(&co.repo, &["switch", "-qc", "feature", branch_point.trim()]);
    write_files(&co.repo, &[("feature.txt", "feature only\n")]);
    git(&co.repo, &["add", "feature.txt"]);
    git(&co.repo, &["commit", "-qm", "feature"]);

    let mut store = MemoryStore::default();
    let snapshot = store.put_snapshot(co.base.clone()).unwrap();
    let base = store
        .put_commit(Commit::new(vec![], snapshot, "import", 0, BTreeSet::new()))
        .unwrap();
    store.cas_ref("main", None, base.clone()).unwrap();
    store.record_git_sha(branch_point.trim(), &base).unwrap();
    let opts = PullOptions {
        fetch: false,
        ..PullOptions::default()
    };
    let report = pull_from_git(&mut store, &co.adapter, &co.repo, &opts).unwrap();
    assert_eq!(report.sync.git_from, branch_point.trim());
    assert_eq!(report.sync.git_to, tip.trim());
    assert!(report.merged);
    let head = store.get_commit(&store.get_ref("main").unwrap()).unwrap();
    let snapshot = store.get_snapshot(&head.snapshot_id).unwrap();
    let paths: BTreeSet<&str> = snapshot
        .containers
        .values()
        .map(|container| container.path_meta.as_str())
        .collect();
    assert!(paths.contains("upstream.txt"));
    assert!(!paths.contains("feature.txt"));
}

#[test]
fn pr_reexport_rejects_unowned_commits_beneath_owned_tips() {
    use sace_engine::{MemoryStore, ObjectStore};
    use sace_git::pr::{ExportPrRequest, GitTarget, export_pr};
    use sace_model::Commit;

    let mut checkout = Checkout::new("pr-ownership-range");
    let remote = checkout.root.join("remote.git");
    fs::create_dir(&remote).unwrap();
    git(&remote, &["init", "-q", "--bare"]);
    git(
        &checkout.repo,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(
        &checkout.repo,
        &["push", "-q", "origin", "HEAD:refs/heads/main"],
    );
    let base = git(&checkout.repo, &["rev-parse", "HEAD"]);
    let mut store = MemoryStore::default();
    let snapshot = store.put_snapshot(checkout.base.clone()).unwrap();
    let root = store
        .put_commit(Commit::new(vec![], snapshot, "import", 0, BTreeSet::new()))
        .unwrap();
    store.record_git_sha(base.trim(), &root).unwrap();
    let selected = checkout.sace_commit(&tree(&[("a.txt", "exported change\n")], &[]));
    let snapshot = store.put_snapshot(selected).unwrap();
    let head = store
        .put_commit(Commit::new(
            vec![root],
            snapshot,
            "agent",
            1,
            BTreeSet::new(),
        ))
        .unwrap();
    store.cas_ref("main", None, head).unwrap();

    let request = ExportPrRequest {
        push: true,
        ..ExportPrRequest::default()
    };
    let target = GitTarget::default();
    let first = export_pr(
        &mut store,
        &checkout.adapter,
        &checkout.repo,
        &request,
        &target,
    )
    .unwrap();
    let slice = &first.slices[0];
    let branch = format!("refs/heads/{}", slice.branch);
    let message = git(&remote, &["show", "-s", "--format=%B", &slice.git_sha]);
    let tree = git(
        &remote,
        &["rev-parse", &format!("{}^{{tree}}", slice.git_sha)],
    );
    let human = git(
        &remote,
        &[
            "commit-tree",
            tree.trim(),
            "-p",
            base.trim(),
            "-m",
            "human edit",
        ],
    );
    let mut rejections = Vec::new();
    for merge in [false, true] {
        let mut args = vec![
            "commit-tree",
            tree.trim(),
            "-p",
            human.trim(),
            "-m",
            message.trim(),
        ];
        if merge {
            args.splice(2..2, ["-p", slice.git_sha.as_str()]);
        }
        let tip = git(&remote, &args);
        git(&remote, &["update-ref", &branch, tip.trim()]);
        let result = export_pr(
            &mut store,
            &checkout.adapter,
            &checkout.repo,
            &request,
            &target,
        );
        let current = git(&remote, &["rev-parse", &branch]);
        rejections.push((result.err().map(|error| error.to_string()), current == tip));
    }
    for (error, retained) in rejections {
        assert!(
            error.is_some_and(|message| message.contains(human.trim())),
            "expected the refusal to identify the human commit"
        );
        assert!(retained, "the existing remote tip must be retained");
    }
}

#[test]
fn stacked_pr_branch_names_survive_insertions_and_reordering() {
    use sace_engine::{MemoryStore, ObjectStore};
    use sace_git::pr::{ExportPrRequest, GitTarget, export_pr};
    use sace_model::Commit;

    let mut checkout = Checkout::new("stable-pr-slices");
    let remote = checkout.root.join("remote.git");
    fs::create_dir(&remote).unwrap();
    git(&remote, &["init", "-q", "--bare"]);
    git(
        &checkout.repo,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(
        &checkout.repo,
        &["push", "-q", "origin", "HEAD:refs/heads/main"],
    );
    let base = git(&checkout.repo, &["rev-parse", "HEAD"]);
    let mut store = MemoryStore::default();
    let snapshot = store.put_snapshot(checkout.base.clone()).unwrap();
    let root = store
        .put_commit(Commit::new(vec![], snapshot, "import", 0, BTreeSet::new()))
        .unwrap();
    store.record_git_sha(base.trim(), &root).unwrap();
    store.cas_ref("main", None, root.clone()).unwrap();

    let first_edits = [("a.txt", "first slice\n"), ("c.txt", "second slice\n")];
    let expanded_edits = [
        first_edits[0],
        first_edits[1],
        ("d.txt", "inserted slice\n"),
    ];
    let add_commit =
        |checkout: &mut Checkout, store: &mut MemoryStore, edits: &[(&str, &str)], parent: &str| {
            let changed = checkout.sace_commit(&tree(edits, &[]));
            let snapshot = store.put_snapshot(changed).unwrap();
            let seq = store.get_commit(parent).unwrap().seq + 1;
            let next = store
                .put_commit(Commit::new(
                    vec![parent.to_owned()],
                    snapshot,
                    "agent",
                    seq,
                    BTreeSet::new(),
                ))
                .unwrap();
            store.cas_ref("main", Some(parent), next.clone()).unwrap();
            next
        };
    let initial_head = add_commit(&mut checkout, &mut store, &first_edits, &root);
    let target = GitTarget::default();
    let export = |checkout: &Checkout, store: &mut MemoryStore, paths: &[&str]| {
        let request = ExportPrRequest {
            groups: Some(paths.iter().map(|path| vec![(*path).to_owned()]).collect()),
            push: true,
            stack: true,
            ..ExportPrRequest::default()
        };
        export_pr(store, &checkout.adapter, &checkout.repo, &request, &target)
            .unwrap()
            .slices
    };

    let first = export(&checkout, &mut store, &["a.txt", "c.txt"]);
    add_commit(&mut checkout, &mut store, &expanded_edits, &initial_head);
    let inserted = export(&checkout, &mut store, &["d.txt", "a.txt", "c.txt"]);
    let reordered = export(&checkout, &mut store, &["c.txt", "d.txt", "a.txt"]);

    assert_eq!(first.len(), 2);
    assert_eq!(inserted.len(), 3);
    assert_eq!(reordered.len(), 3);
    assert_eq!(inserted[1].branch, first[0].branch);
    assert_eq!(inserted[2].branch, first[1].branch);
    assert_eq!(reordered[0].branch, inserted[2].branch);
    assert_eq!(reordered[1].branch, inserted[0].branch);
    assert_eq!(reordered[2].branch, inserted[1].branch);
    assert_eq!(reordered[0].base_branch, target.branch);
    for pair in reordered.windows(2) {
        assert_eq!(pair[1].base_branch, pair[0].branch);
    }
    for slice in reordered {
        assert_eq!(
            git(&remote, &["rev-parse", &slice.branch]).trim(),
            slice.git_sha
        );
    }
}

/// #219 finding 25: a Git path that is not UTF-8 is reported with its escaped bytes instead of
/// being decoded lossily into U+FFFD and re-imported under a path that does not exist.
#[test]
fn changed_files_report_non_utf8_paths_instead_of_mangling_them() {
    use std::io::Write as _;
    use std::process::Stdio;

    let checkout = Checkout::new("non-utf8");
    let plumbing = |args: &[&str], input: &[u8]| {
        let mut child = sace_host::command("git")
            .arg("-C")
            .arg(&checkout.repo)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "git {args:?} failed");
        String::from_utf8(out.stdout).unwrap()
    };
    // Built through the index, so filesystems that reject raw-byte names (APFS, NTFS) run it too.
    let blob = plumbing(&["hash-object", "-w", "--stdin"], b"latin-1 name\n");
    let mut entry = format!("100644 {}\t", blob.trim()).into_bytes();
    entry.extend_from_slice(b"caf\xe9.txt\0");
    plumbing(&["update-index", "-z", "--index-info"], &entry);
    git(&checkout.repo, &["commit", "-qm", "latin-1 file name"]);

    let message = sace_git::git_changed_files(&checkout.repo, "HEAD~1", Some("HEAD"))
        .unwrap_err()
        .to_string();
    assert!(message.contains("caf\\xe9.txt"), "{message}");
    assert!(message.contains("not valid UTF-8"), "{message}");
    assert!(!message.contains('\u{FFFD}'), "{message}");
}

/// #219 finding 25: the registered prefix keeps its whitespace when a detached commit is read
/// from a temporary worktree (`--show-prefix` output was trimmed, dropping a leading space).
#[test]
fn sync_keeps_whitespace_in_the_registered_prefix() {
    use sace_engine::{MemoryStore, ObjectStore};

    let checkout = Checkout::new("space-prefix");
    let registered = checkout.repo.join(" spaced");
    for text in ["first\n", "second\n"] {
        write_files(&registered, &[("a.txt", text)]);
        git(&checkout.repo, &["add", "-A"]);
        git(
            &checkout.repo,
            &["commit", "-qm", "update the spaced registration"],
        );
    }
    let (mut store, _) = MemoryStore::init_with_root(WholeFileAdapter::build(&[]), "main");
    // HEAD~1 is not checked out, so the sync reads it from a temporary worktree at the prefix.
    let report = sace_git::sync_from_git(
        &mut store,
        &checkout.adapter,
        &registered,
        "HEAD~2",
        Some("HEAD~1"),
        "main",
        None,
    )
    .unwrap();
    assert_eq!(report.reimported_files, ["a.txt"]);
    let commit = store.get_commit(&store.get_ref("main").unwrap()).unwrap();
    let imported = store.get_snapshot(&commit.snapshot_id).unwrap();
    assert_eq!(imported.symbols["sym_wf_a_txt"].body, "first\n");
}

/// #219 finding 18: the PR scratch clone borrows the source's objects through alternates
/// instead of copying every pack, and an export that fails mid-way removes the scratch clone
/// and leaves the source repository (refs, HEAD, index, worktree, objects, config) untouched.
#[test]
fn pr_scratch_clone_shares_objects_and_leaves_the_source_untouched_on_error() {
    use sace_engine::{MemoryStore, ObjectStore};
    use sace_git::GitBridgeError;
    use sace_git::pr::{ExportPrRequest, GitTarget, PrExportHost, export_pr_with_host};
    use std::cell::RefCell;

    struct ProbeHost {
        store: MemoryStore,
        probe: RefCell<Option<(PathBuf, bool, usize)>>,
    }
    impl PrExportHost for ProbeHost {
        fn with_store<R>(&mut self, operation: impl FnOnce(&mut dyn ObjectStore) -> R) -> R {
            operation(&mut self.store)
        }
        fn configure_git(&self, _url: &str, command: &mut Command) -> Result<(), GitBridgeError> {
            fn files(dir: &Path) -> usize {
                fs::read_dir(dir).map_or(0, |entries| {
                    entries
                        .flatten()
                        .map(|entry| entry.path())
                        .filter(|path| !path.ends_with("info"))
                        .map(|path| if path.is_dir() { files(&path) } else { 1 })
                        .sum()
                })
            }
            let args: Vec<_> = command.get_args().collect();
            let work = args
                .windows(2)
                .find(|pair| pair[0] == "-C")
                .map(|pair| PathBuf::from(pair[1]))
                .unwrap();
            let objects = work.join(".git/objects");
            let shared = objects.join("info/alternates").is_file();
            *self.probe.borrow_mut() = Some((work, shared, files(&objects)));
            Err(GitBridgeError::Git("probe stops the export".into()))
        }
    }

    let co = Checkout::new("shared-clone");
    let remote = co.root.join("remote.git");
    fs::create_dir(&remote).unwrap();
    git(&remote, &["init", "-q", "--bare"]);
    git(
        &co.repo,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(&co.repo, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    git(&co.repo, &["gc", "-q"]);
    let state = |repo: &Path| {
        [
            git(repo, &["for-each-ref"]),
            git(repo, &["rev-parse", "HEAD"]),
            git(repo, &["status", "--porcelain", "--ignored"]),
            git(repo, &["count-objects", "-v"]),
            git(repo, &["worktree", "list", "--porcelain"]),
            fs::read_to_string(repo.join(".git/config")).unwrap(),
        ]
    };
    let before = state(&co.repo);

    let (store, _) = MemoryStore::init_with_root(co.base.clone(), "main");
    let mut host = ProbeHost {
        store,
        probe: RefCell::new(None),
    };
    let error = export_pr_with_host(
        &mut host,
        &co.adapter,
        &co.repo,
        &ExportPrRequest::default(),
        &GitTarget::default(),
        None,
        |_, _| Ok(((), None)),
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("probe stops the export"),
        "{error}"
    );

    let (work, shared, copied) = host.probe.into_inner().unwrap();
    assert!(shared, "the scratch clone must borrow the source objects");
    assert_eq!(copied, 0, "the scratch clone must not copy object files");
    assert!(!work.exists(), "the scratch clone must be removed on error");
    assert_eq!(
        state(&co.repo),
        before,
        "the source repository must be untouched"
    );
}

/// #219 finding 11: a CRLF registration (`core.autocrlf=true`) imports CRLF working-tree bytes,
/// so stacked slice branches must check out and stage with the same conversion. Before, the
/// slice worktree pinned `core.autocrlf=false`, committing a new CRLF file as a CRLF blob.
#[test]
fn crlf_registration_slices_commit_normalized_blobs() {
    use sace_engine::MemoryStore;

    let checkout = Checkout::new("slice-crlf");
    git(&checkout.repo, &["config", "core.autocrlf", "true"]);
    for (rel, _) in base_files() {
        fs::remove_file(checkout.repo.join(rel)).unwrap();
    }
    git(
        &checkout.repo,
        &["-c", "core.autocrlf=true", "checkout", "--", "."],
    );
    assert!(checkout.read("a.txt").contains("\r\n"), "CRLF checkout");
    let base = checkout
        .adapter
        .import_repo(checkout.repo.to_str().unwrap())
        .unwrap();
    let edited = tree(
        &[
            ("a.txt", "alpha\nedited in sace\nend of a\n"),
            ("n.txt", "brand\nnew\n"),
        ],
        &[],
    );
    let crlf: Vec<(String, String)> = edited
        .iter()
        .map(|(rel, text)| ((*rel).to_owned(), text.replace('\n', "\r\n")))
        .collect();
    let target = WholeFileAdapter::build(&crlf);
    let plan = sace_engine::slice::plan_slices(&checkout.adapter, &base, &target, None).unwrap();

    let slices = sace_git::materialize_slices_git(
        &checkout.adapter,
        &plan,
        &base,
        &checkout.repo,
        "HEAD",
        "crlf-slice",
        "CRLF",
    )
    .unwrap();
    let tip = slices.last().unwrap().location.clone();
    let blob = |rel: &str| git(&checkout.repo, &["cat-file", "-p", &format!("{tip}:{rel}")]);
    assert_eq!(blob("n.txt"), "brand\nnew\n");
    assert_eq!(blob("a.txt"), "alpha\nedited in sace\nend of a\n");
    assert_eq!(
        git(&checkout.repo, &["diff", "--name-only", "HEAD", &tip]),
        "a.txt\nn.txt\n"
    );

    // Syncing the slice back onto the snapshot it was cut from changes nothing.
    let (mut store, _) = MemoryStore::init_with_root(target, "main");
    let report = sace_git::sync_from_git(
        &mut store,
        &checkout.adapter,
        &checkout.repo,
        "HEAD",
        Some(&tip),
        "main",
        None,
    )
    .unwrap();
    assert!(
        report.symbols_written.is_empty(),
        "{:?}",
        report.symbols_written
    );
}

/// #219 finding 11: `export_pr` from a CRLF registration commits LF blobs. Before, the PR
/// scratch clone pinned `core.autocrlf=false` for checkout and `git add`, so a new CRLF file
/// landed as a CRLF blob (and edited files lost their surgical splice).
#[test]
fn crlf_registration_pr_export_commits_normalized_blobs() {
    use sace_engine::{MemoryStore, ObjectStore};
    use sace_git::pr::{ExportPrRequest, GitTarget, export_pr};
    use sace_model::Commit;

    let co = Checkout::new("pr-crlf");
    git(&co.repo, &["config", "core.autocrlf", "true"]);
    for (rel, _) in base_files() {
        fs::remove_file(co.repo.join(rel)).unwrap();
    }
    git(
        &co.repo,
        &["-c", "core.autocrlf=true", "checkout", "--", "."],
    );
    let remote = co.root.join("remote.git");
    fs::create_dir(&remote).unwrap();
    git(&remote, &["init", "-q", "--bare"]);
    git(
        &co.repo,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(&co.repo, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    let base = git(&co.repo, &["rev-parse", "HEAD"]);

    let mut store = MemoryStore::default();
    let imported = co.adapter.import_repo(co.repo.to_str().unwrap()).unwrap();
    let snapshot = store.put_snapshot(imported).unwrap();
    let root = store
        .put_commit(Commit::new(vec![], snapshot, "import", 0, BTreeSet::new()))
        .unwrap();
    store.record_git_sha(base.trim(), &root).unwrap();
    let edited = tree(
        &[
            ("a.txt", "alpha\nedited in sace\nend of a\n"),
            ("n.txt", "brand\nnew\n"),
        ],
        &[],
    );
    let crlf: Vec<(String, String)> = edited
        .iter()
        .map(|(rel, text)| ((*rel).to_owned(), text.replace('\n', "\r\n")))
        .collect();
    let id = store.put_snapshot(WholeFileAdapter::build(&crlf)).unwrap();
    let head = store
        .put_commit(Commit::new(vec![root], id, "agent", 1, BTreeSet::new()))
        .unwrap();
    store.cas_ref("main", None, head).unwrap();

    let export = export_pr(
        &mut store,
        &co.adapter,
        &co.repo,
        &ExportPrRequest::default(),
        &GitTarget::default(),
    )
    .unwrap();
    let [slice] = export.slices.as_slice() else {
        panic!("one slice expected: {:?}", export.slices);
    };
    let blob = |rel: &str| {
        git(
            &co.repo,
            &["cat-file", "-p", &format!("{}:{rel}", slice.git_sha)],
        )
    };
    assert_eq!(blob("n.txt"), "brand\nnew\n");
    assert_eq!(blob("a.txt"), "alpha\nedited in sace\nend of a\n");
    assert_eq!(
        git(
            &co.repo,
            &["diff", "--name-only", base.trim(), &slice.git_sha]
        ),
        "a.txt\nn.txt\n"
    );
}

#[test]
/// #246: `sync_from_git` publishes its Git SHA mapping and the tracking ref's cursor in the SAME
/// store step as the graph commit, so a sync can no longer stop "after graph publication, before
/// the caller writes the cursor" (the torn state the old `\0` intent rows recovered lazily). The
/// next pull resumes from that cursor.
fn pull_resumes_from_the_cursor_a_sync_published_with_its_commit() {
    use sace_engine::{MemoryStore, ObjectStore};
    use sace_git::{PullOptions, pull_from_git, sync_from_git};
    use sace_model::Commit;

    let co = Checkout::new("torn-git-cursor");
    let base = git(&co.repo, &["rev-parse", "HEAD"]);
    git(
        &co.repo,
        &[
            "remote",
            "add",
            "origin",
            "https://example.invalid/repo.git",
        ],
    );
    let mut store = MemoryStore::default();
    let snapshot = store.put_snapshot(co.base.clone()).unwrap();
    let root = store
        .put_commit(Commit::new(vec![], snapshot, "import", 0, BTreeSet::new()))
        .unwrap();
    store.cas_ref("main", None, root.clone()).unwrap();
    store.cas_ref("origin-main", None, root.clone()).unwrap();
    store.record_git_sha(base.trim(), &root).unwrap();
    store
        .record_git_ref_cursor("origin-main", base.trim(), &root)
        .unwrap();

    write_files(&co.repo, &[("transient.txt", "only in the first commit\n")]);
    git(&co.repo, &["add", "transient.txt"]);
    git(&co.repo, &["commit", "-qm", "first upstream commit"]);
    let first = git(&co.repo, &["rev-parse", "HEAD"]);
    // No caller-side cursor write after this: the sync itself published it with the commit.
    let interrupted = sync_from_git(
        &mut store,
        &co.adapter,
        &co.repo,
        base.trim(),
        Some(first.trim()),
        "origin-main",
        None,
    )
    .unwrap()
    .commit
    .unwrap()
    .commit_id;
    assert_eq!(
        store.get_git_ref_cursor("origin-main").unwrap(),
        Some((first.trim().to_owned(), interrupted.clone()))
    );
    assert_eq!(store.get_ref("origin-main").unwrap(), interrupted);
    assert_eq!(
        store.resolve_git_sha(first.trim()).unwrap(),
        Some(interrupted.clone())
    );
    assert_ne!(interrupted, root);

    git(&co.repo, &["rm", "transient.txt"]);
    git(&co.repo, &["commit", "-qm", "second upstream commit"]);
    let second = git(&co.repo, &["rev-parse", "HEAD"]);
    git(
        &co.repo,
        &["update-ref", "refs/remotes/origin/main", second.trim()],
    );
    let report = pull_from_git(
        &mut store,
        &co.adapter,
        &co.repo,
        &PullOptions {
            fetch: false,
            ..PullOptions::default()
        },
    )
    .unwrap();
    assert_eq!(report.sync.git_from, first.trim());
    assert_eq!(
        store.resolve_git_sha(first.trim()).unwrap(),
        Some(interrupted)
    );
    let final_commit = store.get_ref("origin-main").unwrap();
    assert_eq!(
        store.get_git_ref_cursor("origin-main").unwrap(),
        Some((second.trim().to_owned(), final_commit.clone()))
    );
    let snapshot = store.get_commit(&final_commit).unwrap().snapshot_id;
    assert!(
        !store
            .container_paths_in_snapshot(&snapshot)
            .unwrap()
            .contains("transient.txt")
    );
}

/// #307 / Postmortem #15: stale hidden `refs/sace/remotes/<remote>/<branch>` must never
/// shadow a descendant `refs/remotes/<remote>/<branch>`, `refs/heads/<branch>`, or `HEAD`.
#[test]
fn import_merge_base_does_not_let_stale_sace_remote_shadow_head() {
    use sace_git::pr::{GitTarget, import_merge_base};

    let co = Checkout::new("stale-sace-remote");
    git(&co.repo, &["branch", "-M", "main"]);
    let c1 = git(&co.repo, &["rev-parse", "HEAD"]).trim().to_owned();
    // Commit two newer PRs onto main.
    write_files(&co.repo, &[("a.txt", "pr 1\n")]);
    git(&co.repo, &["add", "-A"]);
    git(&co.repo, &["commit", "-qm", "pr 1"]);
    write_files(&co.repo, &[("a.txt", "pr 2\n")]);
    git(&co.repo, &["add", "-A"]);
    git(&co.repo, &["commit", "-qm", "pr 2"]);
    let c3 = git(&co.repo, &["rev-parse", "HEAD"]).trim().to_owned();
    assert_ne!(c1, c3);

    // Plant stale hidden ref from an older server run at c1.
    git(
        &co.repo,
        &["update-ref", "refs/sace/remotes/origin/main", &c1],
    );
    // Case 1: refs/remotes/origin/main is at c3 (descendant of c1).
    git(&co.repo, &["update-ref", "refs/remotes/origin/main", &c3]);
    let target = GitTarget::default();
    assert_eq!(
        import_merge_base(&co.repo, &target, &c3).as_deref(),
        Some(c3.as_str())
    );

    // Case 2: refs/remotes/origin/main is absent, only stale refs/sace/remotes/origin/main + main/HEAD.
    git(&co.repo, &["update-ref", "-d", "refs/remotes/origin/main"]);
    assert_eq!(
        import_merge_base(&co.repo, &target, &c3).as_deref(),
        Some(c3.as_str())
    );

    // Case 3: refs/sace/remotes/origin/main IS newer than refs/remotes/origin/main -> newer wins.
    git(&co.repo, &["update-ref", "refs/remotes/origin/main", &c1]);
    git(
        &co.repo,
        &["update-ref", "refs/sace/remotes/origin/main", &c3],
    );
    assert_eq!(
        import_merge_base(&co.repo, &target, &c3).as_deref(),
        Some(c3.as_str())
    );
}

/// #307: verified surgical export refuses drifted HEAD and multi-file splice misses with
/// zero files written, while base-anchored branch export lands cleanly without touching disk.
#[test]
fn fail_closed_surgical_export_refuses_drift_and_anchored_branch_succeeds() {
    use sace_git::{export_branch_anchored, export_surgical_verified};

    let mut co = Checkout::new("fail-closed-307");
    let base_sha = git(&co.repo, &["rev-parse", "HEAD"]).trim().to_owned();
    // SACE edits two files relative to base: a.txt (clean) and d.txt (will conflict on disk).
    let target = co.sace_commit(&tree(
        &[("a.txt", "sace edit a\n"), ("d.txt", "sace edit d\n")],
        &[],
    ));

    // 1. Advance HEAD with a newer Git commit on d.txt.
    write_files(&co.repo, &[("d.txt", "newer git commit on d\n")]);
    git(&co.repo, &["add", "-A"]);
    git(&co.repo, &["commit", "-qm", "newer upstream commit"]);
    let newer_sha = git(&co.repo, &["rev-parse", "HEAD"]).trim().to_owned();
    assert_ne!(base_sha, newer_sha);

    // 1a. Base-SHA check refuses with ZERO files written (a.txt untouched, d.txt untouched).
    let err = export_surgical_verified(
        &co.adapter,
        &co.base,
        &target,
        &co.repo,
        &co.repo,
        None,
        std::slice::from_ref(&base_sha),
        "origin-main",
    )
    .expect_err("drifted HEAD must be refused");
    assert!(err.to_string().contains(&newer_sha), "{err}");
    assert!(err.to_string().contains(&base_sha), "{err}");
    assert_eq!(co.read("a.txt"), A_BASE, "a.txt must not be written");
    assert_eq!(
        co.read("d.txt"),
        "newer git commit on d\n",
        "d.txt must not be clobbered"
    );

    // 1b. Even without base-SHA check, multi-file splice miss on d.txt fails closed atomically
    // with ZERO files written (a.txt must NOT have been written before d.txt failed!).
    let err = export_surgical(&co.adapter, &co.base, &target, &co.repo, &co.repo)
        .expect_err("splice miss on d.txt must fail closed");
    assert!(err.to_string().contains("d.txt"), "{err}");
    assert_eq!(
        co.read("a.txt"),
        A_BASE,
        "a.txt must not be written when d.txt misses splice"
    );
    assert_eq!(
        co.read("d.txt"),
        "newer git commit on d\n",
        "d.txt must not be clobbered"
    );

    // 2. Base-anchored branch export lands cleanly anchored to base_sha without mutating the
    // drifted working directory at all!
    let anchored = export_branch_anchored(
        &co.adapter,
        &co.base,
        &target,
        &co.repo,
        &base_sha,
        "sace/anchored-307",
        "SACE anchored export",
        None,
    )
    .expect("anchored branch export should succeed against base_sha");
    assert_eq!(anchored.branch, "sace/anchored-307");
    assert_eq!(anchored.base_git_sha, base_sha);
    assert_eq!(
        git(&co.repo, &["rev-parse", "sace/anchored-307^"]).trim(),
        base_sha
    );
    assert_eq!(
        git(&co.repo, &["show", "sace/anchored-307:a.txt"]),
        "sace edit a\n"
    );
    assert_eq!(
        git(&co.repo, &["show", "sace/anchored-307:d.txt"]),
        "sace edit d\n"
    );
    // Caller's drifted working directory stays completely untouched.
    assert_eq!(git(&co.repo, &["rev-parse", "HEAD"]).trim(), newer_sha);
    assert_eq!(co.read("a.txt"), A_BASE);
    assert_eq!(co.read("d.txt"), "newer git commit on d\n");
}

/// #307 (2b): surgical export must refuse BOTH pure container delete AND container rename when
/// the file being removed has uncommitted human edits on disk, returning `GitBridgeError::Invalid`
/// with zero files modified, created, or deleted; once clean on disk, both succeed.
#[test]
fn fail_closed_surgical_export_refuses_delete_and_rename_of_human_edited_file() {
    use sace_git::{GitBridgeError, export_surgical_verified};

    let mut co = Checkout::new("fail-closed-remove-307");
    let base_sha = git(&co.repo, &["rev-parse", "HEAD"]).trim().to_owned();
    let d_cid = co
        .base
        .containers
        .iter()
        .find(|(_, c)| c.path_meta == "d.txt")
        .map(|(cid, _)| cid.clone())
        .expect("d.txt container must exist in base");

    // Target 1: SACE cleanly edits `a.txt` AND deletes `d.txt`.
    let target_delete = co.sace_commit(&tree(&[("a.txt", "sace edit a\n")], &["d.txt"]));

    // Target 2: SACE cleanly edits `a.txt` AND renames `d.txt` -> `d_renamed.txt` (same cid).
    let mut target_rename = co.sace_commit(&tree(&[("a.txt", "sace edit a\n")], &[]));
    let d_ctr = target_rename
        .containers
        .get_mut(&d_cid)
        .expect("d.txt container must exist");
    d_ctr.path_meta = "d_renamed.txt".to_owned();
    d_ctr.rehash();
    target_rename.compute_id();

    // Uncommitted human edit to `d.txt` while HEAD == base_sha.
    let human_d = "human uncommitted edit 999\n";
    write_files(&co.repo, &[("d.txt", human_d)]);

    // 1. Pure delete must fail closed with GitBridgeError::Invalid and zero files touched.
    let err = export_surgical_verified(
        &co.adapter,
        &co.base,
        &target_delete,
        &co.repo,
        &co.repo,
        None,
        std::slice::from_ref(&base_sha),
        "origin-main",
    )
    .expect_err("deleting a human-edited file must fail closed");
    assert!(
        matches!(err, GitBridgeError::Invalid(_)),
        "expected GitBridgeError::Invalid, got {err:?}"
    );
    assert!(err.to_string().contains("d.txt"), "{err}");
    assert_eq!(co.read("a.txt"), A_BASE, "a.txt must stay untouched");
    assert_eq!(
        co.read("d.txt"),
        human_d,
        "human-edited d.txt must not be deleted"
    );

    // 2. Rename-removal must ALSO fail closed with GitBridgeError::Invalid and zero files touched.
    let err = export_surgical_verified(
        &co.adapter,
        &co.base,
        &target_rename,
        &co.repo,
        &co.repo,
        None,
        std::slice::from_ref(&base_sha),
        "origin-main",
    )
    .expect_err("renaming away a human-edited file must fail closed");
    assert!(
        matches!(err, GitBridgeError::Invalid(_)),
        "expected GitBridgeError::Invalid, got {err:?}"
    );
    assert!(err.to_string().contains("d.txt"), "{err}");
    assert_eq!(
        co.read("a.txt"),
        A_BASE,
        "a.txt must stay untouched on rename refusal"
    );
    assert_eq!(
        co.read("d.txt"),
        human_d,
        "human-edited d.txt must stay intact on rename refusal"
    );
    assert!(
        !co.exists("d_renamed.txt"),
        "d_renamed.txt must NOT be created when removing d.txt fails"
    );

    // 3. Once `d.txt` matches base on disk, clean rename succeeds.
    write_files(&co.repo, &[("d.txt", D_BASE)]);
    let rep = export_surgical_verified(
        &co.adapter,
        &co.base,
        &target_rename,
        &co.repo,
        &co.repo,
        None,
        std::slice::from_ref(&base_sha),
        "origin-main",
    )
    .expect("clean rename should succeed");
    assert_eq!(rep.files_deleted, ["d.txt"]);
    assert!(!co.exists("d.txt"));
    assert_eq!(co.read("d_renamed.txt"), D_BASE);
    assert_eq!(co.read("a.txt"), "sace edit a\n");
}

#[test]
fn plumbing_stacks_match_checkout_tree_ids() {
    use sace_engine::{MemoryStore, ObjectStore};
    use sace_git::pr::{ExportPrRequest, GitTarget, export_pr};
    use sace_model::Commit;

    let co = Checkout::new("plumbing-equivalence");
    let registered = co.repo.join("registered space");
    let files = [
        ("run script.txt", "before\r\n"),
        ("remove/old.txt", "remove me\n"),
        ("keep.txt", "untouched\n"),
    ];
    write_files(&registered, &files);
    write_files(
        &co.repo,
        &[(".gitattributes", "*script.txt text eol=crlf\n")],
    );
    git(&co.repo, &["add", "-A"]);
    git(
        &co.repo,
        &[
            "update-index",
            "--chmod=+x",
            "registered space/run script.txt",
        ],
    );
    git(&co.repo, &["commit", "-qm", "plumbing base"]);
    let sha = git(&co.repo, &["rev-parse", "HEAD"]);
    let remote = co.root.join("remote.git");
    fs::create_dir(&remote).unwrap();
    git(&remote, &["init", "-q", "--bare"]);
    git(
        &co.repo,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(&co.repo, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    let base = WholeFileAdapter::build(
        &files
            .iter()
            .map(|(p, t)| ((*p).into(), (*t).into()))
            .collect::<Vec<_>>(),
    );
    let target = WholeFileAdapter::build(&[
        ("run script.txt".into(), "after\r\n".into()),
        ("new dir/deep/file name.txt".into(), "new file\n".into()),
        ("keep.txt".into(), "untouched\n".into()),
    ]);
    let groups = vec![
        vec!["run script.txt".into()],
        vec!["remove/old.txt".into(), "new dir/deep/file name.txt".into()],
    ];
    let plan = sace_engine::slice::plan_slices(&co.adapter, &base, &target, Some(&groups)).unwrap();
    assert_eq!(plan.slices.len(), 2);
    let materialized = sace_git::materialize_slices_git(
        &co.adapter,
        &plan,
        &base,
        &registered,
        "HEAD",
        "plumbing-equivalence",
        "Compare trees",
    )
    .unwrap();

    let mut store = MemoryStore::default();
    let base_id = store.put_snapshot(base.clone()).unwrap();
    let root = store
        .put_commit(Commit::new(vec![], base_id, "import", 0, BTreeSet::new()))
        .unwrap();
    store.record_git_sha(sha.trim(), &root).unwrap();
    let target_id = store.put_snapshot(target).unwrap();
    let head = store
        .put_commit(Commit::new(
            vec![root],
            target_id,
            "edit",
            1,
            BTreeSet::new(),
        ))
        .unwrap();
    store.cas_ref("main", None, head).unwrap();
    let prs = export_pr(
        &mut store,
        &co.adapter,
        &registered,
        &ExportPrRequest {
            stack: true,
            groups: Some(groups),
            ..Default::default()
        },
        &GitTarget::default(),
    )
    .unwrap();
    assert_eq!(prs.slices.len(), plan.slices.len());
    let mut previous = &base;
    for ((slice, branch), pr) in plan.slices.iter().zip(&materialized).zip(&prs.slices) {
        export_surgical(
            &co.adapter,
            previous,
            &slice.snapshot,
            &registered,
            &registered,
        )
        .unwrap();
        git(
            &registered,
            &["-c", "core.filemode=false", "add", "-A", "--", "."],
        );
        let expected = git(&co.repo, &["write-tree"]);
        for git_sha in [branch.git_sha.as_deref().unwrap(), &pr.git_sha] {
            assert_eq!(
                git(&co.repo, &["rev-parse", &format!("{git_sha}^{{tree}}")]),
                expected
            );
            assert!(
                git(
                    &co.repo,
                    &["ls-tree", git_sha, "--", "registered space/run script.txt"]
                )
                .starts_with("100755 ")
            );
        }
        previous = &slice.snapshot;
    }
}

#[test]
fn plumbing_rejects_gitlinks_and_symlinks_at_paths_and_ancestors() {
    let co = Checkout::new("plumbing-links");
    let sha = git(&co.repo, &["rev-parse", "HEAD"]);
    let blob = git(&co.repo, &["rev-parse", "HEAD:a.txt"]);
    git(
        &co.repo,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{},module.txt", sha.trim()),
        ],
    );
    git(
        &co.repo,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("120000,{},link.txt", blob.trim()),
        ],
    );
    git(&co.repo, &["commit", "-qm", "tree-only link fixture"]);
    for (path, reason) in [
        ("module.txt", "submodule"),
        ("module.txt/nested.txt", "submodule"),
        ("link.txt", "symlink"),
        ("link.txt/nested.txt", "symlink"),
    ] {
        let target = WholeFileAdapter::build(&[(path.into(), "blocked\n".into())]);
        let base = Snapshot::default();
        let plan = sace_engine::slice::plan_slices(&co.adapter, &base, &target, None).unwrap();
        let error = sace_git::materialize_slices_git(
            &co.adapter,
            &plan,
            &base,
            &co.repo,
            "HEAD",
            "blocked",
            "Blocked",
        )
        .unwrap_err();
        assert!(error.to_string().contains(reason), "{error}");
        assert!(git(&co.repo, &["branch", "--list", "blocked/*"]).is_empty());
    }
}

#[test]
fn checkout_matches_commit_enforces_provenance_cleanliness_and_prefix() {
    use sace_engine::ObjectStore as _;
    let scratch = sace_host::ScratchDir::new("checkout-prov").unwrap();
    let root = scratch.path();
    let sub = root.join("packages").join("app");
    fs::create_dir_all(&sub).unwrap();
    fs::write(sub.join("a.ts"), "export const a = 1;\n").unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(
        root,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-q",
            "-m",
            "init",
        ],
    );
    let sha = git(root, &["rev-parse", "HEAD"]).trim().to_owned();

    let (mut store, cid) = sace_engine::MemoryStore::init_with_root(
        Snapshot::from_maps(BTreeMap::new(), BTreeMap::new()),
        "main",
    );

    // Recording only git_sha without checkout provenance fails closed.
    store.record_git_sha(&sha, &cid).unwrap();
    assert!(!sace_git::checkout_matches_commit(
        root,
        &store,
        &cid,
        Some(&sha)
    ));

    // Subdirectory provenance rejects repo root and matches only that exact subdirectory.
    store
        .record_git_checkout_provenance(&cid, &sha, "packages/app/")
        .unwrap();
    assert!(!sace_git::checkout_matches_commit(
        root,
        &store,
        &cid,
        Some(&sha)
    ));
    assert!(sace_git::checkout_matches_commit(
        &sub,
        &store,
        &cid,
        Some(&sha)
    ));

    // Root provenance matches clean repo root, rejects subdirectory and wrong expected SHA.
    store
        .record_git_checkout_provenance(&cid, &sha, "")
        .unwrap();
    assert!(sace_git::checkout_matches_commit(
        root,
        &store,
        &cid,
        Some(&sha)
    ));
    assert!(!sace_git::checkout_matches_commit(
        &sub,
        &store,
        &cid,
        Some(&sha)
    ));
    assert!(!sace_git::checkout_matches_commit(
        root,
        &store,
        &cid,
        Some("0000000000000000000000000000000000000000")
    ));

    // Any dirty or untracked file immediately fails closed.
    fs::write(root.join("untracked.ts"), "export const dirty = true;\n").unwrap();
    assert!(!sace_git::checkout_matches_commit(
        root,
        &store,
        &cid,
        Some(&sha)
    ));
}
