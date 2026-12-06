//! Unit tests for `[policy]` boundary rule TOML parsing and validation.

use super::super::RepoConfig;
use sace_model::{AllowOnlyRule, ForbidImportRule, SealInboundRule};

fn assert_policy_issue(text: &str, key: &str, needle: &str) {
    let issues = RepoConfig::parse(text).expect_err("expected config validation failure");
    assert!(
        issues
            .iter()
            .any(|issue| issue.key == key && issue.message.contains(needle)),
        "expected issue ({key}, containing {needle:?}), got: {issues:?}"
    );
}

#[test]
fn parses_forbid_import_exclude_allow_only_and_seal_inbound_to() {
    let config = RepoConfig::parse(
        r#"
[[policy.forbid_import]]
id = "engine-storage-boundary"
from = ["crates/sace-engine/**"]
exclude = ["**/tests/**", "crates/sace-engine/src/test_support.rs"]
to = ["rusqlite", "zstd"]

[[policy.allow_only]]
id = "model-purity"
from = ["crates/sace-model/**"]
allow = ["serde", "serde_json", "sha2", "std"]
exclude = ["crates/sace-model/tests/**"]
reason = "sace-model must stay pure and language-agnostic"

[[policy.seal_inbound_to]]
id = "seal-sqlite"
target = ["crates/sace-store-sqlite/**", "sace_store_sqlite"]
allow_from = ["crates/sace-server/**", "crates/sace-sim/**"]
exclude = ["**/tests/**"]
reason = "only host crates may open SQLite storage"
"#,
    )
    .expect("valid boundary policy rules");

    assert_eq!(
        config.policy.forbid_imports,
        vec![ForbidImportRule {
            id: "engine-storage-boundary".into(),
            from: vec!["crates/sace-engine/**".into()],
            exclude: vec![
                "**/tests/**".into(),
                "crates/sace-engine/src/test_support.rs".into(),
            ],
            to: vec!["rusqlite".into(), "zstd".into()],
        }]
    );
    assert_eq!(
        config.policy.allow_only,
        vec![AllowOnlyRule {
            id: "model-purity".into(),
            from: vec!["crates/sace-model/**".into()],
            allow: vec![
                "serde".into(),
                "serde_json".into(),
                "sha2".into(),
                "std".into(),
            ],
            exclude: vec!["crates/sace-model/tests/**".into()],
            reason: Some("sace-model must stay pure and language-agnostic".into()),
        }]
    );
    assert_eq!(
        config.policy.seal_inbound_to,
        vec![SealInboundRule {
            id: "seal-sqlite".into(),
            target: vec![
                "crates/sace-store-sqlite/**".into(),
                "sace_store_sqlite".into(),
            ],
            allow_from: vec!["crates/sace-server/**".into(), "crates/sace-sim/**".into(),],
            exclude: vec!["**/tests/**".into()],
            reason: Some("only host crates may open SQLite storage".into()),
        }]
    );
}

#[test]
fn boundary_rule_optional_fields_default_cleanly() {
    let config = RepoConfig::parse(
        r#"
[[policy.forbid_import]]
id = "no-db"
from = ["src/domain/**"]
to = ["db::"]

[[policy.allow_only]]
id = "domain-allow"
from = ["src/domain/**"]
allow = ["std", "App\\Domain"]

[[policy.seal_inbound_to]]
id = "seal-infra"
target = ["App\\Infrastructure"]
allow_from = ["app/Bootstrap/**"]
"#,
    )
    .expect("minimal valid boundary rules");

    assert!(config.policy.forbid_imports[0].exclude.is_empty());
    assert!(config.policy.allow_only[0].exclude.is_empty());
    assert_eq!(config.policy.allow_only[0].reason, None);
    assert!(config.policy.seal_inbound_to[0].exclude.is_empty());
    assert_eq!(config.policy.seal_inbound_to[0].reason, None);
}

#[test]
fn rejects_invalid_forbid_import_exclude_globs() {
    assert_policy_issue(
        "[[policy.forbid_import]]\nid = \"bad\"\nfrom = [\"src/**\"]\nexclude = [\"src/../tests/**\"]\nto = [\"db\"]\n",
        "policy.forbid_imports[0].exclude[0]",
        "segments",
    );
    assert_policy_issue(
        "[[policy.forbid_import]]\nid = \"bad\"\nfrom = [\"src/**\"]\nexclude = [\"\"]\nto = [\"db\"]\n",
        "policy.forbid_imports[0].exclude[0]",
        "non-empty",
    );
    assert_policy_issue(
        "[[policy.forbid_import]]\nid = \"bad\"\nfrom = [\"src/**\"]\nexclude = [\"/etc/passwd\"]\nto = [\"db\"]\n",
        "policy.forbid_imports[0].exclude[0]",
        "absolute",
    );
}

