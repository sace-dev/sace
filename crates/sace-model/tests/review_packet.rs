//! Canonical encoding and digest determinism tests for `sace_model::review_packet` (issue #25).

use sace_model::{
    BranchAction, BranchProtection, ChangedSymbolEntry, MergeProposal, ResolvedConflictEntry,
    ReviewApprovalError, ReviewPacket, canonical_protection_bytes, canonical_protection_hash,
    sha256_hex,
};
use std::collections::{BTreeMap, BTreeSet};

fn sample_rules_forward() -> Vec<BranchProtection> {
    vec![
        BranchProtection {
            ref_pattern: "main".to_string(),
            forbid_direct_writes: true,
            forbid_delete: true,
            require_bound_review_packet: true,
        },
        BranchProtection {
            ref_pattern: "release/*".to_string(),
            forbid_direct_writes: true,
            forbid_delete: true,
            require_bound_review_packet: false,
        },
    ]
}

fn sample_packet() -> ReviewPacket {
    let mut changed_symbols = BTreeSet::new();
    changed_symbols.insert(ChangedSymbolEntry {
        symbol_id: "sym_alpha".to_string(),
        container_id: "ctr_a".to_string(),
        before_version_hash: Some("v1_a".to_string()),
        after_version_hash: Some("v2_a".to_string()),
    });
    changed_symbols.insert(ChangedSymbolEntry {
        symbol_id: "sym_beta".to_string(),
        container_id: "ctr_b".to_string(),
        before_version_hash: None,
        after_version_hash: Some("v1_b".to_string()),
    });

    let mut resolved_conflicts = BTreeSet::new();
    resolved_conflicts.insert(ResolvedConflictEntry {
        target_id: "sym_alpha".to_string(),
        resolution_digest: sha256_hex(b"res_alpha"),
    });
    resolved_conflicts.insert(ResolvedConflictEntry {
        target_id: "ctr_b".to_string(),
        resolution_digest: sha256_hex(b"res_ctr_b"),
    });

    let mut verification_digests = BTreeMap::new();
    verification_digests.insert("unit_tests".to_string(), sha256_hex(b"ok_tests"));
    verification_digests.insert("lint".to_string(), sha256_hex(b"ok_lint"));

    ReviewPacket {
        target_ref: "main".to_string(),
        target_head: "commit_target_1".to_string(),
        source_ref: "feat/review".to_string(),
        source_head: "commit_source_9".to_string(),
        merge_base: Some("commit_base_0".to_string()),
        changed_symbols,
        resolved_conflicts,
        verification_digests,
        protection_hash: canonical_protection_hash(&sample_rules_forward()),
    }
}

#[test]
fn review_packet_digest_is_deterministic_across_map_set_and_rule_orders() {
    let pkt_forward = sample_packet();

    // Insert every set, map, and protection rule in reverse order (plus a duplicate rule).
    let mut changed_rev = BTreeSet::new();
    changed_rev.insert(ChangedSymbolEntry {
        symbol_id: "sym_beta".to_string(),
        container_id: "ctr_b".to_string(),
        before_version_hash: None,
        after_version_hash: Some("v1_b".to_string()),
    });
    changed_rev.insert(ChangedSymbolEntry {
        symbol_id: "sym_alpha".to_string(),
        container_id: "ctr_a".to_string(),
        before_version_hash: Some("v1_a".to_string()),
        after_version_hash: Some("v2_a".to_string()),
    });

    let mut conflicts_rev = BTreeSet::new();
    conflicts_rev.insert(ResolvedConflictEntry {
        target_id: "ctr_b".to_string(),
        resolution_digest: sha256_hex(b"res_ctr_b"),
    });
    conflicts_rev.insert(ResolvedConflictEntry {
        target_id: "sym_alpha".to_string(),
        resolution_digest: sha256_hex(b"res_alpha"),
    });

    let mut checks_rev = BTreeMap::new();
    checks_rev.insert("lint".to_string(), sha256_hex(b"ok_lint"));
    checks_rev.insert("unit_tests".to_string(), sha256_hex(b"ok_tests"));

    let mut rules_rev = sample_rules_forward();
    rules_rev.reverse();
    rules_rev.push(rules_rev[0].clone());

    let pkt_reverse = ReviewPacket {
        target_ref: "main".to_string(),
        target_head: "commit_target_1".to_string(),
        source_ref: "feat/review".to_string(),
        source_head: "commit_source_9".to_string(),
        merge_base: Some("commit_base_0".to_string()),
        changed_symbols: changed_rev,
        resolved_conflicts: conflicts_rev,
        verification_digests: checks_rev,
        protection_hash: canonical_protection_hash(&rules_rev),
    };

    assert_eq!(pkt_forward.canonical_bytes(), pkt_reverse.canonical_bytes());
    assert_eq!(pkt_forward.digest(), pkt_reverse.digest());
    assert_eq!(pkt_forward.digest().len(), 64);
    assert_eq!(
        pkt_forward.digest(),
        sha256_hex(&pkt_forward.canonical_bytes())
    );
}

