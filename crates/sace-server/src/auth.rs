//! Scoped Bearer token authentication, SHA-256 token store, RBAC roles, and repo ACLs.

use crate::reload::{FileFingerprint, WatchState};
use axum::Json;
use axum::extract::{FromRef, FromRequestParts};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

/// Role granting progressive permissions on allowed repositories.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Read,
    Commit,
    Admin,
}

/// Authenticated caller identity extracted from a verified Bearer token or mTLS cert.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentClaims {
    pub agent_id: String,
    pub role: Role,
    /// Allowed repo IDs (`"*"` permits all repositories).
    pub repos: Vec<String>,
    /// Repository-relative path globs permitted for writes. Empty permits every path.
    #[serde(default)]
    pub allow_paths: Vec<String>,
    /// Repository-relative path globs denied for writes, even when also allowed.
    #[serde(default)]
    pub deny_paths: Vec<String>,
    /// Grants writes to repository-protected paths. Administrators have this grant implicitly.
    #[serde(default)]
    pub allow_protected: bool,
}

/// Token store backed by SHA-256 digests (never stores raw bearer secrets).
///
/// Records are keyed by `token_id`. Only the lowercase-hex SHA-256 digest of each raw bearer
/// token is held in memory or written to disk; the raw token is returned exactly once by
/// [`TokenStore::mint_token`].
#[derive(Debug, Default)]
pub struct TokenStore {
    tokens: RwLock<BTreeMap<String, TokenRecord>>,
    /// Backing `tokens.json` (set by [`TokenStore::load_from_file`]) for live reload; `None`
    /// for purely in-memory stores, whose reloads are no-ops.
    source: Mutex<Option<TokenSource>>,
}

/// The file a [`TokenStore`] was loaded from, plus the version last applied / attempted.
#[derive(Debug, Clone)]
struct TokenSource {
    path: PathBuf,
    watch: WatchState,
}

