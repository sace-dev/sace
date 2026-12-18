//! `sgp test` waits out transient `budget_full` backpressure (`--wait`).

use super::super::Result;
use super::args::parse;
use super::plan::plan;
use super::session::{BackpressureError, SessionState, SgpSession, Target, classify_backpressure};
use super::test_wait::{
    DEFAULT_WAIT_SECS, WAIT_ENV, Waiter, backpressure_of, call_with_wait, next_delay, wait_budget,
};
use axum::Router;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use serde_json::{Value, json};
use std::cell::{Cell, RefCell};
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn argv(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| (*arg).to_string()).collect()
}

/// A failed pipeline the server shed with `budget_full` (HTTP 429 body shape).
fn shed_body(retry_after_ms: Option<u64>) -> Value {
    let mut error = json!({
        "op": "test",
        "code": "budget_full",
        "reason": "transient backpressure (budget_full): heavy lane memory budget exhausted",
        "retryable": true,
    });
    if let Some(ms) = retry_after_ms {
        error["retry_after_ms"] = json!(ms);
    }
    json!({"ok": false, "result": {"tx_id": 7, "tx_alive": true, "error": error}})
}

fn passed_body() -> Value {
    json!({"ok": true, "result": {"ok": true, "tx_id": 7, "tx_alive": true}})
}

/// The JSON-RPC error shape of the same refusal, as `SgpSession::call` returns it.
fn rpc_refusal() -> Box<dyn std::error::Error + Send + Sync> {
    let error = json!({
        "code": -32004,
        "message": "heavy lane memory budget exhausted",
        "data": {"reason": "budget_full", "retry_after_secs": 3, "tx_id": 7, "tx_alive": true},
    });
    let Some(backpressure) = classify_backpressure(&error) else {
        return "not classified".into();
    };
    Box::new(BackpressureError {
        backpressure,
        message: "transient backpressure (retry_after_ms=3000; tx 7 is still open): heavy lane \
                  memory budget exhausted"
            .into(),
    })
}

/// A fake clock advanced only by the fake sleeper, and the log of every sleep and stderr line.
#[derive(Default)]
struct Fake {
    now: Cell<Duration>,
    sleeps: RefCell<Vec<Duration>>,
    lines: RefCell<Vec<String>>,
}

impl Fake {
    fn waiter(
        &self,
        budget: Duration,
    ) -> Waiter<impl AsyncFn(Duration), impl Fn() -> Duration, impl FnMut(String)> {
        Waiter {
            budget,
            sleep: async |delay: Duration| {
                self.sleeps.borrow_mut().push(delay);
                self.now.set(self.now.get() + delay);
            },
            elapsed: || self.now.get(),
            emit: |line: String| self.lines.borrow_mut().push(line),
        }
    }
}

#[tokio::test]
async fn budget_full_twice_then_success_waits_twice_and_succeeds() -> Result<()> {
    let fake = Fake::default();
    let mut calls = 0;
    let (body, passed) = call_with_wait(
        async || {
            calls += 1;
            match calls {
                1 => Ok((shed_body(Some(4_000)), false)),
                2 => Err(rpc_refusal()),
                _ => Ok((passed_body(), true)),
            }
        },
        fake.waiter(Duration::from_mins(10)),
    )
    .await?;
    assert!(passed);
    assert_eq!(body, passed_body());
    assert_eq!(calls, 3);
    // The server's 4s beats the 2s first step; the second step doubles to 4s (> 3s asked).
    assert_eq!(
        *fake.sleeps.borrow(),
        vec![Duration::from_secs(4), Duration::from_secs(4)]
    );
    let lines = fake.lines.borrow();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert_eq!(
        lines[0],
        "sgp: test lane busy (budget_full), waiting 4s... (attempt 2, 0s elapsed)"
    );
    assert_eq!(
        lines[1],
        "sgp: test lane busy (budget_full), waiting 4s... (attempt 3, 4s elapsed)"
    );
    Ok(())
}

