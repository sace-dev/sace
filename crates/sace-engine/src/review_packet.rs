//! Deterministic [`ReviewPacket`] computation, bound approval verification, and
//! [`BranchProtection`] enforcement (issue #25).
//!
//! Pure, language-agnostic, zero-I/O state-machine logic using only deterministic ordered
//! collections (`BTreeMap` / `BTreeSet`) and injective length-prefixed binary encodings.

use crate::merge::MergeResolution;
use crate::policy::policy_glob_matches;
use sace_model::{
    BranchAction, BranchProtection, CanonicalEncoder, ChangedSymbolEntry, MergeProposal,
    ProposalId, ResolvedConflictEntry, ReviewApprovalError, ReviewDigest, ReviewPacket, Snapshot,
    canonical_protection_hash,
};
use std::collections::{BTreeMap, BTreeSet};

const MERGE_RESOLUTION_DOMAIN: &[u8] = b"sace.merge-resolution.v1\0";

/// Inputs required by [`compute_review_packet`] to derive a canonical [`ReviewPacket`].
#[derive(Debug, Clone)]
pub struct ReviewPacketInput<'a> {
    pub target_ref: &'a str,
    pub target_head: &'a str,
    pub source_ref: &'a str,
    pub source_head: &'a str,
    pub merge_base: Option<&'a str>,
    pub target_snapshot: &'a Snapshot,
    pub candidate_snapshot: &'a Snapshot,
    pub resolutions: &'a BTreeMap<String, MergeResolution>,
    pub verification_digests: &'a BTreeMap<String, ReviewDigest>,
    pub protection_rules: &'a [BranchProtection],
}

/// Compute the deterministic set of live symbol deltas between `before` (target HEAD) and
/// `after` (candidate merged snapshot).
pub fn diff_changed_symbols(before: &Snapshot, after: &Snapshot) -> BTreeSet<ChangedSymbolEntry> {
    let all_ids: BTreeSet<&str> = before
        .symbols
        .keys()
        .chain(after.symbols.keys())
        .map(String::as_str)
        .collect();

    let mut changed = BTreeSet::new();
    for symbol_id in all_ids {
        let before_live = before.symbols.get(symbol_id).filter(|sv| sv.alive);
        let after_live = after.symbols.get(symbol_id).filter(|sv| sv.alive);

        match (before_live, after_live) {
            (None, None) => {}
            (None, Some(after_sv)) => {
                changed.insert(ChangedSymbolEntry {
                    symbol_id: symbol_id.to_string(),
                    container_id: after_sv.container_id.clone(),
                    before_version_hash: None,
                    after_version_hash: Some(after_sv.version_hash.clone()),
                });
            }
            (Some(before_sv), None) => {
                changed.insert(ChangedSymbolEntry {
                    symbol_id: symbol_id.to_string(),
                    container_id: before_sv.container_id.clone(),
                    before_version_hash: Some(before_sv.version_hash.clone()),
                    after_version_hash: None,
                });
            }
            (Some(before_sv), Some(after_sv)) => {
                if before_sv.version_hash != after_sv.version_hash
                    || before_sv.body_hash != after_sv.body_hash
                    || before_sv.container_id != after_sv.container_id
                {
                    changed.insert(ChangedSymbolEntry {
                        symbol_id: symbol_id.to_string(),
                        container_id: after_sv.container_id.clone(),
                        before_version_hash: Some(before_sv.version_hash.clone()),
                        after_version_hash: Some(after_sv.version_hash.clone()),
                    });
                }
            }
        }
    }
    changed
}

