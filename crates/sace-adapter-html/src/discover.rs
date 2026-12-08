//! Markup workspace discovery using [`sace_host::WorkspaceDiscovery`].

use crate::dialect::is_html_path;
use sace_host::WorkspaceDiscovery;
use std::path::Path;

/// The shared workspace discovery ([`sace_host::WorkspaceDiscovery`]) for markup under `root`.
pub(crate) fn discovery(root: &Path) -> WorkspaceDiscovery<'static> {
    WorkspaceDiscovery::new(root).select(is_html_path)
}

/// Sorted repo-relative markup paths accepted by workspace policy.
pub fn discover(root: &Path) -> Result<Vec<String>, String> {
    discovery(root).discover().map(|listing| listing.paths)
}

#[cfg(test)]
mod tests {
    use super::discover;
    use std::fs;

    #[test]
    fn walks_markup_files_skipping_marker_verified_vendor_and_gitignored() {
        let base = std::env::temp_dir().join(format!("sace-html-discover-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        for d in [
            "resources/views/layouts",
            "vendor/x",
            "vendor/composer",
            "resources/vendor",
            "node_modules/y",
            "public/build",
            "tmp",
        ] {
            fs::create_dir_all(base.join(d)).unwrap();
        }
        for f in [
            "index.html",
            "logo.svg",
            "resources/views/layouts/app.blade.php",
            "resources/views/skip.blade.php",
            "app.php",
            "vendor/x/a.html",
            "resources/vendor/component.html",
            "node_modules/y/b.html",
            "public/build/c.html",
            "tmp/t.html",
            "notes.md",
        ] {
            fs::write(base.join(f), "<p></p>\n").unwrap();
        }
        fs::write(base.join("vendor/composer/installed.json"), "[]").unwrap();
        fs::write(
            base.join(".gitignore"),
            "# c\ntmp/\nskip.blade.php\n!keep.html\n",
        )
        .unwrap();
        let found = discover(&base).unwrap();
        assert_eq!(
            found,
            [
                "index.html",
                "logo.svg",
                "public/build/c.html",
                "resources/vendor/component.html",
                "resources/views/layouts/app.blade.php"
            ]
        );
        assert!(discover(&base.join("index.html")).is_err());
        let _ = fs::remove_dir_all(&base);
    }
}
