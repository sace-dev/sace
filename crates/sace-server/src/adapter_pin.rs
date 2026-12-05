//! Adapter bundle pinning (issue #139): a stdio adapter registered as a command that points into a
//! mutable checkout (`node <sace>/adapters/ts/dist/index.js`) is copied into the data dir as an
//! immutable, content-addressed bundle (`{data_dir}/adapters/{language}@{hash16}/`) and run from
//! there. Rebuilding, pulling or switching branches in the source checkout no longer changes the
//! adapter a running server (or a respawned sidecar, #100) uses; promoting a new build is the
//! explicit `sace-server repo pin` step.
//!
//! # What is pinned
//!
//! [`locate_bundle`] reads the adapter's argv:
//!
//! * a **script handed to an interpreter** (the first non-flag argument after the program that is
//!   an existing file): if the script's directory or its parent holds a package manifest
//!   (`package.json`, `composer.json`, `pyproject.toml`), that whole package directory is pinned,
//!   `node_modules` / `vendor` included, so the copy resolves its dependencies exactly like the
//!   source did (`dist/index.js` + `package.json` `"type"` + `node_modules`). Otherwise only the
//!   script file is pinned (the stdlib-only Python adapter);
//! * otherwise an **explicit program path** (`/opt/sace/bin/sace-adapter-go`): the binary itself.
//!
//! Builtin routes, and programs found on `PATH` with no script argument, have nothing to pin.
//! The interpreter (`node`, `python`, `php`) is never copied: it is the host's runtime, not part
//! of the adapter bundle.
//!
//! Symlinks and Windows junctions inside a bundle are followed and copied as real files (a cycle
//! is skipped), so the pin never points back into the mutable tree. `.git` directories are
//! skipped. Bundles above [`MAX_PIN_FILES`] files or [`MAX_PIN_BYTES`] bytes are refused (pin a
//! narrower command or register with `--no-pin`).
//!
//! # Content addressing
//!
//! The hash is SHA-256 over every file's `/`-separated relative path and bytes in sorted path
//! order, computed over the COPY that will run (never over the source mid-rebuild). Identical
//! bundles share one directory; an existing pin is never rewritten or deleted, so a pin a running
//! server still executes (and on Windows may hold locked) stays untouched when a newer build is
//! pinned beside it.

use crate::registry::is_builtin_adapter;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Directory under the data dir holding every pinned bundle.
pub const PINS_DIR: &str = "adapters";

/// Package manifests that mark a script's bundle root (checked in the script's directory and its
/// parent, e.g. `adapters/ts/dist/index.js` -> `adapters/ts/package.json`).
pub const PACKAGE_MANIFESTS: &[&str] = &["package.json", "composer.json", "pyproject.toml"];

/// Largest bundle (file count) that is pinned; bigger ones are refused.
pub const MAX_PIN_FILES: usize = 50_000;

/// Largest bundle (total bytes) that is pinned; bigger ones are refused.
pub const MAX_PIN_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// File-count and byte budget of one bundle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Limits {
    files: usize,
    bytes: u64,
}

const LIMITS: Limits = Limits {
    files: MAX_PIN_FILES,
    bytes: MAX_PIN_BYTES,
};

/// Hex digits of the content hash used in a pin directory name (the registry keeps all 64).
const DIR_HASH_LEN: usize = 16;

/// One pinned adapter, persisted per language in `registry.json` (`pins`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdapterPin {
    /// SHA-256 (hex) of the pinned bundle.
    pub hash: String,
    /// The command as registered, pointing at the mutable source: `repo pin` re-pins from it.
    pub source_command: Vec<String>,
    /// The source bundle that was copied (a package directory or a single file).
    pub source: PathBuf,
    /// The pinned copy (`{data_dir}/adapters/{language}@{hash16}`).
    pub bundle: PathBuf,
}

/// Failures while pinning or inspecting a bundle.
#[derive(Debug, thiserror::Error)]
pub enum PinError {
    #[error("i/o error on `{}`: {source}", path.display())]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error(
        "adapter bundle `{}` is too large to pin (over {max_files} files or {max_bytes} bytes): point the command at a narrower bundle or register with --no-pin",
        root.display()
    )]
    TooLarge {
        root: PathBuf,
        max_files: usize,
        max_bytes: u64,
    },
}

