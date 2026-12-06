//! CLI argument parsing, data types, JSON helpers, and report formatting for `cargo xtask install`.

use std::ffi::OsString;
use std::fmt::Write as _;
use std::path::PathBuf;

use crate::Result;

/// Help text printed for `cargo xtask install --help`.
pub(super) const INSTALL_HELP: &str = "cargo xtask install [options]\n\n\
Options:\n  \
  --bin-dir <dir>         Target dir (default: ~/.local/bin; Windows: %LOCALAPPDATA%\\sace\\bin or %USERPROFILE%\\.local\\bin)\n  \
  --profile <p>           Cargo profile: release (default) or debug\n  \
  --with-adapters         Also build adapters/rs and install sace-adapter-rs\n  \
  --service <unit>        Stop/start/verify systemd --user unit with auto-rollback\n  \
  --data-dir <dir>        Back up *.sace.db* and registry.json before swapping binaries\n  \
  --clean-sessions        Remove <SACE_HOME>/sgp-sessions/*.json after install\n  \
  --origin <url>          Scope --clean-sessions to sessions matching this origin URL\n  \
  --no-build              Skip running cargo build (install pre-built binaries)\n  \
  --dry-run               Print full plan without modifying disk or running commands\n  \
  --json                  Print summary as JSON\n  \
  -h, --help              Show this help";

/// Cargo build profile for `cargo xtask install`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Profile {
    #[default]
    Release,
    Debug,
}

pub(super) fn profile_str(profile: Profile) -> &'static str {
    match profile {
        Profile::Release => "release",
        Profile::Debug => "debug",
    }
}

/// Parsed CLI options for `cargo xtask install`.
#[expect(
    clippy::struct_excessive_bools,
    reason = "CLI flag struct directly mirrors cargo xtask install boolean switches"
)]
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct InstallArgs {
    pub(crate) bin_dir: Option<PathBuf>,
    pub(crate) profile: Profile,
    pub(crate) with_adapters: bool,
    pub(crate) service: Option<String>,
    pub(crate) data_dir: Option<PathBuf>,
    pub(crate) origin: Option<String>,
    pub(crate) clean_sessions: bool,
    pub(crate) no_build: bool,
    pub(crate) dry_run: bool,
    pub(crate) json: bool,
    pub(crate) help: bool,
}

/// Injectable environment context so tests run deterministically without mutating host state.
#[derive(Debug, Clone)]
pub(crate) struct InstallContext {
    pub(crate) repo_root: PathBuf,
    pub(crate) target_dir: Option<PathBuf>,
    pub(crate) sace_home: PathBuf,
    pub(crate) epoch_s: u64,
    pub(crate) git_sha: String,
}

/// One binary scheduled to be installed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BinarySpec {
    pub(crate) name: String,
    pub(crate) file_name: String,
    pub(crate) source: PathBuf,
    pub(crate) destination: PathBuf,
}

/// One installed binary recorded in `.sace-install.json` and the install summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InstalledBinary {
    pub(crate) name: String,
    pub(crate) file_name: String,
    pub(crate) source: PathBuf,
    pub(crate) destination: PathBuf,
    pub(crate) size_bytes: u64,
    pub(crate) fnv1a_64: String,
}

/// Structured summary of an install run (or dry-run plan).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InstallReport {
    pub(crate) dry_run: bool,
    pub(crate) profile: Profile,
    pub(crate) git_sha: String,
    pub(crate) bin_dir: PathBuf,
    pub(crate) built_commands: Vec<String>,
    pub(crate) installed: Vec<InstalledBinary>,
    pub(crate) target_orphans: Vec<PathBuf>,
    pub(crate) bin_dir_leftovers: Vec<PathBuf>,
    pub(crate) backup_dir: Option<PathBuf>,
    pub(crate) backed_up_files: Vec<String>,
    pub(crate) service: Option<String>,
    pub(crate) sessions_removed: Vec<PathBuf>,
}

fn take_value(
    flags: &[String],
    index: &mut usize,
    flag: &str,
    inline: Option<&str>,
) -> Result<String> {
    let value = if let Some(v) = inline {
        v.to_string()
    } else {
        let Some(next) = flags.get(*index + 1) else {
            return Err(format!("`{flag}` requires a value"));
        };
        *index += 1;
        next.clone()
    };
    if value.is_empty() || value.as_bytes().contains(&0) {
        return Err(format!("`{flag}` value must be non-empty and NUL-free"));
    }
    Ok(value)
}

