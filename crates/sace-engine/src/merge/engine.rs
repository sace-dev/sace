use super::three_way::{
    ContainerFix, agreed_base_rank, inherited_layout, merge_container_all_bases, merge_rank,
    repair_layout, same_semantics, three_way_all_bases,
};
use super::{MergeConflict, MergeEngine, MergeOutcome, MergeResolution};
use crate::adapter::LanguageAdapter;
use crate::commit::same_container_meta;
use crate::dag::CommitGraph;
use crate::store::{ObjectStore, StoreError};
use sace_model::{
    CommitId, Container, ContainerId, Diagnostic, ScopeKey, Snapshot, SymbolId, SymbolVersion,
};
use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use std::sync::Arc;

/// Symbols the pure merge synthesized (new versions that no parent holds), so that
/// [`MergeEngine::merge_into_ref_with_resolutions`] stamps their provenance with the merge commit.
#[derive(Debug, Default)]
pub(super) struct Synthesized {
    /// Stamped `last_commit` (combined metadata, merged layout, value-merged versions).
    pub(super) versions: BTreeSet<SymbolId>,
    /// Also stamped `body_commit`: bodies written by the merge itself (`diff3` line merges).
    pub(super) bodies: BTreeSet<SymbolId>,
    pub(super) checked_set: BTreeSet<SymbolId>,
    /// A parent the caller knows is valid: the adapter checks the merge against it alone
    /// ([`MergeEngine::merge_onto_valid_base`]).
    pub(super) valid_base: Option<CommitId>,
    /// Skip the adapter check: the caller runs it on `checked_set` itself
    /// ([`MergeEngine::merge_onto_valid_base_deferred`]).
    pub(super) check_later: bool,
}

/// The single element of `set`, or `None` when it has zero or several.
fn sole<'a>(set: &BTreeSet<&'a String>) -> Option<&'a String> {
    if set.len() == 1 {
        set.first().copied()
    } else {
        None
    }
}

/// The record of `sid` when every side holding it holds the same one: it merges to itself,
/// with no copies and no ancestry walk.
fn same_on_every_side<'a>(
    snaps: &'a BTreeMap<CommitId, Arc<Snapshot>>,
    sid: &SymbolId,
) -> Option<&'a SymbolVersion> {
    let mut sides = snaps.values().filter_map(|snap| snap.symbols.get(sid));
    let first = sides.next()?;
    sides.all(|other| other == first).then_some(first)
}

/// Fail closed on a symbol resolution that matched no symbol conflict of this merge (container
/// resolutions are checked against the container conflicts in Step 2).
fn extraneous_resolutions(
    resolutions: &BTreeMap<SymbolId, MergeResolution>,
    used: &BTreeSet<SymbolId>,
) -> Vec<Diagnostic> {
    resolutions
        .iter()
        .filter(|(sid, r)| {
            !used.contains(*sid)
                && !matches!(r, MergeResolution::Container { .. })
        })
        .map(|(sid, _)| Diagnostic {
            symbol_id: sid.clone(),
            line: 1,
            message: format!(
                "manual resolution for `{sid}` matches no symbol conflict of this merge (not conflicting, or unknown); it was not applied"
            ),
            suggestion: Some(
                "resolve only symbols reported as SymbolConflict by this merge".into(),
            ),
        })
        .collect()
}

/// Whether live symbols `a` and `b` already share scope key `key` in EVERY parent of the merge
/// (issue #78), i.e. the collision is inherited from history every branch shares, not
/// introduced by the merge.
///
/// Fails closed: a duplicate that only one branch has (single-branch import, or two branches
/// concurrently adding the same name) is missing from at least one parent, so it is still
/// reported; an empty parent set tolerates nothing. Symmetric in `a`/`b` and in parent order,
/// so the merge stays commutative.
pub(super) fn inherited_scope_collision(
    parents: &BTreeMap<CommitId, Arc<Snapshot>>,
    a: &SymbolId,
    b: &SymbolId,
    key: &ScopeKey,
) -> bool {
    let live_with_key = |snap: &Snapshot, sid: &SymbolId| {
        snap.symbols
            .get(sid)
            .is_some_and(|sv| sv.alive && sv.scope_key() == *key)
    };
    !parents.is_empty()
        && parents
            .values()
            .all(|p| live_with_key(p, a) && live_with_key(p, b))
}

impl MergeEngine {
    /// Strict causal precedence in the DAG (`a != b` and `a ∈ ancestors(b)`), answered by a
    /// `seq`-bounded walk ([`CommitGraph::strictly_before`]).
    fn strictly_before(graph: &mut CommitGraph<'_>, a: &str, b: &str) -> bool {
        graph.strictly_before(a, b)
    }

