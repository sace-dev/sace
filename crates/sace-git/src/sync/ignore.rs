//! Reconcile the live graph with an explicit change to the workspace's ignore rules.

use super::{
    Importers, Rewrite, changed_records, check_container_owners, commit_rewrite,
    link_without_deleted, retired_symbols,
};
use crate::{GitBridgeError, git_bytes, git_ok};
use sace_engine::slice::GitChanges;
use sace_engine::{LanguageAdapter, ObjectStore, StoreError};
use sace_host::{WorkspaceDiscovery, sace_ignored_paths_with_rules};
use sace_model::{Commit, Container, ContainerId, Snapshot, SymbolId, SymbolVersion};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

pub use sace_host::read_sace_ignore as read_ignore_policy;

const TARGET_REF: &str = "main";
const IGNORE_AUTHOR_PREFIX: &str = "ignore-sync:";
const POLICY_TRAILER: &str = "\n\nSace-Ignore-Rules-v1: ";
const MAX_SAMPLES: usize = 12;

/// Attach the exact ignore policy governing a snapshot to the commit's message.
#[must_use]
pub fn ignore_policy_message(subject: &str, rules: &[u8]) -> String {
    const HEX: &[u8] = b"0123456789abcdef";
    let mut message = String::with_capacity(subject.len() + POLICY_TRAILER.len() + rules.len() * 2);
    message.push_str(subject);
    message.push_str(POLICY_TRAILER);
    for byte in rules {
        message.push(char::from(HEX[usize::from(byte >> 4)]));
        message.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    message
}

fn previous_rules(
    store: &dyn ObjectStore,
    mut current: Commit,
) -> Result<Option<Vec<u8>>, GitBridgeError> {
    loop {
        if (current.parents.is_empty() || is_ignore_sync(&current))
            && let Some((_, encoded)) = current
                .message
                .as_deref()
                .and_then(|msg| msg.rsplit_once(POLICY_TRAILER))
        {
            let malformed =
                || GitBridgeError::Invalid("invalid recorded .saceignore policy".into());
            let bytes = encoded.as_bytes().chunks_exact(2);
            if !bytes.remainder().is_empty() {
                return Err(malformed());
            }
            return bytes
                .map(|pair| {
                    std::str::from_utf8(pair)
                        .ok()
                        .and_then(|hex| u8::from_str_radix(hex, 16).ok())
                        .ok_or_else(malformed)
                })
                .collect::<Result<Vec<_>, _>>()
                .map(Some);
        }
        let Some(parent) = current.parents.first() else {
            return Ok(None);
        };
        current = store.get_commit(parent)?;
    }
}

/// Recognize a policy reconciliation commit rather than a normal source edit or import root.
pub(crate) fn is_ignore_sync(commit: &Commit) -> bool {
    !commit.parents.is_empty()
        && commit.agent_id.starts_with(IGNORE_AUTHOR_PREFIX)
        && commit
            .message
            .as_deref()
            .is_some_and(|message| message.contains(POLICY_TRAILER))
}

#[derive(Debug, Default, Deserialize, Serialize)]
pub struct IgnorePaths {
    pub count: usize,
    pub top_directories: Vec<(String, usize)>,
    pub sample_paths: Vec<String>,
}

impl IgnorePaths {
    fn summary(paths: &BTreeSet<String>) -> Self {
        let mut counts = BTreeMap::new();
        for path in paths {
            let directory = path.rsplit_once('/').map_or(".", |(parent, _)| parent);
            *counts.entry(directory.to_owned()).or_insert(0) += 1;
        }
        let mut directories: Vec<_> = counts.into_iter().collect();
        directories.sort_by(|(left, a), (right, b)| b.cmp(a).then_with(|| left.cmp(right)));
        directories.truncate(MAX_SAMPLES);
        Self {
            count: paths.len(),
            top_directories: directories,
            sample_paths: paths.iter().take(MAX_SAMPLES).cloned().collect(),
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
pub struct IgnoreSyncReport {
    pub head_commit: String,
    pub drop: IgnorePaths,
    pub restore: IgnorePaths,
    pub dropped_symbols: usize,
    pub externally_referenced_symbols: usize,
    pub live_external_callers: usize,
    pub live_external_importing_files: usize,
    pub external_caller_paths: Vec<String>,
    pub prior_policy_known: bool,
    pub commit_id: Option<String>,
    #[serde(skip)]
    pub commit: Option<Commit>,
    pub reclaimed_snapshots: Option<usize>,
}

/// Prepared against one immutable snapshot. Applying checks the ignore file and advances
/// `main` with the same compare-and-swap used by Git synchronization.
pub struct IgnoreSyncPlan {
    root: PathBuf,
    ignore_file: Option<Vec<u8>>,
    expected: Commit,
    head: Snapshot,
    report: IgnoreSyncReport,
    writes: BTreeMap<SymbolId, SymbolVersion>,
    containers: BTreeMap<ContainerId, Container>,
    removed: BTreeSet<ContainerId>,
    for_apply: bool,
    policy_changed: bool,
}

impl std::fmt::Debug for IgnoreSyncPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IgnoreSyncPlan")
            .field("head_commit", &self.expected.commit_id)
            .field("drop_count", &self.report.drop.count)
            .field("restore_count", &self.report.restore.count)
            .finish_non_exhaustive()
    }
}

impl IgnoreSyncPlan {
    /// Compare the current workspace boundary with `main`. On preview, skip link rebuilding.
    ///
    /// # Errors
    /// A discovery, import, graph-store or link error prevents applying the plan.
    pub fn prepare(
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        root: &Path,
        for_apply: bool,
    ) -> Result<Self, GitBridgeError> {
        let root = sace_host::canonical_plain(root)?;
        let ignore_file = read_ignore_policy(&root)?;
        let expected = store.get_commit(&store.get_ref(TARGET_REF)?)?;
        let previous = previous_rules(store, expected.clone())?;
        let policy_changed =
            previous.as_deref() != Some(ignore_file.as_deref().unwrap_or_default());
        let mut head = store.get_snapshot(&expected.snapshot_id)?;
        let existing: BTreeSet<String> = head
            .containers
            .values()
            .map(|container| container.path_meta.clone())
            .collect();
        let ignored = sace_ignored_paths_with_rules(
            ignore_file.as_deref().unwrap_or_default(),
            &existing.iter().cloned().collect::<Vec<_>>(),
        )
        .map_err(GitBridgeError::Invalid)?;
        let changes = GitChanges {
            deleted: ignored.iter().cloned().collect(),
            ..GitChanges::default()
        };
        let removed = head
            .containers
            .iter()
            .filter(|(_, container)| ignored.contains(&container.path_meta))
            .map(|(id, _)| id.clone())
            .collect();
        let mut partial = match previous.as_deref() {
            Some(rules) if policy_changed && !rules.is_empty() => {
                restoration(store, adapter, &head, &root, &existing, rules)?
            }
            _ => Snapshot::default(),
        };
        check_container_owners(&head, &partial, &changes)?;
        let restored_paths = partial
            .containers
            .values()
            .map(|container| container.path_meta.clone())
            .collect();
        let retired = retired_symbols(&head, &removed, &partial);
        let mut report = IgnoreSyncReport {
            head_commit: expected.commit_id.clone(),
            drop: IgnorePaths::summary(&ignored),
            restore: IgnorePaths::summary(&restored_paths),
            dropped_symbols: retired.len(),
            externally_referenced_symbols: 0,
            live_external_callers: 0,
            live_external_importing_files: 0,
            external_caller_paths: Vec::new(),
            prior_policy_known: previous.is_some(),
            commit_id: None,
            commit: None,
            reclaimed_snapshots: None,
        };
        count_external_callers(&head, &removed, &retired, &mut report);
        let (writes, containers) =
            if for_apply && (!removed.is_empty() || !partial.containers.is_empty()) {
                let mut importers = Importers::find(&head, &removed, &retired);
                if partial.containers.is_empty() {
                    importers.include_dep_order_users(&head, &removed);
                } else {
                    importers.include_all_live(&head, &removed);
                }
                importers.lend(&head, &mut partial);
                link_without_deleted(adapter, &mut head, &changes.deleted, &mut partial, &root)?;
                for container in partial.containers.values_mut() {
                    container
                        .dep_order
                        .retain(|entry| !removed.contains(&entry.container_id));
                }
                let linked_containers = importers.linked_containers(&head, &partial);
                let relinked = importers.reclaim(&head, &mut partial, &retired);
                let (mut writes, mut containers) = changed_records(&head, &partial, &retired);
                containers.extend(linked_containers);
                writes.extend(relinked);
                (writes, containers)
            } else {
                (BTreeMap::new(), BTreeMap::new())
            };
        if read_ignore_policy(&root)? != ignore_file {
            return Err(GitBridgeError::Invalid(
                ".saceignore changed during planning; retry".into(),
            ));
        }
        Ok(Self {
            root,
            ignore_file,
            expected,
            head,
            report,
            writes,
            containers,
            removed,
            for_apply,
            policy_changed,
        })
    }

    #[must_use]
    pub fn preview(self) -> IgnoreSyncReport {
        self.report
    }

    /// Is a live path being removed by the proposed boundary change?
    #[must_use]
    pub fn drops_path(&self, path: &str) -> bool {
        self.removed.iter().any(|id| {
            self.head
                .containers
                .get(id)
                .is_some_and(|c| c.path_meta == path)
        })
    }

    /// Paths in the unchanged baseline and in the proposed snapshot.
    #[must_use]
    pub fn path_sets(&self) -> (BTreeSet<String>, BTreeSet<String>) {
        let before = self
            .head
            .containers
            .values()
            .map(|ctr| ctr.path_meta.clone())
            .collect();
        let after = self
            .head
            .containers
            .iter()
            .filter(|(id, _)| !self.removed.contains(*id))
            .map(|(_, ctr)| ctr.path_meta.clone())
            .chain(self.containers.values().map(|ctr| ctr.path_meta.clone()))
            .collect();
        (before, after)
    }

    #[must_use]
    pub fn base_snapshot_id(&self) -> &str {
        &self.head.snapshot_id
    }

    /// An imported path with its symbols, for a workspace config check before applying.
    #[must_use]
    pub fn added_path(&self, path: &str) -> Option<Snapshot> {
        let (id, container) = self
            .containers
            .iter()
            .find(|(id, ctr)| ctr.path_meta == path && !self.head.containers.contains_key(*id))?;
        let symbols = container
            .members
            .iter()
            .filter_map(|id| self.writes.get(id))
            .map(|symbol| (symbol.symbol_id.clone(), symbol.clone()))
            .collect();
        Some(Snapshot::from_maps(
            symbols,
            [(id.clone(), container.clone())].into(),
        ))
    }

    /// Apply a prepared plan as a normal SACE commit, preserving the previous snapshot.
    ///
    /// # Errors
    /// If the ignore file or `main` moved, the plan cannot advance the branch.
    pub fn apply(
        mut self,
        store: &mut dyn ObjectStore,
        agent: &str,
    ) -> Result<IgnoreSyncReport, GitBridgeError> {
        if !self.for_apply {
            return Err(GitBridgeError::Invalid(
                "cannot apply a preview plan".into(),
            ));
        }
        if read_ignore_policy(&self.root)? != self.ignore_file {
            return Err(GitBridgeError::Invalid(
                ".saceignore changed after planning; retry".into(),
            ));
        }
        let actual = store.get_ref(TARGET_REF)?;
        if actual != self.expected.commit_id {
            return Err(StoreError::CasFailed {
                ref_name: TARGET_REF.into(),
                expected: Some(self.expected.commit_id),
                actual: Some(actual),
            }
            .into());
        }
        if !self.policy_changed
            && self.writes.is_empty()
            && self.containers.is_empty()
            && self.removed.is_empty()
        {
            return Ok(self.report);
        }
        let commit = commit_rewrite(
            store,
            &Rewrite {
                target_ref: TARGET_REF,
                expected: &self.expected,
                previous: &self.head,
                full_previous: true,
                writes: &self.writes,
                containers: &self.containers,
                removed_containers: &self.removed,
                restored: &BTreeMap::new(),
                agent: &format!("{IGNORE_AUTHOR_PREFIX}{agent}"),
                message: Some(ignore_policy_message(
                    "Reconcile .saceignore with the graph",
                    self.ignore_file.as_deref().unwrap_or_default(),
                )),
                git_sha: None,
                git_prefix: None,
            },
        )?;
        self.report.commit_id = Some(commit.commit_id.clone());
        self.report.commit = Some(commit);
        Ok(self.report)
    }
}

fn restoration(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    head: &Snapshot,
    root: &Path,
    existing: &BTreeSet<String>,
    previous_rules: &[u8],
) -> Result<Snapshot, GitBridgeError> {
    let discovery = WorkspaceDiscovery::new(root);
    let possible = if git_ok(root, &["rev-parse", "--is-inside-work-tree"]) {
        let output = git_bytes(root, &["ls-files", "--cached", "-z", "--", "."])?;
        let candidates: Vec<_> = output
            .split(|byte| *byte == 0)
            .filter_map(|bytes| std::str::from_utf8(bytes).ok())
            .filter(|path| !path.is_empty() && !existing.contains(*path))
            .map(ToOwned::to_owned)
            .collect();
        discovery
            .try_check(&candidates)
            .map_err(GitBridgeError::Invalid)?
            .paths
    } else {
        discovery.discover().map_err(GitBridgeError::Invalid)?.paths
    };
    let candidates: Vec<_> = possible
        .into_iter()
        .filter(|path| !existing.contains(path))
        .collect();
    let allowed = sace_ignored_paths_with_rules(previous_rules, &candidates)
        .map_err(GitBridgeError::Invalid)?;
    if allowed.is_empty() {
        return Ok(Snapshot::default());
    }
    let candidates: Vec<_> = allowed.iter().cloned().collect();
    let mut partial = adapter
        .import_files(&root.to_string_lossy(), &candidates)
        .map_err(GitBridgeError::Adapter)?;
    partial
        .containers
        .retain(|_, container| allowed.contains(&container.path_meta));

    // A file removed by an ordinary SACE edit may still exist in Git. Only boundary changes
    // can restore their own tombstones. Initially omitted paths have no tombstones.
    let mut histories = BTreeMap::new();
    let mut protected = BTreeSet::new();
    for record in head
        .symbols
        .values()
        .filter(|symbol| !symbol.alive && partial.containers.contains_key(&symbol.container_id))
    {
        let commit = commit_from_history(store, &mut histories, &record.last_commit)?;
        if !commit.is_some_and(is_ignore_sync) {
            protected.insert(record.container_id.clone());
        }
    }
    partial.containers.retain(|id, _| !protected.contains(id));
    partial
        .symbols
        .retain(|_, symbol| partial.containers.contains_key(&symbol.container_id));
    Ok(partial)
}

fn commit_from_history<'a>(
    store: &dyn ObjectStore,
    cache: &'a mut BTreeMap<String, Option<Commit>>,
    id: &str,
) -> Result<Option<&'a Commit>, GitBridgeError> {
    if !cache.contains_key(id) {
        let commit = match store.get_commit(id) {
            Ok(commit) => Some(commit),
            Err(StoreError::CommitNotFound(_)) => None,
            Err(error) => return Err(error.into()),
        };
        cache.insert(id.to_owned(), commit);
    }
    Ok(cache.get(id).and_then(Option::as_ref))
}

