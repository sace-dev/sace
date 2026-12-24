use super::super::client::LocalDaemonClient;
use super::super::{Result, client, client_net};
use super::args::{Global, Parsed, usage};
use super::followed_ref;
use super::progress::{is_long_running, send_with_progress};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// `--session` fallback: an explicit per-shell session key.
const SESSION_ENV: &str = "SACE_SGP_SESSION";

/// `--session` fallback after [`SESSION_ENV`]: the Claude Code session running this shell.
const CLAUDE_SESSION_ENV: &str = "CLAUDE_SESSION_ID";

/// Directory (under the sace home) holding one sticky-session file per session key.
const SESSIONS_DIR: &str = "sgp-sessions";

/// `--session` > `$SACE_SGP_SESSION` > `$CLAUDE_SESSION_ID` > `default` (empty values skipped).
pub(super) fn session_key(explicit: Option<&str>, env: impl Fn(&str) -> Option<String>) -> String {
    explicit
        .map(str::to_string)
        .into_iter()
        .chain(env(SESSION_ENV))
        .chain(env(CLAUDE_SESSION_ENV))
        .map(|key| key.trim().to_string())
        .find(|key| !key.is_empty())
        .unwrap_or_else(|| "default".to_string())
}

/// Lowercase hex SHA-256 of `origin \0 repo \0 session_key`: the sticky-session file stem.
pub(super) fn session_digest(origin: &str, repo: &str, key: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(origin.as_bytes());
    hasher.update([0]);
    hasher.update(repo.as_bytes());
    hasher.update([0]);
    hasher.update(key.as_bytes());
    let mut hex = String::with_capacity(64);
    let digest = hasher.finalize();
    for byte in digest.as_slice() {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// `<home>/sgp-sessions/<sha256(origin \0 repo \0 key)>.json`.
pub(super) fn session_path(home: &Path, origin: &str, repo: &str, key: &str) -> PathBuf {
    home.join(SESSIONS_DIR)
        .join(format!("{}.json", session_digest(origin, repo, key)))
}

/// What one sticky session remembers between invocations. `tx_id` and `repo_id` are read by
/// `sgp hook-guard` to detect an open transaction for the hook's repository.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct SessionState {
    pub(super) session_id: Option<String>,
    pub(super) protocol_version: Option<String>,
    pub(super) tx_id: Option<u64>,
    pub(super) ref_name: Option<String>,
    /// The followed branch that was deleted, until a command names another: no write goes to
    /// `main` meanwhile ([`followed_ref::refuse_write`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) lost_ref: Option<String>,
    pub(super) repo_id: String,
    pub(super) origin: String,
    pub(super) session_key: String,
    pub(super) updated_at_ms: u64,
}

impl SessionState {
    /// The state saved at `path`; a missing or unreadable file starts a fresh session.
    pub(super) fn load(path: &Path) -> Option<Self> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
            Err(error) => {
                eprintln!("sgp: warning: ignoring {}: {error}", path.display());
                return None;
            }
        };
        match serde_json::from_slice(&bytes) {
            Ok(state) => Some(state),
            Err(error) => {
                eprintln!("sgp: warning: ignoring corrupt {}: {error}", path.display());
                None
            }
        }
    }

    /// Write the state atomically, owner-only (`0600`).
    pub(super) fn save(&mut self, path: &Path) -> Result<()> {
        self.updated_at_ms = now_ms();
        super::super::write_private(path, &serde_json::to_vec_pretty(self)?)
    }

    /// Whether `payload` runs outside the saved transaction: in one that it names itself
    /// (`--tx`), or, when a pipeline names only its branch, in a new one. Nothing about such a
    /// one-off is remembered; `sgp tx adopt` switches transactions.
    fn is_one_off(&self, payload: &Value) -> bool {
        let sent = payload.pointer("/tx/tx_id").and_then(Value::as_u64);
        (sent.is_some() || self.tx_id.is_some()) && sent != self.tx_id
    }

    /// What to say when `payload` opened the transaction `opened` next to the saved one.
    // @sace-calls is_one_off
    fn opened_beside(&self, payload: &Value, opened: u64) -> Option<String> {
        let sent = payload.pointer("/tx/tx_id").and_then(Value::as_u64);
        let own = self.tx_id?;
        (sent.is_none() && own != opened && self.is_one_off(payload)).then(|| {
            format!(
                "sgp: the pipeline names its own branch, so it ran in the new tx {opened} and not in tx {own}, which stays this session's; use `--tx {opened}` or `sgp tx adopt {opened}` to go on with the new one"
            )
        })
    }

    /// Record what a pipeline reply says about the transaction and branch. A reply only clears
    /// the saved `tx_id` when the request ran in that transaction.
    pub(super) fn absorb(&mut self, payload: &Value, body: &Value, record_ref: bool) {
        // @sace-calls is_one_off
        if self.is_one_off(payload) {
            return;
        }
        let result = &body["result"];
        match result["tx_alive"].as_bool() {
            Some(true) => {
                if let Some(id) = result["tx_id"].as_u64() {
                    self.tx_id = Some(id);
                }
            }
            Some(false) => {
                let sent = payload.pointer("/tx/tx_id").and_then(Value::as_u64);
                if sent.is_some() && sent == self.tx_id {
                    self.tx_id = None;
                }
            }
            None => {}
        }
        if record_ref && let Some(ref_name) = payload.pointer("/tx/ref").and_then(Value::as_str) {
            self.ref_name = Some(ref_name.to_string());
        }
    }
}

