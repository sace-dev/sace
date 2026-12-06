//! Optional L2 shared remote HTTP test cache (`SACE_CACHE_URL`).
//!
//! Provides a dependency-free, fail-open HTTP/1.1 client over [`std::net::TcpStream`]
//! with strict safety and soundness invariants:
//!
//! - **No cached failures (`NoCachedFailure`):** both [`RemoteTestCacheClient::get`] and
//!   [`RemoteTestCacheClient::put`] enforce [`sace_engine::check_cacheable_test_result`] so
//!   poisoned or failing (`exit_code != 0`) entries are never served or uploaded.
//! - **Untrusted fork trust boundary:** when `read_only` is `true` (the default when
//!   `SACE_CACHE_READONLY` is truthy or `SACE_CACHE_TOKEN` is absent), `put` returns `false`
//!   immediately without opening any socket or issuing any network I/O.
//! - **Fail-open availability:** timeouts, unreachable servers, non-2xx responses, malformed
//!   JSON, and oversized payloads never block local test execution.
//! - **Protocol hardening:** cache keys must match `[0-9a-fA-F_-]{1,128}`, URLs and bearer
//!   tokens reject ASCII control characters and CRLF injection, and response headers/bodies
//!   are strictly bounded.

use super::wall_clock_now;
use sace_engine::{CachedTestResult, check_cacheable_test_result};
use std::fmt;
use std::io::{self, Cursor, Read, Write};
use std::net::{IpAddr, Ipv6Addr, SocketAddr, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

#[cfg(test)]
mod tests;

/// Default per-operation socket timeout in milliseconds.
pub const DEFAULT_REMOTE_CACHE_TIMEOUT_MS: u64 = 2_000;

/// Minimum allowed per-operation socket timeout in milliseconds.
pub const MIN_REMOTE_CACHE_TIMEOUT_MS: u64 = 100;

/// Maximum allowed per-operation socket timeout in milliseconds.
pub const MAX_REMOTE_CACHE_TIMEOUT_MS: u64 = 30_000;

/// Hard upper bound on a single remote cache response or upload payload (2 MiB).
pub const MAX_REMOTE_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

const MAX_REMOTE_HEADER_BYTES: usize = 16 * 1024;
const MAX_CHUNK_LINE_BYTES: usize = 128;
const MAX_CACHE_KEY_LEN: usize = 128;

/// Validate that a remote cache key matches `[0-9a-fA-F_-]{1,128}`.
///
/// Rejecting slashes, dots, whitespace, percent-encoding, and control characters
/// prevents both path traversal and HTTP request-line / CRLF injection.
pub fn is_valid_cache_key(cache_key: &str) -> bool {
    !cache_key.is_empty()
        && cache_key.len() <= MAX_CACHE_KEY_LEN
        && cache_key
            .bytes()
            .all(|b| b.is_ascii_hexdigit() || b == b'_' || b == b'-')
}

/// Configuration for the optional L2 shared remote HTTP test cache.
#[derive(Clone, PartialEq, Eq)]
pub struct RemoteTestCacheConfig {
    /// Base HTTP URL (for example `http://127.0.0.1:8080/cache`).
    pub base_url: String,
    /// Optional bearer token sent in `Authorization: Bearer <token>`.
    pub bearer_token: Option<String>,
    /// When `true`, `put` never opens a socket or sends any HTTP request.
    /// Defaults to `true` when `SACE_CACHE_READONLY` is truthy or `bearer_token` is `None`.
    pub read_only: bool,
    /// Socket connect/read/write timeout in milliseconds (default `2_000`, clamped `100..=30_000`).
    pub timeout_ms: u64,
}

impl fmt::Debug for RemoteTestCacheConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteTestCacheConfig")
            .field("base_url", &self.base_url)
            .field(
                "bearer_token",
                &self.bearer_token.as_ref().map(|_| "<redacted>"),
            )
            .field("read_only", &self.read_only)
            .field("timeout_ms", &self.timeout_ms)
            .finish()
    }
}

