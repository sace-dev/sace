//! Stateless HMAC-SHA256 `Mcp-Session-Id` tokens (Model 20 `invSessionSurvivesRestart`,
//! `models/durable_tx_restart.qnt`; `proofs/SACE/DurableTxRestart.lean` Theorem 5).
//!
//! A session id is `s1.<hex payload>.<hex tag>`. The payload is the length-prefixed fields
//! `(version, repo_id, agent_id, session_nonce, issued_at_ms)`; the tag is HMAC-SHA256 (RFC 2104,
//! over the workspace `sha2::Sha256`: no new dependency) under the server's 32-byte secret of a
//! domain separator followed by the EXACT payload bytes received. The secret lives in
//! `{data_dir}/session.key` (created once, atomically, mode `0600`; a corrupt file is an error,
//! never silently regenerated, since that would invalidate every live session).
//!
//! Authentication therefore needs no server-side session table: after a restart wipes RAM, a
//! presented token is verified (constant-time tag comparison) and resolves to the identical
//! `(repo_id, agent_id, session)` it named before the crash.

use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::Path;

/// File (under the server's data dir) holding the 32-byte session-token secret.
pub const SESSION_KEY_FILE: &str = "session.key";

/// Token format version: the first `.`-separated part of every session id and the first payload
/// field.
pub const TOKEN_VERSION: &str = "s1";

/// Length of the HMAC secret in bytes.
pub const SESSION_KEY_LEN: usize = 32;

/// Longest accepted session id: anything longer is malformed before any hashing.
pub const MAX_TOKEN_LEN: usize = 4096;

/// Domain separator authenticated in front of every payload, so a tag can never be replayed as
/// the MAC of some other protocol message under the same key.
const MAC_DOMAIN: &[u8] = b"sace-sgp-session-id\0";

/// SHA-256 block size (RFC 2104 `B`).
const SHA256_BLOCK: usize = 64;

/// Random bytes in every session nonce.
const NONCE_LEN: usize = 16;

/// Most payload fields a well-formed token carries.
const MAX_FIELDS: usize = 8;

/// HMAC-SHA256 (RFC 2104) of `message` under `key`, built on the workspace `sha2::Sha256`.
pub fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut block = [0_u8; SHA256_BLOCK];
    if key.len() > SHA256_BLOCK {
        for (dst, src) in block.iter_mut().zip(Sha256::digest(key).iter()) {
            *dst = *src;
        }
    } else {
        for (dst, src) in block.iter_mut().zip(key) {
            *dst = *src;
        }
    }
    let mut inner = Sha256::new();
    inner.update(block.map(|b| b ^ 0x36));
    inner.update(message);
    let inner = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(block.map(|b| b ^ 0x5c));
    outer.update(inner);
    let mut tag = [0_u8; 32];
    for (dst, src) in tag.iter_mut().zip(outer.finalize().iter()) {
        *dst = *src;
    }
    tag
}

/// Length-checked comparison whose running time does not depend on WHERE `a` and `b` differ.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0_u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Hex characters in a [`session_tag`].
pub const SESSION_TAG_LEN: usize = 12;

/// A stable, NON-secret tag for one MCP session: the first [`SESSION_TAG_LEN`] lowercase hex
/// characters of `SHA-256(raw_session_id)`. Telemetry and `/v1/status` identify a running agent
/// by this tag; the raw signed `Mcp-Session-Id` (a bearer credential for the session) is never
/// logged or exposed.
pub fn session_tag(raw_session_id: &str) -> String {
    let digest = Sha256::digest(raw_session_id.as_bytes());
    let mut tag = hex_encode(&digest);
    tag.truncate(SESSION_TAG_LEN);
    tag
}

/// Longest accepted MCP `clientInfo.name` (display only).
pub const MAX_CLIENT_NAME_LEN: usize = 48;

