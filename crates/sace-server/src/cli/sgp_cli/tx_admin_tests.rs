//! End-to-end HTTP client tests for `sgp tx` admin subcommands (#318).

use super::super::Result;
use super::super::client::LocalDaemonClient;
use super::args::Global;
use super::session::{SessionState, Target, session_path};
use super::tx_admin::{TxAdminAction, run_with_client};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::json;

#[tokio::test]
async fn run_with_client_drives_all_tx_admin_routes_and_updates_sticky_session() -> Result<()> {
    let app = Router::new()
        .route(
            "/v1/repos/demo/tx",
            get(|| async {
                Json(json!({
                    "ok": true, "repo_id": "demo", "count": 1,
                    "txs": [{
                        "tx_id": "tx_1", "engine_tx_id": 5, "agent_id": "worker-a",
                        "ref_name": "main", "state": "open", "staged_symbols_count": 1,
                        "lease_remaining_ms": 5000, "lease_expired": false, "idle_ms": 100
                    }]
                }))
            }),
        )
        .route(
            "/v1/repos/demo/tx/5",
            get(|| async {
                Json(json!({
                    "ok": true, "repo_id": "demo",
                    "tx": {
                        "tx_id": "tx_1", "engine_tx_id": 5, "agent_id": "worker-a",
                        "ref_name": "main", "state": "open", "lease_remaining_ms": 5000,
                        "idle_ms": 100, "staged_symbols": []
                    }
                }))
            })
            .delete(|| async {
                Json(json!({ "ok": true, "repo_id": "demo", "aborted": true, "tx": { "tx_id": "tx_1" } }))
            }),
        )
        .route(
            "/v1/repos/demo/tx/5/diff",
            get(|| async {
                Json(json!({ "ok": true, "result": { "unified_diff": "+rescued\n" } }))
            }),
        )
        .route(
            "/v1/repos/demo/tx/5/export",
            get(|| async {
                Json(json!({
                    "ok": true,
                    "export": {
                        "engine_tx_id": 5, "durable_tx_id": "tx_1", "agent_id": "worker-a",
                        "ref_name": "main", "base_commit": "c1", "base_snapshot_id": "s1",
                        "summary": { "files_changed": 1 },
                        "unified_diff": "+rescued\n",
                        "files": [{ "path": "a.txt", "status": "created", "content": "rescued\n" }]
                    }
                }))
            }),
        )
        .route(
            "/v1/repos/demo/tx/5/adopt",
            post(|| async {
                Json(json!({
                    "ok": true, "repo_id": "demo", "adopted": true,
                    "previous_owner": { "agent_id": "worker-a" },
                    "tx": { "tx_id": "tx_1", "engine_tx_id": 5, "agent_id": "admin", "ref_name": "feat" }
                }))
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let origin = format!("http://{addr}");
    let home = std::env::temp_dir().join(format!("sace-tx-cli-e2e-{}", std::process::id()));
    let export_dir = home.join("exported");
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home)?;
    let client = LocalDaemonClient::remote(&origin, "admin-tok", None)?;
    // @sace-calls for_test
    let target = Target::for_test(origin.clone(), "demo".to_owned(), "admin-tok".to_owned());
    let global = Global::default();

    assert!(run_with_client(&home, &global, &target, "s1", &TxAdminAction::List, &client).await?);
    assert!(
        run_with_client(
            &home,
            &global,
            &target,
            "s1",
            &TxAdminAction::Show { tx_id: "5".into() },
            &client
        )
        .await?
    );
    assert!(
        run_with_client(
            &home,
            &global,
            &target,
            "s1",
            &TxAdminAction::Diff {
                tx_id: "5".into(),
                prefix: Some("src/".into())
            },
            &client
        )
        .await?
    );
    assert!(
        run_with_client(
            &home,
            &global,
            &target,
            "s1",
            &TxAdminAction::Export {
                tx_id: "5".into(),
                out_dir: Some(export_dir.display().to_string())
            },
            &client
        )
        .await?
    );
    assert_eq!(
        std::fs::read_to_string(export_dir.join("files/a.txt"))?,
        "rescued\n"
    );

    // Adopt records tx_id = 5 and ref_name = feat in the local sticky session file.
    assert!(
        run_with_client(
            &home,
            &global,
            &target,
            "s1",
            &TxAdminAction::Adopt {
                tx_id: "5".into(),
                force: true
            },
            &client
        )
        .await?
    );
    let sess_file = session_path(&home, &origin, "demo", "s1");
    let saved = SessionState::load(&sess_file).ok_or("missing saved session")?;
    assert_eq!(saved.tx_id, Some(5));
    assert_eq!(saved.ref_name.as_deref(), Some("feat"));

    // Abort clears tx_id from the local sticky session file.
    assert!(
        run_with_client(
            &home,
            &global,
            &target,
            "s1",
            &TxAdminAction::Abort { tx_id: "5".into() },
            &client
        )
        .await?
    );
    let cleared = SessionState::load(&sess_file).ok_or("missing cleared session")?;
    assert_eq!(cleared.tx_id, None);

    server.abort();
    let _ = std::fs::remove_dir_all(&home);
    Ok(())
}
