//! Forge PR creation, retargeting, stack navigation, and metadata section updates.

use super::ExportedPr;
use super::transport::run_bridge_command;
use crate::GitBridgeError;
use crate::forge::{
    CliForge, CommandRunner, ForgeError, ForgeKind, ForgePort, ForgeRepo, OpenPrRequest,
};
use crate::pr_template::{
    PrBodyOptions, StackEntry, StackNav, render_pr_body, render_slice_title, render_stack_nav,
    upsert_stack_nav,
};
use std::path::Path;
use std::process::Command;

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

/// Runs a forge CLI the way the Git transport runs: wall-clock timeout, output captured to
/// files, scrubbed errors, prompts off, `GH_DEBUG` cleared, and the host's credentials for the
/// remote URL.
pub(super) struct BridgeRunner<'a> {
    pub(super) dir: &'a Path,
    pub(super) url: &'a str,
    pub(super) configure: &'a dyn Fn(&str, &mut Command) -> Result<(), GitBridgeError>,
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
pub(super) struct ForgeRoute<'f> {
    pub(super) upstream: Option<(&'f ForgeRepo, &'f dyn ForgePort)>,
    pub(super) fork: Option<(&'f ForgeRepo, &'f dyn ForgePort)>,
}

/// One side of a [`ForgeRoute`], when both its repository and its forge port exist.
pub(super) fn route_entry<'f>(
    repo: Option<&'f ForgeRepo>,
    port: Option<&'f CliForge<'_>>,
) -> Option<(&'f ForgeRepo, &'f dyn ForgePort)> {
    Some((repo?, port?))
}

/// Whether two remotes name the same forge repository, whatever their URL scheme, port or case
/// (a fetch URL over HTTPS and a push URL over SSH are one repository, not a fork).
pub(super) fn same_repository(a: &ForgeRepo, b: &ForgeRepo) -> bool {
    a.kind == b.kind
        && a.host.eq_ignore_ascii_case(&b.host)
        && a.owner_path.eq_ignore_ascii_case(&b.owner_path)
        && a.repo.eq_ignore_ascii_case(&b.repo)
}

/// The pull request text every slice of one export shares.
pub(super) struct PrText<'a> {
    pub(super) title: &'a str,
    pub(super) draft: bool,
    /// The repository's pull request template, when it has one.
    pub(super) template: Option<&'a str>,
    /// The caller's export metadata, kept between `sace-export-metadata` markers.
    pub(super) metadata: Option<&'a str>,
    /// Whether the slices form a stack (numbered titles and a navigation table).
    pub(super) stack: bool,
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
pub(super) fn publish_prs(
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
