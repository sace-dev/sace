//! Pure-Rust AWS Signature Version 4 (`SigV4`) request signing and URL presigning for S3-compatible
//! object stores. Zero third-party crypto: HMAC-SHA256 is RFC 2104 over `sha2::Sha256`, and the
//! `x-amz-date` timestamp comes from Howard Hinnant's civil-from-days algorithm (no `chrono`).

use super::BlobError;
use sha2::{Digest, Sha256};

/// Compute lowercase hex SHA-256 digest of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex_encode(Sha256::digest(bytes).as_slice())
}

/// `SigV4` signing algorithm identifier.
pub const ALGORITHM: &str = "AWS4-HMAC-SHA256";

/// Payload hash marker signed into presigned URLs (the body is not known when the URL is minted).
pub const UNSIGNED_PAYLOAD: &str = "UNSIGNED-PAYLOAD";

/// Longest presigned URL lifetime S3 accepts (7 days).
pub const MAX_PRESIGN_EXPIRES_SECS: u64 = 7 * 24 * 60 * 60;

/// AWS service name signed into every S3 credential scope.
const S3_SERVICE: &str = "s3";

/// Seconds in one civil day.
const SECS_PER_DAY: u64 = 86_400;

/// SHA-256 block size, the HMAC key pad width (RFC 2104).
const HMAC_BLOCK_BYTES: usize = 64;

const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";
const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";

/// Lowercase hex encoding of `bytes`.
pub fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(char::from(HEX_LOWER[usize::from(byte >> 4)]));
        out.push(char::from(HEX_LOWER[usize::from(byte & 0x0f)]));
    }
    out
}

/// HMAC-SHA256 (RFC 2104) built directly on `sha2::Sha256`.
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut block = [0u8; HMAC_BLOCK_BYTES];
    if key.len() > HMAC_BLOCK_BYTES {
        let hashed = Sha256::digest(key);
        block[..hashed.len()].copy_from_slice(hashed.as_slice());
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(block.map(|b| b ^ 0x36));
    inner.update(data);
    let inner_digest = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(block.map(|b| b ^ 0x5c));
    outer.update(inner_digest.as_slice());
    let mut out = [0u8; 32];
    out.copy_from_slice(outer.finalize().as_slice());
    out
}

/// `SigV4` URI encoding: RFC 3986 unreserved bytes (`A-Z a-z 0-9 - _ . ~`) pass through, every
/// other byte becomes uppercase `%XX`. `/` is kept verbatim unless `encode_slash` is set (object
/// key paths keep it; query keys and values encode it).
pub fn uri_encode(input: &str, encode_slash: bool) -> String {
    let mut out = String::with_capacity(input.len());
    for &byte in input.as_bytes() {
        let unreserved = byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~');
        if unreserved || (byte == b'/' && !encode_slash) {
            out.push(char::from(byte));
        } else {
            out.push('%');
            out.push(char::from(HEX_UPPER[usize::from(byte >> 4)]));
            out.push(char::from(HEX_UPPER[usize::from(byte & 0x0f)]));
        }
    }
    out
}

/// Format `unix_secs` as the `SigV4` timestamp pair `(YYYYMMDDTHHMMSSZ, YYYYMMDD)` in UTC.
pub fn format_amz_date(unix_secs: u64) -> (String, String) {
    let (year, month, day) = civil_from_days(unix_secs / SECS_PER_DAY);
    let secs_of_day = unix_secs % SECS_PER_DAY;
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;
    let date = format!("{year:04}{month:02}{day:02}");
    let amz_date = format!("{date}T{hour:02}{minute:02}{second:02}Z");
    (amz_date, date)
}

/// Howard Hinnant's `civil_from_days` on unsigned days since 1970-01-01: `(year, month, day)`.
/// Shifting the epoch to 0000-03-01 keeps every intermediate non-negative, so plain `u64` math is
/// exact (no casts, no `chrono`).
fn civil_from_days(days_since_epoch: u64) -> (u64, u64, u64) {
    let shifted = days_since_epoch + 719_468;
    let era = shifted / 146_097;
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = era * 400 + year_of_era + u64::from(month <= 2);
    (year, month, day)
}

