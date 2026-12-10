//! `[policy]` TOML parsing and `SgpServer` policy-loading helpers.

use super::{ConfigIssue, Value, normalize_rel_path};
use parser::{check_policy_id, check_policy_strings, check_required_policy_strings, config_json};
use sace_adapter_text::pattern::Pattern;
use sace_model::{CleanupGate, ForbidTermRule};
use std::collections::BTreeSet;

fn check_boundary_rules<'a>(
    policy: &'a sace_model::RepoPolicy,
    ids: &mut BTreeSet<&'a str>,
    issues: &mut Vec<ConfigIssue>,
) {
    // @sace-calls check_optional_reason
    for (index, rule) in policy.forbid_imports.iter().enumerate() {
        let key = format!("policy.forbid_imports[{index}]");
        check_policy_id(&key, &rule.id, ids, issues);
        check_required_policy_strings(&key, "from", &rule.from, true, issues);
        check_required_policy_strings(&key, "to", &rule.to, false, issues);
        check_policy_strings(&format!("{key}.exclude"), &rule.exclude, true, issues);
    }
    for (index, rule) in policy.allow_only.iter().enumerate() {
        let key = format!("policy.allow_only[{index}]");
        check_policy_id(&key, &rule.id, ids, issues);
        check_required_policy_strings(&key, "from", &rule.from, true, issues);
        check_required_policy_strings(&key, "allow", &rule.allow, false, issues);
        check_policy_strings(&format!("{key}.exclude"), &rule.exclude, true, issues);
        check_optional_reason(&key, rule.reason.as_deref(), issues);
    }
    for (index, rule) in policy.seal_inbound_to.iter().enumerate() {
        let key = format!("policy.seal_inbound_to[{index}]");
        check_policy_id(&key, &rule.id, ids, issues);
        check_required_policy_strings(&key, "target", &rule.target, false, issues);
        check_required_policy_strings(&key, "allow_from", &rule.allow_from, true, issues);
        check_policy_strings(&format!("{key}.exclude"), &rule.exclude, true, issues);
        check_optional_reason(&key, rule.reason.as_deref(), issues);
    }
}

fn check_optional_reason(key: &str, reason: Option<&str>, issues: &mut Vec<ConfigIssue>) {
    if let Some(reason) = reason
        && (reason.trim().is_empty() || reason.contains('\0'))
    {
        issues.push(ConfigIssue::new(
            format!("{key}.reason"),
            "must be non-empty and contain no NUL",
        ));
    }
}

fn check_forbid_terms<'a>(
    rules: &'a [ForbidTermRule],
    ids: &mut BTreeSet<&'a str>,
    issues: &mut Vec<ConfigIssue>,
) {
    // @sace-calls check_term_paths
    // @sace-calls check_scopes
    for (index, rule) in rules.iter().enumerate() {
        let key = format!("policy.forbid_terms[{index}]");
        check_policy_id(&key, &rule.id, ids, issues);
        check_required_policy_strings(&key, "terms", &rule.terms, false, issues);
        check_term_paths(&key, &rule.paths, &rule.exclude, issues);
        check_scopes(&key, &rule.scopes, issues);
    }
}

pub(in crate::repo_config) fn parse_cleanups(
    value: Value,
    issues: &mut Vec<ConfigIssue>,
) -> Vec<CleanupGate> {
    let Value::Array(items) = value else {
        issues.push(ConfigIssue::new("cleanup", "must be a [[cleanup]] array"));
        return Vec::new();
    };
    let mut cleanups: Vec<CleanupGate> = Vec::new();
    for (index, item) in items.into_iter().enumerate() {
        let key = format!("cleanup[{index}]");
        match serde_json::from_value(config_json(item)) {
            Ok(cleanup) => cleanups.push(cleanup),
            Err(error) => issues.push(ConfigIssue::new(key, error.to_string())),
        }
    }
    let mut ids = BTreeSet::new();
    for (index, cleanup) in cleanups.iter().enumerate() {
        let key = format!("cleanup[{index}]");
        check_policy_id(&key, &cleanup.id, &mut ids, issues);
        check_required_policy_strings(&key, "forbid", &cleanup.forbid, false, issues);
        check_term_paths(&key, &cleanup.paths, &cleanup.exclude, issues);
        check_scopes(&key, &cleanup.scopes, issues);
    }
    cleanups
}

