//! Keep graph membership changes out of filesystem and Git exports.

use crate::{GitBridgeError, sync::is_ignore_sync};
use sace_engine::{
    ObjectStore,
    slice::{pr_commits, text_changed_containers, text_changed_containers_among},
};
use sace_model::{Commit, Snapshot};
use std::collections::BTreeSet;

/// The two source views used for an export. An ignore-only removal keeps its
/// prior contents on the source side, and a restoration starts from the
/// contents it imported. Subsequent ordinary changes still reach the export.
pub fn source_export_snapshots(
    store: &dyn ObjectStore,
    (base_commit, target_commit): (&str, &str),
    base: &mut Snapshot,
    target: &mut Snapshot,
) -> Result<bool, GitBridgeError> {
    if base.snapshot_id == target.snapshot_id {
        return Ok(false);
    }
    let ahead = pr_commits(store, base_commit, target_commit)?;
    if !has_ignore_change(store, &ahead)? {
        return Ok(false);
    }
    let base_paths = paths(base);
    let target_paths = paths(target);
    let pending: Vec<_> = base_paths
        .symmetric_difference(&target_paths)
        .map(|path| ((*path).to_owned(), target_paths.contains(path)))
        .collect();
    let modified: BTreeSet<_> = text_changed_containers(base, target)
        .iter()
        .filter_map(|id| target.containers.get(id))
        .map(|container| container.path_meta.as_str())
        .filter(|path| base_paths.contains(path))
        .map(str::to_owned)
        .collect();
    let tip = store.get_commit(target_commit)?;
    // The views retain their graph snapshot IDs, including the base ID that owns the
    // on-disk export ledger. The synthesized slices compute their own IDs.
    let mut changed = false;
    for (path, restored) in pending {
        let Some(event) = ignore_visibility_event(store, &ahead, &tip, &path, restored)? else {
            continue;
        };
        let (version, receiver) = if restored {
            (&event.commit.snapshot_id, &mut *base)
        } else {
            (&event.previous.snapshot_id, &mut *target)
        };
        retain_source_path(store, version, &path, receiver)?;
        if !restored {
            discard_checkout_only_restores(store, &ahead, &event.previous, &path, target)?;
        }
        changed = true;
    }
    for path in modified {
        changed |= discard_checkout_only_restores(store, &ahead, &tip, &path, target)?;
    }
    Ok(changed)
}

fn paths(snapshot: &Snapshot) -> BTreeSet<&str> {
    snapshot
        .containers
        .values()
        .map(|container| container.path_meta.as_str())
        .collect()
}

fn has_ignore_change(
    store: &dyn ObjectStore,
    ahead: &BTreeSet<String>,
) -> Result<bool, GitBridgeError> {
    for id in ahead {
        if is_ignore_sync(&store.get_commit(id)?) {
            return Ok(true);
        }
    }
    Ok(false)
}

#[derive(PartialEq, Eq)]
struct VisibilityChange {
    commit: Commit,
    previous: Commit,
}

