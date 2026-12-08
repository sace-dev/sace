//! Process execution, transport configuration, credential scrubbing, and scratch clone helpers.

use super::GitTarget;
use crate::{GitBridgeError, git, git_bytes, git_ok, rev_parse_str};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

pub(super) type PrWorkspace = sace_host::ScratchDir;

/// Run a non-interactive Git command with a deadline and a credential-safe diagnostic.
pub(super) fn remote_git(
    dir: &Path,
    args: &[&str],
    operation: &str,
) -> Result<String, GitBridgeError> {
    let mut command = transport_git(dir);
    command.args(args);
    run_bridge_command(command, operation)
}

/// Disable hooks and LFS smudging for the bridge's internal Git operations.
pub(crate) fn git_command(dir: &Path) -> Command {
    let mut command = checkout_command(dir);
    command
        .args(["-c", "core.hooksPath=/dev/null"])
        .env("GIT_LFS_SKIP_SMUDGE", "1");
    command
}

/// Keep Git's diagnostic while removing URL credentials and authorization headers.
pub(crate) fn scrub_git_error(stderr: &[u8]) -> String {
    let stderr = String::from_utf8_lossy(stderr);
    let mut safe = Vec::new();
    for line in stderr
        .lines()
        .rev()
        .filter(|line| !line.trim().is_empty())
        .take(8)
    {
        let lower = line.to_ascii_lowercase();
        if lower.contains("authorization:") || lower.contains("extraheader=") {
            continue;
        }
        let words = line.split_whitespace().map(|word| {
            if let Some((scheme, rest)) = word.split_once("://") {
                let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
                if let Some((_, host)) = rest[..end].rsplit_once('@') {
                    return format!("{scheme}://{host}{}", &rest[end..]);
                }
            }
            word.to_owned()
        });
        safe.push(words.collect::<Vec<_>>().join(" "));
    }
    safe.reverse();
    safe.join("\n")
        .chars()
        .filter(|ch| !ch.is_control() || *ch == '\n')
        .take(4096)
        .collect()
}

/// Run a network Git or forge process with a wall-clock deadline. Capture to files so a
/// descendant holding a pipe open cannot keep the caller blocked after a timeout.
pub(crate) fn run_bridge_command(
    command: Command,
    operation: &str,
) -> Result<String, GitBridgeError> {
    run_bridge_command_with_input(command, operation, Stdio::null())
}

pub(crate) fn run_bridge_command_with_input(
    command: Command,
    operation: &str,
    input: Stdio,
) -> Result<String, GitBridgeError> {
    let timeout = sace_host::timeout_from_env("SACE_GIT_TIMEOUT_MS", Duration::from_mins(1));
    run_bridge_command_within(command, operation, timeout, input)
}

/// [`run_bridge_command`] with an explicit deadline. The child leads its own process group
/// ([`sace_host::spawn_in_group`]) and a timeout kills the WHOLE tree
/// ([`sace_host::wait_bounded`] -> `kill_tree`), so a `git` that started `ssh`, a credential
/// helper or `gh` never leaves those grandchildren running (#236).
pub(super) fn run_bridge_command_within(
    mut command: Command,
    operation: &str,
    timeout: Duration,
    input: Stdio,
) -> Result<String, GitBridgeError> {
    const ERROR_BYTES: u64 = 8192;

    let capture = sace_host::ScratchDir::new("git-output")?;
    let stdout = capture.path().join("stdout");
    let stderr = capture.path().join("stderr");
    command
        .stdout(fs::File::create_new(&stdout)?)
        .stderr(fs::File::create_new(&stderr)?);

    let mut child = sace_host::spawn_in_group_with_stdin(&mut command, input)
        .map_err(|error| GitBridgeError::Git(format!("{operation}: {error}")))?;
    let exit = sace_host::wait_bounded(&mut child, timeout).map_err(|error| {
        GitBridgeError::Git(format!("{operation}: cannot wait for command: {error}"))
    })?;
    if exit.timed_out {
        return Err(GitBridgeError::Git(format!(
            "{operation}: timed out after {} ms",
            timeout.as_millis()
        )));
    }
    let status = exit.status;
    if status.success() {
        return Ok(String::from_utf8_lossy(&fs::read(stdout)?).into_owned());
    }

    let mut stderr = fs::File::open(stderr)?;
    stderr.seek(SeekFrom::Start(
        stderr.metadata()?.len().saturating_sub(ERROR_BYTES),
    ))?;
    let mut bytes = Vec::new();
    stderr.take(ERROR_BYTES).read_to_end(&mut bytes)?;
    let mut detail = String::from_utf8_lossy(&bytes).into_owned();
    for (key, value) in command.get_envs() {
        if (key == "SACE_GIT_PASSWORD"
            || key == "GH_TOKEN"
            || key == "GITHUB_TOKEN"
            || key == "GITLAB_TOKEN")
            && let Some(secret) = value
                .and_then(std::ffi::OsStr::to_str)
                .filter(|s| !s.is_empty())
        {
            detail = detail.replace(secret, "***");
        }
    }
    let detail = scrub_git_error(detail.as_bytes());
    Err(GitBridgeError::Git(format!(
        "{operation} failed ({status}): {detail}"
    )))
}