/// A display-safe MCP `clientInfo.name` (e.g. `claude-code`): trimmed, restricted to ASCII
/// letters, digits and `-_.@/:+ `, capped at [`MAX_CLIENT_NAME_LEN`] characters. `None` when
/// nothing displayable remains or the name looks like a credential.
pub fn sanitize_client_name(raw: &str) -> Option<String> {
    if raw.contains(crate::auth::TOKEN_PREFIX) {
        return None;
    }
    let mut name: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || "-_.@/:+ ".contains(*c))
        .take(MAX_CLIENT_NAME_LEN.saturating_mul(4))
        .collect();
    name = name.trim().to_owned();
    name.truncate(MAX_CLIENT_NAME_LEN);
    let name = name.trim_end().to_owned();
    (!name.is_empty()).then_some(name)
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn hex_decode(text: &str) -> Option<Vec<u8>> {
    let digits = text
        .chars()
        .map(|c| c.to_digit(16).and_then(|d| u8::try_from(d).ok()))
        .collect::<Option<Vec<u8>>>()?;
    let pairs = digits.chunks_exact(2);
    if !pairs.remainder().is_empty() {
        return None;
    }
    pairs
        .map(|pair| match pair {
            [hi, lo] => Some((hi << 4) | lo),
            _ => None,
        })
        .collect()
}

/// Fill `buf` from the operating system's CSPRNG (via the `rustls` `aws-lc-rs` provider the server
/// already links for TLS).
fn fill_random(buf: &mut [u8]) -> Result<(), SessionKeyError> {
    crate::tls::default_crypto_provider()
        .secure_random
        .fill(buf)
        .map_err(|_| SessionKeyError::Random)
}

/// Last-resort entropy (per-process, OS-seeded `RandomState` keys, the pid and a counter, hashed)
/// for an EPHEMERAL key or nonce when the OS CSPRNG is unavailable. Never used for a persisted key.
fn fallback_entropy() -> [u8; SESSION_KEY_LEN] {
    use std::hash::{BuildHasher, RandomState};
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut h = Sha256::new();
    for i in 0..4_u64 {
        h.update(RandomState::new().hash_one((n, i)).to_le_bytes());
    }
    h.update(n.to_le_bytes());
    h.update(std::process::id().to_le_bytes());
    let mut out = [0_u8; SESSION_KEY_LEN];
    for (dst, src) in out.iter_mut().zip(h.finalize().iter()) {
        *dst = *src;
    }
    out
}

/// Why the session-token secret could not be loaded or created.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SessionKeyError {
    #[error("session key `{path}`: {message}")]
    Io { path: String, message: String },
    /// The file exists but is not exactly [`SESSION_KEY_LEN`] bytes. It is never regenerated
    /// automatically: a new key would invalidate every live session token.
    #[error(
        "session key `{path}` is corrupt ({len} bytes, expected {SESSION_KEY_LEN}); refusing to \
         regenerate it (that would invalidate every live MCP session) - restore or delete it"
    )]
    Corrupt { path: String, len: usize },
    #[error("operating-system randomness is unavailable")]
    Random,
}

fn key_io(path: &Path, e: &std::io::Error) -> SessionKeyError {
    SessionKeyError::Io {
        path: path.display().to_string(),
        message: e.to_string(),
    }
}

/// The 32-byte HMAC secret signing every `Mcp-Session-Id`.
#[derive(Clone, PartialEq, Eq)]
pub struct SessionKey([u8; SESSION_KEY_LEN]);

impl std::fmt::Debug for SessionKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SessionKey(<redacted>)")
    }
}

impl SessionKey {
    /// A key from raw bytes (tests, key injection).
    pub const fn from_bytes(bytes: [u8; SESSION_KEY_LEN]) -> Self {
        Self(bytes)
    }

    /// A fresh key from the OS CSPRNG.
    pub fn generate() -> Result<Self, SessionKeyError> {
        let mut bytes = [0_u8; SESSION_KEY_LEN];
        fill_random(&mut bytes)?;
        Ok(Self(bytes))
    }

    /// An in-memory key for tests and in-memory servers: sessions it signs do NOT survive a
    /// restart. Never fails (falls back to hashed process entropy without an OS CSPRNG).
    pub fn ephemeral() -> Self {
        Self::generate().unwrap_or_else(|_| Self(fallback_entropy()))
    }

    /// Read an existing key file (exactly [`SESSION_KEY_LEN`] raw bytes).
    pub fn load(path: &Path) -> Result<Self, SessionKeyError> {
        let bytes = std::fs::read(path).map_err(|e| key_io(path, &e))?;
        let key: [u8; SESSION_KEY_LEN] =
            bytes
                .as_slice()
                .try_into()
                .map_err(|_| SessionKeyError::Corrupt {
                    path: path.display().to_string(),
                    len: bytes.len(),
                })?;
        Ok(Self(key))
    }