fn now_ms() -> u64 {
    use sace_engine::Clock as _;
    sace_sgp::SystemClock.now_ms()
}

/// Starting JSON-RPC request id for this CLI process.
///
/// The HTTP proxy hashes `(session_id, id, params)` into `Idempotency-Key`, so resetting `id` to
/// `1` on every `sgp` invocation would cause the server to replay stale responses for repeated
/// commands (`sgp diff`, `sgp test`, `sgp read`) within a sticky session. Seeding from wall time,
/// process id, and an atomic counter keeps sequential and concurrent invocations distinct while
/// staying inside IEEE-754 safe integer range (`1..=2^53-1`).
pub(super) fn fresh_request_id() -> u64 {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    const MAX_SAFE_ID: u64 = (1u64 << 53) - 1;

    let mut hasher = Sha256::new();
    hasher.update(now_ms().to_le_bytes());
    hasher.update(std::process::id().to_le_bytes());
    hasher.update(
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            .to_le_bytes(),
    );
    let digest = hasher.finalize();
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&digest[..8]);
    (u64::from_le_bytes(bytes) & MAX_SAFE_ID).max(1)
}

/// How to (re)build a client for the repository's SGP endpoint.
#[derive(Debug, Clone)]
enum Endpoint {
    Local {
        token: client::ResolvedToken,
        home: PathBuf,
        repo: String,
    },
    Remote {
        url: String,
        token: String,
        ca: Option<PathBuf>,
    },
}

impl Endpoint {
    pub(super) fn client(&self) -> Result<LocalDaemonClient> {
        match self {
            Self::Local { token, home, repo } => Ok(LocalDaemonClient::local_with_token(
                &token.token,
                Some(repo),
            )?
            .with_token_origin(home, token)),
            Self::Remote { url, token, ca } => {
                Ok(LocalDaemonClient::remote(url, token, ca.clone())?.with_token_file_hint())
            }
        }
    }
}

/// The resolved server, repository and endpoint of one invocation.
#[derive(Debug)]
pub(super) struct Target {
    endpoint: Endpoint,
    pub(super) origin: String,
    pub(super) repo: String,
}

impl Target {
    /// REST API client pointing at this target's server origin with the resolved token.
    pub(super) fn api_client(&self) -> Result<LocalDaemonClient> {
        match &self.endpoint {
            Endpoint::Local { token, home, .. } => {
                Ok(LocalDaemonClient::local_with_token(&token.token, None)?
                    .with_token_origin(home, token))
            }
            Endpoint::Remote { token, ca, .. } => {
                Ok(LocalDaemonClient::remote(&self.origin, token, ca.clone())?
                    .with_token_file_hint())
            }
        }
    }

    #[cfg(test)]
    pub(super) fn for_test(origin: String, repo: String, token: String) -> Self {
        Self {
            endpoint: Endpoint::Remote {
                url: format!("{origin}/v1/repos/{repo}/sgp"),
                token,
                ca: None,
            },
            origin,
            repo,
        }
    }
}

