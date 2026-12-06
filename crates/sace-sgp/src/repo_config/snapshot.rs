//! Reading `sace.toml` from a snapshot (never from the host checkout) and the commit check.
//!
//! `sace.toml` is an ordinary container: the built-in `config` adapter (or the `text`
//! passthrough) imports it, and its text is projected back from the snapshot's members here.

use super::{CONFIG_PATH, ConfigIssue, RepoConfig};
use sace_engine::{CommitEngine, LanguageAdapter, MemberIndex, ObjectStore, TxHandle};
use sace_model::{CleanupGate, ContainerId, PolicyViolation, Snapshot};
use std::collections::{BTreeMap, BTreeSet};

/// Why a snapshot's `sace.toml` could not be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadError {
    /// The store or the projection failed.
    Read(String),
    /// The file is there but invalid.
    Invalid(Vec<ConfigIssue>),
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Read(e) => write!(f, "cannot read {CONFIG_PATH}: {e}"),
            Self::Invalid(issues) => f.write_str(&super::render_issues(CONFIG_PATH, issues)),
        }
    }
}

/// Text of `snap`'s container `cid`, projected by the adapter of its language (`config` or
/// `text`, the two built-ins that can import a `.toml` file).
pub fn project_text(snap: &Snapshot, cid: &ContainerId) -> Result<String, String> {
    let ctr = snap
        .containers
        .get(cid)
        .ok_or_else(|| format!("container `{cid}` not found"))?;
    let config = sace_adapter_config::ConfigAdapter::new();
    let text = sace_adapter_text::TextAdapter::new();
    let adapter: &dyn LanguageAdapter = match ctr.language.as_str() {
        "config" => &config,
        sace_adapter_text::LANGUAGE => &text,
        other => {
            return Err(format!(
                "`{}` is imported as `{other}`; it must be imported by the built-in `config` \
                 adapter (register `--adapter config=builtin`)",
                ctr.path_meta
            ));
        }
    };
    let projected = MemberIndex::new(snap).project(adapter, cid)?;
    projected
        .files
        .get(&ctr.path_meta)
        .or_else(|| projected.files.values().next())
        .cloned()
        .ok_or_else(|| format!("projection of `{}` produced no text", ctr.path_meta))
}

/// Container `cid` of `snapshot_id` as a mini snapshot holding only it and its live members
/// (O(file), never the whole graph).
fn container_snapshot(
    store: &dyn ObjectStore,
    snapshot_id: &str,
    cid: &ContainerId,
) -> Result<Snapshot, String> {
    let containers = store
        .get_containers_in_snapshot(snapshot_id, &BTreeSet::from([cid.clone()]))
        .map_err(|e| e.to_string())?;
    let members = store
        .container_members_in_snapshot(snapshot_id, cid)
        .map_err(|e| e.to_string())?;
    let symbols: BTreeMap<_, _> = members
        .into_iter()
        .map(|sv| (sv.symbol_id.clone(), sv))
        .collect();
    Ok(Snapshot::from_maps(symbols, containers))
}

/// Text of `sace.toml` in `snapshot_id` (`None` when the snapshot has none).
pub fn read_text(store: &dyn ObjectStore, snapshot_id: &str) -> Result<Option<String>, String> {
    let Some(cid) = store
        .find_container_by_path_in_snapshot(snapshot_id, CONFIG_PATH)
        .map_err(|e| e.to_string())?
    else {
        return Ok(None);
    };
    let snap = container_snapshot(store, snapshot_id, &cid)?;
    project_text(&snap, &cid).map(Some)
}

/// The validated `sace.toml` of `snapshot_id` (`None` when there is none: auto-detection).
pub fn load(store: &dyn ObjectStore, snapshot_id: &str) -> Result<Option<RepoConfig>, LoadError> {
    match read_text(store, snapshot_id).map_err(LoadError::Read)? {
        None => Ok(None),
        Some(text) => RepoConfig::parse(&text)
            .map(Some)
            .map_err(LoadError::Invalid),
    }
}

/// [`load`] at the head of `ref_name`.
pub fn load_at_ref(
    store: &dyn ObjectStore,
    ref_name: &str,
) -> Result<Option<RepoConfig>, LoadError> {
    let snapshot_id = head_snapshot(store, ref_name).map_err(LoadError::Read)?;
    load(store, &snapshot_id)
}

