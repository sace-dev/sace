//! Checkout and remote default-branch / default-remote resolution (#319).
//!
//! When `[bridges.git] branch` is omitted, callers resolve the repository's actual default branch
//! rather than hardcoding `main`. Every detected remote or branch name is validated through
//! [`GitRemote`] / [`GitRefName`] before leaving this module.

use crate::pr::transport::{run_bridge_command, transport_git};
use crate::{GitBridgeError, GitRefName, GitRemote, git, git_ok};
use std::path::Path;
use std::process::Command;

/// Return `origin` when configured, else the checkout's only configured remote.
#[must_use]
pub fn detect_default_remote(repo: &Path) -> Option<String> {
    if git_ok(repo, &["config", "--get", "remote.origin.url"]) {
        return Some("origin".to_owned());
    }
    let output = git(repo, &["remote"]).ok()?;
    let mut remotes = output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    match (remotes.next(), remotes.next()) {
        (Some(only), None) => GitRemote::new(only).ok().map(|r| r.as_str().to_owned()),
        _ => None,
    }
}

/// Read `refs/remotes/<remote>/HEAD` if it points at a valid plain branch name.
#[must_use]
pub fn detect_remote_head_symref(repo: &Path, remote: &str) -> Option<String> {
    let remote = GitRemote::new(remote).ok()?;
    let (_, branch) = read_remote_head(repo, &remote)?;
    valid_branch_format(repo, &branch).then(|| branch.as_str().to_owned())
}

fn read_remote_head(repo: &Path, remote: &GitRemote) -> Option<(String, GitRefName)> {
    let prefix = format!("refs/remotes/{remote}/");
    let symref = format!("{prefix}HEAD");
    let target = git(repo, &["symbolic-ref", "--quiet", &symref]).ok()?;
    let target = target.trim().to_owned();
    let branch = GitRefName::new(target.strip_prefix(&prefix)?).ok()?;
    Some((target, branch))
}

fn valid_branch_format(repo: &Path, branch: &GitRefName) -> bool {
    let full = format!("refs/heads/{branch}");
    git_ok(repo, &["check-ref-format", &full])
}

fn has_fetched_wildcard_tracking(repo: &Path, remote: &GitRemote, prefix: &str) -> bool {
    let key = format!("remote.{remote}.fetch");
    let Ok(specs) = git(repo, &["config", "--get-all", &key]) else {
        return false;
    };
    let all_heads = format!("refs/heads/*:{prefix}*");
    let tracks_all = specs
        .lines()
        .any(|spec| spec.strip_prefix('+').unwrap_or(spec) == all_heads);
    if !tracks_all || specs.lines().any(|spec| spec.starts_with('^')) {
        return false;
    }
    // A configured remote may have a deliberate HEAD hint before its first fetch.
    git(
        repo,
        &[
            "for-each-ref",
            "--count=1",
            "--format=%(refname)",
            "--",
            prefix,
        ],
    )
    .is_ok_and(|refs| !refs.trim().is_empty())
}

/// Detect the repository's default branch locally (never hits the network):
///
/// 1. A usable `refs/remotes/<remote>/HEAD`
/// 2. Existing remote-tracking refs under `refs/remotes/<remote>/`
/// 3. Current checked-out `HEAD` branch (`refs/heads/<branch>`)
/// 4. Local `refs/heads/main` then `refs/heads/master` (when `HEAD` is detached)
#[must_use]
pub fn detect_default_branch(repo: &Path, remote: &str) -> Option<String> {
    let remote = GitRemote::new(remote).ok()?;
    detect_remote_head_symref(repo, remote.as_str())
        .or_else(|| detect_checkout_branch(repo, &remote))
}

/// Select an inferred Git PR base from local evidence.
///
/// # Errors
///
/// Refuses to export against a guess when a fetched remote's cached default ref is dangling.
pub fn detect_pr_base_branch(repo: &Path, remote: &str) -> Result<Option<String>, GitBridgeError> {
    let remote = GitRemote::new(remote)?;
    let Some((target, branch)) = read_remote_head(repo, &remote) else {
        return Ok(detect_checkout_branch(repo, &remote));
    };
    if git_ok(repo, &["show-ref", "--verify", "--quiet", "--", &target]) {
        return Ok(Some(branch.as_str().to_owned()));
    }
    if !valid_branch_format(repo, &branch) {
        return Ok(detect_checkout_branch(repo, &remote));
    }
    let prefix = format!("refs/remotes/{remote}/");
    if has_fetched_wildcard_tracking(repo, &remote, &prefix) {
        return Err(GitBridgeError::Invalid(format!(
            "cannot infer a Git PR base: cached `{remote}/HEAD` points to missing local ref \
             `{remote}/{branch}`. Run `git fetch --prune {remote}` and \
             `git remote set-head {remote} -a`, or set `branch` under `[bridges.git]` in \
             `sace.toml`."
        )));
    }
    Ok(Some(branch.as_str().to_owned()))
}

