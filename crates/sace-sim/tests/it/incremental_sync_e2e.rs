//! #79: `sace_git::sync_from_git` and `MergeEngine::merge_into_ref` land an O(k)
//! `ObjectStore::commit_delta_full` on `SqliteStore` (no full HEAD-index rebuild) while staying
//! byte-identical to the legacy full-snapshot path.
//!
//! Each scenario runs twice: on a file-backed `SqliteStore` (delta path) and on a `MemoryStore`
//! (no delta commits, so the legacy `put_snapshot` + `cas_ref` path). The commits, the reports and
//! the reopened HEAD snapshots must be equal; `changed_containers_between` proves the new HEAD is
//! a delta child of the old one; and every HEAD query of the delta-advanced indexes matches a
//! fresh store whose indexes were fully rebuilt from the same snapshot.

use crate::{bench_timer, unique_suffix};
use sace_engine::CommitEngine;
use sace_engine::{
    CompatClass, LanguageAdapter, MemoryStore, MergeEngine, ObjectStore, SearchFilter,
    SoundnessMode,
};
use sace_model::{
    Commit, Container, ContainerId, Contract, DependencyEdge, Diagnostic, EdgeKind,
    ProjectedContainer, Snapshot, SymbolId, SymbolVersion,
};
use sace_sim::MockAdapter;
use sace_store_sqlite::SqliteStore;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

mod bridge_cache;
mod combined_optimization;
mod indexed_pin;

/// Line-oriented test language over `src/fNNN.txt`: each line `NAME CALLEE_ID...` is symbol
/// `fNNN::NAME` of container `fNNN` with one `Calls` edge per callee id. Everything except
/// importing delegates to the DST `MockAdapter`.
struct LineAdapter(MockAdapter);

fn parse_file(rel: &str, text: &str) -> Option<(Container, Vec<SymbolVersion>)> {
    let stem = rel.strip_prefix("src/")?.strip_suffix(".txt")?;
    let mut ctr = Container::new(stem, "mock", "module", rel, false);
    let mut syms = Vec::new();
    for (rank, line) in (0u64..).zip(text.lines().filter(|l| !l.trim().is_empty())) {
        let mut words = line.split_whitespace();
        let name = words.next()?;
        let sid = format!("{stem}::{name}");
        let mut sv = SymbolVersion {
            symbol_id: sid.clone(),
            alive: true,
            language: "mock".into(),
            kind: "function".into(),
            display_name: name.into(),
            namespace: "value".into(),
            container_id: stem.into(),
            parent_id: None,
            visibility: "public".into(),
            body: line.into(),
            doc: String::new(),
            contract: Contract::new("mock", "1.0"),
            refs: words
                .map(|to| DependencyEdge {
                    to: to.into(),
                    kind: EdgeKind::Calls,
                })
                .collect(),
            order_rank: rank,
            body_hash: String::new(),
            version_hash: String::new(),
            body_commit: String::new(),
            meta_commit: String::new(),
            last_commit: String::new(),
            sym_ver: 0,
            source_line: None,
        };
        sv.rehash();
        ctr.members.push(sid);
        syms.push(sv);
    }
    ctr.rehash();
    Some((ctr, syms))
}

fn snapshot_of(files: &BTreeMap<String, String>) -> Snapshot {
    let mut symbols = BTreeMap::new();
    let mut containers = BTreeMap::new();
    for (rel, text) in files {
        if let Some((ctr, syms)) = parse_file(rel, text) {
            for sv in syms {
                symbols.insert(sv.symbol_id.clone(), sv);
            }
            containers.insert(ctr.container_id.clone(), ctr);
        }
    }
    Snapshot::from_maps(symbols, containers)
}

fn read_files(root: &Path, rels: &[String]) -> BTreeMap<String, String> {
    rels.iter()
        .filter_map(|rel| Some((rel.clone(), fs::read_to_string(root.join(rel)).ok()?)))
        .collect()
}

