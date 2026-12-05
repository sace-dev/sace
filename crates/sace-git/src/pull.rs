//! Multi-dev Git pull, tracking-ref merge with first-parent preservation, and safe fast-forward
//! checkout advancement.

use crate::{GitBridgeError, SyncReport, git, git_ok, pr, rev_parse_str};
use sace_engine::{
    FastForward, LanguageAdapter, MergeConflict, MergeEngine, ObjectStore, PolicyContext,
    classify_fast_forward,
};
use sace_model::{Commit, CommitId};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Parameters of [`pull_from_git`]; [`Default`] is `origin/main` -> `origin-main` -> `main`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullOptions<'a> {
    /// Git remote to fetch (default `origin`).
    pub remote: &'a str,
    /// Branch of `remote` to pull (default `main`).
    pub remote_branch: &'a str,
    /// SACE ref mirroring `remote/remote_branch` exactly (default `origin-main`).
    pub tracking_ref: &'a str,
    /// SACE ref the tracking ref is merged into (default `main`).
    pub target_ref: &'a str,
    /// Git baseline to diff from; `None` = the cursor recorded for `tracking_ref`.
    pub from: Option<&'a str>,
    /// Run `git fetch <remote>` first (default `true`; never touches the working tree).
    pub fetch: bool,
    /// Author of the merge commit on `target_ref`.
    pub agent: &'a str,
    /// Extra merge attempts after losing a CAS race on `target_ref` (default 8).
    pub max_cas_retries: usize,
}

impl Default for PullOptions<'_> {
    fn default() -> Self {
        Self {
            remote: "origin",
            remote_branch: "main",
            tracking_ref: "origin-main",
            target_ref: "main",
            from: None,
            fetch: true,
            agent: "git-pull",
            max_cas_retries: 8,
        }
    }
}

/// How [`pull_from_git`] brought the tracking commit into `target_ref`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PullOutcome {
    /// An N-parent symbol merge commit landed on `target_ref`.
    Merged,
    /// `target_ref` had no local commits (or did not exist) and now points at the tracking commit.
    FastForward,
    /// `target_ref` already contained the tracking commit; nothing was written.
    UpToDate,
    /// The merge conflicted; `target_ref` is untouched.
    Conflicted,
}

/// Result of [`pull_from_git`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullReport {
    /// Whether `git fetch <remote>` ran.
    pub fetched: bool,
    pub tracking_ref: String,
    pub target_ref: String,
    /// The incremental sync of the tracking ref.
    pub sync: SyncReport,
    /// SACE commit `tracking_ref` points at after the sync (mapped to `sync.git_to`).
    pub tracking_commit_id: CommitId,
    /// `target_ref` now contains the tracking commit (merged, fast-forwarded or already there).
    pub merged: bool,
    /// How `target_ref` took the tracking commit.
    pub outcome: PullOutcome,
    /// The commit `target_ref` now points at when it moved (merge commit or fast-forward).
    pub merge_commit: Option<Commit>,
    /// Non-empty iff the merge conflicted: `tracking_ref` is updated, `target_ref` untouched.
    pub conflicts: Vec<MergeConflict>,
    /// CAS races on `target_ref` lost (and retried) before the merge landed.
    pub cas_retries: usize,
    /// What happened to the Git checkout after the pull when the caller advanced it with
    /// [`advance_worktree`] (`sace-server` does for its registered `repo_root`, #95). `None`:
    /// [`pull_from_git`] itself never touches the working tree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<WorktreeSync>,
}

/// What [`advance_worktree`] did to a checkout after a pull (#95).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum WorktreeSync {
    /// `HEAD`, index and working tree were fast-forwarded from `from` to `to`.
    Advanced { from: String, to: String },
    /// `HEAD` already contains the pulled commit; nothing was touched.
    UpToDate { head: String },
    /// The checkout was left exactly as it was; `reason` says why (tracked files with
    /// uncommitted edits, a history that is not a fast-forward, a pull that did not land on the
    /// ref the checkout backs, or a failing `git`).
    Skipped { reason: String },
}

