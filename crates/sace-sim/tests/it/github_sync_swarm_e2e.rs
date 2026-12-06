//! Full-stack GitHub sync swarm (#54 + #55 + #56 + #57) against a real bare Git `origin`, a
//! persistent `SqliteStore`, the in-process `SgpServer` (one session per agent) and the real
//! `tsgo` TypeScript adapter sidecar:
//!
//! - A: ten local agents edit ten distinct symbols of `src/swarm.ts` from ONE base HEAD while a
//!   teammate's PR edits two other symbols of the SAME file on `origin/main`; `pull_from_git`
//!   symbol-merges mid-swarm with zero lost local commits and zero overwritten teammate code.
//! - B: export receipts (#56) let an unchanged squash-merge of exported `X@v1` converge to the
//!   newer local `X@v2` with no false conflict, while a reviewer's edit of `X` on GitHub fails
//!   closed (`merged: false` + `SymbolConflict`, `origin-main` synced, `main` untouched).
//! - C: that conflict is resolved in ONE `merge_branches(commits: ["origin-main"], resolutions)`
//!   call, and a surgical `export_git(base_ref: "origin-main")` yields a minimal diff against
//!   `origin/main` that never reverts the teammate's or the reviewer's work.
//!
//! Requires `adapters/ts` to be built (`npm ci && npm run build` inside `adapters/ts`).

use sace_adapter_stdio::StdioAdapter;
use sace_engine::{ObjectStore, SoundnessMode};
use sace_model::{Snapshot, SymbolVersion};
use sace_sgp::{SgpServer, ToolRequest};
use sace_store_sqlite::SqliteStore;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

/// Symbols `f0..f11` of `src/swarm.ts`: agents own `f0..f9`, the teammate `f10` / `f11`.
const SYMBOLS: usize = 12;

/// Number of concurrent local SACE agents in scenario A.
const AGENTS: usize = 10;

const SWARM_TS: &str = "src/swarm.ts";

const TSCONFIG: &str = r#"{
  "compilerOptions": {
    "target": "ES2022",
    "module": "NodeNext",
    "moduleResolution": "NodeNext",
    "strict": true,
    "noEmit": true,
    "skipLibCheck": true,
    "types": []
  },
  "include": ["src"]
}
"#;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn spawn_tsgo(repo_root: &Path) -> StdioAdapter {
    let script = workspace_root().join("adapters/ts/dist/index.js");
    assert!(
        script.exists(),
        "build adapters/ts first: missing {}",
        script.display()
    );
    StdioAdapter::spawn_with_env(
        "typescript",
        SoundnessMode::StaticSound,
        "node",
        &[script.to_str().unwrap()],
        &[
            ("SACE_TS_ENGINE", "tsgo"),
            ("SACE_REPO_ROOT", repo_root.to_str().unwrap()),
        ],
    )
    .expect("spawn tsgo adapter sidecar")
}

/// Run git hermetically (fixed identity, no hooks, no signing, no prompts); returns stdout.
fn git(dir: &Path, args: &[&str]) -> String {
    let out = sace_host::command("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=SACE Test",
            "-c",
            "user.email=sace-test@localhost",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "init.defaultBranch=main",
        ])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?} in {} failed: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn fresh_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("sace_ghswarm_{tag}_{}", crate::unique_suffix()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    sace_host::canonical_plain(&dir).unwrap()
}

/// `return x + <i>;` — the pristine statement of `f<i>` (unique in the file: `;` ends it).
fn pristine(i: usize) -> String {
    format!("return x + {i};")
}

/// `src/swarm.ts`: twelve independent exported functions `f0..f11` behind a header comment.
fn swarm_source() -> String {
    let mut src = String::from("// Swarm fixture: one independent helper per agent.\n");
    for i in 0..SYMBOLS {
        write!(
            src,
            "\nexport function f{i}(x: number): number {{\n  {}\n}}\n",
            pristine(i)
        )
        .unwrap();
    }
    src
}

