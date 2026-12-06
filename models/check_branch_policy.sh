# Sourced by models/check.sh::check_branch_policy for Model 41 (main-first branch creation policy, #367).
local M="InvMainProtected" A="InvAuditComplete" D="InvNoDefaultAgentBranch"
local R="InvAgentBranchHasAllowedReason" RD="InvReadNeverCreates" AR="InvAdminReasonWhenRequired"
echo "#### Model 41: main-first branch creation policy, typed reasons & audit trail ($f)"
tlc "$f" "real: all 6 invariants (exhaustive)" branch_policy_real "invAll" ok
tlc "$f" "bug 1: Commit bypasses allow_agent_create -> InvNoDefaultAgentBranch" branch_policy_bug_commit_bypass_allow_agent "$D" violation
tlc "$f" "bug 1: Commit bypasses allow_agent_create -> other 5 intact" branch_policy_bug_commit_bypass_allow_agent "$M $A $R $RD $AR" ok
tlc "$f" "bug 2: Commit omits reason -> InvAgentBranchHasAllowedReason" branch_policy_bug_commit_allow_none_reason "$R" violation
tlc "$f" "bug 2: Commit omits reason -> other 5 intact" branch_policy_bug_commit_allow_none_reason "$M $A $D $RD $AR" ok
tlc "$f" "bug 3: Read role creates branch -> InvReadNeverCreates" branch_policy_bug_read_can_create "$RD" violation
tlc "$f" "bug 3: Read role creates branch -> other 5 intact" branch_policy_bug_read_can_create "$M $A $D $R $AR" ok
tlc "$f" "bug 4: Admin skips required reason -> InvAdminReasonWhenRequired" branch_policy_bug_admin_skip_required_reason "$AR" violation
tlc "$f" "bug 4: Admin skips required reason -> other 5 intact" branch_policy_bug_admin_skip_required_reason "$M $A $D $R $RD" ok
tlc "$f" "bug 5: Delete main branch -> InvMainProtected" branch_policy_bug_delete_main "$M" violation
tlc "$f" "bug 5: Delete main branch -> other 5 intact" branch_policy_bug_delete_main "$A $D $R $RD $AR" ok
tlc "$f" "bug 6: Create skips audit -> InvAuditComplete" branch_policy_bug_skip_audit "$A" violation
tlc "$f" "bug 6: Create skips audit -> other 5 intact" branch_policy_bug_skip_audit "$M $D $R $RD $AR" ok
tlc "$f" "reachable: Admin creates branch under default policy without reason" branch_policy_real "not(obsAdminDefaultCreate)" violation
tlc "$f" "reachable: Commit creates branch with allowed reason when enabled" branch_policy_real "not(obsAgentAllowedCreate)" violation
tlc "$f" "reachable: Admin creates branch with required reason" branch_policy_real "not(obsAdminRequiredReasonCreate)" violation
tlc "$f" "reachable: Admin creates branch with empty allowed_reasons when not required" branch_policy_real "not(obsAdminEmptyAllowedSetCreate)" violation
tlc "$f" "reachable: non-main branch deleted leaving main intact" branch_policy_real "not(obsDeleteBranch)" violation
echo
