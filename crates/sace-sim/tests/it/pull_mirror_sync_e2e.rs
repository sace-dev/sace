//! Issue #95 (P0) regression: `pull_from_git` must keep what `run_tests` materializes in sync
//! with the pulled commit, INCLUDING files no adapter owns.
//!
//! `run_tests` projects adapter-owned containers from the SACE snapshot but takes every other file
//! (proofs, configs, fixtures) from `repo_root`. When a teammate's commit changes BOTH a Rust file
//! and an unadapted `proofs/Spec.lean`, a pull that advances the SACE graph but leaves the
//! `repo_root` mirror at the old commit makes `run_tests` see v2 Rust over a STALE v1 `.lean`.
//!
//! Fixture: a real bare upstream + a managed checkout (`repo_root`) cloned from it, a persistent
//! `SqliteStore` holding the `--import` of Commit A (`main` / `origin-main` + Git cursor), the
//! production polyglot router (test-local Rust route + built-in text fallback, which does NOT
//! own `.lean`), and the in-process `sace-sgp` `SgpServer` driving `pull_from_git` / `run_tests`.
//!
//! 1. Clean checkout: after the pull, `run_tests` (committed ref AND staged tx, delta projection)
//!    sees v2 of BOTH `src/lib.rs` and `proofs/Spec.lean`.
//! 2. Dirty, unmanaged checkout: the pull still lands Commit B in SACE but never clobbers the
//!    user's uncommitted / untracked work (HEAD, status and bytes unchanged), and `run_tests`
//!    never writes into it.

use crate::authoring_and_tests_e2e::{tree_digest, unique_tmp};
use crate::text_containers_e2e::router;
use sace_engine::{LanguageAdapter, ObjectStore, RouterAdapter};
use sace_sgp::{SgpServer, ToolRequest};
use sace_store_sqlite::SqliteStore;
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};

/// Commit A `src/lib.rs` (owned by the Rust route).
const LIB_V1: &str = "pub fn spec_version() -> u32 {\n    1 // LIB_V1\n}\n";

/// Commit B `src/lib.rs`.
const LIB_V2: &str = "pub fn spec_version() -> u32 {\n    2 // LIB_V2\n}\n";

/// Commit A `proofs/Spec.lean`: no adapter owns `.lean`, so `run_tests` reads it from the mirror.
const SPEC_V1: &str = "-- SPEC_V1\ntheorem spec_version_eq : specVersion = 1 := rfl\n";

/// Commit B `proofs/Spec.lean`.
const SPEC_V2: &str = "-- SPEC_V2\ntheorem spec_version_eq : specVersion = 2 := rfl\n";

/// A user's uncommitted edit of a file Commit B also changes (must survive the pull).
const DIRTY_SPEC: &str = "-- DIRTY_LOCAL_WIP: uncommitted, must survive pull_from_git\n";

/// A user's untracked scratch file (must survive the pull).
const UNTRACKED_WIP: &str = "untracked scratch notes\n";