/// `--token`, else `--token-file`, else a non-empty `$SACE_TOKEN`.
pub(super) fn explicit_token(
    global: &Global,
    env: impl Fn(&str) -> Option<String>,
) -> Result<Option<client::ResolvedToken>> {
    if let Some(token) = &global.token {
        let token = token.trim();
        if token.is_empty() {
            return Err(usage("--token is empty"));
        }
        return Ok(Some(client::ResolvedToken {
            token: token.to_string(),
            origin: client::TokenOrigin::Flag,
        }));
    }
    if let Some(path) = &global.token_file {
        return Ok(Some(client::ResolvedToken {
            token: client::read_token_file(Path::new(path))?,
            origin: client::TokenOrigin::TokenFile,
        }));
    }
    Ok(env(client::TOKEN_ENV)
        .map(|token| token.trim().to_string())
        .filter(|token| !token.is_empty())
        .map(|token| client::ResolvedToken {
            token,
            origin: client::TokenOrigin::Env,
        }))
}

/// `scheme://authority` of `server`, and the repository named by a `/v1/repos/<id>/sgp` path.
pub(super) fn split_server(server: &str) -> Result<(String, Option<String>)> {
    let uri: http::Uri = server
        .parse()
        .map_err(|_| usage(format!("--server `{server}` is not a URL")))?;
    let scheme = uri
        .scheme_str()
        .filter(|scheme| matches!(*scheme, "http" | "https"))
        .ok_or_else(|| usage("--server must start with http:// or https://"))?;
    let authority = uri
        .authority()
        .ok_or_else(|| usage("--server needs a host"))?;
    let origin = format!("{scheme}://{authority}");
    if let Some(id) = uri
        .path()
        .strip_prefix("/v1/repos/")
        .and_then(|path| path.strip_suffix("/sgp"))
    {
        return Ok((origin, Some(id.to_string())));
    }
    if !matches!(uri.path(), "" | "/") || uri.query().is_some() {
        return Err(usage(
            "--server must be a server origin or a repository SGP URL",
        ));
    }
    Ok((origin, None))
}

/// Resolve where this invocation goes. Without `--server`, the local daemon is started first
/// when it is down; a remote `--server` is never started.
pub(super) async fn resolve_target(home: &Path, global: &Global) -> Result<Target> {
    let token = explicit_token(global, |name| std::env::var(name).ok())?;
    if let Some(server) = &global.server {
        let token = token
            .ok_or_else(|| usage("--server needs --token, --token-file or $SACE_TOKEN"))?
            .token;
        let (origin, url_repo) = split_server(server)?;
        let ca = std::env::var_os("SACE_CA_PEM").map(PathBuf::from);
        if let (Some(url_repo), Some(repo)) = (&url_repo, &global.repo)
            && url_repo != repo
        {
            return Err(usage("--repo must match the repository in --server"));
        }
        let repo = match url_repo.or_else(|| global.repo.clone()) {
            Some(repo) => repo,
            None => {
                LocalDaemonClient::remote(&origin, &token, ca.clone())?
                    .with_token_file_hint()
                    .repo(None)
                    .await?
            }
        };
        crate::registry::validate_repo_id(&repo)?;
        return Ok(Target {
            endpoint: Endpoint::Remote {
                url: format!("{origin}/v1/repos/{repo}/sgp"),
                token,
                ca,
            },
            origin,
            repo,
        });
    }
    let api = super::super::daemon::ensure_local_started(home).await?;
    let repo = match &global.repo {
        Some(repo) => repo.clone(),
        None => api.repo(None).await?,
    };
    crate::registry::validate_repo_id(&repo)?;
    let token = match token {
        Some(resolved) => resolved,
        None => client::ResolvedToken {
            token: client::read_admin_token(home)?,
            origin: client::TokenOrigin::LocalAdmin,
        },
    };
    Ok(Target {
        endpoint: Endpoint::Local {
            token,
            home: home.to_path_buf(),
            repo: repo.clone(),
        },
        origin: format!("http://{}", client::bind()?),
        repo,
    })
}

/// A sticky SGP session on one repository endpoint.
#[derive(Debug)]
pub(super) struct SgpSession {
    endpoint: Endpoint,
    client: LocalDaemonClient,
    pub(super) state: SessionState,
    path: PathBuf,
    next_id: u64,
    /// Whether the command names its branch itself.
    pub(super) names_ref: bool,
}