fn check_term_paths(
    key: &str,
    paths: &[String],
    exclude: &[String],
    issues: &mut Vec<ConfigIssue>,
) {
    if paths.is_empty() {
        issues.push(ConfigIssue::new(
            format!("{key}.paths"),
            "must not be empty",
        ));
    }
    for (field, globs) in [("paths", paths), ("exclude", exclude)] {
        for (index, glob) in globs.iter().enumerate() {
            if let Err(error) = normalize_rel_path(glob).and_then(|_| Pattern::parse(glob)) {
                issues.push(ConfigIssue::new(format!("{key}.{field}[{index}]"), error));
            }
        }
    }
}

fn check_scopes(key: &str, scopes: &[sace_model::TermScope], issues: &mut Vec<ConfigIssue>) {
    if scopes.is_empty() {
        issues.push(ConfigIssue::new(
            format!("{key}.scopes"),
            "must not be empty",
        ));
    }
}

pub(super) mod parser {
    use super::super::{ConfigIssue, Value, normalize_rel_path};
    use std::collections::BTreeSet;

    pub(in crate::repo_config) fn parse_policy(
        value: Value,
        issues: &mut Vec<ConfigIssue>,
    ) -> sace_model::RepoPolicy {
        // @sace-calls check_boundary_rules
        // @sace-calls check_forbid_terms
        // @sace-calls check_branch_protections
        // @sace-calls check_branch_policy
        let policy: sace_model::RepoPolicy = match serde_json::from_value(config_json(value)) {
            Ok(policy) => policy,
            Err(error) => {
                issues.push(ConfigIssue::new("policy", error.to_string()));
                return sace_model::RepoPolicy::default();
            }
        };
        let mut ids = BTreeSet::new();
        check_policy_strings(
            "policy.protected_paths",
            &policy.protected_paths,
            true,
            issues,
        );
        check_policy_strings(
            "policy.deny_delete_symbol_kinds",
            &policy.deny_delete_symbol_kinds,
            false,
            issues,
        );
        super::check_boundary_rules(&policy, &mut ids, issues);
        for (index, rule) in policy.forbid_patterns.iter().enumerate() {
            let key = format!("policy.forbid_patterns[{index}]");
            check_policy_id(&key, &rule.id, &mut ids, issues);
            check_required_policy_strings(&key, "paths", &rule.paths, true, issues);
            check_required_policy_strings(&key, "patterns", &rule.patterns, false, issues);
            check_policy_strings(&format!("{key}.exclude"), &rule.exclude, true, issues);
        }
        super::check_forbid_terms(&policy.forbid_terms, &mut ids, issues);
        for (index, rule) in policy.adapter_rules.iter().enumerate() {
            let key = format!("policy.adapter_rules[{index}]");
            check_policy_id(&key, &rule.id, &mut ids, issues);
            check_required_policy_strings(&key, "paths", &rule.paths, true, issues);
            check_required_policy_strings(&key, "rules", &rule.rules, false, issues);
            check_policy_strings(&format!("{key}.exclude"), &rule.exclude, true, issues);
        }
        super::check_branch_protections(&policy.branch_protections, issues);
        super::check_branch_policy(&policy.branches, issues);
        for (warn_key, warn, max_key, max) in [
            (
                "policy.warn_container_lines",
                policy.warn_container_lines,
                "policy.max_container_lines",
                policy.max_container_lines,
            ),
            (
                "policy.warn_symbol_lines",
                policy.warn_symbol_lines,
                "policy.max_symbol_lines",
                policy.max_symbol_lines,
            ),
        ] {
            if max == Some(0) {
                issues.push(ConfigIssue::new(max_key, "must be at least 1"));
            }
            if warn == Some(0) {
                issues.push(ConfigIssue::new(warn_key, "must be at least 1"));
            } else if let (Some(warn), Some(max)) = (warn, max)
                && warn > max
            {
                issues.push(ConfigIssue::new(
                    warn_key,
                    format!("must be at most {max_key}"),
                ));
            }
        }
        if let Some(min_lines) = policy.min_spillover_lines {
            if min_lines == 0 {
                issues.push(ConfigIssue::new(
                    "policy.min_spillover_lines",
                    "must be at least 1",
                ));
            } else if let Some(cap) = policy.max_container_lines.or(policy.warn_container_lines)
                && min_lines.saturating_mul(2) > cap
            {
                issues.push(ConfigIssue::new(
                    "policy.min_spillover_lines",
                    "must be at most half of the configured container line cap",
                ));
            }
        }
        policy
    }