impl RemoteTestCacheConfig {
    /// Build a remote cache configuration from process environment variables:
    ///
    /// - `SACE_CACHE_URL`: required; returns `None` if unset or blank.
    /// - `SACE_CACHE_TOKEN`: optional bearer token.
    /// - `SACE_CACHE_READONLY`: truthy (`1`, `true`, `yes`, `on`) forces read-only mode.
    ///   Read-only also defaults to `true` whenever `SACE_CACHE_TOKEN` is absent.
    /// - `SACE_CACHE_TIMEOUT_MS`: optional timeout in ms (default `2_000`, clamped `100..=30_000`).
    // @sace-calls from_env_with
    pub fn from_env() -> Option<Self> {
        Self::from_env_with(|key| std::env::var(key).ok())
    }

    fn from_env_with<F>(lookup: F) -> Option<Self>
    where
        F: Fn(&str) -> Option<String>,
    {
        let base_url = lookup("SACE_CACHE_URL")
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())?;

        let bearer_token = lookup("SACE_CACHE_TOKEN")
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty());

        let readonly_flag = lookup("SACE_CACHE_READONLY").is_some_and(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        });
        let read_only = readonly_flag || bearer_token.is_none();

        let timeout_ms = lookup("SACE_CACHE_TIMEOUT_MS")
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(DEFAULT_REMOTE_CACHE_TIMEOUT_MS)
            .clamp(MIN_REMOTE_CACHE_TIMEOUT_MS, MAX_REMOTE_CACHE_TIMEOUT_MS);

        Some(Self {
            base_url,
            bearer_token,
            read_only,
            timeout_ms,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedEndpoint {
    connect_host: String,
    port: u16,
    host_header: String,
    base_path: String,
}

impl ParsedEndpoint {
    fn parse(base_url: &str) -> Result<Self, String> {
        if base_url.is_empty() {
            return Err("remote cache base_url must not be empty".to_owned());
        }
        if base_url.bytes().any(|b| {
            !b.is_ascii() || b < 0x20 || b == 0x7f || matches!(b, b' ' | b'\t' | b'?' | b'#' | b'@')
        }) {
            return Err(
                "remote cache base_url contains forbidden control, whitespace, or URI characters"
                    .to_owned(),
            );
        }

        let Some(rest) = base_url.strip_prefix("http://") else {
            return Err("remote cache base_url must use the http:// scheme".to_owned());
        };

        let (authority, raw_path) = match rest.find('/') {
            Some(idx) => (&rest[..idx], &rest[idx..]),
            None => (rest, ""),
        };
        let (connect_host, port, host_header_host) = parse_authority(authority)?;
        let host_header = if port == 80 {
            host_header_host
        } else {
            format!("{host_header_host}:{port}")
        };

        let base_path = raw_path.trim_end_matches('/').to_owned();
        if !base_path.is_empty() {
            if !base_path
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~'))
            {
                return Err("remote cache base_url path contains invalid characters".to_owned());
            }
            if base_path.split('/').any(|seg| seg == "." || seg == "..") {
                return Err("remote cache base_url path must not contain dot segments".to_owned());
            }
        }

        Ok(Self {
            connect_host,
            port,
            host_header,
            base_path,
        })
    }

    fn request_path(&self, cache_key: &str) -> String {
        format!("{}/{cache_key}", self.base_path)
    }
}

fn parse_authority(authority: &str) -> Result<(String, u16, String), String> {
    if authority.is_empty() {
        return Err("remote cache base_url is missing host".to_owned());
    }
    if let Some(after_open) = authority.strip_prefix('[') {
        let Some(close_idx) = after_open.find(']') else {
            return Err("remote cache base_url has unclosed IPv6 bracket".to_owned());
        };
        let ipv6_str = &after_open[..close_idx];
        if ipv6_str.parse::<Ipv6Addr>().is_err() {
            return Err("remote cache base_url has invalid IPv6 address".to_owned());
        }
        let remainder = &after_open[close_idx + 1..];
        let port = if remainder.is_empty() {
            80
        } else if let Some(port_str) = remainder.strip_prefix(':') {
            parse_nonzero_port(port_str)?
        } else {
            return Err("remote cache base_url has invalid port suffix".to_owned());
        };
        return Ok((ipv6_str.to_owned(), port, format!("[{ipv6_str}]")));
    }

    let (host, port) = match authority.split_once(':') {
        Some((h, port_str)) => {
            if port_str.contains(':') {
                return Err("remote cache base_url IPv6 literals must be bracketed".to_owned());
            }
            (h, parse_nonzero_port(port_str)?)
        }
        None => (authority, 80),
    };
    if host.is_empty()
        || host.starts_with('.')
        || host.ends_with('.')
        || host.starts_with('-')
        || host.ends_with('-')
        || host.contains("..")
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
    {
        return Err("remote cache base_url has invalid host".to_owned());
    }
    Ok((host.to_owned(), port, host.to_owned()))
}

fn parse_nonzero_port(port_str: &str) -> Result<u16, String> {
    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err("remote cache base_url has invalid port".to_owned());
    }
    let port = port_str
        .parse::<u16>()
        .map_err(|_| "remote cache base_url port out of range".to_owned())?;
    if port == 0 {
        return Err("remote cache base_url port must be non-zero".to_owned());
    }
    Ok(port)
}

fn validate_bearer_token(token: &str) -> Result<(), String> {
    if token.is_empty() {
        return Err("remote cache bearer_token must not be empty".to_owned());
    }
    if token
        .bytes()
        .any(|b| !b.is_ascii() || b <= 0x20 || b == 0x7f)
    {
        return Err(
            "remote cache bearer_token contains forbidden whitespace or control characters"
                .to_owned(),
        );
    }
    Ok(())
}

#[derive(Debug)]
struct ParsedHeaders {
    status: u16,
    content_length: Option<usize>,
    is_chunked: bool,
}

/// Fail-open HTTP/1.1 client for the optional L2 shared remote test cache.
#[derive(Clone)]
pub struct RemoteTestCacheClient {
    config: RemoteTestCacheConfig,
    endpoint: ParsedEndpoint,
}

impl fmt::Debug for RemoteTestCacheClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteTestCacheClient")
            .field("config", &self.config)
            .field("endpoint", &self.endpoint)
            .finish()
    }
}