impl SgpSession {
    /// Load the saved sticky session state for `(origin, repo, key)` with zero handshake.
    pub(super) fn open(home: &Path, target: Target, key: &str) -> Result<Self> {
        let path = session_path(home, &target.origin, &target.repo, key);
        let mut state = SessionState::load(&path).unwrap_or_else(|| SessionState {
            repo_id: target.repo.clone(),
            origin: target.origin.clone(),
            session_key: key.to_string(),
            ..SessionState::default()
        });
        if state.session_id.as_deref().is_none_or(str::is_empty) {
            state.session_id = Some(key.to_string());
        }
        Ok(Self {
            client: target.endpoint.client()?,
            endpoint: target.endpoint,
            state,
            path,
            names_ref: false,
            next_id: fresh_request_id(),
        })
    }

    fn next_id(&mut self) -> u64 {
        const MAX_SAFE_ID: u64 = (1u64 << 53) - 1;
        let id = self.next_id;
        self.next_id = if id >= MAX_SAFE_ID { 1 } else { id + 1 };
        id
    }

    /// POST the pipeline `build` makes from the current state directly to `/v1/repos/{repo}/sgp`.
    pub(super) async fn call(
        &mut self,
        build: &dyn Fn(&SessionState) -> Result<Value>,
        record_tx: bool,
        record_ref: bool,
        allow_retry_without_tx: bool,
        command: &str,
    ) -> Result<(Value, bool)> {
        let _ = &self.endpoint;
        // One attempt each to lose a transaction and a followed branch, and one to succeed.
        for attempt in 0..3 {
            let mut payload = build(&self.state)?;
            let handles = (!record_tx)
                .then(|| super::handles::prepare(&self.path, &mut payload))
                .transpose()?;
            let req_id = self.next_id();
            let idem_key = format!("sgp-{command}-{req_id}");
            let session_header = handles
                .as_deref()
                .and_then(Path::file_stem)
                .and_then(|stem| stem.to_str())
                .or(self.state.session_id.as_deref())
                .filter(|s| !s.is_empty())
                .unwrap_or(&self.state.session_key)
                .to_owned();
            self.client
                .set_long_reads(is_long_running(command, &payload));
            let sent_tx = payload.pointer("/tx/tx_id").and_then(Value::as_u64);
            let (status, _headers, reply) =
                send_with_progress(&self.client, &payload, &session_header, &idem_key, command)
                    .await
                    .map_err(|error| client_net::with_sgp_tx_note(error, command, sent_tx))?;
            // @sace-calls lost_tx
            let lost = payload
                .pointer("/tx/tx_id")
                .and_then(Value::as_u64)
                .filter(|_| attempt == 0 && lost_tx(status, &reply));
            if lost.is_some() && self.state.tx_id == lost {
                self.state.tx_id = None;
                let _ = self.state.save(&self.path);
            }
            // A transaction named by the command (`--tx`) would only be sent again: the
            // server's refusal, reported below, is the answer.
            if let Some(sent_tx) = lost
                && build(&self.state)?.pointer("/tx/tx_id").is_none()
            {
                if !allow_retry_without_tx {
                    return Err(format!(
                        "tx {sent_tx} was discarded (expired or unknown); re-stage your edits before running `sgp {command}`"
                    )
                    .into());
                }
                eprintln!("sgp: tx {sent_tx} expired; retrying without transaction");
                continue;
            }
            if reply.get("error").is_some_and(Value::is_object) && reply.get("result").is_none() {
                let error = &reply["error"];
                if record_tx
                    && !self.state.is_one_off(&payload)
                    && (error.pointer("/data/tx_alive") == Some(&json!(true))
                        || error.get("tx_alive") == Some(&json!(true)))
                    && let Some(id) = error
                        .pointer("/data/tx_id")
                        .or_else(|| error.get("tx_id"))
                        .and_then(Value::as_u64)
                {
                    self.state.tx_id = Some(id);
                    let _ = self.state.save(&self.path);
                }
                let alive = error.pointer("/data/tx_id").or_else(|| error.get("tx_id"));
                // @sace-calls opened_beside
                if record_tx
                    && let Some(note) = alive
                        .and_then(Value::as_u64)
                        .and_then(|opened| self.state.opened_beside(&payload, opened))
                {
                    eprintln!("{note}");
                }
                let message = format_rpc_error(error, sent_tx.or(self.state.tx_id));
                return Err(match classify_backpressure(error) {
                    Some(backpressure) => Box::new(BackpressureError {
                        backpressure,
                        message,
                    }),
                    None => message.into(),
                });
            }
            let (body, passed) = super::super::sgp_cmd::decode_reply(&reply)?;
            if let Some(path) = handles {
                super::handles::remember(&path, &body)?;
            } else {
                // A branch that does not exist is not followed.
                let missing = payload
                    .pointer("/tx/ref")
                    .and_then(Value::as_str)
                    .is_some_and(|name| followed_ref::is_missing(&body, name));
                let result = &body["result"];
                let opened = result["tx_id"]
                    .as_u64()
                    .filter(|_| result["tx_alive"] == true);
                if let Some(note) =
                    opened.and_then(|opened| self.state.opened_beside(&payload, opened))
                {
                    eprintln!("{note}");
                }
                if self.names_ref && record_ref && !missing && !self.state.is_one_off(&payload) {
                    self.state.lost_ref = None;
                }
                self.state.absorb(&payload, &body, record_ref && !missing);
                self.state.save(&self.path)?;
            }
            if let Some(notice) = followed_ref::leave_after_reply(&mut self.state, &body) {
                self.state.save(&self.path)?;
                // An export would write `main` in place of the branch it was asked for.
                let retry = !passed
                    && allow_retry_without_tx
                    && !matches!(command, "pr" | "export-git")
                    && build(&self.state)?.pointer("/tx/ref") != payload.pointer("/tx/ref");
                if retry {
                    eprintln!("sgp: {notice}; answering from there");
                    continue;
                }
                eprintln!("sgp: {notice}");
            }
            return Ok((body, passed));
        }
        Err("SGP request failed after retrying".into())
    }
}

