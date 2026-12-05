#![allow(clippy::unwrap_used, reason = "integration test helper")]

use axum::Router;
use axum::body::{Body, to_bytes};
use http::{Request, Response, StatusCode};
use sace_model::{Container, Snapshot};
use sace_server::registry::{RegistryConfig, RepoRegistry};
use sace_server::{AppState, ServerConfig, auth, build_router, maintenance_tick, metrics};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::Barrier;
use tower::ServiceExt as _;

const LANGUAGES: [(&str, &str); 5] = [
    ("rust", "lib.rs"),
    ("typescript", "index.ts"),
    ("python", "util.py"),
    ("vue", "Page.vue"),
    ("quint", "spec.qnt"),
];

const ADAPTER: &str = r"
import json
import os
import sys
import time

with open(sys.argv[1], 'a', encoding='utf-8') as log:
    log.write(f'{os.getpid()}\n')
# Leave enough time for concurrent requests to reach the cold slot.
time.sleep(0.15)

for line in sys.stdin:
    request = json.loads(line)
    method = request['method']
    reply = {'id': request['id'], 'ok': True}
    if method == 'project_container':
        params = request['params']
        path = params['snapshot']['containers'][params['container_id']]['path_meta']
        reply['result'] = {'files': {path: ''}, 'maps': {path: []}}
    elif method == 'validation_auxiliary_files':
        reply['result'] = []
    elif method == 'classify_compat':
        reply['result'] = {'compat': 'Identical'}
    else:
        reply.update(ok=False, error=f'unexpected method: {method}')
    print(json.dumps(reply), flush=True)
";

struct Fixture {
    dir: PathBuf,
    state: AppState,
    router: Router,
    token: String,
}

impl Fixture {
    fn new(idle_secs: u64) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "sace-lazy-adapter-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let mut config = RegistryConfig::new(&dir);
        config.compiler.max_workers = 4;
        config.adapter_idle_secs = idle_secs;
        let registry = RepoRegistry::open(config, Arc::new(sace_mcp::SystemClock)).unwrap();
        let python = sace_host::resolve_python(None).unwrap();
        let adapters = LANGUAGES
            .iter()
            .map(|(language, _)| {
                let log = dir.join(format!("{language}.pids"));
                fs::write(&log, "").unwrap();
                let command = vec![
                    python.to_string_lossy().into_owned(),
                    "-u".to_owned(),
                    "-c".to_owned(),
                    ADAPTER.to_owned(),
                    log.to_str().unwrap().to_owned(),
                ];
                ((*language).to_owned(), command)
            })
            .collect();
        let entry = registry.new_entry("polyglot", None, adapters).unwrap();
        let containers = LANGUAGES
            .iter()
            .map(|&(language, path)| {
                let id = format!("ctr_{language}");
                (id.clone(), Container::new(id, language, "file", path, true))
            })
            .collect();
        let snapshot = Snapshot::from_maps(BTreeMap::new(), containers);
        registry
            .import_snapshot(entry, "fixture", snapshot)
            .unwrap();

