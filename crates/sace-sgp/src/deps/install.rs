//! Three-phase dependency install lifecycle (`prepare_install` -> `run` -> `commit`).

use super::materialize::{
    UpdatePlan, WorkspaceGuard, baseline_texts, commit_updates, default_message, diff_workspace,
    materialize, prepare_pip, project_files, store_error, workspace_dir, workspace_error,
};
use super::runner::{DepsInvocation, DepsRunOutput, DepsRunner, tail_str};
use super::{
    DepsError, DepsErrorCode, ERROR_TAIL_BYTES, InstallPackagesRequest, InstallPackagesResult,
    PackageManager, build_manager_command_for_request, validate_request, workspace,
};
use crate::SgpServer;
use sace_engine::{LanguageAdapter, ObjectStore};
use sace_model::{Commit, Container, ContainerId, Snapshot, SymbolId, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Host-side inputs of [`run_install_packages`].
#[derive(Clone, Copy, Debug)]
pub struct DepsContext<'a> {
    /// Commit author.
    pub agent_id: &'a str,
    /// Base directory: workspaces live in `<work_dir>/deps-workspace/<branch>`.
    pub work_dir: &'a Path,
    /// Bound on the package-manager run (see [`DEFAULT_DEPS_TIMEOUT`]).
    pub timeout: Duration,
    /// Commit `timestamp_ms` from the host's injected clock.
    pub timestamp_ms: Option<u64>,
    /// Whether `uv` is installed (detection of `pyproject.toml` projects).
    pub uv_available: bool,
    pub runner: &'a dyn DepsRunner,
}

/// Phase 1 of `install_packages` (store reads only, no lock needed): validate, resolve `branch`
/// (default `main`) and the manager, claim the branch's persistent workspace, materialize its
/// manifests and record what it held before the run.
#[derive(Debug)]
pub struct PreparedInstall {
    request: InstallPackagesRequest,
    branch: String,
    head: Commit,
    head_snap: Snapshot,
    manager: PackageManager,
    program: String,
    args: Vec<String>,
    workspace: PathBuf,
    run_dir: PathBuf,
    baseline: BTreeMap<String, String>,
    _guard: WorkspaceGuard,
}

/// Phase 2 output: a successful run and the manifests / lockfiles it touched, ready to commit.
#[derive(Debug)]
pub struct RanInstall {
    prepared: PreparedInstall,
    output: DepsRunOutput,
    changed: Vec<String>,
    deleted: Vec<String>,
}

/// Phase 1 (see [`PreparedInstall`]).
pub fn prepare_install(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    request: &InstallPackagesRequest,
    ctx: &DepsContext<'_>,
) -> Result<PreparedInstall, DepsError> {
    validate_request(request)?;
    let normalized_dir = request
        .dir
        .as_deref()
        .map(workspace::validate_workspace_dir)
        .transpose()?;
    let branch = request.branch.as_deref().unwrap_or("main");
    let head_id = store.get_ref(branch).map_err(|e| {
        DepsError::new(
            DepsErrorCode::BranchNotFound,
            format!("SACE ref `{branch}` not found: {e}"),
        )
    })?;
    let head = store.get_commit(&head_id).map_err(|e| store_error(&e))?;
    let head_snap = store
        .get_snapshot(&head.snapshot_id)
        .map_err(|e| store_error(&e))?;
    let projected = project_files(&head_snap, adapter)?;
    let manager = if let Some(manager) = request.manager {
        manager
    } else {
        workspace::detect_package_manager_with_manifests(
            &projected,
            normalized_dir.as_deref(),
            ctx.uv_available,
        )?
    };
    let pnpm_workspace_root =
        normalized_dir.is_none() && projected.contains_key("pnpm-workspace.yaml");
    let mut normalized_request = request.clone();
    normalized_request.dir.clone_from(&normalized_dir);
    let (program, args) =
        build_manager_command_for_request(manager, &normalized_request, pnpm_workspace_root)?;
    let workspace = workspace_dir(ctx.work_dir, branch);
    fs::create_dir_all(&workspace).map_err(|e| workspace_error(&workspace, &e))?;
    let guard = WorkspaceGuard::acquire(&workspace)?;
    materialize(&workspace, &projected, adapter)?;
    let run_dir = match &normalized_dir {
        Some(sub) => {
            let candidate = workspace.join(sub);
            if !candidate.is_dir() {
                return Err(DepsError::new(
                    DepsErrorCode::NoManifest,
                    format!("workspace `dir` `{sub}` does not exist in branch `{branch}`"),
                ));
            }
            candidate
        }
        None => workspace.clone(),
    };
    let baseline = baseline_texts(&workspace, &projected)?;
    if manager == PackageManager::Pip {
        prepare_pip(&workspace, &normalized_request, &projected)?;
    }
    Ok(PreparedInstall {
        request: normalized_request,
        branch: branch.to_string(),
        head,
        head_snap,
        manager,
        program,
        args,
        workspace,
        run_dir,
        baseline,
        _guard: guard,
    })
}

