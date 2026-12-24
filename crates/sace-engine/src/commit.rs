//! Optimistic two-phase commit engine + interactive `rebase_tx` (SACE v3 §5.1–§5.3).
//!
//! Directly implements EVERY guard proven in `proofs/SACE/Commit.lean`:
//! - Phase 1 (outside lock): scoped validation of `writes ∪ derived_writes ∪ impacted ∪ order_touched`
//! - Phase 2 (atomic critical section):
//!   1. Write conflict check (`HEAD[s].sym_ver == tx.base[s].sym_ver`)
//!   2. Scope/namespace collision check (`(container_id, parent_id, namespace, display_name)`)
//!   3. Container order-sensitivity staleness check (for `order_touched` + checked symbols' containers)
//!   4. Outgoing dependency face & `order_rank` staleness check for BOTH written symbols AND
//!      Phase-1-checked impacted dependents (Lean 4 multi-dependency interaction guard!)
//!   5. Incoming dependent version staleness check at `HEAD` (covers edited & newly created dependents)
//!   6. Bounded Phase 1 re-check retries on staleness; exact rejection otherwise
//! - Interactive `rebase_tx`: two-step pin-new-before-unpin-old rebase advancing `tx.base` to `HEAD`.

pub use baseline::PREEXISTING_BASE_DIAGNOSTIC_CODE;
pub use delta::{OwnedDeltaStep, build_authored_delta_step, build_delta_step};
use thiserror::Error;

mod analysis;
mod baseline;
mod delta;

mod layout_imports;

mod overlay;
mod placement;
mod rebase;
mod staging;
mod staging_batch;
mod two_phase;
mod tx_overlay;

pub use analysis::reanalyze_tx;
pub use delta::{
    CheckedDeltaTx, DeltaCheckSlice, Phase2DeltaOutcome, check_projected_files,
    load_check_slice_delta, load_reanalysis_slice_delta, phase1_check_delta,
    phase1_check_delta_on_slice, phase2_cas_delta, phase2_cas_delta_with_advisories,
    phase2_cas_delta_with_policy, reanalyze_tx_delta,
};
pub(crate) use layout_imports::{
    is_sal_layout_line, single_sal_layout, validate_sal_layout_imports,
};
pub use overlay::{
    apply_overlay, apply_overlay_full, merge_imports, reconcile_members, same_container_meta,
    validate_container_path,
};
pub use placement::{SymbolPlacement, placement_ranks};
pub(crate) use rebase::same_record_but_rank;
pub use two_phase::phase2_cas;

use crate::adapter::LanguageAdapter;
use crate::graph_audit::UnresolvedRatchet;
use crate::store::{ObjectStore, StoreError};
use sace_model::{
    AdapterAdvisory, AgentId, Commit, CommitId, Container, ContainerId, Contract, Diagnostic,
    ProjectedContainer, RefName, ScopeKey, Snapshot, SymbolId, SymbolVersion,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub type TxId = u64;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum CommitError {
    #[error("{0}")]
    PolicyDenied(Box<sace_model::PolicyViolation>),
    #[error("repository policy unavailable: {0}")]
    PolicyUnavailable(String),
    #[error("transaction not found: {0}")]
    TxNotFound(TxId),
    #[error("storage error: {0}")]
    Store(#[from] StoreError),
    #[error("validation failed ({} diagnostics)", .0.len())]
    ValidationFailed(Vec<Diagnostic>),
    #[error("write conflict on symbols: {0:?}")]
    WriteConflict(Vec<SymbolId>),
    /// `key` is boxed: with `parent_id` (issue #278) an inline `ScopeKey` would make every
    /// `Result<_, CommitError>` in the workspace large.
    #[error("scope collision on {key} with live symbol {existing}")]
    ScopeCollision {
        key: Box<ScopeKey>,
        existing: SymbolId,
    },
    #[error("retries exhausted ({retries}) due to concurrent commits")]
    RetriesExhausted { retries: u32 },
    #[error("transaction {tx_id} exceeded max staged write limit ({limit})")]
    StageLimitExceeded { tx_id: TxId, limit: usize },
    #[error("adapter could not re-extract refs/contract of `{symbol_id}`: {message}")]
    AnalysisFailed {
        symbol_id: SymbolId,
        message: String,
    },
    /// A staged symbol or container operation targets a container that does not exist (or is
    /// already deleted) at `tx.base + staged`.
    #[error("container not found: {0}")]
    ContainerNotFound(ContainerId),
    /// Concurrent create / edit / delete of the same container, or a duplicate `path_meta`.
    #[error("container conflict on: {0:?}")]
    ContainerConflict(Vec<ContainerId>),
    /// `delete_container` without `cascade_symbols` on a container that still has live symbols.
    #[error("container `{container_id}` still has {} live symbols", live_symbols.len())]
    ContainerNotEmpty {
        container_id: ContainerId,
        live_symbols: Vec<SymbolId>,
    },
    /// Rejected container path (empty, absolute, `..` traversal, or NUL byte).
    #[error("invalid container path: {0}")]
    InvalidPath(String),
    /// `create_symbol` with a `symbol_id` that already exists at `tx.base + staged`.
    #[error("symbol already exists: {0}")]
    SymbolExists(SymbolId),
    /// `create_symbol` placement error: both `before_symbol_id` and `after_symbol_id` set, or
    /// the anchor is not a live member of the target container at `tx.base + staged`.
    #[error("invalid placement: {0}")]
    InvalidPlacement(String),
    /// `commit` of a transaction with no staged writes, container ops or order changes
    /// (`HEAD` is left unchanged and the transaction stays open).
    #[error(
        "transaction {0} has no staged changes: nothing to commit (stage a write or abort the transaction)"
    )]
    EmptyTransaction(TxId),
    /// [`CommitEngine::delete_ref`] of the protected default ref ([`PROTECTED_REF`]).
    #[error("refusing to delete protected ref `{0}`")]
    ProtectedRef(RefName),
    /// [`CommitEngine::delete_ref`] of a ref that open transactions still target.
    #[error(
        "ref `{ref_name}` has open transaction(s) {tx_ids:?} (conflict): commit or abort them before deleting it"
    )]
    RefInUse {
        ref_name: RefName,
        tx_ids: Vec<TxId>,
    },
}

