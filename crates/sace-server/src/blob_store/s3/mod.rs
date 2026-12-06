//! S3-compatible content-addressed blob store (`RustFS`, `SeaweedFS`, Garage, `VersityGW`, AWS S3,
//! Cloudflare R2) over path-style URLs `<endpoint>/<bucket>/<key>`.
//!
//! The client is hyper's low-level HTTP/1.1 connection API over a small bounded keep-alive pool
//! ([`ConnectionPool`]): a connection goes back to the pool only once its response body has been
//! read to the end, so sequential requests reuse one TCP (+ TLS) session instead of paying a
//! handshake each. Plain `http://` serves local Docker object stores, `tokio-rustls` + `ring`
//! serves `https://`. Transient failures (connection errors, `429`, `5xx`, and S3 `InternalError`
//! / `SlowDown` bodies) are retried with bounded exponential backoff, except the one request that
//! is not idempotent (`CreateMultipartUpload`). Every request is `SigV4`-signed with the real
//! SHA-256 of its body, so the server verifies payload integrity. Files of at least
//! [`DEFAULT_STREAM_CHUNK_BYTES`] go up as S3 multipart uploads that stream one part at a time;
//! downloads stream to a temp file beside the destination while hashing, and only a verified blob
//! is atomically renamed into place. Error responses are decoded from S3's structured
//! `<Error><Code>..</Code><Message>..</Message></Error>` document.

mod response;
mod tls;
mod transfer;
mod transport;

pub use tls::CA_BUNDLE_ENV;

use super::sigv4::ParsedEndpoint;
use super::{
    BlobError, BlobMeta, BlobStoreStatus, DEFAULT_STREAM_CHUNK_BYTES, MAX_STREAM_CHUNK_BYTES,
    S3Config, StoredBlob, object_key, sigv4,
};
use bytes::Bytes;
use http::header::{CONTENT_LENGTH, ETAG};
use http::{Method, StatusCode};
use response::{
    LIST_BODY_LIMIT, S3ErrorBody, XML_BODY_LIMIT, blob_key_prefix, discard, expect_success,
    into_s3_error, parse_iso8601_utc, read_body, s3_error, xml_elements, xml_escape, xml_tag,
};
use std::path::Path;
use std::sync::Arc;
use tls::tls_client_config;
use tokio::io::AsyncReadExt;
use transfer::{FileDigest, digest_parts, io_error, stream_to_file, temp_path_beside};
use transport::{ConnectionPool, RetryPolicy, now_unix_secs};

/// Standard AWS S3 `SigV4` blob store (`RustFS`, `SeaweedFS`, Garage, `VersityGW`, AWS S3, Cloudflare R2).
#[derive(Debug, Clone)]
pub struct S3BlobStore {
    /// Shared so the store stays small and cheap to clone inside `AnyBlobStore`.
    config: Arc<S3Config>,
    endpoint: ParsedEndpoint,
    /// rustls client configuration, present only for `https://` endpoints.
    tls: Option<Arc<rustls::ClientConfig>>,
    /// Idle keep-alive connections, shared by every clone of this store.
    pool: Arc<ConnectionPool>,
    retry: RetryPolicy,
}

impl S3BlobStore {
    pub fn new(config: S3Config) -> Result<Self, BlobError> {
        if config.endpoint.trim().is_empty() || config.bucket.trim().is_empty() {
            return Err(BlobError::Config(
                "S3 endpoint and bucket are required".into(),
            ));
        }
        validate_bucket(&config.bucket)?;
        let endpoint = ParsedEndpoint::parse(&config.endpoint)?;
        if let Some(public) = config
            .public_endpoint
            .as_deref()
            .filter(|public| !public.trim().is_empty())
        {
            ParsedEndpoint::parse(public)?;
        }
        let tls = if endpoint.https {
            Some(tls_client_config()?)
        } else {
            None
        };
        Ok(Self {
            config: Arc::new(config),
            endpoint,
            tls,
            pool: Arc::new(ConnectionPool::default()),
            retry: RetryPolicy::DEFAULT,
        })
    }

    pub fn bucket(&self) -> &str {
        &self.config.bucket
    }

    /// Endpoint handed to clients (presigned URLs, status): the public endpoint when configured.
    pub fn public_or_endpoint(&self) -> &str {
        self.config
            .public_endpoint
            .as_deref()
            .map(str::trim)
            .filter(|public| !public.is_empty())
            .unwrap_or(&self.config.endpoint)
    }

