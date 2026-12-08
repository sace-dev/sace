//! Surgical export, anchored branch export, full projection, and export receipts.

use crate::ledger::{ExportLedger, disk_matches, export_ledger_path};
use crate::{
    GitBridgeError, GitRefName, TempWorktree, checked_export_path, git, git_command, git_ok,
    identity_args, pr, rev_parse_str,
};
use sace_engine::slice::{
    MemberIndex, PROJECTION_SLICE_MIN_CONTAINERS, projected_segments, projection_slice,
    splice_projection, strip_banner, text_changed_indexed,
};
use sace_engine::{ExportProvenance, LanguageAdapter, SplicePolicy};
use sace_host::{
    SOURCE_ENCODINGS_MAX_BYTES, SOURCE_ENCODINGS_PATH, SourceEncoding, SourceEncodings,
};
use sace_model::{ContainerId, Snapshot, SymbolId, SymbolVersion, VersionHash};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read as _, Write as _};
use std::path::Path;
use std::process::Stdio;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SurgicalExportReport {
    pub base_snapshot_id: String,
    pub target_snapshot_id: String,
    /// Every file written (spliced or fully projected).
    pub files_written: Vec<String>,
    /// Files whose container was removed in `target`.
    pub files_deleted: Vec<String>,
    /// Files minimally spliced into the human-authored base file.
    pub spliced: Vec<String>,
    /// Files written via full projection (brand-new containers or splice fallback).
    pub full_projection: Vec<String>,
    /// Changed containers whose output bytes were identical to the base file (not rewritten).
    pub skipped_identical: Vec<String>,
    /// Files an earlier surgical export into this Git work tree (against the same base) wrote or
    /// deleted that this export no longer changes: returned byte-for-byte to their pre-export
    /// content, or removed when SACE had created them (#94).
    #[serde(default)]
    pub files_restored: Vec<String>,
}

/// Build a sub-snapshot covering `candidates` and their projection closures so [`MemberIndex`]
/// and [`export_receipts`] index only touched containers rather than every unchanged container.
pub(crate) fn scoped_snapshot_for<'a>(
    snap: &'a Snapshot,
    candidates: Option<&BTreeSet<ContainerId>>,
) -> Cow<'a, Snapshot> {
    let Some(candidates) = candidates else {
        return Cow::Borrowed(snap);
    };
    if snap.containers.len() <= PROJECTION_SLICE_MIN_CONTAINERS
        || candidates.len().saturating_mul(2) >= snap.containers.len()
    {
        return Cow::Borrowed(snap);
    }
    if candidates.is_empty() {
        return Cow::Owned(Snapshot {
            snapshot_id: snap.snapshot_id.clone(),
            symbols: BTreeMap::new(),
            containers: BTreeMap::new(),
        });
    }
    let mut members: BTreeMap<&ContainerId, Vec<&SymbolVersion>> = BTreeMap::new();
    for sv in snap.symbols.values() {
        if candidates.contains(&sv.container_id) {
            members.entry(&sv.container_id).or_default().push(sv);
        }
    }
    let mut symbols = BTreeMap::new();
    let mut containers = BTreeMap::new();
    for cid in candidates {
        let part = projection_slice(snap, &members, cid);
        symbols.extend(part.symbols);
        containers.extend(part.containers);
    }
    Cow::Owned(Snapshot {
        snapshot_id: snap.snapshot_id.clone(),
        symbols,
        containers,
    })
}

fn full_projection_files(
    adapter: &dyn LanguageAdapter,
    idx: &MemberIndex<'_>,
    cid: &ContainerId,
) -> Result<BTreeMap<String, String>, GitBridgeError> {
    let proj = idx.project(adapter, cid).map_err(GitBridgeError::Adapter)?;
    Ok(proj
        .files
        .into_iter()
        .map(|(p, t)| (p, strip_banner(&t)))
        .collect())
}

pub(crate) fn write_file(out_dir: &Path, rel: &str, content: &[u8]) -> Result<(), GitBridgeError> {
    let dest = checked_export_path(out_dir, rel)?;
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&dest, content).map_err(GitBridgeError::from)
}

