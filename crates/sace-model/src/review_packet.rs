//! Branch protection rules and cryptographically bound review packets (issue #25).
//!
//! All types in this module are 100% language-agnostic and zero-I/O. Canonical binary encodings
//! use explicit domain separators, big-endian `u64` length prefixes, and 1-byte presence/boolean
//! tags (never `Debug` formatting) so SHA-256 digests are injective and byte-identical across
//! platforms, insertion orders, and deterministic simulation replays.

use crate::{CommitId, ContainerId, RefName, SymbolId, VersionHash, sha256_hex};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// Lowercase 64-character hex SHA-256 digest of a canonical review artifact.
pub type ReviewDigest = String;

/// Stable identifier of a [`MergeProposal`].
pub type ProposalId = String;

const BRANCH_PROTECTION_DOMAIN: &[u8] = b"sace.branch-protection.v1\0";
const REVIEW_PACKET_DOMAIN: &[u8] = b"sace.review-packet.v1\0";

/// Injective, length-prefixed big-endian canonical binary encoder for SHA-256 digesting.
///
/// Every string and collection is prefixed with its big-endian `u64` byte/item length, and
/// booleans/optionals use explicit 1-byte tags, guaranteeing that distinct structured values
/// never share an encoding.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CanonicalEncoder {
    buf: Vec<u8>,
}

impl CanonicalEncoder {
    /// Start an encoder prefixed with an explicit `domain` separation tag.
    pub fn with_domain(domain: &[u8]) -> Self {
        let mut buf = Vec::with_capacity(domain.len() + 64);
        buf.extend_from_slice(domain);
        Self { buf }
    }

    /// Append a single tag byte.
    pub fn push_u8(&mut self, value: u8) {
        self.buf.push(value);
    }

    /// Append a boolean as a single byte (`0x00` or `0x01`).
    pub fn push_bool(&mut self, value: bool) {
        self.buf.push(u8::from(value));
    }

    /// Append a big-endian 64-bit unsigned integer.
    pub fn push_u64(&mut self, value: u64) {
        self.buf.extend_from_slice(&value.to_be_bytes());
    }

    /// Append a length prefix encoded as a big-endian `u64`.
    pub fn push_len(&mut self, len: usize) {
        self.push_u64(u64::try_from(len).unwrap_or(u64::MAX));
    }

    /// Append a length-prefixed UTF-8 string.
    pub fn push_str(&mut self, value: &str) {
        self.push_len(value.len());
        self.buf.extend_from_slice(value.as_bytes());
    }

    /// Append a tagged optional UTF-8 string (`0x00` for `None`, `0x01` + string for `Some`).
    pub fn push_opt_str(&mut self, value: Option<&str>) {
        match value {
            None => self.push_u8(0),
            Some(text) => {
                self.push_u8(1);
                self.push_str(text);
            }
        }
    }

    /// Consume the encoder and return the canonical byte vector.
    pub fn into_bytes(self) -> Vec<u8> {
        self.buf
    }

    /// Consume the encoder and return the lowercase hex SHA-256 digest of its bytes.
    pub fn finish_sha256(self) -> ReviewDigest {
        sha256_hex(&self.buf)
    }
}

/// Protection rule governing writes, deletions, and review-bound merges for matching refs.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BranchProtection {
    /// Glob pattern matched against ref names (e.g. `"main"`, `"release/*"`).
    pub ref_pattern: String,
    /// When `true`, direct commits/writes to matching refs are rejected.
    #[serde(default)]
    pub forbid_direct_writes: bool,
    /// When `true`, deleting matching refs is rejected.
    #[serde(default)]
    pub forbid_delete: bool,
    /// When `true`, advancing matching refs requires a verified bound [`ReviewPacket`].
    #[serde(default)]
    pub require_bound_review_packet: bool,
}

impl BranchProtection {
    /// Append this rule's injective canonical binary encoding to `encoder`.
    pub fn encode_canonical(&self, encoder: &mut CanonicalEncoder) {
        encoder.push_str(&self.ref_pattern);
        encoder.push_bool(self.forbid_direct_writes);
        encoder.push_bool(self.forbid_delete);
        encoder.push_bool(self.require_bound_review_packet);
    }

