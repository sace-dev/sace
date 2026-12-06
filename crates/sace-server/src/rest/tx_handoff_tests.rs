//! End-to-end tests for Issue #318: admin cross-session tx inspection, export, adopt, and abort.

use crate::auth::Role;
use crate::registry::{RegistryConfig, RepoRegistry};
use crate::{AppState, ServerConfig, build_router};
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt as _;
use sace_engine::{Clock, SimClock};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use tower::ServiceExt as _;

fn test_dir(name: &str) -> PathBuf {
    static NEXT_DIR: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = NEXT_DIR.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "sace-tx-handoff-{name}-{}-{seq}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn setup_server(
    name: &str,
) -> (
    AppState,
    PathBuf,
    Arc<SimClock>,
    String,
    String,
    String,
    String,
) {
    let dir = test_dir(name);
    let clock = Arc::new(SimClock::new(1_700_000_000_000));
    let shared_clock: Arc<dyn Clock> = clock.clone();
    let mut reg_cfg = RegistryConfig::new(&dir);
    reg_cfg.default_lease_ms = 10_000;
    let registry = RepoRegistry::open(reg_cfg, shared_clock).unwrap();
    registry
        .import_snapshot(
            registry
                .new_entry(
                    "alpha",
                    None,
                    crate::registry::parse_adapter_specs(&["text=builtin:**".to_owned()]).unwrap(),
                )
                .unwrap(),
            "importer",
            sace_model::Snapshot::default(),
        )
        .unwrap();

    let auth = Arc::new(crate::auth::TokenStore::new());
    let admin = auth
        .mint_token("admin", Role::Admin, vec!["*".to_owned()])
        .unwrap()
        .token;
    let worker_a = auth
        .mint_token("worker-a", Role::Commit, vec!["alpha".to_owned()])
        .unwrap()
        .token;
    let worker_b = auth
        .mint_token("worker-b", Role::Commit, vec!["alpha".to_owned()])
        .unwrap()
        .token;
    let reader = auth
        .mint_token("reader-1", Role::Read, vec!["alpha".to_owned()])
        .unwrap()
        .token;

    let cfg = ServerConfig {
        data_dir: dir.clone(),
        default_lease_ms: 10_000,
        ..Default::default()
    };
    let state = AppState::new(
        cfg,
        auth,
        Arc::new(registry),
        Arc::new(crate::metrics::ServerMetrics::new()),
    );
    (state, dir, clock, admin, worker_a, worker_b, reader)
}

async fn req(
    app: &Router,
    method: &str,
    uri: &str,
    token: &str,
    session: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"));
    if let Some(sess) = session {
        builder = builder.header(crate::http_client::SGP_SESSION_HEADER, sess);
    }
    let request = match body {
        Some(v) => builder
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(v.to_string()))
            .unwrap(),
        None => builder.body(Body::empty()).unwrap(),
    };
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let json: Value = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({}));
    (status, json)
}

