use super::super::BlobError;
use super::transport::PooledBody;
use bytes::Bytes;
use http::{Response, StatusCode};
use http_body_util::{BodyExt, Limited};
use hyper::body::Body;

/// Cap on an error response body read for diagnostics.
const ERROR_BODY_LIMIT: usize = 64 * 1024;

/// Cap on an XML response body (`InitiateMultipartUploadResult`, `CompleteMultipartUploadResult`).
pub(super) const XML_BODY_LIMIT: usize = 1024 * 1024;

/// Cap on one `ListObjectsV2` page (1,000 keys of at most 1 KiB each, plus markup).
pub(super) const LIST_BODY_LIMIT: usize = 4 * 1024 * 1024;

/// S3's structured error document `<Error><Code>..</Code><Message>..</Message>..</Error>`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct S3ErrorBody {
    pub(super) code: String,
    pub(super) message: String,
    pub(super) request_id: Option<String>,
    pub(super) resource: Option<String>,
}

impl S3ErrorBody {
    /// Parse `body` only when its ROOT element is `<Error>` (after an optional BOM, whitespace and
    /// `<?xml ..?>` prolog), so a success document that merely mentions `<Error>` inside an
    /// element value is never mistaken for a failure.
    pub(super) fn parse(body: &[u8]) -> Option<Self> {
        let text = std::str::from_utf8(body).ok()?;
        let mut rest = text.trim_start_matches('\u{feff}').trim_start();
        if let Some(prolog) = rest.strip_prefix("<?xml") {
            rest = prolog.get(prolog.find("?>")? + 2..)?.trim_start();
        }
        let inner = if let Some(inner) = rest.strip_prefix("<Error>") {
            inner
        } else {
            let attrs = rest.strip_prefix("<Error ")?;
            attrs.get(attrs.find('>')? + 1..)?
        };
        let inner = inner.get(..inner.rfind("</Error>")?)?;
        Some(Self {
            code: xml_tag(inner, "Code").unwrap_or_default(),
            message: xml_tag(inner, "Message").unwrap_or_default(),
            request_id: xml_tag(inner, "RequestId").filter(|id| !id.is_empty()),
            resource: xml_tag(inner, "Resource").filter(|resource| !resource.is_empty()),
        })
    }

    /// Codes AWS documents as transient (retry with backoff).
    pub(super) fn is_retryable(&self) -> bool {
        matches!(
            self.code.as_str(),
            "InternalError" | "SlowDown" | "ServiceUnavailable" | "RequestTimeout"
        )
    }

    fn describe(&self) -> String {
        let mut detail = match (self.code.is_empty(), self.message.is_empty()) {
            (false, false) => format!("{}: {}", self.code, self.message),
            (false, true) => self.code.clone(),
            (true, false) => self.message.clone(),
            (true, true) => "unspecified error".to_string(),
        };
        if let Some(resource) = &self.resource {
            detail = format!("{detail} (resource {resource})");
        }
        if let Some(request_id) = &self.request_id {
            detail = format!("{detail} (request id {request_id})");
        }
        detail
    }
}

pub(super) async fn read_body<B>(response: Response<B>, limit: usize) -> Result<Bytes, BlobError>
where
    B: Body<Data = Bytes>,
    B::Error: std::error::Error + Send + Sync + 'static,
{
    Limited::new(response.into_body(), limit)
        .collect()
        .await
        .map(http_body_util::Collected::to_bytes)
        .map_err(|e| BlobError::Io(format!("reading S3 response body: {e}")))
}

/// Read and drop a (small) response body so its connection can return to the pool.
pub(super) async fn discard(response: Response<PooledBody>) {
    let _drained = read_body(response, ERROR_BODY_LIMIT).await;
}

/// Pass a 2xx response through; turn anything else into [`BlobError::S3`].
pub(super) async fn expect_success(
    response: Response<PooledBody>,
    operation: &str,
) -> Result<Response<PooledBody>, BlobError> {
    if response.status().is_success() {
        Ok(response)
    } else {
        Err(into_s3_error(response, operation).await)
    }
}

