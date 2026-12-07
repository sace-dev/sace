# Sourced by models/check.sh::check_branch_policy: which refs `delete_branch` may remove.
echo "#### Model: refs the Git bridge depends on are never deleted ($f)"
tlc "$f" "real: delete keeps main, tracking and cursor refs (exhaustive)" branch_delete_real "invAnchorsKept" ok
tlc "$f" "bug 7: only origin-* protected -> custom tracking ref deleted" branch_delete_bug_prefix_only "invTrackingKept" violation
tlc "$f" "bug 7: only origin-* protected -> main intact" branch_delete_bug_prefix_only "invMainKept" ok
tlc "$f" "bug 8: cursors ignored -> synced ref deleted" branch_delete_bug_ignore_cursor "invCursorKept" violation
tlc "$f" "bug 8: cursors ignored -> tracking intact" branch_delete_bug_ignore_cursor "invTrackingKept" ok
tlc "$f" "bug 9: unreadable setting allows delete -> tracking ref deleted" branch_delete_bug_unreadable_allows "invTrackingKept" violation
tlc "$f" "bug 9: unreadable setting allows delete -> main intact" branch_delete_bug_unreadable_allows "invMainKept" ok
tlc "$f" "reachable: ordinary refs are still deletable" branch_delete_real "not(obsOrdinaryDeleted)" violation
tlc "$f" "reachable: a custom tracking ref exists" branch_delete_real "not(obsCustomTrackingExists)" violation
echo
