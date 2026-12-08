//! SQL helpers and zstd/JSON blob encoding for `sace-store-sqlite`.

use sace_engine::StoreError;
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::thread;

/// 4-byte magic prefix marking a zstd-compressed blob payload.
pub(crate) const ZSTD_MAGIC: &[u8; 4] = b"ZSTD";

pub(crate) const ZSTD_LEVEL: i32 = 1;

/// Upper bound on retained thread-local scratch buffer capacity after encoding a single large blob.
const MAX_RETAINED_SCRATCH: usize = 64 * 1024;

/// Hard cap on any decompressed blob payload (64 MiB). Defends against corrupt or crafted zstd
/// frames whose header declares a huge content size (e.g. 2^62 bytes) or unknown-size zip bombs.
pub(crate) const MAX_BLOB_BYTES: u64 = 64 * 1024 * 1024;

/// `snapshots.sym_hashes` / `ctr_hashes` are no longer written; the indexed `snapshot_*` tables are
/// the only source of truth. Non-empty values are only found in rows written by older builds.
pub(crate) const EMPTY_MANIFEST: &str = "{}";

/// `snapshot_ctr_deltas.container_hash` of a container DELETED by that delta (`delete_container`).
/// Never a real hash (those are 64 hex chars), so every resolver treats it as "absent from this
/// snapshot onward" while parent snapshots keep their container rows intact.
pub(crate) const CTR_TOMBSTONE: &str = "";

/// How far back `changed_containers_between` walks a delta chain looking for the base snapshot
/// before giving up (callers then diff full snapshots).
pub(crate) const MAX_CHANGED_DELTA_STEPS: usize = 256;

/// The long-lived ref (`sace_sgp::branches::MAIN_REF`) whose materialized HEAD index is never
/// handed to a diverging branch: when a branch takes its first delta commit while this ref still
/// sits on the shared parent snapshot, the branch gets an O(k) overlay over it instead (#77).
pub(crate) const PRIMARY_REF: &str = "main";

/// `head_overlay_masks.kind` of a container id an overlay hides from its base index (#77).
pub(crate) const MASK_CTR: i64 = 1;

/// Key (made unique by `fresh_index_key`) of the ONE overlay that keeps a GC-pinned parent
/// snapshot indexed when its ref advances past it (#284).
pub(crate) const PIN_OVERLAY_KEY: &str = "__pin";

/// Overlays with at most this many symbol rows are never materialized (#77).
pub(crate) const OVERLAY_MIN_MATERIALIZE_ROWS: i64 = 2_048;

/// A committing overlay holding more than `1 / OVERLAY_MATERIALIZE_DIVISOR` of its base's symbol
/// rows is materialized: its reads would otherwise pay for a large merge on every query (#77).
pub(crate) const OVERLAY_MATERIALIZE_DIVISOR: i64 = 4;

struct ThreadEncodeScratch {
    compressor: Option<zstd::bulk::Compressor<'static>>,
    json_buf: Vec<u8>,
    comp_buf: Vec<u8>,
}

impl ThreadEncodeScratch {
    const fn new() -> Self {
        Self {
            compressor: None,
            json_buf: Vec::new(),
            comp_buf: Vec::new(),
        }
    }
}

thread_local! {
    // Lazily-created per-thread contexts; creation failure (allocation) is surfaced as a
    // `StoreError::Backend` on first use instead of aborting the thread.
    static ZSTD_ENCODE: RefCell<ThreadEncodeScratch> =
        const { RefCell::new(ThreadEncodeScratch::new()) };
    static ZSTD_DECOMPRESSOR: RefCell<Option<zstd::bulk::Decompressor<'static>>> =
        const { RefCell::new(None) };
}

/// Upper bound on the trigrams combined with `AND` in one body-index query. Any subset of a pattern's
/// trigrams is a sound pre-filter (every hit is re-checked with `str::contains`); the cap keeps
/// very long patterns from expanding into thousands of posting-list intersections.
pub(crate) const MAX_QUERY_TRIGRAMS: usize = 24;

/// FTS5 query matching every body that contains all (up to [`MAX_QUERY_TRIGRAMS`]) distinct
/// 3-character windows of `pattern` (which must have >= 3 chars). Each trigram is a quoted
/// single-token string (`"` doubled), so no FTS5 syntax in `pattern` is ever interpreted.
pub(crate) fn trigram_and_query(pattern: &str) -> String {
    let chars: Vec<char> = pattern.chars().collect();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut terms: Vec<String> = Vec::new();
    for w in chars.windows(3) {
        let tri: String = w.iter().collect();
        if seen.insert(tri.clone()) {
            terms.push(format!("\"{}\"", tri.replace('"', "\"\"")));
            if terms.len() == MAX_QUERY_TRIGRAMS {
                break;
            }
        }
    }
    terms.join(" AND ")
}

