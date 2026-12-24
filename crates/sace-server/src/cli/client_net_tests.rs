//! Daemon client timeouts, failure classes, bounded retries and TLS rejection (#251).

use super::client::LocalDaemonClient;
use super::client_net::{
    CONNECT_TIMEOUT_ENV, CertProblem, FailureKind, LONG_READ_TIMEOUT_ENV, NetError, NetTimeouts,
    READ_TIMEOUT_ENV, REMOTE_RETRIES, cert_problem, classify, retry_delay, should_retry, tx_note,
    with_sgp_tx_note as with_tx_note,
};
use crate::http_client::HttpClientError;
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

fn short_timeouts() -> NetTimeouts {
    NetTimeouts {
        // Generous: Winsock may take over two seconds to refuse a closed port.
        connect: Duration::from_secs(10),
        read: Duration::from_millis(300),
        long_read: Duration::from_millis(400),
    }
}

/// A server that counts accepted connections, then holds each open unanswered (`hold`) or
/// drops it at once.
async fn counting_server(hold: bool) -> std::io::Result<(std::net::SocketAddr, Arc<AtomicUsize>)> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let accepted = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&accepted);
    tokio::spawn(async move {
        let mut parked = Vec::new();
        while let Ok((socket, _)) = listener.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
            if hold {
                // Never answer: the client's read timeout must fire.
                parked.push(socket);
            } else {
                drop(socket);
            }
        }
    });
    Ok((addr, accepted))
}

