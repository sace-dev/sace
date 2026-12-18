//! A full-file `write_file` whose exact bytes go stale after a sibling commit is refused by the
//! store ("the staged whole-file projection changed"); SGP surfaces it as an actionable
//! `stale_whole_file_write` pointing at symbol-targeted edits instead of a bare `step_failed`.

use crate::sgp::Failure;
use serde_json::json;

#[test]
fn stale_whole_file_projection_refusal_points_at_symbol_edits() {
    let failure = Failure::from_tool(
        "commit",
        json!({
            "error": "cannot preserve exact native source bytes for `src/emit.rs`: the staged \
                      whole-file projection changed; stage the accepted bytes again",
            "tx_id": 7,
        }),
    );
    assert_eq!(failure.code, "stale_whole_file_write");
    assert!(
        failure.fix_hint.contains("replace_in_symbol"),
        "{}",
        failure.fix_hint
    );
    assert!(
        failure.fix_hint.contains("path::Name"),
        "{}",
        failure.fix_hint
    );
    assert!(failure.reason.contains("src/emit.rs"));
}
