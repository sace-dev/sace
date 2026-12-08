use super::engine::Synthesized;
use super::{MergeConflict, MergeEngine, MergeOutcome, MergeReport, MergeResolution};
use crate::adapter::LanguageAdapter;
use crate::dag::CommitGraph;
use crate::policy::PolicyContext;
use crate::store::{ObjectStore, StoreError};
use sace_model::{AgentId, Commit, CommitId, Diagnostic, Snapshot, SymbolId, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};

impl MergeEngine {
    /// Perform an N-way merge of `branch_commits` and atomically create an N-parent merge commit
    /// on `target_ref` (via CAS), admitted by the mandatory `policy` context (issue #212).
    pub fn merge_into_ref(
        store: &mut dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        branch_commits: &[CommitId],
        target_ref: &str,
        agent_id: impl Into<AgentId>,
        policy: &PolicyContext<'_>,
    ) -> Result<Result<Commit, Vec<MergeConflict>>, StoreError> {
        Self::merge_into_ref_with_resolutions(
            store,
            adapter,
            branch_commits,
            target_ref,
            agent_id,
            &BTreeMap::new(),
            policy,
        )
    }

    /// [`Self::merge_into_ref`] with manual conflict resolutions (issue #57, see
    /// [`Self::merge_commits_with_resolutions`] for the fail-closed rules). Any conflict, unused
    /// resolution or validation failure returns `Ok(Err(..))` and never moves `target_ref`. A
    /// resolved symbol's `last_commit`, `body_commit` and `meta_commit` are all stamped with the
    /// merge commit id, so the resolution causally dominates every competing branch version.
    ///
    /// DAG hardening (issue #26): `parents[0]` of the merge commit is always the target's
    /// pre-merge HEAD, followed by the other branch commits in commit-id order, so the target's
    /// first-parent chain is its own history (the merged snapshot does not depend on this order).
    /// A branch change that the target merged earlier and then undid is reported as
    /// [`MergeConflict::PreviouslyUndoneMerge`] instead of being silently kept undone; a
    /// resolution for that symbol re-applies the given body (re-creating it from the branch
    /// version when the target deleted it), and a [`MergeResolution::Delete`] for it accepts the
    /// undo by deleting the symbol (a no-op when the target already deleted it).
    ///
    /// Policy (issue #212): `policy` is mandatory. The final merged snapshot, resolutions and
    /// re-applied bodies included, is checked against the target's pre-merge HEAD with the
    /// rules of a commit ([`PolicyContext::check_change`]); a denial is
    /// [`MergeConflict::PolicyDenied`] and never moves `target_ref`.
    pub fn merge_into_ref_with_resolutions(
        store: &mut dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        branch_commits: &[CommitId],
        target_ref: &str,
        agent_id: impl Into<AgentId>,
        resolutions: &BTreeMap<SymbolId, MergeResolution>,
        policy: &PolicyContext<'_>,
    ) -> Result<Result<Commit, Vec<MergeConflict>>, StoreError> {
        Self::merge_into_ref_with_warnings(
            store,
            adapter,
            branch_commits,
            target_ref,
            agent_id,
            resolutions,
            policy,
        )
        .map(|outcome| outcome.map(|report| report.commit))
    }

    /// Perform a resolving merge and return warnings emitted under the target's policy.
    ///
    /// # Errors
    /// Returns a store error if the merge inputs or result cannot be read or persisted.
    pub fn merge_into_ref_with_warnings(
        store: &mut dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        branch_commits: &[CommitId],
        target_ref: &str,
        agent_id: impl Into<AgentId>,
        resolutions: &BTreeMap<SymbolId, MergeResolution>,
        policy: &PolicyContext<'_>,
    ) -> Result<Result<MergeReport, Vec<MergeConflict>>, StoreError> {
        // @sace-calls merge_into_ref_inner
        Self::merge_into_ref_inner(
            store,
            adapter,
            branch_commits,
            target_ref,
            None,
            sace_model::BranchAction::UnreviewedMerge,
            agent_id,
            resolutions,
            policy,
        )
    }