        let auth = Arc::new(auth::TokenStore::new());
        let token = auth
            .mint_token("reader", auth::Role::Read, vec!["polyglot".to_owned()])
            .unwrap()
            .token;
        let state = AppState::new(
            ServerConfig {
                data_dir: dir.clone(),
                // Raw canonical tools: opt out of the enforced default `sgp` profile.
                ..ServerConfig::default()
            },
            auth,
            Arc::new(registry),
            Arc::new(metrics::ServerMetrics::new()),
        );
        let router = build_router(state.clone());
        Self {
            dir,
            state,
            router,
            token,
        }
    }

    fn pids(&self, language: &str) -> Vec<u32> {
        fs::read_to_string(self.dir.join(format!("{language}.pids")))
            .unwrap()
            .lines()
            .map(|line| line.parse().unwrap())
            .collect()
    }

    async fn post_sgp(&self, session: &str, body: Value) -> Response<Body> {
        let request = Request::post("/v1/repos/polyglot/sgp")
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {}", self.token))
            .header("x-sace-session", session);
        self.router
            .clone()
            .oneshot(request.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap()
    }

    fn open_session() -> String {
        static NEXT_SESS: AtomicU64 = AtomicU64::new(0);
        format!("lazy-sess-{}", NEXT_SESS.fetch_add(1, Ordering::Relaxed))
    }

    async fn project(&self, session: &str, path: &str) {
        let response = self
            .post_sgp(
                session,
                json!({
                    "steps": [{
                        "op": "read",
                        "targets": [path],
                        "scope": "file",
                        "bodies": true,
                    }],
                }),
            )
            .await;
        let result = read_json(response).await;
        assert_eq!(result["ok"], true, "{result}");
        assert_eq!(
            result["result"]["steps"][0]["result"]["containers"][0]["files"][path], "",
            "{result}"
        );
    }

    async fn adapter_status(&self, language: &str) -> Value {
        let response = self
            .router
            .clone()
            .oneshot(
                Request::get("/v1/status")
                    .header("authorization", format!("Bearer {}", self.token))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = read_json(response).await;
        let repo = &status["repos"][0];
        assert_eq!(repo["repo_id"], "polyglot", "{status}");
        repo["adapters"]
            .as_array()
            .unwrap()
            .iter()
            .find(|adapter| adapter["language"] == language)
            .unwrap()
            .clone()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.state.registry.unregister_repo("polyglot");
        let _ = fs::remove_dir_all(&self.dir);
    }
}

async fn read_json(response: Response<Body>) -> Value {
    let status = response.status();
    let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    serde_json::from_slice(&body).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unused_languages_stay_asleep_until_first_touch() {
    let fixture = Fixture::new(0);
    let unopened = fixture.adapter_status("typescript").await;
    assert_eq!(unopened["health"], "idle");
    assert_eq!(unopened["residency"], "sleeping");

    let session = Fixture::open_session();
    for (language, _) in LANGUAGES {
        assert!(fixture.pids(language).is_empty(), "{language} started");
    }
    fixture.project(&session, "lib.rs").await;
    assert_eq!(fixture.pids("rust").len(), 1);
    for (language, _) in LANGUAGES.into_iter().skip(1) {
        assert!(fixture.pids(language).is_empty(), "{language} started");
        let sleeping = fixture.adapter_status(language).await;
        assert_eq!(sleeping["health"], "healthy", "{sleeping}");
        assert_eq!(sleeping["residency"], "sleeping", "{sleeping}");
        assert_eq!(sleeping["live_pids"], 0, "{sleeping}");
        assert_eq!(sleeping["rss_bytes"], 0, "{sleeping}");
        assert!(sleeping["last_used_ms"].is_null(), "{sleeping}");
    }

    fixture.project(&session, "index.ts").await;
    assert_eq!(fixture.pids("typescript").len(), 1);
    let active = fixture.adapter_status("typescript").await;
    assert_eq!(active["health"], "healthy", "{active}");
    assert_eq!(active["residency"], "active", "{active}");
    assert_eq!(active["live_pids"], 1, "{active}");
    assert_eq!(active["idle_ttl_secs"], 0, "{active}");
    assert!(active["last_used_ms"].is_u64(), "{active}");
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    assert!(active["rss_bytes"].as_u64().unwrap() > 0, "{active}");

    maintenance_tick(&fixture.state).await;
    assert_eq!(fixture.adapter_status("typescript").await["live_pids"], 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_requests_start_one_cold_sidecar() {
    const REQUESTS: usize = 8;
    let fixture = Arc::new(Fixture::new(0));
    let start = Arc::new(Barrier::new(REQUESTS + 1));
    let mut tasks = Vec::with_capacity(REQUESTS);
    for _ in 0..REQUESTS {
        let session = Fixture::open_session();
        let fixture = Arc::clone(&fixture);
        let start = Arc::clone(&start);
        tasks.push(tokio::spawn(async move {
            start.wait().await;
            fixture.project(&session, "index.ts").await;
        }));
    }
    assert!(fixture.pids("typescript").is_empty());
    start.wait().await;
    for task in tasks {
        task.await.unwrap();
    }
    assert_eq!(fixture.pids("typescript").len(), 1);
    let active = fixture.adapter_status("typescript").await;
    assert_eq!(active["live_pids"], 1, "{active}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_maintenance_reaps_child_and_next_request_respawns() {
    let fixture = Fixture::new(1);
    let session = Fixture::open_session();
    fixture.project(&session, "index.ts").await;
    let pids = fixture.pids("typescript");
    assert_eq!(pids.len(), 1);
    let active = fixture.adapter_status("typescript").await;
    assert_eq!(active["residency"], "active", "{active}");
    assert_eq!(active["idle_ttl_secs"], 1, "{active}");

    let sleeping = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            maintenance_tick(&fixture.state).await;
            let adapter = fixture.adapter_status("typescript").await;
            if adapter["residency"] == "sleeping" {
                break adapter;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(sleeping["live_pids"], 0, "{sleeping}");
    assert_eq!(sleeping["rss_bytes"], 0, "{sleeping}");
    assert_eq!(sleeping["last_used_ms"], active["last_used_ms"]);
    #[cfg(unix)]
    {
        let process = sace_host::command("ps")
            .args(["-o", "stat=", "-p", &pids[0].to_string()])
            .output()
            .unwrap();
        assert_eq!(process.status.code(), Some(1), "{process:?}");
        assert!(
            String::from_utf8_lossy(&process.stdout).trim().is_empty(),
            "reaped PID {} still exists (possibly a zombie): {process:?}",
            pids[0]
        );
    }

    fixture.project(&session, "index.ts").await;
    let restarted = fixture.pids("typescript");
    assert_eq!(restarted.len(), 2);
    assert_ne!(restarted[0], restarted[1]);
    let active_again = fixture.adapter_status("typescript").await;
    assert_eq!(active_again["residency"], "active", "{active_again}");
    assert_eq!(active_again["live_pids"], 1, "{active_again}");
    assert!(
        active_again["last_used_ms"].as_u64().unwrap() > active["last_used_ms"].as_u64().unwrap()
    );
}

#[test]
fn adapter_idle_ttl_cli_validates_values_and_prefers_the_flag() {
    assert_eq!(ServerConfig::default().adapter_idle_secs, 600);
    let binary = env!("CARGO_BIN_EXE_sace-server");
    let help = sace_host::command(binary).arg("--help").output().unwrap();
    assert!(help.status.success());
    let help = String::from_utf8(help.stdout).unwrap();
    assert!(help.contains("--adapter-idle-secs <secs>"));
    assert!(help.contains("SACE_ADAPTER_IDLE_SECS, default 600, 0=off"));

    let validate = |environment: &str, flag: Option<&str>| {
        let output = sace_host::command(binary)
            .env("SACE_ADAPTER_IDLE_SECS", environment)
            .args(["serve", "--insecure-http", "--test-slots=0"])
            .args(flag)
            .output()
            .unwrap();
        assert!(!output.status.success());
        String::from_utf8(output.stderr).unwrap()
    };
    let bad_env = validate("-1", None);
    assert!(
        bad_env.contains("SACE_ADAPTER_IDLE_SECS must be"),
        "{bad_env}"
    );
    for accepted in [
        validate("0", None),
        validate("-1", Some("--adapter-idle-secs=0")),
    ] {
        assert!(accepted.contains("must be greater than zero"), "{accepted}");
    }
    let bad_flag = validate("0", Some("--adapter-idle-secs=invalid"));
    assert!(
        bad_flag.contains("invalid --adapter-idle-secs"),
        "{bad_flag}"
    );
}
