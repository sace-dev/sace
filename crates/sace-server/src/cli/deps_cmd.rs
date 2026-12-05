//! `sace deps add|remove|sync` (#160): SACE-native dependency management through the daemon
//! (`POST /v1/repos/{repo}/deps`). The package manager runs on the server in a dependency
//! workspace projected from the branch; the updated manifest and lockfile land as one SACE commit.

use super::Result;
use super::client::{LocalDaemonClient, REMOTE_VALUES, Remote};
use super::options::Options;
use sace_sgp::deps::{
    DepsAction, InstallPackagesRequest, MAX_PACKAGES, PackageManager, validate_request,
};
use serde_json::Value;
use std::path::Path;

/// Parsed `sace deps` arguments.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct DepsArgs<'a> {
    pub request: InstallPackagesRequest,
    pub repo: Option<&'a str>,
    pub remote: Remote<'a>,
    pub json: bool,
}

fn action(word: &str) -> Result<DepsAction> {
    match word {
        "add" => Ok(DepsAction::Add),
        "remove" | "rm" => Ok(DepsAction::Remove),
        "sync" | "install" => Ok(DepsAction::Sync),
        _ => Err(format!("unknown deps action `{word}`: expected add, remove or sync").into()),
    }
}

fn manager(name: &str) -> Result<PackageManager> {
    serde_json::from_value(Value::String(name.to_string())).map_err(|_| {
        let known: Vec<&str> = PackageManager::ALL.iter().map(|m| m.as_str()).collect();
        format!(
            "unknown --manager `{name}`: expected one of {}",
            known.join(", ")
        )
        .into()
    })
}

/// Parse `sace deps <add|remove|sync> [<pkg>...] [--dev] [--manager m] [--repo r] [--branch b]
/// [--message msg] [--url u] [--token t] [--ca pem] [--json]`. Every package spec is validated
/// here with the server's own rules (no flags, no shell metacharacters) before anything is sent.
pub(super) fn parse(args: &[String]) -> Result<DepsArgs<'_>> {
    let mut values = vec!["manager", "repo", "branch", "message", "package", "dir"];
    values.extend(REMOTE_VALUES);
    let options = Options::parse(args, &["dev", "json"], &values, 1 + MAX_PACKAGES)?;
    let (verb, packages) = options
        .positional
        .split_first()
        .ok_or("deps needs an action: sace deps <add|remove|sync> [<package>...]")?;
    let request = InstallPackagesRequest {
        action: action(verb)?,
        packages: packages.iter().map(ToString::to_string).collect(),
        dev: options.flag("dev"),
        manager: options.value("manager").map(manager).transpose()?,
        branch: options.value("branch").map(str::to_string),
        message: options.value("message").map(str::to_string),
        package: options.value("package").map(str::to_string),
        dir: options.value("dir").map(str::to_string),
    };
    validate_request(&request)?;
    let repo = options.value("repo");
    if let Some(repo) = repo {
        crate::registry::validate_repo_id(repo)?;
    }
    Ok(DepsArgs {
        request,
        repo,
        remote: Remote::from_options(&options)?,
        json: options.flag("json"),
    })
}

/// The `POST /v1/repos/{repo}/deps` body (absent options are omitted).
pub(super) fn payload(request: &InstallPackagesRequest) -> Result<Value> {
    let mut body = serde_json::to_value(request)?;
    if let Value::Object(fields) = &mut body {
        fields.retain(|_, value| !value.is_null());
    }
    Ok(body)
}

/// Human summary of a `200` reply.
fn summary(reply: &Value) -> String {
    let result = &reply["result"];
    let text = |key: &str| result[key].as_str().unwrap_or("?").to_string();
    let list = |key: &str| {
        result[key]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default()
    };
    let packages = list("packages");
    let head = format!(
        "deps {}{}{} ({}) on {}",
        text("action"),
        if packages.is_empty() { "" } else { " " },
        packages,
        text("manager"),
        text("branch"),
    );
    match result["commit_id"].as_str() {
        Some(commit) => format!(
            "{head}: commit {commit}\n  updated: {}",
            list("updated_files")
        ),
        None => format!("{head}: no manifest or lockfile changed"),
    }
}

