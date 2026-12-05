use super::super::{BlobError, sigv4};
use super::S3BlobStore;
use super::response::discard;
use bytes::Bytes;
use http::header::{AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, HOST};
use http::{Method, Request, Response, StatusCode};
use http_body_util::Full;
use hyper::body::{Body, Frame, Incoming, SizeHint};
use hyper::client::conn::http1::SendRequest;
use rustls::pki_types::ServerName;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

/// One HTTP/1.1 connection's request handle.
type Sender = SendRequest<Full<Bytes>>;

/// Most idle keep-alive connections kept per store.
const POOL_MAX_IDLE: usize = 8;

/// Upper bound on waiting for a pooled idle connection to report ready.
const POOL_READY_TIMEOUT: Duration = Duration::from_secs(5);

/// Upper bound on establishing a TCP connection to the object store.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Upper bound on waiting for response headers, and on each idle gap while streaming a body.
pub(super) const RESPONSE_TIMEOUT: Duration = Duration::from_mins(5);

#[expect(
    clippy::disallowed_methods,
    reason = "SigV4 signs the real wall-clock time (S3 rejects requests skewed by more than 15 \
              minutes); the value only stamps request signatures and never feeds engine state"
)]
pub(super) fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

impl S3BlobStore {
    /// Sign and send one request, retrying transient failures (connection errors, `429`, `5xx`)
    /// with bounded exponential backoff unless the request is not idempotent
    /// (`CreateMultipartUpload`, `POST ?uploads`). Returns once response headers arrive; the last
    /// attempt's response is returned as-is so the caller reports its error. `rel_path` is raw
    /// (unencoded) and relative to the endpoint base path; `payload_sha256` defaults to the SHA-256
    /// of `body`.
    pub(super) async fn send(
        &self,
        method: &Method,
        rel_path: &str,
        query: &[(String, String)],
        body: Bytes,
        payload_sha256: Option<&str>,
        content_type: Option<&str>,
    ) -> Result<Response<PooledBody>, BlobError> {
        let payload_hash = payload_sha256.map_or_else(|| sigv4::sha256_hex(&body), str::to_string);
        let idempotent =
            !(*method == Method::POST && query.iter().any(|(name, _)| name == "uploads"));
        let mut attempt: u32 = 0;
        loop {
            let outcome = self
                .send_once(
                    method,
                    rel_path,
                    query,
                    body.clone(),
                    &payload_hash,
                    content_type,
                )
                .await;
            let transient = match &outcome {
                Ok(response) => is_transient_status(response.status()),
                Err(error) => matches!(error, BlobError::Io(_)),
            };
            if !transient || !idempotent || attempt + 1 >= self.retry.attempts {
                return outcome;
            }
            if let Ok(response) = outcome {
                discard(response).await;
            }
            tokio::time::sleep(self.retry.delay(attempt)).await;
            attempt += 1;
        }
    }

    /// One signed exchange on a pooled (or freshly opened) connection.
    async fn send_once(
        &self,
        method: &Method,
        rel_path: &str,
        query: &[(String, String)],
        body: Bytes,
        payload_hash: &str,
        content_type: Option<&str>,
    ) -> Result<Response<PooledBody>, BlobError> {
        let raw_path = self.endpoint.path_for(rel_path);
        let signed = sigv4::sign_request(
            method.as_str(),
            &self.endpoint.authority,
            &raw_path,
            query,
            payload_hash,
            &self.config.access_key,
            &self.config.secret_key,
            &self.config.region,
            now_unix_secs(),
        );
        let mut uri = sigv4::canonical_uri(&raw_path);
        let canonical_query = sigv4::canonical_query_string(query);
        if !canonical_query.is_empty() {
            uri.push('?');
            uri.push_str(&canonical_query);
        }
        let mut builder = Request::builder()
            .method(method.clone())
            .uri(uri.as_str())
            .header(HOST, self.endpoint.authority.as_str())
            .header("x-amz-date", signed.amz_date.as_str())
            .header("x-amz-content-sha256", signed.payload_hash.as_str())
            .header(AUTHORIZATION, signed.authorization.as_str());
        if *method == Method::PUT || *method == Method::POST {
            builder = builder.header(CONTENT_LENGTH, body.len());
        }
        if let Some(content_type) = content_type {
            builder = builder.header(CONTENT_TYPE, content_type);
        }
        let request = builder
            .body(Full::new(body))
            .map_err(|e| BlobError::Io(format!("building {method} {uri}: {e}")))?;
        let (mut sender, reused) = match self.pool.checkout().await {
            Some(sender) => (sender, true),
            None => (self.connect().await?, false),
        };
        let sent = tokio::time::timeout(RESPONSE_TIMEOUT, sender.send_request(request)).await;
        let response = match sent {
            Ok(Ok(response)) => response,
            Ok(Err(e)) => {
                if reused {
                    // The peer closed an idle keep-alive connection; its siblings are suspect too.
                    self.pool.clear();
                }
                return Err(BlobError::Io(format!("{method} {uri}: {e}")));
            }
            Err(_) => {
                return Err(BlobError::Io(format!(
                    "{method} {uri}: timed out waiting for a response"
                )));
            }
        };
        let (parts, incoming) = response.into_parts();
        let body = PooledBody::new(incoming, sender, Arc::clone(&self.pool));
        Ok(Response::from_parts(parts, body))
    }

