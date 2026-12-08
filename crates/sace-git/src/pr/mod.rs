mod dry_run;
mod local_export;
mod publish;
mod pull;
mod stack;

#[cfg(test)]
mod local_export_tests;

#[cfg(test)]
mod tests;

pub(crate) mod transport;

pub use crate::names::is_plain_git_name;
pub use dry_run::DryRunHost;
pub use local_export::{LocalPrManifest, LocalPrManifestSlice, validate_export_rel_path};
pub use pull::{
    apply_fetched_branch, fetch_branch, import_merge_base, pull_with_host, with_import_baseline,
};
pub(crate) use transport::{
    checkout_command, git_command, git_line, git_utf8, gitlinks, line_ending_config,
    run_bridge_command, run_bridge_command_with_input, scrub_git_error,
};

use crate::forge::{CliForge, ForgeKind, parse_forge_host, parse_forge_remote};
use crate::plumbing::{SliceIndex, phase, phase_start};
use crate::pr_template::discover_git_pr_template;
use crate::{
    GitBridgeError, GitRefName, GitRemote, checkout_matches_commit, ensure_plan_valid, git_ok,
    source_export_snapshots,
};
use publish::{BridgeRunner, ForgeRoute, PrText, publish_prs, route_entry, same_repository};
use sace_engine::slice::{
    ExportPlan, PrSelection, SlicePlan, plan_single_pr_with_hints, select_pr_snapshot,
};
use sace_engine::{LanguageAdapter, ObjectStore, ValidationHints};
use sace_model::{Snapshot, SymbolId};
use serde::{Deserialize, Serialize};
use stack::{
    excuse_inherited, export_identity, pr_target, push_pr_stack, refresh_pr_base, retain_pr_stack,
    stack_plan, stack_target, write_pr_stack,
};
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::process::Command;
use transport::prepare_pr_checkout;

/// Options for an isolated Git export against the freshly fetched base branch.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "PR requests expose independent flags in the SGP and REST wire format"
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub export_dir: Option<String>,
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
    pub(super) fn check(&self, repo: &Path) -> Result<(), GitBridgeError> {
        let plain = is_plain_git_name;
        if GitRemote::new(&self.remote).is_err() {
            return Err(GitBridgeError::Invalid(format!(
                "invalid remote `{}`",
                self.remote
            )));
        }
        if GitRefName::new(&self.branch).is_err()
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
            parse_forge_host(host).map_err(GitBridgeError::Invalid)?;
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub export_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_path: Option<String>,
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

/// The fetched Git base and effective SACE snapshot selected for a PR export.
#[derive(Debug)]
pub struct PrExportRange<'a> {
    pub base_commit: &'a str,
    pub head_commit: &'a str,
    pub base: &'a Snapshot,
    pub head: &'a Snapshot,
}

/// Host operations needed to keep network transport outside the graph writer.
pub trait PrExportHost {
    /// Access the object store for one synchronous phase.
    fn with_store<R>(&mut self, operation: impl FnOnce(&mut dyn ObjectStore) -> R) -> R;

    /// Supply credentials for a single remote command.
    fn configure_git(&self, _url: &str, _command: &mut Command) -> Result<(), GitBridgeError> {
        Ok(())
    }

    /// Whether writes through [`Self::with_store`] are already discarded ([`DryRunHost`]).
    fn is_isolated(&self) -> bool {
        false
    }
}

impl PrExportHost for &mut (dyn ObjectStore + '_) {
    fn with_store<R>(&mut self, operation: impl FnOnce(&mut dyn ObjectStore) -> R) -> R {
        operation(*self)
    }
}

/// Fetch and sync `git_target`'s base branch, validate the selected work, and materialize an
/// isolated PR export. Without push, branches are transferred to the
/// source Git repository without a checkout. A dry run changes nothing: the base it imports stays
/// in memory ([`DryRunHost`]), so refs, cursors, Git branches and receipts are untouched.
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
    if request.dry_run && !host.is_isolated() {
        return export_pr_phases(
            &mut DryRunHost::new(host),
            adapter,
            (repo, request, git_target, exporter),
            prepare_metadata,
        );
    }
    export_pr_phases(
        host,
        adapter,
        (repo, request, git_target, exporter),
        prepare_metadata,
    )
}

