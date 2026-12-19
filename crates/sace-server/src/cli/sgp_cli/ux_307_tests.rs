use super::args::{USAGE, parse};
use super::output::render;
use super::plan::{Plan, plan};

#[test]
fn shorthand_limits_reach_the_pipeline() -> super::Result<()> {
    for (args, expected) in [
        (vec!["list", "-n", "3"], json!({"op": "list", "limit": 3})),
        (
            vec!["search", "needle", "--limit", "3"],
            json!({"op": "search", "query": "needle", "limit": 3}),
        ),
        (
            vec!["grep", "needle", "-n", "3"],
            json!({"op": "grep", "pattern": "needle", "limit": 3}),
        ),
    ] {
        let parsed = parse(&args.into_iter().map(str::to_owned).collect::<Vec<_>>())?;
        assert_eq!(
            plan(&parsed, false, &|_, _, _| unreachable!())?,
            Plan::Steps(vec![expected])
        );
    }
    Ok(())
}

use serde_json::{Value, json};

#[test]
fn diff_json_hoists_seam_signals_from_direct_and_truncated_value_envelopes() {
    let signals = json!({
        "needs_consolidation": true,
        "symbol_ids": ["sym_a"],
        "container_paths": ["src/lib.rs"]
    });
    let direct = json!({
        "ok": true,
        "result": {
            "steps": [{"op": "diff", "result": {"unified_diff": "+x\n", "seam_signals": signals}}]
        }
    });
    let rendered = render("diff", &direct, true, true);
    let parsed: Value = serde_json::from_str(&rendered.stdout).unwrap();
    assert_eq!(parsed["seam_signals"]["needs_consolidation"], true);

    let wrapped = json!({
        "ok": true,
        "result": {
            "steps": [{"op": "diff", "result": {"_truncated": true, "value": {"seam_signals": signals}}}]
        }
    });
    let rendered_wrapped = render("diff", &wrapped, true, true);
    let parsed_wrapped: Value = serde_json::from_str(&rendered_wrapped.stdout).unwrap();
    assert_eq!(parsed_wrapped["seam_signals"]["needs_consolidation"], true);
    assert_eq!(
        parsed_wrapped["seam_signals"]["symbol_ids"],
        json!(["sym_a"])
    );

    let plain = render("diff", &wrapped, true, false);
    assert!(plain.stdout.contains("# seam signals"), "{}", plain.stdout);
    assert!(
        plain.stdout.contains("needs_consolidation"),
        "{}",
        plain.stdout
    );
}

#[test]
fn inventory_and_truncation_are_visible_in_plain_output() {
    let reply = json!({"result": {"steps": [{"result": {
        "containers": [{"path": "src/lib.rs", "language": "rust", "entries": 4,
            "declarations": 3, "synthetic": 1, "physical_lines": 22}],
        "returned": 1, "total": 3, "truncated": true
    }}]}});
    let rendered = render("list", &reply, true, false);
    assert!(
        rendered
            .stdout
            .contains("3 declarations, 1 synthetic, 22 lines")
    );
    assert!(
        rendered
            .stdout
            .contains("showing 1 of 3 total (pass --limit 3")
    );
    assert!(
        rendered
            .stderr
            .contains("showing 1 of 3 total (pass --limit 3"),
        "truncated list must also warn on stderr so piped commands see it: {}",
        rendered.stderr
    );

    let full_reply = json!({"result": {"steps": [{"result": {
        "containers": [{"path": "src/lib.rs", "language": "rust", "entries": 4,
            "declarations": 3, "synthetic": 1, "physical_lines": 22}],
        "returned": 1, "total": 1, "truncated": false
    }}]}});
    let rendered_full = render("list", &full_reply, true, false);
    assert!(rendered_full.stderr.is_empty(), "{}", rendered_full.stderr);
    assert!(
        !rendered_full.stdout.contains("showing "),
        "{}",
        rendered_full.stdout
    );

    let capped = json!({"result": {"steps": [{"result": {
        "matches": [{"name": "a", "kind": "fn", "path": "src/lib.rs"}],
        "returned": 1, "total": 500, "total_capped": true, "truncated": true
    }}]}});
    let rendered_capped = render("search", &capped, true, false);
    assert!(
        rendered_capped
            .stdout
            .contains("showing 1 of 500+ total (narrow with --prefix <dir>)"),
        "{}",
        rendered_capped.stdout
    );
}

