//! Remote branch fetching, host-mediated pull application, and clean import baselines.

use super::transport::{git_line, line_ending_config, run_bridge_command, transport_git};
use super::{GitTarget, PrExportHost};
use crate::{
    GitBridgeError, GitRefName, GitRemote, GitRev, PullOptions, PullOutcome, PullReport,
    SyncOptions, TempWorktree, WorktreeSync, advance_worktree, clean_head_sha, git, git_ok,
    merge_tracking_once, rev_parse_commit, rev_parse_str, sync_from_git_with_options,
};
use sace_engine::{LanguageAdapter, ObjectStore, StoreError};
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

/// Fetch a configured branch into SACE's private namespace and return its commit.
pub fn fetch_branch(
    repo: &Path,
    remote: &str,
    branch: &str,
    configure_auth: impl FnOnce(&str, &mut Command) -> Result<(), GitBridgeError>,
) -> Result<String, GitBridgeError> {
    // #234: only validated names reach `git remote get-url` / `git fetch`.
    let remote = GitRemote::new(remote)?;
    let branch = GitRefName::new(branch)?;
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

fn apply_pulled_tip(
    store: &mut dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    repo: &Path,
    opts: &PullOptions<'_>,
    tip: &str,
) -> Result<PullReport, GitBridgeError> {
    let tip = rev_parse_str(repo, tip)?;
    // #234: an explicit `from` is validated (never an option such as `--all`) before any `git`.
    let explicit_from = opts.from.map(GitRev::new).transpose()?;
    let cursor = store.get_git_ref_cursor(opts.tracking_ref)?;
    let from_rev = match (explicit_from, &cursor) {
        (Some(from), _) => from,
        (None, Some((sha, _))) => GitRev::new(sha)?,
        (None, None) => GitRev::new(&initial_pull_base(store, repo, opts, &tip)?)?,
    };
    let mut from_sha = rev_parse_commit(repo, &from_rev)?;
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
        Ok(head) => {
            // A retry may still need to merge or advance the checkout after landing the tip.
            if from_sha != tip
                && cursor
                    .as_ref()
                    .is_some_and(|(sha, commit)| sha == &tip && commit == &head)
                && git_ok(repo, &["merge-base", "--is-ancestor", &from_sha, &tip])
            {
                from_sha.clone_from(&tip);
            }
        }
        Err(StoreError::RefNotFound(_)) => {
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
    let tracking_commit_id = sync.head_commit_id.clone();

    let mut report = PullReport {
        fetched: opts.fetch,
        tracking_ref: opts.tracking_ref.to_string(),
        target_ref: opts.target_ref.to_string(),
        sync,
        tracking_commit_id: tracking_commit_id.clone(),
        merged: false,
        outcome: PullOutcome::Conflicted,
        merge_commit: None,
        conflicts: Vec::new(),
        cas_retries: 0,
        worktree: None,
    };
    loop {
        match merge_tracking_once(store, adapter, opts, &tracking_commit_id, &mut report) {
            Err(GitBridgeError::Store(StoreError::CasFailed { .. }))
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
    opts: &PullOptions<'_>,
    tip: &str,
    backed_ref: Option<&str>,
) -> Result<PullReport, GitBridgeError> {
    let mut report = host.with_store(|store| apply_pulled_tip(store, adapter, repo, opts, tip))?;
    if let Some(backed_ref) = backed_ref {
        let worktree = match (report.merged, opts.target_ref == backed_ref) {
            (true, true) => {
                advance_worktree(repo, &report.sync.git_to, opts.remote, opts.remote_branch)
            }
            (true, false) => WorktreeSync::Skipped {
                reason: format!(
                    "pulled into `{}`, not `{backed_ref}` (the ref this checkout backs)",
                    opts.target_ref
                ),
            },
            (false, _) => WorktreeSync::Skipped {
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
    opts: &PullOptions<'_>,
    backed_ref: Option<&str>,
) -> Result<PullReport, GitBridgeError> {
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

/// Refuse `opts`' remote, branch and tracking ref before any of them reaches `git` (#223): each
/// must be a plain name ([`super::is_plain_git_name`], the same check as an `export_pr` target) and
/// `remote` must be one the checkout already configures (`git remote`), so neither a caller nor
/// an agent-edited `[bridges.git]` can smuggle an option, a URL or a path into `git fetch`.
fn check_pull_target(repo: &Path, opts: &PullOptions<'_>) -> Result<(), GitBridgeError> {
    GitTarget {
        remote: opts.remote.to_string(),
        branch: opts.remote_branch.to_string(),
        tracking_ref: opts.tracking_ref.to_string(),
        ..GitTarget::default()
    }
    .check(repo)?;
    // #234: `from` reaches `git rev-parse`; refuse an option-like value before any fetch.
    if let Some(from) = opts.from {
        GitRev::new(from)?;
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

/// Find an imported Git baseline on the fetched branch, never using an off-branch HEAD.
fn initial_pull_base(
    store: &dyn ObjectStore,
    repo: &Path,
    opts: &PullOptions<'_>,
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
    let Some(head) = clean_head_sha(repo) else {
        return Ok(import(repo, None));
    };
    let import_pinned = |root: &Path, revision: &str| {
        let paths =
            crate::GitSourceInventory::read(repo, &GitRev::new(revision)?)?.path_lookup(repo)?;
        Ok(sace_host::with_pinned_source_paths(paths, || {
            import(root, Some(revision))
        }))
    };
    let Some(base) = import_merge_base(repo, target, &head) else {
        return import_pinned(repo, &head);
    };
    if base == head {
        return import_pinned(repo, &base);
    }
    let prefix = git_line(repo, &["rev-parse", "--show-prefix"])?;
    let workspace = sace_host::ScratchDir::create_in(repo, ".sace-import")?;
    let mut conversion = line_ending_config(repo);
    conversion.push("core.sparseCheckout=false".to_owned());
    let checkout = TempWorktree::add_in(repo, workspace, &["--detach", &base], &conversion)?;
    let import_root = detached_import_root(&checkout.dir, &prefix)?;
    let source = sace_host::read_sace_ignore(repo)?;
    let destination = import_root.join(".saceignore");
    match std::fs::symlink_metadata(&destination) {
        Ok(meta) if meta.is_file() || meta.file_type().is_symlink() => {
            std::fs::remove_file(&destination)?;
        }
        Ok(_) => {
            return Err(GitBridgeError::Invalid(
                ".saceignore in the import base is not a file".into(),
            ));
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    if let Some(rules) = source {
        std::fs::write(destination, rules)?;
    }
    import_pinned(&import_root, &base)
}

fn detached_import_root(checkout: &Path, prefix: &str) -> Result<PathBuf, GitBridgeError> {
    let checkout = sace_host::canonical_plain(checkout)?;
    let mut root = checkout.clone();
    let invalid = || {
        GitBridgeError::Invalid(
            "registered directory is absent or indirect in the Git import baseline".into(),
        )
    };
    for part in Path::new(prefix).components() {
        let Component::Normal(name) = part else {
            return Err(invalid());
        };
        root.push(name);
        let metadata = std::fs::symlink_metadata(&root).map_err(|_| invalid())?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(invalid());
        }
    }
    let canonical = sace_host::canonical_plain(&root)?;
    if canonical != root || !canonical.starts_with(&checkout) {
        return Err(invalid());
    }
    Ok(canonical)
}

#[cfg(test)]
mod tests {
    use super::{GitTarget, git, with_import_baseline};
    use std::fs;

    #[test]
    fn detached_baseline_uses_checkout_ignore_rules() {
        let temp = sace_host::ScratchDir::new("ignore-baseline").unwrap();
        let repo = temp.path();
        git(repo, &["init", "-q", "-b", "main"]).unwrap();
        git(repo, &["config", "user.name", "Fixture"]).unwrap();
        git(repo, &["config", "user.email", "fixture@example.invalid"]).unwrap();
        fs::write(repo.join("build.ts"), "export const base = true;").unwrap();
        git(repo, &["add", "build.ts"]).unwrap();
        git(repo, &["commit", "-qm", "base"]).unwrap();
        let base = git(repo, &["rev-parse", "HEAD"]).unwrap();
        git(repo, &["switch", "-c", "fixture"]).unwrap();
        fs::write(repo.join(".saceignore"), "/build.ts\n").unwrap();
        git(repo, &["add", ".saceignore"]).unwrap();
        git(repo, &["commit", "-qm", "working branch policy"]).unwrap();
        with_import_baseline(repo, &GitTarget::default(), |root, sha| {
            assert_ne!(root, repo);
            assert_eq!(sha, Some(base.trim()));
            assert_eq!(
                fs::read_to_string(root.join(".saceignore")).unwrap(),
                "/build.ts\n"
            );
            assert!(
                sace_host::WorkspaceDiscovery::new(root)
                    .discover()
                    .unwrap()
                    .paths
                    .iter()
                    .all(|path| path != "build.ts")
            );
        })
        .unwrap();
        assert!(repo.join("build.ts").exists());
    }
    #[cfg(unix)]
    #[test]
    fn detached_baseline_requires_real_prefix_directories() {
        let checkout = sace_host::ScratchDir::new("ignore-real-root").unwrap();
        let separate = sace_host::ScratchDir::new("ignore-separate-root").unwrap();
        fs::create_dir(checkout.path().join("real")).unwrap();
        sace_host::link_any(separate.path(), &checkout.path().join("indirect")).unwrap();

        assert_eq!(
            super::detached_import_root(checkout.path(), "real/").unwrap(),
            checkout.path().join("real")
        );
        assert!(super::detached_import_root(checkout.path(), "indirect/").is_err());
    }
}