/// The local checkout, its bare `origin`, the SACE store (its `main` and `origin-main` both hold
/// the import of the pushed seed commit, with the Git cursor `--import` records), and the
/// adapter.
struct Fixture {
    repo: PathBuf,
    origin: PathBuf,
    store: SqliteStore,
    adapter: StdioAdapter,
    server: SgpServer,
    tag: String,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let repo = fresh_dir(tag);
        git(&repo, &["init", "-q", "-b", "main"]);
        fs::write(repo.join("tsconfig.json"), TSCONFIG).unwrap();
        fs::create_dir_all(repo.join("src")).unwrap();
        fs::write(repo.join(SWARM_TS), swarm_source()).unwrap();
        fs::write(
            repo.join("src/other.ts"),
            "// Untouched by everyone.\nexport const ANSWER: number = 42;\n",
        )
        .unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "seed"]);
        let origin = fresh_dir(&format!("{tag}_origin"));
        git(&origin, &["init", "-q", "--bare", "-b", "main"]);
        git(
            &repo,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        git(&repo, &["push", "-q", "origin", "main"]);
        git(&repo, &["fetch", "-q", "origin"]);

        let adapter = spawn_tsgo(&repo);
        let db = fresh_dir(&format!("{tag}_db"));
        let mut store = SqliteStore::open(db.join("sace.db"), 8).expect("open sqlite store");
        let root = store
            .ensure_root(adapter.import_repo(repo.to_str().unwrap()).unwrap(), "main")
            .unwrap();
        let seed = git(&repo, &["rev-parse", "HEAD"]).trim().to_string();
        store.record_git_sha(&seed, &root).unwrap();
        store.cas_ref("origin-main", None, root.clone()).unwrap();
        store
            .record_git_ref_cursor("origin-main", &seed, &root)
            .unwrap();
        // #234: pull_from_git only pulls into the server's registered checkout.
        let server = SgpServer::new(3, 64).with_repo_root(&repo);
        Self {
            repo,
            origin,
            store,
            adapter,
            server,
            tag: tag.to_string(),
        }
    }

    /// One SGP tool call as `session` (each agent is its own session).
    fn call(&mut self, session: &str, tool: &str, params: Value) -> (bool, Value) {
        let resp = self.server.handle(
            &mut self.store,
            &self.adapter,
            &ToolRequest {
                session_id: session.to_string(),
                tool: tool.to_string(),
                params,
            },
        );
        (resp.ok, resp.result)
    }

    fn ok(&mut self, session: &str, tool: &str, params: Value) -> Value {
        let (ok, r) = self.call(session, tool, params);
        assert!(ok, "`{tool}` as {session} failed: {r:#}");
        r
    }

    fn head(&self, ref_name: &str) -> String {
        self.store.get_ref(ref_name).unwrap()
    }

    fn snapshot(&self, ref_name: &str) -> Snapshot {
        self.store.head_snapshot(ref_name).unwrap().1
    }

    /// Symbol id of `f<i>` (ids are stable across refs).
    fn sid(&self, i: usize) -> String {
        find(&self.snapshot("main"), &format!("f{i}"))
            .symbol_id
            .clone()
    }

    /// `session` opens a tx on `main` and stages `old -> new` inside `f<i>`; returns the tx id.
    fn stage_edit(&mut self, session: &str, i: usize, old: &str, new: &str) -> u64 {
        let sid = self.sid(i);
        let tx = self.ok(session, "begin_tx", json!({ "agent_id": session }))["tx_id"]
            .as_u64()
            .unwrap();
        self.ok(
            session,
            "replace_in_symbol",
            json!({ "tx_id": tx, "symbol_id": sid, "old": old, "new": new }),
        );
        tx
    }

    fn commit(&mut self, session: &str, tx: u64) -> String {
        let c = self.ok(
            session,
            "commit",
            json!({ "tx_id": tx, "message": format!("{session}: edit") }),
        );
        c["commit_id"].as_str().unwrap().to_string()
    }

    /// One local agent edit of `f<i>` committed on `main`; returns the commit id.
    fn agent_edit(&mut self, session: &str, i: usize, old: &str, new: &str) -> String {
        let tx = self.stage_edit(session, i, old, new);
        self.commit(session, tx)
    }

    fn pull(&mut self) -> Value {
        let repo = self.repo.to_str().unwrap().to_string();
        self.ok("puller", "pull_from_git", json!({ "repo": repo }))
    }

    /// A fresh teammate clone of `origin` (`main` checked out).
    fn teammate_clone(&self, who: &str) -> PathBuf {
        let clone = fresh_dir(&format!("{}_{who}", self.tag));
        git(
            &clone,
            &[
                "clone",
                "-q",
                self.origin.to_str().unwrap(),
                clone.to_str().unwrap(),
            ],
        );
        clone
    }
}

