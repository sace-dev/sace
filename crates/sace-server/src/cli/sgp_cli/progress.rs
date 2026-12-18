use super::super::Result;
use super::super::client::LocalDaemonClient;
use super::output::one_line;
use serde_json::{Value, json};

pub(super) fn should_emit_heartbeat(command: &str) -> bool {
    matches!(command, "test" | "preview" | "commit" | "run")
}

/// Whether the pipeline asks for `validate` (at the top level, in `tx` or in any step).
pub(super) fn explicit_validate(payload: &Value) -> bool {
    payload.get("validate") == Some(&json!(true))
        || payload.pointer("/tx/validate") == Some(&json!(true))
        || payload
            .get("steps")
            .and_then(Value::as_array)
            .is_some_and(|steps| {
                steps
                    .iter()
                    .any(|s| s.get("validate") == Some(&json!(true)))
            })
}

/// Whether `sgp <command>` may legitimately take minutes, so it gets the long read timeout:
/// tests, commits, previews, raw pipelines, PR slicing / export, repo-wide refactors and any
/// `--validate` run. Plain reads and single edits get the regular one.
pub(super) fn is_long_running(command: &str, payload: &Value) -> bool {
    should_emit_heartbeat(command)
        || matches!(
            command,
            "pr" | "export-git" | "analyze" | "split" | "replace" | "move" | "rename"
        )
        || explicit_validate(payload)
}

pub(super) fn progress_notification_detail(notification: &Value) -> Option<String> {
    if notification["method"].as_str() != Some("notifications/progress") {
        return None;
    }
    let params = notification.get("params")?;
    if let Some(message) = params["message"].as_str() {
        let trimmed = one_line(message);
        if !trimmed.is_empty() {
            return Some(trimmed);
        }
    }
    match (params["progress"].as_u64(), params["total"].as_u64()) {
        (Some(progress), Some(total)) if total > 0 => Some(format!("progress {progress}/{total}")),
        (Some(progress), _) => Some(format!("progress {progress}")),
        _ => None,
    }
}

pub(super) fn format_heartbeat_line(
    command: &str,
    elapsed: std::time::Duration,
    detail: Option<&str>,
) -> String {
    let secs = elapsed.as_secs();
    match detail.map(str::trim).filter(|text| !text.is_empty()) {
        Some(detail) => format!("sgp: still waiting on {command} ({secs}s elapsed): {detail}"),
        None => format!("sgp: still waiting on {command} ({secs}s elapsed)..."),
    }
}

pub(super) async fn await_with_heartbeats<F, T, E>(
    fut: F,
    mut notifications: tokio::sync::mpsc::UnboundedReceiver<Value>,
    command: &str,
    initial_delay: std::time::Duration,
    interval: std::time::Duration,
    mut emit: E,
) -> T
where
    F: Future<Output = T>,
    E: FnMut(String),
{
    let start = tokio::time::Instant::now();
    let mut next_tick = tokio::time::interval_at(start + initial_delay, interval);
    next_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_detail: Option<String> = None;
    let mut channel_open = true;
    tokio::pin!(fut);
    loop {
        tokio::select! {
            result = &mut fut => return result,
            maybe_note = notifications.recv(), if channel_open => {
                if let Some(note) = maybe_note {
                    if let Some(detail) = progress_notification_detail(&note) {
                        last_detail = Some(detail);
                        if start.elapsed() >= initial_delay {
                            emit(format_heartbeat_line(command, start.elapsed(), last_detail.as_deref()));
                            next_tick.reset();
                        }
                    }
                } else {
                    channel_open = false;
                }
            }
            _ = next_tick.tick() => {
                emit(format_heartbeat_line(command, start.elapsed(), last_detail.as_deref()));
            }
        }
    }
}

pub(super) async fn send_with_progress(
    client: &LocalDaemonClient,
    payload: &Value,
    session_id: &str,
    idempotency_key: &str,
    command: &str,
) -> Result<(http::StatusCode, http::HeaderMap, Value)> {
    const HEARTBEAT_INITIAL_DELAY: std::time::Duration = std::time::Duration::from_secs(4);
    const HEARTBEAT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(8);
    let explicit_validate = explicit_validate(payload);
    let fut = client.post_sgp(
        payload,
        Some(session_id),
        Some(idempotency_key),
        Some("sgp"),
    );
    if !should_emit_heartbeat(command) && !explicit_validate {
        return fut.await;
    }
    let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
    await_with_heartbeats(
        fut,
        rx,
        command,
        HEARTBEAT_INITIAL_DELAY,
        HEARTBEAT_INTERVAL,
        |line| eprintln!("{line}"),
    )
    .await
}
