//! Fuzzes newline-delimited JSON-RPC fixtures and the adapter reply parser.
//!
//! Properties checked on arbitrary bytes:
//! 1. The fixture parser never panics on input such as invalid UTF-8, `\r\n` or deeply nested JSON.
//! 2. Each fixture reply occupies exactly one line, even when the message contains newlines.
//! 3. That frame parses back as JSON with the same `id` (integer and string ids round-trip exactly;
//!    ids containing floats are skipped because serde_json float parsing is not bit-exact by default).
//! 4. Parsing the same line as an adapter `RpcResponse` never panics.

#![no_main]

use libfuzzer_sys::fuzz_target;
use sace_fuzz::framing;
use serde_json::Value;

fuzz_target!(|data: &[u8]| {
    for msg in framing::server_messages(data) {
        let shape = framing::request_shape(&msg);
        let Some(id) = shape.id else { continue }; // notification: no reply frame
        let frame = framing::reply_frame(id.clone(), shape.params.clone());

        assert_eq!(
            frame.matches('\n').count(),
            1,
            "reply must be a single frame"
        );
        assert!(frame.ends_with('\n'));

        let reparsed: Value =
            serde_json::from_str(frame.trim_end()).expect("reply frame must reparse");
        if !framing::has_float(&id) {
            assert_eq!(
                reparsed.get("id"),
                Some(&id),
                "id must round-trip through the frame"
            );
        }

        let _ = framing::parse_adapter_response(frame.trim_end());
    }
});