/// `SigV4` canonical URI for a raw (unencoded) absolute path: each byte URI-encoded once, `/` kept.
pub fn canonical_uri(path: &str) -> String {
    if path.is_empty() {
        return "/".to_string();
    }
    if path.starts_with('/') {
        uri_encode(path, false)
    } else {
        format!("/{}", uri_encode(path, false))
    }
}

/// `SigV4` canonical query string: keys and values URI-encoded (`/` too), sorted, joined by `&`.
/// Callers send exactly this string on the wire so the signed and transmitted query agree.
pub fn canonical_query_string(query: &[(String, String)]) -> String {
    let mut pairs: Vec<(String, String)> = query
        .iter()
        .map(|(key, value)| (uri_encode(key, true), uri_encode(value, true)))
        .collect();
    pairs.sort();
    pairs
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join("&")
}

/// Header values produced by [`sign_request`]; send all three (plus `host`) on the request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedHeaders {
    /// `x-amz-date` header value (`YYYYMMDDTHHMMSSZ`).
    pub amz_date: String,
    /// `x-amz-content-sha256` header value (hex SHA-256 of the body).
    pub payload_hash: String,
    /// `authorization` header value.
    pub authorization: String,
}

/// Credentials and timestamp that together derive one `SigV4` signing key.
struct SigningScope<'a> {
    access_key: &'a str,
    secret_key: &'a str,
    region: &'a str,
    service: &'a str,
    amz_date: &'a str,
}

impl SigningScope<'_> {
    fn date(&self) -> &str {
        self.amz_date.get(..8).unwrap_or(self.amz_date)
    }

    fn credential_scope(&self) -> String {
        format!(
            "{}/{}/{}/aws4_request",
            self.date(),
            self.region,
            self.service
        )
    }

    fn credential(&self) -> String {
        format!("{}/{}", self.access_key, self.credential_scope())
    }

    fn signing_key(&self) -> [u8; 32] {
        let secret = format!("AWS4{}", self.secret_key);
        let date_key = hmac_sha256(secret.as_bytes(), self.date().as_bytes());
        let region_key = hmac_sha256(&date_key, self.region.as_bytes());
        let service_key = hmac_sha256(&region_key, self.service.as_bytes());
        hmac_sha256(&service_key, b"aws4_request")
    }

    /// Hex signature over the string-to-sign derived from `canonical_request`.
    fn sign(&self, canonical_request: &str) -> String {
        let string_to_sign = format!(
            "{ALGORITHM}\n{}\n{}\n{}",
            self.amz_date,
            self.credential_scope(),
            sha256_hex(canonical_request.as_bytes())
        );
        hex_encode(&hmac_sha256(&self.signing_key(), string_to_sign.as_bytes()))
    }
}

/// Build a `SigV4` canonical request and its `SignedHeaders` list. `headers` must already be
/// lowercase names in sorted order.
fn canonical_request(
    method: &str,
    canonical_uri: &str,
    canonical_query: &str,
    headers: &[(&str, &str)],
    payload_hash: &str,
) -> (String, String) {
    let mut canonical_headers = String::new();
    for (name, value) in headers {
        canonical_headers.push_str(name);
        canonical_headers.push(':');
        canonical_headers.push_str(value.trim());
        canonical_headers.push('\n');
    }
    let signed_headers = headers
        .iter()
        .map(|(name, _)| *name)
        .collect::<Vec<_>>()
        .join(";");
    let request = format!(
        "{method}\n{canonical_uri}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{payload_hash}"
    );
    (request, signed_headers)
}

/// Sign an S3 request with the `Authorization` header scheme. `host` is the exact `Host` header
/// value (port included when not the scheme default), `path` the raw (unencoded) absolute path and
/// `query` the raw query pairs; send them as [`canonical_uri`] / [`canonical_query_string`].
/// Signed headers are `host;x-amz-content-sha256;x-amz-date`.
#[expect(
    clippy::too_many_arguments,
    reason = "AWS SigV4 canonical request signing requires distinct request and credential inputs"
)]
pub fn sign_request(
    method: &str,
    host: &str,
    path: &str,
    query: &[(String, String)],
    payload_sha256: &str,
    access_key: &str,
    secret_key: &str,
    region: &str,
    unix_secs: u64,
) -> SignedHeaders {
    let (amz_date, _date) = format_amz_date(unix_secs);
    sign_request_at(
        method,
        host,
        path,
        query,
        payload_sha256,
        access_key,
        secret_key,
        region,
        &amz_date,
    )
}

