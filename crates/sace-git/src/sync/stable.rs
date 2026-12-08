//! An existing-file edit can retain links when the adapter proves that its
//! resolution inputs are identical. Only the changed containers are needed.

use crate::GitBridgeError;
use sace_engine::{LanguageAdapter, ObjectStore};
use sace_model::Snapshot;

pub(super) fn previous_with_preserved_links(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    snapshot_id: &str,
    paths: &[String],
    partial: &mut Snapshot,
) -> Result<Option<Snapshot>, GitBridgeError> {
    if paths.is_empty() || partial.containers.len() != paths.len() || !store.supports_delta_commit()
    {
        return Ok(None);
    }
    let mut ids = std::collections::BTreeSet::new();
    for path in paths {
        let Some(container) = store.find_container_by_path_in_snapshot(snapshot_id, path)? else {
            return Ok(None);
        };
        if !partial
            .containers
            .get(&container)
            .is_some_and(|candidate| candidate.path_meta == *path)
        {
            return Ok(None);
        }
        ids.insert(container);
    }
    if store
        .find_container_by_path_in_snapshot(snapshot_id, sace_engine::bridges::RULES_PATH)?
        .is_some()
    {
        return Ok(None);
    }
    let previous = store.get_container_slice(snapshot_id, &ids)?;
    if !adapter
        .preserve_import_links(&previous, partial)
        .map_err(GitBridgeError::Adapter)?
    {
        return Ok(None);
    }
    Ok(Some(previous))
}
