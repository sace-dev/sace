//! The alternative spellings of SGP ops.

use super::Failure;
use serde_json::{Value, json};

/// Rewrite consolidated wire op aliases (`diff` + `validate`, `test` + `plan` +
/// `impacted_only`, `analyze`, `pr` + `export_only`, `delete_file`) onto their canonical `Op`
/// names while preserving all 35 existing `Op` wire names unchanged.
pub(super) fn normalize_consolidated_steps(
    steps: &mut [Value],
) -> Result<(), (usize, &'static str, Failure)> {
    // @sace-calls normalize_consolidated_steps
    for (index, step) in steps.iter_mut().enumerate() {
        let Some(obj) = step.as_object_mut() else {
            continue;
        };
        let Some(op_name) = obj.get("op").and_then(Value::as_str).map(str::to_owned) else {
            continue;
        };
        match op_name.as_str() {
            "diff" if obj.get("validate").and_then(Value::as_bool) == Some(true) => {
                if ["from", "to", "commit_id", "seam_signals"]
                    .iter()
                    .any(|key| obj.contains_key(*key))
                {
                    return Err((
                        index,
                        "diff",
                        Failure::input(
                            "diff with validate=true previews the open transaction and cannot be combined with from, to, commit_id, or seam_signals",
                        ),
                    ));
                }
                obj.remove("validate");
                obj.remove("path");
                obj.remove("path_prefix");
                obj.insert("op".into(), json!("preview"));
            }
            "test" if obj.get("plan").and_then(Value::as_bool) == Some(true) => {
                if obj.get("impacted_only").and_then(Value::as_bool) != Some(true) {
                    return Err((
                        index,
                        "test",
                        Failure::input("test with plan=true requires impacted_only=true"),
                    ));
                }
                obj.remove("plan");
                obj.remove("impacted_only");
                obj.insert("op".into(), json!("impacted"));
            }
            "pr" if obj.get("export_only").and_then(Value::as_bool) == Some(true) => {
                obj.remove("export_only");
                if !obj.contains_key("out_dir")
                    && let Some(out) = obj.remove("out")
                {
                    obj.insert("out_dir".into(), out);
                }
                obj.insert("op".into(), json!("export_git"));
            }
            "analyze" => {
                let mode = ["kind", "mode", "action", "analysis"]
                    .into_iter()
                    .find_map(|key| obj.get(key).and_then(Value::as_str).map(str::to_owned));
                for key in ["kind", "mode", "action", "analysis"] {
                    obj.remove(key);
                }
                match mode.as_deref() {
                    Some("split") => {
                        obj.insert("op".into(), json!("split"));
                    }
                    Some("orphans") => {
                        obj.insert("op".into(), json!("audit_bloat"));
                        obj.entry("orphan_symbols").or_insert(json!(true));
                    }
                    Some("audit_bloat" | "bloat") => {
                        obj.insert("op".into(), json!("audit_bloat"));
                    }
                    _ => {
                        return Err((
                            index,
                            "analyze",
                            Failure::input(
                                "analyze requires kind/mode/action of \"split\" or \"orphans\"",
                            ),
                        ));
                    }
                }
            }
            "delete_file" => {
                // Whole-file delete: tombstone every symbol, then the (possibly empty) container.
                if !obj.contains_key("path") && !obj.contains_key("container_id") {
                    let Some(target) = obj.remove("target") else {
                        return Err((
                            index,
                            "delete_file",
                            Failure::input("delete_file requires path (the file to delete)"),
                        ));
                    };
                    obj.insert("path".into(), target);
                }
                obj.insert("scope".into(), json!("file"));
                obj.entry("cascade_symbols").or_insert(json!(true));
                obj.insert("op".into(), json!("delete"));
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::normalize_consolidated_steps;
    use crate::sgp::Op;
    use serde_json::{Value, json};

    #[test]
    fn all_35_existing_op_names_remain_intact() {
        assert_eq!(Op::NAMES.len(), 37);
        assert!(Op::NAMES.contains(&"stage_batch"));
        for name in Op::NAMES {
            let parsed: Result<Op, _> = serde_json::from_value(Value::String((*name).to_string()));
            assert!(parsed.is_ok(), "existing op `{name}` must still parse");
        }
    }

    #[test]
    fn consolidated_wire_aliases_rewrite_to_canonical_ops() {
        let mut steps = vec![
            json!({"op": "diff", "validate": true}),
            json!({"op": "test", "plan": true, "impacted_only": true, "target": "sym_1"}),
            json!({"op": "analyze", "kind": "split", "target": "src/lib.rs"}),
            json!({"op": "analyze", "mode": "orphans", "path_prefix": "src/"}),
            json!({"op": "pr", "export_only": true, "out": "/tmp/out", "surgical": true}),
        ];
        assert!(normalize_consolidated_steps(&mut steps).is_ok());
        assert_eq!(steps[0], json!({"op": "preview"}));
        assert_eq!(steps[1], json!({"op": "impacted", "target": "sym_1"}));
        assert_eq!(steps[2], json!({"op": "split", "target": "src/lib.rs"}));
        assert_eq!(
            steps[3],
            json!({"op": "audit_bloat", "orphan_symbols": true, "path_prefix": "src/"})
        );
        assert_eq!(
            steps[4],
            json!({"op": "export_git", "out_dir": "/tmp/out", "surgical": true})
        );

        for mut bad in [
            vec![json!({"op": "diff", "validate": true, "from": "a"})],
            vec![json!({"op": "test", "plan": true})],
            vec![json!({"op": "analyze", "kind": "unknown"})],
        ] {
            assert!(normalize_consolidated_steps(&mut bad).is_err(), "{bad:?}");
        }
    }
}