    /// Perform a resolving merge guarded by an exact `expected_head` CAS on `target_ref` (#25).
    ///
    /// Fails closed with [`StoreError::CasFailed`] if `target_ref` has moved away from
    /// `expected_head` before merging or before the final ref CAS.
    ///
    /// # Errors
    /// Returns [`StoreError::CasFailed`] on HEAD movement or another store error on I/O failure.
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors merge_into_ref_with_warnings with the explicit expected_head CAS guard"
    )]
    pub fn merge_into_ref_at_expected_head(
        store: &mut dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        branch_commits: &[CommitId],
        target_ref: &str,
        expected_head: &CommitId,
        agent_id: impl Into<AgentId>,
        resolutions: &BTreeMap<SymbolId, MergeResolution>,
        policy: &PolicyContext<'_>,
    ) -> Result<Result<MergeReport, Vec<MergeConflict>>, StoreError> {
        // @sace-calls merge_into_ref_inner
        Self::merge_into_ref_inner(
            store,
            adapter,
            branch_commits,
            target_ref,
            Some(expected_head),
            sace_model::BranchAction::ReviewedMerge,
            agent_id,
            resolutions,
            policy,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "shared landing path for unreviewed and CAS-guarded reviewed merges"
    )]
    fn merge_into_ref_inner(
        store: &mut dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        branch_commits: &[CommitId],
        target_ref: &str,
        expected_head: Option<&CommitId>,
        branch_action: sace_model::BranchAction,
        agent_id: impl Into<AgentId>,
        resolutions: &BTreeMap<SymbolId, MergeResolution>,
        policy: &PolicyContext<'_>,
    ) -> Result<Result<MergeReport, Vec<MergeConflict>>, StoreError> {
        // @sace-calls check_merge_target
        // @sace-calls stamp_and_commit_merge
        let target_head =
            match check_merge_target(store, target_ref, expected_head, branch_action, policy)? {
                Ok(head) => head,
                Err(conflicts) => return Ok(Err(conflicts)),
            };
        let target_commit = store.get_commit(&target_head)?;
        let parents_vec = target_first_parents(&target_head, branch_commits);
        let target_snap = store.get_snapshot_shared(&target_commit.snapshot_id)?;

        // A symbol whose earlier merged change was undone on the target: a resolution re-applies
        // a body for it, so it is NOT passed to the pure merge (where it would be extraneous).
        let (undone, undone_branch_versions) =
            undone_merges(&*store, &target_head, &target_snap, &parents_vec)?;
        let (reapply, merge_resolutions): (
            BTreeMap<SymbolId, MergeResolution>,
            BTreeMap<SymbolId, MergeResolution>,
        ) =
            resolutions.iter().map(|(k, v)| (k.clone(), v.clone())).partition(|(sid, _)| {
                undone.iter().any(|c| {
                    matches!(c, MergeConflict::PreviouslyUndoneMerge { symbol_id, .. } if symbol_id == sid)
                })
            });

        let mut synthesized = Synthesized::default();
        match Self::merge_with_synthesized(
            store,
            adapter,
            &parents_vec,
            &merge_resolutions,
            &mut synthesized,
        )? {
            MergeOutcome::Conflicts(c) => Ok(Err(c)),
            MergeOutcome::Merged(mut snap) => {
                let unresolved: Vec<MergeConflict> = undone
                    .into_iter()
                    .filter(|c| {
                        !matches!(c, MergeConflict::PreviouslyUndoneMerge { symbol_id, .. } if reapply.contains_key(symbol_id))
                    })
                    .collect();
                if !unresolved.is_empty() {
                    return Ok(Err(unresolved));
                }
                if !reapply.is_empty() {
                    match reapply_undone(adapter, &snap, &reapply, &undone_branch_versions) {
                        Ok((next, checked_set)) => {
                            snap = next;
                            synthesized.checked_set.extend(checked_set);
                        }
                        Err(diags) => return Ok(Err(vec![MergeConflict::SemanticConflict(diags)])),
                    }
                }
                if let Err(violation) = policy.check_change(&target_snap, &snap) {
                    return Ok(Err(vec![MergeConflict::PolicyDenied(violation)]));
                }
                let adapter_advisory_warnings = if let PolicyContext::Caller { policy, .. } = policy
                    && !policy.adapter_rules.is_empty()
                {
                    let target_checks = Self::scoped_check_set(adapter, &snap, &[&target_snap]);
                    let needs_validation =
                        !reapply.is_empty() || !target_checks.is_subset(&synthesized.checked_set);
                    synthesized.checked_set.extend(target_checks);
                    if needs_validation
                        && let Err(diags) = adapter.validate_scoped(&snap, &synthesized.checked_set)
                    {
                        return Ok(Err(vec![MergeConflict::SemanticConflict(diags)]));
                    }
                    match crate::policy::check_adapter_advisories(
                        policy,
                        adapter,
                        &snap,
                        &synthesized.checked_set,
                    ) {
                        Ok(warnings) => warnings,
                        Err(violation) => {
                            return Ok(Err(vec![MergeConflict::PolicyDenied(violation)]));
                        }
                    }
                } else {
                    Vec::new()
                };
                let final_commit = stamp_and_commit_merge(
                    store,
                    target_ref,
                    &target_commit,
                    &target_snap,
                    parents_vec,
                    agent_id.into(),
                    resolutions,
                    &synthesized,
                    snap,
                )?;
                Ok(Ok(MergeReport {
                    commit: final_commit,
                    adapter_advisory_warnings,
                }))
            }
        }
    }
}

