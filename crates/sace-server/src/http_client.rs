//! Minimal HTTP/1.1 + rustls client for SACE CLI, `sgp`, `doctor`, `git`, and delta sync.
//!
//! Every request carries `Authorization: Bearer <token>`. Transport errors and HTTP `429`/`502`/
//! `503` are retried with bounded exponential backoff (honoring `Retry-After`) up to
//! [`HttpClientConfig::max_retries`] times; a keyed `POST` with `Idempotency-Key` also retries
//! `409` while the server finishes the in-flight execution.
//!
//! Hosted SGP pipelines use a direct HTTP POST.

use crate::delta::{self, DeltaBundle};
use bytes::Bytes;
use http::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HOST, RETRY_AFTER};
use http::{HeaderMap, HeaderValue, Method, Request, StatusCode, Uri};
use http_body_util::{BodyExt, Full, Limited};
use hyper_util::rt::TokioIo;
use rustls::pki_types::ServerName;
use serde_json::Value;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

/// Header carrying the logical SGP session key (`X-Sace-Session`).
pub const SGP_SESSION_HEADER: &str = "X-Sace-Session";

/// Header carrying the optional display client name (`X-Sace-Client`).
pub const SGP_CLIENT_HEADER: &str = "X-Sace-Client";

/// Response header carrying the server version (`X-Sace-Server-Version`).
pub const SGP_SERVER_VERSION_HEADER: &str = "X-Sace-Server-Version";

/// Response header carrying the authenticated caller role (`read`, `commit`, or `admin`).
pub const SGP_ROLE_HEADER: &str = "X-Sace-Role";

/// Header carrying the idempotency key for exactly-once SGP calls.
pub const IDEMPOTENCY_KEY_HEADER: &str = "Idempotency-Key";

const BACKOFF_BASE_MS: u64 = 25;
const BACKOFF_MAX_MS: u64 = 2_000;
const RETRY_AFTER_MAX_SECS: u64 = 10;
const MAX_RESPONSE_BYTES: usize = 64 * 1024 * 1024;

/// Configuration for [`HttpClient`].
#[derive(Clone)]
pub struct HttpClientConfig {
    /// Server origin or SGP endpoint, e.g. `https://host:8443/v1/repos/demo/sgp`.
    pub endpoint_url: String,
    /// Sent as `Authorization: Bearer <token>` on every request.
    pub bearer_token: String,
    /// PEM bundle of trusted CA certificates; required for `https://` endpoints.
    pub ca_pem: Option<PathBuf>,
    /// Retries after the first attempt for transport errors and HTTP 429/502/503.
    pub max_retries: u32,
}

impl fmt::Debug for HttpClientConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpClientConfig")
            .field("endpoint_url", &self.endpoint_url)
            .field("bearer_token", &"<redacted>")
            .field("ca_pem", &self.ca_pem)
            .field("max_retries", &self.max_retries)
            .finish()
    }
}

/// Errors returned by [`HttpClient`].
#[derive(Debug, thiserror::Error)]
pub enum HttpClientError {
    #[error("invalid url `{url}`: {reason}")]
    InvalidUrl { url: String, reason: String },
    #[error("invalid client configuration: {0}")]
    Config(String),
    #[error("tls: {0}")]
    Tls(String),
    /// Connection, handshake or mid-request failure; retried up to `max_retries`.
    #[error("transport: {0}")]
    Transport(String),
    #[error("http {status} from {url}: {body}")]
    Status {
        status: u16,
        url: String,
        body: String,
    },
    #[error("invalid json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("i/o: {0}")]
    Io(#[from] std::io::Error),
    #[error("delta apply: {0}")]
    Delta(String),
}

impl HttpClientError {
    /// Whether this failure is transient and worth retrying on a fresh connection.
    #[must_use]
    pub fn is_transient(&self) -> bool {
        matches!(self, Self::Transport(_))
    }
}

/// A parsed `http://` / `https://` origin plus request target.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Endpoint {
    tls: bool,
    host: String,
    port: u16,
    authority: String,
    path_and_query: String,
}

