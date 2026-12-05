//! Adapter, SGP session, `run_tests`, and `/v1/health/diagnostics` probes for `sace-server doctor`.

use super::{Check, DoctorConfig, join};
use crate::adapter_pin::{PinState, entry_pin_reports};
use crate::auth::Role;
use crate::http_client::{
    HttpClient, HttpClientConfig, SGP_ROLE_HEADER, SGP_SERVER_VERSION_HEADER,
};
use crate::registry::RepoEntry;
use serde_json::{Value, json};
use std::time::Duration;

pub(super) fn check_adapters(entry: &RepoEntry) -> Check {
    let reports = entry_pin_reports(entry);
    let probe = crate::registry::probe_adapters(&entry.adapters, entry.repo_root.as_deref());
    evaluate_adapters(&reports, probe.map_err(|e| e.to_string()))
}

/// The `adapters` check from the pin reports and a startup probe of every adapter.
pub fn evaluate_adapters(
    reports: &[crate::adapter_pin::PinReport],
    probe: Result<(), String>,
) -> Check {
    let summary = reports
        .iter()
        .map(|r| format!("{}={}", r.language, pin_label(r.state)))
        .collect::<Vec<_>>()
        .join(", ");
    if let Some(bad) = reports.iter().find(|r| r.state.is_failure()) {
        let mut check = Check::fail(
            "adapters",
            format!("{summary}: `{}` cannot start as recorded", bad.language),
        );
        if let Some(hint) = &bad.hint {
            check = check.hint(hint.clone());
        }
        return check;
    }
    if let Err(e) = probe {
        return Check::fail("adapters", format!("{summary}: {e}"))
            .hint("run the adapter command by hand to see why it does not start");
    }
    match reports.iter().find(|r| r.state.is_warning()) {
        Some(warn) => {
            let mut check = Check::warn("adapters", format!("all start; {summary}"));
            if let Some(hint) = &warn.hint {
                check = check.hint(hint.clone());
            }
            check
        }
        None => Check::ok("adapters", format!("all start; {summary}")),
    }
}

fn pin_label(state: PinState) -> &'static str {
    match state {
        PinState::Builtin => "builtin",
        PinState::Pinned => "pinned",
        PinState::SourceChanged => "source-changed",
        PinState::SourceMissing => "source-missing",
        PinState::PinMissing => "pin-missing",
        PinState::PinModified => "pin-modified",
        PinState::Unpinned => "unpinned",
        PinState::NotPinnable => "not-pinnable",
    }
}

/// The `token` check.
pub fn evaluate_role(role: Role, min_role: Role, repo: &str) -> Check {
    let detail = format!("role {} on `{repo}`", role_name(role));
    if role >= min_role {
        Check::ok("token", detail)
    } else {
        Check::fail("token", format!("{detail}, below the required {}", role_name(min_role))).hint(
            format!(
                "mint one: sace-server token create --data-dir <dir> --agent <id> --role {} --repo {repo}",
                role_name(min_role)
            ),
        )
    }
}

fn role_name(role: Role) -> &'static str {
    match role {
        Role::Read => "read",
        Role::Commit => "commit",
        Role::Admin => "admin",
    }
}