    /// `HEAD /<bucket>`; a missing bucket is created (`PUT /<bucket>`) when `create_bucket` is set.
    pub async fn ensure_ready(&self) -> Result<(), BlobError> {
        let status = self.head_bucket().await?;
        if status.is_success() {
            return Ok(());
        }
        if status != StatusCode::NOT_FOUND {
            return Err(BlobError::S3 {
                status: status.as_u16(),
                message: format!("HeadBucket {}: unexpected status", self.config.bucket),
            });
        }
        if !self.config.create_bucket {
            return Err(BlobError::Config(format!(
                "S3 bucket `{}` does not exist and bucket creation is disabled",
                self.config.bucket
            )));
        }
        let (body, content_type) = match self.create_bucket_body() {
            Some(xml) => (Bytes::from(xml), Some("application/xml")),
            None => (Bytes::new(), None),
        };
        let response = self
            .send(
                &Method::PUT,
                &self.bucket_path(),
                &[],
                body,
                None,
                content_type,
            )
            .await?;
        let status = response.status();
        // 409 = BucketAlreadyOwnedByYou (or a creation race); the re-check below proves access.
        if !status.is_success() && status != StatusCode::CONFLICT {
            return Err(into_s3_error(response, "CreateBucket").await);
        }
        discard(response).await;
        let status = self.head_bucket().await?;
        if status.is_success() {
            Ok(())
        } else {
            Err(BlobError::S3 {
                status: status.as_u16(),
                message: format!(
                    "bucket {} is not accessible after CreateBucket",
                    self.config.bucket
                ),
            })
        }
    }

    /// Store `bytes` under their SHA-256 (skipped when an equal-sized object already exists).
    pub async fn put_bytes(&self, bytes: &[u8]) -> Result<BlobMeta, BlobError> {
        let sha256 = sigv4::sha256_hex(bytes);
        let size_bytes = u64::try_from(bytes.len())
            .map_err(|_| BlobError::Io("blob length does not fit in u64".into()))?;
        if let Some(existing) = self.head(&sha256).await?
            && existing.size_bytes == size_bytes
        {
            return Ok(existing);
        }
        let key = object_key(&self.config.prefix, &sha256)?;
        self.put_object(&key, Bytes::copy_from_slice(bytes), &sha256)
            .await?;
        Ok(BlobMeta { sha256, size_bytes })
    }

    /// Upload the file at `src` under its SHA-256, deduplicated via `HEAD`. All hashing happens
    /// in ONE pass over the file:
    ///
    /// - below [`DEFAULT_STREAM_CHUNK_BYTES`] the file is read once into memory, hashed once, and
    ///   that hash doubles as the `SigV4` payload hash of the single `PUT`;
    /// - larger files need the content address before the upload starts (dedup and the object
    ///   key), so a first pass computes the whole-file SHA-256 together with the SHA-256 of every
    ///   multipart part. The second pass only reads and sends: each part is signed with its
    ///   first-pass digest, so the object store itself rejects a part whose bytes changed in
    ///   between (`XAmzContentSHA256Mismatch`) and no byte is hashed twice. Any failure after
    ///   initiation aborts the multipart upload.
    pub async fn put_file_from_path(&self, src: &Path) -> Result<BlobMeta, BlobError> {
        let threshold = u64::try_from(DEFAULT_STREAM_CHUNK_BYTES).unwrap_or(u64::MAX);
        let mut file = tokio::fs::File::open(src)
            .await
            .map_err(|e| io_error("opening", src, &e))?;
        let mut small = Vec::new();
        (&mut file)
            .take(threshold)
            .read_to_end(&mut small)
            .await
            .map_err(|e| io_error("reading", src, &e))?;
        let read = u64::try_from(small.len()).unwrap_or(u64::MAX);
        if read < threshold {
            let sha256 = sigv4::sha256_hex(&small);
            if let Some(existing) = self.head(&sha256).await?
                && existing.size_bytes == read
            {
                return Ok(existing);
            }
            let key = object_key(&self.config.prefix, &sha256)?;
            self.put_object(&key, Bytes::from(small), &sha256).await?;
            return Ok(BlobMeta {
                sha256,
                size_bytes: read,
            });
        }
        drop(small);
        drop(file);
        let digest = digest_parts(src).await?;
        if let Some(existing) = self.head(&digest.sha256).await?
            && existing.size_bytes == digest.size_bytes
        {
            return Ok(existing);
        }
        let key = object_key(&self.config.prefix, &digest.sha256)?;
        self.multipart_upload(&key, src, &digest).await?;
        Ok(BlobMeta {
            sha256: digest.sha256,
            size_bytes: digest.size_bytes,
        })
    }