/// The protected default ref: [`CommitEngine::delete_ref`] never removes it (`mainExists`,
/// `models/gc.qnt` / `proofs/SACE/GC.lean`).
pub const PROTECTED_REF: &str = "main";

/// Report returned by interactive `rebase_tx` (§4.2, §5.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RebaseReport {
    pub tx_id: TxId,
    pub new_base_commit: CommitId,
    pub new_base_snapshot: String,
    /// Always empty on success since issue #63: a symbol this tx wrote that was concurrently
    /// modified on `HEAD` fails `rebase_tx` closed with `CommitError::WriteConflict` (the tx is
    /// left untouched), and rank-only re-ranks carry `HEAD`'s record forward instead. Kept for
    /// wire compatibility.
    pub conflicting_symbols: Vec<SymbolId>,
    /// Advisory diagnostics for all staged writes checked against the new base snapshot.
    pub advisory_diagnostics: Vec<Diagnostic>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub adapter_advisory_warnings: Vec<AdapterAdvisory>,
    /// Containers this tx creates / edits / deletes whose metadata (or existence) changed on
    /// `HEAD` in a way the rebase could NOT reconcile (kept staged; `commit` rejects them with
    /// `ContainerConflict` until the agent re-stages or aborts).
    #[serde(default)]
    pub conflicting_containers: Vec<ContainerId>,
    /// Containers whose concurrent `external_imports` edit on `HEAD` was 3-way merged with this
    /// tx's staged imports edit (both agents' additions and removals survive).
    #[serde(default)]
    pub merged_containers: Vec<ContainerId>,
}

/// An explicit whole-file write and the staged projection it was parsed into.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StagedSourceWrite {
    pub container_id: ContainerId,
    pub base_commit: CommitId,
    pub content: String,
    pub projection_hash: String,
    /// That projection. Later edits of the same transaction are spliced into `content` along it.
    /// `None` in a transaction persisted before it was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub projection: Option<ProjectedContainer>,
}

impl StagedSourceWrite {
    /// Whether the projection is `content`, so that no byte is lost when only it is kept.
    #[must_use]
    pub fn is_projection(&self) -> bool {
        sace_model::sha256_hex(self.content.as_bytes()) == self.projection_hash
    }
}

