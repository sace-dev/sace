//! `[policy]` TOML parsing and `SgpServer` policy-loading helpers.

pub(super) mod parser {
    use super::super::{ConfigIssue, Value, normalize_rel_path};
    use std::collections::BTreeSet;

    pub(in crate::repo_config) fn parse_policy(
        value: Value,
        issues: &mut Vec<ConfigIssue>,
    ) -> sace_model::RepoPolicy {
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
        for (index, rule) in policy.forbid_imports.iter().enumerate() {
            let key = format!("policy.forbid_imports[{index}]");
            check_policy_id(&key, &rule.id, &mut ids, issues);
            check_required_policy_strings(&key, "from", &rule.from, true, issues);
            check_required_policy_strings(&key, "to", &rule.to, false, issues);
        }
        for (index, rule) in policy.forbid_patterns.iter().enumerate() {
            let key = format!("policy.forbid_patterns[{index}]");
            check_policy_id(&key, &rule.id, &mut ids, issues);
            check_required_policy_strings(&key, "paths", &rule.paths, true, issues);
            check_required_policy_strings(&key, "patterns", &rule.patterns, false, issues);
            check_policy_strings(&format!("{key}.exclude"), &rule.exclude, true, issues);
        }
        for (index, rule) in policy.adapter_rules.iter().enumerate() {
            let key = format!("policy.adapter_rules[{index}]");
            check_policy_id(&key, &rule.id, &mut ids, issues);
            check_required_policy_strings(&key, "paths", &rule.paths, true, issues);
            check_required_policy_strings(&key, "rules", &rule.rules, false, issues);
            check_policy_strings(&format!("{key}.exclude"), &rule.exclude, true, issues);
        }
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
        policy
    }

    fn config_json(value: Value) -> serde_json::Value {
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

    fn check_policy_id<'a>(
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

    fn check_required_policy_strings(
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

    fn check_policy_strings(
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

mod tools {
    use crate::{SgpServer, repo_config, str_param};
    use sace_engine::{CommitError, ObjectStore};
    use serde_json::{Value, json};
    use std::{fs, path::Path};

    impl SgpServer {
        /// Set caller scope from the authenticated host, never from MCP tool arguments.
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

        pub(crate) fn policy_tool_error(detail: &mut Option<Value>, error: &CommitError) -> String {
            if let CommitError::PolicyDenied(violation) = error {
                *detail = Some(json!({
                    "error_code": "POLICY_DENIED",
                    "policy_violation": violation,
                }));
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