/// Merge-commit parents: the target's HEAD first (`parents[0]`, so the target's first-parent
/// chain stays its own history), then every other branch commit once, in commit-id order.
fn target_first_parents(target_head: &CommitId, branch_commits: &[CommitId]) -> Vec<CommitId> {
    let others: BTreeSet<&CommitId> = branch_commits
        .iter()
        .filter(|c| *c != target_head)
        .collect();
    std::iter::once(target_head.clone())
        .chain(others.into_iter().cloned())
        .collect()
}

/// `PreviouslyUndoneMerge` detection (issue #26) for merging `parents[1..]` into the target
/// whose HEAD is `parents[0]`.
///
/// A branch version `vb` of a symbol was undone on the target when:
/// 1. the target's version `vt` differs from `vb` and causally dominates it: `vb`'s body
///    commit `lb` precedes `vt`'s undoing commit `u` (its body commit, or its delete);
/// 2. `lb` reached the target through a merge: it is an ancestor of the target HEAD but not
///    on the target's first-parent chain (the target's own history, see
///    [`target_first_parents`]);
/// 3. the branch has not seen the undo (`u` is not an ancestor of the branch commit);
/// 4. `vt` restores the symbol as the TARGET had it just before the merge that brought `lb`
///    in (same body in that merge commit's `parents[0]`, see
///    [`CommitGraph::first_parent_merge_point`]), or deletes a symbol the target did not have
///    then. Comparing against the pre-merge target, not `lb`'s own first parent, also catches
///    the revert of a multi-commit branch (`A -> B -> C` merged, then reverted back to `A`).
///
/// Every ancestry query is a `seq`-bounded walk. Unloadable history never reports. Also
/// returns the branch version of every reported symbol (a resolution re-creates a symbol the
/// target deleted from it).
fn undone_merges(
    store: &dyn ObjectStore,
    target_head: &CommitId,
    target_snap: &Snapshot,
    parents: &[CommitId],
) -> Result<(Vec<MergeConflict>, BTreeMap<SymbolId, SymbolVersion>), StoreError> {
    let mut graph = CommitGraph::new(store);
    let mut found: BTreeMap<SymbolId, MergeConflict> = BTreeMap::new();
    let mut branch_versions: BTreeMap<SymbolId, SymbolVersion> = BTreeMap::new();
    for branch in parents.iter().filter(|c| *c != target_head) {
        let branch_snap = store.get_snapshot(&store.get_commit(branch)?.snapshot_id)?;
        for (sid, vb) in &branch_snap.symbols {
            let Some(vt) = target_snap.symbols.get(sid) else {
                continue;
            };
            let lb = &vb.body_commit;
            let undoing = if vt.alive {
                &vt.body_commit
            } else {
                &vt.meta_commit
            };
            if found.contains_key(sid)
                || !vb.alive
                || vt.version_hash == vb.version_hash
                || (vt.alive && vt.body_hash == vb.body_hash)
                || lb.is_empty()
                || !graph.strictly_before(lb, undoing)
                || !graph.is_ancestor(lb, target_head)
                || graph.is_ancestor(undoing, branch)
                || graph.on_first_parent_chain(target_head, lb)
            {
                continue;
            }
            let Some(merge_point) = graph.first_parent_merge_point(target_head, lb) else {
                continue;
            };
            let Ok(before) = version_before(store, &merge_point, sid) else {
                continue;
            };
            let restored = match (&before, vt.alive) {
                (Some(prev), true) => prev.alive && prev.body_hash == vt.body_hash,
                (None, true) => false,
                (prev, false) => prev.as_ref().is_none_or(|p| !p.alive),
            };
            if restored {
                found.insert(
                    sid.clone(),
                    MergeConflict::PreviouslyUndoneMerge {
                        symbol_id: sid.clone(),
                        merged_commit: lb.clone(),
                        undoing_commit: undoing.clone(),
                    },
                );
                branch_versions.insert(sid.clone(), vb.clone());
            }
        }
    }
    Ok((found.into_values().collect(), branch_versions))
}

