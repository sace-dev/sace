# Sourced by models/check.sh::check_group_commit_bisect for Model 28 (#98, #102).
echo "#### Model 28: pre-commit bisecting group commit ($f)"
tlc $f "real: sound, no reverts, no lost updates, good kept"       gcb_real "invAll" ok
tlc $f "bug 1: commit before check  -> invalid tx on main"         gcb_bug_commit_before_validate         "invNeverCommitsInvalid"      violation
tlc $f "bug 1: commit before check  -> main reverted"              gcb_bug_commit_before_validate         "invNoReverts"                violation
tlc $f "bug 2: reject whole batch   -> valid peer dropped"         gcb_bug_reject_whole_batch             "invValidNotDroppedByBadPeer" violation
tlc $f "bug 3: skip right recheck   -> pairwise conflict lands"    gcb_bug_skip_recheck_after_left_commit "invNeverCommitsInvalid"      violation
tlc $f "bug 4: culprit ignores x-tx -> valid peer dropped"         gcb_bug_culprit_ignore_cross_tx        "invValidNotDroppedByBadPeer" violation
tlc $f "reachable (TLC): multi-tx batch lands in 1 pass"           gcb_real "notObsBatchLandedMulti"               violation
tlc $f "reachable (TLC): bisect isolates bad & lands good"         gcb_real "notObsBisectIsolatedBadAndLandedGood" violation
tlc $f "reachable (TLC): pairwise conflict isolated on split"      gcb_real "notObsPairwiseConflictIsolated"       violation
tlc $f "reachable (TLC): stale tx rebased & landed"                gcb_real "notObsStaleRebasedLanded"             violation
tlc $f "reachable (TLC): culprit fast path lands peers in 2 passes" gcb_real "notObsCulpritFastPath"               violation
echo