    pub(super) fn config_json(value: Value) -> serde_json::Value {
        match value {
            Value::String(value) => serde_json::Value::String(value),
            Value::Bool(value) => serde_json::Value::Bool(value),
            Value::Integer(value) => serde_json::Value::Number(value.into()),
            Value::Array(items) => {
                serde_json::Value::Array(items.into_iter().map(config_json).collect())
            }
            Value::Table(fields) => serde_json::Value::Object(
                fields
                    .into_iter()
                    .map(|(key, value)| (key, config_json(value)))
                    .collect(),
            ),
        }
    }

    pub(super) fn check_policy_id<'a>(
        key: &str,
        id: &'a str,
        ids: &mut BTreeSet<&'a str>,
        issues: &mut Vec<ConfigIssue>,
    ) {
        if id.trim().is_empty() || !ids.insert(id) {
            issues.push(ConfigIssue::new(
                format!("{key}.id"),
                "must be non-empty and unique",
            ));
        }
    }

    pub(super) fn check_required_policy_strings(
        key: &str,
        field: &str,
        values: &[String],
        glob: bool,
        issues: &mut Vec<ConfigIssue>,
    ) {
        let key = format!("{key}.{field}");
        if values.is_empty() {
            issues.push(ConfigIssue::new(&key, "must contain at least one entry"));
        }
        check_policy_strings(&key, values, glob, issues);
    }

    pub(super) fn check_policy_strings(
        key: &str,
        values: &[String],
        glob: bool,
        issues: &mut Vec<ConfigIssue>,
    ) {
        for (index, value) in values.iter().enumerate() {
            let error = if value.trim().is_empty() || value.contains('\0') {
                Some("must be non-empty and contain no NUL".to_string())
            } else if glob {
                normalize_rel_path(value).err()
            } else {
                None
            };
            if let Some(error) = error {
                issues.push(ConfigIssue::new(format!("{key}[{index}]"), error));
            }
        }
    }
}

pub(crate) fn collect_effective_branch_protections(
    store: &dyn sace_engine::ObjectStore,
    target_ref: &str,
    repo_root: Option<&std::path::Path>,
) -> Result<Vec<sace_model::BranchProtection>, String> {
    let mut rules = BTreeSet::new();
    let mut load_if_present = |ref_name: &str| -> Result<(), String> {
        match store.get_ref(ref_name) {
            Ok(head) => {
                let commit = store.get_commit(&head).map_err(|e| e.to_string())?;
                let policy = crate::SgpServer::load_repo_policy_at_snapshot(
                    store,
                    &commit.snapshot_id,
                    repo_root,
                )?;
                rules.extend(policy.branch_protections);
                Ok(())
            }
            Err(sace_engine::StoreError::RefNotFound(_)) => Ok(()),
            Err(error) => Err(error.to_string()),
        }
    };
    load_if_present(target_ref)?;
    if target_ref != crate::branches::MAIN_REF {
        load_if_present(crate::branches::MAIN_REF)?;
    }
    Ok(rules.into_iter().collect())
}

pub(crate) fn load_checked_commit_policy(
    store: &dyn sace_engine::ObjectStore,
    target_ref: &str,
    snapshot_id: &str,
    repo_root: Option<&std::path::Path>,
) -> Result<sace_model::RepoPolicy, sace_engine::CommitError> {
    let mut policy = crate::SgpServer::load_repo_policy_at_snapshot(store, snapshot_id, repo_root)
        .map_err(sace_engine::CommitError::PolicyUnavailable)?;
    if target_ref != crate::branches::MAIN_REF {
        let extra = collect_effective_branch_protections(store, target_ref, repo_root)
            .map_err(sace_engine::CommitError::PolicyUnavailable)?;
        let merged: BTreeSet<sace_model::BranchProtection> =
            policy.branch_protections.into_iter().chain(extra).collect();
        policy.branch_protections = merged.into_iter().collect();
    }
    if let Err(err) = sace_engine::review_packet::check_branch_protection(
        &policy.branch_protections,
        target_ref,
        sace_model::BranchAction::DirectWrite,
    ) {
        return Err(sace_engine::CommitError::PolicyDenied(Box::new(
            sace_engine::review_packet::protected_ref_policy_violation(&err),
        )));
    }
    Ok(policy)
}

