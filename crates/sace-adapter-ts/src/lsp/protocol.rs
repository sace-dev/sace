//! JSON-RPC framing, `file://` URI conversion, and LSP payload parsing for the warm `tsgo --lsp`
//! session.

use serde_json::Value;
use std::fmt::Write as _;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ChildStdout;
use std::sync::mpsc::Sender;

/// Largest accepted message from the server.
const MESSAGE_LIMIT: usize = 64 * 1024 * 1024;

/// LSP `DiagnosticSeverity.Error`; warnings and hints (e.g. TS6133 unused) are not failures.
const SEVERITY_ERROR: u64 = 1;

/// One error-severity diagnostic, at a 0-based line and UTF-16 character.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LspDiagnostic {
    pub(crate) line: usize,
    pub(crate) character: usize,
    pub(crate) code: String,
    pub(crate) message: String,
}

/// Workspace location returned by a `textDocument/definition` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LspLocation {
    pub(crate) path: PathBuf,
    pub(crate) line: usize,
    pub(crate) character: usize,
}

/// The answer to a request the server sends the client: no settings, no-op registrations.
pub(super) fn server_request_result(method: &str, message: &Value) -> Value {
    if method == "workspace/configuration" {
        let items = message
            .pointer("/params/items")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        return Value::Array(vec![Value::Null; items]);
    }
    Value::Null
}

pub(super) fn language_id(path: &Path) -> &'static str {
    match path.extension().and_then(std::ffi::OsStr::to_str) {
        Some("tsx") => "typescriptreact",
        Some("jsx") => "javascriptreact",
        Some("js" | "mjs" | "cjs") => "javascript",
        _ => "typescript",
    }
}

/// The error-severity diagnostics of a full `textDocument/diagnostic` report.
pub(super) fn parse_report(report: &Value) -> Result<Vec<LspDiagnostic>, String> {
    let items = report
        .get("items")
        .and_then(Value::as_array)
        .ok_or_else(|| format!("unexpected tsgo --lsp diagnostic report: {report}"))?;
    let mut diagnostics = Vec::new();
    for item in items {
        if item
            .get("severity")
            .and_then(Value::as_u64)
            .is_some_and(|severity| severity != SEVERITY_ERROR)
        {
            continue;
        }
        let position = |field: &str| {
            item.pointer(&format!("/range/start/{field}"))
                .and_then(Value::as_u64)
                .and_then(|value| usize::try_from(value).ok())
        };
        let (Some(line), Some(character)) = (position("line"), position("character")) else {
            return Err(format!("tsgo --lsp diagnostic has no position: {item}"));
        };
        let code = match item.get("code") {
            Some(Value::Number(code)) => code.to_string(),
            Some(Value::String(code)) => code.trim_start_matches("TS").to_owned(),
            _ => "0".to_owned(),
        };
        let message = item
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        diagnostics.push(LspDiagnostic {
            line,
            character,
            code,
            message,
        });
    }
    Ok(diagnostics)
}

pub(super) fn read_messages(stdout: ChildStdout, sender: &Sender<Value>) {
    let mut reader = BufReader::new(stdout);
    while let Ok(Some(message)) = read_frame(&mut reader) {
        if sender.send(message).is_err() {
            return;
        }
    }
}