impl PreparedInstall {
    /// The resolved package manager.
    pub fn manager(&self) -> PackageManager {
        self.manager
    }

    /// The target branch.
    pub fn branch(&self) -> &str {
        &self.branch
    }

    /// Exact argv that runs (program first).
    pub fn command(&self) -> Vec<String> {
        let mut command = vec![self.program.clone()];
        command.extend(self.args.iter().cloned());
        command
    }

    /// Phase 2 (no store access, so no lock may be held): run the package manager with
    /// `ctx.timeout` and diff the workspace. A failed or timed-out run is an error and never
    /// commits.
    pub fn run(self, ctx: &DepsContext<'_>) -> Result<RanInstall, DepsError> {
        let output = ctx
            .runner
            .run(&DepsInvocation {
                manager: self.manager,
                action: self.request.action,
                program: &self.program,
                args: &self.args,
                workspace: &self.run_dir,
                timeout: ctx.timeout,
            })
            .map_err(|e| DepsError::new(DepsErrorCode::CommandFailed, e))?;
        if output.timed_out {
            return Err(DepsError::new(
                DepsErrorCode::TimedOut,
                format!(
                    "`{}` exceeded {}s and was killed; stderr tail: {}",
                    self.command().join(" "),
                    ctx.timeout.as_secs(),
                    tail_str(&output.stderr, ERROR_TAIL_BYTES)
                ),
            ));
        }
        if !output.success {
            return Err(DepsError::new(
                DepsErrorCode::CommandFailed,
                format!(
                    "`{}` failed (exit code {}); stderr tail: {}",
                    self.command().join(" "),
                    output
                        .exit_code
                        .map_or_else(|| "none".to_string(), |c| c.to_string()),
                    tail_str(&output.stderr, ERROR_TAIL_BYTES)
                ),
            ));
        }
        let (changed, deleted) = diff_workspace(&self.workspace, &self.baseline, self.manager)?;
        Ok(RanInstall {
            prepared: self,
            output,
            changed,
            deleted,
        })
    }
}

impl RanInstall {
    pub(super) fn policy_checked_delta(
        store: &dyn ObjectStore,
        plan: &UpdatePlan<'_>,
        writes: BTreeMap<SymbolId, SymbolVersion>,
        containers: BTreeMap<ContainerId, Container>,
        removed: BTreeSet<ContainerId>,
    ) -> Result<sace_engine::TxHandle, DepsError> {
        let head_snap = plan.head_snap;
        let policy = SgpServer::load_commit_policy_at_snapshot(
            store,
            plan.branch,
            &head_snap.snapshot_id,
            plan.repo_root,
        )
        .map_err(DepsError::from_policy_error)?;
        let delta = sace_engine::TxHandle {
            tx_id: 0,
            agent_id: plan.agent_id.to_owned(),
            target_ref: plan.branch.to_owned(),
            base_commit: plan.head.commit_id.clone(),
            base_snapshot_id: head_snap.snapshot_id.clone(),
            writes,
            order_touched: BTreeSet::new(),
            contract_overrides: BTreeMap::new(),
            container_writes: containers,
            deleted_containers: removed,
            container_bases: BTreeMap::new(),
            staged_source_writes: BTreeMap::new(),
            unresolved_ratchet: sace_engine::graph_audit::UnresolvedRatchet::Off,
        };
        let derived = BTreeMap::new();
        sace_engine::CommitEngine::check_commit_policy_with_derived(
            store,
            &delta,
            &head_snap.snapshot_id,
            &derived,
            &policy,
            plan.caller,
            crate::runner_impact::is_test,
        )
        .map_err(DepsError::from_policy_error)?;
        Ok(delta)
    }

    /// Phase 3, the only store write (run it on the repo's writer connection): re-import every
    /// manifest / lockfile the run added, rewrote or removed and commit them onto the branch as
    /// ONE commit. When the branch moved during the run without touching any of those files the
    /// commit lands on the new head; otherwise it is a `conflict` and nothing lands. A run that
    /// changed nothing (typically `sync`) returns `commit_id: None`. Changed lockfiles the
    /// repo's adapters never import are reported as `untracked_files` and stay in the
    /// workspace.
    pub fn commit(
        self,
        store: &mut dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        ctx: &DepsContext<'_>,
    ) -> Result<InstallPackagesResult, DepsError> {
        self.commit_scoped(
            store,
            adapter,
            ctx,
            &sace_model::policy::CallerPolicyScope::unrestricted_admin(),
            None,
        )
    }