    /// A dangling reference is inherited only when every parent already has the exact
    /// resolved edge from a live caller to a missing or dead target.
    fn inherited_dangling_ref(
        parents: &BTreeMap<CommitId, Arc<Snapshot>>,
        caller: &SymbolId,
        target: &SymbolId,
    ) -> bool {
        !parents.is_empty()
            && parents.values().all(|p| {
                p.symbols
                    .get(caller)
                    .is_some_and(|sv| sv.alive && sv.resolved_deps().contains(target))
                    && p.symbols.get(target).is_none_or(|sv| !sv.alive)
            })
    }

    /// Whole-snapshot core checks for dangling resolved references and scope collisions.
    /// A violation is inherited if every participating parent already had it.
    pub(super) fn core_diagnostics(
        merged: &Snapshot,
        parents: &BTreeMap<CommitId, Arc<Snapshot>>,
    ) -> Vec<Diagnostic> {
        fn scope(symbol: &SymbolVersion) -> (&str, Option<&str>, &str, &str) {
            (
                &symbol.container_id,
                symbol.parent_id.as_deref(),
                &symbol.namespace,
                &symbol.display_name,
            )
        }

        // Members of different parents (e.g. two `impl` blocks, two classes) never share a
        // scope, even in one container (issue #280): `ScopeKey` carries the `parent_id`. A real
        // duplicate inside one parent, or at the top level, is still a collision.
        let mut by_scope = BTreeMap::new();
        for (sid, sv) in merged.live_symbols() {
            match by_scope.entry(scope(sv)) {
                Entry::Vacant(entry) => {
                    entry.insert((sid, Vec::new()));
                }
                Entry::Occupied(mut entry) => entry.get_mut().1.push(sid),
            }
        }
        let mut diags = Vec::new();
        for (sid, sv) in merged.live_symbols() {
            let missing: BTreeSet<&SymbolId> = sv
                .refs
                .iter()
                .filter(|edge| edge.kind.is_resolved())
                .map(|edge| &edge.to)
                .filter(|dep| merged.symbols.get(*dep).is_none_or(|target| !target.alive))
                .collect();
            for dep in missing {
                if !Self::inherited_dangling_ref(parents, sid, dep) {
                    diags.push(Diagnostic {
                        symbol_id: sid.clone(),
                        line: 1,
                        message: format!("cross-branch dangling ref to `{dep}`"),
                        suggestion: None,
                    });
                }
            }
            let Some((first, others)) = by_scope.get(&scope(sv)) else {
                continue;
            };
            if others.is_empty() {
                continue;
            }
            let key = sv.scope_key();
            for other_id in std::iter::once(*first)
                .chain(others.iter().copied())
                .filter(|o| *o != sid && !inherited_scope_collision(parents, sid, o, &key))
            {
                diags.push(Diagnostic {
                    symbol_id: sid.clone(),
                    line: 1,
                    message: format!("cross-branch scope collision on {key} with `{other_id}`"),
                    suggestion: None,
                });
            }
        }
        diags
    }

    /// The symbols the adapter re-validates on `merged` (never the whole repository).
    ///
    /// This is the commit Phase-1 `scopedCheckSet` (`proofs/SACE/Commit.lean`) of `merged` read
    /// as a write set over EACH parent snapshot `p`, unioned over the parents:
    /// 1. every symbol whose merged version differs from `p` (created, modified or deleted on
    ///    another branch, or combined by the orthogonal body/metadata merge);
    /// 2. every live dependent `impacted` on `merged` by such a symbol whose `face` differs from
    ///    `p` (this includes cross-language contract peers, which `impacted` reports);
    /// 3. every live member of a container whose record (metadata, imports, `order_ver`,
    ///    `members`) differs from `p`: the merge's `order_touched`.
    ///
    /// Soundness: `merged` is exactly `p` plus the writes of item 1, so `phase2_commit_sound`
    /// with `main = checked = p` (its staleness guards hold trivially) proves `merged`
    /// `fullValid` as soon as ONE parent is `fullValid` and that parent's set passes; scope
    /// uniqueness is checked over the whole snapshot by [`Self::core_diagnostics`], except for a
    /// pair every parent already had (issue #78, [`inherited_scope_collision`]). The union is a
    /// superset of every single-parent set, and is independent of parent order (commutativity).
    pub(super) fn scoped_check_set(
        adapter: &dyn LanguageAdapter,
        merged: &Snapshot,
        parents: &[&Snapshot],
    ) -> BTreeSet<SymbolId> {
        let mut to_check: BTreeSet<SymbolId> = BTreeSet::new();
        let mut face_changed: BTreeSet<SymbolId> = BTreeSet::new();
        // Step 1 merged every symbol id of every parent, so `merged.symbols` covers them all.
        for (sid, sv) in &merged.symbols {
            let mut changed = false;
            let mut face = false;
            for p in parents {
                let prev = p.symbols.get(sid);
                if prev.is_none_or(|old| old.version_hash != sv.version_hash) {
                    changed = true;
                    face = face || prev.is_none_or(|old| old.face() != sv.face());
                }
            }
            if changed {
                to_check.insert(sid.clone());
            }
            if face {
                face_changed.insert(sid.clone());
            }
        }
        to_check.extend(adapter.impacted_many(merged, &face_changed));
        for (cid, ctr) in &merged.containers {
            let touched = parents.iter().any(|p| {
                p.containers.get(cid).is_none_or(|old| {
                    old.order_ver != ctr.order_ver
                        || old.members != ctr.members
                        || !same_container_meta(Some(old), Some(ctr))
                })
            });
            if touched {
                to_check.extend(ctr.members.iter().cloned());
            }
        }
        to_check
    }