    /// Open one HTTP/1.1 connection (TLS-wrapped for `https://` endpoints).
    async fn connect(&self) -> Result<Sender, BlobError> {
        let endpoint = &self.endpoint;
        let tcp = tokio::time::timeout(
            CONNECT_TIMEOUT,
            TcpStream::connect((endpoint.host.as_str(), endpoint.port)),
        )
        .await
        .map_err(|_| BlobError::Io(format!("connect {}: timed out", endpoint.authority)))?
        .map_err(|e| BlobError::Io(format!("connect {}: {e}", endpoint.authority)))?;
        self.pool.opened.fetch_add(1, Ordering::Relaxed);
        // Nagle only adds latency to small signed requests; failure is harmless.
        let _nodelay = tcp.set_nodelay(true);
        let Some(config) = &self.tls else {
            return handshake(tcp).await;
        };
        let server_name = ServerName::try_from(endpoint.host.clone()).map_err(|e| {
            BlobError::Config(format!("invalid TLS server name `{}`: {e}", endpoint.host))
        })?;
        let stream = TlsConnector::from(Arc::clone(config))
            .connect(server_name, tcp)
            .await
            .map_err(|e| {
                BlobError::Io(format!("TLS handshake with {}: {e}", endpoint.authority))
            })?;
        handshake(stream).await
    }
}

/// HTTP/1.1 client handshake over `stream`; the connection is driven by a spawned task that ends
/// once every [`Sender`] for it is dropped (or the peer closes it).
async fn handshake<S>(stream: S) -> Result<Sender, BlobError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    crate::http_client::handshake_http1(stream)
        .await
        .map_err(|e| BlobError::Io(format!("HTTP handshake: {e}")))
}

/// Bounded pool of idle keep-alive connections. A connection enters it only after its response
/// body reached its end ([`PooledBody`]); a body dropped early takes its connection with it.
#[derive(Debug, Default)]
pub(super) struct ConnectionPool {
    idle: Mutex<Vec<Sender>>,
    /// Connections opened over the pool's lifetime (observability and tests).
    pub(super) opened: AtomicU64,
}

impl ConnectionPool {
    fn idle(&self) -> std::sync::MutexGuard<'_, Vec<Sender>> {
        // A panic while holding the lock cannot leave the Vec inconsistent: keep using it.
        self.idle.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Most recently released idle connection that is still open and ready for a request.
    async fn checkout(&self) -> Option<Sender> {
        loop {
            let mut sender = self.idle().pop()?;
            if sender.is_closed() {
                continue;
            }
            if matches!(
                tokio::time::timeout(POOL_READY_TIMEOUT, sender.ready()).await,
                Ok(Ok(()))
            ) {
                return Some(sender);
            }
        }
    }

    fn release(&self, sender: Sender) {
        if sender.is_closed() {
            return;
        }
        let mut idle = self.idle();
        if idle.len() < POOL_MAX_IDLE {
            idle.push(sender);
        }
    }

    pub(super) fn clear(&self) {
        self.idle().clear();
    }
}

/// Response body that hands its connection back to the [`ConnectionPool`] once read to the end.
#[derive(Debug)]
pub(super) struct PooledBody {
    inner: Incoming,
    connection: Option<(Sender, Arc<ConnectionPool>)>,
}

impl PooledBody {
    fn new(inner: Incoming, sender: Sender, pool: Arc<ConnectionPool>) -> Self {
        let mut body = Self {
            inner,
            connection: Some((sender, pool)),
        };
        // Bodiless replies (`HEAD`, `204`, `Content-Length: 0`) free the connection at once.
        if body.inner.is_end_stream() {
            body.release();
        }
        body
    }

    fn release(&mut self) {
        if let Some((sender, pool)) = self.connection.take() {
            pool.release(sender);
        }
    }
}

impl Body for PooledBody {
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, hyper::Error>>> {
        let polled = Pin::new(&mut self.inner).poll_frame(cx);
        match &polled {
            Poll::Ready(None) => self.release(),
            // A broken body leaves the connection in an unknown state: never reuse it.
            Poll::Ready(Some(Err(_))) => self.connection = None,
            Poll::Ready(Some(Ok(_))) | Poll::Pending => {}
        }
        polled
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

/// Bounded exponential backoff for transient failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RetryPolicy {
    /// Total attempts per request (first try included).
    pub(super) attempts: u32,
    pub(super) base_delay: Duration,
    pub(super) max_delay: Duration,
}

impl RetryPolicy {
    pub(super) const DEFAULT: Self = Self {
        attempts: 4,
        base_delay: Duration::from_millis(100),
        max_delay: Duration::from_secs(2),
    };

    /// Sleep before retry number `attempt + 1`: `base_delay * 2^attempt`, capped at `max_delay`.
    pub(super) fn delay(&self, attempt: u32) -> Duration {
        self.base_delay
            .saturating_mul(1_u32.checked_shl(attempt).unwrap_or(u32::MAX))
            .min(self.max_delay)
    }
}

/// `429 Too Many Requests` and `5xx` server failures are worth retrying.
fn is_transient_status(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
}
