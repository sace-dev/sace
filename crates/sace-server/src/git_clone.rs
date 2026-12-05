//! Server-side `git clone` for `POST /v1/repos` with a `git_url` (onboarding a repo straight
//! from GitHub or any Git host), plus the client-host helpers behind `X-Sace-Host`.
//!
//! Security model:
//! - [`validate_git_url`] allowlists `https://`, LAN-only `http://`, `ssh://`, scp-like
//!   `user@host:path` and absolute `file:///` URLs; it rejects option injection (`-` prefixes),
//!   control characters / whitespace and embedded credentials (`https://user:pass@...`), which
//!   Git would otherwise persist in `.git/config`.
//! - A `git_token` NEVER reaches argv, the clone URL or `.git/config`: it is handed to the child
//!   only as an ephemeral, origin-scoped `http.extraHeader` through `GIT_CONFIG_COUNT` /
//!   `GIT_CONFIG_KEY_n` / `GIT_CONFIG_VALUE_n` environment entries (with redirects disabled for
//!   that origin, so the header cannot follow a redirect to another host).
//! - Git's stderr is scrubbed of the token and truncated before it is reported.

use sace_engine::Clock;
use serde::Deserialize;
use std::io::Read;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

/// Longest accepted `git_url`.
pub const MAX_GIT_URL_LEN: usize = 2048;

/// Longest accepted `git_token`.
pub const MAX_GIT_TOKEN_LEN: usize = 4096;

/// Directory under the server's `data_dir` holding server-managed clones.
pub const CHECKOUTS_DIR: &str = "checkouts";

/// Upper bound on one `git clone`.
const CLONE_TIMEOUT_MS: u64 = 15 * 60 * 1000;

/// Longest Git error excerpt reported to clients.
const MAX_ERROR_EXCERPT: usize = 300;

/// HTTP header a client uses to name the machine it runs on (display only, never identity).
pub const CLIENT_HOST_HEADER: &str = "x-sace-host";

/// Longest accepted (sanitized) client host name.
pub const MAX_CLIENT_HOST_LEN: usize = 48;

/// Secret access token for a private `git_url`. Its `Debug` output is redacted so it can never
/// leak through request logging.
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub struct GitToken(String);

impl GitToken {
    /// The raw secret; only [`clone_checkout`] should read it.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for GitToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("GitToken(***)")
    }
}

impl From<&str> for GitToken {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

/// Transport family of a validated `git_url`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitUrlKind {
    /// `https://host/path`.
    Https,
    /// `http://host/path` to a loopback / private-network host only.
    Http,
    /// `ssh://[user@]host[:port]/path` or scp-like `user@host:path`.
    Ssh,
    /// `file:///absolute/path` on the server host (same reach as `repo_root`).
    File,
}

const UNSUPPORTED: &str = "unsupported git_url: use https://host/org/repo, git@host:org/repo.git, \
                           ssh://host/org/repo or file:///absolute/path";

fn host_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '.' || c == '-'
}

fn user_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')
}

fn path_char(c: char) -> bool {
    c.is_ascii_alphanumeric()
        || matches!(
            c,
            '.' | '_' | '~' | '/' | '%' | '+' | '=' | ':' | '@' | ',' | '-'
        )
}

fn valid_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && !host.starts_with(['-', '.'])
        && host.chars().all(host_char)
}

fn valid_port(port: &str) -> bool {
    !port.is_empty() && port.len() <= 5 && port.chars().all(|c| c.is_ascii_digit())
}

fn valid_path(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('-')
        && path.chars().all(path_char)
        && path.split('/').any(|segment| !segment.is_empty())
}