/// Whether the server refused a pipeline because its transaction is unknown, another session's or
/// expired. The first two are refused before any step runs; an expired lease can also be found by
/// a step, whose error is then inside the pipeline's result.
fn lost_tx(status: http::StatusCode, reply: &Value) -> bool {
    let is =
        |pointer: &str, code: &str| reply.pointer(pointer).and_then(Value::as_str) == Some(code);
    match status {
        http::StatusCode::GONE => {
            is("/error/code", "lease_expired") || is("/result/error/code", "lease_expired")
        }
        http::StatusCode::FORBIDDEN => {
            reply.get("result").is_none()
                && (is("/error/code", "forbidden") || is("/error/code", "lease_expired"))
        }
        _ => false,
    }
}

/// The `tx` block of a pipeline: the sticky (or `--tx`) transaction and branch. Failed steps
/// keep the transaction open so one typo never discards staged work (`sgp tx abort` does).
pub(super) fn tx_block(global: &Global, state: &SessionState, ref_override: Option<&str>) -> Value {
    let mut tx = Map::new();
    tx.insert("auto_rebase".into(), json!(true));
    tx.insert("auto_abort_on_error".into(), json!(false));
    if !global.no_tx
        && let Some(id) = global.tx.or(state.tx_id)
    {
        tx.insert("tx_id".into(), json!(id));
    }
    if let Some(ref_name) = ref_override
        .or(global.ref_name.as_deref())
        .or(state.ref_name.as_deref())
    {
        tx.insert("ref".into(), json!(ref_name));
    }
    Value::Object(tx)
}

/// Commands that do not depend on a discarded transaction and can safely retry on a fresh session.
pub(super) fn can_retry_after_tx_loss(parsed: &Parsed) -> bool {
    match parsed.command {
        "list" | "grep" | "search" | "callers" | "split" | "export-git" | "dep" => true,
        "read" => parsed.positional.iter().all(|arg| !arg.starts_with('@')),
        "diff" => !parsed.positional.is_empty(),
        "cleanup" => parsed.positional.is_empty(),
        "replace" => parsed.flag("dry-run"),
        _ => false,
    }
}