    /// Stream `GET /<bucket>/<key>` into a temp file beside `dest`, verify the SHA-256, then
    /// atomically rename it to `dest`. Returns the number of bytes written.
    pub async fn materialize_to_path(&self, sha256: &str, dest: &Path) -> Result<u64, BlobError> {
        let key = object_key(&self.config.prefix, sha256)?;
        let response = self
            .send(
                &Method::GET,
                &self.object_path(&key),
                &[],
                Bytes::new(),
                None,
                None,
            )
            .await?;
        if response.status() == StatusCode::NOT_FOUND {
            discard(response).await;
            return Err(BlobError::NotFound(sha256.to_string()));
        }
        let response = expect_success(response, "GetObject").await?;
        if let Some(parent) = dest
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| io_error("creating", parent, &e))?;
        }
        let temp = temp_path_beside(dest);
        let result = async {
            let written = stream_to_file(response.into_body(), &temp, sha256).await?;
            tokio::fs::rename(&temp, dest)
                .await
                .map_err(|e| io_error("renaming into", dest, &e))?;
            Ok(written)
        }
        .await;
        if result.is_err() {
            // Best effort: never leave a partial or corrupt temp file behind.
            let _removed = tokio::fs::remove_file(&temp).await;
        }
        result
    }

    /// `HEAD /<bucket>/<key>`: `Some` with the stored size, `None` when absent.
    pub async fn head(&self, sha256: &str) -> Result<Option<BlobMeta>, BlobError> {
        let key = object_key(&self.config.prefix, sha256)?;
        let response = self
            .send(
                &Method::HEAD,
                &self.object_path(&key),
                &[],
                Bytes::new(),
                None,
                None,
            )
            .await?;
        let status = response.status();
        if status == StatusCode::NOT_FOUND {
            discard(response).await;
            return Ok(None);
        }
        if !status.is_success() {
            return Err(into_s3_error(response, "HeadObject").await);
        }
        let size_bytes = response
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<u64>().ok())
            .ok_or_else(|| BlobError::S3 {
                status: status.as_u16(),
                message: format!("HeadObject {key}: missing or invalid Content-Length"),
            })?;
        Ok(Some(BlobMeta {
            sha256: sha256.to_string(),
            size_bytes,
        }))
    }

    /// `DELETE /<bucket>/<key>` (idempotent: a missing object is not an error).
    pub async fn delete(&self, sha256: &str) -> Result<(), BlobError> {
        let key = object_key(&self.config.prefix, sha256)?;
        let response = self
            .send(
                &Method::DELETE,
                &self.object_path(&key),
                &[],
                Bytes::new(),
                None,
                None,
            )
            .await?;
        let status = response.status();
        if status.is_success() || status == StatusCode::NOT_FOUND {
            discard(response).await;
            Ok(())
        } else {
            Err(into_s3_error(response, "DeleteObject").await)
        }
    }

    /// Presigned `PUT` URL for an arbitrary object `key` in the bucket, on the public endpoint.
    pub fn presign_put(&self, key: &str, expires_secs: u64) -> Result<String, BlobError> {
        validate_object_key(key)?;
        self.presign("PUT", key, expires_secs)
    }

    /// Presigned `GET` URL for the content-addressed blob `sha256`, on the public endpoint.
    pub fn presign_get(&self, sha256: &str, expires_secs: u64) -> Result<String, BlobError> {
        let key = object_key(&self.config.prefix, sha256)?;
        self.presign("GET", &key, expires_secs)
    }

    /// Health summary from `HEAD /<bucket>`; never includes credentials.
    pub async fn status(&self) -> BlobStoreStatus {
        let (healthy, detail) = match self.head_bucket().await {
            Ok(status) if status.is_success() => (true, None),
            Ok(status) => (
                false,
                Some(format!(
                    "HeadBucket {} returned HTTP {}",
                    self.config.bucket,
                    status.as_u16()
                )),
            ),
            Err(err) => (false, Some(err.to_string())),
        };
        BlobStoreStatus {
            kind: "s3".to_string(),
            healthy,
            endpoint: Some(self.public_or_endpoint().to_string()),
            bucket: Some(self.config.bucket.clone()),
            chunk_size_bytes: DEFAULT_STREAM_CHUNK_BYTES,
            max_chunk_bytes: MAX_STREAM_CHUNK_BYTES,
            detail,
        }
    }

    fn bucket_path(&self) -> String {
        format!("/{}", self.config.bucket)
    }

    /// Request path of `key` relative to the endpoint base path.
    fn object_path(&self, key: &str) -> String {
        format!("/{}/{key}", self.config.bucket)
    }

    /// `CreateBucketConfiguration` body; AWS rejects one for `us-east-1`, R2 uses region `auto`.
    fn create_bucket_body(&self) -> Option<String> {
        let region = self.config.region.trim();
        if region.is_empty() || region == "us-east-1" || region == "auto" {
            return None;
        }
        Some(format!(
            "<CreateBucketConfiguration xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
             <LocationConstraint>{}</LocationConstraint></CreateBucketConfiguration>",
            xml_escape(region)
        ))
    }

    fn presign(&self, method: &str, key: &str, expires_secs: u64) -> Result<String, BlobError> {
        sigv4::presign_url(
            method,
            self.public_or_endpoint(),
            &self.object_path(key),
            &[],
            &self.config.access_key,
            &self.config.secret_key,
            &self.config.region,
            now_unix_secs(),
            expires_secs,
        )
    }

    async fn head_bucket(&self) -> Result<StatusCode, BlobError> {
        let response = self
            .send(
                &Method::HEAD,
                &self.bucket_path(),
                &[],
                Bytes::new(),
                None,
                None,
            )
            .await?;
        Ok(response.status())
    }

    async fn put_object(&self, key: &str, body: Bytes, sha256: &str) -> Result<(), BlobError> {
        let response = self
            .send(
                &Method::PUT,
                &self.object_path(key),
                &[],
                body,
                Some(sha256),
                Some("application/octet-stream"),
            )
            .await?;
        discard(expect_success(response, "PutObject").await?).await;
        Ok(())
    }

    /// Full S3 multipart upload of `src`; any failure after initiation aborts the upload.
    async fn multipart_upload(
        &self,
        key: &str,
        src: &Path,
        digest: &FileDigest,
    ) -> Result<(), BlobError> {
        let upload_id = self.initiate_multipart(key).await?;
        let result = self
            .upload_parts_and_complete(key, &upload_id, src, digest)
            .await;
        if result.is_err() {
            self.abort_multipart(key, &upload_id).await;
        }
        result
    }

    async fn initiate_multipart(&self, key: &str) -> Result<String, BlobError> {
        let query = [("uploads".to_string(), String::new())];
        let response = self
            .send(
                &Method::POST,
                &self.object_path(key),
                &query,
                Bytes::new(),
                None,
                Some("application/octet-stream"),
            )
            .await?;
        let response = expect_success(response, "CreateMultipartUpload").await?;
        let status = response.status();
        let body = read_body(response, XML_BODY_LIMIT).await?;
        xml_tag(&String::from_utf8_lossy(&body), "UploadId")
            .filter(|upload_id| !upload_id.is_empty())
            .ok_or_else(|| BlobError::S3 {
                status: status.as_u16(),
                message: "CreateMultipartUpload: response has no <UploadId>".into(),
            })
    }

    /// Stream `src` as parts (one part buffer in memory at a time), each signed with the part
    /// digest from [`digest_parts`], then complete the upload. A file that changed length since
    /// the digest pass is refused here; one that changed content is refused by the object store.
    async fn upload_parts_and_complete(
        &self,
        key: &str,
        upload_id: &str,
        src: &Path,
        digest: &FileDigest,
    ) -> Result<(), BlobError> {
        let changed = || {
            BlobError::Io(format!(
                "{} changed while it was being uploaded",
                src.display()
            ))
        };
        let part_capacity = usize::try_from(digest.part_size)
            .map_err(|_| BlobError::Io("multipart part size does not fit in memory".into()))?;
        let mut file = tokio::fs::File::open(src)
            .await
            .map_err(|e| io_error("opening", src, &e))?;
        let mut completed: Vec<(u32, String)> = Vec::with_capacity(digest.parts.len());
        for (index, part_sha256) in digest.parts.iter().enumerate() {
            let part_number = u32::try_from(index + 1).map_err(|_| changed())?;
            let mut buffer = Vec::with_capacity(part_capacity);
            (&mut file)
                .take(digest.part_size)
                .read_to_end(&mut buffer)
                .await
                .map_err(|e| io_error("reading", src, &e))?;
            let expected = digest.part_len(index);
            if u64::try_from(buffer.len()).ok() != Some(expected) {
                return Err(changed());
            }
            let etag = self
                .upload_part(
                    key,
                    upload_id,
                    part_number,
                    Bytes::from(buffer),
                    part_sha256,
                )
                .await?;
            completed.push((part_number, etag));
        }
        let mut trailing = [0u8; 1];
        if file
            .read(&mut trailing)
            .await
            .map_err(|e| io_error("reading", src, &e))?
            != 0
        {
            return Err(changed());
        }
        self.complete_multipart(key, upload_id, &completed, digest)
            .await
    }

    async fn upload_part(
        &self,
        key: &str,
        upload_id: &str,
        part_number: u32,
        body: Bytes,
        part_sha256: &str,
    ) -> Result<String, BlobError> {
        let query = [
            ("partNumber".to_string(), part_number.to_string()),
            ("uploadId".to_string(), upload_id.to_string()),
        ];
        let response = self
            .send(
                &Method::PUT,
                &self.object_path(key),
                &query,
                body,
                Some(part_sha256),
                None,
            )
            .await?;
        let response = expect_success(response, "UploadPart").await?;
        let etag = response
            .headers()
            .get(ETAG)
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|etag| !etag.is_empty())
            .map(str::to_string);
        let status = response.status();
        discard(response).await;
        etag.ok_or_else(|| BlobError::S3 {
            status: status.as_u16(),
            message: format!("UploadPart {part_number}: response has no ETag"),
        })
    }

    /// `CompleteMultipartUpload`. S3 can answer `200 OK` and still report a failure in an
    /// `<Error>` document; `InternalError` / `SlowDown` there are retried like a `5xx`. A retry
    /// whose predecessor actually completed sees `NoSuchUpload`: the object then already exists
    /// at its content address, which `HEAD` confirms.
    async fn complete_multipart(
        &self,
        key: &str,
        upload_id: &str,
        parts: &[(u32, String)],
        digest: &FileDigest,
    ) -> Result<(), BlobError> {
        let mut xml = String::from(
            "<CompleteMultipartUpload xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">",
        );
        for (part_number, etag) in parts {
            xml.push_str("<Part><PartNumber>");
            xml.push_str(&part_number.to_string());
            xml.push_str("</PartNumber><ETag>");
            xml.push_str(&xml_escape(etag));
            xml.push_str("</ETag></Part>");
        }
        xml.push_str("</CompleteMultipartUpload>");
        let body = Bytes::from(xml);
        let query = [("uploadId".to_string(), upload_id.to_string())];
        let mut attempt: u32 = 0;
        loop {
            let response = self
                .send(
                    &Method::POST,
                    &self.object_path(key),
                    &query,
                    body.clone(),
                    None,
                    Some("application/xml"),
                )
                .await?;
            let status = response.status();
            let reply = read_body(response, XML_BODY_LIMIT).await?;
            let error = S3ErrorBody::parse(&reply);
            if status.is_success() {
                match error {
                    None => return Ok(()),
                    Some(error) if error.is_retryable() && attempt + 1 < self.retry.attempts => {
                        tokio::time::sleep(self.retry.delay(attempt)).await;
                        attempt += 1;
                        continue;
                    }
                    Some(_) => return Err(s3_error(status, &reply, "CompleteMultipartUpload")),
                }
            }
            if error.is_some_and(|error| error.code == "NoSuchUpload")
                && self
                    .head(&digest.sha256)
                    .await?
                    .is_some_and(|meta| meta.size_bytes == digest.size_bytes)
            {
                return Ok(());
            }
            return Err(s3_error(status, &reply, "CompleteMultipartUpload"));
        }
    }

    /// Best-effort `AbortMultipartUpload`: the caller reports the original error; a failed abort
    /// leaves an orphaned upload for the bucket's lifecycle rules to reap.
    async fn abort_multipart(&self, key: &str, upload_id: &str) {
        let query = [("uploadId".to_string(), upload_id.to_string())];
        if let Ok(response) = self
            .send(
                &Method::DELETE,
                &self.object_path(key),
                &query,
                Bytes::new(),
                None,
                None,
            )
            .await
        {
            discard(response).await;
        }
    }

    /// Every canonical content-addressed blob under `[<prefix>/]blobs/sha256/`, via paginated
    /// `ListObjectsV2`, sorted by hash. Keys that are not canonical object keys are skipped.
    pub async fn list_blobs(&self) -> Result<Vec<StoredBlob>, BlobError> {
        let prefix = blob_key_prefix(&self.config.prefix);
        let mut token: Option<String> = None;
        let mut blobs = Vec::new();
        loop {
            let mut query = vec![
                ("list-type".to_string(), "2".to_string()),
                ("prefix".to_string(), prefix.clone()),
            ];
            if let Some(token) = &token {
                query.push(("continuation-token".to_string(), token.clone()));
            }
            let response = self
                .send(
                    &Method::GET,
                    &self.bucket_path(),
                    &query,
                    Bytes::new(),
                    None,
                    None,
                )
                .await?;
            let response = expect_success(response, "ListObjectsV2").await?;
            let status = response.status();
            let body = read_body(response, LIST_BODY_LIMIT).await?;
            if S3ErrorBody::parse(&body).is_some() {
                return Err(s3_error(status, &body, "ListObjectsV2"));
            }
            let text = String::from_utf8_lossy(&body);
            for contents in xml_elements(&text, "Contents") {
                if let Some(blob) = self.listed_blob(contents) {
                    blobs.push(blob);
                }
            }
            if xml_tag(&text, "IsTruncated").as_deref() != Some("true") {
                break;
            }
            let next = xml_tag(&text, "NextContinuationToken")
                .filter(|next| !next.is_empty())
                .ok_or_else(|| BlobError::S3 {
                    status: status.as_u16(),
                    message: "ListObjectsV2: truncated page without <NextContinuationToken>".into(),
                })?;
            if token.as_deref() == Some(next.as_str()) {
                return Err(BlobError::S3 {
                    status: status.as_u16(),
                    message: "ListObjectsV2: continuation token did not advance".into(),
                });
            }
            token = Some(next);
        }
        blobs.sort_by(|a, b| a.sha256.cmp(&b.sha256));
        blobs.dedup_by(|a, b| a.sha256 == b.sha256);
        Ok(blobs)
    }

    /// One `<Contents>` entry as a [`StoredBlob`], when its key is a canonical blob key.
    fn listed_blob(&self, contents: &str) -> Option<StoredBlob> {
        let key = xml_tag(contents, "Key")?;
        let sha256 = key.rsplit('/').next()?;
        if object_key(&self.config.prefix, sha256).ok()? != key {
            return None;
        }
        Some(StoredBlob {
            sha256: sha256.to_string(),
            size_bytes: xml_tag(contents, "Size")?.parse().ok()?,
            modified_unix_secs: xml_tag(contents, "LastModified")
                .and_then(|text| parse_iso8601_utc(&text))
                .unwrap_or(0),
        })
    }
}

/// Bucket names: non-empty, at most 255 bytes of `[A-Za-z0-9._-]` (path-style safe).
fn validate_bucket(bucket: &str) -> Result<(), BlobError> {
    let valid = !bucket.is_empty()
        && bucket.len() <= 255
        && bucket
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'));
    if valid {
        Ok(())
    } else {
        Err(BlobError::Config(format!(
            "invalid S3 bucket name `{bucket}`"
        )))
    }
}

/// Object keys: 1..=1024 bytes, relative, no empty / `.` / `..` segments, no control characters.
fn validate_object_key(key: &str) -> Result<(), BlobError> {
    let invalid = key.is_empty()
        || key.len() > 1024
        || key
            .split('/')
            .any(|segment| segment.is_empty() || segment == "." || segment == "..")
        || key.chars().any(char::is_control);
    if invalid {
        Err(BlobError::InvalidKey(key.chars().take(80).collect()))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests;
