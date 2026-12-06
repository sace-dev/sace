//! Bound `ReviewPacket` merge proposal and admin approval workflow (issue #25).
//!
//! - `propose_merge`: read-only dry-run merge preview that never mutates `target_ref`,
//!   computes a deterministic [`ReviewPacket`] and `proposal_id`, and stores the immutable
//!   proposal on [`SgpServer`].
//! - `approve_merge`: administrator-only atomic merge landing bound to an exact
//!   `packet_digest` (`StaleReview` on drift) and `expected_head` CAS (`HeadMoved` on
//!   concurrent ref movement).

use crate::branches::validate_branch_name;
use crate::server_tools::tx_handlers::resolutions_param;
use crate::{SgpServer, ToolRequest, repo_config, to_json};
use sace_engine::review_packet::{
    ReviewPacketInput, check_branch_protection, compute_merge_proposal, compute_review_packet,
    verify_bound_approval,
};
use sace_engine::{
    CommitGraph, LanguageAdapter, MergeConflict, MergeEngine, MergeOutcome, MergeResolution,
    ObjectStore, StoreError,
};
use sace_model::review_packet::{
    BranchAction, BranchProtection, MergeProposal, ProposalId, ReviewApprovalError, ReviewDigest,
};
use sace_model::{CommitId, SymbolId};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// Default upper bound on cached merge proposals retained per [`SgpServer`].
const MAX_STORED_PROPOSALS: usize = 512;

/// Immutable merge proposal stored by `propose_merge` and consumed by `approve_merge`.
#[derive(Debug, Clone)]
pub(crate) struct StoredMergeProposal {
    proposal: MergeProposal,
    source_specs: Vec<String>,
    resolved_commits: Vec<CommitId>,
    resolutions: BTreeMap<SymbolId, MergeResolution>,
    verification_digests: BTreeMap<String, ReviewDigest>,
    policy_digest: ReviewDigest,
    proposer: String,
    approved_commit: Option<CommitId>,
}

/// Bounded, deterministic in-memory store of immutable merge proposals indexed by [`ProposalId`].
#[derive(Debug)]
pub(crate) struct ProposalStore {
    proposals: BTreeMap<ProposalId, StoredMergeProposal>,
    insertion_order: VecDeque<ProposalId>,
    max_proposals: usize,
}

impl Default for ProposalStore {
    fn default() -> Self {
        Self::with_capacity(MAX_STORED_PROPOSALS)
    }
}

impl ProposalStore {
    pub(crate) fn with_capacity(max_proposals: usize) -> Self {
        // @sace-calls with_capacity
        Self {
            proposals: BTreeMap::new(),
            insertion_order: VecDeque::new(),
            max_proposals: max_proposals.max(1),
        }
    }

    pub(crate) fn get(&self, proposal_id: &str) -> Option<&StoredMergeProposal> {
        // @sace-calls get
        self.proposals.get(proposal_id)
    }

    pub(crate) fn insert_immutable(&mut self, entry: StoredMergeProposal) {
        // @sace-calls insert_immutable
        let id = entry.proposal.proposal_id.clone();
        if self.proposals.contains_key(&id) {
            return;
        }
        while self.proposals.len() >= self.max_proposals {
            if let Some(oldest) = self.insertion_order.pop_front() {
                self.proposals.remove(&oldest);
            } else {
                break;
            }
        }
        self.insertion_order.push_back(id.clone());
        self.proposals.insert(id, entry);
    }