/// Handle-only open transaction (`proofs/SACE/Memory.lean` `ram_strictly_bounded`):
/// Stores ONLY `base_snapshot_id` (hash) + staged `writes` (O(k) RAM — NEVER clones the
/// full repository `Snapshot` per open transaction!).
///
/// Serializable so a host can persist every acknowledged staged state and re-open the tx after a
/// crash ([`CommitEngine::hydrate_tx`]; Model 20 `invAckedStageDurable`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TxHandle {
    pub tx_id: TxId,
    pub agent_id: AgentId,
    pub target_ref: RefName,
    pub base_commit: CommitId,
    pub base_snapshot_id: String,
    pub writes: BTreeMap<SymbolId, SymbolVersion>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub staged_source_writes: BTreeMap<String, StagedSourceWrite>,
    pub order_touched: BTreeSet<ContainerId>,
    /// Explicit `contract_surface` overrides, re-applied whenever a staged write is re-analysed.
    pub contract_overrides: BTreeMap<SymbolId, Contract>,
    /// New or updated containers (`create_container`, `update_container_imports`). Only their
    /// non-member metadata is authoritative: `members` are always reconciled against the
    /// snapshot the tx is applied to, so a sibling created concurrently on `HEAD` is never lost.
    pub container_writes: BTreeMap<ContainerId, Container>,
    /// Tombstoned container deletions (`delete_container`).
    pub deleted_containers: BTreeSet<ContainerId>,
    /// For every container in `container_writes ∪ deleted_containers`: the container record each
    /// op was staged against (`None` = did not exist, i.e. a create). Phase 2 rejects the tx with
    /// `ContainerConflict` when `HEAD`'s non-member metadata differs from it; `rebase_tx` only
    /// advances it for changes it reconciled (so an unmerged concurrent change is never lost).
    pub container_bases: BTreeMap<ContainerId, Option<Container>>,
    /// Unresolved-edge ratchet this tx commits under (stamped by `begin_tx` from the engine's
    /// [`CommitEngine::unresolved_ratchet`], so every commit path, pooled or not, enforces it).
    pub unresolved_ratchet: UnresolvedRatchet,
}

impl TxHandle {
    /// Borrowed view of this tx's container operations.
    pub fn container_ops(&self) -> ContainerOps<'_> {
        ContainerOps {
            writes: &self.container_writes,
            deleted: &self.deleted_containers,
        }
    }

    /// Total staged graph changes and exact source writes.
    pub fn staged_len(&self) -> usize {
        self.writes.len()
            + self.container_writes.len()
            + self.deleted_containers.len()
            + self.staged_source_writes.len()
    }
}

/// Borrowed container operations of a transaction (see [`apply_overlay_full`]).
#[derive(Debug, Clone, Copy)]
pub struct ContainerOps<'a> {
    pub writes: &'a BTreeMap<ContainerId, Container>,
    pub deleted: &'a BTreeSet<ContainerId>,
}

impl ContainerOps<'_> {
    /// No container operations (what plain [`apply_overlay`] applies).
    pub fn none() -> ContainerOps<'static> {
        static EMPTY_W: BTreeMap<ContainerId, Container> = BTreeMap::new();
        static EMPTY_D: BTreeSet<ContainerId> = BTreeSet::new();
        ContainerOps {
            writes: &EMPTY_W,
            deleted: &EMPTY_D,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.writes.is_empty() && self.deleted.is_empty()
    }

    /// Every container id this tx creates, edits or deletes.
    pub fn touched(&self) -> BTreeSet<ContainerId> {
        self.writes
            .keys()
            .chain(self.deleted.iter())
            .cloned()
            .collect()
    }
}

/// Result of Phase 1 scoped validation against a specific `check_snapshot`.
#[derive(Debug, Clone)]
pub struct CheckedTx {
    pub check_snapshot: Snapshot,
    pub derived_writes: BTreeMap<SymbolId, SymbolVersion>,
    pub checked_set: BTreeSet<SymbolId>,
    pub overlay: Snapshot,
    /// Pre-existing base diagnostics in untouched reverse-dependent containers that were
    /// subtracted from blocking validation errors during Phase 1 (#317).
    pub preexisting_warnings: Vec<AdapterAdvisory>,
}

impl CheckedTx {
    /// Evaluate advisories on the same overlay and check set as hard validation, appending any
    /// pre-existing base diagnostics subtracted during Phase 1 (#317).
    ///
    /// # Errors
    /// Returns a policy denial for a blocking advisory.
    pub fn check_adapter_advisories(
        &self,
        policy: &sace_model::RepoPolicy,
        adapter: &dyn LanguageAdapter,
    ) -> Result<Vec<AdapterAdvisory>, CommitError> {
        let mut warnings = crate::policy::check_adapter_advisories(
            policy,
            adapter,
            &self.overlay,
            &self.checked_set,
        )
        .map_err(CommitError::PolicyDenied)?;
        warnings.extend(self.preexisting_warnings.iter().cloned());
        Ok(warnings)
    }
}

/// What a staging call checks before it returns (#296).
///
/// Only staging is affected: [`CommitEngine::commit`] always re-extracts, re-checks the
/// repository policy and runs the full (non-advisory) Phase 1 validation with the real adapter,
/// whatever mode the tx was staged in, so no mode can land an unchecked commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StageMode {
    /// Interactive single-step staging: every call admits the staged overlay through the
    /// repository policy, then runs the adapter's advisory (possibly compiler-backed)
    /// validation and returns its diagnostics.
    #[default]
    Validate,
    /// One step of a multi-step tool call (`write_file`, `stage_batch`, `move_containers`,
    /// `rename_symbol`, `codegen`): every write is still re-analysed (refs, contract, doc) and
    /// structurally checked, but the per-step policy check and advisory validation are deferred
    /// to [`CommitEngine::finish_deferred`], which checks the policy ONCE on the finished write
    /// set and (optionally) validates it ONCE, instead of once per step on half-applied edits.
    Deferred,
}

