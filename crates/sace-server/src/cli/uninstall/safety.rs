//! Safety invariants for `sace uninstall`: wipe-target validation, service-name validation,
//! and Windows deferred self-delete command construction.

use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use super::super::Result;

/// Files or subdirectories that identify a real SACE home or server data directory.
const SACE_DATA_MARKERS: &[&str] = &[
    "registry.json",
    "tokens.json",
    "serve.json",
    "server.lock.json",
    "session.key",
    "sgp-sessions",
    "remotes.toml",
    "local-admin.token",
];

/// Why [`validate_wipe_target_with_homes`] refused to wipe a directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum WipeRefusal {
    /// Inherently dangerous path (root, user home, traversal, symlink, non-directory).
    Dangerous(String),
    /// Path does not exist on disk.
    Missing(String),
    /// Directory exists but contains no recognizable SACE marker.
    NoSaceMarker(String),
}

impl fmt::Display for WipeRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Dangerous(msg) | Self::Missing(msg) | Self::NoSaceMarker(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for WipeRefusal {}

/// Strip trailing path separators (and trailing `.` segments) while preserving filesystem roots
/// such as `/` or `C:\`, so `fs::symlink_metadata` inspects a symlink itself rather than
/// following it.
pub(super) fn strip_trailing_separators(path: &Path) -> PathBuf {
    path.components().collect()
}

pub(super) fn has_parent_traversal(path: &Path) -> bool {
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return true;
    }
    path.to_str()
        .is_some_and(|text| text.split(['/', '\\']).any(|segment| segment == ".."))
}

fn is_windows_root_str(text: &str) -> bool {
    let trimmed = text.strip_prefix(r"\\?\").unwrap_or(text);
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let rest = &trimmed[2..];
        return rest.is_empty() || rest.chars().all(|ch| ch == '\\' || ch == '/');
    }
    if let Some(unc) = trimmed.strip_prefix(r"\\") {
        let parts: Vec<&str> = unc.split('\\').filter(|part| !part.is_empty()).collect();
        return parts.len() <= 2;
    }
    false
}

// @sace-calls is_windows_root_str
pub(super) fn is_filesystem_root(path: &Path) -> bool {
    if path.parent().is_none() {
        return true;
    }
    path.to_str().is_some_and(is_windows_root_str)
}

fn normalize_lexical(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let trimmed = raw.trim_end_matches(['/', '\\']);
    if cfg!(windows) {
        trimmed.to_ascii_lowercase()
    } else {
        trimmed.to_owned()
    }
}

// @sace-calls normalize_lexical
pub(super) fn matches_any_home_lexical(path: &Path, homes: &[PathBuf]) -> bool {
    let norm = normalize_lexical(path);
    homes.iter().any(|home| normalize_lexical(home) == norm)
}

// @sace-calls has_parent_traversal
// @sace-calls is_filesystem_root
// @sace-calls matches_any_home_lexical
fn check_lexical_safety(path: &Path, homes: &[PathBuf]) -> std::result::Result<(), WipeRefusal> {
    if path.as_os_str().is_empty() {
        return Err(WipeRefusal::Dangerous(
            "refusing to wipe an empty data directory path".to_owned(),
        ));
    }
    if has_parent_traversal(path) {
        return Err(WipeRefusal::Dangerous(format!(
            "refusing to wipe path containing `..` traversal: {}",
            path.display()
        )));
    }
    if is_filesystem_root(path) {
        return Err(WipeRefusal::Dangerous(format!(
            "refusing to wipe filesystem root: {}",
            path.display()
        )));
    }
    if matches_any_home_lexical(path, homes) {
        return Err(WipeRefusal::Dangerous(format!(
            "refusing to wipe user home directory: {}",
            path.display()
        )));
    }
    Ok(())
}

