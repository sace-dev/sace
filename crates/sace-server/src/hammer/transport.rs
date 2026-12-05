use bytes::Bytes;
use http_body_util::Full;
use hyper::client::conn::http1::SendRequest;
use rustls::pki_types::ServerName;
use serde_json::Value;
use std::fmt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

use super::config::{
    BUSY_ATTEMPTS, HammerConfig, MAX_RETRY_AFTER, RATE_LIMIT_ATTEMPTS, TRANSPORT_ATTEMPTS,
};

/// MCP session header (`Mcp-Session-Id`).
pub(super) const SESSION_HEADER: &str = "mcp-session-id";

/// Exactly-once header honored by `tools/call`.
pub(super) const IDEMPOTENCY_HEADER: &str = "idempotency-key";

/// MCP protocol version sent on `initialize`.
pub(super) const PROTOCOL_VERSION: &str = "2025-03-26";

/// The MCP endpoint a hammer run talks to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Endpoint {
    pub(super) tls: bool,
    pub(super) host: String,
    pub(super) port: u16,
    /// `host[:port]` as sent in `Host`.
    pub(super) authority: String,
    /// `/v1/repos/{repo}/mcp` (plus any base path of the URL) and its query: the URL's own, else
    /// `profile=full`, since the hammer drives canonical tools that a default (`sgp`-profile)
    /// server refuses.
    pub(super) mcp_path: String,
    /// `/metrics` (plus any base path of the URL).
    pub(super) metrics_path: String,
}

impl Endpoint {
    /// Parse a server base URL; the repo's MCP path is appended unless the URL already ends in
    /// `/mcp`, and `?profile=full` unless the URL carries a query string.
    pub(super) fn parse(base_url: &str, repo: &str) -> Result<Self, String> {
        let trimmed = base_url.trim();
        let (tls, rest) = if let Some(rest) = trimmed.strip_prefix("https://") {
            (true, rest)
        } else if let Some(rest) = trimmed.strip_prefix("http://") {
            (false, rest)
        } else {
            return Err(format!(
                "--url `{base_url}` must start with http:// or https://"
            ));
        };
        let (rest, query) = rest.split_once('?').unwrap_or((rest, ""));
        let query = if query.is_empty() {
            "profile=full"
        } else {
            query
        };
        let (authority, path) = match rest.find('/') {
            Some(at) => rest.split_at(at),
            None => (rest, ""),
        };
        if authority.is_empty() {
            return Err(format!("--url `{base_url}` has no host"));
        }
        let (host, port) = split_host_port(authority, if tls { 443 } else { 80 })?;
        let path = path.trim_end_matches('/');
        let mcp_path = if path.ends_with("/mcp") {
            path.to_string()
        } else {
            format!("{path}/v1/repos/{repo}/mcp")
        };
        let base = mcp_path
            .find("/v1/repos/")
            .and_then(|at| mcp_path.get(..at))
            .unwrap_or_default();
        let metrics_path = format!("{base}/metrics");
        let mcp_path = format!("{mcp_path}?{query}");
        Ok(Self {
            tls,
            host,
            port,
            authority: authority.to_string(),
            mcp_path,
            metrics_path,
        })
    }
}

/// Split `host[:port]` (IPv6 hosts in brackets) into host and port.
pub(super) fn split_host_port(authority: &str, default_port: u16) -> Result<(String, u16), String> {
    let bad_port = || format!("invalid port in `{authority}`");
    if let Some(bracketed) = authority.strip_prefix('[') {
        let (host, tail) = bracketed
            .split_once(']')
            .ok_or_else(|| format!("unterminated IPv6 host in `{authority}`"))?;
        let port = match tail.strip_prefix(':') {
            Some(port) => port.parse().map_err(|_| bad_port())?,
            None if tail.is_empty() => default_port,
            None => return Err(bad_port()),
        };
        return Ok((host.to_string(), port));
    }
    match authority.rsplit_once(':') {
        Some((host, port)) => Ok((host.to_string(), port.parse().map_err(|_| bad_port())?)),
        None => Ok((authority.to_string(), default_port)),
    }
}

/// rustls client configuration trusting exactly the certificates of `ca_pem` (this build ships
/// no public root store, so `https://` endpoints need the bundle).
pub(super) fn tls_client_config(
    ca_pem: Option<&Path>,
) -> Result<Arc<rustls::ClientConfig>, String> {
    let path = ca_pem.ok_or_else(|| {
        "https:// endpoints need --ca <pem> (no public root store is bundled)".to_string()
    })?;
    crate::http_client::tls_config_with_ca_pem(path, false)
}

/// Connection factory shared by every virtual agent.
pub(super) struct Transport {
    pub(super) endpoint: Endpoint,
    pub(super) tls: Option<TlsConnector>,
    pub(super) timeout: Duration,
}

