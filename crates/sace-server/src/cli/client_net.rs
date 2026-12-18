//! Network policy of the CLI's daemon client (#251): timeouts, failure classes and retries.
//!
//! - **Timeouts.** Connecting (TCP + TLS handshake) is bounded by
//!   `$SACE_HTTP_CONNECT_TIMEOUT_SECS` (default 10s). Sending a request and reading its whole
//!   response is bounded by `$SACE_HTTP_READ_TIMEOUT_SECS` (default 300s: `GET`s and quick
//!   `sgp` calls), or by `$SACE_HTTP_LONG_READ_TIMEOUT_SECS` (default 3600s, above the test
//!   runner's 300s per-suite ceiling) for mutating REST calls and slow `sgp` calls (`test`,
//!   `commit`, `preview`, `run`, `pr`, refactors, `--validate`). A stalled server therefore
//!   fails instead of hanging.
//! - **Classification.** A failure before the request was sent (refused, no route to host,
//!   connect timeout, reset during the TLS / HTTP handshake) is [`FailureKind::NotSent`]; a
//!   failure after it may have reached the server (reset mid-request, response timeout) is
//!   [`FailureKind::MaybeSent`]; a rejected server certificate is [`FailureKind::TlsRejected`].
//! - **Retries.** Only for a remote server (a refused loopback port means the local daemon is
//!   down, which `sace`'s own start-up probing handles): `NotSent` is retried for any request,
//!   a dropped `MaybeSent` only for read-only `GET`s (never a response timeout, an SGP pipeline
//!   or another mutating call).
//!   `TlsRejected` fails fast.

use crate::http_client::{CONNECT_TIMEOUT_DETAIL, HttpClientError, RESPONSE_TIMEOUT_DETAIL};
use std::fmt;
use std::time::Duration;

/// Seconds allowed for TCP connect plus the TLS handshake.
pub(crate) const CONNECT_TIMEOUT_ENV: &str = "SACE_HTTP_CONNECT_TIMEOUT_SECS";
/// Seconds allowed to send a request and read its response.
pub(crate) const READ_TIMEOUT_ENV: &str = "SACE_HTTP_READ_TIMEOUT_SECS";
/// [`READ_TIMEOUT_ENV`] for slow operations (tests, commits, PR slicing, REST calls).
pub(crate) const LONG_READ_TIMEOUT_ENV: &str = "SACE_HTTP_LONG_READ_TIMEOUT_SECS";

const DEFAULT_CONNECT_SECS: u64 = 10;
const DEFAULT_READ_SECS: u64 = 300;
const DEFAULT_LONG_READ_SECS: u64 = 3_600;

/// Retries of a remote request that failed transiently (see the module docs).
pub(crate) const REMOTE_RETRIES: u32 = 3;
/// First retry delay; doubled per retry up to [`MAX_RETRY_DELAY`].
pub(crate) const RETRY_BASE: Duration = Duration::from_millis(250);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(2);

/// The client's connect, read and long-read timeouts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NetTimeouts {
    pub(crate) connect: Duration,
    pub(crate) read: Duration,
    pub(crate) long_read: Duration,
}

impl Default for NetTimeouts {
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(DEFAULT_CONNECT_SECS),
            read: Duration::from_secs(DEFAULT_READ_SECS),
            long_read: Duration::from_secs(DEFAULT_LONG_READ_SECS),
        }
    }
}

impl NetTimeouts {
    /// The timeouts named by the environment; a missing, zero or unparsable value keeps the
    /// default (a typo must not make every command hang or fail).
    pub(crate) fn from_env(env: impl Fn(&str) -> Option<String>) -> Self {
        let defaults = Self::default();
        let secs = |name: &str, default: Duration| {
            env(name)
                .and_then(|raw| raw.trim().parse::<u64>().ok())
                .filter(|secs| *secs > 0)
                .map_or(default, Duration::from_secs)
        };
        Self {
            connect: secs(CONNECT_TIMEOUT_ENV, defaults.connect),
            read: secs(READ_TIMEOUT_ENV, defaults.read),
            long_read: secs(LONG_READ_TIMEOUT_ENV, defaults.long_read),
        }
    }

    /// The process environment's timeouts.
    pub(crate) fn from_process_env() -> Self {
        Self::from_env(|name| std::env::var(name).ok())
    }
}

/// What was wrong with a rejected server certificate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CertProblem {
    /// The certificate names another host than the one dialled.
    NameMismatch,
    /// The certificate is not signed by a trusted CA (or the pinned one).
    UnknownIssuer,
    /// The certificate has expired or is not yet valid.
    Expired,
    /// Any other certificate or handshake rejection.
    Other,
}

/// When a request failed, which decides whether it may be retried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FailureKind {
    /// Connecting failed or timed out (refused, no route to host, reset during the TLS / HTTP
    /// handshake): the request was never sent.
    NotSent { timed_out: bool },
    /// The request may have reached the server (reset mid-request, or no response in time).
    MaybeSent { timed_out: bool },
    /// The server's TLS certificate was rejected: fatal, never retried.
    TlsRejected(CertProblem),
}