/// [`load`] of an in-memory snapshot (an import result).
pub fn load_from(snap: &Snapshot) -> Result<Option<RepoConfig>, LoadError> {
    let Some(cid) = snap
        .containers
        .values()
        .find(|c| c.path_meta == CONFIG_PATH)
        .map(|c| c.container_id.clone())
    else {
        return Ok(None);
    };
    let text = project_text(snap, &cid).map_err(LoadError::Read)?;
    RepoConfig::parse(&text)
        .map(Some)
        .map_err(LoadError::Invalid)
}

/// Protect the target's active cleanups when a merge changes the repository configuration.
pub(crate) fn check_merge_cleanups(
    before: &Snapshot,
    after: &Snapshot,
) -> Result<(), Box<PolicyViolation>> {
    let invalid_config = |error: LoadError| {
        Box::new(PolicyViolation {
            rule_id: "cleanup".into(),
            code: "invalid_repo_config".into(),
            path: CONFIG_PATH.into(),
            symbol_id: None,
            reason: error.to_string(),
            fix_hint: format!("Fix {CONFIG_PATH} before merging."),
        })
    };
    let Some(base) = load_from(before).map_err(invalid_config)? else {
        return Ok(());
    };
    if base.policy.cleanups.is_empty() {
        return Ok(());
    }
    let next = load_from(after)
        .map_err(invalid_config)?
        .map_or_else(Vec::new, |config| config.policy.cleanups);

    // A merge has no explicit cancellation. Only the audited cleanup tool can grant it.
    sace_engine::cleanup::check_cleanup_tampering(
        &base.policy.cleanups,
        &next,
        after,
        false,
        &BTreeSet::new(),
    )
    .into_iter()
    .next()
    .map_or(Ok(()), |violation| Err(Box::new(violation)))
}

fn head_snapshot(store: &dyn ObjectStore, ref_name: &str) -> Result<String, String> {
    let head = store.get_ref(ref_name).map_err(|e| e.to_string())?;
    Ok(store
        .get_commit(&head)
        .map_err(|e| e.to_string())?
        .snapshot_id)
}

/// Where `sace.toml` stands after an open transaction commits.
enum TxConfig {
    /// Neither `HEAD` nor the tx has one.
    Absent,
    /// The tx deletes or moves it away (the repo goes back to auto-detection).
    Removed,
    /// Container `cid` holds it after the commit; `edited`: the tx changes its text or creates it.
    Present { cid: ContainerId, edited: bool },
}

/// Text of `cid` once open tx `tx` lands on `snapshot_id`: its staged writes and container
/// operations overlaid exactly as the commit merges them (`tx.base`: the tx's own view; the
/// current head: the post-commit file, including sections other commits added meanwhile).
fn staged_text(
    store: &dyn ObjectStore,
    tx: &TxHandle,
    snapshot_id: &str,
    cid: &ContainerId,
) -> Result<String, String> {
    let overlay =
        CommitEngine::tx_overlay_closure_on(store, tx, snapshot_id, &BTreeSet::from([cid.clone()]))
            .map_err(|e| e.to_string())?;
    project_text(&overlay, cid)
}

/// Outcome of a passing [`check_commit`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommitCheck {
    /// The commit adds, edits, moves or deletes `sace.toml`.
    pub config_changed: bool,
}

/// Re-check `sace.toml` against what open tx `tx` would commit onto the current head of
/// `tx.target_ref`: the merged post-commit file, so two transactions that each add a valid
/// section cannot together land an invalid one. Callers run it under the writer lock that also
/// lands the commit (no other commit can move the head in between). Refused (every issue names
/// its key):
///
/// - the commit creates or edits `sace.toml` and the result is invalid or names a path the
///   resulting snapshot does not hold;
/// - the commit leaves an unedited `sace.toml` naming a path that held something before the
///   commit and no longer does (renaming `frontend/` while `adapters[0].root = "frontend"`).
///
/// A problem that predates the commit and that the commit does not touch is not charged to it
/// (`doctor --runtime` and `repo config check` report it). A repo without `sace.toml` costs one
/// indexed path lookup; a tx without container operations that leaves `sace.toml` alone costs
/// the same.
pub fn check_commit(
    store: &dyn ObjectStore,
    tx: &TxHandle,
) -> Result<CommitCheck, Vec<ConfigIssue>> {
    check_commit_with_cancel(store, tx, None)
}