fn count_external_callers(
    head: &Snapshot,
    removed: &BTreeSet<ContainerId>,
    retired: &BTreeSet<SymbolId>,
    report: &mut IgnoreSyncReport,
) {
    let mut referenced = BTreeSet::new();
    let mut caller_paths = BTreeSet::new();
    for (_, symbol) in head
        .live_symbols()
        .filter(|(_, symbol)| !removed.contains(&symbol.container_id))
    {
        let mut targets = symbol
            .refs
            .iter()
            .filter(|edge| edge.kind.is_resolved() && retired.contains(&edge.to))
            .map(|edge| &edge.to)
            .peekable();
        if targets.peek().is_some() {
            report.live_external_callers += 1;
            referenced.extend(targets);
            if let Some(container) = head.containers.get(&symbol.container_id) {
                caller_paths.insert(container.path_meta.clone());
            }
        }
    }
    for container in head.containers.values().filter(|container| {
        !removed.contains(&container.container_id)
            && container
                .dep_order
                .iter()
                .any(|dep| removed.contains(&dep.container_id))
    }) {
        report.live_external_importing_files += 1;
        caller_paths.insert(container.path_meta.clone());
    }
    report.externally_referenced_symbols = referenced.len();
    report.external_caller_paths = caller_paths.into_iter().take(MAX_SAMPLES).collect();
}

