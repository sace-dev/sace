# Blob Storage and Streaming Uploads

SACE's symbol graph lives in SQLite and is built for source code: small text files parsed into symbols. Binary files (images, fonts, `.wasm`, `.sqlite`, PDFs) and large assets do not belong in that database. Issue #177 adds a **content-addressed blob store** for them and replaces the old Base64-in-JSON browser upload (capped at 2 MiB per file in the browser, 5 MiB on the server) with **raw binary chunked streaming uploads**.

This page covers the two blob backends, the upload API, how blobs are tracked in a repository, and every configuration knob. For running an S3 backend locally, see [deploy/s3/README.md](../deploy/s3/README.md).

## Backends

One `BlobStore` interface, two implementations, chosen per server with `--blob-store`. Both store blobs by SHA-256 digest, so identical content is stored once and every read can be verified against its address.

### `LocalBlobStore` (default)

Zero daemons and zero configuration. Blobs are files under the server's data directory:

```text
<data-dir>/blobs/sha256/<ab>/<sha256>
```

`<ab>` is the first two hex characters of the digest, which keeps any one directory small. Back up the blob store together with the rest of `<data-dir>`.

Use it for single-server setups, laptops, and anywhere the data dir is already on durable storage.

### `S3BlobStore`

Stores blobs as objects in any S3-compatible service: RustFS or SeaweedFS self-hosted, AWS S3, or Cloudflare R2. It is implemented in pure Rust: AWS Signature Version 4 request signing plus the S3 Multipart Upload API (`CreateMultipartUpload`, `UploadPart`, `CompleteMultipartUpload`, `AbortMultipartUpload`). It adds **no new Rust dependencies** (no AWS SDK).

Large blobs are streamed to S3 as multipart uploads, so the server never buffers a whole file in memory. S3 requires every part except the last to be at least 5 MiB and allows at most 10,000 parts per object. A failed or cancelled upload is aborted so its parts do not linger; on AWS S3, also add a lifecycle rule that aborts incomplete multipart uploads as a safety net.

Use it when blobs should live off the server's disk, be shared by several servers, or sit in managed object storage.

## Tracking Blobs in a Repository: `.sace-blobs.json`

Every streamed file is first written to the blob store under its SHA-256 digest. When the upload completes, the server materializes the real bytes into the repository checkout (so builds, tests and `git` see ordinary files) and writes a manifest, `.sace-blobs.json`, at the checkout root. The manifest lists every **binary** file and every file of **2 MiB or more** (`BLOB_POINTER_MIN_BYTES`), for example a large `package-lock.json`:

```json
{
  "version": 1,
  "backend": "local",
  "entries": [
    {
      "path": "assets/logo.png",
      "sha256": "<64 lowercase hex>",
      "size_bytes": 48213,
      "is_binary": true,
      "content_type": "image/png"
    }
  ]
}
```

`bucket` is added for the `s3` backend. Small source files are not listed. The manifest is an ordinary versioned file, so:

- **History stays exact.** Changing an asset changes its digest in the manifest, so commits, diffs, and branches track binary files the same way they track code.
- **Storage is deduplicated.** The same bytes uploaded to many paths, branches, or repositories are stored once in the blob store.
- **Content is verifiable.** Every entry can be checked against its content address.

`.sace-blobs.json` at the repository root is reserved: an upload that tries to write it is rejected. Do not edit it by hand.

## Raw Binary Chunked Streaming Upload API

Uploads are sessions. Each file is sent as raw bytes (`application/octet-stream`) in sequential chunks, with no Base64 and no JSON wrapping; the server hashes every chunk as it arrives and stores completed files in the blob store. Like the rest of the REST API, every call needs a Bearer token. Handler errors use the usual envelope `{ "ok": false, "error": { "code", "message" } }`. Requests the HTTP framework rejects before a handler runs get a plain-text body instead: `400` for a malformed or unknown query parameter, `413` for a chunk over the limit, and `415` / `422` for a missing content type or an invalid / unknown JSON field.