impl TokenStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn token_count(&self) -> usize {
        self.tokens.read().map_or(0, |g| g.len())
    }

    /// Mint a new scoped bearer token from OS randomness ([`os_random`]).
    ///
    /// Only the token's SHA-256 digest is retained; the returned [`MintedToken::token`] is the
    /// sole copy of the raw secret.
    pub fn mint_token(
        &self,
        agent_id: impl Into<String>,
        role: Role,
        repos: Vec<String>,
    ) -> Result<MintedToken, AuthError> {
        self.mint_scoped_token(agent_id, role, repos, Vec::new(), Vec::new(), false)
    }

    /// Mint a bearer token with explicit repository-relative write grants.
    pub fn mint_scoped_token(
        &self,
        agent_id: impl Into<String>,
        role: Role,
        repos: Vec<String>,
        allow_paths: Vec<String>,
        deny_paths: Vec<String>,
        allow_protected: bool,
    ) -> Result<MintedToken, AuthError> {
        let agent_id = agent_id.into();
        validate_grant(&agent_id, &repos, &allow_paths, &deny_paths)?;
        let token = format!("{TOKEN_PREFIX}{}", to_hex(&os_random::<32>()?));
        let sha256 = sha256_hex(&token);
        let mut tokens = self.tokens.write().map_err(|_| AuthError::LockPoisoned)?;
        let token_id = loop {
            let candidate = format!("{TOKEN_ID_PREFIX}{}", to_hex(&os_random::<8>()?));
            if !tokens.contains_key(&candidate) {
                break candidate;
            }
        };
        let record = TokenRecord {
            token_id: token_id.clone(),
            agent_id,
            role,
            repos,
            allow_paths,
            deny_paths,
            allow_protected,
            sha256,
            revoked: false,
        };
        let claims = record.claims();
        tokens.insert(token_id.clone(), record);
        Ok(MintedToken {
            token_id,
            token,
            claims,
        })
    }

    /// Verify a raw bearer token and return its claims.
    ///
    /// The presented token's SHA-256 digest is compared against EVERY stored digest with
    /// [`ct_eq`] (no early exit), so timing does not depend on which record matches.
    ///
    /// On an unknown (well-formed) token, a file-backed store first checks whether
    /// `tokens.json` changed on disk ([`TokenStore::reload_if_changed`]: one `stat`), so a token
    /// minted by `sace-server token create` works on its very first request without a restart.
    pub fn verify_bearer(&self, raw_token: &str) -> Result<AgentClaims, AuthError> {
        if !raw_token.starts_with(TOKEN_PREFIX) {
            return Err(AuthError::InvalidToken);
        }
        let presented = sha256_hex(raw_token);
        match self.verify_digest(&presented) {
            Err(AuthError::InvalidToken) => match self.reload_if_changed() {
                Ok(true) => self.verify_digest(&presented),
                Ok(false) => Err(AuthError::InvalidToken),
                Err(e) => {
                    eprintln!(
                        "sace-server: tokens.json reload rejected, keeping the live tokens: {e}"
                    );
                    Err(AuthError::InvalidToken)
                }
            },
            other => other,
        }
    }

    /// [`Self::verify_bearer`] against the in-memory records only.
    fn verify_digest(&self, presented: &str) -> Result<AgentClaims, AuthError> {
        let tokens = self.tokens.read().map_err(|_| AuthError::LockPoisoned)?;
        let mut matched: Option<&TokenRecord> = None;
        for record in tokens.values() {
            let equal = ct_eq(record.sha256.as_bytes(), presented.as_bytes());
            if equal && matched.is_none() {
                matched = Some(record);
            }
        }
        match matched {
            None => Err(AuthError::InvalidToken),
            Some(record) if record.revoked => Err(AuthError::Revoked),
            Some(record) => Ok(record.claims()),
        }
    }

    /// Revoke a token by id. `Ok(true)` if it was live, `Ok(false)` if it was already revoked.
    pub fn revoke_token(&self, token_id: &str) -> Result<bool, AuthError> {
        let mut tokens = self.tokens.write().map_err(|_| AuthError::LockPoisoned)?;
        let record = tokens
            .get_mut(token_id)
            .ok_or_else(|| AuthError::UnknownToken(token_id.to_string()))?;
        Ok(!std::mem::replace(&mut record.revoked, true))
    }

    /// Snapshot of every token record (digests + metadata, never raw tokens), ordered by id.
    pub fn list_tokens(&self) -> Vec<TokenRecord> {
        self.tokens
            .read()
            .map(|g| g.values().cloned().collect())
            .unwrap_or_default()
    }

    /// Load a store persisted by [`TokenStore::save_to_file`]. A missing file yields an empty
    /// store (first `serve` before any `token create`); malformed content is an error. The path
    /// is remembered for [`TokenStore::reload_if_changed`].
    pub fn load_from_file(path: impl AsRef<Path>) -> Result<Self, AuthError> {
        let path = path.as_ref();
        let fingerprint = FileFingerprint::of(path)?;
        let tokens = match std::fs::read(path) {
            Ok(bytes) => parse_token_file(&bytes)?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(err) => return Err(err.into()),
        };
        let mut watch = WatchState::default();
        watch.applied(fingerprint);
        Ok(Self {
            tokens: RwLock::new(tokens),
            source: Mutex::new(Some(TokenSource {
                path: path.to_path_buf(),
                watch,
            })),
        })
    }

    /// Re-read the backing `tokens.json` if its fingerprint changed since the last load, and
    /// atomically swap in the new token set (newly minted tokens verify, revoked ones stop).
    /// `Ok(true)` = swapped. A no-op (`Ok(false)`) for in-memory stores, a missing file or an
    /// unchanged one. A corrupt file is an `Err` (reported once per file version) and the live
    /// tokens stay in place.
    pub fn reload_if_changed(&self) -> Result<bool, AuthError> {
        self.reload(None, false)
    }

    /// Force a reload from `path` (which becomes the watched file), regardless of fingerprint.
    /// A missing file keeps the live tokens (`Ok(false)`).
    pub fn reload_from_path(&self, path: impl AsRef<Path>) -> Result<bool, AuthError> {
        self.reload(Some(path.as_ref()), true)
    }

    fn reload(&self, path: Option<&Path>, force: bool) -> Result<bool, AuthError> {
        let mut source = self.source.lock().map_err(|_| AuthError::LockPoisoned)?;
        if let Some(path) = path
            && source.as_ref().is_none_or(|s| s.path != path)
        {
            *source = Some(TokenSource {
                path: path.to_path_buf(),
                watch: WatchState::default(),
            });
        }
        let Some(src) = source.as_mut() else {
            return Ok(false);
        };
        let current = FileFingerprint::of(&src.path)?;
        if !src.watch.check(current.as_ref(), force) {
            return Ok(false);
        }
        let bytes = match std::fs::read(&src.path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(err) => return Err(err.into()),
        };
        let parsed = match parse_token_file(&bytes) {
            Ok(parsed) => parsed,
            Err(e) => {
                src.watch.rejected(&e);
                return Err(e);
            }
        };
        *self.tokens.write().map_err(|_| AuthError::LockPoisoned)? = parsed;
        src.watch.applied(current);
        Ok(true)
    }

    /// Why the newest on-disk `tokens.json` version was rejected (`None` once one applies).
    pub fn last_reload_error(&self) -> Option<String> {
        self.source
            .lock()
            .ok()
            .and_then(|s| s.as_ref().and_then(|s| s.watch.last_error.clone()))
    }

    /// Path of the watched `tokens.json`, if this store is file-backed.
    pub fn source_path(&self) -> Option<PathBuf> {
        self.source
            .lock()
            .ok()
            .and_then(|s| s.as_ref().map(|s| s.path.clone()))
    }

    /// Persist the store atomically: write a sibling temp file (mode `0600` on Unix), fsync,
    /// then rename over `path`. Readers never observe a partially written file.
    pub fn save_to_file(&self, path: impl AsRef<Path>) -> Result<(), AuthError> {
        let tokens = self
            .tokens
            .read()
            .map_err(|_| AuthError::LockPoisoned)?
            .values()
            .cloned()
            .collect();
        let file = TokenFile {
            version: TOKEN_FILE_VERSION,
            tokens,
        };
        let mut json = serde_json::to_vec_pretty(&file)?;
        json.push(b'\n');
        write_private_atomic(path.as_ref(), &json)?;
        // Our own write is the live version: do not "reload" it on the next tick.
        if let Ok(mut source) = self.source.lock()
            && let Some(src) = source.as_mut()
            && src.path == path.as_ref()
        {
            src.watch
                .applied(FileFingerprint::of(&src.path).ok().flatten());
        }
        Ok(())
    }
}