#[cfg(test)]
mod tests {
    use super::*;
    use sace_adapter_py::PyAdapter;
    use sace_engine::MemoryStore;
    use sace_host::ScratchDir;
    use std::fs;

    fn fixture() -> (ScratchDir, PyAdapter, MemoryStore, Commit) {
        fixture_at(
            &[
                ("dep.py", "def number():\n    return 1\n"),
                (
                    "use.py",
                    "from dep import number\ndef caller():\n    return number()\n",
                ),
            ],
            None,
        )
    }

    fn fixture_at(
        files: &[(&str, &str)],
        ignore: Option<&str>,
    ) -> (ScratchDir, PyAdapter, MemoryStore, Commit) {
        let root = ScratchDir::new("sace-ignore-sync").unwrap();
        for (path, body) in files {
            let destination = root.path().join(path);
            fs::create_dir_all(destination.parent().unwrap()).unwrap();
            fs::write(destination, body).unwrap();
        }
        if let Some(policy) = ignore {
            fs::write(root.path().join(".saceignore"), policy).unwrap();
        }
        assert!(git_ok(root.path(), &["init", "-q"]));
        assert!(git_ok(root.path(), &["add", "--", "."]));
        let adapter = PyAdapter::new();
        let snapshot = adapter.import_repo(&root.path().to_string_lossy()).unwrap();
        let mut store = MemoryStore::new();
        let snapshot = store.put_snapshot(snapshot).unwrap();
        let message =
            ignore_policy_message("initial import", ignore.unwrap_or_default().as_bytes());
        let initial = Commit::new(Vec::new(), snapshot, "fixture", 0, BTreeSet::new())
            .with_meta(Some(message), None);
        let id = store.put_commit(initial.clone()).unwrap();
        store.cas_ref(TARGET_REF, None, id).unwrap();
        (root, adapter, store, initial)
    }