/// The version of `sid` in the first parent of `commit` (`None`: absent there, or `commit` is a
/// root); an error when that history is not loadable.
fn version_before(
    store: &dyn ObjectStore,
    commit: &str,
    sid: &str,
) -> Result<Option<SymbolVersion>, StoreError> {
    let c = store.get_commit(commit)?;
    let Some(parent) = c.parents.first() else {
        return Ok(None);
    };
    let snap_id = store.get_commit(parent)?.snapshot_id;
    store.get_symbol_in_snapshot(&snap_id, sid)
}

/// Re-apply the resolution bodies of previously undone symbols onto `snap` (fail closed):
/// refs / contract / doc are re-extracted, and the adapter re-validates every re-applied
/// symbol and its `impacted` dependents. A symbol the target deleted is re-created from its
/// branch version (`branch_versions`) in its branch container, which must still be live on the
/// target, and must not collide with a live symbol of the same scope key.
fn reapply_undone(
    adapter: &dyn LanguageAdapter,
    snap: &Snapshot,
    reapply: &BTreeMap<SymbolId, MergeResolution>,
    branch_versions: &BTreeMap<SymbolId, SymbolVersion>,
) -> Result<(Snapshot, BTreeSet<SymbolId>), Vec<Diagnostic>> {
    let mut next = snap.clone();
    let mut diags = Vec::new();
    let mut resurrected: Vec<SymbolVersion> = Vec::new();
    for (sid, body) in reapply {
        let diag = |message: String| Diagnostic {
            symbol_id: sid.clone(),
            line: 1,
            message,
            suggestion: None,
        };
        match body {
            MergeResolution::Body(_) => {}
            MergeResolution::Delete => {
                // Accept the undo: delete the symbol (already deleted on the target: no-op).
                if let Some(current) = snap.symbols.get(sid).filter(|sv| sv.alive)
                    && let Some(tomb) =
                        MergeEngine::resolved_version(std::slice::from_ref(current), body)
                {
                    next.symbols.insert(sid.clone(), tomb);
                }
                continue;
            }
            MergeResolution::Container { .. } => {
                diags.push(diag(format!(
                    "`{sid}` is a symbol: a container resolution cannot resolve it"
                )));
                continue;
            }
        }
        let (template, recreated) =
            if let Some(current) = snap.symbols.get(sid).filter(|sv| sv.alive) {
                (current, false)
            } else if let Some(branch) = branch_versions.get(sid) {
                (branch, true)
            } else {
                diags.push(diag(format!(
                    "`{sid}` was deleted on the target and no branch version re-creates it"
                )));
                continue;
            };
        let Some(mut sv) = MergeEngine::resolved_version(std::slice::from_ref(template), body)
        else {
            continue;
        };
        if recreated {
            if !snap.containers.contains_key(&sv.container_id) {
                diags.push(diag(format!(
                    "cannot re-create `{sid}`: its container `{}` was deleted on the target",
                    sv.container_id
                )));
                continue;
            }
            let key = sv.scope_key();
            if let Some(other) = snap
                .symbols
                .values()
                .find(|o| o.alive && o.symbol_id != *sid && o.scope_key() == key)
            {
                diags.push(diag(format!(
                    "cannot re-create `{sid}`: live symbol `{}` already has its scope key",
                    other.symbol_id
                )));
                continue;
            }
        }
        match adapter.analyze_symbol_with_doc(&next, &sv) {
            Ok(analysis) => {
                sv.refs = analysis.refs;
                sv.contract = analysis.contract;
                if let Some(doc) = analysis.doc {
                    sv.doc = doc;
                }
                sv.rehash();
                if recreated {
                    resurrected.push(sv.clone());
                }
                next.symbols.insert(sid.clone(), sv);
            }
            Err(message) => diags.push(diag(format!(
                "adapter could not re-extract refs/contract of the re-applied `{sid}`: {message}"
            ))),
        }
    }
    if !diags.is_empty() {
        return Err(diags);
    }
    let tombstoned: Vec<SymbolVersion> = reapply
        .iter()
        .filter(|(_, r)| matches!(r, MergeResolution::Delete))
        .filter_map(|(sid, _)| next.symbols.get(sid).filter(|sv| !sv.alive).cloned())
        .collect();
    crate::commit::reconcile_members(
        &mut next.containers,
        &snap.symbols,
        resurrected.iter().chain(&tombstoned),
    );
    next.compute_id();
    let mut to_check = BTreeSet::new();
    let reapplied: BTreeSet<SymbolId> = reapply.keys().cloned().collect();
    to_check.extend(adapter.impacted_many(&next, &reapplied));
    for sid in reapply.keys() {
        to_check.insert(sid.clone());
        if next.symbols.get(sid).is_some_and(|sv| !sv.alive) {
            // A deleted symbol must not leave a live caller dangling.
            for (caller, sv) in next.live_symbols() {
                if sv.resolved_deps().contains(sid) {
                    diags.push(Diagnostic {
                        symbol_id: caller.clone(),
                        line: 1,
                        message: format!("`{caller}` has a dangling ref to the deleted `{sid}`"),
                        suggestion: None,
                    });
                }
            }
        }
        if let Some(sv) = next.symbols.get(sid).filter(|sv| sv.alive) {
            for dep in sv.resolved_deps() {
                if !next.symbols.get(&dep).is_some_and(|d| d.alive) {
                    diags.push(Diagnostic {
                        symbol_id: sid.clone(),
                        line: 1,
                        message: format!("re-applied `{sid}` has a dangling ref to `{dep}`"),
                        suggestion: None,
                    });
                }
            }
        }
    }
    if !diags.is_empty() {
        return Err(diags);
    }
    adapter.validate_scoped(&next, &to_check)?;
    Ok((next, to_check))
}