async fn stage_worker_file(
    app: &Router,
    token: &str,
    session: &str,
    path: &str,
    content: &str,
) -> (u64, String) {
    let (status, body) = req(
        app,
        "POST",
        "/v1/repos/alpha/sgp",
        token,
        Some(session),
        Some(json!({
            "tx": { "ref": "main" },
            "steps": [{
                "op": "write_file",
                "path": path,
                "content": content,
                "overwrite": true,
            }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "stage failed: {body}");
    assert_eq!(body["ok"], json!(true), "{body}");
    let engine_tx_id = body["result"]["tx_id"].as_u64().unwrap();
    let (s2, detail) = req(
        app,
        "GET",
        &format!("/v1/repos/alpha/tx/{engine_tx_id}"),
        token,
        None,
        None,
    )
    .await;
    assert_eq!(s2, StatusCode::OK, "{detail}");
    let durable_id = detail["tx"]["tx_id"].as_str().unwrap().to_owned();
    (engine_tx_id, durable_id)
}

#[tokio::test]
async fn non_admin_cannot_list_inspect_diff_export_adopt_or_abort_foreign_tx() {
    let (state, dir, _clock, _admin, worker_a, worker_b, reader) = setup_server("non-admin");
    let app = build_router(state);

    let (engine_id, durable_id) = stage_worker_file(
        &app,
        &worker_a,
        "sess-a",
        "notes/worker_a.txt",
        "staged by worker a\n",
    )
    .await;

    for token in [&worker_b, &reader] {
        let (status, body) = req(&app, "GET", "/v1/repos/alpha/tx", token, None, None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

        for id in [engine_id.to_string(), durable_id.clone()] {
            for (method, uri, payload) in [
                ("GET", format!("/v1/repos/alpha/tx/{id}"), None),
                ("GET", format!("/v1/repos/alpha/tx/{id}/diff"), None),
                ("GET", format!("/v1/repos/alpha/tx/{id}/export"), None),
                (
                    "POST",
                    format!("/v1/repos/alpha/tx/{id}/adopt"),
                    Some(json!({ "force": false })),
                ),
                (
                    "POST",
                    format!("/v1/repos/alpha/tx/{id}/adopt"),
                    Some(json!({ "force": true })),
                ),
                ("DELETE", format!("/v1/repos/alpha/tx/{id}"), None),
            ] {
                let (status, body) = req(&app, method, &uri, token, None, payload).await;
                assert_eq!(
                    status,
                    StatusCode::FORBIDDEN,
                    "expected 403 for {method} {uri}: {body}"
                );
            }
        }
    }

    let (status, body) = req(
        &app,
        "POST",
        "/v1/repos/alpha/sgp",
        &worker_b,
        Some("sess-b"),
        Some(json!({
            "tx": { "tx_id": engine_id },
            "steps": [{ "op": "diff" }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let msg = body["error"]["message"].as_str().unwrap_or_default();
    assert!(
        !msg.contains("worker-a") && !msg.contains("sgp tx adopt"),
        "non-admin error leaked cross-session details: {msg}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn admin_can_list_show_diff_and_export_foreign_tx_without_extending_lease() {
    let (state, dir, clock, admin, worker_a, _worker_b, _reader) = setup_server("admin-inspect");
    let app = build_router(state);

    let (engine_id, durable_id) = stage_worker_file(
        &app,
        &worker_a,
        "worker-sess",
        "notes/rescued.txt",
        "rescued content from worker a\n",
    )
    .await;

    // Admin hitting foreign tx over raw SGP gets actionable `sgp tx adopt <id>` guidance.
    let (status, body) = req(
        &app,
        "POST",
        "/v1/repos/alpha/sgp",
        &admin,
        Some("admin-sess"),
        Some(json!({ "tx": { "tx_id": engine_id }, "steps": [{ "op": "diff" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let msg = body["error"]["message"].as_str().unwrap_or_default();
    assert!(
        msg.contains("worker-a") && msg.contains(&format!("sgp tx adopt {engine_id}")),
        "expected admin guidance: {msg}"
    );

    // List + Show
    let (status, list) = req(&app, "GET", "/v1/repos/alpha/tx", &admin, None, None).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["count"], json!(1));
    assert_eq!(list["txs"][0]["engine_tx_id"], json!(engine_id));
    assert_eq!(list["txs"][0]["tx_id"], json!(durable_id));
    assert_eq!(list["txs"][0]["agent_id"], json!("worker-a"));

    let (status, show) = req(
        &app,
        "GET",
        &format!("/v1/repos/alpha/tx/{engine_id}"),
        &admin,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{show}");
    let initial_expiry = show["tx"]["lease_expires_at_ms"].as_u64().unwrap();
    assert!(!show["tx"]["staged_symbols"].as_array().unwrap().is_empty());

    // Advance past half-life (6s of 10s lease); diff + export must NOT renew the lease.
    clock.advance(6_000);
    let (status, diff) = req(
        &app,
        "GET",
        &format!("/v1/repos/alpha/tx/{engine_id}/diff"),
        &admin,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{diff}");
    assert!(
        diff["result"]["unified_diff"]
            .as_str()
            .unwrap_or_default()
            .contains("rescued content from worker a")
    );

    let (status, export) = req(
        &app,
        "GET",
        &format!("/v1/repos/alpha/tx/{engine_id}/export"),
        &admin,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{export}");
    let files = export["export"]["files"].as_array().unwrap();
    assert!(files.iter().any(|f| {
        f["path"] == json!("notes/rescued.txt")
            && f["content"]
                .as_str()
                .is_some_and(|c| c.contains("rescued content from worker a"))
    }));

    let (_, show_after) = req(
        &app,
        "GET",
        &format!("/v1/repos/alpha/tx/{engine_id}"),
        &admin,
        None,
        None,
    )
    .await;
    assert_eq!(
        show_after["tx"]["lease_expires_at_ms"].as_u64(),
        Some(initial_expiry),
        "admin read-only inspection must not extend the worker lease"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn admin_can_adopt_idle_tx_block_old_owner_and_commit_rescued_work() {
    let (state, dir, clock, admin, worker_a, _worker_b, _reader) = setup_server("admin-adopt");
    let app = build_router(state);

    let (engine_id, _) = stage_worker_file(
        &app,
        &worker_a,
        "worker-sess",
        "notes/rescued.txt",
        "rescued content from worker a\n",
    )
    .await;

    // Past half-life (4s remaining <= 5s): idle adopt WITHOUT --force succeeds!
    clock.advance(6_000);
    let (status, adopted) = req(
        &app,
        "POST",
        &format!("/v1/repos/alpha/tx/{engine_id}/adopt"),
        &admin,
        Some("admin-rescue"),
        Some(json!({ "force": false })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{adopted}");
    assert_eq!(adopted["adopted"], json!(true));
    assert_eq!(adopted["previous_owner"]["agent_id"], json!("worker-a"));
    assert_eq!(adopted["tx"]["agent_id"], json!("admin"));
    assert_eq!(adopted["client_session_key"], json!("admin-rescue"));

    // Original owner is blocked after adoption.
    let (status, refused) = req(
        &app,
        "POST",
        "/v1/repos/alpha/sgp",
        &worker_a,
        Some("worker-sess"),
        Some(json!({
            "tx": { "tx_id": engine_id },
            "steps": [{ "op": "commit", "message": "stale worker commit" }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");

    // Adopting admin commits the rescued work cleanly and it lands on main!
    let (status, committed) = req(
        &app,
        "POST",
        "/v1/repos/alpha/sgp",
        &admin,
        Some("admin-rescue"),
        Some(json!({
            "tx": { "tx_id": engine_id },
            "steps": [{ "op": "commit", "message": "rescue orphaned worker tx" }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{committed}");
    assert_eq!(committed["ok"], json!(true), "{committed}");
    assert_eq!(committed["result"]["tx_alive"], json!(false));

    let (status, grep) = req(
        &app,
        "GET",
        "/v1/repos/alpha/grep?pattern=rescued",
        &admin,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{grep}");
    assert!(
        grep.to_string().contains("rescued content from worker a"),
        "expected rescued content on main after admin commit: {grep}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn admin_active_lease_guard_force_adopt_restart_hydration_and_expired_refusal() {
    let (state, dir, clock, admin, worker_a, _worker_b, _reader) = setup_server("force-restart");
    let app = build_router(state.clone());

    let (engine_id, _durable_id) = stage_worker_file(
        &app,
        &worker_a,
        "worker-active",
        "notes/active.txt",
        "freshly staged\n",
    )
    .await;

    // Active lease (full 10s remaining > 5s half-life): adopt WITHOUT --force is refused 409 active_lease.
    let (status, refused) = req(
        &app,
        "POST",
        &format!("/v1/repos/alpha/tx/{engine_id}/adopt"),
        &admin,
        Some("admin-force"),
        Some(json!({ "force": false })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["error"]["code"], json!("active_lease"));
    assert_eq!(refused["error"]["agent_id"], json!("worker-a"));

    // With force: true, adopt succeeds immediately and updates SQLite sgp_txs + active_txs.
    let (status, adopted) = req(
        &app,
        "POST",
        &format!("/v1/repos/alpha/tx/{engine_id}/adopt"),
        &admin,
        Some("admin-force"),
        Some(json!({ "force": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{adopted}");
    assert_eq!(adopted["tx"]["agent_id"], json!("admin"));

    // Simulate server restart: re-open registry on the same SQLite DB and verify hydration + commit!
    let mut reg_cfg = RegistryConfig::new(&dir);
    reg_cfg.default_lease_ms = 10_000;
    let shared_clock: Arc<dyn Clock> = clock.clone();
    let restarted_registry = Arc::new(RepoRegistry::open(reg_cfg, shared_clock).unwrap());
    let restarted_state = AppState::new(
        (*state.config).clone(),
        Arc::clone(&state.auth),
        restarted_registry,
        Arc::new(crate::metrics::ServerMetrics::new()),
    );
    let restarted_app = build_router(restarted_state);

    let (status, committed) = req(
        &restarted_app,
        "POST",
        "/v1/repos/alpha/sgp",
        &admin,
        Some("admin-force"),
        Some(json!({
            "tx": { "tx_id": engine_id },
            "steps": [{ "op": "commit", "message": "commit after restart hydration" }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{committed}");
    assert_eq!(committed["ok"], json!(true), "{committed}");

    // Expired lease cannot be adopted even with force: true (410 Gone).
    let (expired_id, _) = stage_worker_file(
        &restarted_app,
        &worker_a,
        "worker-exp",
        "notes/exp.txt",
        "will expire\n",
    )
    .await;
    clock.advance(20_000);
    let (status, expired_resp) = req(
        &restarted_app,
        "POST",
        &format!("/v1/repos/alpha/tx/{expired_id}/adopt"),
        &admin,
        Some("admin-force"),
        Some(json!({ "force": true })),
    )
    .await;
    assert_eq!(status, StatusCode::GONE, "{expired_resp}");
    assert_eq!(expired_resp["error"]["code"], json!("lease_expired"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn admin_can_abort_orphaned_tx_cleaning_engine_and_durable_store() {
    let (state, dir, _clock, admin, worker_a, _worker_b, _reader) = setup_server("admin-abort");
    let handle = state.registry.open_or_get("alpha").unwrap();
    let app = build_router(state);

    let (engine_id, _durable_id) = stage_worker_file(
        &app,
        &worker_a,
        "worker-abort",
        "notes/doomed.txt",
        "will be aborted\n",
    )
    .await;
    assert_eq!(handle.sgp().open_tx_count(), 1);

    let (status, aborted) = req(
        &app,
        "DELETE",
        &format!("/v1/repos/alpha/tx/{engine_id}"),
        &admin,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{aborted}");
    assert_eq!(aborted["aborted"], json!(true));

    assert_eq!(handle.sgp().open_tx_count(), 0);
    assert!(handle.tx_store().list_active(None).unwrap().is_empty());

    let (status, list) = req(&app, "GET", "/v1/repos/alpha/tx", &admin, None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list["count"], json!(0));

    let (status, show) = req(
        &app,
        "GET",
        &format!("/v1/repos/alpha/tx/{engine_id}"),
        &admin,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{show}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn former_owner_abort_tx_full_is_rejected_after_admin_adoption() {
    let (state, dir, _clock, admin, worker_a, _worker_b, _reader) =
        setup_server("abort-after-adopt");
    let handle = state.registry.open_or_get("alpha").unwrap();
    let app = build_router(state.clone());

    let (engine_id, _durable_id) = stage_worker_file(
        &app,
        &worker_a,
        "worker-orig",
        "notes/adopted.txt",
        "precious staged work\n",
    )
    .await;

    // Admin force-adopts worker_a's open transaction.
    let (status, adopted) = req(
        &app,
        "POST",
        &format!("/v1/repos/alpha/tx/{engine_id}/adopt"),
        &admin,
        Some("admin-adopt"),
        Some(json!({ "force": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{adopted}");
    assert_eq!(adopted["tx"]["agent_id"], json!("admin"));

    // Simulate an in-flight DELETE /tx/{id} from former owner `worker-a` that already passed
    // `owned_tx` before adoption and now enters `abort_tx_full`: must fail closed with Forbidden!
    let direct_err = handle
        .abort_tx_full(
            &engine_id.to_string(),
            "worker-a",
            false,
            &state.sgp_sessions,
        )
        .expect_err("former owner must not abort an admin-adopted tx");
    assert!(
        matches!(
            direct_err,
            crate::repo_backend::TxHandoffError::Forbidden(_)
        ),
        "expected TxHandoffError::Forbidden, got {direct_err:?}"
    );

    // HTTP DELETE from former owner is also refused with 403 Forbidden.
    let (status, http_err) = req(
        &app,
        "DELETE",
        &format!("/v1/repos/alpha/tx/{engine_id}"),
        &worker_a,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{http_err}");

    // The adopted transaction must still be open in both engine and durable store, and committable by admin.
    assert_eq!(handle.sgp().open_tx_count(), 1);
    assert_eq!(handle.tx_store().list_active(None).unwrap().len(), 1);
    let (status, committed) = req(
        &app,
        "POST",
        "/v1/repos/alpha/sgp",
        &admin,
        Some("admin-adopt"),
        Some(json!({
            "tx": { "tx_id": engine_id },
            "steps": [{ "op": "commit", "message": "admin commits adopted tx" }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{committed}");
    assert_eq!(committed["ok"], json!(true), "{committed}");

    let _ = std::fs::remove_dir_all(&dir);
}
