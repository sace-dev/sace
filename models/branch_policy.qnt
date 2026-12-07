// -*- mode: Bluespec; -*-
// Model 41: Main-first branch creation policy, typed reasons, and audit trail (Issue #367).
// Which refs `delete_branch` may remove is modeled in `branch_delete.qnt`.
module branch_policy {
  const BUG_COMMIT_BYPASS_ALLOW_AGENT: bool  const BUG_COMMIT_ALLOW_NONE_REASON: bool
  const BUG_READ_CAN_CREATE: bool            const BUG_ADMIN_SKIP_REQUIRED_REASON: bool
  const BUG_DELETE_MAIN: bool                const BUG_SKIP_AUDIT_ON_CREATE: bool

  pure val ROLE_READ = "read"  pure val ROLE_COMMIT = "commit"  pure val ROLE_ADMIN = "admin"
  pure val ROLES: Set[str] = Set(ROLE_READ, ROLE_COMMIT, ROLE_ADMIN)
  pure val REASON_NONE = "none"  pure val REASON_EXPERIMENT = "experiment"
  pure val REASON_BREAKING_MIGRATION = "breaking_migration"
  pure val REASON_RELEASE = "release"  pure val REASON_QUARANTINE = "quarantine"
  pure val ALL_REASONS: Set[str] = Set(
    REASON_EXPERIMENT, REASON_BREAKING_MIGRATION, REASON_RELEASE, REASON_QUARANTINE
  )
  pure val REASONS: Set[str] = ALL_REASONS.union(Set(REASON_NONE))
  pure val MAIN_BRANCH = "main"  pure val BRANCH_NAMES: Set[str] = Set(MAIN_BRANCH, "exp1", "rel1")
  pure val ALLOWED_REASON_SETS: Set[Set[str]] = Set(
    Set(), Set(REASON_EXPERIMENT), Set(REASON_EXPERIMENT, REASON_RELEASE),
    Set(REASON_BREAKING_MIGRATION, REASON_QUARANTINE), ALL_REASONS
  )

  type Policy = { allow_agent_create: bool, require_reason_for_admin: bool, allowed_reasons: Set[str] }
  type AuditRecord = {
    creator_role: str, reason: str, reason_was_allowed: bool, require_admin_reason_at_creation: bool
  }
  pure val DEFAULT_POLICY: Policy = {
    allow_agent_create: false, require_reason_for_admin: false, allowed_reasons: ALL_REASONS
  }

  pure def rmAudit(m: str -> AuditRecord, k: str): str -> AuditRecord =
    m.keys().exclude(Set(k)).mapBy(x => m.get(x))

  pure def canCreateBranch(p: Policy, role: str, reason: str): bool =
    if (role == ROLE_READ) BUG_READ_CAN_CREATE
    else if (role == ROLE_ADMIN)
      if (p.require_reason_for_admin and not(BUG_ADMIN_SKIP_REQUIRED_REASON))
        reason != REASON_NONE and p.allowed_reasons.contains(reason)
      else
        reason == REASON_NONE or
        (reason != REASON_NONE and (p.allowed_reasons.size() == 0 or p.allowed_reasons.contains(reason)))
    else
      (p.allow_agent_create or BUG_COMMIT_BYPASS_ALLOW_AGENT) and
      ((reason != REASON_NONE and p.allowed_reasons.contains(reason)) or
       (BUG_COMMIT_ALLOW_NONE_REASON and reason == REASON_NONE))

  var branches: Set[str]  var audit: str -> AuditRecord
  var policy: Policy      var allowAgentEverEnabled: bool  var lastAction: str

  action init = all {
    branches' = Set(MAIN_BRANCH), audit' = Map(), policy' = DEFAULT_POLICY,
    allowAgentEverEnabled' = false, lastAction' = "init",
  }

  action CreateBranch(role: str, branchName: str, reason: str): bool = {
    val rec: AuditRecord = {
      creator_role: role, reason: reason,
      reason_was_allowed: reason != REASON_NONE and policy.allowed_reasons.contains(reason),
      require_admin_reason_at_creation: policy.require_reason_for_admin,
    }
    all {
      branchName != MAIN_BRANCH, not(branches.contains(branchName)),
      canCreateBranch(policy, role, reason),
      branches' = branches.union(Set(branchName)),
      audit' = if (BUG_SKIP_AUDIT_ON_CREATE) audit else audit.put(branchName, rec),
      policy' = policy, allowAgentEverEnabled' = allowAgentEverEnabled, lastAction' = "create",
    }
  }

  action DeleteBranch(branchName: str): bool = all {
    BUG_DELETE_MAIN or branchName != MAIN_BRANCH, branches.contains(branchName),
    branches' = branches.exclude(Set(branchName)), audit' = rmAudit(audit, branchName),
    policy' = policy, allowAgentEverEnabled' = allowAgentEverEnabled, lastAction' = "delete",
  }

  action UpdatePolicy(role: str, allowAgent: bool, reqAdminReason: bool, allowed: Set[str]): bool = all {
    role == ROLE_ADMIN,
    policy' = { allow_agent_create: allowAgent, require_reason_for_admin: reqAdminReason, allowed_reasons: allowed },
    allowAgentEverEnabled' = (allowAgentEverEnabled or allowAgent),
    branches' = branches, audit' = audit, lastAction' = "update_policy",
  }

