use crate::forge::{
    CliForge, CommandRunner, ForgeError, ForgeKind, ForgePort, ForgeRepo, OpenPrRequest,
    parse_forge_remote,
};
use crate::plumbing::{SliceIndex, phase, phase_start};
use crate::pr_template::{
    PrBodyOptions, StackEntry, StackNav, discover_git_pr_template, render_pr_body,
    render_slice_title, render_stack_nav, upsert_stack_nav,
};
use crate::{
    GitBridgeError, SyncOptions, ensure_plan_valid, export_receipts, git, git_ok, rev_parse_commit,
    rev_parse_str, sync_from_git_with_options, sync_git_sources,
};
use sace_engine::merge::{MergeEngine, MergeOutcome};
use sace_engine::slice::{
    PrSelection, SlicePlan, changed_symbols, plan_single_pr_with_hints, plan_slices_with_hints,
    pr_commit_edits, pr_commits, select_pr_snapshot,
};
use sace_engine::{LanguageAdapter, ObjectStore, ValidationHints};
use sace_model::{Snapshot, SymbolId};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;
use std::process::Command;

/// Options for an isolated Git export against the freshly fetched base branch.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "PR requests expose independent flags in the MCP and REST wire format"
)]
#[serde(default, deny_unknown_fields)]
pub struct ExportPrRequest {
    #[serde(rename = "ref")]
    pub target_ref: Option<String>,
    pub commits: Option<Vec<String>>,
    pub agent: Option<String>,
    /// Ownership supplied by an authenticated host, independent of the selection filter.
    #[serde(skip)]
    pub authenticated_exporter: Option<String>,
    pub stack: bool,
    pub groups: Option<Vec<Vec<String>>>,
    pub branch_prefix: Option<String>,
    pub title: Option<String>,
    pub draft: bool,
    pub dry_run: bool,
    pub push: bool,
    pub open_pr: bool,
}

/// Where a PR export fetches its base and pushes: the repo's `[bridges.git]` (built-in
/// `origin` / `main` / `origin-main` for fields it leaves out).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitTarget {
    pub remote: String,
    pub branch: String,
    pub tracking_ref: String,
    /// `[bridges.git] forge`: the forge hosting `remote`; `None` detects it from the remote URL.
    pub forge: Option<ForgeKind>,
    /// `[bridges.git] forge_host` (`host[:port]`): the forge's web host when it differs from the
    /// remote's host (for example an SSH-only host name).
    pub forge_host: Option<String>,
}

impl Default for GitTarget {
    fn default() -> Self {
        Self {
            remote: "origin".into(),
            branch: "main".into(),
            tracking_ref: "origin-main".into(),
            forge: None,
            forge_host: None,
        }
    }
}

impl GitTarget {
    /// Refuse a name that is not a plain remote / branch / ref before it reaches a refspec or ref
    /// lookup: `[bridges.git]` comes from the agent-editable `sace.toml`.
    fn check(&self, repo: &Path) -> Result<(), GitBridgeError> {
        let plain = is_plain_git_name;
        if crate::GitRemote::new(&self.remote).is_err() {
            return Err(GitBridgeError::Invalid(format!(
                "invalid remote `{}`",
                self.remote
            )));
        }
        if crate::GitRefName::new(&self.branch).is_err()
            || !git_ok(
                repo,
                &["check-ref-format", &format!("refs/heads/{}", self.branch)],
            )
        {
            return Err(GitBridgeError::Invalid(format!(
                "invalid branch `{}`",
                self.branch
            )));
        }
        if !plain(&self.tracking_ref) || self.tracking_ref == "main" {
            return Err(GitBridgeError::Invalid(format!(
                "invalid tracking_ref `{}`",
                self.tracking_ref
            )));
        }
        if let Some(host) = &self.forge_host {
            crate::forge::parse_forge_host(host).map_err(GitBridgeError::Invalid)?;
        }
        Ok(())
    }
}

/// The commits and compare targets prepared by an export.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExportPrReport {
    pub base_git_sha: String,
    pub base_commit_id: String,
    pub target_commit_id: String,
    pub dry_run: bool,
    pub pushed: bool,
    pub receipts_recorded: usize,
    pub slices: Vec<ExportedPr>,
}

/// A Git commit with the files and symbols introduced in this layer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExportedPr {
    pub branch: String,
    pub base_branch: String,
    pub git_sha: String,
    pub symbols: Vec<SymbolId>,
    pub files_written: Vec<String>,
    pub files_deleted: Vec<String>,
    pub compare_url: Option<String>,
    pub pr_url: Option<String>,
    pub instructions: Option<String>,
}

type PrWorkspace = sace_host::ScratchDir;

/// Run a non-interactive Git command with a deadline and a credential-safe diagnostic.
fn remote_git(dir: &Path, args: &[&str], operation: &str) -> Result<String, GitBridgeError> {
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
    let timeout =
        sace_host::timeout_from_env("SACE_GIT_TIMEOUT_MS", std::time::Duration::from_mins(1));
    run_bridge_command_within(command, operation, timeout)
}