pub(crate) fn transport_git(dir: &Path) -> Command {
    let mut command = git_command(dir);
    if std::env::var_os("GIT_SSH_COMMAND").is_none()
        && !git_ok(dir, &["config", "--get", "core.sshCommand"])
    {
        command.env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes");
    }
    command
}

pub(super) fn authenticated_git(
    dir: &Path,
    args: &[&str],
    operation: &str,
    url: &str,
    configure: &impl Fn(&str, &mut Command) -> Result<(), GitBridgeError>,
) -> Result<String, GitBridgeError> {
    let mut command = transport_git(dir);
    configure(url, &mut command)?;
    command.args(args);
    run_bridge_command(command, operation)
}

/// Gitlinks are commit pointers. The bridge must never read or overwrite their checkout paths.
/// Entries are parsed as bytes: a gitlink whose path is not UTF-8 cannot contain any (UTF-8)
/// SACE path, so it is skipped rather than decoded lossily into a path that might.
pub(crate) fn gitlinks(
    repo: &Path,
    tree: Option<&str>,
) -> Result<BTreeSet<String>, GitBridgeError> {
    let entries = match tree {
        Some(tree) => git_bytes(repo, &["ls-tree", "-r", "-z", tree, "--", "."])?,
        None => git_bytes(repo, &["ls-files", "--stage", "-z", "--", "."])?,
    };
    Ok(entries
        .split(|byte| *byte == 0)
        .filter_map(|entry| {
            let tab = entry.iter().position(|byte| *byte == b'\t')?;
            let (mode_and_object, path) = entry.split_at(tab);
            if !mode_and_object.starts_with(b"160000 ") {
                return None;
            }
            std::str::from_utf8(path.get(1..)?).ok().map(str::to_owned)
        })
        .collect())
}

pub(crate) fn checkout_command(dir: &Path) -> Command {
    let mut command = sace_host::command("git");
    command
        .arg("-C")
        .arg(dir)
        .args(["-c", "protocol.ext.allow=never"])
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_CURL_VERBOSE")
        .env_remove("GIT_ASKPASS")
        .env_remove("SSH_ASKPASS")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "never")
        .stdin(Stdio::null());
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("GIT_TRACE") {
            command.env_remove(name);
        }
    }
    command
}

/// Run `git` and decode its output as UTF-8 without lossy replacement. Under `-z` Git reports
/// paths verbatim, so they can hold arbitrary bytes, but SACE paths are UTF-8. A path that is
/// not is reported with its bytes escaped instead of being silently turned into U+FFFD.
pub(crate) fn git_utf8(dir: &Path, args: &[&str]) -> Result<String, GitBridgeError> {
    String::from_utf8(git_bytes(dir, args)?).map_err(|error| {
        let bytes = error.as_bytes();
        let (head, tail) = bytes.split_at(error.utf8_error().valid_up_to());
        let start = head
            .iter()
            .rposition(|byte| matches!(byte, 0 | b'\n'))
            .map_or(0, |at| at + 1);
        let end = tail
            .iter()
            .position(|byte| matches!(byte, 0 | b'\n'))
            .map_or(bytes.len(), |at| head.len() + at);
        GitBridgeError::Invalid(format!(
            "Git path \"{}\" is not valid UTF-8; SACE cannot represent it, so rename it or keep \
             it out of the registered tree",
            bytes.get(start..end).unwrap_or_default().escape_ascii()
        ))
    })
}

/// A single-line path from `git` (`--show-prefix`, `--show-toplevel`): strictly UTF-8, with only
/// the terminating newline removed so leading or trailing spaces in directory names survive.
pub(crate) fn git_line(dir: &Path, args: &[&str]) -> Result<String, GitBridgeError> {
    let mut line = git_utf8(dir, args)?;
    if line.ends_with('\n') {
        line.pop();
    }
    Ok(line)
}

/// The registered checkout's effective line-ending conversion (`core.autocrlf`, `core.eol`) as
/// `key=value` settings. SACE stores that checkout's working-tree bytes, so every scratch
/// checkout the bridge imports from or commits in must convert exactly like it. Otherwise a
/// CRLF registration commits CRLF into LF blobs (or reads LF where it imported CRLF) and every
/// line of a touched file shows as changed.
pub(crate) fn line_ending_config(repo: &Path) -> Vec<String> {
    let value = |key: &str| {
        git(repo, &["config", "--get", key])
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    };
    let autocrlf = value("core.autocrlf").unwrap_or_else(|| "false".to_owned());
    let mut settings = vec![format!("core.autocrlf={autocrlf}")];
    if let Some(eol) = value("core.eol") {
        settings.push(format!("core.eol={eol}"));
    }
    settings
}