/// Restore can keep a path present at both endpoints while replacing its source with checkout
/// bytes. Carry the source from before each graph-only drop across that restoration. A later
/// ordinary edit on top of different checkout bytes needs a new source baseline.
fn discard_checkout_only_restores(
    store: &dyn ObjectStore,
    ahead: &BTreeSet<String>,
    tip: &Commit,
    path: &str,
    target: &mut Snapshot,
) -> Result<bool, GitBridgeError> {
    let mut commit = tip.clone();
    let mut retained = None;
    while let Some(restore) = ignore_visibility_event(store, ahead, &commit, path, true)? {
        let Some(drop) = ignore_visibility_event(store, ahead, &restore.previous, path, false)?
        else {
            return Err(ambiguous(path));
        };
        let (previous_id, previous) = source_file(store, &drop.previous.snapshot_id, path)?;
        let (restored_id, restored) = source_file(store, &restore.commit.snapshot_id, path)?;
        let candidates = BTreeSet::from([previous_id, restored_id]);
        if !text_changed_containers_among(&previous, &restored, &candidates).is_empty() {
            let current = retained.as_ref().unwrap_or(&*target);
            if !text_changed_containers_among(&restored, current, &candidates).is_empty() {
                return Err(GitBridgeError::Invalid(format!(
                    "cannot safely export `{path}`: new edits were based on checkout changes imported by ignore sync; sync the checkout changes into the source base before exporting"
                )));
            }
            retained = Some(previous);
        }
        commit = drop.previous;
    }
    let Some(retained) = retained else {
        return Ok(false);
    };
    let replaced: BTreeSet<_> = target
        .containers
        .iter()
        .filter(|(_, container)| container.path_meta == path)
        .map(|(id, _)| id.clone())
        .collect();
    target.containers.retain(|id, _| !replaced.contains(id));
    target
        .symbols
        .retain(|_, symbol| !replaced.contains(&symbol.container_id));
    for (id, container) in retained.containers {
        if container.path_meta == path {
            target.containers.insert(id, container);
        }
    }
    target
        .symbols
        .extend(retained.symbols.into_iter().filter(|(_, symbol)| {
            target
                .containers
                .get(&symbol.container_id)
                .is_some_and(|container| container.path_meta == path)
        }));
    Ok(true)
}

fn source_file(
    store: &dyn ObjectStore,
    snapshot: &str,
    path: &str,
) -> Result<(String, Snapshot), GitBridgeError> {
    let id = store
        .find_container_by_path_in_snapshot(snapshot, path)?
        .ok_or_else(|| ambiguous(path))?;
    let scope = store.get_closure_snapshot(snapshot, &BTreeSet::from([id.clone()]))?;
    Ok((id, scope))
}

/// Find the last event that changed this path's visibility. Follow parents with
/// the current visibility so a later real delete or add takes precedence, even
/// when an earlier ignore sync touched the same path.
fn ignore_visibility_event(
    store: &dyn ObjectStore,
    ahead: &BTreeSet<String>,
    tip: &Commit,
    path: &str,
    visible: bool,
) -> Result<Option<VisibilityChange>, GitBridgeError> {
    if path_at(store, tip, path)? != visible {
        return Ok(None);
    }
    let mut cursors = vec![tip.clone()];
    let mut visited = BTreeSet::new();
    let mut event = None;
    let mut ordinary_event = false;
    while let Some(commit) = cursors.pop() {
        if !visited.insert(commit.commit_id.clone()) {
            continue;
        }
        if !ahead.contains(&commit.commit_id) {
            ordinary_event = true;
            continue;
        }
        let mut unchanged = false;
        let mut previous = None;
        for id in &commit.parents {
            let parent = store.get_commit(id)?;
            if path_at(store, &parent, path)? == visible {
                unchanged = true;
                cursors.push(parent);
            } else if commit.parents.len() == 1 {
                previous = Some(parent);
            }
        }
        if unchanged {
            continue;
        }
        let Some(previous) = previous.filter(|_| is_ignore_sync(&commit)) else {
            ordinary_event = true;
            continue;
        };
        let selected = VisibilityChange { commit, previous };
        if event.as_ref().is_some_and(|existing| *existing != selected) {
            return Err(ambiguous(path));
        }
        event = Some(selected);
    }
    if ordinary_event && event.is_some() {
        return Err(ambiguous(path));
    }
    Ok(event)
}

fn path_at(store: &dyn ObjectStore, commit: &Commit, path: &str) -> Result<bool, GitBridgeError> {
    if !store.has_snapshot(&commit.snapshot_id) {
        return Err(ambiguous(path));
    }
    Ok(store
        .find_container_by_path_in_snapshot(&commit.snapshot_id, path)?
        .is_some())
}

fn ambiguous(path: &str) -> GitBridgeError {
    GitBridgeError::Invalid(format!(
        "cannot safely export `{path}`: its source history cannot be distinguished from an ignore-sync change; select an export range with an unambiguous source history"
    ))
}

