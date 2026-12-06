//! Forge port (#219 finding 17): one interface over GitHub (GitHub Enterprise included), GitLab,
//! Bitbucket, `Azure DevOps` and "no forge". [`parse_forge_remote`] turns a Git remote into a
//! [`ForgeRepo`]; a [`ForgePort`] builds the compare / create-PR URL and finds, opens, retargets,
//! updates or closes pull requests through the forge's CLI (`gh`, `glab`) behind a
//! [`CommandRunner`], so every invocation is unit-testable without the network. Forges without a
//! supported CLI return [`ForgeError::Unsupported`] carrying manual instructions.

mod parse;
mod remote;

#[cfg(test)]
mod tests;

pub use remote::{parse_forge_host, parse_forge_remote};

use parse::{
    GH_FIND_JQ, check_branch, check_pr_id, json_array_of_objects, opened_from_output, owned,
    parse_error, parse_gh_pr_list, parse_glab_mr_list, pick_existing,
};
use remote::{compare_url_for, manual_instructions_for};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::process::Stdio;
use thiserror::Error;

/// The kind of forge hosting the remote (`[bridges.git] forge` in `sace.toml`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ForgeKind {
    Github,
    Gitlab,
    Bitbucket,
    AzureDevops,
    None,
}

impl ForgeKind {
    /// Every kind, in `sace.toml` spelling order.
    pub const ALL: [Self; 5] = [
        Self::Github,
        Self::Gitlab,
        Self::Bitbucket,
        Self::AzureDevops,
        Self::None,
    ];

    /// The `sace.toml` spelling: `github`, `gitlab`, `bitbucket`, `azure-devops` or `none`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Github => "github",
            Self::Gitlab => "gitlab",
            Self::Bitbucket => "bitbucket",
            Self::AzureDevops => "azure-devops",
            Self::None => "none",
        }
    }

    /// Parses the `sace.toml` spelling (see [`ForgeKind::as_str`]); anything else is `None`.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == name)
    }
}

impl fmt::Display for ForgeKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A Git remote resolved to its forge: credentials stripped, host lower-cased.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForgeRepo {
    pub kind: ForgeKind,
    /// Host name without port or credentials (`github.com`, `ghe.corp.internal`, ...).
    pub host: String,
    /// GitHub owner, GitLab `group/subgroup`, Bitbucket workspace or project key, or the
    /// `org/project` of an `Azure DevOps` repository.
    pub owner_path: String,
    pub repo: String,
    /// Web URL of the repository; compare and pull request URLs hang off it.
    pub base_url: String,
}

/// Why a forge operation did not happen.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ForgeError {
    /// A branch, PR id or title was refused before it reached a command or URL.
    #[error("invalid forge input: {0}")]
    Invalid(String),
    /// The forge CLI could not start or exited non-zero (`message` is its stderr).
    #[error("`{program}` failed: {message}")]
    Command { program: String, message: String },
    /// The forge CLI succeeded but printed something this port cannot read.
    #[error("unexpected `{program}` output: {output}")]
    Parse { program: String, output: String },
    /// The forge has no supported CLI; `manual` says what to do by hand.
    #[error("no supported CLI for forge `{kind}`: {manual}")]
    Unsupported { kind: ForgeKind, manual: String },
}

/// An open pull request (merge request) found for a head branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExistingPr {
    /// Forge-local number (`gh` PR number, `glab` MR iid).
    pub id: String,
    pub url: String,
    pub base_branch: String,
}

/// What [`ForgePort::open_pr`] opens.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenPrRequest {
    pub base_branch: String,
    pub head_branch: String,
    pub title: String,
    pub body: String,
    pub draft: bool,
}

/// A pull request [`ForgePort::open_pr`] opened.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenedPr {
    pub id: String,
    pub url: String,
}

/// Runs a forge CLI. Production uses [`SystemRunner`]; tests inject a recording mock.
pub trait CommandRunner {
    /// Runs `program` with `args` (no shell) and returns its trimmed stdout.
    fn run(&self, program: &str, args: &[String]) -> Result<String, ForgeError>;
}

