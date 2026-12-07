//! PR stack planning, commit materialization, ownership verification, and push/retain operations.

use super::transport::{authenticated_git, git_command, remote_git};
use super::{ExportedPr, GitTarget};
use crate::plumbing::SliceIndex;
use crate::surgical::scoped_snapshot_for;
use crate::{
    GitBridgeError, SyncOptions, export_receipts, git, git_ok, rev_parse_str, sync_git_sources,
};
use sace_engine::merge::{MergeEngine, MergeOutcome};
use sace_engine::slice::{
    ExportPlan, SlicePlan, changed_symbols, plan_export_slices, plan_single_pr_with_hints,
    pr_commit_edits, pr_commits,
};
use sace_engine::{
    ExportProvenance, LanguageAdapter, ObjectStore, PrSlice, StoreError, ValidationHints,
};
use sace_model::{ContainerId, Snapshot, SymbolId, VersionHash};
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::process::Command;

pub(super) type PrReceipt = (SymbolId, VersionHash, ExportProvenance);

pub(super) fn refresh_pr_base(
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
        Err(StoreError::RefNotFound(_)) => {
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

pub(super) fn pr_target(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    base_commit: &str,
    target_commit: &str,
    base: &Snapshot,
) -> Result<Snapshot, GitBridgeError> {
    if let Some(snapshot) = unmerged_pr_target(store, base_commit, target_commit, base)? {
        return Ok(snapshot);
    }
    // The base is the freshly fetched upstream branch: only what the target brings to it needs
    // checking, however far the two have diverged.
    merged_pr_target(MergeEngine::merge_onto_valid_base(
        store,
        adapter,
        &base_commit.to_owned(),
        &target_commit.to_owned(),
    )?)
}

/// [`pr_target`] for a stack, whose final slice validates the same snapshot: a merge leaves its
/// adapter check to that slice and returns the symbols it must include.
pub(super) fn stack_target(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    base_commit: &str,
    target_commit: &str,
    base: &Snapshot,
) -> Result<(Snapshot, BTreeSet<SymbolId>), GitBridgeError> {
    if let Some(snapshot) = unmerged_pr_target(store, base_commit, target_commit, base)? {
        return Ok((snapshot, BTreeSet::new()));
    }
    let (outcome, unchecked) = MergeEngine::merge_onto_valid_base_deferred(
        store,
        adapter,
        &base_commit.to_owned(),
        &target_commit.to_owned(),
    )?;
    let snapshot = merged_pr_target(outcome)?;
    // Without a changed symbol the stack has no slice to carry the check: merge checked.
    if !unchecked.is_empty() && changed_symbols(base, &snapshot).is_empty() {
        let checked = pr_target(store, adapter, base_commit, target_commit, base)?;
        return Ok((checked, BTreeSet::new()));
    }
    Ok((snapshot, unchecked))
}

/// The target when one side already contains the other.
fn unmerged_pr_target(
    store: &dyn ObjectStore,
    base_commit: &str,
    target_commit: &str,
    base: &Snapshot,
) -> Result<Option<Snapshot>, GitBridgeError> {
    if store.ancestors(base_commit)?.contains(target_commit) {
        return Ok(Some(base.clone()));
    }
    if store.ancestors(target_commit)?.contains(base_commit) {
        let snapshot_id = store.get_commit(target_commit)?.snapshot_id;
        return Ok(Some(store.get_snapshot(&snapshot_id)?));
    }
    Ok(None)
}

fn merged_pr_target(outcome: MergeOutcome) -> Result<Snapshot, GitBridgeError> {
    match outcome {
        MergeOutcome::Merged(snapshot) => Ok(snapshot),
        MergeOutcome::Conflicts(conflicts) => Err(GitBridgeError::Invalid(format!(
            "cannot combine PR target with the current base branch: {conflicts:?}"
        ))),
    }
}

/// A slice whose only findings are ones the base branch itself yields is valid
/// ([`MergeEngine::introduced_diagnostics`]).
pub(super) fn excuse_inherited(
    adapter: &dyn LanguageAdapter,
    base: &Snapshot,
    plan: &mut SlicePlan,
) {
    for slice in plan.slices.iter_mut().filter(|slice| !slice.valid) {
        let found = std::mem::take(&mut slice.diagnostics);
        slice.diagnostics =
            MergeEngine::introduced_diagnostics(adapter, base, &slice.checked, found);
        slice.valid = slice.diagnostics.is_empty();
    }
}

pub(super) fn stack_plan(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    commits: (&str, &str),
    base: &Snapshot,
    target: &Snapshot,
    groups: Option<&[Vec<String>]>,
    (hints, export): (&ValidationHints, ExportPlan<'_>),
) -> Result<SlicePlan, GitBridgeError> {
    let Some(groups) = groups else {
        if changed_symbols(base, target).is_empty() {
            return Ok(plan_single_pr_with_hints(adapter, base, target, hints));
        }
        return Ok(plan_export_slices(
            adapter, base, target, None, hints, export,
        )?);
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
    Ok(plan_export_slices(
        adapter,
        base,
        target,
        Some(&expanded),
        hints,
        export,
    )?)
}

pub(super) fn write_pr_stack(
    adapter: &dyn LanguageAdapter,
    index: &mut SliceIndex,
    base: &Snapshot,
    plan: &SlicePlan,
    (prefix, title, marker): (&str, &str, &str),
    (stack, base_branch): (bool, &str),
) -> Result<(Vec<ExportedPr>, Vec<PrReceipt>), GitBridgeError> {
    let mut slices = Vec::new();
    let mut receipts = Vec::new();
    let stack_containers: BTreeSet<ContainerId> = plan
        .slices
        .iter()
        .flat_map(|slice| slice.containers.iter().cloned())
        .collect();
    let mut previous_scoped = scoped_snapshot_for(base, Some(&stack_containers));
    let mut base_branch = base_branch.to_owned();
    for slice in &plan.slices {
        let branch = if stack {
            stacked_pr_branch(prefix, slice)
        } else {
            prefix.into()
        };
        let slice_scoped = scoped_snapshot_for(&slice.snapshot, Some(&stack_containers));
        let report = index.stage_snapshots(
            adapter,
            &previous_scoped,
            &slice_scoped,
            &slice.containers,
            true,
        )?;
        previous_scoped = slice_scoped;
        if index.is_empty() {
            continue;
        }
        let files_written = report.files_written;
        let files_deleted = report.files_deleted;
        let message = format!("{title}\n\n{marker}");
        let git_sha = index.commit(&branch, &message)?;
        let written: BTreeSet<&str> = files_written.iter().map(String::as_str).collect();
        let receipt_snap = if previous_scoped
            .containers
            .values()
            .filter(|c| written.contains(c.path_meta.as_str()))
            .count()
            == written.len()
        {
            previous_scoped.as_ref()
        } else {
            &slice.snapshot
        };
        receipts.extend(export_receipts(receipt_snap, &files_written));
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

pub(super) fn push_pr_stack(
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

pub(super) fn retain_pr_stack(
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

fn stacked_pr_branch(prefix: &str, slice: &PrSlice) -> String {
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

/// The text naming an export target in its default branch prefix: exactly the `Debug` form
/// `GitTarget` had before it carried forge settings. `forge` / `forge_host` only steer pull
/// request automation, so configuring a forge never renames existing export branches.
pub(super) fn export_identity(target: &GitTarget) -> String {
    format!(
        "GitTarget {{ remote: {:?}, branch: {:?}, tracking_ref: {:?} }}",
        target.remote, target.branch, target.tracking_ref
    )
}
