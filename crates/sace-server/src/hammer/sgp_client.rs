use bytes::Bytes;
use http::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HOST, RETRY_AFTER};
use http::{Method, Request, StatusCode};
use http_body_util::{BodyExt, Full, Limited};
use hyper::client::conn::http1::SendRequest;
use serde_json::Value;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::config::MAX_BODY_BYTES;
use super::metrics::{Lane, Recorder};
use super::transport::{
    CLIENT_HEADER, HammerError, IDEMPOTENCY_HEADER, SESSION_HEADER, Transport,
    contains_broken_pipe, error_chain, retry_delay, short, truncate,
};

/// Placeholder for absent JSON fields.
static NULL: Value = Value::Null;

/// Per-call options for `POST /v1/repos/{repo}/sgp`.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct CallOpts<'a> {
    /// Sent as `Idempotency-Key` (and reused verbatim by every retry).
    pub(super) idempotency_key: Option<&'a str>,
}

/// One buffered HTTP answer.
pub(super) struct RawResponse {
    pub(super) status: StatusCode,
    pub(super) retry_after: Option<Duration>,
    pub(super) body: Bytes,
}

/// The SGP pipeline envelope `{ ok, warnings, result | error }` of one `POST /v1/repos/{repo}/sgp`.
#[derive(Debug, Clone)]
pub(super) struct SgpOutcome {
    pub(super) ok: bool,
    pub(super) envelope: Value,
}

impl SgpOutcome {
    pub(super) fn result(&self) -> &Value {
        self.envelope.get("result").unwrap_or(&NULL)
    }

    pub(super) fn step_result(&self, index: usize) -> &Value {
        self.result()
            .get("steps")
            .and_then(Value::as_array)
            .and_then(|steps| steps.get(index))
            .and_then(|step| step.get("result"))
            .unwrap_or(&NULL)
    }

    pub(super) fn tx_alive(&self) -> bool {
        self.result()
            .get("tx_alive")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    pub(super) fn tx_id(&self) -> Option<u64> {
        self.result().get("tx_id").and_then(Value::as_u64)
    }
}

/// One virtual agent's direct SGP HTTP client: a keep-alive connection, its stable
/// `X-Sace-Session` key and its restart bookkeeping.
pub(super) struct SgpConn {
    pub(super) transport: Arc<Transport>,
    pub(super) token: String,
    pub(super) session_id: String,
    pub(super) sender: Option<SendRequest<Full<Bytes>>>,
    /// Whether this session has completed at least one successful request (or connected).
    pub(super) session_active: bool,
    /// A transport failure happened since the last successful request (the server may have
    /// restarted under this session).
    pub(super) outage: bool,
}

impl SgpConn {
    pub(super) fn new(transport: Arc<Transport>, token: String, session_id: String) -> Self {
        Self {
            transport,
            token,
            session_id,
            sender: None,
            session_active: false,
            outage: false,
        }
    }

    /// Open the initial HTTP/1.1 keep-alive connection, retrying transient transport failures.
    pub(super) async fn connect(&mut self) -> Result<(), HammerError> {
        if self.sender.is_some() {
            return Ok(());
        }
        let mut attempt = 0;
        loop {
            attempt += 1;
            match self.transport.connect().await {
                Ok(sender) => {
                    self.sender = Some(sender);
                    return Ok(());
                }
                Err(e) => {
                    let Some(delay) = retry_delay(&e, attempt) else {
                        return Err(e);
                    };
                    tokio::time::sleep(delay).await;
                }
            }
        }
    }

    fn build_request(
        &self,
        payload: Bytes,
        idempotency_key: Option<&str>,
    ) -> Result<Request<Full<Bytes>>, HammerError> {
        let endpoint = &self.transport.endpoint;
        let mut builder = Request::builder()
            .method(Method::POST)
            .uri(endpoint.sgp_path.as_str())
            .header(HOST, endpoint.authority.as_str())
            .header(AUTHORIZATION, format!("Bearer {}", self.token))
            .header(ACCEPT, "application/json")
            .header(CONTENT_TYPE, "application/json")
            .header(SESSION_HEADER, self.session_id.as_str())
            .header(CLIENT_HEADER, "sace-hammer");
        if let Some(key) = idempotency_key {
            builder = builder.header(IDEMPOTENCY_HEADER, key);
        }
        builder
            .body(Full::new(payload))
            .map_err(|e| HammerError::Protocol(format!("building the request: {e}")))
    }

