//! Read committed SACE history, independently of any staged transaction.

use super::args::{Global, Parsed, usage};
use super::followed_ref;
use super::session::{SessionState, Target, session_path};
use super::tx_admin::percent_encode_query;
use super::{Result, Value};
use std::fmt::Write as _;
use std::path::Path;

fn query(parsed: &Parsed, branch: &str) -> Result<String> {
    let limit = parsed
        .value("limit")
        .unwrap_or("10")
        .parse::<u64>()
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| usage("--limit must be a positive integer"))?;
    Ok(format!(
        "limit={limit}&ref={}",
        percent_encode_query(branch)
    ))
}

fn render(body: &Value) -> Result<String> {
    let commits = body
        .pointer("/result/commits")
        .and_then(Value::as_array)
        .ok_or("missing commits in history response")?;
    let mut out = String::new();
    for entry in commits {
        let id = entry["commit_id"].as_str().ok_or("missing commit id")?;
        let parent = entry["parents"][0].as_str().unwrap_or("root");
        let message = entry["message"].as_str().unwrap_or_default();
        let subject = message.lines().next().unwrap_or_default();
        writeln!(out, "{id:.12}  parent {parent:.12}  {subject}")?;
    }
    Ok(out)
}

pub(super) async fn run(
    home: &Path,
    global: &Global,
    target: &Target,
    key: &str,
    parsed: &Parsed,
) -> Result<bool> {
    let path = session_path(home, &target.origin, &target.repo, key);
    let mut state = SessionState::load(&path).unwrap_or_default();
    let client = target.api_client()?;
    let url = |state: &SessionState| -> Result<String> {
        let branch = global
            .ref_name
            .as_deref()
            .or(state.ref_name.as_deref())
            .unwrap_or("main");
        let params = query(parsed, branch)?;
        Ok(format!("/v1/repos/{}/commits?{params}", target.repo))
    };
    let body = match client.get(&url(&state)?).await {
        Ok(body) => body,
        Err(error) => {
            // @sace-calls leave_after_refusal
            let Some(notice) = followed_ref::leave_after_refusal(&mut state, &error.to_string())
            else {
                return Err(error);
            };
            state.save(&path)?;
            eprintln!("sgp: {notice}");
            if global.ref_name.is_some() {
                return Err(error);
            }
            client.get(&url(&state)?).await?
        }
    };
    if global.json {
        println!("{body}");
    } else {
        print!("{}", render(&body)?);
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::super::args::parse;
    use super::{Result, query, render};
    use serde_json::json;

    #[test]
    fn log_queries_the_selected_ref_and_renders_subjects() -> Result<()> {
        let mut args = vec!["log".to_owned()];
        assert_eq!(query(&parse(&args)?, "a&b")?, "limit=10&ref=a%26b");
        args.extend(["--limit".to_owned(), "3".to_owned()]);
        assert_eq!(query(&parse(&args)?, "main")?, "limit=3&ref=main");
        for invalid in ["0", "-1", "abc"] {
            args[2] = invalid.to_owned();
            assert!(query(&parse(&args)?, "main").is_err());
        }
        let body = json!({"result": {"commits": [
            {"commit_id":"1234567890abc", "parents":["abc"], "message":"fix\nbody"},
            {"commit_id":"abc", "parents":[], "message":"init"}
        ]}});
        assert_eq!(
            render(&body)?,
            "1234567890ab  parent abc  fix\nabc  parent root  init\n"
        );
        Ok(())
    }
}