#[test]
fn review_packet_canonical_encoding_is_length_prefixed_and_injective() {
    // Adjacent string boundary ambiguity ("ab", "c") vs ("a", "bc") must produce distinct bytes.
    let mut p1 = sample_packet();
    p1.target_ref = "ab".to_string();
    p1.target_head = "c".to_string();

    let mut p2 = sample_packet();
    p2.target_ref = "a".to_string();
    p2.target_head = "bc".to_string();

    assert_ne!(p1.canonical_bytes(), p2.canonical_bytes());
    assert_ne!(p1.digest(), p2.digest());

    // Optional tag must distinguish None from Some("").
    let mut p_none = sample_packet();
    p_none.merge_base = None;

    let mut p_empty = sample_packet();
    p_empty.merge_base = Some(String::new());

    assert_ne!(p_none.canonical_bytes(), p_empty.canonical_bytes());
    assert_ne!(p_none.digest(), p_empty.digest());

    // Domain separation prefix must appear explicitly at the start of canonical bytes.
    assert!(p1.canonical_bytes().starts_with(b"sace.review-packet.v1\0"));
    assert!(
        canonical_protection_bytes(&sample_rules_forward())
            .starts_with(b"sace.branch-protection.v1\0")
    );
}

#[test]
fn review_packet_one_byte_drift_in_any_field_changes_digest() {
    let base = sample_packet();
    let base_digest = base.digest();

    let mut variants = Vec::new();

    let mut v = base.clone();
    v.target_ref = "maim".to_string();
    variants.push(("target_ref", v));

    let mut v = base.clone();
    v.target_head = "commit_target_2".to_string();
    variants.push(("target_head", v));

    let mut v = base.clone();
    v.source_ref = "feat/reviev".to_string();
    variants.push(("source_ref", v));

    let mut v = base.clone();
    v.source_head = "commit_source_8".to_string();
    variants.push(("source_head", v));

    let mut v = base.clone();
    v.merge_base = Some("commit_base_1".to_string());
    variants.push(("merge_base", v));

    let mut v = base.clone();
    v.changed_symbols.insert(ChangedSymbolEntry {
        symbol_id: "sym_gamma".to_string(),
        container_id: "ctr_a".to_string(),
        before_version_hash: None,
        after_version_hash: Some("v1_g".to_string()),
    });
    variants.push(("changed_symbols", v));

    let mut v = base.clone();
    v.resolved_conflicts.insert(ResolvedConflictEntry {
        target_id: "sym_gamma".to_string(),
        resolution_digest: sha256_hex(b"res_gamma"),
    });
    variants.push(("resolved_conflicts", v));

    let mut v = base.clone();
    v.verification_digests
        .insert("lint".to_string(), sha256_hex(b"ok_linT"));
    variants.push(("verification_digests", v));

    let mut rules_mutated = sample_rules_forward();
    rules_mutated[1].require_bound_review_packet = true;
    let mut v = base.clone();
    v.protection_hash = canonical_protection_hash(&rules_mutated);
    variants.push(("protection_hash", v));

    for (field, mutated) in variants {
        assert_ne!(
            mutated.digest(),
            base_digest,
            "mutating `{field}` must change the SHA-256 review packet digest"
        );
    }
}

#[test]
fn review_packet_merge_proposal_detects_tampering_and_roundtrips_json() {
    let packet = sample_packet();
    let proposal = MergeProposal::new("prop_001", packet);
    assert_eq!(proposal.verify_digest(), Ok(()));

    let json = serde_json::to_string(&proposal).unwrap();
    let decoded: MergeProposal = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded, proposal);
    assert_eq!(decoded.verify_digest(), Ok(()));

    let mut tampered = proposal.clone();
    tampered.packet.source_head.push('x');
    let err = tampered.verify_digest().unwrap_err();
    assert_eq!(
        err,
        ReviewApprovalError::StaleReview {
            expected_digest: proposal.digest,
            actual_digest: tampered.packet.digest(),
        }
    );
    assert!(err.to_string().contains("stale review packet"));

    let protected_err = ReviewApprovalError::ProtectedRefViolation {
        ref_name: "main".to_string(),
        rule_pattern: "main".to_string(),
        action: BranchAction::DirectWrite,
        reason: "direct writes are forbidden".to_string(),
    };
    assert!(protected_err.to_string().contains("direct_write"));
    assert!(
        ReviewApprovalError::UnauthorizedApprover
            .to_string()
            .contains("unauthorized approver")
    );
}