/// Surgical, PR-ready export of `target` relative to `base`.
///
/// Reads human-authored base files from `base_dir` and writes ONLY changed files into `out_dir`
/// (usually the same Git working tree). Unchanged containers are never touched.
///
/// `O(S log S + k · closure)`: both snapshots are indexed ONCE ([`MemberIndex`]) and every
/// projection of a big snapshot gets a per-container slice, so exporting a handful of edits
/// from a 61k-file / 315k-symbol snapshot never re-scans every symbol per file.
pub fn export_surgical(
    adapter: &dyn LanguageAdapter,
    base: &Snapshot,
    target: &Snapshot,
    base_dir: &Path,
    out_dir: &Path,
) -> Result<SurgicalExportReport, GitBridgeError> {
    export_surgical_scoped(adapter, base, target, base_dir, out_dir, None)
}

/// [`export_surgical`] restricted to `candidates` (a superset of the changed containers, e.g.
/// from `ObjectStore::changed_containers_between`). With candidates, `base` / `target` may be
/// `O(k)` closure snapshots: only candidate containers are ever inspected or written.
///
/// Two-phase fail-closed execution (#307): all changed containers are planned and spliced in
/// memory first; if any existing base file has drifted and fails to splice, zero files are
/// written or restored.
///
/// When `out_dir` is a Git work tree, every path the export writes or deletes is recorded (with
/// its pre-export bytes) in a ledger inside the Git dir (`.git/sace-exported-paths`, never
/// visible to `git status`). A later export against the SAME base first returns every recorded
/// path whose on-disk bytes are still exactly what SACE left to its pre-export bytes, so a file
/// whose SACE change was reverted (`target == base` again) or a SACE-created file later deleted in
/// SACE is never left stale on disk (#94). A recorded path a human edited since is left untouched
/// and dropped from the ledger; paths SACE never wrote are never touched.
pub fn export_surgical_scoped(
    adapter: &dyn LanguageAdapter,
    base: &Snapshot,
    target: &Snapshot,
    base_dir: &Path,
    out_dir: &Path,
    candidates: Option<&BTreeSet<ContainerId>>,
) -> Result<SurgicalExportReport, GitBridgeError> {
    let ledger_path = export_ledger_path(out_dir);
    let mut ledger = ExportLedger::load(ledger_path.as_deref(), &base.snapshot_id);
    // Phase 1 (pure / read-only): plan every write/delete/skip before touching disk.
    // On any splice miss or invalid path, return Err with zero files written or restored.
    let policy = effective_base_file(base_dir, out_dir, SOURCE_ENCODINGS_PATH, &ledger)?
        .map_or_else(
            || Ok(SourceEncodings::default()),
            |bytes| SourceEncodings::from_bytes(&bytes),
        )
        .map_err(GitBridgeError::Invalid)?;
    let source = DiskExportSource {
        base_dir,
        out_dir,
        ledger: &ledger,
        policy: &policy,
    };
    let ops = export_changed_containers(adapter, base, target, candidates, &source)?;
    let ops = encode_source_ops(ops, &policy, &source)?;
    // Phase 2 (apply): restore previously exported paths, then apply every planned op.
    let result = ledger.restore(out_dir).and_then(|restored| {
        let report = apply_planned_export(base, target, out_dir, ops, &mut ledger)?;
        Ok((restored, report))
    });
    // Persist the ledger even when Phase 2 failed midway so already-written files stay tracked.
    let saved = ledger_path.map_or(Ok(()), |p| ledger.save(&p));
    let (restored, mut report) = result?;
    saved?;
    report.files_restored = restored
        .into_iter()
        .filter(|p| !report.files_written.contains(p) && !report.files_deleted.contains(p))
        .collect();
    Ok(report)
}