fn net_kind(error: &(dyn std::error::Error + Send + Sync + 'static)) -> Option<FailureKind> {
    error.downcast_ref::<NetError>().map(|net| net.kind)
}

#[tokio::test]
async fn stalled_server_hits_the_read_timeout_and_a_pipeline_is_never_retried() -> TestResult {
    let (addr, accepted) = counting_server(true).await?;
    let url = format!("http://{addr}");
    let mut client = LocalDaemonClient::remote(&format!("{url}/v1/repos/demo/sgp"), "tok", None)?
        .with_net_policy(short_timeouts(), 2, Duration::from_millis(10));
    let started = tokio::time::Instant::now();
    let error = tokio::time::timeout(
        Duration::from_secs(10),
        client.post_sgp(&json!({"steps": []}), None, None, None),
    )
    .await
    .map_err(|_| "the read timeout never fired")?
    .err()
    .ok_or("expected a timeout")?;
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(
        net_kind(error.as_ref()),
        Some(FailureKind::MaybeSent { timed_out: true })
    );
    let message = error.to_string();
    assert!(message.contains("did not answer within 300ms"), "{message}");
    assert!(message.contains(READ_TIMEOUT_ENV), "{message}");
    assert_eq!(
        accepted.load(Ordering::SeqCst),
        1,
        "a pipeline is never retried"
    );

    // Slow operations (`sgp test`, `commit`, ...) get the long read timeout.
    client.set_long_reads(true);
    let long = client
        .post_sgp(&json!({"steps": []}), None, None, None)
        .await
        .err()
        .ok_or("expected a timeout")?
        .to_string();
    assert!(long.contains("did not answer within 400ms"), "{long}");
    assert!(long.contains(LONG_READ_TIMEOUT_ENV), "{long}");
    assert_eq!(accepted.load(Ordering::SeqCst), 2);

    // Even a read-only GET is not retried after a response timeout: the server is slow, not
    // gone, and each retry would cost another full timeout.
    let rest = LocalDaemonClient::remote(&url, "tok", None)?.with_net_policy(
        short_timeouts(),
        2,
        Duration::from_millis(10),
    );
    let error = rest
        .get("/v1/repos")
        .await
        .err()
        .ok_or("expected a timeout")?;
    assert_eq!(
        net_kind(error.as_ref()),
        Some(FailureKind::MaybeSent { timed_out: true })
    );
    assert_eq!(accepted.load(Ordering::SeqCst), 3);
    Ok(())
}

#[tokio::test]
async fn dropped_connection_retries_only_read_only_calls() -> TestResult {
    let (addr, accepted) = counting_server(false).await?;
    let url = format!("http://{addr}");
    let client = LocalDaemonClient::remote(&url, "tok", None)?.with_net_policy(
        short_timeouts(),
        3,
        Duration::from_millis(5),
    );
    let error = client
        .post("/v1/repos/demo/commit", &json!({}))
        .await
        .err()
        .ok_or("expected a dropped connection")?;
    assert_eq!(
        net_kind(error.as_ref()),
        Some(FailureKind::MaybeSent { timed_out: false })
    );
    assert_eq!(
        error.to_string(),
        format!("the SACE server at {url} dropped the connection; check the server log and retry")
    );
    assert_eq!(
        accepted.load(Ordering::SeqCst),
        1,
        "a mutating POST is never retried"
    );
    let _ = client
        .get("/v1/repos")
        .await
        .err()
        .ok_or("expected a failure")?;
    assert_eq!(
        accepted.load(Ordering::SeqCst),
        5,
        "1 + 3 retries of the GET"
    );
    Ok(())
}

#[tokio::test]
async fn closed_remote_port_is_transient_and_retried_with_backoff() -> TestResult {
    let dead = std::net::TcpListener::bind("127.0.0.1:0")?.local_addr()?;
    let url = format!("http://{dead}");
    let base = Duration::from_millis(40);
    let client =
        LocalDaemonClient::remote(&url, "tok", None)?.with_net_policy(short_timeouts(), 3, base);
    let started = tokio::time::Instant::now();
    let error = client
        .post_sgp(&json!({"steps": []}), None, None, None)
        .await
        .err()
        .ok_or("expected a refused connection")?;
    let elapsed = started.elapsed();
    assert_eq!(
        net_kind(error.as_ref()),
        Some(FailureKind::NotSent { timed_out: false })
    );
    // 40 + 80 + 160ms of backoff: the request was never sent, so even a pipeline retries.
    assert!(elapsed >= Duration::from_millis(280), "{elapsed:?}");
    assert_eq!(
        error.to_string(),
        format!(
            "cannot reach the SACE server at {url}; check the address and that the server is \
             running"
        )
    );

    // The local daemon is never retried: a refused loopback port means it is down.
    assert_eq!(LocalDaemonClient::at(dead, "tok", None)?.retries(), 0);
    assert_eq!(client.retries(), 3);
    assert_eq!(
        LocalDaemonClient::remote(&url, "tok", None)?.retries(),
        REMOTE_RETRIES
    );
    Ok(())
}

/// A CA, and an HTTPS server whose leaf certificate (signed by it) names only `leaf_host`.
/// `port` is a relay in front of the server that counts every accepted connection.
struct TlsFixture {
    ca_pem: std::path::PathBuf,
    port: u16,
    accepted: Arc<AtomicUsize>,
    _scratch: sace_host::ScratchDir,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
}

type CaIssuer = rcgen::Issuer<'static, rcgen::KeyPair>;

fn ca(
    scratch: &std::path::Path,
    name: &str,
) -> Result<(CaIssuer, std::path::PathBuf), Box<dyn std::error::Error + Send + Sync>> {
    use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
    let key = KeyPair::generate_for(&rcgen::PKCS_ED25519)?;
    let mut params = CertificateParams::new(Vec::<String>::new())?;
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, format!("sace test {name}"));
    let cert = params.self_signed(&key)?;
    let path = scratch.join(name);
    std::fs::write(&path, cert.pem())?;
    Ok((rcgen::Issuer::new(params, key), path))
}

async fn tls_server(
    leaf_host: &str,
) -> Result<TlsFixture, Box<dyn std::error::Error + Send + Sync>> {
    crate::tls::install_crypto_provider();
    let scratch = sace_host::ScratchDir::new("sace-client-tls")?;
    let (issuer, ca_pem) = ca(scratch.path(), "ca.pem")?;
    let leaf_key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519)?;
    let leaf =
        rcgen::CertificateParams::new(vec![leaf_host.to_owned()])?.signed_by(&leaf_key, &issuer)?;
    let cert_pem = scratch.path().join("server.pem");
    let key_pem = scratch.path().join("server.key");
    std::fs::write(&cert_pem, leaf.pem())?;
    std::fs::write(&key_pem, leaf_key.serialize_pem())?;
    let server_tls = crate::tls::load_server_config(&crate::tls::TlsConfig {
        cert_pem,
        key_pem,
        client_ca_pem: None,
        require_pq: false,
    })?;
    let app = axum::Router::new().route("/v1/repos", axum::routing::get(|| async { "{}" }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let backend = listener.local_addr()?;
    let relay = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = relay.local_addr()?.port();
    let accepted = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&accepted);
    tokio::spawn(async move {
        while let Ok((mut inbound, _)) = relay.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                if let Ok(mut outbound) = tokio::net::TcpStream::connect(backend).await {
                    let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
                }
            });
        }
    });
    let (shutdown, stop) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(crate::tls::serve_https(listener, server_tls, app, async {
        let _ = stop.await;
    }));
    Ok(TlsFixture {
        ca_pem,
        port,
        accepted,
        _scratch: scratch,
        shutdown: Some(shutdown),
    })
}

