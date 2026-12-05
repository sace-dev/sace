//! Read-only host Git log, branch head, and commit-diff inspection for `history_api`.

use crate::rest::{RestBackend, RestError};
use serde_json::{Value, json};
use std::io::Read;
use std::path::{Path as FsPath, PathBuf};
use std::process::{Child, ExitStatus, Stdio};
use std::time::Duration;

/// Git branch heads reported by `git/commits`.
const MAX_GIT_BRANCHES: usize = 60;

/// Output cap of `git log` / `git for-each-ref`.
const MAX_GIT_LIST_BYTES: usize = 4 * 1024 * 1024;

/// Output cap of `git show` (the diff is flagged `truncated` past it).
const MAX_DIFF_BYTES: usize = 512 * 1024;

/// Captured `stderr` of a failing Git command.
const MAX_STDERR_BYTES: usize = 16 * 1024;

/// Wall budget of one Git command; it is killed past it.
const GIT_TIMEOUT: Duration = Duration::from_secs(20);

/// Longest accepted `git_ref`.
pub(super) const MAX_GIT_REF_LEN: usize = 256;

/// `git log` record: sha, parents, author, committer time, subject, decorations.
const GIT_LOG_FORMAT: &str = "--format=%H%x1f%P%x1f%an%x1f%ct%x1f%s%x1f%D";

/// `git show` header: sha, parents, author, committer time, subject, body, then `0x1e`.
const GIT_SHOW_FORMAT: &str = "--format=%H%x1f%P%x1f%an%x1f%ct%x1f%s%x1f%b%x1e";

/// A Git revision safe to pass as an argv element: 1..=256 bytes of `[A-Za-z0-9/._~^@+{}-]`,
/// not starting with `-` (no flag injection), without `..` (no ranges) or control bytes.
pub(crate) fn validate_git_ref(git_ref: &str) -> Result<(), RestError> {
    let reason = if git_ref.is_empty() || git_ref.len() > MAX_GIT_REF_LEN {
        Some("must be 1..=256 bytes")
    } else if git_ref.starts_with('-') {
        Some("must not start with `-`")
    } else if git_ref.contains("..") {
        Some("must not contain `..`")
    } else if git_ref.bytes().any(|b| b.is_ascii_control()) {
        Some("must not contain control characters")
    } else if !git_ref.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'/' | b'.' | b'_' | b'-' | b'~' | b'^' | b'@' | b'+' | b'{' | b'}'
            )
    }) {
        Some("may only contain [A-Za-z0-9/._~^@+{}-]")
    } else {
        None
    };
    match reason {
        None => Ok(()),
        Some(reason) => Err(RestError::bad_request(format!("invalid git_ref: {reason}"))),
    }
}

/// A Git object name: 7..=40 ASCII hex digits.
pub(crate) fn validate_sha(sha: &str) -> Result<(), RestError> {
    if (7..=40).contains(&sha.len()) && sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(RestError::bad_request(
            "sha must be 7..=40 hexadecimal characters",
        ))
    }
}