/// Runs the CLI as a child process with prompts disabled and stdin closed.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemRunner;

impl CommandRunner for SystemRunner {
    fn run(&self, program: &str, args: &[String]) -> Result<String, ForgeError> {
        let failed = |message: String| ForgeError::Command {
            program: program.to_owned(),
            message,
        };
        let output = sace_host::command(program)
            .args(args)
            .stdin(Stdio::null())
            .env("GH_PROMPT_DISABLED", "1")
            .env("NO_PROMPT", "1")
            .output()
            .map_err(|error| failed(error.to_string()))?;
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
        } else {
            Err(failed(
                String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            ))
        }
    }
}

/// One forge, whatever its kind: URLs, instructions and pull request operations.
pub trait ForgePort {
    fn kind(&self) -> ForgeKind;

    /// The page that opens a pull request from `head_branch` into `base_branch` (`None` when
    /// there is no forge).
    fn compare_url(&self, base_branch: &str, head_branch: &str) -> Option<String>;

    /// What a human does to open the pull request by hand.
    fn manual_instructions(&self, base_branch: &str, head_branch: &str) -> String;

    /// The open pull request from `head_branch` (same repository), preferring one into
    /// `base_branch`.
    fn find_pr(
        &self,
        head_branch: &str,
        base_branch: &str,
    ) -> Result<Option<ExistingPr>, ForgeError>;

    fn open_pr(&self, req: &OpenPrRequest) -> Result<OpenedPr, ForgeError>;

    fn retarget_pr(&self, pr_id: &str, new_base: &str) -> Result<(), ForgeError>;

    /// The pull request's current description.
    fn pr_body(&self, pr_id: &str) -> Result<String, ForgeError>;

    fn update_pr_body(&self, pr_id: &str, body: &str) -> Result<(), ForgeError>;

    /// Closes the pull request, leaving `reason` as a comment when it is not blank.
    fn close_pr(&self, pr_id: &str, reason: &str) -> Result<(), ForgeError>;
}

/// The [`ForgePort`] for every kind: `gh` for GitHub, `glab` for GitLab, and
/// [`ForgeError::Unsupported`] with manual instructions for the rest.
pub struct CliForge<'r> {
    repo: ForgeRepo,
    runner: Box<dyn CommandRunner + 'r>,
}

impl<'r> CliForge<'r> {
    /// A forge port for `repo` that runs its CLI through `runner`.
    #[must_use]
    pub fn new(repo: ForgeRepo, runner: Box<dyn CommandRunner + 'r>) -> Self {
        Self { repo, runner }
    }

    /// The remote this port talks to.
    #[must_use]
    pub fn repo(&self) -> &ForgeRepo {
        &self.repo
    }

    /// The `--repo` value: `host/owner/repo` for `gh` (so GitHub Enterprise hosts work), the
    /// repository URL for `glab` (unambiguous with nested groups).
    fn repo_arg(&self) -> String {
        if self.repo.kind == ForgeKind::Github {
            format!(
                "{}/{}/{}",
                self.repo.host, self.repo.owner_path, self.repo.repo
            )
        } else {
            self.repo.base_url.clone()
        }
    }

    fn run(&self, program: &str, args: &[String]) -> Result<String, ForgeError> {
        self.runner.run(program, args)
    }

    fn unsupported(&self, action: &str) -> ForgeError {
        ForgeError::Unsupported {
            kind: self.repo.kind,
            manual: format!("{action} in the web UI at {}", self.repo.base_url),
        }
    }
}