impl Endpoint {
    fn parse(url: &str) -> Result<Self, HttpClientError> {
        let invalid = |reason: String| HttpClientError::InvalidUrl {
            url: url.to_string(),
            reason,
        };
        let uri: Uri = url
            .parse()
            .map_err(|e: http::uri::InvalidUri| invalid(e.to_string()))?;
        let tls = match uri.scheme_str() {
            Some("https") => true,
            Some("http") => false,
            _ => return Err(invalid("scheme must be http or https".to_string())),
        };
        let authority = uri
            .authority()
            .ok_or_else(|| invalid("missing host".to_string()))?;
        if authority.as_str().contains('@') {
            return Err(invalid("userinfo is not supported".to_string()));
        }
        let host = authority
            .host()
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_string();
        if host.is_empty() {
            return Err(invalid("missing host".to_string()));
        }
        let port = authority.port_u16().unwrap_or(if tls { 443 } else { 80 });
        let path_and_query = uri
            .path_and_query()
            .map_or_else(|| "/".to_string(), |p| p.as_str().to_string());
        Ok(Self {
            tls,
            host,
            port,
            authority: authority.as_str().to_string(),
            path_and_query,
        })
    }

    fn url(&self) -> String {
        let scheme = if self.tls { "https" } else { "http" };
        format!("{scheme}://{}{}", self.authority, self.path_and_query)
    }

    /// Resolve `target` (an origin-relative `/path` or same-origin absolute URL).
    ///
    /// Never sends the bearer token to a different origin.
    fn resolve(&self, target: &str) -> Result<Self, HttpClientError> {
        if target.starts_with('/') {
            let path: http::uri::PathAndQuery =
                target
                    .parse()
                    .map_err(|e: http::uri::InvalidUri| HttpClientError::InvalidUrl {
                        url: target.to_string(),
                        reason: e.to_string(),
                    })?;
            return Ok(Self {
                path_and_query: path.as_str().to_string(),
                ..self.clone()
            });
        }
        let resolved = Self::parse(target)?;
        if resolved.tls != self.tls || resolved.host != self.host || resolved.port != self.port {
            return Err(HttpClientError::InvalidUrl {
                url: target.to_string(),
                reason: format!(
                    "origin differs from the configured endpoint `{}`; refusing to send the bearer token there",
                    self.url()
                ),
            });
        }
        Ok(resolved)
    }
}

/// Negotiated TLS parameters for an HTTPS exchange (surfaced by `doctor --runtime`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NegotiatedTls {
    /// Human-readable TLS protocol version, e.g. `"TLSv1.3"`.
    pub protocol: &'static str,
    /// Negotiated key-exchange group name, e.g. `"X25519MLKEM768"`.
    pub kx_group: Option<String>,
}

impl NegotiatedTls {
    fn from_connection(conn: &rustls::ClientConnection) -> Self {
        let protocol = match conn.protocol_version() {
            Some(rustls::ProtocolVersion::TLSv1_3) => "TLSv1.3",
            Some(rustls::ProtocolVersion::TLSv1_2) => "TLSv1.2",
            _ => "TLS",
        };
        let kx_group = conn
            .negotiated_key_exchange_group()
            .map(|g| format!("{:?}", g.name()));
        Self { protocol, kx_group }
    }
}

impl fmt::Display for NegotiatedTls {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.kx_group {
            Some(group) => write!(f, "{} / {group}", self.protocol),
            None => f.write_str(self.protocol),
        }
    }
}

/// Raw buffered HTTP response.
#[derive(Debug)]
pub struct HttpResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Bytes,
    pub tls: Option<NegotiatedTls>,
}

