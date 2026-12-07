# Sourced by models/check.sh::check_server_scheduler_lanes: the one-thread heavy-work lane.
echo "#### Model: one-thread heavy-work lane ($f)"
tlc $f "real: one at a time, in order, survives panics, never blocks exit" heavy_lane_real "invAll" ok
tlc $f "bug: start while running  -> two heavy jobs at once"  heavy_lane_bug_concurrent "invSingleLane" violation
tlc $f "bug: start while running  -> no job lost"             heavy_lane_bug_concurrent "invNoJobLost" ok
tlc $f "bug: newest job first     -> jobs overtaken"          heavy_lane_bug_newest_first "invFifo" violation
tlc $f "bug: newest job first     -> still one at a time"     heavy_lane_bug_newest_first "invSingleLane" ok
tlc $f "bug: panic kills the lane -> lane gone"               heavy_lane_bug_panic_kills_lane "invLaneSurvives" violation
tlc $f "bug: panic kills the lane -> still one at a time"     heavy_lane_bug_panic_kills_lane "invSingleLane" ok
tlc $f "bug: shutdown joins lane  -> exit waits on a job"     heavy_lane_bug_shutdown_joins "invExitNeverWaits" violation
tlc $f "bug: shutdown joins lane  -> still one at a time"     heavy_lane_bug_shutdown_joins "invSingleLane" ok
tlc $f "reachable: two jobs queued behind the running one"    heavy_lane_real "not(obsQueuedBehindRunning)" violation
tlc $f "reachable: a job runs after an earlier one panicked"  heavy_lane_real "not(obsRunsAfterPanic)" violation
tlc $f "reachable: exit leaves running and queued work"       heavy_lane_real "not(obsExitWithWorkLeft)" violation
echo