impl RemoteTestCacheClient {
    /// Construct and validate a remote HTTP test cache client.
    // @sace-calls parse
    // @sace-calls parse_authority
    // @sace-calls parse_nonzero_port
    // @sace-calls validate_bearer_token
    pub fn new(mut config: RemoteTestCacheConfig) -> Result<Self, String> {
        let endpoint = ParsedEndpoint::parse(&config.base_url)?;
        if let Some(ref token) = config.bearer_token {
            validate_bearer_token(token)?;
        }
        config.timeout_ms = config
            .timeout_ms
            .clamp(MIN_REMOTE_CACHE_TIMEOUT_MS, MAX_REMOTE_CACHE_TIMEOUT_MS);
        Ok(Self { config, endpoint })
    }

    /// Return the normalized client configuration.
    pub fn config(&self) -> &RemoteTestCacheConfig {
        &self.config
    }

    /// Return `true` when remote writes (`put`) are disabled.
    pub fn is_read_only(&self) -> bool {
        self.config.read_only
    }

    /// Fetch a cached passing test result from the remote HTTP cache.
    ///
    /// Fails open to `None` on any validation, network, timeout, HTTP status, size-cap,
    /// JSON, or soundness (`exit_code != 0`) error.
    // @sace-calls get_inner
    // @sace-calls operation_deadline
    // @sace-calls connect_stream
    // @sace-calls remaining_timeout
    // @sace-calls write_all_bounded
    // @sace-calls flush_bounded
    // @sace-calls request_path
    // @sace-calls read_headers
    // @sace-calls parse_headers
    // @sace-calls read_body
    // @sace-calls read_chunked_body
    // @sace-calls read_bounded_line
    pub fn get(&self, cache_key: &str) -> Option<CachedTestResult> {
        if !is_valid_cache_key(cache_key) {
            return None;
        }
        self.get_inner(cache_key).ok().flatten()
    }

    /// Upload a passing test result to the remote HTTP cache.
    ///
    /// - If `read_only` is `true`, returns `false` immediately without opening any socket.
    /// - Rejects invalid keys and any entry with `exit_code != 0` without sending.
    /// - Fails open to `false` on any network, timeout, or non-2xx HTTP error.
    // @sace-calls put_inner
    // @sace-calls operation_deadline
    // @sace-calls connect_stream
    // @sace-calls remaining_timeout
    // @sace-calls write_all_bounded
    // @sace-calls flush_bounded
    // @sace-calls request_path
    // @sace-calls read_headers
    // @sace-calls parse_headers
    pub fn put(&self, cache_key: &str, entry: &CachedTestResult) -> bool {
        if self.config.read_only {
            return false;
        }
        if !is_valid_cache_key(cache_key) {
            return false;
        }
        if check_cacheable_test_result(entry).is_err() {
            return false;
        }
        self.put_inner(cache_key, entry).unwrap_or(false)
    }

