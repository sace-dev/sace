use super::evaluate_adapter_advisories;
use sace_model::policy::{AdapterRuleEnforcement, AdapterRulePolicy};
use sace_model::{AdapterAdvisory, RepoPolicy};

#[test]
fn strictest_rule_wins_and_excludes_apply_per_rule() {
    let advisory = AdapterAdvisory {
        code: "example/check".into(),
        symbol_id: "example".into(),
        container_path: "src/sample".into(),
        line: 2,
        message: "sample advisory".into(),
        suggestion: Some("change the example".into()),
    };
    let broad = AdapterRulePolicy {
        id: "broad".into(),
        paths: vec!["**".into()],
        exclude: Vec::new(),
        rules: vec!["*".into()],
        enforcement: AdapterRuleEnforcement::Warn,
    };
    let narrow = AdapterRulePolicy {
        id: "strict".into(),
        paths: vec!["src/**".into()],
        exclude: vec!["src/generated/**".into()],
        rules: vec!["example/*".into()],
        enforcement: AdapterRuleEnforcement::Error,
    };
    let mut policy = RepoPolicy {
        adapter_rules: vec![broad, narrow],
        ..RepoPolicy::default()
    };
    let first = evaluate_adapter_advisories(&policy, std::slice::from_ref(&advisory));
    assert_eq!(first.violations[0].rule_id, "strict");
    assert!(first.warnings.is_empty());
    policy.adapter_rules.reverse();
    assert_eq!(
        first,
        evaluate_adapter_advisories(&policy, std::slice::from_ref(&advisory))
    );

    let excluded = AdapterAdvisory {
        container_path: "src/generated/sample".into(),
        ..advisory
    };
    let outcome = evaluate_adapter_advisories(&policy, std::slice::from_ref(&excluded));
    assert!(outcome.violations.is_empty());
    assert_eq!(outcome.warnings, [excluded]);
}