/// Compute the deterministic lowercase hex SHA-256 digest of a [`MergeResolution`] using an
/// injective length-prefixed binary encoding (never `Debug` formatting).
pub fn canonical_resolution_digest(resolution: &MergeResolution) -> ReviewDigest {
    let mut enc = CanonicalEncoder::with_domain(MERGE_RESOLUTION_DOMAIN);
    match resolution {
        MergeResolution::Body(body) => {
            enc.push_u8(1);
            enc.push_str(body);
        }
        MergeResolution::Delete => {
            enc.push_u8(2);
        }
        MergeResolution::Container {
            external_imports,
            dep_order,
        } => {
            enc.push_u8(3);
            match external_imports.as_deref() {
                None => enc.push_u8(0),
                Some(list) => {
                    enc.push_u8(1);
                    enc.push_len(list.len());
                    for item in list {
                        enc.push_str(item);
                    }
                }
            }
            match dep_order.as_deref() {
                None => enc.push_u8(0),
                Some(list) => {
                    enc.push_u8(1);
                    enc.push_len(list.len());
                    for entry in list {
                        enc.push_str(&entry.container_id);
                        enc.push_bool(entry.side_effect_only);
                    }
                }
            }
        }
    }
    enc.finish_sha256()
}

/// Deterministically derive a canonical [`ReviewPacket`] from refs, snapshots, manual conflict
/// resolutions, verification digests, and active [`BranchProtection`] rules.
pub fn compute_review_packet(input: &ReviewPacketInput<'_>) -> ReviewPacket {
    let changed_symbols = diff_changed_symbols(input.target_snapshot, input.candidate_snapshot);
    let resolved_conflicts: BTreeSet<ResolvedConflictEntry> = input
        .resolutions
        .iter()
        .map(|(target_id, resolution)| ResolvedConflictEntry {
            target_id: target_id.clone(),
            resolution_digest: canonical_resolution_digest(resolution),
        })
        .collect();
    let protection_hash = canonical_protection_hash(input.protection_rules);

    ReviewPacket {
        target_ref: input.target_ref.to_string(),
        target_head: input.target_head.to_string(),
        source_ref: input.source_ref.to_string(),
        source_head: input.source_head.to_string(),
        merge_base: input.merge_base.map(ToOwned::to_owned),
        changed_symbols,
        resolved_conflicts,
        verification_digests: input.verification_digests.clone(),
        protection_hash,
    }
}

/// Compute a [`MergeProposal`] containing its canonical [`ReviewPacket`] and SHA-256 digest.
pub fn compute_merge_proposal(
    proposal_id: impl Into<ProposalId>,
    input: &ReviewPacketInput<'_>,
) -> MergeProposal {
    MergeProposal::new(proposal_id, compute_review_packet(input))
}

/// Verify an administrator approval bound to an exact [`ReviewPacket`] digest and CAS target HEAD.
///
/// Checks in strict order:
/// 1. Caller must have administrator authority (`is_admin`), else [`ReviewApprovalError::UnauthorizedApprover`].
/// 2. Target ref HEAD must match both `expected_head` and `proposal.packet.target_head`, else [`ReviewApprovalError::HeadMoved`].
/// 3. `proposal.digest`, `packet_digest`, `current_packet_digest`, and the freshly recomputed
///    `proposal.packet.digest()` must all be byte-for-byte identical, else [`ReviewApprovalError::StaleReview`].
pub fn verify_bound_approval(
    proposal: &MergeProposal,
    packet_digest: &str,
    expected_head: &str,
    current_head: &str,
    current_packet_digest: &str,
    is_admin: bool,
) -> Result<(), ReviewApprovalError> {
    if !is_admin {
        return Err(ReviewApprovalError::UnauthorizedApprover);
    }

    if current_head != expected_head {
        return Err(ReviewApprovalError::HeadMoved {
            expected_head: expected_head.to_string(),
            actual_head: current_head.to_string(),
        });
    }

    if proposal.packet.target_head != current_head {
        return Err(ReviewApprovalError::HeadMoved {
            expected_head: proposal.packet.target_head.clone(),
            actual_head: current_head.to_string(),
        });
    }

    let recomputed_digest = proposal.packet.digest();
    if proposal.digest != recomputed_digest {
        return Err(ReviewApprovalError::StaleReview {
            expected_digest: proposal.digest.clone(),
            actual_digest: recomputed_digest,
        });
    }

    if packet_digest != recomputed_digest {
        return Err(ReviewApprovalError::StaleReview {
            expected_digest: packet_digest.to_string(),
            actual_digest: recomputed_digest,
        });
    }

    if current_packet_digest != recomputed_digest {
        return Err(ReviewApprovalError::StaleReview {
            expected_digest: recomputed_digest,
            actual_digest: current_packet_digest.to_string(),
        });
    }

    Ok(())
}