    #[test]
    fn warns_about_live_callers_and_keeps_a_restorable_parent() {
        let (root, adapter, mut store, initial) = fixture();
        let ignore = root.path().join(".saceignore");
        fs::write(&ignore, "/dep.py\n").unwrap();
        let expected_head = initial.commit_id.as_str();
        let preview = IgnoreSyncPlan::prepare(&store, &adapter, root.path(), false)
            .unwrap()
            .preview();
        assert_eq!(preview.drop.sample_paths, ["dep.py"]);
        assert_eq!(preview.external_caller_paths, ["use.py"]);
        assert!(preview.live_external_callers > 0);
        assert_eq!(store.get_ref(TARGET_REF).unwrap(), expected_head);

        let dropped = IgnoreSyncPlan::prepare(&store, &adapter, root.path(), true)
            .unwrap()
            .apply(&mut store, "tester")
            .unwrap()
            .commit
            .unwrap();
        assert_eq!(dropped.parents, [expected_head]);
        let snapshot = store.get_snapshot(&dropped.snapshot_id).unwrap();
        assert!(
            snapshot
                .containers
                .values()
                .all(|c| c.path_meta != "dep.py")
        );
        assert!(
            store
                .get_snapshot(&initial.snapshot_id)
                .unwrap()
                .containers
                .values()
                .any(|c| c.path_meta == "dep.py")
        );

        fs::remove_file(&ignore).unwrap();
        let restored = IgnoreSyncPlan::prepare(&store, &adapter, root.path(), true)
            .unwrap()
            .apply(&mut store, "tester")
            .unwrap();
        assert_eq!(restored.restore.sample_paths, ["dep.py"]);
        let snapshot = store
            .get_snapshot(&restored.commit.unwrap().snapshot_id)
            .unwrap();
        let target = snapshot
            .live_symbols()
            .find(|(_, sv)| sv.display_name == "number")
            .unwrap()
            .0;
        let caller = snapshot
            .live_symbols()
            .find(|(_, sv)| sv.display_name == "caller")
            .unwrap()
            .1;
        assert!(caller.resolved_deps().contains(target));
    }