/// Export `target` relative to `base` directly onto a new Git branch `branch` anchored to
/// `base_git_sha` inside a temporary worktree, leaving the caller's working directory untouched
/// even when its `HEAD` has drifted (#307).
#[expect(
    clippy::too_many_arguments,
    reason = "anchored branch export specifies base/target snapshots, repo, base_git_sha, branch, message, and optional candidate set"
)]
pub fn export_branch_anchored(
    adapter: &dyn LanguageAdapter,
    base: &Snapshot,
    target: &Snapshot,
    repo: &Path,
    base_git_sha: &str,
    branch: &str,
    message: &str,
    candidates: Option<&BTreeSet<ContainerId>>,
) -> Result<AnchoredBranchExportReport, GitBridgeError> {
    let branch = GitRefName::new(branch)?;
    let branch = branch.as_str();
    let base_sha = rev_parse_str(repo, base_git_sha)?;
    if git_ok(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ],
    ) {
        return Err(GitBridgeError::Invalid(format!(
            "branch `{branch}` already exists"
        )));
    }
    let prefix = pr::git_line(repo, &["rev-parse", "--show-prefix"])?;
    let conversion = pr::line_ending_config(repo);
    let ident = identity_args(repo);
    let ident_refs: Vec<&str> = ident.iter().map(String::as_str).collect();
    let mut add: Vec<&str> = conversion
        .iter()
        .flat_map(|setting| ["-c", setting.as_str()])
        .collect();
    add.extend(["-c", "core.safecrlf=false", "add", "-A", "--", "."]);

    let wt = TempWorktree::add(repo, "branch", &["-b", branch, &base_sha], &conversion)?;
    let commit_result = (|| -> Result<(String, SurgicalExportReport), GitBridgeError> {
        let work_root = sace_host::canonical_plain(&wt.dir.join(&prefix))?;
        if !work_root.starts_with(sace_host::canonical_plain(&wt.dir)?) {
            return Err(GitBridgeError::Invalid(
                "registered directory escapes the branch export checkout".into(),
            ));
        }
        let rep = export_surgical_verified(
            adapter,
            base,
            target,
            &work_root,
            &work_root,
            candidates,
            std::slice::from_ref(&base_sha),
            base_git_sha,
        )?;
        git(&work_root, &add)?;
        let mut args = ident_refs.clone();
        args.extend_from_slice(&["commit", "--allow-empty", "-q", "-m", message]);
        git(&wt.dir, &args)?;
        let sha = rev_parse_str(&wt.dir, "HEAD")?;
        Ok((sha, rep))
    })();
    drop(wt);
    let (git_sha, report) = match commit_result {
        Ok(ok) => ok,
        Err(err) => {
            let _ = git(repo, &["branch", "-D", branch]);
            return Err(err);
        }
    };
    Ok(AnchoredBranchExportReport {
        branch: branch.to_owned(),
        base_git_sha: base_sha,
        git_sha,
        report,
    })
}

/// Result of [`export_branch_anchored`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnchoredBranchExportReport {
    pub branch: String,
    pub base_git_sha: String,
    pub git_sha: String,
    pub report: SurgicalExportReport,
}

/// [`export_surgical_scoped`] with fail-closed Git `HEAD` verification against
/// `expected_base_git_shas` (#307). Zero files are written or restored if `HEAD` drifted.
#[expect(
    clippy::too_many_arguments,
    reason = "verified surgical export adds the expected base Git SHAs and label to export_surgical_scoped"
)]
pub fn export_surgical_verified(
    adapter: &dyn LanguageAdapter,
    base: &Snapshot,
    target: &Snapshot,
    base_dir: &Path,
    out_dir: &Path,
    candidates: Option<&BTreeSet<ContainerId>>,
    expected_base_git_shas: &[String],
    base_ref_label: &str,
) -> Result<SurgicalExportReport, GitBridgeError> {
    verify_base_dir_git_sha(base_dir, expected_base_git_shas, base_ref_label)?;
    export_surgical_scoped(adapter, base, target, base_dir, out_dir, candidates)
}

/// Verify that `base_dir` (when inside a Git worktree) has `HEAD` matching one of
/// `expected_base_git_shas`. Refuses fail-closed with zero files written on mismatch (#307).
pub fn verify_base_dir_git_sha(
    base_dir: &Path,
    expected_base_git_shas: &[String],
    base_ref_label: &str,
) -> Result<(), GitBridgeError> {
    if expected_base_git_shas.is_empty() {
        return Ok(());
    }
    if !git(base_dir, &["rev-parse", "--is-inside-work-tree"])
        .is_ok_and(|inside| inside.trim() == "true")
    {
        return Ok(());
    }
    let head_sha = rev_parse_str(base_dir, "HEAD")?;
    if expected_base_git_shas
        .iter()
        .any(|sha| sha.eq_ignore_ascii_case(&head_sha))
    {
        return Ok(());
    }
    Err(GitBridgeError::Invalid(format!(
        "refusing surgical export into `{}`: Git HEAD ({head_sha}) does not match base_ref \
         `{base_ref_label}` (recorded Git SHA: {}). Zero files were written. Sync & \
         symbol-merge newer Git commits first (`pull_from_git` / `sync_from_git`), export \
         directly to a base-anchored branch (`export_branch_anchored` / `slice_pr`), or work \
         directly on `main` and cut PRs with `slice_pr`.",
        base_dir.display(),
        expected_base_git_shas.join(", ")
    )))
}