/// Parse and validate one `tokens.json` payload.
fn parse_token_file(bytes: &[u8]) -> Result<BTreeMap<String, TokenRecord>, AuthError> {
    let file: TokenFile = serde_json::from_slice(bytes)?;
    if file.version != TOKEN_FILE_VERSION {
        return Err(AuthError::Corrupt(format!(
            "unsupported token file version {} (expected {TOKEN_FILE_VERSION})",
            file.version
        )));
    }
    let mut tokens = BTreeMap::new();
    for record in file.tokens {
        validate_record(&record)?;
        let token_id = record.token_id.clone();
        if tokens.insert(token_id.clone(), record).is_some() {
            return Err(AuthError::Corrupt(format!(
                "duplicate token id `{token_id}`"
            )));
        }
    }
    Ok(tokens)
}

impl Role {
    /// Stable lowercase name (matches the serde representation).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Commit => "commit",
            Self::Admin => "admin",
        }
    }
}

impl std::str::FromStr for Role {
    type Err = AuthError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "read" => Ok(Self::Read),
            // `agent` is the agent-oriented spelling of `commit` (stage, commit, run_tests).
            "commit" | "agent" => Ok(Self::Commit),
            "admin" => Ok(Self::Admin),
            _ => Err(AuthError::InvalidRequest(format!(
                "unknown role `{s}` (expected read, commit (alias agent), or admin)"
            ))),
        }
    }
}

impl AgentClaims {
    /// Translate verified auth claims into the engine's write-policy context.
    pub(crate) fn policy_scope(&self) -> sace_model::policy::CallerPolicyScope {
        sace_model::policy::CallerPolicyScope {
            agent_id: self.agent_id.clone(),
            is_admin: self.role == Role::Admin,
            allow_protected: self.can_access_protected(),
            allow_paths: self.allow_paths.clone(),
            deny_paths: self.deny_paths.clone(),
        }
    }

    /// Whether repository-protected paths are within this caller's grant.
    pub const fn can_access_protected(&self) -> bool {
        self.allow_protected || matches!(self.role, Role::Admin)
    }