#[tokio::test]
async fn exhausted_budget_fails_with_the_transient_error_and_keeps_the_tx() -> Result<()> {
    let fake = Fake::default();
    let mut calls = 0;
    let error = call_with_wait(
        async || {
            calls += 1;
            Err(rpc_refusal())
        },
        fake.waiter(Duration::from_secs(10)),
    )
    .await
    .err()
    .ok_or("expected the wait budget to run out")?
    .to_string();
    assert!(error.contains("transient backpressure (retry_after_ms=3000; tx 7 is still open)"));
    assert!(error.contains("gave up waiting for the test lane after 10s (--wait 10)"));
    assert!(
        error.contains("the staged transaction is kept alive"),
        "{error}"
    );
    let total: Duration = fake.sleeps.borrow().iter().sum();
    assert_eq!(
        total,
        Duration::from_secs(10),
        "never sleeps past the budget"
    );
    assert!(calls >= 2);

    // The failed-pipeline shape is rendered as before, with the note on stderr.
    let fake = Fake::default();
    let (body, passed) = call_with_wait(
        async || Ok((shed_body(None), false)),
        fake.waiter(Duration::from_secs(1)),
    )
    .await?;
    assert!(!passed);
    assert_eq!(body, shed_body(None));
    let lines = fake.lines.borrow();
    assert!(
        lines.last().is_some_and(|line| line.contains("kept alive")),
        "{lines:?}"
    );
    Ok(())
}

#[tokio::test]
async fn wait_zero_fails_fast_and_real_failures_never_wait() -> Result<()> {
    let fake = Fake::default();
    let mut calls = 0;
    let error = call_with_wait(
        async || {
            calls += 1;
            Err(rpc_refusal())
        },
        fake.waiter(Duration::ZERO),
    )
    .await
    .err()
    .ok_or("expected an immediate error")?
    .to_string();
    assert_eq!(calls, 1);
    assert!(fake.sleeps.borrow().is_empty());
    assert!(!error.contains("gave up"), "{error}");

    // A failing test run, a plain error and a non-structured mention never wait.
    let failed = json!({"ok": true, "result": {"ok": false, "summary": "budget_full in output"}});
    assert!(backpressure_of(&Ok((failed, false))).is_none());
    let unstructured = json!({"ok": false, "result": {"error": {
        "code": "validation_failed", "reason": "source mentions budget_full"}}});
    assert!(backpressure_of(&Ok((unstructured, false))).is_none());
    assert!(backpressure_of(&Err("unknown symbol".into())).is_none());
    let mut calls = 0;
    let outcome = call_with_wait(
        async || {
            calls += 1;
            Err("unknown symbol".into())
        },
        fake.waiter(Duration::from_mins(10)),
    )
    .await;
    assert!(outcome.is_err());
    assert_eq!(calls, 1);
    Ok(())
}

#[test]
fn backoff_honors_retry_after_doubles_and_caps() {
    let plenty = Duration::from_mins(10);
    assert_eq!(next_delay(0, None, plenty), Duration::from_secs(2));
    assert_eq!(next_delay(1, None, plenty), Duration::from_secs(4));
    assert_eq!(next_delay(3, None, plenty), Duration::from_secs(16));
    assert_eq!(next_delay(9, None, plenty), Duration::from_secs(30));
    assert_eq!(next_delay(0, Some(7_000), plenty), Duration::from_secs(7));
    assert_eq!(
        next_delay(0, Some(600_000), plenty),
        Duration::from_secs(30)
    );
    assert_eq!(
        next_delay(0, None, Duration::from_millis(900)),
        Duration::from_millis(900)
    );
}