impl LanguageAdapter for LineAdapter {
    fn language(&self) -> &'static str {
        "mock"
    }
    fn soundness_mode(&self) -> SoundnessMode {
        self.0.soundness_mode()
    }
    fn compute_derived_writes(
        &self,
        snapshot: &Snapshot,
        writes: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        self.0.compute_derived_writes(snapshot, writes)
    }
    fn classify_compat(&self, old: &Contract, new: &Contract) -> CompatClass {
        self.0.classify_compat(old, new)
    }
    fn impacted(&self, snapshot: &Snapshot, target: &SymbolId) -> BTreeSet<SymbolId> {
        self.0.impacted(snapshot, target)
    }
    fn validate_scoped(
        &self,
        overlay: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        self.0.validate_scoped(overlay, to_check)
    }
    fn project_container(
        &self,
        snapshot: &Snapshot,
        container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        self.0.project_container(snapshot, container_id)
    }
    fn import_repo(&self, repo_root: &str) -> Result<Snapshot, String> {
        let src = Path::new(repo_root).join("src");
        let mut rels: Vec<String> = fs::read_dir(&src)
            .map_err(|e| e.to_string())?
            .filter_map(|e| Some(format!("src/{}", e.ok()?.file_name().to_str()?)))
            .collect();
        rels.sort();
        Ok(snapshot_of(&read_files(Path::new(repo_root), &rels)))
    }
    fn import_files(&self, repo_root: &str, rel_paths: &[String]) -> Result<Snapshot, String> {
        Ok(snapshot_of(&read_files(Path::new(repo_root), rel_paths)))
    }

    fn preserve_import_links(
        &self,
        previous: &Snapshot,
        partial: &mut Snapshot,
    ) -> Result<bool, String> {
        // The test language spells each callee's ID directly in the source.
        Ok(previous.containers == partial.containers
            && previous.symbols.keys().eq(partial.symbols.keys())
            && partial
                .symbols
                .iter()
                .all(|(id, symbol)| previous.symbols[id].refs == symbol.refs))
    }
}

fn line_adapter() -> LineAdapter {
    LineAdapter(MockAdapter::sound())
}

/// `files` x `per_file` symbols; `fK::sI` calls `f(K+1)::sI` (the last file calls nothing).
fn file_text(f: usize, files: usize, per_file: usize) -> String {
    (0..per_file)
        .map(|i| {
            if f + 1 < files {
                format!("s{i} f{:03}::s{i}\n", f + 1)
            } else {
                format!("s{i}\n")
            }
        })
        .collect()
}

fn generated_files(files: usize, per_file: usize) -> BTreeMap<String, String> {
    (0..files)
        .map(|f| (format!("src/f{f:03}.txt"), file_text(f, files, per_file)))
        .collect()
}

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("sace_incsync_{tag}_{}", unique_suffix()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    sace_host::canonical_plain(&dir).unwrap()
}

fn git(dir: &Path, args: &[&str]) {
    git_output(dir, args);
}