/// `LIMIT` parameter for a caller-supplied `usize` (saturating: a limit above `i64::MAX` means
/// "no limit" in practice).
pub(crate) fn sql_limit(limit: usize) -> i64 {
    i64::try_from(limit).unwrap_or(i64::MAX)
}

pub(crate) fn codec_err(e: impl std::fmt::Display) -> StoreError {
    StoreError::SnapshotNotFound(format!("blob codec error: {e}"))
}

fn encode_blob_with_scratch<T: Serialize>(
    value: &T,
    compressor: &mut zstd::bulk::Compressor<'_>,
    json_buf: &mut Vec<u8>,
    comp_buf: &mut Vec<u8>,
) -> Result<Vec<u8>, StoreError> {
    json_buf.clear();
    serde_json::to_writer(&mut *json_buf, value).map_err(codec_err)?;
    // Valid JSON cannot begin with the unquoted token ZSTD.
    if json_buf.len() < 256 {
        return Ok(json_buf.clone());
    }
    let bound = zstd::zstd_safe::compress_bound(json_buf.len());
    if comp_buf.len() < bound {
        comp_buf.resize(bound, 0);
    }
    let written = compressor
        .compress_to_buffer(json_buf, comp_buf)
        .map_err(codec_err)?;
    let mut out = Vec::with_capacity(ZSTD_MAGIC.len() + written);
    out.extend_from_slice(ZSTD_MAGIC);
    out.extend_from_slice(&comp_buf[..written]);
    Ok(out)
}

/// Decoded JSON bytes counted toward a streaming visitor's in-flight payload limit.
/// Unknown-size frames use the per-blob codec ceiling so they are decoded alone.
pub(crate) fn decoded_blob_bytes(payload: &[u8]) -> usize {
    payload
        .strip_prefix(ZSTD_MAGIC)
        .map_or(payload.len(), |frame| {
            usize::try_from(
                zstd::zstd_safe::get_frame_content_size(frame)
                    .ok()
                    .flatten()
                    .map_or(MAX_BLOB_BYTES, |size| size.min(MAX_BLOB_BYTES)),
            )
            .unwrap_or(usize::MAX)
        })
}

/// Opaque payloads use an explicit storage encoding. Keep small, incompressible,
/// and oversized values as raw bytes.
pub(crate) fn compress_opaque(payload: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
    if payload.len() < 256 || u64::try_from(payload.len()).unwrap_or(u64::MAX) > MAX_BLOB_BYTES {
        return Ok(None);
    }
    ZSTD_ENCODE.with(|cell| {
        let mut scratch = cell.borrow_mut();
        if scratch.compressor.is_none() {
            scratch.compressor = Some(zstd::bulk::Compressor::new(ZSTD_LEVEL).map_err(codec_err)?);
        }
        let compressor = scratch
            .compressor
            .as_mut()
            .ok_or_else(|| codec_err("zstd compressor unavailable"))?;
        let encoded = compressor.compress(payload).map_err(codec_err)?;
        Ok((encoded.len() < payload.len()).then_some(encoded))
    })
}

/// Serialize to raw JSON for small values or a `ZSTD`-prefixed frame for larger values.
// @sace-calls encode_blob_with_scratch
pub(crate) fn encode_blob<T: Serialize>(value: &T) -> Result<Vec<u8>, StoreError> {
    ZSTD_ENCODE.with(|cell| {
        let mut scratch = cell.borrow_mut();
        if scratch.compressor.is_none() {
            scratch.compressor = Some(zstd::bulk::Compressor::new(ZSTD_LEVEL).map_err(codec_err)?);
        }
        let ThreadEncodeScratch {
            compressor,
            json_buf,
            comp_buf,
        } = &mut *scratch;
        let result = match compressor.as_mut() {
            Some(c) => encode_blob_with_scratch(value, c, json_buf, comp_buf),
            None => Err(codec_err("zstd compressor unavailable")),
        };
        if json_buf.capacity() > MAX_RETAINED_SCRATCH {
            json_buf.clear();
            json_buf.shrink_to(4096);
        }
        if comp_buf.capacity() > MAX_RETAINED_SCRATCH {
            comp_buf.clear();
            comp_buf.shrink_to(4096);
        }
        result
    })
}

