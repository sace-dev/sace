use super::response::{S3ErrorBody, parse_iso8601_utc, s3_error};
use super::tls::{load_ca_roots, native_ca_certs, roots_from_pem};
use super::transfer::{digest_parts, multipart_part_size};
use super::transport::RetryPolicy;
use super::{S3BlobStore, validate_object_key};
use crate::blob_store::sigv4::{self, sign_request_at};
use crate::blob_store::{BlobError, DEFAULT_STREAM_CHUNK_BYTES, S3Config, object_key};
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{ConnectInfo, DefaultBodyLimit, Request, State};
use axum::response::Response;
use http::header::{CONTENT_LENGTH, ETAG};
use http::{HeaderMap, Method, StatusCode};
use rustls::pki_types::CertificateDer;
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::OsString;
use std::fmt::Write as _;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const ACCESS_KEY: &str = "AKTESTEXAMPLE";
const SECRET_KEY: &str = "mock/secret+key-do-not-leak";
const REGION: &str = "us-east-1";
const BUCKET: &str = "sace-blobs";
const PREFIX: &str = "tenant-a";
const MIB: usize = 1024 * 1024;

static DIR_SEQ: AtomicU64 = AtomicU64::new(0);

/// The production policy's shape with millisecond sleeps.
const FAST_RETRY: RetryPolicy = RetryPolicy {
    attempts: 4,
    base_delay: Duration::from_millis(1),
    max_delay: Duration::from_millis(4),
};

/// In-memory S3 that recomputes and enforces the `SigV4` signature of every request.
#[derive(Default)]
struct MockS3 {
    buckets: Mutex<BTreeSet<String>>,
    objects: Mutex<BTreeMap<String, Vec<u8>>>,
    uploads: Mutex<BTreeMap<String, BTreeMap<u32, Vec<u8>>>>,
    log: Mutex<Vec<String>>,
    next_upload: AtomicU64,
    /// Part number whose `UploadPart` fails with HTTP 500 (0 = never).
    fail_part: AtomicU32,
    /// Flip the first byte of every `GetObject` body.
    corrupt_gets: AtomicBool,
    /// Client sockets seen (one per TCP connection).
    peers: Mutex<BTreeSet<SocketAddr>>,
    /// Requests let through before `inject` starts answering.
    inject_skip: AtomicUsize,
    /// Canned `(status, S3 error code)` replies for the next requests (after `inject_skip`).
    inject: Mutex<VecDeque<(StatusCode, &'static str)>>,
    /// Answer the next `CompleteMultipartUpload` with `200 OK` + `<Error>InternalError`.
    complete_error_once: AtomicBool,
    /// Complete the next multipart upload but answer `500` (a reply lost in transit).
    complete_lose_reply_once: AtomicBool,
    /// `ListObjectsV2` page size (0 = S3's default of 1,000).
    list_page: AtomicUsize,
}

impl MockS3 {
    fn take_log(&self) -> Vec<String> {
        std::mem::take(&mut *self.log.lock().unwrap())
    }

    fn object(&self, key: &str) -> Option<Vec<u8>> {
        self.objects
            .lock()
            .unwrap()
            .get(&format!("{BUCKET}/{key}"))
            .cloned()
    }

    fn injected(&self) -> Option<Response> {
        if self
            .inject_skip
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
            .is_ok()
        {
            return None;
        }
        let (status, code) = self.inject.lock().unwrap().pop_front()?;
        Some(reply(status, xml_error(code, "injected")))
    }

    fn list_op(&self, query: &[(String, String)]) -> Response {
        let prefix = query_param(query, "prefix").unwrap_or_default();
        let after = query_param(query, "continuation-token");
        let page = match self.list_page.load(Ordering::Relaxed) {
            0 => 1000,
            n => n,
        };
        let objects = self.objects.lock().unwrap();
        let keys: Vec<(String, usize)> = objects
            .iter()
            .filter_map(|(key, data)| {
                let key = key.strip_prefix(&format!("{BUCKET}/"))?;
                let wanted =
                    key.starts_with(&prefix) && after.as_deref().is_none_or(|after| key > after);
                wanted.then(|| (key.to_string(), data.len()))
            })
            .collect();
        let truncated = keys.len() > page;
        let shown = &keys[..keys.len().min(page)];
        let mut xml = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<ListBucketResult><Name>{BUCKET}</Name>\
             <Prefix>{prefix}</Prefix><KeyCount>{}</KeyCount><IsTruncated>{truncated}</IsTruncated>",
            shown.len()
        );
        if truncated {
            write!(
                xml,
                "<NextContinuationToken>{}</NextContinuationToken>",
                shown.last().unwrap().0
            )
            .unwrap();
        }
        for (key, size) in shown {
            write!(
                xml,
                "<Contents><Key>{key}</Key><LastModified>2024-01-02T03:04:05.000Z</LastModified>\
                 <ETag>&quot;x&quot;</ETag><Size>{size}</Size><StorageClass>STANDARD</StorageClass></Contents>"
            )
            .unwrap();
        }
        xml.push_str("</ListBucketResult>");
        reply(StatusCode::OK, xml)
    }

    fn bucket_op(&self, method: &Method, bucket: &str) -> Response {
        let mut buckets = self.buckets.lock().unwrap();
        if *method == Method::HEAD {
            let status = if buckets.contains(bucket) {
                StatusCode::OK
            } else {
                StatusCode::NOT_FOUND
            };
            reply(status, Body::empty())
        } else if *method == Method::PUT {
            if buckets.insert(bucket.to_string()) {
                reply(StatusCode::OK, Body::empty())
            } else {
                reply(
                    StatusCode::CONFLICT,
                    xml_error("BucketAlreadyOwnedByYou", bucket),
                )
            }
        } else {
            reply(StatusCode::METHOD_NOT_ALLOWED, Body::empty())
        }
    }