/// [`sign_request`] at an explicit `x-amz-date` (`YYYYMMDDTHHMMSSZ`); lets a verifier (the mock S3
/// server in tests) recompute the signature of a received request.
#[expect(
    clippy::too_many_arguments,
    reason = "AWS SigV4 signing at explicit amz_date requires distinct request and credential inputs"
)]
pub(super) fn sign_request_at(
    method: &str,
    host: &str,
    path: &str,
    query: &[(String, String)],
    payload_sha256: &str,
    access_key: &str,
    secret_key: &str,
    region: &str,
    amz_date: &str,
) -> SignedHeaders {
    let scope = SigningScope {
        access_key,
        secret_key,
        region,
        service: S3_SERVICE,
        amz_date,
    };
    let headers = [
        ("host", host),
        ("x-amz-content-sha256", payload_sha256),
        ("x-amz-date", amz_date),
    ];
    let (request, signed_headers) = canonical_request(
        method,
        &canonical_uri(path),
        &canonical_query_string(query),
        &headers,
        payload_sha256,
    );
    let signature = scope.sign(&request);
    SignedHeaders {
        amz_date: amz_date.to_string(),
        payload_hash: payload_sha256.to_string(),
        authorization: format!(
            "{ALGORITHM} Credential={}, SignedHeaders={signed_headers}, Signature={signature}",
            scope.credential()
        ),
    }
}

/// Mint a `SigV4` query-string presigned URL (`X-Amz-SignedHeaders=host`, `UNSIGNED-PAYLOAD`).
/// `endpoint` is `http(s)://host[:port][/base]`; `path` (raw, absolute) is appended to its base.
#[expect(
    clippy::too_many_arguments,
    reason = "AWS SigV4 presigning requires distinct endpoint, path, query, credential, and TTL inputs"
)]
pub fn presign_url(
    method: &str,
    endpoint: &str,
    path: &str,
    extra_query: &[(String, String)],
    access_key: &str,
    secret_key: &str,
    region: &str,
    unix_secs: u64,
    expires_secs: u64,
) -> Result<String, BlobError> {
    if expires_secs == 0 || expires_secs > MAX_PRESIGN_EXPIRES_SECS {
        return Err(BlobError::Config(format!(
            "presigned URL expiry must be 1..={MAX_PRESIGN_EXPIRES_SECS} seconds, got {expires_secs}"
        )));
    }
    let parsed = ParsedEndpoint::parse(endpoint)?;
    let (amz_date, _date) = format_amz_date(unix_secs);
    let scope = SigningScope {
        access_key,
        secret_key,
        region,
        service: S3_SERVICE,
        amz_date: &amz_date,
    };
    let mut query = extra_query.to_vec();
    query.push(("X-Amz-Algorithm".to_string(), ALGORITHM.to_string()));
    query.push(("X-Amz-Credential".to_string(), scope.credential()));
    query.push(("X-Amz-Date".to_string(), amz_date.clone()));
    query.push(("X-Amz-Expires".to_string(), expires_secs.to_string()));
    query.push(("X-Amz-SignedHeaders".to_string(), "host".to_string()));
    let canonical_query = canonical_query_string(&query);
    let uri = canonical_uri(&parsed.path_for(path));
    let (request, _signed_headers) = canonical_request(
        method,
        &uri,
        &canonical_query,
        &[("host", parsed.authority.as_str())],
        UNSIGNED_PAYLOAD,
    );
    let signature = scope.sign(&request);
    Ok(format!(
        "{}://{}{uri}?{canonical_query}&X-Amz-Signature={signature}",
        parsed.scheme(),
        parsed.authority
    ))
}

/// A validated `http(s)://host[:port][/base]` S3 endpoint (path-style addressing).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedEndpoint {
    /// `true` for `https://`.
    pub https: bool,
    /// Host to dial (lowercase; IPv6 literals without brackets).
    pub host: String,
    /// TCP port (scheme default when omitted).
    pub port: u16,
    /// Exact `Host` header value (port omitted when it is the scheme default).
    pub authority: String,
    /// Raw base path without a trailing `/` (`""` when the endpoint has none).
    pub base_path: String,
}

