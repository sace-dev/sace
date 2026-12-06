#![allow(clippy::unwrap_used, reason = "integration test helper")]

use axum::Router;
use axum::body::Body;
use http::{Request, Response, StatusCode};
use sace_server::auth::AgentClaims;
use sace_server::registry::{RegistryConfig, RepoRegistry};
use sace_server::sgp_http::{self, SgpBackend, SgpEnv, SgpSessionSeen};
use sace_server::{AppState, ServerConfig, auth, metrics};
use serde_json::json;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier, Condvar, Mutex, mpsc};
use std::thread;
use std::time::Duration;
use tower::ServiceExt as _;

/// Hang guard of the test thread's waits. Only a regression (a request stuck behind the held
/// cold open) gets near it; the proof itself is the gate's ordering, not elapsed time.
const HANG_GUARD: Duration = Duration::from_secs(30);

/// Longest a held cold open waits for the gate: far beyond [`HANG_GUARD`], so a request that
/// waited for it fails the guard first instead of passing late.
const GATE_LIMIT: Duration = Duration::from_mins(2);

const ADAPTER: &str = r"
import json
import sys
import time

with open(sys.argv[1], 'a', encoding='utf-8') as log:
    log.write('started\n')
time.sleep(0.4)
for line in sys.stdin:
    request = json.loads(line)
    print(json.dumps({'id': request['id'], 'ok': True, 'result': []}), flush=True)
";

struct Fixture {
    dir: PathBuf,
    startups: PathBuf,
    registry: Arc<RepoRegistry>,
}

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "sace-cold-open-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        let startups = dir.join("startups");
        let mut config = RegistryConfig::new(dir.clone());
        config.compiler.max_workers = 1;
        let registry = RepoRegistry::open(config, Arc::new(sace_sgp::SystemClock)).unwrap();
        let adapter = vec![
            sace_host::resolve_python(None)
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            "-u".to_string(),
            "-c".to_string(),
            ADAPTER.to_string(),
            startups.to_str().unwrap().to_string(),
        ];
        let repos = [
            ("repo-a", vec![("python".to_string(), adapter)]),
            ("repo-b", vec![]),
        ];
        for (id, adapters) in repos {
            let entry = registry.new_entry(id, None, adapters).unwrap();
            registry.register_repo(entry).unwrap();
        }
        Self {
            dir,
            startups,
            registry: Arc::new(registry),
        }
    }

    /// The SGP transport over the production [`AppState`] env, with every `repo-a` lookup held
    /// at the returned gate (each reports itself on the receiver first).
    fn gated_router(&self) -> (Router, String, Arc<Gate>, mpsc::Receiver<()>) {
        let auth = Arc::new(auth::TokenStore::new());
        let token = auth
            .mint_token(
                "reader",
                auth::Role::Read,
                vec![auth::ALL_REPOS.to_string()],
            )
            .unwrap()
            .token;
        let state = AppState::new(
            ServerConfig {
                data_dir: self.dir.clone(),
                ..ServerConfig::default()
            },
            auth,
            Arc::clone(&self.registry),
            Arc::new(metrics::ServerMetrics::new()),
        );
        let gate = Arc::new(Gate::default());
        let (entered, held) = mpsc::channel();
        let env = GatedEnv {
            inner: state,
            gate: Arc::clone(&gate),
            entered,
        };
        (
            sgp_http::router::<GatedEnv>().with_state(env),
            token,
            gate,
            held,
        )
    }
}

/// Holds every waiting call until the test opens it (bounded by [`GATE_LIMIT`]).
#[derive(Default)]
struct Gate {
    open: Mutex<bool>,
    opened: Condvar,
}

impl Gate {
    fn wait(&self) {
        let open = self.open.lock().unwrap();
        drop(
            self.opened
                .wait_timeout_while(open, GATE_LIMIT, |open| !*open)
                .unwrap(),
        );
    }

    fn open(&self) {
        *self.open.lock().unwrap() = true;
        self.opened.notify_all();
    }
}