/// `sgp`, `token` and `run_tests` directly over `POST /v1/repos/{repo}/sgp`.
pub(super) async fn run_mcp_session(cfg: &DoctorConfig) -> Vec<Check> {
    let endpoint_url = join(
        &cfg.url,
        &format!(
            "/v1/repos/{}/sgp",
            crate::git_client::encode_component(&cfg.repo)
        ),
    );
    let http = HttpClientConfig {
        endpoint_url,
        bearer_token: cfg.token.clone(),
        ca_pem: cfg.ca_pem.clone(),
        max_retries: 0,
    };
    let client = match HttpClient::new(&http) {
        Ok(c) => c,
        Err(e) => {
            return vec![
                Check::fail("sgp", format!("HTTP client error: {e}"))
                    .hint("check --url, --token, and --ca"),
                Check::skip("token", "no SGP session"),
                Check::skip("run_tests", "no SGP session"),
            ];
        }
    };
    let probe_body = json!({ "steps": [{ "op": "branch", "action": "list" }] });
    let probe = tokio::time::timeout(
        cfg.step_timeout,
        client.post_sgp(&probe_body, Some("sace-doctor"), None, Some("sace-doctor")),
    )
    .await;
    let (status, headers, reply) = match probe {
        Err(_) => {
            return vec![
                Check::fail(
                    "sgp",
                    format!(
                        "POST /v1/repos/{}/sgp timed out after {:?}",
                        cfg.repo, cfg.step_timeout
                    ),
                )
                .hint("check server logs and --timeout-ms"),
                Check::skip("token", "SGP probe timed out"),
                Check::skip("run_tests", "SGP probe timed out"),
            ];
        }
        Ok(Err(e)) => {
            return vec![
                Check::fail("sgp", format!("POST /v1/repos/{}/sgp failed: {e}", cfg.repo))
                    .hint("a 401/403 means a bad or revoked token (`sace-server token list`); a 404 an unregistered repo"),
                Check::skip("token", "SGP probe failed"),
                Check::skip("run_tests", "SGP probe failed"),
            ];
        }
        Ok(Ok(res)) => res,
    };
    if !status.is_success() || reply["ok"] != true {
        let detail = reply
            .pointer("/error/message")
            .or_else(|| reply.pointer("/result/error/reason"))
            .and_then(Value::as_str)
            .map_or_else(|| reply.to_string(), ToOwned::to_owned);
        return vec![
            Check::fail("sgp", format!("HTTP {status}: {detail}"))
                .hint("a 401/403 means a bad or revoked token (`sace-server token list`); a 404 an unregistered repo"),
            Check::skip("token", "SGP round trip failed"),
            Check::skip("run_tests", "SGP round trip failed"),
        ];
    }
    let server_version = headers
        .get(SGP_SERVER_VERSION_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("?");
    let sgp_check = if server_version == env!("CARGO_PKG_VERSION") {
        Check::ok(
            "sgp",
            format!(
                "POST /v1/repos/{}/sgp branch list ok (server {server_version})",
                cfg.repo
            ),
        )
    } else {
        Check::warn(
            "sgp",
            format!(
                "round trip works, but the server runs {server_version} and this binary is {}",
                env!("CARGO_PKG_VERSION")
            ),
        )
        .hint("upgrade so the server and CLI run one version (`sace-server upgrade`)")
    };
    let role = headers
        .get(SGP_ROLE_HEADER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<Role>().ok());
    let token_check = match role {
        Some(role) => evaluate_role(role, cfg.min_role, &cfg.repo),
        None => Check::fail("token", "server did not return X-Sace-Role header")
            .hint("upgrade the server so it emits X-Sace-Role"),
    };
    let run_tests = match (&cfg.test_command, role) {
        (None, _) => Check::skip("run_tests", "disabled (--no-run-tests)"),
        (_, Some(Role::Read) | None) => Check::skip("run_tests", "needs a commit or admin token"),
        (Some(command), Some(_)) => {
            run_tests_check(
                &client,
                command,
                &cfg.target_ref,
                cfg.step_timeout,
                cfg.run_tests_timeout,
            )
            .await
        }
    };
    vec![sgp_check, token_check, run_tests]
}

async fn run_tests_check(
    client: &HttpClient,
    command: &[String],
    target_ref: &str,
    timeout: Duration,
    reply_timeout: Duration,
) -> Check {
    let Some((program, args)) = command.split_first() else {
        return Check::skip("run_tests", "empty --test-command");
    };
    let shown = command.join(" ");
    let timeout_ms = u64::try_from(timeout.as_millis())
        .unwrap_or(u64::MAX)
        .clamp(1_000, 300_000);
    let pipeline = json!({
        "tx": { "ref": target_ref },
        "steps": [{
            "op": "test",
            "command": program,
            "args": args,
            "timeout_ms": timeout_ms,
        }]
    });
    let res = tokio::time::timeout(
        reply_timeout.max(timeout),
        client.post_sgp(&pipeline, Some("sace-doctor"), None, Some("sace-doctor")),
    )
    .await;
    let (status, _, body) = match res {
        Err(_) => {
            return Check::fail(
                "run_tests",
                format!("`{shown}` timed out after {:?}", reply_timeout.max(timeout)),
            )
            .hint("check the run_tests sandbox (test slots, disk space) in the server log; a cold sandbox on a large repo can need a longer --run-tests-timeout-ms");
        }
        Ok(Err(e)) => {
            return Check::fail("run_tests", format!("`{shown}` could not run: {e}"))
                .hint("check the run_tests sandbox (test slots, disk space) in the server log");
        }
        Ok(Ok(r)) => r,
    };
    let step_res = body.pointer("/result/steps/0/result");
    if !status.is_success() || step_res.is_none() {
        let detail = body
            .pointer("/result/error/detail")
            .or_else(|| body.pointer("/result/error/reason"))
            .or_else(|| body.pointer("/error/message"))
            .cloned()
            .unwrap_or(body);
        if detail.get("passed").and_then(Value::as_bool) == Some(false) {
            let stderr: String = detail
                .get("stderr")
                .and_then(Value::as_str)
                .unwrap_or("")
                .chars()
                .take(300)
                .collect();
            return Check::fail(
                "run_tests",
                format!(
                    "`{shown}` failed in the sandbox (exit {}, timed out {}): {stderr}",
                    detail.get("exit_code").map_or_else(|| "?".to_string(), Value::to_string),
                    detail.get("timed_out").and_then(Value::as_bool).unwrap_or(false),
                ),
            )
            .hint("install the missing tool / dependency on the server host, or pick another --test-command");
        }
        return Check::fail("run_tests", format!("`{shown}` could not run: {detail}")).hint(
            "check the run_tests sandbox (test slots, disk space) in the server log; a cold sandbox on a large repo can need a longer --run-tests-timeout-ms",
        );
    }
    let result = step_res.unwrap_or(&Value::Null);
    let passed = result
        .get("passed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let ms = result
        .get("duration_ms")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if passed {
        Check::ok(
            "run_tests",
            format!("`{shown}` passed in the sandbox ({ms} ms)"),
        )
    } else {
        let stderr: String = result
            .get("stderr")
            .and_then(Value::as_str)
            .unwrap_or("")
            .chars()
            .take(300)
            .collect();
        Check::fail(
            "run_tests",
            format!(
                "`{shown}` failed in the sandbox (exit {}, timed out {}): {stderr}",
                result.get("exit_code").map_or_else(|| "?".to_string(), Value::to_string),
                result.get("timed_out").and_then(Value::as_bool).unwrap_or(false),
            ),
        )
        .hint("install the missing tool / dependency on the server host, or pick another --test-command")
    }
}

/// Name of the `diagnostics` check (issue #304).
pub(super) const DIAGNOSTICS: &str = "diagnostics";

pub(super) async fn fetch_diagnostics(
    http: &HttpClientConfig,
    timeout: Duration,
) -> Result<Value, String> {
    let client = HttpClient::new(http).map_err(|e| format!("HTTP client: {e}"))?;
    let url = join(&http.endpoint_url, "/v1/health/diagnostics");
    match tokio::time::timeout(timeout, client.request_json(&url, None)).await {
        Err(_) => Err(format!(
            "/v1/health/diagnostics timed out after {timeout:?}"
        )),
        Ok(Err(e)) => Err(format!("/v1/health/diagnostics: {e}")),
        Ok(Ok((status, body))) if status.is_success() => Ok(body),
        Ok(Ok((status, body))) => Err(format!("/v1/health/diagnostics {status}: {body}")),
    }
}

/// Summarize `GET /v1/health/diagnostics` into a runtime doctor check (#304).
pub fn evaluate_diagnostics(result: &Result<Value, String>) -> Check {
    let diag = match result {
        Ok(diag) => diag,
        Err(err) => {
            return Check::warn(DIAGNOSTICS, err.clone())
                .hint("verify GET /v1/health/diagnostics is reachable with a Role::Read token");
        }
    };
    let rss = diag
        .pointer("/process/rss_mb")
        .and_then(Value::as_u64)
        .map_or_else(|| "n/a".to_owned(), |mb| format!("{mb} MiB"));
    let host_avail = diag
        .pointer("/memory/host_available_mb")
        .and_then(Value::as_u64)
        .map_or_else(|| "n/a".to_owned(), |mb| format!("{mb} MiB"));
    let cgroup_ws = diag
        .pointer("/memory/cgroup_working_set_mb")
        .and_then(Value::as_u64)
        .map(|mb| format!(", cgroup ws {mb} MiB"))
        .unwrap_or_default();
    let pressure = diag
        .pointer("/memory/pressure_level")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let used_mb = diag
        .pointer("/memory/budget_used_mb")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let eff_mb = diag
        .pointer("/memory/budget_effective_mb")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let compile_q = diag
        .pointer("/queues/compile_queue_depth")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let active_txs = diag
        .pointer("/queues/active_txs")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let total_repos = diag
        .pointer("/repos/total")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let healthy_repos = diag
        .pointer("/repos/healthy")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let degraded_repos = diag
        .pointer("/repos/degraded")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let degraded_adapters = diag
        .pointer("/repos/degraded_adapters")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let failed_syncs = diag
        .pointer("/repos/failed_syncs")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let summary = format!(
        "rss {rss}, host avail {host_avail}{cgroup_ws}, pressure {pressure}, budget {used_mb}/{eff_mb} MiB, compile queue {compile_q}, active txs {active_txs}, repos {healthy_repos}/{total_repos} healthy"
    );
    let unhealthy = matches!(pressure, "yellow" | "red")
        || degraded_repos > 0
        || degraded_adapters > 0
        || failed_syncs > 0
        || diag["status"].as_str() == Some("degraded");
    if unhealthy {
        Check::warn(
            DIAGNOSTICS,
            format!(
                "{summary} ({degraded_adapters} degraded adapter(s), {failed_syncs} failed sync(s))"
            ),
        )
        .hint("inspect GET /v1/health/diagnostics for memory pressure, degraded adapters, or failed git syncs")
    } else {
        Check::ok(DIAGNOSTICS, summary)
    }
}