    /// One HTTP exchange on the kept-alive connection (reconnecting when it is gone). A request
    /// that fails on a REUSED connection the server already closed is retried once on a fresh one.
    async fn exchange(
        &mut self,
        body: &Value,
        idempotency_key: Option<&str>,
    ) -> Result<RawResponse, HammerError> {
        let payload = Bytes::from(body.to_string());
        let mut retried = false;
        loop {
            let (mut sender, reused) = match self.sender.take() {
                Some(sender) => (sender, true),
                None => (self.transport.connect().await?, false),
            };
            if sender.ready().await.is_err() {
                if reused && !retried {
                    retried = true;
                    continue;
                }
                return Err(HammerError::Transport("connection closed".to_string()));
            }
            let request = self.build_request(payload.clone(), idempotency_key)?;
            let sent =
                tokio::time::timeout(self.transport.timeout, send_and_read(&mut sender, request));
            match sent.await {
                Err(_elapsed) => return Err(HammerError::Timeout),
                Ok(Err(HammerError::Transport(e)))
                    if reused && !retried && (e.contains("closed") || e.contains("canceled")) =>
                {
                    retried = true;
                }
                Ok(Err(e)) => return Err(e),
                Ok(Ok(response)) => {
                    self.sender = Some(sender);
                    return Ok(response);
                }
            }
        }
    }

    /// [`Self::exchange`] plus bookkeeping: request / status counters, broken-pipe scan of error
    /// bodies, restart tracking, and the mapping of non-success answers to [`HammerError`].
    async fn send(
        &mut self,
        rec: &Recorder,
        body: &Value,
        idempotency_key: Option<&str>,
    ) -> Result<RawResponse, HammerError> {
        Recorder::bump(&rec.c.requests);
        let had_session = self.session_active;
        let response = match self.exchange(body, idempotency_key).await {
            Ok(response) => response,
            Err(e) => {
                rec.status(
                    if matches!(e, HammerError::Timeout) {
                        "timeout"
                    } else {
                        "transport_error"
                    }
                    .to_string(),
                );
                Recorder::bump(&rec.c.transport_errors);
                if matches!(e, HammerError::Transport(_)) {
                    self.outage = true;
                    self.sender = None;
                }
                return Err(e);
            }
        };
        rec.status(response.status.as_u16().to_string());
        if response.status.is_success() {
            if !self.session_active {
                self.session_active = true;
                Recorder::bump(&rec.c.sessions_initialized);
            }
            if self.outage && had_session {
                self.outage = false;
                Recorder::bump(&rec.c.sessions_survived_restart);
            }
            return Ok(response);
        }
        let text = String::from_utf8_lossy(&response.body).into_owned();
        if contains_broken_pipe(&text) {
            rec.violation(
                &rec.c.broken_pipe_errors,
                format!("http {}: {}", response.status, truncate(&text, 400)),
            );
        }
        if response.status == StatusCode::GONE && self.outage && had_session {
            self.outage = false;
            Recorder::bump(&rec.c.sessions_lost_on_restart);
        }
        if response.status == StatusCode::TOO_MANY_REQUESTS {
            Recorder::bump(&rec.c.rate_limited);
        }
        let retry_after = response.retry_after.or_else(|| {
            serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|val| body_retry_after(&val))
        });
        Err(HammerError::Http {
            status: response.status.as_u16(),
            retry_after,
            body: truncate(&text, 2048),
        })
    }

    /// Execute one SGP pipeline, timed into `lane`, retried on transient failures (`429` / `503`
    /// honor `Retry-After` / `retry_after_ms`; `409` retries while a tx or idempotency key is busy).
    #[expect(
        clippy::disallowed_methods,
        reason = "benchmark latency timing of a client-side load harness, never replayed"
    )]
    pub(super) async fn call(
        &mut self,
        rec: &Recorder,
        lane: Lane,
        label: &str,
        pipeline: &Value,
        opts: CallOpts<'_>,
    ) -> Result<SgpOutcome, HammerError> {
        let started = Instant::now();
        let outcome = Box::pin(self.call_with_retries(rec, label, pipeline, opts)).await;
        rec.latency(lane, started.elapsed());
        outcome
    }

    async fn call_with_retries(
        &mut self,
        rec: &Recorder,
        label: &str,
        pipeline: &Value,
        opts: CallOpts<'_>,
    ) -> Result<SgpOutcome, HammerError> {
        let mut attempt = 0;
        loop {
            attempt += 1;
            match self.call_once(rec, label, pipeline, opts).await {
                Ok(outcome) => return Ok(outcome),
                Err(e) => {
                    let Some(delay) = retry_delay(&e, attempt) else {
                        return Err(e);
                    };
                    tokio::time::sleep(delay).await;
                }
            }
        }
    }

    async fn call_once(
        &mut self,
        rec: &Recorder,
        label: &str,
        pipeline: &Value,
        opts: CallOpts<'_>,
    ) -> Result<SgpOutcome, HammerError> {
        let response = self.send(rec, pipeline, opts.idempotency_key).await?;
        let raw_json: Value = serde_json::from_slice(&response.body)
            .map_err(|e| HammerError::Protocol(format!("invalid JSON reply: {e}")))?;
        let envelope = match parse_sgp_reply(&raw_json) {
            Err(busy @ HammerError::Http { .. }) => {
                Recorder::bump(&rec.c.rate_limited);
                return Err(busy);
            }
            other => other?,
        };
        let ok = envelope.get("ok").and_then(Value::as_bool).unwrap_or(false);
        if !ok {
            let error = envelope
                .pointer("/result/error")
                .or_else(|| envelope.get("error"))
                .map_or_else(String::new, Value::to_string);
            if contains_broken_pipe(&error) {
                rec.violation(
                    &rec.c.broken_pipe_errors,
                    format!("{label}: {}", truncate(&error, 400)),
                );
            }
        }
        Ok(SgpOutcome { ok, envelope })
    }

    /// Drop the kept-alive HTTP connection when this virtual agent finishes.
    pub(super) fn close(&mut self) {
        self.sender = None;
    }
}