fn find<'a>(snap: &'a Snapshot, name: &str) -> &'a SymbolVersion {
    snap.live_symbols()
        .map(|(_, sv)| sv)
        .find(|sv| sv.display_name == name)
        .unwrap_or_else(|| panic!("symbol `{name}` not found"))
}

fn body(snap: &Snapshot, i: usize) -> String {
    find(snap, &format!("f{i}")).body.clone()
}

/// Rewrite every `(old, new)` in `rel` of the `clone` work tree (each `old` must be present).
fn rewrite(clone: &Path, rel: &str, edits: &[(String, String)]) {
    let path = clone.join(rel);
    let mut text = fs::read_to_string(&path).unwrap();
    for (old, new) in edits {
        assert!(text.contains(old.as_str()), "edit anchor missing: {old}");
        text = text.replace(old.as_str(), new);
    }
    fs::write(&path, text).unwrap();
}

/// Commit everything in `clone` and push its `branch` to `origin`; returns the pushed SHA.
fn commit_and_push(clone: &Path, branch: &str, message: &str) -> String {
    git(clone, &["commit", "-qam", message]);
    git(clone, &["push", "-q", "origin", branch]);
    git(clone, &["rev-parse", "HEAD"]).trim().to_string()
}

/// `git diff --numstat <base>` of the `repo` work tree, one `added\tdeleted\tpath` per line.
fn numstat(repo: &Path, base: &str) -> Vec<String> {
    git(repo, &["diff", "--numstat", base])
        .lines()
        .map(ToString::to_string)
        .collect()
}

// ─────────────────────────────────────────────────────────────────────────────────────────
// A. Ten concurrent local agents + a teammate's PR in the SAME file
// ─────────────────────────────────────────────────────────────────────────────────────────

/// Agent `i`'s edit: `return x + i;` -> `return x + i * 100;`.
fn agent_new(i: usize) -> String {
    format!("return x + {i} * 100;")
}

/// The teammate's edit of `f<i>`: `return x + i;` -> `return x - i;`.
fn mate_new(i: usize) -> String {
    format!("return x - {i};")
}

