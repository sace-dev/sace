use super::super::output::render;
use super::super::progress::{
    await_with_heartbeats, format_heartbeat_line, progress_notification_detail,
    should_emit_heartbeat,
};
use super::reply;
use serde_json::{Value, json};

#[test]
fn heartbeat_formatting_scope_and_json_stdout_purity() {
    assert!(should_emit_heartbeat("test"));
    assert!(should_emit_heartbeat("preview"));
    assert!(should_emit_heartbeat("commit"));
    assert!(should_emit_heartbeat("run"));
    assert!(!should_emit_heartbeat("read"));
    assert!(!should_emit_heartbeat("grep"));
    assert!(!should_emit_heartbeat("edit"));

    assert_eq!(
        format_heartbeat_line("test", std::time::Duration::from_secs(16), None),
        "sgp: still waiting on test (16s elapsed)..."
    );
    assert_eq!(
        format_heartbeat_line(
            "test",
            std::time::Duration::from_secs(14),
            Some("run_tests running (14s)")
        ),
        "sgp: still waiting on test (14s elapsed): run_tests running (14s)"
    );

    let note = json!({
        "jsonrpc": "2.0",
        "method": "notifications/progress",
        "params": {"progressToken": "tok", "progress": 2, "message": "compiling\nsace-server"}
    });
    assert_eq!(
        progress_notification_detail(&note).as_deref(),
        Some("compiling sace-server")
    );
    let numeric = json!({
        "jsonrpc": "2.0",
        "method": "notifications/progress",
        "params": {"progressToken": "tok", "progress": 3, "total": 10}
    });
    assert_eq!(
        progress_notification_detail(&numeric).as_deref(),
        Some("progress 3/10")
    );
    let non_progress = json!({"jsonrpc": "2.0", "method": "notifications/message"});
    assert!(progress_notification_detail(&non_progress).is_none());

    // --json stdout must stay strictly valid JSON with no heartbeat noise.
    let body = reply(&[json!({"passed": true, "stdout": "ok\n"})], false);
    let rendered = render("test", &body, true, true);
    assert!(rendered.ok);
    let parsed_stdout: Value = serde_json::from_str(&rendered.stdout).unwrap();
    assert_eq!(parsed_stdout, body);
    assert!(!rendered.stdout.contains("still waiting"));
}

#[tokio::test]
async fn heartbeats_emit_for_slow_calls_and_stay_silent_for_fast_calls() {
    let (_tx_fast, rx_fast) = tokio::sync::mpsc::unbounded_channel();
    let mut fast_lines = Vec::new();
    let fast_val = await_with_heartbeats(
        async {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            42_u64
        },
        rx_fast,
        "commit",
        std::time::Duration::from_millis(200),
        std::time::Duration::from_millis(200),
        |line| fast_lines.push(line),
    )
    .await;
    assert_eq!(fast_val, 42);
    assert!(fast_lines.is_empty(), "fast call should emit no heartbeats");

    let (tx_slow, rx_slow) = tokio::sync::mpsc::unbounded_channel();
    let mut slow_lines = Vec::new();
    let slow_val = await_with_heartbeats(
        async move {
            tokio::time::sleep(std::time::Duration::from_millis(45)).await;
            let _ = tx_slow.send(json!({
                "jsonrpc": "2.0",
                "method": "notifications/progress",
                "params": {"progress": 1, "message": "cargo nextest running"}
            }));
            tokio::time::sleep(std::time::Duration::from_millis(65)).await;
            "done"
        },
        rx_slow,
        "test",
        std::time::Duration::from_millis(25),
        std::time::Duration::from_millis(35),
        |line| slow_lines.push(line),
    )
    .await;
    assert_eq!(slow_val, "done");
    assert!(
        slow_lines.len() >= 2,
        "expected periodic heartbeats, got: {slow_lines:?}"
    );
    assert!(
        slow_lines[0].starts_with("sgp: still waiting on test ("),
        "{slow_lines:?}"
    );
    assert!(
        slow_lines
            .iter()
            .any(|line| line.contains("cargo nextest running")),
        "expected server progress notification in heartbeats: {slow_lines:?}"
    );
}
