//! The one HTTP client every `sace` and `sgp` subcommand uses to reach a SACE daemon (#251).
//!
//! [`LocalDaemonClient`] owns daemon discovery (`SACE_LOCAL_BIND`, else `127.0.0.1:8442`), token
//! resolution (`--token`, `$SACE_TOKEN`, `--token-file`, `~/.sace/local-admin.token`), the JSON
//! request helpers, direct `POST /v1/repos/{repo}/sgp` dispatch, and the translation of
//! transport, timeout and authentication failures into one friendly message.

use super::Result;
use super::client_net::{
    FailureKind, LONG_READ_TIMEOUT_ENV, NetError, NetTimeouts, READ_TIMEOUT_ENV, REMOTE_RETRIES,
    RETRY_BASE, cert_advice, classify, retry_delay, should_retry,
};
use super::options::Options;
use crate::http_client::{HttpClient, HttpClientConfig, HttpClientError};
use http::{HeaderMap, StatusCode};
use serde_json::Value;
use std::fmt;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

const DEFAULT_BIND: &str = "127.0.0.1:8442";
pub(super) const BIND_ENV: &str = "SACE_LOCAL_BIND";
pub(super) const TOKEN_ENV: &str = "SACE_TOKEN";
const ADMIN_TOKEN_FILE: &str = "local-admin.token";
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const NOT_CONNECTED: &str = "not connected to SACE";
const RUN_UP: &str = "run `sace up` in this repository first";

/// Where a resolved bearer token originated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TokenOrigin {
    /// Explicit `--token` CLI flag.
    Flag,
    /// Explicit `--token-file` CLI flag.
    TokenFile,
    /// Inherited `$SACE_TOKEN` environment variable.
    Env,
    /// `<SACE_HOME>/local-admin.token`.
    LocalAdmin,
}

/// A non-empty bearer token paired with where it came from.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct ResolvedToken {
    pub(super) token: String,
    pub(super) origin: TokenOrigin,
}

impl fmt::Debug for ResolvedToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedToken")
            .field("token", &"<redacted>")
            .field("origin", &self.origin)
            .finish()
    }
}

/// Context saved when a local daemon client got its bearer token from `$SACE_TOKEN`.
struct EnvTokenContext {
    home: PathBuf,
    token: String,
}

impl fmt::Debug for EnvTokenContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EnvTokenContext")
            .field("home", &self.home)
            .field("token", &"<redacted>")
            .finish()
    }
}

/// The managed local daemon's loopback address (`SACE_LOCAL_BIND`, else `127.0.0.1:8442`).
pub(crate) fn bind() -> Result<SocketAddr> {
    let addr = std::env::var(BIND_ENV).unwrap_or_else(|_| DEFAULT_BIND.into());
    let addr: SocketAddr = addr.parse()?;
    if !addr.ip().is_loopback() || addr.port() == 0 {
        return Err(format!("{BIND_ENV} must be a loopback address and a nonzero port").into());
    }
    Ok(addr)
}

/// `~/.sace/local-admin.token`.
pub(crate) fn admin_token_path(home: &Path) -> PathBuf {
    home.join(ADMIN_TOKEN_FILE)
}

/// The local daemon's admin token; a missing file means `sace up` has not run yet.
pub(crate) fn read_admin_token(home: &Path) -> Result<String> {
    match std::fs::read_to_string(admin_token_path(home)) {
        Ok(token) => non_empty(&token, "local-admin.token"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Err(format!("{NOT_CONNECTED} — {RUN_UP}").into())
        }
        Err(error) => Err(error.into()),
    }
}

/// The token stored in `path` (e.g. `--token-file`).
pub(crate) fn read_token_file(path: &Path) -> Result<String> {
    let token = std::fs::read_to_string(path)
        .map_err(|error| format!("cannot read the token file {}: {error}", path.display()))?;
    non_empty(&token, "the token file")
}

/// If `<home>/local-admin.token` exists with a non-empty token that differs from `env_token`,
/// return a diagnostic explaining that `$SACE_TOKEN` overrode it and how to unset it.
pub(super) fn stale_env_token_warning(home: &Path, env_token: &str) -> Option<String> {
    let admin_path = admin_token_path(home);
    let admin_token = std::fs::read_to_string(&admin_path).ok()?;
    let admin_token = admin_token.trim();
    if admin_token.is_empty() || admin_token == env_token.trim() {
        return None;
    }
    Some(format!(
        "{TOKEN_ENV} is set in the environment and overrode {}, which contains a different \
         token — unset it with `unset {TOKEN_ENV}` (sh/bash/zsh) or \
         `Remove-Item Env:{TOKEN_ENV}` (PowerShell) and retry",
        admin_path.display()
    ))
}

