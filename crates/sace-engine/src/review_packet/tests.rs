use super::{
    ReviewPacketInput, canonical_resolution_digest, check_branch_protection,
    compute_merge_proposal, compute_review_packet, verify_bound_approval,
};
use crate::merge::MergeResolution;
use sace_model::{
    BranchAction, BranchProtection, Container, Contract, DepOrderEntry, ReviewApprovalError,
    Snapshot, SymbolVersion, sha256_hex,
};
use std::collections::{BTreeMap, BTreeSet};

fn make_symbol(id: &str, container: &str, body: &str, alive: bool) -> SymbolVersion {
    let mut sv = SymbolVersion {
        symbol_id: id.to_string(),
        alive,
        language: "lang".to_string(),
        kind: "function".to_string(),
        display_name: id.to_string(),
        namespace: "val".to_string(),
        container_id: container.to_string(),
        parent_id: None,
        visibility: "pub".to_string(),
        body: body.to_string(),
        doc: String::new(),
        contract: Contract::new("lang", id),
        refs: BTreeSet::new(),
        order_rank: 1,
        body_hash: String::new(),
        version_hash: String::new(),
        body_commit: "c0".to_string(),
        meta_commit: "c0".to_string(),
        last_commit: "c0".to_string(),
        sym_ver: 1,
        source_line: None,
    };
    sv.rehash();
    sv
}

fn make_snapshot(specs: &[(&str, &str, &str, bool)]) -> Snapshot {
    let mut symbols = BTreeMap::new();
    let mut containers: BTreeMap<String, Container> = BTreeMap::new();
    for &(id, ctr_id, body, alive) in specs {
        let sv = make_symbol(id, ctr_id, body, alive);
        symbols.insert(id.to_string(), sv);
        let ctr = containers.entry(ctr_id.to_string()).or_insert_with(|| {
            Container::new(ctr_id, "lang", "module", format!("{ctr_id}.mod"), false)
        });
        if alive {
            ctr.members.push(id.to_string());
        }
    }
    for ctr in containers.values_mut() {
        ctr.members.sort();
        ctr.rehash();
    }
    Snapshot::from_maps(symbols, containers)
}

