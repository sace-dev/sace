use bytes::Bytes;
use http::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HOST, RETRY_AFTER};
use http::{Method, Request, StatusCode};
use http_body_util::{BodyExt, Full, Limited};
use hyper::client::conn::http1::SendRequest;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::config::MAX_BODY_BYTES;
use super::metrics::{Lane, Recorder};
use super::transport::{
    HammerError, IDEMPOTENCY_HEADER, PROTOCOL_VERSION, SESSION_HEADER, Transport,
    contains_broken_pipe, error_chain, retry_delay, short, truncate,
};

/// Placeholder for absent JSON fields.
static NULL: Value = Value::Null;

/// Per-call options.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct CallOpts<'a> {
    /// Sent as `Idempotency-Key` (and reused verbatim by every retry).
    pub(super) idempotency_key: Option<&'a str>,
    /// Ask for a live SSE reply (`params._meta.progressToken`).
    pub(super) stream: bool,
}

/// One buffered HTTP answer.
pub(super) struct RawResponse {
    pub(super) status: StatusCode,
    pub(super) retry_after: Option<Duration>,
    pub(super) session: Option<String>,
    pub(super) event_stream: bool,
    pub(super) body: Bytes,
}

/// The SACE tool envelope `{ ok, warnings, result | error }` of one `tools/call`.
#[derive(Debug, Clone)]
pub(super) struct ToolOutcome {
    pub(super) ok: bool,
    pub(super) envelope: Value,
}

impl ToolOutcome {
    pub(super) fn result(&self) -> &Value {
        self.envelope.get("result").unwrap_or(&NULL)
    }
}

/// One virtual agent's MCP Streamable HTTP client: a keep-alive connection, its session and the
/// restart bookkeeping.
pub(super) struct McpConn {
    pub(super) transport: Arc<Transport>,
    pub(super) token: String,
    pub(super) sender: Option<SendRequest<Full<Bytes>>>,
    pub(super) session: Option<String>,
    pub(super) next_id: u64,
    /// A transport failure happened since the last successful request (the server may have
    /// restarted under this session).
    pub(super) outage: bool,
}

impl McpConn {
    pub(super) fn new(transport: Arc<Transport>, token: String) -> Self {
        Self {
            transport,
            token,
            sender: None,
            session: None,
            next_id: 1,
            outage: false,
        }
    }