/// One-step multi-dev Git pull (#55): fetch `remote`, incrementally sync
/// `remote/remote_branch` onto the tracking ref (forked from the SACE commit recorded for the
/// baseline when missing), record the tracking cursor, then symbol-merge the tracking commit
/// into `target_ref` with a bounded CAS retry loop so concurrent agents never lose commits.
///
/// Conflicts are data (`merged: false`, `conflicts`), not errors: the tracking ref stays
/// updated and `target_ref` untouched.
pub fn pull_from_git(
    mut store: &mut dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    repo: &Path,
    opts: &PullOptions<'_>,
) -> Result<PullReport, GitBridgeError> {
    pr::pull_with_host(&mut store, adapter, repo, opts, None)
}

/// [`pull_from_git`] into the checkout `repo` that backs the SACE ref `backed_ref` (the
/// server's `repo_root`, which `run_tests` overlays snapshots onto), then fast-forward it to the
/// pulled Git commit with [`advance_worktree`] (#95), recorded in [`PullReport::worktree`].
///
/// The checkout only moves when the pull landed on `backed_ref` (`merged` and
/// `opts.target_ref == backed_ref`, including an up-to-date pull, which heals a checkout left
/// stale earlier); a conflicted pull or one into another ref is reported as
/// [`WorktreeSync::Skipped`] and leaves it untouched. Worktree problems are never errors: the
/// SACE pull has already landed.
///
/// # Errors
///
/// Exactly those of [`pull_from_git`].
pub fn pull_from_git_advancing_worktree(
    mut store: &mut dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    repo: &Path,
    opts: &PullOptions<'_>,
    backed_ref: &str,
) -> Result<PullReport, GitBridgeError> {
    pr::pull_with_host(&mut store, adapter, repo, opts, Some(backed_ref))
}

/// One merge attempt of [`pull_from_git`] against the current HEAD of `target_ref`.
pub(crate) fn merge_tracking_once(
    store: &mut dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    opts: &PullOptions<'_>,
    tracking: &CommitId,
    report: &mut PullReport,
) -> Result<(), GitBridgeError> {
    let Ok(head) = store.get_ref(opts.target_ref) else {
        store.cas_ref(opts.target_ref, None, tracking.clone())?;
        report.merged = true;
        report.outcome = PullOutcome::FastForward;
        report.merge_commit = Some(store.get_commit(tracking)?);
        return Ok(());
    };
    // First-parent rule (issue #26 / #257): only a tracking commit whose first-parent chain
    // contains the target HEAD may move the target without a merge commit. One that reaches
    // the target HEAD only through a second parent is merged (target HEAD stays `parents[0]`),
    // so the target's first-parent history is never rewritten.
    match classify_fast_forward(&*store, &head, tracking) {
        FastForward::UpToDate => {
            report.merged = true;
            report.outcome = PullOutcome::UpToDate;
            return Ok(());
        }
        FastForward::FirstParent => {
            store.cas_ref(opts.target_ref, Some(&head), tracking.clone())?;
            report.merged = true;
            report.outcome = PullOutcome::FastForward;
            report.merge_commit = Some(store.get_commit(tracking)?);
            return Ok(());
        }
        FastForward::NotFirstParent | FastForward::Diverged => {}
    }
    // The tracking ref mirrors already-published Git history: a trusted import, not a caller's
    // write (callers' merges go through `merge_branches` with their own policy context).
    match MergeEngine::merge_into_ref(
        store,
        adapter,
        std::slice::from_ref(tracking),
        opts.target_ref,
        opts.agent,
        &PolicyContext::TrustedImport,
    )? {
        Ok(commit) => {
            report.merged = true;
            report.outcome = PullOutcome::Merged;
            report.merge_commit = Some(commit);
        }
        Err(conflicts) => {
            report.outcome = PullOutcome::Conflicted;
            report.conflicts = conflicts;
        }
    }
    Ok(())
}