#[test]
fn rejects_invalid_allow_only_rules() {
    for (toml, key, needle) in [
        (
            "[[policy.allow_only]]\nid = \"\"\nfrom = [\"src/**\"]\nallow = [\"std\"]\n",
            "policy.allow_only[0].id",
            "non-empty",
        ),
        (
            "[[policy.allow_only]]\nid = \"r\"\nfrom = []\nallow = [\"std\"]\n",
            "policy.allow_only[0].from",
            "at least one entry",
        ),
        (
            "[[policy.allow_only]]\nid = \"r\"\nfrom = [\"src/../bad\"]\nallow = [\"std\"]\n",
            "policy.allow_only[0].from[0]",
            "segments",
        ),
        (
            "[[policy.allow_only]]\nid = \"r\"\nfrom = [\"src/**\"]\nallow = []\n",
            "policy.allow_only[0].allow",
            "at least one entry",
        ),
        (
            "[[policy.allow_only]]\nid = \"r\"\nfrom = [\"src/**\"]\nallow = [\"  \"]\n",
            "policy.allow_only[0].allow[0]",
            "non-empty",
        ),
        (
            "[[policy.allow_only]]\nid = \"r\"\nfrom = [\"src/**\"]\nallow = [\"std\"]\nexclude = [\"/abs\"]\n",
            "policy.allow_only[0].exclude[0]",
            "absolute",
        ),
        (
            "[[policy.allow_only]]\nid = \"r\"\nfrom = [\"src/**\"]\nallow = [\"std\"]\nreason = \"   \"\n",
            "policy.allow_only[0].reason",
            "non-empty",
        ),
        (
            "[[policy.allow_only]]\nid = \"r\"\nfrom = [\"src/**\"]\nallow = [\"std\"]\nextra = true\n",
            "policy",
            "unknown field",
        ),
        (
            "[[policy.allow_only]]\nid = \"r\"\nfrom = [\"src/**\"]\n",
            "policy",
            "missing field",
        ),
    ] {
        assert_policy_issue(toml, key, needle);
    }
}

#[test]
fn rejects_invalid_seal_inbound_to_rules_and_duplicate_ids() {
    for (toml, key, needle) in [
        (
            "[[policy.seal_inbound_to]]\nid = \"\"\ntarget = [\"db\"]\nallow_from = [\"app/**\"]\n",
            "policy.seal_inbound_to[0].id",
            "non-empty",
        ),
        (
            "[[policy.seal_inbound_to]]\nid = \"s\"\ntarget = []\nallow_from = [\"app/**\"]\n",
            "policy.seal_inbound_to[0].target",
            "at least one entry",
        ),
        (
            "[[policy.seal_inbound_to]]\nid = \"s\"\ntarget = [\"\"]\nallow_from = [\"app/**\"]\n",
            "policy.seal_inbound_to[0].target[0]",
            "non-empty",
        ),
        (
            "[[policy.seal_inbound_to]]\nid = \"s\"\ntarget = [\"db\"]\nallow_from = []\n",
            "policy.seal_inbound_to[0].allow_from",
            "at least one entry",
        ),
        (
            "[[policy.seal_inbound_to]]\nid = \"s\"\ntarget = [\"db\"]\nallow_from = [\"a/../b\"]\n",
            "policy.seal_inbound_to[0].allow_from[0]",
            "segments",
        ),
        (
            "[[policy.seal_inbound_to]]\nid = \"s\"\ntarget = [\"db\"]\nallow_from = [\"app/**\"]\nexclude = [\"a\\\\b\"]\n",
            "policy.seal_inbound_to[0].exclude[0]",
            "backslash",
        ),
        (
            "[[policy.seal_inbound_to]]\nid = \"s\"\ntarget = [\"db\"]\nallow_from = [\"app/**\"]\nreason = \"\"\n",
            "policy.seal_inbound_to[0].reason",
            "non-empty",
        ),
        (
            "[[policy.seal_inbound_to]]\nid = \"s\"\ntarget = [\"db\"]\nallow_from = [\"app/**\"]\nfrom = [\"x/**\"]\n",
            "policy",
            "unknown field",
        ),
        (
            "[[policy.seal_inbound_to]]\nid = \"s\"\ntarget = [\"db\"]\n",
            "policy",
            "missing field",
        ),
    ] {
        assert_policy_issue(toml, key, needle);
    }

    assert_policy_issue(
        r#"
[[policy.allow_only]]
id = "shared-id"
from = ["core/**"]
allow = ["std"]
[[policy.seal_inbound_to]]
id = "shared-id"
target = ["db"]
allow_from = ["server/**"]
"#,
        "policy.seal_inbound_to[0].id",
        "unique",
    );
    assert_policy_issue(
        r#"
[[policy.forbid_import]]
id = "dup-cross"
from = ["core/**"]
to = ["db"]
[[policy.allow_only]]
id = "dup-cross"
from = ["core/**"]
allow = ["std"]
"#,
        "policy.allow_only[0].id",
        "unique",
    );
}

