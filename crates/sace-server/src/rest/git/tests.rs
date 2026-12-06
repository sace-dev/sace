//! Route, RBAC and status/conflict mapping against a fake backend whose `git_status` reads a
//! real in-memory commit DAG.

use super::*;
use crate::rest::mock::MockRestBackend;
use crate::rest::router;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, header};
use http_body_util::BodyExt;
use sace_engine::MemoryStore;
use sace_model::Commit;
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

type PullCall = (String, String, GitPullParams);

#[derive(Clone)]
struct GitHarness {
    backend: MockRestBackend,
    store: Arc<Mutex<MemoryStore>>,
    pulls: Arc<Mutex<Vec<PullCall>>>,
    exports: Arc<Mutex<Vec<sace_git::pr::ExportPrRequest>>>,
}

impl Default for GitHarness {
    fn default() -> Self {
        let store = Arc::new(Mutex::new(MemoryStore::default()));
        let pulls = Arc::new(Mutex::new(Vec::new()));
        let exports = Arc::new(Mutex::new(Vec::new()));
        let store_h = Arc::clone(&store);
        let pulls_h = Arc::clone(&pulls);
        let exports_h = Arc::clone(&exports);
        let backend = MockRestBackend::default();
        backend.with(|s| {
            for (tok, agent, role) in [
                ("reader-tok", "reader", Role::Read),
                ("committer-tok", "agent-a", Role::Commit),
                ("admin-tok", "admin", Role::Admin),
            ] {
                s.tokens.insert(
                    tok.to_string(),
                    MockRestBackend::claims(agent, role, &["alpha"]),
                );
            }
            s.on_git_status = Some(Arc::new(move |_repo_id, target_ref, tracking_ref| {
                let guard = store_h.lock().unwrap();
                status_from_store(&*guard, target_ref, tracking_ref)
            }));
            s.on_git_pull = Some(Arc::new(move |repo_id, claims, params| {
                pulls_h.lock().unwrap().push((
                    repo_id.to_string(),
                    claims.agent_id.clone(),
                    params.clone(),
                ));
                if params.branch == "conflicted" {
                    Ok(json!({
                        "fetched": params.fetch,
                        "sync": { "git_to": "b".repeat(40) },
                        "merged": false,
                        "merge_commit": null,
                        "conflicts": [{ "symbol_id": "sym_x", "kind": "symbol" }],
                    }))
                } else {
                    Ok(json!({
                        "fetched": params.fetch,
                        "sync": { "git_to": "b".repeat(40) },
                        "merged": true,
                        "merge_commit": "c9",
                        "conflicts": [],
                    }))
                }
            }));
            s.on_git_pr = Some(Arc::new(move |repo_id, request| {
                assert_eq!(repo_id, "alpha");
                exports_h.lock().unwrap().push(request.clone());
                Ok(sace_git::pr::ExportPrReport {
                    base_git_sha: "a".repeat(40),
                    base_commit_id: "base".to_string(),
                    target_commit_id: "target".to_string(),
                    dry_run: request.dry_run,
                    pushed: false,
                    receipts_recorded: 0,
                    slices: Vec::new(),
                    export_dir: None,
                    manifest_path: None,
                })
            }));
        });
        Self {
            backend,
            store,
            pulls,
            exports,
        }
    }
}

impl GitHarness {
    fn pulls(&self) -> Vec<PullCall> {
        self.pulls.lock().unwrap().clone()
    }
}

fn commit(store: &mut MemoryStore, parents: &[&str], seq: u64) -> String {
    let parents = parents.iter().map(ToString::to_string).collect();
    let commit = Commit::new(parents, format!("snap{seq}"), "agent", seq, BTreeSet::new());
    ObjectStore::put_commit(store, commit).unwrap()
}

