//! Streaming, atomic, bounded zstd-compressed NDJSON export/import for the test-cache sidecar.

use super::{
    CachedTestResult, CompressedTails, InsertMode, MAX_TEST_CACHE_ENTRIES, TestCacheSidecar,
    evict_in_tx, insert_entry_in_tx,
};
use crate::backend;
use crate::codec::{ZSTD_LEVEL, decode_blob};
use crate::durable_tx::from_sql_int;
use rusqlite::TransactionBehavior;
use sace_engine::{StoreError, TestCacheConfig, TestCacheExportEntry, check_cacheable_test_result};
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const BUNDLE_VERSION: u32 = 1;
const ZSTD_FRAME_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];
const MIN_IMPORT_UNCOMPRESSED_BYTES: u64 = 64 * 1024 * 1024;
const MAX_IMPORT_UNCOMPRESSED_BYTES_CAP: u64 = 512 * 1024 * 1024;
const MAX_IMPORT_LINE_BYTES: usize = 16 * 1024 * 1024;

static EXPORT_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct BundleHeader {
    pub(super) version: u32,
}

fn import_uncompressed_limit(cfg: TestCacheConfig) -> u64 {
    cfg.max_bytes.saturating_mul(4).clamp(
        MIN_IMPORT_UNCOMPRESSED_BYTES,
        MAX_IMPORT_UNCOMPRESSED_BYTES_CAP,
    )
}

fn unique_temp_path(out_path: &Path) -> PathBuf {
    let seq = EXPORT_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut name = out_path.as_os_str().to_os_string();
    name.push(format!(".tmp.{}.{seq}", std::process::id()));
    PathBuf::from(name)
}

fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_line_bytes: usize,
) -> Result<usize, StoreError> {
    buf.clear();
    let mut total = 0usize;
    loop {
        let chunk = reader.fill_buf().map_err(backend)?;
        if chunk.is_empty() {
            return Ok(total);
        }
        if let Some(pos) = chunk.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if total.saturating_add(take) > max_line_bytes {
                return Err(StoreError::Backend(format!(
                    "test-cache bundle line exceeds {max_line_bytes}-byte limit"
                )));
            }
            buf.extend_from_slice(&chunk[..take]);
            reader.consume(take);
            total += take;
            return Ok(total);
        }
        let len = chunk.len();
        if total.saturating_add(len) > max_line_bytes {
            return Err(StoreError::Backend(format!(
                "test-cache bundle line exceeds {max_line_bytes}-byte limit"
            )));
        }
        buf.extend_from_slice(chunk);
        reader.consume(len);
        total += len;
    }
}

// @sace-calls unique_temp_path
// @sace-calls write_streaming_bundle
pub(super) fn export_to_file(
    sidecar: &TestCacheSidecar,
    out_path: &Path,
) -> Result<(usize, u64), StoreError> {
    if let Some(parent) = out_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(backend)?;
    }
    let tmp = unique_temp_path(out_path);
    let result = write_streaming_bundle(sidecar, &tmp, out_path);
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

fn write_streaming_bundle(
    sidecar: &TestCacheSidecar,
    tmp_path: &Path,
    out_path: &Path,
) -> Result<(usize, u64), StoreError> {
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(tmp_path)
        .map_err(backend)?;
    let mut encoder = zstd::stream::write::Encoder::new(file, ZSTD_LEVEL).map_err(backend)?;
    serde_json::to_writer(
        &mut encoder,
        &BundleHeader {
            version: BUNDLE_VERSION,
        },
    )
    .map_err(backend)?;
    encoder.write_all(b"\n").map_err(backend)?;

    let mut count = 0usize;
    if let Some(conn) = sidecar.conn.as_ref() {
        let mut stmt = conn
            .prepare(
                "SELECT cache_key, exit_code, tails_blob, duration_ms, created_at, last_used_at \
                 FROM test_result_cache WHERE exit_code = 0 \
                 ORDER BY last_used_at ASC, created_at ASC, cache_key ASC",
            )
            .map_err(backend)?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i32>(1)?,
                    row.get::<_, Vec<u8>>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, i64>(5)?,
                ))
            })
            .map_err(backend)?;
        for row in rows {
            let (cache_key, exit_code, tails_blob, duration_ms, created_at, last_used_at) =
                row.map_err(backend)?;
            let Ok(tails) = decode_blob::<CompressedTails>(&tails_blob) else {
                continue;
            };
            let export_entry = TestCacheExportEntry {
                cache_key,
                entry: CachedTestResult {
                    exit_code,
                    stdout_tail: tails.stdout_tail,
                    stderr_tail: tails.stderr_tail,
                    duration_ms: from_sql_int(duration_ms)?,
                    created_at: from_sql_int(created_at)?,
                    last_used_at: from_sql_int(last_used_at)?,
                },
            };
            serde_json::to_writer(&mut encoder, &export_entry).map_err(backend)?;
            encoder.write_all(b"\n").map_err(backend)?;
            count += 1;
        }
    }

    let file = encoder.finish().map_err(backend)?;
    file.sync_all().map_err(backend)?;
    let bundle_bytes = file.metadata().map_err(backend)?.len();
    drop(file);
    std::fs::rename(tmp_path, out_path).map_err(backend)?;
    Ok((count, bundle_bytes))
}