/// Parse `cargo xtask install` flags.
// @sace-calls take_value
pub(crate) fn parse_args(flags: &[String]) -> Result<InstallArgs> {
    let mut args = InstallArgs::default();
    let mut i = 0;
    while i < flags.len() {
        let raw = flags[i].as_str();
        let (flag, inline) = match raw.split_once('=') {
            Some((k, v)) if k.starts_with("--") => (k, Some(v)),
            _ => (raw, None),
        };
        match flag {
            "-h" | "--help" => args.help = true,
            "--with-adapters" => args.with_adapters = true,
            "--clean-sessions" => args.clean_sessions = true,
            "--no-build" => args.no_build = true,
            "--dry-run" => args.dry_run = true,
            "--json" => args.json = true,
            "--bin-dir" => {
                args.bin_dir = Some(PathBuf::from(take_value(flags, &mut i, flag, inline)?));
            }
            "--profile" => {
                args.profile = match take_value(flags, &mut i, flag, inline)?.as_str() {
                    "release" => Profile::Release,
                    "debug" => Profile::Debug,
                    other => {
                        return Err(format!(
                            "invalid `--profile` `{other}` (expected `release` or `debug`)"
                        ));
                    }
                };
            }
            "--service" => {
                let unit = take_value(flags, &mut i, flag, inline)?;
                if unit.starts_with('-')
                    || unit.chars().any(char::is_whitespace)
                    || unit.contains(['/', '\\'])
                {
                    return Err(format!("invalid `--service` unit name `{unit}`"));
                }
                args.service = Some(unit);
            }
            "--data-dir" => {
                args.data_dir = Some(PathBuf::from(take_value(flags, &mut i, flag, inline)?));
            }
            "--origin" => args.origin = Some(take_value(flags, &mut i, flag, inline)?),
            other => {
                return Err(format!(
                    "unknown `install` flag `{other}` (try `cargo xtask install --help`)"
                ));
            }
        }
        i += 1;
    }
    if args.origin.is_some() && !args.clean_sessions {
        return Err("`--origin` requires `--clean-sessions`".to_string());
    }
    Ok(args)
}

/// Pure, testable default `--bin-dir` resolver.
pub(crate) fn default_bin_dir_from(
    is_windows: bool,
    local_appdata: Option<OsString>,
    home: Option<PathBuf>,
) -> Result<PathBuf> {
    if is_windows && let Some(local) = local_appdata.filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(local).join("sace").join("bin"));
    }
    let home =
        home.ok_or_else(|| "cannot resolve default --bin-dir; pass --bin-dir".to_string())?;
    Ok(home.join(".local").join("bin"))
}

pub(super) fn short_sha(sha: &str) -> String {
    let clean: String = sha
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(12)
        .collect();
    if clean.is_empty() {
        "unknown".to_string()
    } else {
        clean
    }
}

pub(super) fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn skip_ws(bytes: &[u8], mut pos: usize) -> usize {
    while matches!(bytes.get(pos), Some(b' ' | b'\t' | b'\r' | b'\n')) {
        pos += 1;
    }
    pos
}