    fn object_op(
        &self,
        method: &Method,
        object: &str,
        query: &[(String, String)],
        body: Vec<u8>,
    ) -> Response {
        let upload_id = query_param(query, "uploadId");
        if *method == Method::POST && query_param(query, "uploads").is_some() {
            let id = format!(
                "upload-{}",
                self.next_upload.fetch_add(1, Ordering::Relaxed)
            );
            self.uploads
                .lock()
                .unwrap()
                .insert(id.clone(), BTreeMap::new());
            return reply(
                StatusCode::OK,
                format!(
                    "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<InitiateMultipartUploadResult>\
                     <Bucket>{BUCKET}</Bucket><Key>{object}</Key><UploadId>{id}</UploadId>\
                     </InitiateMultipartUploadResult>"
                ),
            );
        }
        if let Some(id) = upload_id {
            return self.multipart_op(method, object, &id, query, body);
        }
        let mut objects = self.objects.lock().unwrap();
        if *method == Method::PUT {
            let etag = mock_etag(&body);
            objects.insert(object.to_string(), body);
            return with_etag(&etag);
        }
        if *method == Method::DELETE {
            objects.remove(object);
            return reply(StatusCode::NO_CONTENT, Body::empty());
        }
        let Some(mut stored) = objects.get(object).cloned() else {
            return reply(StatusCode::NOT_FOUND, xml_error("NoSuchKey", object));
        };
        if *method == Method::GET
            && self.corrupt_gets.load(Ordering::Relaxed)
            && let Some(first) = stored.first_mut()
        {
            *first ^= 0xff;
        }
        let len = stored.len();
        Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_LENGTH, len)
            .body(Body::from(stored))
            .unwrap()
    }

    fn multipart_op(
        &self,
        method: &Method,
        object: &str,
        id: &str,
        query: &[(String, String)],
        body: Vec<u8>,
    ) -> Response {
        let mut uploads = self.uploads.lock().unwrap();
        if *method == Method::DELETE {
            uploads.remove(id);
            return reply(StatusCode::NO_CONTENT, Body::empty());
        }
        let Some(parts) = uploads.get_mut(id) else {
            return reply(StatusCode::NOT_FOUND, xml_error("NoSuchUpload", id));
        };
        if *method == Method::PUT {
            let number: u32 = query_param(query, "partNumber").unwrap().parse().unwrap();
            if self.fail_part.load(Ordering::Relaxed) == number {
                return reply(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    xml_error("InternalError", "injected part failure"),
                );
            }
            let etag = mock_etag(&body);
            parts.insert(number, body);
            return with_etag(&etag);
        }
        // CompleteMultipartUpload: validate the part list exactly like S3 does.
        if self.complete_error_once.swap(false, Ordering::Relaxed) {
            return reply(
                StatusCode::OK,
                xml_error("InternalError", "We encountered an internal error"),
            );
        }
        let xml = String::from_utf8(body).unwrap();
        let listed: Vec<(u32, String)> = xml
            .split("<Part>")
            .skip(1)
            .map(|part| {
                (
                    tag(part, "PartNumber").parse().unwrap(),
                    tag(part, "ETag").to_string(),
                )
            })
            .collect();
        let expected: Vec<u32> = parts.keys().copied().collect();
        let numbers: Vec<u32> = listed.iter().map(|(number, _)| *number).collect();
        if listed.is_empty() || numbers != expected {
            return reply(StatusCode::BAD_REQUEST, xml_error("InvalidPart", &xml));
        }
        let mut assembled = Vec::new();
        for (index, (number, etag)) in listed.iter().enumerate() {
            let data = &parts[number];
            if *etag != mock_etag(data) {
                return reply(StatusCode::BAD_REQUEST, xml_error("InvalidPart", etag));
            }
            if index + 1 < listed.len() && data.len() < DEFAULT_STREAM_CHUNK_BYTES {
                return reply(
                    StatusCode::BAD_REQUEST,
                    xml_error("EntityTooSmall", "non-final part below 5 MiB"),
                );
            }
            assembled.extend_from_slice(data);
        }
        uploads.remove(id);
        self.objects
            .lock()
            .unwrap()
            .insert(object.to_string(), assembled);
        if self.complete_lose_reply_once.swap(false, Ordering::Relaxed) {
            return reply(StatusCode::BAD_GATEWAY, Body::empty());
        }
        reply(
            StatusCode::OK,
            format!(
                "<CompleteMultipartUploadResult><Key>{object}</Key>\
                 <ETag>\"multipart\"</ETag></CompleteMultipartUploadResult>"
            ),
        )
    }
}

async fn handle(State(mock): State<Arc<MockS3>>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let body = to_bytes(body, usize::MAX).await.unwrap().to_vec();
    let path = parts.uri.path().to_string();
    let raw_query = parts.uri.query().unwrap_or_default().to_string();
    let query = parse_query(&raw_query);
    let line = if raw_query.is_empty() {
        format!("{} {path}", parts.method)
    } else {
        format!("{} {path}?{raw_query}", parts.method)
    };
    mock.log.lock().unwrap().push(line);
    if let Some(ConnectInfo(peer)) = parts.extensions.get::<ConnectInfo<SocketAddr>>() {
        mock.peers.lock().unwrap().insert(*peer);
    }
    if let Some(injected) = mock.injected() {
        return injected;
    }
    if let Err(why) = verify_signature(&parts.method, &parts.headers, &path, &query, &body) {
        return reply(
            StatusCode::FORBIDDEN,
            xml_error("SignatureDoesNotMatch", &why),
        );
    }
    let trimmed = path.trim_start_matches('/');
    let (bucket, key) = trimmed.split_once('/').unwrap_or((trimmed, ""));
    if key.is_empty() {
        if parts.method == Method::GET && query_param(&query, "list-type").is_some() {
            return mock.list_op(&query);
        }
        return mock.bucket_op(&parts.method, bucket);
    }
    if !mock.buckets.lock().unwrap().contains(bucket) {
        return reply(StatusCode::NOT_FOUND, xml_error("NoSuchBucket", bucket));
    }
    mock.object_op(&parts.method, &format!("{bucket}/{key}"), &query, body)
}

fn verify_signature(
    method: &Method,
    headers: &HeaderMap,
    path: &str,
    query: &[(String, String)],
    body: &[u8],
) -> Result<(), String> {
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string)
            .ok_or_else(|| format!("missing {name} header"))
    };
    let host = header("host")?;
    let amz_date = header("x-amz-date")?;
    let payload_hash = header("x-amz-content-sha256")?;
    let authorization = header("authorization")?;
    if payload_hash != sigv4::sha256_hex(body) {
        return Err("x-amz-content-sha256 does not match the body".to_string());
    }
    let expected = sign_request_at(
        method.as_str(),
        &host,
        path,
        query,
        &payload_hash,
        ACCESS_KEY,
        SECRET_KEY,
        REGION,
        &amz_date,
    );
    if expected.authorization == authorization {
        Ok(())
    } else {
        Err(format!(
            "expected `{}`, got `{authorization}`",
            expected.authorization
        ))
    }
}

