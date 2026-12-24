use sace_model::{CallerPolicyScope, PolicyViolation, RepoPolicy, SymbolVersion};

/// Normalizes repository-relative paths and globs for policy comparisons.
///
/// # Errors
/// Returns an error for rooted paths, parent traversal, or an empty result.
pub fn normalize_policy_path(raw: &str) -> Result<String, &'static str> {
    if raw.starts_with(['/', '\\']) || raw.as_bytes().get(1) == Some(&b':') || raw.contains('\0') {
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
    let (Ok(glob), Ok(path)) = (normalize_policy_path(glob), normalize_policy_path(path)) else {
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

pub(super) fn any_glob(patterns: &[String], path: &str) -> bool {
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
    pub(crate) resolved_refs: &'a [String],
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

pub(super) fn violation(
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
            tail.trim_start()
                .trim_end_matches(|ch: char| ch.is_whitespace() || matches!(ch, ')' | ']' | ';'))
                == "}"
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
    // @sace-calls check_import_boundaries
    super::boundaries::check_import_boundaries(policy, edit, path)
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
        || super::boundaries::has_import_boundary_rules(policy)
        || !policy.forbid_patterns.is_empty()
        || !policy.forbid_terms.is_empty()
        || !policy.cleanups.is_empty()
        || !policy.branch_protections.is_empty()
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
        resolved_refs: &[],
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
/// ([`crate::LanguageAdapter::module_requests`]) for import boundary rules.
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
    for path in tx.staged_source_writes.keys() {
        check_path(policy, caller, path)?;
    }
    let has_import_rules = super::boundaries::has_import_boundary_rules(policy);
    let writes: BTreeMap<_, _> = derived.iter().chain(&tx.writes).collect();
    let mut symbol_ids: BTreeSet<_> = writes.keys().map(|id| (*id).clone()).collect();
    for symbol in writes.values() {
        symbol_ids.extend(symbol.resolved_deps());
    }
    let base_symbols = store.get_symbols_in_snapshot(snapshot_id, &symbol_ids)?;
    let base = load_policy_containers(
        store,
        tx,
        snapshot_id,
        &writes,
        &base_symbols,
        derived,
        policy,
    )?;
    let after_container = |id| tx.container_writes.get(id).or_else(|| base.get(id));
    for (id, after) in writes {
        let before = base_symbols.get(id).filter(|sv| sv.alive);
        if before.is_none() && !after.alive {
            continue;
        }
        let next = after_container(&after.container_id)
            .ok_or_else(|| CommitError::ContainerNotFound(after.container_id.clone()))?;
        let (mut dep_paths, mut resolved_refs) = (Vec::new(), Vec::new());
        if has_import_rules && after.alive {
            for dep_id in after.resolved_deps() {
                let target = tx
                    .writes
                    .get(&dep_id)
                    .or_else(|| derived.get(&dep_id))
                    .or_else(|| base_symbols.get(&dep_id));
                if let Some(target) = target
                    && let Some(container) = after_container(&target.container_id)
                {
                    dep_paths.push(container.path_meta.clone());
                    resolved_refs.push(dep_id);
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
                resolved_refs: &[],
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
            check_test_weakening(
                policy,
                &source,
                &path,
                old.kind.eq_ignore_ascii_case("test"),
            )
            .map_err(denied)?;
        }
        let mut imports = Vec::new();
        if after.alive && has_import_rules {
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
            resolved_refs: &resolved_refs,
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
                resolved_refs: &[],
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
        let dep_paths: Vec<String> = if changed {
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
            resolved_refs: &[],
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

    if !is_active(policy, caller) {
        return Ok(());
    }
    let has_import_rules = super::boundaries::has_import_boundary_rules(policy);
    check_term_policy_change(before, after, policy)?;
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
                    resolved_refs: &[],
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
                    || before.containers.get(&old.container_id).is_none_or(|c| {
                        normalize_policy_path(&c.path_meta).as_deref() != Ok("sace.toml")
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
                resolved_refs: &[],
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
        let (mut dep_paths, mut resolved_refs, mut imports) = (Vec::new(), Vec::new(), Vec::new());
        if new.alive && has_import_rules {
            for dep_id in new.resolved_deps() {
                if let Some(dep) = after.symbols.get(&dep_id)
                    && let Some(c) = container_after(&dep.container_id)
                {
                    dep_paths.push(c.path_meta.clone());
                    resolved_refs.push(dep_id);
                }
            }
            imports.clone_from(&next.external_imports);
            if let Some(adapter) = adapter {
                imports.extend(adapter.module_requests(new));
            }
        }
        let edit = PolicyEdit {
            classify,
            adapter,
            path: &next.path_meta,
            before: old,
            after: Some(new),
            imports: &imports,
            dependency_paths: &dep_paths,
            resolved_refs: &resolved_refs,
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
                resolved_refs: &[],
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
            resolved_refs: &[],
        };
        evaluate_stage_policy(policy, caller, &edit)?;
    }
    Ok(())
}

/// Read only containers required by explicit and derived writes and their dependencies.
fn load_policy_containers(
    store: &dyn crate::ObjectStore,
    tx: &crate::TxHandle,
    snapshot_id: &str,
    writes: &std::collections::BTreeMap<&sace_model::SymbolId, &SymbolVersion>,
    base_symbols: &std::collections::BTreeMap<sace_model::SymbolId, SymbolVersion>,
    derived: &std::collections::BTreeMap<sace_model::SymbolId, SymbolVersion>,
    policy: &RepoPolicy,
) -> Result<
    std::collections::BTreeMap<sace_model::ContainerId, sace_model::Container>,
    crate::CommitError,
> {
    use crate::CommitError;

    // @sace-calls load_policy_containers
    // @sace-calls check_term_policy_change
    let mut container_ids = tx.container_ops().touched();
    container_ids.extend(tx.order_touched.iter().cloned());
    container_ids.extend(writes.values().map(|sv| sv.container_id.clone()));
    if !policy.forbid_terms.is_empty() || !policy.cleanups.is_empty() {
        container_ids.extend(
            writes
                .keys()
                .filter_map(|id| base_symbols.get(*id))
                .map(|symbol| symbol.container_id.clone()),
        );
        let before = store.get_container_slice(snapshot_id, &container_ids)?;
        let after = crate::apply_overlay_full(
            &before,
            &tx.writes,
            derived,
            tx.container_ops(),
            &tx.order_touched,
            0,
            None,
        );
        check_term_policy_change(&before, &after, policy).map_err(CommitError::PolicyDenied)?;
    }
    container_ids.extend(base_symbols.values().map(|sv| sv.container_id.clone()));
    for container in tx.container_writes.values() {
        container_ids.extend(
            container
                .dep_order
                .iter()
                .map(|dep| dep.container_id.clone()),
        );
    }
    store
        .get_containers_in_snapshot(snapshot_id, &container_ids)
        .map_err(CommitError::from)
}

// These calls cross the policy and cleanup modules.
// @sace-calls check_forbid_terms
// @sace-calls check_cleanup_ratchet
fn check_term_policy_change(
    before: &sace_model::Snapshot,
    after: &sace_model::Snapshot,
    policy: &RepoPolicy,
) -> Result<(), Box<PolicyViolation>> {
    match crate::cleanup::check_forbid_terms(before, after, &policy.forbid_terms)
        .or_else(|| crate::cleanup::check_cleanup_ratchet(before, after, &policy.cleanups))
    {
        Some(violation) => Err(Box::new(violation)),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests;

/// One denial that names every violation: the first keeps its rule, path and symbol, and its
/// reason lists the others with their fix hints. `Ok` when there is none.
pub(crate) fn deny_all(violations: Vec<PolicyViolation>) -> Result<(), crate::CommitError> {
    let mut violations = violations.into_iter();
    let Some(mut first) = violations.next() else {
        return Ok(());
    };
    let others: Vec<String> = violations
        .map(|v| format!("[{}] {}: {}. {}", v.rule_id, v.path, v.reason, v.fix_hint))
        .collect();
    if !others.is_empty() {
        first.reason = format!(
            "{} (+{} more policy violation(s): {})",
            first.reason,
            others.len(),
            others.join("; ")
        );
    }
    Err(crate::CommitError::PolicyDenied(Box::new(first)))
}