    #[test]
    fn refuses_to_apply_a_plan_at_a_stale_head() {
        let (root, adapter, mut store, initial) = fixture();
        fs::write(root.path().join(".saceignore"), "/dep.py\n").unwrap();
        let plan = IgnoreSyncPlan::prepare(&store, &adapter, root.path(), true).unwrap();
        let child = store
            .put_commit(Commit::new(
                vec![initial.commit_id.clone()],
                initial.snapshot_id,
                "concurrent",
                1,
                BTreeSet::new(),
            ))
            .unwrap();
        store
            .cas_ref(TARGET_REF, Some(&initial.commit_id), child.clone())
            .unwrap();
        assert!(matches!(
            plan.apply(&mut store, "tester"),
            Err(GitBridgeError::Store(StoreError::CasFailed { .. }))
        ));
        assert_eq!(store.get_ref(TARGET_REF).unwrap(), child);
    }

    #[test]
    fn refuses_to_apply_after_an_ignore_rule_edit() {
        let (root, adapter, mut store, initial) = fixture();
        let ignore = root.path().join(".saceignore");
        fs::write(&ignore, "/dep.py\n").unwrap();
        let plan = IgnoreSyncPlan::prepare(&store, &adapter, root.path(), true).unwrap();
        fs::write(&ignore, "/use.py\n").unwrap();
        assert!(matches!(
            plan.apply(&mut store, "tester"),
            Err(GitBridgeError::Invalid(reason)) if reason.contains("changed after planning")
        ));
        assert_eq!(store.get_ref(TARGET_REF).unwrap(), initial.commit_id);
    }

