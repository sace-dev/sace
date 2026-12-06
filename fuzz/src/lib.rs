//! Standalone fuzz helpers for newline-delimited JSON and SQLite blob decoding.
//!
//! The framing target exercises a small JSON-RPC fixture and mirrors the adapter reply parse in
//! `StdioAdapter::call` (`crates/sace-adapter-stdio/src/lib.rs`).
//! The blob target mirrors `decode_blob` in `crates/sace-store-sqlite/src/lib.rs`.

/// Newline-delimited JSON-RPC fixtures and adapter reply parsing.
pub mod framing {
    use serde::Deserialize;
    use serde_json::{Value, json};
    use std::io::{BufRead, Cursor};

    /// Adapter reply line, as deserialized by `StdioAdapter::call`.
    #[derive(Debug, Deserialize)]
    pub struct RpcResponse {
        pub id: u64,
        pub ok: bool,
        pub result: Option<Value>,
        pub error: Option<String>,
    }

    /// Request fields used by the framing fixture.
    #[derive(Debug, PartialEq)]
    pub struct RequestShape {
        pub id: Option<Value>,
        pub method: String,
        pub params: Value,
    }

    /// Extracts the fixture's request ID, method and parameters.
    pub fn request_shape(msg: &Value) -> RequestShape {
        RequestShape {
            id: msg.get("id").cloned(),
            method: msg
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            params: msg.get("params").cloned().unwrap_or(json!({})),
        }
    }

    /// Parses JSON messages from the fixture stream, stopping at the first non-UTF-8 line.
    pub fn server_messages(input: &[u8]) -> Vec<Value> {
        let mut out = Vec::new();
        for line in Cursor::new(input).lines() {
            let Ok(line) = line else { break };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            out.push(msg);
        }
        out
    }

    /// Encodes a fixture reply as a single newline-terminated JSON value.
    pub fn reply_frame(id: Value, result: Value) -> String {
        let reply = json!({ "jsonrpc": "2.0", "id": id, "result": result });
        format!(
            "{}\n",
            serde_json::to_string(&reply).expect("Value serialization is infallible")
        )
    }

    /// True if `v` contains a float anywhere. serde_json's default float parser is not bit-exact,
    /// so values containing floats are excluded from exact round-trip assertions.
    pub fn has_float(v: &Value) -> bool {
        match v {
            Value::Number(n) => n.is_f64(),
            Value::Array(a) => a.iter().any(has_float),
            Value::Object(o) => o.values().any(has_float),
            _ => false,
        }
    }

    /// Adapter-side parse of one reply line, as in `StdioAdapter::call`.
    pub fn parse_adapter_response(line: &str) -> Result<RpcResponse, serde_json::Error> {
        serde_json::from_str(line)
    }
}

/// SQLite blob payload codec: `b"ZSTD"` + zstd frame of JSON, or a legacy raw-JSON row.
pub mod blob {
    use serde::de::DeserializeOwned;
    use std::cell::RefCell;
    use std::io::Read as _;

    pub const ZSTD_MAGIC: &[u8; 4] = b"ZSTD";
    const ZSTD_LEVEL: i32 = 3;
    pub const MAX_BLOB_BYTES: u64 = 64 * 1024 * 1024;

    thread_local! {
        static ZSTD_COMPRESSOR: RefCell<zstd::bulk::Compressor<'static>> =
            RefCell::new(zstd::bulk::Compressor::new(ZSTD_LEVEL).expect("create zstd compressor"));
        static ZSTD_DECOMPRESSOR: RefCell<zstd::bulk::Decompressor<'static>> =
            RefCell::new(zstd::bulk::Decompressor::new().expect("create zstd decompressor"));
    }

