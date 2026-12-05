//! Export ledger (#94): tracks files written or deleted by surgical export against a base
//! snapshot so subsequent exports can restore reverted paths without touching human edits.

use crate::surgical::write_file;
use crate::{GitBridgeError, checked_export_path, git};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

/// Export ledger file name, kept inside the work tree's Git dir so it never shows up in
/// `git status` (#94).
const EXPORT_LEDGER_FILE: &str = "sace-exported-paths";

/// First line of an export ledger. Then `base <snapshot id>`, then one line per path:
/// `<hex path> <exported sha256 | -> <hex original bytes | ->`.
const EXPORT_LEDGER_HEADER: &str = "sace-export-ledger v1";

/// One path a surgical export wrote or deleted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExportLedgerEntry {
    /// Bytes at the path before SACE first touched it (`None`: the path did not exist).
    pub(crate) original: Option<String>,
    /// SHA-256 of the bytes SACE last left at the path (`None`: SACE deleted it).
    pub(crate) exported_sha: Option<String>,
}

/// What surgical exports into one Git work tree left on disk, relative to ONE base snapshot (#94).
///
/// A surgical export only visits containers whose text differs between `base` and `target`, so a
/// file an earlier export modified (or created, or deleted) whose change was later reverted in
/// SACE would otherwise stay stale on disk. The ledger lets the next export against the same base
/// first put every path SACE still owns back to its pre-export bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExportLedger {
    base_snapshot_id: String,
    pub(crate) paths: BTreeMap<String, ExportLedgerEntry>,
}