fn io_err(path: &Path) -> impl FnOnce(std::io::Error) -> PinError + '_ {
    move |source| PinError::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// How a bundle is laid out on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum BundleKind {
    /// A single file (a native binary or a standalone script).
    File,
    /// A package directory (manifest + build output + installed dependencies).
    Package,
}

/// The part of an adapter command that [`pin_command`] copies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundleSource {
    /// Index of the argv element that names the entry file.
    pub arg_index: usize,
    /// Absolute path of the entry file (the script or binary).
    pub entry: PathBuf,
    /// Absolute path of the bundle root (`entry` itself for [`BundleKind::File`]).
    pub root: PathBuf,
    pub kind: BundleKind,
}

/// `true` for an in-process route (`builtin`, or the text adapter's `builtin:<patterns>`).
pub fn is_builtin_command(command: &[String]) -> bool {
    is_builtin_adapter(command)
        || command
            .first()
            .is_some_and(|program| program.starts_with("builtin:"))
}

/// Locate the bundle of `command` (see the module docs); `None` when there is nothing to pin.
///
/// Walks every ancestor of the script entry up to the nearest package manifest (stopping at a
/// `.git` boundary so standalone scripts never climb into an unrelated parent directory), and
/// skips interpreter flag values such as `--loader ./hooks.mjs` (#222 M11).
pub fn locate_bundle(command: &[String]) -> Option<BundleSource> {
    if is_builtin_command(command) {
        return None;
    }
    let mut arg_index = 1;
    let mut end_of_flags = false;
    while let Some(arg) = command.get(arg_index) {
        if !end_of_flags {
            if arg == "--" {
                end_of_flags = true;
                arg_index += 1;
                continue;
            }
            if arg.starts_with('-') {
                arg_index += if !arg.contains('=') && interpreter_flag_takes_value(arg) {
                    2
                } else {
                    1
                };
                continue;
            }
        }
        if !Path::new(arg).is_file() {
            arg_index += 1;
            continue;
        }
        let entry = absolute(Path::new(arg));
        let mut package_root = None;
        if let Some(parent) = entry.parent() {
            for dir in parent.ancestors() {
                if PACKAGE_MANIFESTS.iter().any(|m| dir.join(m).is_file()) {
                    package_root = Some(dir.to_path_buf());
                    break;
                }
                if dir.join(".git").exists() {
                    break;
                }
            }
        }
        return Some(match package_root {
            Some(root) => BundleSource {
                arg_index,
                entry,
                root,
                kind: BundleKind::Package,
            },
            None => BundleSource {
                arg_index,
                root: entry.clone(),
                entry,
                kind: BundleKind::File,
            },
        });
    }
    let program = command.first()?;
    let explicit_path = program.contains('/') || program.contains('\\');
    if explicit_path && Path::new(program).is_file() {
        let entry = absolute(Path::new(program));
        return Some(BundleSource {
            arg_index: 0,
            root: entry.clone(),
            entry,
            kind: BundleKind::File,
        });
    }
    None
}

fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

/// `{data_dir}/adapters`, absolute.
pub fn pins_root(data_dir: &Path) -> PathBuf {
    absolute(&data_dir.join(PINS_DIR))
}

/// Pin `command`'s bundle under `data_dir` and return the command rewritten to run the pinned
/// copy plus its [`AdapterPin`]; `Ok(None)` when there is nothing to pin (builtin, `PATH`
/// program).
pub fn pin_command(
    data_dir: &Path,
    language: &str,
    command: &[String],
) -> Result<Option<(Vec<String>, AdapterPin)>, PinError> {
    let Some(source) = locate_bundle(command) else {
        return Ok(None);
    };
    let (hash, bundle) = pin_bundle(&pins_root(data_dir), language, &source)?;
    let entry_in_bundle = match source.kind {
        BundleKind::File => bundle.join(file_name(&source.entry)),
        BundleKind::Package => {
            let rel = source
                .entry
                .strip_prefix(&source.root)
                .map_err(|_| PinError::Io {
                    path: source.entry.clone(),
                    source: std::io::Error::other("entry is outside its package root"),
                })?;
            bundle.join(rel)
        }
    };
    let mut pinned = command.to_vec();
    if let Some(slot) = pinned.get_mut(source.arg_index) {
        *slot = entry_in_bundle.to_string_lossy().into_owned();
    }
    Ok(Some((
        pinned,
        AdapterPin {
            hash,
            source_command: command.to_vec(),
            source: source.root,
            bundle,
        },
    )))
}