fn git_output(dir: &Path, args: &[&str]) -> String {
    let out = sace_host::command("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn write_files(repo: &Path, files: &BTreeMap<String, String>) {
    for (rel, text) in files {
        let p = repo.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }
}

fn head_of(store: &dyn ObjectStore, r: &str) -> Commit {
    store.get_commit(&store.get_ref(r).unwrap()).unwrap()
}

/// Every HEAD query `store` answers at `snapshot_id` (from its materialized indexes on a synced
/// HEAD), for comparing a delta-advanced store with a freshly rebuilt one.
fn head_queries(store: &dyn ObjectStore, snapshot_id: &str, snap: &Snapshot) -> Vec<String> {
    let mut out = Vec::new();
    for sid in snap.symbols.keys() {
        let sv = store.get_symbol_in_snapshot(snapshot_id, sid).unwrap();
        let callers = store.reverse_callers_in_snapshot(snapshot_id, sid).unwrap();
        out.push(format!("get {sid} {sv:?}"));
        out.push(format!("callers {sid} {callers:?}"));
    }
    let mut ctrs = store.list_containers_in_snapshot(snapshot_id, "").unwrap();
    ctrs.sort_by(|a, b| a.container_id.cmp(&b.container_id));
    for c in &ctrs {
        let members: Vec<SymbolId> = store
            .container_members_in_snapshot(snapshot_id, &c.container_id)
            .unwrap()
            .into_iter()
            .map(|sv| sv.symbol_id)
            .collect();
        out.push(format!("members {} {members:?}", c.container_id));
    }
    out.push(format!("containers {ctrs:?}"));
    for q in ["s1", "s4", "new", "S7"] {
        let hits: Vec<SymbolId> = store
            .search_symbols_in_snapshot(snapshot_id, q, 100_000)
            .unwrap()
            .into_iter()
            .map(|sv| sv.symbol_id)
            .collect();
        out.push(format!("search {q} {hits:?}"));
        let ranked = store
            .search_symbols_bm25_in_snapshot(snapshot_id, q, &SearchFilter::new(25))
            .unwrap();
        out.push(format!("bm25 {q} {ranked:?}"));
    }
    for pat in ["f001::s1", "f020::s1", "s3 ", "::"] {
        let hits: Vec<SymbolId> = store
            .grep_in_snapshot(snapshot_id, pat, 100_000)
            .unwrap()
            .into_iter()
            .map(|sv| sv.symbol_id)
            .collect();
        out.push(format!("grep {pat} {hits:?}"));
    }
    out
}

/// The delta-advanced HEAD of `db` (reopened, so nothing is served from the in-process cache)
/// equals `expected`, is a delta child of `parent_snapshot_id`, and answers every HEAD query
/// exactly like a fresh store whose indexes were rebuilt from `expected`. `other_refs` (the
/// other refs alive in `db`) are indexed in the fresh store too: BM25 corpus statistics are
/// global to the one `head_search_fts` table every ref's index shares.
fn assert_delta_head_coherent(
    db: &Path,
    expected_commit: &Commit,
    expected: &Snapshot,
    parent_snapshot_id: &str,
    touched: &BTreeSet<ContainerId>,
    other_refs: &[(String, Commit, Snapshot)],
) {
    let store = SqliteStore::open(db, 8).unwrap();
    let (commit, snap) = store.head_snapshot("main").unwrap();
    assert_eq!(&commit, expected_commit);
    assert_eq!(&snap, expected, "persisted HEAD snapshot differs");
    let changed = store
        .changed_containers_between(parent_snapshot_id, &snap.snapshot_id)
        .unwrap()
        .expect("HEAD must be an O(k) delta child of its parent, not a standalone snapshot");
    assert!(
        touched.is_subset(&changed),
        "delta layer misses {:?}",
        touched.difference(&changed).collect::<Vec<_>>()
    );
    assert!(
        changed.len() < snap.containers.len(),
        "the delta must touch only k containers"
    );

    let oracle_db = scratch("oracle").join("sace.db");
    let mut oracle = SqliteStore::open(&oracle_db, 8).unwrap();
    oracle.ensure_root(expected.clone(), "main").unwrap();
    for (name, commit, snap) in other_refs {
        oracle.put_snapshot(snap.clone()).unwrap();
        oracle.put_commit(commit.clone()).unwrap();
        oracle
            .cas_ref(name, None, commit.commit_id.clone())
            .unwrap();
    }
    let got = head_queries(&store, &snap.snapshot_id, &snap);
    let want = head_queries(&oracle, &snap.snapshot_id, &snap);
    assert_eq!(got.len(), want.len());
    for (g, w) in got.iter().zip(&want) {
        assert_eq!(
            g, w,
            "delta-advanced HEAD index diverges from a full rebuild"
        );
    }
}

#[test]
fn sync_from_git_lands_an_o_k_delta_identical_to_the_full_snapshot_path() {
    const FILES: usize = 60;
    const PER_FILE: usize = 50;
    let repo = scratch("repo");
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.name", "SACE Test"]);
    git(&repo, &["config", "user.email", "sace-test@localhost"]);
    git(&repo, &["config", "commit.gpgsign", "false"]);
    git(&repo, &["config", "core.hooksPath", "/dev/null"]);
    write_files(&repo, &generated_files(FILES, PER_FILE));
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "base"]);

    let adapter = line_adapter();
    let root = adapter.import_repo(repo.to_str().unwrap()).unwrap();
    assert_eq!(root.symbols.len(), FILES * PER_FILE);
    let db = scratch("sync_db").join("sace.db");
    let mut sqlite = SqliteStore::open(&db, 8).unwrap();
    sqlite.ensure_root(root.clone(), "main").unwrap();
    let (mut mem, _) = MemoryStore::init_with_root(root, "main");

    // Round 1: modify two files (new edges both ways + a dropped symbol), add one, delete one.
    // Round 2: a further edit synced onto the delta-synced HEAD (delta on delta).
    let rounds: Vec<(BTreeMap<String, String>, Vec<&str>)> = vec![
        (
            BTreeMap::from([
                (
                    "src/f009.txt".to_string(),
                    file_text(9, FILES, PER_FILE - 1).replace("s3 f010::s3", "s3 f001::s1"),
                ),
                (
                    "src/f010.txt".to_string(),
                    file_text(10, FILES, PER_FILE - 1)
                        .replace("s5 f011::s5", "s5 f020::s1 f001::s1"),
                ),
                (
                    "src/f060.txt".to_string(),
                    "new0 f000::s0\nnew1 f010::s5\nnew2 f059::s0\n".to_string(),
                ),
            ]),
            vec!["src/f058.txt"],
        ),
        (
            BTreeMap::from([(
                "src/f030.txt".to_string(),
                file_text(30, FILES, PER_FILE).replace("s7 f031::s7", "S7renamed f060::new0"),
            )]),
            vec![],
        ),
    ];
    for (round, (writes, deletes)) in rounds.iter().enumerate() {
        write_files(&repo, writes);
        for rel in deletes {
            git(&repo, &["rm", "-q", rel]);
        }
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", &format!("round {round}")]);

        let before = head_of(&sqlite, "main");
        assert_eq!(before, head_of(&mem, "main"));
        let t = bench_timer();
        let rep = sace_git::sync_from_git(
            &mut sqlite,
            &adapter,
            &repo,
            "HEAD~1",
            Some("HEAD"),
            "main",
            None,
        )
        .unwrap();
        eprintln!(
            "[#79] sync round {round}: {} symbols / {} containers written in {:?}",
            rep.symbols_written.len(),
            rep.containers_written.len() + rep.containers_removed.len(),
            t.elapsed()
        );
        let legacy = sace_git::sync_from_git(
            &mut mem,
            &adapter,
            &repo,
            "HEAD~1",
            Some("HEAD"),
            "main",
            None,
        )
        .unwrap();
        assert_eq!(
            rep, legacy,
            "round {round}: delta and legacy sync reports differ"
        );
        let commit = rep.commit.clone().expect("the sync must commit");
        assert_eq!(commit.parents, vec![before.commit_id.clone()]);
        assert!(commit.agent_id.starts_with("git-sync:"));
        assert!(!rep.symbols_written.is_empty());

        let (_, legacy_head) = mem.head_snapshot("main").unwrap();
        let touched: BTreeSet<ContainerId> = rep
            .containers_written
            .union(&rep.containers_removed)
            .cloned()
            .collect();
        drop(sqlite);
        assert_delta_head_coherent(
            &db,
            &commit,
            &legacy_head,
            &before.snapshot_id,
            &touched,
            &[],
        );
        sqlite = SqliteStore::open(&db, 8).unwrap();
    }

    // Re-syncing identical content still commits nothing.
    let again = sace_git::sync_from_git(
        &mut sqlite,
        &adapter,
        &repo,
        "HEAD",
        Some("HEAD"),
        "main",
        None,
    )
    .unwrap();
    assert!(again.commit.is_none());

    // `disk_drift_seeds` boundary: an engine commit landed after the (now delta) `git-sync:*`
    // commit chains onto its snapshot, and the drift walk from that sync commit sees only the
    // engine-edited container, never the containers the sync itself rewrote.
    let sync_head = head_of(&sqlite, "main");
    assert!(sync_head.agent_id.starts_with("git-sync:"));
    let mut eng = CommitEngine::new(2);
    let tx = eng.begin_tx(&mut sqlite, "agent", "main").unwrap();
    let mut sv = sqlite
        .get_symbol_in_snapshot(&sync_head.snapshot_id, "f040::s2")
        .unwrap()
        .unwrap();
    sv.body.push_str(" // agent");
    sv.rehash();
    eng.stage_write(&sqlite, &adapter, tx, sv, BTreeSet::new())
        .unwrap();
    let agent_commit = eng.commit(&mut sqlite, &adapter, tx).unwrap();
    assert_eq!(agent_commit.parents, vec![sync_head.commit_id.clone()]);
    let drift = sqlite
        .changed_containers_between(&sync_head.snapshot_id, &agent_commit.snapshot_id)
        .unwrap()
        .expect("an engine commit must chain onto the git-sync delta snapshot");
    assert!(drift.contains("f040"), "drift {drift:?}");
    for synced in ["f009", "f010", "f030", "f058", "f060"] {
        assert!(
            !drift.contains(synced),
            "{synced} leaked into drift {drift:?}"
        );
    }
}