/// Split `authority` into its host (brackets kept for IPv6) and validate the optional port.
fn split_host_port(authority: &str) -> Option<&str> {
    if let Some(rest) = authority.strip_prefix('[') {
        let (inside, after) = rest.split_once(']')?;
        inside.parse::<std::net::Ipv6Addr>().ok()?;
        return match after {
            "" => Some(&authority[..inside.len() + 2]),
            port => port
                .strip_prefix(':')
                .filter(|p| valid_port(p))
                .map(|_| &authority[..inside.len() + 2]),
        };
    }
    let (host, port) = match authority.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (authority, None),
    };
    if port.is_some_and(|p| !valid_port(p)) || !valid_host(host) {
        return None;
    }
    Some(host)
}

/// `true` for hosts that can only be reached on this machine or the local network.
fn is_local_host(host: &str) -> bool {
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = bare.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
            IpAddr::V6(v6) => {
                v6.is_loopback()
                    || (v6.segments()[0] & 0xfe00) == 0xfc00
                    || (v6.segments()[0] & 0xffc0) == 0xfe80
            }
        };
    }
    let lower = host.to_ascii_lowercase();
    // A single-label LAN name must look like a name: `134744072` or `0x8080808` are IPv4
    // spellings Git/curl would resolve to public addresses.
    let single_label = !lower.contains('.')
        && lower.starts_with(|c: char| c.is_ascii_alphabetic())
        && lower.chars().any(|c| c.is_ascii_alphabetic());
    single_label
        || [".localhost", ".local", ".lan", ".internal", ".home.arpa"]
            .iter()
            .any(|suffix| lower.ends_with(suffix))
}

/// Validate a client-supplied `git_url` (see the module docs for the allowlist).
pub fn validate_git_url(url: &str) -> Result<GitUrlKind, String> {
    if url.is_empty() {
        return Err("git_url must not be empty".to_owned());
    }
    if url.len() > MAX_GIT_URL_LEN {
        return Err(format!(
            "git_url must be at most {MAX_GIT_URL_LEN} characters"
        ));
    }
    if url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("git_url must not contain whitespace or control characters".to_owned());
    }
    if url.starts_with('-') {
        return Err("git_url must not start with `-`".to_owned());
    }
    for (scheme, kind) in [
        ("https://", GitUrlKind::Https),
        ("http://", GitUrlKind::Http),
    ] {
        if let Some(rest) = strip_prefix_ignore_case(url, scheme) {
            let (authority, path) = rest.split_once('/').ok_or(UNSUPPORTED)?;
            if authority.contains('@') {
                return Err(
                    "git_url must not embed credentials; pass a private repo's token as git_token"
                        .to_owned(),
                );
            }
            let host = split_host_port(authority)
                .ok_or_else(|| format!("git_url has an invalid host `{authority}`"))?;
            if !valid_path(path) {
                return Err("git_url has an invalid repository path".to_owned());
            }
            if kind == GitUrlKind::Http && !is_local_host(host) {
                return Err(
                    "plain http:// git_url is only allowed for loopback or local-network hosts; \
                     use https://"
                        .to_owned(),
                );
            }
            return Ok(kind);
        }
    }
    if let Some(rest) = strip_prefix_ignore_case(url, "ssh://") {
        let (authority, path) = rest.split_once('/').ok_or(UNSUPPORTED)?;
        let host_port = match authority.split_once('@') {
            Some((user, host_port)) => {
                if user.is_empty() || user.starts_with('-') || !user.chars().all(user_char) {
                    return Err("git_url has an invalid ssh user".to_owned());
                }
                host_port
            }
            None => authority,
        };
        split_host_port(host_port)
            .ok_or_else(|| format!("git_url has an invalid host `{host_port}`"))?;
        if !valid_path(path) {
            return Err("git_url has an invalid repository path".to_owned());
        }
        return Ok(GitUrlKind::Ssh);
    }
    if let Some(path) = strip_prefix_ignore_case(url, "file://") {
        if !valid_file_url_path(path) {
            return Err("file:// git_url must name a safe absolute path".to_owned());
        }
        return Ok(GitUrlKind::File);
    }
    if url.contains("://") {
        return Err(UNSUPPORTED.to_owned());
    }
    // scp-like `[user@]host:path` (Git treats a `:` before any `/` this way).
    let (left, path) = url.split_once(':').ok_or(UNSUPPORTED)?;
    // `<transport>::<address>` selects a Git remote helper (`ext::`, `fd::`): never allowed.
    if left.contains('/') || path.starts_with(':') {
        return Err(UNSUPPORTED.to_owned());
    }
    let host = match left.split_once('@') {
        Some((user, host)) => {
            if user.is_empty() || user.starts_with('-') || !user.chars().all(user_char) {
                return Err("git_url has an invalid ssh user".to_owned());
            }
            host
        }
        None => left,
    };
    if !valid_host(host) {
        return Err(format!("git_url has an invalid host `{host}`"));
    }
    if !valid_path(path) {
        return Err("git_url has an invalid repository path".to_owned());
    }
    Ok(GitUrlKind::Ssh)
}