pub(crate) trait ExportSource {
    fn check_path(&self, path: &str) -> Result<(), GitBridgeError>;
    fn read(&self, path: &str) -> Result<Option<String>, GitBridgeError>;
    fn read_for_removal(&self, path: &str) -> Result<Option<String>, GitBridgeError> {
        self.check_path(path)?;
        self.read(path)
    }
    fn clean_matches(&self, path: &str, projected: &str) -> bool;
    fn in_place(&self) -> bool;
}

struct DiskExportSource<'a> {
    base_dir: &'a Path,
    out_dir: &'a Path,
    ledger: &'a ExportLedger,
    policy: &'a SourceEncodings,
}

impl ExportSource for DiskExportSource<'_> {
    fn check_path(&self, path: &str) -> Result<(), GitBridgeError> {
        checked_export_path(self.out_dir, path).map(|_| ())
    }

    fn read(&self, path: &str) -> Result<Option<String>, GitBridgeError> {
        effective_base_file(self.base_dir, self.out_dir, path, self.ledger)?
            .map(|bytes| decode_source(self.policy.for_path(path), path, bytes))
            .transpose()
    }

    fn read_for_removal(&self, path: &str) -> Result<Option<String>, GitBridgeError> {
        let out_path = checked_export_path(self.out_dir, path)?;
        match self.read(path)? {
            None if !self.in_place() && out_path.is_file() => {
                decode_source(self.policy.for_path(path), path, fs::read(out_path)?).map(Some)
            }
            text => Ok(text),
        }
    }

    fn clean_matches(&self, path: &str, projected: &str) -> bool {
        match self.policy.for_path(path) {
            SourceEncoding::Utf8 => {
                git_clean_blob_matches_head(self.base_dir, path, projected.as_bytes())
            }
            encoding @ SourceEncoding::Latin1 => encoding
                .encode(projected.to_owned())
                .is_ok_and(|bytes| git_clean_blob_matches_head(self.base_dir, path, &bytes)),
        }
    }

    fn in_place(&self) -> bool {
        self.base_dir == self.out_dir
    }
}