/// [`run_bridge_command`] with an explicit deadline. The child leads its own process group
/// ([`sace_host::spawn_in_group`]) and a timeout kills the WHOLE tree
/// ([`sace_host::wait_bounded`] -> `kill_tree`), so a `git` that started `ssh`, a credential
/// helper or `gh` never leaves those grandchildren running (#236).
fn run_bridge_command_within(
    mut command: Command,
    operation: &str,
    timeout: std::time::Duration,
) -> Result<String, GitBridgeError> {
    use std::io::{Read, Seek, SeekFrom};

    const ERROR_BYTES: u64 = 8192;

    let capture = sace_host::ScratchDir::new("git-output")?;
    let stdout = capture.path().join("stdout");
    let stderr = capture.path().join("stderr");
    command
        .stdout(fs::File::create_new(&stdout)?)
        .stderr(fs::File::create_new(&stderr)?);

    let mut child = sace_host::spawn_in_group(&mut command)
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

fn refresh_pr_base(
    store: &mut dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    (work_root, index, subdir): (&Path, &SliceIndex, &str),
    git_sha: &str,
    target: &GitTarget,
) -> Result<(String, bool), GitBridgeError> {
    let tracking = target.tracking_ref.as_str();
    let (from_sha, parent) = match store.get_git_ref_cursor(tracking)? {
        Some(cursor) => cursor,
        None => (
            git_sha.to_owned(),
            store.resolve_git_sha(git_sha)?.ok_or_else(|| {
                GitBridgeError::Invalid(format!(
                    "no Git base recorded for tracking ref `{tracking}`; run pull_from_git \
                     for {}/{} before exporting",
                    target.remote, target.branch
                ))
            })?,
        ),
    };
    if !git_ok(
        work_root,
        &["merge-base", "--is-ancestor", &from_sha, git_sha],
    ) {
        return Err(GitBridgeError::Invalid(format!(
            "{}/{} at {git_sha} no longer descends from the recorded Git base {from_sha} \
             for `{tracking}`. Verify the upstream rewrite, then run pull_from_git with \
             remote=`{}`, remote_branch=`{}`, tracking_ref=`{tracking}`, and from=`{from_sha}`. \
             Restore the old Git commit locally first if it is missing.",
            target.remote, target.branch, target.remote, target.branch
        )));
    }
    let exact_parent = match store.get_ref(tracking) {
        Ok(current) => current == parent,
        Err(sace_engine::StoreError::RefNotFound(_)) => {
            store.cas_ref(tracking, None, parent.clone())?;
            true
        }
        Err(error) => return Err(error.into()),
    };
    let parent_provenance = exact_parent
        && store.git_checkout_provenance(&parent)?.as_ref()
            == Some(&(from_sha.to_ascii_lowercase(), subdir.replace('\\', "/")));
    let sync = sync_git_sources(
        store,
        adapter,
        (work_root, Some(index)),
        &from_sha,
        Some(git_sha),
        tracking,
        None,
        SyncOptions::default(),
    )?;
    let base = match sync.commit {
        Some(commit) => commit.commit_id,
        None => store.get_ref(tracking)?,
    };
    if exact_parent {
        store.record_git_sha(git_sha, &base)?;
        if parent_provenance {
            store.record_git_checkout_provenance(&base, git_sha, &subdir.replace('\\', "/"))?;
        }
    }
    store.record_git_ref_cursor(tracking, git_sha, &base)?;
    Ok((base, parent_provenance))
}

fn pr_target(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    base_commit: &str,
    target_commit: &str,
    base: &Snapshot,
) -> Result<Snapshot, GitBridgeError> {
    if store.ancestors(base_commit)?.contains(target_commit) {
        return Ok(base.clone());
    }
    if store.ancestors(target_commit)?.contains(base_commit) {
        return Ok(store.get_snapshot(&store.get_commit(target_commit)?.snapshot_id)?);
    }
    match MergeEngine::merge_commits(
        store,
        adapter,
        &[base_commit.to_owned(), target_commit.to_owned()],
    )? {
        MergeOutcome::Merged(snapshot) => Ok(snapshot),
        MergeOutcome::Conflicts(conflicts) => Err(GitBridgeError::Invalid(format!(
            "cannot combine PR target with the current base branch: {conflicts:?}"
        ))),
    }
}

fn stack_plan(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    commits: (&str, &str),
    base: &Snapshot,
    target: &Snapshot,
    groups: Option<&[Vec<String>]>,
    hints: &ValidationHints,
) -> Result<SlicePlan, GitBridgeError> {
    let Some(groups) = groups else {
        if changed_symbols(base, target).is_empty() {
            return Ok(plan_single_pr_with_hints(adapter, base, target, hints));
        }
        return Ok(plan_slices_with_hints(adapter, base, target, None, hints)?);
    };
    let ahead = pr_commits(store, commits.0, commits.1)?;
    let edits = changed_symbols(base, target);
    let mut expanded = Vec::new();
    for group in groups {
        let mut names = Vec::new();
        for item in group {
            if ahead.contains(item) {
                let (symbols, _) = pr_commit_edits(store, item)?;
                names.extend(symbols.intersection(&edits).cloned());
            } else {
                names.push(item.clone());
            }
        }
        if !names.is_empty() {
            expanded.push(names);
        }
    }
    if edits.is_empty() && expanded.is_empty() {
        return Ok(plan_single_pr_with_hints(adapter, base, target, hints));
    }
    Ok(plan_slices_with_hints(
        adapter,
        base,
        target,
        Some(&expanded),
        hints,
    )?)
}

fn push_pr_stack(
    dir: &Path,
    slices: &[ExportedPr],
    base: &str,
    marker: &str,
    configure: &impl Fn(&str, &mut Command) -> Result<(), GitBridgeError>,
) -> Result<(), GitBridgeError> {
    let push_url = git(dir, &["remote", "get-url", "--push", "origin"])?;
    let push_url = push_url.trim_end();
    let mut args = vec!["push".to_owned(), "--atomic".to_owned()];
    let mut refspecs = Vec::new();
    for slice in slices {
        let branch = format!("refs/heads/{}", slice.branch);
        let advertised = authenticated_git(
            dir,
            &["ls-remote", "--refs", "--", push_url, &branch],
            "read PR branch",
            push_url,
            configure,
        )?;
        let existing = advertised.split_whitespace().next().unwrap_or_default();
        if !existing.is_empty() {
            let tracking = format!("refs/remotes/origin/{}", slice.branch);
            let refspec = format!("+{branch}:{tracking}");
            authenticated_git(
                dir,
                &["fetch", "--quiet", "--no-tags", "--", push_url, &refspec],
                "fetch PR branch",
                push_url,
                configure,
            )?;
            if rev_parse_str(dir, &tracking)? != existing {
                return Err(GitBridgeError::Invalid(format!(
                    "remote branch `{}` changed while checking its ownership",
                    slice.branch
                )));
            }
            check_pr_ownership(dir, base, existing, marker, &slice.branch)?;
        }
        args.push(format!("--force-with-lease={branch}:{existing}"));
        refspecs.push(format!("{branch}:{branch}"));
    }
    args.push("origin".into());
    args.extend(refspecs);
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    authenticated_git(dir, &args, "push PR branches", push_url, configure).map(|_| ())
}

fn retain_pr_stack(
    repo: &Path,
    work: &Path,
    slices: &[ExportedPr],
    base: &str,
    marker: &str,
) -> Result<(), GitBridgeError> {
    let worktrees = git(repo, &["worktree", "list", "--porcelain", "-z"])?;
    let work_path = work.to_string_lossy();
    let mut fetch = vec![
        "fetch",
        "--no-write-fetch-head",
        "--no-tags",
        "--",
        &work_path,
    ];
    fetch.extend(slices.iter().map(|slice| slice.git_sha.as_str()));
    remote_git(repo, &fetch, "copy local PR objects")?;

    let mut updates = vec!["start".to_owned()];
    for slice in slices {
        let branch = format!("refs/heads/{}", slice.branch);
        if worktrees
            .split('\0')
            .any(|field| field.strip_prefix("branch ") == Some(&branch))
        {
            return Err(GitBridgeError::Invalid(format!(
                "local branch `{}` is checked out",
                slice.branch
            )));
        }
        if git_ok(repo, &["symbolic-ref", "--quiet", &branch]) {
            return Err(GitBridgeError::Invalid(format!(
                "local branch `{}` is symbolic",
                slice.branch
            )));
        }
        updates.push("option no-deref".into());
        if let Ok(existing) = rev_parse_str(repo, &branch) {
            check_pr_ownership(repo, base, &existing, marker, &slice.branch)?;
            updates.push(format!("update {branch} {} {existing}", slice.git_sha));
        } else {
            updates.push(format!("create {branch} {}", slice.git_sha));
        }
    }

    updates.extend(["prepare".into(), "commit".into(), String::new()]);
    let input = work.join(".git/sace-export-refs");
    fs::write(&input, updates.join("\n"))?;
    let output = git_command(repo)
        .args(["update-ref", "--stdin"])
        .stdin(fs::File::open(input)?)
        .output()?;
    if !output.status.success() {
        return Err(GitBridgeError::Git(format!(
            "retain local PR branches: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(())
}

/// Clone `repo` into a scratch workspace and fetch the configured base without a checkout.
/// Only a remote `repo` already configures is used, never a URL
/// or path written into `[bridges.git]`.
fn prepare_pr_checkout(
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
    use std::io::Write as _;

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
        .collect::<std::collections::BTreeMap<_, _>>();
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

/// Fetch and sync `git_target`'s base branch, validate the selected work, and materialize an
/// isolated PR export. Without push, branches are transferred to the
/// source Git repository without a checkout. A dry run refreshes the SACE tracking ref but leaves
/// Git refs and receipts untouched.
pub fn export_pr(
    store: &mut dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    repo: &Path,
    request: &ExportPrRequest,
    git_target: &GitTarget,
) -> Result<ExportPrReport, GitBridgeError> {
    export_pr_with_metadata(store, adapter, repo, request, git_target, |_, _| {
        Ok(((), None))
    })
    .map(|(report, ())| report)
}

type PrReceipt = (
    SymbolId,
    sace_model::VersionHash,
    sace_engine::ExportProvenance,
);

fn write_pr_stack(
    adapter: &dyn LanguageAdapter,
    index: &mut SliceIndex,
    base: &Snapshot,
    plan: &SlicePlan,
    (prefix, title, marker): (&str, &str, &str),
    (stack, base_branch): (bool, &str),
) -> Result<(Vec<ExportedPr>, Vec<PrReceipt>), GitBridgeError> {
    let mut slices = Vec::new();
    let mut receipts = Vec::new();
    let mut previous_snapshot = base;
    let mut base_branch = base_branch.to_owned();
    for slice in &plan.slices {
        let branch = if stack {
            stacked_pr_branch(prefix, slice)
        } else {
            prefix.into()
        };
        let report = index.stage(adapter, previous_snapshot, slice, true)?;
        previous_snapshot = &slice.snapshot;
        if index.is_empty() {
            continue;
        }
        let files_written = report.files_written;
        let files_deleted = report.files_deleted;
        let message = format!("{title}\n\n{marker}");
        let git_sha = index.commit(&branch, &message)?;
        receipts.extend(export_receipts(&slice.snapshot, &files_written));
        slices.push(ExportedPr {
            branch: branch.clone(),
            base_branch,
            git_sha,
            symbols: slice.symbols.iter().cloned().collect(),
            files_written,
            files_deleted,
            compare_url: None,
            pr_url: None,
            instructions: None,
        });
        base_branch = branch;
    }
    Ok((slices, receipts))
}

/// The fetched Git base and effective SACE snapshot selected for a PR export.
#[derive(Debug)]
pub struct PrExportRange<'a> {
    pub base_commit: &'a str,
    pub head_commit: &'a str,
    pub base: &'a Snapshot,
    pub head: &'a Snapshot,
}

/// Export a PR and prepare metadata from the exact selected snapshots before publishing.
pub fn export_pr_with_metadata<T>(
    store: &mut dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    repo: &Path,
    request: &ExportPrRequest,
    git_target: &GitTarget,
    prepare_metadata: impl FnOnce(
        &dyn ObjectStore,
        PrExportRange<'_>,
    ) -> Result<(T, Option<String>), GitBridgeError>,
) -> Result<(ExportPrReport, T), GitBridgeError> {
    export_pr_with_owner(
        store,
        adapter,
        repo,
        request,
        git_target,
        None,
        prepare_metadata,
    )
}

/// Export a PR with the authenticated caller's ownership recorded in the export marker.
pub fn export_pr_with_owner<T>(
    mut store: &mut dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    repo: &Path,
    request: &ExportPrRequest,
    git_target: &GitTarget,
    exporter: Option<&str>,
    prepare_metadata: impl FnOnce(
        &dyn ObjectStore,
        PrExportRange<'_>,
    ) -> Result<(T, Option<String>), GitBridgeError>,
) -> Result<(ExportPrReport, T), GitBridgeError> {
    export_pr_with_host(
        &mut store,
        adapter,
        repo,
        request,
        git_target,
        exporter,
        prepare_metadata,
    )
}

fn append_export_section(body: &str, section: &str) -> String {
    const START: &str = "<!-- sace-export-metadata:start -->";
    const END: &str = "<!-- sace-export-metadata:end -->";
    let block = format!("{START}\n{section}\n{END}");
    if let Some((prefix, rest)) = body.split_once(START)
        && let Some((_, suffix)) = rest.split_once(END)
    {
        return format!("{prefix}{block}{suffix}");
    }
    if body.trim().is_empty() {
        block
    } else {
        format!("{}\n\n{block}", body.trim_end())
    }
}

fn transport_git(dir: &Path) -> Command {
    let mut command = git_command(dir);
    if std::env::var_os("GIT_SSH_COMMAND").is_none()
        && !git_ok(dir, &["config", "--get", "core.sshCommand"])
    {
        command.env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes");
    }
    command
}

/// Fetch a configured branch into SACE's private namespace and return its commit.
pub fn fetch_branch(
    repo: &Path,
    remote: &str,
    branch: &str,
    configure_auth: impl FnOnce(&str, &mut Command) -> Result<(), GitBridgeError>,
) -> Result<String, GitBridgeError> {
    // #234: only validated names reach `git remote get-url` / `git fetch`.
    let remote = crate::GitRemote::new(remote)?;
    let branch = crate::GitRefName::new(branch)?;
    let (remote, branch) = (remote.as_str(), branch.as_str());
    let source_ref = format!("refs/heads/{branch}");
    let target_ref = format!("refs/sace/remotes/{remote}/{branch}");
    if !git_ok(repo, &["check-ref-format", &source_ref])
        || !git_ok(repo, &["check-ref-format", &target_ref])
    {
        return Err(GitBridgeError::Invalid(
            "invalid Git remote or branch name".into(),
        ));
    }

    let url = git(repo, &["remote", "get-url", "--", remote])?;
    let mut command = transport_git(repo);
    configure_auth(url.trim_end(), &mut command)?;
    let refspec = format!("+{source_ref}:{target_ref}");
    command.args([
        "fetch",
        "--quiet",
        "--no-tags",
        "--no-write-fetch-head",
        "--refmap=",
        "--",
        remote,
        &refspec,
    ]);
    run_bridge_command(command, "fetch the configured Git branch")?;
    rev_parse_str(repo, &target_ref)
}

/// Gitlinks are commit pointers. The bridge must never read or overwrite their checkout paths.
/// Entries are parsed as bytes: a gitlink whose path is not UTF-8 cannot contain any (UTF-8)
/// SACE path, so it is skipped rather than decoded lossily into a path that might.
pub(crate) fn gitlinks(
    repo: &Path,
    tree: Option<&str>,
) -> Result<std::collections::BTreeSet<String>, GitBridgeError> {
    let entries = match tree {
        Some(tree) => crate::git_bytes(repo, &["ls-tree", "-r", "-z", tree, "--", "."])?,
        None => crate::git_bytes(repo, &["ls-files", "--stage", "-z", "--", "."])?,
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

/// Host operations needed to keep network transport outside the graph writer.
pub trait PrExportHost {
    /// Access the object store for one synchronous phase.
    fn with_store<R>(&mut self, operation: impl FnOnce(&mut dyn ObjectStore) -> R) -> R;

    /// Supply credentials for a single remote command.
    fn configure_git(&self, _url: &str, _command: &mut Command) -> Result<(), GitBridgeError> {
        Ok(())
    }
}

impl PrExportHost for &mut (dyn ObjectStore + '_) {
    fn with_store<R>(&mut self, operation: impl FnOnce(&mut dyn ObjectStore) -> R) -> R {
        operation(*self)
    }
}

fn authenticated_git(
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

/// Export through a host that can release the graph writer while Git and GitHub run.
pub fn export_pr_with_host<T>(
    host: &mut impl PrExportHost,
    adapter: &dyn LanguageAdapter,
    repo: &Path,
    request: &ExportPrRequest,
    git_target: &GitTarget,
    exporter: Option<&str>,
    prepare_metadata: impl FnOnce(
        &dyn ObjectStore,
        PrExportRange<'_>,
    ) -> Result<(T, Option<String>), GitBridgeError>,
) -> Result<(ExportPrReport, T), GitBridgeError> {
    git_target.check(repo)?;
    let target_ref = request.target_ref.as_deref().unwrap_or("main");
    if git_target.tracking_ref == target_ref {
        return Err(GitBridgeError::Invalid(format!(
            "tracking_ref `{target_ref}` is the ref being exported"
        )));
    }
    let mode = if request.stack { "stack" } else { "pr" };
    let target_commit_id = host.with_store(|store| store.get_ref(target_ref))?;
    let exporter = exporter.or(request.agent.as_deref()).unwrap_or("local");
    let workspace_path = sace_host::canonical_plain(repo)?;
    let mut owner_bytes = workspace_path.as_os_str().as_encoded_bytes().to_vec();
    owner_bytes.push(0);
    owner_bytes.extend_from_slice(exporter.as_bytes());
    let owner_hash = sace_model::sha256_hex(&owner_bytes);
    let owner = &owner_hash[..20];
    let selection = match (&request.commits, &request.agent) {
        (Some(commits), _) if request.stack => {
            let commits: std::collections::BTreeSet<_> = commits.iter().collect();
            format!("commits:{commits:?}")
        }
        (Some(commits), _) => format!("commits:{commits:?}"),
        (_, Some(agent)) => format!("agent:{agent:?}"),
        (None, None) if request.stack => format!("ref:{target_ref}"),
        (None, None) => format!("head:{target_commit_id}"),
    };
    // Stack grouping controls the order of PRs, independent of their branch namespace.
    let identity = export_identity(git_target);
    let selection_key = if request.stack {
        format!("{selection}:{identity}")
    } else {
        format!("{selection}:{identity}:{:?}", request.groups)
    };
    let selection_hash = sace_model::sha256_hex(selection_key.as_bytes());
    let default_prefix = format!("sace/{mode}/{target_ref}-{owner}-{}", &selection_hash[..20]);
    let prefix = request.branch_prefix.as_deref().unwrap_or(&default_prefix);
    if prefix == "main"
        || prefix == git_target.branch
        || prefix.starts_with('-')
        || !prefix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._/-".contains(&b))
        || !git_ok(repo, &["check-ref-format", &format!("refs/heads/{prefix}")])
    {
        return Err(GitBridgeError::Invalid(format!(
            "invalid PR branch prefix `{prefix}`"
        )));
    }
    if request.groups.is_some() && !request.stack {
        return Err(GitBridgeError::Invalid("groups require stack".into()));
    }
    if request.open_pr && !request.push && !request.dry_run {
        return Err(GitBridgeError::Invalid("open_pr requires push".into()));
    }
    let selection = match (&request.commits, &request.agent) {
        (Some(ids), None) => Some(PrSelection::Commits(ids)),
        (None, Some(agent)) => Some(PrSelection::Agent(agent)),
        (None, None) => None,
        (Some(_), Some(_)) => {
            return Err(GitBridgeError::Invalid(
                "commits and agent are mutually exclusive".into(),
            ));
        }
    };
    let start = phase_start();
    let (workspace, subdir, base_git_sha, (fetch_url, push_url)) =
        prepare_pr_checkout(repo, git_target, &|url, command| {
            host.configure_git(url, command)
        })?;
    let work = workspace.path().join("repo");
    let mut index = SliceIndex::new(&work, &subdir, &base_git_sha)?;
    let work_root = work.join(&subdir);
    // Give Git a real cwd for its registration-relative diff. No files are checked out.
    fs::create_dir_all(&work_root)?;
    phase("git_prepare", start);
    let (base_commit_id, base, target, plan) = host.with_store(|store| {
        let start = phase_start();
        let (base_commit_id, exact_git_base) = refresh_pr_base(
            store,
            adapter,
            (&work_root, &index, &subdir),
            &base_git_sha,
            git_target,
        )?;
        let base = store.get_snapshot(&store.get_commit(&base_commit_id)?.snapshot_id)?;
        let target = pr_target(store, adapter, &base_commit_id, &target_commit_id, &base)?;
        let target = match selection {
            Some(selection) => select_pr_snapshot(
                store,
                &base_commit_id,
                &target_commit_id,
                &base,
                &target,
                selection,
            )?,
            None => target,
        };
        phase("load", start);
        let start = phase_start();
        let hints = ValidationHints {
            base_matches_checkout: exact_git_base
                && super::checkout_matches_commit(
                    repo,
                    store,
                    &base_commit_id,
                    Some(&base_git_sha),
                ),
            ..ValidationHints::default()
        };
        let plan = if request.stack {
            stack_plan(
                store,
                adapter,
                (&base_commit_id, &target_commit_id),
                &base,
                &target,
                request.groups.as_deref(),
                &hints,
            )?
        } else {
            plan_single_pr_with_hints(adapter, &base, &target, &hints)
        };
        ensure_plan_valid(&plan)?;
        phase("plan", start);
        Ok::<_, GitBridgeError>((base_commit_id, base, target, plan))
    })?;
    let title = request.title.as_deref().unwrap_or(target_ref);
    let marker = format!("SACE-Export: {owner} {target_ref} {prefix}");
    let start = phase_start();
    let (mut slices, receipts) = write_pr_stack(
        adapter,
        &mut index,
        &base,
        &plan,
        (prefix, title, &marker),
        (request.stack, &git_target.branch),
    )?;
    phase("git", start);
    let (metadata, body_section) = host.with_store(|store| {
        prepare_metadata(
            store,
            PrExportRange {
                base_commit: &base_commit_id,
                head_commit: &target_commit_id,
                base: &base,
                head: &target,
            },
        )
    })?;
    let mut receipts_recorded = 0;
    let mut pushed = false;
    if !request.dry_run && !slices.is_empty() {
        if request.push {
            push_pr_stack(&work, &slices, &base_git_sha, &marker, &|url, command| {
                host.configure_git(url, command)
            })?;
            pushed = true;
        } else {
            retain_pr_stack(repo, &work, &slices, &base_git_sha, &marker)?;
        }
        host.with_store(|store| store.record_export_provenance(&receipts))?;
        receipts_recorded = receipts.len();
    }
    let forge_repo = |url: &str| {
        parse_forge_remote(
            url.trim(),
            git_target.forge,
            git_target.forge_host.as_deref(),
        )
        .ok()
    };
    let upstream_repo = forge_repo(&fetch_url);
    let fork_repo = forge_repo(&push_url).filter(|push| {
        upstream_repo
            .as_ref()
            .is_some_and(|upstream| !same_repository(upstream, push))
    });
    let configure = |url: &str, command: &mut Command| host.configure_git(url, command);
    let upstream_port = upstream_repo.as_ref().map(|repo| {
        let runner = BridgeRunner {
            dir: &work,
            url: fetch_url.trim_end(),
            configure: &configure,
        };
        CliForge::new(repo.clone(), Box::new(runner))
    });
    let fork_port = fork_repo.as_ref().map(|repo| {
        let runner = BridgeRunner {
            dir: &work,
            url: push_url.trim_end(),
            configure: &configure,
        };
        CliForge::new(repo.clone(), Box::new(runner))
    });
    let route = ForgeRoute {
        upstream: route_entry(upstream_repo.as_ref(), upstream_port.as_ref()),
        fork: route_entry(fork_repo.as_ref(), fork_port.as_ref()),
    };
    let open = pushed && request.open_pr;
    let template = if open {
        discover_git_pr_template(&index)
    } else {
        None
    };
    let text = PrText {
        title,
        draft: request.draft,
        template: template.as_deref(),
        metadata: body_section.as_deref(),
        stack: request.stack,
    };
    publish_prs(&mut slices, route, &git_target.branch, &text, open);
    for slice in &mut slices {
        if slice.pr_url.is_none() && slice.instructions.is_none() {
            slice.instructions = Some(if request.dry_run {
                "Dry run. Rerun without dry_run to retain or push the listed branches.".into()
            } else if pushed {
                format!(
                    "Open a PR from {} into {} on {}.",
                    slice.branch, slice.base_branch, git_target.remote
                )
            } else {
                format!(
                    "git push {} {}; then open a PR into {}.",
                    git_target.remote, slice.branch, slice.base_branch
                )
            });
        }
    }
    Ok((
        ExportPrReport {
            base_git_sha,
            base_commit_id,
            target_commit_id,
            dry_run: request.dry_run,
            pushed,
            receipts_recorded,
            slices,
        },
        metadata,
    ))
}

fn apply_pulled_tip(
    store: &mut dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    repo: &Path,
    opts: &crate::PullOptions<'_>,
    tip: &str,
) -> Result<crate::PullReport, GitBridgeError> {
    let tip = rev_parse_str(repo, tip)?;
    // #234: an explicit `from` is validated (never an option such as `--all`) before any `git`.
    let explicit_from = opts.from.map(crate::GitRev::new).transpose()?;
    let from_rev = match (explicit_from, store.get_git_ref_cursor(opts.tracking_ref)?) {
        (Some(from), _) => from,
        (None, Some((sha, _))) => crate::GitRev::new(&sha)?,
        (None, None) => crate::GitRev::new(&initial_pull_base(store, repo, opts, &tip)?)?,
    };
    let from_sha = rev_parse_commit(repo, &from_rev)?;
    if opts.from.is_none()
        && tip != from_sha
        && git_ok(repo, &["merge-base", "--is-ancestor", &tip, &from_sha])
    {
        return Err(GitBridgeError::Invalid(format!(
            "Git tip {tip} is older than the cursor {from_sha} for `{}`; fetch again",
            opts.tracking_ref
        )));
    }
    match store.get_ref(opts.tracking_ref) {
        Ok(_) => {}
        Err(sace_engine::StoreError::RefNotFound(_)) => {
            let cursor = store.get_git_ref_cursor(opts.tracking_ref)?;
            let base = match cursor.filter(|(sha, _)| *sha == from_sha) {
                Some((_, cid)) => cid,
                None => store.resolve_git_sha(&from_sha)?.ok_or_else(|| {
                    GitBridgeError::Invalid(format!(
                        "tracking ref `{}` does not exist and no SACE commit is recorded for Git \
                         {from_sha}; import that baseline first",
                        opts.tracking_ref
                    ))
                })?,
            };
            store.cas_ref(opts.tracking_ref, None, base)?;
        }
        Err(error) => return Err(error.into()),
    }
    let exact_prefix = store.get_ref(opts.tracking_ref).ok().and_then(|head| {
        let prefix = super::git_show_prefix(repo)?;
        let prov = store.git_checkout_provenance(&head).ok()??;
        (prov.0 == from_sha.to_ascii_lowercase() && prov.1 == prefix).then_some(prefix)
    });
    let sync = sync_from_git_with_options(
        store,
        adapter,
        repo,
        &from_sha,
        Some(&tip),
        opts.tracking_ref,
        None,
        SyncOptions::default(),
    )?;
    let tracking_commit_id = match &sync.commit {
        Some(c) => c.commit_id.clone(),
        None => store.get_ref(opts.tracking_ref)?,
    };
    store.record_git_sha(&sync.git_to, &tracking_commit_id)?;
    if let Some(prefix) = &exact_prefix {
        store.record_git_checkout_provenance(&tracking_commit_id, &sync.git_to, prefix)?;
    }
    store.record_git_ref_cursor(opts.tracking_ref, &sync.git_to, &tracking_commit_id)?;

    let mut report = crate::PullReport {
        fetched: opts.fetch,
        tracking_ref: opts.tracking_ref.to_string(),
        target_ref: opts.target_ref.to_string(),
        sync,
        tracking_commit_id: tracking_commit_id.clone(),
        merged: false,
        outcome: crate::PullOutcome::Conflicted,
        merge_commit: None,
        conflicts: Vec::new(),
        cas_retries: 0,
        worktree: None,
    };
    loop {
        match crate::merge_tracking_once(store, adapter, opts, &tracking_commit_id, &mut report) {
            Err(GitBridgeError::Store(sace_engine::StoreError::CasFailed { .. }))
                if report.cas_retries < opts.max_cas_retries =>
            {
                report.cas_retries += 1;
            }
            other => return other.map(|()| report),
        }
    }
}

/// Apply a previously resolved Git tip under the host's writer. Advancing the checkout happens
/// after the store update and only when it backs the target SACE ref.
pub fn apply_fetched_branch(
    host: &mut impl PrExportHost,
    adapter: &dyn LanguageAdapter,
    repo: &Path,
    opts: &crate::PullOptions<'_>,
    tip: &str,
    backed_ref: Option<&str>,
) -> Result<crate::PullReport, GitBridgeError> {
    let mut report = host.with_store(|store| apply_pulled_tip(store, adapter, repo, opts, tip))?;
    if let Some(backed_ref) = backed_ref {
        let worktree = match (report.merged, opts.target_ref == backed_ref) {
            (true, true) => {
                crate::advance_worktree(repo, &report.sync.git_to, opts.remote, opts.remote_branch)
            }
            (true, false) => crate::WorktreeSync::Skipped {
                reason: format!(
                    "pulled into `{}`, not `{backed_ref}` (the ref this checkout backs)",
                    opts.target_ref
                ),
            },
            (false, _) => crate::WorktreeSync::Skipped {
                reason: format!(
                    "the merge into `{}` conflicted; the checkout stays at its commit",
                    opts.target_ref
                ),
            },
        };
        report.worktree = Some(worktree);
    }
    Ok(report)
}

/// Fetch outside the host's writer and then apply the fetched revision.
pub fn pull_with_host(
    host: &mut impl PrExportHost,
    adapter: &dyn LanguageAdapter,
    repo: &Path,
    opts: &crate::PullOptions<'_>,
    backed_ref: Option<&str>,
) -> Result<crate::PullReport, GitBridgeError> {
    let repo = sace_host::canonical_plain(repo)?;
    check_pull_target(&repo, opts)?;
    let tip = if opts.fetch {
        fetch_branch(&repo, opts.remote, opts.remote_branch, |url, command| {
            host.configure_git(url, command)
        })?
    } else {
        rev_parse_str(
            &repo,
            &format!("refs/remotes/{}/{}", opts.remote, opts.remote_branch),
        )?
    };
    apply_fetched_branch(host, adapter, &repo, opts, &tip, backed_ref)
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
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "never")
        .stdin(std::process::Stdio::null());
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("GIT_TRACE") {
            command.env_remove(name);
        }
    }
    command
}

pub use crate::names::is_plain_git_name;

/// Refuse `opts`' remote, branch and tracking ref before any of them reaches `git` (#223): each
/// must be a plain name ([`is_plain_git_name`], the same check as an `export_pr` target) and
/// `remote` must be one the checkout already configures (`git remote`), so neither a caller nor
/// an agent-edited `[bridges.git]` can smuggle an option, a URL or a path into `git fetch`.
pub(crate) fn check_pull_target(
    repo: &Path,
    opts: &crate::PullOptions<'_>,
) -> Result<(), GitBridgeError> {
    GitTarget {
        remote: opts.remote.to_string(),
        branch: opts.remote_branch.to_string(),
        tracking_ref: opts.tracking_ref.to_string(),
        ..GitTarget::default()
    }
    .check(repo)?;
    // #234: `from` reaches `git rev-parse`; refuse an option-like value before any fetch.
    if let Some(from) = opts.from {
        crate::GitRev::new(from)?;
    }
    if git(repo, &["remote"])?
        .lines()
        .any(|name| name == opts.remote)
    {
        Ok(())
    } else {
        Err(GitBridgeError::Invalid(format!(
            "remote `{}` is not configured in this checkout (`git remote`)",
            opts.remote
        )))
    }
}

fn check_pr_ownership(
    dir: &Path,
    base: &str,
    tip: &str,
    marker: &str,
    branch: &str,
) -> Result<(), GitBridgeError> {
    if git(dir, &["rev-parse", "--is-shallow-repository"])?.trim() != "false" {
        return Err(GitBridgeError::Invalid(format!(
            "cannot verify ownership of branch `{branch}` with shallow Git history"
        )));
    }
    // Use the fetched upstream base for every slice. Walking all parents excludes
    // upstream history while checking the shared ancestry of the existing stack.
    let commits = git(
        dir,
        &[
            "--no-replace-objects",
            "rev-list",
            &format!("{base}..{tip}"),
        ],
    )?;
    if commits.is_empty() {
        return Err(GitBridgeError::Invalid(format!(
            "branch `{branch}` has no export commits beyond the Git base"
        )));
    }
    for commit in commits.lines() {
        let message = git(
            dir,
            &["--no-replace-objects", "show", "-s", "--format=%B", commit],
        )?;
        if message.lines().rev().find(|line| !line.is_empty()) != Some(marker) {
            return Err(GitBridgeError::Invalid(format!(
                "branch `{branch}` contains commit `{commit}` without this SACE export's ownership marker"
            )));
        }
    }
    Ok(())
}

/// Find an imported Git baseline on the fetched branch, never using an off-branch HEAD.
fn initial_pull_base(
    store: &dyn ObjectStore,
    repo: &Path,
    opts: &crate::PullOptions<'_>,
    tip: &str,
) -> Result<String, GitBridgeError> {
    if store.resolve_git_sha(tip)?.is_some() {
        return Ok(tip.to_owned());
    }
    let local_branch = format!("refs/heads/{}", opts.remote_branch);
    for revision in [local_branch.as_str(), "HEAD"] {
        if let Ok(base) = git(repo, &["merge-base", revision, tip]) {
            let base = base.trim();
            if store.resolve_git_sha(base)?.is_some() {
                return Ok(base.to_owned());
            }
        }
    }
    Err(GitBridgeError::Invalid(format!(
        "no Git cursor recorded for tracking ref `{}` and no imported baseline on {}/{};          pass `from` with a Git commit on that branch already imported into SACE",
        opts.tracking_ref, opts.remote, opts.remote_branch
    )))
}

fn stacked_pr_branch(prefix: &str, slice: &sace_engine::PrSlice) -> String {
    let (kind, ids) = if slice.symbols.is_empty() {
        ("containers", &slice.containers)
    } else {
        ("symbols", &slice.symbols)
    };
    let mut identity = kind.as_bytes().to_vec();
    for id in ids {
        identity.extend_from_slice(id.len().to_string().as_bytes());
        identity.push(b':');
        identity.extend_from_slice(id.as_bytes());
    }
    let hash = sace_model::sha256_hex(&identity);
    format!("{prefix}/{}", &hash[..20])
}

/// Run `git` and decode its output as UTF-8 without lossy replacement. Under `-z` Git reports
/// paths verbatim, so they can hold arbitrary bytes, but SACE paths are UTF-8. A path that is
/// not is reported with its bytes escaped instead of being silently turned into U+FFFD.
pub(crate) fn git_utf8(dir: &Path, args: &[&str]) -> Result<String, GitBridgeError> {
    String::from_utf8(crate::git_bytes(dir, args)?).map_err(|error| {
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

/// Find the common Git commit with the configured branch for a clean registration.
///
/// Prefers the newest descendant between `refs/remotes/<remote>/<branch>` and
/// `refs/sace/remotes/<remote>/<branch>` (never letting a stale hidden
/// `refs/sace/remotes/*` ref shadow a descendant `refs/remotes/*`, `refs/heads/<branch>`,
/// or `HEAD`, #307).
pub fn import_merge_base(repo: &Path, target: &GitTarget, head: &str) -> Option<String> {
    let head = rev_parse_str(repo, head).ok()?;
    let remote_ref = format!("refs/remotes/{}/{}", target.remote, target.branch);
    let sace_ref = format!("refs/sace/remotes/{}/{}", target.remote, target.branch);
    let local_ref = format!("refs/heads/{}", target.branch);

    let remote_sha = rev_parse_str(repo, &remote_ref).ok();
    let sace_sha = rev_parse_str(repo, &sace_ref).ok();
    let local_sha = rev_parse_str(repo, &local_ref).ok();

    let is_ancestor = |older: &str, newer: &str| {
        older == newer || git_ok(repo, &["merge-base", "--is-ancestor", older, newer])
    };

    let branch = match (remote_sha, sace_sha) {
        (Some(remote), Some(sace)) => {
            if is_ancestor(&sace, &remote) {
                remote
            } else if is_ancestor(&remote, &sace) {
                sace
            } else {
                // Diverged (e.g. upstream force-push): trust the standard remote-tracking ref.
                remote
            }
        }
        (Some(remote), None) => remote,
        (None, Some(sace)) => {
            // No standard `refs/remotes/*` exists: do not let a stale hidden `refs/sace/remotes/*`
            // shadow a descendant `refs/heads/<branch>` or `HEAD`.
            if let Some(local) = local_sha.filter(|local| is_ancestor(&sace, local)) {
                local
            } else if is_ancestor(&sace, &head) {
                head.clone()
            } else {
                sace
            }
        }
        (None, None) => local_sha?,
    };
    git(repo, &["merge-base", &head, &branch])
        .ok()
        .map(|sha| sha.trim().to_owned())
}

/// Read a clean import from the configured branch's merge base without switching the checkout.
pub fn with_import_baseline<T>(
    repo: &Path,
    target: &GitTarget,
    import: impl FnOnce(&Path, Option<&str>) -> T,
) -> Result<T, GitBridgeError> {
    let Some(head) = super::clean_head_sha(repo) else {
        return Ok(import(repo, None));
    };
    let Some(base) = import_merge_base(repo, target, &head) else {
        return Ok(import(repo, Some(&head)));
    };
    if base == head {
        return Ok(import(repo, Some(&base)));
    }
    let prefix = git_line(repo, &["rev-parse", "--show-prefix"])?;
    let checkout = super::TempWorktree::add(
        repo,
        "import",
        &["--detach", &base],
        &line_ending_config(repo),
    )?;
    Ok(import(&checkout.dir.join(prefix), Some(&base)))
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

/// The text naming an export target in its default branch prefix: exactly the `Debug` form
/// `GitTarget` had before it carried forge settings. `forge` / `forge_host` only steer pull
/// request automation, so configuring a forge never renames existing export branches.
fn export_identity(target: &GitTarget) -> String {
    format!(
        "GitTarget {{ remote: {:?}, branch: {:?}, tracking_ref: {:?} }}",
        target.remote, target.branch, target.tracking_ref
    )
}

/// Runs a forge CLI the way the Git transport runs: wall-clock timeout, output captured to
/// files, scrubbed errors, prompts off, `GH_DEBUG` cleared, and the host's credentials for the
/// remote URL.
struct BridgeRunner<'a> {
    dir: &'a Path,
    url: &'a str,
    configure: &'a dyn Fn(&str, &mut Command) -> Result<(), GitBridgeError>,
}

impl CommandRunner for BridgeRunner<'_> {
    fn run(&self, program: &str, args: &[String]) -> Result<String, ForgeError> {
        let failed = |error: GitBridgeError| ForgeError::Command {
            program: program.to_owned(),
            message: error.to_string(),
        };
        let mut command = sace_host::command(program);
        command
            .current_dir(self.dir)
            .args(args)
            .env("GH_PROMPT_DISABLED", "1")
            .env("NO_PROMPT", "1")
            .env_remove("GH_DEBUG");
        // Named explicitly so a failure's stderr is scrubbed of their values.
        for name in ["GH_TOKEN", "GITHUB_TOKEN", "GITLAB_TOKEN"] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        (self.configure)(self.url, &mut command).map_err(failed)?;
        run_bridge_command(command, "forge CLI")
            .map(|output| output.trim().to_owned())
            .map_err(failed)
    }
}

/// The forges one export talks to. `upstream` is the fetch remote's forge, where pull requests
/// into the configured branch open. `fork` is the push remote's forge when that is another
/// repository: stacked pull requests into earlier slices open there, while one into the
/// configured branch crosses repositories, which the forge port does not open, so it gets a
/// compare link and manual steps instead.
#[derive(Clone, Copy)]
struct ForgeRoute<'f> {
    upstream: Option<(&'f ForgeRepo, &'f dyn ForgePort)>,
    fork: Option<(&'f ForgeRepo, &'f dyn ForgePort)>,
}

/// One side of a [`ForgeRoute`], when both its repository and its forge port exist.
fn route_entry<'f>(
    repo: Option<&'f ForgeRepo>,
    port: Option<&'f CliForge<'_>>,
) -> Option<(&'f ForgeRepo, &'f dyn ForgePort)> {
    Some((repo?, port?))
}

/// Whether two remotes name the same forge repository, whatever their URL scheme, port or case
/// (a fetch URL over HTTPS and a push URL over SSH are one repository, not a fork).
fn same_repository(a: &ForgeRepo, b: &ForgeRepo) -> bool {
    a.kind == b.kind
        && a.host.eq_ignore_ascii_case(&b.host)
        && a.owner_path.eq_ignore_ascii_case(&b.owner_path)
        && a.repo.eq_ignore_ascii_case(&b.repo)
}

/// The pull request text every slice of one export shares.
struct PrText<'a> {
    title: &'a str,
    draft: bool,
    /// The repository's pull request template, when it has one.
    template: Option<&'a str>,
    /// The caller's export metadata, kept between `sace-export-metadata` markers.
    metadata: Option<&'a str>,
    /// Whether the slices form a stack (numbered titles and a navigation table).
    stack: bool,
}

/// A slice's open pull request, found or opened by this export.
struct SlicePr<'f> {
    forge: &'f dyn ForgePort,
    id: String,
    /// The description this export just opened it with (`None`: read it from the forge).
    body: Option<String>,
}

/// Forge work for the exported slices: a compare URL for each and, when `open` is set, each
/// slice's pull request, found (and retargeted when its base moved) or opened with the
/// repository template, a per-slice title and the export summary. Afterwards the SACE sections
/// of every description (export metadata and, for a stack, the navigation table) are brought
/// up to date, writing a description only when it changes, so a repeated export edits nothing.
/// A forge without a CLI, or a CLI that fails, leaves manual instructions on the slice instead:
/// the branches are already pushed, so the export itself never fails here.
fn publish_prs(
    slices: &mut [ExportedPr],
    route: ForgeRoute<'_>,
    target_branch: &str,
    text: &PrText<'_>,
    open: bool,
) {
    let total = if text.stack { slices.len() } else { 1 };
    let titles: Vec<String> = (0..slices.len())
        .map(|index| render_slice_title(text.title, index, total, None))
        .collect();
    let prs: Vec<_> = slices
        .iter_mut()
        .zip(&titles)
        .map(|(slice, title)| publish_slice(slice, route, target_branch, title, text, open))
        .collect();
    let failures = {
        let entries: Vec<StackEntry<'_>> = slices
            .iter()
            .zip(&titles)
            .zip(&prs)
            .map(|((slice, title), pr)| StackEntry {
                branch: &slice.branch,
                title,
                pr_url: slice.pr_url.as_deref(),
                pr_number: pr.as_ref().and_then(|pr| pr.id.parse().ok()),
            })
            .collect();
        let mut failures = Vec::new();
        for (index, pr) in prs.iter().enumerate() {
            let Some(pr) = pr else { continue };
            let nav = (text.stack && entries.len() > 1).then(|| {
                render_stack_nav(&StackNav {
                    slice_index: index,
                    entries: &entries,
                })
            });
            if let Err(error) = refresh_sections(pr, text.metadata, nav.as_deref()) {
                failures.push((index, error));
            }
        }
        failures
    };
    for (index, error) in failures {
        if let Some(slice) = slices.get_mut(index) {
            slice.instructions = Some(format!(
                "The pull request is open, but SACE could not update its description: {error}"
            ));
        }
    }
}

/// [`publish_prs`] for one slice: its compare URL and, when `open` is set, its pull request.
fn publish_slice<'f>(
    slice: &mut ExportedPr,
    route: ForgeRoute<'f>,
    target_branch: &str,
    title: &str,
    text: &PrText<'_>,
    open: bool,
) -> Option<SlicePr<'f>> {
    let (_, forge) = match (route.upstream, route.fork) {
        (Some((upstream, _)), Some((fork, _))) if slice.base_branch == target_branch => {
            cross_repo_pr(slice, upstream, fork);
            return None;
        }
        (_, Some(fork)) => fork,
        (Some(upstream), None) => upstream,
        (None, None) => return None,
    };
    slice.compare_url = forge.compare_url(&slice.base_branch, &slice.branch);
    if !open {
        return None;
    }
    match find_or_open(forge, slice, title, text) {
        Ok((url, pr)) => {
            slice.pr_url = Some(url);
            Some(pr)
        }
        Err(ForgeError::Unsupported { .. }) => {
            slice.instructions = Some(forge.manual_instructions(&slice.base_branch, &slice.branch));
            None
        }
        Err(error) => {
            slice.instructions = Some(format!(
                "The forge did not open the pull request ({error}). {}",
                forge.manual_instructions(&slice.base_branch, &slice.branch)
            ));
            None
        }
    }
}

/// A slice pushed to a fork whose base is the upstream branch: the forge port opens
/// same-repository pull requests only, so the slice gets the upstream compare page (GitHub's
/// `owner:branch` form) and manual steps.
fn cross_repo_pr(slice: &mut ExportedPr, upstream: &ForgeRepo, fork: &ForgeRepo) {
    let compare = (upstream.kind == ForgeKind::Github).then(|| {
        format!(
            "{}/compare/{}...{}:{}?expand=1",
            upstream.base_url, slice.base_branch, fork.owner_path, slice.branch
        )
    });
    slice.instructions = Some(format!(
        "`{}` is pushed to the fork {}; open a pull request from it into `{}` on {}{}",
        slice.branch,
        fork.base_url,
        slice.base_branch,
        upstream.base_url,
        compare
            .as_deref()
            .map(|url| format!(": {url}"))
            .unwrap_or_default(),
    ));
    slice.compare_url = compare;
}

/// The slice's open pull request (retargeted when its base moved), or a new one, with its URL.
fn find_or_open<'f>(
    forge: &'f dyn ForgePort,
    slice: &ExportedPr,
    title: &str,
    text: &PrText<'_>,
) -> Result<(String, SlicePr<'f>), ForgeError> {
    if let Some(existing) = forge.find_pr(&slice.branch, &slice.base_branch)? {
        if existing.base_branch != slice.base_branch {
            forge.retarget_pr(&existing.id, &slice.base_branch)?;
        }
        let pr = SlicePr {
            forge,
            id: existing.id,
            body: None,
        };
        return Ok((existing.url, pr));
    }
    let metadata = text
        .metadata
        .map(|section| append_export_section("", section));
    let body = render_pr_body(&PrBodyOptions {
        template: text.template,
        files_written: &slice.files_written,
        affected_tests_md: metadata.as_deref(),
        ..PrBodyOptions::default()
    });
    let opened = forge.open_pr(&OpenPrRequest {
        base_branch: slice.base_branch.clone(),
        head_branch: slice.branch.clone(),
        title: title.to_owned(),
        body: body.clone(),
        draft: text.draft,
    })?;
    let pr = SlicePr {
        forge,
        id: opened.id,
        body: Some(body),
    };
    Ok((opened.url, pr))
}

/// Brings `pr`'s SACE sections (export metadata, stack navigation) up to date, writing the
/// description only when it changes. Text outside the marked sections is left as people wrote it.
fn refresh_sections(
    pr: &SlicePr<'_>,
    metadata: Option<&str>,
    nav: Option<&str>,
) -> Result<(), ForgeError> {
    if metadata.is_none() && nav.is_none() {
        return Ok(());
    }
    let current = match &pr.body {
        Some(body) => body.clone(),
        None => pr.forge.pr_body(&pr.id)?,
    };
    let mut wanted = metadata.map_or_else(
        || current.clone(),
        |section| append_export_section(&current, section),
    );
    if let Some(nav) = nav {
        wanted = upsert_stack_nav(&wanted, nav);
    }
    if wanted != current {
        pr.forge.update_pr_body(&pr.id, &wanted)?;
    }
    Ok(())
}

#[cfg(test)]
mod forge_export_tests {
    use super::{GitTarget, export_identity};
    use crate::forge::ForgeKind;

    #[test]
    fn export_identity_keeps_the_legacy_debug_form_whatever_the_forge() {
        let legacy =
            r#"GitTarget { remote: "origin", branch: "main", tracking_ref: "origin-main" }"#;
        assert_eq!(export_identity(&GitTarget::default()), legacy);
        let forged = GitTarget {
            forge: Some(ForgeKind::Gitlab),
            forge_host: Some("gitlab.corp.internal:8443".into()),
            ..GitTarget::default()
        };
        assert_eq!(export_identity(&forged), legacy);
    }

    #[test]
    fn check_refuses_a_forge_host_that_is_not_a_plain_host() {
        let repo = std::env::temp_dir();
        let ghe = GitTarget {
            forge: Some(ForgeKind::Github),
            forge_host: Some("ghe.corp.internal:8443".into()),
            ..GitTarget::default()
        };
        assert!(ghe.check(&repo).is_ok());
        for host in [
            "https://ghe.example",
            "ghe.example/path",
            "-x",
            "a b",
            "ghe.example:0",
        ] {
            let target = GitTarget {
                forge_host: Some(host.into()),
                ..GitTarget::default()
            };
            assert!(target.check(&repo).is_err(), "{host}");
        }
    }
}

#[cfg(test)]
mod forge_publish_tests {
    use super::{BridgeRunner, ExportedPr, ForgeRoute, PrText, publish_prs, same_repository};
    use crate::GitBridgeError;
    use crate::forge::{
        CommandRunner, ForgeError, ForgeKind, ForgePort, ForgeRepo, forge_with_runner,
        parse_forge_remote,
    };
    use std::collections::VecDeque;
    use std::process::Command;
    use std::sync::{Arc, Mutex};

    type Calls = Arc<Mutex<Vec<Vec<String>>>>;
    type Reply = Result<String, ForgeError>;

    /// Records every CLI call and answers with queued replies (empty stdout once drained); no
    /// process or network is involved.
    struct MockRunner {
        calls: Calls,
        replies: Mutex<VecDeque<Reply>>,
    }

    impl CommandRunner for MockRunner {
        fn run(&self, program: &str, args: &[String]) -> Result<String, ForgeError> {
            let mut call = vec![program.to_owned()];
            call.extend(args.iter().cloned());
            self.calls.lock().unwrap().push(call);
            self.replies
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Ok(String::new()))
        }
    }

    struct MockForge {
        repo: ForgeRepo,
        port: Box<dyn ForgePort>,
        calls: Calls,
    }

    impl MockForge {
        fn new(remote: &str, kind: Option<ForgeKind>, replies: Vec<Reply>) -> Self {
            let repo = parse_forge_remote(remote, kind, None).unwrap();
            let calls = Calls::default();
            let runner = MockRunner {
                calls: Arc::clone(&calls),
                replies: Mutex::new(replies.into()),
            };
            let port = forge_with_runner(repo.clone(), Box::new(runner));
            Self { repo, port, calls }
        }

        fn route(&self) -> ForgeRoute<'_> {
            ForgeRoute {
                upstream: Some((&self.repo, self.port.as_ref())),
                fork: None,
            }
        }

        fn calls(&self) -> Vec<Vec<String>> {
            self.calls.lock().unwrap().clone()
        }

        /// The subcommand of every recorded call (`list`, `create`, `edit`, `view`, ...).
        fn ops(&self) -> Vec<String> {
            self.calls().iter().map(|call| call[2].clone()).collect()
        }
    }

    fn replies(texts: &[&str]) -> Vec<Reply> {
        texts.iter().map(|text| Ok((*text).to_owned())).collect()
    }

    fn slice(branch: &str, base: &str) -> ExportedPr {
        ExportedPr {
            branch: branch.into(),
            base_branch: base.into(),
            git_sha: "0".repeat(40),
            symbols: Vec::new(),
            files_written: vec!["src/lib.rs".into()],
            files_deleted: Vec::new(),
            compare_url: None,
            pr_url: None,
            instructions: None,
        }
    }

    fn text(metadata: Option<&str>, stack: bool) -> PrText<'_> {
        PrText {
            title: "Export title",
            draft: false,
            template: Some("## Checklist\n\n- [ ] Tests"),
            metadata,
            stack,
        }
    }

    /// The value of a recorded `--flag=value` argument.
    fn flag<'c>(call: &'c [String], name: &str) -> Option<&'c str> {
        call.iter().find_map(|arg| arg.strip_prefix(name))
    }

    /// `text` as a JSON string literal, for scripted `glab` output.
    fn json_string(text: &str) -> String {
        let mut out = String::from("\"");
        for c in text.chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                c => out.push(c),
            }
        }
        out.push('"');
        out
    }

    #[test]
    fn github_opens_once_then_reuses_retargets_and_rewrites_only_changed_sections() {
        let remote = "git@github.com:acme/widgets.git";
        let url = "https://github.com/acme/widgets/pull/7";
        let metadata = Some("## Affected tests\n\n- a");
        let first = MockForge::new(remote, None, replies(&["", url]));
        let mut slices = vec![slice("sace/pr/x", "main")];
        publish_prs(
            &mut slices,
            first.route(),
            "main",
            &text(metadata, false),
            true,
        );
        assert_eq!(slices[0].pr_url.as_deref(), Some(url));
        assert_eq!(
            slices[0].compare_url.as_deref(),
            Some("https://github.com/acme/widgets/compare/main...sace/pr/x?expand=1")
        );
        assert_eq!(slices[0].instructions, None);
        assert_eq!(first.ops(), ["list", "create"]);
        let create = &first.calls()[1];
        assert_eq!(flag(create, "--title="), Some("Export title"));
        assert!(!create.iter().any(|arg| arg == "--draft"));
        let body = flag(create, "--body=").unwrap().to_owned();
        assert!(
            body.starts_with("## Checklist\n\n- [ ] Tests\n\n## SACE export\n\nWrote 1 file."),
            "{body}"
        );
        assert!(
            body.ends_with(
                "<!-- sace-export-metadata:start -->\n## Affected tests\n\n- a\n\
                 <!-- sace-export-metadata:end -->"
            ),
            "{body}"
        );

        // Re-export: the PR exists with a stale base and unchanged metadata, so it is
        // retargeted and its description is read but not rewritten.
        let stale = format!("7\t{url}\tdev");
        let second = MockForge::new(remote, None, replies(&[&stale, "", &body]));
        let mut slices = vec![slice("sace/pr/x", "main")];
        publish_prs(
            &mut slices,
            second.route(),
            "main",
            &text(metadata, false),
            true,
        );
        assert_eq!(slices[0].pr_url.as_deref(), Some(url));
        assert_eq!(second.ops(), ["list", "edit", "view"]);
        assert_eq!(
            second.calls()[1][3..],
            ["7", "--repo", "github.com/acme/widgets", "--base", "main"]
        );

        // New metadata replaces only the marked section; human text stays.
        let current = format!("7\t{url}\tmain");
        let edited = format!("Human intro\n\n{body}");
        let third = MockForge::new(remote, None, replies(&[&current, &edited]));
        let mut slices = vec![slice("sace/pr/x", "main")];
        let metadata = Some("## Affected tests\n\n- b");
        publish_prs(
            &mut slices,
            third.route(),
            "main",
            &text(metadata, false),
            true,
        );
        assert_eq!(third.ops(), ["list", "view", "edit"]);
        let updated = flag(&third.calls()[2], "--body=").unwrap().to_owned();
        assert!(
            updated.starts_with("Human intro\n\n## Checklist"),
            "{updated}"
        );
        assert!(
            updated.contains("\n- b\n<!-- sace-export-metadata:end -->"),
            "{updated}"
        );
        assert!(!updated.contains("\n- a\n"), "{updated}");
    }

    #[test]
    fn gitlab_stacks_get_numbered_titles_and_navigation_written_once() {
        let remote = "git@gitlab.com:org/sub/repo.git";
        let mr = |iid: u32| format!("https://gitlab.com/org/sub/repo/-/merge_requests/{iid}");
        let created = |iid: u32| format!("!{iid} Export title\n {}\n", mr(iid));
        let first = MockForge::new(
            remote,
            None,
            replies(&["[]", &created(10), "[]", &created(11)]),
        );
        let mut slices = vec![
            slice("sace/stack/a", "main"),
            slice("sace/stack/b", "sace/stack/a"),
        ];
        publish_prs(&mut slices, first.route(), "main", &text(None, true), true);
        assert_eq!(
            first.ops(),
            ["list", "create", "list", "create", "update", "update"]
        );
        let calls = first.calls();
        assert_eq!(flag(&calls[1], "--title="), Some("[1/2] Export title"));
        assert_eq!(flag(&calls[3], "--title="), Some("[2/2] Export title"));
        assert!(
            calls[3]
                .windows(2)
                .any(|pair| pair == ["--target-branch", "sace/stack/a"])
        );
        assert_eq!((calls[4][3].as_str(), calls[5][3].as_str()), ("10", "11"));
        let bodies: Vec<String> = [&calls[4], &calls[5]]
            .iter()
            .map(|call| flag(call, "--description=").unwrap().to_owned())
            .collect();
        for (body, current) in bodies.iter().zip([1, 2]) {
            assert!(
                body.contains("<!-- sace-stack:start -->\n## PR stack"),
                "{body}"
            );
            assert!(
                body.contains(&format!("| {current} **this PR** | sace/stack/")),
                "{body}"
            );
            assert!(body.contains(&format!("[#11](<{}>)", mr(11))), "{body}");
        }
        assert_eq!(slices[1].pr_url.as_deref(), Some(mr(11).as_str()));

        // Re-export with both MRs open and their navigation current: nothing is written.
        let listed = |iid: u32, target: &str| {
            format!(
                r#"[{{"iid":{iid},"source_project_id":1,"target_project_id":1,"target_branch":"{target}","web_url":"{}"}}]"#,
                mr(iid)
            )
        };
        let viewed = |iid: u32, body: &str| {
            format!(r#"{{"iid":{iid},"description":{}}}"#, json_string(body))
        };
        let second = MockForge::new(
            remote,
            None,
            replies(&[
                &listed(10, "main"),
                &listed(11, "sace/stack/a"),
                &viewed(10, &bodies[0]),
                &viewed(11, &bodies[1]),
            ]),
        );
        let mut slices = vec![
            slice("sace/stack/a", "main"),
            slice("sace/stack/b", "sace/stack/a"),
        ];
        publish_prs(&mut slices, second.route(), "main", &text(None, true), true);
        assert_eq!(second.ops(), ["list", "list", "view", "view"]);
        assert_eq!(slices[0].pr_url.as_deref(), Some(mr(10).as_str()));
    }

    #[test]
    fn bitbucket_azure_and_no_forge_leave_a_compare_link_and_manual_steps() {
        for (remote, kind, needle) in [
            (
                "git@bitbucket.org:team/app.git",
                None,
                "https://bitbucket.org/team/app/pull-requests/new?source=sace%2Fpr%2Fx&dest=main",
            ),
            (
                "https://dev.azure.com/acme/Platform/_git/api",
                None,
                "https://dev.azure.com/acme/Platform/_git/api/pullrequestcreate?sourceRef=sace%2Fpr%2Fx&targetRef=main",
            ),
            (
                "https://code.example.org/team/app.git",
                None,
                "No forge is configured",
            ),
            (
                "https://github.com/acme/widgets.git",
                Some(ForgeKind::None),
                "No forge is configured",
            ),
        ] {
            let target = MockForge::new(remote, kind, Vec::new());
            let mut slices = vec![slice("sace/pr/x", "main")];
            publish_prs(
                &mut slices,
                target.route(),
                "main",
                &text(Some("m"), false),
                true,
            );
            let manual = slices[0].instructions.as_deref().unwrap_or_default();
            assert!(manual.contains(needle), "{remote}: {manual}");
            assert_eq!(slices[0].pr_url, None, "{remote}");
            assert_eq!(
                slices[0].compare_url.is_some(),
                needle.starts_with("https://"),
                "{remote}"
            );
            assert!(target.calls().is_empty(), "{remote}");
        }
    }

    #[test]
    fn fork_exports_link_the_upstream_compare_page_and_open_stacked_prs_in_the_fork() {
        let upstream = MockForge::new("https://github.com/acme/widgets.git", None, Vec::new());
        let fork = MockForge::new(
            "git@github.com:bob/widgets.git",
            None,
            replies(&["", "https://github.com/bob/widgets/pull/3"]),
        );
        let route = ForgeRoute {
            upstream: Some((&upstream.repo, upstream.port.as_ref())),
            fork: Some((&fork.repo, fork.port.as_ref())),
        };
        let mut slices = vec![
            slice("sace/stack/a", "main"),
            slice("sace/stack/b", "sace/stack/a"),
        ];
        publish_prs(&mut slices, route, "main", &text(None, true), true);
        assert_eq!(
            slices[0].compare_url.as_deref(),
            Some("https://github.com/acme/widgets/compare/main...bob:sace/stack/a?expand=1")
        );
        let manual = slices[0].instructions.as_deref().unwrap_or_default();
        assert!(
            manual.contains("https://github.com/bob/widgets") && manual.contains("`main`"),
            "{manual}"
        );
        assert_eq!(slices[0].pr_url, None);
        assert_eq!(
            slices[1].pr_url.as_deref(),
            Some("https://github.com/bob/widgets/pull/3")
        );
        assert!(upstream.calls().is_empty());
        // The stacked PR opens in the fork, then gets its navigation table.
        assert_eq!(fork.ops(), ["list", "create", "edit"]);
    }

    #[test]
    fn a_failing_forge_cli_leaves_instructions_instead_of_failing_the_export() {
        let denied = ForgeError::Command {
            program: "gh".into(),
            message: "HTTP 401: Bad credentials".into(),
        };
        let target = MockForge::new(
            "https://github.com/acme/widgets.git",
            None,
            vec![Err(denied)],
        );
        let mut slices = vec![slice("sace/pr/x", "main")];
        publish_prs(
            &mut slices,
            target.route(),
            "main",
            &text(None, false),
            true,
        );
        let manual = slices[0].instructions.as_deref().unwrap_or_default();
        assert!(manual.contains("HTTP 401"), "{manual}");
        assert!(
            manual.contains("https://github.com/acme/widgets/compare/main...sace/pr/x?expand=1"),
            "{manual}"
        );
        assert_eq!(slices[0].pr_url, None);
    }

    #[test]
    fn without_open_pr_or_a_forge_remote_no_cli_runs() {
        let target = MockForge::new("git@gitlab.com:org/sub/repo.git", None, Vec::new());
        let mut slices = vec![slice("sace/pr/x", "main")];
        publish_prs(
            &mut slices,
            target.route(),
            "main",
            &text(None, false),
            false,
        );
        assert!(slices[0].compare_url.as_deref().is_some_and(|url| {
            url.starts_with("https://gitlab.com/org/sub/repo/-/merge_requests/new?")
        }));
        assert_eq!(slices[0].pr_url, None);
        assert_eq!(slices[0].instructions, None);
        assert!(target.calls().is_empty());

        let local = ForgeRoute {
            upstream: None,
            fork: None,
        };
        let mut slices = vec![slice("sace/pr/x", "main")];
        publish_prs(&mut slices, local, "main", &text(None, false), true);
        assert_eq!(slices[0].compare_url, None);
        assert_eq!(slices[0].instructions, None);
    }

    #[test]
    fn https_fetch_and_ssh_push_of_one_repository_are_not_a_fork() {
        let parse = |remote: &str| parse_forge_remote(remote, None, None).unwrap();
        let upstream = parse("https://github.com/Acme/Widgets.git");
        for same in [
            "git@github.com:acme/widgets.git",
            "ssh://git@github.com:22/acme/widgets",
            "http://github.com/ACME/widgets/",
        ] {
            assert!(same_repository(&upstream, &parse(same)), "{same}");
        }
        for other in [
            "git@github.com:bob/widgets.git",
            "git@github.com:acme/gadgets.git",
            "git@gitlab.com:acme/widgets.git",
        ] {
            assert!(!same_repository(&upstream, &parse(other)), "{other}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn bridge_runner_applies_the_host_credentials_and_scrubs_them_from_errors() {
        let dir = std::env::temp_dir();
        let seen = Mutex::new(Vec::new());
        let configure = |url: &str, command: &mut Command| -> Result<(), GitBridgeError> {
            seen.lock().unwrap().push(url.to_owned());
            command.env("GH_TOKEN", "s3cret-token");
            Ok(())
        };
        let runner = BridgeRunner {
            dir: &dir,
            url: "https://github.com/acme/widgets.git",
            configure: &configure,
        };
        let script = |body: &str| vec!["-c".to_owned(), body.to_owned()];
        let output = runner
            .run(
                "sh",
                &script("printf '  %s %s\\n' \"$GH_TOKEN\" \"$GH_PROMPT_DISABLED\""),
            )
            .unwrap();
        assert_eq!(output, "s3cret-token 1");
        let error = runner
            .run("sh", &script("echo \"denied for $GH_TOKEN\" >&2; exit 3"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("denied for"), "{error}");
        assert!(!error.contains("s3cret-token"), "{error}");
        assert_eq!(
            *seen.lock().unwrap(),
            ["https://github.com/acme/widgets.git"; 2]
        );
    }
}

#[cfg(all(test, unix))]
mod bridge_command_tests {
    use super::run_bridge_command_within;
    use std::fs;
    use std::process::Stdio;
    use std::time::Duration;

    fn alive(pid: &str) -> bool {
        sace_host::command("kill")
            .args(["-0", pid])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    /// #236: a timed-out bridge command loses its WHOLE process tree. The old runner only
    /// `child.kill()`ed the direct child, so a `git` that started `ssh` (here: a `sleep`
    /// grandchild) kept running after the timeout.
    #[test]
    fn a_timed_out_bridge_command_reaps_its_grandchildren() {
        let pid_file =
            std::env::temp_dir().join(format!("sace-git-bridge-tree-{}.pid", std::process::id()));
        let _ = fs::remove_file(&pid_file);
        let mut command = sace_host::command("sh");
        command
            .args(["-c", "sleep 60 & echo $! > \"$1\"; wait", "sh"])
            .arg(&pid_file);
        let error = run_bridge_command_within(command, "fake fetch", Duration::from_millis(400))
            .unwrap_err()
            .to_string();
        assert!(error.contains("timed out after 400 ms"), "{error}");
        let grandchild = fs::read_to_string(&pid_file).unwrap();
        let grandchild = grandchild.trim();
        let mut gone = false;
        for _ in 0..200 {
            if !alive(grandchild) {
                gone = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = fs::remove_file(&pid_file);
        assert!(gone, "grandchild {grandchild} survived the bridge timeout");
    }

    #[test]
    fn a_quick_bridge_command_returns_its_stdout_and_failures_their_stderr() {
        let mut ok = sace_host::command("sh");
        ok.args(["-c", "printf hello"]);
        assert_eq!(
            run_bridge_command_within(ok, "echo", Duration::from_secs(30)).unwrap(),
            "hello"
        );
        let mut failing = sace_host::command("sh");
        failing.args(["-c", "echo boom >&2; exit 3"]);
        let error = run_bridge_command_within(failing, "fail", Duration::from_secs(30))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("fail failed") && error.contains("boom"),
            "{error}"
        );
    }
}
