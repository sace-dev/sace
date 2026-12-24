//! `sgp branch` creates, lists and deletes branches without a hand-written pipeline.

use super::args::parse;
use super::plan::{Plan, plan};
use serde_json::{Value, json};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn steps(args: &[&str]) -> TestResult<Value> {
    let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    let no_input = |_: &str, _: Option<&str>, _: Option<&str>| Err("no input".into());
    match plan(&parse(&args)?, false, &no_input)? {
        Plan::Steps(steps) => Ok(json!(steps)),
        _ => Err("expected steps".into()),
    }
}

#[test]
fn branch_subcommands_build_the_branch_step() -> TestResult {
    let list = json!([{"op": "branch", "action": "list"}]);
    assert_eq!(steps(&["branch"])?, list);
    assert_eq!(steps(&["branch", "list"])?, list);
    assert_eq!(
        steps(&["branch", "create", "eval/x"])?,
        json!([{"op": "branch", "action": "create", "name": "eval/x", "from_ref": "main"}])
    );
    assert_eq!(
        steps(&[
            "branch",
            "create",
            "eval/x",
            "--from",
            "1a2b3c4d",
            "--reason",
            "experiment"
        ])?,
        json!([{
            "op": "branch", "action": "create", "name": "eval/x", "from_ref": "1a2b3c4d",
            "reason": "experiment",
        }])
    );
    assert_eq!(
        steps(&["branch", "delete", "eval/x"])?,
        json!([{"op": "branch", "action": "delete", "name": "eval/x"}])
    );
    Ok(())
}

#[test]
fn a_wrong_branch_call_shows_the_working_ones() -> TestResult {
    for args in [&["branch", "eval/x"][..], &["branch", "create"][..]] {
        let error = steps(args).err().ok_or("accepted")?.to_string();
        assert!(error.contains("sgp branch create <name>"), "{error}");
    }
    Ok(())
}
