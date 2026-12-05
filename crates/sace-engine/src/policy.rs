//! Deterministic repository write-policy evaluation.

pub(crate) use evaluation::{check_path, check_tx, is_active};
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
        }
    }

    /// The same context with application-owned test recognition.
    #[must_use]
    pub fn with_test_classifier(self, classify: TestClassifier) -> Self {
        match self {
            Self::Caller {
                policy,
                caller,
                adapter,
                ..
            } => Self::Caller {
                policy,
                caller,
                classify,
                adapter,
            },
            Self::TrustedImport => Self::TrustedImport,
        }
    }

    /// The same context with `adapter`'s own test recognition
    /// ([`crate::LanguageAdapter::is_test`]) and test-disabling markers
    /// ([`crate::LanguageAdapter::skipped_test_markers`]) for `deny_test_weakening`.
    #[must_use]
    pub fn with_adapter(self, adapter: &'a dyn crate::LanguageAdapter) -> Self {
        match self {
            Self::Caller {
                policy,
                caller,
                classify,
                ..
            } => Self::Caller {
                policy,
                caller,
                classify,
                adapter: Some(adapter),
            },
            Self::TrustedImport => Self::TrustedImport,
        }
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
            } => evaluation::check_snapshot_change(
                before, after, policy, caller, *classify, *adapter,
            ),
            Self::TrustedImport => Ok(()),
        }
    }
}

mod evaluation {
    use sace_model::{CallerPolicyScope, PolicyViolation, RepoPolicy, SymbolVersion};

