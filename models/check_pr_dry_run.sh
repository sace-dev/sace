# Sourced by models/check.sh::check_pr_dry_run: PR export dry-run purity and trusted-base check.
echo "#### Model: PR export dry-run purity and trusted-base combination check ($f)"
tlc $f "real: dry run pure, nothing introduced (exhaustive)" pr_dry_run_real "invAll" ok
tlc $f "bug: dry run writes through   -> cursor moved"       pr_dry_run_bug_write_through "invDryRunPure" violation
tlc $f "bug: dry run writes through   -> check intact"       pr_dry_run_bug_write_through "invNothingIntroduced" ok
tlc $f "bug: skip dependents          -> broken caller"      pr_dry_run_bug_skip_dependents "invNothingIntroduced" violation
tlc $f "bug: skip dependents          -> dry run pure"       pr_dry_run_bug_skip_dependents "invDryRunPure" ok
tlc $f "bug: excuse by symbol         -> new error accepted" pr_dry_run_bug_excuse_by_symbol "invNothingIntroduced" violation
tlc $f "bug: excuse by symbol         -> dry run pure"       pr_dry_run_bug_excuse_by_symbol "invDryRunPure" ok
tlc $f "reachable: inherited upstream error is accepted"     pr_dry_run_real "not(obsAcceptedWithInheritedError)" violation
tlc $f "reachable: introduced error is refused"              pr_dry_run_real "not(obsRefusedIntroduced)" violation
tlc $f "reachable: real export moves the tracking ref"       pr_dry_run_real "not(obsRealExportMovesTracking)" violation
echo
