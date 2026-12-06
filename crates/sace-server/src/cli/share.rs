use super::client::LocalDaemonClient;
use super::{Options, Result, daemon, project, write_private};
use crate::auth::{Role, TOKEN_PREFIX};
use crate::tls::serve_https;
use axum::Router;
use http::uri::Authority;
use rustls::SignatureScheme;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use sace_model::sha256_hex;
use std::net::{IpAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::watch;

struct Invite<'a> {
    authority: Authority,
    repo: &'a str,
    token: &'a str,
    fingerprint: [u8; 32],
}

impl<'a> Invite<'a> {
    fn parse(uri: &'a str) -> Result<Self> {
        let rest = uri
            .strip_prefix("sace://")
            .ok_or("expected a sace:// invite")?;
        let (authority, rest) = rest
            .split_once('/')
            .ok_or("invite needs a host and repository")?;
        let authority: Authority = authority.parse().map_err(|_| "invalid invite host")?;
        let host = authority.host().trim_matches(['[', ']']);
        if host.parse::<IpAddr>().is_err()
            && !host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
            || authority.port_u16().is_none_or(|port| port == 0)
            || authority.as_str().contains('@')
        {
            return Err("invalid invite host or port".into());
        }
        let (repo, query) = rest
            .split_once('?')
            .ok_or("invite is missing its token and fingerprint")?;
        crate::registry::validate_repo_id(repo).map_err(|_| "invalid invite repository")?;
        let mut token = None;
        let mut fingerprint = None;
        for pair in query.split('&') {
            let (name, value) = pair.split_once('=').ok_or("invalid invite parameter")?;
            match name {
                "tok" if token.is_none() => token = Some(value),
                "fp" if fingerprint.is_none() => fingerprint = Some(parse_fingerprint(value)?),
                _ => return Err("unexpected or repeated invite parameter".into()),
            }
        }
        let token = token.ok_or("invite has no token")?;
        if !token.strip_prefix(TOKEN_PREFIX).is_some_and(|secret| {
            secret.len() == 64 && secret.bytes().all(|b| b.is_ascii_hexdigit())
        }) {
            return Err("invalid invite token".into());
        }
        Ok(Self {
            authority,
            repo,
            token,
            fingerprint: fingerprint.ok_or("invite has no fingerprint")?,
        })
    }

    fn client(&self) -> Result<LocalDaemonClient> {
        let url = format!("https://{}/v1/repos/{}/sgp", self.authority, self.repo);
        LocalDaemonClient::pinned(&url, self.token, self.fingerprint)
    }

    async fn verify(&self) -> Result<()> {
        let client = self.client()?;
        let path = format!("/v1/repos/{}/head", self.repo);
        tokio::time::timeout(Duration::from_secs(5), client.get(&path))
            .await
            .map_err(|_| format!("{} did not respond", self.authority))??;
        Ok(())
    }
}

fn parse_fingerprint(hex: &str) -> Result<[u8; 32]> {
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("invite fingerprint must be 64 hexadecimal digits".into());
    }
    let mut pin = [0; 32];
    for (index, byte) in pin.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16)?;
    }
    Ok(pin)
}

fn host() -> Result<String> {
    // `tailscale` on PATH, then the CLI bundled in the macOS app: the App Store and standalone
    // app installs put no `tailscale` on PATH (#221).
    for cli in [
        "tailscale",
        "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
    ] {
        if let Ok(output) = sace_host::command(cli).args(["ip", "-4"]).output()
            && output.status.success()
            && let Ok(payload) = String::from_utf8(output.stdout)
            && let Ok(ip) = payload.trim().parse::<IpAddr>()
        {
            return Ok(ip.to_string());
        }
    }
    let socket = UdpSocket::bind("0.0.0.0:0")?;
    socket
        .connect("192.0.2.1:9")
        .map_err(|_| "cannot detect a LAN address. Pass --host")?;
    Ok(socket.local_addr()?.ip().to_string())
}

fn tls_paths(home: &Path) -> (PathBuf, PathBuf) {
    (home.join("tls/share.der"), home.join("tls/share.key"))
}

fn certificate(home: &Path) -> Result<String> {
    let (cert_path, key_path) = tls_paths(home);
    if !cert_path.exists() {
        let (certificate, key) = generate_certificate()?;
        write_private(&key_path, key.secret_pkcs8_der())?;
        write_private(&cert_path, &certificate)?;
    }
    let certificate = std::fs::read(cert_path)?;
    Ok(sha256_hex(&certificate))
}

fn port() -> Result<u16> {
    let port = std::env::var("SACE_SHARE_PORT")
        .ok()
        .map_or(Ok(8443), |port| port.parse::<u16>())?;
    if port == 0 {
        return Err("share port must be nonzero".into());
    }
    Ok(port)
}