impl ForgePort for CliForge<'_> {
    fn kind(&self) -> ForgeKind {
        self.repo.kind
    }

    fn compare_url(&self, base_branch: &str, head_branch: &str) -> Option<String> {
        compare_url_for(&self.repo, base_branch, head_branch)
    }

    fn manual_instructions(&self, base_branch: &str, head_branch: &str) -> String {
        manual_instructions_for(&self.repo, base_branch, head_branch)
    }

    fn find_pr(
        &self,
        head_branch: &str,
        base_branch: &str,
    ) -> Result<Option<ExistingPr>, ForgeError> {
        check_branch(head_branch)?;
        check_branch(base_branch)?;
        let repo = self.repo_arg();
        let candidates = match self.repo.kind {
            ForgeKind::Github => {
                let args = owned(&[
                    "pr",
                    "list",
                    "--repo",
                    &repo,
                    "--state",
                    "open",
                    "--head",
                    head_branch,
                    "--limit",
                    "100",
                    "--json",
                    "number,url,baseRefName,isCrossRepository",
                    "--jq",
                    GH_FIND_JQ,
                ]);
                parse_gh_pr_list(&self.run("gh", &args)?)?
            }
            ForgeKind::Gitlab => {
                let args = owned(&[
                    "mr",
                    "list",
                    "--repo",
                    &repo,
                    "--source-branch",
                    head_branch,
                    "--output",
                    "json",
                ]);
                parse_glab_mr_list(&self.run("glab", &args)?, &self.repo.base_url)?
            }
            ForgeKind::Bitbucket | ForgeKind::AzureDevops | ForgeKind::None => {
                return Err(self.unsupported(&format!(
                    "look for an open pull request from `{head_branch}`"
                )));
            }
        };
        Ok(pick_existing(candidates, base_branch))
    }

    fn open_pr(&self, req: &OpenPrRequest) -> Result<OpenedPr, ForgeError> {
        check_branch(&req.base_branch)?;
        check_branch(&req.head_branch)?;
        if req.title.trim().is_empty() {
            return Err(ForgeError::Invalid("pull request title is empty".into()));
        }
        let repo = self.repo_arg();
        let (program, url_marker, args) = match self.repo.kind {
            ForgeKind::Github => {
                let mut args = owned(&[
                    "pr",
                    "create",
                    "--repo",
                    &repo,
                    "--base",
                    &req.base_branch,
                    "--head",
                    &req.head_branch,
                ]);
                args.push(format!("--title={}", req.title));
                args.push(format!("--body={}", req.body));
                if req.draft {
                    args.push("--draft".to_owned());
                }
                ("gh", "/pull/", args)
            }
            ForgeKind::Gitlab => {
                let mut args = owned(&[
                    "mr",
                    "create",
                    "--repo",
                    &repo,
                    "--source-branch",
                    &req.head_branch,
                    "--target-branch",
                    &req.base_branch,
                ]);
                args.push(format!("--title={}", req.title));
                args.push(format!("--description={}", req.body));
                if req.draft {
                    args.push("--draft".to_owned());
                }
                args.push("--yes".to_owned());
                ("glab", "/-/merge_requests/", args)
            }
            ForgeKind::Bitbucket | ForgeKind::AzureDevops | ForgeKind::None => {
                return Err(ForgeError::Unsupported {
                    kind: self.repo.kind,
                    manual: self.manual_instructions(&req.base_branch, &req.head_branch),
                });
            }
        };
        let output = self.run(program, &args)?;
        opened_from_output(program, &output, url_marker)
    }

    fn retarget_pr(&self, pr_id: &str, new_base: &str) -> Result<(), ForgeError> {
        check_pr_id(pr_id)?;
        check_branch(new_base)?;
        let repo = self.repo_arg();
        match self.repo.kind {
            ForgeKind::Github => {
                let args = owned(&["pr", "edit", pr_id, "--repo", &repo, "--base", new_base]);
                self.run("gh", &args)?;
            }
            ForgeKind::Gitlab => {
                let args = owned(&[
                    "mr",
                    "update",
                    pr_id,
                    "--repo",
                    &repo,
                    "--target-branch",
                    new_base,
                ]);
                self.run("glab", &args)?;
            }
            ForgeKind::Bitbucket | ForgeKind::AzureDevops | ForgeKind::None => {
                return Err(self.unsupported(&format!(
                    "change the target branch of pull request {pr_id} to `{new_base}`"
                )));
            }
        }
        Ok(())
    }

    fn pr_body(&self, pr_id: &str) -> Result<String, ForgeError> {
        check_pr_id(pr_id)?;
        let repo = self.repo_arg();
        match self.repo.kind {
            ForgeKind::Github => {
                let args = owned(&[
                    "pr", "view", pr_id, "--repo", &repo, "--json", "body", "--jq", ".body",
                ]);
                self.run("gh", &args)
            }
            ForgeKind::Gitlab => {
                let args = owned(&["mr", "view", pr_id, "--repo", &repo, "--output", "json"]);
                let output = self.run("glab", &args)?;
                // `glab mr view --output json` prints one object; read it as a one-element array.
                json_array_of_objects(&format!("[{output}]"))
                    .and_then(|mut objects| objects.pop())
                    .and_then(|mut fields| fields.remove("description"))
                    .map(|body| if body == "null" { String::new() } else { body })
                    .ok_or_else(|| parse_error("glab", &output))
            }
            ForgeKind::Bitbucket | ForgeKind::AzureDevops | ForgeKind::None => {
                Err(self.unsupported(&format!("read the description of pull request {pr_id}")))
            }
        }
    }

    fn update_pr_body(&self, pr_id: &str, body: &str) -> Result<(), ForgeError> {
        check_pr_id(pr_id)?;
        let repo = self.repo_arg();
        match self.repo.kind {
            ForgeKind::Github => {
                let mut args = owned(&["pr", "edit", pr_id, "--repo", &repo]);
                args.push(format!("--body={body}"));
                self.run("gh", &args)?;
            }
            ForgeKind::Gitlab => {
                let mut args = owned(&["mr", "update", pr_id, "--repo", &repo]);
                args.push(format!("--description={body}"));
                self.run("glab", &args)?;
            }
            ForgeKind::Bitbucket | ForgeKind::AzureDevops | ForgeKind::None => {
                return Err(
                    self.unsupported(&format!("replace the description of pull request {pr_id}"))
                );
            }
        }
        Ok(())
    }

    fn close_pr(&self, pr_id: &str, reason: &str) -> Result<(), ForgeError> {
        check_pr_id(pr_id)?;
        let repo = self.repo_arg();
        let reason = reason.trim();
        match self.repo.kind {
            ForgeKind::Github => {
                let mut args = owned(&["pr", "close", pr_id, "--repo", &repo]);
                if !reason.is_empty() {
                    args.push(format!("--comment={reason}"));
                }
                self.run("gh", &args)?;
            }
            ForgeKind::Gitlab => {
                if !reason.is_empty() {
                    let mut note = owned(&["mr", "note", "create", pr_id, "--repo", &repo]);
                    note.push(format!("--message={reason}"));
                    self.run("glab", &note)?;
                }
                self.run("glab", &owned(&["mr", "close", pr_id, "--repo", &repo]))?;
            }
            ForgeKind::Bitbucket | ForgeKind::AzureDevops | ForgeKind::None => {
                return Err(
                    self.unsupported(&format!("close pull request {pr_id} (reason: {reason})"))
                );
            }
        }
        Ok(())
    }
}

impl fmt::Debug for CliForge<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CliForge")
            .field("repo", &self.repo)
            .finish_non_exhaustive()
    }
}

/// The forge port for `repo`, running its CLI as a child process.
#[must_use]
pub fn forge_for(repo: ForgeRepo) -> Box<dyn ForgePort> {
    forge_with_runner(repo, Box::new(SystemRunner))
}

/// The forge port for `repo`, running its CLI through `runner` (tests pass a mock).
#[must_use]
pub fn forge_with_runner<'r>(
    repo: ForgeRepo,
    runner: Box<dyn CommandRunner + 'r>,
) -> Box<dyn ForgePort + 'r> {
    Box::new(CliForge::new(repo, runner))
}