    /// The manual resolution of a `SymbolConflict` on one symbol (issues #57, #280): a
    /// [`MergeResolution::Body`] on a deterministic metadata template, the alive maximal entry
    /// with the lowest `version_hash` (any maximal entry when all are tombstones), so the result
    /// is independent of commit order; a [`MergeResolution::Delete`] is a tombstone of the same
    /// template.
    ///
    /// `refs` / `contract` / `doc` of a kept body are re-extracted later against the merged
    /// snapshot. The provenance (`last_commit`, `body_commit`, `meta_commit`) is cleared: the
    /// resolution is new in the merge itself, and [`Self::merge_into_ref_with_resolutions`] stamps
    /// all three with the merge commit id. `None` for an empty `maximal` (never a conflict) or a
    /// [`MergeResolution::Container`] (not a symbol resolution).
    pub(super) fn resolved_version(
        maximal: &[SymbolVersion],
        resolution: &MergeResolution,
    ) -> Option<SymbolVersion> {
        let template = maximal
            .iter()
            .filter(|m| m.alive)
            .min_by(|a, b| a.version_hash.cmp(&b.version_hash))
            .or_else(|| {
                maximal
                    .iter()
                    .min_by(|a, b| a.version_hash.cmp(&b.version_hash))
            })?;
        let mut sv = template.clone();
        match resolution {
            MergeResolution::Body(body) => {
                sv.alive = true;
                body.clone_into(&mut sv.body);
            }
            MergeResolution::Delete => sv.alive = false,
            MergeResolution::Container { .. } => return None,
        }
        sv.sym_ver = maximal.iter().map(|m| m.sym_ver).max().unwrap_or(0);
        sv.last_commit.clear();
        sv.body_commit.clear();
        sv.meta_commit.clear();
        sv.rehash();
        Some(sv)
    }

    /// Compute the pure, order-independent N-way merge of ANY non-empty slice of commit IDs.
    ///
    /// Deduplicates and canonicalizes `commit_ids` as a `BTreeSet` first, guaranteeing
    /// exact permutation-invariance and duplicate-idempotence for arbitrary `N`.
    pub fn merge_commits(
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        commit_ids: &[CommitId],
    ) -> Result<MergeOutcome, StoreError> {
        Self::merge_commits_with_resolutions(store, adapter, commit_ids, &BTreeMap::new())
    }

    /// `diags` that checking the same set on the valid `base` does not already report: the same
    /// symbol, line and message, each excusing at most one. What the checker says about upstream
    /// code that builds (generated types or packages this checkout lacks) is not evidence against
    /// the change; anything the change adds still fails the merge.
    pub fn introduced_diagnostics(
        adapter: &dyn LanguageAdapter,
        base: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
        diags: Vec<Diagnostic>,
    ) -> Vec<Diagnostic> {
        // A check that did not run or finish says nothing about the code it never reached: an
        // unchecked target keeps every finding, and an unchecked base excuses none.
        if diags.iter().any(Diagnostic::is_not_run) {
            return diags;
        }
        let in_base = to_check
            .iter()
            .filter(|id| base.symbols.contains_key(*id))
            .cloned()
            .collect();
        let mut had = adapter
            .validate_scoped(base, &in_base)
            .err()
            .unwrap_or_default();
        if had.iter().any(Diagnostic::is_not_run) {
            had.retain(Diagnostic::is_not_run);
            had.retain(|old| !diags.contains(old));
            return diags.into_iter().chain(had).collect();
        }
        diags
            .into_iter()
            .filter(|diag| {
                let same = had.iter().position(|old| {
                    (&old.symbol_id, old.line, &old.message)
                        == (&diag.symbol_id, diag.line, &diag.message)
                });
                same.map(|index| had.swap_remove(index)).is_none()
            })
            .collect()
    }