pub(super) fn short_sha(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

/// The host Git checkout of `repo_id` (`repo_root` holding a `.git`), `None` without one.
pub(super) fn git_checkout<B: RestBackend>(
    backend: &B,
    repo_id: &str,
) -> Result<Option<PathBuf>, RestError> {
    let repo = backend
        .list_repos()
        .into_iter()
        .find(|repo| repo.repo_id == repo_id)
        .ok_or_else(|| RestError::not_found(format!("repo `{repo_id}` is not registered")))?;
    Ok(repo
        .repo_root
        .map(PathBuf::from)
        .filter(|root| root.join(".git").exists()))
}

pub(super) fn no_git_body(repo_id: &str, git_ref: &str) -> Value {
    json!({
        "ok": true,
        "repo_id": repo_id,
        "has_git": false,
        "git_ref": git_ref,
        "total_commits": 0,
        "next_cursor": Value::Null,
        "has_more": false,
        "branches": [],
        "commits": [],
    })
}

/// One page of `git log <git_ref>` plus the branch heads.
pub(super) fn git_log_page(
    dir: &FsPath,
    repo_id: &str,
    git_ref: &str,
    offset: usize,
    limit: usize,
) -> Result<Value, RestError> {
    let count = run_git(
        dir,
        &["rev-list", "--count", "--end-of-options", git_ref, "--"],
        64,
    );
    let total = match count {
        Ok(out) => String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse::<usize>()
            .map_err(|e| RestError::internal(format!("unexpected `git rev-list` output: {e}")))?,
        // An unborn HEAD is an empty repository, not an error.
        Err(GitError::Failed(_)) if git_ref == "HEAD" => 0,
        Err(GitError::Failed(message)) => {
            return Err(RestError::not_found(format!(
                "git ref `{git_ref}` not found: {message}"
            )));
        }
        Err(other) => return Err(git_error(other)),
    };
    let commits = if offset >= total {
        Vec::new()
    } else {
        let skip = format!("--skip={offset}");
        let max_count = format!("--max-count={limit}");
        let out = run_git(
            dir,
            &[
                "log",
                "--no-color",
                "--no-show-signature",
                &skip,
                &max_count,
                GIT_LOG_FORMAT,
                "--end-of-options",
                git_ref,
                "--",
            ],
            MAX_GIT_LIST_BYTES,
        )
        .map_err(git_error)?;
        parse_git_log(&String::from_utf8_lossy(&out.stdout))
    };
    let end = offset.saturating_add(commits.len());
    let has_more = end < total;
    Ok(json!({
        "ok": true,
        "repo_id": repo_id,
        "has_git": true,
        "git_ref": git_ref,
        "total_commits": total,
        "next_cursor": has_more.then(|| end.to_string()),
        "has_more": has_more,
        "branches": git_branches(dir),
        "commits": commits,
    }))
}

/// Parse [`GIT_LOG_FORMAT`] records (one per line).
fn parse_git_log(text: &str) -> Vec<Value> {
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split('\x1f');
            let sha = fields.next()?.trim();
            if sha.is_empty() {
                return None;
            }
            let parents: Vec<&str> = fields.next()?.split_whitespace().collect();
            let author = fields.next()?;
            let seconds = fields.next()?.trim().parse::<u64>().unwrap_or_default();
            let subject = fields.next()?;
            let refs: Vec<&str> = fields
                .next()
                .unwrap_or_default()
                .split(", ")
                .map(str::trim)
                .filter(|r| !r.is_empty())
                .collect();
            Some(json!({
                "sha": sha,
                "short_sha": short_sha(sha),
                "is_merge": parents.len() > 1,
                "parents": parents,
                "author": author,
                "timestamp_ms": seconds.saturating_mul(1000),
                "subject": subject,
                "refs": refs,
            }))
        })
        .collect()
}

/// Local and `origin` branch heads, most recently committed first (symbolic refs skipped).
fn git_branches(dir: &FsPath) -> Vec<Value> {
    let Ok(out) = run_git(
        dir,
        &[
            "for-each-ref",
            "--sort=-committerdate",
            "--format=%(refname:short)%1f%(objectname)%1f%(symref)",
            "refs/heads",
            "refs/remotes/origin",
        ],
        MAX_GIT_LIST_BYTES,
    ) else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\x1f');
            let name = fields.next()?.trim();
            let sha = fields.next()?.trim();
            let symref = fields.next().unwrap_or_default().trim();
            (!name.is_empty() && symref.is_empty()).then(|| json!({ "name": name, "sha": sha }))
        })
        .take(MAX_GIT_BRANCHES)
        .collect()
}

/// `git show` of one commit (first-parent diff for merges), parsed for the Diff Inspector.
pub(super) fn git_commit_diff(dir: &FsPath, sha: &str) -> Result<Value, RestError> {
    let revision = format!("{sha}^{{commit}}");
    let out = run_git(
        dir,
        &[
            "show",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--no-show-signature",
            "--unified=3",
            "--find-renames",
            "--diff-merges=first-parent",
            "--patch",
            GIT_SHOW_FORMAT,
            "--end-of-options",
            &revision,
            "--",
        ],
        MAX_DIFF_BYTES,
    )
    .map_err(|error| match error {
        GitError::Failed(message) => {
            RestError::not_found(format!("git commit `{sha}` not found: {message}"))
        }
        other => git_error(other),
    })?;
    parse_git_show(&String::from_utf8_lossy(&out.stdout), out.truncated)
        .ok_or_else(|| RestError::internal("unexpected `git show` output"))
}