    #[test]
    fn restores_initially_ignored_files_and_relinks_their_callers_without_adding_unrelated_paths() {
        let (root, adapter, mut store, initial) = fixture_at(
            &[
                ("dep.py", "def number():\n    return 1\n"),
                (
                    "use.py",
                    "from dep import number\ndef caller():\n    return number()\n",
                ),
            ],
            Some("/dep.py\n"),
        );
        assert_eq!(
            store
                .get_snapshot(&initial.snapshot_id)
                .unwrap()
                .containers
                .len(),
            1
        );
        fs::write(
            root.path().join("new.py"),
            "def unrelated():\n    return 5\n",
        )
        .unwrap();
        assert!(git_ok(root.path(), &["add", "--", "new.py"]));
        let unchanged = IgnoreSyncPlan::prepare(&store, &adapter, root.path(), true)
            .unwrap()
            .apply(&mut store, "tester")
            .unwrap();
        assert_eq!(unchanged.restore.count, 0);
        assert!(unchanged.commit.is_none());
        fs::remove_file(root.path().join(".saceignore")).unwrap();
        let restored = IgnoreSyncPlan::prepare(&store, &adapter, root.path(), true)
            .unwrap()
            .apply(&mut store, "tester")
            .unwrap();
        assert_eq!(restored.restore.sample_paths, ["dep.py"]);
        let snapshot = store
            .get_snapshot(&restored.commit.unwrap().snapshot_id)
            .unwrap();
        let target = snapshot
            .live_symbols()
            .find(|(_, sv)| sv.display_name == "number")
            .unwrap()
            .0;
        let caller = snapshot
            .live_symbols()
            .find(|(_, sv)| sv.display_name == "caller")
            .unwrap()
            .1;
        assert!(caller.resolved_deps().contains(target));
    }

    #[test]
    fn recomputes_side_effect_dependency_order_on_drop_and_restore() {
        let (root, adapter, mut store, initial) = fixture_at(
            &[
                ("pkg/__init__.py", "print('initialize')\n"),
                ("pkg/use.py", "def caller():\n    return 1\n"),
            ],
            None,
        );
        let original = store.get_snapshot(&initial.snapshot_id).unwrap();
        let id = original
            .containers
            .values()
            .find(|c| c.path_meta == "pkg/__init__.py")
            .unwrap()
            .container_id
            .clone();
        let side_effect_import = |snap: &Snapshot| {
            snap.containers
                .values()
                .find(|c| c.path_meta == "pkg/use.py")
                .unwrap()
                .dep_order
                .iter()
                .any(|dep| dep.side_effect_only && dep.container_id == id)
        };
        assert!(side_effect_import(&original));
        let ignore = root.path().join(".saceignore");
        fs::write(&ignore, "/pkg/__init__.py\n").unwrap();
        let dropped = IgnoreSyncPlan::prepare(&store, &adapter, root.path(), true)
            .unwrap()
            .apply(&mut store, "tester")
            .unwrap();
        assert_eq!(dropped.live_external_importing_files, 1);
        let snapshot = store
            .get_snapshot(&dropped.commit.unwrap().snapshot_id)
            .unwrap();
        assert!(!side_effect_import(&snapshot));
        fs::remove_file(&ignore).unwrap();
        let restored = IgnoreSyncPlan::prepare(&store, &adapter, root.path(), true)
            .unwrap()
            .apply(&mut store, "tester")
            .unwrap();
        let snapshot = store
            .get_snapshot(&restored.commit.unwrap().snapshot_id)
            .unwrap();
        assert!(side_effect_import(&snapshot));
    }
}