    pub(crate) fn mark_approved(&mut self, proposal_id: &str, commit_id: CommitId) {
        // @sace-calls mark_approved
        if let Some(entry) = self.proposals.get_mut(proposal_id) {
            entry.approved_commit = Some(commit_id);
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProposeMergeArgs {
    source_ref: Option<String>,
    commits: Option<Vec<String>>,
    target_ref: Option<String>,
    #[serde(default)]
    resolutions: Option<Value>,
    #[serde(default)]
    verification_digests: BTreeMap<String, ReviewDigest>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ApproveMergeArgs {
    proposal_id: String,
    packet_digest: String,
    expected_head: String,
}

/// Deterministic `proposal_id` derived from the canonical `ReviewPacket` digest.
#[must_use]
pub fn deterministic_proposal_id(packet_digest: &str) -> ProposalId {
    // @sace-calls deterministic_proposal_id
    let prefix = packet_digest.get(..32).unwrap_or(packet_digest);
    format!("prop_{prefix}")
}

/// JSON schemas for `propose_merge` and `approve_merge`.
pub(crate) fn review_merge_tool_schemas() -> [Value; 2] {
    // @sace-calls review_merge_tool_schemas
    [
        json!({
            "name": "propose_merge",
            "description": "Compute a dry-run merge preview and canonical ReviewPacket without mutating target_ref, storing an immutable proposal indexed by deterministic proposal_id",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "oneOf": [
                    { "required": ["source_ref"] },
                    { "required": ["commits"] }
                ],
                "properties": {
                    "source_ref": {
                        "type": "string",
                        "description": "Source ref, SACE commit id, or recorded Git SHA to propose merging"
                    },
                    "commits": {
                        "type": "array",
                        "minItems": 1,
                        "items": { "type": "string" },
                        "description": "Branch refs or commits to propose merging (mutually exclusive with source_ref)"
                    },
                    "target_ref": {
                        "type": "string",
                        "description": "Target ref to merge into (default main; never mutated by propose_merge)"
                    },
                    "resolutions": {
                        "type": "object",
                        "additionalProperties": { "type": ["string", "object"] },
                        "description": "Optional conflict resolutions bound into the ReviewPacket"
                    },
                    "verification_digests": {
                        "type": "object",
                        "additionalProperties": { "type": "string" },
                        "description": "Optional check_name -> SHA-256 digest map bound into the ReviewPacket"
                    }
                }
            }
        }),
        json!({
            "name": "approve_merge",
            "description": "Admin only: verify exact bound ReviewPacket digest and expected_head CAS, then atomically commit the proposed merge onto target_ref",
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["proposal_id", "packet_digest", "expected_head"],
                "properties": {
                    "proposal_id": {
                        "type": "string",
                        "description": "Immutable proposal identifier returned by propose_merge"
                    },
                    "packet_digest": {
                        "type": "string",
                        "description": "Exact canonical ReviewPacket SHA-256 digest being approved"
                    },
                    "expected_head": {
                        "type": "string",
                        "description": "Expected current HEAD commit id of target_ref for CAS verification"
                    }
                }
            }
        }),
    ]
}

fn resolve_source_specs(args: &ProposeMergeArgs) -> Result<(String, Vec<String>), String> {
    match (&args.source_ref, &args.commits) {
        (Some(_), Some(_)) => Err("give either `source_ref` or `commits`, not both".to_string()),
        (None, None) => Err("`source_ref` or non-empty `commits` is required".to_string()),
        (Some(source), None) => {
            if source.trim().is_empty() {
                return Err("`source_ref` must be non-empty".to_string());
            }
            Ok((source.clone(), vec![source.clone()]))
        }
        (None, Some(commits)) => {
            if commits.is_empty() || commits.iter().any(|c| c.trim().is_empty()) {
                return Err("`commits` must be a non-empty array of non-empty strings".to_string());
            }
            Ok((commits[0].clone(), commits.clone()))
        }
    }
}

fn target_first_merge_inputs(
    target_head: &CommitId,
    resolved_commits: &[CommitId],
) -> Vec<CommitId> {
    let mut others = BTreeSet::new();
    for id in resolved_commits {
        if id != target_head {
            others.insert(id.clone());
        }
    }
    std::iter::once(target_head.clone()).chain(others).collect()
}

fn compute_merge_base(
    store: &dyn ObjectStore,
    target_head: &CommitId,
    resolved_commits: &[CommitId],
) -> Option<CommitId> {
    let mut graph = CommitGraph::new(store);
    let mut commits = BTreeSet::new();
    commits.insert(target_head.clone());
    commits.extend(resolved_commits.iter().cloned());
    graph
        .merge_bases(&commits)
        .and_then(|bases| bases.into_iter().next())
}

pub(crate) fn record_review_error(
    failure_detail: &mut Option<Value>,
    error: &ReviewApprovalError,
) -> Result<Value, String> {
    match error {
        ReviewApprovalError::StaleReview {
            expected_digest,
            actual_digest,
        } => {
            *failure_detail = Some(json!({
                "code": "stale_review",
                "error_code": "StaleReview",
                "expected_digest": expected_digest,
                "actual_digest": actual_digest,
                "review_error": error,
            }));
            Err(format!("StaleReview: {error}"))
        }
        ReviewApprovalError::HeadMoved {
            expected_head,
            actual_head,
        } => {
            *failure_detail = Some(json!({
                "code": "head_moved",
                "error_code": "HeadMoved",
                "expected_head": expected_head,
                "actual_head": actual_head,
                "review_error": error,
            }));
            Err(format!("HeadMoved: {error}"))
        }
        ReviewApprovalError::UnauthorizedApprover => {
            *failure_detail = Some(json!({
                "code": "forbidden",
                "error_code": "UnauthorizedApprover",
                "review_error": error,
            }));
            Err(format!("UnauthorizedApprover: {error}"))
        }
        ReviewApprovalError::ProtectedRefViolation {
            ref_name,
            rule_pattern,
            action,
            reason,
        } => {
            *failure_detail = Some(json!({
                "code": "protected_ref_violation",
                "error_code": "ProtectedRefViolation",
                "ref_name": ref_name,
                "rule_pattern": rule_pattern,
                "action": action,
                "reason": reason,
                "review_error": error,
            }));
            Err(format!("ProtectedRefViolation: {error}"))
        }
    }
}

impl SgpServer {
    /// Guard `commit` and `merge_branches` against live `RepoPolicy.branch_protections` (#25)
    /// before delegating to [`Self::handle_tx_tool`].
    pub(crate) fn handle_tx_tool_guarded(
        &mut self,
        store: &mut dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        req: &ToolRequest,
        ref_name: &str,
        include_refs: bool,
        failure_detail: &mut Option<Value>,
    ) -> Result<Value, String> {
        // @sace-calls handle_tx_tool_guarded
        // @sace-calls handle_tx_tool
        // @sace-calls record_review_error
        if req.tool == "commit" {
            let tx_id = crate::tx_param(&req.params);
            if let Some(tx) = self.commit_engine.active_tx(tx_id) {
                let target_ref = tx.target_ref.clone();
                let rules = Self::load_effective_branch_protections(
                    store,
                    &target_ref,
                    self.repo_root.as_deref(),
                )?;
                if let Err(err) =
                    check_branch_protection(&rules, &target_ref, BranchAction::DirectWrite)
                {
                    let reply = record_review_error(failure_detail, &err);
                    if let Some(Value::Object(obj)) = failure_detail.as_mut() {
                        obj.insert("tx_id".into(), json!(tx_id));
                        obj.insert("tx_alive".into(), json!(true));
                    }
                    return reply;
                }
            }
        } else if req.tool == "merge_branches" {
            let has_commits = req
                .params
                .get("commits")
                .and_then(Value::as_array)
                .is_some_and(|arr| !arr.is_empty());
            if has_commits {
                let target_ref = req
                    .params
                    .get("target_ref")
                    .and_then(Value::as_str)
                    .unwrap_or("main");
                let rules = Self::load_effective_branch_protections(
                    store,
                    target_ref,
                    self.repo_root.as_deref(),
                )?;
                if let Err(err) =
                    check_branch_protection(&rules, target_ref, BranchAction::UnreviewedMerge)
                {
                    return record_review_error(failure_detail, &err);
                }
            }
        }
        self.handle_tx_tool(store, adapter, req, ref_name, include_refs, failure_detail)
    }

    /// Dispatch `propose_merge` and `approve_merge`.
    pub(crate) fn handle_review_merge_tool(
        &mut self,
        store: &mut dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        req: &ToolRequest,
        failure_detail: &mut Option<Value>,
    ) -> Result<Value, String> {
        // @sace-calls handle_review_merge_tool
        // @sace-calls handle_propose_merge
        // @sace-calls handle_approve_merge
        match req.tool.as_str() {
            "propose_merge" => self.handle_propose_merge(store, adapter, req, failure_detail),
            "approve_merge" => self.handle_approve_merge(store, adapter, req, failure_detail),
            other => Err(format!("unknown review merge tool: {other}")),
        }
    }

    fn handle_propose_merge(
        &mut self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        req: &ToolRequest,
        failure_detail: &mut Option<Value>,
    ) -> Result<Value, String> {
        let args: ProposeMergeArgs =
            serde_json::from_value(req.params.clone()).map_err(|e| e.to_string())?;
        let (source_ref, source_specs) = resolve_source_specs(&args)?;
        let target_ref = args.target_ref.as_deref().unwrap_or("main");
        validate_branch_name(target_ref)?;
        let _ = &args.resolutions;
        let resolutions = resolutions_param(&req.params)?;

        let target_head = store.get_ref(target_ref).map_err(|e| e.to_string())?;
        let target_commit = store.get_commit(&target_head).map_err(|e| e.to_string())?;
        let target_snapshot = store
            .get_snapshot(&target_commit.snapshot_id)
            .map_err(|e| e.to_string())?;

        let resolved_commits = Self::resolve_commit_ids(store, &source_specs)?;
        let source_head = resolved_commits[0].clone();
        let merge_inputs = target_first_merge_inputs(&target_head, &resolved_commits);

        let candidate_snapshot = match MergeEngine::merge_commits_with_resolutions(
            store,
            adapter,
            &merge_inputs,
            &resolutions,
        )
        .map_err(|e| e.to_string())?
        {
            MergeOutcome::Merged(snapshot) => snapshot,
            MergeOutcome::Conflicts(conflicts) => {
                *failure_detail = Some(json!({
                    "code": "merge_conflict",
                    "error_code": "MergeConflict",
                    "proposed": false,
                    "conflicts": conflicts,
                    "target_ref": target_ref,
                    "target_head": target_head,
                }));
                return Err("merge preview failed with conflicts".to_string());
            }
        };

        let policy =
            Self::load_repo_policy_with_root(store, target_ref, self.repo_root.as_deref())?;
        let protection_rules =
            Self::load_effective_branch_protections(store, target_ref, self.repo_root.as_deref())?;
        let policy_digest = sace_model::content_hash(&(&policy, &protection_rules));
        let merge_base = compute_merge_base(store, &target_head, &resolved_commits);
        let input = ReviewPacketInput {
            target_ref,
            target_head: &target_head,
            source_ref: &source_ref,
            source_head: &source_head,
            merge_base: merge_base.as_deref(),
            target_snapshot: &target_snapshot,
            candidate_snapshot: &candidate_snapshot,
            resolutions: &resolutions,
            verification_digests: &args.verification_digests,
            protection_rules: &protection_rules,
        };
        let packet = compute_review_packet(&input);
        let digest = packet.digest();
        let proposal_id = deterministic_proposal_id(&digest);
        let proposal = compute_merge_proposal(proposal_id, &input);
        let proposer = self.author_for(&req.session_id);

        let reply = json!({
            "proposal_id": proposal.proposal_id,
            "packet_digest": proposal.digest,
            "expected_head": proposal.packet.target_head,
            "target_ref": proposal.packet.target_ref,
            "target_head": proposal.packet.target_head,
            "source_ref": proposal.packet.source_ref,
            "source_head": proposal.packet.source_head,
            "merge_base": proposal.packet.merge_base,
            "candidate_snapshot_id": candidate_snapshot.snapshot_id,
            "changed_symbol_count": proposal.packet.changed_symbols.len(),
            "resolved_conflict_count": proposal.packet.resolved_conflicts.len(),
            "packet": proposal.packet,
            "proposer": proposer,
        });

        self.proposals.insert_immutable(StoredMergeProposal {
            proposal,
            source_specs,
            resolved_commits,
            resolutions,
            verification_digests: args.verification_digests,
            policy_digest,
            proposer,
            approved_commit: None,
        });

        Ok(reply)
    }

    fn handle_approve_merge(
        &mut self,
        store: &mut dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        req: &ToolRequest,
        failure_detail: &mut Option<Value>,
    ) -> Result<Value, String> {
        // @sace-calls compute_live_packet_digest
        // @sace-calls land_approved_merge
        let is_admin = self.commit_engine.caller_policy_scope().is_admin;
        if !is_admin {
            return record_review_error(failure_detail, &ReviewApprovalError::UnauthorizedApprover);
        }

        let args: ApproveMergeArgs =
            serde_json::from_value(req.params.clone()).map_err(|e| e.to_string())?;
        let Some(stored) = self.proposals.get(&args.proposal_id).cloned() else {
            *failure_detail = Some(json!({
                "code": "proposal_not_found",
                "error_code": "ProposalNotFound",
                "proposal_id": args.proposal_id,
            }));
            return Err(format!("merge proposal not found: {}", args.proposal_id));
        };

        let target_ref = stored.proposal.packet.target_ref.clone();
        let current_head = store.get_ref(&target_ref).map_err(|e| e.to_string())?;

        if (current_head != args.expected_head
            || stored.proposal.packet.target_head != current_head)
            && let Err(review_err) = verify_bound_approval(
                &stored.proposal,
                &args.packet_digest,
                &args.expected_head,
                &current_head,
                &stored.proposal.digest,
                is_admin,
            )
        {
            return record_review_error(failure_detail, &review_err);
        }

        let (live_digest, live_protection_rules) =
            match self.compute_live_packet_digest(store, adapter, &stored, &current_head) {
                Ok(live) => live,
                Err(stale_err) => return record_review_error(failure_detail, &stale_err),
            };

        if let Err(review_err) = verify_bound_approval(
            &stored.proposal,
            &args.packet_digest,
            &args.expected_head,
            &current_head,
            &live_digest,
            is_admin,
        ) {
            return record_review_error(failure_detail, &review_err);
        }

        if let Some(previous_commit) = &stored.approved_commit {
            let err = ReviewApprovalError::HeadMoved {
                expected_head: args.expected_head,
                actual_head: previous_commit.clone(),
            };
            return record_review_error(failure_detail, &err);
        }

        if let Err(protection_err) = check_branch_protection(
            &live_protection_rules,
            &target_ref,
            BranchAction::ReviewedMerge,
        ) {
            return record_review_error(failure_detail, &protection_err);
        }

        self.land_approved_merge(
            store,
            adapter,
            &req.session_id,
            &stored,
            &args,
            &target_ref,
            &current_head,
            failure_detail,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal landing step passes verified proposal and CAS context explicitly"
    )]
    fn land_approved_merge(
        &mut self,
        store: &mut dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        session_id: &str,
        stored: &StoredMergeProposal,
        args: &ApproveMergeArgs,
        target_ref: &str,
        current_head: &CommitId,
        failure_detail: &mut Option<Value>,
    ) -> Result<Value, String> {
        let policy =
            Self::load_repo_policy_with_root(store, target_ref, self.repo_root.as_deref())?;
        let caller = self.commit_engine.caller_policy_scope().clone();
        let context = sace_engine::PolicyContext::caller(&policy, &caller)
            .with_test_classifier(self.commit_engine.test_classifier())
            .with_adapter(adapter)
            .with_snapshot_check(repo_config::snapshot::check_merge_cleanups);

        match MergeEngine::merge_into_ref_at_expected_head(
            store,
            adapter,
            &stored.resolved_commits,
            target_ref,
            &args.expected_head,
            self.author_for(session_id),
            &stored.resolutions,
            &context,
        ) {
            Ok(Ok(report)) => {
                self.proposals
                    .mark_approved(&args.proposal_id, report.commit.commit_id.clone());
                let mut out = to_json(&report.commit)?;
                if let Some(fields) = out.as_object_mut() {
                    fields.insert("approved".into(), json!(true));
                    fields.insert("proposal_id".into(), json!(args.proposal_id));
                    fields.insert("packet_digest".into(), json!(stored.proposal.digest));
                    fields.insert("target_ref".into(), json!(target_ref));
                    fields.insert("previous_head".into(), json!(current_head));
                    fields.insert("new_head".into(), json!(report.commit.commit_id));
                    fields.insert("proposer".into(), json!(stored.proposer));
                    if !report.adapter_advisory_warnings.is_empty() {
                        fields.insert(
                            "adapter_advisory_warnings".into(),
                            json!(report.adapter_advisory_warnings),
                        );
                    }
                }
                Ok(out)
            }
            Ok(Err(conflicts)) => {
                if let Some(violation) = conflicts.iter().find_map(|c| match c {
                    MergeConflict::PolicyDenied(v) => Some(v),
                    _ => None,
                }) {
                    *failure_detail = Some(json!({
                        "code": "policy_denied",
                        "error_code": "POLICY_DENIED",
                        "policy_violation": violation,
                        "approved": false,
                    }));
                    Err(violation.to_string())
                } else {
                    *failure_detail = Some(json!({
                        "code": "merge_conflict",
                        "error_code": "MergeConflict",
                        "approved": false,
                        "conflicts": conflicts,
                    }));
                    Err("approved merge failed with conflicts".to_string())
                }
            }
            Err(StoreError::CasFailed {
                expected, actual, ..
            }) => {
                let err = ReviewApprovalError::HeadMoved {
                    expected_head: expected.unwrap_or_else(|| args.expected_head.clone()),
                    actual_head: actual.unwrap_or_default(),
                };
                record_review_error(failure_detail, &err)
            }
            Err(error) => Err(error.to_string()),
        }
    }

    fn compute_live_packet_digest(
        &self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        stored: &StoredMergeProposal,
        current_head: &CommitId,
    ) -> Result<(ReviewDigest, Vec<BranchProtection>), ReviewApprovalError> {
        let stale = |reason: &str| ReviewApprovalError::StaleReview {
            expected_digest: stored.proposal.digest.clone(),
            actual_digest: format!("drift:{reason}"),
        };

        let target_commit = store
            .get_commit(current_head)
            .map_err(|_| stale("target_commit_missing"))?;
        let target_snapshot = store
            .get_snapshot(&target_commit.snapshot_id)
            .map_err(|_| stale("target_snapshot_missing"))?;

        let live_commits = Self::resolve_commit_ids(store, &stored.source_specs)
            .map_err(|_| stale("source_ref_unresolvable"))?;
        let Some(live_source_head) = live_commits.first() else {
            return Err(stale("source_commits_empty"));
        };
        let merge_inputs = target_first_merge_inputs(current_head, &live_commits);
        let candidate_snapshot = match MergeEngine::merge_commits_with_resolutions(
            store,
            adapter,
            &merge_inputs,
            &stored.resolutions,
        ) {
            Ok(MergeOutcome::Merged(snapshot)) => snapshot,
            Ok(MergeOutcome::Conflicts(_)) | Err(_) => {
                return Err(stale("live_merge_conflict"));
            }
        };

        let target_ref = &stored.proposal.packet.target_ref;
        let live_policy =
            Self::load_repo_policy_with_root(store, target_ref, self.repo_root.as_deref())
                .map_err(|_| stale("live_policy_unavailable"))?;
        let live_protection_rules =
            Self::load_effective_branch_protections(store, target_ref, self.repo_root.as_deref())
                .map_err(|_| stale("live_policy_unavailable"))?;
        let merge_base = compute_merge_base(store, current_head, &live_commits);
        let input = ReviewPacketInput {
            target_ref,
            target_head: current_head,
            source_ref: &stored.proposal.packet.source_ref,
            source_head: live_source_head,
            merge_base: merge_base.as_deref(),
            target_snapshot: &target_snapshot,
            candidate_snapshot: &candidate_snapshot,
            resolutions: &stored.resolutions,
            verification_digests: &stored.verification_digests,
            protection_rules: &live_protection_rules,
        };
        let digest = compute_review_packet(&input).digest();
        let live_policy_digest = sace_model::content_hash(&(&live_policy, &live_protection_rules));
        if digest == stored.proposal.digest && live_policy_digest != stored.policy_digest {
            return Err(ReviewApprovalError::StaleReview {
                expected_digest: stored.proposal.digest.clone(),
                actual_digest: format!("drift:policy:{live_policy_digest}"),
            });
        }
        Ok((digest, live_protection_rules))
    }
}