/// `c1 <- c2 <- c3` on `main`, `origin-main` at `c1`, `diverged` at `side` (child of `c1`).
fn history() -> (GitHarness, [String; 4]) {
    let fake = GitHarness::default();
    let ids = {
        let mut store = fake.store.lock().unwrap();
        let c1 = commit(&mut store, &[], 1);
        let c2 = commit(&mut store, &[&c1], 2);
        let c3 = commit(&mut store, &[&c2], 3);
        let side = commit(&mut store, &[&c1], 4);
        store.cas_ref("main", None, c3.clone()).unwrap();
        store.cas_ref("origin-main", None, c1.clone()).unwrap();
        store.cas_ref("diverged", None, side.clone()).unwrap();
        store
            .record_git_ref_cursor("origin-main", &"a".repeat(40), &c1)
            .unwrap();
        [c1, c2, c3, side]
    };
    (fake, ids)
}

async fn send(
    app: &Router,
    method: &str,
    uri: &str,
    token: Option<&str>,
    body: Option<&str>,
) -> (StatusCode, Value) {
    let mut request = Request::builder().method(method).uri(uri);
    if let Some(token) = token {
        request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let body = body.map_or_else(Body::empty, |b| Body::from(b.to_string()));
    let response = app
        .clone()
        .oneshot(request.body(body).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn git_pr_route_requires_commit_and_returns_export_report() {
    let fake = GitHarness::default();
    let app = router::<MockRestBackend>().with_state(fake.backend.clone());
    let uri = "/v1/repos/alpha/git/pr";
    let (status, _) = send(&app, "POST", uri, Some("reader-tok"), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = send(
        &app,
        "POST",
        "/v1/repos/beta/git/pr",
        Some("committer-tok"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    for invalid in [
        r#"{"repo":"/tmp"}"#,
        r#"{"authenticated_exporter":"admin"}"#,
        "[]",
    ] {
        let (status, _) = send(&app, "POST", uri, Some("committer-tok"), Some(invalid)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
    assert!(fake.exports.lock().unwrap().is_empty());

    let request = json!({
        "ref": "feature",
        "commits": ["c1"],
        "agent": "selected-author",
        "stack": true,
        "groups": [["src/lib.rs"]],
        "branch_prefix": "sace/example",
        "title": "Example",
        "draft": true,
        "dry_run": true,
        "push": true,
        "open_pr": true,
    });
    let request_json = request.to_string();
    let (status, body) = send(
        &app,
        "POST",
        uri,
        Some("committer-tok"),
        Some(&request_json),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body,
        json!({
            "ok": true,
            "repo": "alpha",
            "report": {
                "base_git_sha": "a".repeat(40),
                "base_commit_id": "base",
                "target_commit_id": "target",
                "dry_run": true,
                "pushed": false,
                "receipts_recorded": 0,
                "slices": [],
            }
        })
    );
    let (status, _) = send(&app, "POST", uri, Some("admin-tok"), None).await;
    assert_eq!(status, StatusCode::OK);
    let exports = fake.exports.lock().unwrap();
    assert_eq!(exports.len(), 2);
    assert_eq!(serde_json::to_value(&exports[0]).unwrap(), request);
    assert_eq!(
        exports[0].authenticated_exporter.as_deref(),
        Some("agent-a")
    );
    assert_eq!(exports[1].authenticated_exporter.as_deref(), Some("admin"));
}

#[test]
fn pull_request_defaults_and_validation() {
    let params = GitPullRequest::default().resolve().unwrap();
    assert_eq!(
        params,
        GitPullParams {
            remote: "origin".to_string(),
            branch: "main".to_string(),
            tracking_ref: "origin-main".to_string(),
            target_ref: "main".to_string(),
            from: None,
            fetch: true,
        }
    );
    for bad in [
        GitPullRequest {
            remote: Some("--upload-pack=evil".to_string()),
            ..GitPullRequest::default()
        },
        GitPullRequest {
            branch: Some("  ".to_string()),
            ..GitPullRequest::default()
        },
        GitPullRequest {
            from: Some("abc\n123".to_string()),
            ..GitPullRequest::default()
        },
        GitPullRequest {
            tracking_ref: Some("x".repeat(MAX_NAME_LEN + 1)),
            ..GitPullRequest::default()
        },
        GitPullRequest {
            tracking_ref: Some("main".to_string()),
            ..GitPullRequest::default()
        },
    ] {
        let err = bad.clone().resolve().unwrap_err();
        assert_eq!(err.status, StatusCode::BAD_REQUEST, "{bad:?}");
    }
}

#[test]
fn pull_defaults_come_from_bridges_git_and_explicit_fields_still_win() {
    let bridge = GitBridge {
        remote: Some("upstream".to_string()),
        branch: Some("master".to_string()),
        tracking_ref: None,
        ..GitBridge::default()
    };
    let params = GitPullRequest::default().resolve_with(&bridge).unwrap();
    assert_eq!(params.remote, "upstream");
    assert_eq!(params.branch, "master");
    assert_eq!(params.tracking_ref, "upstream-master");
    let explicit = GitPullRequest {
        branch: Some("release".to_string()),
        ..GitPullRequest::default()
    }
    .resolve_with(&bridge)
    .unwrap();
    assert_eq!(explicit.branch, "release");
    assert_eq!(explicit.tracking_ref, "upstream-release");
    let pinned = GitPullRequest {
        tracking_ref: Some("manual-cursor".into()),
        ..GitPullRequest::default()
    }
    .resolve_with(&bridge)
    .unwrap();
    assert_eq!(pinned.tracking_ref, "manual-cursor");
}

#[test]
fn status_from_store_reports_ancestry_and_missing_tracking_ref() {
    let (fake, [c1, _c2, c3, side]) = history();
    let store = fake.store.lock().unwrap();
    let status = status_from_store(&*store, "main", "origin-main").unwrap();
    assert_eq!(status.target_commit_id, c3);
    assert_eq!(status.tracking_commit_id.as_deref(), Some(c1.as_str()));
    assert_eq!(status.tracking_is_ancestor_of_target, Some(true));
    assert_eq!(status.target_ahead_commits, Some(2));
    assert_eq!(status.last_synced_git_sha, Some("a".repeat(40)));

    let diverged = status_from_store(&*store, "main", "diverged").unwrap();
    assert_eq!(diverged.tracking_commit_id.as_deref(), Some(side.as_str()));
    assert_eq!(diverged.tracking_is_ancestor_of_target, Some(false));
    assert_eq!(diverged.target_ahead_commits, Some(2));

    let missing = status_from_store(&*store, "main", "origin-dev").unwrap();
    assert_eq!(missing.tracking_commit_id, None);
    assert_eq!(missing.tracking_is_ancestor_of_target, None);
    assert_eq!(missing.target_ahead_commits, None);

    let err = status_from_store(&*store, "nope", "origin-main").unwrap_err();
    assert_eq!(err.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn git_status_route_needs_read_and_degrades_to_nulls() {
    let (fake, [c1, _c2, c3, side]) = history();
    let app = router::<MockRestBackend>().with_state(fake.backend);
    let base = "/v1/repos/alpha/git/status";

    let (status, _) = send(&app, "GET", base, None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = send(
        &app,
        "GET",
        "/v1/repos/beta/git/status",
        Some("reader-tok"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    for token in ["reader-tok", "committer-tok", "admin-tok"] {
        let (status, body) = send(&app, "GET", base, Some(token), None).await;
        assert_eq!(status, StatusCode::OK, "{token}: {body}");
        assert_eq!(
            body,
            json!({
                "ok": true,
                "repo": "alpha",
                "target_ref": "main",
                "target_commit_id": c3,
                "tracking_ref": "origin-main",
                "tracking_commit_id": c1,
                "last_synced_git_sha": "a".repeat(40),
                "tracking_is_ancestor_of_target": true,
                "target_ahead_commits": 2,
            })
        );
    }

    let uri = format!("{base}?target_ref=main&tracking_ref=diverged");
    let (status, body) = send(&app, "GET", &uri, Some("reader-tok"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["tracking_commit_id"], json!(side));
    assert_eq!(body["tracking_is_ancestor_of_target"], json!(false));

    let uri = format!("{base}?tracking_ref=git/upstream/dev");
    let (status, body) = send(&app, "GET", &uri, Some("reader-tok"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for field in [
        "tracking_commit_id",
        "last_synced_git_sha",
        "tracking_is_ancestor_of_target",
        "target_ahead_commits",
    ] {
        assert_eq!(body[field], Value::Null, "{field}: {body}");
    }

    let (status, body) = send(
        &app,
        "GET",
        &format!("{base}?target_ref=nope"),
        Some("reader-tok"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    for bad in ["?target_ref=-x", "?tracking_ref=", "?ref=main"] {
        let (status, body) = send(
            &app,
            "GET",
            &format!("{base}{bad}"),
            Some("reader-tok"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {body}");
    }
}

#[tokio::test]
async fn git_pull_route_needs_commit_and_maps_conflicts_to_409() {
    let fake = GitHarness::default();
    let app = router::<MockRestBackend>().with_state(fake.backend.clone());
    let url = "/v1/repos/alpha/git/pull";

    let (status, _) = send(&app, "POST", url, None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, body) = send(&app, "POST", url, Some("reader-tok"), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, _) = send(
        &app,
        "POST",
        "/v1/repos/beta/git/pull",
        Some("committer-tok"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(fake.pulls().is_empty());

    // Empty body: every default, run as the caller.
    let (status, body) = send(&app, "POST", url, Some("committer-tok"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["ok"], json!(true));
    assert_eq!(body["repo"], json!("alpha"));
    assert_eq!(body["report"]["merged"], json!(true));
    assert_eq!(body["report"]["merge_commit"], json!("c9"));
    assert_eq!(
        fake.pulls()[0],
        (
            "alpha".to_string(),
            "agent-a".to_string(),
            GitPullRequest::default().resolve().unwrap()
        )
    );

    let custom = r#"{"remote":"upstream","branch":"dev","tracking_ref":"git/upstream/dev","target_ref":"main","from":"abc1234","fetch":false}"#;
    let (status, body) = send(&app, "POST", url, Some("admin-tok"), Some(custom)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["report"]["fetched"], json!(false));
    let (_, agent, params) = fake.pulls()[1].clone();
    assert_eq!(agent, "admin");
    assert_eq!(params.remote, "upstream");
    assert_eq!(params.branch, "dev");
    assert_eq!(params.tracking_ref, "git/upstream/dev");
    assert_eq!(params.from.as_deref(), Some("abc1234"));
    assert!(!params.fetch);

    // A symbol conflict is a 409 that still carries the full report.
    let (status, body) = send(
        &app,
        "POST",
        url,
        Some("committer-tok"),
        Some(r#"{"branch":"conflicted"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["ok"], json!(false));
    assert_eq!(body["error"]["code"], json!("merge_conflict"));
    assert_eq!(body["report"]["merged"], json!(false));
    assert_eq!(body["report"]["conflicts"][0]["symbol_id"], json!("sym_x"));

    for bad in [
        r#"{"tracking_ref":"main"}"#,
        r#"{"bogus":1}"#,
        r#"{"remote":"--upload-pack=x"}"#,
        "not json",
    ] {
        let (status, body) = send(&app, "POST", url, Some("committer-tok"), Some(bad)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {body}");
    }
    assert_eq!(fake.pulls().len(), 3);
}

/// `git -C dir <args>` with a fixed identity; panics with stderr on failure.
fn git_in(dir: &std::path::Path, args: &[&str]) -> String {
    let out = sace_host::command("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=sace-test",
            "-c",
            "user.email=sace-test@example.invalid",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

const LEAN_A: &str = "theorem pulled : True := trivial -- commit A\n";
const LEAN_B: &str = "theorem pulled : True := trivial -- commit B\n";

/// Server `repo_root` (`mirror`) of a bare `origin`, plus the teammate checkout `seed` that
/// pushes to it.
struct MirrorFixture {
    seed: std::path::PathBuf,
    mirror: std::path::PathBuf,
    sha_a: String,
    store: MemoryStore,
    adapter: sace_adapter_md::MarkdownAdapter,
}

impl MirrorFixture {
    /// Commit A (adapted `README.md` + unadapted `proofs/pulled.lean`) cloned into
    /// `mirror` and imported into a `MemoryStore` with `main` and `origin-main` at A and
    /// the Git cursor recorded, as `sace-server repo add --import` leaves it.
    fn new(tag: &str, autocrlf: bool) -> Self {
        use sace_engine::LanguageAdapter as _;
        let root = std::env::temp_dir().join(format!(
            "sace-server-pull-worktree-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let seed = root.join("seed");
        let origin = root.join("origin.git");
        let mirror = root.join("mirror");
        std::fs::create_dir_all(seed.join("proofs")).unwrap();
        git_in(&seed, &["init", "--quiet", "--initial-branch=main"]);
        git_in(&seed, &["config", "core.autocrlf", "false"]);
        std::fs::write(seed.join("README.md"), "# Notes\n\nAlpha.\n").unwrap();
        std::fs::write(seed.join("proofs/pulled.lean"), LEAN_A).unwrap();
        git_in(&seed, &["add", "-A"]);
        git_in(&seed, &["commit", "--quiet", "-m", "A"]);
        let (seed_s, origin_s, mirror_s) = (
            seed.to_str().unwrap(),
            origin.to_str().unwrap(),
            mirror.to_str().unwrap(),
        );
        git_in(&root, &["clone", "--quiet", "--bare", seed_s, origin_s]);
        git_in(&seed, &["remote", "add", "origin", origin_s]);
        git_in(
            &root,
            &[
                "clone",
                "--quiet",
                "--config",
                &format!("core.autocrlf={autocrlf}"),
                origin_s,
                mirror_s,
            ],
        );
        let sha_a = git_in(&mirror, &["rev-parse", "HEAD"]);

        let adapter = <sace_adapter_md::MarkdownAdapter as Default>::default();
        let mut store = MemoryStore::default();
        let snapshot = adapter.import_repo(mirror_s).unwrap();
        let snapshot_id = store.put_snapshot(snapshot).unwrap();
        let commit_a = ObjectStore::put_commit(
            &mut store,
            Commit::new(Vec::new(), snapshot_id, "seed", 1, BTreeSet::new()),
        )
        .unwrap();
        store.cas_ref("main", None, commit_a.clone()).unwrap();
        store
            .cas_ref("origin-main", None, commit_a.clone())
            .unwrap();
        store.record_git_sha(&sha_a, &commit_a).unwrap();
        store
            .record_git_ref_cursor("origin-main", &sha_a, &commit_a)
            .unwrap();
        Self {
            seed,
            mirror,
            sha_a,
            store,
            adapter,
        }
    }

    /// A teammate pushes commit B editing BOTH the adapted `README.md` and the unadapted
    /// `proofs/pulled.lean`; returns B's SHA.
    fn teammate_pushes_b(&self) -> String {
        std::fs::write(self.seed.join("README.md"), "# Notes\n\nBeta.\n").unwrap();
        std::fs::write(self.seed.join("proofs/pulled.lean"), LEAN_B).unwrap();
        git_in(&self.seed, &["commit", "--quiet", "-am", "B"]);
        git_in(&self.seed, &["push", "--quiet", "origin", "main"]);
        git_in(&self.seed, &["rev-parse", "HEAD"])
    }

    fn mirror_head(&self) -> String {
        git_in(&self.mirror, &["rev-parse", "HEAD"])
    }

    fn mirror_lean(&self) -> String {
        std::fs::read_to_string(self.mirror.join("proofs/pulled.lean")).unwrap()
    }

    fn pull(&mut self) -> sace_git::PullReport {
        let opts = sace_git::PullOptions {
            agent: "puller",
            ..sace_git::PullOptions::default()
        };
        pull_into_repo_root(&mut self.store, &self.adapter, &self.mirror, &opts).unwrap()
    }
}

#[test]
fn pull_fast_forwards_a_stale_repo_root_so_unadapted_files_match_the_pulled_commit() {
    let mut fx = MirrorFixture::new("ff", false);
    let sha_b = fx.teammate_pushes_b();

    // #95: the bare Git bridge lands B in SACE but leaves repo_root's files at A.
    let opts = sace_git::PullOptions {
        agent: "puller",
        ..sace_git::PullOptions::default()
    };
    let bare = sace_git::pull_from_git(&mut fx.store, &fx.adapter, &fx.mirror, &opts).unwrap();
    assert!(bare.merged, "{bare:?}");
    assert_eq!(bare.sync.git_to, sha_b);
    assert_eq!(bare.worktree, None);
    assert_eq!(fx.mirror_head(), fx.sha_a);
    assert_eq!(
        fx.mirror_lean(),
        LEAN_A,
        "stale unadapted file before the fix"
    );

    // The server's pull heals the already-stale checkout even though SACE is up to date.
    let healed = fx.pull();
    assert!(healed.merged, "{healed:?}");
    assert_eq!(
        healed.worktree,
        Some(sace_git::WorktreeSync::Advanced {
            from: fx.sha_a.clone(),
            to: sha_b.clone(),
        })
    );
    assert_eq!(fx.mirror_head(), sha_b);
    assert_eq!(fx.mirror_lean(), LEAN_B);
    assert_eq!(
        std::fs::read_to_string(fx.mirror.join("README.md")).unwrap(),
        "# Notes\n\nBeta.\n"
    );
    let report = serde_json::to_value(&healed).unwrap();
    assert_eq!(report["worktree"]["status"], json!("advanced"));

    let again = fx.pull();
    assert_eq!(
        again.worktree,
        Some(sace_git::WorktreeSync::UpToDate { head: sha_b })
    );
}

#[test]
fn pull_advances_a_clean_repo_root_in_the_same_call() {
    for (tag, autocrlf, expected) in [
        ("same-call-lf", false, LEAN_B),
        (
            "same-call-crlf",
            true,
            "theorem pulled : True := trivial -- commit B\r\n",
        ),
    ] {
        let mut fx = MirrorFixture::new(tag, autocrlf);
        let sha_b = fx.teammate_pushes_b();
        let report = fx.pull();
        assert!(report.merged, "{report:?}");
        assert!(
            matches!(
                report.worktree,
                Some(sace_git::WorktreeSync::Advanced { .. })
            ),
            "{report:?}"
        );
        assert_eq!(fx.mirror_head(), sha_b);
        assert_eq!(fx.mirror_lean(), expected);
    }
}

#[test]
fn pull_never_clobbers_uncommitted_edits_in_repo_root() {
    let mut fx = MirrorFixture::new("dirty", false);
    let sha_b = fx.teammate_pushes_b();
    let human = "theorem wip : True := trivial -- uncommitted human edit\n";
    std::fs::write(fx.mirror.join("proofs/pulled.lean"), human).unwrap();

    let report = fx.pull();
    assert!(report.merged, "the SACE pull still lands: {report:?}");
    assert_eq!(report.sync.git_to, sha_b);
    assert!(
        matches!(
            report.worktree,
            Some(sace_git::WorktreeSync::Skipped { .. })
        ),
        "{report:?}"
    );
    assert_eq!(fx.mirror_head(), fx.sha_a);
    assert_eq!(fx.mirror_lean(), human);
}

#[tokio::test]
async fn git_pr_route_requires_admin_for_export_dir() {
    let fake = GitHarness::default();
    let app = router::<MockRestBackend>().with_state(fake.backend.clone());
    let uri = "/v1/repos/alpha/git/pr";
    let payload = json!({
        "export_dir": "/tmp/sace-pr-out",
        "commits": ["c1"],
    })
    .to_string();

    let (status, body) = send(&app, "POST", uri, Some("committer-tok"), Some(&payload)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(fake.exports.lock().unwrap().is_empty());

    let (status, body) = send(&app, "POST", uri, Some("admin-tok"), Some(&payload)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let exports = fake.exports.lock().unwrap();
    assert_eq!(exports.len(), 1);
    assert_eq!(exports[0].export_dir.as_deref(), Some("/tmp/sace-pr-out"));
    assert_eq!(exports[0].commits.as_deref(), Some(&["c1".to_string()][..]));
}
