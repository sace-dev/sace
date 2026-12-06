//! Fuzzes the SQLite blob codec (`decode_blob` in `crates/sace-core/src/sqlite_store.rs`).
//!
//! Properties checked on arbitrary bytes:
//! 1. Decoding never panics: corrupt zstd frames, bad JSON and legacy raw-JSON rows all return
//!    `Err` or a value.
//! 2. Whatever decodes re-encodes to a `ZSTD` blob whose frame decompresses to exactly the JSON
//!    bytes of the value, and that blob decodes again.

#![no_main]

use libfuzzer_sys::fuzz_target;
use sace_fuzz::blob;
use serde_json::Value;

fuzz_target!(|data: &[u8]| {
    let Ok(value) = blob::decode_blob::<Value>(data) else {
        return;
    };
    let reencoded = blob::encode_blob(&value);
    assert!(reencoded.starts_with(blob::ZSTD_MAGIC));
    let json = serde_json::to_vec(&value).unwrap();
    assert_eq!(
        blob::decompress_payload(&reencoded).as_deref(),
        Some(json.as_slice())
    );
    assert!(
        blob::decode_blob::<Value>(&reencoded).is_ok(),
        "re-encoded blob must decode"
    );
});