fn export_pr_phases<T>(
    host: &mut impl PrExportHost,
    adapter: &dyn LanguageAdapter,
    (repo, request, git_target, exporter): (&Path, &ExportPrRequest, &GitTarget, Option<&str>),
    prepare_metadata: impl FnOnce(
        &dyn ObjectStore,
        PrExportRange<'_>,
    ) -> Result<(T, Option<String>), GitBridgeError>,
) -> Result<(ExportPrReport, T), GitBridgeError> {
    // @sace-calls check
    if request.export_dir.is_some() {
        let repo_opt = (!repo.as_os_str().is_empty()).then_some(repo);
        // @sace-calls export_pr_to_dir
        return local_export::export_pr_to_dir(
            host,
            adapter,
            repo_opt,
            request,
            git_target,
            prepare_metadata,
        );
    }
    git_target.check(repo)?;
    let target_ref = request.target_ref.as_deref().unwrap_or("main");
    if git_target.tracking_ref == target_ref {
        return Err(GitBridgeError::Invalid(format!(
            "tracking_ref `{target_ref}` is the ref being exported"
        )));
    }
    let target_commit_id = host.with_store(|store| store.get_ref(target_ref))?;
    // @sace-calls resolve_git_pr_prefix
    let (owner, prefix) = resolve_git_pr_prefix(
        repo,
        request,
        git_target,
        target_ref,
        &target_commit_id,
        exporter,
    )?;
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
    // @sace-calls load_and_plan_pr
    let (base_commit_id, base, target, plan) = host.with_store(|store| {
        load_and_plan_pr(
            store,
            adapter,
            (repo, &work_root, &index, &subdir),
            (&base_git_sha, &target_commit_id),
            (request, git_target, selection),
        )
    })?;
    let title = request.title.as_deref().unwrap_or(target_ref);
    let marker = format!("SACE-Export: {owner} {target_ref} {prefix}");
    let start = phase_start();
    let (mut slices, receipts) = write_pr_stack(
        adapter,
        &mut index,
        &base,
        &plan,
        (&prefix, title, &marker),
        (request.stack, &git_target.branch),
    )?;
    phase("git", start);
    let start = phase_start();
    let range = PrExportRange {
        base_commit: &base_commit_id,
        head_commit: &target_commit_id,
        base: &base,
        head: &target,
    };
    let (metadata, body_section) = host.with_store(|store| prepare_metadata(store, range))?;
    phase("metadata", start);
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
    // @sace-calls publish_git_pr_slices
    publish_git_pr_slices(
        host,
        (&work, &index, &fetch_url, &push_url),
        (request, git_target, title, body_section.as_deref(), pushed),
        &mut slices,
    );
    Ok((
        ExportPrReport {
            base_git_sha,
            base_commit_id,
            target_commit_id,
            dry_run: request.dry_run,
            pushed,
            receipts_recorded,
            slices,
            export_dir: None,
            manifest_path: None,
        },
        metadata,
    ))
}