/// A multi-step staging unit opened by [`CommitEngine::begin_deferred`]: the tx's checkpoint and
/// the stage mode to restore. Close it with exactly one of [`CommitEngine::finish_deferred`]
/// (policy + optional validation, all-or-nothing) or [`CommitEngine::abandon_deferred`] (roll
/// the tx back). Units nest: an inner unit (e.g. a `write_file` op of a `stage_batch`) leaves the
/// policy check and validation to the outermost one.
#[derive(Debug)]
#[must_use = "close a deferred stage with finish_deferred or abandon_deferred"]
pub struct DeferredStage {
    checkpoint: TxHandle,
    outer: StageMode,
}

impl DeferredStage {
    /// The tx this unit stages into.
    pub fn tx_id(&self) -> TxId {
        self.checkpoint.tx_id
    }

    /// Whether this unit runs inside another deferred unit, which then owns the policy check and
    /// the validation of the finished tx.
    pub fn is_nested(&self) -> bool {
        self.outer == StageMode::Deferred
    }
}

/// Optional commit metadata recorded by [`CommitEngine::commit_with_meta`].
///
/// `timestamp_ms` comes from the caller's injected [`crate::Clock`] (the engine never reads the
/// wall clock); `None` fields keep the commit id identical to a metadata-less commit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitMeta {
    pub message: Option<String>,
    pub timestamp_ms: Option<u64>,
}

/// Result of [`phase2_cas`]: the serialized, compiler-free half of a split two-phase commit.
#[derive(Debug, Clone)]
pub enum Phase2Outcome {
    /// The tx landed on `HEAD`. `fast_forward` is `true` when `HEAD` was still `tx.base`.
    Landed { commit: Commit, fast_forward: bool },
    /// `HEAD` moved in a way that may invalidate the Phase 1 result: re-run Phase 1 against
    /// `head_snapshot` (OUTSIDE any lock) and call [`phase2_cas`] again.
    Stale {
        head_commit: CommitId,
        head_snapshot: Snapshot,
    },
}

/// Core commit engine coordinating handle-only transactions against an `ObjectStore`.
#[derive(Debug)]
pub struct CommitEngine {
    /// Caller-supplied namespace that makes GC pin keys unique ACROSS processes sharing one
    /// store (e.g. `sace-sgp` passes its pid). The engine never reads OS state itself.
    pin_namespace: String,
    instance_id: u64,
    /// Optional deterministic pin prefix (`tx:<prefix>:<tx_id>`) for hosts whose `tx_id`
    /// sequence is crash-durable and globally unique per store (e.g. `sace-server`): pins
    /// created before a crash are cleanly overwritten on [`Self::hydrate_tx`] and released
    /// when the tx later commits, aborts, or expires, avoiding leaked cross-restart pins.
    stable_pin_prefix: Option<String>,
    next_tx_id: TxId,
    max_retries: u32,
    max_staged_per_tx: usize,
    txs: BTreeMap<TxId, TxHandle>,
    policy: sace_model::RepoPolicy,
    test_classifier: crate::policy::TestClassifier,
    caller_policy_scope: sace_model::CallerPolicyScope,
    /// Unresolved-edge ratchet stamped on every new tx (default [`UnresolvedRatchet::Off`]).
    unresolved_ratchet: UnresolvedRatchet,
    /// What staging calls check ([`StageMode::Validate`] outside a [`DeferredStage`]).
    stage_mode: StageMode,
}

static NEXT_ENGINE_INSTANCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

impl CommitEngine {
    pub fn new(max_retries: u32) -> Self {
        Self::with_limits(max_retries, 1024)
    }

    pub fn with_limits(max_retries: u32, max_staged_per_tx: usize) -> Self {
        Self {
            pin_namespace: String::from("local"),
            instance_id: NEXT_ENGINE_INSTANCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            stable_pin_prefix: None,
            next_tx_id: 1,
            max_retries,
            max_staged_per_tx,
            txs: BTreeMap::new(),
            policy: sace_model::RepoPolicy::default(),
            test_classifier: crate::policy::no_test_classification,
            caller_policy_scope: sace_model::CallerPolicyScope::unrestricted_admin(),
            unresolved_ratchet: UnresolvedRatchet::Off,
            stage_mode: StageMode::Validate,
        }
    }

    /// The application-owned test recognition of the edit policy.
    #[must_use]
    pub fn test_classifier(&self) -> crate::policy::TestClassifier {
        self.test_classifier
    }