fn reply(status: StatusCode, body: impl Into<Body>) -> Response {
    Response::builder()
        .status(status)
        .body(body.into())
        .unwrap()
}

fn with_etag(etag: &str) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(ETAG, etag)
        .body(Body::empty())
        .unwrap()
}

fn mock_etag(data: &[u8]) -> String {
    format!("\"{}\"", &sigv4::sha256_hex(data)[..32])
}

fn xml_error(code: &str, message: &str) -> String {
    format!("<Error><Code>{code}</Code><Message>{message}</Message></Error>")
}

fn tag<'a>(xml: &'a str, name: &str) -> &'a str {
    let open = format!("<{name}>");
    let start = xml.find(&open).unwrap() + open.len();
    let end = start + xml[start..].find(&format!("</{name}>")).unwrap();
    &xml[start..end]
}

fn query_param(query: &[(String, String)], name: &str) -> Option<String> {
    query
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.clone())
}

fn percent_decode(text: &str) -> String {
    let mut out = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let Some((&first, tail)) = rest.split_first() {
        if first == b'%' && tail.len() >= 2 {
            let hex = std::str::from_utf8(&tail[..2]).unwrap();
            out.push(u8::from_str_radix(hex, 16).unwrap());
            rest = &tail[2..];
        } else {
            out.push(first);
            rest = tail;
        }
    }
    String::from_utf8(out).unwrap()
}

fn parse_query(raw: &str) -> Vec<(String, String)> {
    raw.split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            (percent_decode(key), percent_decode(value))
        })
        .collect()
}

async fn boot(mock: &Arc<MockS3>) -> String {
    let app = Router::new()
        .fallback(handle)
        .layer(DefaultBodyLimit::disable())
        .with_state(Arc::clone(mock));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    format!("http://{addr}")
}

fn config(endpoint: &str, create_bucket: bool) -> S3Config {
    S3Config {
        endpoint: endpoint.to_string(),
        public_endpoint: None,
        bucket: BUCKET.to_string(),
        region: REGION.to_string(),
        access_key: ACCESS_KEY.to_string(),
        secret_key: SECRET_KEY.to_string(),
        create_bucket,
        prefix: PREFIX.to_string(),
    }
}

/// Mock server + store with the bucket already created (log cleared).
async fn ready_store() -> (Arc<MockS3>, S3BlobStore) {
    let mock = Arc::new(MockS3::default());
    let mut store = S3BlobStore::new(config(&boot(&mock).await, true)).unwrap();
    store.retry = FAST_RETRY;
    store.ensure_ready().await.unwrap();
    mock.take_log();
    (mock, store)
}

fn temp_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "sace-s3-test-{}-{}",
        std::process::id(),
        DIR_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Self-signed CA certificate PEM with a unique key (so two calls never share a DER).
fn ca_pem(common_name: &str) -> String {
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
    let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
    params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, common_name);
    params.self_signed(&key).unwrap().pem()
}

/// Write `contents` to `name` in a fresh temp dir; the path as a `String` bundle entry.
fn pem_file(name: &str, contents: &str) -> String {
    let path = temp_dir().join(name);
    std::fs::write(&path, contents).unwrap();
    path.to_string_lossy().into_owned()
}

fn config_error(result: Result<rustls::RootCertStore, BlobError>) -> String {
    match result {
        Err(BlobError::Config(message)) => message,
        Err(other) => panic!("expected a configuration error, got {other}"),
        Ok(roots) => panic!("expected an error, got {} roots", roots.len()),
    }
}

fn no_env(_var: &str) -> Option<OsString> {
    None
}

/// Native store reader that fails the test when consulted.
fn native_unreachable() -> Result<Vec<CertificateDer<'static>>, String> {
    panic!("the OS trust store must not be consulted")
}

/// Native store reader that holds no certificate (e.g. a minimal container).
fn native_empty() -> Result<Vec<CertificateDer<'static>>, String> {
    Err("it holds no certificate".to_string())
}

/// The DER certificates of a PEM text.
fn ders(pem: &str) -> Vec<CertificateDer<'static>> {
    let mut reader = pem.as_bytes();
    rustls_pemfile::certs(&mut reader)
        .map(Result::unwrap)
        .collect()
}

#[test]
fn explicit_ca_bundle_env_wins_over_ssl_cert_file_bundles_and_native() {
    let explicit = pem_file("explicit.pem", &ca_pem("explicit"));
    let ssl = pem_file("ssl.pem", &format!("{}{}", ca_pem("s1"), ca_pem("s2")));
    let bundle = pem_file(
        "bundle.pem",
        &format!("{}{}{}", ca_pem("b1"), ca_pem("b2"), ca_pem("b3")),
    );
    let env = |var: &str| match var {
        "SACE_S3_CA_PEM" => Some(OsString::from(&explicit)),
        "SSL_CERT_FILE" => Some(OsString::from(&ssl)),
        _ => None,
    };
    let roots = load_ca_roots(&env, &[bundle.as_str()], &native_unreachable).unwrap();
    assert_eq!(roots.len(), 1);
}

#[test]
fn ssl_cert_file_applies_when_the_sace_variable_is_unset_or_empty() {
    let ssl = pem_file("ssl.pem", &format!("{}{}", ca_pem("s1"), ca_pem("s2")));
    for sace in [None, Some(OsString::new())] {
        let env = |var: &str| match var {
            "SACE_S3_CA_PEM" => sace.clone(),
            "SSL_CERT_FILE" => Some(OsString::from(&ssl)),
            _ => None,
        };
        let roots = load_ca_roots(&env, &[], &native_unreachable).unwrap();
        assert_eq!(roots.len(), 2);
    }
}

#[test]
fn explicit_bundle_that_fails_to_load_is_an_error_not_a_fallback() {
    let good = pem_file("good.pem", &ca_pem("good"));
    let junk = pem_file("junk.pem", "not a certificate\n");
    let missing = temp_dir().join("missing.pem");
    let missing = missing.to_string_lossy().into_owned();
    for (path, expected) in [
        (&missing, "cannot read CA bundle"),
        (&junk, "holds no PEM certificate"),
    ] {
        let env = |var: &str| (var == "SACE_S3_CA_PEM").then(|| OsString::from(path));
        let message = config_error(load_ca_roots(&env, &[good.as_str()], &native_unreachable));
        assert!(message.contains(expected), "{message}");
    }
}

