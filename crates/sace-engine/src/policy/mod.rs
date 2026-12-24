//! Deterministic repository write-policy evaluation.

pub use branch::{MAIN_FIRST_RULE_ID, evaluate_branch_create};
pub(crate) use evaluation::{check_path, check_tx, deny_all, is_active};
pub use evaluation::{normalize_policy_path, policy_glob_matches};

use sace_model::policy::AdapterRuleEnforcement;
use sace_model::{
    AdapterAdvisory, CallerPolicyScope, PolicyViolation, RepoPolicy, Snapshot, SymbolId,
};
use std::collections::BTreeSet;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct AdapterAdvisoryOutcome {
    pub violations: Vec<PolicyViolation>,
    pub warnings: Vec<AdapterAdvisory>,
}

/// Apply the strictest rule matching each advisory's path and code.
#[must_use]
pub fn evaluate_adapter_advisories(
    policy: &RepoPolicy,
    advisories: &[AdapterAdvisory],
) -> AdapterAdvisoryOutcome {
    let mut outcome = AdapterAdvisoryOutcome::default();
    for advisory in advisories.iter().collect::<BTreeSet<_>>() {
        let Some(rule) = policy
            .adapter_rules
            .iter()
            .filter(|rule| evaluation::adapter_rule_matches(rule, advisory))
            .max_by_key(|rule| (rule.enforcement, std::cmp::Reverse(&rule.id)))
        else {
            continue;
        };
        match rule.enforcement {
            AdapterRuleEnforcement::Off => {}
            AdapterRuleEnforcement::Warn => outcome.warnings.push(advisory.clone()),
            AdapterRuleEnforcement::Error => outcome.violations.push(PolicyViolation {
                rule_id: rule.id.clone(),
                code: advisory.code.clone(),
                path: advisory.container_path.clone(),
                symbol_id: Some(advisory.symbol_id.clone()),
                reason: format!("line {}: {}", advisory.line, advisory.message),
                fix_hint: advisory.suggestion.clone().unwrap_or_default(),
            }),
        }
    }
    outcome
}

/// Collect policy-governed advisories after hard validation has succeeded.
///
/// # Errors
/// Returns the first blocking advisory as a policy denial.
pub fn check_adapter_advisories(
    policy: &RepoPolicy,
    adapter: &dyn crate::LanguageAdapter,
    overlay: &Snapshot,
    to_check: &BTreeSet<SymbolId>,
) -> Result<Vec<AdapterAdvisory>, Box<PolicyViolation>> {
    if policy.adapter_rules.is_empty() {
        return Ok(Vec::new());
    }
    let outcome =
        evaluate_adapter_advisories(policy, &adapter.advisories_scoped(overlay, to_check));
    match outcome.violations.into_iter().next() {
        Some(violation) => Err(Box::new(violation)),
        None => Ok(outcome.warnings),
    }
}

/// Test recognition supplied by the application that owns runner conventions.
pub type TestClassifier = fn(&sace_model::SymbolVersion, &str) -> bool;

pub(crate) fn no_test_classification(_: &sace_model::SymbolVersion, _: &str) -> bool {
    false
}

/// Assertion counts before and after an existing test edit, for review only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct TestAssertionAdvisory {
    pub before_count: usize,
    pub after_count: usize,
}

/// Flag a decrease in assertion-like identifiers in an existing live test.
/// This lexical heuristic counts common assertion verbs across language conventions.
#[must_use]
pub fn test_assertion_advisory(
    before: &sace_model::SymbolVersion,
    after: &sace_model::SymbolVersion,
    path: &str,
    adapter: Option<&dyn crate::LanguageAdapter>,
) -> Option<TestAssertionAdvisory> {
    if !before.alive
        || !after.alive
        || before.body == after.body
        || ![before, after]
            .into_iter()
            .any(|symbol| crate::bloat_guard::is_test_symbol(adapter, symbol, path))
    {
        return None;
    }
    let before_count = assertion_count(before);
    let after_count = assertion_count(after);
    (after_count < before_count).then_some(TestAssertionAdvisory {
        before_count,
        after_count,
    })
}

fn assertion_count(symbol: &sace_model::SymbolVersion) -> usize {
    let name = crate::bloat_guard::base_name(&symbol.display_name);
    symbol
        .body
        .split(|ch: char| !ch.is_alphanumeric() && ch != '_')
        .filter(|token| {
            *token != name && (token.starts_with("assert") || token.starts_with("expect"))
        })
        .filter(|token| {
            crate::bloat_guard::name_tokens(token)
                .first()
                .is_some_and(|verb| matches!(verb.as_str(), "assert" | "expect"))
        })
        .count()
}