fn resolve_git_pr_prefix(
    repo: &Path,
    request: &ExportPrRequest,
    git_target: &GitTarget,
    target_ref: &str,
    target_commit_id: &str,
    exporter: Option<&str>,
) -> Result<(String, String), GitBridgeError> {
    let mode = if request.stack { "stack" } else { "pr" };
    let exporter = exporter.or(request.agent.as_deref()).unwrap_or("local");
    let workspace_path = sace_host::canonical_plain(repo)?;
    let mut owner_bytes = workspace_path.as_os_str().as_encoded_bytes().to_vec();
    owner_bytes.push(0);
    owner_bytes.extend_from_slice(exporter.as_bytes());
    let owner_hash = sace_model::sha256_hex(&owner_bytes);
    let owner = owner_hash[..20].to_owned();
    let selection = match (&request.commits, &request.agent) {
        (Some(commits), _) if request.stack => {
            let commits: BTreeSet<_> = commits.iter().collect();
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
    Ok((owner, prefix.to_owned()))
}

fn publish_git_pr_slices(
    host: &impl PrExportHost,
    (work, index, fetch_url, push_url): (&Path, &SliceIndex, &str, &str),
    (request, git_target, title, body_section, pushed): (
        &ExportPrRequest,
        &GitTarget,
        &str,
        Option<&str>,
        bool,
    ),
    slices: &mut [ExportedPr],
) {
    let forge_repo = |url: &str| {
        parse_forge_remote(
            url.trim(),
            git_target.forge,
            git_target.forge_host.as_deref(),
        )
        .ok()
    };
    let upstream_repo = forge_repo(fetch_url);
    let fork_repo = forge_repo(push_url).filter(|push| {
        upstream_repo
            .as_ref()
            .is_some_and(|upstream| !same_repository(upstream, push))
    });
    let configure = |url: &str, command: &mut Command| host.configure_git(url, command);
    let upstream_port = upstream_repo.as_ref().map(|repo| {
        let runner = BridgeRunner {
            dir: work,
            url: fetch_url.trim_end(),
            configure: &configure,
        };
        CliForge::new(repo.clone(), Box::new(runner))
    });
    let fork_port = fork_repo.as_ref().map(|repo| {
        let runner = BridgeRunner {
            dir: work,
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
        discover_git_pr_template(index)
    } else {
        None
    };
    let text = PrText {
        title,
        draft: request.draft,
        template: template.as_deref(),
        metadata: body_section,
        stack: request.stack,
    };
    publish_prs(slices, route, &git_target.branch, &text, open);
    for slice in slices {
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
}

/// True when a scoped `base` snapshot contains stubbed or incomplete containers/references
/// (such as `load_diff_snapshots`'s empty-member forward-ref / `dep_order` stubs). Running
/// `excuse_inherited` against such a base can trigger identical spurious diagnostics on both
/// `scoped_base` and `scoped_target`, falsely excusing a real error and skipping full-snapshot
/// validation.
fn scoped_base_has_stubs(base: &Snapshot) -> bool {
    for ctr in base.containers.values() {
        if ctr.members.is_empty() {
            return true;
        }
        if ctr
            .members
            .iter()
            .any(|sid| !base.symbols.contains_key(sid))
        {
            return true;
        }
        if ctr
            .dep_order
            .iter()
            .any(|dep| !base.containers.contains_key(&dep.container_id))
        {
            return true;
        }
    }
    for sv in base.live_symbols().map(|(_, sv)| sv) {
        if !base.containers.contains_key(&sv.container_id) {
            return true;
        }
        if let Some(pid) = &sv.parent_id
            && !base.symbols.contains_key(pid)
        {
            return true;
        }
        for edge in sv.refs.iter().filter(|edge| edge.kind.is_resolved()) {
            let Some(target) = base.symbols.get(&edge.to) else {
                return true;
            };
            if !base.containers.contains_key(&target.container_id) {
                return true;
            }
        }
    }
    false
}

// @sace-calls scoped_base_has_stubs
fn load_and_plan_pr(
    store: &mut dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    (repo, work_root, index, subdir): (&Path, &Path, &SliceIndex, &str),
    (base_git_sha, target_commit_id): (&str, &str),
    (request, git_target, selection): (&ExportPrRequest, &GitTarget, Option<PrSelection<'_>>),
) -> Result<(String, Snapshot, Snapshot, SlicePlan), GitBridgeError> {
    let start = phase_start();
    let (base_commit_id, exact_git_base) = refresh_pr_base(
        store,
        adapter,
        (work_root, index, subdir),
        base_git_sha,
        git_target,
    )?;
    let base_matches_checkout =
        exact_git_base && checkout_matches_commit(repo, store, &base_commit_id, Some(base_git_sha));
    let base_snap_id = store.get_commit(&base_commit_id)?.snapshot_id;
    let scoped = if selection.is_none()
        && base_matches_checkout
        && store.ancestors(target_commit_id)?.contains(&base_commit_id)
    {
        let target_snap_id = store.get_commit(target_commit_id)?.snapshot_id;
        store.load_diff_snapshots(&base_snap_id, &target_snap_id)?
    } else {
        None
    };
    // A merge of the whole target into a stack leaves its adapter check to the final slice.
    let mut unchecked = BTreeSet::new();
    let (mut base, mut target, used_scoped) = if let Some((scoped_base, scoped_target)) = scoped {
        (scoped_base, scoped_target, true)
    } else {
        let base = store.get_snapshot(&base_snap_id)?;
        let target = if request.stack && selection.is_none() {
            let (target, left) =
                stack_target(store, adapter, &base_commit_id, target_commit_id, &base)?;
            unchecked = left;
            target
        } else {
            pr_target(store, adapter, &base_commit_id, target_commit_id, &base)?
        };
        let target = match selection {
            Some(selection) => select_pr_snapshot(
                store,
                &base_commit_id,
                target_commit_id,
                &base,
                &target,
                selection,
            )?,
            None => target,
        };
        (base, target, false)
    };
    source_export_snapshots(
        store,
        (&base_commit_id, target_commit_id),
        &mut base,
        &mut target,
    )?;
    phase("load", start);
    let start = phase_start();
    let hints = ValidationHints {
        base_matches_checkout,
        base_git_sha: base_matches_checkout.then(|| base_git_sha.to_owned()),
        untracked_verified: base_matches_checkout,
        ..ValidationHints::default()
    };
    let plan_for = |base: &Snapshot, target: &Snapshot| -> Result<SlicePlan, GitBridgeError> {
        if request.stack {
            stack_plan(
                store,
                adapter,
                (&base_commit_id, target_commit_id),
                base,
                target,
                request.groups.as_deref(),
                (
                    &hints,
                    ExportPlan {
                        final_checks: Some(&unchecked),
                        projection_only: true,
                    },
                ),
            )
        } else {
            Ok(plan_single_pr_with_hints(adapter, base, target, &hints))
        }
    };
    let mut plan = plan_for(&base, &target)?;
    // Excuse inherited base diagnostics before deciding whether a scoped validation failure
    // requires reloading the full snapshots — ONLY when `base` is full or a stub-free,
    // self-contained scoped snapshot. Stubbed containers in `scoped_base` can emit identical
    // spurious diagnostics on both `scoped_base` and `scoped_target`, falsely excusing real errors.
    if !used_scoped || !scoped_base_has_stubs(&base) {
        excuse_inherited(adapter, &base, &mut plan);
    }
    // A scoped snapshot omits unchanged non-caller containers and stubs forward-ref targets.
    // If validation still fails on the scoped view (e.g. a real introduced error, an unchecked
    // diagnostic, a stubbed base container, or an adapter that fell back from checkout delta
    // validation to a scratch tree), re-validate against the full snapshots so a stub never
    // triggers a spurious failure or false excuse and real errors report authoritative diagnostics.
    if used_scoped && !plan.all_valid() {
        let mut full_base = store.get_snapshot(&base_snap_id)?;
        let mut full_target = pr_target(
            store,
            adapter,
            &base_commit_id,
            target_commit_id,
            &full_base,
        )?;
        source_export_snapshots(
            store,
            (&base_commit_id, target_commit_id),
            &mut full_base,
            &mut full_target,
        )?;
        plan = plan_for(&full_base, &full_target)?;
        base = full_base;
        target = full_target;
        excuse_inherited(adapter, &base, &mut plan);
    }
    ensure_plan_valid(&plan)?;
    phase("plan", start);
    Ok((base_commit_id, base, target, plan))
}
