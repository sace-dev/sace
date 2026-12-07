use super::super::args::{Global, USAGE, UsageError};
use super::super::build_pipeline_payload;
use super::super::output::render;
use super::super::plan::{Plan, plan};
use super::super::session::SessionState;
use super::{TestResult, no_input, parsed, plan_of, reply};
use serde_json::json;

#[test]
fn sgp_run_resolves_json_clash_pipeline_flag_and_sticky_tx() -> TestResult {
    // `sgp --json run --json <pipeline>` no longer clashes.
    let both = parsed(&["--json", "run", "--json", "{\"steps\":[{\"op\":\"head\"}]}"])?;
    assert!(both.flag("json"));
    assert_eq!(both.value("json"), Some("{\"steps\":[{\"op\":\"head\"}]}"));
    assert!(Global::from_parsed(&both)?.json);

    // `sgp run --pipeline <json>` and `sgp --json run --pipeline <json>` work.
    let pipe = parsed(&["run", "--pipeline", "{\"steps\":[{\"op\":\"head\"}]}"])?;
    assert!(Global::from_parsed(&pipe)?.json);
    assert_eq!(
        plan(&pipe, false, &no_input)?,
        Plan::Raw(json!({"steps": [{"op": "head"}]}))
    );
    let pipe_global = parsed(&["--json", "run", "--pipeline", "{\"steps\":[]}"])?;
    assert!(pipe_global.flag("json"));
    assert_eq!(pipe_global.value("pipeline"), Some("{\"steps\":[]}"));

    // Trailing global `--json` after `--file`, `--pipeline`, or `--json <val>` also works.
    let after_file = parsed(&["run", "--file", "p.json", "--json"])?;
    assert!(after_file.flag("json"));
    assert_eq!(after_file.value("file"), Some("p.json"));
    assert_eq!(after_file.value("json"), None);
    let after_val = parsed(&["run", "--json", "{\"steps\":[]}", "--json"])?;
    assert!(after_val.flag("json"));
    assert_eq!(after_val.value("json"), Some("{\"steps\":[]}"));
    let before_file = parsed(&["run", "--json", "--file", "p.json"])?;
    assert!(before_file.flag("json"));
    assert_eq!(before_file.value("file"), Some("p.json"));

    // Combining --pipeline with --json or --file fails cleanly.
    for conflict in [
        &["run", "--pipeline", "{}", "--json", "{}"][..],
        &["run", "--pipeline", "{}", "--file", "x"],
    ] {
        assert!(
            plan(&parsed(conflict)?, false, &no_input).is_err(),
            "{conflict:?}"
        );
    }

    // Sticky tx_id injection on Plan::Raw.
    let sticky = SessionState {
        tx_id: Some(42),
        ref_name: Some("main".into()),
        ..SessionState::default()
    };
    let global = Global {
        json: true,
        ..Global::default()
    };
    let no_tx = Global {
        json: true,
        no_tx: true,
        ..Global::default()
    };

    let missing_tx = build_pipeline_payload(
        &Plan::Raw(json!({"steps": [{"op": "diff"}]})),
        &global,
        &sticky,
        None,
    );
    assert_eq!(missing_tx["tx"]["tx_id"], 42);

    let empty_tx = build_pipeline_payload(
        &Plan::Raw(json!({"tx": {"auto_abort_on_error": true}, "steps": [{"op": "diff"}]})),
        &global,
        &sticky,
        None,
    );
    assert_eq!(empty_tx["tx"]["tx_id"], 42);
    assert_eq!(empty_tx["tx"]["auto_abort_on_error"], true);

    let explicit_tx = build_pipeline_payload(
        &Plan::Raw(json!({"tx": {"tx_id": 99}, "steps": [{"op": "diff"}]})),
        &global,
        &sticky,
        None,
    );
    assert_eq!(explicit_tx["tx"]["tx_id"], 99);

    let explicit_ref = build_pipeline_payload(
        &Plan::Raw(json!({"tx": {"ref": "feat"}, "steps": [{"op": "diff"}]})),
        &global,
        &sticky,
        None,
    );
    assert_eq!(explicit_ref["tx"]["ref"], "feat");
    assert!(explicit_ref["tx"].get("tx_id").is_none());

    let suppressed = build_pipeline_payload(
        &Plan::Raw(json!({"tx": {}, "steps": [{"op": "diff"}]})),
        &no_tx,
        &sticky,
        None,
    );
    assert!(suppressed["tx"].get("tx_id").is_none());
    Ok(())
}