#[test]
fn explicit_file_scope_requests_source_and_default_file_read_stays_an_outline() {
    for (args, bodies) in [
        (vec!["read", "src/lib.rs"], Value::Null),
        (vec!["read", "src/lib.rs", "--scope", "file"], json!(true)),
        (
            vec!["read", "src/lib.rs", "--scope", "file", "--no-bodies"],
            json!(false),
        ),
    ] {
        let parsed = parse(&args.into_iter().map(str::to_owned).collect::<Vec<_>>()).unwrap();
        let Plan::Steps(steps) = plan(&parsed, false, &|_, _, _| unreachable!()).unwrap() else {
            unreachable!();
        };
        assert_eq!(steps[0]["scope"], "file");
        assert_eq!(steps[0]["bodies"], bodies);
    }
    let outline = json!({"result": {"steps": [{"result": {
        "path": "src/lib.rs", "outline": []
    }}]}});
    let rendered = render("read", &outline, true, false);
    assert!(rendered.stdout.contains("src/lib.rs::Symbol"));
    assert!(rendered.stdout.contains("--scope file"));

    let source = json!({"result": {"steps": [{"result": {"path": "src/lib.rs",
        "files": {"src/lib.rs": "fn example() {}\n"}
    }}]}});
    assert_eq!(
        render("read", &source, true, false).stdout,
        "fn example() {}\n"
    );
}

#[test]
fn usage_teaches_main_first_slice_pr_and_four_rare_branch_cases() {
    assert!(USAGE.contains("main-first + slice_pr"));
    assert!(USAGE.contains("slice_pr"));
    assert!(USAGE.contains("throwaway experiments"));
    assert!(USAGE.contains("multi-step breaking migrations"));
    assert!(USAGE.contains("release/v0.1"));
    assert!(USAGE.contains("quarantined"));
}

#[test]
fn pr_cli_forwards_export_dir_commits_and_agent() -> super::Result<()> {
    assert!(USAGE.contains("--export-dir"));
    assert!(USAGE.contains("--commits"));
    assert!(USAGE.contains("--agent"));

    let raw: Vec<String> = [
        "pr",
        "--stack",
        "--draft",
        "--dry-run",
        "--title",
        "Local slice",
        "--export-dir",
        "rel-pr-out",
        "--commits",
        " c1 , c2 ",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    let parsed = parse(&raw)?;
    let expected_dir = std::path::absolute("rel-pr-out")?
        .to_string_lossy()
        .into_owned();
    assert_eq!(
        plan(&parsed, false, &|_, _, _| unreachable!())?,
        Plan::Steps(vec![json!({
            "op": "pr",
            "stack": true,
            "draft": true,
            "dry_run": true,
            "title": "Local slice",
            "export_dir": expected_dir,
            "commits": ["c1", "c2"],
        })])
    );

    let agent_raw: Vec<String> = ["pr", "--export-dir", "agent-out", "--agent", "alice"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    let agent_parsed = parse(&agent_raw)?;
    let agent_dir = std::path::absolute("agent-out")?
        .to_string_lossy()
        .into_owned();
    assert_eq!(
        plan(&agent_parsed, false, &|_, _, _| unreachable!())?,
        Plan::Steps(vec![json!({
            "op": "pr",
            "export_dir": agent_dir,
            "agent": "alice",
        })])
    );

    for bad in [
        vec!["pr", "--commits", " , "],
        vec!["pr", "--export-dir", "  "],
        vec!["pr", "--agent", "  "],
    ] {
        let args: Vec<String> = bad.into_iter().map(str::to_owned).collect();
        let p = parse(&args)?;
        assert!(
            plan(&p, false, &|_, _, _| unreachable!()).is_err(),
            "{args:?}"
        );
    }
    Ok(())
}