/// The production env, except that `repo-a`'s repo lookup (its cold open, run by the transport)
/// reports itself and then stays blocked until the test opens the gate.
#[derive(Clone)]
struct GatedEnv {
    inner: AppState,
    gate: Arc<Gate>,
    entered: mpsc::Sender<()>,
}

impl SgpEnv for GatedEnv {
    fn authenticate(&self, bearer_token: &str) -> Option<AgentClaims> {
        self.inner.authenticate(bearer_token)
    }

    fn repo_backend(&self, repo_id: &str) -> Option<Arc<dyn SgpBackend>> {
        if repo_id == "repo-a" {
            let _ = self.entered.send(());
            self.gate.wait();
        }
        self.inner.repo_backend(repo_id)
    }

    fn now_ms(&self) -> u64 {
        self.inner.now_ms()
    }

    fn record_sgp_session(&self, seen: &SgpSessionSeen<'_>) {
        self.inner.record_sgp_session(seen);
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for id in ["repo-a", "repo-b"] {
            let _ = self.registry.unregister_repo(id);
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn concurrent_cold_open_reuses_handle_without_starting_adapters() {
    let fixture = Fixture::new();
    let start = Barrier::new(8);
    let handles = thread::scope(|scope| {
        let tasks: Vec<_> = (0..8)
            .map(|_| {
                scope.spawn(|| {
                    start.wait();
                    fixture.registry.open_or_get("repo-a").unwrap()
                })
            })
            .collect();
        tasks
            .into_iter()
            .map(|task| task.join().unwrap())
            .collect::<Vec<_>>()
    });
    assert!(
        handles
            .iter()
            .all(|handle| Arc::ptr_eq(handle, &handles[0]))
    );
    assert!(
        !fixture.startups.exists(),
        "opening the repo started an adapter"
    );
}

async fn request_head(router: Router, repo: &str, token: &str) -> Response<Body> {
    let body = json!({
        "steps": [{ "op": "head" }],
    });
    router
        .oneshot(
            Request::post(format!("/v1/repos/{repo}/sgp"))
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_cold_open_leaves_tokio_workers_available_for_another_repo() {
    let fixture = Fixture::new();
    let (router, token, gate, held) = fixture.gated_router();
    // As many held cold opens of `repo-a` as there are Tokio workers: if the transport ran the
    // repo lookup on a worker instead of a blocking thread, these two would occupy both.
    let slow: Vec<_> = (0..2)
        .map(|_| {
            let (router, token) = (router.clone(), token.clone());
            tokio::spawn(async move { request_head(router, "repo-a", &token).await.status() })
        })
        .collect();
    // The test body runs on the runtime's own thread, not a worker, so these blocking waits
    // (and the deadline below) still run if every worker is stuck.
    for _ in 0..2 {
        held.recv_timeout(HANG_GUARD)
            .expect("repo-a's SGP head request never reached its repo lookup");
    }

    let (completed, result) = mpsc::sync_channel(1);
    let fast = tokio::spawn(async move {
        let status = request_head(router, "repo-b", &token).await.status();
        let _ = completed.send(status);
    });
    // `repo-a` stays held until `repo-b` answered (or the guard trips): a `repo-b` request that
    // waited for a worker held by `repo-a` cannot answer before the gate opens.
    let status = result.recv_timeout(HANG_GUARD);
    let slow_finished = slow.iter().filter(|task| task.is_finished()).count();
    gate.open();
    for request in slow {
        assert_eq!(request.await.unwrap(), StatusCode::OK);
    }
    fast.await.unwrap();
    assert_eq!(
        status.expect("repo-b's SGP head request waited behind repo-a's held cold open"),
        StatusCode::OK
    );
    assert_eq!(
        slow_finished, 0,
        "a held repo-a cold open finished before the gate opened"
    );
    assert!(
        !fixture.startups.exists(),
        "an SGP head request started an adapter"
    );
}