/// #244: the OS store (which applies per-certificate trust settings) wins over the static
/// well-known bundles, so a macOS root marked *Never Trust* in the keychain is not
/// re-trusted through `/etc/ssl/cert.pem`. Each distinct root is trusted once.
#[test]
fn the_native_store_wins_over_well_known_bundles_and_duplicates_are_trusted_once() {
    let bundle = pem_file(
        "bundle.pem",
        &format!("{}{}{}", ca_pem("b1"), ca_pem("b2"), ca_pem("b3")),
    );
    let shared = ca_pem("in both stores");
    let only_system = ca_pem("system store only");
    let native_pem = format!("{shared}{only_system}{shared}");
    let called = Cell::new(false);
    let native = || {
        called.set(true);
        Ok(ders(&native_pem))
    };
    let roots = load_ca_roots(&no_env, &[bundle.as_str()], &native).unwrap();
    assert!(called.get());
    assert_eq!(roots.len(), 2);
}

#[test]
fn first_readable_well_known_bundle_is_the_fallback_without_a_native_store() {
    let missing = temp_dir().join("missing.pem");
    let missing = missing.to_string_lossy().into_owned();
    let junk = pem_file("junk.pem", "# no certificates here\n");
    let first = pem_file("first.pem", &format!("{}{}", ca_pem("f1"), ca_pem("f2")));
    let second = pem_file("second.pem", &ca_pem("second"));
    let bundles = [
        missing.as_str(),
        junk.as_str(),
        first.as_str(),
        second.as_str(),
    ];
    let roots = load_ca_roots(&no_env, &bundles, &native_empty).unwrap();
    assert_eq!(roots.len(), 2);
    // A native store returning only unparsable DER also falls back.
    let garbage = || Ok(vec![CertificateDer::from(vec![0_u8, 1, 2])]);
    let roots = load_ca_roots(&no_env, &bundles, &garbage).unwrap();
    assert_eq!(roots.len(), 2);
}

#[test]
fn roots_from_pem_parses_crlf_and_skips_text_between_blocks() {
    let a = ca_pem("a");
    let b = ca_pem("b").replace('\n', "\r\n");
    let pem = format!("subject=/CN=a\n{a}\nissuer: noise\r\n{b}{a}");
    assert_eq!(roots_from_pem(pem.as_bytes()).unwrap().len(), 2);
    assert!(roots_from_pem(b"").is_none());
    assert!(
        roots_from_pem(b"-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n").is_none()
    );
}

#[test]
fn no_roots_anywhere_reports_every_source_tried() {
    let missing = temp_dir().join("missing.pem");
    let missing = missing.to_string_lossy().into_owned();
    let unavailable = || Err("could not load platform certs: plan9".to_string());
    let message = config_error(load_ca_roots(&no_env, &[missing.as_str()], &unavailable));
    for needle in [
        "SACE_S3_CA_PEM",
        "SSL_CERT_FILE",
        missing.as_str(),
        "could not load platform certs: plan9",
    ] {
        assert!(message.contains(needle), "{needle} missing from: {message}");
    }

    let empty = || Ok(Vec::new());
    let message = config_error(load_ca_roots(&no_env, &[], &empty));
    assert!(message.contains("no usable certificate"), "{message}");
}

/// The real OS trust store on this host, read in process by `rustls-native-certs` (no
/// `/usr/bin/security` or PowerShell child): every CI runner (Linux `ca-certificates`, the
/// macOS keychains, the Windows `ROOT` store) has public roots.
#[test]
fn native_ca_certs_loads_the_host_trust_store_in_process() {
    let certs = native_ca_certs().unwrap();
    assert!(!certs.is_empty());
    let roots = load_ca_roots(&no_env, &[], &native_ca_certs).unwrap();
    assert!(!roots.is_empty());
}

/// #244: the trust-store code never shells out again.
#[test]
fn the_trust_store_is_never_read_by_a_child_process() {
    let production = [
        include_str!("mod.rs"),
        include_str!("transport.rs"),
        include_str!("transfer.rs"),
        include_str!("response.rs"),
        include_str!("tls.rs"),
    ];
    for exporter in [
        "/usr/bin/security",
        "find-certificate",
        "powershell",
        "Cert:",
        "Command::new",
    ] {
        assert!(
            production.iter().all(|source| !source.contains(exporter)),
            "S3 production code mentions `{exporter}`"
        );
    }
}

fn pattern_bytes(len: usize, seed: usize) -> Vec<u8> {
    (0..len)
        .map(|i| u8::try_from((i * 31 + i / 4099 + seed) % 251).unwrap())
        .collect()
}

fn object_path(sha256: &str) -> String {
    format!("/{BUCKET}/{}", object_key(PREFIX, sha256).unwrap())
}

fn leftover_temp_files(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".sace-tmp-"))
        .collect()
}

#[tokio::test]
async fn ensure_ready_creates_missing_bucket() {
    let mock = Arc::new(MockS3::default());
    let endpoint = boot(&mock).await;
    let store = S3BlobStore::new(config(&endpoint, true)).unwrap();
    store.ensure_ready().await.unwrap();
    assert_eq!(
        mock.take_log(),
        [
            format!("HEAD /{BUCKET}"),
            format!("PUT /{BUCKET}"),
            format!("HEAD /{BUCKET}"),
        ]
    );
    store.ensure_ready().await.unwrap();
    assert_eq!(mock.take_log(), [format!("HEAD /{BUCKET}")]);

    let fresh = Arc::new(MockS3::default());
    let no_create = S3BlobStore::new(config(&boot(&fresh).await, false)).unwrap();
    assert!(matches!(
        no_create.ensure_ready().await,
        Err(BlobError::Config(_))
    ));
    assert_eq!(fresh.take_log(), [format!("HEAD /{BUCKET}")]);
}