    /// Return this single rule's canonical binary encoding.
    pub fn canonical_bytes(&self) -> Vec<u8> {
        let mut encoder = CanonicalEncoder::default();
        self.encode_canonical(&mut encoder);
        encoder.into_bytes()
    }
}

/// Ref-mutating action checked against [`BranchProtection`] rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BranchAction {
    /// Direct write/commit onto the ref without a bound review packet.
    DirectWrite,
    /// Deletion of the ref.
    Delete,
    /// Merge into the ref without a verified bound review packet.
    UnreviewedMerge,
    /// Merge into the ref backed by a verified bound review packet.
    ReviewedMerge,
}

impl fmt::Display for BranchAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DirectWrite => f.write_str("direct_write"),
            Self::Delete => f.write_str("delete"),
            Self::UnreviewedMerge => f.write_str("unreviewed_merge"),
            Self::ReviewedMerge => f.write_str("reviewed_merge"),
        }
    }
}

/// One symbol-level delta included in a [`ReviewPacket`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ChangedSymbolEntry {
    pub symbol_id: SymbolId,
    pub container_id: ContainerId,
    /// Version hash on the target HEAD before the change (`None` for newly created symbols).
    pub before_version_hash: Option<VersionHash>,
    /// Version hash in the candidate snapshot after the change (`None` for deleted symbols).
    pub after_version_hash: Option<VersionHash>,
}

/// One canonically hashed merge-conflict resolution included in a [`ReviewPacket`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ResolvedConflictEntry {
    /// Identifier of the resolved symbol or container.
    pub target_id: String,
    /// Canonical SHA-256 digest of the applied resolution payload.
    pub resolution_digest: ReviewDigest,
}

/// Deterministic, cryptographically hashable review payload binding a proposed merge to exact
/// refs, commits, symbol deltas, conflict resolutions, verification digests, and protection rules.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewPacket {
    pub target_ref: RefName,
    pub target_head: CommitId,
    pub source_ref: RefName,
    pub source_head: CommitId,
    pub merge_base: Option<CommitId>,
    pub changed_symbols: BTreeSet<ChangedSymbolEntry>,
    pub resolved_conflicts: BTreeSet<ResolvedConflictEntry>,
    pub verification_digests: BTreeMap<String, ReviewDigest>,
    pub protection_hash: ReviewDigest,
}

impl ReviewPacket {
    /// Produce the injective, deterministic canonical binary encoding of this packet.
    ///
    /// Format:
    /// - Domain prefix `b"sace.review-packet.v1\0"`
    /// - Length-prefixed UTF-8 strings (`target_ref`, `target_head`, `source_ref`, `source_head`)
    /// - Tagged optional string (`merge_base`: `0x00` or `0x01` + string)
    /// - Big-endian `u64` count + canonically ordered `changed_symbols`
    /// - Big-endian `u64` count + canonically ordered `resolved_conflicts`
    /// - Big-endian `u64` count + canonically ordered `verification_digests` `(name, digest)` pairs
    /// - Length-prefixed UTF-8 `protection_hash`
    pub fn canonical_bytes(&self) -> Vec<u8> {
        let mut enc = CanonicalEncoder::with_domain(REVIEW_PACKET_DOMAIN);
        enc.push_str(&self.target_ref);
        enc.push_str(&self.target_head);
        enc.push_str(&self.source_ref);
        enc.push_str(&self.source_head);
        enc.push_opt_str(self.merge_base.as_deref());

        enc.push_len(self.changed_symbols.len());
        for entry in &self.changed_symbols {
            enc.push_str(&entry.symbol_id);
            enc.push_str(&entry.container_id);
            enc.push_opt_str(entry.before_version_hash.as_deref());
            enc.push_opt_str(entry.after_version_hash.as_deref());
        }

        enc.push_len(self.resolved_conflicts.len());
        for entry in &self.resolved_conflicts {
            enc.push_str(&entry.target_id);
            enc.push_str(&entry.resolution_digest);
        }

        enc.push_len(self.verification_digests.len());
        for (check_name, check_digest) in &self.verification_digests {
            enc.push_str(check_name);
            enc.push_str(check_digest);
        }

        enc.push_str(&self.protection_hash);
        enc.into_bytes()
    }

