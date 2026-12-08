//! What a JS test command loads from the checkout, found before the workspace is materialized.
//! Node and Vite resolve symlinks to real paths, so anything reached through a linked directory
//! would run from `repo_root`, ignoring the workspace and every edit in it.

use super::cache::{
    ClosureDigest, ModuleScans, is_js_ts_command, is_unindexed_module, is_unloaded, join_repo_path,
    load_closure_slice,
};
use super::{Materialization, TestRunSpec, package_root};
use sace_model::Snapshot;
use std::collections::BTreeSet;
use std::path::Path;

/// The files a delta workspace must hold as real files for its command. Empty when the command
/// does not say what it loads: the workspace then mirrors conservatively, by package manifest.
#[derive(Debug, Clone, Default)]
pub struct LoadSet {
    /// A file in each place the command names (a placeholder for a named directory): the
    /// packages around them are mirrored.
    pub anchors: BTreeSet<String>,
    /// The sources the command names and every module they import, directly or not.
    pub files: BTreeSet<String>,
    /// Why the command may load a file `files` lacks. The workspace then mirrors every source.
    pub unproven: Option<String>,
}

/// Fill `plan.load` for a delta run of a JS command; `load` reads containers by path from the
/// snapshot under test.
// @sace-calls module_closure
// @sace-calls is_unindexed_module
// @sace-calls is_unloaded
pub(super) fn plan_load_set(
    plan: &mut Materialization,
    repo_root: Option<&Path>,
    spec: &TestRunSpec,
    load: &dyn Fn(&BTreeSet<String>) -> Result<Snapshot, String>,
) -> Result<(), String> {
    let js = std::iter::once(&spec.command)
        .chain(&spec.args)
        .any(|word| is_js_ts_command(word));
    let Some(root) = repo_root.filter(|_| plan.delta && js) else {
        return Ok(());
    };
    let (anchors, mut named) = named_sources(root, spec, &plan.source_paths);
    if !named.iter().any(|path| is_test_file(path)) {
        // Which tests run is then the runner's choice: any in the projects the command names.
        let projects: Option<Vec<String>> = anchors
            .iter()
            .map(|anchor| {
                package_root(root, anchor)
                    .filter(|package| !package.is_empty())
                    .map(|package| format!("{package}/"))
            })
            .collect();
        let Some(projects) = projects.filter(|projects| !projects.is_empty()) else {
            return Ok(());
        };
        named.extend(
            plan.source_paths
                .iter()
                .filter(|path| projects.iter().any(|p| path.starts_with(p.as_str())))
                .cloned(),
        );
    }
    let mut scans = ModuleScans::default();
    let mut walk =
        |slice: &Snapshot| ClosureDigest::module_closure(slice, repo_root, &named, &mut scans);
    let slice = load_closure_slice(plan.snapshot.clone(), &plan.source_paths, load, |slice| {
        walk(slice).members
    })?;
    let closure = walk(&slice);
    let mut files: BTreeSet<String> = closure
        .members
        .iter()
        .filter_map(|id| slice.containers.get(id))
        .map(|c| c.path_meta.clone())
        .collect();
    let unindexed: Vec<String> = closure
        .disk_files
        .into_iter()
        .filter(|path| is_unindexed_module(path))
        .collect();
    let unproven = closure
        .unproven
        .or_else(|| closure.members.into_iter().find(|id| is_unloaded(id)))
        .or_else(|| Some(format!("unindexed_module:{}", unindexed.first()?)));
    if let Some(reason) = &unproven {
        let why = format!("load set not proven complete ({reason}): every source is mirrored");
        plan.note = Some(match plan.note.take() {
            Some(note) => format!("{note}; {why}"),
            None => why,
        });
    }
    files.extend(unindexed);
    files.extend(named);
    plan.load = LoadSet {
        anchors,
        files,
        unproven,
    };
    Ok(())
}

fn is_test_file(path: &str) -> bool {
    let name = path.rsplit_once('/').map_or(path, |(_, name)| name);
    name.contains(".test.") || name.contains(".spec.") || path.contains("__tests__/")
}

/// The anchors of the places `spec` names, and the sources at or below them.
fn named_sources(
    root: &Path,
    spec: &TestRunSpec,
    sources: &BTreeSet<String>,
) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut values: Vec<(Option<&str>, &str)> = Vec::new();
    let mut flag = None;
    for arg in &spec.args {
        if !arg.starts_with('-') {
            values.push((flag.take(), arg));
        } else if let Some((name, value)) = arg.split_once('=') {
            values.push((Some(name), value));
        } else {
            flag = Some(arg.as_str());
        }
    }
    let is_dir_flag = |flag: Option<&str>| matches!(flag, Some("--root" | "--dir" | "-r"));
    let mut bases = BTreeSet::from([String::new()]);
    for (flag, value) in &values {
        if matches!(flag, Some("--config" | "-c")) {
            bases.insert(
                value
                    .rsplit_once('/')
                    .map_or("", |(dir, _)| dir)
                    .to_string(),
            );
        } else if is_dir_flag(*flag) {
            bases.insert((*value).to_string());
        }
    }
    let cwd = spec.cwd.as_deref().unwrap_or("");
    bases.insert(cwd.to_string());
    let mut candidates: Vec<(String, bool)> = vec![(cwd.to_string(), true)];
    for (flag, value) in values {
        let relative = Path::new(value)
            .strip_prefix(root)
            .map_or_else(|_| value.to_string(), |p| p.to_string_lossy().into_owned())
            .replace('\\', "/");
        // A bare word is a name filter, not a directory.
        let may_be_dir = relative.contains('/') || is_dir_flag(flag);
        candidates.extend(
            bases
                .iter()
                .map(|base| (format!("{base}/{relative}"), may_be_dir)),
        );
    }
    let mut anchors = BTreeSet::new();
    let mut named = BTreeSet::new();
    for (candidate, may_be_dir) in candidates {
        let Some(path) = join_repo_path("", &candidate).filter(|p| !p.is_empty()) else {
            continue;
        };
        if sources.contains(&path) {
            named.insert(path.clone());
            anchors.insert(path);
            continue;
        }
        let prefix = format!("{path}/");
        let mut below = sources
            .range(prefix.clone()..)
            .take_while(|p| p.starts_with(&prefix))
            .peekable();
        if may_be_dir && below.peek().is_some() {
            named.extend(below.cloned());
            anchors.insert(format!("{prefix}_.ts"));
        }
    }
    (anchors, named)
}