/// Direct HTTP/1.1 + rustls client for SACE REST and `POST /v1/sgp` endpoints.
#[derive(Clone)]
pub struct HttpClient {
    endpoint: Endpoint,
    bearer_token: String,
    tls: Option<Arc<rustls::ClientConfig>>,
    max_retries: u32,
    client_host: Option<&'static str>,
    /// Bound on TCP connect plus the TLS handshake; `None` waits as long as the OS does.
    connect_timeout: Option<Duration>,
    /// Bound on sending the request and receiving the whole response; `None` never times out.
    io_timeout: Option<Duration>,
}

/// Prefix of the [`HttpClientError::Transport`] detail when the connect phase (TCP connect and
/// TLS handshake) exceeds the connect timeout: nothing was sent.
pub const CONNECT_TIMEOUT_DETAIL: &str = "connect timed out";

/// Prefix of the [`HttpClientError::Transport`] detail when no full response arrived within
/// the I/O timeout: the request may have reached the server.
pub const RESPONSE_TIMEOUT_DETAIL: &str = "response timed out";

/// This machine's sanitized short host name, resolved once per process.
fn client_host() -> Option<&'static str> {
    static HOST: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    HOST.get_or_init(crate::git_clone::local_hostname)
        .as_deref()
}

impl fmt::Debug for HttpClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpClient")
            .field("endpoint", &self.endpoint.url())
            .field("bearer_token", &"<redacted>")
            .field("tls", &self.tls.is_some())
            .field("max_retries", &self.max_retries)
            .field("client_host", &self.client_host)
            .field("connect_timeout", &self.connect_timeout)
            .field("io_timeout", &self.io_timeout)
            .finish()
    }
}

impl TryFrom<HttpClientConfig> for HttpClient {
    type Error = HttpClientError;

    fn try_from(cfg: HttpClientConfig) -> Result<Self, HttpClientError> {
        let endpoint = Endpoint::parse(&cfg.endpoint_url)?;
        if HeaderValue::from_str(&format!("Bearer {}", cfg.bearer_token)).is_err() {
            return Err(HttpClientError::Config(
                "bearer token contains characters not allowed in an HTTP header".to_string(),
            ));
        }
        let tls = match (endpoint.tls, cfg.ca_pem.as_deref()) {
            (false, _) => None,
            (true, Some(ca_pem)) => Some(tls_client_config(ca_pem)?),
            (true, None) => {
                return Err(HttpClientError::Tls(format!(
                    "`{}` is https but no ca_pem was given; this build ships no public root store, so pass the server's CA bundle",
                    endpoint.url()
                )));
            }
        };
        Ok(Self {
            endpoint,
            bearer_token: cfg.bearer_token,
            tls,
            max_retries: cfg.max_retries,
            client_host: client_host(),
            connect_timeout: None,
            io_timeout: None,
        })
    }
}

impl HttpClient {
    /// Build a client from `cfg`.
    pub fn new(cfg: &HttpClientConfig) -> Result<Self, HttpClientError> {
        Self::try_from(cfg.clone())
    }

    /// Connect only to the leaf certificate named by a verified SACE invitation.
    pub fn new_pinned(
        endpoint_url: &str,
        bearer_token: String,
        sha256: [u8; 32],
    ) -> Result<Self, HttpClientError> {
        let endpoint = Endpoint::parse(endpoint_url)?;
        if !endpoint.tls {
            return Err(HttpClientError::Config(
                "pinned connections require HTTPS".into(),
            ));
        }
        if HeaderValue::from_str(&format!("Bearer {bearer_token}")).is_err() {
            return Err(HttpClientError::Config("invalid Bearer token".into()));
        }
        let tls = crate::tls_pin::client_config(sha256)
            .map_err(|error| HttpClientError::Tls(error.to_string()))?;
        Ok(Self {
            endpoint,
            bearer_token,
            tls: Some(tls),
            max_retries: 0,
            client_host: client_host(),
            connect_timeout: None,
            io_timeout: None,
        })
    }

