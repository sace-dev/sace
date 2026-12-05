//! Issue #66 end-to-end: byte-exact escape fidelity of symbol bodies through the sync pipeline.
//!
//! Every escape-looking byte sequence an agent writes (backslash-u `00e9`, braced `\u{00e9}`, a
//! doubled backslash before `u00e9`, `\x1b`, `\n`, `\r\n`, `\\n`, Rust raw strings, JSON string
//! literals inside Rust / TypeScript / JSON config) must reach the store, every read and the
//! exported Git working tree as the SAME bytes: never decoded, never re-escaped, side by side
//! with real UTF-8 (`é`), real CR LF and real control bytes.
//!
//! 1. In-process `sace-sgp` `SgpServer` (`create_symbol`, `write_symbol`, `replace_in_symbol`,
//!    `stage_batch`, `read_symbol`, `read_container`, `commit`) over a persistent `SqliteStore`,
//!    then the real `sace-git` surgical `export_git` into a Git working tree. Rust is the
//!    hermetic [`BlockAdapter`]; `.ts`, `.json` and `.txt` are whole-file documents of the REAL
//!    built-in `sace-adapter-text` (router fallback).
//! 2. Stdio framing: hand-written JSON-RPC lines through `SgpServer::handle_jsonrpc`, the entry
//!    the `sace-sgp` stdio binary feeds every line to (the binary itself is driven by
//!    `sace-sgp/tests/mcp_stdio_e2e.rs`).
//!
//! The HTTP twin (the real `sace-server` router and built-in config adapter, driven by a raw
//! `TcpStream` client) is `escape_fidelity_66` in `crates/sace-server/tests/server_e2e.rs`.
//!
//! This file is authored through SACE MCP by an agent whose tool-argument layer decodes a lone
//! backslash-u-XXXX sequence before SACE ever sees it (the upstream root cause of #66). So every
//! lone backslash-u escape TEXT is spelled `%U` and expanded by [`fx`] at run time, and every
//! fixture and expectation is pinned to numeric byte windows ([`assert_fixture_bytes`]) before
//! anything runs: a mangled fixture fails loudly instead of agreeing with a mangled expectation.

use crate::authoring_and_tests_e2e::unique_tmp;
use crate::text_containers_e2e::BlockAdapter;
use sace_adapter_text::{DOCUMENT_NAME, TextAdapter};
use sace_engine::{LanguageAdapter, RouterAdapter};
use sace_model::Snapshot;
use sace_sgp::{SgpServer, ToolRequest};
use sace_store_sqlite::SqliteStore;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

/// Rust fixture file (hermetic [`BlockAdapter`]: one symbol per blank-line-separated block).
const LIB: &str = "src/lib.rs";

/// TypeScript fixture file (built-in `sace-adapter-text`: one whole-file `document` symbol).
const TS: &str = "web/escapes.ts";

/// JSON config fixture file (built-in `sace-adapter-text`: one whole-file `document` symbol).
const JSON: &str = "config/escapes.json";

/// CRLF notes fixture file (built-in `sace-adapter-text`: one whole-file `document` symbol).
const TXT: &str = "notes/crlf.txt";

/// The six ASCII bytes of the escape TEXT backslash-u-`00e9` (never the decoded `é`).
const LIT_U00E9: &[u8] = &[0x5c, 0x75, 0x30, 0x30, 0x65, 0x39];

/// The eight ASCII bytes of the braced escape TEXT `\u{00e9}`.
const LIT_U_BRACED: &[u8] = &[0x5c, 0x75, 0x7b, 0x30, 0x30, 0x65, 0x39, 0x7d];

/// Two backslashes, then `u00e9`: the TEXT of an escaped backslash before `u00e9`.
const LIT_DOUBLE_BS_U00E9: &[u8] = &[0x5c, 0x5c, 0x75, 0x30, 0x30, 0x65, 0x39];

/// The four ASCII bytes of the escape TEXT `\x1b` (never the ESC control byte).
const LIT_X1B: &[u8] = &[0x5c, 0x78, 0x31, 0x62];

/// The six ASCII bytes of the JSON escape TEXT backslash-u-`001b`.
const LIT_U001B: &[u8] = &[0x5c, 0x75, 0x30, 0x30, 0x31, 0x62];

/// The escape TEXT `\n`: a backslash and `n`, never a line feed.
const LIT_N: &[u8] = &[0x5c, 0x6e];

/// The escape TEXT `\\n`: two backslashes and `n`.
const LIT_DOUBLE_BS_N: &[u8] = &[0x5c, 0x5c, 0x6e];

/// The escape TEXT `\r\n`: four ASCII bytes, never CR LF.
const LIT_R_N: &[u8] = &[0x5c, 0x72, 0x5c, 0x6e];

/// Real UTF-8 `é` (U+00E9).
const UTF8_E_ACUTE: &[u8] = &[0xc3, 0xa9];

/// A real CR LF line ending.
const CRLF: &[u8] = &[0x0d, 0x0a];

/// The real ESC control byte (U+001B).
const ESC: &[u8] = &[0x1b];