fn file_name(path: &Path) -> std::ffi::OsString {
    path.file_name().map(ToOwned::to_owned).unwrap_or_default()
}

/// Copy `source` into a fresh temp dir under `pins_root`, hash the copy and rename it to
/// `{language}@{hash16}` (reusing an identical existing pin). Returns `(hash, pin_dir)`.
fn pin_bundle(
    pins_root: &Path,
    language: &str,
    source: &BundleSource,
) -> Result<(String, PathBuf), PinError> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    fs::create_dir_all(pins_root).map_err(io_err(pins_root))?;
    let files = bundle_files(&source.root, source.kind, LIMITS)?;
    let tmp = pins_root.join(format!(
        ".tmp-{}-{}-{}",
        sanitize(language),
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&tmp);
    let result = copy_files(&files, &tmp).and_then(|()| {
        let hash = hash_files(&bundle_files(&tmp, BundleKind::Package, LIMITS)?)?;
        let short = hash.get(..DIR_HASH_LEN).unwrap_or(&hash);
        let dest = pins_root.join(format!("{}@{short}", sanitize(language)));
        if dest.exists() {
            // Content-addressed: an identical pin already exists (and may be running).
            return Ok((hash, dest));
        }
        rename_with_retry(&tmp, &dest)?;
        Ok((hash, dest))
    });
    // Gone after a successful rename; a leftover (reused pin or failure) is removed.
    let _ = fs::remove_dir_all(&tmp);
    result
}

/// Windows can briefly refuse a directory rename while an antivirus or indexer holds a handle on
/// a freshly written file: retry a few times before failing.
fn rename_with_retry(from: &Path, to: &Path) -> Result<(), PinError> {
    let mut attempt = 0;
    loop {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            // A concurrent pin of the same content won the race: theirs is identical.
            Err(_) if to.is_dir() => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied && attempt < 10 => {
                attempt += 1;
                std::thread::sleep(std::time::Duration::from_millis(50 * attempt));
            }
            Err(e) => return Err(io_err(to)(e)),
        }
    }
}

/// A language name safe for a directory name.
fn sanitize(language: &str) -> String {
    language
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// One file of a bundle: its `/`-separated path relative to the bundle root and where to read it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct BundleFile {
    rel: String,
    path: PathBuf,
}

/// Every file of the bundle at `root`, sorted by relative path. Links are followed (a directory
/// link that loops back into its own ancestry is skipped); `.git` is skipped.
fn bundle_files(
    root: &Path,
    kind: BundleKind,
    limits: Limits,
) -> Result<Vec<BundleFile>, PinError> {
    if kind == BundleKind::File {
        let meta = fs::metadata(root).map_err(io_err(root))?;
        if !meta.is_file() {
            return Err(PinError::Io {
                path: root.to_path_buf(),
                source: std::io::Error::other("not a file"),
            });
        }
        return Ok(vec![BundleFile {
            rel: file_name(root).to_string_lossy().into_owned(),
            path: root.to_path_buf(),
        }]);
    }
    let mut walker = Walker {
        root,
        limits,
        ancestry: Vec::new(),
        files: Vec::new(),
        bytes: 0,
    };
    walker.walk(root, "")?;
    let mut files = walker.files;
    files.sort_by(|a, b| a.rel.cmp(&b.rel));
    Ok(files)
}

/// Depth-first bundle walk with a cycle guard (the canonical directories on the current path).
struct Walker<'a> {
    root: &'a Path,
    limits: Limits,
    ancestry: Vec<PathBuf>,
    files: Vec<BundleFile>,
    bytes: u64,
}

