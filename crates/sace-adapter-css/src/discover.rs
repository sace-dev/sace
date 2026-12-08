//! Stylesheet workspace discovery using [`sace_host::WorkspaceDiscovery`].

use sace_host::WorkspaceDiscovery;
use std::path::Path;

/// The shared workspace discovery ([`sace_host::WorkspaceDiscovery`]) for stylesheets under
/// `root`.
pub(crate) fn discovery(root: &Path) -> WorkspaceDiscovery<'static> {
    WorkspaceDiscovery::new(root).select(crate::is_stylesheet_path)
}

/// Sorted repo-relative stylesheet paths accepted by workspace policy.
pub fn discover(root: &Path) -> Result<Vec<String>, String> {
    discovery(root).discover().map(|listing| listing.paths)
}