#[tokio::test]
async fn tls_name_mismatch_and_unknown_ca_fail_fast_with_advice() -> TestResult {
    let mut fixture = tls_server("elsewhere.invalid").await?;
    let url = format!("https://localhost:{}", fixture.port);
    let retry_base = Duration::from_millis(10);
    let client = LocalDaemonClient::remote(&url, "tok", Some(fixture.ca_pem.clone()))?
        .with_net_policy(short_timeouts(), 3, retry_base);
    let error = client
        .get("/v1/repos")
        .await
        .err()
        .ok_or("expected a TLS rejection")?;
    // Counted, not timed: Windows may take over two seconds to refuse `localhost` on `::1`
    // before the client reaches the server on 127.0.0.1.
    assert_eq!(
        fixture.accepted.load(Ordering::SeqCst),
        1,
        "a TLS rejection must not be retried"
    );
    assert_eq!(
        net_kind(error.as_ref()),
        Some(FailureKind::TlsRejected(CertProblem::NameMismatch))
    );
    let message = error.to_string();
    for needle in [
        "cannot verify the SACE server at https://localhost:",
        "does not match this host name",
        "--server / --url",
        "sace connect",
        "not retried",
    ] {
        assert!(message.contains(needle), "missing `{needle}`: {message}");
    }

    // Trusting another CA is an unknown issuer.
    let other = sace_host::ScratchDir::new("sace-client-tls-other")?;
    let (_, other_ca) = ca(other.path(), "other.pem")?;
    let client = LocalDaemonClient::remote(&url, "tok", Some(other_ca))?.with_net_policy(
        short_timeouts(),
        3,
        retry_base,
    );
    let error = client
        .get("/v1/repos")
        .await
        .err()
        .ok_or("expected a TLS rejection")?;
    assert_eq!(
        net_kind(error.as_ref()),
        Some(FailureKind::TlsRejected(CertProblem::UnknownIssuer))
    );
    assert_eq!(
        fixture.accepted.load(Ordering::SeqCst),
        2,
        "an unknown issuer must not be retried"
    );
    assert!(
        error.to_string().contains("--ca or $SACE_CA_PEM"),
        "{error}"
    );
    if let Some(shutdown) = fixture.shutdown.take() {
        let _ = shutdown.send(());
    }
    Ok(())
}