/// Run git hermetically (fixed identity, no signing); panics with stderr on failure.
fn git(dir: &Path, args: &[&str]) -> String {
    let out = sace_host::command("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=SACE E2E",
            "-c",
            "user.email=e2e@sace.invalid",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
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

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn read(root: &Path, rel: &str) -> String {
    fs::read_to_string(root.join(rel)).unwrap()
}

/// Commit every change of `clone` and push it to `origin main`; returns the new commit SHA.
fn commit_and_push(clone: &Path, message: &str) -> String {
    git(clone, &["add", "-A"]);
    git(clone, &["commit", "-q", "-m", message]);
    git(clone, &["push", "-q", "origin", "main"]);
    git(clone, &["rev-parse", "HEAD"]).trim().to_string()
}

/// `run_tests` must see v2 of BOTH files: never v2 Rust over a stale v1 `.lean` (#95).
fn assert_sees_v2_of_both(stdout: &str, ctx: &str) {
    assert!(
        stdout.contains("LIB_V2") && !stdout.contains("LIB_V1"),
        "{ctx}: run_tests must see src/lib.rs v2:\n{stdout}"
    );
    assert!(
        stdout.contains("SPEC_V2") && !stdout.contains("SPEC_V1"),
        "{ctx}: run_tests saw v2 Rust over a STALE proofs/Spec.lean (issue #95):\n{stdout}"
    );
}

/// A bare upstream, the managed checkout (`repo_root`) cloned from it, and SACE wired to both.
struct Fixture {
    base: PathBuf,
    origin: PathBuf,
    checkout: PathBuf,
    commit_a: String,
    store: SqliteStore,
    adapter: RouterAdapter,
    server: SgpServer,
}

impl Fixture {
    /// Upstream holds Commit A (`src/lib.rs` v1 + unadapted `proofs/Spec.lean` v1); the checkout is
    /// a clean clone at A; the store's `main` and `origin-main` hold the import of A with the Git
    /// cursor `--import` records; the `SgpServer`'s `repo_root` is the checkout.
    fn new(tag: &str) -> Self {
        let base = unique_tmp(&format!("pullmirror_{tag}"));
        fs::create_dir_all(&base).unwrap();
        let base = sace_host::canonical_plain(&base).unwrap();
        let origin = base.join("origin.git");
        fs::create_dir_all(&origin).unwrap();
        git(&origin, &["init", "-q", "--bare", "-b", "main"]);

        let seed = base.join("seed");
        fs::create_dir_all(&seed).unwrap();
        git(&seed, &["init", "-q", "-b", "main"]);
        write(&seed, "src/lib.rs", LIB_V1);
        write(&seed, "proofs/Spec.lean", SPEC_V1);
        git(
            &seed,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        let commit_a = commit_and_push(&seed, "A: lib v1 + Spec.lean v1");

        git(
            &base,
            &["clone", "-q", origin.to_str().unwrap(), "checkout"],
        );
        let checkout = base.join("checkout");
        assert_eq!(git(&checkout, &["rev-parse", "HEAD"]).trim(), commit_a);

        let adapter = router();
        let snap = adapter.import_repo(checkout.to_str().unwrap()).unwrap();
        assert!(
            snap.containers
                .values()
                .any(|c| c.path_meta == "src/lib.rs"),
            "src/lib.rs must be an adapter-owned container"
        );
        assert!(
            !snap.containers.values().any(|c| c
                .path_meta
                .rsplit('.')
                .next()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("lean"))),
            "proofs/Spec.lean must stay UNADAPTED (read from the repo_root mirror)"
        );
        let mut store = SqliteStore::open(base.join("sace.db"), 8).expect("open sqlite store");
        let root = store.ensure_root(snap, "main").unwrap();
        store.record_git_sha(&commit_a, &root).unwrap();
        store.cas_ref("origin-main", None, root.clone()).unwrap();
        store
            .record_git_ref_cursor("origin-main", &commit_a, &root)
            .unwrap();
        let server = SgpServer::new(2, 16).with_repo_root(&checkout);
        Self {
            base,
            origin,
            checkout,
            commit_a,
            store,
            adapter,
            server,
        }
    }

    fn call(&mut self, tool: &str, params: Value) -> Value {
        let resp = self.server.handle(
            &mut self.store,
            &self.adapter,
            &ToolRequest {
                session_id: "pull-mirror-e2e".into(),
                tool: tool.into(),
                params,
            },
        );
        assert!(resp.ok, "{tool} failed: {:#}", resp.result);
        resp.result
    }

    /// A teammate clones upstream and pushes Commit B changing BOTH files to v2; returns B.
    fn teammate_pushes_v2(&self) -> String {
        git(
            &self.base,
            &["clone", "-q", self.origin.to_str().unwrap(), "mate"],
        );
        let mate = self.base.join("mate");
        write(&mate, "src/lib.rs", LIB_V2);
        write(&mate, "proofs/Spec.lean", SPEC_V2);
        commit_and_push(&mate, "B: lib v2 + Spec.lean v2")
    }

    /// The SACE `pull_from_git` tool on the checkout; asserts it fetched and merged B cleanly.
    fn pull(&mut self, commit_b: &str) -> Value {
        let repo = self.checkout.to_str().unwrap().to_string();
        let rep = self.call("pull_from_git", json!({ "repo": repo }));
        eprintln!("[pull] {}", serde_json::to_string_pretty(&rep).unwrap());
        assert_eq!(rep["fetched"], json!(true));
        assert_eq!(rep["merged"], json!(true), "{rep:#}");
        assert_eq!(rep["conflicts"], json!([]));
        assert_eq!(rep["sync"]["git_to"], json!(commit_b));
        let (_, head) = self.store.head_snapshot("main").unwrap();
        assert!(
            head.symbols
                .values()
                .any(|s| s.alive && s.body.contains("LIB_V2")),
            "SACE main must hold Commit B's src/lib.rs"
        );
        rep
    }

    /// `cat src/lib.rs proofs/Spec.lean` in a `run_tests` sandbox (delta projection) of the
    /// committed `main` (`tx: None`) or an open staged tx; returns stdout.
    fn cat_both(&mut self, tx: Option<u64>) -> String {
        let mut params = json!({
            "command": "cat",
            "args": ["src/lib.rs", "proofs/Spec.lean"],
            "projection": "delta",
            "timeout_ms": 30_000,
        });
        match tx {
            Some(tx) => params["tx_id"] = json!(tx),
            None => params["ref"] = json!("main"),
        }
        let rep = self.call("run_tests", params);
        assert_eq!(rep["passed"], json!(true), "cat must succeed: {rep:#}");
        rep["stdout"].as_str().unwrap_or_default().to_string()
    }
}

#[cfg(unix)]
#[test]
fn pull_from_git_keeps_unadapted_files_in_sync_for_run_tests() {
    let mut fx = Fixture::new("clean");
    let before = fx.cat_both(None);
    assert!(
        before.contains("LIB_V1") && before.contains("SPEC_V1"),
        "before the pull run_tests must see Commit A:\n{before}"
    );

    let commit_b = fx.teammate_pushes_v2();
    fx.pull(&commit_b);
    eprintln!(
        "[checkout HEAD after pull] {} (A = {})",
        git(&fx.checkout, &["rev-parse", "HEAD"]).trim(),
        fx.commit_a
    );

    // Committed ref: never v2 Rust over a stale v1 `.lean`.
    assert_sees_v2_of_both(&fx.cat_both(None), "run_tests(ref main) after pull");
    // An agent's staged tx based on the pulled HEAD sees the same consistent tree.
    let tx = fx.call("begin_tx", json!({ "ref": "main" }))["tx_id"]
        .as_u64()
        .unwrap();
    assert_sees_v2_of_both(&fx.cat_both(Some(tx)), "run_tests(tx) after pull");
    fx.call("abort", json!({ "tx_id": tx }));
}

#[cfg(unix)]
#[test]
fn pull_from_git_never_clobbers_a_dirty_unmanaged_repo_root() {
    let mut fx = Fixture::new("dirty");
    // The user has uncommitted work on a file Commit B changes, plus an untracked file.
    write(&fx.checkout, "proofs/Spec.lean", DIRTY_SPEC);
    write(&fx.checkout, "notes/wip.local", UNTRACKED_WIP);
    let status_before = git(&fx.checkout, &["status", "--porcelain"]);
    assert!(
        status_before.contains("proofs/Spec.lean") && status_before.contains("notes/"),
        "{status_before}"
    );

    let commit_b = fx.teammate_pushes_v2();
    fx.pull(&commit_b);

    // The dirty checkout is left exactly as the user had it.
    assert_eq!(
        git(&fx.checkout, &["rev-parse", "HEAD"]).trim(),
        fx.commit_a,
        "pull_from_git moved the HEAD of a dirty repo_root"
    );
    assert_eq!(
        git(&fx.checkout, &["status", "--porcelain"]),
        status_before,
        "pull_from_git changed the working tree of a dirty repo_root"
    );
    assert_eq!(read(&fx.checkout, "proofs/Spec.lean"), DIRTY_SPEC);
    assert_eq!(read(&fx.checkout, "notes/wip.local"), UNTRACKED_WIP);
    assert_eq!(read(&fx.checkout, "src/lib.rs"), LIB_V1);

    // run_tests still projects SACE's pulled Rust and never writes into the dirty checkout.
    let digest = tree_digest(&fx.checkout);
    let out = fx.cat_both(None);
    assert!(
        out.contains("LIB_V2"),
        "run_tests must see SACE's src/lib.rs v2:\n{out}"
    );
    assert_eq!(
        tree_digest(&fx.checkout),
        digest,
        "run_tests mutated the dirty repo_root"
    );
}