    /// `{data_dir}/session.key`: loaded when present (a corrupt file is an error, never
    /// regenerated), else created exactly once. Creation writes a private (`0600` on Unix),
    /// fsynced temp file and hard-links it into place, so the key file is never observed
    /// half-written and two racing servers converge on ONE key (the loser reads the winner's).
    pub fn load_or_create(data_dir: &Path) -> Result<Self, SessionKeyError> {
        let path = data_dir.join(SESSION_KEY_FILE);
        match std::fs::metadata(&path) {
            Ok(_) => return Self::load(&path),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(key_io(&path, &e)),
        }
        std::fs::create_dir_all(data_dir).map_err(|e| key_io(data_dir, &e))?;
        let key = Self::generate()?;
        let mut suffix = [0_u8; 8];
        fill_random(&mut suffix)?;
        let tmp = data_dir.join(format!(
            "{SESSION_KEY_FILE}.tmp-{}-{}",
            std::process::id(),
            hex_encode(&suffix)
        ));
        write_private(&tmp, &key.0)?;
        let linked = std::fs::hard_link(&tmp, &path);
        // Best effort: a stray temp file holds no secret anyone else can read (mode 0600).
        let _ = std::fs::remove_file(&tmp);
        match linked {
            Ok(()) => Ok(key),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Self::load(&path),
            Err(e) => Err(key_io(&path, &e)),
        }
    }
}

/// Create `path` exclusively, owner-only (`0600` on Unix), write `bytes` and fsync.
fn write_private(path: &Path, bytes: &[u8]) -> Result<(), SessionKeyError> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path).map_err(|e| key_io(path, &e))?;
    file.write_all(bytes).map_err(|e| key_io(path, &e))?;
    file.sync_all().map_err(|e| key_io(path, &e))
}

/// What a verified session id names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionClaims {
    pub repo_id: String,
    pub agent_id: String,
    /// Random per-session nonce (hex): distinguishes sessions of the same agent and repo.
    pub nonce: String,
    pub issued_at_ms: u64,
}

/// Why a presented session id was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TokenError {
    #[error("malformed MCP session id")]
    Malformed,
    /// Tampered, forged, or signed under another server key.
    #[error("MCP session id signature mismatch")]
    BadSignature,
}

/// Mints and verifies stateless `Mcp-Session-Id`s under one [`SessionKey`].
#[derive(Debug, Clone)]
pub struct SessionSigner {
    key: SessionKey,
}

impl SessionSigner {
    pub fn new(key: SessionKey) -> Self {
        Self { key }
    }

    /// A signer over [`SessionKey::ephemeral`]: tokens die with the process.
    pub fn ephemeral() -> Self {
        Self::new(SessionKey::ephemeral())
    }

    /// A signer over `{data_dir}/session.key` ([`SessionKey::load_or_create`]).
    pub fn load_or_create(data_dir: &Path) -> Result<Self, SessionKeyError> {
        SessionKey::load_or_create(data_dir).map(Self::new)
    }

    /// Mint a new session id for `agent_id` on `repo_id` with a fresh random nonce.
    pub fn mint(&self, repo_id: &str, agent_id: &str, issued_at_ms: u64) -> String {
        let mut nonce = [0_u8; NONCE_LEN];
        if fill_random(&mut nonce).is_err() {
            for (dst, src) in nonce.iter_mut().zip(fallback_entropy().iter()) {
                *dst = *src;
            }
        }
        self.mint_with_nonce(repo_id, agent_id, &hex_encode(&nonce), issued_at_ms)
    }

    /// [`Self::mint`] with an explicit nonce (deterministic tests).
    pub fn mint_with_nonce(
        &self,
        repo_id: &str,
        agent_id: &str,
        nonce: &str,
        issued_at_ms: u64,
    ) -> String {
        let issued = issued_at_ms.to_string();
        let payload = encode_payload(&[TOKEN_VERSION, repo_id, agent_id, nonce, &issued]);
        let tag = self.tag(&payload);
        format!(
            "{TOKEN_VERSION}.{}.{}",
            hex_encode(&payload),
            hex_encode(&tag)
        )
    }

    fn tag(&self, payload: &[u8]) -> [u8; 32] {
        let mut message = Vec::with_capacity(MAC_DOMAIN.len() + payload.len());
        message.extend_from_slice(MAC_DOMAIN);
        message.extend_from_slice(payload);
        hmac_sha256(&self.key.0, &message)
    }

