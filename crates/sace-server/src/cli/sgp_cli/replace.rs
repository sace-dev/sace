//! CLI planning and rendering for `sgp replace <from> <to>` (#353).

use super::super::Result;
use super::args::{Parsed, usage};
use super::output::render_diagnostics;
use super::plan::{Plan, plan_step};
use serde_json::{Map, Value, json};
use std::fmt::Write as _;

/// Build the SGP pipeline step for `sgp replace <from> <to>`.
pub(super) fn plan_replace(parsed: &Parsed) -> Result<Plan> {
    // @sace-calls plan_replace
    // @sace-calls plan_step
    let from = parsed.positional.first().map_or("", String::as_str);
    let to = parsed.positional.get(1).map_or("", String::as_str);
    if from.is_empty() {
        return Err(usage("`sgp replace` requires a non-empty <from> pattern"));
    }
    let mut step = Map::new();
    step.insert("op".into(), json!("replace"));
    step.insert("from".into(), json!(from));
    step.insert("to".into(), json!(to));
    if parsed.flag("preserve-case") {
        step.insert("preserve_case".into(), json!(true));
    }
    if let Some(prefix) = parsed.value("prefix") {
        step.insert("prefix".into(), json!(prefix));
    }
    let excludes = parsed.values("exclude");
    if !excludes.is_empty() {
        step.insert("exclude".into(), json!(excludes));
    }
    if parsed.flag("dry-run") {
        step.insert("dry_run".into(), json!(true));
    }
    if parsed.flag("validate") {
        step.insert("validate".into(), json!(true));
    }
    plan_step(parsed, step)
}

