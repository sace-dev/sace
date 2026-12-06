# Sourced by models/check.sh::check_policy_gate for Issue #29 boundary rules.
tlc "$f" "real: allow_only and seal_inbound_to preserve boundary invariant" boundary_policy_real "BoundaryPolicyInvariant" ok
tlc "$f" "bug: omitting allow_only allows unauthorized cross-boundary import" boundary_policy_bug_skip_allow_only "BoundaryPolicyInvariant" violation
tlc "$f" "bug: omitting seal_inbound_to allows unauthorized inbound import" boundary_policy_bug_skip_seal_inbound "BoundaryPolicyInvariant" violation
obs "$f" "reachable: allow_only exclude path permits external import" boundary_policy_real "obsAllowOnlyExcludePermitted"
obs "$f" "reachable: seal_inbound_to allowed caller imports sealed target" boundary_policy_real "obsSealInboundCallerPermitted"
obs "$f" "reachable: valid rebased boundary transaction lands" boundary_policy_real "obsRebasedBoundaryLanded"
obs "$f" "reachable: policy-checked boundary merge lands" boundary_policy_real "obsMergedBoundaryLanded"