/// Expands every `%U` placeholder into a backslash and `u`: the agent tool layer that authors
/// this file decodes a LONE backslash-u-XXXX sequence before SACE sees it, so this file never
/// spells one literally (braced, doubled-backslash, `\x1b` and `\n` spellings cross intact).
fn fx(template: &str) -> String {
    template.replace("%U", "\\u")
}

/// `src/lib.rs` (expanded by [`fx`]): escape-laden Rust string literals, one declaration per
/// block. Real multi-byte UTF-8 sits FIRST, so every later splice offset is a byte (not a char)
/// offset past it.
const LIB_RS: &str = r##"pub const REAL_UTF8: &str = "café naïve — ok";

pub const UNICODE_ESCAPE: &str = "caf%U00e9";

pub const BRACED_ESCAPE: &str = "caf\u{00e9}";

pub const DOUBLE_BACKSLASH: &str = "caf\\u00e9";

pub const ANSI_ESC: &str = "\x1b[1mbold\x1b[0m";

pub const NEWLINES: &str = "lf\n crlf\r\n literal\\n";

pub const RAW_STR: &str = r#"%U00e9\n"#;

pub const JSON_IN_RUST: &str = "{\"name\":\"caf\\u00e9\",\"nl\":\"a\\nb\"}";

pub const SIDE_BY_SIDE: &str = "café vs caf%U00e9";
"##;

/// Declaration names of the [`LIB_RS`] blocks, in file order.
const BLOCK_NAMES: [&str; 9] = [
    "REAL_UTF8",
    "UNICODE_ESCAPE",
    "BRACED_ESCAPE",
    "DOUBLE_BACKSLASH",
    "ANSI_ESC",
    "NEWLINES",
    "RAW_STR",
    "JSON_IN_RUST",
    "SIDE_BY_SIDE",
];

/// `write_symbol` body of `UNICODE_ESCAPE` (expanded by [`fx`]): escape TEXT stays TEXT.
const UNICODE_ESCAPE_AFTER: &str =
    r#"pub const UNICODE_ESCAPE: &str = "na%U00efve caf%U00e9 \u{1F600}";"#;

/// `replace_in_symbol` `old` on `DOUBLE_BACKSLASH`: an escaped backslash before `u00e9`.
const DOUBLE_BACKSLASH_OLD: &str = r#""caf\\u00e9""#;

/// `replace_in_symbol` `new` on `DOUBLE_BACKSLASH`.
const DOUBLE_BACKSLASH_NEW: &str = r#""caf\\u00e9\\n""#;

/// `DOUBLE_BACKSLASH` after the `replace_in_symbol`.
const DOUBLE_BACKSLASH_AFTER: &str = r#"pub const DOUBLE_BACKSLASH: &str = "caf\\u00e9\\n";"#;

/// `SIDE_BY_SIDE` after replacing ONLY its escape TEXT (the real `é` of the literal survives).
const SIDE_BY_SIDE_AFTER: &str = r#"pub const SIDE_BY_SIDE: &str = "café vs caf\u{e9}";"#;

/// `stage_batch` `write_symbol` body of `NEWLINES`.
const NEWLINES_AFTER: &str = r#"pub const NEWLINES: &str = "lf\n crlf\r\n literal\\n tab\t";"#;

/// `create_symbol` body (appended to [`LIB`]).
const CREATED_RS: &str = r#"pub const CREATED: &str = "\x1b[31mred\x1b[0m \u{1F600} \\x1b";"#;

/// `stage_batch` `create_symbol` body (expanded by [`fx`]): a JSON literal in a Rust raw string.
const BATCHED_RS: &str = r##"pub const BATCHED: &str = r#"{"k":"%U00e9\n"}"#;"##;

/// `BRACED_ESCAPE` after the second (splice-only) transaction.
const BRACED_ESCAPE_AFTER: &str = r#"pub const BRACED_ESCAPE: &str = "caf\u{00e9}\u{00e8}";"#;

/// `web/escapes.ts` (expanded by [`fx`]): escape TEXT in TypeScript strings and in a JSON literal,
/// next to a real `é`.
const ESCAPES_TS: &str = r#"export const accent = "caf%U00e9";
export const braced = "caf\u{00e9}";
export const literal = "caf\\u00e9";
export const esc = "\x1b[0m";
export const json = '{"k":"caf\\u00e9","nl":"a\\nb"}';
export const real = "café";
"#;

/// Line appended to [`ESCAPES_TS`] by the first transaction.
const TS_APPENDED: &str = r#"export const created = "\u{1F600}\\n";"#;

/// `config/escapes.json` (expanded by [`fx`]): JSON escapes that a parse-and-re-emit would
/// normalise (backslash-u `00e9` to `é`, backslash-u `001b` to ESC), next to a real `é`.
const ESCAPES_JSON: &str = r#"{
  "accent": "caf%U00e9",
  "literal": "na\\u00efve",
  "esc": "%U001b[0m",
  "newline": "a\nb",
  "escaped_newline": "a\\nb",
  "real": "café"
}
"#;

/// `replace_in_symbol` `old` on the JSON accent entry (expanded by [`fx`]).
const ACCENT_OLD: &str = r#""caf%U00e9""#;