| Method | Path | Role | Success | Purpose |
|---|---|---|---|---|
| `POST` | `/v1/repos/uploads` | `Admin` | `201` | Open a session for a new repository. |
| `PUT` | `/v1/repos/uploads/{upload_id}/files?path=&offset=&total=[&final=true][&sha256=]` | `Admin` | `200` | Append one chunk of one file. |
| `POST` | `/v1/repos/uploads/{upload_id}/complete` | `Admin` | `202` | Check every file is complete, then materialize and import in the background. |
| `DELETE` | `/v1/repos/uploads/{upload_id}` | `Admin` | `200` | Abort the session and delete its staged parts. |
| `GET` | `/v1/blobs/status` | `Read` | `200` | Report the active blob store (never credentials). |

Limits: 2 GiB per file, 10 GiB and 200,000 files per session. Sessions idle for an hour are purged when the next session opens. The dashboard's **Upload Local Folder** tab uses exactly this API and streams four files in parallel. `upload` and `uploads` are reserved and cannot be used as repository ids.

The legacy Base64-in-JSON endpoint `POST /v1/repos/upload` (single-shot and `upload_id` / `chunk_index` chunked bodies) has been **removed**; it now answers `404` / `405`. Clients must use the streaming session API above.

### `POST /v1/repos/uploads`

Request (unknown fields are rejected):

```json
{ "repo_id": "my-app", "auto_sync_interval_seconds": null, "init_git": true, "sync_deps": false }
```

- `repo_id` (required): a new repository id, at most 64 characters.
- `auto_sync_interval_seconds` (optional): `1`..`86400`.
- `init_git` (optional, default `true`): `git init` and commit the materialized checkout.
- `sync_deps` (optional, default `false`): after a successful import, run `install_packages` `sync` when a root manifest or lockfile was uploaded. Off by default because package managers run install scripts.

`201` response:

```json
{
  "ok": true, "upload_id": "<id>", "repo_id": "my-app",
  "chunk_size_bytes": 5242880, "max_chunk_bytes": 16777216,
  "max_file_bytes": 2147483648, "max_total_bytes": 10737418240, "max_files": 200000
}
```

### `PUT /v1/repos/uploads/{upload_id}/files`

The body is the chunk's raw bytes (at most `max_chunk_bytes`, 16 MiB; clients should use `chunk_size_bytes`, 5 MiB). Query parameters (unknown parameters are rejected):

- `path`: repo-relative path (URL-encoded), for example `assets%2Flogo.png`.
- `offset`: byte offset of this chunk; it must equal the bytes already received for `path` (`409` with `error.expected_offset` otherwise).
- `total`: the whole file's size, identical on every chunk.
- `final=true`: marks the file's last chunk. A 0-byte file is one empty chunk with `offset=0&total=0&final=true`.
- `sha256` (optional): hex SHA-256 of the whole file, verified when the file completes (`422` on mismatch).

The `200` response is `{ "ok": true, "upload_id", "file": { ... } }` with the file's progress.

### `POST /v1/repos/uploads/{upload_id}/complete`

The body is ignored (`{}` or empty). Every file must be complete (`409` otherwise). The `202` response is `{ "ok": true, "upload_id", "repo_id", "file_count", "total_bytes", "import_started": true, "sync_deps" }`. Poll `GET /v1/repos/{repo_id}/import-status` until `import.state` is `succeeded` or `failed`. `DELETE /v1/repos/uploads/{upload_id}` answers `{ "ok": true, "cancelled", "upload_id" }`; later calls for that session answer `404`.

### `GET /v1/blobs/status`

```json
{ "kind": "s3", "healthy": true, "endpoint": "http://127.0.0.1:9100", "bucket": "sace-blobs", "chunk_size_bytes": 5242880, "max_chunk_bytes": 16777216 }
```

`kind` is `local` or `s3`. `endpoint`, `bucket` and `detail` (a health message) appear only when set. `endpoint` is `--s3-public-endpoint` when set. Access and secret keys are never returned.

### `POST /v1/blobs/gc`

Garbage-collects unreferenced content-addressed blobs. Requires an `Admin` token granted on every repository (`*`): the store is shared by all repositories. Request (every field optional, unknown fields rejected; an empty body is allowed):