fn non_empty(token: &str, label: &str) -> Result<String> {
    let token = token.trim();
    if token.is_empty() {
        return Err(format!("{label} is empty").into());
    }
    Ok(token.to_string())
}

/// `explicit` (`--token`), else `$SACE_TOKEN`, else the local admin token.
fn resolve_token(home: &Path, explicit: Option<&str>) -> Result<ResolvedToken> {
    // @sace-calls resolve_token_with_env
    resolve_token_with_env(home, explicit, |key| std::env::var(key).ok())
}

fn resolve_token_with_env(
    home: &Path,
    explicit: Option<&str>,
    env: impl Fn(&str) -> Option<String>,
) -> Result<ResolvedToken> {
    if let Some(token) = explicit {
        return Ok(ResolvedToken {
            token: non_empty(token, "--token")?,
            origin: TokenOrigin::Flag,
        });
    }
    match env(TOKEN_ENV) {
        Some(token) if !token.trim().is_empty() => Ok(ResolvedToken {
            token: token.trim().to_string(),
            origin: TokenOrigin::Env,
        }),
        _ => read_admin_token(home)
            .map(|token| ResolvedToken {
                token,
                origin: TokenOrigin::LocalAdmin,
            })
            .map_err(|_| {
                format!("{NOT_CONNECTED} — no token: pass --token, set {TOKEN_ENV} or {RUN_UP}")
                    .into()
            }),
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Remote<'a> {
    pub url: Option<&'a str>,
    pub token: Option<&'a str>,
    pub ca: Option<&'a str>,
}

pub(super) const REMOTE_VALUES: [&str; 3] = ["url", "token", "ca"];

impl<'a> Remote<'a> {
    /// `--url` / `--token` / `--ca` of `options`; a `--url` must be `http(s)://`.
    pub(super) fn from_options(options: &Options<'a>) -> Result<Self> {
        let url = options.value("url");
        if let Some(url) = url
            && !(url.starts_with("http://") || url.starts_with("https://"))
        {
            return Err("--url must start with http:// or https://".into());
        }
        Ok(Self {
            url,
            token: options.value("token"),
            ca: options.value("ca"),
        })
    }
}

#[derive(Debug, Clone)]
enum Target {
    Local(SocketAddr),
    Remote(String),
}

/// A connection to one SACE daemon: the local one by default, or an explicit remote.
#[derive(Debug)]
pub(crate) struct LocalDaemonClient {
    /// Requests bounded by the regular read timeout (`GET`s, quick SGP calls).
    http: HttpClient,
    /// The same client bounded by the long read timeout (mutating REST calls, slow SGP calls).
    http_long: HttpClient,
    target: Target,
    token_hint: &'static str,
    env_token: Option<EnvTokenContext>,
    timeouts: NetTimeouts,
    /// Whether SGP pipelines get the long read timeout (see [`Self::set_long_reads`]).
    long_reads: bool,
    /// Retries of a transient failure (remote servers only; see [`super::client_net`]).
    retries: u32,
    retry_base: Duration,
}

impl LocalDaemonClient {
    /// Wrap `http` with the environment's timeouts and `target`'s retry policy.
    fn with_policy(http: HttpClient, target: Target, token_hint: &'static str) -> Self {
        let retries = match target {
            Target::Local(_) => 0,
            Target::Remote(_) => REMOTE_RETRIES,
        };
        let mut client = Self {
            http_long: http.clone(),
            http,
            target,
            token_hint,
            env_token: None,
            timeouts: NetTimeouts::from_process_env(),
            long_reads: false,
            retries,
            retry_base: RETRY_BASE,
        };
        client.apply_timeouts();
        client
    }

    fn apply_timeouts(&mut self) {
        let connect = Some(self.timeouts.connect);
        self.http.set_timeouts(connect, Some(self.timeouts.read));
        self.http_long
            .set_timeouts(connect, Some(self.timeouts.long_read));
    }

    /// Give later SGP pipelines the long read timeout (tests, commits, ...) or the regular one.
    pub(super) fn set_long_reads(&mut self, long: bool) {
        self.long_reads = long;
    }

    fn http_for(&self, long: bool) -> &HttpClient {
        if long { &self.http_long } else { &self.http }
    }

    /// Override the timeouts and retry policy (tests use short ones).
    #[cfg(test)]
    pub(super) fn with_net_policy(
        mut self,
        timeouts: NetTimeouts,
        retries: u32,
        retry_base: Duration,
    ) -> Self {
        self.timeouts = timeouts;
        self.retries = retries;
        self.retry_base = retry_base;
        self.apply_timeouts();
        self
    }

    /// Retries of a transient failure this client allows.
    #[cfg(test)]
    pub(super) fn retries(&self) -> u32 {
        self.retries
    }

    /// Run `op`, retrying a transient failure up to `self.retries` times; `idempotent` allows
    /// retrying a request that may already have reached the server.
    async fn retrying<T, F>(
        &self,
        idempotent: bool,
        mut op: impl FnMut() -> F,
    ) -> std::result::Result<T, HttpClientError>
    where
        F: Future<Output = std::result::Result<T, HttpClientError>>,
    {
        let mut attempt = 0;
        loop {
            let outcome = op().await;
            match &outcome {
                Err(error)
                    if attempt < self.retries
                        && classify(error).is_some_and(|kind| should_retry(kind, idempotent)) =>
                {
                    tokio::time::sleep(retry_delay(self.retry_base, attempt)).await;
                    attempt += 1;
                }
                _ => return outcome,
            }
        }
    }

    /// The local daemon with its admin token, for the REST API under `/v1/repos`.
    pub(super) fn local(home: &Path) -> Result<Self> {
        Self::local_with_token(&read_admin_token(home)?, None)
    }

    /// The local daemon with `token`; `repo` selects that repository's SGP endpoint.
    pub(super) fn local_with_token(token: &str, repo: Option<&str>) -> Result<Self> {
        Self::at(bind()?, token, repo)
    }

    pub(super) fn at(addr: SocketAddr, token: &str, repo: Option<&str>) -> Result<Self> {
        let path = repo.map_or_else(
            || "/v1/repos".into(),
            |repo| format!("/v1/repos/{repo}/sgp"),
        );
        let http = HttpClient::try_from(HttpClientConfig {
            endpoint_url: format!("http://{addr}{path}"),
            bearer_token: token.trim().to_string(),
            ca_pem: None,
            max_retries: 0,
        })?;
        Ok(Self::with_policy(
            http,
            Target::Local(addr),
            "run `sace up` in this repository to refresh local-admin.token",
        ))
    }

    /// `--url` (else the local daemon) with `--token`, `$SACE_TOKEN` or the local admin token.
    pub(super) fn connect(home: &Path, remote: &Remote<'_>) -> Result<Self> {
        // @sace-calls with_token_origin
        let resolved = resolve_token(home, remote.token)?;
        let Some(url) = remote.url else {
            return Ok(
                Self::local_with_token(&resolved.token, None)?.with_token_origin(home, &resolved)
            );
        };
        let mut client = Self::remote(
            &format!("{}/v1/repos", url.trim_end_matches('/')),
            &resolved.token,
            remote.ca.map(PathBuf::from),
        )?;
        client.target = Target::Remote(url.trim_end_matches('/').to_string());
        Ok(client)
    }

    /// The server at `url` (an origin or an endpoint URL) with `token`; `ca` verifies HTTPS.
    pub(super) fn remote(url: &str, token: &str, ca: Option<PathBuf>) -> Result<Self> {
        let http = HttpClient::try_from(HttpClientConfig {
            endpoint_url: url.to_string(),
            bearer_token: token.trim().to_string(),
            ca_pem: ca,
            max_retries: 0,
        })?;
        Ok(Self::with_policy(
            http,
            Target::Remote(url.to_string()),
            "check --token or SACE_TOKEN",
        ))
    }

    /// The HTTPS server at `url` whose leaf certificate has SHA-256 `fingerprint`.
    pub(super) fn pinned(url: &str, token: &str, fingerprint: [u8; 32]) -> Result<Self> {
        Ok(Self::with_policy(
            HttpClient::new_pinned(url, token.into(), fingerprint)?,
            Target::Remote(url.to_string()),
            "ask for a new `sace share` invitation",
        ))
    }

    /// Use `--token-file` as the remedy in a `401` message.
    pub(super) fn with_token_file_hint(mut self) -> Self {
        self.token_hint = "check --token-file";
        self
    }

    /// Apply the right `401 Unauthorized` hint and, for `$SACE_TOKEN`, record `home` so a local
    /// `401` can warn when `local-admin.token` holds a different token.
    pub(super) fn with_token_origin(mut self, home: &Path, resolved: &ResolvedToken) -> Self {
        match resolved.origin {
            TokenOrigin::Flag => {
                self.token_hint = "check --token or SACE_TOKEN";
            }
            TokenOrigin::TokenFile => {
                self.token_hint = "check --token-file";
            }
            TokenOrigin::Env => {
                self.token_hint = "check --token or SACE_TOKEN";
                self.env_token = Some(EnvTokenContext {
                    home: home.to_path_buf(),
                    token: resolved.token.trim().to_string(),
                });
            }
            TokenOrigin::LocalAdmin => {}
        }
        self
    }

    /// `GET path`; a non-2xx reply becomes `<status>: <error.message>`.
    pub(super) async fn get(&self, path: &str) -> Result<Value> {
        self.request(path, None).await
    }

    /// `DELETE path`; a non-2xx reply becomes `<status>: <error.message>`.
    pub(super) async fn delete(&self, path: &str) -> Result<Value> {
        let deleted = self
            .retrying(false, || self.http_long.delete_json(path))
            .await;
        let (status, reply) = match deleted {
            Ok(reply) => reply,
            Err(HttpClientError::Status { status, body, .. }) => {
                (StatusCode::from_u16(status)?, Value::String(body))
            }
            Err(error) => return Err(self.translate(error, true)),
        };
        if status == StatusCode::UNAUTHORIZED {
            return Err(self.unauthorized());
        }
        if status.is_success() {
            Ok(reply)
        } else {
            Err(refusal(status, &reply))
        }
    }

    /// `POST body` to `path`; a non-2xx reply becomes `<status>: <error.message>`.
    pub(super) async fn post(&self, path: &str, body: &Value) -> Result<Value> {
        self.request(path, Some(body)).await
    }

    /// Like [`Self::post`], but `404 Not Found` (an older daemon without the route) is `None`.
    pub(super) async fn post_if_found(&self, path: &str, body: &Value) -> Result<Option<Value>> {
        match self.exchange(path, Some(body)).await? {
            (StatusCode::NOT_FOUND, _) => Ok(None),
            (status, reply) if status.is_success() => Ok(Some(reply)),
            (status, reply) => Err(refusal(status, &reply)),
        }
    }

    /// Like [`Self::get`], but `None` when `path` is gone or not the caller's (404, 410, 403).
    pub(super) async fn get_if_available(&self, path: &str) -> Result<Option<Value>> {
        match self.exchange(path, None).await? {
            (StatusCode::NOT_FOUND | StatusCode::GONE | StatusCode::FORBIDDEN, _) => Ok(None),
            (status, reply) if status.is_success() => Ok(Some(reply)),
            (status, reply) => Err(refusal(status, &reply)),
        }
    }

    async fn request(&self, path: &str, body: Option<&Value>) -> Result<Value> {
        match self.exchange(path, body).await? {
            (status, reply) if status.is_success() => Ok(reply),
            (status, reply) => Err(refusal(status, &reply)),
        }
    }

    /// The repository listing (`GET /v1/repos`), failing fast if the daemon hangs.
    pub(super) async fn probe(&self) -> Result<Value> {
        // Winsock may take over two seconds to refuse a closed loopback port.
        let timeout = match self.target {
            Target::Local(addr) if cfg!(windows) && addr.ip().is_loopback() => {
                Duration::from_secs(5)
            }
            _ => PROBE_TIMEOUT,
        };
        self.probe_within(timeout).await
    }

    async fn probe_within(&self, timeout: Duration) -> Result<Value> {
        tokio::time::timeout(timeout, self.get("/v1/repos"))
            .await
            .map_err(|_| self.unresponsive())?
    }

    /// Whether the daemon answers the repository listing within `timeout`.
    pub(super) async fn is_live(&self, timeout: Duration) -> bool {
        self.probe_within(timeout).await.is_ok()
    }

    /// `explicit` if registered, else the repository containing the current directory, else the
    /// only registered one.
    pub(super) async fn repo(&self, explicit: Option<&str>) -> Result<String> {
        let listing = self.get("/v1/repos").await?;
        Ok(super::select_repo(&listing, explicit)?.to_string())
    }

    /// `POST` one SGP pipeline directly to the configured `/v1/repos/{repo}/sgp` endpoint.
    pub(super) async fn post_sgp(
        &self,
        pipeline: &Value,
        session_id: Option<&str>,
        idempotency_key: Option<&str>,
        client_name: Option<&str>,
    ) -> Result<(StatusCode, HeaderMap, Value)> {
        // Never retried once the pipeline may have reached the server (it may mutate).
        let (status, headers, reply) = self
            .retrying(false, || {
                self.http_for(self.long_reads).post_sgp(
                    pipeline,
                    session_id,
                    idempotency_key,
                    client_name,
                )
            })
            .await
            .map_err(|error| self.translate(error, self.long_reads))?;
        if status == StatusCode::UNAUTHORIZED {
            return Err(self.unauthorized());
        }
        Ok((status, headers, reply))
    }

    async fn exchange(&self, path: &str, body: Option<&Value>) -> Result<(StatusCode, Value)> {
        // A `GET` (no body) is read-only and may be retried after a mid-request failure.
        let outcome = self
            .retrying(body.is_none(), || {
                self.http_for(body.is_some()).request_json(path, body)
            })
            .await;
        let (status, reply) = match outcome {
            Ok(reply) => reply,
            Err(HttpClientError::Status { status, body, .. }) => {
                (StatusCode::from_u16(status)?, Value::String(body))
            }
            Err(error) => return Err(self.translate(error, body.is_some())),
        };
        if status == StatusCode::UNAUTHORIZED {
            return Err(self.unauthorized());
        }
        Ok((status, reply))
    }

    /// A friendly error for `error`; `long` = the request had the long read timeout.
    fn translate(
        &self,
        error: HttpClientError,
        long: bool,
    ) -> Box<dyn std::error::Error + Send + Sync> {
        if let HttpClientError::Status { status: 401, .. } = error {
            return self.unauthorized();
        }
        match classify(&error) {
            Some(kind) => Box::new(NetError {
                kind,
                message: self.describe(kind, long),
            }),
            None => error.into(),
        }
    }

    /// A friendly message for a transport failure of `kind` (no raw OS error text).
    fn describe(&self, kind: FailureKind, long: bool) -> String {
        let (read, env) = if long {
            (human(self.timeouts.long_read), LONG_READ_TIMEOUT_ENV)
        } else {
            (human(self.timeouts.read), READ_TIMEOUT_ENV)
        };
        match (&self.target, kind) {
            (Target::Local(_), FailureKind::NotSent { timed_out: true }) => {
                self.unresponsive().to_string()
            }
            (Target::Local(addr), FailureKind::NotSent { timed_out: false }) => {
                format!("{NOT_CONNECTED} — local daemon is not running at {addr}; {RUN_UP}")
            }
            (Target::Local(addr), FailureKind::MaybeSent { timed_out: true }) => format!(
                "the local daemon at {addr} did not answer within {read} (raise ${env} \
                 for slower operations)"
            ),
            (Target::Local(addr), _) => {
                format!("{NOT_CONNECTED} — local daemon at {addr} dropped the connection; {RUN_UP}")
            }
            (Target::Remote(url), FailureKind::TlsRejected(problem)) => format!(
                "cannot verify the SACE server at {url}: {}; or run `sace connect` / ask for a \
                 new invitation (not retried)",
                cert_advice(problem)
            ),
            (Target::Remote(url), FailureKind::NotSent { timed_out: true }) => format!(
                "cannot reach the SACE server at {url}: connecting timed out after {}; check \
                 the address, network and that the server is running",
                human(self.timeouts.connect)
            ),
            (Target::Remote(url), FailureKind::NotSent { timed_out: false }) => format!(
                "cannot reach the SACE server at {url}; check the address and that the server is \
                 running"
            ),
            (Target::Remote(url), FailureKind::MaybeSent { timed_out: true }) => format!(
                "the SACE server at {url} did not answer within {read} (raise ${env} for \
                 slower operations)"
            ),
            (Target::Remote(url), FailureKind::MaybeSent { timed_out: false }) => format!(
                "the SACE server at {url} dropped the connection; check the server log and retry"
            ),
        }
    }

    fn unresponsive(&self) -> Box<dyn std::error::Error + Send + Sync> {
        match &self.target {
            Target::Local(addr) => {
                format!("{NOT_CONNECTED} — local daemon at {addr} did not respond; {RUN_UP}")
            }
            Target::Remote(url) => format!("the SACE server at {url} did not respond"),
        }
        .into()
    }

    fn unauthorized(&self) -> Box<dyn std::error::Error + Send + Sync> {
        // @sace-calls stale_env_token_warning
        let hint = self.token_hint;
        match &self.target {
            Target::Local(addr) => {
                if let Some(ctx) = &self.env_token
                    && let Some(warning) = stale_env_token_warning(&ctx.home, &ctx.token)
                {
                    return format!(
                        "{NOT_CONNECTED} — the local daemon at {addr} rejected the token \
                         (401 Unauthorized); {warning}"
                    )
                    .into();
                }
                format!(
                    "{NOT_CONNECTED} — the local daemon at {addr} rejected the token \
                     (401 Unauthorized); {hint}"
                )
            }
            Target::Remote(url) => {
                format!("the SACE server at {url} rejected the token (401 Unauthorized); {hint}")
            }
        }
        .into()
    }
}

/// `12s`, or `250ms` under a second.
fn human(duration: Duration) -> String {
    if duration < Duration::from_secs(1) {
        format!("{}ms", duration.as_millis())
    } else {
        format!("{}s", duration.as_secs())
    }
}

/// `<status>: <error.message>` of a non-2xx reply.
fn refusal(status: StatusCode, reply: &Value) -> Box<dyn std::error::Error + Send + Sync> {
    let message = reply
        .pointer("/error/message")
        .and_then(Value::as_str)
        .or_else(|| reply.as_str().filter(|text| !text.trim().is_empty()))
        .unwrap_or("request failed");
    format!("{status}: {message}").into()
}

#[cfg(test)]
mod stale_token_tests {
    use super::{
        LocalDaemonClient, ResolvedToken, TokenOrigin, admin_token_path, resolve_token_with_env,
        stale_env_token_warning,
    };
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use http::StatusCode;
    use serde_json::json;
    use std::net::SocketAddr;
    use std::path::PathBuf;

    type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

    fn scratch_home(tag: &str) -> std::io::Result<PathBuf> {
        let home =
            std::env::temp_dir().join(format!("sace-stale-tok-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home)?;
        Ok(home)
    }

    fn tok(token: &str, origin: TokenOrigin) -> ResolvedToken {
        ResolvedToken {
            token: token.into(),
            origin,
        }
    }

    async fn unauthorized_stub() -> std::io::Result<SocketAddr> {
        let reject = || async {
            (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": { "message": "invalid token" } })),
            )
        };
        let app = Router::new()
            .route("/v1/repos", get(reject))
            .route("/v1/repos/demo/sgp", post(reject));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        tokio::spawn(async move { axum::serve(listener, app).await });
        Ok(addr)
    }

    #[tokio::test]
    async fn stale_sace_token_overriding_local_admin_token_warns_on_401() -> TestResult {
        let addr = unauthorized_stub().await?;
        let home = scratch_home("override")?;
        std::fs::write(admin_token_path(&home), "fresh-admin-secret\n")?;
        let resolved = tok("stale-env-secret", TokenOrigin::Env);
        assert!(!format!("{resolved:?}").contains("stale-env-secret"));
        let rest_client =
            LocalDaemonClient::at(addr, &resolved.token, None)?.with_token_origin(&home, &resolved);
        assert!(!format!("{rest_client:?}").contains("stale-env-secret"));
        let rest_msg = rest_client
            .get("/v1/repos")
            .await
            .err()
            .ok_or("401")?
            .to_string();
        for needle in [
            "401 Unauthorized",
            "SACE_TOKEN",
            "overrode",
            "local-admin.token",
            "unset SACE_TOKEN",
            "Remove-Item Env:SACE_TOKEN",
        ] {
            assert!(rest_msg.contains(needle), "missing `{needle}`: {rest_msg}");
        }
        assert!(!rest_msg.contains("stale-env-secret") && !rest_msg.contains("fresh-admin-secret"));
        let sgp_client = LocalDaemonClient::at(addr, &resolved.token, Some("demo"))?
            .with_token_origin(&home, &resolved);
        let sgp_msg = sgp_client
            .post_sgp(&json!({ "steps": [{ "op": "head" }] }), None, None, None)
            .await
            .err()
            .ok_or("401 on sgp")?
            .to_string();
        assert_eq!(sgp_msg, rest_msg);
        let _ = std::fs::remove_dir_all(&home);
        Ok(())
    }

    #[tokio::test]
    async fn stale_sace_token_warning_skips_matching_missing_flag_and_remote() -> TestResult {
        let addr = unauthorized_stub().await?;
        let home = scratch_home("no-override")?;
        std::fs::write(admin_token_path(&home), "same-token\n")?;
        let missing = scratch_home("missing")?;
        let empty = scratch_home("empty")?;
        std::fs::write(admin_token_path(&empty), "  \n")?;
        assert_eq!(stale_env_token_warning(&home, " same-token "), None);
        assert_eq!(stale_env_token_warning(&missing, "stale-env"), None);
        assert_eq!(stale_env_token_warning(&empty, "stale-env"), None);

        let matching = tok("same-token", TokenOrigin::Env);
        let env_tok = tok("stale-env", TokenOrigin::Env);
        let flag_tok = tok("flag-tok", TokenOrigin::Flag);
        let url = format!("http://{addr}");
        let cases = [
            LocalDaemonClient::at(addr, &matching.token, None)?.with_token_origin(&home, &matching),
            LocalDaemonClient::at(addr, &env_tok.token, None)?
                .with_token_origin(&missing, &env_tok),
            LocalDaemonClient::at(addr, &flag_tok.token, None)?.with_token_origin(&home, &flag_tok),
            LocalDaemonClient::remote(&url, &env_tok.token, None)?
                .with_token_origin(&home, &env_tok),
        ];
        for client in cases {
            let msg = client
                .get("/v1/repos")
                .await
                .err()
                .ok_or("401")?
                .to_string();
            assert!(
                !msg.contains("overrode") && !msg.contains("unset SACE_TOKEN"),
                "{msg}"
            );
        }
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&missing);
        let _ = std::fs::remove_dir_all(&empty);
        Ok(())
    }

    #[test]
    fn resolve_token_with_env_tracks_origin_and_precedence() -> TestResult {
        let home = scratch_home("precedence")?;
        std::fs::write(admin_token_path(&home), "admin-tok\n")?;
        let flag = resolve_token_with_env(&home, Some(" flag "), |_| Some("env".into()))?;
        assert_eq!(
            (flag.token.as_str(), flag.origin),
            ("flag", TokenOrigin::Flag)
        );
        let env = resolve_token_with_env(&home, None, |_| Some(" env \n".into()))?;
        assert_eq!((env.token.as_str(), env.origin), ("env", TokenOrigin::Env));
        let admin = resolve_token_with_env(&home, None, |_| Some("  ".into()))?;
        assert_eq!(
            (admin.token.as_str(), admin.origin),
            ("admin-tok", TokenOrigin::LocalAdmin)
        );
        let _ = std::fs::remove_dir_all(&home);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{LocalDaemonClient, Remote, Target, read_admin_token, resolve_token};
    use axum::Json;
    use axum::Router;
    use axum::routing::{get, post};
    use http::StatusCode;
    use serde_json::json;
    use std::net::SocketAddr;
    use std::time::Duration;

    type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

    fn dead_addr() -> std::io::Result<SocketAddr> {
        std::net::TcpListener::bind("127.0.0.1:0")?.local_addr()
    }

    async fn stub_daemon() -> std::io::Result<SocketAddr> {
        let app = Router::new()
            .route(
                "/v1/repos",
                get(|| async {
                    (
                        StatusCode::UNAUTHORIZED,
                        Json(json!({ "error": { "message": "invalid token" } })),
                    )
                }),
            )
            .route(
                "/v1/repos/boom",
                post(|| async {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({ "error": { "message": "disk full" } })),
                    )
                }),
            )
            .route(
                "/v1/repos/plain",
                get(|| async { (StatusCode::UNAUTHORIZED, "nope") }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        tokio::spawn(async move { axum::serve(listener, app).await });
        Ok(addr)
    }

    fn assert_friendly(message: &str) {
        for raw in ["transport", "os error", "Connection refused", "connect 127"] {
            assert!(!message.contains(raw), "raw `{raw}` leaked: {message}");
        }
    }

    #[tokio::test]
    async fn refused_connection_says_the_local_daemon_is_not_running() -> TestResult {
        let addr = dead_addr()?;
        let client = LocalDaemonClient::at(addr, "tok", None)?;
        for error in [
            client.get("/v1/repos").await.err(),
            client.post("/v1/repos/new", &json!({})).await.err(),
            client
                .post_if_found("/v1/repos/x/git/pr", &json!({}))
                .await
                .err(),
            client.probe().await.err(),
            client.repo(None).await.err(),
        ] {
            let message = error.ok_or("expected a refused connection")?.to_string();
            assert_eq!(
                message,
                format!(
                    "not connected to SACE — local daemon is not running at {addr}; run `sace up` \
                     in this repository first"
                )
            );
            assert_friendly(&message);
        }
        assert!(!client.is_live(Duration::from_secs(1)).await);
        let sgp = LocalDaemonClient::at(addr, "tok", Some("demo"))?;
        let message = sgp
            .post_sgp(&json!({ "steps": [{ "op": "head" }] }), None, None, None)
            .await
            .err()
            .ok_or("expected a refused connection")?
            .to_string();
        assert!(message.starts_with("not connected to SACE — local daemon is not running"));
        Ok(())
    }

    #[tokio::test]
    async fn refused_remote_names_the_server_without_raw_errors() -> TestResult {
        let url = format!("http://{}", dead_addr()?);
        let client = LocalDaemonClient::remote(&url, "tok", None)?;
        let message = client
            .get("/v1/repos")
            .await
            .err()
            .ok_or("expected a refused connection")?
            .to_string();
        assert_eq!(
            message,
            format!(
                "cannot reach the SACE server at {url}; check the address and that the server is \
                 running"
            )
        );
        assert_friendly(&message);
        Ok(())
    }

    #[tokio::test]
    async fn silent_daemon_is_reported_as_unresponsive() -> TestResult {
        let silent = std::net::TcpListener::bind("127.0.0.1:0")?;
        let addr = silent.local_addr()?;
        let client = LocalDaemonClient::at(addr, "tok", None)?;
        let message = client
            .probe_within(Duration::from_millis(200))
            .await
            .err()
            .ok_or("expected a timeout")?
            .to_string();
        assert_eq!(
            message,
            format!(
                "not connected to SACE — local daemon at {addr} did not respond; run `sace up` in \
                 this repository first"
            )
        );
        drop(silent);
        Ok(())
    }

    #[tokio::test]
    async fn unauthorized_and_refusals_are_translated() -> TestResult {
        let addr = stub_daemon().await?;
        let client = LocalDaemonClient::at(addr, "stale", None)?;
        let expected = format!(
            "not connected to SACE — the local daemon at {addr} rejected the token \
             (401 Unauthorized); run `sace up` in this repository to refresh local-admin.token"
        );
        for path in ["/v1/repos", "/v1/repos/plain"] {
            let message = client.get(path).await.err().ok_or("expected 401")?;
            assert_eq!(message.to_string(), expected, "{path}");
        }
        let message = client.post("/v1/repos/boom", &json!({})).await.err();
        assert_eq!(
            message.ok_or("expected 500")?.to_string(),
            "500 Internal Server Error: disk full"
        );
        assert_eq!(
            client
                .post_if_found("/v1/repos/missing", &json!({}))
                .await?,
            None
        );

        let url = format!("http://{addr}");
        let remote = LocalDaemonClient::remote(&url, "stale", None)?.with_token_file_hint();
        let message = remote.get("/v1/repos").await.err().ok_or("expected 401")?;
        assert_eq!(
            message.to_string(),
            format!(
                "the SACE server at {url} rejected the token (401 Unauthorized); check --token-file"
            )
        );
        Ok(())
    }

    #[test]
    fn missing_tokens_are_friendly_and_flags_win() -> TestResult {
        let home = std::env::temp_dir().join(format!("sace-client-{}", std::process::id()));
        let message = read_admin_token(&home)
            .err()
            .ok_or("expected a missing token")?;
        assert_eq!(
            message.to_string(),
            "not connected to SACE — run `sace up` in this repository first"
        );
        assert_eq!(resolve_token(&home, Some(" tok \n"))?.token, "tok");
        assert!(resolve_token(&home, Some("  ")).is_err());
        Ok(())
    }

    #[test]
    fn remote_option_targets_the_url_origin() -> TestResult {
        let home = std::env::temp_dir();
        let remote = Remote {
            url: Some("http://127.0.0.1:9/"),
            token: Some("tok"),
            ca: None,
        };
        let client = LocalDaemonClient::connect(&home, &remote)?;
        assert!(matches!(&client.target, Target::Remote(url) if url == "http://127.0.0.1:9"));
        Ok(())
    }
}