/// Parse [`GIT_SHOW_FORMAT`] header + unified patch.
fn parse_git_show(text: &str, truncated: bool) -> Option<Value> {
    let (header, patch) = text.split_once('\x1e')?;
    let mut fields = header.splitn(6, '\x1f');
    let sha = fields.next()?.trim();
    let parents: Vec<&str> = fields.next()?.split_whitespace().collect();
    let author = fields.next()?;
    let seconds = fields.next()?.trim().parse::<u64>().unwrap_or_default();
    let subject = fields.next()?;
    let body = fields.next().unwrap_or_default().trim();
    let files: Vec<Value> = parse_patch(patch).iter().map(FileDiff::to_json).collect();
    Some(json!({
        "ok": true,
        "source": "git",
        "sha": sha,
        "short_sha": short_sha(sha),
        "is_merge": parents.len() > 1,
        "parents": parents,
        "author": author,
        "timestamp_ms": seconds.saturating_mul(1000),
        "subject": subject,
        "body": body,
        "truncated": truncated,
        "files": files,
    }))
}

/// One file of a parsed unified patch.
#[derive(Debug)]
pub(super) struct FileDiff {
    path: String,
    old_path: Option<String>,
    status: &'static str,
    additions: usize,
    deletions: usize,
    binary: bool,
    lines: Vec<Value>,
}

impl FileDiff {
    /// From the `a/<old> b/<new>` tail of a `diff --git` line.
    fn from_git_header(rest: &str) -> Self {
        let (old, new) = split_git_header(rest.trim_end());
        Self {
            old_path: (old != new).then_some(old),
            path: new,
            status: "modified",
            additions: 0,
            deletions: 0,
            binary: false,
            lines: Vec::new(),
        }
    }

    fn push_line(&mut self, kind: &str, text: &str) {
        self.lines
            .push(json!({ "kind": kind, "text": text, "highlights": [] }));
    }

    fn push_hunk_line(&mut self, line: &str) {
        if let Some(text) = line.strip_prefix('+') {
            self.additions += 1;
            self.push_line("add", text);
        } else if let Some(text) = line.strip_prefix('-') {
            self.deletions += 1;
            self.push_line("del", text);
        } else if !line.starts_with('\\') {
            self.push_line("ctx", line.strip_prefix(' ').unwrap_or(line));
        }
    }

    fn apply_extended_header(&mut self, line: &str) {
        if let Some(path) = line.strip_prefix("rename from ") {
            self.old_path = Some(unquote(path));
            self.status = "renamed";
        } else if let Some(path) = line.strip_prefix("rename to ") {
            self.path = unquote(path);
        } else if let Some(path) = line.strip_prefix("copy from ") {
            self.old_path = Some(unquote(path));
            self.status = "added";
        } else if let Some(path) = line.strip_prefix("copy to ") {
            self.path = unquote(path);
        } else if line.starts_with("new file mode") {
            self.status = "added";
        } else if line.starts_with("deleted file mode") {
            self.status = "deleted";
        } else if line.starts_with("Binary files ") || line.starts_with("GIT binary patch") {
            self.binary = true;
        } else if let Some(path) = line.strip_prefix("+++ ") {
            let path = unquote(path);
            if path != "/dev/null" {
                self.path = strip_side(&path, "b/");
            }
        }
    }

    pub(super) fn to_json(&self) -> Value {
        let old_path = if self.status == "renamed" || self.status == "added" {
            self.old_path.clone()
        } else {
            None
        };
        json!({
            "path": self.path,
            "old_path": old_path,
            "status": self.status,
            "additions": self.additions,
            "deletions": self.deletions,
            "binary": self.binary,
            "diff_lines": self.lines,
        })
    }
}

/// Split a unified patch into files: hunk headers become `gap` rows, `+` / `-` / ` ` lines
/// `add` / `del` / `ctx` rows.
pub(super) fn parse_patch(patch: &str) -> Vec<FileDiff> {
    let mut files: Vec<FileDiff> = Vec::new();
    let mut in_hunk = false;
    for line in patch.lines() {
        if let Some(header) = line.strip_prefix("diff --git ") {
            files.push(FileDiff::from_git_header(header));
            in_hunk = false;
        } else if let Some(file) = files.last_mut() {
            if line.starts_with("@@") {
                in_hunk = true;
                file.push_line("gap", line);
            } else if in_hunk {
                file.push_hunk_line(line);
            } else {
                file.apply_extended_header(line);
            }
        }
    }
    files
}