    /// `true` iff the caller's role is at least `required` AND `repo_id` is in its ACL
    /// (`"*"` grants every repository; otherwise an exact match is required).
    pub fn can_access(&self, repo_id: &str, required: Role) -> bool {
        !repo_id.is_empty()
            && self.role >= required
            && self.repos.iter().any(|r| r == ALL_REPOS || r == repo_id)
    }
}

/// Prefix of every raw bearer token minted by [`TokenStore::mint_token`].
pub const TOKEN_PREFIX: &str = "sace_tok_";

/// Prefix of every public token identifier (safe to log; used by `revoke_token`).
pub const TOKEN_ID_PREFIX: &str = "tok_";

/// Repo ACL wildcard granting access to every repository.
pub const ALL_REPOS: &str = "*";

/// On-disk token file schema version.
const TOKEN_FILE_VERSION: u32 = 1;

/// Errors raised by the token store.
#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error("missing, malformed, or unknown bearer token")]
    InvalidToken,
    #[error("bearer token has been revoked")]
    Revoked,
    #[error("unknown token id `{0}`")]
    UnknownToken(String),
    #[error("invalid token request: {0}")]
    InvalidRequest(String),
    #[error("token store lock poisoned")]
    LockPoisoned,
    #[error("token store I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("token store JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("token store file is corrupt: {0}")]
    Corrupt(String),
}

/// Persisted token metadata. Holds the SHA-256 digest of the raw token, never the token itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenRecord {
    pub token_id: String,
    pub agent_id: String,
    pub role: Role,
    pub repos: Vec<String>,
    /// Repository-relative path globs permitted for writes. Empty permits every path.
    #[serde(default)]
    pub allow_paths: Vec<String>,
    /// Repository-relative path globs denied for writes, even when also allowed.
    #[serde(default)]
    pub deny_paths: Vec<String>,
    /// Grants writes to repository-protected paths. Administrators have this grant implicitly.
    #[serde(default)]
    pub allow_protected: bool,
    /// Lowercase-hex SHA-256 digest of the raw bearer token.
    pub sha256: String,
    pub revoked: bool,
}

impl TokenRecord {
    /// Claims granted to a caller presenting this token.
    pub fn claims(&self) -> AgentClaims {
        AgentClaims {
            agent_id: self.agent_id.clone(),
            role: self.role,
            repos: self.repos.clone(),
            allow_paths: self.allow_paths.clone(),
            deny_paths: self.deny_paths.clone(),
            allow_protected: self.allow_protected,
        }
    }
}

/// Result of minting: the raw bearer secret (shown once, never persisted) plus its claims.
#[derive(Clone, PartialEq, Eq)]
pub struct MintedToken {
    pub token_id: String,
    /// Raw `sace_tok_<hex>` bearer secret. Not recoverable after this value is dropped.
    pub token: String,
    pub claims: AgentClaims,
}

impl fmt::Debug for MintedToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MintedToken")
            .field("token_id", &self.token_id)
            .field("token", &"<redacted>")
            .field("claims", &self.claims)
            .finish()
    }
}

/// On-disk JSON layout shared by `sace-server token ...` and `sace-server serve`.
#[derive(Debug, Serialize, Deserialize)]
struct TokenFile {
    version: u32,
    tokens: Vec<TokenRecord>,
}

/// Constant-time byte equality: running time depends only on the lengths, never on contents.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let diff = a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y));
    std::hint::black_box(diff) == 0
}

/// Lowercase hex encoding.
fn to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(char::from(HEX[usize::from(byte >> 4)]));
        out.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    out
}

/// Lowercase-hex SHA-256 digest of a raw bearer token.
fn sha256_hex(raw_token: &str) -> String {
    to_hex(&Sha256::digest(raw_token.as_bytes()))
}

/// `N` bytes from the OS CSPRNG, through the `aws-lc-rs` provider `rustls` already links, so it
/// works on Linux, macOS and Windows alike (Windows has no `/dev/urandom`).
fn os_random<const N: usize>() -> Result<[u8; N], AuthError> {
    let mut buf = [0u8; N];
    crate::tls::default_crypto_provider()
        .secure_random
        .fill(&mut buf)
        .map_err(|_| std::io::Error::other("the OS random number generator is unavailable"))?;
    Ok(buf)
}