    fn build_request(
        &self,
        method: &Method,
        payload: Bytes,
        idempotency_key: Option<&str>,
    ) -> Result<Request<Full<Bytes>>, HammerError> {
        let endpoint = &self.transport.endpoint;
        let mut builder = Request::builder()
            .method(method.clone())
            .uri(endpoint.mcp_path.as_str())
            .header(HOST, endpoint.authority.as_str())
            .header(AUTHORIZATION, format!("Bearer {}", self.token))
            .header(ACCEPT, "application/json, text/event-stream");
        if !payload.is_empty() {
            builder = builder.header(CONTENT_TYPE, "application/json");
        }
        if let Some(session) = &self.session {
            builder = builder.header(SESSION_HEADER, session.as_str());
        }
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
        method: &Method,
        body: Option<&Value>,
        idempotency_key: Option<&str>,
    ) -> Result<RawResponse, HammerError> {
        let payload = body.map_or_else(Bytes::new, |b| Bytes::from(b.to_string()));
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
            let request = self.build_request(method, payload.clone(), idempotency_key)?;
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
        method: &Method,
        body: Option<&Value>,
        idempotency_key: Option<&str>,
    ) -> Result<RawResponse, HammerError> {
        Recorder::bump(&rec.c.requests);
        let had_session = self.session.is_some();
        let response = match self.exchange(method, body, idempotency_key).await {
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
        if response.status == StatusCode::NOT_FOUND && had_session {
            if self.outage {
                self.outage = false;
                Recorder::bump(&rec.c.sessions_lost_on_restart);
            }
            self.session = None;
            return Err(HammerError::SessionLost);
        }
        if response.status == StatusCode::TOO_MANY_REQUESTS {
            Recorder::bump(&rec.c.rate_limited);
        }
        Err(HammerError::Http {
            status: response.status.as_u16(),
            retry_after: response.retry_after,
            body: truncate(&text, 2048),
        })
    }

    /// `initialize` (capturing `Mcp-Session-Id`) + `notifications/initialized`.
    pub(super) async fn initialize(&mut self, rec: &Recorder) -> Result<(), HammerError> {
        self.session = None;
        let init = json!({
            "jsonrpc": "2.0", "id": 0, "method": "initialize",
            "params": {
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": { "name": "sace-hammer", "version": env!("CARGO_PKG_VERSION") },
            },
        });
        let response = self.send(rec, &Method::POST, Some(&init), None).await?;
        let session = response.session.ok_or_else(|| {
            HammerError::Protocol("initialize assigned no Mcp-Session-Id".to_string())
        })?;
        self.session = Some(session);
        Recorder::bump(&rec.c.sessions_initialized);
        let note = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
        self.send(rec, &Method::POST, Some(&note), None).await?;
        Ok(())
    }

    /// Initialize a session, retrying transient failures.
    pub(super) async fn ensure_session(&mut self, rec: &Recorder) -> Result<(), HammerError> {
        let mut attempt = 0;
        while self.session.is_none() {
            attempt += 1;
            if let Err(e) = self.initialize(rec).await {
                let Some(delay) = retry_delay(&e, attempt) else {
                    return Err(e);
                };
                tokio::time::sleep(delay).await;
            }
        }
        Ok(())
    }

    /// One `tools/call`, timed into `lane`, retried on transient failures (`429` / `503` honor
    /// `Retry-After`; a lost session is re-initialized).
    #[expect(
        clippy::disallowed_methods,
        reason = "benchmark latency timing of a client-side load harness, never replayed"
    )]
    pub(super) async fn call(
        &mut self,
        rec: &Recorder,
        lane: Lane,
        tool: &str,
        args: &Value,
        opts: CallOpts<'_>,
    ) -> Result<ToolOutcome, HammerError> {
        let started = Instant::now();
        let outcome = Box::pin(self.call_with_retries(rec, tool, args, opts)).await;
        rec.latency(lane, started.elapsed());
        outcome
    }

    async fn call_with_retries(
        &mut self,
        rec: &Recorder,
        tool: &str,
        args: &Value,
        opts: CallOpts<'_>,
    ) -> Result<ToolOutcome, HammerError> {
        let mut attempt = 0;
        loop {
            attempt += 1;
            match self.call_once(rec, tool, args, opts).await {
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
        tool: &str,
        args: &Value,
        opts: CallOpts<'_>,
    ) -> Result<ToolOutcome, HammerError> {
        if self.session.is_none() {
            self.initialize(rec).await?;
        }
        let id = self.next_id;
        self.next_id += 1;
        let mut params = json!({ "name": tool, "arguments": args });
        if opts.stream
            && let Some(params) = params.as_object_mut()
        {
            params.insert(
                "_meta".to_string(),
                json!({ "progressToken": format!("hammer-{id}") }),
            );
        }
        let message =
            json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": params });
        let response = self
            .send(rec, &Method::POST, Some(&message), opts.idempotency_key)
            .await?;
        let envelope = match tool_envelope(&rpc_reply(&response)?) {
            Err(busy @ HammerError::Http { .. }) => {
                Recorder::bump(&rec.c.rate_limited);
                return Err(busy);
            }
            other => other?,
        };
        let ok = envelope.get("ok").and_then(Value::as_bool).unwrap_or(false);
        if !ok {
            let error = envelope
                .get("error")
                .map_or_else(String::new, Value::to_string);
            if contains_broken_pipe(&error) {
                rec.violation(
                    &rec.c.broken_pipe_errors,
                    format!("{tool}: {}", truncate(&error, 400)),
                );
            }
        }
        Ok(ToolOutcome { ok, envelope })
    }

    /// `DELETE` the session (the server aborts any tx it still holds).
    pub(super) async fn close(&mut self, rec: &Recorder) {
        if self.session.is_some() {
            let _closed = self.send(rec, &Method::DELETE, None, None).await;
        }
        self.session = None;
        self.sender = None;
    }
}

/// Send `request` and buffer the whole answer (an SSE stream ends with the final reply).
pub(super) async fn send_and_read(
    sender: &mut SendRequest<Full<Bytes>>,
    request: Request<Full<Bytes>>,
) -> Result<RawResponse, HammerError> {
    let response = sender
        .send_request(request)
        .await
        .map_err(|e| HammerError::Transport(error_chain(&e)))?;
    let status = response.status();
    let header = |name: &str| {
        response
            .headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    };
    let retry_after = header(RETRY_AFTER.as_str())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(Duration::from_secs);
    let session = header(SESSION_HEADER);
    let event_stream = header(CONTENT_TYPE.as_str())
        .is_some_and(|v| v.trim_start().starts_with("text/event-stream"));
    let body = Limited::new(response.into_body(), MAX_BODY_BYTES)
        .collect()
        .await
        .map_err(|e| HammerError::Transport(format!("reading the response body: {e}")))?
        .to_bytes();
    Ok(RawResponse {
        status,
        retry_after,
        session,
        event_stream,
        body,
    })
}

/// The final JSON-RPC reply (a message with an `id` and a `result` or `error`) of a JSON or SSE
/// answer; progress notifications before it are skipped.
pub(super) fn rpc_reply(response: &RawResponse) -> Result<Value, HammerError> {
    let text = std::str::from_utf8(&response.body)
        .map_err(|e| HammerError::Protocol(format!("non-UTF-8 reply: {e}")))?;
    let messages = if response.event_stream {
        sse_messages(text)
    } else {
        match serde_json::from_str::<Value>(text) {
            Ok(Value::Array(batch)) => batch,
            Ok(single) => vec![single],
            Err(e) => return Err(HammerError::Protocol(format!("invalid JSON reply: {e}"))),
        }
    };
    messages
        .into_iter()
        .rev()
        .find(|m| m.get("id").is_some() && (m.get("result").is_some() || m.get("error").is_some()))
        .ok_or_else(|| HammerError::Protocol("no JSON-RPC reply in the answer".to_string()))
}

/// Every JSON `data:` message of an SSE body (comments, `event:` lines and invalid JSON skipped).
pub(super) fn sse_messages(text: &str) -> Vec<Value> {
    let mut messages = Vec::new();
    let mut data = String::new();
    let mut flush = |data: &mut String| {
        if !data.is_empty() {
            if let Ok(message) = serde_json::from_str(data) {
                messages.push(message);
            }
            data.clear();
        }
    };
    for line in text.lines() {
        if line.is_empty() {
            flush(&mut data);
        } else if let Some(rest) = line.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(rest.strip_prefix(' ').unwrap_or(rest));
        }
    }
    flush(&mut data);
    messages
}