/// `sace deps`.
pub(super) async fn run(home: &Path, args: &[String]) -> Result<()> {
    let parsed = parse(args)?;
    let client = LocalDaemonClient::connect(home, &parsed.remote)?;
    let repo = match parsed.repo {
        Some(repo) => repo.to_string(),
        None => client.repo(None).await?,
    };
    let path = format!("/v1/repos/{repo}/deps");
    let reply = client.post(&path, &payload(&parsed.request)?).await?;
    if parsed.json {
        println!("{}", serde_json::to_string_pretty(&reply)?);
    } else {
        println!("{}", summary(&reply));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn args(words: &[&str]) -> Vec<String> {
        words.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn add_parses_packages_and_options_into_the_payload() {
        let raw = args(&[
            "add",
            "left-pad@^1.3.0",
            "@scope/pkg@2",
            "--dev",
            "--manager",
            "pnpm",
            "--repo",
            "demo",
            "--branch",
            "feature/x",
            "--url",
            "http://127.0.0.1:8443",
            "--token",
            "tok",
            "--json",
        ]);
        let parsed = parse(&raw).unwrap();
        assert_eq!(parsed.repo, Some("demo"));
        assert!(parsed.json);
        assert_eq!(parsed.remote.url, Some("http://127.0.0.1:8443"));
        assert_eq!(parsed.remote.token, Some("tok"));
        assert_eq!(
            payload(&parsed.request).unwrap(),
            json!({ "action": "add", "packages": ["left-pad@^1.3.0", "@scope/pkg@2"],
                    "dev": true, "manager": "pnpm", "branch": "feature/x" })
        );
    }

    #[test]
    fn remove_and_sync_build_minimal_payloads() {
        let raw = args(&["remove", "left-pad"]);
        let parsed = parse(&raw).unwrap();
        assert_eq!(parsed.repo, None);
        assert_eq!(parsed.remote, Remote::default());
        assert_eq!(
            payload(&parsed.request).unwrap(),
            json!({ "action": "remove", "packages": ["left-pad"], "dev": false })
        );
        let raw = args(&["sync", "--manager", "cargo"]);
        assert_eq!(
            payload(&parse(&raw).unwrap().request).unwrap(),
            json!({ "action": "sync", "packages": [], "dev": false, "manager": "cargo" })
        );
    }

    #[test]
    fn hostile_or_malformed_input_is_rejected_before_sending() {
        for bad in [
            &[][..],
            &["upgrade", "x"][..],
            &["add"][..],
            &["remove"][..],
            &["sync", "left-pad"][..],
            &["add", "--evil-flag"][..],
            &["add", "; rm -rf /"][..],
            &["add", "$(id)"][..],
            &["add", "foo", "--manager", "gem"][..],
            &["add", "foo", "--repo", "../escape"][..],
            &["add", "foo", "--branch", "-x"][..],
            &["add", "foo", "--url", "file:///etc"][..],
        ] {
            assert!(parse(&args(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn summary_reports_the_commit_or_a_no_op() {
        let landed = json!({ "ok": true, "result": {
            "manager": "npm", "action": "add", "packages": ["left-pad@^1.3.0"],
            "branch": "main", "commit_id": "c1",
            "updated_files": ["package-lock.json", "package.json"] } });
        assert_eq!(
            summary(&landed),
            "deps add left-pad@^1.3.0 (npm) on main: commit c1\n  updated: package-lock.json, \
             package.json"
        );
        let noop = json!({ "ok": true, "result": {
            "manager": "cargo", "action": "sync", "packages": [], "branch": "main",
            "commit_id": null, "updated_files": [] } });
        assert_eq!(
            summary(&noop),
            "deps sync (cargo) on main: no manifest or lockfile changed"
        );
    }
}