#[test]
fn ten_agents_and_a_teammate_pr_in_the_same_file_merge_with_nothing_lost() {
    let mut fx = Fixture::new("swarm10");
    let main0 = fx.head("main");
    let tracking0 = fx.head("origin-main");

    // All ten agents open their tx on the SAME base HEAD and stage one distinct symbol each.
    let txs: Vec<(String, u64)> = (0..AGENTS)
        .map(|i| {
            let agent = format!("agent-{i}");
            let tx = fx.stage_edit(&agent, i, &pristine(i), &agent_new(i));
            (agent, tx)
        })
        .collect();

    // Half the swarm lands before GitHub moves...
    let mut landed = Vec::new();
    for (agent, tx) in &txs[..AGENTS / 2] {
        landed.push(fx.commit(agent, *tx));
    }

    // ...a teammate's PR edits f10 + f11 of the SAME file and is merged on GitHub...
    let mate = fx.teammate_clone("teammate");
    rewrite(
        &mate,
        SWARM_TS,
        &[(pristine(10), mate_new(10)), (pristine(11), mate_new(11))],
    );
    let mate_sha = commit_and_push(&mate, "main", "teammate PR: f10 + f11");

    // ...and the pull symbol-merges it while five txs are still open on the old base.
    let main_before_pull = fx.head("main");
    let rep = fx.pull();
    eprintln!("[swarm pull] {}", serde_json::to_string(&rep).unwrap());
    assert_eq!(rep["fetched"], json!(true), "{rep:#}");
    assert_eq!(rep["merged"], json!(true), "{rep:#}");
    assert_eq!(rep["outcome"], json!("merged"), "{rep:#}");
    assert_eq!(rep["conflicts"], json!([]), "{rep:#}");
    assert_eq!(rep["sync"]["git_to"], json!(mate_sha), "{rep:#}");
    assert_eq!(
        rep["sync"]["changes"]["modified"],
        json!([SWARM_TS]),
        "{rep:#}"
    );
    let merge_id = rep["merge_commit"]["commit_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(fx.head("main"), merge_id);
    let parents = fx.store.get_commit(&merge_id).unwrap().parents;
    assert!(parents.contains(&main_before_pull), "{parents:?}");
    assert!(parents.contains(&rep["tracking_commit_id"].as_str().unwrap().to_string()));
    let tracking = fx.head("origin-main");
    assert_ne!(
        tracking, tracking0,
        "origin-main advanced to the teammate commit"
    );
    assert_eq!(
        fx.store.get_git_ref_cursor("origin-main").unwrap(),
        Some((mate_sha.clone(), tracking.clone()))
    );

    // The other half commits AFTER the pull from its stale base: nothing is rejected or lost.
    for (agent, tx) in &txs[AGENTS / 2..] {
        landed.push(fx.commit(agent, *tx));
    }
    assert_eq!(landed.len(), AGENTS);

    let head = fx.head("main");
    let history = fx.store.ancestors(&head).unwrap();
    let mut reachable: BTreeSet<&String> = BTreeSet::new();
    for c in &landed {
        assert!(*c == head || history.contains(c), "agent commit {c} lost");
        reachable.insert(c);
    }
    assert_eq!(reachable.len(), AGENTS, "ten distinct agent commits");
    assert!(history.contains(&main0) && history.contains(&tracking));

    let snap = fx.snapshot("main");
    for i in 0..AGENTS {
        assert!(
            body(&snap, i).contains(&agent_new(i)),
            "agent-{i} edit lost"
        );
    }
    for i in [10, 11] {
        assert!(
            body(&snap, i).contains(&mate_new(i)),
            "teammate's f{i} overwritten: {}",
            body(&snap, i)
        );
    }
    // The mirror holds exactly GitHub: the teammate's edits, none of the local ones.
    let mirror = fx.snapshot("origin-main");
    for i in 0..AGENTS {
        assert!(body(&mirror, i).contains(&pristine(i)));
    }
    assert!(body(&mirror, 10).contains(&mate_new(10)));
    let authors: BTreeSet<String> = landed
        .iter()
        .map(|c| fx.store.get_commit(c).unwrap().agent_id)
        .collect();
    assert_eq!(
        authors.len(),
        AGENTS,
        "each commit authored by its agent: {authors:?}"
    );

    // Nothing new on GitHub: the next pull is a no-op.
    let again = fx.pull();
    assert_eq!(again["outcome"], json!("up_to_date"), "{again:#}");
    assert_eq!(again["merged"], json!(true));
    assert_eq!(fx.head("main"), head);

    // A surgical PR export against origin-main is the ten agent edits and nothing else.
    // #219: `pull_from_git` fetches into SACE's private tracking ref instead of mutating `origin/main`.
    let fetched_ref = "refs/sace/remotes/origin/main";
    git(
        &fx.repo,
        &["switch", "-q", "-c", "agents/swarm", fetched_ref],
    );
    let out = fx.repo.to_str().unwrap().to_string();
    let exported = fx.ok(
        "exporter",
        "export_git",
        json!({ "out_dir": out, "ref": "main", "surgical": true, "base_ref": "origin-main" }),
    );
    assert_eq!(exported["files_written"], json!([SWARM_TS]), "{exported:#}");
    assert_eq!(
        numstat(&fx.repo, fetched_ref),
        [format!("{AGENTS}\t{AGENTS}\t{SWARM_TS}")]
    );
    let text = fs::read_to_string(fx.repo.join(SWARM_TS)).unwrap();
    assert!(text.contains(&mate_new(10)) && text.contains(&mate_new(11)));
    assert!(text.starts_with("// Swarm fixture"), "header kept: {text}");
}

// ─────────────────────────────────────────────────────────────────────────────────────────
// B / C. Export receipts across a GitHub squash-merge, conflict resolution, clean re-export
// ─────────────────────────────────────────────────────────────────────────────────────────

const X_V1: &str = "return x + 1000;";

const X_V2: &str = "return x + 2000;";
const X_REVIEW: &str = "return x + 1500;";

/// Shared #56 setup on symbol `X = f0`: SACE commits `X@v1` on `main` and exports it surgically
/// (receipts recorded) as PR branch `sace/x` pushed to `origin`; a local agent then advances
/// `X@v2` on `main`; GitHub squash-merges the PR into `origin/main` after `review` (a reviewer
/// commit on the PR branch, when given). Returns the squash-merge SHA.
fn export_then_squash_merge(fx: &mut Fixture, review: Option<&str>) -> String {
    let c1 = fx.agent_edit("agent-x", 0, &pristine(0), X_V1);
    git(&fx.repo, &["switch", "-q", "-c", "sace/x", "origin/main"]);
    let out = fx.repo.to_str().unwrap().to_string();
    let rep = fx.ok(
        "exporter",
        "export_git",
        json!({ "out_dir": out, "ref": "main", "surgical": true, "base_ref": "origin-main" }),
    );
    assert_eq!(rep["files_written"], json!([SWARM_TS]), "{rep:#}");
    assert!(
        rep["export_receipts"]["recorded"].as_u64().unwrap() >= 1,
        "export must record receipts: {rep:#}"
    );
    let x = fx.sid(0);
    let v1 = fx.snapshot("main").symbols[&x].clone();
    assert_eq!(v1.last_commit, c1);
    assert!(
        fx.store
            .lookup_export_provenance(&x, &v1.version_hash)
            .unwrap()
            .is_some(),
        "receipt for X@v1"
    );
    commit_and_push(&fx.repo, "sace/x", "SACE export: X v1");
    git(&fx.repo, &["switch", "-q", "main"]);

    // Meanwhile a local agent advances X to v2 on SACE main.
    fx.agent_edit("agent-x", 0, X_V1, X_V2);

    // GitHub: optional reviewer commit on the PR branch, then a squash-merge into main.
    let gh = fx.teammate_clone("github");
    git(&gh, &["switch", "-q", "-c", "sace/x", "origin/sace/x"]);
    if let Some(review) = review {
        rewrite(&gh, SWARM_TS, &[(X_V1.to_string(), review.to_string())]);
        commit_and_push(&gh, "sace/x", "reviewer suggestion");
    }
    git(&gh, &["switch", "-q", "main"]);
    git(&gh, &["merge", "--squash", "-q", "sace/x"]);
    commit_and_push(&gh, "main", "Squashed PR (#1)")
}

#[test]
fn unchanged_squash_merge_of_exported_v1_converges_to_local_v2_without_conflict() {
    let mut fx = Fixture::new("receipt_clean");
    let squash = export_then_squash_merge(&mut fx, None);
    let x = fx.sid(0);

    let rep = fx.pull();
    eprintln!("[clean pull] {}", serde_json::to_string(&rep).unwrap());
    assert_eq!(rep["sync"]["git_to"], json!(squash), "{rep:#}");
    assert_eq!(
        rep["sync"]["provenance_restored"],
        json!([x]),
        "the exact exported version keeps its provenance: {rep:#}"
    );
    assert_eq!(rep["merged"], json!(true), "{rep:#}");
    assert_eq!(
        rep["conflicts"],
        json!([]),
        "no false SymbolConflict: {rep:#}"
    );
    assert!(
        body(&fx.snapshot("main"), 0).contains(X_V2),
        "the newer local X@v2 wins"
    );
    assert!(body(&fx.snapshot("origin-main"), 0).contains(X_V1));
}

#[test]
fn reviewer_edit_conflict_resolves_in_one_merge_and_exports_a_minimal_diff() {
    let mut fx = Fixture::new("receipt_review");
    let squash = export_then_squash_merge(&mut fx, Some(X_REVIEW));
    let x = fx.sid(0);

    // A teammate also lands f1 on GitHub, and a local agent edits f2: both must survive.
    let mate = fx.teammate_clone("teammate");
    rewrite(&mate, SWARM_TS, &[(pristine(1), mate_new(1))]);
    let mate_sha = commit_and_push(&mate, "main", "teammate PR: f1");
    assert_eq!(
        git(&mate, &["rev-parse", "HEAD~1"]).trim(),
        squash,
        "PR squash is the base"
    );
    fx.agent_edit("agent-z", 2, &pristine(2), &agent_new(2));

    // B: the reviewer-modified X fails closed.
    let main_before = fx.head("main");
    let tracking_before = fx.head("origin-main");
    let rep = fx.pull();
    eprintln!("[review pull] {}", serde_json::to_string(&rep).unwrap());
    assert_eq!(rep["merged"], json!(false), "{rep:#}");
    assert_eq!(rep["outcome"], json!("conflicted"), "{rep:#}");
    assert_eq!(rep["merge_commit"], Value::Null, "{rep:#}");
    assert_eq!(
        rep["sync"]["provenance_restored"],
        json!([]),
        "a reviewer-modified version never reuses export provenance: {rep:#}"
    );
    let conflicts = rep["conflicts"].as_array().unwrap();
    let conflicted: Vec<&str> = conflicts
        .iter()
        .filter_map(|c| c["SymbolConflict"]["symbol_id"].as_str())
        .collect();
    assert_eq!(conflicted, [x.as_str()], "exactly X conflicts: {rep:#}");
    assert_eq!(fx.head("main"), main_before, "main untouched");
    let tracking = fx.head("origin-main");
    assert_ne!(tracking, tracking_before, "origin-main synced");
    assert_eq!(rep["tracking_commit_id"], json!(tracking));
    assert_eq!(
        fx.store.get_git_ref_cursor("origin-main").unwrap(),
        Some((mate_sha, tracking.clone()))
    );
    let mirror = fx.snapshot("origin-main");
    assert!(body(&mirror, 0).contains(X_REVIEW) && body(&mirror, 1).contains(&mate_new(1)));

    // C: resolve X in ONE merge_branches call keyed by the ref name `origin-main`.
    let combined = body(&fx.snapshot("main"), 0).replace(X_V2, "return x + 1500 + 2000;");
    let resolutions = json!({ x.clone(): combined.clone() });
    let preview = fx.ok(
        "resolver",
        "preview_merge",
        json!({ "commits": ["main", "origin-main"], "resolutions": &resolutions }),
    );
    assert_eq!(preview["ok"], json!(true), "{preview:#}");
    assert_eq!(fx.head("main"), main_before, "preview never moves main");
    let merged = fx.ok(
        "resolver",
        "merge_branches",
        json!({ "commits": ["origin-main"], "target_ref": "main", "resolutions": &resolutions }),
    );
    assert_ne!(merged["merged"], json!(false), "{merged:#}");
    let head = fx.head("main");
    assert_eq!(merged["commit_id"], json!(head), "{merged:#}");
    let parents = fx.store.get_commit(&head).unwrap().parents;
    assert!(
        parents.contains(&main_before) && parents.contains(&tracking),
        "N-parent merge of main + origin-main: {parents:?}"
    );
    let snap = fx.snapshot("main");
    assert_eq!(body(&snap, 0), combined, "resolved X lands");
    assert!(body(&snap, 1).contains(&mate_new(1)), "teammate's f1 kept");
    assert!(body(&snap, 2).contains(&agent_new(2)), "local f2 kept");
    let again = fx.pull();
    assert_eq!(again["outcome"], json!("up_to_date"), "{again:#}");

    // Surgical export against origin-main: only X and f2 change vs the fetched remote tip.
    // #219: `pull_from_git` fetches into SACE's private tracking ref instead of mutating `origin/main`.
    let fetched_ref = "refs/sace/remotes/origin/main";
    git(
        &fx.repo,
        &["switch", "-q", "-c", "agents/resolved", fetched_ref],
    );
    let out = fx.repo.to_str().unwrap().to_string();
    let exported = fx.ok(
        "exporter",
        "export_git",
        json!({ "out_dir": out, "ref": "main", "surgical": true, "base_ref": "origin-main" }),
    );
    assert_eq!(exported["files_written"], json!([SWARM_TS]), "{exported:#}");
    assert_eq!(
        numstat(&fx.repo, fetched_ref),
        [format!("2\t2\t{SWARM_TS}")]
    );
    let diff = git(&fx.repo, &["diff", fetched_ref]);
    assert!(
        diff.contains("-  return x + 1500;") && diff.contains("+  return x + 1500 + 2000;"),
        "{diff}"
    );
    assert!(
        !diff.contains(&format!("-  {}", mate_new(1))),
        "teammate never reverted: {diff}"
    );
    let text = fs::read_to_string(fx.repo.join(SWARM_TS)).unwrap();
    assert!(text.contains(&mate_new(1)) && text.contains(&agent_new(2)));
}