fn parse_json_string(bytes: &[u8], pos: usize) -> Option<(String, usize)> {
    if bytes.get(pos) != Some(&b'"') {
        return None;
    }
    let (mut i, mut out) = (pos + 1, String::new());
    while i < bytes.len() {
        match bytes[i] {
            b'"' => return Some((out, i + 1)),
            b'\\' => {
                i += 1;
                match *bytes.get(i)? {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000C}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let hex = std::str::from_utf8(bytes.get(i + 1..i + 5)?).ok()?;
                        out.push(char::from_u32(u32::from_str_radix(hex, 16).ok()?)?);
                        i += 4;
                    }
                    _ => return None,
                }
                i += 1;
            }
            b if b < 0x20 => return None,
            _ => {
                let ch = std::str::from_utf8(&bytes[i..]).ok()?.chars().next()?;
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    None
}

// @sace-calls skip_ws
// @sace-calls parse_json_string
fn skip_json_value(bytes: &[u8], pos: usize) -> Option<usize> {
    let pos = skip_ws(bytes, pos);
    match *bytes.get(pos)? {
        b'"' => parse_json_string(bytes, pos).map(|(_, next)| next),
        open @ (b'{' | b'[') => {
            let (close, is_obj) = if open == b'{' {
                (b'}', true)
            } else {
                (b']', false)
            };
            let mut cur = skip_ws(bytes, pos + 1);
            if bytes.get(cur) == Some(&close) {
                return Some(cur + 1);
            }
            loop {
                if is_obj {
                    let (_, next) = parse_json_string(bytes, cur)?;
                    cur = skip_ws(bytes, next);
                    if bytes.get(cur) != Some(&b':') {
                        return None;
                    }
                    cur = skip_ws(bytes, cur + 1);
                }
                cur = skip_ws(bytes, skip_json_value(bytes, cur)?);
                match bytes.get(cur) {
                    Some(b',') => cur = skip_ws(bytes, cur + 1),
                    Some(&b) if b == close => return Some(cur + 1),
                    _ => return None,
                }
            }
        }
        b't' if bytes.get(pos..pos + 4) == Some(b"true") => Some(pos + 4),
        b'f' if bytes.get(pos..pos + 5) == Some(b"false") => Some(pos + 5),
        b'n' if bytes.get(pos..pos + 4) == Some(b"null") => Some(pos + 4),
        b'-' | b'0'..=b'9' => {
            let mut end = pos + 1;
            while matches!(
                bytes.get(end),
                Some(b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-')
            ) {
                end += 1;
            }
            Some(end)
        }
        _ => None,
    }
}

/// Extract a top-level string value for `target_key` from a JSON object (pure std).
// @sace-calls skip_ws
// @sace-calls parse_json_string
// @sace-calls skip_json_value
pub(crate) fn extract_json_top_level_string(input: &str, target_key: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut pos = skip_ws(bytes, 0);
    if bytes.get(pos) != Some(&b'{') {
        return None;
    }
    pos = skip_ws(bytes, pos + 1);
    if bytes.get(pos) == Some(&b'}') {
        return None;
    }
    loop {
        let (key, next) = parse_json_string(bytes, pos)?;
        pos = skip_ws(bytes, next);
        if bytes.get(pos) != Some(&b':') {
            return None;
        }
        pos = skip_ws(bytes, pos + 1);
        if key == target_key && bytes.get(pos) == Some(&b'"') {
            return parse_json_string(bytes, pos).map(|(val, _)| val);
        }
        pos = skip_ws(bytes, skip_json_value(bytes, pos)?);
        match bytes.get(pos) {
            Some(b',') => pos = skip_ws(bytes, pos + 1),
            _ => return None,
        }
    }
}

/// Format [`InstallReport`] as JSON.
// @sace-calls json_escape
// @sace-calls profile_str
pub(crate) fn format_report_json(report: &InstallReport) -> String {
    let arr_str = |xs: &[String]| {
        format!(
            "[{}]",
            xs.iter()
                .map(|s| json_escape(s))
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    let arr_path = |xs: &[PathBuf]| {
        format!(
            "[{}]",
            xs.iter()
                .map(|p| json_escape(&p.to_string_lossy()))
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    let bins: Vec<String> = report
        .installed
        .iter()
        .map(|b| {
            format!(
                "{{\"name\": {}, \"file_name\": {}, \"source\": {}, \"destination\": {}, \"size_bytes\": {}, \"fnv1a_64\": {}}}",
                json_escape(&b.name),
                json_escape(&b.file_name),
                json_escape(&b.source.to_string_lossy()),
                json_escape(&b.destination.to_string_lossy()),
                b.size_bytes,
                json_escape(&b.fnv1a_64),
            )
        })
        .collect();
    let backup = report
        .backup_dir
        .as_ref()
        .map_or_else(|| "null".to_string(), |d| json_escape(&d.to_string_lossy()));
    let service = report
        .service
        .as_deref()
        .map_or_else(|| "null".to_string(), json_escape);
    format!(
        "{{\n  \"dry_run\": {},\n  \"profile\": {},\n  \"git_sha\": {},\n  \"bin_dir\": {},\n  \"built\": {},\n  \"installed\": [{}],\n  \"target_orphans_removed\": {},\n  \"bin_dir_leftovers_removed\": {},\n  \"backup_dir\": {},\n  \"backed_up_files\": {},\n  \"service\": {},\n  \"sessions_removed\": {}\n}}",
        report.dry_run,
        json_escape(profile_str(report.profile)),
        json_escape(&report.git_sha),
        json_escape(&report.bin_dir.to_string_lossy()),
        arr_str(&report.built_commands),
        bins.join(", "),
        arr_path(&report.target_orphans),
        arr_path(&report.bin_dir_leftovers),
        backup,
        arr_str(&report.backed_up_files),
        service,
        arr_path(&report.sessions_removed),
    )
}

/// Format [`InstallReport`] as a human-readable summary.
// @sace-calls profile_str
// @sace-calls short_sha
pub(crate) fn format_report_human(report: &InstallReport) -> String {
    let tag = if report.dry_run { " [dry-run]" } else { "" };
    let mut out = String::new();
    let _ = writeln!(
        out,
        "xtask install{tag}: profile={} git_sha={} bin_dir={}",
        profile_str(report.profile),
        short_sha(&report.git_sha),
        report.bin_dir.display()
    );
    for cmd in &report.built_commands {
        let _ = writeln!(out, "  build: {cmd}");
    }
    for b in &report.installed {
        let _ = writeln!(
            out,
            "  install: {} -> {} ({} bytes, fnv1a={})",
            b.source.display(),
            b.destination.display(),
            b.size_bytes,
            b.fnv1a_64
        );
    }
    if let Some(dir) = &report.backup_dir {
        let _ = writeln!(
            out,
            "  backup: {} ({} files)",
            dir.display(),
            report.backed_up_files.len()
        );
    }
    if let Some(unit) = &report.service {
        let _ = writeln!(
            out,
            "  service: {unit} (stop -> swap -> start -> is-active)"
        );
    }
    for p in &report.target_orphans {
        let _ = writeln!(out, "  sweep target orphan: {}", p.display());
    }
    for p in &report.bin_dir_leftovers {
        let _ = writeln!(out, "  sweep bin-dir leftover: {}", p.display());
    }
    for p in &report.sessions_removed {
        let _ = writeln!(out, "  clean session: {}", p.display());
    }
    out
}