impl ParsedEndpoint {
    /// Parse and validate an endpoint; query, fragment, userinfo and whitespace are rejected.
    pub fn parse(endpoint: &str) -> Result<Self, BlobError> {
        let trimmed = endpoint.trim();
        let invalid =
            |why: &str| BlobError::Config(format!("invalid S3 endpoint `{trimmed}`: {why}"));
        let (scheme, rest) = trimmed
            .split_once("://")
            .ok_or_else(|| invalid("missing http:// or https:// scheme"))?;
        let https = if scheme.eq_ignore_ascii_case("https") {
            true
        } else if scheme.eq_ignore_ascii_case("http") {
            false
        } else {
            return Err(invalid("scheme must be http or https"));
        };
        if rest.contains(['?', '#', '@']) || rest.chars().any(char::is_whitespace) {
            return Err(invalid(
                "query, fragment, userinfo and whitespace are not allowed",
            ));
        }
        let (authority_in, path) = rest.find('/').map_or((rest, ""), |at| rest.split_at(at));
        let default_port: u16 = if https { 443 } else { 80 };
        let (host, port_text) = if let Some(after_bracket) = authority_in.strip_prefix('[') {
            let (inner, tail) = after_bracket
                .split_once(']')
                .ok_or_else(|| invalid("unterminated IPv6 literal"))?;
            let port_text = if tail.is_empty() {
                None
            } else {
                Some(
                    tail.strip_prefix(':')
                        .ok_or_else(|| invalid("unexpected text after IPv6 literal"))?,
                )
            };
            (inner, port_text)
        } else {
            match authority_in.rsplit_once(':') {
                Some((host, port)) => (host, Some(port)),
                None => (authority_in, None),
            }
        };
        if host.is_empty() {
            return Err(invalid("missing host"));
        }
        let port = match port_text {
            None => default_port,
            Some(text) => text
                .parse::<u16>()
                .ok()
                .filter(|port| *port != 0)
                .ok_or_else(|| invalid("port must be 1-65535"))?,
        };
        let host = host.to_ascii_lowercase();
        let header_host = if host.contains(':') {
            format!("[{host}]")
        } else {
            host.clone()
        };
        let authority = if port == default_port {
            header_host
        } else {
            format!("{header_host}:{port}")
        };
        Ok(Self {
            https,
            host,
            port,
            authority,
            base_path: path.trim_end_matches('/').to_string(),
        })
    }