/// Plan surgical operations without modifying the source. Both disk and Git
/// exports use the same projections, splice policies, and drift checks.
pub(crate) fn export_changed_containers(
    adapter: &dyn LanguageAdapter,
    base: &Snapshot,
    target: &Snapshot,
    candidates: Option<&BTreeSet<ContainerId>>,
    source: &impl ExportSource,
) -> Result<Vec<PlannedExportOp>, GitBridgeError> {
    fn verify_safe_remove(
        adapter: &dyn LanguageAdapter,
        base_idx: &MemberIndex<'_>,
        cid: &ContainerId,
        old_path: &str,
        source: &impl ExportSource,
    ) -> Result<(), GitBridgeError> {
        let Some(disk_text) = source.read_for_removal(old_path)? else {
            return Ok(());
        };
        let base_proj = base_idx
            .project(adapter, cid)
            .map_err(GitBridgeError::Adapter)?;
        let matches_base = base_proj.files.get(old_path).is_some_and(|base_projected| {
            let stripped = strip_banner(base_projected);
            match_checkout_line_endings(stripped.clone(), &disk_text) == disk_text
                || match_checkout_line_endings(base_projected.clone(), &disk_text) == disk_text
                || source.clean_matches(old_path, &stripped)
                || source.clean_matches(old_path, base_projected)
        });
        if !matches_base {
            return Err(GitBridgeError::Invalid(format!(
                "refusing surgical export removal of existing file `{old_path}`: \
                 the file on disk drifted from base snapshot `{}`. Zero files were modified or \
                 deleted. Sync & symbol-merge newer Git changes first (`pull_from_git` / \
                 `sync_from_git`), export to a base-anchored branch (`export_branch_anchored` / \
                 `slice_pr`), or use explicit non-surgical export (`surgical: false`).",
                base_idx.snapshot.snapshot_id
            )));
        }
        Ok(())
    }

    // @sace-calls scoped_snapshot_for
    if candidates.is_some_and(BTreeSet::is_empty) {
        return Ok(Vec::new());
    }
    let scoped_base = scoped_snapshot_for(base, candidates);
    let scoped_target = scoped_snapshot_for(target, candidates);
    let mut ops = Vec::new();
    let base_idx = MemberIndex::new(&scoped_base);
    let target_idx = MemberIndex::new(&scoped_target);
    let mut target_paths: Option<BTreeSet<&str>> = None;

    for cid in text_changed_indexed(&base_idx, &target_idx, candidates) {
        let base_ctr = base.containers.get(&cid);
        let Some(target_ctr) = target.containers.get(&cid) else {
            // Container removed (or renamed away): delete its file unless another container owns
            // the path, after verifying disk bytes have not drifted from `base` (#307).
            if let Some(bc) = base_ctr
                && !target_paths
                    .get_or_insert_with(|| {
                        target
                            .containers
                            .values()
                            .map(|c| c.path_meta.as_str())
                            .collect()
                    })
                    .contains(bc.path_meta.as_str())
            {
                verify_safe_remove(adapter, &base_idx, &cid, &bc.path_meta, source)?;
                ops.push(PlannedExportOp::Remove(bc.path_meta.clone()));
            }
            continue;
        };
        let path = target_ctr.path_meta.clone();
        if let Some(bc) = base_ctr
            && bc.path_meta != path
            && !target_paths
                .get_or_insert_with(|| {
                    target
                        .containers
                        .values()
                        .map(|c| c.path_meta.as_str())
                        .collect()
                })
                .contains(bc.path_meta.as_str())
        {
            verify_safe_remove(adapter, &base_idx, &cid, &bc.path_meta, source)?;
            ops.push(PlannedExportOp::Remove(bc.path_meta.clone()));
        }

        let same_base_path = base_ctr.is_some_and(|bc| bc.path_meta == path);
        let effective_base = if same_base_path {
            source.read(&path)?
        } else {
            None
        };

        if let Some(base_text) = effective_base {
            source.check_path(&path)?;
            let base_proj = base_idx
                .project(adapter, &cid)
                .map_err(GitBridgeError::Adapter)?;
            let target_proj = target_idx
                .project(adapter, &cid)
                .map_err(GitBridgeError::Adapter)?;
            // Whole-projection adapters (e.g. Markdown sections) replace the full file (#230).
            if adapter.splice_policy(&target_ctr.language) == SplicePolicy::WholeProjection
                && let Some(base_projected) = base_proj.files.get(&path)
                && match_checkout_line_endings(base_projected.clone(), &base_text) == base_text
                && target_proj.files.len() == 1
                && let Some(text) = target_proj.files.get(&path)
            {
                let text = match_checkout_line_endings(text.clone(), &base_text);
                if text == base_text && source.in_place() {
                    ops.push(PlannedExportOp::SkipIdentical(path));
                } else {
                    ops.push(PlannedExportOp::Write {
                        rel: path,
                        text,
                        kind: PlannedWriteKind::FullProjection,
                    });
                }
                continue;
            }
            // Structural splice over projected segments.
            let spliced = projected_segments(&base_proj, &path)
                .zip(projected_segments(&target_proj, &path))
                .and_then(|(before, after)| splice_projection(&base_text, &before, &after));
            match spliced {
                Some(text) => {
                    if text == base_text && source.in_place() {
                        ops.push(PlannedExportOp::SkipIdentical(path));
                    } else {
                        ops.push(PlannedExportOp::Write {
                            rel: path,
                            text,
                            kind: PlannedWriteKind::Spliced,
                        });
                    }
                }
                None => {
                    // Allow full projection only when Git clean-filtering matches HEAD (#307).
                    if let Some(base_projected) = base_proj.files.get(&path)
                        && target_proj.files.len() == 1
                        && let Some(target_text) = target_proj.files.get(&path)
                        && source.clean_matches(&path, base_projected)
                    {
                        let text =
                            match_checkout_line_endings(strip_banner(target_text), &base_text);
                        if text == base_text && source.in_place() {
                            ops.push(PlannedExportOp::SkipIdentical(path));
                        } else {
                            ops.push(PlannedExportOp::Write {
                                rel: path,
                                text,
                                kind: PlannedWriteKind::FullProjection,
                            });
                        }
                    } else {
                        return Err(GitBridgeError::Invalid(format!(
                            "refusing surgical export overwrite of existing file `{path}`: \
                             structural splice failed because the file on disk drifted from base \
                             snapshot `{}`. Zero files were written. Sync & symbol-merge newer \
                             Git changes first (`pull_from_git` / `sync_from_git`), export to a \
                             base-anchored branch (`export_branch_anchored` / `slice_pr`), or \
                             use explicit non-surgical export (`surgical: false`).",
                            base.snapshot_id
                        )));
                    }
                }
            }
            continue;
        }

        // Full projection is only valid for brand-new files not present in `base` (or when
        // exporting into a base_dir that does not hold the file).
        for (rel, text) in full_projection_files(adapter, &target_idx, &cid)? {
            source.check_path(&rel)?;
            let existing = source.read(&rel)?;
            let text = if let Some(base_text) = existing.as_deref() {
                match_checkout_line_endings(text, base_text)
            } else {
                text
            };
            if existing.as_deref() == Some(text.as_str()) && source.in_place() {
                ops.push(PlannedExportOp::SkipIdentical(rel));
                continue;
            }
            if existing.is_some() && source.in_place() {
                return Err(GitBridgeError::Invalid(format!(
                    "refusing surgical export overwrite of unexpected existing file `{rel}` not \
                     present in base snapshot `{}`. Zero files were written. Sync & symbol-merge \
                     first, or use explicit non-surgical export (`surgical: false`).",
                    base.snapshot_id
                )));
            }
            ops.push(PlannedExportOp::Write {
                rel,
                text,
                kind: PlannedWriteKind::FullProjection,
            });
        }
    }
    Ok(ops)
}

