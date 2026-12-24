//! A refused `sgp commit` prints what to fix, and `sgp commit --dry-run` (or `sgp validate`) runs
//! the commit checks without landing anything.

use super::args::parse;
use super::output::render;
use super::plan::{Plan, plan};
use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

fn refused(detail: &Value) -> Value {
    json!({"ok": false, "result": {
        "tx_id": 5, "tx_alive": true, "steps": [],
        "error": {
            "op": "commit", "code": "validation_failed",
            "reason": "validation failed (1 diagnostics)", "detail": detail,
        },
    }})
}

#[test]
fn a_refused_commit_prints_its_diagnostics() {
    let body = refused(&json!({"diagnostics": [{
        "symbol_id": "sym_intro", "line": 7, "message": "a `###` heading starts a new section",
    }]}));
    let stderr = render("commit", &body, false, false).stderr;
    assert!(
        stderr.contains("diagnostic: sym_intro:7: a `###` heading starts a new section"),
        "{stderr}"
    );
}

#[test]
fn a_refused_commit_prints_every_problem_once() {
    let body = refused(&json!({
        "diagnostics": [{"symbol_id": "sym_a", "line": 1, "message": "E0425"}],
        "problems": ["[validation] sym_a:1: E0425", "[orphan_symbol] src/a.rs: unused"],
    }));
    let stderr = render("commit", &body, false, false).stderr;
    assert!(
        stderr.contains("problem: [validation] sym_a:1: E0425"),
        "{stderr}"
    );
    assert!(
        stderr.contains("problem: [orphan_symbol] src/a.rs: unused"),
        "{stderr}"
    );
    assert_eq!(stderr.matches("E0425").count(), 1, "{stderr}");
}

#[test]
fn a_dry_run_previews_instead_of_committing() -> TestResult {
    let no_input = |_: &str, _: Option<&str>, _: Option<&str>| Err("no input".into());
    for args in [&["commit", "--dry-run", "-m", "x"][..], &["validate"][..]] {
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        let Plan::Steps(steps) = plan(&parse(&args)?, true, &no_input)? else {
            return Err("expected steps".into());
        };
        assert!(steps.iter().all(|step| step["op"] != "commit"), "{steps:?}");
        assert!(
            steps.iter().any(|step| step["op"] == "preview"),
            "{steps:?}"
        );
    }
    let body = json!({"ok": true, "result": {"tx_id": 5, "tx_alive": true, "steps": [
        {"result": {"would_commit": false, "problems": ["[orphan_symbol] src/a.rs: unused"]}},
    ]}});
    let rendered = render("commit", &body, true, false);
    assert!(!rendered.ok);
    assert_eq!(rendered.stdout, "would_commit: false\n");
    assert_eq!(
        rendered.stderr,
        "problem: [orphan_symbol] src/a.rs: unused\n"
    );
    Ok(())
}