#[test]
fn wait_flag_is_registered_parsed_and_not_sent_to_the_server() -> Result<()> {
    let no_env = |_: &str| None;
    let parsed = parse(&argv(&["test", "--wait", "45", "--", "cargo", "test"]))?;
    assert_eq!(wait_budget(&parsed, no_env)?, Duration::from_secs(45));
    let parsed_zero = parse(&argv(&["test", "--wait=0", "--suite", "unit"]))?;
    assert_eq!(wait_budget(&parsed_zero, no_env)?, Duration::ZERO);

    let default = parse(&argv(&["test", "--suite", "unit"]))?;
    assert_eq!(
        wait_budget(&default, no_env)?,
        Duration::from_secs(DEFAULT_WAIT_SECS)
    );
    let env = |name: &str| (name == WAIT_ENV).then(|| "90".to_owned());
    assert_eq!(wait_budget(&default, env)?, Duration::from_secs(90));
    assert_eq!(
        wait_budget(&parsed, env)?,
        Duration::from_secs(45),
        "flag wins"
    );
    let bad_env = |_: &str| Some("soon".to_owned());
    let message = wait_budget(&default, bad_env)
        .err()
        .ok_or("expected a usage error")?
        .to_string();
    assert!(message.contains(WAIT_ENV), "{message}");
    let negative = parse(&argv(&["test", "--wait", "-1", "--suite", "unit"]))?;
    assert!(wait_budget(&negative, no_env).is_err());

    // Only `sgp test` waits, and `--wait` is rejected elsewhere.
    let grep = parse(&argv(&["grep", "x"]))?;
    assert_eq!(wait_budget(&grep, no_env)?, Duration::ZERO);
    assert!(parse(&argv(&["grep", "x", "--wait", "5"])).is_err());

    let no_input = |_: &str, _: Option<&str>, _: Option<&str>| Ok(String::new());
    let planned = format!("{:?}", plan(&parsed, true, &no_input)?);
    assert!(!planned.contains("wait"), "{planned}");
    Ok(())
}

#[tokio::test]
async fn real_session_retries_429_budget_full_with_fresh_idempotency_keys() -> Result<()> {
    let keys: Arc<Mutex<Vec<String>>> = Arc::default();
    let seen = Arc::clone(&keys);
    let app = Router::new().route(
        "/v1/repos/demo/sgp",
        post(move |headers: HeaderMap| {
            let seen = Arc::clone(&seen);
            async move {
                let key = headers
                    .get("idempotency-key")
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                let count = seen.lock().map_or(0, |mut keys| {
                    keys.push(key);
                    keys.len()
                });
                if count <= 2 {
                    (
                        StatusCode::TOO_MANY_REQUESTS,
                        axum::Json(shed_body(Some(250))),
                    )
                } else {
                    (StatusCode::OK, axum::Json(passed_body()))
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let home = std::env::temp_dir().join(format!("sace-sgp-test-wait-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home)?;
    let target = Target::for_test(format!("http://{addr}"), "demo".into(), "tok".into());
    let mut session = SgpSession::open(&home, target, "wait-key")?;
    let build = |_: &SessionState| -> Result<Value> {
        Ok(json!({"tx": {"tx_id": 7}, "steps": [{"op": "test", "suite": "unit"}]}))
    };
    let fake = Fake::default();
    let (_, passed) = call_with_wait(
        async || session.call(&build, true, true, false, "test").await,
        fake.waiter(Duration::from_mins(10)),
    )
    .await?;
    assert!(passed);
    assert_eq!(fake.sleeps.borrow().len(), 2);
    let keys = keys.lock().map_err(|_| "poisoned")?.clone();
    assert_eq!(keys.len(), 3, "{keys:?}");
    assert!(
        keys.iter().all(|key| key.starts_with("sgp-test-")),
        "{keys:?}"
    );
    assert!(
        keys[0] != keys[1] && keys[1] != keys[2] && keys[0] != keys[2],
        "every retry must be a fresh request: {keys:?}"
    );
    server.abort();
    let _ = std::fs::remove_dir_all(&home);
    Ok(())
}