    /// Commit the actual imported writes under the verified caller's policy and the current head.
    pub fn commit_scoped(
        self,
        store: &mut dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        ctx: &DepsContext<'_>,
        caller: &sace_model::policy::CallerPolicyScope,
        repo_root: Option<&Path>,
    ) -> Result<InstallPackagesResult, DepsError> {
        let Self {
            prepared,
            output,
            changed,
            deleted,
        } = self;
        let (commit, untracked) = if changed.is_empty() && deleted.is_empty() {
            (None, BTreeSet::new())
        } else {
            let touched: Vec<&String> = changed.iter().chain(&deleted).collect();
            let moved = moved_head(&*store, &prepared, &touched)?;
            let (head, head_snap) = moved
                .as_ref()
                .map_or((&prepared.head, &prepared.head_snap), |(c, s)| (c, s));
            let request = &prepared.request;
            let message = request
                .message
                .clone()
                .filter(|m| !m.trim().is_empty())
                .unwrap_or_else(|| {
                    default_message(prepared.manager, request.action, &request.packages)
                });
            commit_updates(
                store,
                adapter,
                &UpdatePlan {
                    branch: &prepared.branch,
                    head,
                    head_snap,
                    workspace: &prepared.workspace,
                    changed: &changed,
                    deleted: &deleted,
                    agent_id: ctx.agent_id,
                    message,
                    timestamp_ms: ctx.timestamp_ms,
                    caller,
                    repo_root,
                },
            )?
        };
        let mut updated_files: Vec<String> = if commit.is_some() {
            changed
                .iter()
                .chain(&deleted)
                .filter(|p| !untracked.contains(*p))
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        updated_files.sort();
        let command = prepared.command();
        Ok(InstallPackagesResult {
            manager: prepared.manager,
            action: prepared.request.action,
            packages: prepared.request.packages.clone(),
            branch: prepared.branch.clone(),
            commit_id: commit.map(|c| c.commit_id),
            updated_files,
            untracked_files: untracked.into_iter().collect(),
            command,
            stdout_tail: output.stdout,
            stderr_tail: output.stderr,
        })
    }
}

/// The branch head to commit onto when it moved since [`prepare_install`] (`None`: it did
/// not). A move that changed any of the `touched` manifests is a `conflict`.
fn moved_head(
    store: &dyn ObjectStore,
    prepared: &PreparedInstall,
    touched: &[&String],
) -> Result<Option<(Commit, Snapshot)>, DepsError> {
    let head_id = store
        .get_ref(&prepared.branch)
        .map_err(|e| store_error(&e))?;
    if head_id == prepared.head.commit_id {
        return Ok(None);
    }
    let head = store.get_commit(&head_id).map_err(|e| store_error(&e))?;
    let head_snap = store
        .get_snapshot(&head.snapshot_id)
        .map_err(|e| store_error(&e))?;
    if let Some(path) = touched
        .iter()
        .find(|path| !same_at_path(&prepared.head_snap, &head_snap, path))
    {
        return Err(DepsError::new(
            DepsErrorCode::Conflict,
            format!(
                "conflict: `{path}` changed on `{}` while install_packages ran; retry",
                prepared.branch
            ),
        ));
    }
    Ok(Some((head, head_snap)))
}

/// Whether `a` and `b` hold the same container and member records at `path`.
fn same_at_path(a: &Snapshot, b: &Snapshot, path: &str) -> bool {
    let left = a.containers.values().find(|c| c.path_meta == path);
    let right = b.containers.values().find(|c| c.path_meta == path);
    left == right
        && left.is_none_or(|c| {
            c.members
                .iter()
                .all(|sid| a.symbols.get(sid) == b.symbols.get(sid))
        })
}

/// `install_packages` in one call: [`prepare_install`], [`PreparedInstall::run`] and
/// [`RanInstall::commit`] on the same store. Hosts that serialize writers should run the
/// phases separately and hold their writer lock only for the commit.
pub fn run_install_packages(
    store: &mut dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    request: &InstallPackagesRequest,
    ctx: &DepsContext<'_>,
) -> Result<InstallPackagesResult, DepsError> {
    prepare_install(&*store, adapter, request, ctx)?
        .run(ctx)?
        .commit(store, adapter, ctx)
}