/// Lowercase hex of `text`'s UTF-8 bytes (keeps ledger fields free of spaces and newlines).
fn hex_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len() * 2);
    for b in text.as_bytes() {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Inverse of [`hex_encode`]; `None` on malformed hex or non-UTF-8 bytes.
fn hex_decode(hex: &str) -> Option<String> {
    let bytes = hex
        .as_bytes()
        .chunks(2)
        .map(|pair| {
            let pair = std::str::from_utf8(pair).ok().filter(|p| p.len() == 2)?;
            u8::from_str_radix(pair, 16).ok()
        })
        .collect::<Option<Vec<u8>>>()?;
    String::from_utf8(bytes).ok()
}

impl ExportLedger {
    /// The ledger recorded at `path` for `base_snapshot_id`. A missing, unreadable or corrupt
    /// ledger, or one recorded against another base, starts empty (nothing is ever restored).
    pub(crate) fn load(path: Option<&Path>, base_snapshot_id: &str) -> Self {
        path.and_then(|p| fs::read_to_string(p).ok())
            .and_then(|text| Self::parse(&text))
            .filter(|ledger| ledger.base_snapshot_id == base_snapshot_id)
            .unwrap_or_else(|| Self {
                base_snapshot_id: base_snapshot_id.to_owned(),
                paths: BTreeMap::new(),
            })
    }

    /// Parse the [`EXPORT_LEDGER_HEADER`] text format; `None` when malformed.
    fn parse(text: &str) -> Option<Self> {
        let mut lines = text.lines();
        if lines.next()? != EXPORT_LEDGER_HEADER {
            return None;
        }
        let base_snapshot_id = lines.next()?.strip_prefix("base ")?.to_owned();
        let mut paths = BTreeMap::new();
        for line in lines {
            let mut fields = line.split(' ');
            let (rel, sha, original) = (fields.next()?, fields.next()?, fields.next()?);
            if fields.next().is_some() {
                return None;
            }
            let original = match original {
                "-" => None,
                hex => Some(hex_decode(hex)?),
            };
            let exported_sha = (sha != "-").then(|| sha.to_owned());
            paths.insert(
                hex_decode(rel)?,
                ExportLedgerEntry {
                    original,
                    exported_sha,
                },
            );
        }
        Some(Self {
            base_snapshot_id,
            paths,
        })
    }

    /// Render the [`EXPORT_LEDGER_HEADER`] text format.
    fn render(&self) -> String {
        let mut out = format!("{EXPORT_LEDGER_HEADER}\nbase {}\n", self.base_snapshot_id);
        for (rel, entry) in &self.paths {
            let _ = writeln!(
                out,
                "{} {} {}",
                hex_encode(rel),
                entry.exported_sha.as_deref().unwrap_or("-"),
                entry
                    .original
                    .as_deref()
                    .map_or_else(|| "-".to_owned(), hex_encode),
            );
        }
        out
    }

    /// Return every recorded path SACE still owns (its on-disk bytes are exactly what SACE left)
    /// to its pre-export bytes, removing it when SACE created it. Paths edited since by a human
    /// are left untouched. Either way the entry leaves the ledger. Returns the restored paths.
    pub(crate) fn restore(&mut self, out_dir: &Path) -> Result<BTreeSet<String>, GitBridgeError> {
        let mut restored = BTreeSet::new();
        let recorded: Vec<String> = self.paths.keys().cloned().collect();
        for rel in recorded {
            let Some(entry) = self.paths.get(&rel).cloned() else {
                continue;
            };
            let Ok(dest) = checked_export_path(out_dir, &rel) else {
                self.paths.remove(&rel);
                continue;
            };
            let original_sha = entry
                .original
                .as_deref()
                .map(|text| sace_model::sha256_hex(text.as_bytes()));
            if original_sha != entry.exported_sha
                && disk_matches(&dest, entry.exported_sha.as_deref())
            {
                match &entry.original {
                    Some(text) => write_file(out_dir, &rel, text)?,
                    None => fs::remove_file(&dest)?,
                }
                restored.insert(rel.clone());
            }
            self.paths.remove(&rel);
        }
        Ok(restored)
    }

    /// Remember the pre-export bytes of `rel` the first time SACE is about to touch it.
    fn before_touch(&mut self, out_dir: &Path, rel: &str) -> Result<(), GitBridgeError> {
        if self.paths.contains_key(rel) {
            return Ok(());
        }
        let original = match fs::read(checked_export_path(out_dir, rel)?) {
            Ok(bytes) => match String::from_utf8(bytes) {
                Ok(text) => Some(text),
                // Not UTF-8: not recordable, so never restored (the pre-#94 behaviour).
                Err(_) => return Ok(()),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        self.paths.insert(
            rel.to_owned(),
            ExportLedgerEntry {
                original,
                exported_sha: None,
            },
        );
        Ok(())
    }

    /// [`write_file`], recording `rel` in the ledger.
    pub(crate) fn write(
        &mut self,
        out_dir: &Path,
        rel: &str,
        content: &str,
    ) -> Result<(), GitBridgeError> {
        self.before_touch(out_dir, rel)?;
        write_file(out_dir, rel, content)?;
        if let Some(entry) = self.paths.get_mut(rel) {
            entry.exported_sha = Some(sace_model::sha256_hex(content.as_bytes()));
        }
        Ok(())
    }

    /// Delete `rel` (when present), recording it in the ledger.
    pub(crate) fn remove(&mut self, out_dir: &Path, rel: &str) -> Result<(), GitBridgeError> {
        let dest = checked_export_path(out_dir, rel)?;
        if dest.exists() {
            self.before_touch(out_dir, rel)?;
            fs::remove_file(&dest)?;
            if let Some(entry) = self.paths.get_mut(rel) {
                entry.exported_sha = None;
            }
        }
        Ok(())
    }

    /// Persist the ledger at `path` (an empty ledger removes the file).
    pub(crate) fn save(&self, path: &Path) -> Result<(), GitBridgeError> {
        if self.paths.is_empty() {
            return match fs::remove_file(path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
                _ => Ok(()),
            };
        }
        fs::write(path, self.render()).map_err(GitBridgeError::from)
    }
}

/// `path` holds exactly the bytes hashing to `expected_sha` (`None`: the path is absent).
/// An unreadable path never matches.
pub(crate) fn disk_matches(path: &Path, expected_sha: Option<&str>) -> bool {
    match fs::read(path) {
        Ok(bytes) => expected_sha == Some(sace_model::sha256_hex(&bytes).as_str()),
        Err(e) => expected_sha.is_none() && e.kind() == std::io::ErrorKind::NotFound,
    }
}

/// Keep the export ledger inside the worktree's Git directory. Each registration
/// has its own ledger, since paths in the ledger are relative to that registration.
pub(crate) fn export_ledger_path(out_dir: &Path) -> Option<PathBuf> {
    let git_dir = git(out_dir, &["rev-parse", "--absolute-git-dir"]).ok()?;
    let git_dir = Path::new(git_dir.trim_end_matches(['\r', '\n']));
    let prefix = git(out_dir, &["rev-parse", "--show-prefix"]).ok()?;
    let prefix = prefix.trim_end_matches(['\r', '\n']);
    let filename = if prefix.is_empty() {
        EXPORT_LEDGER_FILE.to_owned()
    } else {
        let hash = sace_model::sha256_hex(prefix.as_bytes());
        format!("{EXPORT_LEDGER_FILE}-{hash}")
    };
    git_dir.is_dir().then(|| git_dir.join(filename))
}
