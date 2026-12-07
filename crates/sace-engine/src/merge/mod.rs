//! Arbitrary N-Way Causal DAG Branch Merge Engine (SACE v3 §5.4, `proofs/SACE/Merge.lean`).
//!
//! Supports merging ANY number of branches `N >= 2` (3-way, 5-way, 20-way, ...) in one atomic
//! N-parent merge commit with:
//! 1. Per-symbol causal dominance (handles criss-cross DAGs with zero false conflicts)
//! 2. Orthogonal body vs. metadata merge (edit body on branch A + rename/move on branch B)
//! 3. Commutative N-way container merge
//! 4. Cross-branch semantic validation: whole-snapshot core checks (live refs, scope uniqueness
//!    except collisions every parent already had) in linear time, plus `LanguageAdapter`
//!    validation of the merge's scoped check set only
//! 5. Proven order-independence (commutativity), duplicate idempotence, and causal idempotence.
//! 6. Layout vs. content separation (issue #280): `order_rank` is merged on its own (3-way per
//!    symbol, then a 3-way merge of each container's top-level order), never as body content;
//!    a symbol whose provenance forks is merged by VALUE against the merge base(s) (field-group
//!    3-way merge, intra-body `diff3` line merge, delete-vs-unchanged), so only genuinely
//!    overlapping edits are a `SymbolConflict`.
//! 7. Field-wise 3-way container merge: `external_imports` / `dep_order` are `diff3`-merged
//!    (never a blind union of both versions of an edited line), and a remaining container
//!    conflict is resolvable with [`MergeResolution::Container`].

mod engine;
mod landing;
mod three_way;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod valid_base_tests;

use crate::dag::CommitGraph;
use crate::store::ObjectStore;
use sace_model::{
    Commit, CommitId, DepOrderEntry, Diagnostic, PolicyViolation, Snapshot, SymbolId,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MergeConflict {
    /// Two or more causally incomparable edits modified the same symbol incompatibly.
    SymbolConflict {
        symbol_id: SymbolId,
        competing_commits: BTreeSet<CommitId>,
    },
    /// Cross-branch semantic or scope conflict across the merged N branches.
    SemanticConflict(Vec<Diagnostic>),
    /// Re-merging a branch whose change to `symbol_id` was merged into the target earlier
    /// (`merged_commit`, reached through a second parent) and then undone on the target
    /// (`undoing_commit` restored the pre-merge body, or deleted a symbol the branch created).
    /// Causal dominance alone would silently keep the undone state (issue #26).
    PreviouslyUndoneMerge {
        symbol_id: SymbolId,
        merged_commit: CommitId,
        undoing_commit: CommitId,
    },
    /// The merged snapshot would land a change on the target that the caller's
    /// [`PolicyContext`](crate::policy::PolicyContext) denies (issue #212): a clean merge of a branch touching a protected or
    /// out-of-scope path, or a conflict resolution with forbidden content. Never moves the ref.
    PolicyDenied(Box<PolicyViolation>),
}

/// How a target HEAD relates to a commit merged into it (issue #26, first-parent rule).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FastForward {
    /// The commit is already an ancestor of (or equal to) the target HEAD.
    UpToDate,
    /// The target HEAD is on the commit's first-parent chain: moving the target to the commit
    /// keeps every former target HEAD on the target's first-parent history.
    FirstParent,
    /// The commit descends from the target HEAD only through a second parent: fast-forwarding
    /// would rewrite the target's first-parent history, so a merge commit is required.
    NotFirstParent,
    /// Neither descends from the other.
    Diverged,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeOutcome {
    Merged(Snapshot),
    Conflicts(Vec<MergeConflict>),
}

/// A manual resolution passed to `merge_branches(..., resolutions)` (issues #57, #280), keyed by
/// the conflicting symbol id (or, for [`Self::Container`], the conflicting container id).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MergeResolution {
    /// Keep the symbol with this body (refs / contract / doc are re-extracted).
    Body(String),
    /// Resolve the conflict by deleting the symbol (a tombstone). The merged snapshot is still
    /// validated (a live caller left with a dangling ref fails closed) and policy-checked.
    Delete,
    /// Resolve a container metadata conflict: each `Some` list replaces the conflicting field.
    Container {
        external_imports: Option<Vec<String>>,
        dep_order: Option<Vec<DepOrderEntry>>,
    },
}

impl From<String> for MergeResolution {
    fn from(body: String) -> Self {
        Self::Body(body)
    }
}

impl From<&str> for MergeResolution {
    fn from(body: &str) -> Self {
        Self::Body(body.to_string())
    }
}

/// A landed merge and the advisory warnings emitted by its target policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeReport {
    pub commit: Commit,
    pub adapter_advisory_warnings: Vec<sace_model::AdapterAdvisory>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct MergeEngine;

/// Classify merging `commit` into a target whose HEAD is `target_head` ([`FastForward`]).
/// Only [`FastForward::FirstParent`] may move the target without a merge commit.
/// Ancestry is answered by `seq`-bounded walks.
pub fn classify_fast_forward(
    store: &dyn ObjectStore,
    target_head: &str,
    commit: &str,
) -> FastForward {
    let mut graph = CommitGraph::new(store);
    if graph.is_ancestor(commit, target_head) {
        FastForward::UpToDate
    } else if graph.on_first_parent_chain(commit, target_head) {
        FastForward::FirstParent
    } else if graph.is_ancestor(target_head, commit) {
        FastForward::NotFirstParent
    } else {
        FastForward::Diverged
    }
}