/// `replace_in_symbol` `new` on the JSON accent entry (expanded by [`fx`]).
const ACCENT_NEW: &str = r#""caf%U00e8""#;

/// `replace_in_symbol` `old` on the JSON literal entry: an escaped backslash before `u00ef`.
const LITERAL_OLD: &str = r"na\\u00efve";

/// `replace_in_symbol` `new` on the JSON literal entry.
const LITERAL_NEW: &str = r"na\\u00efve\\n";

/// JSON-RPC `initialize` (stdio and HTTP). Every wire template below is hand-written JSON TEXT:
/// its escapes are decoded exactly once, by the server's JSON parser.
const WIRE_INIT: &str = concat!(
    r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","#,
    r#""capabilities":{},"clientInfo":{"name":"escape66","version":"1"}}}"#,
);

/// `tools/call begin_tx`.
const WIRE_BEGIN: &str = concat!(
    r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","#,
    r#""params":{"name":"begin_tx","arguments":{}}}"#,
);

/// `tools/call create_symbol` (expanded by [`fx`]) whose JSON `body` holds `%U00e9` (decodes to a
/// real `é`), an escaped backslash before `u00e9` (decodes to the six-byte TEXT), a doubly
/// escaped one, `\\n` (decodes to TEXT), `\n` (a real LF) and `%U001b` (a real ESC byte).
const WIRE_CREATE: &str = concat!(
    r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"create_symbol","#,
    r#""arguments":{"tx_id":TXID,"path":"src/lib.rs","#,
    r#""body":"pub const WIRE: &str = \"%U00e9 \\u00e9 \\\\u00e9 \\n %U001b x\ny\";"}}}"#,
);

/// `tools/call commit` (expanded by [`fx`]): the message holds `%U00e9` (decodes to `é`) and
/// an escaped backslash before `u00e9` (decodes to TEXT).
const WIRE_COMMIT: &str = concat!(
    r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"commit","#,
    r#""arguments":{"tx_id":TXID,"message":"wire caf%U00e9 \\u00e9"}}}"#,
);

/// `tools/call read_symbol` on `main`.
const WIRE_READ: &str = concat!(
    r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"read_symbol","#,
    r#""arguments":{"symbol_id":"SID"}}}"#,
);

/// `tools/call log_commits` (newest commit only).
const WIRE_LOG: &str = concat!(
    r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"log_commits","#,
    r#""arguments":{"limit":1}}}"#,
);

/// True when `needle` occurs in `hay` (byte-window search).
fn has(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|window| window == needle)
}

/// Byte-for-byte equality, printing both sides escaped on failure.
fn assert_bytes(ctx: &str, actual: &[u8], expected: &[u8]) {
    assert!(
        actual == expected,
        "{ctx}: bytes differ\n  actual:   {:?}\n  expected: {:?}",
        String::from_utf8_lossy(actual),
        String::from_utf8_lossy(expected),
    );
}

/// The [`LIB_RS`] blocks (expanded), in file order.
fn lib_blocks() -> Vec<String> {
    let lib = fx(LIB_RS);
    lib.strip_suffix('\n')
        .unwrap()
        .split("\n\n")
        .map(str::to_string)
        .collect()
}

/// A canonical [`BlockAdapter`] file: blocks joined by one blank line, one trailing line feed.
fn join_blocks(blocks: &[String]) -> String {
    format!("{}\n", blocks.join("\n\n"))
}

/// `NAME` of a `pub const NAME: ...` block.
fn decl_name(block: &str) -> &str {
    block
        .strip_prefix("pub const ")
        .and_then(|rest| rest.split(':').next())
        .unwrap_or_else(|| panic!("not a `pub const` block: {block}"))
}

/// [`LIB_RS`] blocks after the first transaction: four edited in place, two appended.
fn lib_after_tx1() -> Vec<String> {
    let mut blocks = lib_blocks();
    blocks[1] = fx(UNICODE_ESCAPE_AFTER);
    blocks[3] = DOUBLE_BACKSLASH_AFTER.to_string();
    blocks[5] = NEWLINES_AFTER.to_string();
    blocks[8] = SIDE_BY_SIDE_AFTER.to_string();
    blocks.extend([CREATED_RS.to_string(), fx(BATCHED_RS)]);
    blocks
}

/// [`ESCAPES_TS`] after the first transaction (expanded).
fn escapes_ts_after() -> String {
    format!("{}{TS_APPENDED}\n", fx(ESCAPES_TS))
}

/// `notes/crlf.txt` (expanded): real CR LF endings, the escape TEXT and a real `é`.
fn crlf_txt() -> String {
    fx("line one\r\ncaf%U00e9 literal\r\ncaf\u{e9} real\r\n")
}

/// [`crlf_txt`] after the first transaction: a real ESC byte, then `\x1b` and `\r\n` as TEXT.
fn crlf_txt_after() -> String {
    format!(
        "{}esc \u{1b}[0m and \\x1b text\r\nescaped \\r\\n stays text\r\n",
        crlf_txt()
    )
}