fn retain_source_path(
    store: &dyn ObjectStore,
    version: &str,
    path: &str,
    receiver: &mut Snapshot,
) -> Result<(), GitBridgeError> {
    let id = store
        .find_container_by_path_in_snapshot(version, path)?
        .ok_or_else(|| ambiguous(path))?;
    let containers = store.get_containers_in_snapshot(version, &BTreeSet::from([id.clone()]))?;
    let container = containers.get(&id).ok_or_else(|| ambiguous(path))?;
    receiver.containers.insert(id.clone(), container.clone());
    for symbol in store.container_members_in_snapshot(version, &id)? {
        receiver.symbols.insert(symbol.symbol_id.clone(), symbol);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::source_export_snapshots;
    use crate::{export_surgical, sync::ignore_policy_message};
    use sace_adapter_py::PyAdapter;
    use sace_engine::{LanguageAdapter, MemoryStore, ObjectStore};
    use sace_host::ScratchDir;
    use sace_model::{Commit, Snapshot};
    use std::collections::BTreeSet;
    use std::fs;

    fn project(adapter: &PyAdapter, files: &[(&str, &str)]) -> Snapshot {
        let mut result = Snapshot::default();
        for (path, body) in files {
            let file = adapter.parse_in_memory(path, body).unwrap();
            result.containers.extend(file.containers);
            result.symbols.extend(file.symbols);
        }
        result.compute_id();
        result
    }

    fn commit(
        store: &mut MemoryStore,
        parent: Option<&Commit>,
        snapshot: Snapshot,
        rules: Option<&[u8]>,
    ) -> Commit {
        let snapshot = store.put_snapshot(snapshot).unwrap();
        let commit = Commit::new(
            parent.into_iter().map(|c| c.commit_id.clone()).collect(),
            snapshot,
            if rules.is_some() {
                "ignore-sync:tester"
            } else {
                "tester"
            },
            parent.map_or(0, |c| c.seq + 1),
            BTreeSet::new(),
        )
        .with_meta(
            rules.map(|content| ignore_policy_message("update ignore boundary", content)),
            None,
        );
        store.put_commit(commit.clone()).unwrap();
        commit
    }

    #[test]
    fn graph_drop_preserves_source_but_a_later_ordinary_delete_reaches_export() {
        let adapter = PyAdapter::new();
        let root = ScratchDir::new("source-export-ignore").unwrap();
        let source = "def x():\n    return 1\n";
        for path in ["ignored.py", "deleted.py"] {
            fs::write(root.path().join(path), source).unwrap();
        }
        let mut store = MemoryStore::new();
        let mut base = project(&adapter, &[("ignored.py", source), ("deleted.py", source)]);
        let start = commit(&mut store, None, base.clone(), None);
        let drop = commit(
            &mut store,
            Some(&start),
            project(&adapter, &[("deleted.py", source)]),
            Some(b"/ignored.py\n"),
        );
        let mut target = project(&adapter, &[]);
        let end = commit(&mut store, Some(&drop), target.clone(), None);

        assert!(
            source_export_snapshots(
                &store,
                (&start.commit_id, &end.commit_id),
                &mut base,
                &mut target,
            )
            .unwrap()
        );
        let report = export_surgical(&adapter, &base, &target, root.path(), root.path()).unwrap();
        assert_eq!(report.files_deleted, ["deleted.py"]);
        assert_eq!(
            fs::read_to_string(root.path().join("ignored.py")).unwrap(),
            source
        );
        assert!(!root.path().join("deleted.py").exists());
    }

    #[test]
    fn restoring_imported_source_preserves_only_subsequent_edits() {
        let adapter = PyAdapter::new();
        let root = ScratchDir::new("source-export-restore").unwrap();
        let initial = "def x():\n    return 1\n";
        let edited = "def x():\n    return 2\n";
        let restored_path = root.path().join("restored.py");
        fs::write(&restored_path, initial).unwrap();
        let mut store = MemoryStore::new();
        let mut base = project(&adapter, &[]);
        let start = commit(&mut store, None, base.clone(), None);
        let restore = commit(
            &mut store,
            Some(&start),
            project(&adapter, &[("restored.py", initial)]),
            Some(b""),
        );
        let mut target = project(&adapter, &[("restored.py", edited)]);
        let end = commit(&mut store, Some(&restore), target.clone(), None);

        assert!(
            source_export_snapshots(
                &store,
                (&start.commit_id, &end.commit_id),
                &mut base,
                &mut target,
            )
            .unwrap()
        );
        let report = export_surgical(&adapter, &base, &target, root.path(), root.path()).unwrap();
        assert_eq!(report.spliced, ["restored.py"]);
        assert_eq!(fs::read_to_string(restored_path).unwrap(), edited);
    }

    #[test]
    fn later_delete_of_a_previously_ignored_path_is_still_a_source_delete() {
        let adapter = PyAdapter::new();
        let root = ScratchDir::new("source-export-real-delete").unwrap();
        let original = "def x():\n    return 1\n";
        let path = root.path().join("a.py");
        fs::write(&path, original).unwrap();
        let mut store = MemoryStore::new();
        let mut base = project(&adapter, &[("a.py", original)]);
        let start = commit(&mut store, None, base.clone(), None);
        let ignore = commit(
            &mut store,
            Some(&start),
            project(&adapter, &[]),
            Some(b"/a.py\n"),
        );
        let restore = commit(&mut store, Some(&ignore), base.clone(), Some(b""));
        let mut target = project(&adapter, &[]);
        let end = commit(&mut store, Some(&restore), target.clone(), None);
        assert!(
            !source_export_snapshots(
                &store,
                (&start.commit_id, &end.commit_id),
                &mut base,
                &mut target,
            )
            .unwrap()
        );
        let report = export_surgical(&adapter, &base, &target, root.path(), root.path()).unwrap();
        assert_eq!(report.files_deleted, ["a.py"]);
        assert!(!path.exists());
    }

    #[test]
    fn checkout_edits_imported_by_restore_do_not_reach_source_export() {
        let adapter = PyAdapter::new();
        let root = ScratchDir::new("source-export-dirty-restore").unwrap();
        let path = "tracked.py";
        let original = "def number():\n    return 1\n";
        let checkout_edit = "def number():\n    return 2\n";
        let authored_edit = "def number():\n    return 3\n";
        fs::write(root.path().join(path), original).unwrap();
        let mut store = MemoryStore::new();
        let base = project(&adapter, &[(path, original)]);
        let start = commit(&mut store, None, base.clone(), None);
        let dropped = commit(
            &mut store,
            Some(&start),
            project(&adapter, &[]),
            Some(b"/tracked.py\n"),
        );
        let restored = project(&adapter, &[(path, checkout_edit)]);
        let restore = commit(&mut store, Some(&dropped), restored.clone(), Some(b""));
        let dropped_again = commit(
            &mut store,
            Some(&restore),
            project(&adapter, &[]),
            Some(b"/tracked.py\n"),
        );
        for (tip, mut target) in [
            (restore.clone(), restored),
            (dropped_again, project(&adapter, &[])),
        ] {
            let mut base = base.clone();
            assert!(
                source_export_snapshots(
                    &store,
                    (&start.commit_id, &tip.commit_id),
                    &mut base,
                    &mut target
                )
                .unwrap()
            );
            let report =
                export_surgical(&adapter, &base, &target, root.path(), root.path()).unwrap();
            assert!(report.files_written.is_empty());
            assert!(report.files_deleted.is_empty());
            assert_eq!(
                fs::read_to_string(root.path().join(path)).unwrap(),
                original
            );
        }

        let mut edited = project(&adapter, &[(path, authored_edit)]);
        let end = commit(&mut store, Some(&restore), edited.clone(), None);
        let error = source_export_snapshots(
            &store,
            (&start.commit_id, &end.commit_id),
            &mut base.clone(),
            &mut edited,
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("new edits were based on checkout changes")
        );
    }
}