pub(super) async fn share(home: &Path, options: &Options<'_>) -> Result<()> {
    let _lock = daemon::lock(home)?;
    let api = daemon::start(home).await?;
    let repo = api.repo(options.value("repo")).await?;
    let repo = repo.as_str();
    let host = options
        .value("host")
        .map_or_else(host, |host| Ok(host.into()))?;
    let host = match host.parse::<std::net::Ipv6Addr>() {
        Ok(ip) => format!("[{ip}]"),
        Err(_) => host,
    };
    // Validate the advertised URI before enabling the listener or minting a token.
    let port = port()?;
    let shape = format!(
        "sace://{host}:{port}/{repo}?tok={TOKEN_PREFIX}{}&fp={}",
        "0".repeat(64),
        "0".repeat(64)
    );
    Invite::parse(&shape)?;
    let fingerprint = certificate(home)?;
    let token = daemon::mint(home, "sace-shared-agent", Role::Commit, repo)?;
    let probe_host = if host.starts_with('[') {
        "[::1]"
    } else {
        "127.0.0.1"
    };
    let local = format!("sace://{probe_host}:{port}/{repo}?tok={token}&fp={fingerprint}");
    let local = Invite::parse(&local)?;
    tokio::time::timeout(Duration::from_secs(12), async {
        while local.verify().await.is_err() {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .map_err(|_| "the share listener did not become ready. Check ~/.sace/daemon.log")?;
    println!("sace join \"sace://{host}:{port}/{repo}?tok={token}&fp={fingerprint}\"");
    Ok(())
}

// @sace-calls join_project_root
// @sace-calls update_remote_registry
pub(super) async fn join(home: &Path, uri: &str) -> Result<()> {
    let invite = Invite::parse(uri)?;
    let root = join_project_root(&std::env::current_dir()?)?;
    invite.verify().await?;
    let _lock = daemon::lock(home)?;
    let path = home.join("remotes.toml");
    let old = match std::fs::read_to_string(&path) {
        Ok(old) => old,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error.into()),
    };
    let text = update_remote_registry(&old, &root, uri)?;
    write_private(&path, text.as_bytes())?;
    project::configure(&root, true)?;
    println!("Connected to {} on {}", invite.repo, invite.authority);
    Ok(())
}

fn join_project_root(current: &Path) -> Result<PathBuf> {
    let current = sace_host::canonical_plain(current)?;
    let root = current
        .ancestors()
        .find(|candidate| candidate.join(".git").exists() || candidate.join("sace.toml").is_file())
        .unwrap_or(&current);
    project::validate_project_root(root)?;
    Ok(root.to_path_buf())
}

fn update_remote_registry(old: &str, root: &Path, uri: &str) -> Result<String> {
    use std::fmt::Write as _;

    let key = root.to_str().ok_or("repository path is not valid UTF-8")?;
    // The JSON string escapes are valid in a TOML basic string once DEL is escaped.
    let key = serde_json::to_string(key)?.replace('\u{7f}', "\\u007F");
    let prefix = format!("{key} = ");
    let mut text = String::new();
    for line in old.lines().filter(|line| !line.starts_with(&prefix)) {
        writeln!(text, "{line}")?;
    }
    writeln!(text, "{prefix}{}", serde_json::to_string(uri)?)?;
    Ok(text)
}

pub async fn serve_shared(app: Router, mut stop: watch::Receiver<bool>) -> Result<()> {
    let Some(stop_path) = std::env::var_os("SACE_MANAGED_STOP").map(PathBuf::from) else {
        return Ok(());
    };
    let home = stop_path.parent().ok_or("invalid managed daemon path")?;
    let (cert_path, key_path) = tls_paths(home);
    tokio::select! {
        _ = stop.changed() => return Ok(()),
        () = async {
            while !cert_path.is_file() {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        } => {}
    }
    let certificate = CertificateDer::from(std::fs::read(cert_path)?);
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(std::fs::read(key_path)?));
    let mut config = rustls::ServerConfig::builder_with_provider(Arc::new(
        crate::tls::default_crypto_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])?
    .with_no_client_auth()
    .with_single_cert(vec![certificate], key)?;
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    let config = Arc::new(config);
    let port = port()?;
    let ipv6 = TcpListener::bind((std::net::Ipv6Addr::UNSPECIFIED, port)).await;
    let ipv4 = TcpListener::bind((std::net::Ipv4Addr::UNSPECIFIED, port)).await;
    match (ipv6, ipv4) {
        (Ok(v6), Ok(v4)) => {
            tokio::try_join!(
                serve_listener(v6, Arc::clone(&config), app.clone(), stop.clone()),
                serve_listener(v4, config, app, stop),
            )?;
            Ok(())
        }
        (Ok(listener), Err(_)) | (Err(_), Ok(listener)) => {
            serve_listener(listener, config, app, stop).await
        }
        (Err(_), Err(error)) => Err(error.into()),
    }
}

/// Encode the X.509 and PKCS#8 structures for a directly pinned Ed25519 certificate.
fn generate_certificate() -> Result<(Vec<u8>, PrivatePkcs8KeyDer<'static>)> {
    // RFC 8410 AlgorithmIdentifier: id-Ed25519, with parameters absent.
    const ALGORITHM: &[u8] = b"\x30\x05\x06\x03\x2b\x65\x70";
    const SUBJECT: &[u8] = b"\x30\x15\x31\x13\x30\x11\x06\x03\x55\x04\x03\x0c\x0aSACE Share";
    // The invitation authenticates a leaf by fingerprint. The certificate's
    // validity covers the lifetime of the saved installation key.
    const VALIDITY: &[u8] = b"\x30\x20\x17\x0d200101000000Z\x18\x0f20991231235959Z";
    const VERSION: &[u8] = b"\xa0\x03\x02\x01\x02";
    const PKCS8_PREFIX: &[u8] = b"\x30\x2e\x02\x01\x00\x30\x05\x06\x03\x2b\x65\x70\x04\x22\x04\x20";

    let provider = crate::tls::default_crypto_provider();
    let mut pkcs8 = PKCS8_PREFIX.to_vec();
    pkcs8.resize(PKCS8_PREFIX.len() + 32, 0);
    provider
        .secure_random
        .fill(&mut pkcs8[PKCS8_PREFIX.len()..])
        .map_err(|_| "cannot generate the TLS key")?;
    let private_key = PrivatePkcs8KeyDer::from(pkcs8);
    let key = rustls::crypto::aws_lc_rs::sign::any_eddsa_type(&private_key)?;
    let public_key = key.public_key().ok_or("Ed25519 key has no public key")?;
    let signer = key
        .choose_scheme(&[SignatureScheme::ED25519])
        .ok_or("Ed25519 signing is unavailable")?;
    let mut serial = [1_u8; 16];
    provider
        .secure_random
        .fill(&mut serial[1..])
        .map_err(|_| "cannot generate the certificate serial")?;
    let serial = der(0x02, &[&serial])?;
    let unsigned = der(
        0x30,
        &[
            VERSION,
            &serial,
            ALGORITHM,
            SUBJECT,
            VALIDITY,
            SUBJECT,
            public_key.as_ref(),
        ],
    )?;
    let signature = signer.sign(&unsigned)?;
    let signature = der(0x03, &[&[0], &signature])?;
    let certificate = der(0x30, &[&unsigned, ALGORITHM, &signature])?;
    Ok((certificate, private_key))
}

fn der(tag: u8, fields: &[&[u8]]) -> Result<Vec<u8>> {
    let length = u8::try_from(fields.iter().map(|field| field.len()).sum::<usize>())?;
    let mut encoded = Vec::with_capacity(usize::from(length) + 3);
    encoded.push(tag);
    if length >= 128 {
        encoded.push(0x81);
    }
    encoded.push(length);
    for field in fields {
        encoded.extend_from_slice(field);
    }
    Ok(encoded)
}

async fn serve_listener(
    listener: TcpListener,
    config: Arc<rustls::ServerConfig>,
    app: Router,
    mut stop: watch::Receiver<bool>,
) -> Result<()> {
    serve_https(listener, config, app, async move {
        let _ = stop.changed().await;
    })
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Invite, Result, TOKEN_PREFIX, join_project_root, update_remote_registry};

    #[test]
    fn invite_rejects_ambiguous_or_malformed_parameters() {
        let valid = format!(
            "sace://[::1]:8443/example?tok={TOKEN_PREFIX}{}&fp={}",
            "1".repeat(64),
            "a".repeat(64)
        );
        assert!(Invite::parse(&valid).is_ok());
        assert!(Invite::parse(&format!("{valid}&tok=other")).is_err());
        assert!(Invite::parse(&valid.replace("fp=", "unknown=")).is_err());
        assert!(Invite::parse(&valid.replace("/example?", "/../example?")).is_err());
        assert!(Invite::parse(&valid.replace("8443", "0")).is_err());
    }

    #[test]
    fn joined_remote_uses_a_checkout_key_and_preserves_legacy_entries() -> Result<()> {
        let old = "a123 = \"sace://legacy\"\n";
        let current = std::env::current_dir()?;
        let root = join_project_root(&current)?;
        assert!(root.is_absolute());
        let root = root.join("checkout with spaces");
        let key = root.to_str().ok_or("test root is not valid UTF-8")?;
        let updated = update_remote_registry(old, &root, "sace://first")?;
        let updated = update_remote_registry(&updated, &root, "sace://second")?;
        assert_eq!(
            updated,
            format!("{old}{} = \"sace://second\"\n", serde_json::to_string(key)?)
        );
        Ok(())
    }
}