/// The class of a transport-level failure; `None` for HTTP statuses, JSON and config errors.
pub(crate) fn classify(error: &HttpClientError) -> Option<FailureKind> {
    match error {
        HttpClientError::Transport(detail) => {
            let not_sent = ["connect ", "tls handshake", "http handshake"]
                .iter()
                .any(|prefix| detail.starts_with(prefix));
            Some(if detail.starts_with(RESPONSE_TIMEOUT_DETAIL) {
                FailureKind::MaybeSent { timed_out: true }
            } else if not_sent {
                FailureKind::NotSent {
                    timed_out: detail.starts_with(CONNECT_TIMEOUT_DETAIL),
                }
            } else {
                FailureKind::MaybeSent { timed_out: false }
            })
        }
        HttpClientError::Tls(detail) if detail.starts_with("handshake with") => {
            Some(FailureKind::TlsRejected(cert_problem(detail)))
        }
        _ => None,
    }
}

/// Read the rustls rejection reason out of a handshake error's text.
pub(crate) fn cert_problem(detail: &str) -> CertProblem {
    let lower = detail.to_ascii_lowercase();
    if lower.contains("notvalidforname") || lower.contains("not valid for name") {
        CertProblem::NameMismatch
    } else if lower.contains("unknownissuer")
        || lower.contains("unknown issuer")
        || lower.contains("badsignature")
    {
        CertProblem::UnknownIssuer
    } else if lower.contains("expired") || lower.contains("notvalidyet") {
        CertProblem::Expired
    } else {
        CertProblem::Other
    }
}

/// Whether a failure of `kind` may be retried; `idempotent` marks a read-only request.
pub(crate) fn should_retry(kind: FailureKind, idempotent: bool) -> bool {
    match kind {
        FailureKind::NotSent { .. } => true,
        // A response timeout is not retried: the server is alive but slow, and another full
        // timeout per retry would multiply the wait.
        FailureKind::MaybeSent { timed_out } => idempotent && !timed_out,
        FailureKind::TlsRejected(_) => false,
    }
}

/// The delay before retry `attempt` (0-based): `base`, doubled per retry, capped at 2s.
pub(crate) fn retry_delay(base: Duration, attempt: u32) -> Duration {
    base.saturating_mul(1_u32 << attempt.min(8))
        .min(MAX_RETRY_DELAY)
}

/// What a rejected certificate means and how to fix it.
pub(crate) fn cert_advice(problem: CertProblem) -> &'static str {
    match problem {
        CertProblem::NameMismatch => {
            "its TLS certificate does not match this host name; use the exact host the \
             certificate was issued for in --server / --url"
        }
        CertProblem::UnknownIssuer => {
            "its TLS certificate is not signed by the trusted CA; pass the server's CA bundle \
             with --ca or $SACE_CA_PEM"
        }
        CertProblem::Expired => {
            "its TLS certificate has expired or is not yet valid; renew the server certificate \
             or check this machine's clock"
        }
        CertProblem::Other => "the TLS handshake was rejected",
    }
}

/// A CLI network failure: its class plus a friendly message (no raw OS error text).
#[derive(Debug)]
pub(crate) struct NetError {
    pub(crate) kind: FailureKind,
    pub(crate) message: String,
}

impl fmt::Display for NetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for NetError {}

/// Append what a network failure of `sgp <command>` means for the staged transaction `tx`
/// (see [`tx_note`]); other errors pass through unchanged.
pub(crate) fn with_sgp_tx_note(
    error: Box<dyn std::error::Error + Send + Sync>,
    command: &str,
    tx: Option<u64>,
) -> Box<dyn std::error::Error + Send + Sync> {
    let Some(net) = error.downcast_ref::<NetError>() else {
        return error;
    };
    let mutating = matches!(
        command,
        "edit"
            | "write-file"
            | "delete-file"
            | "rename"
            | "move"
            | "replace"
            | "commit"
            | "pr"
            | "export-git"
            | "run"
            | "tx"
            | "cleanup"
    );
    let note = tx_note(net.kind, command, mutating, tx);
    // A plain message from here on, so an outer caller never appends the note twice.
    format!("{}; {note}", net.message).into()
}

/// The note appended to an `sgp <command>` network failure about the staged transaction.
/// The server never aborts a transaction because a client vanished (it stays open until its
/// lease expires, 15 minutes idle by default), so only a possibly-delivered mutating request
/// has an unknown outcome.
pub(crate) fn tx_note(kind: FailureKind, command: &str, mutating: bool, tx: Option<u64>) -> String {
    let tx = tx.map_or_else(
        || "the staged transaction".to_owned(),
        |id| format!("tx {id}"),
    );
    match kind {
        FailureKind::NotSent { .. } | FailureKind::TlsRejected(_) => format!(
            "the request never reached the server, so {tx} is unaffected; fix the connection \
             and rerun `sgp {command}`"
        ),
        FailureKind::MaybeSent { .. } if mutating => format!(
            "the request may have reached the server, so its outcome is unknown; {tx} stays \
             open on the server until its lease expires: check `sgp tx list` / `sgp tx show \
             <id>` and `sgp diff` before rerunning `sgp {command}`"
        ),
        FailureKind::MaybeSent { .. } => format!(
            "{tx} is unaffected (it stays open on the server until its lease expires); rerun \
             `sgp {command}`"
        ),
    }
}