#[test]
fn merge_into_ref_lands_an_o_k_n_parent_delta_identical_to_the_full_snapshot_path() {
    let adapter = line_adapter();
    let root = snapshot_of(&generated_files(40, 40));
    let (mut mem, root_cid) = MemoryStore::init_with_root(root, "main");
    for b in ["feat-a", "feat-b"] {
        mem.cas_ref(b, None, root_cid.clone()).unwrap();
    }

    // History built once on the MemoryStore by the real engine: a body edit on each branch, a
    // tombstone + new cross-file edge on `feat-b`, and an edit on `main` itself.
    let mut eng = CommitEngine::new(2);
    let mut edit = |store: &mut MemoryStore, r: &str, sid: &str, f: &dyn Fn(&mut SymbolVersion)| {
        let tx = eng.begin_tx(store, "agent", r).unwrap();
        let (_, head) = store.head_snapshot(r).unwrap();
        let mut sv = head.symbols[sid].clone();
        f(&mut sv);
        sv.rehash();
        eng.stage_write(store, &adapter, tx, sv, BTreeSet::new())
            .unwrap();
        eng.commit(store, &adapter, tx).unwrap()
    };
    edit(&mut mem, "feat-a", "f003::s2", &|sv| {
        sv.body.push_str(" // a");
    });
    edit(&mut mem, "feat-b", "f000::s0", &|sv| *sv = sv.deleted());
    edit(&mut mem, "feat-b", "f005::s3", &|sv| {
        sv.body.push_str(" f010::s4");
        sv.refs.insert(DependencyEdge {
            to: "f010::s4".into(),
            kind: EdgeKind::Calls,
        });
    });
    edit(&mut mem, "main", "f020::s7", &|sv| {
        sv.body.push_str(" // main");
    });

    // Mirror that exact history (full snapshots, same ids) into a file-backed SqliteStore.
    let db = scratch("merge_db").join("sace.db");
    let mut sqlite = SqliteStore::open(&db, 8).unwrap();
    for (r, head) in mem.list_refs() {
        for cid in mem.ancestors(&head).unwrap() {
            let c = mem.get_commit(&cid).unwrap();
            sqlite
                .put_snapshot(mem.get_snapshot(&c.snapshot_id).unwrap())
                .unwrap();
            sqlite.put_commit(c).unwrap();
        }
        sqlite.cas_ref(&r, None, head).unwrap();
    }

    let (before, target_head) = sqlite.head_snapshot("main").unwrap();
    let branches = vec![
        sqlite.get_ref("feat-a").unwrap(),
        sqlite.get_ref("feat-b").unwrap(),
    ];
    let t = bench_timer();
    let merged = MergeEngine::merge_into_ref(
        &mut sqlite,
        &adapter,
        &branches,
        "main",
        "merger",
        &sace_engine::PolicyContext::TrustedImport,
    )
    .unwrap()
    .expect("clean merge");
    eprintln!("[#79] 3-parent merge_into_ref in {:?}", t.elapsed());
    let legacy = MergeEngine::merge_into_ref(
        &mut mem,
        &adapter,
        &branches,
        "main",
        "merger",
        &sace_engine::PolicyContext::TrustedImport,
    )
    .unwrap()
    .expect("clean merge");
    assert_eq!(merged, legacy, "delta and legacy merge commits differ");

    let parents: BTreeSet<&String> = merged.parents.iter().collect();
    assert_eq!(merged.parents.len(), 3);
    assert_eq!(
        parents,
        BTreeSet::from([&before.commit_id, &branches[0], &branches[1]])
    );

    let (_, legacy_head) = mem.head_snapshot("main").unwrap();
    assert!(!legacy_head.symbols["f000::s0"].alive);
    assert!(legacy_head.symbols["f003::s2"].body.ends_with("// a"));
    assert!(legacy_head.symbols["f020::s7"].body.ends_with("// main"));
    // The edit already on the target parent is inherited with its provenance.
    assert_eq!(
        legacy_head.symbols["f020::s7"],
        target_head.symbols["f020::s7"]
    );
    assert!(!merged.written_symbols.contains("f020::s7"));
    let touched = BTreeSet::from(["f000".to_string(), "f003".into(), "f005".into()]);
    assert_eq!(
        sqlite
            .changed_containers_between(&before.snapshot_id, &merged.snapshot_id)
            .unwrap(),
        Some(touched.clone()),
    );
    let branch_refs: Vec<(String, Commit, Snapshot)> = ["feat-a", "feat-b"]
        .into_iter()
        .map(|b| {
            let (c, s) = mem.head_snapshot(b).unwrap();
            (b.to_string(), c, s)
        })
        .collect();
    drop(sqlite);
    assert_delta_head_coherent(
        &db,
        &merged,
        &legacy_head,
        &before.snapshot_id,
        &touched,
        &branch_refs,
    );
}

