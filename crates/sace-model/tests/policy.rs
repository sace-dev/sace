//! Serde round-trip and validation tests for policy boundary rules in `sace-model`.

use sace_model::{AllowOnlyRule, ForbidImportRule, RepoPolicy, SealInboundRule};

#[test]
fn policy_forbid_import_rule_exclude_defaults_and_round_trips() {
    let legacy: ForbidImportRule =
        serde_json::from_str(r#"{"id":"storage-boundary","from":["core/**"],"to":["rusqlite"]}"#)
            .expect("legacy ForbidImportRule without exclude deserializes");
    assert!(legacy.exclude.is_empty());

    let encoded_legacy = serde_json::to_value(&legacy).expect("serialize legacy rule");
    assert!(encoded_legacy.get("exclude").is_none());

    let with_exclude = ForbidImportRule {
        id: "storage-boundary".into(),
        from: vec!["core/**".into()],
        exclude: vec!["**/tests/**".into()],
        to: vec!["rusqlite".into(), "zstd".into()],
    };
    let json = serde_json::to_string(&with_exclude).expect("serialize rule with exclude");
    let decoded: ForbidImportRule =
        serde_json::from_str(&json).expect("deserialize rule with exclude");
    assert_eq!(decoded, with_exclude);
}

#[test]
fn policy_allow_only_and_seal_inbound_rules_round_trip() {
    let policy = RepoPolicy {
        forbid_imports: vec![ForbidImportRule {
            id: "forbid-db".into(),
            from: vec!["src/ui/**".into()],
            exclude: vec!["src/ui/tests/**".into()],
            to: vec!["db::".into()],
        }],
        allow_only: vec![
            AllowOnlyRule {
                id: "model-pure".into(),
                from: vec!["crates/sace-model/**".into()],
                allow: vec!["serde".into(), "sha2".into()],
                exclude: vec!["crates/sace-model/tests/**".into()],
                reason: Some("zero I/O data model".into()),
            },
            AllowOnlyRule {
                id: "minimal-allow".into(),
                from: vec!["src/pure/**".into()],
                allow: vec!["core".into()],
                exclude: Vec::new(),
                reason: None,
            },
        ],
        seal_inbound_to: vec![
            SealInboundRule {
                id: "seal-storage".into(),
                target: vec!["crates/sace-store-sqlite/**".into()],
                allow_from: vec!["crates/sace-server/**".into()],
                exclude: vec!["**/tests/**".into()],
                reason: Some("storage adapter boundary".into()),
            },
            SealInboundRule {
                id: "minimal-seal".into(),
                target: vec!["internal::".into()],
                allow_from: vec!["src/facade/**".into()],
                exclude: Vec::new(),
                reason: None,
            },
        ],
        ..RepoPolicy::default()
    };

    let value = serde_json::to_value(&policy).expect("serialize RepoPolicy");
    assert!(value["allow_only"][1].get("exclude").is_none());
    assert!(value["allow_only"][1].get("reason").is_none());
    assert!(value["seal_inbound_to"][1].get("exclude").is_none());
    assert!(value["seal_inbound_to"][1].get("reason").is_none());

    let decoded: RepoPolicy = serde_json::from_value(value).expect("deserialize RepoPolicy");
    assert_eq!(decoded, policy);
}

#[test]
fn policy_defaults_omit_empty_boundary_lists_and_reject_unknown_fields() {
    let default_json = serde_json::to_value(RepoPolicy::default()).expect("serialize default");
    assert!(default_json.get("allow_only").is_none());
    assert!(default_json.get("seal_inbound_to").is_none());

    assert!(
        serde_json::from_str::<AllowOnlyRule>(
            r#"{"id":"r","from":["a/**"],"allow":["b"],"unknown":1}"#
        )
        .is_err()
    );
    assert!(
        serde_json::from_str::<SealInboundRule>(
            r#"{"id":"r","target":["a"],"allow_from":["b/**"],"unknown":1}"#
        )
        .is_err()
    );
    assert!(
        serde_json::from_str::<ForbidImportRule>(
            r#"{"id":"r","from":["a/**"],"to":["b"],"unknown":1}"#
        )
        .is_err()
    );
}
