use super::*;
use axum::body::Body;
use axum::http::Request;
use http_body_util::BodyExt as _;
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use tower::ServiceExt as _;

struct FakeBackend {
    calls: AtomicUsize,
    overloaded: bool,
}

impl SgpBackend for FakeBackend {
    fn handle_jsonrpc(&self, _session_key: &str, msg: &Value) -> Option<Value> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let tool = msg["params"]["name"].as_str()?;
        if self.overloaded {
            return Some(json!({
                "jsonrpc": "2.0",
                "id": null,
                "error": {
                    "code": rpc_code::OVERLOADED,
                    "message": "memory budget full",
                    "data": {
                        "reason": "budget_full",
                        "retry_after_secs": 2,
                        "retry_after_ms": 2000,
                        "pressure_level": "yellow",
                        "tx_alive": true,
                    }
                }
            }));
        }
        let result = match tool {
            "head" => json!({
                "ref": "main",
                "resolved_from": "ref",
                "commit_id": "abc123",
                "snapshot_id": "snap1",
            }),
            "list_branches" => json!({ "branches": ["main"] }),
            "log_commits" => json!({ "commits": [] }),
            _ => json!({ "ok": true }),
        };
        let body = json!({ "ok": true, "result": result });
        Some(json!({
            "jsonrpc": "2.0",
            "id": null,
            "result": {
                "isError": false,
                "content": [{ "type": "text", "text": body.to_string() }]
            }
        }))
    }
}

#[derive(Clone)]
struct FakeEnv {
    backend: Arc<FakeBackend>,
    default_repo: Option<String>,
}

impl SgpEnv for FakeEnv {
    fn authenticate(&self, bearer: &str) -> Option<AgentClaims> {
        (bearer == "tok-commit").then(|| AgentClaims {
            agent_id: "agent-a".into(),
            role: Role::Commit,
            repos: vec!["*".into()],
            allow_paths: Vec::new(),
            deny_paths: Vec::new(),
            allow_protected: false,
        })
    }

    fn repo_backend(&self, repo_id: &str) -> Option<Arc<dyn SgpBackend>> {
        if repo_id == "demo" {
            let cloned = Arc::clone(&self.backend);
            let backend: Arc<dyn SgpBackend> = cloned;
            Some(backend)
        } else {
            None
        }
    }
    fn default_repo_id(&self) -> Option<String> {
        self.default_repo.clone()
    }
}

async fn post_json(
    app: &Router,
    uri: &str,
    token: Option<&str>,
    headers: &[(&str, &str)],
    body: Value,
) -> (StatusCode, HeaderMap, Value) {
    let mut builder = Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/json");
    if let Some(tok) = token {
        builder = builder.header(AUTHORIZATION, format!("Bearer {tok}"));
    }
    for (k, v) in headers {
        builder = builder.header(*k, *v);
    }
    let req = builder
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let hdrs = resp.headers().clone();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&bytes).unwrap();
    (status, hdrs, json)
}

