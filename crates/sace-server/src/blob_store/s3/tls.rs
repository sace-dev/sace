use super::super::BlobError;
use rustls::pki_types::CertificateDer;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Environment variable naming a PEM CA bundle for `https://` endpoints (checked before
/// `SSL_CERT_FILE`, the well-known system bundle paths and the OS trust store).
pub const CA_BUNDLE_ENV: &str = "SACE_S3_CA_PEM";

/// Well-known system CA bundle paths (Linux distributions, BSDs, Homebrew): the last fallback,
/// read only when the OS trust store ([`native_ca_certs`]) yields no certificate (e.g. a minimal
/// container whose `ca-certificates` lives at a path `openssl-probe` does not know).
const SYSTEM_CA_BUNDLES: &[&str] = &[
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/tls/certs/ca-bundle.crt",
    "/etc/ssl/ca-bundle.pem",
    "/etc/ssl/cert.pem",
    "/opt/homebrew/etc/openssl@3/cert.pem",
    "/usr/local/etc/openssl@3/cert.pem",
];

/// TLS 1.3-only rustls client config (`aws-lc-rs`, HTTP/1.1 ALPN) trusting the CA roots from [`load_ca_roots`].
pub(super) fn tls_client_config() -> Result<Arc<rustls::ClientConfig>, BlobError> {
    let roots = load_ca_roots(
        &|var| std::env::var_os(var),
        SYSTEM_CA_BUNDLES,
        &native_ca_certs,
    )?;
    crate::http_client::tls_config_with_roots(roots, true)
        .map_err(|e| BlobError::Config(format!("TLS configuration: {e}")))
}

/// The OS trust store: what [`native_ca_certs`] reads.
type NativeCerts<'a> = dyn Fn() -> Result<Vec<CertificateDer<'static>>, String> + 'a;

/// Trust roots for `https://` endpoints, in precedence order: `SACE_S3_CA_PEM`, else
/// `SSL_CERT_FILE` (an explicitly set variable must load), else the OS trust store read by
/// `native` ([`native_ca_certs`]), else the first readable PEM bundle in `bundles`. Never
/// disables verification. The OS store comes before the well-known bundles because only it
/// applies per-certificate trust settings: on macOS `/etc/ssl/cert.pem` is a static root copy that
/// still holds a root an administrator marked *Never Trust* (#244). The sources are injected
/// (`env` looks up a variable) so precedence and errors are testable without touching the
/// process environment or the host's trust store.
pub(super) fn load_ca_roots(
    env: &dyn Fn(&str) -> Option<std::ffi::OsString>,
    bundles: &[&str],
    native: &NativeCerts<'_>,
) -> Result<rustls::RootCertStore, BlobError> {
    for var in [CA_BUNDLE_ENV, "SSL_CERT_FILE"] {
        if let Some(value) = env(var).filter(|value| !value.is_empty()) {
            let path = PathBuf::from(value);
            return read_ca_bundle(&path)?.ok_or_else(|| {
                BlobError::Config(format!("{var}={} holds no PEM certificate", path.display()))
            });
        }
    }
    let native_detail = match native() {
        Ok(certs) => match roots_from_certs(certs) {
            Some(roots) => return Ok(roots),
            None => "it holds no usable certificate".to_string(),
        },
        Err(detail) => detail,
    };
    for candidate in bundles {
        if let Ok(Some(roots)) = read_ca_bundle(Path::new(candidate)) {
            return Ok(roots);
        }
    }
    Err(BlobError::Config(format!(
        "https:// S3 endpoints need CA roots: set {CA_BUNDLE_ENV} or SSL_CERT_FILE to a PEM \
         bundle (the OS trust store is unavailable: {native_detail}; and none of {} is readable)",
        bundles.join(", ")
    )))
}

/// `Ok(None)` when `path` is readable but holds no parsable certificate.
fn read_ca_bundle(path: &Path) -> Result<Option<rustls::RootCertStore>, BlobError> {
    let pem = std::fs::read(path)
        .map_err(|e| BlobError::Config(format!("cannot read CA bundle {}: {e}", path.display())))?;
    Ok(roots_from_pem(&pem))
}

/// Every parsable `CERTIFICATE` block of `pem` (LF or CRLF line endings; text between blocks is
/// ignored), each distinct DER added once. `None` when no certificate parses.
pub(super) fn roots_from_pem(pem: &[u8]) -> Option<rustls::RootCertStore> {
    let mut reader = pem;
    roots_from_certs(rustls_pemfile::certs(&mut reader).filter_map(Result::ok))
}

/// A root store of `certs`, each distinct DER added once (a root present in two OS stores is
/// trusted once). `None` when no certificate parses.
fn roots_from_certs(
    certs: impl IntoIterator<Item = CertificateDer<'static>>,
) -> Option<rustls::RootCertStore> {
    let mut seen = std::collections::BTreeSet::new();
    let unique = certs
        .into_iter()
        .filter(|der| seen.insert(der.as_ref().to_vec()));
    let mut roots = rustls::RootCertStore::empty();
    let (added, _ignored) = roots.add_parsable_certificates(unique);
    (added > 0).then_some(roots)
}

/// The OS trust store through `rustls-native-certs`, in process, never by shelling out (#244):
/// macOS reads the keychains through `Security.framework` AND applies their trust settings (a
/// root an administrator or user marked *Never Trust* is excluded, which
/// the old shell-out keychain export ignored); Windows reads the `ROOT` system stores through
/// `CryptoAPI`; other Unix hosts read the `openssl-probe` bundle locations (and `SSL_CERT_DIR`).
/// `Err` says why it is unavailable.
pub(super) fn native_ca_certs() -> Result<Vec<CertificateDer<'static>>, String> {
    let result = rustls_native_certs::load_native_certs();
    if !result.certs.is_empty() {
        return Ok(result.certs);
    }
    let detail = result
        .errors
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ");
    Err(if detail.is_empty() {
        "it holds no certificate".to_string()
    } else {
        detail
    })
}