/// The SACE tool envelope carried as `result.content[0].text` of a `tools/call` reply. A
/// JSON-RPC error that carries `data.http_status` 429 / 503 (a full compile or test lane) maps
/// to [`HammerError::Http`] with its `data.retry_after_secs`, so it is retried like the HTTP
/// answer it stands for.
pub(super) fn tool_envelope(reply: &Value) -> Result<Value, HammerError> {
    if let Some(error) = reply.get("error") {
        let busy = error
            .pointer("/data/http_status")
            .and_then(Value::as_u64)
            .and_then(|status| u16::try_from(status).ok())
            .filter(|status| matches!(status, 429 | 503));
        if let Some(status) = busy {
            return Err(HammerError::Http {
                status,
                retry_after: error
                    .pointer("/data/retry_after_secs")
                    .and_then(Value::as_u64)
                    .map(Duration::from_secs),
                body: short(error),
            });
        }
        return Err(HammerError::Protocol(format!(
            "JSON-RPC error: {}",
            short(error)
        )));
    }
    let text = reply
        .pointer("/result/content/0/text")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            HammerError::Protocol(format!(
                "tools/call reply without text content: {}",
                short(reply)
            ))
        })?;
    serde_json::from_str(text)
        .map_err(|e| HammerError::Protocol(format!("tool envelope is not JSON: {e}")))
}