/// Enforce [`sace_model::BranchProtection`] for `branch_action` and optional `expected_head` CAS.
fn check_merge_target(
    store: &dyn ObjectStore,
    target_ref: &str,
    expected_head: Option<&CommitId>,
    branch_action: sace_model::BranchAction,
    policy: &PolicyContext<'_>,
) -> Result<Result<CommitId, Vec<MergeConflict>>, StoreError> {
    if let PolicyContext::Caller { policy, .. } = policy
        && let Err(err) = crate::review_packet::check_branch_protection(
            &policy.branch_protections,
            target_ref,
            branch_action,
        )
    {
        return Ok(Err(vec![MergeConflict::PolicyDenied(Box::new(
            crate::review_packet::protected_ref_policy_violation(&err),
        ))]));
    }
    let target_head = store.get_ref(target_ref)?;
    if let Some(expected) = expected_head
        && target_head != *expected
    {
        return Err(StoreError::CasFailed {
            ref_name: target_ref.to_string(),
            expected: Some(expected.clone()),
            actual: Some(target_head),
        });
    }
    Ok(Ok(target_head))
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal merge commit builder taking pre-validated target, parents, and synthesized state"
)]
fn stamp_and_commit_merge(
    store: &mut dyn ObjectStore,
    target_ref: &str,
    target_commit: &Commit,
    target_snap: &Snapshot,
    parents_vec: Vec<CommitId>,
    agent_id: AgentId,
    resolutions: &BTreeMap<SymbolId, MergeResolution>,
    synthesized: &Synthesized,
    mut snap: Snapshot,
) -> Result<Commit, StoreError> {
    let mut max_seq = target_commit.seq;
    for p in &parents_vec {
        max_seq = max_seq.max(store.get_commit(p)?.seq);
    }
    let next_seq = max_seq + 1;
    let written = snap
        .symbols
        .iter()
        .filter(|(sid, sv)| {
            synthesized.versions.contains(*sid)
                || resolutions.contains_key(*sid)
                || target_snap.symbols.get(*sid) != Some(*sv)
        })
        .map(|(sid, _)| sid.clone())
        .collect();

    let provisional_id = Commit::new(
        parents_vec,
        snap.snapshot_id.clone(),
        agent_id,
        next_seq,
        written,
    );
    for (sid, sv) in &mut snap.symbols {
        if resolutions.contains_key(sid) {
            sv.last_commit.clone_from(&provisional_id.commit_id);
            sv.body_commit.clone_from(&provisional_id.commit_id);
            sv.meta_commit.clone_from(&provisional_id.commit_id);
            sv.sym_ver = next_seq;
            sv.rehash();
        } else if synthesized.versions.contains(sid) {
            sv.last_commit.clone_from(&provisional_id.commit_id);
            if synthesized.bodies.contains(sid) {
                sv.body_commit.clone_from(&provisional_id.commit_id);
            }
            sv.sym_ver = next_seq;
            sv.rehash();
        }
    }
    snap.compute_id();
    crate::store::commit_snapshot_onto(
        store,
        target_ref,
        Some((target_commit, target_snap)),
        snap,
        provisional_id,
    )
}