    /// Mirror of production `encode_blob`.
    pub fn encode_blob<T: serde::Serialize>(value: &T) -> Vec<u8> {
        let json = serde_json::to_vec(value).expect("blob serialization is infallible");
        let frame = ZSTD_COMPRESSOR
            .with(|c| c.borrow_mut().compress(&json))
            .expect("zstd compression of an in-memory buffer cannot fail");
        let mut out = Vec::with_capacity(ZSTD_MAGIC.len() + frame.len());
        out.extend_from_slice(ZSTD_MAGIC);
        out.extend_from_slice(&frame);
        out
    }

    /// Decompresses the zstd frame of a `ZSTD`-prefixed blob back to its raw JSON bytes.
    pub fn decompress_payload(bytes: &[u8]) -> Option<Vec<u8>> {
        zstd::stream::decode_all(bytes.strip_prefix(ZSTD_MAGIC.as_slice())?).ok()
    }

    /// Mirror of production `decode_blob` (error type flattened to `String`).
    pub fn decode_blob<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, String> {
        let codec_err = |e: &dyn std::fmt::Display| format!("blob codec error: {e}");
        let Some(frame) = bytes.strip_prefix(ZSTD_MAGIC.as_slice()) else {
            return serde_json::from_slice(bytes).map_err(|e| codec_err(&e));
        };
        let json = match zstd::zstd_safe::get_frame_content_size(frame) {
            Ok(Some(size)) if size > MAX_BLOB_BYTES => {
                return Err(format!(
                    "blob codec error: zstd frame declares {size} bytes, exceeding {MAX_BLOB_BYTES}-byte limit"
                ));
            }
            Ok(Some(size)) => {
                let capacity = usize::try_from(size).map_err(|e| codec_err(&e))?;
                ZSTD_DECOMPRESSOR
                    .with(|d| d.borrow_mut().decompress(frame, capacity))
                    .map_err(|e| codec_err(&e))?
            }
            _ => {
                let decoder = zstd::stream::read::Decoder::new(frame).map_err(|e| codec_err(&e))?;
                let mut out = Vec::new();
                decoder
                    .take(MAX_BLOB_BYTES + 1)
                    .read_to_end(&mut out)
                    .map_err(|e| codec_err(&e))?;
                if u64::try_from(out.len()).unwrap_or(u64::MAX) > MAX_BLOB_BYTES {
                    return Err(format!(
                        "blob codec error: streaming zstd blob exceeded {MAX_BLOB_BYTES}-byte limit"
                    ));
                }
                out
            }
        };
        serde_json::from_slice(&json).map_err(|e| codec_err(&e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn framing_skips_blank_and_garbage_lines() {
        let msgs =
            framing::server_messages(b"\n  \r\nnot json\n{\"id\":1,\"method\":\"ping\"}\r\n");
        assert_eq!(msgs, vec![json!({ "id": 1, "method": "ping" })]);
        let shape = framing::request_shape(&msgs[0]);
        assert_eq!(shape.method, "ping");
        assert_eq!(shape.params, json!({}));
    }

    #[test]
    fn reply_frame_is_one_line_even_with_embedded_newlines() {
        let frame = framing::reply_frame(json!("a\nb"), json!({ "text": "x\ny\r\n" }));
        assert_eq!(frame.matches('\n').count(), 1);
        assert!(frame.ends_with('\n'));
    }

    #[test]
    fn blob_roundtrip_and_legacy_json() {
        let v = json!({ "name": "f", "body": "fn f() {}" });
        let enc = blob::encode_blob(&v);
        assert_eq!(blob::decode_blob::<Value>(&enc).unwrap(), v);
        assert_eq!(
            blob::decode_blob::<Value>(br#"{"a":1}"#).unwrap(),
            json!({ "a": 1 })
        );
        assert!(blob::decode_blob::<Value>(b"ZSTDgarbage").is_err());
        let fcs62: &[u8] = &[
            0x5a, 0x53, 0x54, 0x44, 0x28, 0xb5, 0x2f, 0xfd, 0xe0, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x40, 0x01, 0x00, 0x00,
        ];
        assert!(blob::decode_blob::<Value>(fcs62).is_err());
    }
}