/// The body JSON decodes [`WIRE_CREATE`] to.
fn wire_body() -> String {
    fx("pub const WIRE: &str = \"\u{e9} %U00e9 \\\\u00e9 \\n \u{1b} x\ny\";")
}

/// The message JSON decodes [`WIRE_COMMIT`] to.
fn wire_message() -> String {
    fx("wire caf\u{e9} %U00e9")
}

/// A wire template (expanded by [`fx`]) with its ASCII placeholders (`TXID`, `SID`, `PATH`,
/// `OUT`, `BASE`) substituted; its escape sequences are never touched.
fn wire(template: &str, subs: &[(&str, &str)]) -> String {
    subs.iter()
        .fold(fx(template), |text, &(from, to)| text.replace(from, to))
}

/// Pins every fixture, expectation and wire template to numeric byte windows before anything
/// runs, so a channel that decoded an escape in THIS file fails here instead of passing vacuously.
fn assert_fixture_bytes() {
    assert_eq!(fx("%U00e9").as_bytes(), LIT_U00E9);
    let blocks = lib_blocks();
    assert_eq!(blocks.len(), BLOCK_NAMES.len(), "{blocks:#?}");
    for (block, name) in blocks.iter().zip(BLOCK_NAMES) {
        assert_eq!(decl_name(block), name, "{block}");
        assert!(
            !has(block.as_bytes(), ESC) && !block.contains('\r'),
            "control byte in {name}"
        );
    }
    let pins: Vec<(&str, String, &[u8], bool)> = vec![
        ("REAL_UTF8 real", blocks[0].clone(), UTF8_E_ACUTE, true),
        ("UNICODE_ESCAPE text", blocks[1].clone(), LIT_U00E9, true),
        (
            "UNICODE_ESCAPE undecoded",
            blocks[1].clone(),
            UTF8_E_ACUTE,
            false,
        ),
        ("BRACED_ESCAPE text", blocks[2].clone(), LIT_U_BRACED, true),
        (
            "DOUBLE_BACKSLASH text",
            blocks[3].clone(),
            LIT_DOUBLE_BS_U00E9,
            true,
        ),
        ("ANSI_ESC text", blocks[4].clone(), LIT_X1B, true),
        ("NEWLINES n", blocks[5].clone(), LIT_N, true),
        ("NEWLINES r n", blocks[5].clone(), LIT_R_N, true),
        (
            "NEWLINES doubled n",
            blocks[5].clone(),
            LIT_DOUBLE_BS_N,
            true,
        ),
        ("RAW_STR text", blocks[6].clone(), LIT_U00E9, true),
        (
            "JSON_IN_RUST text",
            blocks[7].clone(),
            LIT_DOUBLE_BS_U00E9,
            true,
        ),
        ("SIDE_BY_SIDE real", blocks[8].clone(), UTF8_E_ACUTE, true),
        ("SIDE_BY_SIDE text", blocks[8].clone(), LIT_U00E9, true),
        (
            "UNICODE_ESCAPE_AFTER text",
            fx(UNICODE_ESCAPE_AFTER),
            LIT_U00E9,
            true,
        ),
        (
            "UNICODE_ESCAPE_AFTER undecoded",
            fx(UNICODE_ESCAPE_AFTER),
            UTF8_E_ACUTE,
            false,
        ),
        (
            "DOUBLE_BACKSLASH_AFTER",
            DOUBLE_BACKSLASH_AFTER.into(),
            LIT_DOUBLE_BS_N,
            true,
        ),
        (
            "SIDE_BY_SIDE_AFTER real",
            SIDE_BY_SIDE_AFTER.into(),
            UTF8_E_ACUTE,
            true,
        ),
        (
            "SIDE_BY_SIDE_AFTER text gone",
            SIDE_BY_SIDE_AFTER.into(),
            LIT_U00E9,
            false,
        ),
        (
            "NEWLINES_AFTER",
            NEWLINES_AFTER.into(),
            LIT_DOUBLE_BS_N,
            true,
        ),
        ("CREATED_RS text", CREATED_RS.into(), LIT_X1B, true),
        ("CREATED_RS no ESC", CREATED_RS.into(), ESC, false),
        ("BATCHED_RS text", fx(BATCHED_RS), LIT_U00E9, true),
        (
            "BRACED_ESCAPE_AFTER",
            BRACED_ESCAPE_AFTER.into(),
            LIT_U_BRACED,
            true,
        ),
        ("ESCAPES_TS text", fx(ESCAPES_TS), LIT_U00E9, true),
        (
            "ESCAPES_TS doubled",
            fx(ESCAPES_TS),
            LIT_DOUBLE_BS_U00E9,
            true,
        ),
        ("ESCAPES_TS x1b", fx(ESCAPES_TS), LIT_X1B, true),
        ("ESCAPES_TS real", fx(ESCAPES_TS), UTF8_E_ACUTE, true),
        ("ESCAPES_TS no ESC", fx(ESCAPES_TS), ESC, false),
        ("TS_APPENDED", TS_APPENDED.into(), LIT_DOUBLE_BS_N, true),
        ("ESCAPES_JSON text", fx(ESCAPES_JSON), LIT_U00E9, true),
        ("ESCAPES_JSON u001b", fx(ESCAPES_JSON), LIT_U001B, true),
        (
            "ESCAPES_JSON doubled n",
            fx(ESCAPES_JSON),
            LIT_DOUBLE_BS_N,
            true,
        ),
        ("ESCAPES_JSON real", fx(ESCAPES_JSON), UTF8_E_ACUTE, true),
        ("ESCAPES_JSON no ESC", fx(ESCAPES_JSON), ESC, false),
        ("ACCENT_OLD", fx(ACCENT_OLD), LIT_U00E9, true),
        (
            "LITERAL_OLD",
            LITERAL_OLD.into(),
            &[0x5c, 0x5c, 0x75, 0x30, 0x30, 0x65, 0x66],
            true,
        ),
        ("notes CRLF", crlf_txt(), CRLF, true),
        ("notes text", crlf_txt(), LIT_U00E9, true),
        ("notes real", crlf_txt(), UTF8_E_ACUTE, true),
        ("notes after ESC", crlf_txt_after(), ESC, true),
        ("notes after x1b", crlf_txt_after(), LIT_X1B, true),
        ("notes after r n", crlf_txt_after(), LIT_R_N, true),
        (
            "WIRE_CREATE doubled",
            fx(WIRE_CREATE),
            LIT_DOUBLE_BS_U00E9,
            true,
        ),
        ("WIRE_CREATE u001b", fx(WIRE_CREATE), LIT_U001B, true),
        ("wire body real", wire_body(), UTF8_E_ACUTE, true),
        ("wire body text", wire_body(), LIT_U00E9, true),
        ("wire body doubled", wire_body(), LIT_DOUBLE_BS_U00E9, true),
        ("wire body ESC", wire_body(), ESC, true),
        ("wire message real", wire_message(), UTF8_E_ACUTE, true),
        ("wire message text", wire_message(), LIT_U00E9, true),
    ];
    for (label, text, needle, present) in &pins {
        assert_eq!(
            has(text.as_bytes(), needle),
            *present,
            "fixture pin `{label}`: {text:?}"
        );
    }
    for template in [
        WIRE_INIT,
        WIRE_BEGIN,
        WIRE_CREATE,
        WIRE_COMMIT,
        WIRE_READ,
        WIRE_LOG,
    ] {
        assert!(
            template.is_ascii(),
            "wire templates are pure-ASCII JSON: {template}"
        );
    }
}