    /// Verify `token` (constant-time tag check over the exact payload bytes received) and return
    /// what it names. The caller still checks the claims against the request's repo and Bearer
    /// agent.
    pub fn verify(&self, token: &str) -> Result<SessionClaims, TokenError> {
        if token.len() > MAX_TOKEN_LEN {
            return Err(TokenError::Malformed);
        }
        let mut parts = token.split('.');
        let (Some(version), Some(payload_hex), Some(tag_hex), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(TokenError::Malformed);
        };
        if version != TOKEN_VERSION {
            return Err(TokenError::Malformed);
        }
        let payload = hex_decode(payload_hex).ok_or(TokenError::Malformed)?;
        let tag = hex_decode(tag_hex).ok_or(TokenError::Malformed)?;
        if !constant_time_eq(&self.tag(&payload), &tag) {
            return Err(TokenError::BadSignature);
        }
        let fields = decode_payload(&payload).ok_or(TokenError::Malformed)?;
        let [field_version, repo_id, agent_id, nonce, issued] = fields.as_slice() else {
            return Err(TokenError::Malformed);
        };
        if field_version != TOKEN_VERSION {
            return Err(TokenError::Malformed);
        }
        Ok(SessionClaims {
            repo_id: repo_id.clone(),
            agent_id: agent_id.clone(),
            nonce: nonce.clone(),
            issued_at_ms: issued.parse().map_err(|_| TokenError::Malformed)?,
        })
    }
}

/// Concatenate `fields`, each as a big-endian `u32` byte length followed by its UTF-8 bytes.
fn encode_payload(fields: &[&str]) -> Vec<u8> {
    let mut out = Vec::new();
    for field in fields {
        let len = u32::try_from(field.len()).unwrap_or(u32::MAX);
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(field.as_bytes());
    }
    out
}

/// Inverse of [`encode_payload`]; `None` on any truncation, overrun or non-UTF-8 field.
fn decode_payload(mut rest: &[u8]) -> Option<Vec<String>> {
    let mut fields = Vec::new();
    while !rest.is_empty() {
        if fields.len() >= MAX_FIELDS {
            return None;
        }
        let (len, tail) = rest.split_first_chunk::<4>()?;
        let len = usize::try_from(u32::from_be_bytes(*len)).ok()?;
        if tail.len() < len {
            return None;
        }
        let (field, tail) = tail.split_at(len);
        fields.push(String::from_utf8(field.to_vec()).ok()?);
        rest = tail;
    }
    Some(fields)
}