impl Walker<'_> {
    fn walk(&mut self, dir: &Path, prefix: &str) -> Result<(), PinError> {
        let canonical = sace_host::canonical_plain(dir).map_err(io_err(dir))?;
        if self.ancestry.contains(&canonical) {
            return Ok(());
        }
        self.ancestry.push(canonical);
        let mut entries: Vec<fs::DirEntry> = fs::read_dir(dir)
            .map_err(io_err(dir))?
            .collect::<Result<_, _>>()
            .map_err(io_err(dir))?;
        entries.sort_by_key(fs::DirEntry::file_name);
        for entry in entries {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name == ".git" {
                continue;
            }
            let path = entry.path();
            let rel = if prefix.is_empty() {
                name.to_string()
            } else {
                format!("{prefix}/{name}")
            };
            // `metadata` follows symlinks and junctions: the pin holds the content they point at.
            let Ok(meta) = fs::metadata(&path) else {
                // A dangling link carries no content the adapter could load.
                continue;
            };
            if meta.is_dir() {
                self.walk(&path, &rel)?;
            } else if meta.is_file() {
                self.bytes += meta.len();
                self.files.push(BundleFile { rel, path });
                if self.files.len() > self.limits.files || self.bytes > self.limits.bytes {
                    return Err(PinError::TooLarge {
                        root: self.root.to_path_buf(),
                        max_files: self.limits.files,
                        max_bytes: self.limits.bytes,
                    });
                }
            }
        }
        self.ancestry.pop();
        Ok(())
    }
}

fn copy_files(files: &[BundleFile], dest: &Path) -> Result<(), PinError> {
    fs::create_dir_all(dest).map_err(io_err(dest))?;
    for file in files {
        let target = file
            .rel
            .split('/')
            .fold(dest.to_path_buf(), |p, c| p.join(c));
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(io_err(parent))?;
        }
        // `fs::copy` keeps the permission bits, so a pinned native binary stays executable.
        fs::copy(&file.path, &target).map_err(io_err(&file.path))?;
    }
    Ok(())
}

fn hash_files(files: &[BundleFile]) -> Result<String, PinError> {
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    for file in files {
        hasher.update(file.rel.as_bytes());
        hasher.update([0u8]);
        let mut reader = fs::File::open(&file.path).map_err(io_err(&file.path))?;
        let len = reader.metadata().map_err(io_err(&file.path))?.len();
        hasher.update(len.to_le_bytes());
        loop {
            let n = reader.read(&mut buf).map_err(io_err(&file.path))?;
            if n == 0 {
                break;
            }
            hasher.update(buf.get(..n).unwrap_or_default());
        }
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    Ok(hex)
}

/// Content hash of the bundle at `root`, as [`pin_command`] computes it. A single source file
/// hashes exactly like its pinned copy (a directory holding just that file).
pub fn hash_bundle(root: &Path) -> Result<String, PinError> {
    let kind = if fs::metadata(root).map_err(io_err(root))?.is_dir() {
        BundleKind::Package
    } else {
        BundleKind::File
    };
    hash_files(&bundle_files(root, kind, LIMITS)?)
}

/// Pin health of one adapter of a repo.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum PinState {
    /// In-process adapter: nothing to pin.
    Builtin,
    /// Running the pinned copy, which still matches its source.
    Pinned,
    /// Running the pinned copy; the source was rebuilt since (promote with `repo pin`).
    SourceChanged,
    /// Running the pinned copy; the source bundle is gone.
    SourceMissing,
    /// The pinned copy is missing: the adapter cannot start.
    PinMissing,
    /// The pinned copy no longer matches its recorded hash (edited in place).
    PinModified,
    /// A sidecar running straight from a mutable path (registered before pinning, or `--no-pin`).
    Unpinned,
    /// A program found on `PATH` with no script argument: no file to pin.
    NotPinnable,
}

impl PinState {
    /// `true` when the adapter cannot run as recorded (doctor failures).
    pub fn is_failure(self) -> bool {
        matches!(self, Self::PinMissing | Self::PinModified)
    }

    /// `true` when the adapter runs but an operator should act (doctor warnings).
    pub fn is_warning(self) -> bool {
        matches!(
            self,
            Self::SourceChanged | Self::SourceMissing | Self::Unpinned
        )
    }
}

/// [`pin_status`] of one adapter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PinReport {
    pub language: String,
    pub command: Vec<String>,
    pub state: PinState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bundle: Option<PathBuf>,
    /// Current hash of the source bundle when it differs from the pin.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_hash: Option<String>,
    /// What to do about a non-`pinned` state.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