```json
{ "dry_run": false, "grace_secs": 86400 }
```

Response: `{ "ok": true, "gc": { "dry_run", "scanned", "live_references", "kept_live", "kept_young", "deleted", "bytes_freed", "deleted_sha256": [...] } }`. With `dry_run` nothing is deleted and `deleted` / `deleted_sha256` report what would be.

A blob is **live** while any durable reference names it: an entry of a `.sace-blobs.json` manifest in an uploaded checkout (`<data_dir>/checkouts/*`) or in any registered repository root, or a completed file record of a streaming upload session that has not been finalized, aborted or purged yet. A blob is deleted only when it is not live **and** its stored age (file mtime locally, `LastModified` on S3) is at least `grace_secs` (default one day).

Safety:

- **Uploads vs. sweeps.** Every window that creates a reference (blob `PUT` or dedup hit → `complete` record) or moves one (session records → checkout manifest during `complete`) holds a lease on the server's GC gate; a sweep takes the gate exclusively, waiting for running windows and holding off new ones until it finishes. A sweep therefore never deletes a blob that a concurrent upload just deduplicated against.
- **Fail closed.** An unreadable or corrupt manifest or session record aborts the run before anything is deleted (`500`).
- **Grace period.** Protects writers the gate cannot see (another server process sharing the bucket) between their `PUT` and their manifest write. It does not make deduplication across processes safe: a second server that deduplicates against an old blob while this server sweeps can lose it, so run GC on one server per bucket (or with no other writer active).
- Verified by `models/blob_gc.qnt` (`./models/check.sh blob_gc`: planted bugs `blob_gc_bug_ignores_leases` and `blob_gc_bug_no_grace` reach a dangling reference) and the unbounded Lean proof `proofs/SACE/BlobGC.lean` (`blob_gc_no_dangling_reference`, `blob_gc_sweeps_only_unreferenced`).

Only text files below 2 MiB are left out of `.sace-blobs.json`; their bytes live in the checkout after `complete`, so their blobs become unreferenced and are collected once older than the grace period.

## Dependency Hydration After Upload

Never upload `node_modules/`, `.venv/`, `vendor/`, or `target/`. Upload the manifests and lockfiles (`package.json` + `package-lock.json` / `pnpm-lock.yaml` / `yarn.lock`, `pyproject.toml` + `poetry.lock` / `uv.lock` / `requirements.txt`, `composer.json` + `composer.lock`, `Cargo.toml` + `Cargo.lock`) and let the server install the dependencies.

An upload can optionally run a **`deps sync`** after it completes (the same operation as `sace deps sync`, `install_packages`, and `POST /v1/repos/{repo}/deps`). It runs the package manager on the server to hydrate `node_modules/`, `.venv/`, or `vendor/` next to the repository. Those directories feed SACE's read-only, lockfile-keyed dependency index (`dep_index`), so right after the upload agents can:

- find library APIs with `search_symbols(include_deps: true)` (hits are tagged `source: dependency` and `read_only: true`), and
- read them with `read_dependency` (or `read_symbol` on a `dep:` id).

`sgp dep read <package>[::<symbol>]` reads the installed package directly and returns declarations
with package-relative source locations. It uses Node declaration exports, Cargo's locked registry
versions, Python virtual environments, Lake packages, Composer's installed package manifest, Go
modules or vendor metadata, SwiftPM checkouts, and Terraform's installed module manifest.
Use `--language` to resolve a package name shared by multiple ecosystems. For a Rust name pinned
at several versions, use `name@version`. The checkout must have the dependency installed and the
corresponding language adapter available for declaration extraction. Direct reads are bounded and
do not populate the dependency cache.

Dependency sources are indexed in a separate cache, never in the repository database or the blob store.

## Configuration Reference

Every flag has an environment twin. A flag wins over its variable, which wins over the default. `sace-server serve --help` is authoritative.

### `sace-server serve` flags