/// Reject grants that are empty or carry ambiguous whitespace.
fn validate_grant(
    agent_id: &str,
    repos: &[String],
    allow_paths: &[String],
    deny_paths: &[String],
) -> Result<(), AuthError> {
    if agent_id.is_empty() || agent_id.trim() != agent_id {
        return Err(AuthError::InvalidRequest(format!(
            "agent_id `{agent_id}` must be non-empty without surrounding whitespace"
        )));
    }
    if repos.is_empty() {
        return Err(AuthError::InvalidRequest(
            "a token must grant at least one repo (use \"*\" for all)".to_string(),
        ));
    }
    if let Some(bad) = repos
        .iter()
        .find(|r| r.is_empty() || r.trim() != r.as_str())
    {
        return Err(AuthError::InvalidRequest(format!(
            "repo id `{bad}` must be non-empty without surrounding whitespace"
        )));
    }
    for pattern in allow_paths.iter().chain(deny_paths) {
        if pattern.trim().is_empty()
            || pattern.contains('\0')
            || pattern.split(['/', '\\']).any(|part| part == "..")
        {
            return Err(AuthError::InvalidRequest(format!(
                "invalid path glob {pattern:?}: expected a non-empty glob without NUL or '..' components"
            )));
        }
    }
    Ok(())
}

/// Validate one record read from disk.
fn validate_record(record: &TokenRecord) -> Result<(), AuthError> {
    if record.token_id.is_empty() {
        return Err(AuthError::Corrupt("record with empty token_id".to_string()));
    }
    validate_grant(
        &record.agent_id,
        &record.repos,
        &record.allow_paths,
        &record.deny_paths,
    )
    .map_err(|err| AuthError::Corrupt(format!("token `{}`: {err}", record.token_id)))?;
    let digest_ok = record.sha256.len() == 64
        && record
            .sha256
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if !digest_ok {
        return Err(AuthError::Corrupt(format!(
            "token `{}` has a malformed sha256 digest",
            record.token_id
        )));
    }
    Ok(())
}

/// Write `bytes` to `path` atomically via a uniquely named sibling temp file created with
/// mode `0600` on Unix, `fsync`ed, then renamed over `path`. The temp file is removed on error.
fn write_private_atomic(path: &Path, bytes: &[u8]) -> Result<(), AuthError> {
    let file_name = path.file_name().ok_or_else(|| {
        AuthError::InvalidRequest(format!(
            "token file path `{}` has no file name",
            path.display()
        ))
    })?;
    let mut tmp_name = std::ffi::OsString::from(".");
    tmp_name.push(file_name);
    tmp_name.push(format!(".tmp-{}", to_hex(&os_random::<8>()?)));
    let tmp_path = path.with_file_name(tmp_name);
    let write_then_rename = || -> Result<(), AuthError> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp_path, path)?;
        Ok(())
    };
    let result = write_then_rename();
    if result.is_err() {
        // Best effort: the original error is what the caller needs to see.
        let _ = std::fs::remove_file(&tmp_path);
    } else if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        // Best effort: make the rename itself durable.
        if let Ok(dir) = std::fs::File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    result
}

/// Axum extractor yielding the verified caller from `Authorization: Bearer <token>`.
///
/// Rejects with `401 Unauthorized` (JSON body + `WWW-Authenticate: Bearer`) when the header is
/// missing, malformed, unknown, or revoked. Handlers then call [`AuthAgent::require`] for the
/// per-repo RBAC check, which yields `403 Forbidden`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthAgent(pub AgentClaims);

impl AuthAgent {
    /// Enforce the repo ACL and role hierarchy, mapping a denial to `403 Forbidden`.
    pub fn require(&self, repo_id: &str, required: Role) -> Result<(), AuthRejection> {
        if self.0.can_access(repo_id, required) {
            Ok(())
        } else {
            Err(AuthRejection::Forbidden {
                repo_id: repo_id.to_string(),
                required,
            })
        }
    }
}

impl FromRef<crate::AppState> for Arc<TokenStore> {
    fn from_ref(state: &crate::AppState) -> Self {
        Arc::clone(&state.auth)
    }
}

impl<S> FromRequestParts<S> for AuthAgent
where
    Arc<TokenStore>: FromRef<S>,
    S: Send + Sync,
{
    type Rejection = AuthRejection;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let raw_token = bearer_token(&parts.headers)?;
        let store = Arc::<TokenStore>::from_ref(state);
        store
            .verify_bearer(raw_token)
            .map(AuthAgent)
            .map_err(AuthRejection::from)
    }
}