    /// Compute the deterministic lowercase hex SHA-256 digest of [`Self::canonical_bytes`].
    pub fn digest(&self) -> ReviewDigest {
        sha256_hex(&self.canonical_bytes())
    }
}

/// Proposed merge carrying its canonical [`ReviewPacket`] and precomputed SHA-256 digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeProposal {
    pub proposal_id: ProposalId,
    pub packet: ReviewPacket,
    pub digest: ReviewDigest,
}

impl MergeProposal {
    /// Construct a new proposal with its digest computed from `packet.digest()`.
    pub fn new(proposal_id: impl Into<ProposalId>, packet: ReviewPacket) -> Self {
        let digest = packet.digest();
        Self {
            proposal_id: proposal_id.into(),
            packet,
            digest,
        }
    }

    /// Verify that `self.digest` still matches `self.packet.digest()`.
    pub fn verify_digest(&self) -> Result<(), ReviewApprovalError> {
        let actual_digest = self.packet.digest();
        if self.digest == actual_digest {
            Ok(())
        } else {
            Err(ReviewApprovalError::StaleReview {
                expected_digest: self.digest.clone(),
                actual_digest,
            })
        }
    }
}

/// Errors returned when enforcing branch protection or verifying a bound review approval.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReviewApprovalError {
    /// The review packet or underlying protection policy drifted from the approved digest.
    StaleReview {
        expected_digest: ReviewDigest,
        actual_digest: ReviewDigest,
    },
    /// The target ref moved away from the compare-and-swap expected HEAD commit.
    HeadMoved {
        expected_head: CommitId,
        actual_head: CommitId,
    },
    /// A [`BranchProtection`] rule forbids the attempted action on the target ref.
    ProtectedRefViolation {
        ref_name: RefName,
        rule_pattern: String,
        action: BranchAction,
        reason: String,
    },
    /// The caller lacks administrator authority to approve a bound review packet.
    UnauthorizedApprover,
}

impl fmt::Display for ReviewApprovalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StaleReview {
                expected_digest,
                actual_digest,
            } => write!(
                f,
                "stale review packet: expected digest `{expected_digest}`, got `{actual_digest}`"
            ),
            Self::HeadMoved {
                expected_head,
                actual_head,
            } => write!(
                f,
                "target ref HEAD moved: expected `{expected_head}`, actual `{actual_head}`"
            ),
            Self::ProtectedRefViolation {
                ref_name,
                rule_pattern,
                action,
                reason,
            } => write!(
                f,
                "protected ref `{ref_name}` (rule `{rule_pattern}`) denies `{action}`: {reason}"
            ),
            Self::UnauthorizedApprover => {
                f.write_str("unauthorized approver: administrator role is required")
            }
        }
    }
}

impl std::error::Error for ReviewApprovalError {}

/// Produce the canonical binary encoding of a set of [`BranchProtection`] rules.
///
/// Rules are deduplicated and canonically sorted before encoding so rule declaration order
/// never affects the digest.
pub fn canonical_protection_bytes(rules: &[BranchProtection]) -> Vec<u8> {
    let canonical: BTreeSet<&BranchProtection> = rules.iter().collect();
    let mut enc = CanonicalEncoder::with_domain(BRANCH_PROTECTION_DOMAIN);
    enc.push_len(canonical.len());
    for rule in canonical {
        rule.encode_canonical(&mut enc);
    }
    enc.into_bytes()
}

/// Compute the deterministic lowercase hex SHA-256 digest of a slice of [`BranchProtection`] rules.
pub fn canonical_protection_hash(rules: &[BranchProtection]) -> ReviewDigest {
    sha256_hex(&canonical_protection_bytes(rules))
}