/// True iff `base_dir` is a Git worktree whose working-tree `rel` is unmodified relative to `HEAD`
/// AND Git's clean filter maps `base_projected` to the exact blob at `HEAD:<rel>`.
///
/// Distinguishes Git `.gitattributes` smudge filters (e.g. `ident` expanding `$Id$`) from real
/// disk drift: a drifted working tree or newer Git commit has a different `HEAD:<rel>` blob or
/// dirty status and always returns `false` (#307).
fn git_clean_blob_matches_head(base_dir: &Path, rel: &str, base_projected: &[u8]) -> bool {
    if !git_ok(base_dir, &["diff", "--quiet", "HEAD", "--", rel]) {
        return false;
    }
    let Ok(prefix) = pr::git_line(base_dir, &["rev-parse", "--show-prefix"]) else {
        return false;
    };
    let git_rel = if prefix.is_empty() {
        rel.to_owned()
    } else {
        format!("{prefix}{rel}")
    };
    let Ok(head_blob) = git(
        base_dir,
        &["rev-parse", "--verify", &format!("HEAD:{git_rel}")],
    ) else {
        return false;
    };
    let head_blob = head_blob.trim();
    let Ok(mut child) = git_command(base_dir)
        .args(["hash-object", "--stdin", "--path", &git_rel])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    if let Some(mut stdin) = child.stdin.take()
        && stdin.write_all(base_projected).is_err()
    {
        let _ = child.wait();
        return false;
    }
    let Ok(output) = child.wait_with_output() else {
        return false;
    };
    output.status.success() && String::from_utf8_lossy(&output.stdout).trim() == head_blob
}

