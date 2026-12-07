# Sourced by models/check.sh::check_pr_dry_run: the stacked PR export's final verdict.
echo "#### Model: stacked PR verdict with deferred and refused checks ($f)"
tlc $f "real: nothing introduced, check ran (exhaustive)"   pr_dry_run_verdict_real "invAll" ok
tlc $f "bug: excuse unrun check    -> unchecked accepted"   pr_dry_run_verdict_bug_excuse_unrun "invCheckRan" violation
tlc $f "bug: drop deferred check   -> broken code accepted" pr_dry_run_verdict_bug_drop_deferred "invNothingIntroduced" violation
tlc $f "bug: drop deferred check   -> check still ran"      pr_dry_run_verdict_bug_drop_deferred "invCheckRan" ok
tlc $f "bug: aborted pass as complete -> broken code accepted" pr_dry_run_verdict_bug_aborted_as_complete "invNothingIntroduced" violation
tlc $f "bug: aborted pass as complete -> finished checks sound" pr_dry_run_verdict_bug_aborted_as_complete "invSoundWhenComplete" ok
tlc $f "reachable: both passes stop early over new errors"  pr_dry_run_verdict_real "not(obsBothStoppedEarly)" violation
tlc $f "reachable: inherited upstream error is accepted"    pr_dry_run_verdict_real "not(obsAcceptedWithInheritedError)" violation
tlc $f "reachable: refused only because a check did not run" pr_dry_run_verdict_real "not(obsRefusedOnlyUnrun)" violation
echo