    fn operation_deadline(&self) -> Result<Instant, String> {
        wall_clock_now()
            .checked_add(Duration::from_millis(self.config.timeout_ms))
            .ok_or_else(|| "remote cache deadline overflow".to_owned())
    }

    fn get_inner(&self, cache_key: &str) -> Result<Option<CachedTestResult>, String> {
        let deadline = self.operation_deadline()?;
        let mut stream = self.connect_stream(deadline)?;
        let path = self.endpoint.request_path(cache_key);
        let mut request = format!(
            "GET {path} HTTP/1.1\r\nHost: {}\r\nAccept: application/json\r\nConnection: close\r\n",
            self.endpoint.host_header
        );
        if let Some(ref token) = self.config.bearer_token {
            request.push_str("Authorization: Bearer ");
            request.push_str(token);
            request.push_str("\r\n");
        }
        request.push_str("\r\n");

        stream.write_all_bounded(request.as_bytes())?;
        stream.flush_bounded()?;

        let (header_bytes, initial_body) = read_headers(&mut stream)?;
        let headers = parse_headers(&header_bytes)?;
        if headers.status != 200 {
            return Ok(None);
        }

        let body = read_body(&headers, initial_body, stream)?;
        let entry: CachedTestResult =
            serde_json::from_slice(&body).map_err(|e| format!("invalid cache JSON: {e}"))?;
        if check_cacheable_test_result(&entry).is_err() {
            return Ok(None);
        }
        Ok(Some(entry))
    }

    fn put_inner(&self, cache_key: &str, entry: &CachedTestResult) -> Result<bool, String> {
        let payload =
            serde_json::to_vec(entry).map_err(|e| format!("failed serializing entry: {e}"))?;
        if payload.len() > MAX_REMOTE_RESPONSE_BYTES {
            return Err("serialized cache entry exceeds maximum remote payload size".to_owned());
        }

        let deadline = self.operation_deadline()?;
        let mut stream = self.connect_stream(deadline)?;
        let path = self.endpoint.request_path(cache_key);
        let mut request = format!(
            "PUT {path} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
            self.endpoint.host_header,
            payload.len()
        );
        if let Some(ref token) = self.config.bearer_token {
            request.push_str("Authorization: Bearer ");
            request.push_str(token);
            request.push_str("\r\n");
        }
        request.push_str("\r\n");

        stream.write_all_bounded(request.as_bytes())?;
        stream.write_all_bounded(&payload)?;
        stream.flush_bounded()?;

        let (header_bytes, _initial_body) = read_headers(&mut stream)?;
        let headers = parse_headers(&header_bytes)?;
        Ok((200..300).contains(&headers.status))
    }

    fn connect_stream(&self, deadline: Instant) -> Result<DeadlineStream, String> {
        let addrs: Vec<SocketAddr> = if let Ok(ip) = self.endpoint.connect_host.parse::<IpAddr>() {
            vec![SocketAddr::new(ip, self.endpoint.port)]
        } else {
            (self.endpoint.connect_host.as_str(), self.endpoint.port)
                .to_socket_addrs()
                .map_err(|e| format!("failed resolving remote cache host: {e}"))?
                .collect()
        };

        let mut last_err: Option<io::Error> = None;
        for addr in addrs {
            let remaining = remaining_timeout(deadline)?;
            match TcpStream::connect_timeout(&addr, remaining) {
                Ok(stream) => {
                    let remaining = remaining_timeout(deadline)?;
                    stream
                        .set_read_timeout(Some(remaining))
                        .map_err(|e| format!("failed setting read timeout: {e}"))?;
                    stream
                        .set_write_timeout(Some(remaining))
                        .map_err(|e| format!("failed setting write timeout: {e}"))?;
                    let _ = stream.set_nodelay(true);
                    return Ok(DeadlineStream { stream, deadline });
                }
                Err(err) => {
                    last_err = Some(err);
                }
            }
        }

        Err(match last_err {
            Some(err) => format!("failed connecting to remote cache: {err}"),
            None => "no socket addresses resolved for remote cache".to_owned(),
        })
    }
}