/// Phase 2 of [`export_surgical_scoped`]: apply every pre-validated operation from
/// [`export_changed_containers`], recording each touched path in `ledger`.
fn apply_planned_export(
    base: &Snapshot,
    target: &Snapshot,
    out_dir: &Path,
    ops: Vec<PlannedExportOp<Vec<u8>>>,
    ledger: &mut ExportLedger,
) -> Result<SurgicalExportReport, GitBridgeError> {
    let mut report = SurgicalExportReport {
        base_snapshot_id: base.snapshot_id.clone(),
        target_snapshot_id: target.snapshot_id.clone(),
        ..Default::default()
    };
    for op in ops {
        match op {
            PlannedExportOp::Write { rel, text, kind } => {
                ledger.write(out_dir, &rel, &text)?;
                match kind {
                    PlannedWriteKind::Spliced => report.spliced.push(rel.clone()),
                    PlannedWriteKind::FullProjection => report.full_projection.push(rel.clone()),
                }
                report.files_written.push(rel);
            }
            PlannedExportOp::Remove(rel) => {
                ledger.remove(out_dir, &rel)?;
                report.files_deleted.push(rel);
            }
            PlannedExportOp::SkipIdentical(rel) => {
                report.skipped_identical.push(rel);
            }
        }
    }
    Ok(report)
}