fn default_rules() -> Vec<BranchProtection> {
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

#[test]
fn compute_review_packet_is_deterministic_across_insertion_orders() {
    let target_fwd = make_snapshot(&[
        ("sym_a", "ctr_1", "body_a_v1", true),
        ("sym_b", "ctr_1", "body_b_v1", true),
        ("sym_del", "ctr_2", "body_del_v1", true),
        ("sym_dead", "ctr_2", "old_dead", false),
    ]);
    let candidate_fwd = make_snapshot(&[
        ("sym_a", "ctr_1", "body_a_v2", true),
        ("sym_b", "ctr_1", "body_b_v1", true),
        ("sym_del", "ctr_2", "body_del_v1", false),
        ("sym_new", "ctr_2", "body_new_v1", true),
        ("sym_dead", "ctr_2", "old_dead", false),
    ]);

    let target_rev = make_snapshot(&[
        ("sym_dead", "ctr_2", "old_dead", false),
        ("sym_del", "ctr_2", "body_del_v1", true),
        ("sym_b", "ctr_1", "body_b_v1", true),
        ("sym_a", "ctr_1", "body_a_v1", true),
    ]);
    let candidate_rev = make_snapshot(&[
        ("sym_dead", "ctr_2", "old_dead", false),
        ("sym_new", "ctr_2", "body_new_v1", true),
        ("sym_del", "ctr_2", "body_del_v1", false),
        ("sym_b", "ctr_1", "body_b_v1", true),
        ("sym_a", "ctr_1", "body_a_v2", true),
    ]);

    let mut res_fwd = BTreeMap::new();
    res_fwd.insert(
        "sym_a".to_string(),
        MergeResolution::Body("resolved_a".into()),
    );
    res_fwd.insert("sym_del".to_string(), MergeResolution::Delete);

    let mut res_rev = BTreeMap::new();
    res_rev.insert("sym_del".to_string(), MergeResolution::Delete);
    res_rev.insert(
        "sym_a".to_string(),
        MergeResolution::Body("resolved_a".into()),
    );

    let mut checks_fwd = BTreeMap::new();
    checks_fwd.insert("ci_unit".to_string(), sha256_hex(b"pass_unit"));
    checks_fwd.insert("ci_arch".to_string(), sha256_hex(b"pass_arch"));

    let mut checks_rev = BTreeMap::new();
    checks_rev.insert("ci_arch".to_string(), sha256_hex(b"pass_arch"));
    checks_rev.insert("ci_unit".to_string(), sha256_hex(b"pass_unit"));

    let rules_fwd = default_rules();
    let mut rules_rev = default_rules();
    rules_rev.reverse();

    let p_fwd = compute_merge_proposal(
        "prop_1",
        &ReviewPacketInput {
            target_ref: "main",
            target_head: "head_1",
            source_ref: "feat/x",
            source_head: "src_9",
            merge_base: Some("base_0"),
            target_snapshot: &target_fwd,
            candidate_snapshot: &candidate_fwd,
            resolutions: &res_fwd,
            verification_digests: &checks_fwd,
            protection_rules: &rules_fwd,
        },
    );
    let p_rev = compute_merge_proposal(
        "prop_1",
        &ReviewPacketInput {
            target_ref: "main",
            target_head: "head_1",
            source_ref: "feat/x",
            source_head: "src_9",
            merge_base: Some("base_0"),
            target_snapshot: &target_rev,
            candidate_snapshot: &candidate_rev,
            resolutions: &res_rev,
            verification_digests: &checks_rev,
            protection_rules: &rules_rev,
        },
    );

    assert_eq!(p_fwd.packet, p_rev.packet);
    assert_eq!(p_fwd.digest, p_rev.digest);
    let ids: Vec<&str> = p_fwd
        .packet
        .changed_symbols
        .iter()
        .map(|e| e.symbol_id.as_str())
        .collect();
    assert_eq!(ids, vec!["sym_a", "sym_del", "sym_new"]);
}

#[test]
fn canonical_resolution_digest_is_injective_across_variants_and_boundaries() {
    let digests = [
        canonical_resolution_digest(&MergeResolution::Body("x".into())),
        canonical_resolution_digest(&MergeResolution::Delete),
        canonical_resolution_digest(&MergeResolution::Container {
            external_imports: None,
            dep_order: None,
        }),
        canonical_resolution_digest(&MergeResolution::Container {
            external_imports: Some(Vec::new()),
            dep_order: None,
        }),
        canonical_resolution_digest(&MergeResolution::Container {
            external_imports: Some(vec!["ab".into(), "c".into()]),
            dep_order: None,
        }),
        canonical_resolution_digest(&MergeResolution::Container {
            external_imports: Some(vec!["a".into(), "bc".into()]),
            dep_order: None,
        }),
        canonical_resolution_digest(&MergeResolution::Container {
            external_imports: None,
            dep_order: Some(vec![DepOrderEntry {
                container_id: "ctr_1".into(),
                side_effect_only: false,
            }]),
        }),
        canonical_resolution_digest(&MergeResolution::Container {
            external_imports: None,
            dep_order: Some(vec![DepOrderEntry {
                container_id: "ctr_1".into(),
                side_effect_only: true,
            }]),
        }),
    ];
    let unique: BTreeSet<&str> = digests.iter().map(String::as_str).collect();
    assert_eq!(unique.len(), digests.len());
}

#[test]
fn verify_bound_approval_accepts_valid_admin_approval() {
    let target = make_snapshot(&[("sym_a", "ctr_1", "v1", true)]);
    let candidate = make_snapshot(&[("sym_a", "ctr_1", "v2", true)]);
    let resolutions = BTreeMap::new();
    let checks = BTreeMap::from([("tests".to_string(), sha256_hex(b"green"))]);
    let rules = default_rules();

    let proposal = compute_merge_proposal(
        "prop_ok",
        &ReviewPacketInput {
            target_ref: "main",
            target_head: "commit_100",
            source_ref: "feat/ok",
            source_head: "commit_200",
            merge_base: Some("commit_050"),
            target_snapshot: &target,
            candidate_snapshot: &candidate,
            resolutions: &resolutions,
            verification_digests: &checks,
            protection_rules: &rules,
        },
    );

    let result = verify_bound_approval(
        &proposal,
        &proposal.digest,
        "commit_100",
        "commit_100",
        &proposal.digest,
        true,
    );
    assert_eq!(result, Ok(()));
}

#[test]
fn verify_bound_approval_rejects_one_byte_drift_in_packet_or_policy() {
    let target = make_snapshot(&[("sym_a", "ctr_1", "v1", true)]);
    let candidate = make_snapshot(&[("sym_a", "ctr_1", "v2", true)]);
    let candidate_drifted = make_snapshot(&[("sym_a", "ctr_1", "v3", true)]);
    let resolutions = BTreeMap::new();
    let checks = BTreeMap::from([("tests".to_string(), sha256_hex(b"green"))]);
    let rules = default_rules();

    let input = ReviewPacketInput {
        target_ref: "main",
        target_head: "commit_100",
        source_ref: "feat/ok",
        source_head: "commit_200",
        merge_base: Some("commit_050"),
        target_snapshot: &target,
        candidate_snapshot: &candidate,
        resolutions: &resolutions,
        verification_digests: &checks,
        protection_rules: &rules,
    };
    let proposal = compute_merge_proposal("prop_drift", &input);

    // 1. 1-byte drift in candidate symbol body -> StaleReview.
    let drifted_packet = compute_review_packet(&ReviewPacketInput {
        candidate_snapshot: &candidate_drifted,
        ..input.clone()
    });
    let err = verify_bound_approval(
        &proposal,
        &proposal.digest,
        "commit_100",
        "commit_100",
        &drifted_packet.digest(),
        true,
    )
    .unwrap_err();
    assert_eq!(
        err,
        ReviewApprovalError::StaleReview {
            expected_digest: proposal.digest.clone(),
            actual_digest: drifted_packet.digest(),
        }
    );

    // 2. 1-bit drift in BranchProtection policy -> StaleReview.
    let mut drifted_rules = default_rules();
    drifted_rules[1].forbid_delete = false;
    let policy_drifted_packet = compute_review_packet(&ReviewPacketInput {
        protection_rules: &drifted_rules,
        ..input
    });
    let err = verify_bound_approval(
        &proposal,
        &proposal.digest,
        "commit_100",
        "commit_100",
        &policy_drifted_packet.digest(),
        true,
    )
    .unwrap_err();
    assert_eq!(
        err,
        ReviewApprovalError::StaleReview {
            expected_digest: proposal.digest.clone(),
            actual_digest: policy_drifted_packet.digest(),
        }
    );

    // 3. 1-character drift in caller-supplied packet_digest -> StaleReview.
    let mut bad_digest = proposal.digest.clone();
    let replacement = if bad_digest.ends_with('0') { '1' } else { '0' };
    bad_digest.pop();
    bad_digest.push(replacement);
    let err = verify_bound_approval(
        &proposal,
        &bad_digest,
        "commit_100",
        "commit_100",
        &proposal.digest,
        true,
    )
    .unwrap_err();
    assert_eq!(
        err,
        ReviewApprovalError::StaleReview {
            expected_digest: bad_digest,
            actual_digest: proposal.digest.clone(),
        }
    );

    // 4. 1-byte tamper inside proposal.packet after creation -> StaleReview.
    let mut tampered = proposal.clone();
    tampered.packet.source_head = "commit_201".to_string();
    let err = verify_bound_approval(
        &tampered,
        &proposal.digest,
        "commit_100",
        "commit_100",
        &proposal.digest,
        true,
    )
    .unwrap_err();
    assert_eq!(
        err,
        ReviewApprovalError::StaleReview {
            expected_digest: proposal.digest,
            actual_digest: tampered.packet.digest(),
        }
    );
}

#[test]
fn verify_bound_approval_rejects_head_moved_and_non_admin() {
    let target = make_snapshot(&[("sym_a", "ctr_1", "v1", true)]);
    let candidate = make_snapshot(&[("sym_a", "ctr_1", "v2", true)]);
    let resolutions = BTreeMap::new();
    let checks = BTreeMap::new();
    let rules = default_rules();

    let proposal = compute_merge_proposal(
        "prop_cas",
        &ReviewPacketInput {
            target_ref: "main",
            target_head: "commit_100",
            source_ref: "feat/cas",
            source_head: "commit_200",
            merge_base: Some("commit_050"),
            target_snapshot: &target,
            candidate_snapshot: &candidate,
            resolutions: &resolutions,
            verification_digests: &checks,
            protection_rules: &rules,
        },
    );

    // Non-admin is always refused, even when all digests and heads match.
    let err = verify_bound_approval(
        &proposal,
        &proposal.digest,
        "commit_100",
        "commit_100",
        &proposal.digest,
        false,
    )
    .unwrap_err();
    assert_eq!(err, ReviewApprovalError::UnauthorizedApprover);

    // CAS mismatch: target ref moved since expected_head.
    let err = verify_bound_approval(
        &proposal,
        &proposal.digest,
        "commit_100",
        "commit_101",
        &proposal.digest,
        true,
    )
    .unwrap_err();
    assert_eq!(
        err,
        ReviewApprovalError::HeadMoved {
            expected_head: "commit_100".to_string(),
            actual_head: "commit_101".to_string(),
        }
    );

    // Proposal was built against an older HEAD than expected_head/current_head.
    let err = verify_bound_approval(
        &proposal,
        &proposal.digest,
        "commit_101",
        "commit_101",
        &proposal.digest,
        true,
    )
    .unwrap_err();
    assert_eq!(
        err,
        ReviewApprovalError::HeadMoved {
            expected_head: "commit_100".to_string(),
            actual_head: "commit_101".to_string(),
        }
    );
}

#[test]
fn check_branch_protection_enforces_direct_writes_delete_and_bound_review() {
    let rules = default_rules();

    for action in [
        BranchAction::DirectWrite,
        BranchAction::Delete,
        BranchAction::UnreviewedMerge,
    ] {
        let err = check_branch_protection(&rules, "main", action).unwrap_err();
        assert!(
            matches!(
                err,
                ReviewApprovalError::ProtectedRefViolation {
                    ref ref_name,
                    ref rule_pattern,
                    action: denied_action,
                    ..
                } if ref_name == "main" && rule_pattern == "main" && denied_action == action
            ),
            "expected ProtectedRefViolation for {action}, got {err:?}"
        );
    }
    assert_eq!(
        check_branch_protection(&rules, "main", BranchAction::ReviewedMerge),
        Ok(())
    );

    // Path normalization bypass attempts (`./main`, `main/`) remain blocked.
    assert!(matches!(
        check_branch_protection(&rules, "./main", BranchAction::DirectWrite),
        Err(ReviewApprovalError::ProtectedRefViolation { .. })
    ));
    assert!(matches!(
        check_branch_protection(&rules, "main/", BranchAction::Delete),
        Err(ReviewApprovalError::ProtectedRefViolation { .. })
    ));

    // `release/*` forbids direct writes and delete, while allowing unreviewed merge.
    assert!(matches!(
        check_branch_protection(&rules, "release/v1.0", BranchAction::DirectWrite),
        Err(ReviewApprovalError::ProtectedRefViolation { .. })
    ));
    assert!(matches!(
        check_branch_protection(&rules, "release/v1.0", BranchAction::Delete),
        Err(ReviewApprovalError::ProtectedRefViolation { .. })
    ));
    assert_eq!(
        check_branch_protection(&rules, "release/v1.0", BranchAction::UnreviewedMerge),
        Ok(())
    );

    // require_bound_review_packet alone still blocks direct writes and unreviewed merges.
    let review_only = vec![BranchProtection {
        ref_pattern: "staging".to_string(),
        forbid_direct_writes: false,
        forbid_delete: false,
        require_bound_review_packet: true,
    }];
    assert!(matches!(
        check_branch_protection(&review_only, "staging", BranchAction::DirectWrite),
        Err(ReviewApprovalError::ProtectedRefViolation { .. })
    ));
    assert!(matches!(
        check_branch_protection(&review_only, "staging", BranchAction::UnreviewedMerge),
        Err(ReviewApprovalError::ProtectedRefViolation { .. })
    ));
    assert_eq!(
        check_branch_protection(&review_only, "staging", BranchAction::Delete),
        Ok(())
    );
    assert_eq!(
        check_branch_protection(&review_only, "staging", BranchAction::ReviewedMerge),
        Ok(())
    );

    // Unprotected feature refs and non-matching siblings (`main2`) are allowed.
    for action in [
        BranchAction::DirectWrite,
        BranchAction::Delete,
        BranchAction::UnreviewedMerge,
        BranchAction::ReviewedMerge,
    ] {
        assert_eq!(
            check_branch_protection(&rules, "feat/scratch", action),
            Ok(())
        );
    }
    assert_eq!(
        check_branch_protection(&rules, "main2", BranchAction::DirectWrite),
        Ok(())
    );
}