/// The in-process polyglot router: hermetic Rust blocks, plus the REAL built-in text adapter
/// (`builtin:.ts,.txt,.json`: whole-file documents) as the fallback route.
fn local_router() -> RouterAdapter {
    let rest = [".txt".to_string(), ".json".to_string()];
    let text = TextAdapter::from_builtin_command("builtin:.ts", &rest)
        .expect("`builtin:` selects the in-process text adapter")
        .expect("valid text patterns");
    RouterAdapter::new()
        .with("rust", Box::new(BlockAdapter::RUST))
        .with_fallback(sace_adapter_text::LANGUAGE, Box::new(text))
}

/// Live symbol ids in the file `path` whose `(display_name, body)` satisfies `pick`.
fn ids_where(snap: &Snapshot, path: &str, pick: impl Fn(&str, &str) -> bool) -> Vec<String> {
    snap.live_symbols()
        .filter(|(_, sv)| {
            snap.containers
                .get(&sv.container_id)
                .is_some_and(|c| c.path_meta == path)
                && pick(&sv.display_name, &sv.body)
        })
        .map(|(sid, _)| sid.clone())
        .collect()
}

/// The only id of `ids` (`what` names it on failure).
fn one(ids: Vec<String>, what: &str) -> String {
    assert_eq!(ids.len(), 1, "expected exactly one {what}: {ids:?}");
    ids.into_iter().next().unwrap()
}

/// Id of the live symbol named `name` in the file `path`.
fn named(snap: &Snapshot, path: &str, name: &str) -> String {
    one(
        ids_where(snap, path, |n, _| n == name),
        &format!("`{name}` in `{path}`"),
    )
}

/// Id of the live symbol of the file `path` whose body holds `needle`.
fn holding(snap: &Snapshot, path: &str, needle: &str) -> String {
    one(
        ids_where(snap, path, |_, body| body.contains(needle)),
        &format!("holder of {needle:?} in `{path}`"),
    )
}

/// `(path, display_name) -> body` of every live symbol: id-independent, so it compares a
/// re-import (which re-derives ids) with MCP-created symbols.
fn bodies(snap: &Snapshot) -> BTreeMap<(String, String), String> {
    snap.live_symbols()
        .map(|(_, sv)| {
            let path = snap.containers[&sv.container_id].path_meta.clone();
            ((path, sv.display_name.clone()), sv.body.clone())
        })
        .collect()
}

/// `params` plus every key of `at` (`{"ref": ..}` or `{"tx_id": ..}`).
fn with_at(mut params: Value, at: &Value) -> Value {
    if let (Some(fields), Some(extra)) = (params.as_object_mut(), at.as_object()) {
        fields.extend(extra.clone());
    }
    params
}

