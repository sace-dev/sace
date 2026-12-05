use sace_engine::{
    Clock, LanguageAdapter, MergeConflict, MergeEngine, MergeOutcome, MergeResolution, ObjectStore,
    PolicyContext, StoreError,
};
use sace_model::{CommitId, SymbolId};
use sace_sgp::SystemClock;
use sace_store_sqlite::SqliteStore;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ResolveStrategy {
    UseGit,
    KeepSace,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GitResolveRequest {
    pub strategy: ResolveStrategy,
    #[serde(default)]
    pub target_ref: Option<String>,
    #[serde(default)]
    pub tracking_ref: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct GitResolveReport {
    pub ok: bool,
    pub strategy: ResolveStrategy,
    pub backup_ref: String,
    pub target_ref: String,
    pub tracking_ref: String,
    pub old_head: String,
    pub new_head: String,
    pub resolved_conflicts: usize,
}

fn allocate_backup_ref(store: &SqliteStore, target_ref: &str) -> String {
    let seconds = SystemClock.now_ms() / 1_000;
    let base = format!("backup/{target_ref}-{seconds}");
    let mut candidate = base.clone();
    let mut suffix = 0;
    while store.get_ref(&candidate).is_ok() {
        suffix += 1;
        candidate = format!("{base}-{suffix}");
    }
    candidate
}

/// Resolve Git divergence while the caller holds the repository writer lock.
pub(crate) fn resolve_git_sync(
    store: &mut SqliteStore,
    adapter: &dyn LanguageAdapter,
    req: &GitResolveRequest,
    agent_id: &str,
) -> Result<GitResolveReport, String> {
    let target_ref = req.target_ref.as_deref().unwrap_or("main");
    let tracking_ref = req.tracking_ref.as_deref().unwrap_or("origin-main");
    for (field, name) in [("target_ref", target_ref), ("tracking_ref", tracking_ref)] {
        if name.trim().is_empty() || name.contains("..") || name.chars().any(char::is_control) {
            return Err(format!("invalid {field}: {name:?}"));
        }
    }
    if target_ref == tracking_ref {
        return Err("target_ref and tracking_ref must differ".to_string());
    }

    let old_head = store
        .get_ref(target_ref)
        .map_err(|error| format!("cannot resolve target ref {target_ref:?}: {error}"))?;
    let tracking_head = store
        .get_ref(tracking_ref)
        .map_err(|error| format!("cannot resolve tracking ref {tracking_ref:?}: {error}"))?;
    let backup_ref = loop {
        let candidate = allocate_backup_ref(store, target_ref);
        match store.cas_ref(&candidate, None, old_head.clone()) {
            Ok(()) => break candidate,
            Err(StoreError::CasFailed { .. }) => {}
            Err(error) => return Err(format!("cannot save backup ref {candidate:?}: {error}")),
        }
    };

    let (new_head, resolved_conflicts) = if old_head == tracking_head {
        (old_head.clone(), 0)
    } else {
        match req.strategy {
            ResolveStrategy::UseGit => {
                let parents = [old_head.clone(), tracking_head.clone()];
                let conflict_count = match MergeEngine::merge_commits(store, adapter, &parents) {
                    Ok(MergeOutcome::Conflicts(conflicts)) => conflicts.len(),
                    _ => 0,
                };
                store
                    .cas_ref(target_ref, Some(&old_head), tracking_head.clone())
                    .map_err(|error| format!("cannot update target ref {target_ref:?}: {error}"))?;
                (tracking_head, conflict_count)
            }
            ResolveStrategy::KeepSace => {
                let parents = [old_head.clone(), tracking_head];
                merge_keeping_sace(store, adapter, &parents, target_ref, agent_id)?
            }
        }
    };
    Ok(GitResolveReport {
        ok: true,
        strategy: req.strategy,
        backup_ref,
        target_ref: target_ref.to_string(),
        tracking_ref: tracking_ref.to_string(),
        old_head,
        new_head,
        resolved_conflicts,
    })
}

fn merge_keeping_sace(
    store: &mut SqliteStore,
    adapter: &dyn LanguageAdapter,
    parents: &[CommitId; 2],
    target_ref: &str,
    agent_id: &str,
) -> Result<(CommitId, usize), String> {
    let mut resolutions: BTreeMap<SymbolId, MergeResolution> = BTreeMap::new();
    let outcome = MergeEngine::merge_commits(store, adapter, parents)
        .map_err(|error| format!("cannot inspect merge conflicts: {error}"))?;
    if let MergeOutcome::Conflicts(conflicts) = outcome {
        let old_commit = store
            .get_commit(&parents[0])
            .map_err(|error| format!("cannot read target commit: {error}"))?;
        for conflict in conflicts {
            let MergeConflict::SymbolConflict { symbol_id, .. } = conflict else {
                continue;
            };
            let symbol = store
                .get_symbol_in_snapshot(&old_commit.snapshot_id, &symbol_id)
                .map_err(|error| format!("cannot read target symbol {symbol_id:?}: {error}"))?;
            // "Ours": the target's own body, or (issue #280) its deletion when the target no
            // longer has the symbol live, instead of leaving the conflict unresolvable.
            match symbol.filter(|symbol| symbol.alive) {
                Some(symbol) => resolutions.insert(symbol_id, MergeResolution::Body(symbol.body)),
                None => resolutions.insert(symbol_id, MergeResolution::Delete),
            };
        }
    }

    let commit = MergeEngine::merge_into_ref_with_resolutions(
        store,
        adapter,
        parents,
        target_ref,
        agent_id,
        &resolutions,
        // Reconciling the Git-mirroring tracking ref: its side is already-published Git
        // history, and every resolution re-selects the target's own body (no caller content).
        &PolicyContext::TrustedImport,
    )
    .map_err(|error| format!("cannot merge into target ref {target_ref:?}: {error}"))?
    .map_err(|conflicts| {
        format!(
            "merge still has {} conflict(s): {conflicts:?}",
            conflicts.len()
        )
    })?;
    Ok((commit.commit_id, resolutions.len()))
}

#[cfg(test)]
mod tests {
    use super::{GitResolveRequest, ResolveStrategy, allocate_backup_ref, resolve_git_sync};
    use sace_engine::{ObjectStore, RouterAdapter};
    use sace_model::{Commit, Snapshot};
    use sace_store_sqlite::SqliteStore;
    use std::collections::{BTreeMap, BTreeSet};

    fn setup() -> Result<(SqliteStore, String, String), Box<dyn std::error::Error>> {
        let mut store = SqliteStore::open_in_memory(4)?;
        let snapshot_id =
            store.put_snapshot(Snapshot::from_maps(BTreeMap::new(), BTreeMap::new()))?;
        let old_head = store.put_commit(Commit::new(
            Vec::new(),
            snapshot_id.clone(),
            "sace",
            1,
            BTreeSet::new(),
        ))?;
        let tracking_head = store.put_commit(Commit::new(
            vec![old_head.clone()],
            snapshot_id,
            "git",
            2,
            BTreeSet::new(),
        ))?;
        store.cas_ref("main", None, old_head.clone())?;
        store.cas_ref("origin-main", None, tracking_head.clone())?;
        Ok((store, old_head, tracking_head))
    }

    #[test]
    fn allocates_unused_backup_ref() -> Result<(), Box<dyn std::error::Error>> {
        let (mut store, old_head, _) = setup()?;
        let first = allocate_backup_ref(&store, "main");
        assert!(first.starts_with("backup/main-"));
        store.cas_ref(&first, None, old_head.clone())?;
        let second = allocate_backup_ref(&store, "main");
        assert_ne!(first, second);
        assert!(store.get_ref(&second).is_err());
        assert_eq!(store.get_ref(&first)?, old_head);
        Ok(())
    }

    #[test]
    fn use_git_saves_previous_head_and_moves_target() -> Result<(), Box<dyn std::error::Error>> {
        let (mut store, old_head, tracking_head) = setup()?;
        let req = GitResolveRequest {
            strategy: ResolveStrategy::UseGit,
            target_ref: None,
            tracking_ref: None,
        };
        let report = resolve_git_sync(&mut store, &RouterAdapter::new(), &req, "test")?;

        assert_eq!(report.old_head, old_head);
        assert_eq!(report.new_head, tracking_head);
        assert_eq!(report.resolved_conflicts, 0);
        assert_eq!(store.get_ref(&report.backup_ref)?, old_head);
        assert_eq!(store.get_ref("main")?, tracking_head);
        assert_eq!(store.get_ref("origin-main")?, tracking_head);
        Ok(())
    }
}