// File URLs use URI path syntax regardless of the server's host path syntax.
// Also accept the legacy Git for Windows spelling without a leading slash.
fn valid_file_url_path(path: &str) -> bool {
    if path.contains(['?', '#']) {
        return false;
    }
    let Some(decoded) = decode_file_url_path(path) else {
        return false;
    };
    if decoded.chars().any(char::is_control) {
        return false;
    }
    let has_drive_prefix = |s: &str| matches!(s.as_bytes(), [b'a'..=b'z' | b'A'..=b'Z', b':', ..]);
    let is_drive_absolute = |s: &str| {
        matches!(
            s.as_bytes(),
            [b'a'..=b'z' | b'A'..=b'Z', b':', b'/' | b'\\', ..]
        )
    };
    let valid_root = if let Some(after_slash) = decoded.strip_prefix('/') {
        // Reject UNC/SMB authority paths (`file:////host/share`, `file:///\\host\share`,
        // raw or percent-encoded) and drive-relative paths (`file:///C:relative`, `file:///C:..`).
        !after_slash.starts_with(['/', '\\'])
            && (!has_drive_prefix(after_slash) || is_drive_absolute(after_slash))
    } else {
        is_drive_absolute(&decoded)
    };
    valid_root
        && !decoded
            .split(['/', '\\'])
            .any(|component| component == "..")
}

// Git decodes percent escapes before accessing the filesystem.
fn decode_file_url_path(mut path: &str) -> Option<String> {
    let mut decoded = Vec::with_capacity(path.len());
    while let Some((literal, escaped)) = path.split_once('%') {
        decoded.extend_from_slice(literal.as_bytes());
        let hex = escaped.get(..2)?;
        if !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        decoded.push(u8::from_str_radix(hex, 16).ok()?);
        path = &escaped[2..];
    }
    decoded.extend_from_slice(path.as_bytes());
    String::from_utf8(decoded).ok()
}

fn strip_prefix_ignore_case<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    let head = value.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &value[prefix.len()..])
}

/// Validate a `git_token` for a URL of `kind`: only HTTP(S) clones can carry one.
pub fn validate_git_token(token: &str, kind: GitUrlKind) -> Result<(), String> {
    if !matches!(kind, GitUrlKind::Https | GitUrlKind::Http) {
        return Err(
            "git_token is only used for https:// git_url clones (ssh uses the server's keys)"
                .to_owned(),
        );
    }
    if token.is_empty() || token.len() > MAX_GIT_TOKEN_LEN {
        return Err(format!(
            "git_token must be 1 to {MAX_GIT_TOKEN_LEN} characters"
        ));
    }
    if token.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("git_token must not contain whitespace or control characters".to_owned());
    }
    Ok(())
}

/// Server-managed checkout directory of `repo_id` (already a validated slug).
pub fn checkout_dir(data_dir: &Path, repo_id: &str) -> PathBuf {
    data_dir.join(CHECKOUTS_DIR).join(repo_id)
}

