//! `--ref` against an open transaction: a transaction stays on the ref it was opened on, so a
//! `--ref` naming another one is refused instead of being ignored.

use super::super::Result;
use super::super::client::LocalDaemonClient;
use super::args::usage;

/// Refuse `--ref wanted` while the command runs in open tx `tx_id` of another ref. A transaction
/// that is lost or expired passes: the server refuses to run anything in it, and the session then
/// recovers as it does without `--ref`.
///
/// # Errors
/// A usage error naming both refs, or the request failure that prevented the check: an
/// unchecked `--ref` must not let a commit land on the wrong branch.
pub(super) async fn require_tx_on_ref(
    client: &LocalDaemonClient,
    repo: &str,
    tx_id: u64,
    wanted: &str,
) -> Result<()> {
    // @sace-calls get_if_available
    let found = client
        .get_if_available(&format!("/v1/repos/{repo}/tx/{tx_id}"))
        .await
        .map_err(|error| {
            format!("cannot check that tx {tx_id} is on `{wanted}` (--ref), so nothing was sent: {error}")
        })?;
    let Some(body) = found else {
        return Ok(());
    };
    match body.pointer("/tx/ref_name").and_then(serde_json::Value::as_str) {
        Some(actual) if actual == wanted => Ok(()),
        Some(actual) => Err(usage(format!(
            "tx {tx_id} is open on `{actual}`, but --ref names `{wanted}`; nothing was sent. \
             Finish it first (`sgp commit` or `sgp tx abort`), read `{wanted}` with --no-tx, \
             or use another --session for work on `{wanted}`"
        ))),
        None => Err(format!(
            "the server did not say which ref tx {tx_id} is on, so --ref `{wanted}` cannot be checked"
        )
        .into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;
    use axum::{Json, Router};
    use serde_json::json;

    async fn check(wanted: &str) -> Result<()> {
        let app = Router::new().route(
            "/v1/repos/demo/tx/5",
            get(|| async { Json(json!({ "ok": true, "tx": { "ref_name": "main" } })) }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let origin = format!("http://{}", listener.local_addr()?);
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let client = LocalDaemonClient::remote(&origin, "token", None)?;
        let outcome = require_tx_on_ref(&client, "demo", 5, wanted).await;
        server.abort();
        outcome
    }

    #[tokio::test]
    async fn a_ref_other_than_the_open_transactions_is_refused_naming_both() -> Result<()> {
        check("main").await?;
        let error = check("feature")
            .await
            .err()
            .ok_or("`feature` was accepted")?;
        let text = error.to_string();
        assert!(text.contains("tx 5 is open on `main`"), "{text}");
        assert!(text.contains("--ref names `feature`"), "{text}");
        Ok(())
    }
}