pub(super) async fn into_s3_error(response: Response<PooledBody>, operation: &str) -> BlobError {
    let status = response.status();
    let body = read_body(response, ERROR_BODY_LIMIT)
        .await
        .unwrap_or_default();
    s3_error(status, &body, operation)
}

/// [`BlobError::S3`] from a status and an (optional) S3 XML `<Error>` body; a body that is not an
/// S3 error document is quoted (truncated) instead.
pub(super) fn s3_error(status: StatusCode, body: &[u8], operation: &str) -> BlobError {
    let detail = S3ErrorBody::parse(body).map_or_else(
        || {
            let text = String::from_utf8_lossy(body);
            let trimmed = text.trim();
            if trimmed.is_empty() {
                status
                    .canonical_reason()
                    .unwrap_or("request failed")
                    .to_string()
            } else {
                trimmed.chars().take(512).collect()
            }
        },
        |error| error.describe(),
    );
    BlobError::S3 {
        status: status.as_u16(),
        message: format!("{operation}: {detail}"),
    }
}

/// Bodies of every top-level `<tag>...</tag>` element in `xml`, in order.
pub(super) fn xml_elements<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut found = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find(&open) {
        let after = &rest[start + open.len()..];
        let Some(len) = after.find(&close) else {
            break;
        };
        found.push(&after[..len]);
        rest = &after[len + close.len()..];
    }
    found
}

/// `[<prefix>/]blobs/sha256/`: the key prefix every canonical [`object_key`] starts with.
pub(super) fn blob_key_prefix(prefix: &str) -> String {
    let trimmed = prefix.trim_matches('/');
    if trimmed.is_empty() {
        "blobs/sha256/".to_string()
    } else {
        format!("{trimmed}/blobs/sha256/")
    }
}

/// Unix seconds of an S3 `LastModified` timestamp `YYYY-MM-DDTHH:MM:SS[.fff]Z` (UTC only).
pub(super) fn parse_iso8601_utc(text: &str) -> Option<u64> {
    let text = text.trim().strip_suffix('Z')?;
    let (date, time) = text.split_once('T')?;
    let mut date_parts = date.splitn(3, '-');
    let year: i64 = date_parts.next()?.parse().ok()?;
    let month: i64 = date_parts.next()?.parse().ok()?;
    let day: i64 = date_parts.next()?.parse().ok()?;
    let time = time.split_once('.').map_or(time, |(whole, fraction)| {
        if fraction.bytes().all(|b| b.is_ascii_digit()) {
            whole
        } else {
            ""
        }
    });
    let mut time_parts = time.splitn(3, ':');
    let hour: i64 = time_parts.next()?.parse().ok()?;
    let minute: i64 = time_parts.next()?.parse().ok()?;
    let second: i64 = time_parts.next()?.parse().ok()?;
    let valid = (1..=12).contains(&month)
        && (1..=31).contains(&day)
        && (0..24).contains(&hour)
        && (0..60).contains(&minute)
        && (0..=60).contains(&second);
    if !valid {
        return None;
    }
    // Howard Hinnant's days-from-civil (proleptic Gregorian).
    let shifted = if month <= 2 { year - 1 } else { year };
    let era = shifted.div_euclid(400);
    let year_of_era = shifted - era * 400;
    let month_index = (month + 9) % 12;
    let day_of_year = (153 * month_index + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    u64::try_from(days * 86_400 + hour * 3_600 + minute * 60 + second).ok()
}

/// Text of the first `<tag>...</tag>` element in `xml` (unescaped, trimmed).
pub(super) fn xml_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let len = xml.get(start..)?.find(&close)?;
    xml.get(start..start + len)
        .map(|text| xml_unescape(text.trim()))
}

fn xml_unescape(text: &str) -> String {
    text.replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// Escape XML text content (quotes stay literal: `ETag` values are sent as `"..."` like the AWS
/// SDKs do).
pub(super) fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}