/// Fast-forward the checkout `repo` (its `HEAD`, index and working tree) to `to` (a commit-ish,
/// typically [`PullReport::sync`]`.git_to`) after a pull, so every file SACE does not model
/// (proofs, fixtures, lockfiles, binaries) matches the pulled commit (#95). `run_tests` overlays
/// the SACE snapshot onto this checkout, so a checkout left at the old commit would pair the
/// pulled symbols with stale unmodelled files.
///
/// Only ever a fast-forward (`git merge --ff-only`): a detached `HEAD` (non-`refs/heads/`),
/// an in-progress Git operation (`MERGE_HEAD`, `REBASE_HEAD`, `CHERRY_PICK_HEAD`, `REVERT_HEAD`),
/// a checkout with uncommitted edits to tracked files, or a `HEAD` that is not an ancestor of
/// `to` is reported as [`WorktreeSync::Skipped`] and left untouched. Never fails: callers must
/// invoke this only AFTER `sync_from_git` and the store merge have already landed cleanly (#302),
/// so every worktree issue is reported as a skip.
/// The checked-out branch must be `branch` or track `remote/branch`.
#[must_use]
pub fn advance_worktree(repo: &Path, to: &str, remote: &str, branch: &str) -> WorktreeSync {
    let skipped = |reason: String| WorktreeSync::Skipped { reason };
    let Ok(head_ref) = git(repo, &["symbolic-ref", "--quiet", "HEAD"]) else {
        return skipped("HEAD is not on a local branch".into());
    };
    let Some(current) = head_ref.trim_end().strip_prefix("refs/heads/") else {
        return skipped("HEAD does not name a local branch".into());
    };
    for state_ref in [
        "MERGE_HEAD",
        "REBASE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
    ] {
        if git_ok(repo, &["rev-parse", "--verify", "--quiet", state_ref]) {
            return skipped(format!(
                "Git operation in progress ({state_ref}); leaving the checkout untouched"
            ));
        }
    }
    let tracks_configured_branch = || {
        let config_matches = |key: &str, expected: &str| {
            git(
                repo,
                &["config", "--get", &format!("branch.{current}.{key}")],
            )
            .is_ok_and(|configured| configured.trim_end() == expected)
        };
        config_matches("remote", remote) && config_matches("merge", &format!("refs/heads/{branch}"))
    };
    if current != branch && !tracks_configured_branch() {
        return skipped(format!(
            "branch `{current}` does not track `{remote}/{branch}`"
        ));
    }
    let head = match rev_parse_str(repo, "HEAD") {
        Ok(head) => head,
        Err(e) => return skipped(format!("cannot resolve HEAD: {e}")),
    };
    let to = match rev_parse_str(repo, to) {
        Ok(to) => to,
        Err(e) => return skipped(format!("cannot resolve the pulled commit: {e}")),
    };
    if head == to || git_ok(repo, &["merge-base", "--is-ancestor", &to, &head]) {
        return WorktreeSync::UpToDate { head };
    }
    if !git_ok(repo, &["merge-base", "--is-ancestor", &head, &to]) {
        return skipped(format!(
            "HEAD {head} is not an ancestor of {to}; refusing a non-fast-forward checkout"
        ));
    }
    match git(repo, &["status", "--porcelain", "--untracked-files=no"]) {
        Ok(dirty) if dirty.trim().is_empty() => {}
        Ok(_) => {
            return skipped(
                "tracked files have uncommitted edits; leaving the checkout untouched".to_string(),
            );
        }
        Err(e) => return skipped(e.to_string()),
    }
    let outcome = pr::checkout_command(repo)
        .args(["merge", "--ff-only", "--quiet", &to])
        .output();
    match outcome {
        Ok(output) if output.status.success() => WorktreeSync::Advanced { from: head, to },
        Ok(output) => skipped(format!(
            "Git checkout merge failed: {}",
            pr::scrub_git_error(&output.stderr)
        )),
        Err(error) => skipped(format!("cannot run Git checkout merge: {error}")),
    }
}