#[tokio::test]
async fn put_bytes_single_put_dedups_heads_and_deletes() {
    let (mock, store) = ready_store().await;
    let data = b"hello sace blob store".to_vec();
    let sha256 = sigv4::sha256_hex(&data);
    let path = object_path(&sha256);

    let meta = store.put_bytes(&data).await.unwrap();
    assert_eq!(meta.sha256, sha256);
    assert_eq!(meta.size_bytes, 21);
    assert_eq!(
        mock.take_log(),
        [format!("HEAD {path}"), format!("PUT {path}")]
    );
    assert_eq!(
        mock.object(&object_key(PREFIX, &sha256).unwrap()),
        Some(data.clone())
    );

    // Dedup: the second upload stops after HEAD.
    assert_eq!(store.put_bytes(&data).await.unwrap(), meta);
    assert_eq!(mock.take_log(), [format!("HEAD {path}")]);

    assert_eq!(store.head(&sha256).await.unwrap(), Some(meta));
    store.delete(&sha256).await.unwrap();
    assert_eq!(store.head(&sha256).await.unwrap(), None);
    // Deleting a missing blob is idempotent.
    store.delete(&sha256).await.unwrap();
    assert!(matches!(
        store.head("not-a-hash").await,
        Err(BlobError::InvalidHash(_))
    ));
}

#[tokio::test]
async fn put_file_below_threshold_uses_single_put() {
    let (mock, store) = ready_store().await;
    let dir = temp_dir();
    let src = dir.join("small.bin");
    let data = pattern_bytes(MIB + 17, 3);
    std::fs::write(&src, &data).unwrap();
    let meta = store.put_file_from_path(&src).await.unwrap();
    assert_eq!(meta.sha256, sigv4::sha256_hex(&data));
    assert_eq!(meta.size_bytes, u64::try_from(data.len()).unwrap());
    let path = object_path(&meta.sha256);
    assert_eq!(
        mock.take_log(),
        [format!("HEAD {path}"), format!("PUT {path}")]
    );
    assert_eq!(
        mock.object(&object_key(PREFIX, &meta.sha256).unwrap()),
        Some(data)
    );
}

#[tokio::test]
async fn put_file_multipart_streams_parts_and_completes() {
    let (mock, store) = ready_store().await;
    let dir = temp_dir();
    let src = dir.join("large.bin");
    let data = pattern_bytes(DEFAULT_STREAM_CHUNK_BYTES + MIB + 123, 7);
    std::fs::write(&src, &data).unwrap();

    let meta = store.put_file_from_path(&src).await.unwrap();
    assert_eq!(meta.sha256, sigv4::sha256_hex(&data));
    assert_eq!(meta.size_bytes, u64::try_from(data.len()).unwrap());
    let path = object_path(&meta.sha256);
    assert_eq!(
        mock.take_log(),
        [
            format!("HEAD {path}"),
            format!("POST {path}?uploads="),
            format!("PUT {path}?partNumber=1&uploadId=upload-0"),
            format!("PUT {path}?partNumber=2&uploadId=upload-0"),
            format!("POST {path}?uploadId=upload-0"),
        ]
    );
    assert_eq!(
        mock.object(&object_key(PREFIX, &meta.sha256).unwrap()),
        Some(data.clone())
    );
    assert!(mock.uploads.lock().unwrap().is_empty());

    // Dedup on re-upload, then a verified streaming download.
    assert_eq!(store.put_file_from_path(&src).await.unwrap(), meta);
    assert_eq!(mock.take_log(), [format!("HEAD {path}")]);
    let dest = dir.join("restored.bin");
    let written = store
        .materialize_to_path(&meta.sha256, &dest)
        .await
        .unwrap();
    assert_eq!(written, meta.size_bytes);
    assert_eq!(std::fs::read(&dest).unwrap(), data);
}

#[tokio::test]
async fn multipart_failure_aborts_the_upload() {
    let (mock, store) = ready_store().await;
    mock.fail_part.store(2, Ordering::Relaxed);
    let dir = temp_dir();
    let src = dir.join("doomed.bin");
    let data = pattern_bytes(DEFAULT_STREAM_CHUNK_BYTES + 4_096, 11);
    std::fs::write(&src, &data).unwrap();

    let err = store.put_file_from_path(&src).await.unwrap_err();
    assert!(
        matches!(&err, BlobError::S3 { status: 500, message } if message.contains("injected part failure")),
        "{err:?}"
    );
    let path = object_path(&sigv4::sha256_hex(&data));
    let log = mock.take_log();
    assert_eq!(
        log.last().map(String::as_str),
        Some(format!("DELETE {path}?uploadId=upload-0").as_str()),
        "{log:?}"
    );
    assert!(
        mock.uploads.lock().unwrap().is_empty(),
        "upload must be aborted"
    );
    assert!(mock.objects.lock().unwrap().is_empty());
}