impl Transport {
    pub(super) fn new(cfg: &HammerConfig) -> Result<Self, String> {
        let endpoint = Endpoint::parse(&cfg.url, &cfg.repo)?;
        let tls = if endpoint.tls {
            Some(TlsConnector::from(tls_client_config(
                cfg.ca_pem.as_deref(),
            )?))
        } else {
            None
        };
        Ok(Self {
            endpoint,
            tls,
            timeout: cfg.request_timeout,
        })
    }

    /// Open one HTTP/1.1 connection (TLS when the endpoint is `https://`).
    pub(super) async fn connect(&self) -> Result<SendRequest<Full<Bytes>>, HammerError> {
        let endpoint = &self.endpoint;
        let tcp = TcpStream::connect((endpoint.host.as_str(), endpoint.port))
            .await
            .map_err(|e| HammerError::Transport(format!("connect {}: {e}", endpoint.authority)))?;
        // Latency matters more than packet count for small JSON-RPC requests.
        tcp.set_nodelay(true)
            .map_err(|e| HammerError::Transport(format!("set_nodelay: {e}")))?;
        match &self.tls {
            Some(connector) => {
                let name = ServerName::try_from(endpoint.host.clone())
                    .map_err(|e| HammerError::Transport(format!("TLS server name: {e}")))?;
                let stream = connector
                    .connect(name, tcp)
                    .await
                    .map_err(|e| HammerError::Transport(format!("TLS handshake: {e}")))?;
                handshake(stream).await
            }
            None => handshake(tcp).await,
        }
    }
}

/// HTTP/1.1 client handshake over `io`; the connection task runs until the sender is dropped.
pub(super) async fn handshake<T>(stream: T) -> Result<SendRequest<Full<Bytes>>, HammerError>
where
    T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    crate::http_client::handshake_http1(stream)
        .await
        .map_err(|e| HammerError::Transport(error_chain(&e)))
}

/// Why one MCP request failed.
#[derive(Debug, Clone)]
pub(super) enum HammerError {
    /// Connect, handshake or mid-request failure (the server is down or restarting).
    Transport(String),
    /// No answer within `--timeout-secs`.
    Timeout,
    /// The server no longer knows the session (`404`): re-`initialize`.
    SessionLost,
    /// A non-success HTTP answer.
    Http {
        status: u16,
        retry_after: Option<Duration>,
        body: String,
    },
    /// A malformed reply, a JSON-RPC error or a refused setup step.
    Protocol(String),
}

impl fmt::Display for HammerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transport(e) => write!(f, "transport: {e}"),
            Self::Timeout => f.write_str("request timed out"),
            Self::SessionLost => f.write_str("MCP session lost (404)"),
            Self::Http { status, body, .. } => write!(f, "http {status}: {body}"),
            Self::Protocol(e) => write!(f, "protocol: {e}"),
        }
    }
}

/// How long to wait before retrying after `error` on attempt `attempt` (1-based), or `None`
/// when the error is final.
pub(super) fn retry_delay(error: &HammerError, attempt: u32) -> Option<Duration> {
    match error {
        HammerError::Transport(_) | HammerError::Timeout => {
            (attempt < TRANSPORT_ATTEMPTS).then(|| backoff(attempt))
        }
        HammerError::SessionLost => (attempt < TRANSPORT_ATTEMPTS).then_some(Duration::ZERO),
        HammerError::Http {
            status: 429 | 503,
            retry_after,
            ..
        } => (attempt < RATE_LIMIT_ATTEMPTS).then(|| {
            retry_after
                .unwrap_or_else(|| backoff(attempt))
                .min(MAX_RETRY_AFTER)
        }),
        HammerError::Http { status: 409, .. } => {
            (attempt < BUSY_ATTEMPTS).then(|| backoff(attempt))
        }
        HammerError::Http { .. } | HammerError::Protocol(_) => None,
    }
}

/// Exponential backoff: 50 ms doubling per attempt, capped at 3 s.
pub(super) fn backoff(attempt: u32) -> Duration {
    Duration::from_millis(50u64.saturating_mul(1u64 << attempt.min(6))).min(Duration::from_secs(3))
}

/// `error` and every `source()` below it, joined with `: ` (so `Broken pipe` is visible).
pub(super) fn error_chain(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(inner) = source {
        text.push_str(": ");
        text.push_str(&inner.to_string());
        source = inner.source();
    }
    text
}

/// Whether an error payload reports a broken adapter pipe.
pub(super) fn contains_broken_pipe(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("broken pipe") || lower.contains("adapter write error")
}

/// At most `max_chars` characters of `text` (an ellipsis marks the cut).
pub(super) fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut cut: String = text.chars().take(max_chars).collect();
    cut.push_str("...");
    cut
}

/// A short rendering of a JSON value for messages.
pub(super) fn short(value: &Value) -> String {
    truncate(&value.to_string(), 400)
}