    /// Re-extract refs, contract and doc of the merged bodies in `ids` against `merged`.
    fn reextract(
        adapter: &dyn LanguageAdapter,
        merged: &mut Snapshot,
        ids: &BTreeSet<&SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        if ids.is_empty() {
            return Ok(());
        }
        let mut diags: Vec<Diagnostic> = Vec::new();
        let mut analysed: Vec<SymbolVersion> = Vec::new();
        for sid in ids {
            let Some(sv) = merged.symbols.get(*sid).filter(|sv| sv.alive) else {
                continue;
            };
            match adapter.analyze_symbol_with_doc(merged, sv) {
                Ok(analysis) => {
                    let mut next = sv.clone();
                    next.refs = analysis.refs;
                    next.contract = analysis.contract;
                    if let Some(doc) = analysis.doc {
                        next.doc = doc;
                    }
                    next.rehash();
                    analysed.push(next);
                }
                Err(message) => diags.push(Diagnostic {
                    symbol_id: (*sid).clone(),
                    line: 1,
                    message: format!(
                        "adapter could not re-extract refs/contract of the merged `{sid}`: {message}"
                    ),
                    suggestion: None,
                }),
            }
        }
        if !diags.is_empty() {
            return Err(diags);
        }
        for next in analysed {
            merged.symbols.insert(next.symbol_id.clone(), next);
        }
        merged.compute_id();
        Ok(())
    }

    /// The adapter's verdict on `merged`; onto a `valid_base`, only what it adds to the base's.
    fn validate_merged(
        adapter: &dyn LanguageAdapter,
        merged: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
        valid_base: Option<&Snapshot>,
    ) -> Result<(), Vec<Diagnostic>> {
        let Err(mut diags) = adapter.validate_scoped(merged, to_check) else {
            return Ok(());
        };
        if let Some(base) = valid_base {
            diags = Self::introduced_diagnostics(adapter, base, to_check, diags);
        }
        if diags.is_empty() { Ok(()) } else { Err(diags) }
    }

    /// [`Self::merge_commits`] of `head` onto `base`, a commit the caller knows is valid (e.g.
    /// the upstream branch a PR export targets). Same merged snapshot and same core checks, but
    /// the adapter checks the Phase-1 set of the merge against `base` ONLY: what `head` brings,
    /// never everything `base` gained since the two diverged. That is the one-parent case of
    /// [`Self::scoped_check_set`]'s soundness argument (`proofs/SACE/PrDryRun.lean`).
    pub fn merge_onto_valid_base(
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        base: &CommitId,
        head: &CommitId,
    ) -> Result<MergeOutcome, StoreError> {
        Self::merge_with_synthesized(
            store,
            adapter,
            &[base.clone(), head.clone()],
            &BTreeMap::new(),
            &mut Synthesized {
                valid_base: Some(base.clone()),
                ..Synthesized::default()
            },
        )
    }

    /// [`Self::merge_onto_valid_base`] with the adapter check left to the caller, so one that
    /// validates the merged snapshot anyway checks it once. Also returns the set the caller MUST
    /// check on that snapshot, excusing only what `base` reports
    /// ([`Self::introduced_diagnostics`]). The core checks still run here.
    pub fn merge_onto_valid_base_deferred(
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        base: &CommitId,
        head: &CommitId,
    ) -> Result<(MergeOutcome, BTreeSet<SymbolId>), StoreError> {
        let mut synthesized = Synthesized {
            valid_base: Some(base.clone()),
            check_later: true,
            ..Synthesized::default()
        };
        let outcome = Self::merge_with_synthesized(
            store,
            adapter,
            &[base.clone(), head.clone()],
            &BTreeMap::new(),
            &mut synthesized,
        )?;
        Ok((outcome, synthesized.checked_set))
    }

    /// [`Self::merge_commits`] with manual conflict resolutions (issues #57, #280):
    /// `resolutions` maps a conflicting symbol id to its [`MergeResolution::Body`] or
    /// [`MergeResolution::Delete`], and a conflicting container id to its
    /// [`MergeResolution::Container`].
    ///
    /// Fail closed:
    /// - a symbol that would conflict and has a resolution takes it on a deterministic metadata
    ///   template (lowest `version_hash` among the alive competing entries); a kept body has
    ///   `refs` / `contract` / `doc` re-extracted by the adapter against the merged snapshot (an
    ///   analysis error is a `SemanticConflict`); a deletion leaves a tombstone, so a live caller
    ///   of it is a dangling ref (`SemanticConflict`). Conflicts without a resolution are still
    ///   reported;
    /// - a resolution for a symbol or container that does NOT conflict in this merge (or does
    ///   not exist), or of the wrong kind, is never applied: it is reported as a
    ///   `SemanticConflict` naming it;
    /// - every resolved symbol, plus its `impacted` dependents, is in the adapter's scoped check
    ///   set, and the whole-snapshot core checks cover it, so a resolution that breaks the merged
    ///   program is a `SemanticConflict`.
    ///
    /// Order-independent in `commit_ids` like [`Self::merge_commits`]. A resolved symbol of the
    /// returned snapshot has empty provenance; [`Self::merge_into_ref_with_resolutions`] stamps it.
    pub fn merge_commits_with_resolutions(
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        commit_ids: &[CommitId],
        resolutions: &BTreeMap<SymbolId, MergeResolution>,
    ) -> Result<MergeOutcome, StoreError> {
        Self::merge_with_synthesized(
            store,
            adapter,
            commit_ids,
            resolutions,
            &mut Synthesized::default(),
        )
    }