    /// Supply application-owned test recognition for the edit policy.
    #[must_use]
    pub fn with_test_classifier(mut self, classifier: crate::policy::TestClassifier) -> Self {
        self.test_classifier = classifier;
        self
    }

    /// Sets the repository policy for subsequent stages and commits.
    pub fn set_policy(&mut self, policy: sace_model::RepoPolicy) {
        self.policy = policy;
    }

    /// Sets the repository policy before sharing this engine with callers.
    #[must_use]
    pub fn with_policy(mut self, policy: sace_model::RepoPolicy) -> Self {
        self.set_policy(policy);
        self
    }

    /// Supplies the authenticated scope for the current write request.
    pub fn set_caller_policy_scope(&mut self, caller: sace_model::CallerPolicyScope) {
        self.caller_policy_scope = caller;
    }

    /// Returns the trusted scope in effect for the current request.
    #[must_use]
    pub fn caller_policy_scope(&self) -> &sace_model::CallerPolicyScope {
        &self.caller_policy_scope
    }

    /// Checks a known path before planning a structural operation.
    ///
    /// # Errors
    /// Returns a denial if the caller cannot write to the path.
    pub fn check_path_policy(&self, path: &str) -> Result<(), CommitError> {
        crate::policy::check_path(&self.policy, &self.caller_policy_scope, path)
    }

    /// Checks an open transaction using the target ref's current snapshot.
    ///
    /// # Errors
    /// Returns a policy denial or a store error.
    pub fn check_commit_policy(
        store: &dyn ObjectStore,
        tx: &TxHandle,
        policy: &sace_model::RepoPolicy,
        caller: &sace_model::CallerPolicyScope,
    ) -> Result<(), CommitError> {
        let head = store.get_ref(&tx.target_ref)?;
        let snapshot_id = store.get_commit(&head)?.snapshot_id;
        Self::check_commit_policy_with_derived(
            store,
            tx,
            &snapshot_id,
            &BTreeMap::new(),
            policy,
            caller,
            crate::policy::no_test_classification,
        )
    }

    /// Checks explicit and derived writes against the snapshot a commit would replace.
    ///
    /// # Errors
    /// Returns a policy denial or a store error.
    pub fn check_commit_policy_with_derived(
        store: &dyn ObjectStore,
        tx: &TxHandle,
        head_snapshot_id: &str,
        derived: &BTreeMap<SymbolId, SymbolVersion>,
        policy: &sace_model::RepoPolicy,
        caller: &sace_model::CallerPolicyScope,
        classify: crate::policy::TestClassifier,
    ) -> Result<(), CommitError> {
        Self::check_commit_policy_with_adapter(
            store,
            tx,
            head_snapshot_id,
            derived,
            policy,
            caller,
            classify,
            None,
        )
    }