/// The `ToolResponse` a JSON-RPC `tools/call` reply carries in `result.content[0].text`,
/// asserted successful; returns its `result`.
fn tool_result(reply: &Value) -> Value {
    assert!(
        reply.get("error").is_none() && reply["result"]["isError"].as_bool() != Some(true),
        "tools/call failed: {reply}"
    );
    let text = reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("no text content: {reply}"));
    let response: Value = serde_json::from_str(text).unwrap();
    assert!(
        response["ok"].as_bool() != Some(false),
        "tool refused: {response}"
    );
    response.get("result").cloned().unwrap_or(response)
}

/// Runs `git` in `dir` with CRLF conversion off and a fixed identity; asserts success.
fn git(dir: &Path, args: &[&str]) -> String {
    let out = sace_host::command("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "core.autocrlf=false", "-c", "core.safecrlf=false"])
        .args([
            "-c",
            "user.name=sace",
            "-c",
            "user.email=sace@example.invalid",
        ])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

/// Writes `files` (relative path, exact text) under `root`.
fn write_repo(root: &Path, files: &[(&str, String)]) {
    for (rel, text) in files {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
}

/// `git status --porcelain` entries, trimmed.
fn status_lines(repo: &Path) -> BTreeSet<String> {
    git(repo, &["status", "--porcelain"])
        .lines()
        .map(|line| line.trim().to_string())
        .collect()
}

/// Owned set of `items`.
fn set(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|item| (*item).to_string()).collect()
}

/// The string entries of a JSON array (the path lists of an `export_git` report).
fn paths(list: &Value) -> BTreeSet<String> {
    let items = list
        .as_array()
        .unwrap_or_else(|| panic!("not an array: {list}"));
    items
        .iter()
        .map(|item| item.as_str().unwrap().to_string())
        .collect()
}

/// The in-process `sace-sgp` server over a persistent `SqliteStore`, as one agent session.
struct Local {
    server: SgpServer,
    store: SqliteStore,
    adapter: RouterAdapter,
}

impl Local {
    /// One `tools/call` through `SgpServer::handle`, asserted successful.
    fn ok(&mut self, tool: &str, params: Value) -> Value {
        let request = ToolRequest {
            session_id: "escape-agent".into(),
            tool: tool.into(),
            params,
        };
        let response = self.server.handle(&mut self.store, &self.adapter, &request);
        assert!(
            response.ok,
            "`{tool}` failed: {} (params: {})",
            response.result, request.params
        );
        response.result
    }

    /// `read_symbol` body at `at` (`{"ref": ..}` or `{"tx_id": ..}`).
    fn body(&mut self, symbol_id: &str, at: &Value) -> String {
        let read = self.ok(
            "read_symbol",
            with_at(json!({ "symbol_id": symbol_id }), at),
        );
        read["symbol"]["body"]
            .as_str()
            .unwrap_or_else(|| panic!("no body: {read}"))
            .to_string()
    }

    /// Projected text of the file `path` (`read_container` with `bodies`) at `at`.
    fn projected(&mut self, path: &str, at: &Value) -> String {
        let read = self.ok(
            "read_container",
            with_at(json!({ "path": path, "bodies": true }), at),
        );
        let text = read["files"][path].as_str();
        text.unwrap_or_else(|| panic!("no `{path}` projection: {read}"))
            .to_string()
    }

    /// One stdio exchange: a raw request line in, the reply printed as the stdio binary prints
    /// it (one compact line), parsed back.
    fn rpc_line(&mut self, line: &str) -> Value {
        let msg: Value = serde_json::from_str(line).unwrap();
        let reply = self
            .server
            .handle_jsonrpc(&mut self.store, &self.adapter, "stdio-agent", &msg)
            .unwrap_or_else(|| panic!("no reply to {line}"));
        let printed = serde_json::to_string(&reply).unwrap();
        assert!(
            !printed.contains('\n') && !has(printed.as_bytes(), ESC),
            "{printed}"
        );
        serde_json::from_str(&printed).unwrap()
    }
}

/// Rust (hermetic blocks), TypeScript + CRLF text (built-in text adapter) and JSON config
/// (built-in config adapter) through the in-process `SgpServer` tools, a persistent
/// `SqliteStore` and the real surgical `export_git`, then hand-written stdio JSON-RPC lines.
#[test]
fn escape_bytes_survive_mcp_tools_sqlite_and_surgical_export() {
    assert_fixture_bytes();
    let repo = unique_tmp("escape66_local");
    let repo_str = repo.to_str().unwrap().to_string();
    let fixture = [
        (LIB, fx(LIB_RS)),
        (TS, fx(ESCAPES_TS)),
        (JSON, fx(ESCAPES_JSON)),
        (TXT, crlf_txt()),
    ];
    write_repo(&repo, &fixture);
    git(&repo, &["init", "-q"]);
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "base"]);
    let adapter = local_router();
    let base = adapter.import_repo(&repo_str).unwrap();
    let db = unique_tmp("escape66_local_db").join("sace.db");
    let mut store = SqliteStore::open(db, 8).unwrap();
    let root_cid = store.ensure_root(base.clone(), "main").unwrap();
    let mut mcp = Local {
        server: SgpServer::new(2, 16),
        store,
        adapter,
    };
    let main = json!({ "ref": "main" });

    // ── Import: every projected file and every symbol read is the fixture's exact bytes ──
    for (path, text) in &fixture {
        let projected = mcp.projected(path, &main);
        assert_bytes(
            &format!("imported {path}"),
            projected.as_bytes(),
            text.as_bytes(),
        );
    }
    for (block, name) in lib_blocks().iter().zip(BLOCK_NAMES) {
        let body = mcp.body(&named(&base, LIB, name), &main);
        assert_bytes(
            &format!("read_symbol {name}"),
            body.as_bytes(),
            block.as_bytes(),
        );
    }

    // ── ONE tx: write_symbol, replace_in_symbol, create_symbol and stage_batch ──
    let id = |name: &str| named(&base, LIB, name);
    let ts_doc = named(&base, TS, DOCUMENT_NAME);
    let notes_doc = named(&base, TXT, DOCUMENT_NAME);
    let accent = holding(&base, JSON, &fx(ACCENT_OLD));
    let literal = holding(&base, JSON, LITERAL_OLD);
    let ts_after = escapes_ts_after();
    let notes_after = crlf_txt_after();
    let config = &fixture[2].1;
    let config_after = config
        .replacen(&fx(ACCENT_OLD), &fx(ACCENT_NEW), 1)
        .replacen(LITERAL_OLD, LITERAL_NEW, 1);
    let tx = mcp.ok("begin_tx", json!({}))["tx_id"].as_u64().unwrap();
    let staged = json!({ "tx_id": tx });
    mcp.ok(
        "write_symbol",
        json!({
            "tx_id": tx, "symbol_id": id("UNICODE_ESCAPE"), "body": fx(UNICODE_ESCAPE_AFTER),
        }),
    );
    mcp.ok(
        "replace_in_symbol",
        json!({
            "tx_id": tx, "symbol_id": id("DOUBLE_BACKSLASH"),
            "old": DOUBLE_BACKSLASH_OLD, "new": DOUBLE_BACKSLASH_NEW,
        }),
    );
    // Only the escape TEXT is replaced: the real `é` of the same literal is untouched.
    mcp.ok(
        "replace_in_symbol",
        json!({
            "tx_id": tx, "symbol_id": id("SIDE_BY_SIDE"), "old": fx("%U00e9"), "new": "\\u{e9}",
        }),
    );
    mcp.ok(
        "create_symbol",
        json!({ "tx_id": tx, "path": LIB, "body": CREATED_RS }),
    );
    mcp.ok(
        "stage_batch",
        json!({ "tx_id": tx, "ops": [
            { "op": "write_symbol", "symbol_id": id("NEWLINES"), "body": NEWLINES_AFTER },
            { "op": "create_symbol", "path": LIB, "body": fx(BATCHED_RS) },
            { "op": "write_symbol", "symbol_id": ts_doc, "body": ts_after },
            { "op": "write_symbol", "symbol_id": notes_doc, "body": notes_after },
        ] }),
    );
    for (sid, old, new) in [
        (&accent, fx(ACCENT_OLD), fx(ACCENT_NEW)),
        (&literal, LITERAL_OLD.to_string(), LITERAL_NEW.to_string()),
    ] {
        let edit = json!({ "tx_id": tx, "symbol_id": sid, "old": old, "new": new });
        mcp.ok("replace_in_symbol", edit);
    }

    // ── Staged reads (`read_symbol` / `read_container` with `tx_id`) are already exact ──
    for (name, want) in [
        ("UNICODE_ESCAPE", fx(UNICODE_ESCAPE_AFTER)),
        ("DOUBLE_BACKSLASH", DOUBLE_BACKSLASH_AFTER.to_string()),
        ("NEWLINES", NEWLINES_AFTER.to_string()),
        ("SIDE_BY_SIDE", SIDE_BY_SIDE_AFTER.to_string()),
    ] {
        let body = mcp.body(&id(name), &staged);
        assert_bytes(&format!("staged {name}"), body.as_bytes(), want.as_bytes());
    }
    for (path, want) in [(TS, &ts_after), (JSON, &config_after), (TXT, &notes_after)] {
        let projected = mcp.projected(path, &staged);
        assert_bytes(
            &format!("staged {path}"),
            projected.as_bytes(),
            want.as_bytes(),
        );
    }
    mcp.ok(
        "commit",
        json!({ "tx_id": tx, "message": "#66: escape fidelity" }),
    );

    // ── Committed: every symbol on `main` and every projected file is exact ──
    let (head1, snap1) = mcp.store.head_snapshot("main").unwrap();
    let after1 = lib_after_tx1();
    for block in &after1 {
        let name = decl_name(block);
        let body = mcp.body(&named(&snap1, LIB, name), &main);
        assert_bytes(&format!("main {name}"), body.as_bytes(), block.as_bytes());
    }
    let lib1 = join_blocks(&after1);
    let files1 = [
        (LIB, &lib1),
        (TS, &ts_after),
        (JSON, &config_after),
        (TXT, &notes_after),
    ];
    for (path, want) in files1 {
        let projected = mcp.projected(path, &main);
        assert_bytes(
            &format!("main {path}"),
            projected.as_bytes(),
            want.as_bytes(),
        );
    }

    // ── Surgical export_git writes exactly those bytes into the Git working tree ──
    let rep = mcp.ok(
        "export_git",
        json!({ "out_dir": repo_str, "surgical": true, "base_ref": root_cid }),
    );
    eprintln!("[#66] surgical export after tx 1: {rep}");
    assert_eq!(
        paths(&rep["files_written"]),
        set(&[LIB, TS, JSON, TXT]),
        "{rep:#}"
    );
    assert_eq!(rep["files_deleted"], json!([]), "{rep:#}");
    for (path, want) in files1 {
        let on_disk = fs::read(repo.join(path)).unwrap();
        assert_bytes(&format!("exported {path}"), &on_disk, want.as_bytes());
    }
    assert_eq!(
        status_lines(&repo),
        set(&[
            "M config/escapes.json",
            "M notes/crlf.txt",
            "M src/lib.rs",
            "M web/escapes.ts"
        ]),
    );
    git(&repo, &["commit", "-qam", "tx 1"]);

    // ── A body-only edit AFTER multi-byte UTF-8 is spliced in at the right byte offset ──
    let tx = mcp.ok("begin_tx", json!({}))["tx_id"].as_u64().unwrap();
    mcp.ok(
        "replace_in_symbol",
        json!({
            "tx_id": tx, "symbol_id": named(&snap1, LIB, "BRACED_ESCAPE"),
            "old": "\\u{00e9}\"", "new": "\\u{00e9}\\u{00e8}\"",
        }),
    );
    mcp.ok("commit", json!({ "tx_id": tx, "message": "#66: splice" }));
    let (head2, _) = mcp.store.head_snapshot("main").unwrap();
    let rep = mcp.ok(
        "export_git",
        json!({ "out_dir": repo_str, "surgical": true, "base_ref": head1.commit_id }),
    );
    eprintln!("[#66] surgical export after tx 2: {rep}");
    assert_eq!(rep["files_written"], json!([LIB]), "{rep:#}");
    assert_eq!(rep["spliced"], json!([LIB]), "{rep:#}");
    assert_eq!(rep["full_projection"], json!([]), "{rep:#}");
    let mut after2 = after1;
    after2[2] = BRACED_ESCAPE_AFTER.to_string();
    let on_disk = fs::read(repo.join(LIB)).unwrap();
    assert_bytes(
        "spliced src/lib.rs",
        &on_disk,
        join_blocks(&after2).as_bytes(),
    );
    assert_eq!(
        git(&repo, &["diff", "--numstat"]).trim(),
        "1\t1\tsrc/lib.rs"
    );
    git(&repo, &["commit", "-qam", "tx 2"]);

    // ── Stdio framing: hand-written JSON-RPC lines through `SgpServer::handle_jsonrpc` ──
    let init = mcp.rpc_line(&fx(WIRE_INIT));
    assert_eq!(init["id"], json!(1), "{init}");
    let tx = tool_result(&mcp.rpc_line(&fx(WIRE_BEGIN)))["tx_id"]
        .as_u64()
        .unwrap()
        .to_string();
    tool_result(&mcp.rpc_line(&wire(WIRE_CREATE, &[("TXID", &tx)])));
    tool_result(&mcp.rpc_line(&wire(WIRE_COMMIT, &[("TXID", &tx)])));
    let (_, snap3) = mcp.store.head_snapshot("main").unwrap();
    let wire_sid = named(&snap3, LIB, "WIRE");
    let read = tool_result(&mcp.rpc_line(&wire(WIRE_READ, &[("SID", &wire_sid)])));
    let body = read["symbol"]["body"].as_str().unwrap_or_default();
    assert_bytes(
        "stdio read_symbol WIRE",
        body.as_bytes(),
        wire_body().as_bytes(),
    );
    let log = tool_result(&mcp.rpc_line(&fx(WIRE_LOG)));
    let message = log["commits"][0]["message"].as_str().unwrap_or_default();
    assert_bytes(
        "stdio commit message",
        message.as_bytes(),
        wire_message().as_bytes(),
    );
    let rep = mcp.ok(
        "export_git",
        json!({ "out_dir": repo_str, "surgical": true, "base_ref": head2.commit_id }),
    );
    eprintln!("[#66] surgical export after the stdio tx: {rep}");
    assert_eq!(rep["files_written"], json!([LIB]), "{rep:#}");
    let mut after3 = after2;
    after3.push(wire_body());
    let on_disk = fs::read(repo.join(LIB)).unwrap();
    assert_bytes(
        "exported stdio-created WIRE",
        &on_disk,
        join_blocks(&after3).as_bytes(),
    );

    // ── Oracle: re-importing the exported tree reproduces every live body on `main` ──
    let (_, head) = mcp.store.head_snapshot("main").unwrap();
    let oracle = mcp.adapter.import_repo(&repo_str).unwrap();
    assert_eq!(bodies(&oracle), bodies(&head));
}