/// One `Content-Length`-framed JSON-RPC message, or `None` at the end of the stream.
pub(super) fn read_frame(reader: &mut impl BufRead) -> io::Result<Option<Value>> {
    let mut length = None;
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        let header = line.trim_end();
        if header.is_empty() {
            if length.is_some() {
                break;
            }
            continue;
        }
        if let Some((name, value)) = header.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse::<usize>().ok();
        }
    }
    let length = length
        .filter(|length| *length <= MESSAGE_LIMIT)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid Content-Length"))?;
    let mut body = Vec::new();
    reader.take(length as u64).read_to_end(&mut body)?;
    if body.len() != length {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    serde_json::from_slice(&body)
        .map(Some)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

pub(super) fn write_frame(writer: &mut impl Write, message: &Value) -> io::Result<()> {
    let body = message.to_string();
    write!(writer, "Content-Length: {}\r\n\r\n{body}", body.len())?;
    writer.flush()
}

/// The `file://` URI of absolute `path`, on any platform: `\` separators become `/`, a
/// verbatim `\\?\` prefix is dropped, a drive path gains a leading `/` (`file:///C:/...`), a
/// UNC path keeps its host (`file://server/share/...`), and every byte outside the RFC 3986
/// unreserved set, `/` and a drive's `:` is percent-encoded (UTF-8).
pub(crate) fn file_uri(path: &Path) -> String {
    file_uri_from(&path.to_string_lossy())
}

pub(super) fn file_uri_from(path: &str) -> String {
    let path = path.replace('\\', "/");
    let path = if let Some(unc) = path.strip_prefix("//?/UNC/") {
        format!("//{unc}")
    } else {
        path.strip_prefix("//?/").unwrap_or(&path).to_owned()
    };
    let (prefix, rest) = match path.strip_prefix("//") {
        Some(unc) => ("file://", unc),
        None if path.starts_with('/') => ("file://", path.as_str()),
        None => ("file:///", path.as_str()),
    };
    let drive = rest.len() >= 2
        && rest.as_bytes()[0].is_ascii_alphabetic()
        && rest.as_bytes()[1] == b':'
        && prefix == "file:///";
    let mut uri = String::from(prefix);
    for (index, byte) in rest.bytes().enumerate() {
        let keep = byte.is_ascii_alphanumeric()
            || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/')
            || (drive && index == 1);
        if keep {
            uri.push(char::from(byte));
        } else {
            let _ = write!(uri, "%{byte:02X}");
        }
    }
    uri
}

/// Parse an LSP `Location | Location[] | LocationLink[]` definition response.
pub(crate) fn parse_definition_locations(value: &Value) -> Vec<LspLocation> {
    fn parse_one(item: &Value) -> Option<LspLocation> {
        let uri = item
            .get("uri")
            .or_else(|| item.get("targetUri"))
            .and_then(Value::as_str)?;
        let path = file_uri_to_path(uri)?;
        let start = item
            .pointer("/range/start")
            .or_else(|| item.pointer("/targetSelectionRange/start"))
            .or_else(|| item.pointer("/targetRange/start"))?;
        let line = start
            .get("line")
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())?;
        let character = start
            .get("character")
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())?;
        Some(LspLocation {
            path,
            line,
            character,
        })
    }
    match value {
        Value::Object(_) => parse_one(value).into_iter().collect(),
        Value::Array(items) => items.iter().filter_map(parse_one).collect(),
        _ => Vec::new(),
    }
}

/// Convert a `file://` URI into a repository-relative path under `root`.
pub(crate) fn uri_to_relative_path(uri: &str, root: &Path) -> Option<PathBuf> {
    let abs = file_uri_to_path(uri)?;
    if let Ok(rel) = abs.strip_prefix(root) {
        return Some(rel.to_path_buf());
    }
    let canon_root = sace_host::canonical_plain(root).ok()?;
    let canon_abs = sace_host::canonical_plain(&abs).ok()?;
    canon_abs
        .strip_prefix(&canon_root)
        .ok()
        .map(Path::to_path_buf)
}

/// Convert a `file://` URI into a filesystem path.
pub(crate) fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let decoded = decode_percent_uri(rest)?;
    if let Some(after_slash) = decoded.strip_prefix('/') {
        let bytes = after_slash.as_bytes();
        if bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes[2] == b'/' || bytes[2] == b'\\')
        {
            return Some(PathBuf::from(after_slash));
        }
        return Some(PathBuf::from(decoded));
    }
    Some(PathBuf::from(format!("//{decoded}")))
}

fn decode_percent_uri(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok()?;
            let byte = u8::from_str_radix(hex, 16).ok()?;
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}