/// Extract the token from `Authorization: Bearer <token>` (scheme is case-insensitive).
fn bearer_token(headers: &HeaderMap) -> Result<&str, AuthRejection> {
    let value = headers
        .get(header::AUTHORIZATION)
        .ok_or(AuthRejection::MissingCredentials)?
        .to_str()
        .map_err(|_| AuthRejection::InvalidCredentials)?;
    let (scheme, token) = value
        .trim()
        .split_once(' ')
        .ok_or(AuthRejection::InvalidCredentials)?;
    let token = token.trim();
    if scheme.eq_ignore_ascii_case("bearer") && !token.is_empty() {
        Ok(token)
    } else {
        Err(AuthRejection::InvalidCredentials)
    }
}

/// HTTP-facing authentication / authorization failure rendered as a JSON error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthRejection {
    /// No `Authorization` header (401).
    MissingCredentials,
    /// Malformed header, or an unknown / revoked token (401).
    InvalidCredentials,
    /// Valid token whose role or repo ACL does not cover the request (403).
    Forbidden { repo_id: String, required: Role },
    /// Token store failure (500).
    Internal,
}

impl AuthRejection {
    pub fn status(&self) -> StatusCode {
        match self {
            Self::MissingCredentials | Self::InvalidCredentials => StatusCode::UNAUTHORIZED,
            Self::Forbidden { .. } => StatusCode::FORBIDDEN,
            Self::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

impl From<AuthError> for AuthRejection {
    fn from(err: AuthError) -> Self {
        match err {
            AuthError::InvalidToken
            | AuthError::Revoked
            | AuthError::UnknownToken(_)
            | AuthError::InvalidRequest(_) => Self::InvalidCredentials,
            AuthError::LockPoisoned
            | AuthError::Io(_)
            | AuthError::Json(_)
            | AuthError::Corrupt(_) => Self::Internal,
        }
    }
}

impl IntoResponse for AuthRejection {
    fn into_response(self) -> Response {
        let status = self.status();
        let (code, message) = match &self {
            Self::MissingCredentials => (
                "unauthorized",
                "missing `Authorization: Bearer <token>` header".to_string(),
            ),
            Self::InvalidCredentials => (
                "unauthorized",
                "invalid, unknown, or revoked bearer token".to_string(),
            ),
            Self::Forbidden { repo_id, required } => (
                "forbidden",
                format!(
                    "token lacks `{}` access to repo `{repo_id}`",
                    required.as_str()
                ),
            ),
            Self::Internal => ("internal", "token store unavailable".to_string()),
        };
        let body = Json(serde_json::json!({ "error": code, "message": message }));
        let mut response = (status, body).into_response();
        if status == StatusCode::UNAUTHORIZED {
            response.headers_mut().insert(
                header::WWW_AUTHENTICATE,
                HeaderValue::from_static("Bearer realm=\"sace\""),
            );
        }
        response
    }
}

/// Read-only token grants for display. Contains only authenticated claim metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TokenMetadataSummary {
    pub agent_id: String,
    pub role: Role,
    pub repos: Vec<String>,
    pub allowed_paths: Vec<String>,
    pub denied_paths: Vec<String>,
}

impl From<AgentClaims> for TokenMetadataSummary {
    fn from(claims: AgentClaims) -> Self {
        Self {
            agent_id: claims.agent_id,
            role: claims.role,
            repos: claims.repos,
            allowed_paths: claims.allow_paths,
            denied_paths: claims.deny_paths,
        }
    }
}

impl TokenStore {
    /// Number of active bearer tokens, excluding revoked records.
    pub fn active_token_count(&self) -> usize {
        self.tokens.read().map_or(0, |tokens| {
            tokens.values().filter(|record| !record.revoked).count()
        })
    }

    /// Snapshot of active bearer token grants, ordered by token ID.
    pub fn list_metadata(&self) -> Vec<TokenMetadataSummary> {
        self.tokens
            .read()
            .map(|tokens| {
                tokens
                    .values()
                    .filter(|record| !record.revoked)
                    .map(|record| TokenMetadataSummary::from(record.claims()))
                    .collect()
            })
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests;