    /// Bound the connect phase (TCP connect + TLS handshake) and the request/response exchange.
    /// A timeout surfaces as [`HttpClientError::Transport`] whose detail starts with
    /// [`CONNECT_TIMEOUT_DETAIL`] or [`RESPONSE_TIMEOUT_DETAIL`]. `None` keeps waiting.
    pub fn set_timeouts(&mut self, connect: Option<Duration>, io: Option<Duration>) {
        self.connect_timeout = connect;
        self.io_timeout = io;
    }

    /// The configured endpoint URL.
    #[must_use]
    pub fn endpoint_url(&self) -> String {
        self.endpoint.url()
    }

    /// `POST` an SGP pipeline directly to this client's configured endpoint (`POST /v1/sgp` or
    /// `POST /v1/repos/{repo}/sgp`).
    ///
    /// Returns `(status, headers, parsed_json)`. A non-2xx reply whose body is JSON is returned as
    /// data so callers can inspect structured backpressure / error payloads (`retry_after_ms`,
    /// `tx_alive`, `pressure_level`, etc.).
    pub async fn post_sgp(
        &self,
        pipeline: &Value,
        session_id: Option<&str>,
        idempotency_key: Option<&str>,
        client_name: Option<&str>,
    ) -> Result<(StatusCode, HeaderMap, Value), HttpClientError> {
        let bytes = Bytes::from(serde_json::to_vec(pipeline)?);
        let response = self
            .execute(
                &Method::POST,
                &self.endpoint,
                &bytes,
                session_id,
                idempotency_key,
                client_name,
            )
            .await?;
        let parsed = parse_json_response(&self.endpoint, &response)?;
        Ok((response.status, response.headers, parsed))
    }

    /// `GET` a [`DeltaBundle`] from `delta_url` with Bearer auth and bounded retries.
    pub async fn fetch_delta(&self, delta_url: &str) -> Result<DeltaBundle, HttpClientError> {
        let target = self.endpoint.resolve(delta_url)?;
        let response = self
            .execute(&Method::GET, &target, &Bytes::new(), None, None, None)
            .await?;
        if !response.status.is_success() {
            return Err(status_error(&target, &response));
        }
        Ok(serde_json::from_slice(&response.body)?)
    }

    /// `GET` (`body: None`) or `POST` (`body: Some(json)`) a plain JSON REST resource at `target`.
    pub async fn request_json(
        &self,
        target: &str,
        body: Option<&Value>,
    ) -> Result<(StatusCode, Value), HttpClientError> {
        let (status, parsed, _tls) = request_json_with_tls(self, target, body).await?;
        Ok((status, parsed))
    }

    /// `DELETE` a plain JSON REST resource at `target`.
    pub async fn delete_json(&self, target: &str) -> Result<(StatusCode, Value), HttpClientError> {
        let target = self.endpoint.resolve(target)?;
        let response = self
            .execute(&Method::DELETE, &target, &Bytes::new(), None, None, None)
            .await?;
        let parsed = parse_json_response(&target, &response)?;
        Ok((response.status, parsed))
    }

    async fn execute(
        &self,
        method: &Method,
        target: &Endpoint,
        body: &Bytes,
        session_id: Option<&str>,
        idempotency_key: Option<&str>,
        client_name: Option<&str>,
    ) -> Result<HttpResponse, HttpClientError> {
        let mut attempt: u32 = 0;
        loop {
            let request = self.build_request(
                method,
                target,
                body.clone(),
                session_id,
                idempotency_key,
                client_name,
            )?;
            // Boxed: the connect + TLS + exchange state machine is large, and every caller
            // (and its callers) would otherwise carry it inline.
            let outcome = Box::pin(round_trip(
                target,
                self.tls.as_ref(),
                request,
                (self.connect_timeout, self.io_timeout),
            ))
            .await;
            let delay = match &outcome {
                Ok(response) if is_retryable_status(response.status, idempotency_key.is_some()) => {
                    Some(retry_after(&response.headers).unwrap_or_else(|| backoff(attempt)))
                }
                Err(error) if error.is_transient() => Some(backoff(attempt)),
                _ => None,
            };
            match delay {
                Some(delay) if attempt < self.max_retries => {
                    tokio::time::sleep(delay).await;
                    attempt += 1;
                }
                _ => return outcome,
            }
        }
    }