/// Why [`clone_checkout`] failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloneError {
    /// The destination already exists (left untouched).
    Exists(String),
    /// Git failed, timed out or could not be started (message is token-scrubbed).
    Failed(String),
}

impl CloneError {
    pub fn message(&self) -> &str {
        match self {
            Self::Exists(message) | Self::Failed(message) => message,
        }
    }
}

/// Standard base64 (RFC 4648, padded).
pub fn base64_std(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk.first().copied().map_or(0, u32::from);
        let b1 = chunk.get(1).copied().map_or(0, u32::from);
        let b2 = chunk.get(2).copied().map_or(0, u32::from);
        let triple = (b0 << 16) | (b1 << 8) | b2;
        let sextet = |shift: u32| char::from(TABLE[((triple >> shift) & 0x3f) as usize]);
        out.push(sextet(18));
        out.push(sextet(12));
        out.push(if chunk.len() > 1 { sextet(6) } else { '=' });
        out.push(if chunk.len() > 2 { sextet(0) } else { '=' });
    }
    out
}

/// `scheme://authority/` of an HTTP(S) URL (the scope of the ephemeral auth header).
fn http_origin(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let authority = rest.split('/').next()?;
    Some(format!("{}://{authority}/", scheme.to_ascii_lowercase()))
}

/// Remove the token (raw and encoded) and control characters from Git's error output and keep a
/// short excerpt of its last meaningful lines.
fn scrub_error(stderr: &[u8], secrets: &[&str]) -> String {
    let mut text = String::from_utf8_lossy(stderr).into_owned();
    for secret in secrets.iter().filter(|s| !s.is_empty()) {
        text = text.replace(secret, "***");
    }
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let tail = lines
        .iter()
        .rev()
        .take(2)
        .rev()
        .copied()
        .collect::<Vec<_>>()
        .join(" ");
    let cleaned: String = tail
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_ERROR_EXCERPT)
        .collect();
    if cleaned.is_empty() {
        "git exited with an error".to_owned()
    } else {
        cleaned
    }
}

/// `git clone` `url` into `dest` (which must not exist yet). `token` authenticates an HTTP(S)
/// clone through an ephemeral, origin-scoped `Authorization: Basic` header passed only via the
/// child's environment. On any failure `dest` is removed again. Synchronous: call it from the
/// blocking pool.
pub fn clone_checkout(
    url: &str,
    token: Option<&str>,
    dest: &Path,
    clock: &dyn Clock,
) -> Result<(), CloneError> {
    let kind = validate_git_url(url).map_err(CloneError::Failed)?;
    if let Some(token) = token {
        validate_git_token(token, kind).map_err(CloneError::Failed)?;
    }
    run_clone(url, kind, token, dest, clock)
}