/// Issue #280, failing before the fix: two Git branches insert lines (symbols) ABOVE untouched
/// ones, a different number each, and are imported with `sync_from_git`. Every untouched symbol
/// below the inserts was re-imported with a shifted `order_rank` on both sides, and the rank
/// shift counted as a body change, so `merge_into_ref` reported a `SymbolConflict` on each of
/// them although Git merges the files cleanly. Now: zero conflicts, untouched bodies kept, and
/// the merged layout is the 3-way merge of both files' line orders.
#[test]
fn git_imported_inserts_above_untouched_symbols_merge_without_conflicts() {
    let repo = scratch("rank280");
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.name", "SACE Test"]);
    git(&repo, &["config", "user.email", "sace-test@localhost"]);
    git(&repo, &["config", "commit.gpgsign", "false"]);
    git(&repo, &["config", "core.hooksPath", "/dev/null"]);
    let file = |lines: &[&str]| -> BTreeMap<String, String> {
        BTreeMap::from([(
            "src/f000.txt".to_string(),
            format!("{}\n", lines.join("\n")),
        )])
    };
    write_files(&repo, &file(&["a", "b", "c", "d", "e"]));
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "base"]);

    let adapter = line_adapter();
    let root = adapter.import_repo(repo.to_str().unwrap()).unwrap();
    let (mut store, root_cid) = MemoryStore::init_with_root(root.clone(), "main");
    let sync_branch = |store: &mut MemoryStore, branch: &str, lines: &[&str]| {
        git(&repo, &["checkout", "-q", "-B", branch, "main"]);
        write_files(&repo, &file(lines));
        git(&repo, &["commit", "-qam", branch]);
        store.cas_ref(branch, None, root_cid.clone()).unwrap();
        sace_git::sync_from_git(store, &adapter, &repo, "main", Some("HEAD"), branch, None)
            .unwrap()
            .commit
            .expect("the sync must commit")
    };
    // `left` inserts two lines at the top, `right` one line above `d`: `c`, `d` and `e` are
    // re-ranked differently on both sides; no body below the inserts changed.
    let left = sync_branch(&mut store, "left", &["x1", "x2", "a", "b", "c", "d", "e"]);
    let right = sync_branch(&mut store, "right", &["a", "b", "c", "y", "d", "e"]);
    for sid in ["f000::c", "f000::d", "f000::e"] {
        let l = &store.get_snapshot(&left.snapshot_id).unwrap().symbols[sid];
        let r = &store.get_snapshot(&right.snapshot_id).unwrap().symbols[sid];
        assert_eq!(l.body, r.body, "{sid}");
        assert_ne!(
            l.order_rank, r.order_rank,
            "{sid}: both branches shifted it"
        );
    }

    let tips = [left.commit_id.clone(), right.commit_id.clone()];
    let pure = MergeEngine::merge_commits(&store, &adapter, &tips).unwrap();
    let reversed =
        MergeEngine::merge_commits(&store, &adapter, &[right.commit_id, left.commit_id]).unwrap();
    assert_eq!(pure, reversed, "the merge is commutative");
    let merged = MergeEngine::merge_into_ref(
        &mut store,
        &adapter,
        &tips,
        "main",
        "merger",
        &sace_engine::PolicyContext::TrustedImport,
    )
    .unwrap()
    .unwrap_or_else(|conflicts| panic!("false conflicts: {conflicts:?}"));
    assert_eq!(merged.parents.len(), 3);
    let (_, head) = store.head_snapshot("main").unwrap();
    let mut order: Vec<(u64, &str)> = head
        .live_symbols()
        .map(|(sid, sv)| (sv.order_rank, sid.as_str()))
        .collect();
    order.sort_unstable();
    let order: Vec<&str> = order.into_iter().map(|(_, sid)| sid).collect();
    assert_eq!(
        order,
        [
            "f000::x1", "f000::x2", "f000::a", "f000::b", "f000::c", "f000::y", "f000::d",
            "f000::e"
        ]
    );
    for sid in ["f000::a", "f000::b", "f000::c", "f000::d", "f000::e"] {
        assert_eq!(head.symbols[sid].body, root.symbols[sid].body, "{sid}");
    }
    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn interleaved_git_delta_publications_preserve_the_first_snapshot_at_the_shared_address() {
    use sace_engine::{CommitPins, DeltaCommit, GitSyncLanding, StoreError};

    let initial = snapshot_of(&BTreeMap::from([
        ("src/a.txt".into(), "work\n".into()),
        ("src/first.txt".into(), "target\n".into()),
        ("src/second.txt".into(), "target\n".into()),
    ]));
    let mut store = SqliteStore::open_in_memory(4).unwrap();
    let root = store.ensure_root(initial.clone(), "origin-main").unwrap();
    store.cas_ref("origin-other", None, root.clone()).unwrap();

    let mut first = initial.symbols["a::work"].clone();
    first.body.push_str(" updated");
    first.refs.insert(DependencyEdge {
        to: "first::target".into(),
        kind: EdgeKind::Calls,
    });
    first.rehash();
    let first_write = BTreeMap::from([(first.symbol_id.clone(), first.clone())]);
    let mut second = first.clone();
    second.refs = BTreeSet::from([DependencyEdge {
        to: "second::target".into(),
        kind: EdgeKind::Calls,
    }]);
    assert_eq!(first.version_hash, second.version_hash);
    let second_write = BTreeMap::from([(second.symbol_id.clone(), second)]);
    let mut next = initial.clone();
    next.symbols.extend(first_write.clone());
    next.compute_id();
    let address = next.snapshot_id;
    let left = Commit::new(
        vec![root.clone()],
        address.clone(),
        "git-sync:left",
        1,
        first_write.keys().cloned().collect(),
    );
    let right = Commit::new(
        vec![root.clone()],
        address.clone(),
        "git-sync:right",
        1,
        second_write.keys().cloned().collect(),
    );
    let empty_containers = BTreeMap::new();
    let empty_deletions = BTreeSet::new();
    let first_delta = DeltaCommit {
        ref_name: "origin-main",
        expected_parent_commit: &root,
        parent_snapshot_id: &initial.snapshot_id,
        new_snapshot_id: &address,
        commit: &left,
        delta_symbols: &first_write,
        delta_containers: &empty_containers,
        deleted_containers: &empty_deletions,
        pins: CommitPins::NONE,
    };
    let second_delta = DeltaCommit {
        ref_name: "origin-other",
        commit: &right,
        delta_symbols: &second_write,
        ..first_delta
    };

    // Both writers prepared the same canonical address against the root. The first publishes
    // while the second still holds its prepared delta and its own ref's expected parent.
    store
        .commit_git_sync(GitSyncLanding::Delta(first_delta), "abcde123")
        .unwrap();
    let error = store
        .commit_git_sync(GitSyncLanding::Delta(second_delta), "f1234567")
        .unwrap_err();
    assert!(matches!(error, StoreError::SnapshotAddressConflict(id) if id == address));
    assert_eq!(store.get_ref("origin-main").unwrap(), left.commit_id);
    assert_eq!(store.get_ref("origin-other").unwrap(), root);
    assert_eq!(store.resolve_git_sha("f1234567").unwrap(), None);
    assert_eq!(store.get_git_ref_cursor("origin-other").unwrap(), None);
    assert_eq!(
        store.get_snapshot(&address).unwrap().symbols["a::work"],
        first
    );
}

