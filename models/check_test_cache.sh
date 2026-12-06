# Sourced by models/check.sh::check_test_cache for Model 40 (content-addressed test cache).
local H="NoUnsoundCacheHit" F="NoCachedFailure" R="RebasePreservesSoundness"
echo "#### Model 40: content-addressed test result cache soundness & post-rebase gating ($f)"
tlc "$f" "real: all 3 invariants (exhaustive)" test_cache_real "invAll" ok
tlc "$f" "bug 1: omit transitive dep -> unsound cache hit" test_cache_bug_omit_transitive_dep "$H" violation
tlc "$f" "bug 1: omit transitive dep -> rebase soundness broken" test_cache_bug_omit_transitive_dep "$R" violation
tlc "$f" "bug 1: omit transitive dep -> NoCachedFailure intact" test_cache_bug_omit_transitive_dep "$F" ok
tlc "$f" "bug 2: omit global root -> unsound cache hit" test_cache_bug_omit_global_root "$H" violation
tlc "$f" "bug 2: omit global root -> rebase soundness broken" test_cache_bug_omit_global_root "$R" violation
tlc "$f" "bug 2: omit global root -> NoCachedFailure intact" test_cache_bug_omit_global_root "$F" ok
tlc "$f" "bug 3a: cache failed/timed-out run -> NoCachedFailure" test_cache_bug_cache_failure "$F" violation
tlc "$f" "bug 3b: skip no_cache flag -> unsound cache hit" test_cache_bug_skip_nocache "$H" violation
tlc "$f" "bug 3: cache failure or skip no_cache -> F violated" test_cache_bug_cache_failure_or_skip_nocache "$F" violation
tlc "$f" "bug 3: cache failure or skip no_cache -> H violated" test_cache_bug_cache_failure_or_skip_nocache "$H" violation
tlc "$f" "bug 4: omit argv/env/toolchain -> unsound cache hit" test_cache_bug_omit_env_or_toolchain "$H" violation
tlc "$f" "bug 4: omit argv/env/toolchain -> NoCachedFailure intact" test_cache_bug_omit_env_or_toolchain "$F" ok
tlc "$f" "bug 5: ignore unresolved dep -> unsound cache hit" test_cache_bug_ignore_unresolved "$H" violation
tlc "$f" "bug 5: ignore unresolved dep -> rebase soundness broken" test_cache_bug_ignore_unresolved "$R" violation
tlc "$f" "reachable: sound post-rebase disjoint cache hit" test_cache_real "not(obsPostRebaseDisjointHit)" violation
tlc "$f" "reachable: sound post-rebase disjoint commit" test_cache_real "not(obsPostRebaseDisjointCommit)" violation
tlc "$f" "reachable: required cache miss on closure mutation" test_cache_real "not(obsPostRebaseClosureMiss)" violation
tlc "$f" "reachable: post-rebase closure re-exec commits" test_cache_real "not(obsPostRebaseClosureReexecCommit)" violation
tlc "$f" "reachable: unresolved dep forces ALL_PKGS miss" test_cache_real "not(obsUnresolvedFallbackMiss)" violation
echo