mod tools {
    use crate::{SgpServer, repo_config, str_param};
    use sace_engine::{CommitError, ObjectStore};
    use serde_json::{Value, json};
    use std::{fs, path::Path};

    impl SgpServer {
        /// Set caller scope from the authenticated host, never from tool arguments.
        pub fn set_caller_policy_scope(&mut self, caller: sace_model::CallerPolicyScope) {
            self.commit_engine.set_caller_policy_scope(caller);
        }

        /// Read write policy from the head of a target ref.
        ///
        /// # Errors
        /// Returns a diagnostic if the ref or its policy cannot be read.
        pub fn load_repo_policy(
            store: &dyn ObjectStore,
            target_ref: &str,
        ) -> Result<sace_model::RepoPolicy, String> {
            Self::load_repo_policy_with_root(store, target_ref, None)
        }

        /// Read write policy from the head of a target ref, with a host-root fallback.
        ///
        /// # Errors
        /// Returns a diagnostic if a policy source cannot be read or parsed.
        pub fn load_repo_policy_with_root(
            store: &dyn ObjectStore,
            target_ref: &str,
            repo_root: Option<&Path>,
        ) -> Result<sace_model::RepoPolicy, String> {
            let head = store
                .get_ref(target_ref)
                .map_err(|error| error.to_string())?;
            let commit = store.get_commit(&head).map_err(|error| error.to_string())?;
            Self::load_repo_policy_at_snapshot(store, &commit.snapshot_id, repo_root)
        }

        /// Read effective branch protection rules governing `target_ref` (union of `target_ref`
        /// and `main`, deduplicated and sorted).
        ///
        /// # Errors
        /// Returns a diagnostic if an active policy source cannot be read or parsed.
        pub fn load_effective_branch_protections(
            store: &dyn ObjectStore,
            target_ref: &str,
            repo_root: Option<&Path>,
        ) -> Result<Vec<sace_model::BranchProtection>, String> {
            // @sace-calls collect_effective_branch_protections
            super::collect_effective_branch_protections(store, target_ref, repo_root)
        }

        /// Load write policy at `snapshot_id`, merge `main` branch protections, and enforce
        /// `BranchAction::DirectWrite` for `target_ref`.
        ///
        /// # Errors
        /// Returns `CommitError::PolicyDenied` on protected-ref violation or `PolicyUnavailable`.
        pub fn load_commit_policy_at_snapshot(
            store: &dyn ObjectStore,
            target_ref: &str,
            snapshot_id: &str,
            repo_root: Option<&Path>,
        ) -> Result<sace_model::RepoPolicy, CommitError> {
            // @sace-calls load_checked_commit_policy
            super::load_checked_commit_policy(store, target_ref, snapshot_id, repo_root)
        }

        /// Read write policy from the snapshot the commit would replace.
        ///
        /// # Errors
        /// Returns a diagnostic if a policy source cannot be read or parsed.
        pub fn load_repo_policy_at_snapshot(
            store: &dyn ObjectStore,
            snapshot_id: &str,
            repo_root: Option<&Path>,
        ) -> Result<sace_model::RepoPolicy, String> {
            if let Some(config) = repo_config::snapshot::load(store, snapshot_id)
                .map_err(|error| error.to_string())?
            {
                return Ok(config.policy);
            }
            let Some(root) = repo_root else {
                return Ok(sace_model::RepoPolicy::default());
            };
            let path = root.join(repo_config::CONFIG_PATH);
            match fs::read_to_string(&path) {
                Ok(text) => repo_config::RepoConfig::parse(&text)
                    .map(|config| config.policy)
                    .map_err(|issues| {
                        repo_config::render_issues(repo_config::CONFIG_PATH, &issues)
                    }),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    Ok(sace_model::RepoPolicy::default())
                }
                Err(error) => Err(format!("cannot read `{}`: {error}", path.display())),
            }
        }