    fn build_request(
        &self,
        method: &Method,
        target: &Endpoint,
        body: Bytes,
        session_id: Option<&str>,
        idempotency_key: Option<&str>,
        client_name: Option<&str>,
    ) -> Result<Request<Full<Bytes>>, HttpClientError> {
        let mut builder = Request::builder()
            .method(method.clone())
            .uri(target.path_and_query.as_str())
            .header(HOST, target.authority.as_str())
            .header(AUTHORIZATION, format!("Bearer {}", self.bearer_token))
            .header(ACCEPT, "application/json");
        if *method == Method::POST {
            builder = builder.header(CONTENT_TYPE, "application/json");
        }
        if let Some(session_id) = session_id {
            builder = builder.header(SGP_SESSION_HEADER, session_id);
        }
        if let Some(key) = idempotency_key {
            builder = builder.header(IDEMPOTENCY_KEY_HEADER, key);
        }
        if let Some(name) = client_name {
            builder = builder.header(SGP_CLIENT_HEADER, name);
        }
        if let Some(host) = self.client_host {
            builder = builder.header(crate::git_clone::CLIENT_HOST_HEADER, host);
        }
        builder
            .body(Full::new(body))
            .map_err(|e| HttpClientError::Config(format!("cannot build request: {e}")))
    }
}

/// `GET` (`body: None`) or `POST` (`body: Some(json)`) a plain JSON REST resource at `target`,
/// also returning the negotiated TLS protocol and key-exchange group for HTTPS connections.
pub async fn request_json_with_tls(
    client: &HttpClient,
    target: &str,
    body: Option<&Value>,
) -> Result<(StatusCode, Value, Option<NegotiatedTls>), HttpClientError> {
    let target = client.endpoint.resolve(target)?;
    let (method, bytes) = match body {
        Some(value) => (Method::POST, Bytes::from(serde_json::to_vec(value)?)),
        None => (Method::GET, Bytes::new()),
    };
    let response = client
        .execute(&method, &target, &bytes, None, None, None)
        .await?;
    let parsed = parse_json_response(&target, &response)?;
    Ok((response.status, parsed, response.tls))
}

fn parse_json_response(
    target: &Endpoint,
    response: &HttpResponse,
) -> Result<Value, HttpClientError> {
    if response.body.iter().all(u8::is_ascii_whitespace) {
        return if response.status.is_success() {
            Ok(Value::Null)
        } else {
            Err(status_error(target, response))
        };
    }
    match serde_json::from_slice::<Value>(&response.body) {
        Ok(value) => Ok(value),
        Err(e) if response.status.is_success() => Err(HttpClientError::Json(e)),
        Err(_) => Err(status_error(target, response)),
    }
}

fn is_retryable_status(status: StatusCode, keyed: bool) -> bool {
    matches!(status.as_u16(), 429 | 502 | 503) || (keyed && status == StatusCode::CONFLICT)
}

fn backoff(attempt: u32) -> Duration {
    let factor = 1_u64 << attempt.min(16);
    Duration::from_millis(BACKOFF_BASE_MS.saturating_mul(factor).min(BACKOFF_MAX_MS))
}

fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    let seconds: u64 = headers
        .get(RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()?;
    Some(Duration::from_secs(seconds.min(RETRY_AFTER_MAX_SECS)))
}

/// Shared `rustls` crypto provider (`aws-lc-rs`, TLS 1.3 + hybrid PQ `X25519MLKEM768` preferred)
/// for all outbound TLS clients (SGP CLI, `doctor`, S3 blob store, `hammer`, cert-pinned share).
pub(crate) fn default_crypto_provider() -> rustls::crypto::CryptoProvider {
    crate::tls::default_crypto_provider()
}