#[tokio::test]
async fn sequential_requests_reuse_one_keep_alive_connection() {
    let (mock, store) = ready_store().await;
    let small = pattern_bytes(4_096, 1);
    let meta = store.put_bytes(&small).await.unwrap();
    assert_eq!(store.head(&meta.sha256).await.unwrap(), Some(meta.clone()));
    let dir = temp_dir();
    let src = dir.join("pooled.bin");
    let large = pattern_bytes(DEFAULT_STREAM_CHUNK_BYTES + 777, 2);
    std::fs::write(&src, &large).unwrap();
    let large_meta = store.put_file_from_path(&src).await.unwrap();
    let dest = dir.join("pooled-restored.bin");
    store
        .materialize_to_path(&large_meta.sha256, &dest)
        .await
        .unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), large);
    assert!(matches!(
        store
            .materialize_to_path(&sigv4::sha256_hex(b"absent"), &dir.join("absent"))
            .await,
        Err(BlobError::NotFound(_))
    ));
    assert_eq!(store.list_blobs().await.unwrap().len(), 2);
    store.delete(&meta.sha256).await.unwrap();
    assert!(store.status().await.healthy);
    assert!(mock.take_log().len() >= 12);
    assert_eq!(
        mock.peers.lock().unwrap().len(),
        1,
        "every request must reuse the keep-alive connection"
    );
    assert_eq!(store.pool.opened.load(Ordering::Relaxed), 1);
    // Clones share the pool.
    let clone = store.clone();
    clone.head(&meta.sha256).await.unwrap();
    assert_eq!(store.pool.opened.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn transient_failures_are_retried_then_succeed() {
    let (mock, store) = ready_store().await;
    mock.inject.lock().unwrap().extend([
        (StatusCode::SERVICE_UNAVAILABLE, "SlowDown"),
        (StatusCode::TOO_MANY_REQUESTS, "TooManyRequests"),
        (StatusCode::INTERNAL_SERVER_ERROR, "InternalError"),
    ]);
    let data = b"retry me".to_vec();
    let meta = store.put_bytes(&data).await.unwrap();
    let path = object_path(&meta.sha256);
    assert_eq!(
        mock.take_log(),
        [
            format!("HEAD {path}"),
            format!("HEAD {path}"),
            format!("HEAD {path}"),
            format!("HEAD {path}"),
            format!("PUT {path}"),
        ]
    );
    assert_eq!(
        mock.object(&object_key(PREFIX, &meta.sha256).unwrap()),
        Some(data)
    );
}

#[tokio::test]
async fn retries_are_bounded_and_permanent_errors_are_not_retried() {
    let (mock, store) = ready_store().await;
    let sha256 = sigv4::sha256_hex(b"bounded");
    mock.inject
        .lock()
        .unwrap()
        .extend([(StatusCode::SERVICE_UNAVAILABLE, "SlowDown"); 6]);
    let err = store.delete(&sha256).await.unwrap_err();
    assert!(
        matches!(&err, BlobError::S3 { status: 503, message } if message.contains("SlowDown")),
        "{err:?}"
    );
    assert_eq!(mock.take_log().len(), 4, "exactly `attempts` tries");
    mock.inject.lock().unwrap().clear();

    mock.inject
        .lock()
        .unwrap()
        .push_back((StatusCode::FORBIDDEN, "AccessDenied"));
    let err = store.delete(&sha256).await.unwrap_err();
    assert!(
        matches!(&err, BlobError::S3 { status: 403, message } if message == "DeleteObject: AccessDenied: injected"),
        "{err:?}"
    );
    assert_eq!(mock.take_log().len(), 1, "a 403 is permanent");
}

#[tokio::test]
async fn create_multipart_upload_is_never_retried() {
    let (mock, store) = ready_store().await;
    let dir = temp_dir();
    let src = dir.join("no-retry.bin");
    let data = pattern_bytes(DEFAULT_STREAM_CHUNK_BYTES, 4);
    std::fs::write(&src, &data).unwrap();
    mock.inject_skip.store(1, Ordering::Relaxed);
    mock.inject
        .lock()
        .unwrap()
        .push_back((StatusCode::SERVICE_UNAVAILABLE, "SlowDown"));
    let err = store.put_file_from_path(&src).await.unwrap_err();
    assert!(matches!(err, BlobError::S3 { status: 503, .. }), "{err:?}");
    let path = object_path(&sigv4::sha256_hex(&data));
    assert_eq!(
        mock.take_log(),
        [format!("HEAD {path}"), format!("POST {path}?uploads=")]
    );
}

#[tokio::test]
async fn complete_multipart_retries_a_200_internal_error_and_a_lost_reply() {
    let (mock, store) = ready_store().await;
    let dir = temp_dir();
    let src = dir.join("complete.bin");
    let data = pattern_bytes(DEFAULT_STREAM_CHUNK_BYTES + 99, 8);
    std::fs::write(&src, &data).unwrap();
    let path = object_path(&sigv4::sha256_hex(&data));

    mock.complete_error_once.store(true, Ordering::Relaxed);
    let meta = store.put_file_from_path(&src).await.unwrap();
    let completes = |log: &[String]| {
        log.iter()
            .filter(|line| line.starts_with(&format!("POST {path}?uploadId=")))
            .count()
    };
    assert_eq!(completes(&mock.take_log()), 2);
    assert_eq!(
        mock.object(&object_key(PREFIX, &meta.sha256).unwrap()),
        Some(data.clone())
    );

    // The upload completes but its reply is lost: the retry sees NoSuchUpload and HEAD proves
    // the object landed.
    store.delete(&meta.sha256).await.unwrap();
    mock.take_log();
    mock.complete_lose_reply_once.store(true, Ordering::Relaxed);
    assert_eq!(store.put_file_from_path(&src).await.unwrap(), meta);
    let log = mock.take_log();
    assert_eq!(completes(&log), 2, "{log:?}");
    assert_eq!(log.last(), Some(&format!("HEAD {path}")));
}

#[tokio::test]
async fn list_blobs_paginates_and_skips_foreign_keys() {
    let (mock, store) = ready_store().await;
    let mut expected = Vec::new();
    for seed in 0..3 {
        let data = pattern_bytes(100 + seed, seed);
        expected.push(store.put_bytes(&data).await.unwrap());
    }
    expected.sort_by(|a, b| a.sha256.cmp(&b.sha256));
    {
        let mut objects = mock.objects.lock().unwrap();
        objects.insert(
            format!("{BUCKET}/{PREFIX}/blobs/sha256/zz/not-a-hash"),
            vec![1],
        );
        // Right hash, wrong shard: not a canonical key.
        let misplaced = sigv4::sha256_hex(b"misplaced");
        objects.insert(
            format!("{BUCKET}/{PREFIX}/blobs/sha256/00/{misplaced}"),
            vec![2],
        );
        objects.insert(format!("{BUCKET}/other-tenant/blobs/x"), vec![3]);
    }
    mock.list_page.store(2, Ordering::Relaxed);
    mock.take_log();
    let listed = store.list_blobs().await.unwrap();
    let summary: Vec<_> = listed
        .iter()
        .map(|blob| (blob.sha256.clone(), blob.size_bytes))
        .collect();
    let want: Vec<_> = expected
        .iter()
        .map(|meta| (meta.sha256.clone(), meta.size_bytes))
        .collect();
    assert_eq!(summary, want);
    assert!(
        listed
            .iter()
            .all(|blob| blob.modified_unix_secs == 1_704_164_645)
    );
    let log = mock.take_log();
    assert_eq!(log.len(), 3, "{log:?}");
    assert!(
        log.iter()
            .all(|line| line.starts_with(&format!("GET /{BUCKET}?")))
    );
    assert!(log[1].contains("continuation-token="), "{log:?}");
}

#[test]
fn s3_error_documents_are_parsed_by_root_element() {
    let error = S3ErrorBody::parse(
        b"\xef\xbb\xbf<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<Error>\
          <Code>NoSuchKey</Code><Message>The key &lt;k&gt; does not exist</Message>\
          <Resource>/b/k</Resource><RequestId>R1</RequestId></Error>",
    )
    .unwrap();
    assert_eq!(error.code, "NoSuchKey");
    assert_eq!(error.message, "The key <k> does not exist");
    assert_eq!(error.resource.as_deref(), Some("/b/k"));
    assert_eq!(error.request_id.as_deref(), Some("R1"));
    assert!(!error.is_retryable());
    let attrs =
        S3ErrorBody::parse(br#"<Error xmlns="urn:x"><Code>SlowDown</Code></Error>"#).unwrap();
    assert!(attrs.is_retryable());
    // A success document that merely contains `<Error>` text is not an error.
    for not_error in [
        &b"<CompleteMultipartUploadResult><Key>a<Error>b</Error></Key></CompleteMultipartUploadResult>"[..],
        b"<ListBucketResult><Contents><Key>Error</Key></Contents></ListBucketResult>",
        b"plain text <Error>",
        b"<Errors><Code>x</Code></Errors>",
        b"",
        b"\xff\xfe",
    ] {
        assert_eq!(S3ErrorBody::parse(not_error), None, "{not_error:?}");
    }
    let err = s3_error(
        StatusCode::NOT_FOUND,
        b"<Error><Code>NoSuchBucket</Code><Message>gone</Message><RequestId>abc</RequestId></Error>",
        "HeadObject",
    );
    assert_eq!(
        err,
        BlobError::S3 {
            status: 404,
            message: "HeadObject: NoSuchBucket: gone (request id abc)".into()
        }
    );
    let plain = s3_error(StatusCode::BAD_GATEWAY, b"  upstream down ", "GetObject");
    assert_eq!(
        plain,
        BlobError::S3 {
            status: 502,
            message: "GetObject: upstream down".into()
        }
    );
    let empty = s3_error(StatusCode::SERVICE_UNAVAILABLE, b"", "PutObject");
    assert!(
        matches!(empty, BlobError::S3 { message, .. } if message == "PutObject: Service Unavailable")
    );
}

#[test]
fn last_modified_timestamps_parse_strictly() {
    assert_eq!(parse_iso8601_utc("1970-01-01T00:00:00Z"), Some(0));
    assert_eq!(
        parse_iso8601_utc("2024-01-02T03:04:05.000Z"),
        Some(1_704_164_645)
    );
    assert_eq!(parse_iso8601_utc("2000-02-29T23:59:59Z"), Some(951_868_799));
    for bad in [
        "",
        "2024-01-02 03:04:05Z",
        "2024-01-02T03:04:05",
        "2024-13-02T03:04:05Z",
        "2024-01-02T24:00:00Z",
        "2024-01-02T03:04:05.x1Z",
        "1969-12-31T23:59:59Z",
    ] {
        assert_eq!(parse_iso8601_utc(bad), None, "{bad:?}");
    }
}

#[test]
fn retry_backoff_doubles_up_to_the_cap() {
    let policy = RetryPolicy::DEFAULT;
    assert_eq!(policy.attempts, 4);
    assert_eq!(policy.delay(0), Duration::from_millis(100));
    assert_eq!(policy.delay(1), Duration::from_millis(200));
    assert_eq!(policy.delay(2), Duration::from_millis(400));
    assert_eq!(policy.delay(10), Duration::from_secs(2));
    assert_eq!(policy.delay(u32::MAX), Duration::from_secs(2));
}

#[tokio::test]
async fn digest_parts_hashes_the_file_and_each_part_in_one_pass() {
    let dir = temp_dir();
    let src = dir.join("parts.bin");
    let part = DEFAULT_STREAM_CHUNK_BYTES;
    let data = pattern_bytes(2 * part + 123, 9);
    std::fs::write(&src, &data).unwrap();
    let digest = digest_parts(&src).await.unwrap();
    assert_eq!(digest.sha256, sigv4::sha256_hex(&data));
    assert_eq!(digest.size_bytes, u64::try_from(data.len()).unwrap());
    assert_eq!(digest.part_size, u64::try_from(part).unwrap());
    let want: Vec<String> = data.chunks(part).map(sigv4::sha256_hex).collect();
    assert_eq!(digest.parts, want);
    assert_eq!(digest.part_len(0), u64::try_from(part).unwrap());
    assert_eq!(digest.part_len(2), 123);
}

#[tokio::test]
async fn materialize_streams_verifies_and_detects_corruption() {
    let (mock, store) = ready_store().await;
    let data = pattern_bytes(300 * 1024, 5);
    let meta = store.put_bytes(&data).await.unwrap();
    let dir = temp_dir();
    let nested = dir.join("a/b");
    let dest = nested.join("blob.bin");

    let written = store
        .materialize_to_path(&meta.sha256, &dest)
        .await
        .unwrap();
    assert_eq!(written, meta.size_bytes);
    assert_eq!(std::fs::read(&dest).unwrap(), data);
    assert!(leftover_temp_files(&nested).is_empty());

    mock.corrupt_gets.store(true, Ordering::Relaxed);
    let corrupt_dest = nested.join("corrupt.bin");
    let err = store
        .materialize_to_path(&meta.sha256, &corrupt_dest)
        .await
        .unwrap_err();
    assert!(
        matches!(&err, BlobError::Corrupt { expected, .. } if *expected == meta.sha256),
        "{err:?}"
    );
    assert!(
        !corrupt_dest.exists(),
        "a corrupt blob must never reach dest"
    );
    assert!(leftover_temp_files(&nested).is_empty());
    // The previously materialized file is untouched.
    assert_eq!(std::fs::read(&dest).unwrap(), data);

    let missing = sigv4::sha256_hex(b"never uploaded");
    assert!(matches!(
        store.materialize_to_path(&missing, &nested.join("missing.bin")).await,
        Err(BlobError::NotFound(hash)) if hash == missing
    ));
    assert!(leftover_temp_files(&nested).is_empty());
}

#[tokio::test]
async fn status_reports_health_without_secrets() {
    let mock = Arc::new(MockS3::default());
    let endpoint = boot(&mock).await;
    let mut cfg = config(&endpoint, true);
    cfg.public_endpoint = Some("https://blobs.example.com".to_string());
    let store = S3BlobStore::new(cfg).unwrap();

    let down = store.status().await;
    assert!(!down.healthy);
    assert!(down.detail.is_some());

    store.ensure_ready().await.unwrap();
    let up = store.status().await;
    assert!(up.healthy, "{up:?}");
    assert_eq!(up.kind, "s3");
    assert_eq!(up.endpoint.as_deref(), Some("https://blobs.example.com"));
    assert_eq!(up.bucket.as_deref(), Some(BUCKET));
    assert_eq!(up.chunk_size_bytes, DEFAULT_STREAM_CHUNK_BYTES);
    let json = serde_json::to_string(&up).unwrap();
    assert!(!json.contains(SECRET_KEY), "{json}");
    assert!(!format!("{store:?}").contains(SECRET_KEY));
}

#[test]
fn presigned_urls_use_public_endpoint_and_validate_input() {
    let mut cfg = config("http://127.0.0.1:9000", false);
    cfg.public_endpoint = Some("https://cdn.example.com/s3".to_string());
    let store = S3BlobStore::new(cfg).unwrap();
    let sha256 = sigv4::sha256_hex(b"presign me");

    let get = store.presign_get(&sha256, 300).unwrap();
    assert!(
        get.starts_with(&format!(
            "https://cdn.example.com/s3/{BUCKET}/{}?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential={ACCESS_KEY}%2F",
            object_key(PREFIX, &sha256).unwrap()
        )),
        "{get}"
    );
    assert!(get.contains("&X-Amz-Expires=300&X-Amz-SignedHeaders=host&X-Amz-Signature="));
    assert!(!get.contains(SECRET_KEY));

    let put = store.presign_put("uploads/session-1/part.bin", 60).unwrap();
    assert!(put.starts_with(&format!(
        "https://cdn.example.com/s3/{BUCKET}/uploads/session-1/part.bin?"
    )));

    assert!(matches!(
        store.presign_get("zz", 60),
        Err(BlobError::InvalidHash(_))
    ));
    assert!(matches!(
        store.presign_get(&sha256, 0),
        Err(BlobError::Config(_))
    ));
    for bad in ["", "/abs", "a//b", "a/../b", "./a", "a\nb"] {
        assert!(
            matches!(store.presign_put(bad, 60), Err(BlobError::InvalidKey(_))),
            "{bad:?}"
        );
        assert!(validate_object_key(bad).is_err());
    }
}

#[test]
fn new_rejects_invalid_configuration() {
    let ok = config("http://127.0.0.1:9000", false);
    assert!(S3BlobStore::new(ok.clone()).is_ok());
    for endpoint in ["", "127.0.0.1:9000", "ftp://host", "http://host:0"] {
        let cfg = S3Config {
            endpoint: endpoint.to_string(),
            ..ok.clone()
        };
        assert!(
            matches!(S3BlobStore::new(cfg), Err(BlobError::Config(_))),
            "{endpoint:?}"
        );
    }
    for bucket in ["", "  ", "a/b", "has space"] {
        let cfg = S3Config {
            bucket: bucket.to_string(),
            ..ok.clone()
        };
        assert!(
            matches!(S3BlobStore::new(cfg), Err(BlobError::Config(_))),
            "{bucket:?}"
        );
    }
    let bad_public = S3Config {
        public_endpoint: Some("not a url".to_string()),
        ..ok
    };
    assert!(matches!(
        S3BlobStore::new(bad_public),
        Err(BlobError::Config(_))
    ));
}

#[test]
fn multipart_part_size_respects_part_limit() {
    let min_part = u64::try_from(DEFAULT_STREAM_CHUNK_BYTES).unwrap();
    assert_eq!(multipart_part_size(min_part), min_part);
    assert_eq!(multipart_part_size(min_part * 10_000), min_part);
    let huge = 200 * 1024 * 1024 * 1024_u64;
    let part = multipart_part_size(huge);
    assert!(part > min_part);
    assert!(huge.div_ceil(part) <= 10_000);
}

/// Live round trip against a real S3-compatible server (e.g. `docker run -p 9000:9000
/// rustfs/rustfs:latest`). Skipped unless `SACE_TEST_S3_ENDPOINT` is set; optional
/// `SACE_TEST_S3_{BUCKET,REGION,ACCESS_KEY,SECRET_KEY}` override the `RustFS` defaults.
#[tokio::test]
async fn live_s3_round_trip_when_configured() {
    let Ok(endpoint) = std::env::var("SACE_TEST_S3_ENDPOINT") else {
        eprintln!("skipping live S3 test: SACE_TEST_S3_ENDPOINT is unset");
        return;
    };
    let env =
        |name: &str, default: &str| std::env::var(name).unwrap_or_else(|_| default.to_string());
    let nonce = format!(
        "{}-{}",
        std::process::id(),
        DIR_SEQ.fetch_add(1, Ordering::Relaxed)
    );
    let store = S3BlobStore::new(S3Config {
        endpoint,
        public_endpoint: None,
        bucket: env("SACE_TEST_S3_BUCKET", "sace-live-test"),
        region: env("SACE_TEST_S3_REGION", "us-east-1"),
        access_key: env("SACE_TEST_S3_ACCESS_KEY", "rustfsadmin"),
        secret_key: env("SACE_TEST_S3_SECRET_KEY", "rustfsadmin"),
        create_bucket: true,
        prefix: format!("sace-live-{nonce}"),
    })
    .unwrap();
    store.ensure_ready().await.unwrap();
    assert!(store.status().await.healthy);

    let mut small = format!("sace live test {nonce}").into_bytes();
    small.extend_from_slice(&pattern_bytes(4_096, 1));
    let small_meta = store.put_bytes(&small).await.unwrap();
    assert_eq!(
        store.head(&small_meta.sha256).await.unwrap(),
        Some(small_meta.clone())
    );

    let dir = temp_dir();
    let src = dir.join("live-large.bin");
    let mut large = pattern_bytes(DEFAULT_STREAM_CHUNK_BYTES + 2 * MIB + 5, 9);
    large.extend_from_slice(nonce.as_bytes());
    std::fs::write(&src, &large).unwrap();
    let large_meta = store.put_file_from_path(&src).await.unwrap();
    assert_eq!(large_meta.sha256, sigv4::sha256_hex(&large));

    let dest = dir.join("live-restored.bin");
    store
        .materialize_to_path(&large_meta.sha256, &dest)
        .await
        .unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), large);

    for meta in [&small_meta, &large_meta] {
        store.delete(&meta.sha256).await.unwrap();
        assert_eq!(store.head(&meta.sha256).await.unwrap(), None);
    }
}