        /// Actionable `fix_hint` for a multi-item symbol body rejection (#320).
        pub(crate) fn multi_item_fix_hint(message: &str) -> &'static str {
            if message.contains("impl member") {
                "Each symbol holds one Rust impl member. Keep the edited member in `edit`, and use `create` (`create_symbol`) with `parent_id` or `within` to add additional members to the impl block."
            } else {
                "Each symbol holds one top-level Rust item. Keep the edited item in `edit`, and use `create` (`create_symbol`) to add each additional top-level item."
            }
        }

        pub(crate) fn policy_tool_error(detail: &mut Option<Value>, error: &CommitError) -> String {
            match error {
                CommitError::PolicyDenied(violation) => {
                    *detail = Some(json!({
                        "error_code": "POLICY_DENIED",
                        "policy_violation": violation,
                    }));
                }
                CommitError::AnalysisFailed { symbol_id, message }
                    if message.contains("must contain exactly one") =>
                {
                    *detail = Some(json!({
                        "code": "multi_item_body",
                        "symbol_id": symbol_id,
                        "fix_hint": Self::multi_item_fix_hint(message),
                    }));
                }
                _ => {}
            }
            error.to_string()
        }

        pub(crate) fn check_move_paths(&self, params: &Value) -> Result<(), CommitError> {
            if params.get("dry_run").and_then(Value::as_bool) == Some(true) {
                return Ok(());
            }
            if let Some(moves) = params.get("moves").and_then(Value::as_array) {
                for request in moves {
                    for path in ["from_path", "to_path"] {
                        if let Some(path) = str_param(request, path) {
                            self.commit_engine.check_path_policy(path.trim())?;
                        }
                    }
                }
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests;

fn check_branch_protections(rules: &[sace_model::BranchProtection], issues: &mut Vec<ConfigIssue>) {
    for (index, rule) in rules.iter().enumerate() {
        let key = format!("policy.branch_protections[{index}].ref_pattern");
        let pattern = rule.ref_pattern.as_str();
        if pattern.is_empty() {
            issues.push(ConfigIssue::new(key, "must be non-empty"));
            continue;
        }
        if pattern.len() > crate::branches::MAX_BRANCH_NAME_LEN {
            issues.push(ConfigIssue::new(
                key,
                format!("longer than {} bytes", crate::branches::MAX_BRANCH_NAME_LEN),
            ));
            continue;
        }
        if pattern
            .chars()
            .any(|c| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '/' | '-' | '*' | '?')))
        {
            issues.push(ConfigIssue::new(
                key,
                "may only contain [A-Za-z0-9._/*?-] characters",
            ));
            continue;
        }
        if pattern.contains("..") {
            issues.push(ConfigIssue::new(key, "must not contain `..`"));
            continue;
        }
        if pattern.starts_with('/') || pattern.ends_with('/') {
            issues.push(ConfigIssue::new(key, "must not start or end with `/`"));
            continue;
        }
        if pattern.contains("//") {
            issues.push(ConfigIssue::new(key, "must not contain empty `//` segment"));
        }
    }
}

impl crate::SgpServer {
    /// Load effective repo-wide policy: prefers `main` when present so older refs cannot bypass
    /// `main` policy, falling back to `target_ref`, and failing closed if `sace.toml` is invalid.
    ///
    /// # Errors
    /// Returns a diagnostic if an active policy source cannot be read or parsed.
    pub fn load_effective_repo_policy(
        store: &dyn sace_engine::ObjectStore,
        target_ref: &str,
        repo_root: Option<&std::path::Path>,
    ) -> Result<sace_model::RepoPolicy, String> {
        match store.get_ref(crate::branches::MAIN_REF) {
            Ok(head) => {
                let commit = store.get_commit(&head).map_err(|error| error.to_string())?;
                Self::load_repo_policy_at_snapshot(store, &commit.snapshot_id, repo_root)
            }
            Err(sace_engine::StoreError::RefNotFound(_)) => {
                Self::load_repo_policy_with_root(store, target_ref, repo_root)
            }
            Err(error) => Err(error.to_string()),
        }
    }
}

fn check_branch_policy(policy: &sace_model::BranchPolicy, issues: &mut Vec<ConfigIssue>) {
    if (policy.allow_agent_create || policy.require_reason_for_admin)
        && policy.allowed_reasons.is_empty()
    {
        issues.push(ConfigIssue::new(
            "policy.branches.allowed_reasons",
            "must contain at least one reason when branch creation requires a reason",
        ));
    }
}