#[cfg(test)]
mod tests {
    use super::{
        MAX_CLIENT_NAME_LEN, SESSION_KEY_FILE, SESSION_TAG_LEN, SessionKey, SessionKeyError,
        SessionSigner, TokenError, constant_time_eq, hex_decode, hex_encode, hmac_sha256,
        sanitize_client_name, session_tag,
    };
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn scratch(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "sace-session-key-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn hmac_sha256_matches_rfc_4231_vectors() {
        // Test case 1: 20-byte key.
        assert_eq!(
            hex_encode(&hmac_sha256(&[0x0b; 20], b"Hi There")),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
        // Test case 2: short key.
        assert_eq!(
            hex_encode(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        // Test case 6: key longer than the block size is hashed first.
        assert_eq!(
            hex_encode(&hmac_sha256(
                &[0xaa; 131],
                b"Test Using Larger Than Block-Size Key - Hash Key First"
            )),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }

    #[test]
    fn session_tags_are_short_stable_non_secret_sha256_prefixes() {
        let signer = SessionSigner::new(SessionKey::from_bytes([3; 32]));
        let a = signer.mint("repo", "mac-t3", 1);
        let b = signer.mint("repo", "mac-t3", 1);
        let tag = session_tag(&a);
        assert_eq!(tag.len(), SESSION_TAG_LEN);
        assert!(
            tag.bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
        );
        assert_eq!(tag, session_tag(&a), "stable");
        assert_ne!(
            tag,
            session_tag(&b),
            "distinct sessions of one token get distinct tags"
        );
        // SHA-256("abc") = ba7816bf8f01...
        assert_eq!(session_tag("abc"), "ba7816bf8f01");
    }

    #[test]
    fn client_names_are_sanitized_for_display() {
        assert_eq!(
            sanitize_client_name("  claude-code ").as_deref(),
            Some("claude-code")
        );
        assert_eq!(
            sanitize_client_name("Codex CLI").as_deref(),
            Some("Codex CLI")
        );
        assert_eq!(
            sanitize_client_name("evil<script>\n").as_deref(),
            Some("evilscript")
        );
        assert_eq!(sanitize_client_name("   "), None);
        assert_eq!(sanitize_client_name("\u{1F600}"), None);
        let long = "x".repeat(200);
        assert_eq!(
            sanitize_client_name(&long).map(|name| name.len()),
            Some(MAX_CLIENT_NAME_LEN)
        );
        let token_like = format!("{}abc", crate::auth::TOKEN_PREFIX);
        assert_eq!(sanitize_client_name(&token_like), None);
    }

    #[test]
    fn helpers_are_exact() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
        assert_eq!(hex_decode("00ff10"), Some(vec![0, 255, 16]));
        assert_eq!(hex_decode("0"), None);
        assert_eq!(hex_decode("zz"), None);
    }

    #[test]
    fn tokens_round_trip_and_bind_repo_agent_and_nonce() {
        let signer = SessionSigner::new(SessionKey::from_bytes([7; 32]));
        let a = signer.mint("repo", "agent-1", 42);
        let b = signer.mint("repo", "agent-1", 42);
        assert_ne!(a, b, "every session gets its own nonce");
        let claims = signer.verify(&a).unwrap();
        assert_eq!(claims.repo_id, "repo");
        assert_eq!(claims.agent_id, "agent-1");
        assert_eq!(claims.issued_at_ms, 42);
        assert_ne!(claims.nonce, signer.verify(&b).unwrap().nonce);
        // A token is a valid header value (visible ASCII only).
        assert!(a.bytes().all(|c| c.is_ascii_graphic()));
    }

    #[test]
    fn tampered_forged_and_foreign_key_tokens_are_rejected() {
        let signer = SessionSigner::new(SessionKey::from_bytes([1; 32]));
        let token = signer.mint_with_nonce("repo", "agent", "n0", 7);
        // Swap the agent inside the payload but keep the tag: signature mismatch.
        let forged_payload = signer.mint_with_nonce("repo", "intruder", "n0", 7);
        let (head, tag) = token.rsplit_once('.').unwrap();
        let (forged_head, _) = forged_payload.rsplit_once('.').unwrap();
        assert_ne!(head, forged_head);
        assert_eq!(
            signer.verify(&format!("{forged_head}.{tag}")),
            Err(TokenError::BadSignature)
        );
        // Flip one hex digit of the tag.
        let mut flipped = token.clone().into_bytes();
        let last = flipped.len() - 1;
        flipped[last] = if flipped[last] == b'0' { b'1' } else { b'0' };
        assert_eq!(
            signer.verify(&String::from_utf8(flipped).unwrap()),
            Err(TokenError::BadSignature)
        );
        // Signed under another server key.
        let other = SessionSigner::new(SessionKey::from_bytes([2; 32]));
        assert_eq!(other.verify(&token), Err(TokenError::BadSignature));
        // Garbage.
        for junk in [
            "",
            "s1",
            "s1.zz.00",
            "s2.00.00",
            "a.b.c.d",
            &"f".repeat(5000),
        ] {
            assert_eq!(signer.verify(junk), Err(TokenError::Malformed), "{junk:?}");
        }
        assert!(signer.verify(&token).is_ok());
    }

    #[test]
    fn session_key_is_created_once_private_and_survives_reopen() {
        let dir = scratch("create");
        let first = SessionKey::load_or_create(&dir).unwrap();
        let again = SessionKey::load_or_create(&dir).unwrap();
        assert_eq!(first, again, "the key is never regenerated");
        let path = dir.join(SESSION_KEY_FILE);
        assert_eq!(std::fs::read(&path).unwrap().len(), 32);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "session.key must be owner-only");
        }
        // A token minted before a "restart" verifies after it.
        let token = SessionSigner::new(first).mint("r", "a", 1);
        let reopened = SessionSigner::load_or_create(&dir).unwrap();
        assert_eq!(reopened.verify(&token).unwrap().agent_id, "a");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_session_key_is_an_error_not_a_new_key() {
        let dir = scratch("corrupt");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(SESSION_KEY_FILE);
        std::fs::write(&path, b"short").unwrap();
        assert!(matches!(
            SessionKey::load_or_create(&dir),
            Err(SessionKeyError::Corrupt { len: 5, .. })
        ));
        assert_eq!(std::fs::read(&path).unwrap(), b"short", "left untouched");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
