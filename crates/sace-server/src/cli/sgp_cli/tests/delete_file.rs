//! `sgp delete-file <path>`: stages a whole-file delete (all symbols, or an empty file).

use super::super::args::USAGE;
use super::{TestResult, parsed, plan_of};
use serde_json::json;

#[test]
fn delete_file_plans_a_cascading_container_delete() -> TestResult {
    let expected = json!([{"op": "delete", "path": "src/stmt_hooks.sal", "cascade_symbols": true}]);
    assert_eq!(
        plan_of(&["delete-file", "src/stmt_hooks.sal"], true)?,
        expected
    );
    // Without a sticky tx the step opens one on the active ref, like `sgp write-file`.
    assert_eq!(
        plan_of(&["delete-file", "src/stmt_hooks.sal"], false)?,
        expected
    );
    assert_eq!(
        plan_of(&["delete-file", "notes/a.txt", "--validate"], true)?,
        json!([{"op": "delete", "path": "notes/a.txt", "cascade_symbols": true, "validate": true}])
    );
    Ok(())
}

#[test]
fn delete_file_takes_exactly_one_file_path() -> TestResult {
    assert!(parsed(&["delete-file"]).is_err());
    assert!(parsed(&["delete-file", "a.rs", "b.rs"]).is_err());
    assert!(parsed(&["delete-file", "a.rs", "--overwrite"]).is_err());
    for symbol in ["src/lib.rs::demo", "@s1", "sym_demo"] {
        let error = plan_of(&["delete-file", symbol], true)
            .err()
            .ok_or("a symbol target must be rejected")?
            .to_string();
        assert!(error.contains("takes a file path"), "{symbol}: {error}");
    }
    assert!(USAGE.contains("delete-file <path>"));
    Ok(())
}