fn status_error(target: &Endpoint, response: &HttpResponse) -> HttpClientError {
    let body: String = String::from_utf8_lossy(&response.body)
        .chars()
        .take(512)
        .collect();
    HttpClientError::Status {
        status: response.status.as_u16(),
        url: target.url(),
        body,
    }
}

/// Build a TLS 1.3-only `rustls` client configuration trusting `roots`.
pub(crate) fn tls_config_with_roots(
    roots: rustls::RootCertStore,
    alpn_http1: bool,
) -> Result<Arc<rustls::ClientConfig>, rustls::Error> {
    let mut config =
        rustls::ClientConfig::builder_with_provider(Arc::new(default_crypto_provider()))
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_root_certificates(roots)
            .with_no_client_auth();
    if alpn_http1 {
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
    }
    Ok(Arc::new(config))
}

/// Build a `rustls` client configuration trusting the PEM bundle at `ca_pem`.
pub(crate) fn tls_config_with_ca_pem(
    ca_pem: &Path,
    alpn_http1: bool,
) -> Result<Arc<rustls::ClientConfig>, String> {
    let shown = ca_pem.display();
    let pem = std::fs::read(ca_pem).map_err(|e| format!("cannot read ca_pem {shown}: {e}"))?;
    let mut roots = rustls::RootCertStore::empty();
    for cert in rustls_pemfile::certs(&mut pem.as_slice()) {
        let cert = cert.map_err(|e| format!("invalid PEM in {shown}: {e}"))?;
        roots
            .add(cert)
            .map_err(|e| format!("bad CA certificate in {shown}: {e}"))?;
    }
    if roots.is_empty() {
        return Err(format!("no certificates found in {shown}"));
    }
    tls_config_with_roots(roots, alpn_http1).map_err(|e| format!("TLS configuration: {e}"))
}

/// Build a TLS 1.3-only `rustls` client configuration with a custom `ServerCertVerifier` (e.g. cert pinning).
pub(crate) fn tls_config_with_verifier(
    provider: rustls::crypto::CryptoProvider,
    verifier: Arc<dyn rustls::client::danger::ServerCertVerifier>,
    alpn_http1: bool,
) -> Result<Arc<rustls::ClientConfig>, rustls::Error> {
    let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    if alpn_http1 {
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
    }
    Ok(Arc::new(config))
}

/// Run an HTTP/1.1 client handshake over `stream` and spawn the connection driver task.
pub(crate) async fn handshake_http1<S, B>(
    stream: S,
) -> Result<hyper::client::conn::http1::SendRequest<B>, hyper::Error>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    B: hyper::body::Body + Send + 'static,
    B::Data: Send,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let (sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
    tokio::spawn(async move {
        let _closed = connection.await;
    });
    Ok(sender)
}

fn tls_client_config(ca_pem: &Path) -> Result<Arc<rustls::ClientConfig>, HttpClientError> {
    tls_config_with_ca_pem(ca_pem, true).map_err(HttpClientError::Tls)
}

/// Run `fut`, failing with `Transport("<detail> <authority> after <n>ms")` past `limit`.
async fn bounded<T>(
    limit: Option<Duration>,
    detail: &str,
    target: &Endpoint,
    fut: impl Future<Output = Result<T, HttpClientError>>,
) -> Result<T, HttpClientError> {
    let Some(limit) = limit else {
        return fut.await;
    };
    tokio::time::timeout(limit, fut).await.unwrap_or_else(|_| {
        Err(HttpClientError::Transport(format!(
            "{detail} {} after {}ms",
            target.authority,
            limit.as_millis()
        )))
    })
}