    /// [`Self::check_commit_policy_with_derived`] that also asks `adapter` for each live write's
    /// [`LanguageAdapter::module_requests`], so `forbid_import` rules cover languages whose
    /// imports are symbols rather than container `external_imports` (#259).
    ///
    /// # Errors
    /// Returns a policy denial or a store error.
    #[expect(
        clippy::too_many_arguments,
        reason = "the commit-policy inputs plus the optional adapter hook; a struct would only rename them"
    )]
    pub fn check_commit_policy_with_adapter(
        store: &dyn ObjectStore,
        tx: &TxHandle,
        head_snapshot_id: &str,
        derived: &BTreeMap<SymbolId, SymbolVersion>,
        policy: &sace_model::RepoPolicy,
        caller: &sace_model::CallerPolicyScope,
        classify: crate::policy::TestClassifier,
        adapter: Option<&dyn LanguageAdapter>,
    ) -> Result<(), CommitError> {
        crate::policy::deny_all(commit_policy_violations(
            store,
            tx,
            head_snapshot_id,
            derived,
            policy,
            caller,
            classify,
            adapter,
        )?)
    }

    /// Run an existing staging operation and admit the resulting overlay only if policy allows it.
    /// In [`StageMode::Deferred`] the policy check is left to [`Self::finish_deferred`].
    fn stage_with_policy<T>(
        &mut self,
        store: &dyn ObjectStore,
        adapter: Option<&dyn LanguageAdapter>,
        tx_id: TxId,
        stage: impl FnOnce(&mut Self) -> Result<T, CommitError>,
    ) -> Result<T, CommitError> {
        if self.stage_mode == StageMode::Deferred
            || !crate::policy::is_active(&self.policy, &self.caller_policy_scope)
        {
            return stage(self);
        }
        let checkpoint = self.checkpoint_tx(tx_id)?;
        let result = stage(self).and_then(|value| {
            self.check_staged_policy(store, adapter, tx_id)?;
            Ok(value)
        });
        if result.is_err() {
            self.restore_tx(checkpoint)?;
        }
        result
    }

    /// Admit EVERYTHING staged in `tx_id` (symbol writes with their re-extracted `refs`,
    /// container creates / edits / deletes, order changes) through this engine's repository
    /// policy and caller scope, exactly as `commit` will (except `min_spillover_lines` and
    /// `orphan_symbols`, which wait for `commit` / `preview_tx`), against the tx base. `adapter` supplies
    /// [`LanguageAdapter::module_requests`] for `forbid_import`. Every store error is returned.
    ///
    /// # Errors
    /// `PolicyDenied`, `TxNotFound`, or the store error that prevented the check.
    pub fn check_staged_policy(
        &self,
        store: &dyn ObjectStore,
        adapter: Option<&dyn LanguageAdapter>,
        tx_id: TxId,
    ) -> Result<(), CommitError> {
        let tx = self.tx(tx_id)?;
        if !crate::policy::is_active(&self.policy, &self.caller_policy_scope) {
            return Ok(());
        }
        let derived = BTreeMap::new();
        crate::policy::deny_all(gather_violations(
            crate::policy::check_tx(
                store,
                tx,
                &tx.base_snapshot_id,
                &derived,
                &self.policy,
                &self.caller_policy_scope,
                self.test_classifier,
                adapter,
            ),
            crate::bloat_guard::tx_bloat_violations(
                store,
                tx,
                &tx.base_snapshot_id,
                &derived,
                &self.policy,
                adapter,
                false,
            ),
        )?)
    }

    /// What staging calls currently check (see [`StageMode`]).
    pub fn stage_mode(&self) -> StageMode {
        self.stage_mode
    }

    /// Open a multi-step staging unit on `tx_id` (see [`StageMode::Deferred`]): checkpoint the tx
    /// and stage every following call without its per-step policy check or advisory validation,
    /// until the returned [`DeferredStage`] is closed.
    ///
    /// # Errors
    /// `TxNotFound`.
    pub fn begin_deferred(&mut self, tx_id: TxId) -> Result<DeferredStage, CommitError> {
        let checkpoint = self.checkpoint_tx(tx_id)?;
        let outer = std::mem::replace(&mut self.stage_mode, StageMode::Deferred);
        Ok(DeferredStage { checkpoint, outer })
    }

    /// Close `stage` keeping what it staged: check the repository policy ONCE on the finished
    /// write set ([`Self::check_staged_policy`]), then, when `validate`, run ONE advisory
    /// validation of the whole tx ([`Self::validate_staged`]). Returns `Some(diagnostics)` when
    /// it validated, `None` when not asked to, or when `stage` is nested (the outermost unit
    /// checks and validates the tx as a whole).
    ///
    /// All-or-nothing: on a policy denial or any store error the tx is restored to the
    /// checkpoint of [`Self::begin_deferred`] and the error is returned.
    ///
    /// # Errors
    /// `PolicyDenied`, `TxNotFound`, or a store error.
    pub fn finish_deferred(
        &mut self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        stage: DeferredStage,
        validate: bool,
    ) -> Result<Option<Vec<Diagnostic>>, CommitError> {
        self.stage_mode = stage.outer;
        if stage.is_nested() {
            return Ok(None);
        }
        let tx_id = stage.tx_id();
        let checked = self
            .check_staged_policy(store, Some(adapter), tx_id)
            .and_then(|()| {
                if validate {
                    self.validate_staged(store, adapter, tx_id).map(Some)
                } else {
                    Ok(None)
                }
            });
        if checked.is_err() {
            self.restore_tx(stage.checkpoint)?;
        }
        checked
    }

    /// Close `stage` discarding what it staged: the tx is restored to the checkpoint of
    /// [`Self::begin_deferred`].
    ///
    /// # Errors
    /// `TxNotFound` when the tx is no longer open (or was rebased) and cannot be restored.
    pub fn abandon_deferred(&mut self, stage: DeferredStage) -> Result<(), CommitError> {
        self.stage_mode = stage.outer;
        self.restore_tx(stage.checkpoint)
    }

    /// Commit every tx begun from now on under `mode` (see [`crate::graph_audit::check_unresolved_ratchet`]).
    #[must_use]
    pub fn with_unresolved_ratchet(mut self, mode: UnresolvedRatchet) -> Self {
        self.unresolved_ratchet = mode;
        self
    }

    /// [`Self::with_unresolved_ratchet`] on a live engine (already open txs keep their mode).
    pub fn set_unresolved_ratchet(&mut self, mode: UnresolvedRatchet) {
        self.unresolved_ratchet = mode;
    }

    pub fn unresolved_ratchet(&self) -> UnresolvedRatchet {
        self.unresolved_ratchet
    }

    /// Namespace GC pin keys (`tx:<namespace>:<instance>:<tx>`). Every process that shares a
    /// persistent store with other processes MUST pass a value unique among them (its pid is
    /// the conventional choice); in-process engines are already disambiguated by `instance_id`.
    pub fn with_pin_namespace(mut self, namespace: impl Into<String>) -> Self {
        self.pin_namespace = namespace.into();
        self
    }

    /// Use a deterministic GC pin prefix (`tx:<prefix>:<tx_id>`) without a per-process or
    /// per-instance discriminator. Safe when the host allocates strictly monotonic, store-unique
    /// `tx_id`s (e.g. a durable sequence allocated by the server), so pins survive restarts under the
    /// same key and are released cleanly on commit, abort, or crash-expiry.
    #[must_use]
    pub fn with_stable_pin_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.stable_pin_prefix = Some(prefix.into());
        self
    }

    /// The GC snapshot pin key used for `tx_id`.
    pub fn tx_pin_key(&self, tx_id: TxId) -> String {
        self.pin_key(tx_id)
    }

    fn pin_key(&self, tx_id: TxId) -> String {
        if let Some(prefix) = &self.stable_pin_prefix {
            format!("tx:{prefix}:{tx_id}")
        } else {
            format!("tx:{}:{}:{tx_id}", self.pin_namespace, self.instance_id)
        }
    }

    pub fn active_tx(&self, tx_id: TxId) -> Option<&TxHandle> {
        self.txs.get(&tx_id)
    }

    pub fn active_tx_count(&self) -> usize {
        self.txs.len()
    }

    pub fn total_staged_writes(&self) -> usize {
        self.txs.values().map(TxHandle::staged_len).sum()
    }

    /// The overlay every engine path validates and commits: [`apply_overlay`] followed by the
    /// container operations and `members` reconciliation (see [`apply_overlay_full`]).
    pub(super) fn overlay(
        base: &Snapshot,
        writes: &BTreeMap<SymbolId, SymbolVersion>,
        derived_writes: &BTreeMap<SymbolId, SymbolVersion>,
        ops: ContainerOps<'_>,
        order_touched: &BTreeSet<ContainerId>,
        new_ver: u64,
        commit_id_stamp: Option<&str>,
    ) -> Snapshot {
        let mut snap = apply_overlay(
            base,
            writes,
            derived_writes,
            order_touched,
            new_ver,
            commit_id_stamp,
        );
        let mut dirty = !ops.is_empty();
        overlay::apply_container_writes(&mut snap.containers, ops, order_touched, new_ver);
        let changed: Vec<&SymbolVersion> = writes
            .keys()
            .chain(derived_writes.keys())
            .filter_map(|sid| snap.symbols.get(sid))
            .collect();
        let touched = overlay::reconcile_members_in_order(
            &mut snap.containers,
            &base.symbols,
            changed,
            order_touched,
        );
        dirty |= !touched.is_empty();
        if dirty {
            snap.compute_id();
        }
        snap
    }

    /// [`Self::overlay`] of `writes` (no derived writes, `new_ver` 0, no commit stamp) applied
    /// to `snap` in place: the same snapshot, without cloning every base symbol and container.
    /// Only the previous versions of the written symbols are kept, for
    /// [`reconcile_members`].
    pub(super) fn overlay_into(
        mut snap: Snapshot,
        writes: BTreeMap<SymbolId, SymbolVersion>,
        ops: ContainerOps<'_>,
        order_touched: &BTreeSet<ContainerId>,
    ) -> Snapshot {
        let prev: BTreeMap<SymbolId, SymbolVersion> = writes
            .keys()
            .filter_map(|sid| snap.symbols.get(sid).map(|sv| (sid.clone(), sv.clone())))
            .collect();
        let changed: Vec<SymbolId> = writes.keys().cloned().collect();
        for (sid, mut sv) in writes {
            sv.sym_ver = 0;
            sv.rehash();
            snap.symbols.insert(sid, sv);
        }
        for cid in order_touched {
            if let Some(ctr) = snap.containers.get_mut(cid) {
                ctr.order_ver = 0;
                ctr.rehash();
            }
        }
        overlay::apply_container_writes(&mut snap.containers, ops, order_touched, 0);
        overlay::reconcile_members_in_order(
            &mut snap.containers,
            &prev,
            changed.iter().filter_map(|sid| snap.symbols.get(sid)),
            order_touched,
        );
        snap.compute_id();
        snap
    }
}