// @sace-calls strip_trailing_separators
fn check_target_metadata(abs: &Path) -> std::result::Result<(), WipeRefusal> {
    let inspect = strip_trailing_separators(abs);
    let meta = match fs::symlink_metadata(&inspect) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return Err(WipeRefusal::Missing(format!(
                "SACE data directory does not exist: {}",
                inspect.display()
            )));
        }
        Err(err) => {
            return Err(WipeRefusal::Dangerous(format!(
                "cannot inspect wipe target {}: {err}",
                inspect.display()
            )));
        }
    };
    if meta.file_type().is_symlink() {
        return Err(WipeRefusal::Dangerous(format!(
            "refusing to wipe symlink target: {}",
            inspect.display()
        )));
    }
    if !meta.is_dir() {
        return Err(WipeRefusal::Dangerous(format!(
            "refusing to wipe non-directory path: {}",
            inspect.display()
        )));
    }
    Ok(())
}

pub(super) fn reject_home_or_ancestor(
    abs: &Path,
    canonical: &Path,
    homes: &[PathBuf],
) -> std::result::Result<(), WipeRefusal> {
    for home in homes {
        let home_abs = std::path::absolute(home).unwrap_or_else(|_| home.clone());
        let home_canon = sace_host::canonical_plain(&home_abs).unwrap_or(home_abs);
        if abs == home || canonical == home || canonical == home_canon {
            return Err(WipeRefusal::Dangerous(format!(
                "refusing to wipe user home directory: {}",
                canonical.display()
            )));
        }
        if home_canon.starts_with(canonical) {
            return Err(WipeRefusal::Dangerous(format!(
                "refusing to wipe ancestor of user home directory: {}",
                canonical.display()
            )));
        }
    }
    Ok(())
}