/// Encode independent values in parallel while preserving input order.
// @sace-calls encode_blob_with_scratch
pub(crate) fn encode_blobs<T: Serialize + Sync>(values: &[&T]) -> Result<Vec<Vec<u8>>, StoreError> {
    if values.is_empty() {
        return Ok(Vec::new());
    }
    let encode_chunk = |chunk: &[&T]| -> Result<Vec<Vec<u8>>, StoreError> {
        let mut compressor = zstd::bulk::Compressor::new(ZSTD_LEVEL).map_err(codec_err)?;
        let mut json_buf = Vec::with_capacity(2048);
        let mut comp_buf = Vec::with_capacity(2048);
        let mut out = Vec::with_capacity(chunk.len());
        for value in chunk {
            out.push(encode_blob_with_scratch(
                *value,
                &mut compressor,
                &mut json_buf,
                &mut comp_buf,
            )?);
        }
        Ok(out)
    };
    let workers = thread::available_parallelism().map_or(1, std::num::NonZero::get);
    let chunk_size = values.len().div_ceil(workers).max(64);
    if values.len() <= chunk_size {
        return encode_chunk(values);
    }
    let mut chunks = values.chunks(chunk_size);
    let Some(first_chunk) = chunks.next() else {
        return Ok(Vec::new());
    };
    thread::scope(|scope| {
        let mut handles = Vec::new();
        let mut failure = None;
        for chunk in chunks {
            match thread::Builder::new().spawn_scoped(scope, move || encode_chunk(chunk)) {
                Ok(handle) => handles.push(handle),
                Err(error) => {
                    failure = Some(StoreError::Backend(error.to_string()));
                    break;
                }
            }
        }
        let mut encoded = Vec::with_capacity(values.len());
        match encode_chunk(first_chunk) {
            Ok(mut chunk) => encoded.append(&mut chunk),
            Err(error) => failure = Some(error),
        }
        for handle in handles {
            match handle.join() {
                Ok(Ok(mut chunk)) => encoded.append(&mut chunk),
                Ok(Err(error)) => {
                    if failure.is_none() {
                        failure = Some(error);
                    }
                }
                Err(_) => {
                    if failure.is_none() {
                        failure = Some(StoreError::Backend("blob encoding worker panicked".into()));
                    }
                }
            }
        }
        failure.map_or(Ok(encoded), Err)
    })
}

/// Decode a blob payload: `ZSTD`-prefixed zstd frame, or a legacy raw JSON row.
pub(crate) fn decode_blob<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, StoreError> {
    let Some(frame) = bytes.strip_prefix(ZSTD_MAGIC.as_slice()) else {
        return serde_json::from_slice(bytes).map_err(codec_err);
    };
    serde_json::from_slice(&decompress_opaque(frame)?).map_err(codec_err)
}

pub(crate) fn decompress_opaque(frame: &[u8]) -> Result<Vec<u8>, StoreError> {
    match zstd::zstd_safe::get_frame_content_size(frame) {
        Ok(Some(size)) if size > MAX_BLOB_BYTES => Err(codec_err(format!(
            "zstd frame declares {size} bytes, exceeding {MAX_BLOB_BYTES}-byte limit"
        ))),
        Ok(Some(size)) => {
            let capacity = usize::try_from(size).map_err(codec_err)?;
            ZSTD_DECOMPRESSOR.with(|cell| {
                let mut slot = cell.borrow_mut();
                if slot.is_none() {
                    *slot = Some(zstd::bulk::Decompressor::new().map_err(codec_err)?);
                }
                match slot.as_mut() {
                    Some(d) => d.decompress(frame, capacity).map_err(codec_err),
                    None => Err(codec_err("zstd decompressor unavailable")),
                }
            })
        }
        _ => {
            let decoder = zstd::stream::read::Decoder::new(frame).map_err(codec_err)?;
            let mut out = Vec::new();
            decoder
                .take(MAX_BLOB_BYTES + 1)
                .read_to_end(&mut out)
                .map_err(codec_err)?;
            if u64::try_from(out.len()).unwrap_or(u64::MAX) > MAX_BLOB_BYTES {
                return Err(codec_err(format!(
                    "streaming zstd blob exceeded {MAX_BLOB_BYTES}-byte limit"
                )));
            }
            Ok(out)
        }
    }
}

/// Merge a legacy JSON manifest (`{"id": "hash", ...}`) into `out`. `"{}"` is the common case.
pub(crate) fn merge_legacy_manifest(
    json: &str,
    out: &mut BTreeMap<String, String>,
) -> Result<(), StoreError> {
    if json == EMPTY_MANIFEST {
        return Ok(());
    }
    let m: BTreeMap<String, String> = serde_json::from_str(json).map_err(codec_err)?;
    out.extend(m);
    Ok(())
}