#[test]
fn sgp_warnings_deduplicates_identical_symbol_drift_lines() {
    let dup = json!({"symbol_id": "sym_123", "path": "src/lib.rs", "reason": "drifted"});
    let other = json!({"symbol_id": "sym_456", "path": "src/other.rs", "reason": "drifted"});
    let body = json!({
        "ok": true,
        "warnings": {
            "shown": [dup.clone(), dup.clone(), other.clone()],
            "sibling_additions": [dup.clone(), "unique sibling"],
            "branch_additions": ["unique sibling"],
            "in_flight_overlap": [other.clone()],
            "overflow_count": 1
        },
        "result": {"steps": [{"result": {"unified_diff": "+a\n"}}]}
    });
    let rendered = render("diff", &body, true, false);
    assert!(rendered.ok);
    assert_eq!(
        rendered.stderr.matches("sym_123").count(),
        1,
        "{}",
        rendered.stderr
    );
    assert_eq!(
        rendered.stderr.matches("sym_456").count(),
        1,
        "{}",
        rendered.stderr
    );
    assert_eq!(
        rendered.stderr.matches("unique sibling").count(),
        1,
        "{}",
        rendered.stderr
    );
    assert!(
        rendered.stderr.contains("warning: 1 more not shown"),
        "{}",
        rendered.stderr
    );
}

#[test]
fn sgp_consolidated_aliases_and_usage_work_with_backward_compat() -> TestResult {
    for needle in [
        "analyze split <file>",
        "analyze orphans",
        "diff [<from>..<to> | <commit>] [--validate]",
        "test [--suite <s> | -- <cmd>...] [--impacted-only] [--plan --impacted-only]",
        "pr --export-only --out <dir>",
        "--pipeline <json>",
        "move <from1> <to1> [<from2> <to2> ...]",
    ] {
        assert!(USAGE.contains(needle), "missing `{needle}` in USAGE");
    }

    // 1. diff --validate -> preview
    assert_eq!(
        plan_of(&["diff", "--validate"], true)?,
        json!([{"op": "diff"}, {"op": "preview"}])
    );
    assert_eq!(
        plan_of(&["diff", "--validate", "--prefix", "src/"], true)?,
        json!([{"op": "diff", "path": "src/"}, {"op": "preview"}])
    );
    let preview_reply = reply(
        &[
            json!({"unified_diff": "+fn x() {}\n"}),
            json!({"would_commit": false, "diagnostics": [{"severity": "error", "message": "bad"}]}),
        ],
        true,
    );
    let rendered_diff_val = render("diff", &preview_reply, true, false);
    assert!(!rendered_diff_val.ok);
    assert!(rendered_diff_val.stdout.contains("would_commit: false"));
    assert!(rendered_diff_val.stderr.contains("error: bad"));

    // 2. test --plan --impacted-only -> impacted
    assert_eq!(
        plan_of(&["test", "--plan", "--impacted-only"], true)?,
        json!([{"op": "impacted"}])
    );
    assert_eq!(
        plan_of(
            &[
                "test",
                "--plan",
                "--impacted-only",
                "src/a.rs::f",
                "--target",
                "@s1"
            ],
            false
        )?,
        json!([{"op": "impacted", "targets": ["src/a.rs::f", "@s1"]}])
    );
    let impacted_reply = reply(
        &[json!({
            "tests": [{"path": "tests/a.rs", "handle": "@s3", "name": "test_x", "filters": ["test_x"]}],
            "fallback_to_full": false
        })],
        false,
    );
    let rendered_impacted = render("test", &impacted_reply, true, false);
    assert!(rendered_impacted.ok);
    assert_eq!(
        rendered_impacted.stdout,
        "tests/a.rs  @s3  test_x  test_x\n"
    );

    // 3. analyze split|orphans -> split / audit_bloat
    assert_eq!(
        plan_of(
            &["analyze", "split", "src/lib.rs", "--include-fragments"],
            false
        )?,
        json!([{"op": "split", "target": "src/lib.rs", "include_fragments": true}])
    );
    assert_eq!(
        plan_of(
            &[
                "analyze",
                "orphans",
                "origin-main..feat",
                "--prefix",
                "crates/"
            ],
            false
        )?,
        json!([{
            "op": "audit_bloat",
            "orphan_symbols": true,
            "from": "origin-main",
            "to": "feat",
            "path_prefix": "crates/"
        }])
    );
    let split_reply = reply(
        &[json!({"path": "src/lib.rs", "total_lines": 10, "clusters": []})],
        false,
    );
    let rendered_analyze = render("analyze", &split_reply, true, false);
    assert!(rendered_analyze.stdout.contains("src/lib.rs (10 lines)"));

    // 4. pr --export-only --out <dir> -> export_git
    let expected_dir = std::path::absolute("out-git")?
        .to_string_lossy()
        .into_owned();
    assert_eq!(
        plan_of(
            &["pr", "--export-only", "--out", "out-git", "--surgical"],
            false
        )?,
        json!([{"op": "export_git", "out_dir": expected_dir, "surgical": true}])
    );

    // Invalid combinations reject cleanly.
    for bad in [
        &["diff", "a..b", "--validate"][..],
        &["diff", "--validate", "--seam-signals"],
        &["test", "--plan"],
        &["test", "--plan", "--impacted-only", "--suite", "rust"],
        &["test", "unexpected"],
        &["analyze", "split"],
        &["analyze", "bogus"],
        &["pr", "--export-only"],
        &["pr", "--export-only", "--out", "dir", "--stack"],
        &["pr", "--out", "dir"],
    ] {
        assert!(plan(&parsed(bad)?, false, &no_input).is_err(), "{bad:?}");
    }
    assert!(super::super::args::usage("x").is::<UsageError>());
    Ok(())
}