/// Effective pre-export contents of `rel` in `base_dir`, accounting for a same-base ledger
/// entry whose exported bytes are still untouched on disk (#94, #307).
fn effective_base_file(
    base_dir: &Path,
    out_dir: &Path,
    rel: &str,
    ledger: &ExportLedger,
) -> Result<Option<Vec<u8>>, GitBridgeError> {
    let base_path = checked_export_path(base_dir, rel)?;
    if out_dir == base_dir
        && let Some(entry) = ledger.paths.get(rel)
        && disk_matches(&base_path, entry.exported_sha.as_deref())
    {
        return Ok(entry.original.clone());
    }
    if !base_path.is_file() {
        return Ok(None);
    }
    if rel == SOURCE_ENCODINGS_PATH {
        let mut bytes = Vec::new();
        fs::File::open(&base_path)?
            .take(SOURCE_ENCODINGS_MAX_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > SOURCE_ENCODINGS_MAX_BYTES {
            return Err(GitBridgeError::Invalid(format!(
                "{SOURCE_ENCODINGS_PATH} exceeds {SOURCE_ENCODINGS_MAX_BYTES} bytes"
            )));
        }
        return Ok(Some(bytes));
    }
    Ok(Some(fs::read(&base_path)?))
}

pub(crate) fn decode_source(
    encoding: SourceEncoding,
    rel: &str,
    bytes: Vec<u8>,
) -> Result<String, GitBridgeError> {
    encoding
        .decode(bytes)
        .map_err(|error| GitBridgeError::Invalid(format!("cannot decode {rel:?}: {error}")))
}

fn encode_source(
    policy: &SourceEncodings,
    rel: &str,
    text: String,
) -> Result<Vec<u8>, GitBridgeError> {
    policy
        .for_path(rel)
        .encode(text)
        .map_err(|error| GitBridgeError::Invalid(format!("cannot encode {rel:?}: {error}")))
}

/// Encode every planned write before starting an export that can change source files.
pub(crate) fn encode_source_ops(
    ops: Vec<PlannedExportOp>,
    policy: &SourceEncodings,
    source: &impl ExportSource,
) -> Result<Vec<PlannedExportOp<Vec<u8>>>, GitBridgeError> {
    let next_policy = ops
        .iter()
        .find_map(|op| match op {
            PlannedExportOp::Write { rel, text, .. } if rel == SOURCE_ENCODINGS_PATH => {
                Some(SourceEncodings::from_bytes(text.as_bytes()))
            }
            PlannedExportOp::Remove(rel) if rel == SOURCE_ENCODINGS_PATH => {
                Some(Ok(SourceEncodings::default()))
            }
            _ => None,
        })
        .transpose()
        .map_err(GitBridgeError::Invalid)?;
    let next_policy = next_policy.as_ref().unwrap_or(policy);
    if next_policy != policy {
        let writes: BTreeSet<_> = ops
            .iter()
            .filter_map(|op| match op {
                PlannedExportOp::Write { rel, .. } | PlannedExportOp::Remove(rel) => {
                    Some(rel.as_str())
                }
                PlannedExportOp::SkipIdentical(_) => None,
            })
            .collect();
        for path in policy.paths().chain(next_policy.paths()) {
            if policy.for_path(path) != next_policy.for_path(path)
                && !writes.contains(path)
                && source.read(path)?.is_some_and(|text| !text.is_ascii())
            {
                return Err(GitBridgeError::Invalid(format!(
                    "changing {SOURCE_ENCODINGS_PATH} would reinterpret {path:?}; update that file's physical encoding and the policy together, then sync"
                )));
            }
        }
    }
    ops.into_iter()
        .map(|op| {
            Ok(match op {
                PlannedExportOp::Write { rel, text, kind } => PlannedExportOp::Write {
                    text: encode_source(next_policy, &rel, text)?,
                    rel,
                    kind,
                },
                PlannedExportOp::Remove(rel) => PlannedExportOp::Remove(rel),
                PlannedExportOp::SkipIdentical(rel) => PlannedExportOp::SkipIdentical(rel),
            })
        })
        .collect()
}

/// One disk operation planned in Phase 1 of [`export_surgical_scoped`].
pub(crate) enum PlannedExportOp<T = String> {
    Write {
        rel: String,
        text: T,
        kind: PlannedWriteKind,
    },
    Remove(String),
    SkipIdentical(String),
}

/// Whether a planned surgical write is a structural splice or a full projection.
pub(crate) enum PlannedWriteKind {
    Spliced,
    FullProjection,
}

/// Full (non-surgical) projection of every container of `snap` into `out_dir` (one member
/// index pass, then a per-container projection slice: `O(S log S + C · closure)`).
pub fn export_full(
    adapter: &dyn LanguageAdapter,
    snap: &Snapshot,
    out_dir: &Path,
    strip_generated_banner: bool,
) -> Result<Vec<String>, GitBridgeError> {
    let idx = MemberIndex::new(snap);
    let policy = snap
        .containers
        .values()
        .find(|container| container.path_meta == SOURCE_ENCODINGS_PATH)
        .map(|container| {
            let files = full_projection_files(adapter, &idx, &container.container_id)?;
            let text = files.get(SOURCE_ENCODINGS_PATH).ok_or_else(|| {
                GitBridgeError::Invalid(format!("projection omitted {SOURCE_ENCODINGS_PATH}"))
            })?;
            SourceEncodings::from_bytes(text.as_bytes()).map_err(GitBridgeError::Invalid)
        })
        .transpose()?
        .unwrap_or_default();
    let mut written = Vec::new();
    for cid in snap.containers.keys() {
        let proj = idx.project(adapter, cid).map_err(GitBridgeError::Adapter)?;
        for (rel, text) in proj.files {
            let text = if strip_generated_banner {
                strip_banner(&text)
            } else {
                text
            };
            write_file(out_dir, &rel, &encode_source(&policy, &rel, text)?)?;
            written.push(rel);
        }
    }
    Ok(written)
}

/// Export receipts (#56) for an export of `snap` that wrote `files_written`: one
/// `(symbol_id, version_hash, provenance)` per LIVE symbol whose container's file was written.
/// Recorded via [`sace_engine::ObjectStore::record_export_provenance`] so [`crate::sync_from_git`]
/// can recognize the exact same version coming back from Git (e.g. a GitHub squash / rebase merge
/// of the PR).
pub fn export_receipts(
    snap: &Snapshot,
    files_written: &[String],
) -> Vec<(SymbolId, VersionHash, ExportProvenance)> {
    if files_written.is_empty() {
        return Vec::new();
    }
    let written: BTreeSet<&str> = files_written.iter().map(String::as_str).collect();
    let ctrs: BTreeSet<&ContainerId> = snap
        .containers
        .values()
        .filter(|c| written.contains(c.path_meta.as_str()))
        .map(|c| &c.container_id)
        .collect();
    snap.symbols
        .values()
        .filter(|sv| sv.alive && ctrs.contains(&sv.container_id))
        .map(|sv| {
            (
                sv.symbol_id.clone(),
                sv.version_hash.clone(),
                ExportProvenance::of(sv),
            )
        })
        .collect()
}

/// Keep the checkout's line ending when surgical export must project the full file.
fn match_checkout_line_endings(text: String, base: &str) -> String {
    if !base.contains('\n') || !(base.contains('\r') || text.contains('\r')) {
        return text;
    }
    let base_crlf = base.matches("\r\n").count();
    if base.matches('\r').count() != base_crlf
        || base_crlf > 0 && base.matches('\n').count() != base_crlf
    {
        return text;
    }
    let normalized = text.replace("\r\n", "\n");
    if base_crlf > 0 {
        normalized.replace('\n', "\r\n")
    } else {
        normalized
    }
}