  action step = {
    nondet role = ROLES.oneOf()         nondet branchName = BRANCH_NAMES.oneOf()
    nondet reason = REASONS.oneOf()     nondet allowAgent = Set(false, true).oneOf()
    nondet reqAdminReason = Set(false, true).oneOf()
    nondet allowed = ALLOWED_REASON_SETS.oneOf()
    any {
      CreateBranch(role, branchName, reason),
      DeleteBranch(branchName),
      UpdatePolicy(role, allowAgent, reqAdminReason, allowed),
    }
  }

  val InvMainProtected = branches.contains(MAIN_BRANCH)
  val InvAuditComplete = audit.keys() == branches.exclude(Set(MAIN_BRANCH))
  val InvNoDefaultAgentBranch =
    not(allowAgentEverEnabled) implies audit.keys().forall(b => audit.get(b).creator_role != ROLE_COMMIT)
  val InvAgentBranchHasAllowedReason =
    audit.keys().forall(b => audit.get(b).creator_role == ROLE_COMMIT implies
      (audit.get(b).reason != REASON_NONE and audit.get(b).reason_was_allowed))
  val InvReadNeverCreates = audit.keys().forall(b => audit.get(b).creator_role != ROLE_READ)
  val InvAdminReasonWhenRequired =
    audit.keys().forall(b => (audit.get(b).creator_role == ROLE_ADMIN and audit.get(b).require_admin_reason_at_creation)
      implies (audit.get(b).reason != REASON_NONE and audit.get(b).reason_was_allowed))
  val invAll = and {
    InvMainProtected, InvAuditComplete, InvNoDefaultAgentBranch,
    InvAgentBranchHasAllowedReason, InvReadNeverCreates, InvAdminReasonWhenRequired,
  }

  val obsAdminDefaultCreate = not(allowAgentEverEnabled) and
    audit.keys().exists(b => audit.get(b).creator_role == ROLE_ADMIN and audit.get(b).reason == REASON_NONE)
  val obsAgentAllowedCreate =
    audit.keys().exists(b => audit.get(b).creator_role == ROLE_COMMIT and audit.get(b).reason_was_allowed)
  val obsAdminRequiredReasonCreate = audit.keys().exists(b =>
    audit.get(b).creator_role == ROLE_ADMIN and audit.get(b).require_admin_reason_at_creation and audit.get(b).reason_was_allowed)
  val obsAdminEmptyAllowedSetCreate = policy.allowed_reasons.size() == 0 and not(policy.require_reason_for_admin) and
    audit.keys().exists(b => audit.get(b).creator_role == ROLE_ADMIN and audit.get(b).reason != REASON_NONE)
  val obsDeleteBranch = lastAction == "delete" and branches == Set(MAIN_BRANCH)
}

module branch_policy_real { import branch_policy(BUG_COMMIT_BYPASS_ALLOW_AGENT=false, BUG_COMMIT_ALLOW_NONE_REASON=false, BUG_READ_CAN_CREATE=false, BUG_ADMIN_SKIP_REQUIRED_REASON=false, BUG_DELETE_MAIN=false, BUG_SKIP_AUDIT_ON_CREATE=false).* }
module branch_policy_bug_commit_bypass_allow_agent { import branch_policy(BUG_COMMIT_BYPASS_ALLOW_AGENT=true, BUG_COMMIT_ALLOW_NONE_REASON=false, BUG_READ_CAN_CREATE=false, BUG_ADMIN_SKIP_REQUIRED_REASON=false, BUG_DELETE_MAIN=false, BUG_SKIP_AUDIT_ON_CREATE=false).* }
module branch_policy_bug_commit_allow_none_reason { import branch_policy(BUG_COMMIT_BYPASS_ALLOW_AGENT=false, BUG_COMMIT_ALLOW_NONE_REASON=true, BUG_READ_CAN_CREATE=false, BUG_ADMIN_SKIP_REQUIRED_REASON=false, BUG_DELETE_MAIN=false, BUG_SKIP_AUDIT_ON_CREATE=false).* }
module branch_policy_bug_read_can_create { import branch_policy(BUG_COMMIT_BYPASS_ALLOW_AGENT=false, BUG_COMMIT_ALLOW_NONE_REASON=false, BUG_READ_CAN_CREATE=true, BUG_ADMIN_SKIP_REQUIRED_REASON=false, BUG_DELETE_MAIN=false, BUG_SKIP_AUDIT_ON_CREATE=false).* }
module branch_policy_bug_admin_skip_required_reason { import branch_policy(BUG_COMMIT_BYPASS_ALLOW_AGENT=false, BUG_COMMIT_ALLOW_NONE_REASON=false, BUG_READ_CAN_CREATE=false, BUG_ADMIN_SKIP_REQUIRED_REASON=true, BUG_DELETE_MAIN=false, BUG_SKIP_AUDIT_ON_CREATE=false).* }
module branch_policy_bug_delete_main { import branch_policy(BUG_COMMIT_BYPASS_ALLOW_AGENT=false, BUG_COMMIT_ALLOW_NONE_REASON=false, BUG_READ_CAN_CREATE=false, BUG_ADMIN_SKIP_REQUIRED_REASON=false, BUG_DELETE_MAIN=true, BUG_SKIP_AUDIT_ON_CREATE=false).* }
module branch_policy_bug_skip_audit { import branch_policy(BUG_COMMIT_BYPASS_ALLOW_AGENT=false, BUG_COMMIT_ALLOW_NONE_REASON=false, BUG_READ_CAN_CREATE=false, BUG_ADMIN_SKIP_REQUIRED_REASON=false, BUG_DELETE_MAIN=false, BUG_SKIP_AUDIT_ON_CREATE=true).* }