/// [`clone_checkout`] after validation (split out so tests can drive the token plumbing
/// against a local `file://` remote).
fn run_clone(
    url: &str,
    kind: GitUrlKind,
    token: Option<&str>,
    dest: &Path,
    clock: &dyn Clock,
) -> Result<(), CloneError> {
    if dest.symlink_metadata().is_ok() {
        return Err(CloneError::Exists(format!(
            "checkout directory `{}` already exists; remove it or pick another name",
            dest.display()
        )));
    }
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            CloneError::Failed(format!("cannot create `{}`: {e}", parent.display()))
        })?;
    }
    let mut command = sace_host::command("git");
    command.args(["-c", "protocol.ext.allow=never"]);
    if token.is_some() {
        command.args(["-c", "core.hooksPath=/dev/null", "-c", "credential.helper="]);
    }
    command.args(["clone", "--quiet", "--no-recurse-submodules"]);
    if token.is_some() {
        command.arg("--no-checkout");
    }
    command
        .arg("--")
        .arg(url)
        .arg(dest)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "never")
        .env_remove("GIT_CURL_VERBOSE")
        .env_remove("GIT_ASKPASS")
        .env_remove("SSH_ASKPASS")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("GIT_TRACE") {
            command.env_remove(name);
        }
    }
    if kind == GitUrlKind::Ssh && std::env::var_os("GIT_SSH_COMMAND").is_none() {
        command.env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes");
    }
    let mut header_secret = String::new();
    if let Some(token) = token {
        let origin = http_origin(url)
            .ok_or_else(|| CloneError::Failed("git_url has no HTTP origin".to_owned()))?;
        header_secret = base64_std(format!("x-access-token:{token}").as_bytes());
        let slot = std::env::var("GIT_CONFIG_COUNT")
            .ok()
            .and_then(|value| value.parse::<u32>().ok())
            .unwrap_or(0);
        let count = slot
            .checked_add(2)
            .ok_or_else(|| CloneError::Failed("too many Git config entries".to_owned()))?;
        command
            .env("GIT_CONFIG_COUNT", count.to_string())
            .env(
                format!("GIT_CONFIG_KEY_{slot}"),
                format!("http.{origin}.extraHeader"),
            )
            .env(
                format!("GIT_CONFIG_VALUE_{slot}"),
                format!("Authorization: Basic {header_secret}"),
            )
            .env(
                format!("GIT_CONFIG_KEY_{}", slot + 1),
                format!("http.{origin}.followRedirects"),
            )
            .env(format!("GIT_CONFIG_VALUE_{}", slot + 1), "false");
    }
    let secrets = [token.unwrap_or(""), header_secret.as_str()];
    let outcome = run_with_deadline(command, clock);
    let result = match outcome {
        Ok((true, _)) if token.is_some() => verify_no_secret(dest, &secrets)
            .and_then(|()| checkout_without_token(dest, clock))
            .and_then(|()| verify_no_secret(dest, &secrets)),
        Ok((true, _)) => Ok(()),
        Ok((false, stderr)) => Err(CloneError::Failed(format!(
            "git clone failed: {}",
            scrub_error(&stderr, &secrets)
        ))),
        Err(message) => Err(CloneError::Failed(message)),
    };
    if result.is_err() {
        discard_checkout(dest);
    }
    result
}

/// Defence in depth: the token must never be persisted in the new checkout's config.
fn verify_no_secret(dest: &Path, secrets: &[&str]) -> Result<(), CloneError> {
    let config = std::fs::read(dest.join(".git").join("config"))
        .map_err(|error| CloneError::Failed(format!("cannot verify clone config: {error}")))?;
    if secrets
        .iter()
        .map(|secret| secret.as_bytes())
        .any(|secret| {
            !secret.is_empty() && config.windows(secret.len()).any(|bytes| bytes == secret)
        })
    {
        return Err(CloneError::Failed(
            "refusing a checkout whose .git/config contains the access token".to_owned(),
        ));
    }
    Ok(())
}

/// Remove a server-managed checkout (best effort).
pub fn discard_checkout(dest: &Path) {
    if dest.symlink_metadata().is_ok() {
        let _removed = std::fs::remove_dir_all(dest);
    }
}

/// Run `command` to completion (killing it past [`CLONE_TIMEOUT_MS`]); `(success, stderr)`.
fn run_with_deadline(mut command: Command, clock: &dyn Clock) -> Result<(bool, Vec<u8>), String> {
    let mut child = command
        .spawn()
        .map_err(|e| format!("cannot start git: {e}"))?;
    let stderr = child.stderr.take();
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut stderr) = stderr {
            let _read = stderr.by_ref().take(64 * 1024).read_to_end(&mut buf);
            let _drained = std::io::copy(&mut stderr, &mut std::io::sink());
        }
        buf
    });
    let deadline = clock.now_ms().saturating_add(CLONE_TIMEOUT_MS);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if clock.now_ms() >= deadline => {
                let _killed = child.kill();
                let _reaped = child.wait();
                break Err("git clone timed out".to_owned());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(100)),
            Err(e) => break Err(format!("cannot wait for git: {e}")),
        }
    };
    let stderr = reader.join().unwrap_or_default();
    status.map(|status| (status.success(), stderr))
}