    /// `"https"` or `"http"`.
    pub const fn scheme(&self) -> &'static str {
        if self.https { "https" } else { "http" }
    }

    /// Raw absolute request path: the endpoint base path followed by `path` (which starts with `/`).
    pub fn path_for(&self, path: &str) -> String {
        format!("{}{path}", self.base_path)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ALGORITHM, MAX_PRESIGN_EXPIRES_SECS, ParsedEndpoint, SigningScope, canonical_query_string,
        canonical_request, canonical_uri, format_amz_date, hex_encode, hmac_sha256, presign_url,
        sha256_hex, sign_request, uri_encode,
    };
    use crate::blob_store::BlobError;

    const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    const S3_DOC_ACCESS_KEY: &str = "AKIAIOSFODNN7EXAMPLE";
    const S3_DOC_SECRET_KEY: &str = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";
    const S3_DOC_HOST: &str = "examplebucket.s3.amazonaws.com";
    /// 2013-05-24T00:00:00Z, the timestamp of every S3 `SigV4` documentation example.
    const S3_DOC_UNIX_SECS: u64 = 1_369_353_600;

    fn pairs(items: &[(&str, &str)]) -> Vec<(String, String)> {
        items
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    #[test]
    fn hex_and_sha256_known_answers() {
        assert_eq!(hex_encode(&[]), "");
        assert_eq!(hex_encode(&[0x00, 0x0f, 0xa5, 0xff]), "000fa5ff");
        assert_eq!(sha256_hex(b""), EMPTY_SHA256);
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn hmac_sha256_rfc4231_vectors() {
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
    fn uri_encode_keeps_only_unreserved_bytes() {
        assert_eq!(uri_encode("AZaz09-_.~", true), "AZaz09-_.~");
        assert_eq!(uri_encode("a b/c", false), "a%20b/c");
        assert_eq!(uri_encode("a b/c", true), "a%20b%2Fc");
        assert_eq!(uri_encode("test$file.text", false), "test%24file.text");
        assert_eq!(uri_encode("=&+*%", true), "%3D%26%2B%2A%25");
        assert_eq!(uri_encode("\u{e9}", true), "%C3%A9");
        assert_eq!(canonical_uri(""), "/");
        assert_eq!(canonical_uri("bucket/k y"), "/bucket/k%20y");
    }

    #[test]
    fn canonical_query_is_encoded_and_sorted() {
        let query = pairs(&[("prefix", "J"), ("max-keys", "2"), ("uploads", "")]);
        assert_eq!(
            canonical_query_string(&query),
            "max-keys=2&prefix=J&uploads="
        );
        let query = pairs(&[("uploadId", "a/b+c"), ("partNumber", "10")]);
        assert_eq!(
            canonical_query_string(&query),
            "partNumber=10&uploadId=a%2Fb%2Bc"
        );
        assert_eq!(canonical_query_string(&[]), "");
    }

    #[test]
    fn format_amz_date_civil_edge_cases() {
        let cases: [(u64, &str); 10] = [
            (0, "19700101T000000Z"),
            (86_399, "19700101T235959Z"),
            (951_782_400, "20000229T000000Z"),
            (1_709_164_800, "20240229T000000Z"),
            (S3_DOC_UNIX_SECS, "20130524T000000Z"),
            (1_440_938_160, "20150830T123600Z"),
            (4_107_456_000, "21000228T000000Z"),
            (4_107_542_399, "21000228T235959Z"),
            // 2100 is not a leap year: Feb 28 rolls straight into Mar 1.
            (4_107_542_400, "21000301T000000Z"),
            (253_402_300_799, "99991231T235959Z"),
        ];
        for (unix_secs, expected) in cases {
            let (amz_date, date) = format_amz_date(unix_secs);
            assert_eq!(amz_date, expected, "unix {unix_secs}");
            assert_eq!(date, expected[..8], "unix {unix_secs}");
        }
        // Never panics or overflows, even at the extreme.
        let (amz_date, _) = format_amz_date(u64::MAX);
        assert!(amz_date.ends_with('Z'));
    }

    #[test]
    fn aws_sigv4_test_suite_get_vanilla() {
        // AWS SigV4 test suite `get-vanilla` (service `service`, signed headers host;x-amz-date).
        let (request, signed) = canonical_request(
            "GET",
            "/",
            "",
            &[
                ("host", "example.amazonaws.com"),
                ("x-amz-date", "20150830T123600Z"),
            ],
            EMPTY_SHA256,
        );
        assert_eq!(signed, "host;x-amz-date");
        assert_eq!(
            request,
            format!(
                "GET\n/\n\nhost:example.amazonaws.com\nx-amz-date:20150830T123600Z\n\nhost;x-amz-date\n{EMPTY_SHA256}"
            )
        );
        let scope = SigningScope {
            access_key: "AKIDEXAMPLE",
            secret_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
            region: "us-east-1",
            service: "service",
            amz_date: "20150830T123600Z",
        };
        assert_eq!(
            scope.sign(&request),
            "5fa00fa31553b73ebf1942676e86291e8372ff2a2260956d9b8aae1d763fbf31"
        );
    }

    #[test]
    fn s3_doc_example_get_bucket_lifecycle() {
        let signed = sign_request(
            "GET",
            S3_DOC_HOST,
            "/",
            &pairs(&[("lifecycle", "")]),
            EMPTY_SHA256,
            S3_DOC_ACCESS_KEY,
            S3_DOC_SECRET_KEY,
            "us-east-1",
            S3_DOC_UNIX_SECS,
        );
        assert_eq!(signed.amz_date, "20130524T000000Z");
        assert_eq!(signed.payload_hash, EMPTY_SHA256);
        assert_eq!(
            signed.authorization,
            format!(
                "{ALGORITHM} Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, \
                 SignedHeaders=host;x-amz-content-sha256;x-amz-date, \
                 Signature=fea454ca298b7da1c68078a5d1bdbfbbe0d65c699e0f91ac7a200a0136783543"
            )
        );
    }

    #[test]
    fn s3_doc_example_list_objects() {
        let signed = sign_request(
            "GET",
            S3_DOC_HOST,
            "/",
            &pairs(&[("prefix", "J"), ("max-keys", "2")]),
            EMPTY_SHA256,
            S3_DOC_ACCESS_KEY,
            S3_DOC_SECRET_KEY,
            "us-east-1",
            S3_DOC_UNIX_SECS,
        );
        assert!(
            signed.authorization.ends_with(
                "Signature=34b48302e7b5fa45bde8084f4b7868a86f0a534bc59db6670ed5711ef69dc6f7"
            ),
            "{}",
            signed.authorization
        );
    }

    #[test]
    fn s3_doc_example_presigned_get() {
        let url = presign_url(
            "GET",
            "https://examplebucket.s3.amazonaws.com",
            "/test.txt",
            &[],
            S3_DOC_ACCESS_KEY,
            S3_DOC_SECRET_KEY,
            "us-east-1",
            S3_DOC_UNIX_SECS,
            86_400,
        )
        .unwrap();
        assert_eq!(
            url,
            "https://examplebucket.s3.amazonaws.com/test.txt\
             ?X-Amz-Algorithm=AWS4-HMAC-SHA256\
             &X-Amz-Credential=AKIAIOSFODNN7EXAMPLE%2F20130524%2Fus-east-1%2Fs3%2Faws4_request\
             &X-Amz-Date=20130524T000000Z\
             &X-Amz-Expires=86400\
             &X-Amz-SignedHeaders=host\
             &X-Amz-Signature=aeeed9bbccd4d02ee5c0109b86d86835f995330da4c265957d157751f604d404"
        );
    }

    #[test]
    fn presign_url_keeps_base_path_port_and_extra_query() {
        let url = presign_url(
            "PUT",
            "http://127.0.0.1:9000/s3/",
            "/bucket/blobs/sha256/ab/key",
            &pairs(&[("partNumber", "1")]),
            "AK",
            "SK",
            "us-east-1",
            S3_DOC_UNIX_SECS,
            60,
        )
        .unwrap();
        assert!(
            url.starts_with("http://127.0.0.1:9000/s3/bucket/blobs/sha256/ab/key?X-Amz-Algorithm="),
            "{url}"
        );
        assert!(url.contains("&X-Amz-Expires=60&"), "{url}");
        assert!(url.contains("&partNumber=1&X-Amz-Signature="), "{url}");
        for bad in [0, MAX_PRESIGN_EXPIRES_SECS + 1] {
            assert!(matches!(
                presign_url("GET", "http://h", "/b/k", &[], "AK", "SK", "r", 0, bad),
                Err(BlobError::Config(_))
            ));
        }
    }

    #[test]
    fn parse_endpoint_variants() {
        let plain = ParsedEndpoint::parse("http://LocalHost:9000").unwrap();
        assert!(!plain.https);
        assert_eq!(plain.host, "localhost");
        assert_eq!(plain.port, 9000);
        assert_eq!(plain.authority, "localhost:9000");
        assert_eq!(plain.base_path, "");
        assert_eq!(plain.path_for("/b/k"), "/b/k");

        let tls = ParsedEndpoint::parse(" https://acct.r2.cloudflarestorage.com:443/ ").unwrap();
        assert!(tls.https);
        assert_eq!(tls.port, 443);
        assert_eq!(tls.authority, "acct.r2.cloudflarestorage.com");
        assert_eq!(tls.scheme(), "https");

        let based = ParsedEndpoint::parse("HTTPS://gw.example/s3/api/").unwrap();
        assert_eq!(based.base_path, "/s3/api");
        assert_eq!(based.path_for("/b/k"), "/s3/api/b/k");

        let v6 = ParsedEndpoint::parse("http://[::1]:3900").unwrap();
        assert_eq!(v6.host, "::1");
        assert_eq!(v6.authority, "[::1]:3900");
        let v6_default = ParsedEndpoint::parse("http://[::1]").unwrap();
        assert_eq!(v6_default.port, 80);
        assert_eq!(v6_default.authority, "[::1]");

        for bad in [
            "",
            "localhost:9000",
            "ftp://host",
            "http://",
            "http://:9000",
            "http://host:0",
            "http://host:99999",
            "http://host:port",
            "http://user:pw@host",
            "http://host/?x=1",
            "http://host/#frag",
            "http://[::1",
            "http://[::1]x",
            "http://ho st",
        ] {
            assert!(
                matches!(ParsedEndpoint::parse(bad), Err(BlobError::Config(_))),
                "{bad:?} must be rejected"
            );
        }
    }
}