/// `(old, new)` paths of `a/<old> b/<new>` (either side possibly C-quoted).
fn split_git_header(rest: &str) -> (String, String) {
    for separator in [" \"b/", " b/"] {
        if let Some(at) = rest.rfind(separator) {
            let old = unquote(rest.get(..at).unwrap_or_default());
            let new = unquote(rest.get(at + 1..).unwrap_or_default());
            return (strip_side(&old, "a/"), strip_side(&new, "b/"));
        }
    }
    let path = strip_side(&unquote(rest), "a/");
    (path.clone(), path)
}

fn strip_side(path: &str, side: &str) -> String {
    path.strip_prefix(side).unwrap_or(path).to_owned()
}

/// Undo Git's C-style path quoting (`"a/sp\"ace"`); unquoted paths pass through.
pub(super) fn unquote(text: &str) -> String {
    let text = text.trim_end_matches('\t');
    let Some(inner) = text.strip_prefix('"').and_then(|t| t.strip_suffix('"')) else {
        return text.to_owned();
    };
    let mut out = String::with_capacity(inner.len());
    let mut escaped = false;
    for c in inner.chars() {
        if escaped {
            out.push(match c {
                'n' => '\n',
                't' => '\t',
                other => other,
            });
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else {
            out.push(c);
        }
    }
    out
}

/// Captured output of [`run_git`].
#[derive(Debug)]
pub(super) struct GitOutput {
    pub(super) stdout: Vec<u8>,
    /// `stdout` hit the byte cap (Git was cut off).
    pub(super) truncated: bool,
}

#[derive(Debug)]
pub(super) enum GitError {
    /// Git could not be started or waited for.
    Spawn(String),
    /// Git exited non-zero (carries its trimmed `stderr`).
    Failed(String),
    TimedOut,
}

fn git_error(error: GitError) -> RestError {
    match error {
        GitError::Spawn(message) => RestError::unavailable(message),
        GitError::Failed(message) => RestError::internal(format!("git failed: {message}")),
        GitError::TimedOut => RestError::unavailable("git timed out"),
    }
}

/// Run `git -C dir args...` read-only: no shell, no prompts, no optional locks, no inherited
/// `GIT_DIR` / `GIT_WORK_TREE`, [`GIT_TIMEOUT`], `stdout` capped at `cap` bytes (reading stops
/// there and Git is cut off by the closed pipe).
pub(super) fn run_git(dir: &FsPath, args: &[&str], cap: usize) -> Result<GitOutput, GitError> {
    let mut child = sace_host::command("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "core.quotepath=off", "-c", "color.ui=never"])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| GitError::Spawn(format!("cannot run git: {e}")))?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let stdout_reader = std::thread::spawn(move || read_capped(stdout, cap));
    let stderr_reader = std::thread::spawn(move || read_capped(stderr, MAX_STDERR_BYTES));
    let status = wait_with_timeout(&mut child);
    let (stdout, truncated) = stdout_reader.join().unwrap_or_default();
    let (stderr, _) = stderr_reader.join().unwrap_or_default();
    let status = status?;
    if truncated || status.success() {
        Ok(GitOutput { stdout, truncated })
    } else {
        Err(GitError::Failed(
            String::from_utf8_lossy(&stderr).trim().to_owned(),
        ))
    }
}

/// Read at most `cap` bytes (`true` when more were available).
fn read_capped<R: Read>(reader: Option<R>, cap: usize) -> (Vec<u8>, bool) {
    let mut buf = Vec::new();
    if let Some(reader) = reader {
        let limit = u64::try_from(cap).unwrap_or(u64::MAX).saturating_add(1);
        // A read error keeps the partial output; the exit status reports the failure.
        let _ = reader.take(limit).read_to_end(&mut buf);
    }
    let truncated = buf.len() > cap;
    buf.truncate(cap);
    (buf, truncated)
}

/// Poll `child` until it exits or [`GIT_TIMEOUT`] elapses (then kill it). No clock reads.
fn wait_with_timeout(child: &mut Child) -> Result<ExitStatus, GitError> {
    const TICK: Duration = Duration::from_millis(10);
    let ticks = GIT_TIMEOUT.as_millis() / TICK.as_millis();
    for _ in 0..ticks {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => std::thread::sleep(TICK),
            Err(e) => return Err(GitError::Spawn(format!("cannot wait for git: {e}"))),
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    Err(GitError::TimedOut)
}
