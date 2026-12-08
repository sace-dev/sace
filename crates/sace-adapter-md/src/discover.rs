//! Markdown workspace discovery using [`sace_host::WorkspaceDiscovery`].

use crate::model::is_markdown_path;
use sace_host::WorkspaceDiscovery;
use std::fs;
use std::path::Path;

/// The shared workspace discovery ([`sace_host::WorkspaceDiscovery`]) for Markdown under `root`.
pub(crate) fn discovery(root: &Path) -> WorkspaceDiscovery<'static> {
    WorkspaceDiscovery::new(root).select(is_markdown_path)
}

/// Whether [`discover`] under `root` would import repo-relative `rel`: a Markdown regular file
/// with exact-case names, accepted by the workspace policy.
pub(crate) fn importable(root: &Path, rel: &str) -> bool {
    if discovery(root).check(&[rel.to_owned()]).paths.is_empty() {
        return false;
    }
    let mut dir = root.to_path_buf();
    for seg in rel.split('/') {
        let Ok(entries) = fs::read_dir(&dir) else {
            return false;
        };
        // Exact-case spelling (a case-insensitive filesystem resolves any spelling).
        if !entries
            .flatten()
            .any(|e| e.file_name().to_str() == Some(seg))
        {
            return false;
        }
        dir.push(seg);
    }
    true
}

/// Sorted repo-relative markdown paths accepted by workspace policy.
pub fn discover(root: &Path) -> Result<Vec<String>, String> {
    discovery(root).discover().map(|listing| listing.paths)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_package_dirs_and_gitignored_paths_without_guessing() {
        let base = std::env::temp_dir().join(format!("sace-md-discover-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        for d in [
            "docs/a",
            "node_modules/x",
            ".cursor/rules",
            "bootstrap/cache",
            "tmp",
            "target",
        ] {
            fs::create_dir_all(base.join(d)).unwrap();
        }
        for f in [
            "README.md",
            "docs/a/b.md",
            "docs/a/skip.md",
            "node_modules/x/r.md",
            ".cursor/rules/rust.mdc",
            "bootstrap/cache/c.md",
            "tmp/t.md",
            "target/t.md",
            "notes.txt",
        ] {
            fs::write(base.join(f), "# x\n").unwrap();
        }
        fs::write(base.join(".gitignore"), "# c\ntmp/\nskip.md\n!keep.md\n").unwrap();
        let found = discover(&base).unwrap();
        assert_eq!(
            found,
            [
                ".cursor/rules/rust.mdc",
                "README.md",
                "bootstrap/cache/c.md",
                "docs/a/b.md",
                "target/t.md",
            ]
        );
        let _ = fs::remove_dir_all(&base);
    }
}