async fn round_trip(
    target: &Endpoint,
    tls: Option<&Arc<rustls::ClientConfig>>,
    request: Request<Full<Bytes>>,
    (connect_timeout, io_timeout): (Option<Duration>, Option<Duration>),
) -> Result<HttpResponse, HttpClientError> {
    let connect = connect_stream(target, tls);
    match bounded(connect_timeout, CONNECT_TIMEOUT_DETAIL, target, connect).await? {
        (Stream::Plain(tcp), _) => {
            let io = exchange(TokioIo::new(tcp), request);
            bounded(io_timeout, RESPONSE_TIMEOUT_DETAIL, target, io).await
        }
        (Stream::Tls(stream), negotiated) => {
            let io = exchange(TokioIo::new(*stream), request);
            let mut response = bounded(io_timeout, RESPONSE_TIMEOUT_DETAIL, target, io).await?;
            response.tls = negotiated;
            Ok(response)
        }
    }
}

/// A connected (and, for HTTPS, handshaken) stream.
enum Stream {
    Plain(TcpStream),
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
}

async fn connect_stream(
    target: &Endpoint,
    tls: Option<&Arc<rustls::ClientConfig>>,
) -> Result<(Stream, Option<NegotiatedTls>), HttpClientError> {
    let tcp = TcpStream::connect((target.host.as_str(), target.port))
        .await
        .map_err(|e| HttpClientError::Transport(format!("connect {}: {e}", target.authority)))?;
    let Some(config) = tls else {
        return Ok((Stream::Plain(tcp), None));
    };
    let server_name = ServerName::try_from(target.host.clone())
        .map_err(|e| HttpClientError::Tls(format!("invalid server name `{}`: {e}", target.host)))?;
    let stream = TlsConnector::from(Arc::clone(config))
        .connect(server_name, tcp)
        .await
        .map_err(|e| {
            let rejected = e
                .get_ref()
                .is_some_and(|inner| inner.downcast_ref::<rustls::Error>().is_some());
            if rejected {
                HttpClientError::Tls(format!("handshake with {} failed: {e}", target.authority))
            } else {
                HttpClientError::Transport(format!("tls handshake with {}: {e}", target.authority))
            }
        })?;
    let negotiated = NegotiatedTls::from_connection(stream.get_ref().1);
    Ok((Stream::Tls(Box::new(stream)), Some(negotiated)))
}

async fn exchange<T>(
    io: TokioIo<T>,
    request: Request<Full<Bytes>>,
) -> Result<HttpResponse, HttpClientError>
where
    T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut sender, connection) = hyper::client::conn::http1::handshake(io)
        .await
        .map_err(|e| HttpClientError::Transport(format!("http handshake: {e}")))?;
    let response = async {
        let response = sender
            .send_request(request)
            .await
            .map_err(|e| HttpClientError::Transport(format!("send request: {e}")))?;
        let (parts, body) = response.into_parts();
        let body = Limited::new(body, MAX_RESPONSE_BYTES)
            .collect()
            .await
            .map_err(|e| HttpClientError::Transport(format!("read response body: {e}")))?
            .to_bytes();
        Ok::<HttpResponse, HttpClientError>(HttpResponse {
            status: parts.status,
            headers: parts.headers,
            body,
            tls: None,
        })
    };
    tokio::pin!(response);
    tokio::select! {
        result = &mut response => result,
        _ = connection => response.await,
    }
}

/// Fetch the [`DeltaBundle`] at `delta_url` with Bearer auth and apply it to `out_dir`.
pub async fn fetch_and_apply_delta(
    cfg: &HttpClientConfig,
    delta_url: &str,
    out_dir: &Path,
) -> Result<delta::ApplyDeltaReport, HttpClientError> {
    let bundle = HttpClient::new(cfg)?.fetch_delta(delta_url).await?;
    let out_dir = out_dir.to_path_buf();
    tokio::task::spawn_blocking(move || delta::apply_delta_to_dir(&bundle, &out_dir))
        .await
        .map_err(|e| HttpClientError::Delta(format!("apply task failed: {e}")))?
        .map_err(|e| HttpClientError::Delta(e.to_string()))
}
