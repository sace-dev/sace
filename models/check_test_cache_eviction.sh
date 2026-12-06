# Sourced by models/check.sh::check_test_cache_eviction for Model 40b (test cache eviction/TTL/import).
local B="invByteBudgetBounded" C="invEntryCapBounded" E="invNoExpiredHit" NF="invNoCachedFailure" O="invOversizedDoesNotEvict"
echo "#### Model 40b: test cache byte-budgeted LRU, TTL, oversized protection & portable import ($f)"
tlc "$f" "real: all 5 invariants (exhaustive)" test_cache_eviction_real "invAll" ok
tlc "$f" "bug 1: skip byte eviction -> invByteBudgetBounded" test_cache_eviction_bug_skip_byte_eviction "$B" violation
tlc "$f" "bug 1: skip byte eviction -> other 4 intact" test_cache_eviction_bug_skip_byte_eviction "$C $E $NF $O" ok
tlc "$f" "bug 2: serve expired -> invNoExpiredHit" test_cache_eviction_bug_serve_expired "$E" violation
tlc "$f" "bug 2: serve expired -> other 4 intact" test_cache_eviction_bug_serve_expired "$B $C $NF $O" ok
tlc "$f" "bug 3: evict on oversized -> invOversizedDoesNotEvict" test_cache_eviction_bug_evict_on_oversized "$O" violation
tlc "$f" "bug 3: evict on oversized -> other 4 intact" test_cache_eviction_bug_evict_on_oversized "$B $C $E $NF" ok
tlc "$f" "bug 4: import failure -> invNoCachedFailure" test_cache_eviction_bug_import_failure "$NF" violation
tlc "$f" "bug 4: import failure -> other 4 intact" test_cache_eviction_bug_import_failure "$B $C $E $O" ok
tlc "$f" "reachable: byte-budget eviction" test_cache_eviction_real "not(obsEvictedByBytes)" violation
tlc "$f" "reachable: expired entry miss" test_cache_eviction_real "not(obsExpiredMiss)" violation
tlc "$f" "reachable: oversized entry skipped without evicting" test_cache_eviction_real "not(obsOversizedSkipped)" violation
tlc "$f" "reachable: imported bundle kept within budget" test_cache_eviction_real "not(obsImportKeptWithinBudget)" violation
echo
