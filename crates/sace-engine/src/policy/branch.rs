//! Main-first branch creation policy evaluation (`[policy.branches]`).

use sace_model::{BranchPolicy, BranchReason, CallerPolicyScope, PolicyViolation};

/// Stable policy rule identifier for main-first branch creation enforcement.
pub const MAIN_FIRST_RULE_ID: &str = "policy.main_first";

const AGENT_DENIED_FIX_HINT: &str = "Work directly on `main` via symbol-level MVCC and cut clean PRs with `sgp pr` / `slice_pr`. For one of the 4 rare cases (experiment, breaking_migration, release, quarantine), ask an administrator to create the branch or opt in via `[policy.branches]` (`allow_agent_create = true`) in `sace.toml` with a typed `reason`.";

/// Evaluate whether `caller` is permitted to create `branch_name` with the optional typed `reason`.
///
/// Returns `Ok(recorded_reason)` when allowed, or a structured [`PolicyViolation`] with
/// `rule_id = MAIN_FIRST_RULE_ID` when denied.
pub fn evaluate_branch_create(
    policy: &BranchPolicy,
    caller: &CallerPolicyScope,
    branch_name: &str,
    reason: Option<BranchReason>,
) -> Result<Option<BranchReason>, Box<PolicyViolation>> {
    // @sace-calls validate_required_reason
    // @sace-calls disallowed_reason_violation
    // @sace-calls format_allowed_reasons
    if caller.is_admin {
        if policy.require_reason_for_admin {
            return validate_required_reason(policy, branch_name, reason, true);
        }
        if let Some(supplied) = reason
            && !policy.allowed_reasons.is_empty()
            && !policy.allowed_reasons.contains(&supplied)
        {
            return Err(disallowed_reason_violation(policy, branch_name, supplied));
        }
        return Ok(reason);
    }

    if !policy.allow_agent_create {
        return Err(Box::new(PolicyViolation {
            rule_id: MAIN_FIRST_RULE_ID.to_owned(),
            code: "main_first_branch_denied".to_owned(),
            path: branch_name.to_owned(),
            symbol_id: None,
            reason: "SACE is main-first: non-admin (Role::Commit) callers cannot create branches by default (`policy.branches.allow_agent_create = false`)".to_owned(),
            fix_hint: AGENT_DENIED_FIX_HINT.to_owned(),
        }));
    }

    validate_required_reason(policy, branch_name, reason, false)
}

fn validate_required_reason(
    policy: &BranchPolicy,
    branch_name: &str,
    reason: Option<BranchReason>,
    is_admin: bool,
) -> Result<Option<BranchReason>, Box<PolicyViolation>> {
    if policy.allowed_reasons.is_empty() {
        return Err(Box::new(PolicyViolation {
            rule_id: MAIN_FIRST_RULE_ID.to_owned(),
            code: "branch_reason_disallowed".to_owned(),
            path: branch_name.to_owned(),
            symbol_id: None,
            reason: "no branch creation reasons are permitted (`policy.branches.allowed_reasons` is empty)".to_owned(),
            fix_hint: "Work directly on `main` via symbol-level MVCC, or configure `[policy.branches].allowed_reasons` in `sace.toml` with one or more of: experiment, breaking_migration, release, quarantine.".to_owned(),
        }));
    }

    match reason {
        Some(supplied) if policy.allowed_reasons.contains(&supplied) => Ok(Some(supplied)),
        Some(supplied) => Err(disallowed_reason_violation(policy, branch_name, supplied)),
        None => {
            let allowed = format_allowed_reasons(&policy.allowed_reasons);
            let subject = if is_admin {
                "administrators (`policy.branches.require_reason_for_admin = true`)"
            } else {
                "non-admin callers (`policy.branches.allow_agent_create = true`)"
            };
            Err(Box::new(PolicyViolation {
                rule_id: MAIN_FIRST_RULE_ID.to_owned(),
                code: "branch_reason_required".to_owned(),
                path: branch_name.to_owned(),
                symbol_id: None,
                reason: format!(
                    "branch creation requires a typed `reason` for {subject}; allowed reasons: {allowed}"
                ),
                fix_hint: format!(
                    "Pass `reason` set to one of [{allowed}], or work directly on `main` and cut PRs with `sgp pr` / `slice_pr`."
                ),
            }))
        }
    }
}

fn disallowed_reason_violation(
    policy: &BranchPolicy,
    branch_name: &str,
    supplied: BranchReason,
) -> Box<PolicyViolation> {
    let allowed = format_allowed_reasons(&policy.allowed_reasons);
    Box::new(PolicyViolation {
        rule_id: MAIN_FIRST_RULE_ID.to_owned(),
        code: "branch_reason_disallowed".to_owned(),
        path: branch_name.to_owned(),
        symbol_id: None,
        reason: format!(
            "branch creation reason `{supplied}` is not permitted by `[policy.branches].allowed_reasons` (allowed: {allowed})"
        ),
        fix_hint: format!(
            "Use one of the allowed reasons [{allowed}], or work directly on `main` and cut PRs with `sgp pr` / `slice_pr`."
        ),
    })
}

