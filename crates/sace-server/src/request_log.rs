//! Structured request diagnostics written to the service stderr.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// Log route templates and stable codes, including extractor and authorization refusals
/// that never reach REST or SGP dispatch.
pub(crate) async fn http_request(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let started = now();
    let route = request
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .cloned();
    let repo = route
        .as_ref()
        .filter(|route| route.as_str().starts_with("/v1/repos/{repo}"))
        .and_then(|_| request.uri().path().strip_prefix("/v1/repos/"))
        .and_then(|path| path.split('/').next())
        .and_then(|repo| log_repo(Some(repo)))
        .map(str::to_owned);
    let method = match *request.method() {
        http::Method::GET => "GET",
        http::Method::POST => "POST",
        http::Method::PUT => "PUT",
        http::Method::PATCH => "PATCH",
        http::Method::DELETE => "DELETE",
        http::Method::HEAD => "HEAD",
        http::Method::OPTIONS => "OPTIONS",
        _ => "other",
    };
    let response = next.run(request).await;
    let log = RequestLog {
        transport: "http",
        method,
        tool: None,
        repo: repo.as_deref(),
        status: response.status(),
        error: response
            .extensions()
            .get::<RpcErrorCode>()
            .map(|code| code.0),
        rest_error: response
            .extensions()
            .get::<RestErrorCode>()
            .map(|code| code.0),
        tool_error: false,
    };
    log.finish_with_route(
        started,
        route.as_ref().map(axum::extract::MatchedPath::as_str),
    );
    response
}

#[derive(Clone, Copy)]
pub(crate) struct RpcErrorCode(pub i64);

#[derive(Clone, Copy)]
pub(crate) struct RestErrorCode(pub &'static str);

/// Monotonic time used only for operational logs.
#[expect(
    clippy::disallowed_methods,
    reason = "elapsed time for logs only, never an input to replay"
)]
pub(crate) fn now() -> Instant {
    Instant::now()
}

fn parse_slow_request_ms(raw: Option<&str>) -> Duration {
    Duration::from_millis(
        raw.and_then(|value| value.trim().parse().ok())
            .unwrap_or(1_000),
    )
}

fn slow_request_threshold() -> Duration {
    static THRESHOLD: OnceLock<Duration> = OnceLock::new();
    *THRESHOLD.get_or_init(|| {
        parse_slow_request_ms(std::env::var("SACE_SLOW_REQUEST_MS").ok().as_deref())
    })
}

fn is_slow(elapsed: Duration, threshold: Duration) -> bool {
    !threshold.is_zero() && elapsed >= threshold
}

fn milliseconds(elapsed: Duration) -> u64 {
    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
}

fn log_repo(repo: Option<&str>) -> Option<&str> {
    repo.filter(|repo| crate::registry::validate_repo_id(repo).is_ok())
}

/// Structured stderr on every supported service supervisor. Only protocol identifiers and
/// status codes go here: headers, parameters, and error messages can contain credentials/source.
pub(crate) struct RequestLog<'a> {
    pub transport: &'static str,
    pub method: &'a str,
    pub tool: Option<&'static str>,
    pub repo: Option<&'a str>,
    pub status: http::StatusCode,
    pub error: Option<i64>,
    pub rest_error: Option<&'static str>,
    pub tool_error: bool,
}

impl RequestLog<'_> {
    fn line(
        &self,
        elapsed: Duration,
        threshold: Duration,
        route: Option<&str>,
    ) -> Option<serde_json::Value> {
        let slow = is_slow(elapsed, threshold);
        let failed = self.error.is_some()
            || self.rest_error.is_some()
            || self.tool_error
            || self.status.is_client_error()
            || self.status.is_server_error();
        (slow || failed).then(|| {
            serde_json::json!({
                "event": "request", "transport": self.transport,
                "method": self.method, "route": route, "tool": self.tool, "repo": log_repo(self.repo),
                "duration_ms": milliseconds(elapsed), "status": self.status.as_u16(),
                "rpc_error_code": self.error, "rest_error_code": self.rest_error,
                "tool_error": self.tool_error, "slow": slow,
            })
        })
    }

    pub(crate) fn finish(&self, start: Instant) {
        self.finish_with_route(start, None);
    }

    fn finish_with_route(&self, start: Instant, route: Option<&str>) {
        if let Some(line) = self.line(start.elapsed(), slow_request_threshold(), route) {
            eprintln!("{line}");
        }
    }
}