struct DeniesFullSnapshotReads(SqliteStore);

fn refuse_non_git_write(op: &str) -> sace_engine::StoreError {
    sace_engine::StoreError::Backend(format!("unexpected sync write: {op}"))
}

sace_engine::delegate_object_store! {
    impl ObjectStore for DeniesFullSnapshotReads => |this| this.0;
    refuse_writes => refuse_non_git_write;

    fn get_snapshot(&self, id: &str) -> Result<Snapshot, StoreError> {
        Err(StoreError::Backend(format!("sync read whole snapshot {id}")))
    }
    fn get_snapshot_shared(&self, id: &str) -> Result<Arc<Snapshot>, StoreError> {
        Err(StoreError::Backend(format!("sync read whole shared snapshot {id}")))
    }
    fn commit_git_sync(&mut self, landing: GitSyncLanding<'_>, git_sha: &str) -> Result<CommitId, StoreError> {
        self.0.commit_git_sync(landing, git_sha)
    }
    fn commit_git_sync_with_checkout(
        &mut self,
        landing: GitSyncLanding<'_>,
        git_sha: &str,
        checkout_prefix: Option<&str>,
    ) -> Result<CommitId, StoreError> {
        self.0.commit_git_sync_with_checkout(landing, git_sha, checkout_prefix)
    }
    fn record_incremental_semantics(
        &mut self,
        source: &str,
        adapter: &str,
        entries: &BTreeMap<String, Vec<u8>>,
    ) -> Result<(), StoreError> {
        self.0.record_incremental_semantics(source, adapter, entries)
    }
    fn record_incremental_semantics_delta(
        &mut self,
        source: &str,
        parent_source: &str,
        adapter: &str,
        entries: &BTreeMap<String, Option<Vec<u8>>>,
    ) -> Result<(), StoreError> {
        self.0.record_incremental_semantics_delta(source, parent_source, adapter, entries)
    }
    fn record_incremental_semantics_delta_if_missing(
        &mut self,
        source: &str,
        parent_source: &str,
        adapter: &str,
        entries: &BTreeMap<String, Option<Vec<u8>>>,
    ) -> Result<(), StoreError> {
        self.0.record_incremental_semantics_delta_if_missing(
            source,
            parent_source,
            adapter,
            entries,
        )
    }
    fn inherit_incremental_semantics(
        &mut self,
        source: &str,
        parent_source: &str,
    ) -> Result<(), StoreError> {
        self.0.inherit_incremental_semantics(source, parent_source)
    }
    fn unpin(&mut self, pin: &str) {
        self.0.unpin(pin);
    }
    fn gc_sweep(&mut self) -> usize {
        self.0.gc_sweep()
    }
}