fn detect_checkout_branch(repo: &Path, remote: &GitRemote) -> Option<String> {
    // Git has already validated the ref namespace. Filter the names to the subset SACE accepts
    // without running a Git subprocess for each remote-tracking branch.
    let valid = |candidate: &str| {
        GitRefName::new(candidate)
            .ok()
            .map(|name| name.as_str().to_owned())
    };
    let head_branch = git(repo, &["symbolic-ref", "--quiet", "HEAD"])
        .ok()
        .and_then(|raw| raw.trim().strip_prefix("refs/heads/").and_then(valid))
        .filter(|name| git_ok(repo, &["check-ref-format", &format!("refs/heads/{name}")]));
    let prefix = format!("refs/remotes/{}/", remote.as_str());
    if let Ok(raw) = git(
        repo,
        &["for-each-ref", "--format=%(refname)", "--", &prefix],
    ) {
        let branches: Vec<String> = raw
            .lines()
            .filter_map(|line| line.trim().strip_prefix(&prefix))
            .filter(|name| *name != "HEAD")
            .filter_map(valid)
            .collect();
        if branches.len() == 1 {
            return branches.into_iter().next();
        }
        if !branches.is_empty() {
            let has_main = branches.iter().any(|name| name == "main");
            let has_master = branches.iter().any(|name| name == "master");
            let chosen = match (has_main, has_master) {
                (true, false) => Some("main".to_owned()),
                (false, true) => Some("master".to_owned()),
                (true, true) => Some(
                    if head_branch.as_deref() == Some("master") {
                        "master"
                    } else {
                        "main"
                    }
                    .to_owned(),
                ),
                (false, false) => head_branch
                    .as_deref()
                    .filter(|head| branches.iter().any(|name| name == head))
                    .map(ToOwned::to_owned),
            };
            if chosen.is_some() {
                return chosen;
            }
        }
    }
    if head_branch.is_some() {
        return head_branch;
    }
    for candidate in ["main", "master"] {
        let local_ref = format!("refs/heads/{candidate}");
        if git_ok(repo, &["show-ref", "--verify", "--quiet", &local_ref]) {
            return Some(candidate.to_owned());
        }
    }
    None
}

/// Parse `git ls-remote --symref <remote> HEAD` stdout and return the validated default branch.
#[must_use]
pub fn parse_ls_remote_symref_head(stdout: &str) -> Option<String> {
    for line in stdout.lines() {
        let Some(rest) = line.strip_prefix("ref: ") else {
            continue;
        };
        let mut parts = rest.split_whitespace();
        let Some(target) = parts.next() else {
            continue;
        };
        let Some(sym) = parts.next() else {
            continue;
        };
        if sym != "HEAD" {
            continue;
        }
        let branch = target.strip_prefix("refs/heads/")?;
        return GitRefName::new(branch)
            .ok()
            .map(|name| name.as_str().to_owned());
    }
    None
}

/// Whether a `git fetch` error indicates the requested remote ref does not exist on the remote.
#[must_use]
pub fn is_missing_remote_ref_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("couldn't find remote ref")
        || lower.contains("could not find remote ref")
        || lower.contains("no matching remote head")
}

/// Query `git ls-remote --symref -- <remote> HEAD` to learn the remote's default branch.
///
/// # Errors
///
/// Returns [`GitBridgeError`] if `remote` is invalid, unconfigured, or the network command fails.
pub fn detect_remote_default_branch(
    repo: &Path,
    remote: &str,
    configure_auth: impl FnOnce(&str, &mut Command) -> Result<(), GitBridgeError>,
) -> Result<Option<String>, GitBridgeError> {
    let remote = GitRemote::new(remote)?;
    let url = git(repo, &["remote", "get-url", "--", remote.as_str()])?;
    let mut command = transport_git(repo);
    configure_auth(url.trim_end(), &mut command)?;
    command.args(["ls-remote", "--symref", "--", remote.as_str(), "HEAD"]);
    let stdout = run_bridge_command(command, "query the Git remote default branch")?;
    Ok(parse_ls_remote_symref_head(&stdout).filter(|branch| {
        let full = format!("refs/heads/{branch}");
        git_ok(repo, &["check-ref-format", &full])
    }))
}

#[cfg(test)]
mod tests;