fn wait_line(
    repo: &str,
    resource: &'static str,
    elapsed: Duration,
    threshold: Duration,
) -> Option<serde_json::Value> {
    is_slow(elapsed, threshold).then(|| {
        serde_json::json!({
            "event": "request_wait", "repo": log_repo(Some(repo)),
            "resource": resource, "wait_ms": milliseconds(elapsed),
        })
    })
}

pub(crate) fn log_wait(repo: &str, resource: &'static str, start: Instant) {
    if let Some(line) = wait_line(repo, resource, start.elapsed(), slow_request_threshold()) {
        eprintln!("{line}");
    }
}

#[cfg(test)]
mod tests {
    use super::{RequestLog, parse_slow_request_ms, wait_line};
    use http::StatusCode;
    use serde_json::json;
    use std::time::Duration;

    #[test]
    fn parse_slow_request_ms_defaults_on_missing_or_invalid_values() {
        assert_eq!(parse_slow_request_ms(None), Duration::from_secs(1));
        assert_eq!(parse_slow_request_ms(Some("")), Duration::from_secs(1));
        assert_eq!(parse_slow_request_ms(Some("-1")), Duration::from_secs(1));
        assert_eq!(parse_slow_request_ms(Some("abc")), Duration::from_secs(1));
        assert_eq!(parse_slow_request_ms(Some("0")), Duration::ZERO);
        assert_eq!(
            parse_slow_request_ms(Some(" 250 ")),
            Duration::from_millis(250)
        );
    }

    #[test]
    fn fast_success_is_quiet_and_threshold_is_inclusive() {
        let threshold = Duration::from_secs(1);
        let log = RequestLog {
            transport: "sgp",
            method: "tools/call",
            tool: Some("write_file"),
            repo: Some("monorepo"),
            status: StatusCode::OK,
            error: None,
            rest_error: None,
            tool_error: false,
        };
        assert!(
            log.line(Duration::from_millis(999), threshold, None)
                .is_none()
        );
        assert!(log.line(threshold, Duration::ZERO, None).is_none());
        assert_eq!(
            log.line(threshold, threshold, None),
            Some(json!({
                "event":"request", "transport":"sgp", "method":"tools/call", "route":null,
                "tool":"write_file", "repo":"monorepo", "duration_ms":1000,
                "status":200, "rpc_error_code":null, "rest_error_code":null,
                "tool_error":false, "slow":true
            }))
        );
    }

    #[test]
    fn errors_are_logged_even_when_slow_logging_is_disabled() {
        let mut log = RequestLog {
            transport: "sgp",
            method: "tools/call",
            tool: None,
            repo: Some("invalid\nrepo"),
            status: StatusCode::OK,
            error: Some(-32603),
            rest_error: None,
            tool_error: false,
        };
        let line = log.line(Duration::ZERO, Duration::ZERO, None).unwrap();
        assert_eq!(line["repo"], json!(null));
        assert_eq!(line["rpc_error_code"], -32603);
        assert_eq!(line["slow"], false);
        log.error = None;
        log.tool_error = true;
        assert_eq!(
            log.line(Duration::ZERO, Duration::ZERO, None).unwrap()["tool_error"],
            true
        );
        log.tool_error = false;
        log.transport = "http";
        let route = "/v1/repos/{repo}/sgp";
        for status in [StatusCode::FORBIDDEN, StatusCode::SERVICE_UNAVAILABLE] {
            log.status = status;
            let line = log
                .line(Duration::ZERO, Duration::ZERO, Some(route))
                .unwrap();
            assert_eq!(line["status"], status.as_u16());
            assert_eq!(line["route"], route);
        }
    }

    #[test]
    fn wait_lines_identify_contended_resources() {
        let threshold = Duration::from_secs(1);
        assert!(
            wait_line(
                "r",
                "repo_runtime_lock",
                Duration::from_millis(999),
                threshold
            )
            .is_none()
        );
        assert!(wait_line("r", "repo_runtime_lock", threshold, Duration::ZERO).is_none());
        assert_eq!(
            wait_line("r", "compiler_worker", threshold, threshold),
            Some(json!({
                "event":"request_wait", "repo":"r", "resource":"compiler_worker", "wait_ms":1000
            }))
        );
    }
}
