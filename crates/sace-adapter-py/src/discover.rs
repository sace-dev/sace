use crate::extract;
use sace_host::WorkspaceDiscovery;
use sace_model::Snapshot;
use std::collections::BTreeSet;
use std::path::Path;

const SKIP_DIRS: &[&str] = &[
    "__pycache__",
    "venv",
    "node_modules",
    "site-packages",
    "dist",
    "target",
    "cdk.out",
    "coverage",
];

pub(crate) fn is_python(path: &str) -> bool {
    let mut parts = path.split('/').peekable();
    while let Some(part) = parts.next() {
        if part.is_empty() || part.starts_with('.') || part.contains(['\\', '\0', ':']) {
            return false;
        }
        if parts.peek().is_none() {
            return Path::new(part)
                .extension()
                .is_some_and(|extension| extension == "py" || extension == "pyi");
        }
        if SKIP_DIRS.contains(&part) {
            return false;
        }
    }
    false
}

/// The shared workspace discovery ([`sace_host::WorkspaceDiscovery`]) for Python under `root`:
/// Git's view of the work tree unless `SACE_RESPECT_GITIGNORE` is off, else a walk; dot
/// directories, [`SKIP_DIRS`] and every `SACE_EXCLUDE` name skipped; symlinks and nested
/// repositories refused.
fn discovery(root: &Path) -> WorkspaceDiscovery<'static> {
    let excluded = std::env::var("SACE_EXCLUDE").unwrap_or_default();
    let excluded: BTreeSet<String> = excluded
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    let respect_gitignore = !std::env::var("SACE_RESPECT_GITIGNORE").is_ok_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        )
    });
    let excluded_dirs = excluded.clone();
    WorkspaceDiscovery::new(root)
        .select(move |path| is_python(path) && !path.split('/').any(|part| excluded.contains(part)))
        .skip_dirs(SKIP_DIRS)
        .skip_dir_if(move |_, rel| excluded_dirs.contains(rel.rsplit('/').next().unwrap_or(rel)))
        .skip_hidden_dirs(true)
        .git(respect_gitignore)
        .filter_ignored(false)
        .root_gitignore(false)
}

pub(crate) fn discover(root: &Path) -> Result<Vec<String>, String> {
    discovery(root).discover().map(|listing| listing.paths)
}

/// `(path, source)` of the Python `paths` under `root` (a non-UTF-8 file cannot round-trip
/// through a `String` body, so it stays out).
pub(crate) fn read(root: &Path, paths: &[String]) -> Result<Vec<(String, String)>, String> {
    let loaded = WorkspaceDiscovery::new(root)
        .select(is_python)
        .skip_dirs(SKIP_DIRS)
        .skip_hidden_dirs(true)
        .load(paths)?;
    loaded.report("sace-adapter-py");
    Ok(loaded.files)
}

/// What [`discover`] then [`read`] load for a root holding only `content` at `path`, read from
/// memory (no file system access).
pub(crate) fn load_in_memory(path: &str, content: &str) -> Vec<(String, String)> {
    let loaded = discovery(Path::new("")).load_in_memory(path, content);
    loaded.report("sace-adapter-py");
    loaded.files
}

pub(crate) fn normalize(path: &str) -> String {
    path.trim_start_matches("./").replace('\\', "/")
}

pub(crate) fn read_snapshot(root: &Path, paths: &[String]) -> Result<Snapshot, String> {
    let files = read(root, paths)?;
    extract::import_texts(
        files
            .iter()
            .map(|(path, source)| (path.as_str(), source.as_str())),
    )
}