/// Sanitize a client-declared host name to `[A-Za-z0-9._-]`, at most
/// [`MAX_CLIENT_HOST_LEN`] characters; `None` when nothing usable remains.
pub fn sanitize_host(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        .take(MAX_CLIENT_HOST_LEN)
        .collect();
    let cleaned = cleaned.trim_matches(['.', '-']).to_owned();
    (!cleaned.is_empty()).then_some(cleaned)
}

/// This machine's short host name (`$HOSTNAME`, `$COMPUTERNAME`, then `hostname`), sanitized;
/// `None` when none is available.
pub fn local_hostname() -> Option<String> {
    let from_env = ["HOSTNAME", "COMPUTERNAME"]
        .iter()
        .filter_map(|name| std::env::var(name).ok())
        .find(|value| !value.trim().is_empty());
    let raw = from_env.or_else(|| {
        sace_host::command("hostname")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|out| out.status.success())
            .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
    })?;
    let short = raw.split('.').next().unwrap_or(&raw);
    sanitize_host(short)
}

/// Display name for a peer address: loopback becomes `localhost`, IPv4-mapped IPv6 is unwrapped.
pub fn peer_label(ip: IpAddr) -> String {
    let ip = match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
        v4 @ IpAddr::V4(_) => v4,
    };
    if ip.is_loopback() {
        "localhost".to_owned()
    } else {
        ip.to_string()
    }
}