fn remaining_timeout(deadline: Instant) -> Result<Duration, String> {
    let remaining = deadline.saturating_duration_since(wall_clock_now());
    if remaining.is_zero() {
        return Err("remote cache operation timed out".to_owned());
    }
    Ok(remaining)
}

struct DeadlineStream {
    stream: TcpStream,
    deadline: Instant,
}

impl DeadlineStream {
    fn write_all_bounded(&mut self, mut buf: &[u8]) -> Result<(), String> {
        while !buf.is_empty() {
            let remaining = remaining_timeout(self.deadline)?;
            self.stream
                .set_write_timeout(Some(remaining))
                .map_err(|e| format!("failed setting write timeout: {e}"))?;
            match self.stream.write(buf) {
                Ok(0) => return Err("failed writing HTTP request: write zero".to_owned()),
                Ok(n) => buf = &buf[n..],
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) => return Err(format!("failed writing HTTP request: {err}")),
            }
        }
        Ok(())
    }

    fn flush_bounded(&mut self) -> Result<(), String> {
        let remaining = remaining_timeout(self.deadline)?;
        self.stream
            .set_write_timeout(Some(remaining))
            .map_err(|e| format!("failed setting write timeout: {e}"))?;
        self.stream
            .flush()
            .map_err(|e| format!("failed flushing HTTP request: {e}"))
    }
}

impl Read for DeadlineStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let remaining = self.deadline.saturating_duration_since(wall_clock_now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "remote cache operation timed out",
            ));
        }
        self.stream.set_read_timeout(Some(remaining))?;
        self.stream.read(buf)
    }
}

fn read_headers<R: Read>(stream: &mut R) -> Result<(Vec<u8>, Vec<u8>), String> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 4096];

    loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let initial_body = buf[pos + 4..].to_vec();
            buf.truncate(pos);
            return Ok((buf, initial_body));
        }
        if buf.len() >= MAX_REMOTE_HEADER_BYTES {
            return Err("HTTP response headers exceed maximum size".to_owned());
        }
        let max_to_read = (MAX_REMOTE_HEADER_BYTES - buf.len()).min(chunk.len());
        let read_n = match stream.read(&mut chunk[..max_to_read]) {
            Ok(n) => n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(format!("failed reading HTTP headers: {err}")),
        };
        if read_n == 0 {
            return Err("unexpected EOF while reading HTTP response headers".to_owned());
        }
        buf.extend_from_slice(&chunk[..read_n]);
    }
}

fn parse_headers(header_bytes: &[u8]) -> Result<ParsedHeaders, String> {
    let text = std::str::from_utf8(header_bytes)
        .map_err(|_| "HTTP response headers are not valid UTF-8".to_owned())?;
    let mut lines = text.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| "missing HTTP status line".to_owned())?;

    let after_version = status_line
        .strip_prefix("HTTP/1.1 ")
        .or_else(|| status_line.strip_prefix("HTTP/1.0 "))
        .ok_or_else(|| "unsupported HTTP response version".to_owned())?;
    if after_version.len() < 3 {
        return Err("malformed HTTP status code".to_owned());
    }
    let code_str = &after_version[..3];
    let trailing_ok = after_version.len() == 3 || after_version.as_bytes()[3] == b' ';
    if !trailing_ok || !code_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err("malformed HTTP status code".to_owned());
    }
    let status = code_str
        .parse::<u16>()
        .map_err(|_| "invalid HTTP status code".to_owned())?;

    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;

    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err("malformed HTTP response header line".to_owned());
        };
        let name_trimmed = name.trim();
        let value_trimmed = value.trim();

        if name_trimmed.eq_ignore_ascii_case("content-length") {
            let parsed = value_trimmed
                .parse::<usize>()
                .map_err(|_| "invalid Content-Length header".to_owned())?;
            if parsed > MAX_REMOTE_RESPONSE_BYTES {
                return Err("HTTP response Content-Length exceeds maximum cap".to_owned());
            }
            if let Some(prev) = content_length
                && prev != parsed
            {
                return Err("conflicting Content-Length headers".to_owned());
            }
            content_length = Some(parsed);
        } else if name_trimmed.eq_ignore_ascii_case("transfer-encoding")
            && value_trimmed
                .split(',')
                .any(|part| part.trim().eq_ignore_ascii_case("chunked"))
        {
            is_chunked = true;
        }
    }

    if is_chunked && content_length.is_some() {
        return Err("ambiguous response with both Transfer-Encoding and Content-Length".to_owned());
    }

    Ok(ParsedHeaders {
        status,
        content_length,
        is_chunked,
    })
}