#[test]
fn parses_and_validates_branch_protections() {
    let config = RepoConfig::parse(
        r#"
[[policy.branch_protection]]
ref_pattern = "main"
forbid_direct_writes = true
forbid_delete = true
require_bound_review_packet = true

[[policy.branch_protection]]
ref_pattern = "release/*"
forbid_delete = true
"#,
    )
    .expect("valid branch_protection rules");

    assert_eq!(
        config.policy.branch_protections,
        vec![
            sace_model::BranchProtection {
                ref_pattern: "main".into(),
                forbid_direct_writes: true,
                forbid_delete: true,
                require_bound_review_packet: true,
            },
            sace_model::BranchProtection {
                ref_pattern: "release/*".into(),
                forbid_direct_writes: false,
                forbid_delete: true,
                require_bound_review_packet: false,
            },
        ]
    );

    let plural = RepoConfig::parse(
        r#"
[[policy.branch_protections]]
ref_pattern = "prod/**"
require_bound_review_packet = true
"#,
    )
    .expect("valid plural branch_protections");
    assert_eq!(plural.policy.branch_protections.len(), 1);
    assert_eq!(plural.policy.branch_protections[0].ref_pattern, "prod/**");
    assert!(plural.policy.branch_protections[0].require_bound_review_packet);

    for (toml, key, needle) in [
        (
            "[[policy.branch_protection]]\nref_pattern = \"\"\nforbid_delete = true\n",
            "policy.branch_protections[0].ref_pattern",
            "non-empty",
        ),
        (
            "[[policy.branch_protection]]\nref_pattern = \"/main\"\n",
            "policy.branch_protections[0].ref_pattern",
            "start or end",
        ),
        (
            "[[policy.branch_protection]]\nref_pattern = \"release/../main\"\n",
            "policy.branch_protections[0].ref_pattern",
            "..",
        ),
        (
            "[[policy.branch_protection]]\nref_pattern = \"release//v1\"\n",
            "policy.branch_protections[0].ref_pattern",
            "//",
        ),
        (
            "[[policy.branch_protection]]\nref_pattern = \"main branch\"\n",
            "policy.branch_protections[0].ref_pattern",
            "only contain",
        ),
        (
            "[[policy.branch_protection]]\nref_pattern = \"main\"\nunknown = true\n",
            "policy",
            "unknown field",
        ),
    ] {
        assert_policy_issue(toml, key, needle);
    }
}

#[test]
fn policy_branches_parses_defaults_and_rejects_invalid_config() {
    let default_cfg = RepoConfig::parse("").expect("empty config");
    assert_eq!(
        default_cfg.policy.branches,
        sace_model::BranchPolicy::default()
    );
    assert!(!default_cfg.policy.branches.allow_agent_create);
    assert!(!default_cfg.policy.branches.require_reason_for_admin);
    assert_eq!(
        default_cfg.policy.branches.allowed_reasons,
        sace_model::BranchReason::all()
    );

    let custom = RepoConfig::parse(
        r#"
[policy.branches]
allow_agent_create = true
require_reason_for_admin = true
allowed_reasons = ["experiment", "release"]
"#,
    )
    .expect("valid [policy.branches]");
    assert!(custom.policy.branches.allow_agent_create);
    assert!(custom.policy.branches.require_reason_for_admin);
    assert_eq!(
        custom.policy.branches.allowed_reasons,
        vec![
            sace_model::BranchReason::Experiment,
            sace_model::BranchReason::Release,
        ]
    );

    assert_policy_issue(
        "[policy.branches]\nallow_agent_create = true\nunknown_key = true\n",
        "policy",
        "unknown field",
    );
    assert_policy_issue(
        "[policy.branches]\nallowed_reasons = [\"feature\"]\n",
        "policy",
        "unknown variant",
    );
    assert_policy_issue(
        "[policy.branches]\nallow_agent_create = true\nallowed_reasons = []\n",
        "policy.branches.allowed_reasons",
        "at least one reason",
    );
    assert_policy_issue(
        "[policy.branches]\nrequire_reason_for_admin = true\nallowed_reasons = []\n",
        "policy.branches.allowed_reasons",
        "at least one reason",
    );
}