    /// Normalizes repository-relative paths and globs for policy comparisons.
    ///
    /// # Errors
    /// Returns an error for rooted paths, parent traversal, or an empty result.
    pub fn normalize_policy_path(raw: &str) -> Result<String, &'static str> {
        if raw.starts_with(['/', '\\'])
            || raw.as_bytes().get(1) == Some(&b':')
            || raw.contains('\0')
        {
            return Err("expected a relative path without NUL");
        }
        let mut parts = Vec::new();
        for part in raw.split(['/', '\\']) {
            match part {
                ".." => return Err("parent traversal is forbidden"),
                "" | "." => {}
                _ => parts.push(part),
            }
        }
        if parts.is_empty() {
            return Err("expected a non-empty relative path");
        }
        Ok(parts.join("/"))
    }

    /// Tests a path against a glob. `*` and `?` stay within one component.
    /// A complete `**` component matches zero or more components.
    #[must_use]
    pub fn policy_glob_matches(glob: &str, path: &str) -> bool {
        let (Ok(glob), Ok(path)) = (normalize_policy_path(glob), normalize_policy_path(path))
        else {
            return false;
        };
        let parts: Vec<_> = path.split('/').collect();
        let mut matched = vec![false; parts.len() + 1];
        matched[0] = true;
        for pattern in glob.split('/') {
            if pattern == "**" {
                for i in 0..parts.len() {
                    matched[i + 1] |= matched[i];
                }
            } else {
                for (i, part) in parts.iter().enumerate().rev() {
                    matched[i + 1] = matched[i] && component_matches(pattern, part);
                }
                matched[0] = false;
            }
        }
        matched[parts.len()]
    }

    fn component_matches(pattern: &str, part: &str) -> bool {
        let chars: Vec<_> = part.chars().collect();
        let mut matched = vec![false; chars.len() + 1];
        matched[0] = true;
        for token in pattern.chars() {
            if token == '*' {
                for i in 0..chars.len() {
                    matched[i + 1] |= matched[i];
                }
            } else {
                for (i, &ch) in chars.iter().enumerate().rev() {
                    matched[i + 1] = matched[i] && (token == '?' || token == ch);
                }
                matched[0] = false;
            }
        }
        matched[chars.len()]
    }

    fn any_glob(patterns: &[String], path: &str) -> bool {
        patterns
            .iter()
            .any(|pattern| policy_glob_matches(pattern, path))
    }

    pub(super) fn adapter_rule_matches(
        rule: &sace_model::policy::AdapterRulePolicy,
        advisory: &sace_model::AdapterAdvisory,
    ) -> bool {
        any_glob(&rule.paths, &advisory.container_path)
            && !any_glob(&rule.exclude, &advisory.container_path)
            && rule
                .rules
                .iter()
                .any(|pattern| component_matches(pattern, &advisory.code))
    }

    /// A before/after view of one path or symbol touched by a transaction.
    pub(crate) struct PolicyEdit<'a> {
        pub(crate) classify: super::TestClassifier,
        /// The adapter's own test recognition and test-disabling markers
        /// ([`crate::LanguageAdapter::is_test`], [`crate::LanguageAdapter::skipped_test_markers`]).
        /// `None` (container-only checks) recognizes no language syntax.
        pub(crate) adapter: Option<&'a dyn crate::LanguageAdapter>,
        pub(crate) path: &'a str,
        pub(crate) before: Option<&'a SymbolVersion>,
        pub(crate) after: Option<&'a SymbolVersion>,
        pub(crate) imports: &'a [String],
        pub(crate) dependency_paths: &'a [String],
    }

    /// Checks a single change before it is admitted to the transaction.
    pub(crate) fn evaluate_stage_policy(
        policy: &RepoPolicy,
        caller: &CallerPolicyScope,
        edit: &PolicyEdit<'_>,
    ) -> Result<(), Box<PolicyViolation>> {
        let path = normalize_policy_path(edit.path).map_err(|reason| {
            violation(
                edit,
                "path",
                "invalid_path",
                reason,
                "Use a clean repository-relative path.",
            )
        })?;
        check_scope(policy, caller, edit, &path)?;
        check_symbol(policy, caller, edit, &path)?;
        check_imports(policy, edit, &path)
    }

    fn violation(
        edit: &PolicyEdit<'_>,
        rule_id: &str,
        code: &str,
        reason: impl Into<String>,
        fix_hint: &str,
    ) -> Box<PolicyViolation> {
        Box::new(PolicyViolation {
            rule_id: rule_id.into(),
            code: code.into(),
            path: edit.path.into(),
            symbol_id: edit.after.or(edit.before).map(|s| s.symbol_id.clone()),
            reason: reason.into(),
            fix_hint: fix_hint.into(),
        })
    }

    fn check_scope(
        policy: &RepoPolicy,
        caller: &CallerPolicyScope,
        edit: &PolicyEdit<'_>,
        path: &str,
    ) -> Result<(), Box<PolicyViolation>> {
        if any_glob(&caller.deny_paths, path) {
            return Err(violation(
                edit,
                "caller.deny_paths",
                "path_denied",
                "the token explicitly denies this path",
                "Remove this path from the edit or ask an administrator for a token that permits it.",
            ));
        }
        if !caller.allow_paths.is_empty() && !any_glob(&caller.allow_paths, path) {
            return Err(violation(
                edit,
                "caller.allow_paths",
                "path_outside_scope",
                "the token's allow list does not include this path",
                "Edit an allowed path or ask an administrator to extend the token's path scope.",
            ));
        }
        if !caller.is_admin && !caller.allow_protected && any_glob(&policy.protected_paths, path) {
            return Err(violation(
                edit,
                "protected_paths",
                "protected_path",
                "this path is protected by repository policy",
                "Ask a repository administrator or a caller with protected-path permission to make the edit.",
            ));
        }
        if path == "sace.toml" && !caller.is_admin {
            return Err(violation(
                edit,
                "policy_config",
                "policy_config_protected",
                "only an administrator may edit the repository policy configuration",
                "Ask a repository administrator to update sace.toml.",
            ));
        }
        Ok(())
    }

    fn check_symbol(
        policy: &RepoPolicy,
        caller: &CallerPolicyScope,
        edit: &PolicyEdit<'_>,
        path: &str,
    ) -> Result<(), Box<PolicyViolation>> {
        let before = edit.before.filter(|s| s.alive);
        let after = edit.after.filter(|s| s.alive);
        if let Some(before) = before
            && after.is_none()
            && !(caller.is_admin && caller.allow_protected)
            && policy
                .deny_delete_symbol_kinds
                .iter()
                .any(|kind| kind.eq_ignore_ascii_case(&before.kind))
        {
            return Err(violation(
                edit,
                "deny_delete_symbol_kinds",
                "symbol_delete_denied",
                format!(
                    "deletion of symbols of kind `{}` is restricted",
                    before.kind
                ),
                "Keep the symbol or ask an administrator with protected-path permission to delete it.",
            ));
        }
        let Some(after) = after else {
            return Ok(());
        };
        check_test_weakening(policy, edit, path, false)?;
        for rule in &policy.forbid_patterns {
            if any_glob(&rule.paths, path)
                && !any_glob(&rule.exclude, path)
                && let Some(pattern) = rule
                    .patterns
                    .iter()
                    .find(|p| after.body.contains(p.as_str()))
            {
                return Err(violation(
                    edit,
                    &rule.id,
                    "forbidden_pattern",
                    format!("symbol body contains prohibited text {pattern:?}"),
                    "Remove the prohibited text from the symbol body.",
                ));
            }
        }
        Ok(())
    }

    fn is_test(symbol: &SymbolVersion, path: &str, edit: &PolicyEdit<'_>) -> bool {
        symbol.kind.eq_ignore_ascii_case("test")
            || (edit.classify)(symbol, path)
            || edit.adapter.is_some_and(|adapter| adapter.is_test(symbol))
            || path
                .split('/')
                .any(|part| matches!(part, "test" | "tests" | "__tests__"))
    }

    /// Whether `after` disables `before`'s test: it empties a non-empty executable body, or the
    /// adapter counts more test-disabling markers in it ([`crate::LanguageAdapter::skipped_test_markers`]).
    fn weakens_test(
        adapter: Option<&dyn crate::LanguageAdapter>,
        before: &SymbolVersion,
        after: &SymbolVersion,
    ) -> bool {
        before.body != after.body
            && ((!empty_body(&before.body) && empty_body(&after.body))
                || adapter.is_some_and(|adapter| {
                    adapter.skipped_test_markers(after) > adapter.skipped_test_markers(before)
                }))
    }

    fn empty_body(body: &str) -> bool {
        let body = body.trim();
        body.is_empty()
            || body.rsplit_once('{').is_some_and(|(_, tail)| {
                tail.trim_start().trim_end_matches(|ch: char| {
                    ch.is_whitespace() || matches!(ch, ')' | ']' | ';')
                }) == "}"
            })
            || body
                .rsplit_once(':')
                .is_some_and(|(_, tail)| matches!(tail.trim(), "pass" | "..."))
    }

    fn check_imports(
        policy: &RepoPolicy,
        edit: &PolicyEdit<'_>,
        path: &str,
    ) -> Result<(), Box<PolicyViolation>> {
        for rule in &policy.forbid_imports {
            if !any_glob(&rule.from, path) {
                continue;
            }
            let refs = edit
                .after
                .filter(|symbol| symbol.alive)
                .into_iter()
                .flat_map(|symbol| symbol.refs.iter().map(|edge| edge.to.as_str()));
            let imports = edit.imports.iter().flat_map(|line| {
                line.split(|c: char| !(c.is_alphanumeric() || "_-.:/@".contains(c)))
            });
            let dependencies = edit.dependency_paths.iter().map(String::as_str);
            if let Some(prefix) = rule.to.iter().find(|prefix| {
                imports
                    .clone()
                    .chain(refs.clone())
                    .chain(dependencies.clone())
                    .any(|name| name.starts_with(prefix.as_str()))
            }) {
                return Err(violation(
                    edit,
                    &rule.id,
                    "forbidden_import",
                    format!("import or reference matches prohibited prefix {prefix:?}"),
                    "Remove the import or reference, or use a dependency allowed at this path.",
                ));
            }
        }
        Ok(())
    }

    /// Re-evaluates the writes that would be landed by the commit.
    pub(crate) fn evaluate_commit_policy<'a>(
        policy: &RepoPolicy,
        caller: &CallerPolicyScope,
        edits: impl IntoIterator<Item = PolicyEdit<'a>>,
    ) -> Result<(), Box<PolicyViolation>> {
        for edit in edits {
            evaluate_stage_policy(policy, caller, &edit)?;
        }
        Ok(())
    }

    /// Whether a stage or commit has constraints to enforce.
    pub(crate) fn is_active(policy: &RepoPolicy, caller: &CallerPolicyScope) -> bool {
        !caller.is_admin
            || !policy.protected_paths.is_empty()
            || !policy.deny_delete_symbol_kinds.is_empty()
            || policy.deny_test_weakening
            || !policy.forbid_imports.is_empty()
            || !policy.forbid_patterns.is_empty()
            || !caller.allow_paths.is_empty()
            || !caller.deny_paths.is_empty()
    }

    fn check_test_weakening(
        policy: &RepoPolicy,
        edit: &PolicyEdit<'_>,
        path: &str,
        test_container: bool,
    ) -> Result<(), Box<PolicyViolation>> {
        let before = edit.before.filter(|symbol| symbol.alive);
        let Some(after) = edit.after.filter(|symbol| symbol.alive) else {
            return Ok(());
        };
        if policy.deny_test_weakening
            && before.is_some_and(|old| {
                test_container || is_test(old, path, edit) || is_test(after, path, edit)
            })
            && before.is_some_and(|old| weakens_test(edit.adapter, old, after))
        {
            return Err(violation(
                edit,
                "deny_test_weakening",
                "test_weakening",
                "the edit adds a test-disabling marker or removes the executable test body",
                "Keep the test enabled and restore its executable body.",
            ));
        }
        Ok(())
    }

    /// Checks a specific source or destination without inspecting file contents.
    pub(crate) fn check_path(
        policy: &RepoPolicy,
        caller: &CallerPolicyScope,
        path: &str,
    ) -> Result<(), crate::CommitError> {
        if !is_active(policy, caller) {
            return Ok(());
        }
        let edit = PolicyEdit {
            classify: crate::policy::no_test_classification,
            adapter: None,
            path,
            before: None,
            after: None,
            imports: &[],
            dependency_paths: &[],
        };
        let normalized = normalize_policy_path(path).map_err(|reason| {
            denied(violation(
                &edit,
                "path",
                "invalid_path",
                reason,
                "Use a clean repository-relative path.",
            ))
        })?;
        check_scope(policy, caller, &edit, &normalized).map_err(denied)
    }

    fn denied(violation: Box<PolicyViolation>) -> crate::CommitError {
        crate::CommitError::PolicyDenied(violation)
    }

    /// Evaluate every explicit and adapter-derived write against the supplied snapshot.
    /// `adapter`, when given, reports each live write's module requests
    /// ([`crate::LanguageAdapter::module_requests`]) for the `forbid_import` rules.
    #[expect(
        clippy::too_many_arguments,
        reason = "the commit-policy inputs plus the optional adapter hook; a struct would only rename them"
    )]
    pub(crate) fn check_tx(
        store: &dyn crate::ObjectStore,
        tx: &crate::TxHandle,
        snapshot_id: &str,
        derived: &std::collections::BTreeMap<sace_model::SymbolId, SymbolVersion>,
        policy: &RepoPolicy,
        caller: &CallerPolicyScope,
        classify: super::TestClassifier,
        adapter: Option<&dyn crate::LanguageAdapter>,
    ) -> Result<(), crate::CommitError> {
        use crate::CommitError;
        use std::collections::{BTreeMap, BTreeSet};

        if !is_active(policy, caller) {
            return Ok(());
        }
        // Read both faces of writes, and resolve dependency IDs into repository-relative paths.
        let writes: BTreeMap<_, _> = derived.iter().chain(&tx.writes).collect();
        let mut symbol_ids: BTreeSet<_> = writes.keys().map(|id| (*id).clone()).collect();
        for symbol in writes.values() {
            symbol_ids.extend(symbol.resolved_deps());
        }
        let base_symbols = store.get_symbols_in_snapshot(snapshot_id, &symbol_ids)?;
        let mut container_ids = tx.container_ops().touched();
        container_ids.extend(tx.order_touched.iter().cloned());
        container_ids.extend(writes.values().map(|sv| sv.container_id.clone()));
        container_ids.extend(base_symbols.values().map(|sv| sv.container_id.clone()));
        for container in tx.container_writes.values() {
            container_ids.extend(
                container
                    .dep_order
                    .iter()
                    .map(|dep| dep.container_id.clone()),
            );
        }
        let base = store.get_containers_in_snapshot(snapshot_id, &container_ids)?;
        let after_container = |id| tx.container_writes.get(id).or_else(|| base.get(id));
        for (id, after) in writes {
            let before = base_symbols.get(id).filter(|sv| sv.alive);
            if before.is_none() && !after.alive {
                continue;
            }
            let next = after_container(&after.container_id)
                .ok_or_else(|| CommitError::ContainerNotFound(after.container_id.clone()))?;
            let mut dep_paths = Vec::new();
            if !policy.forbid_imports.is_empty() && after.alive {
                for id in after.resolved_deps() {
                    let target = tx
                        .writes
                        .get(&id)
                        .or_else(|| derived.get(&id))
                        .or_else(|| base_symbols.get(&id));
                    if let Some(target) = target
                        && let Some(container) = after_container(&target.container_id)
                    {
                        dep_paths.push(container.path_meta.clone());
                    }
                }
            }
            if let Some(old) = before.and_then(|sv| base.get(&sv.container_id))
                && old.path_meta != next.path_meta
            {
                let source = PolicyEdit {
                    classify,
                    adapter,
                    path: &old.path_meta,
                    before,
                    after: Some(after),
                    imports: &[],
                    dependency_paths: &[],
                };
                let path = normalize_policy_path(source.path).map_err(|reason| {
                    CommitError::PolicyDenied(violation(
                        &source,
                        "path",
                        "invalid_path",
                        reason,
                        "Use a clean repository-relative path.",
                    ))
                })?;
                check_scope(policy, caller, &source, &path).map_err(denied)?;
                // A move keeps the test's old classification for weakening checks.
                check_test_weakening(
                    policy,
                    &source,
                    &path,
                    old.kind.eq_ignore_ascii_case("test"),
                )
                .map_err(denied)?;
            }
            // Container import lines plus the module requests the adapter reads from the body
            // (languages such as TypeScript keep imports as symbols, not container imports).
            let mut imports = Vec::new();
            if after.alive && !policy.forbid_imports.is_empty() {
                imports.clone_from(&next.external_imports);
                if let Some(adapter) = adapter {
                    imports.extend(adapter.module_requests(after));
                }
            }
            let edit = PolicyEdit {
                classify,
                adapter,
                path: &next.path_meta,
                before,
                after: Some(after),
                imports: &imports,
                dependency_paths: &dep_paths,
            };
            evaluate_stage_policy(policy, caller, &edit).map_err(denied)?;
            if next.kind.eq_ignore_ascii_case("test") {
                check_test_weakening(policy, &edit, &next.path_meta, true).map_err(denied)?;
            }
        }
        for id in tx.container_ops().touched().union(&tx.order_touched) {
            let before = base.get(id);
            let after = after_container(id);
            if let Some(old) =
                before.filter(|old| after.is_none_or(|next| old.path_meta != next.path_meta))
            {
                let edit = PolicyEdit {
                    classify,
                    adapter,
                    path: &old.path_meta,
                    before: None,
                    after: None,
                    imports: &[],
                    dependency_paths: &[],
                };
                evaluate_stage_policy(policy, caller, &edit).map_err(denied)?;
            }
            let Some(after) = after else {
                continue;
            };
            let changed = tx.container_writes.contains_key(id);
            let imports = if changed && !tx.deleted_containers.contains(id) {
                after.external_imports.as_slice()
            } else {
                &[]
            };
            let dep_paths = if changed {
                after
                    .dep_order
                    .iter()
                    .filter_map(|dep| after_container(&dep.container_id))
                    .map(|target| target.path_meta.clone())
                    .collect()
            } else {
                Vec::new()
            };
            let edit = PolicyEdit {
                classify,
                adapter,
                path: &after.path_meta,
                before: None,
                after: None,
                imports,
                dependency_paths: &dep_paths,
            };
            evaluate_commit_policy(policy, caller, [edit]).map_err(denied)?;
        }
        Ok(())
    }

    /// Whether the policy-relevant content of a symbol is unchanged (provenance stamps,
    /// `sym_ver` and rank are ignored: re-stamping a symbol is not a write of its content).
    fn same_content(a: &SymbolVersion, b: &SymbolVersion) -> bool {
        a.alive == b.alive
            && a.body_hash == b.body_hash
            && a.body == b.body
            && a.container_id == b.container_id
            && a.kind == b.kind
            && a.refs == b.refs
    }

    /// Evaluate the change `before -> after` of two whole snapshots (a merge's effective write
    /// set against the target's pre-merge HEAD) with the rules [`check_tx`] applies to a
    /// transaction: both endpoints of a moved symbol, the content rules of every changed live
    /// symbol, and the old and new path of every changed or deleted container.
    pub(crate) fn check_snapshot_change(
        before: &sace_model::Snapshot,
        after: &sace_model::Snapshot,
        policy: &RepoPolicy,
        caller: &CallerPolicyScope,
        classify: super::TestClassifier,
        adapter: Option<&dyn crate::LanguageAdapter>,
    ) -> Result<(), Box<PolicyViolation>> {
        use std::collections::BTreeSet;

        // Unrestricted administrators with no write rules need no snapshot diff.
        if !is_active(policy, caller) {
            return Ok(());
        }
        let container_after = |id: &str| {
            after
                .containers
                .get(id)
                .or_else(|| before.containers.get(id))
        };
        let ids: BTreeSet<&String> = before.symbols.keys().chain(after.symbols.keys()).collect();
        for id in ids {
            let old = before.symbols.get(id).filter(|sv| sv.alive);
            let Some(new) = after.symbols.get(id) else {
                // Vanished outright (not tombstoned): a deletion at its old path.
                if let Some(old) = old
                    && let Some(container) = before.containers.get(&old.container_id)
                {
                    let edit = PolicyEdit {
                        classify,
                        adapter,
                        path: &container.path_meta,
                        before: Some(old),
                        after: None,
                        imports: &[],
                        dependency_paths: &[],
                    };
                    evaluate_stage_policy(policy, caller, &edit)?;
                }
                continue;
            };
            if old.is_none() && !new.alive {
                continue;
            }
            if old.is_some_and(|old| {
                same_content(old, new)
                    && (old.order_rank == new.order_rank
                        || !before
                            .containers
                            .get(&old.container_id)
                            .is_some_and(|container| {
                                normalize_policy_path(&container.path_meta).as_deref()
                                    == Ok("sace.toml")
                            }))
            }) {
                continue;
            }
            let Some(next) = container_after(&new.container_id) else {
                return Err(Box::new(PolicyViolation {
                    rule_id: "path".into(),
                    code: "container_not_found".into(),
                    path: String::new(),
                    symbol_id: Some(id.clone()),
                    reason: format!(
                        "container `{}` of the merged symbol is missing",
                        new.container_id
                    ),
                    fix_hint: "Merge the container together with its symbols.".into(),
                }));
            };
            if let Some(prev) = old.and_then(|sv| before.containers.get(&sv.container_id))
                && prev.path_meta != next.path_meta
            {
                let source = PolicyEdit {
                    classify,
                    adapter,
                    path: &prev.path_meta,
                    before: old,
                    after: Some(new),
                    imports: &[],
                    dependency_paths: &[],
                };
                let path = normalize_policy_path(source.path).map_err(|reason| {
                    violation(
                        &source,
                        "path",
                        "invalid_path",
                        reason,
                        "Use a clean repository-relative path.",
                    )
                })?;
                check_scope(policy, caller, &source, &path)?;
                check_test_weakening(
                    policy,
                    &source,
                    &path,
                    prev.kind.eq_ignore_ascii_case("test"),
                )?;
            }
            let dep_paths: Vec<String> = if new.alive && !policy.forbid_imports.is_empty() {
                new.resolved_deps()
                    .iter()
                    .filter_map(|dep| after.symbols.get(dep))
                    .filter_map(|dep| container_after(&dep.container_id))
                    .map(|c| c.path_meta.clone())
                    .collect()
            } else {
                Vec::new()
            };
            let edit = PolicyEdit {
                classify,
                adapter,
                path: &next.path_meta,
                before: old,
                after: Some(new),
                imports: if new.alive && !policy.forbid_imports.is_empty() {
                    &next.external_imports
                } else {
                    &[]
                },
                dependency_paths: &dep_paths,
            };
            evaluate_stage_policy(policy, caller, &edit)?;
            if next.kind.eq_ignore_ascii_case("test") {
                check_test_weakening(policy, &edit, &next.path_meta, true)?;
            }
        }
        let containers: BTreeSet<&String> = before
            .containers
            .keys()
            .chain(after.containers.keys())
            .collect();
        for id in containers {
            let old = before.containers.get(id);
            let new = after.containers.get(id);
            let reordered_policy = old.zip(new).is_some_and(|(old, new)| {
                old.members != new.members
                    && normalize_policy_path(&old.path_meta).as_deref() == Ok("sace.toml")
            });
            if crate::commit::same_container_meta(old, new) && !reordered_policy {
                continue;
            }
            if let Some(old) = old.filter(|old| new.is_none_or(|n| n.path_meta != old.path_meta)) {
                let edit = PolicyEdit {
                    classify,
                    adapter,
                    path: &old.path_meta,
                    before: None,
                    after: None,
                    imports: &[],
                    dependency_paths: &[],
                };
                evaluate_stage_policy(policy, caller, &edit)?;
            }
            let Some(new) = new else {
                continue;
            };
            let dep_paths: Vec<String> = new
                .dep_order
                .iter()
                .filter_map(|dep| container_after(&dep.container_id))
                .map(|target| target.path_meta.clone())
                .collect();
            let edit = PolicyEdit {
                classify,
                adapter,
                path: &new.path_meta,
                before: None,
                after: None,
                imports: &new.external_imports,
                dependency_paths: &dep_paths,
            };
            evaluate_stage_policy(policy, caller, &edit)?;
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::{
            PolicyEdit, evaluate_commit_policy, evaluate_stage_policy, normalize_policy_path,
            policy_glob_matches, weakens_test,
        };
        use sace_model::{
            CallerPolicyScope, Contract, DependencyEdge, EdgeKind, ForbidImportRule,
            ForbidPatternRule, RepoPolicy, SymbolVersion,
        };
        use std::collections::BTreeSet;

        #[test]
        fn globs_match_complete_paths_and_normalize_portably() {
            for (glob, path, expected) in [
                ("**/*.rs", "x.rs", true),
                ("**/*.rs", "one/two/x.rs", true),
                ("one/**/x.rs", "one/x.rs", true),
                ("one/**", "one", true),
                ("one/**", "one/two/three", true),
                ("one/*.rs", "one/two/x.rs", false),
                ("one/?.rs", "./one//λ.rs", true),
                ("one/?.rs", "one/ab.rs", false),
                ("one/**", "one\\two.rs", true),
                ("one", "ones", false),
                ("*.rs", "one/x.rs", false),
                ("**", "../secret.rs", false),
                ("**", "/absolute.rs", false),
                ("**", "C:\\absolute.rs", false),
            ] {
                assert_eq!(policy_glob_matches(glob, path), expected, "{glob} ~ {path}");
            }
            assert!(normalize_policy_path("./").is_err());
            assert!(normalize_policy_path("one/../two").is_err());
            assert!(normalize_policy_path("one/\0two").is_err());
        }

        #[test]
        fn token_denial_overrides_allow_and_admin_then_repository_protection_applies() {
            let edit = test_edit("src/generated/cache.rs", None, None);
            let policy = RepoPolicy {
                protected_paths: vec!["src/generated/**".into()],
                ..RepoPolicy::default()
            };
            let mut caller = CallerPolicyScope {
                allow_paths: vec!["src/**".into()],
                deny_paths: vec!["src/generated/**".into()],
                ..CallerPolicyScope::unrestricted_admin()
            };
            let error = evaluate_stage_policy(&policy, &caller, &edit).expect_err("deny first");
            assert_eq!(error.code, "path_denied");
            assert!(error.fix_hint.contains("token"));
            caller.deny_paths.clear();
            caller.allow_paths = vec!["tests/**".into()];
            assert_eq!(
                evaluate_stage_policy(&policy, &caller, &edit)
                    .expect_err("outside allow list")
                    .code,
                "path_outside_scope"
            );
            caller.allow_paths.clear();
            caller.is_admin = false;
            caller.allow_protected = false;
            assert_eq!(
                evaluate_stage_policy(&policy, &caller, &edit)
                    .expect_err("protected")
                    .code,
                "protected_path"
            );
            caller.allow_protected = true;
            assert!(evaluate_stage_policy(&policy, &caller, &edit).is_ok());
        }

        #[test]
        fn test_deletion_requires_both_admin_and_explicit_grant() {
            let test = symbol("TeSt", "fn check() { assert!(valid()); }");
            let policy = RepoPolicy {
                deny_delete_symbol_kinds: vec!["test".into()],
                ..RepoPolicy::default()
            };
            for (is_admin, allow_protected, allowed) in [
                (false, false, false),
                (true, false, false),
                (false, true, false),
                (true, true, true),
            ] {
                let caller = CallerPolicyScope {
                    is_admin,
                    allow_protected,
                    ..CallerPolicyScope::default()
                };
                let edit = test_edit("tests/check.rs", Some(&test), None);
                let result = evaluate_commit_policy(&policy, &caller, [edit]);
                assert_eq!(result.is_ok(), allowed);
                if let Err(error) = result {
                    assert_eq!(error.code, "symbol_delete_denied");
                    assert_eq!(error.symbol_id.as_deref(), Some("check"));
                    assert!(error.fix_hint.contains("Keep the symbol"));
                }
            }
        }

        #[test]
        fn test_weakening_reports_adapter_markers_and_body_removal() {
            use crate::adapter::test_support::VocabAdapter;
            let toy = VocabAdapter::default();
            let original = "fn check() { assert!(valid()); }";
            let before = symbol("function", original);
            // Test-disabling markers are the adapter's call: the engine knows no syntax.
            let skipped = symbol("function", &format!("@@skip {original}"));
            assert!(weakens_test(Some(&toy), &before, &skipped));
            assert!(!weakens_test(None, &before, &skipped));
            let twice = symbol("function", &format!("@@skip @@skip {original}"));
            assert!(weakens_test(Some(&toy), &skipped, &twice));
            assert!(!weakens_test(Some(&toy), &twice, &skipped));
            for foreign in ["#[ignore]", ".skip(", "pytest.mark.skip", "xfail"] {
                let other = symbol("function", &format!("{foreign} {original}"));
                assert!(!weakens_test(Some(&toy), &before, &other), "{foreign}");
            }
            let emptied = symbol("function", "fn check() { }");
            assert!(weakens_test(None, &before, &emptied));
            assert!(weakens_test(
                None,
                &symbol("function", "def test_check():\n    assert valid()"),
                &symbol("function", "def test_check():\n    pass")
            ));
            let before = symbol("function", original);
            let after = symbol("function", "");
            let edit = test_edit("tests/check.rs", Some(&before), Some(&after));
            let policy = RepoPolicy {
                deny_test_weakening: true,
                ..RepoPolicy::default()
            };
            let error =
                evaluate_stage_policy(&policy, &CallerPolicyScope::unrestricted_admin(), &edit)
                    .expect_err("test container");
            assert_eq!(error.code, "test_weakening");
            assert!(error.fix_hint.contains("restore its executable body"));
        }

        #[test]
        fn removed_assertions_are_advisory_while_disabled_tests_are_denied() {
            use crate::adapter::test_support::VocabAdapter;
            let adapter = VocabAdapter::default();
            let before = symbol(
                "test",
                "check { assertEqual(actual, expected); assert valid; }",
            );
            let policy = RepoPolicy {
                deny_test_weakening: true,
                ..RepoPolicy::default()
            };
            let caller = CallerPolicyScope::unrestricted_admin();
            let path = "tests/check";
            for (body, denial, advisory_counts) in [
                (
                    "@@skip check { assertEqual(actual, expected); assert valid; }",
                    true,
                    None,
                ),
                (
                    "check { assertEqual(actual, expected); }",
                    false,
                    Some((2, 1)),
                ),
                (
                    "check { expect(actual).toEqual(expected); assert valid; }",
                    false,
                    None,
                ),
            ] {
                let after = symbol("test", body);
                let edit = PolicyEdit {
                    adapter: Some(&adapter),
                    ..test_edit(path, Some(&before), Some(&after))
                };
                let outcome = evaluate_stage_policy(&policy, &caller, &edit);
                if denial {
                    assert_eq!(outcome.expect_err("test disabled").code, "test_weakening");
                } else {
                    assert!(outcome.is_ok(), "{outcome:?}");
                }
                let advisory =
                    crate::policy::test_assertion_advisory(&before, &after, path, Some(&adapter));
                assert_eq!(
                    advisory.map(|item| (item.before_count, item.after_count)),
                    advisory_counts
                );
            }
        }

        /// Outside test directories, only the adapter knows a symbol is a test by its syntax.
        #[test]
        fn adapter_recognizes_tests_outside_test_paths() {
            use crate::adapter::test_support::VocabAdapter;
            let toy = VocabAdapter::default();
            let before = symbol("function", "@@check fn check() { assert!(valid()); }");
            let after = symbol(
                "function",
                "@@check @@skip fn check() { assert!(valid()); }",
            );
            let policy = RepoPolicy {
                deny_test_weakening: true,
                ..RepoPolicy::default()
            };
            let caller = CallerPolicyScope::unrestricted_admin();
            let plain = test_edit("src/check.toy", Some(&before), Some(&after));
            assert!(evaluate_stage_policy(&policy, &caller, &plain).is_ok());
            let adapted = PolicyEdit {
                adapter: Some(&toy),
                ..test_edit("src/check.toy", Some(&before), Some(&after))
            };
            assert_eq!(
                evaluate_stage_policy(&policy, &caller, &adapted)
                    .expect_err("adapter test")
                    .code,
                "test_weakening"
            );
            let production = symbol("function", "fn check() { assert!(valid()); }");
            let disabled = symbol("function", "@@skip fn check() { assert!(valid()); }");
            let not_a_test = PolicyEdit {
                adapter: Some(&toy),
                ..test_edit("src/check.toy", Some(&production), Some(&disabled))
            };
            assert!(evaluate_stage_policy(&policy, &caller, &not_a_test).is_ok());
        }

        #[test]
        fn import_rules_see_headers_refs_and_resolved_paths() {
            let rule = ForbidImportRule {
                id: "dependency-boundary".into(),
                from: vec!["core/**".into()],
                to: vec!["db::".into(), "db/".into()],
            };
            let policy = RepoPolicy {
                forbid_imports: vec![rule],
                ..RepoPolicy::default()
            };
            let mut test = symbol("function", "core body");
            test.refs.insert(DependencyEdge {
                kind: EdgeKind::References,
                to: "db::connect".into(),
            });
            let imports = ["use db::client;".into()];
            let targets = ["db/client.rs".into()];
            let caller = CallerPolicyScope::unrestricted_admin();
            for edit in [
                PolicyEdit {
                    classify: crate::policy::no_test_classification,
                    adapter: None,
                    imports: &imports,
                    ..test_edit("core/x", None, None)
                },
                test_edit("core/x", None, Some(&test)),
                PolicyEdit {
                    classify: crate::policy::no_test_classification,
                    adapter: None,
                    dependency_paths: &targets,
                    ..test_edit("core/x", None, None)
                },
            ] {
                let error =
                    evaluate_stage_policy(&policy, &caller, &edit).expect_err("forbidden import");
                assert_eq!(error.rule_id, "dependency-boundary");
                assert_eq!(error.code, "forbidden_import");
                assert!(error.fix_hint.contains("Remove the import"));
            }
            assert!(
                evaluate_stage_policy(&policy, &caller, &test_edit("db/x", None, Some(&test)))
                    .is_ok()
            );
        }

        #[test]
        fn pattern_rules_honor_path_exclusions() {
            let policy = RepoPolicy {
                forbid_patterns: vec![ForbidPatternRule {
                    id: "core-pattern".into(),
                    paths: vec!["core/**".into()],
                    exclude: vec!["core/tests/**".into()],
                    patterns: vec!["forbidden_literal".into()],
                }],
                ..RepoPolicy::default()
            };
            let body = symbol("function", "forbidden_literal()");
            let caller = CallerPolicyScope::unrestricted_admin();
            let edit = test_edit("core/main", None, Some(&body));
            let error =
                evaluate_stage_policy(&policy, &caller, &edit).expect_err("literal in scope");
            assert_eq!(error.rule_id, "core-pattern");
            assert_eq!(error.code, "forbidden_pattern");
            assert!(error.fix_hint.contains("Remove"));
            let excluded = test_edit("core/tests/main", None, Some(&body));
            assert!(evaluate_stage_policy(&policy, &caller, &excluded).is_ok());
        }

        #[test]
        fn staging_is_atomic_and_commit_rechecks_a_new_scope() {
            use crate::{CommitEngine, MemoryStore};
            use sace_model::{Container, Snapshot};

            let (mut store, _) = MemoryStore::init_with_root(Snapshot::default(), "main");
            let mut engine = CommitEngine::new(1);
            let tx_id = engine
                .begin_tx(&mut store, "test-caller", "main")
                .expect("open transaction");
            engine.set_caller_policy_scope(CallerPolicyScope {
                allow_paths: vec!["src/**".into()],
                deny_paths: vec!["src/private/**".into()],
                ..CallerPolicyScope::default()
            });
            let allowed = Container::new("lib", "text", "module", "src/lib", false);
            engine
                .stage_create_container(&store, tx_id, allowed)
                .expect("allowed write");
            let blocked = Container::new("private", "text", "module", "src/private/lib", false);
            let error = engine
                .stage_create_container(&store, tx_id, blocked)
                .expect_err("denied");
            assert!(matches!(error, crate::CommitError::PolicyDenied(_)));
            let tx = engine.active_tx(tx_id).expect("open transaction");
            assert_eq!(tx.container_writes.len(), 1);
            let stricter = CallerPolicyScope {
                deny_paths: vec!["src/**".into()],
                ..CallerPolicyScope::default()
            };
            let result =
                CommitEngine::check_commit_policy(&store, tx, &RepoPolicy::default(), &stricter);
            assert!(matches!(result, Err(crate::CommitError::PolicyDenied(_))));
        }

        fn test_edit<'a>(
            path: &'a str,
            before: Option<&'a SymbolVersion>,
            after: Option<&'a SymbolVersion>,
        ) -> PolicyEdit<'a> {
            PolicyEdit {
                classify: crate::policy::no_test_classification,
                adapter: None,
                path,
                before,
                after,
                imports: &[],
                dependency_paths: &[],
            }
        }

        fn symbol(kind: &str, body: &str) -> SymbolVersion {
            SymbolVersion {
                symbol_id: "check".into(),
                alive: true,
                language: "text".into(),
                kind: kind.into(),
                display_name: "check".into(),
                namespace: "value".into(),
                container_id: "test-container".into(),
                parent_id: None,
                visibility: "private".into(),
                body: body.into(),
                doc: String::new(),
                contract: Contract::new("text", ""),
                refs: BTreeSet::new(),
                order_rank: 0,
                body_hash: String::new(),
                version_hash: String::new(),
                body_commit: String::new(),
                meta_commit: String::new(),
                last_commit: String::new(),
                sym_ver: 0,
                source_line: None,
            }
        }
    }
}

#[cfg(test)]
mod adapter_advisory_tests {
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
}
