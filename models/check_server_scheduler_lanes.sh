# Sourced by models/check.sh::check_server_scheduler_lanes for Model 27 (#98, #101, #102).
echo "#### Model 27: 3-lane scheduler & weighted MemoryBudget admission control ($f)"
tlc $f "real: bounded RAM, exclusive slots, no HOL, clean idle" ssl_real "invAll" ok
tlc $f "bug 1: count-only test cap  -> RAM budget exceeded"     ssl_bug_unbounded_test_ram       "invMemBounded"                  violation
tlc $f "bug 2: leak permit on cancel -> leaked weight"          ssl_bug_leak_permit_on_cancel    "invMemBounded"                  violation
tlc $f "bug 2: leak permit on cancel -> dirty idle state"       ssl_bug_leak_permit_on_cancel    "invCleanIdle"                   violation
tlc $f "bug 3: no slot check        -> shared worker slot"      ssl_bug_shared_slot              "invSlotExclusive"               violation
tlc $f "bug 4: fast lane needs slot -> head-of-line block"      ssl_bug_shared_pool_hol          "invNoFastHolBlocking"           violation
tlc $f "bug 5: unbounded heavy      -> exceeds cap"             ssl_bug_unbounded_heavy_compile  "invHeavyCompileBounded"         violation
tlc $f "bug 5: unbounded heavy      -> starves express"         ssl_bug_unbounded_heavy_compile  "invExpressNeverStarvedByHeavy"  violation
obs $f "reachable: fast AST admitted while RAM+slots full"      ssl_real "obsFastDuringFullMem"
obs $f "reachable: overloaded test rejected with 429"           ssl_real "obsReject429"
obs $f "reachable: cancel + timeout recover cleanly"            ssl_real "obsRecoverAfterCancelTimeout"
obs $f "reachable: all compiler slots run in parallel"          ssl_real "obsAllSlotsUsedInParallel"
obs $f "reachable: heavy at cap while express compile admitted" ssl_real "obsHeavyAtCapExpressAdmitted"
echo