| Flag | Variable | Default | Meaning |
|---|---|---|---|
| `--blob-store local\|s3` | `SACE_BLOB_STORE` | `local` | Blob backend. It is checked at startup; an unreachable store stops `serve`. |
| `--blob-dir <dir>` | `SACE_BLOB_DIR` | `<data-dir>/blobs` | `local` only: where blobs live. |
| `--s3-endpoint <url>` | `SACE_S3_ENDPOINT` | (required for `s3`) | S3 API base URL, for example `http://127.0.0.1:9100` (RustFS from `deploy/s3`), `https://s3.us-east-1.amazonaws.com`, or `https://<ACCOUNT_ID>.r2.cloudflarestorage.com`. |
| `--s3-access-key <key>` | `SACE_S3_ACCESS_KEY` | (required for `s3`) | Access key ID used to sign requests. |
| `--s3-secret-key <secret>` | `SACE_S3_SECRET_KEY` | (required for `s3`) | Secret access key. Never logged or reported; prefer the variable so it stays out of `ps` output and shell history. |
| `--s3-bucket <name>` | `SACE_S3_BUCKET` | `sace-blobs` | Bucket that holds the blobs. |
| `--s3-region <region>` | `SACE_S3_REGION` | `us-east-1` | SigV4 signing region. Use the bucket's region on AWS and `auto` on Cloudflare R2. |
| `--s3-public-endpoint <url>` | `SACE_S3_PUBLIC_ENDPOINT` | (none) | Client-facing endpoint, when it differs from the one the server connects to: used in presigned URLs and reported as `endpoint` by `GET /v1/blobs/status`. |
| `--s3-prefix <prefix>` | `SACE_S3_PREFIX` | (none) | Key prefix inside the bucket, to share one bucket between servers. |
| `--s3-create-bucket` | `SACE_S3_CREATE_BUCKET=1\|true` | off | Create the bucket at startup if it does not exist. Convenient for local RustFS / SeaweedFS; leave it off for AWS S3 and R2 so the server's credentials need no bucket-creation rights. |

`--blob-store s3` without an endpoint, access key or secret key is refused at startup; the error names the missing flags, never a secret value.

### Environment variables

Besides the flag twins above, `sace-server` reads:

| Variable | Meaning |
|---|---|
| `SACE_S3_CA_PEM` | Path to the PEM CA bundle trusted for an `https://` S3 endpoint (for example a private CA). It replaces the default roots. Without it, `SSL_CERT_FILE` is used when set, then the OS trust store (read in process by `rustls-native-certs`: the macOS keychains with their per-certificate trust settings, so a root marked *Never Trust* stays untrusted; the Windows `ROOT` stores; the `ca-certificates` bundle elsewhere), then the first readable well-known system bundle; with none of them, `https://` endpoints fail to start. A set variable that holds no certificate is an error. Verification is never disabled. |

`serve` records its argv and environment in `<data-dir>/serve.json` (mode `0600`) so `sace-server upgrade` can restart it with the same blob-store settings. Like `SACE_WORKER_TOKEN`, a secret key passed by flag or variable is stored there; protect the data directory accordingly.

Read by `deploy/s3/docker-compose.yml` (RustFS) only:

| Variable | Default | Meaning |
|---|---|---|
| `SACE_S3_ACCESS_KEY` | `saceadmin` | RustFS root access key. Use the same value for `sace-server`. |
| `SACE_S3_SECRET_KEY` | `change-me-in-production` | RustFS root secret key. Change it before exposing the service. |
| `SACE_S3_PORT` | `9100` | Host port (on `127.0.0.1`) for the S3 API. |
| `SACE_S3_CONSOLE_PORT` | `9101` | Host port (on `127.0.0.1`) for the RustFS web console. |
| `SACE_S3_CORS_ORIGINS` | `http://127.0.0.1:8443,http://localhost:8443` | Origins allowed to call RustFS from a browser. |

## Operations

- **Check the backend:** `GET /v1/blobs/status` reports the active blob store and its health (`healthy`, `detail`).
- **Security:** keep self-hosted S3 on `127.0.0.1` or a private network (Tailscale or LAN), rotate the default RustFS credentials before it is reachable by others, and prefer passing credentials through the environment. See [deploy/s3/README.md](../deploy/s3/README.md#security).