fn format_allowed_reasons(reasons: &[BranchReason]) -> String {
    reasons
        .iter()
        .map(|reason| reason.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::{MAIN_FIRST_RULE_ID, evaluate_branch_create};
    use sace_model::{BranchPolicy, BranchReason, CallerPolicyScope};

    fn agent_scope() -> CallerPolicyScope {
        CallerPolicyScope {
            agent_id: "agent-1".to_owned(),
            is_admin: false,
            ..CallerPolicyScope::default()
        }
    }

    fn admin_scope() -> CallerPolicyScope {
        CallerPolicyScope::unrestricted_admin()
    }

    #[test]
    fn default_policy_denies_agent_with_or_without_reason() {
        let policy = BranchPolicy::default();
        for reason in [None, Some(BranchReason::Experiment)] {
            let err = evaluate_branch_create(&policy, &agent_scope(), "feat/x", reason)
                .expect_err("default policy must deny non-admin branch creation");
            assert_eq!(err.rule_id, MAIN_FIRST_RULE_ID);
            assert_eq!(err.code, "main_first_branch_denied");
            assert_eq!(err.path, "feat/x");
            assert!(err.fix_hint.contains("sgp pr"));
        }
    }

    #[test]
    fn default_policy_allows_admin_without_or_with_reason() {
        let policy = BranchPolicy::default();
        assert_eq!(
            evaluate_branch_create(&policy, &admin_scope(), "release/v1", None),
            Ok(None)
        );
        assert_eq!(
            evaluate_branch_create(
                &policy,
                &admin_scope(),
                "release/v1",
                Some(BranchReason::Release)
            ),
            Ok(Some(BranchReason::Release))
        );
    }

    #[test]
    fn admin_with_disallowed_reason_is_denied_even_when_reason_not_required() {
        let policy = BranchPolicy {
            allow_agent_create: false,
            require_reason_for_admin: false,
            allowed_reasons: vec![BranchReason::Release],
        };
        assert_eq!(
            evaluate_branch_create(&policy, &admin_scope(), "release/v1", None),
            Ok(None)
        );
        let err = evaluate_branch_create(
            &policy,
            &admin_scope(),
            "exp/bakeoff",
            Some(BranchReason::Experiment),
        )
        .expect_err("disallowed reason must not be silently accepted");
        assert_eq!(err.rule_id, MAIN_FIRST_RULE_ID);
        assert_eq!(err.code, "branch_reason_disallowed");
    }

    #[test]
    fn admin_requires_allowed_reason_when_configured() {
        let policy = BranchPolicy {
            allow_agent_create: false,
            require_reason_for_admin: true,
            allowed_reasons: vec![BranchReason::Release, BranchReason::BreakingMigration],
        };
        let err = evaluate_branch_create(&policy, &admin_scope(), "release/v1", None)
            .expect_err("missing reason must fail when require_reason_for_admin is true");
        assert_eq!(err.rule_id, MAIN_FIRST_RULE_ID);
        assert_eq!(err.code, "branch_reason_required");

        assert_eq!(
            evaluate_branch_create(
                &policy,
                &admin_scope(),
                "release/v1",
                Some(BranchReason::Release)
            ),
            Ok(Some(BranchReason::Release))
        );
    }

    #[test]
    fn opt_in_agent_requires_allowed_reason() {
        let policy = BranchPolicy {
            allow_agent_create: true,
            require_reason_for_admin: false,
            allowed_reasons: vec![BranchReason::Experiment, BranchReason::Quarantine],
        };
        let missing = evaluate_branch_create(&policy, &agent_scope(), "exp/a", None)
            .expect_err("agent must provide reason");
        assert_eq!(missing.rule_id, MAIN_FIRST_RULE_ID);
        assert_eq!(missing.code, "branch_reason_required");

        let wrong = evaluate_branch_create(
            &policy,
            &agent_scope(),
            "rel/1",
            Some(BranchReason::Release),
        )
        .expect_err("disallowed reason must fail");
        assert_eq!(wrong.rule_id, MAIN_FIRST_RULE_ID);
        assert_eq!(wrong.code, "branch_reason_disallowed");

        assert_eq!(
            evaluate_branch_create(
                &policy,
                &agent_scope(),
                "exp/a",
                Some(BranchReason::Experiment)
            ),
            Ok(Some(BranchReason::Experiment))
        );
    }

    #[test]
    fn empty_allowed_reasons_denies_when_reason_required() {
        let policy = BranchPolicy {
            allow_agent_create: true,
            require_reason_for_admin: true,
            allowed_reasons: Vec::new(),
        };
        for caller in [agent_scope(), admin_scope()] {
            let err =
                evaluate_branch_create(&policy, &caller, "exp/a", Some(BranchReason::Experiment))
                    .expect_err("empty allowed_reasons must deny");
            assert_eq!(err.rule_id, MAIN_FIRST_RULE_ID);
            assert_eq!(err.code, "branch_reason_disallowed");
        }
    }
}
