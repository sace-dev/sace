use crate::extract;
use sace_host::WorkspaceDiscovery;
use sace_model::Snapshot;
use std::path::Path;

pub(crate) fn is_python(path: &str) -> bool {
    Path::new(path)
        .extension()
        .is_some_and(|extension| extension == "py" || extension == "pyi")
}

fn discovery(root: &Path) -> WorkspaceDiscovery<'static> {
    WorkspaceDiscovery::new(root).select(is_python)
}

pub(crate) fn discover(root: &Path) -> Result<Vec<String>, String> {
    discovery(root).discover().map(|listing| listing.paths)
}

/// Import view of a fresh scratch root holding only `content` at `path`.
pub(crate) fn load_in_memory(path: &str, content: &str) -> Vec<(String, String)> {
    let loaded = discovery(Path::new("")).load_in_memory(path, content);
    loaded.report("sace-adapter-py");
    loaded.files
}

pub(crate) fn normalize(path: &str) -> String {
    path.trim_start_matches("./").replace('\\', "/")
}

/// Read the workspace, or a subset of paths already accepted by [`discover`].
pub(crate) fn read_snapshot(root: &Path, paths: Option<&[String]>) -> Result<Snapshot, String> {
    let workspace = discovery(root);
    let loaded = match paths {
        Some(paths) => workspace.load(paths)?,
        None => workspace.load_repo()?,
    };
    loaded.report("sace-adapter-py");
    extract::import_texts(
        loaded
            .files
            .iter()
            .map(|(path, source)| (path.as_str(), source.as_str())),
    )
}
