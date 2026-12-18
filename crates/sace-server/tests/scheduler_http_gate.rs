//! Full HTTP -> `sgp_http` -> `RepoHandle` -> `LaneScheduler` admission gate test (issue #101).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration test helper"
)]

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use http_body_util::BodyExt as _;
use sace_engine::{Clock, SimClock};
use sace_server::auth::{Role, TokenStore};
use sace_server::http_client::SGP_SESSION_HEADER;
use sace_server::metrics::ServerMetrics;
use sace_server::registry::{RegistryConfig, RepoRegistry};
use sace_server::scheduler::{COMPILE_WEIGHT_MB, JobLane, LaneScheduler, TestClass};
use sace_server::{AppState, ServerConfig, build_router};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tower::ServiceExt as _;

const GATE_REPO: &str = "gate";

struct GateReply {
    status: u16,
    retry_after: Option<String>,
    body: Value,
}

impl GateReply {
    fn ok(&self) -> bool {
        self.status == 200 && self.body["ok"] == json!(true)
    }
}

async fn gate_post(router: &Router, token: &str, session: &str, pipeline: &Value) -> GateReply {
    let request = Request::builder()
        .method(Method::POST)
        .uri(format!("/v1/repos/{GATE_REPO}/sgp"))
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(SGP_SESSION_HEADER, session)
        .body(Body::from(pipeline.to_string()))
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let retry_after = response
        .headers()
        .get(header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body = serde_json::from_slice(&bytes).unwrap();
    GateReply {
        status,
        retry_after,
        body,
    }
}

fn assert_429(reply: &GateReply) -> &Value {
    assert_eq!(
        reply.status,
        StatusCode::TOO_MANY_REQUESTS.as_u16(),
        "{}",
        reply.body
    );
    let retry_after: u64 = reply
        .retry_after
        .as_deref()
        .expect("429 carries Retry-After header")
        .parse()
        .unwrap();
    assert!(retry_after >= 1, "Retry-After must be >= 1s: {retry_after}");
    assert_eq!(reply.body["ok"], json!(false), "{}", reply.body);
    let err = reply
        .body
        .pointer("/result/error")
        .or_else(|| reply.body.get("error"))
        .unwrap_or(&reply.body);
    assert!(
        err.get("retry_after_ms").and_then(Value::as_u64).is_some()
            || reply
                .body
                .pointer("/result/error/detail/retry_after_secs")
                .is_some(),
        "expected structured retry_after in 429 payload: {}",
        reply.body
    );
    &reply.body
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_scheduler_lanes_http_gate_refuses_heavy_and_serves_fast() {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let seq = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("sace-lanes-gate-{}-{seq}", std::process::id()));
    let (data, root) = (dir.join("data"), dir.join("src"));
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("requirements.txt"), "original==1.0\n").unwrap();
    std::fs::write(root.join("notes.txt"), "doc\n").unwrap();
    let clock: Arc<dyn Clock> = Arc::new(SimClock::new(1_700_000_000_000));
    let adapters = vec![("text".to_string(), vec!["builtin".to_string()])];
    RepoRegistry::open(RegistryConfig::new(data.clone()), Arc::clone(&clock))
        .unwrap()
        .import_repo_with_adapters(GATE_REPO, &root, "seed", adapters)
        .unwrap();

    let scheduler = Arc::new(LaneScheduler::new(2 * COMPILE_WEIGHT_MB + 1024, 2));
    let mut config = RegistryConfig::new(data.clone());
    config.compiler.max_workers = 1;
    config.scheduler = Arc::clone(&scheduler);
    let registry = Arc::new(RepoRegistry::open(config, clock).unwrap());
    let tokens = Arc::new(TokenStore::new());
    let token = tokens
        .mint_token("agent", Role::Commit, vec![GATE_REPO.to_string()])
        .unwrap()
        .token;
    let server = ServerConfig {
        data_dir: data,
        rate_limit_per_sec: 0,
        ..ServerConfig::default()
    };
    let metrics = Arc::new(ServerMetrics::new());
    let state = AppState::new(server, tokens, registry, metrics);
    let router = build_router(state);
    let session = "gate-s1";

    let begun = gate_post(
        &router,
        &token,
        session,
        &json!({
            "tx": { "ref": "main", "keep_tx_on_error": true },
            "steps": [{ "op": "write_file", "path": "requirements.txt", "content": "updated==2.0\n", "overwrite": true }]
        }),
    )
    .await;
    assert!(begun.ok(), "{}", begun.body);
    let tx = begun.body["result"]["tx_id"].as_u64().unwrap();

    let mut held = vec![
        scheduler.try_admit_compile().unwrap(),
        scheduler.try_admit_compile().unwrap(),
    ];
    for _ in 0..4 {
        held.push(scheduler.try_admit_test(TestClass::Light).unwrap());
    }
    let saturated = scheduler.snapshot();
    assert_eq!(saturated.used_mb, saturated.static_budget_mb);
    assert_eq!(saturated.free_compile_slots, 0);

    let read = gate_post(
        &router,
        &token,
        session,
        &json!({ "steps": [{ "op": "read", "targets": ["requirements.txt"], "scope": "file" }] }),
    )
    .await;
    assert!(read.ok(), "{}", read.body);
    let second = gate_post(
        &router,
        &token,
        "gate-s2",
        &json!({
            "tx": { "ref": "main", "keep_tx_on_error": true },
            "steps": [{ "op": "write_file", "path": "b.txt", "content": "new\n" }]
        }),
    )
    .await;
    assert!(second.ok(), "{}", second.body);

    let test = gate_post(
        &router,
        &token,
        session,
        &json!({ "steps": [{ "op": "test", "command": ["true"] }] }),
    )
    .await;
    let test_body = assert_429(&test);
    // The real 429 body clients back off on: `result.error.code` / `retry_after_ms` (the
    // `Retry-After` header is its ceiling in seconds), the scheduler's own hint kept in `detail`.
    let err = &test_body["result"]["error"];
    assert_eq!(err["code"], "budget_full", "{test_body}");
    let retry_ms = err["retry_after_ms"].as_u64().expect("retry_after_ms");
    let header_secs: u64 = test.retry_after.as_deref().unwrap().parse().unwrap();
    assert_eq!(retry_ms.div_ceil(1_000), header_secs, "{test_body}");
    let data = err
        .pointer("/detail/error/data")
        .or_else(|| err.pointer("/detail/data"))
        .unwrap_or_else(|| panic!("scheduler data missing: {test_body}"));
    assert_eq!(data["reason"], "budget_full", "{test_body}");
    assert_eq!(
        data["retry_after_ms"].as_u64(),
        Some(retry_ms),
        "{test_body}"
    );

    let preview = gate_post(
        &router,
        &token,
        session,
        &json!({
            "tx": { "tx_id": tx, "keep_tx_on_error": true },
            "steps": [{ "op": "preview" }]
        }),
    )
    .await;
    let preview_body = assert_429(&preview);
    assert_eq!(preview_body["result"]["tx_id"], tx, "{preview_body}");
    assert_eq!(preview_body["result"]["tx_alive"], true, "{preview_body}");

    let commit = gate_post(
        &router,
        &token,
        session,
        &json!({
            "tx": { "tx_id": tx, "keep_tx_on_error": true },
            "steps": [{ "op": "commit", "message": "m" }]
        }),
    )
    .await;
    assert_429(&commit);
    assert_eq!(scheduler.snapshot(), saturated, "a 429 reserves nothing");
    // @sace-calls assert_doc_commit_bypasses_compile
    assert_doc_commit_bypasses_compile(&router, &token).await;
    assert_eq!(scheduler.rejected_total(JobLane::FastAst), 0);
    assert!(scheduler.rejected_total(JobLane::Compile) >= 2);
    assert!(scheduler.rejected_total(JobLane::Test) >= 1);

    drop(held);
    let preview = gate_post(
        &router,
        &token,
        session,
        &json!({
            "tx": { "tx_id": tx, "keep_tx_on_error": true },
            "steps": [{ "op": "preview" }]
        }),
    )
    .await;
    assert!(preview.ok(), "{}", preview.body);
    let snap = scheduler.snapshot();
    assert!(snap.is_drained(), "{snap:?}");
    assert_eq!(snap.fast_active, 0);
    let _ = std::fs::remove_dir_all(&dir);
}

async fn assert_doc_commit_bypasses_compile(router: &Router, token: &str) {
    let doc = gate_post(
        router,
        token,
        "gate-s3",
        &json!({
            "tx": { "ref": "main", "keep_tx_on_error": true },
            "steps": [
                { "op": "write_file", "path": "notes.txt", "content": "updated doc\n", "overwrite": true },
                { "op": "commit", "message": "doc bypass" }
            ]
        }),
    )
    .await;
    assert!(
        doc.ok(),
        "doc-only commit must bypass Compile saturation: {}",
        doc.body
    );
}