/// The optional cancel ID is supplied only by the Admin-only `cleanup_cancel` tool.
pub(crate) fn check_commit_with_cancel(
    store: &dyn ObjectStore,
    tx: &TxHandle,
    cancel_id: Option<&str>,
) -> Result<CommitCheck, Vec<ConfigIssue>> {
    // @sace-calls check_cleanup_config_change
    // @sace-calls check_commit_with_cancel
    let read = |e: String| {
        vec![ConfigIssue::new(
            "",
            format!("cannot check {CONFIG_PATH}: {e}"),
        )]
    };
    let head = head_snapshot(store, &tx.target_ref).map_err(read)?;
    let head_cid = store
        .find_container_by_path_in_snapshot(&head, CONFIG_PATH)
        .map_err(|e| read(e.to_string()))?;
    let state = tx_config_state(tx, head_cid.as_ref());
    let (cid, edited) = match state {
        TxConfig::Absent => {
            return Ok(CommitCheck {
                config_changed: false,
            });
        }
        TxConfig::Removed => {
            check_cleanup_config_change(store, tx, &head, &[], cancel_id)?;
            return Ok(CommitCheck {
                config_changed: true,
            });
        }
        TxConfig::Present { cid, edited } => (cid, edited),
    };
    // An unedited file can only go stale when a path disappears: creating or rewriting containers
    // in place cannot strand a reference, so those commits skip the full path scan (which runs
    // under the writer lock).
    if !edited && !removes_paths(store, &head, tx).map_err(read)? {
        return Ok(CommitCheck {
            config_changed: false,
        });
    }
    let text = if edited {
        staged_text(store, tx, &head, &cid)
    } else {
        container_snapshot(store, &head, &cid).and_then(|s| project_text(&s, &cid))
    }
    .map_err(read)?;
    let config = match RepoConfig::parse(&text) {
        Ok(config) => config,
        // An unedited file that was already invalid is not this commit's doing.
        Err(_) if !edited => {
            return Ok(CommitCheck {
                config_changed: false,
            });
        }
        Err(issues) => return Err(issues),
    };
    if edited {
        check_cleanup_config_change(store, tx, &head, &config.policy.cleanups, cancel_id)?;
    }
    let head_paths = store
        .container_paths_in_snapshot(&head)
        .map_err(|e| read(e.to_string()))?;
    let after = paths_after(store, &head, &head_paths, tx).map_err(read)?;
    let dangling = config.dangling_paths(&after);
    let charged: Vec<ConfigIssue> = if edited {
        dangling
    } else {
        let before: BTreeSet<String> = config
            .dangling_paths(&head_paths)
            .into_iter()
            .map(|i| i.key)
            .collect();
        dangling
            .into_iter()
            .filter(|i| !before.contains(&i.key))
            .collect()
    };
    if charged.is_empty() {
        Ok(CommitCheck {
            config_changed: edited,
        })
    } else {
        Err(charged)
    }
}

fn check_cleanup_config_change(
    store: &dyn ObjectStore,
    tx: &TxHandle,
    head: &str,
    next_cleanups: &[CleanupGate],
    cancel_id: Option<&str>,
) -> Result<(), Vec<ConfigIssue>> {
    let invalid = |error: String| vec![ConfigIssue::new("cleanup", error)];
    let base = match load(store, head) {
        Ok(Some(config)) => config.policy.cleanups,
        Ok(None) | Err(LoadError::Invalid(_)) => return Ok(()),
        Err(error) => return Err(invalid(error.to_string())),
    };
    if base.is_empty() || base == next_cleanups {
        return Ok(());
    }
    let base_snapshot = store
        .get_snapshot(head)
        .map_err(|e| invalid(e.to_string()))?;
    let next_snapshot = sace_engine::commit::apply_overlay_full(
        &base_snapshot,
        &tx.writes,
        &BTreeMap::new(),
        tx.container_ops(),
        &tx.order_touched,
        0,
        None,
    );
    let cancel_ids = cancel_id.into_iter().map(str::to_owned).collect();
    let violations = sace_engine::cleanup::check_cleanup_tampering(
        &base,
        next_cleanups,
        &next_snapshot,
        cancel_id.is_some(),
        &cancel_ids,
    );
    if violations.is_empty() {
        Ok(())
    } else {
        Err(violations
            .into_iter()
            .map(|violation| {
                ConfigIssue::new(
                    format!("cleanup.{}", violation.rule_id),
                    violation.to_string(),
                )
            })
            .collect())
    }
}