#[test]
fn body_only_git_sync_publishes_from_sqlite_without_reading_the_global_graph() {
    let scratch = sace_host::ScratchDir::new("sqlite-body-only-sync").unwrap();
    let repo = scratch.path();
    git(repo, &["init", "-q", "-b", "main"]);
    git(repo, &["config", "user.name", "SACE Test"]);
    git(repo, &["config", "user.email", "sace-test@localhost"]);
    git(repo, &["config", "commit.gpgsign", "false"]);
    write_files(repo, &generated_files(60, 50));
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", "base"]);

    let adapter = line_adapter();
    let initial = adapter.import_repo(repo.to_str().unwrap()).unwrap();
    let mut sql = SqliteStore::open_in_memory(4).unwrap();
    let root = sql.ensure_root(initial, "main").unwrap();
    let base = git_output(repo, &["rev-parse", "HEAD"]);
    sql.record_git_checkout_provenance(&root, &base, "")
        .unwrap();
    sql.record_git_sha(&base, &root).unwrap();
    sql.record_git_ref_cursor("main", &base, &root).unwrap();
    let mut store = DeniesFullSnapshotReads(sql);
    let edit = file_text(20, 60, 50).replacen("s0 f021::s0", "s0   f021::s0", 1);
    write_files(repo, &BTreeMap::from([("src/f020.txt".to_string(), edit)]));
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", "body only"]);

    let report = sace_git::sync_from_git(
        &mut store,
        &adapter,
        repo,
        "HEAD~1",
        Some("HEAD"),
        "main",
        None,
    )
    .unwrap();
    assert_eq!(report.reimported_files, ["src/f020.txt".to_string()]);
    assert_eq!(
        report.symbols_written,
        BTreeSet::from(["f020::s0".to_string()])
    );

    let fresh = adapter.import_repo(repo.to_str().unwrap()).unwrap();
    let landed = report.commit.unwrap();
    assert_eq!(report.snapshot_id, fresh.snapshot_id);
    let graph = store.0.get_snapshot(&landed.snapshot_id).unwrap();
    assert_eq!(graph.containers, fresh.containers);
    for (id, symbol) in graph.symbols {
        assert_eq!(symbol.body, fresh.symbols[&id].body);
        assert_eq!(symbol.refs, fresh.symbols[&id].refs);
    }
    assert_eq!(
        store.get_git_ref_cursor("main").unwrap(),
        Some((report.git_to.clone(), landed.commit_id.clone()))
    );
    assert_eq!(
        store.resolve_git_sha(&report.git_to).unwrap(),
        Some(landed.commit_id.clone())
    );
    assert_eq!(
        store.git_checkout_provenance(&landed.commit_id).unwrap(),
        Some((report.git_to, String::new()))
    );
}