#[test]
fn classifier_maps_representative_transport_errors() {
    let transport = |detail: &str| HttpClientError::Transport(detail.to_owned());
    for (detail, kind) in [
        (
            "connect 10.0.0.9:8443: No route to host (os error 65)",
            FailureKind::NotSent { timed_out: false },
        ),
        (
            "connect 127.0.0.1:9: Connection refused (os error 61)",
            FailureKind::NotSent { timed_out: false },
        ),
        (
            "connect timed out 10.0.0.9:8443 after 10000ms",
            FailureKind::NotSent { timed_out: true },
        ),
        (
            "tls handshake with host:443: connection reset by peer",
            FailureKind::NotSent { timed_out: false },
        ),
        (
            "http handshake: connection closed",
            FailureKind::NotSent { timed_out: false },
        ),
        (
            "send request: connection closed before message completed",
            FailureKind::MaybeSent { timed_out: false },
        ),
        (
            "read response body: unexpected EOF",
            FailureKind::MaybeSent { timed_out: false },
        ),
        (
            "response timed out host:443 after 300000ms",
            FailureKind::MaybeSent { timed_out: true },
        ),
    ] {
        assert_eq!(classify(&transport(detail)), Some(kind), "{detail}");
    }
    let tls = |detail: &str| HttpClientError::Tls(detail.to_owned());
    assert_eq!(
        classify(&tls(
            "handshake with h:443 failed: invalid peer certificate: NotValidForName"
        )),
        Some(FailureKind::TlsRejected(CertProblem::NameMismatch))
    );
    assert_eq!(
        cert_problem("invalid peer certificate: Expired"),
        CertProblem::Expired
    );
    assert_eq!(
        cert_problem("invalid peer certificate: UnknownIssuer"),
        CertProblem::UnknownIssuer
    );
    assert_eq!(
        cert_problem("invalid peer certificate: BadSignature"),
        CertProblem::UnknownIssuer
    );
    // A bad CA bundle at construction is a configuration error, not a handshake.
    assert_eq!(classify(&tls("cannot read ca.pem")), None);
    assert_eq!(classify(&HttpClientError::Config("bad token".into())), None);

    assert!(should_retry(
        FailureKind::NotSent { timed_out: true },
        false
    ));
    assert!(!should_retry(
        FailureKind::MaybeSent { timed_out: true },
        false
    ));
    assert!(!should_retry(
        FailureKind::MaybeSent { timed_out: true },
        true
    ));
    assert!(should_retry(
        FailureKind::MaybeSent { timed_out: false },
        true
    ));
    assert!(!should_retry(
        FailureKind::TlsRejected(CertProblem::Other),
        true
    ));
    assert_eq!(
        retry_delay(Duration::from_millis(250), 0),
        Duration::from_millis(250)
    );
    assert_eq!(
        retry_delay(Duration::from_millis(250), 2),
        Duration::from_secs(1)
    );
    assert_eq!(
        retry_delay(Duration::from_millis(250), 9),
        Duration::from_secs(2)
    );
}

#[test]
fn timeouts_come_from_the_environment_with_safe_defaults() {
    assert_eq!(NetTimeouts::from_env(|_| None), NetTimeouts::default());
    let defaults = NetTimeouts::default();
    assert_eq!(defaults.connect, Duration::from_secs(10));
    assert!(
        defaults.long_read > Duration::from_mins(5),
        "above the test runner ceiling"
    );
    let env = |name: &str| match name {
        CONNECT_TIMEOUT_ENV => Some("3".to_owned()),
        READ_TIMEOUT_ENV => Some("0".to_owned()),
        LONG_READ_TIMEOUT_ENV => Some("soon".to_owned()),
        _ => None,
    };
    let timeouts = NetTimeouts::from_env(env);
    assert_eq!(timeouts.connect, Duration::from_secs(3));
    assert_eq!(timeouts.read, defaults.read, "zero keeps the default");
    assert_eq!(
        timeouts.long_read, defaults.long_read,
        "garbage keeps the default"
    );
}

#[test]
fn sgp_failures_say_what_happened_to_the_staged_transaction() {
    let not_sent = tx_note(
        FailureKind::NotSent { timed_out: false },
        "commit",
        true,
        Some(9),
    );
    assert!(not_sent.contains("never reached the server, so tx 9 is unaffected"));
    let tls = tx_note(
        FailureKind::TlsRejected(CertProblem::NameMismatch),
        "test",
        false,
        None,
    );
    assert!(
        tls.contains("the staged transaction is unaffected"),
        "{tls}"
    );
    let unknown = tx_note(
        FailureKind::MaybeSent { timed_out: true },
        "commit",
        true,
        Some(9),
    );
    assert!(unknown.contains("outcome is unknown"), "{unknown}");
    assert!(
        unknown.contains("`sgp tx list` / `sgp tx show <id>` and `sgp diff`"),
        "{unknown}"
    );
    let read = tx_note(
        FailureKind::MaybeSent { timed_out: true },
        "read",
        false,
        Some(9),
    );
    assert!(read.contains("tx 9 is unaffected"), "{read}");

    let error: Box<dyn std::error::Error + Send + Sync> = Box::new(NetError {
        kind: FailureKind::MaybeSent { timed_out: true },
        message: "the SACE server at https://h did not answer within 300s".into(),
    });
    let noted = with_tx_note(error, "commit", Some(4)).to_string();
    assert!(noted.starts_with("the SACE server at https://h did not answer within 300s; "));
    assert!(noted.contains("tx 4 stays open"), "{noted}");
    let other = with_tx_note("unknown symbol".into(), "commit", Some(4)).to_string();
    assert_eq!(other, "unknown symbol");
}