/// A transient backpressure refusal (`budget_full`, `pressure_red`, `sqlite_busy`, HTTP 429 /
/// 503, ...): the server will accept the same request later.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Backpressure {
    /// The reason tag (`budget_full`, ...), else `transient_backpressure`.
    pub(super) tag: String,
    /// The delay the server asked for, if it named one.
    pub(super) retry_after_ms: Option<u64>,
    /// Whether a structured field (tag, `retry_after_*`, HTTP status) said so, rather than only
    /// the free-text message.
    pub(super) structured: bool,
}

const BACKPRESSURE_TAGS: &[&str] = &[
    "budget_full",
    "pressure_red",
    "no_free_compile_slot",
    "test_shed_under_pressure",
    "sqlite_busy",
    "sqlite_locked",
    "overloaded",
    "rate_limited",
    "unavailable",
    "transient_backpressure",
];

const BACKPRESSURE_TEXT: &[&str] = &[
    "sqlite_busy",
    "sqlite_locked",
    "database is locked",
    "database table is locked",
    "database is busy",
    "budget_full",
    "pressure_red",
    "http 429",
    "http 503",
    "too many requests",
    "service unavailable",
    "compiler pool overloaded",
];

/// Classify an SGP error object: a JSON-RPC `error` (`message`, `code`, `data.*`) or a failed
/// step's `result.error` (`code`, `reason`, `retry_after_ms`). `None` = not transient.
pub(super) fn classify_backpressure(error: &Value) -> Option<Backpressure> {
    let retry_after_ms = ["/retry_after_ms", "/data/retry_after_ms"]
        .into_iter()
        .find_map(|ptr| error.pointer(ptr).and_then(Value::as_u64))
        .or_else(|| {
            ["/retry_after_secs", "/data/retry_after_secs"]
                .into_iter()
                .find_map(|ptr| error.pointer(ptr).and_then(Value::as_u64))
                .map(|secs| secs.saturating_mul(1_000))
        });
    let reason = error
        .pointer("/data/reason")
        .and_then(Value::as_str)
        .or_else(|| error["code"].as_str());
    let http_status = error.pointer("/data/http_status").and_then(Value::as_u64);
    let tagged = reason.filter(|tag| {
        BACKPRESSURE_TAGS
            .iter()
            .any(|known| tag.eq_ignore_ascii_case(known))
    });
    let structured =
        retry_after_ms.is_some() || matches!(http_status, Some(429 | 503)) || tagged.is_some();
    let text = error["message"]
        .as_str()
        .or_else(|| error["reason"].as_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !structured && !BACKPRESSURE_TEXT.iter().any(|needle| text.contains(needle)) {
        return None;
    }
    let tag = tagged.map_or_else(
        || {
            BACKPRESSURE_TAGS
                .iter()
                .find(|known| text.contains(**known))
                .map_or("transient_backpressure", |known| *known)
                .to_owned()
        },
        str::to_ascii_lowercase,
    );
    Some(Backpressure {
        tag,
        retry_after_ms,
        structured,
    })
}

/// A JSON-RPC error the server called transient backpressure, rendered by [`format_rpc_error`].
/// `sgp test` downcasts to it to wait and retry.
#[derive(Debug)]
pub(super) struct BackpressureError {
    pub(super) backpressure: Backpressure,
    pub(super) message: String,
}

impl std::fmt::Display for BackpressureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for BackpressureError {}

pub(super) fn format_rpc_error(error: &Value, active_tx_id: Option<u64>) -> String {
    const DEFAULT_MS: u64 = 1_000;
    const PRESSURE_RED_MS: u64 = 5_000;
    let message = error["message"]
        .as_str()
        .unwrap_or("server returned an SGP error");
    if let Some(backpressure) = classify_backpressure(error) {
        let retry_ms =
            backpressure
                .retry_after_ms
                .unwrap_or(if backpressure.tag == "pressure_red" {
                    PRESSURE_RED_MS
                } else {
                    DEFAULT_MS
                });
        let tx_id = error
            .pointer("/data/tx_id")
            .and_then(Value::as_u64)
            .or(active_tx_id);
        let tx_note = match tx_id {
            Some(id) => format!("; tx {id} is still open"),
            None => "; staged transaction kept alive".to_owned(),
        };
        return format!("transient backpressure (retry_after_ms={retry_ms}{tx_note}): {message}");
    }
    message.to_owned()
}