fn dir_contains_marker(dir: &Path) -> std::io::Result<bool> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if SACE_DATA_MARKERS.contains(&name) || name.ends_with(".sace.db") {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Returns `true` when `dir` (or its real non-symlink `data/` subdirectory) contains at least
/// one SACE state marker.
// @sace-calls dir_contains_marker
pub(super) fn has_sace_marker(dir: &Path) -> std::io::Result<bool> {
    if dir_contains_marker(dir)? {
        return Ok(true);
    }
    let nested = dir.join("data");
    match fs::symlink_metadata(&nested) {
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => dir_contains_marker(&nested),
        Ok(_) => Ok(false),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

/// Collect `HOME` and `USERPROFILE` values from the process environment.
pub(super) fn user_home_dirs() -> Vec<PathBuf> {
    let mut homes = Vec::new();
    for key in ["HOME", "USERPROFILE"] {
        if let Some(val) = std::env::var_os(key)
            && !val.is_empty()
        {
            homes.push(PathBuf::from(val));
        }
    }
    homes
}

/// Pure testable core of [`validate_wipe_target`] with explicit home directories.
// @sace-calls check_lexical_safety
// @sace-calls strip_trailing_separators
// @sace-calls is_filesystem_root
// @sace-calls check_target_metadata
// @sace-calls reject_home_or_ancestor
// @sace-calls has_sace_marker
pub(super) fn validate_wipe_target_with_homes(
    path: &Path,
    homes: &[PathBuf],
) -> std::result::Result<PathBuf, WipeRefusal> {
    check_lexical_safety(path, homes)?;
    let abs = std::path::absolute(path).map_err(|err| {
        WipeRefusal::Dangerous(format!(
            "cannot resolve absolute path for {}: {err}",
            path.display()
        ))
    })?;
    let abs = strip_trailing_separators(&abs);
    if is_filesystem_root(&abs) {
        return Err(WipeRefusal::Dangerous(format!(
            "refusing to wipe filesystem root: {}",
            abs.display()
        )));
    }
    check_target_metadata(&abs)?;
    let canonical = sace_host::canonical_plain(&abs).map_err(|err| {
        WipeRefusal::Dangerous(format!(
            "cannot canonicalize wipe target {}: {err}",
            abs.display()
        ))
    })?;
    if is_filesystem_root(&canonical) {
        return Err(WipeRefusal::Dangerous(format!(
            "refusing to wipe filesystem root: {}",
            canonical.display()
        )));
    }
    reject_home_or_ancestor(&abs, &canonical, homes)?;
    if !has_sace_marker(&canonical).map_err(|err| {
        WipeRefusal::Dangerous(format!(
            "cannot inspect markers in {}: {err}",
            canonical.display()
        ))
    })? {
        return Err(WipeRefusal::NoSaceMarker(format!(
            "refusing to wipe {} because it contains no SACE marker \
             (registry.json, tokens.json, serve.json, session.key, sgp-sessions, \
             remotes.toml, local-admin.token, or *.sace.db)",
            canonical.display()
        )));
    }
    Ok(canonical)
}

/// Validate that `path` is a real, non-symlink SACE data/home directory safe to delete.
///
/// Refuses filesystem roots, `$HOME` / `USERPROFILE` (and their ancestors), `..` traversal,
/// symlinks, non-directories, and any directory without a SACE marker.
// @sace-calls user_home_dirs
// @sace-calls validate_wipe_target_with_homes
pub(super) fn validate_wipe_target(path: &Path) -> std::result::Result<PathBuf, WipeRefusal> {
    let homes = user_home_dirs();
    validate_wipe_target_with_homes(path, &homes)
}

/// Reject empty, flag-like, path-like, shell-metacharacter, control-character, or
/// leading/trailing/repeated-whitespace `--service` names. Internal single ASCII spaces
/// (such as Windows `"SACE Server"`) are permitted.
pub(super) fn validate_service_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.starts_with('-')
        || name.starts_with(char::is_whitespace)
        || name.ends_with(char::is_whitespace)
        || name.contains("  ")
        || name.chars().any(|ch| {
            ch.is_control()
                || (ch.is_whitespace() && ch != ' ')
                || matches!(
                    ch,
                    '/' | '\\'
                        | '"'
                        | '\''
                        | ';'
                        | '&'
                        | '|'
                        | '$'
                        | '`'
                        | '<'
                        | '>'
                        | '^'
                        | '%'
                        | '!'
                )
        })
    {
        return Err(format!("invalid --service name `{name}`").into());
    }
    Ok(())
}

/// Build safe `cmd.exe` arguments to delete the running `sace.exe` right after process exit.
///
/// Pure and platform-independent so unit tests verify escaping and refusal of unsafe paths on
/// Linux, macOS, and Windows.
// @sace-calls has_parent_traversal
pub(super) fn build_windows_self_delete_args(exe_path: &Path) -> Result<Vec<String>> {
    let plain = sace_host::plain_path(exe_path);
    let raw = plain
        .to_str()
        .ok_or("cannot schedule Windows self-delete for non-UTF-8 executable path")?;
    let stripped = raw.strip_prefix(r"\\?\").unwrap_or(raw);
    if stripped.is_empty() {
        return Err("cannot schedule Windows self-delete for empty path".into());
    }
    if has_parent_traversal(Path::new(stripped)) {
        return Err(format!(
            "refusing Windows self-delete for path with `..` traversal: {stripped}"
        )
        .into());
    }
    if stripped.chars().any(|ch| {
        ch.is_control()
            || matches!(
                ch,
                '"' | '%' | '!' | '&' | '|' | '<' | '>' | '^' | ';' | '`'
            )
    }) {
        return Err(format!(
            "refusing Windows self-delete for path with unsafe shell characters: {stripped}"
        )
        .into());
    }
    Ok(vec![
        "/C".to_owned(),
        format!("ping 127.0.0.1 -n 2 >NUL & del /F /Q \"{stripped}\""),
    ])
}

/// Spawn the hidden `cmd.exe` self-delete helper on Windows right before returning `Ok`.
#[cfg(windows)]
// @sace-calls build_windows_self_delete_args
pub(super) fn spawn_windows_self_delete(exe_path: &Path) -> Result<()> {
    use std::os::windows::process::CommandExt;
    use std::process::Stdio;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let args = build_windows_self_delete_args(exe_path)?;
    let command_line = args
        .get(1)
        .ok_or("missing Windows self-delete command line")?;
    let mut command = sace_host::command("cmd.exe");
    command
        .arg("/C")
        .raw_arg(command_line)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW);
    let _child = command.spawn()?;
    Ok(())
}
