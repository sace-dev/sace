//! `sgp test` waits out transient backpressure (`budget_full`, ...) instead of failing.
//!
//! Parallel agents share one test lane; when the server sheds a run with `budget_full` it keeps
//! the staged transaction alive and asks the client to come back later. Rather than make every
//! agent write a shell polling loop, `sgp test` retries with backoff (never sooner than the
//! server's `retry_after_ms`, doubling from [`FIRST_BACKOFF`] up to [`MAX_BACKOFF`]) until the
//! `--wait <secs>` budget (else `$SACE_SGP_TEST_WAIT_SECS`, else [`DEFAULT_WAIT_SECS`]) runs
//! out. `--wait 0` keeps the old fail-fast behaviour. Each retry is a fresh request (new
//! JSON-RPC id and `Idempotency-Key`), so the server never replays the cached refusal.
//!
//! The transaction stays alive while waiting: the server checks (and past half-life renews) the
//! tx lease before test-lane admission (`dispatch_jsonrpc`), so every refused attempt, at most
//! [`MAX_BACKOFF`] apart, heartbeats a lease that is 15 minutes by default.

use super::super::Result;
use super::args::{Parsed, usage};
use super::session::{Backpressure, BackpressureError, classify_backpressure};
use serde_json::Value;
use std::time::Duration;

/// Environment fallback for `--wait`.
pub(super) const WAIT_ENV: &str = "SACE_SGP_TEST_WAIT_SECS";

/// Default total wait budget when neither `--wait` nor [`WAIT_ENV`] is set.
pub(super) const DEFAULT_WAIT_SECS: u64 = 600;

/// The largest accepted `--wait` (one day).
const MAX_WAIT_SECS: u64 = 24 * 60 * 60;

/// First backoff step when the server names no delay.
const FIRST_BACKOFF: Duration = Duration::from_secs(2);

/// Cap of one backoff step.
const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// Floor of one backoff step, so a `retry_after_ms=0` never spins.
const MIN_BACKOFF: Duration = Duration::from_millis(250);

/// The total wait budget of `sgp test`: `--wait`, else `$SACE_SGP_TEST_WAIT_SECS`, else 600s.
/// Other commands never wait.
pub(super) fn wait_budget(
    parsed: &Parsed,
    env: impl Fn(&str) -> Option<String>,
) -> Result<Duration> {
    if parsed.command != "test" {
        return Ok(Duration::ZERO);
    }
    let (raw, source) = match parsed.value("wait") {
        Some(raw) => (raw.to_owned(), "--wait"),
        None => match env(WAIT_ENV).filter(|raw| !raw.trim().is_empty()) {
            Some(raw) => (raw, WAIT_ENV),
            None => return Ok(Duration::from_secs(DEFAULT_WAIT_SECS)),
        },
    };
    let secs: u64 = raw
        .trim()
        .parse()
        .ok()
        .filter(|secs| *secs <= MAX_WAIT_SECS)
        .ok_or_else(|| {
            usage(format!(
                "{source} must be a whole number of seconds between 0 and {MAX_WAIT_SECS}, not `{raw}`"
            ))
        })?;
    Ok(Duration::from_secs(secs))
}

/// Why an attempt was refused as transient, if it was: a JSON-RPC backpressure error, or a
/// failed pipeline whose step error carries a structured backpressure tag or delay.
pub(super) fn backpressure_of(outcome: &Result<(Value, bool)>) -> Option<Backpressure> {
    match outcome {
        Err(error) => error
            .downcast_ref::<BackpressureError>()
            .map(|error| error.backpressure.clone()),
        Ok((body, false)) if body["ok"] == Value::Bool(false) => body
            .pointer("/result/error")
            .filter(|error| error.is_object())
            .and_then(classify_backpressure)
            .filter(|backpressure| backpressure.structured),
        Ok(_) => None,
    }
}

/// The delay before retry number `waits + 1`: at least the server's `retry_after_ms`, at least
/// the doubling backoff, clamped to `[MIN_BACKOFF, MAX_BACKOFF]` and to the `remaining` budget.
pub(super) fn next_delay(waits: u32, retry_after_ms: Option<u64>, remaining: Duration) -> Duration {
    let doubling = FIRST_BACKOFF.saturating_mul(1_u32 << waits.min(8));
    let server = Duration::from_millis(retry_after_ms.unwrap_or(0));
    doubling
        .max(server)
        .clamp(MIN_BACKOFF, MAX_BACKOFF)
        .min(remaining)
}

/// One `test lane busy ...` progress line for stderr.
pub(super) fn waiting_line(tag: &str, delay: Duration, attempt: u32, elapsed: Duration) -> String {
    let delay = delay.as_secs_f64();
    format!(
        "sgp: test lane busy ({tag}), waiting {delay:.0}s... (attempt {attempt}, {}s elapsed)",
        elapsed.as_secs()
    )
}

/// What [`call_with_wait`] needs from its environment: the clock and the sleeper are injected so
/// tests never really sleep.
pub(super) struct Waiter<Sleep, Clock, Emit> {
    pub(super) budget: Duration,
    pub(super) sleep: Sleep,
    pub(super) elapsed: Clock,
    pub(super) emit: Emit,
}

/// Run `attempt` until it is not refused as transient backpressure or the budget runs out. When
/// the budget is exhausted the last refusal is returned, annotated with a note that the staged
/// transaction is kept alive.
pub(super) async fn call_with_wait<Sleep, Clock, Emit>(
    mut attempt: impl AsyncFnMut() -> Result<(Value, bool)>,
    waiter: Waiter<Sleep, Clock, Emit>,
) -> Result<(Value, bool)>
where
    Sleep: AsyncFn(Duration),
    Clock: Fn() -> Duration,
    Emit: FnMut(String),
{
    let Waiter {
        budget,
        sleep,
        elapsed,
        mut emit,
    } = waiter;
    let mut waits: u32 = 0;
    loop {
        let outcome = attempt().await;
        let Some(backpressure) = backpressure_of(&outcome) else {
            return outcome;
        };
        if budget.is_zero() {
            return outcome;
        }
        let spent = elapsed();
        let remaining = budget.saturating_sub(spent);
        if remaining.is_zero() {
            return exhausted(outcome, budget, spent, &mut emit);
        }
        let delay = next_delay(waits, backpressure.retry_after_ms, remaining);
        waits = waits.saturating_add(1);
        emit(waiting_line(&backpressure.tag, delay, waits + 1, spent));
        sleep(delay).await;
    }
}

fn exhausted(
    outcome: Result<(Value, bool)>,
    budget: Duration,
    spent: Duration,
    emit: &mut impl FnMut(String),
) -> Result<(Value, bool)> {
    let note = format!(
        "gave up waiting for the test lane after {}s (--wait {}); the staged transaction is \
         kept alive: rerun `sgp test` later or raise --wait / ${WAIT_ENV}",
        spent.as_secs(),
        budget.as_secs()
    );
    match outcome {
        Err(error) => Err(format!("{error}; {note}").into()),
        ok => {
            emit(format!("sgp: {note}"));
            ok
        }
    }
}
