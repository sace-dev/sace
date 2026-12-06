# Sourced by models/check.sh::check_test_cache_scale for Model 40c (single-flight coalescing, split batch, L2 read-only fork).
local C="invNoUnsoundCoalesce" F="invForkNeverWritesL2" P="invNoPoisonedL2Hit" S="invSplitPreservesSoundness"
echo "#### Model 40c: single-flight test coalescing, per-target batch split & L2 fork boundary ($f)"
tlc "$f" "real: all 4 invariants (exhaustive)" test_cache_scale_real "invAll" ok
tlc "$f" "bug 1: coalesce no_cache -> unsound coalesce" test_cache_scale_bug_coalesce_nocache "$C" violation
tlc "$f" "bug 1: coalesce no_cache -> other 3 intact" test_cache_scale_bug_coalesce_nocache "$F $P $S" ok
tlc "$f" "bug 2: fork writes L2 -> fork boundary violated" test_cache_scale_bug_fork_writes_l2 "$F" violation
tlc "$f" "bug 2: fork writes L2 -> other 3 intact" test_cache_scale_bug_fork_writes_l2 "$C $P $S" ok
tlc "$f" "bug 3: accept poisoned L2 -> poisoned L2 hit" test_cache_scale_bug_accept_poisoned_l2 "$P" violation
tlc "$f" "bug 3: accept poisoned L2 -> other 3 intact" test_cache_scale_bug_accept_poisoned_l2 "$C $F $S" ok
tlc "$f" "bug 4: split skips miss -> split soundness broken" test_cache_scale_bug_split_skips_miss "$S" violation
tlc "$f" "bug 4: split skips miss -> other 3 intact" test_cache_scale_bug_split_skips_miss "$C $F $P" ok
tlc "$f" "reachable: coalesced single-flight hit" test_cache_scale_real "not(obsCoalescedHit)" violation
tlc "$f" "reachable: fork reads passing L2 hit" test_cache_scale_real "not(obsForkL2ReadHit)" violation
tlc "$f" "reachable: partial split batch hit + miss exec" test_cache_scale_real "not(obsPartialSplitHit)" violation
tlc "$f" "reachable: leader abort wakes waiters safely" test_cache_scale_real "not(obsLeaderAbortWokeWaiters)" violation
echo