/// Inspect one adapter of `repo_id` (hashes the pin and its source: run on demand, not per
/// request).
pub fn pin_status(
    repo_id: &str,
    language: &str,
    command: &[String],
    pin: Option<&AdapterPin>,
) -> PinReport {
    let mut report = PinReport {
        language: language.to_string(),
        command: command.to_vec(),
        state: PinState::Builtin,
        hash: None,
        source: None,
        bundle: None,
        source_hash: None,
        hint: None,
    };
    let repin =
        format!("sace-server repo pin --data-dir <dir> --id {repo_id} --language {language}");
    let Some(pin) = pin else {
        if is_builtin_command(command) {
            return report;
        }
        if locate_bundle(command).is_some() {
            report.state = PinState::Unpinned;
            report.hint = Some(format!(
                "runs from a mutable path; pin it with `{repin}` (restart not needed)"
            ));
        } else {
            report.state = PinState::NotPinnable;
            report.hint = Some(
                "program resolved from PATH; register it by absolute path to pin it".to_string(),
            );
        }
        return report;
    };
    report.hash = Some(pin.hash.clone());
    report.source = Some(pin.source.clone());
    report.bundle = Some(pin.bundle.clone());
    report.state = match hash_bundle(&pin.bundle) {
        Err(_) => PinState::PinMissing,
        Ok(actual) if actual != pin.hash => PinState::PinModified,
        Ok(_) => match hash_bundle(&pin.source) {
            Err(_) => PinState::SourceMissing,
            Ok(current) if current != pin.hash => {
                report.source_hash = Some(current);
                PinState::SourceChanged
            }
            Ok(_) => PinState::Pinned,
        },
    };
    report.hint = match report.state {
        PinState::PinMissing | PinState::PinModified => Some(format!(
            "the pinned bundle is gone or was edited; re-pin from the source with `{repin}`"
        )),
        PinState::SourceChanged => Some(format!(
            "still running the pinned build; promote the new build with `{repin}`"
        )),
        PinState::SourceMissing => {
            Some("still running the pinned build; its source was moved or deleted".to_string())
        }
        _ => None,
    };
    report
}

/// [`pin_status`] of every adapter of `entry`, in registration order.
pub fn entry_pin_reports(entry: &crate::registry::RepoEntry) -> Vec<PinReport> {
    entry
        .adapters
        .iter()
        .map(|(language, command)| {
            pin_status(&entry.repo_id, language, command, entry.pins.get(language))
        })
        .collect()
}

/// Startup warnings for stdio adapters of `entry` that run straight from a mutable path (no
/// hashing: cheap enough for every `serve` start). Registries written before pinning keep
/// working unpinned; `sace-server repo pin` adopts them.
pub fn unpinned_warnings(entry: &crate::registry::RepoEntry) -> Vec<String> {
    entry
        .adapters
        .iter()
        .filter(|(language, command)| {
            !entry.pins.contains_key(language) && locate_bundle(command).is_some()
        })
        .map(|(language, _)| {
            format!(
                "repo `{}` adapter `{language}` runs unpinned from a mutable path; pin it with                  `sace-server repo pin --data-dir <dir> --id {}`",
                entry.repo_id, entry.repo_id
            )
        })
        .collect()
}

/// Interpreter flags that consume the immediately following argv element as a value (#222 M11).
fn interpreter_flag_takes_value(flag: &str) -> bool {
    matches!(
        flag,
        "--loader"
            | "--experimental-loader"
            | "--import"
            | "-r"
            | "--require"
            | "--env-file"
            | "--env-file-if-exists"
            | "--conditions"
            | "-C"
            | "--config"
            | "-c"
            | "--tsconfig"
            | "-e"
            | "--eval"
            | "-p"
            | "--print"
            | "-m"
            | "-W"
            | "-X"
            | "-d"
            | "--max-old-space-size"
            | "--redirect-warnings"
            | "--title"
    )
}

#[cfg(test)]
mod tests;

/// Pinning through the registry: registration, explicit re-pinning, live promotion, and
/// registries written before pinning existed.
#[cfg(test)]
mod registry_pinning;