/// Populate the working tree only after the credential-bearing process has exited.
fn checkout_without_token(dest: &Path, clock: &dyn Clock) -> Result<(), CloneError> {
    let mut command = sace_host::command("git");
    command
        .current_dir(dest)
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "reset",
            "--hard",
            "--quiet",
        ])
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    match run_with_deadline(command, clock) {
        Ok((true, _)) => Ok(()),
        Ok((false, stderr)) => Err(CloneError::Failed(format!(
            "git checkout failed: {}",
            scrub_error(&stderr, &[])
        ))),
        Err(message) => Err(CloneError::Failed(message)),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        GitToken, GitUrlKind, base64_std, peer_label, sanitize_host, scrub_error,
        validate_git_token, validate_git_url,
    };

    #[test]
    fn accepts_common_git_urls() {
        for (url, kind) in [
            ("https://github.com/org/repo", GitUrlKind::Https),
            ("https://github.com/org/repo.git", GitUrlKind::Https),
            (
                "HTTPS://gitlab.example.com:8443/group/sub/repo.git",
                GitUrlKind::Https,
            ),
            ("http://localhost:3000/org/repo.git", GitUrlKind::Http),
            ("http://10.77.0.40/org/repo", GitUrlKind::Http),
            ("http://[::1]:8080/repo.git", GitUrlKind::Http),
            ("http://gitea.lan/org/repo", GitUrlKind::Http),
            ("git@github.com:org/repo.git", GitUrlKind::Ssh),
            ("ssh://git@github.com/org/repo.git", GitUrlKind::Ssh),
            ("ssh://git@host.example:2222/org/repo", GitUrlKind::Ssh),
            ("file:///srv/git/repo.git", GitUrlKind::File),
            ("file:///C:/git/repo.git", GitUrlKind::File),
            ("file://C:/git/repo.git", GitUrlKind::File),
            ("file:///C:/git/my%20repo.git", GitUrlKind::File),
        ] {
            assert_eq!(validate_git_url(url), Ok(kind), "{url}");
        }
    }

    #[test]
    fn rejects_hostile_or_unsupported_git_urls() {
        for url in [
            "",
            "-uhttps://evil",
            "--upload-pack=touch /tmp/pwned",
            "https://github.com/org/repo\n",
            "https://github.com/org/repo\r",
            "https://github.com/org/re\0po",
            "https://github.com/org /repo",
            "https://user:secret@github.com/org/repo",
            "https://token@github.com/org/repo",
            "https://-oProxyCommand=x/org/repo",
            "https://github.com",
            "https://github.com/",
            "http://github.com/org/repo",
            "http://8.8.8.8/org/repo",
            "http://134744072/org/repo",
            "http://0x8080808/org/repo",
            "http://010.010.010.010/org/repo",
            "ssh://-oProxyCommand=touch/x",
            "ssh://-user@host/x",
            "git@-oProxyCommand=x:repo",
            "git@host:-repo",
            "ext::sh -c touch% /tmp/pwned",
            "ext::sh",
            "fd::17",
            "file://relative/path",
            "file:///srv/../etc",
            "file://C:relative.git",
            "file:///C:relative.git",
            "file:///C:../secret.git",
            "file:///C:%2e%2e/secret.git",
            "file:///C%3A../secret.git",
            "file:////evil.example/share/repo.git",
            "file:///%2f/evil.example/share/repo.git",
            "file:///\\\\evil.example\\share\\repo.git",
            "file:///%5c%5cevil.example/share/repo.git",
            "file:///C:/git/../repo.git",
            "file:///C:/git\\..\\repo.git",
            "file:///srv/%2e%2e/repo.git",
            "file:///srv/repo%00.git",
            "file:///srv/repo%0A.git",
            "ftp://host/repo",
            "/srv/git/repo",
            "repo",
        ] {
            assert!(validate_git_url(url).is_err(), "{url:?} must be rejected");
        }
        let long = format!("https://github.com/{}", "a".repeat(super::MAX_GIT_URL_LEN));
        assert!(validate_git_url(&long).is_err());
    }

    #[test]
    fn tokens_are_http_only_and_redacted_in_debug() {
        assert!(validate_git_token("ghp_abc123", GitUrlKind::Https).is_ok());
        assert!(validate_git_token("ghp_abc123", GitUrlKind::Ssh).is_err());
        assert!(validate_git_token("ghp_abc123", GitUrlKind::File).is_err());
        assert!(validate_git_token("", GitUrlKind::Https).is_err());
        assert!(validate_git_token("a\nb", GitUrlKind::Https).is_err());
        assert!(validate_git_token("a b", GitUrlKind::Https).is_err());
        let token = GitToken::from("ghp_supersecret");
        assert!(!format!("{token:?}").contains("supersecret"));
    }

    #[test]
    fn base64_matches_rfc4648_vectors() {
        for (raw, encoded) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64_std(raw.as_bytes()), encoded);
        }
    }

    #[test]
    fn scrub_error_hides_secrets_and_control_chars() {
        let message = scrub_error(
            b"Cloning...\nfatal: auth ghp_secret failed \x1b[31m\n\n",
            &["ghp_secret"],
        );
        assert!(!message.contains("ghp_secret"));
        assert!(message.contains("***"));
        assert!(!message.contains('\u{1b}'));
    }

    fn git(dir: &std::path::Path, args: &[&str]) {
        let out = sace_host::command("git")
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "user.name=SACE Test",
                "-c",
                "user.email=test@sace.invalid",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "init.defaultBranch=main",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }

    #[test]
    fn clone_passes_the_token_ephemerally_and_never_persists_it() {
        let root = std::env::temp_dir().join(format!("sace-git-clone-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let src = root.join("src");
        std::fs::create_dir_all(&src).unwrap();
        git(&src, &["init", "-q"]);
        std::fs::write(src.join("app.py"), "def f():\n    return 1\n").unwrap();
        git(&src, &["add", "."]);
        git(&src, &["commit", "-q", "-m", "init"]);
        let url = format!("file://{}", src.display());
        let token = "ghp_TOPSECRET_0123456789";
        let dest = root.join("checkouts").join("demo");
        let clock = sace_sgp::SystemClock;
        super::run_clone(&url, GitUrlKind::Https, Some(token), &dest, &clock).unwrap();
        assert!(dest.join("app.py").is_file());
        let config = std::fs::read_to_string(dest.join(".git").join("config")).unwrap();
        let encoded = base64_std(format!("x-access-token:{token}").as_bytes());
        assert!(
            !config.contains(token) && !config.contains(&encoded),
            "{config}"
        );
        assert!(!config.contains("extraHeader"), "{config}");
        // An existing destination is refused untouched; a failing clone leaves nothing behind.
        assert!(matches!(
            super::clone_checkout(&url, None, &dest, &clock),
            Err(super::CloneError::Exists(_))
        ));
        assert!(dest.join("app.py").is_file());
        let missing = root.join("checkouts").join("missing");
        let gone = format!("file://{}", root.join("nope").display());
        let err = super::clone_checkout(&gone, None, &missing, &clock).unwrap_err();
        assert!(matches!(err, super::CloneError::Failed(_)), "{err:?}");
        assert!(!missing.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn clone_config_check_rejects_tokens_even_with_non_utf8_content() {
        let root = std::env::temp_dir().join(format!("sace-git-config-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let git_dir = root.join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();
        let config = git_dir.join("config");
        let token = "fixture-secret";
        let encoded = base64_std(format!("x-access-token:{token}").as_bytes());
        let secrets = [token, encoded.as_str()];
        for secret in secrets {
            let mut raw = b"[core]\n\tcomment = \xff".to_vec();
            raw.extend_from_slice(secret.as_bytes());
            std::fs::write(&config, raw).unwrap();
            assert!(super::verify_no_secret(&root, &secrets).is_err());
        }
        std::fs::write(&config, b"[core]\n\tcomment = \xff\n").unwrap();
        assert!(super::verify_no_secret(&root, &secrets).is_ok());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn clone_sends_the_token_as_an_authorization_header_to_the_origin() {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(10)))
                .unwrap();
            let mut request = Vec::new();
            let mut buf = [0_u8; 4096];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = stream.read(&mut buf).unwrap_or(0);
                if n == 0 {
                    break;
                }
                request.extend_from_slice(&buf[..n]);
            }
            let _ = stream.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
            String::from_utf8_lossy(&request).into_owned()
        });
        let root = std::env::temp_dir().join(format!("sace-git-hdr-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dest = root.join("checkouts").join("demo");
        let token = "ghp_HEADER_ONLY_42";
        let url = format!("http://127.0.0.1:{port}/org/repo.git");
        let clock = sace_sgp::SystemClock;
        let err = super::clone_checkout(&url, Some(token), &dest, &clock).unwrap_err();
        let request = server.join().unwrap();
        let expected = format!(
            "Authorization: Basic {}",
            base64_std(format!("x-access-token:{token}").as_bytes())
        );
        assert!(
            request
                .lines()
                .any(|line| line.eq_ignore_ascii_case(&expected)),
            "{request}"
        );
        assert!(
            !request.contains(token),
            "the raw token never travels: {request}"
        );
        assert!(!err.message().contains(token), "{err:?}");
        assert!(!dest.exists(), "a failed clone leaves no checkout behind");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn host_names_are_sanitized_and_peers_labelled() {
        assert_eq!(sanitize_host("mac-studio").as_deref(), Some("mac-studio"));
        assert_eq!(
            sanitize_host(" evil<script>\r\nhost ").as_deref(),
            Some("evilscripthost")
        );
        assert_eq!(sanitize_host("\u{1}\u{2}"), None);
        assert_eq!(
            sanitize_host(&"a".repeat(100)).map(|h| h.len()),
            Some(super::MAX_CLIENT_HOST_LEN)
        );
        assert_eq!(peer_label("127.0.0.1".parse().unwrap()), "localhost");
        assert_eq!(peer_label("::1".parse().unwrap()), "localhost");
        assert_eq!(
            peer_label("::ffff:10.77.0.40".parse().unwrap()),
            "10.77.0.40"
        );
        assert_eq!(peer_label("10.77.0.40".parse().unwrap()), "10.77.0.40");
    }
}