/// RAII guard for a [`StageMode::Deferred`] staging unit opened via
/// [`CommitEngine::begin_deferred`] (#313).
///
/// Dropping the guard without calling [`Self::finish`] automatically calls
/// [`CommitEngine::abandon_deferred`], guaranteeing that [`CommitEngine::stage_mode`] is
/// restored and the transaction is rolled back to its pre-unit checkpoint even on early
/// return or panic.
#[derive(Debug)]
pub struct DeferredStageGuard<'a> {
    engine: &'a mut CommitEngine,
    stage: Option<DeferredStage>,
}

impl<'a> DeferredStageGuard<'a> {
    /// Open a [`StageMode::Deferred`] staging unit on `tx_id` wrapped in an RAII guard.
    ///
    /// # Errors
    /// `TxNotFound`.
    pub fn enter(engine: &'a mut CommitEngine, tx_id: TxId) -> Result<Self, CommitError> {
        let stage = engine.begin_deferred(tx_id)?;
        Ok(Self {
            engine,
            stage: Some(stage),
        })
    }

    /// Access the underlying [`CommitEngine`].
    #[must_use]
    pub fn engine(&mut self) -> &mut CommitEngine {
        self.engine
    }

    /// Finish the deferred staging unit, checking policy once and optionally validating once
    /// (see [`CommitEngine::finish_deferred`]).
    ///
    /// # Errors
    /// `PolicyDenied`, `TxNotFound`, or a store error.
    pub fn finish(
        mut self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        validate: bool,
    ) -> Result<Option<Vec<Diagnostic>>, CommitError> {
        let Some(stage) = self.stage.take() else {
            return Ok(None);
        };
        self.engine.finish_deferred(store, adapter, stage, validate)
    }