/// Test whether a [`BranchProtection::ref_pattern`] glob matches `ref_name`.
///
/// Uses the engine's O(M*N) policy glob matcher (`*` and `?` within one `/`-separated segment,
/// `**` across zero or more segments, with path normalization preventing `./` or trailing `/`
/// bypasses).
pub fn ref_pattern_matches(pattern: &str, ref_name: &str) -> bool {
    policy_glob_matches(pattern, ref_name)
}

/// Return all [`BranchProtection`] rules matching `ref_name`, sorted canonically.
pub fn matching_branch_protections<'a>(
    rules: &'a [BranchProtection],
    ref_name: &str,
) -> Vec<&'a BranchProtection> {
    let mut matched: Vec<&BranchProtection> = rules
        .iter()
        .filter(|rule| ref_pattern_matches(&rule.ref_pattern, ref_name))
        .collect();
    matched.sort();
    matched
}

/// Enforce [`BranchProtection`] rules for `action` against `ref_name`.
///
/// Multiple matching rules combine fail-closed: if any matching rule forbids `action`, the
/// canonically first violating rule is returned as [`ReviewApprovalError::ProtectedRefViolation`].
pub fn check_branch_protection(
    rules: &[BranchProtection],
    ref_name: &str,
    action: BranchAction,
) -> Result<(), ReviewApprovalError> {
    for rule in matching_branch_protections(rules, ref_name) {
        match action {
            BranchAction::DirectWrite => {
                if rule.forbid_direct_writes {
                    return Err(ReviewApprovalError::ProtectedRefViolation {
                        ref_name: ref_name.to_string(),
                        rule_pattern: rule.ref_pattern.clone(),
                        action,
                        reason: "direct writes are forbidden on this protected ref".to_string(),
                    });
                }
                if rule.require_bound_review_packet {
                    return Err(ReviewApprovalError::ProtectedRefViolation {
                        ref_name: ref_name.to_string(),
                        rule_pattern: rule.ref_pattern.clone(),
                        action,
                        reason:
                            "advancing this protected ref requires a verified bound review packet"
                                .to_string(),
                    });
                }
            }
            BranchAction::Delete => {
                if rule.forbid_delete {
                    return Err(ReviewApprovalError::ProtectedRefViolation {
                        ref_name: ref_name.to_string(),
                        rule_pattern: rule.ref_pattern.clone(),
                        action,
                        reason: "deleting this protected ref is forbidden".to_string(),
                    });
                }
            }
            BranchAction::UnreviewedMerge => {
                if rule.require_bound_review_packet {
                    return Err(ReviewApprovalError::ProtectedRefViolation {
                        ref_name: ref_name.to_string(),
                        rule_pattern: rule.ref_pattern.clone(),
                        action,
                        reason:
                            "merging into this protected ref requires a verified bound review packet"
                                .to_string(),
                    });
                }
            }
            BranchAction::ReviewedMerge => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;

/// Convert a [`ReviewApprovalError::ProtectedRefViolation`] into a structured [`sace_model::PolicyViolation`].
#[must_use]
pub fn protected_ref_policy_violation(error: &ReviewApprovalError) -> sace_model::PolicyViolation {
    match error {
        ReviewApprovalError::ProtectedRefViolation {
            ref_name,
            rule_pattern,
            action,
            reason,
        } => sace_model::PolicyViolation {
            rule_id: format!("branch_protection:{rule_pattern}"),
            code: "protected_ref_violation".to_string(),
            path: ref_name.clone(),
            symbol_id: None,
            reason: format!("protected ref `{ref_name}` denies `{action}`: {reason}"),
            fix_hint: "Use propose_merge followed by admin approve_merge for protected refs."
                .to_string(),
        },
        other => sace_model::PolicyViolation {
            rule_id: "branch_protection".to_string(),
            code: "protected_ref_violation".to_string(),
            path: String::new(),
            symbol_id: None,
            reason: other.to_string(),
            fix_hint: "Use propose_merge followed by admin approve_merge for protected refs."
                .to_string(),
        },
    }
}