/// Send `request` and buffer the whole JSON response body.
pub(super) async fn send_and_read(
    sender: &mut SendRequest<Full<Bytes>>,
    request: Request<Full<Bytes>>,
) -> Result<RawResponse, HammerError> {
    let response = sender
        .send_request(request)
        .await
        .map_err(|e| HammerError::Transport(error_chain(&e)))?;
    let status = response.status();
    let retry_after = response
        .headers()
        .get(RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(Duration::from_secs);
    let body = Limited::new(response.into_body(), MAX_BODY_BYTES)
        .collect()
        .await
        .map_err(|e| HammerError::Transport(format!("reading the response body: {e}")))?
        .to_bytes();
    Ok(RawResponse {
        status,
        retry_after,
        body,
    })
}

/// Extract a retry delay (`retry_after_ms` or `retry_after_secs`) from an SGP error envelope.
fn body_retry_after(reply: &Value) -> Option<Duration> {
    for ptr in [
        "/result/error/retry_after_ms",
        "/result/error/detail/retry_after_ms",
        "/error/retry_after_ms",
        "/error/data/retry_after_ms",
    ] {
        if let Some(ms) = reply.pointer(ptr).and_then(Value::as_u64) {
            return Some(Duration::from_millis(ms));
        }
    }
    for ptr in [
        "/result/error/retry_after_secs",
        "/result/error/detail/retry_after_secs",
        "/error/retry_after_secs",
        "/error/data/retry_after_secs",
    ] {
        if let Some(secs) = reply.pointer(ptr).and_then(Value::as_u64) {
            return Some(Duration::from_secs(secs));
        }
    }
    None
}

/// Whether `code` is a transient server backpressure code that should be retried.
fn is_backpressure_code(code: &str) -> bool {
    matches!(
        code,
        "budget_full" | "pressure_red" | "sqlite_busy" | "transient_backpressure" | "overloaded"
    )
}

/// Validate a direct `POST /v1/repos/{repo}/sgp` JSON reply.
///
/// Transient backpressure payloads (`429` / `503` `http_status`, `retry_after_ms`, or
/// `budget_full` / `pressure_red` / `sqlite_busy` / `overloaded` codes) map to
/// [`HammerError::Http`] so callers retry them with the advertised delay; top-level transport
/// errors (an `error` object without a `result` object) map to [`HammerError::Protocol`].
pub(super) fn parse_sgp_reply(reply: &Value) -> Result<Value, HammerError> {
    let Some(ok) = reply.get("ok").and_then(Value::as_bool) else {
        return Err(HammerError::Protocol(format!(
            "SGP reply missing boolean `ok`: {}",
            short(reply)
        )));
    };
    if ok {
        return Ok(reply.clone());
    }
    let err = reply
        .pointer("/result/error")
        .or_else(|| reply.get("error"));
    if let Some(err) = err {
        let http_status = [
            "/http_status",
            "/data/http_status",
            "/detail/http_status",
            "/detail/data/http_status",
        ]
        .into_iter()
        .find_map(|ptr| err.pointer(ptr).and_then(Value::as_u64))
        .and_then(|status| u16::try_from(status).ok())
        .filter(|status| matches!(status, 429 | 503));
        let code = err.get("code").and_then(Value::as_str).unwrap_or("");
        let detail_code = err
            .pointer("/detail/code")
            .and_then(Value::as_str)
            .unwrap_or("");
        let retry_after = body_retry_after(reply);
        if http_status.is_some()
            || retry_after.is_some()
            || is_backpressure_code(code)
            || is_backpressure_code(detail_code)
        {
            return Err(HammerError::Http {
                status: http_status.unwrap_or(429),
                retry_after,
                body: short(err),
            });
        }
    }
    if reply.get("error").is_some_and(Value::is_object) && reply.get("result").is_none() {
        return Err(HammerError::Protocol(format!(
            "SGP error: {}",
            short(&reply["error"])
        )));
    }
    Ok(reply.clone())
}