/// A repository-owned check of the current snapshot and final merge candidate.
pub type SnapshotPolicyCheck = fn(&Snapshot, &Snapshot) -> Result<(), Box<PolicyViolation>>;

/// Mandatory policy context of every ref-advancing merge (issue #212).
///
/// [`crate::MergeEngine::merge_into_ref_with_resolutions`] cannot be called without one, so a
/// merge (clean, or with caller-supplied conflict `resolutions`) can never land a change that a
/// staged commit of the same caller would be denied: the merged snapshot is checked against the
/// target's pre-merge HEAD with exactly the rules of a commit ([`Self::check_change`]).
#[derive(Clone, Copy)]
pub enum PolicyContext<'a> {
    /// A write requested by an authenticated (or explicitly trusted) caller: every symbol and
    /// container the merge changes on the target is checked against `policy` and `caller`.
    Caller {
        policy: &'a RepoPolicy,
        caller: &'a CallerPolicyScope,
        classify: TestClassifier,
        /// The adapter's own test recognition and test-disabling markers (`None`: no language
        /// syntax is recognized, only kinds, paths and `classify`).
        adapter: Option<&'a dyn crate::LanguageAdapter>,
        /// Additional repository policy evaluated before a merge can advance the ref.
        snapshot_check: Option<SnapshotPolicyCheck>,
    },
    /// Importing history that was already published outside SACE (a Git pull / sync of the
    /// tracking ref, or a host-driven `ours` auto-resolution of such an import). No caller
    /// authored the merged bodies, so there is no caller scope to check them against.
    TrustedImport,
}

impl std::fmt::Debug for PolicyContext<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Caller {
                policy,
                caller,
                adapter,
                ..
            } => f
                .debug_struct("Caller")
                .field("policy", policy)
                .field("caller", caller)
                .field("adapter", &adapter.map(crate::LanguageAdapter::language))
                .finish_non_exhaustive(),
            Self::TrustedImport => f.write_str("TrustedImport"),
        }
    }
}

impl<'a> PolicyContext<'a> {
    /// The context of `caller` writing under `policy`, without test recognition.
    #[must_use]
    pub fn caller(policy: &'a RepoPolicy, caller: &'a CallerPolicyScope) -> Self {
        Self::Caller {
            policy,
            caller,
            classify: no_test_classification,
            adapter: None,
            snapshot_check: None,
        }
    }

    /// The same context with application-owned test recognition.
    #[must_use]
    pub fn with_test_classifier(mut self, classifier: TestClassifier) -> Self {
        if let Self::Caller { classify, .. } = &mut self {
            *classify = classifier;
        }
        self
    }

    /// The same context with `adapter`'s own test recognition
    /// ([`crate::LanguageAdapter::is_test`]) and test-disabling markers
    /// ([`crate::LanguageAdapter::skipped_test_markers`]) for `deny_test_weakening`.
    #[must_use]
    pub fn with_adapter(mut self, language_adapter: &'a dyn crate::LanguageAdapter) -> Self {
        if let Self::Caller { adapter, .. } = &mut self {
            *adapter = Some(language_adapter);
        }
        self
    }

    /// Apply an additional repository-owned check to the final merge candidate.
    #[must_use]
    pub fn with_snapshot_check(mut self, check: SnapshotPolicyCheck) -> Self {
        if let Self::Caller { snapshot_check, .. } = &mut self {
            *snapshot_check = Some(check);
        }
        self
    }

    /// Check the change from `before` (the target's pre-merge HEAD) to `after` (the snapshot
    /// that would land) exactly as a commit's write set is checked: every changed, created,
    /// deleted or moved symbol and every changed or deleted container.
    ///
    /// # Errors
    /// The first [`PolicyViolation`] found.
    pub fn check_change(
        &self,
        before: &Snapshot,
        after: &Snapshot,
    ) -> Result<(), Box<PolicyViolation>> {
        match self {
            Self::Caller {
                policy,
                caller,
                classify,
                adapter,
                snapshot_check,
            } => {
                evaluation::check_snapshot_change(
                    before, after, policy, caller, *classify, *adapter,
                )?;
                if let Some(check) = snapshot_check {
                    check(before, after)?;
                }
                Ok(())
            }
            Self::TrustedImport => Ok(()),
        }
    }
}

mod boundaries;
mod branch;
mod evaluation;

#[cfg(test)]
mod adapter_advisory_tests;

#[cfg(test)]
mod tests;
