//! Materializing stacked [`SlicePlan`] layers as Git branches or plain directories.

use crate::{GitBridgeError, GitRefName, export_surgical, plumbing, pr, rev_parse_str};
use sace_engine::LanguageAdapter;
use sace_engine::slice::SlicePlan;
use sace_model::{Diagnostic, Snapshot};
use serde::{Deserialize, Serialize};
use std::fmt::Write as _;
use std::fs;
use std::path::Path;

/// One materialized stacked slice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaterializedSlice {
    pub index: usize,
    /// Git branch name (git mode) or directory (dir mode).
    pub location: String,
    /// Git commit SHA (git mode only).
    pub git_sha: Option<String>,
    pub files_written: Vec<String>,
    pub files_deleted: Vec<String>,
    /// Existing human files minimally spliced.
    pub spliced: Vec<String>,
    /// Files written via full projection (new files, or splice fallback on an existing file).
    pub full_projection: Vec<String>,
}

/// Refuse to turn slices that failed `validate_scoped` into PR branches/directories.
pub(crate) fn ensure_plan_valid(plan: &SlicePlan) -> Result<(), GitBridgeError> {
    let bad: Vec<String> = plan
        .slices
        .iter()
        .filter(|s| !s.valid)
        .map(|s| {
            let names = s.symbol_names.join(", ");
            format!(
                "slice {} ({names}){}",
                s.index + 1,
                findings(&s.diagnostics)
            )
        })
        .collect();
    if bad.is_empty() {
        Ok(())
    } else {
        Err(GitBridgeError::Invalid(format!(
            "refusing to materialize slices that failed validation: {}",
            bad.join("; ")
        )))
    }
}

/// Why a slice was refused. A check that did not run comes first, so its reason (and any
/// retry advice a host classifies by) survives the cut.
fn findings(diagnostics: &[Diagnostic]) -> String {
    const SHOWN: usize = 20;
    let (not_run, found): (Vec<_>, Vec<_>) = diagnostics.iter().partition(|d| d.is_not_run());
    let mut out = String::new();
    for d in not_run.into_iter().chain(found).take(SHOWN) {
        let _ = write!(out, "\n  {} line {}: {}", d.symbol_id, d.line, d.message);
    }
    if diagnostics.len() > SHOWN {
        let _ = write!(out, "\n  (+{} more)", diagnostics.len() - SHOWN);
    }
    out
}

/// Materialize a slice plan as a stack of real Git branches `<prefix>/<n>`: branch 1 starts at
/// `base_rev` (whose tree must correspond to `base`), branch n starts at branch n-1. Each branch
/// gets one surgical commit through a private Git index, so the caller's
/// working tree is never touched. Existing branches are never overwritten.
pub fn materialize_slices_git(
    adapter: &dyn LanguageAdapter,
    plan: &SlicePlan,
    base: &Snapshot,
    repo: &Path,
    base_rev: &str,
    branch_prefix: &str,
    message_prefix: &str,
) -> Result<Vec<MaterializedSlice>, GitBridgeError> {
    ensure_plan_valid(plan)?;
    let timing = plumbing::phase_start();
    let start = rev_parse_str(repo, base_rev)?;
    let prefix = pr::git_line(repo, &["rev-parse", "--show-prefix"])?;
    let mut git = plumbing::SliceIndex::new(repo, &prefix, &start)?;
    let n = plan.slices.len();
    let mut prev_snap = base;
    let mut out = Vec::new();
    for s in &plan.slices {
        let branch = format!("{branch_prefix}/{}", s.index + 1);
        let branch = GitRefName::new(&branch)?;
        let rep = git.stage(adapter, prev_snap, s, false)?;
        let mut names = s.symbol_names.clone();
        names.sort();
        let msg = format!(
            "{message_prefix} ({}/{n}): {}\n\nSACE stacked slice {}/{n} — snapshot {}\nPaths: {}",
            s.index + 1,
            names.join(", "),
            s.index + 1,
            s.snapshot.snapshot_id,
            s.paths.join(", ")
        );
        let sha = git.commit(branch.as_str(), &msg)?;
        out.push(MaterializedSlice {
            index: s.index,
            location: branch.as_str().to_owned(),
            git_sha: Some(sha),
            files_written: rep.files_written,
            files_deleted: rep.files_deleted,
            spliced: rep.spliced,
            full_projection: rep.full_projection,
        });
        prev_snap = &s.snapshot;
    }
    plumbing::phase("git", timing);
    Ok(out)
}

fn copy_tree(src: &Path, dst: &Path) -> Result<(), GitBridgeError> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == ".git" || name == "node_modules" {
            continue;
        }
        let ty = entry.file_type()?;
        let to = dst.join(&name);
        if ty.is_dir() {
            copy_tree(&entry.path(), &to)?;
        } else if ty.is_file() {
            fs::copy(entry.path(), &to)?;
        }
    }
    Ok(())
}

/// Materialize a slice plan as directories `<out_root>/slice-<n>`: slice 1 = copy of `base_dir`
/// + surgical export of slice 1; slice n = copy of slice n-1 + surgical export of slice n.
pub fn materialize_slices_dir(
    adapter: &dyn LanguageAdapter,
    plan: &SlicePlan,
    base: &Snapshot,
    base_dir: &Path,
    out_root: &Path,
) -> Result<Vec<MaterializedSlice>, GitBridgeError> {
    ensure_plan_valid(plan)?;
    let mut prev_dir = base_dir.to_path_buf();
    let mut prev_snap = base.clone();
    let mut out = Vec::new();
    for s in &plan.slices {
        let dir = out_root.join(format!("slice-{:02}", s.index + 1));
        if dir.exists() {
            fs::remove_dir_all(&dir)?;
        }
        copy_tree(&prev_dir, &dir)?;
        let rep = export_surgical(adapter, &prev_snap, &s.snapshot, &dir, &dir)?;
        out.push(MaterializedSlice {
            index: s.index,
            location: dir.to_string_lossy().into_owned(),
            git_sha: None,
            files_written: rep.files_written,
            files_deleted: rep.files_deleted,
            spliced: rep.spliced,
            full_projection: rep.full_projection,
        });
        prev_dir = dir;
        prev_snap = s.snapshot.clone();
    }
    Ok(out)
}
