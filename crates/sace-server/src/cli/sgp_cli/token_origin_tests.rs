use super::super::client::{self, LocalDaemonClient, TokenOrigin};
use super::args::Global;
use super::session::explicit_token;
use axum::routing::post;
use axum::{Json, Router};
use http::StatusCode;
use serde_json::json;
use std::path::PathBuf;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

fn scratch_home(tag: &str) -> std::io::Result<PathBuf> {
    let home = std::env::temp_dir().join(format!("sace-sgp-tok-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home)?;
    Ok(home)
}

#[test]
fn explicit_token_distinguishes_flag_token_file_env_and_blank_env() -> TestResult {
    let home = scratch_home("origins")?;
    let tok_file = home.join("custom.token");
    std::fs::write(&tok_file, "file-tok\n")?;

    let flag_global = Global {
        token: Some(" flag-tok ".into()),
        ..Global::default()
    };
    let flag = explicit_token(&flag_global, |_| Some("env-tok".into()))?.ok_or("expected flag")?;
    assert_eq!(
        (flag.token.as_str(), flag.origin),
        ("flag-tok", TokenOrigin::Flag)
    );

    let file_global = Global {
        token_file: Some(tok_file.to_string_lossy().into_owned()),
        ..Global::default()
    };
    let file = explicit_token(&file_global, |_| Some("env-tok".into()))?.ok_or("expected file")?;
    assert_eq!(
        (file.token.as_str(), file.origin),
        ("file-tok", TokenOrigin::TokenFile)
    );

    let default_global = Global::default();
    let env = explicit_token(&default_global, |_| Some(" env-tok \n".into()))?
        .ok_or("expected env token")?;
    assert_eq!(
        (env.token.as_str(), env.origin),
        ("env-tok", TokenOrigin::Env)
    );
    assert_eq!(
        explicit_token(&default_global, |_| Some("   \n".into()))?,
        None
    );

    let _ = std::fs::remove_dir_all(&home);
    Ok(())
}

#[tokio::test]
async fn sgp_session_stale_env_token_warns_only_when_local_admin_differs() -> TestResult {
    let app = Router::new().route(
        "/v1/repos/demo/sgp",
        post(|| async {
            (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": { "message": "invalid token" } })),
            )
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move { axum::serve(listener, app).await });

    let home = scratch_home("sgp-401")?;
    std::fs::write(client::admin_token_path(&home), "fresh-admin-tok\n")?;

    let stale = explicit_token(&Global::default(), |_| Some("stale-env-tok".into()))?
        .ok_or("expected env token")?;
    let msg = LocalDaemonClient::at(addr, &stale.token, Some("demo"))?
        .with_token_origin(&home, &stale)
        .post_sgp(&json!({ "steps": [{ "op": "head" }] }), None, None, None)
        .await
        .err()
        .ok_or("expected 401")?
        .to_string();
    for needle in [
        "401 Unauthorized",
        "SACE_TOKEN",
        "overrode",
        "local-admin.token",
        "unset SACE_TOKEN",
        "Remove-Item Env:SACE_TOKEN",
    ] {
        assert!(msg.contains(needle), "missing `{needle}`: {msg}");
    }

    let matching = explicit_token(&Global::default(), |_| Some("fresh-admin-tok".into()))?
        .ok_or("expected env token")?;
    let msg = LocalDaemonClient::at(addr, &matching.token, Some("demo"))?
        .with_token_origin(&home, &matching)
        .post_sgp(&json!({ "steps": [{ "op": "head" }] }), None, None, None)
        .await
        .err()
        .ok_or("expected 401")?
        .to_string();
    assert!(!msg.contains("overrode"), "{msg}");
    assert!(!msg.contains("unset SACE_TOKEN"), "{msg}");

    let _ = std::fs::remove_dir_all(&home);
    Ok(())
}
