//! #223 over an in-process `SgpServer`: the admin `pull_from_git` tool refuses option-like,
//! URL-like and unconfigured remotes (and hostile branch / tracking ref names) before `git` runs,
//! a `[bridges.git]` remote that `git fetch` would read as an option or URL is refused at commit
//! time and never executed, and a server with a registered `repo_root` refuses to pull into any
//! other host path.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test-crate helpers (not only #[test] fns) abort on setup failure by design; \
              clippy.toml's allow-*-in-tests only covers #[test]/#[cfg(test)] items"
)]

use sace_adapter_config::ConfigAdapter;
use sace_adapter_text::TextAdapter;
use sace_engine::{LanguageAdapter, MemoryStore, ObjectStore, RouterAdapter};
use sace_sgp::{SgpServer, ToolRequest};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "sace-sgp-223-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn git(dir: &Path, args: &[&str]) {
    let out = sace_host::command("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A scratch dir holding a bare `origin.git` with one commit on `main` and two clones of it,
/// `work` and `other`.
fn fixture(tag: &str) -> PathBuf {
    let base = scratch(tag);
    let origin = base.join("origin.git");
    let origin_str = origin.to_str().unwrap();
    git(&base, &["init", "-q", "--bare", "-b", "main", origin_str]);
    git(&base, &["init", "-q", "-b", "main", "seed"]);
    let seed = base.join("seed");
    fs::write(seed.join("a.txt"), "a\n").unwrap();
    git(&seed, &["add", "a.txt"]);
    git(
        &seed,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "commit",
            "-q",
            "-m",
            "a",
        ],
    );
    git(&seed, &["push", "-q", origin_str, "main"]);
    git(&base, &["clone", "-q", origin_str, "work"]);
    git(&base, &["clone", "-q", origin_str, "other"]);
    base
}

struct Harness {
    server: SgpServer,
    store: MemoryStore,
    adapter: RouterAdapter,
}

impl Harness {
    /// `server` over a graph imported from `files` (a scratch tree, not a Git checkout).
    fn new(server: SgpServer, files: &[(&str, &str)]) -> Self {
        let dir = scratch("graph");
        for (rel, text) in files {
            fs::write(dir.join(rel), text).unwrap();
        }
        let adapter = RouterAdapter::new()
            .with("config", Box::new(ConfigAdapter::new()))
            .with_fallback("text", Box::new(TextAdapter::new()));
        let snap = adapter.import_repo(&dir.to_string_lossy()).unwrap();
        Self {
            server,
            store: MemoryStore::init_with_root(snap, "main").0,
            adapter,
        }
    }

    fn tool(&mut self, tool: &str, params: Value) -> (bool, Value) {
        let resp = self.server.handle(
            &mut self.store,
            &self.adapter,
            &ToolRequest {
                session_id: "admin".into(),
                tool: tool.into(),
                params,
            },
        );
        (resp.ok, resp.result)
    }

    fn ok(&mut self, tool: &str, params: Value) -> Value {
        let (ok, result) = self.tool(tool, params);
        assert!(ok, "{tool} failed: {result}");
        result
    }

    /// `pull_from_git(params)`, which must fail; its error text.
    fn failed_pull(&mut self, params: Value) -> String {
        let (ok, result) = self.tool("pull_from_git", params);
        assert!(!ok, "pull_from_git unexpectedly succeeded: {result}");
        result.to_string()
    }

    /// The live `sace.toml` symbol at `main` whose body holds `needle`.
    fn config_symbol(&self, needle: &str) -> (String, String) {
        let head = self.store.get_ref("main").unwrap();
        let commit = self.store.get_commit(&head).unwrap();
        let snap = self.store.get_snapshot(&commit.snapshot_id).unwrap();
        let cid = snap
            .containers
            .values()
            .find(|c| c.path_meta == "sace.toml")
            .unwrap()
            .container_id
            .clone();
        snap.symbols
            .values()
            .find(|sv| sv.alive && sv.container_id == cid && sv.body.contains(needle))
            .map(|sv| (sv.symbol_id.clone(), sv.body.clone()))
            .unwrap()
    }
}

#[test]
fn explicit_option_like_and_url_like_remotes_are_refused_and_never_executed() {
    let base = fixture("explicit");
    let work = base.join("work");
    let marker = base.join("pwned");
    let mut h = Harness::new(
        SgpServer::new(2, 16).with_repo_root(&work),
        &[("notes.txt", "notes\n")],
    );
    for remote in [
        format!("--upload-pack=touch {}", marker.display()),
        "-v".to_string(),
        "--all".to_string(),
        format!("ext::sh -c touch% {}", marker.display()),
        "file:///nonexistent/repo.git".to_string(),
    ] {
        let err = h.failed_pull(json!({ "repo": work, "remote": remote }));
        assert!(err.contains("invalid remote"), "{remote}: {err}");
    }
    assert!(!marker.exists(), "a hostile remote reached git");
}