/// Render a human-readable summary of a `replace` step reply.
pub(super) fn render_replace(last: &Value, result: &Value, out: &mut String, err: &mut String) {
    // @sace-calls render_replace
    // @sace-calls render_diagnostics
    render_diagnostics(last, err);
    let from = last["from"].as_str().unwrap_or_default();
    let to = last["to"].as_str().unwrap_or_default();
    let preserve_case = last["preserve_case"] == true;
    let dry_run = last["dry_run"] == true;
    let matched_files = last["matched_files"].as_u64().unwrap_or(0);
    let matched_symbols = last["matched_symbols"].as_u64().unwrap_or(0);
    let staged_symbols = last["staged_symbols"].as_u64().unwrap_or(0);
    let replacements = last["replacements"].as_u64().unwrap_or(0);
    let mode = if preserve_case {
        " (preserve-case)"
    } else {
        ""
    };

    if matched_symbols == 0 {
        let _ = writeln!(out, "no matches for {from:?}");
    } else if dry_run {
        let _ = writeln!(
            out,
            "dry-run {from:?} -> {to:?}{mode}: {replacements} replacement(s) across {matched_symbols} symbol(s) in {matched_files} file(s) (0 staged)"
        );
        for item in last["matches"].as_array().into_iter().flatten() {
            let path = item["path"].as_str().unwrap_or("?");
            let handle = item["handle"].as_str().unwrap_or("-");
            let name = item["name"].as_str().unwrap_or_default();
            let count = item["replacements"].as_u64().unwrap_or(0);
            let _ = writeln!(out, "  {path}  {handle}  {name}  {count} replacement(s)");
        }
    } else {
        let _ = writeln!(
            out,
            "replaced {from:?} -> {to:?}{mode}: {replacements} replacement(s) across {staged_symbols} symbol(s) in {matched_files} file(s)"
        );
        for file in last["files"].as_array().into_iter().flatten() {
            let path = file["path"].as_str().unwrap_or("?");
            let count = file["replacements"].as_u64().unwrap_or(0);
            let symbols = file["symbols"].as_u64().unwrap_or(0);
            let _ = writeln!(
                out,
                "  {path}: {count} replacement(s) across {symbols} symbol(s)"
            );
        }
    }

    if last["truncated"] == true {
        let total_symbols = last["total_matched_symbols"]
            .as_u64()
            .unwrap_or(matched_symbols);
        let total_replacements = last["total_replacements"].as_u64().unwrap_or(replacements);
        let _ = writeln!(
            out,
            "... truncated to {matched_symbols} of {total_symbols} matching symbol(s) ({total_replacements} total replacement(s))"
        );
    }

    if !dry_run {
        match result["tx_id"].as_u64() {
            Some(id) if result["tx_alive"] == true => {
                let _ = writeln!(out, "tx {id} open");
            }
            _ if matched_symbols > 0 => {
                let _ = writeln!(out, "ok");
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::args::{USAGE, UsageError, parse};
    use super::super::output::render;
    use super::super::plan::{Plan, plan};
    use super::super::session::can_retry_after_tx_loss;
    use serde_json::{Value, json};

    fn plan_replace_args(words: &[&str], has_tx: bool) -> super::super::super::Result<Value> {
        let raw: Vec<String> = words.iter().map(|w| (*w).to_string()).collect();
        let parsed = parse(&raw)?;
        let Plan::Steps(steps) = plan(&parsed, has_tx, &|_, _, _| Ok(String::new()))? else {
            return Err("expected SGP steps".into());
        };
        Ok(Value::Array(steps))
    }

    #[test]
    fn sgp_replace_plans_flags_and_rejects_bad_usage() -> super::super::super::Result<()> {
        assert!(USAGE.contains("replace <from> <to>"));
        assert_eq!(
            plan_replace_args(&["replace", "old_term", "new_term"], false)?,
            json!([{ "op": "replace", "from": "old_term", "to": "new_term" }])
        );
        assert_eq!(
            plan_replace_args(
                &[
                    "replace",
                    "foo",
                    "bar",
                    "--preserve-case",
                    "--prefix",
                    "src/",
                    "--exclude",
                    "**/tests/**",
                    "--exclude",
                    "docs/**",
                    "--dry-run",
                    "--limit",
                    "10",
                    "--validate",
                ],
                true,
            )?,
            json!([{
                "op": "replace", "from": "foo", "to": "bar", "preserve_case": true,
                "prefix": "src/", "exclude": ["**/tests/**", "docs/**"],
                "dry_run": true, "validate": true, "limit": 10,
            }])
        );
        for bad in [
            &["replace"][..],
            &["replace", "foo"],
            &["replace", "foo", "bar", "baz"],
            &["replace", "", "bar"],
            &["replace", "foo", "bar", "--limit", "0"],
        ] {
            let err = plan_replace_args(bad, false).err();
            assert!(
                err.as_ref().is_some_and(|e| e.is::<UsageError>()),
                "{bad:?}: {err:?}"
            );
        }
        let dry_raw: Vec<String> = ["replace", "a", "b", "--dry-run"]
            .iter()
            .map(|s| (*s).into())
            .collect();
        let live_raw: Vec<String> = ["replace", "a", "b"].iter().map(|s| (*s).into()).collect();
        assert!(can_retry_after_tx_loss(&parse(&dry_raw)?));
        assert!(!can_retry_after_tx_loss(&parse(&live_raw)?));
        Ok(())
    }

    #[test]
    fn sgp_replace_renders_dry_run_staged_and_empty_outputs() {
        let wrap = |step: Value, tx_alive: bool| {
            json!({
                "ok": true,
                "result": {
                    "steps": [{ "op": "replace", "result": step }],
                    "tx_alive": tx_alive,
                    "tx_id": tx_alive.then_some(7),
                }
            })
        };
        let dry = render(
            "replace",
            &wrap(
                json!({
                    "dry_run": true, "staged": false, "from": "foo", "to": "bar",
                    "preserve_case": true, "matched_files": 1, "matched_symbols": 1,
                    "staged_symbols": 0, "replacements": 2, "total_matched_symbols": 3,
                    "total_replacements": 5, "truncated": true,
                    "matches": [{ "path": "src/a.rs", "handle": "@s1", "name": "foo_fn", "replacements": 2 }]
                }),
                false,
            ),
            true,
            false,
        );
        assert!(dry.ok);
        assert!(dry.stdout.contains("dry-run \"foo\" -> \"bar\" (preserve-case): 2 replacement(s) across 1 symbol(s) in 1 file(s) (0 staged)\n"));
        assert!(
            dry.stdout
                .contains("  src/a.rs  @s1  foo_fn  2 replacement(s)\n")
        );
        assert!(
            dry.stdout
                .contains("... truncated to 1 of 3 matching symbol(s) (5 total replacement(s))\n")
        );

        let staged = render(
            "replace",
            &wrap(
                json!({
                    "dry_run": false, "staged": true, "from": "foo", "to": "bar",
                    "preserve_case": false, "matched_files": 2, "matched_symbols": 3,
                    "staged_symbols": 3, "replacements": 4, "truncated": false,
                    "files": [
                        { "path": "src/a.rs", "symbols": 2, "replacements": 3 },
                        { "path": "src/b.rs", "symbols": 1, "replacements": 1 }
                    ],
                    "advisory_diagnostics": []
                }),
                true,
            ),
            true,
            false,
        );
        assert!(staged.ok);
        assert!(staged.stdout.contains(
            "replaced \"foo\" -> \"bar\": 4 replacement(s) across 3 symbol(s) in 2 file(s)\n"
        ));
        assert!(
            staged
                .stdout
                .contains("  src/a.rs: 3 replacement(s) across 2 symbol(s)\n")
        );
        assert!(staged.stdout.contains("tx 7 open\n"));

        let empty = render(
            "replace",
            &wrap(
                json!({
                    "dry_run": true, "staged": false, "from": "absent", "to": "bar",
                    "preserve_case": false, "matched_files": 0, "matched_symbols": 0,
                    "staged_symbols": 0, "replacements": 0, "truncated": false
                }),
                false,
            ),
            true,
            false,
        );
        assert_eq!(empty.stdout, "no matches for \"absent\"\n");
    }
}