    /// Snapshots of EACH merge base of `commits` (their maximal common ancestors, found by the
    /// `seq`-bounded [`CommitGraph::merge_bases`] walk), in commit-id order. `None` when there is
    /// no common ancestor or a base snapshot is no longer loadable (the caller then falls back to
    /// base-free rules). Several bases (criss-cross) must agree (`AllBasesAgree`), never an
    /// arbitrary tie-break.
    fn merge_base_snapshots(
        store: &dyn ObjectStore,
        graph: &mut CommitGraph<'_>,
        commits: &BTreeSet<CommitId>,
    ) -> Option<Vec<Arc<Snapshot>>> {
        let lcas = graph.merge_bases(commits)?;
        if lcas.is_empty() {
            return None;
        }
        let mut out = Vec::with_capacity(lcas.len());
        for lca in &lcas {
            let snap_id = store.get_commit(lca).ok()?.snapshot_id;
            out.push(store.get_snapshot_shared(&snap_id).ok()?);
        }
        Some(out)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "the merge's steps share their per-symbol / per-container state; splitting them would only move that state into parameters"
    )]
    pub(super) fn merge_with_synthesized(
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        commit_ids: &[CommitId],
        resolutions: &BTreeMap<SymbolId, MergeResolution>,
        synthesized: &mut Synthesized,
    ) -> Result<MergeOutcome, StoreError> {
        let unique_cids: BTreeSet<CommitId> = commit_ids.iter().cloned().collect();
        if unique_cids.is_empty() {
            return Err(StoreError::Backend(
                "merge_commits requires at least 1 commit".into(),
            ));
        }

        // Compare branch ancestry before symbol provenance. Git can restore a symbol's
        // provenance from outside its snapshot's ancestry. Every ancestry query is a
        // `seq`-bounded walk of the commit DAG (issue #26), never a full-history scan.
        for cid in &unique_cids {
            store.get_commit(cid)?;
        }
        let mut graph = CommitGraph::new(store);
        let maximal_cids: BTreeSet<CommitId> = unique_cids
            .iter()
            .filter(|cid| {
                !unique_cids
                    .iter()
                    .any(|other| Self::strictly_before(&mut graph, cid, other))
            })
            .cloned()
            .collect();
        if maximal_cids.len() == 1
            && resolutions.is_empty()
            && let Some(cid) = maximal_cids.first()
        {
            let commit = store.get_commit(cid)?;
            let snapshot = store.get_snapshot(&commit.snapshot_id)?;
            return Ok(MergeOutcome::Merged(snapshot));
        }

        // Load ancestors before their descendants so a delta store can hydrate each parent
        // from the cached base instead of decoding its full ancestry again.
        let bases = Self::merge_base_snapshots(store, &mut graph, &maximal_cids);
        let mut snaps: BTreeMap<CommitId, Arc<Snapshot>> = BTreeMap::new();
        let mut all_syms: BTreeSet<SymbolId> = BTreeSet::new();
        let mut all_ctrs: BTreeSet<ContainerId> = BTreeSet::new();
        for cid in &maximal_cids {
            let commit = store.get_commit(cid)?;
            let snap = store.get_snapshot_shared(&commit.snapshot_id)?;
            all_syms.extend(snap.symbols.keys().cloned());
            all_ctrs.extend(snap.containers.keys().cloned());
            snaps.insert(cid.clone(), snap);
        }

        let mut conflicts = Vec::new();
        let mut merged_syms: BTreeMap<SymbolId, SymbolVersion> = BTreeMap::new();
        let mut used_resolutions: BTreeSet<SymbolId> = BTreeSet::new();
        let mut reanalyze: BTreeSet<SymbolId> = BTreeSet::new();

        // Step 1: Per-symbol causal dominance + orthogonal body/metadata merge
        for sid in &all_syms {
            if let Some(record) = same_on_every_side(&snaps, sid) {
                merged_syms.insert(sid.clone(), record.clone());
                continue;
            }
            let mut present: Vec<SymbolVersion> = Vec::new();
            for snap in snaps.values() {
                if let Some(sv) = snap.symbols.get(sid) {
                    present.push(sv.clone());
                }
            }
            if present.is_empty() {
                continue;
            }

            // Filter to causally maximal entries by `last_commit` (deduplicated by `version_hash`).
            let mut maximal: Vec<SymbolVersion> = Vec::new();
            for cand in &present {
                let dominated = present.iter().any(|other| {
                    Self::strictly_before(&mut graph, &cand.last_commit, &other.last_commit)
                });
                if !dominated && !maximal.iter().any(|m| m.version_hash == cand.version_hash) {
                    maximal.push(cand.clone());
                }
            }

            if maximal.len() == 1
                && let Some(only) = maximal.pop()
            {
                merged_syms.insert(sid.clone(), only);
                continue;
            }

            // Layout is merged on its own (issue #280): the 3-way merge of `order_rank` against
            // the base(s), never a content conflict.
            let base_versions: Option<Vec<Option<&SymbolVersion>>> = bases
                .as_ref()
                .map(|bs| bs.iter().map(|b| b.symbols.get(sid)).collect());
            let rank = merge_rank(
                agreed_base_rank(base_versions.as_deref()),
                maximal.iter().map(|m| m.order_rank),
            );
            let sym_ver = maximal.iter().map(|m| m.sym_ver).max().unwrap_or(0);

            // Layout-only divergence: every maximal entry has the same semantic content (they
            // differ in `order_rank` / provenance only). Never a conflict.
            if let Some(first) = maximal.first()
                && maximal.iter().all(|m| same_semantics(m, first))
                && let Some(template) = maximal.iter().min_by(|a, b| {
                    (&a.body_commit, &a.meta_commit, &a.last_commit).cmp(&(
                        &b.body_commit,
                        &b.meta_commit,
                        &b.last_commit,
                    ))
                })
            {
                let mut merged = template.clone();
                merged.order_rank = rank;
                merged.sym_ver = sym_ver;
                merged.rehash();
                synthesized.versions.insert(sid.clone());
                merged_syms.insert(sid.clone(), merged);
                continue;
            }

            // Attempt orthogonal body vs. metadata merge (all maximal entries alive,
            // exactly 1 maximal body lineage AND exactly 1 maximal metadata lineage).
            let all_alive = maximal.iter().all(|m| m.alive);
            let max_body_commits: BTreeSet<&String> = maximal
                .iter()
                .map(|m| &m.body_commit)
                .filter(|bv| {
                    !maximal
                        .iter()
                        .any(|o| Self::strictly_before(&mut graph, bv, &o.body_commit))
                })
                .collect();
            let max_meta_commits: BTreeSet<&String> = maximal
                .iter()
                .map(|m| &m.meta_commit)
                .filter(|mv| {
                    !maximal
                        .iter()
                        .any(|o| Self::strictly_before(&mut graph, mv, &o.meta_commit))
                })
                .collect();

            // Exactly one maximal lineage each; the winners are always found in `maximal` (the
            // sets were built from it), and a miss would fall through to the conflict branch.
            if all_alive
                && let (Some(body_lineage), Some(meta_lineage)) =
                    (sole(&max_body_commits), sole(&max_meta_commits))
                && let Some(bw) = maximal.iter().find(|m| &m.body_commit == body_lineage)
                && let Some(mw) = maximal.iter().find(|m| &m.meta_commit == meta_lineage)
            {
                let mut combined = bw.clone();
                combined.display_name.clone_from(&mw.display_name);
                combined.namespace.clone_from(&mw.namespace);
                combined.container_id.clone_from(&mw.container_id);
                combined.parent_id.clone_from(&mw.parent_id);
                combined.visibility.clone_from(&mw.visibility);
                combined.doc.clone_from(&mw.doc);
                combined.meta_commit.clone_from(&mw.meta_commit);
                combined.order_rank = rank;
                combined.sym_ver = sym_ver;
                combined.rehash();
                synthesized.versions.insert(sid.clone());
                merged_syms.insert(sid.clone(), combined);
            } else if let Some(value) = base_versions
                .as_deref()
                .and_then(|bv| three_way_all_bases(bv, &maximal, rank))
            {
                // Provenance forked (e.g. legacy rank-stamped body lineages, or both sides
                // edited): merge by VALUE against the merge base(s).
                if value.fresh_body {
                    synthesized.bodies.insert(sid.clone());
                }
                if value.reanalyze {
                    reanalyze.insert(sid.clone());
                }
                synthesized.versions.insert(sid.clone());
                merged_syms.insert(sid.clone(), value.sv);
            } else if let Some(resolved) = resolutions
                .get(sid)
                .and_then(|resolution| Self::resolved_version(&maximal, resolution))
            {
                merged_syms.insert(sid.clone(), resolved);
                used_resolutions.insert(sid.clone());
            } else {
                let competing_commits: BTreeSet<CommitId> =
                    maximal.iter().map(|m| m.last_commit.clone()).collect();
                conflicts.push(MergeConflict::SymbolConflict {
                    symbol_id: sid.clone(),
                    competing_commits,
                });
            }
        }

        let extraneous = extraneous_resolutions(resolutions, &used_resolutions);
        if !extraneous.is_empty() {
            conflicts.push(MergeConflict::SemanticConflict(extraneous));
        }
        if !conflicts.is_empty() {
            return Ok(MergeOutcome::Conflicts(conflicts));
        }

        // Layout (issue #280): with one merge base, each container's top-level order is the
        // 3-way merge of the branch orders against the base order, and a merged rank that would
        // project out of that order is bumped by `+ 1` steps (grow-only, like a placed insert).
        if let Some([base]) = bases.as_deref() {
            repair_layout(&mut merged_syms, base, &snaps, &mut synthesized.versions);
        }

        // Step 2: Commutative N-way container reconstruction against the merge bases (the
        // maximal common ancestors): a container absent on a branch but present at the base was
        // DELETED there (never resurrected), one absent at the base was CREATED; concurrent
        // edits are merged field by field (`external_imports` / `dep_order` by `diff3`); a
        // divergent edit of the same field, delete-vs-modify, or live symbol left in a deleted
        // container is a semantic conflict. With several bases (criss-cross) every base must
        // yield the same container (`AllBasesAgree`).
        // Live members (symbol-id order) and tombstone presence per container, grouped in one
        // pass so the per-container work below is linear in the symbol count, not `O(C * N)`.
        let mut ctr_live: BTreeMap<&ContainerId, Vec<(&SymbolId, u64)>> = BTreeMap::new();
        let mut ctr_has_dead: BTreeSet<&ContainerId> = BTreeSet::new();
        for (sid, sv) in &merged_syms {
            if sv.alive {
                ctr_live
                    .entry(&sv.container_id)
                    .or_default()
                    .push((sid, sv.order_rank));
            } else {
                ctr_has_dead.insert(&sv.container_id);
            }
        }
        let no_live: Vec<(&SymbolId, u64)> = Vec::new();
        let valid_base = synthesized
            .valid_base
            .as_ref()
            .and_then(|c| snaps.get(c))
            .map(Arc::as_ref);
        let mut ctr_diags: Vec<Diagnostic> = Vec::new();
        let mut merged_ctrs: BTreeMap<ContainerId, Container> = BTreeMap::new();
        let mut used_ctr_resolutions: BTreeSet<&ContainerId> = BTreeSet::new();
        for ctr_id in &all_ctrs {
            let versions: Vec<Option<&Container>> = snaps
                .values()
                .map(|snap| snap.containers.get(ctr_id))
                .collect();
            let present: Vec<&Container> = versions.iter().flatten().copied().collect();
            let live = ctr_live.get(ctr_id).unwrap_or(&no_live);
            let order_ver = present.iter().map(|c| c.order_ver).max().unwrap_or(0);
            let chosen: Option<Container> = if let Some(bases) = &bases {
                let fix = match resolutions.get(ctr_id) {
                    Some(MergeResolution::Container {
                        external_imports,
                        dep_order,
                    }) => Some(ContainerFix {
                        external_imports: external_imports.as_deref(),
                        dep_order: dep_order.as_deref(),
                    }),
                    _ => None,
                };
                match merge_container_all_bases(ctr_id, bases, &versions, fix.as_ref()) {
                    Ok((c, used)) => {
                        if used {
                            used_ctr_resolutions.insert(ctr_id);
                        }
                        c
                    }
                    Err(diag) => {
                        // A container conflict is reported once; its members are NOT orphans.
                        ctr_diags.push(diag);
                        continue;
                    }
                }
            } else {
                // No loadable merge base (e.g. reclaimed by GC): deterministic highest
                // `(order_ver, hash)`, except that a container absent on some branch whose every
                // merged symbol is a tombstone was deleted there and stays deleted.
                let best = present
                    .iter()
                    .max_by(|a, b| {
                        (a.order_ver, &a.container_hash).cmp(&(b.order_ver, &b.container_hash))
                    })
                    .map(|c| (*c).clone());
                let absent_somewhere = versions.iter().any(Option::is_none);
                if absent_somewhere && live.is_empty() && ctr_has_dead.contains(ctr_id) {
                    None
                } else {
                    best
                }
            };
            match chosen {
                Some(mut ctr) => {
                    // Deterministic commutative member ordering: (order_rank, symbol_id)
                    let mut members: Vec<(u64, SymbolId)> = live
                        .iter()
                        .map(|(sid, rank)| (*rank, (*sid).clone()))
                        .collect();
                    members.sort();
                    ctr.members = members.into_iter().map(|(_, sid)| sid).collect();
                    ctr.order_ver = ctr.order_ver.max(order_ver);
                    let layout = match valid_base {
                        Some(base) => inherited_layout(std::iter::once(base), &ctr, live),
                        None => inherited_layout(snaps.values().map(Arc::as_ref), &ctr, live),
                    };
                    if let Some(layout) = layout {
                        ctr.members.clone_from(layout);
                    }
                    ctr.rehash();
                    merged_ctrs.insert(ctr_id.clone(), ctr);
                }
                None => {
                    for (sid, _) in live {
                        ctr_diags.push(Diagnostic {
                            symbol_id: (*sid).clone(),
                            line: 1,
                            message: format!(
                                "cross-branch: live symbol in container `{ctr_id}`, which another branch deleted"
                            ),
                            suggestion: Some(
                                "move or delete the symbol, or keep the container".into(),
                            ),
                        });
                    }
                }
            }
        }
        for (cid, r) in resolutions {
            if matches!(r, MergeResolution::Container { .. }) && !used_ctr_resolutions.contains(cid)
            {
                ctr_diags.push(Diagnostic {
                    symbol_id: cid.clone(),
                    line: 1,
                    message: format!(
                        "container resolution for `{cid}` matches no container conflict of this merge (not conflicting, or unknown); it was not applied"
                    ),
                    suggestion: Some(
                        "resolve only containers reported with a container conflict by this merge"
                            .into(),
                    ),
                });
            }
        }
        let mut owners: BTreeMap<&str, &ContainerId> = BTreeMap::new();
        for (cid, c) in &merged_ctrs {
            if let Some(other) = owners.insert(c.path_meta.as_str(), cid) {
                ctr_diags.push(Diagnostic {
                    symbol_id: cid.clone(),
                    line: 1,
                    message: format!(
                        "cross-branch: containers `{other}` and `{cid}` both claim path `{}`",
                        c.path_meta
                    ),
                    suggestion: None,
                });
            }
        }
        if !ctr_diags.is_empty() {
            return Ok(MergeOutcome::Conflicts(vec![
                MergeConflict::SemanticConflict(ctr_diags),
            ]));
        }

        let mut merged_snap = Snapshot::from_maps(merged_syms, merged_ctrs);

        // Re-extract refs + contract (+ doc) of every manually resolved body and every
        // value-merged body (`diff3`, or diverged analysis) against the merged snapshot (fail
        // closed), exactly as a staged body edit is re-extracted on commit. A deletion keeps
        // its tombstone as is.
        let to_analyse: BTreeSet<&SymbolId> = used_resolutions.iter().chain(&reanalyze).collect();
        if let Err(diags) = Self::reextract(adapter, &mut merged_snap, &to_analyse) {
            return Ok(MergeOutcome::Conflicts(vec![
                MergeConflict::SemanticConflict(diags),
            ]));
        }

        // Step 3: cross-branch semantic validation. The core checks (live refs + scope
        // uniqueness) still cover the WHOLE merged snapshot, in linear time, but tolerate a
        // scope collision every parent already had; the adapter checks only the merge's scoped
        // check set.
        let diags = Self::core_diagnostics(&merged_snap, &snaps);
        if !diags.is_empty() {
            return Ok(MergeOutcome::Conflicts(vec![
                MergeConflict::SemanticConflict(diags),
            ]));
        }
        let parents: Vec<&Snapshot> = match valid_base {
            Some(base) => vec![base],
            None => snaps.values().map(Arc::as_ref).collect(),
        };
        let mut to_check = Self::scoped_check_set(adapter, &merged_snap, &parents);
        // A resolved or line-merged body is new in the merge: always check it and every
        // dependent of its face.
        let analysed: BTreeSet<SymbolId> = to_analyse.into_iter().cloned().collect();
        to_check.extend(adapter.impacted_many(&merged_snap, &analysed));
        to_check.extend(analysed);
        if !synthesized.check_later
            && let Err(adapter_diags) =
                Self::validate_merged(adapter, &merged_snap, &to_check, valid_base)
        {
            return Ok(MergeOutcome::Conflicts(vec![
                MergeConflict::SemanticConflict(adapter_diags),
            ]));
        }

        synthesized.checked_set = to_check;
        Ok(MergeOutcome::Merged(merged_snap))
    }
}