// @sace-calls import_ndjson_reader
pub(super) fn import_from_file(
    sidecar: &mut TestCacheSidecar,
    in_path: &Path,
) -> Result<usize, StoreError> {
    let mut file = std::fs::File::open(in_path).map_err(backend)?;
    let mut magic = [0u8; 4];
    let mut magic_len = 0usize;
    while magic_len < magic.len() {
        let n = file.read(&mut magic[magic_len..]).map_err(backend)?;
        if n == 0 {
            break;
        }
        magic_len += n;
    }
    let chained = Cursor::new(magic[..magic_len].to_vec()).chain(file);
    if magic_len == 4 && magic == ZSTD_FRAME_MAGIC {
        let decoder = zstd::stream::read::Decoder::new(chained).map_err(backend)?;
        import_ndjson_reader(sidecar, decoder)
    } else if magic_len > 0 && magic[0] == b'{' {
        import_ndjson_reader(sidecar, chained)
    } else {
        Err(StoreError::Backend(
            "unrecognized test-cache bundle format".into(),
        ))
    }
}

// @sace-calls import_uncompressed_limit
// @sace-calls read_bounded_line
fn import_ndjson_reader<R: Read>(
    sidecar: &mut TestCacheSidecar,
    reader: R,
) -> Result<usize, StoreError> {
    let cfg = sidecar.config;
    let max_uncompressed = import_uncompressed_limit(cfg);
    let max_entries_cap = if cfg.max_entries == 0 {
        MAX_TEST_CACHE_ENTRIES
    } else {
        cfg.max_entries.min(MAX_TEST_CACHE_ENTRIES)
    };
    let mut buf_reader = BufReader::new(reader.take(max_uncompressed.saturating_add(1)));
    let mut line_buf = Vec::new();
    let mut total_uncompressed = 0u64;

    let header_bytes = read_bounded_line(&mut buf_reader, &mut line_buf, MAX_IMPORT_LINE_BYTES)?;
    if header_bytes == 0 {
        return Err(StoreError::Backend("empty test-cache bundle".into()));
    }
    total_uncompressed =
        total_uncompressed.saturating_add(u64::try_from(header_bytes).unwrap_or(u64::MAX));
    if total_uncompressed > max_uncompressed {
        return Err(StoreError::Backend(format!(
            "test-cache bundle exceeds {max_uncompressed}-byte uncompressed limit"
        )));
    }
    let header: BundleHeader = serde_json::from_slice(&line_buf).map_err(backend)?;
    if header.version != BUNDLE_VERSION {
        return Err(StoreError::Backend(format!(
            "unsupported test-cache bundle version {}",
            header.version
        )));
    }

    let can_store = sidecar.conn.is_some() && cfg.max_bytes > 0 && cfg.max_entries > 0;
    let (imported, evicted) = {
        let tx = if can_store {
            let Some(conn) = sidecar.conn.as_mut() else {
                return Ok(0);
            };
            Some(
                conn.transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(backend)?,
            )
        } else {
            None
        };

        let mut seen_entries = 0usize;
        let mut imported = 0usize;
        loop {
            let n = read_bounded_line(&mut buf_reader, &mut line_buf, MAX_IMPORT_LINE_BYTES)?;
            if n == 0 {
                break;
            }
            total_uncompressed =
                total_uncompressed.saturating_add(u64::try_from(n).unwrap_or(u64::MAX));
            if total_uncompressed > max_uncompressed {
                return Err(StoreError::Backend(format!(
                    "test-cache bundle exceeds {max_uncompressed}-byte uncompressed limit"
                )));
            }
            let trimmed = line_buf.trim_ascii();
            if trimmed.is_empty() {
                continue;
            }
            seen_entries += 1;
            if seen_entries > max_entries_cap {
                return Err(StoreError::Backend(format!(
                    "test-cache bundle exceeds {max_entries_cap}-entry limit"
                )));
            }
            let item: TestCacheExportEntry = serde_json::from_slice(trimmed).map_err(backend)?;
            check_cacheable_test_result(&item.entry)?;
            if let Some(active_tx) = tx.as_ref()
                && insert_entry_in_tx(
                    active_tx,
                    &item.cache_key,
                    &item.entry,
                    cfg,
                    InsertMode::Upsert,
                )?
            {
                imported += 1;
            }
        }

        let mut evicted = false;
        if let Some(active_tx) = tx {
            let report = evict_in_tx(&active_tx, 0, 0, cfg.max_bytes, cfg.max_entries)?;
            evicted = report.evicted_lru > 0;
            active_tx.commit().map_err(backend)?;
        }
        (imported, evicted)
    };
    if evicted && let Some(conn) = sidecar.conn.as_ref() {
        let _ = conn.execute_batch("PRAGMA incremental_vacuum(64);");
    }
    Ok(imported)
}

pub(super) fn import_entries(
    sidecar: &mut TestCacheSidecar,
    entries: &[TestCacheExportEntry],
) -> Result<usize, StoreError> {
    for item in entries {
        check_cacheable_test_result(&item.entry)?;
    }
    let cfg = sidecar.config;
    if cfg.max_bytes == 0 || cfg.max_entries == 0 {
        return Ok(0);
    }
    let Some(conn) = sidecar.conn.as_mut() else {
        return Ok(0);
    };
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(backend)?;
    let mut imported = 0usize;
    for item in entries {
        if insert_entry_in_tx(&tx, &item.cache_key, &item.entry, cfg, InsertMode::Upsert)? {
            imported += 1;
        }
    }
    let report = evict_in_tx(&tx, 0, 0, cfg.max_bytes, cfg.max_entries)?;
    tx.commit().map_err(backend)?;
    if report.evicted_lru > 0 {
        let _ = conn.execute_batch("PRAGMA incremental_vacuum(64);");
    }
    Ok(imported)
}