fn read_body<R: Read>(
    headers: &ParsedHeaders,
    initial_body: Vec<u8>,
    stream: R,
) -> Result<Vec<u8>, String> {
    let mut reader = Cursor::new(initial_body).chain(stream);

    if headers.is_chunked {
        return read_chunked_body(&mut reader);
    }

    if let Some(expected_len) = headers.content_length {
        let limit =
            u64::try_from(expected_len).map_err(|_| "content length overflow".to_owned())?;
        let mut body = Vec::with_capacity(expected_len.min(8 * 1024));
        reader
            .take(limit)
            .read_to_end(&mut body)
            .map_err(|e| format!("failed reading HTTP body: {e}"))?;
        if body.len() != expected_len {
            return Err("truncated HTTP response body".to_owned());
        }
        return Ok(body);
    }

    let cap_plus_one = u64::try_from(MAX_REMOTE_RESPONSE_BYTES)
        .ok()
        .and_then(|v| v.checked_add(1))
        .ok_or_else(|| "response byte cap overflow".to_owned())?;
    let mut body = Vec::new();
    reader
        .take(cap_plus_one)
        .read_to_end(&mut body)
        .map_err(|e| format!("failed reading HTTP body: {e}"))?;
    if body.len() > MAX_REMOTE_RESPONSE_BYTES {
        return Err("HTTP response body exceeds maximum cap".to_owned());
    }
    Ok(body)
}

fn read_chunked_body<R: Read>(reader: &mut R) -> Result<Vec<u8>, String> {
    let mut body = Vec::new();
    loop {
        let line = read_bounded_line(reader, MAX_CHUNK_LINE_BYTES)?;
        let size_part = line.split(';').next().unwrap_or("").trim();
        if size_part.is_empty() || !size_part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("invalid HTTP chunk size".to_owned());
        }
        let chunk_size = usize::from_str_radix(size_part, 16)
            .map_err(|_| "HTTP chunk size overflow".to_owned())?;
        if chunk_size == 0 {
            return Ok(body);
        }
        let new_len = body
            .len()
            .checked_add(chunk_size)
            .ok_or_else(|| "chunked response length overflow".to_owned())?;
        if new_len > MAX_REMOTE_RESPONSE_BYTES {
            return Err("chunked HTTP response exceeds maximum cap".to_owned());
        }
        let chunk_u64 = u64::try_from(chunk_size).map_err(|_| "chunk size overflow".to_owned())?;
        reader
            .take(chunk_u64)
            .read_to_end(&mut body)
            .map_err(|e| format!("failed reading HTTP chunk payload: {e}"))?;
        if body.len() != new_len {
            return Err("truncated HTTP chunk payload".to_owned());
        }
        let mut crlf = [0u8; 2];
        reader
            .read_exact(&mut crlf)
            .map_err(|e| format!("failed reading HTTP chunk trailer CRLF: {e}"))?;
        if crlf != *b"\r\n" {
            return Err("malformed HTTP chunk delimiter".to_owned());
        }
    }
}

fn read_bounded_line<R: Read>(reader: &mut R, max_bytes: usize) -> Result<String, String> {
    let mut bytes = Vec::with_capacity(32);
    let mut byte = [0u8; 1];
    while bytes.len() < max_bytes {
        match reader.read(&mut byte) {
            Ok(0) => return Err("unexpected EOF reading chunked line".to_owned()),
            Ok(_) => {
                bytes.push(byte[0]);
                if byte[0] == b'\n' {
                    let s = std::str::from_utf8(&bytes)
                        .map_err(|_| "chunk line is not valid UTF-8".to_owned())?;
                    let stripped = s
                        .strip_suffix("\r\n")
                        .ok_or_else(|| "chunk line missing CRLF".to_owned())?;
                    return Ok(stripped.to_owned());
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(format!("failed reading chunk line: {err}")),
        }
    }
    Err("HTTP chunk header line exceeds cap".to_owned())
}