/// Clone `repo` into a scratch workspace and fetch the configured base without a checkout.
/// Only a remote `repo` already configures is used, never a URL
/// or path written into `[bridges.git]`.
pub(super) fn prepare_pr_checkout(
    repo: &Path,
    target: &GitTarget,
    configure: &impl Fn(&str, &mut Command) -> Result<(), GitBridgeError>,
) -> Result<(PrWorkspace, String, String, (String, String)), GitBridgeError> {
    let top = git_line(repo, &["rev-parse", "--show-toplevel"])?;
    let subdir = git_line(repo, &["rev-parse", "--show-prefix"])?;
    let url = git(repo, &["remote", "get-url", "--", &target.remote])?;
    let url = url.trim();
    let push_url = git(repo, &["remote", "get-url", "--push", "--", &target.remote])?;
    let workspace = PrWorkspace::new("export-pr")?;
    let work = workspace.path().join("repo");
    let work_path = work.to_string_lossy();
    // `--shared` borrows the source's object store through `objects/info/alternates` instead of
    // copying every pack on each export. The clone's own writes (fetched base, slice commits)
    // land in its private store, so the source's refs, objects, index and worktree are never
    // written; dropping `workspace` deletes the clone, including on error.
    remote_git(
        repo,
        &[
            "clone",
            "--quiet",
            "--shared",
            "--no-checkout",
            "--",
            &top,
            &work_path,
        ],
        "clone repository for PR export",
    )?;
    // Relative local origin URLs are relative to the original Git repository.
    let remote_url = |value: &str| {
        if value.contains(':') || Path::new(value).is_absolute() {
            value.to_owned()
        } else {
            Path::new(&top).join(value).to_string_lossy().into_owned()
        }
    };
    remote_git(
        &work,
        &["remote", "set-url", "origin", &remote_url(url)],
        "configure origin",
    )?;
    remote_git(
        &work,
        &[
            "remote",
            "set-url",
            "--push",
            "origin",
            &remote_url(push_url.trim()),
        ],
        "configure origin push URL",
    )?;
    copy_pr_config(repo, &work, &target.remote)?;
    // Every later checkout, base re-import and `git add` in the clone converts line endings
    // like the registered checkout (see `line_ending_config`).
    for setting in line_ending_config(repo) {
        if let Some((key, value)) = setting.split_once('=') {
            git(&work, &["config", key, value])?;
        }
    }
    let base = format!("refs/remotes/origin/{}", target.branch);
    authenticated_git(
        &work,
        &[
            "fetch",
            "--quiet",
            "origin",
            &format!("+refs/heads/{}:{base}", target.branch),
        ],
        "fetch the base branch",
        url,
        configure,
    )?;
    let base_git_sha = rev_parse_str(&work, &base)?;
    Ok((workspace, subdir, base_git_sha, (url.to_owned(), push_url)))
}

/// Keep source identity, signing and repository-specific transport settings in the private
/// scratch checkout. Write the config directly so sensitive header values stay out of process
/// arguments.
fn copy_pr_config(repo: &Path, work: &Path, remote: &str) -> Result<(), GitBridgeError> {
    let escaped = |text: &str| {
        text.replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\n', "\\n")
            .replace('\t', "\\t")
            .replace('\u{8}', "\\b")
    };
    let mut config = String::new();
    let mut append = |key: &str, value: &str| {
        let Some((section, name)) = key.split_once('.') else {
            return;
        };
        config.push_str("\n[");
        config.push_str(section);
        let name = if let Some((subsection, name)) = name.rsplit_once('.') {
            config.push_str(" \"");
            config.push_str(&escaped(subsection));
            config.push('"');
            name
        } else {
            name
        };
        config.push_str("]\n\t");
        config.push_str(name);
        config.push_str(" = \"");
        config.push_str(&escaped(value));
        config.push_str("\"\n");
    };

    let resolved = git(repo, &["config", "--null", "--includes", "--list"])?;
    let identity = resolved
        .split('\0')
        .filter_map(|entry| entry.split_once('\n'))
        .filter(|(key, _)| {
            matches!(
                *key,
                "user.name"
                    | "user.email"
                    | "user.signingkey"
                    | "commit.gpgsign"
                    | "core.sshcommand"
            ) || key.starts_with("gpg.")
        })
        .collect::<BTreeMap<_, _>>();
    for (key, value) in identity {
        append(key, value);
    }

    let local = git(
        repo,
        &["config", "--local", "--includes", "--null", "--list"],
    )?;
    let remote_proxy = format!("remote.{remote}.proxy");
    for (key, value) in local.split('\0').filter_map(|entry| entry.split_once('\n')) {
        if key.starts_with("http.") || key.starts_with("credential.") {
            append(key, value);
        } else if key == remote_proxy {
            append("remote.origin.proxy", value);
        }
    }

    fs::OpenOptions::new()
        .append(true)
        .open(work.join(".git/config"))?
        .write_all(config.as_bytes())?;
    Ok(())
}