    /// Abandon the deferred staging unit, rolling back the tx and restoring the outer stage mode
    /// (see [`CommitEngine::abandon_deferred`]).
    ///
    /// # Errors
    /// `TxNotFound` when the tx is no longer open.
    pub fn abandon(mut self) -> Result<(), CommitError> {
        let Some(stage) = self.stage.take() else {
            return Ok(());
        };
        self.engine.abandon_deferred(stage)
    }
}

impl std::ops::Deref for DeferredStageGuard<'_> {
    type Target = CommitEngine;

    fn deref(&self) -> &Self::Target {
        self.engine
    }
}

impl std::ops::DerefMut for DeferredStageGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.engine
    }
}

impl Drop for DeferredStageGuard<'_> {
    fn drop(&mut self) {
        if let Some(stage) = self.stage.take() {
            let _ = self.engine.abandon_deferred(stage);
        }
    }
}

/// Every [`sace_model::PolicyViolation`] that would refuse committing `tx` over `head_snapshot_id`:
/// branch protection, path / symbol / import rules (the first one hit) and every bloat guardrail.
/// Empty when the policy admits the commit. [`CommitEngine::check_commit_policy_with_adapter`] is
/// this list as one denial.
///
/// # Errors
/// The store error that prevented the check.
#[expect(
    clippy::too_many_arguments,
    reason = "the commit-policy inputs plus the optional adapter hook; a struct would only rename them"
)]
pub fn commit_policy_violations(
    store: &dyn ObjectStore,
    tx: &TxHandle,
    head_snapshot_id: &str,
    derived: &BTreeMap<SymbolId, SymbolVersion>,
    policy: &sace_model::RepoPolicy,
    caller: &sace_model::CallerPolicyScope,
    classify: crate::policy::TestClassifier,
    adapter: Option<&dyn LanguageAdapter>,
) -> Result<Vec<sace_model::PolicyViolation>, CommitError> {
    let mut violations = Vec::new();
    if let Err(err) = crate::review_packet::check_branch_protection(
        &policy.branch_protections,
        &tx.target_ref,
        sace_model::BranchAction::DirectWrite,
    ) {
        violations.push(crate::review_packet::protected_ref_policy_violation(&err));
    }
    let rules = crate::policy::check_tx(
        store,
        tx,
        head_snapshot_id,
        derived,
        policy,
        caller,
        classify,
        adapter,
    );
    let bloat = crate::bloat_guard::tx_bloat_violations(
        store,
        tx,
        head_snapshot_id,
        derived,
        policy,
        adapter,
        true,
    );
    // @sace-calls gather_violations
    violations.extend(gather_violations(rules, bloat)?);
    Ok(violations)
}

/// The denial of `rules` (if any) followed by the `bloat` violations; any other error is returned.
fn gather_violations(
    rules: Result<(), CommitError>,
    bloat: Result<Vec<sace_model::PolicyViolation>, CommitError>,
) -> Result<Vec<sace_model::PolicyViolation>, CommitError> {
    let mut violations = Vec::new();
    match rules {
        Ok(()) => {}
        Err(CommitError::PolicyDenied(violation)) => violations.push(*violation),
        Err(error) => return Err(error),
    }
    violations.extend(bloat?);
    Ok(violations)
}