fn tx_config_state(tx: &TxHandle, head_cid: Option<&ContainerId>) -> TxConfig {
    let staged = tx
        .container_writes
        .iter()
        .find(|(cid, c)| c.path_meta == CONFIG_PATH && !tx.deleted_containers.contains(*cid))
        .map(|(cid, _)| cid.clone());
    if let Some(cid) = staged {
        // A staged container record (created, moved here, or its header / imports rewritten)
        // changes the file even without a member write.
        return TxConfig::Present { cid, edited: true };
    }
    let Some(cid) = head_cid else {
        return TxConfig::Absent;
    };
    let moved_away = tx
        .container_writes
        .get(cid)
        .is_some_and(|c| c.path_meta != CONFIG_PATH);
    if tx.deleted_containers.contains(cid) || moved_away {
        return TxConfig::Removed;
    }
    TxConfig::Present {
        cid: cid.clone(),
        edited: container_text_touched(tx, cid),
    }
}

/// Whether `tx` deletes a container or moves one away from its path at `head` (`O(k)` lookups).
fn removes_paths(store: &dyn ObjectStore, head: &str, tx: &TxHandle) -> Result<bool, String> {
    if !tx.deleted_containers.is_empty() {
        return Ok(true);
    }
    if tx.container_writes.is_empty() {
        return Ok(false);
    }
    let ids: BTreeSet<ContainerId> = tx.container_writes.keys().cloned().collect();
    let at_head = store
        .get_containers_in_snapshot(head, &ids)
        .map_err(|e| e.to_string())?;
    Ok(at_head.iter().any(|(cid, c)| {
        tx.container_writes
            .get(cid)
            .is_some_and(|staged| staged.path_meta != c.path_meta)
    }))
}

/// Whether `tx` stages a member write or an order change in container `cid`.
fn container_text_touched(tx: &TxHandle, cid: &str) -> bool {
    tx.order_touched.contains(cid) || tx.writes.values().any(|sv| sv.container_id == cid)
}

/// Every container path after `tx` commits onto `head`: `head_paths` minus deleted and moved
/// containers, plus created and moved-to paths.
fn paths_after(
    store: &dyn ObjectStore,
    head: &str,
    head_paths: &BTreeSet<String>,
    tx: &TxHandle,
) -> Result<BTreeSet<String>, String> {
    let ids: BTreeSet<ContainerId> = tx
        .container_writes
        .keys()
        .chain(tx.deleted_containers.iter())
        .cloned()
        .collect();
    let at_head = store
        .get_containers_in_snapshot(head, &ids)
        .map_err(|e| e.to_string())?;
    let mut out = head_paths.clone();
    for c in at_head.values() {
        out.remove(&c.path_meta);
    }
    for (cid, c) in &tx.container_writes {
        if !tx.deleted_containers.contains(cid) {
            out.insert(c.path_meta.clone());
        }
    }
    Ok(out)
}

/// The `sace.toml` an open tx sees (`tx.base` + its staged edits).
pub fn load_in_tx(store: &dyn ObjectStore, tx: &TxHandle) -> Result<Option<RepoConfig>, LoadError> {
    let base_cid = store
        .find_container_by_path_in_snapshot(&tx.base_snapshot_id, CONFIG_PATH)
        .map_err(|e| LoadError::Read(e.to_string()))?;
    let cid = match tx_config_state(tx, base_cid.as_ref()) {
        TxConfig::Absent | TxConfig::Removed => return Ok(None),
        TxConfig::Present { cid, edited: false } if base_cid.as_ref() == Some(&cid) => {
            return load(store, &tx.base_snapshot_id);
        }
        TxConfig::Present { cid, .. } => cid,
    };
    let text = staged_text(store, tx, &tx.base_snapshot_id, &cid).map_err(LoadError::Read)?;
    RepoConfig::parse(&text)
        .map(Some)
        .map_err(LoadError::Invalid)
}