#[test]
fn structural_git_sync_relinks_from_indexed_facts_without_hydrating_the_graph() {
    let scratch = sace_host::ScratchDir::new("indexed-ts-sync").unwrap();
    let repo = scratch.path();
    git(repo, &["init", "-q", "-b", "main"]);
    git(repo, &["config", "user.name", "SACE Test"]);
    git(repo, &["config", "user.email", "sace-test@localhost"]);
    git(repo, &["config", "commit.gpgsign", "false"]);
    let caller = "import {first} from './first';\nimport {second} from './second';\nexport function callBoth() { return first() + second() }\n";
    fs::write(repo.join("caller.ts"), caller).unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", "baseline"]);

    let adapter = sace_adapter_ts::TsAdapter::default();
    let imported = adapter.import_repo(&repo.to_string_lossy()).unwrap();
    let mut sql = SqliteStore::open_in_memory(4).unwrap();
    let root = sql.ensure_root(imported, "main").unwrap();
    let base = git_output(repo, &["rev-parse", "HEAD"]);
    sql.record_git_checkout_provenance(&root, &base, "")
        .unwrap();
    sql.record_git_sha(&base, &root).unwrap();
    sql.record_git_ref_cursor("main", &base, &root).unwrap();
    let mut store = DeniesFullSnapshotReads(sql);
    for name in ["first", "second"] {
        fs::write(
            repo.join(format!("{name}.ts")),
            format!("export function {name}() {{ return 7; }}\n"),
        )
        .unwrap();
        git(repo, &["add", "-A"]);
        git(repo, &["commit", "-qm", name]);
        let report = sace_git::sync_from_git(
            &mut store,
            &adapter,
            repo,
            "HEAD~1",
            Some("HEAD"),
            "main",
            None,
        )
        .unwrap();
        assert!(report.indexed_reconciliation);
        assert!(!report.reconciled_entire_tree);
        let fresh = adapter.import_repo(&repo.to_string_lossy()).unwrap();
        let stored = store.0.get_snapshot(&report.snapshot_id).unwrap();
        assert_eq!(stored.live_symbols().count(), fresh.live_symbols().count());
        for (id, expected) in fresh.live_symbols() {
            let actual = &stored.symbols[id];
            assert!(sace_engine::slice::same_record(actual, expected), "{id}");
            assert_eq!(actual.source_line, expected.source_line, "{id}");
        }
    }
}