#[tokio::test]
async fn direct_post_v1_sgp_and_repo_route_work_without_mcp_handshake() {
    let backend = Arc::new(FakeBackend {
        calls: AtomicUsize::new(0),
        overloaded: false,
    });
    let env = FakeEnv {
        backend: Arc::clone(&backend),
        default_repo: Some("demo".into()),
    };
    let app = router::<FakeEnv>().with_state(env);

    let (status, hdrs, body) = post_json(
        &app,
        "/v1/sgp",
        Some("tok-commit"),
        &[(SGP_SESSION_HEADER, "sess-1")],
        json!({ "steps": [{ "op": "head" }] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(hdrs.get(SGP_SESSION_HEADER).unwrap(), "sess-1");
    assert!(hdrs.get(SGP_SERVER_VERSION_HEADER).is_some());
    assert_eq!(body["ok"], true);
    assert_eq!(body["result"]["steps"][0]["op"], "head");

    let (status2, _, body2) = post_json(
        &app,
        "/v1/repos/demo/sgp",
        Some("tok-commit"),
        &[],
        json!({ "session_id": "sess-2", "steps": [{ "op": "branch", "action": "list" }] }),
    )
    .await;
    assert_eq!(status2, StatusCode::OK);
    assert_eq!(body2["ok"], true);
    assert_eq!(body2["result"]["steps"][0]["result"]["branches"][0], "main");
}

#[tokio::test]
async fn direct_sgp_enforces_auth_idempotency_and_backpressure_429() {
    let backend = Arc::new(FakeBackend {
        calls: AtomicUsize::new(0),
        overloaded: false,
    });
    let env = FakeEnv {
        backend: Arc::clone(&backend),
        default_repo: Some("demo".into()),
    };
    let app = router::<FakeEnv>().with_state(env);

    let (status, hdrs, body) = post_json(
        &app,
        "/v1/sgp",
        None,
        &[],
        json!({ "steps": [{ "op": "head" }] }),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(hdrs.contains_key(WWW_AUTHENTICATE));
    assert_eq!(body["ok"], false);
    assert_eq!(body["error"]["code"], "unauthorized");

    let before = backend.calls.load(Ordering::SeqCst);
    let (s1, _, b1) = post_json(
        &app,
        "/v1/repos/demo/sgp",
        Some("tok-commit"),
        &[(IDEMPOTENCY_KEY_HEADER, "k-1")],
        json!({ "steps": [{ "op": "branch", "action": "list" }] }),
    )
    .await;
    assert_eq!(s1, StatusCode::OK);
    let after_first = backend.calls.load(Ordering::SeqCst);
    assert!(after_first > before);

    let (s2, _, b2) = post_json(
        &app,
        "/v1/repos/demo/sgp",
        Some("tok-commit"),
        &[(IDEMPOTENCY_KEY_HEADER, "k-1")],
        json!({ "steps": [{ "op": "branch", "action": "list" }] }),
    )
    .await;
    assert_eq!(s2, StatusCode::OK);
    assert_eq!(b1, b2);
    assert_eq!(backend.calls.load(Ordering::SeqCst), after_first);

    let (s3, _, b3) = post_json(
        &app,
        "/v1/repos/demo/sgp",
        Some("tok-commit"),
        &[(IDEMPOTENCY_KEY_HEADER, "k-1")],
        json!({ "steps": [{ "op": "head" }] }),
    )
    .await;
    assert_eq!(s3, StatusCode::CONFLICT);
    assert_eq!(b3["error"]["code"], "idempotency_conflict");

    let overloaded = FakeEnv {
        backend: Arc::new(FakeBackend {
            calls: AtomicUsize::new(0),
            overloaded: true,
        }),
        default_repo: Some("demo".into()),
    };
    let app_429 = router::<FakeEnv>().with_state(overloaded);
    let (s429, hdrs429, b429) = post_json(
        &app_429,
        "/v1/sgp",
        Some("tok-commit"),
        &[(IDEMPOTENCY_KEY_HEADER, "k-bp")],
        json!({ "steps": [{ "op": "head" }] }),
    )
    .await;
    assert_eq!(s429, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(hdrs429.get(RETRY_AFTER).unwrap(), "2");
    assert_eq!(b429["ok"], false);
    assert_eq!(b429["result"]["error"]["code"], "budget_full");
    assert_eq!(b429["result"]["error"]["retry_after_ms"], 2000);
}

#[derive(Default)]
struct RecordingLogState {
    entries: BTreeMap<(String, String), (String, Option<Value>)>,
    recorded_keys: Vec<String>,
    finish_threads: Vec<std::thread::ThreadId>,
    abandon_threads: Vec<std::thread::ThreadId>,
}

struct RecordingLog {
    state: Mutex<RecordingLogState>,
    abandon_tx: Option<tokio::sync::mpsc::UnboundedSender<(String, std::thread::ThreadId)>>,
}

impl RecordingLog {
    fn new() -> Self {
        Self {
            state: Mutex::new(RecordingLogState::default()),
            abandon_tx: None,
        }
    }

    fn with_abandon_notifier(
        tx: tokio::sync::mpsc::UnboundedSender<(String, std::thread::ThreadId)>,
    ) -> Self {
        Self {
            state: Mutex::new(RecordingLogState::default()),
            abandon_tx: Some(tx),
        }
    }
}

impl IdempotencyLog for RecordingLog {
    fn claim(&self, agent_id: &str, key: &str, fingerprint: &str) -> IdempotencyClaim {
        let mut g = self.state.lock().unwrap();
        g.recorded_keys.push(key.to_owned());
        let map_key = (agent_id.to_owned(), key.to_owned());
        if let Some((fp, stored)) = g.entries.get(&map_key) {
            if fp != fingerprint {
                return IdempotencyClaim::Mismatch;
            }
            return match stored {
                Some(v) => IdempotencyClaim::Replay(v.clone()),
                None => IdempotencyClaim::InFlight,
            };
        }
        g.entries.insert(map_key, (fingerprint.to_owned(), None));
        IdempotencyClaim::Fresh
    }

    fn finish(&self, agent_id: &str, key: &str, fingerprint: &str, response: &Value) {
        let mut g = self.state.lock().unwrap();
        g.finish_threads.push(std::thread::current().id());
        g.entries.insert(
            (agent_id.to_owned(), key.to_owned()),
            (fingerprint.to_owned(), Some(response.clone())),
        );
    }

    fn abandon(&self, agent_id: &str, key: &str, _fingerprint: &str) {
        let tid = std::thread::current().id();
        {
            let mut g = self.state.lock().unwrap();
            g.abandon_threads.push(tid);
            g.entries.remove(&(agent_id.to_owned(), key.to_owned()));
        }
        if let Some(tx) = &self.abandon_tx {
            let _ = tx.send((key.to_owned(), tid));
        }
    }
}

struct DurableBackend {
    calls: AtomicUsize,
    overloaded: bool,
    log: Option<RecordingLog>,
}

impl SgpBackend for DurableBackend {
    fn handle_jsonrpc(&self, _session_key: &str, msg: &Value) -> Option<Value> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        let tool = msg["params"]["name"].as_str()?;
        if self.overloaded {
            return Some(json!({
                "jsonrpc": "2.0",
                "id": null,
                "error": {
                    "code": rpc_code::OVERLOADED,
                    "message": "memory budget full",
                    "data": {
                        "reason": "budget_full",
                        "retry_after_secs": 1,
                        "retry_after_ms": 1000,
                        "pressure_level": "yellow",
                        "tx_alive": true,
                    }
                }
            }));
        }
        let result = json!({ "tool": tool, "call_seq": n });
        let body = json!({ "ok": true, "result": result });
        Some(json!({
            "jsonrpc": "2.0",
            "id": null,
            "result": {
                "isError": false,
                "content": [{ "type": "text", "text": body.to_string() }]
            }
        }))
    }

    fn idempotency_log(&self) -> Option<&dyn IdempotencyLog> {
        self.log.as_ref().map(|l| {
            let log: &dyn IdempotencyLog = l;
            log
        })
    }
}

#[derive(Clone)]
struct MultiClaimsEnv {
    backend: Arc<DurableBackend>,
}

impl SgpEnv for MultiClaimsEnv {
    fn authenticate(&self, bearer: &str) -> Option<AgentClaims> {
        let base = |role, allow_paths, deny_paths, allow_protected| AgentClaims {
            agent_id: "agent-a".into(),
            role,
            repos: vec!["*".into()],
            allow_paths,
            deny_paths,
            allow_protected,
        };
        match bearer {
            "tok-admin" => Some(base(Role::Admin, Vec::new(), Vec::new(), true)),
            "tok-read" => Some(base(Role::Read, Vec::new(), Vec::new(), false)),
            "tok-narrow" => Some(base(
                Role::Admin,
                vec!["src/public/**".into()],
                Vec::new(),
                true,
            )),
            "tok-deny" => Some(base(
                Role::Admin,
                Vec::new(),
                vec!["src/secret/**".into()],
                true,
            )),
            "tok-unprotected" => Some(base(Role::Admin, Vec::new(), Vec::new(), false)),
            _ => None,
        }
    }

    fn repo_backend(&self, repo_id: &str) -> Option<Arc<dyn SgpBackend>> {
        if repo_id == "demo" {
            let cloned = Arc::clone(&self.backend);
            let backend: Arc<dyn SgpBackend> = cloned;
            Some(backend)
        } else {
            None
        }
    }
}

/// Regression test for #215: a lower-privilege or narrower-path token for the same
/// `agent_id` MUST NOT replay a higher-privilege reply via `Idempotency-Key`.
#[tokio::test]
async fn idempotency_replay_rejects_downgraded_role_and_narrowed_paths() {
    for durable in [false, true] {
        let backend = Arc::new(DurableBackend {
            calls: AtomicUsize::new(0),
            overloaded: false,
            log: durable.then(RecordingLog::new),
        });
        let app = router::<MultiClaimsEnv>().with_state(MultiClaimsEnv {
            backend: Arc::clone(&backend),
        });
        let payload = json!({ "steps": [{ "op": "head" }] });
        let hdrs = [
            (SGP_SESSION_HEADER, "sess-priv"),
            (IDEMPOTENCY_KEY_HEADER, "k-priv"),
        ];

        let (s1, _, b1) = post_json(
            &app,
            "/v1/repos/demo/sgp",
            Some("tok-admin"),
            &hdrs,
            payload.clone(),
        )
        .await;
        assert_eq!(s1, StatusCode::OK, "durable={durable}: {b1}");
        let after_first = backend.calls.load(Ordering::SeqCst);
        assert!(after_first > 0);

        // Same claims replay cleanly without re-executing.
        let (s_same, _, b_same) = post_json(
            &app,
            "/v1/repos/demo/sgp",
            Some("tok-admin"),
            &hdrs,
            payload.clone(),
        )
        .await;
        assert_eq!(s_same, StatusCode::OK, "durable={durable}: {b_same}");
        assert_eq!(b1, b_same);
        assert_eq!(backend.calls.load(Ordering::SeqCst), after_first);

        // Any downgrade in role, allow_paths, deny_paths, or allow_protected must be
        // rejected with 409 idempotency_conflict — never replayed.
        for downgraded in ["tok-read", "tok-narrow", "tok-deny", "tok-unprotected"] {
            let (status, _, body) = post_json(
                &app,
                "/v1/repos/demo/sgp",
                Some(downgraded),
                &hdrs,
                payload.clone(),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::CONFLICT,
                "durable={durable} token={downgraded} must not replay admin reply: {body}"
            );
            assert_eq!(body["error"]["code"], "idempotency_conflict");
            assert_eq!(backend.calls.load(Ordering::SeqCst), after_first);
        }
    }
}

/// Regression test for Model 20 `invNoCrossSessionAliasing`: sibling sessions sharing a
/// Bearer token and `Idempotency-Key` on single-shot pipelines (no `tx_id`) must not replay
/// or collide with each other, and durable `SQLite` keys must be namespaced by `sgp\x1f<session>\x1f<key>`.
#[tokio::test]
async fn cross_session_idempotency_is_isolated_and_durable_keys_are_namespaced() {
    for durable in [false, true] {
        let backend = Arc::new(DurableBackend {
            calls: AtomicUsize::new(0),
            overloaded: false,
            log: durable.then(RecordingLog::new),
        });
        let app = router::<MultiClaimsEnv>().with_state(MultiClaimsEnv {
            backend: Arc::clone(&backend),
        });

        let body_a = json!({ "steps": [{ "op": "head" }] });
        let (status_first, _, reply_first) = post_json(
            &app,
            "/v1/repos/demo/sgp",
            Some("tok-admin"),
            &[
                (SGP_SESSION_HEADER, "sess-a"),
                (IDEMPOTENCY_KEY_HEADER, "k-shared"),
            ],
            body_a.clone(),
        )
        .await;
        assert_eq!(
            status_first,
            StatusCode::OK,
            "durable={durable}: {reply_first}"
        );
        let after_first = backend.calls.load(Ordering::SeqCst);
        assert!(after_first > 0);

        // Session B with same token + same Idempotency-Key (even different body!) executes
        // independently without replaying or colliding with Session A.
        let body_other = json!({ "steps": [{ "op": "branch", "action": "list" }] });
        let (status_other, _, reply_other) = post_json(
            &app,
            "/v1/repos/demo/sgp",
            Some("tok-admin"),
            &[
                (SGP_SESSION_HEADER, "sess-b"),
                (IDEMPOTENCY_KEY_HEADER, "k-shared"),
            ],
            body_other,
        )
        .await;
        assert_eq!(
            status_other,
            StatusCode::OK,
            "durable={durable}: {reply_other}"
        );
        let after_other = backend.calls.load(Ordering::SeqCst);
        assert!(after_other > after_first);
        assert_ne!(reply_first, reply_other);

        // Session A retrying its own key still gets an exact replay.
        let (status_replay, _, reply_replay) = post_json(
            &app,
            "/v1/repos/demo/sgp",
            Some("tok-admin"),
            &[
                (SGP_SESSION_HEADER, "sess-a"),
                (IDEMPOTENCY_KEY_HEADER, "k-shared"),
            ],
            body_a,
        )
        .await;
        assert_eq!(
            status_replay,
            StatusCode::OK,
            "durable={durable}: {reply_replay}"
        );
        assert_eq!(reply_first, reply_replay);
        assert_eq!(backend.calls.load(Ordering::SeqCst), after_other);

        if let Some(log) = &backend.log {
            let keys = log.state.lock().unwrap().recorded_keys.clone();
            assert_eq!(
                keys,
                vec![
                    "sgp\u{1f}sgp:demo:agent-a:sess-a\u{1f}k-shared".to_owned(),
                    "sgp\u{1f}sgp:demo:agent-a:sess-b\u{1f}k-shared".to_owned(),
                    "sgp\u{1f}sgp:demo:agent-a:sess-a\u{1f}k-shared".to_owned(),
                ]
            );
        }
    }
}

/// Regression test for #296: dropping an unsettled `ClaimGuard` on a Tokio async worker
/// hands `SQLite` `log.abandon` to `spawn_blocking` instead of blocking the worker thread,
/// and `handle_sgp` settles `log.finish`/`log.abandon` off async workers too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unsettled_claim_dropped_on_an_async_worker_is_abandoned_off_it() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let backend_concrete = Arc::new(DurableBackend {
        calls: AtomicUsize::new(0),
        overloaded: false,
        log: Some(RecordingLog::with_abandon_notifier(tx)),
    });
    let backend_cloned = Arc::clone(&backend_concrete);
    let backend: Arc<dyn SgpBackend> = backend_cloned;
    let table = Arc::new(SgpSessionTable::default());
    let scope = IdempotencyScope {
        repo_id: "demo".into(),
        agent_id: "agent-a".into(),
        session_id: "sgp:demo:agent-a:sess-drop".into(),
        key: "k-drop".into(),
    };

    let worker_tid = std::thread::current().id();
    let guard = ClaimGuard::new(backend, table, scope.clone(), "fp-drop".into());
    drop(guard);

    let (abandoned_key, abandon_tid) =
        tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("drop must schedule off-worker abandon")
            .expect("abandon channel open");
    assert_eq!(abandoned_key, scope.durable_key());
    assert_ne!(
        abandon_tid, worker_tid,
        "unsettled ClaimGuard drop must abandon off the Tokio async worker"
    );

    // Also verify `handle_sgp` finishes durable claims off the async worker thread.
    let app = router::<MultiClaimsEnv>().with_state(MultiClaimsEnv {
        backend: Arc::clone(&backend_concrete),
    });
    let (status, _, body) = post_json(
        &app,
        "/v1/repos/demo/sgp",
        Some("tok-admin"),
        &[
            (SGP_SESSION_HEADER, "sess-finish"),
            (IDEMPOTENCY_KEY_HEADER, "k-finish"),
        ],
        json!({ "steps": [{ "op": "head" }] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let finish_threads = backend_concrete
        .log
        .as_ref()
        .unwrap()
        .state
        .lock()
        .unwrap()
        .finish_threads
        .clone();
    assert_eq!(finish_threads.len(), 1);
    assert_ne!(
        finish_threads[0], worker_tid,
        "handle_sgp must settle durable claims off the Tokio async worker"
    );
}