#[test]
fn unconfigured_remotes_and_hostile_ref_names_are_refused() {
    let base = fixture("names");
    let work = base.join("work");
    let mut h = Harness::new(
        SgpServer::new(2, 16).with_repo_root(&work),
        &[("notes.txt", "notes\n")],
    );
    for (remote, expected) in [
        ("upstream", "not configured"),
        ("../origin.git", "not configured"),
        (r"C:\Users\fixture\origin.git", "invalid remote"),
    ] {
        let err = h.failed_pull(json!({ "repo": work, "remote": remote }));
        assert!(err.contains(expected), "{remote}: {err}");
    }
    let err = h.failed_pull(json!({ "repo": work, "remote_branch": "--upload-pack=sh" }));
    assert!(err.contains("invalid branch"), "{err}");
    let err = h.failed_pull(json!({ "repo": work, "tracking_ref": "-x" }));
    assert!(err.contains("invalid tracking_ref"), "{err}");
}

#[test]
fn bridges_git_hostile_remote_is_refused_at_commit_and_never_executed() {
    let base = fixture("bridges");
    let work = base.join("work");
    let marker = base.join("pwned");
    let hostile = format!("--upload-pack=touch${{IFS}}{}", marker.display());

    // Committing a `[bridges.git] remote` that git would read as an option or URL is refused.
    let mut h = Harness::new(
        SgpServer::new(2, 16).with_repo_root(&work),
        &[("sace.toml", "[bridges.git]\nremote = \"origin\"\n")],
    );
    let (sym, body) = h.config_symbol("remote");
    // JSON string literals also work as TOML basic strings once DEL is escaped.
    let toml_string = |value: &str| {
        serde_json::to_string(value)
            .unwrap()
            .replace('\u{7f}', "\\u007f")
    };
    for value in [
        hostile.as_str(),
        "ext::sh",
        "evil.example:repo",
        r"C:\Users\fixture\origin.git",
    ] {
        let tx = h.ok("begin_tx", json!({}))["tx_id"].as_u64().unwrap();
        let edited = body.replace("\"origin\"", &toml_string(value));
        h.ok(
            "write_symbol",
            json!({ "tx_id": tx, "symbol_id": sym, "body": edited }),
        );
        let (ok, result) = h.tool("commit", json!({ "tx_id": tx }));
        assert!(!ok, "{value}: {result}");
        let error = result.to_string();
        assert!(
            error.contains("bridges.git.remote") && error.contains("plain Git name"),
            "{value}: {result}"
        );
    }

    // A graph that already holds the value (e.g. synced from Git, bypassing the commit check)
    // never hands it to git: the invalid sace.toml falls back to the built-in `origin`.
    let mut h = Harness::new(
        SgpServer::new(2, 16).with_repo_root(&work),
        &[(
            "sace.toml",
            &format!("[bridges.git]\nremote = {}\n", toml_string(&hostile)),
        )],
    );
    let err = h.failed_pull(json!({ "repo": work }));
    assert!(err.contains("no Git cursor recorded"), "{err}");
    assert!(!marker.exists(), "the [bridges.git] payload reached git");
}

#[test]
fn a_server_with_a_repo_root_refuses_to_pull_any_other_host_path() {
    let base = fixture("pinned");
    let work = base.join("work");
    let mut h = Harness::new(
        SgpServer::new(2, 16).with_repo_root(&work),
        &[("notes.txt", "notes\n")],
    );
    for repo in [
        base.join("other"),
        base.join("origin.git"),
        work.join("missing"),
        PathBuf::from("/"),
    ] {
        let err = h.failed_pull(json!({ "repo": repo }));
        assert!(err.contains("repo_root"), "{}: {err}", repo.display());
    }
    // The registered checkout itself (however it is spelled) passes and reaches the pull, which
    // stops at the missing cursor.
    for repo in [work.clone(), work.join(".")] {
        let err = h.failed_pull(json!({ "repo": repo }));
        assert!(err.contains("no Git cursor recorded"), "{err}");
    }
}

/// #234: a server WITHOUT a registered `repo_root` fails closed: `pull_from_git` never runs `git`
/// on whatever host path the caller names.
#[test]
fn a_server_without_a_repo_root_refuses_every_pull() {
    let base = fixture("unregistered");
    let work = base.join("work");
    let mut h = Harness::new(SgpServer::new(2, 16), &[("notes.txt", "notes\n")]);
    for repo in [work.clone(), base.join("other"), PathBuf::from("/")] {
        let err = h.failed_pull(json!({ "repo": repo, "from": "--all" }));
        assert!(err.contains("needs a registered repo_root"), "{err}");
    }
}

/// #234: an option-like `from` is refused before `git rev-parse` ever sees it.
#[test]
fn option_like_from_is_refused_by_pull_tool() {
    let base = fixture("from");
    let work = base.join("work");
    let mut h = Harness::new(
        SgpServer::new(2, 16).with_repo_root(&work),
        &[("notes.txt", "notes\n")],
    );
    for from in ["--all", "-q", "--git-dir=/"] {
        let err = h.failed_pull(json!({ "repo": work, "from": from, "fetch": false }));
        assert!(err.contains("invalid Git revision"), "{from}: {err}");
    }
}
