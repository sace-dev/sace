use super::LanguageAdapter;
use sace_model::{
    Container, ContainerId, Contract, DependencyEdge, Diagnostic, ProjectedContainer, Snapshot,
    SymbolId, SymbolVersion,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Trusted caller hints for [`LanguageAdapter::validate_scoped_with_hints`].
///
/// Defaults to the strictest, fail-closed setting (`direct_packages_only: false`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent boolean validation hints"
)]
pub struct ValidationHints {
    /// True ONLY when engine Phase 1 verified that every written symbol existed alive at the
    /// check base with an identical public face/contract, no container or order operations
    /// occurred, no derived writes were produced, and `to_check` contains no reverse-impacted
    /// dependents. Adapters may still fail closed to wider validation whenever language-specific
    /// semantics require it.
    pub direct_packages_only: bool,
    /// True when the caller only REPORTS the result as advisory diagnostics and the finished
    /// tx is validated again, without this flag, at commit (#281): interactive staging,
    /// `rebase_tx` and the one `validate_staged` check of a multi-step tool. Adapters may then
    /// narrow the check to what an interactive agent needs (e.g. skip reverse dependents of an
    /// edit invisible to other packages) instead of running the commit-time check on every
    /// keystroke. Never set for `commit` or `preview_tx` (#296): `would_commit` must predict
    /// the commit, so it runs the commit's full check.
    pub advisory: bool,
    /// The caller verified the base snapshot matches the clean checkout used by the
    /// adapter, and the checkout stays stable throughout validation.
    pub base_matches_checkout: bool,
    /// With `base_matches_checkout`, every container outside this set is unchanged
    /// relative to the checkout, including its projected bytes and path. Include
    /// deleted containers. If an old path cannot be represented by the overlay,
    /// leave this unset. `None` requires the full overlay.
    pub changed_containers: Option<BTreeSet<ContainerId>>,
    /// Git commit SHA (or opaque checkout baseline identifier) matching the clean checkout when
    /// `base_matches_checkout` is true. Checkout-backed adapters may safely key warm language
    /// server or checker pools on `(repo_root, base_git_sha)` and reuse one warm session across
    /// slices sharing the same baseline without risking cross-baseline cache poisoning.
    pub base_git_sha: Option<String>,
    /// True when the caller already verified for this checkout baseline that no untracked source
    /// files on disk collide with the snapshot, allowing checkout-backed adapters to skip
    /// repeating full-repository untracked-file scans on subsequent slices.
    pub untracked_verified: bool,
    /// When `Some(paths)`, the caller is computing pre-existing baseline diagnostics on an
    /// unmodified base snapshot for the given repo-relative untouched container paths that
    /// produced diagnostics during overlay validation (#317).
    ///
    /// Adapters that scope checks by package or target should ensure every path in `paths` is
    /// included in the checked scope and may safely memoize the baseline diagnostics by snapshot
    /// content and scope.
    pub baseline_paths: Option<BTreeSet<String>>,
    /// With `baseline_paths`, true when the overlay check included test targets so the adapter
    /// covers test targets in the baseline check as well (#317).
    pub include_test_targets: bool,
}

impl ValidationHints {
    /// The hints of an advisory (interactive, re-validated at commit) check.
    pub const ADVISORY: Self = Self {
        direct_packages_only: false,
        advisory: true,
        base_matches_checkout: false,
        changed_containers: None,
        base_git_sha: None,
        untracked_verified: false,
        baseline_paths: None,
        include_test_targets: false,
    };
}

/// Repository inputs needed in addition to local members and their existing references.
#[derive(Debug, Default)]
pub struct LocalAnalysis {
    /// Explicit paths or directory prefixes referenced by the symbol.
    pub paths: BTreeSet<String>,
    /// Unqualified or qualified declaration names referenced by the symbol.
    pub names: BTreeSet<String>,
}

/// Result of [`LanguageAdapter::analyze_symbol_with_doc`]: everything an adapter re-extracts from
/// ONE symbol's current body before `CommitEngine::stage_write` rehashes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolAnalysis {
    /// Outgoing dependency edges resolved against the symbol's container.
    pub refs: BTreeSet<DependencyEdge>,
    /// Public contract (face) of the new body.
    pub contract: Contract,
    /// Cleaned doc comment / docstring of the new body (`SymbolVersion::doc`). `None` keeps the
    /// stored doc (adapter does not report docs); `Some("")` clears it (doc comment removed).
    #[serde(default)]
    pub doc: Option<String>,
}

/// One `from_path -> to_path` request of [`LanguageAdapter::plan_move_containers`]. An adapter
/// may also accept a directory prefix as `from_path` and expand it to every container under it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerMoveRequest {
    pub from_path: String,
    pub to_path: String,
}

/// A new body for one existing symbol, part of a [`MovePlan`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolRewrite {
    pub symbol_id: SymbolId,
    pub body: String,
}

/// A container that moves from `from_path` to `to_path` (every live member moves with it).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerRename {
    pub from_path: String,
    pub to_path: String,
    /// New header / import lines of the moved container; `None` keeps the old ones.
    #[serde(default)]
    pub external_imports: Option<Vec<String>>,
    /// Members whose bodies change with the move (e.g. fully-qualified self references).
    #[serde(default)]
    pub symbol_rewrites: Vec<SymbolRewrite>,
}

/// A container that stays where it is but whose imports and / or bodies follow the move.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileRewrite {
    pub path: String,
    /// New header / import lines; `None` keeps the current ones.
    #[serde(default)]
    pub external_imports: Option<Vec<String>>,
    #[serde(default)]
    pub symbol_rewrites: Vec<SymbolRewrite>,
}

/// Advisory edit of a file that is NOT a container (templates, configs the adapter does not
/// import): reported, never staged.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalFileEdit {
    pub path: String,
    #[serde(default)]
    pub line: u32,
    #[serde(default)]
    pub before: String,
    #[serde(default)]
    pub after: String,
    #[serde(default)]
    pub reason: String,
}

/// A string built at runtime that may still name a moved declaration (not rewritable statically).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DynamicStringWarning {
    pub path: String,
    #[serde(default)]
    pub line: u32,
    #[serde(default)]
    pub snippet: String,
    #[serde(default)]
    pub reason: String,
}

/// A moved declaration whose old name may be persisted outside the code (database columns,
/// queued payloads, caches), so the move needs a data-level follow-up.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimePersistenceWarning {
    pub symbol: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub suggestion: String,
}

/// Result of [`LanguageAdapter::plan_move_containers`]: everything a bulk container move stages
/// (`container_renames`, `file_rewrites`) plus advisory reports the agent must review.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MovePlan {
    #[serde(default)]
    pub container_renames: Vec<ContainerRename>,
    #[serde(default)]
    pub file_rewrites: Vec<FileRewrite>,
    /// New display names for rewritten declarations whose names follow a file move.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub symbol_names: BTreeMap<SymbolId, String>,
    #[serde(default, alias = "blade_edits")]
    pub external_file_edits: Vec<ExternalFileEdit>,
    #[serde(default)]
    pub dynamic_string_warnings: Vec<DynamicStringWarning>,
    #[serde(default)]
    pub runtime_persistence_warnings: Vec<RuntimePersistenceWarning>,
}

/// Match a repo-relative suffix on component boundaries. A single `*` in the
/// last component matches any number of characters within that component.
pub fn matches_validation_auxiliary_file(path: &str, files: &[String]) -> bool {
    files.iter().any(|file| {
        let Some((prefix, suffix)) = file.split_once('*') else {
            return path == file
                || path
                    .strip_suffix(file)
                    .is_some_and(|before| before.ends_with('/'));
        };
        if suffix.contains(['/', '*']) {
            return false;
        }
        std::iter::once(path)
            .chain(path.match_indices('/').map(|(index, _)| &path[index + 1..]))
            .any(|candidate| {
                candidate
                    .strip_prefix(prefix)
                    .and_then(|rest| rest.strip_suffix(suffix))
                    .is_some_and(|matched| !matched.contains('/'))
            })
    })
}

/// Container `kind` of a synthetic validation input (see [`materialize_validation_inputs`]).
pub const VALIDATION_INPUT_KIND: &str = "validation_input";

/// Normalize a repo-relative path a validator reported
/// ([`LanguageAdapter::validation_referenced_paths`]): `\` becomes `/`, empty and `.` components
/// are dropped and `..` pops one component. `None` for an absolute path or one that escapes the
/// repository root, so a validator can never pull a file from outside the repo into its view.
pub fn normalize_validation_path(path: &str) -> Option<String> {
    let path = path.replace('\\', "/");
    if path.starts_with('/') || path.as_bytes().get(1) == Some(&b':') {
        return None;
    }
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// Materialize the `candidates` containers of `source` into `view` as compile-time validation
/// inputs. Each is projected through `project` (its OWN adapter, so a multi-symbol CSS / HTML /
/// JSON / Markdown container becomes its exact file text) and replaces whatever `view` held
/// under that container id with ONE synthetic `text` container (kind [`VALIDATION_INPUT_KIND`])
/// holding ONE live `verbatim_file` symbol whose body is the projected text (`sym_ver = 1`, so
/// closure slicing keeps it). A candidate that already is such an input is copied as is.
///
/// A candidate without a live symbol (a deleted file) is left out: the validator then reads its
/// own checkout and fails closed when the file is missing there too. A candidate that cannot be
/// projected yields a diagnostic instead, since validating against a stale on-disk copy would
/// be unsound.
pub fn materialize_validation_inputs(
    view: &mut Snapshot,
    source: &Snapshot,
    candidates: &[ContainerId],
    project: &dyn Fn(&ContainerId) -> Result<ProjectedContainer, String>,
) -> Vec<Diagnostic> {
    let mut diags = Vec::new();
    for cid in candidates {
        let Some(ctr) = source.containers.get(cid) else {
            continue;
        };
        let members: Vec<&SymbolVersion> = source
            .symbols
            .values()
            .filter(|sv| sv.container_id == *cid)
            .collect();
        if ctr.kind == VALIDATION_INPUT_KIND {
            view.containers.insert(cid.clone(), ctr.clone());
            view.symbols.extend(
                members
                    .into_iter()
                    .map(|sv| (sv.symbol_id.clone(), sv.clone())),
            );
            continue;
        }
        let Some(live) = members.iter().find(|sv| sv.alive) else {
            continue;
        };
        let text = project(cid).and_then(|projected| {
            let mut files = projected.files;
            match files.remove(&ctr.path_meta) {
                Some(text) => Ok(text),
                None if files.len() == 1 => files.into_values().next().ok_or_else(String::new),
                None => Err(format!("its projection has no file `{}`", ctr.path_meta)),
            }
        });
        let text = match text {
            Ok(text) => text,
            Err(e) => {
                diags.push(Diagnostic {
                    symbol_id: live.symbol_id.clone(),
                    line: 1,
                    message: format!(
                        "`{}` ({}) is read by the validator at compile time but could not be projected: {e} (fail-closed)",
                        ctr.path_meta, ctr.language
                    ),
                    suggestion: None,
                });
                continue;
            }
        };
        let sid = format!("{cid}::validation_input");
        view.symbols.retain(|_, sv| sv.container_id != *cid);
        let mut container = Container::new(
            cid.clone(),
            "text",
            VALIDATION_INPUT_KIND,
            ctr.path_meta.clone(),
            false,
        );
        container.members = vec![sid.clone()];
        container.rehash();
        let mut sv = SymbolVersion {
            symbol_id: sid.clone(),
            alive: true,
            language: "text".into(),
            kind: "verbatim_file".into(),
            display_name: ctr.path_meta.clone(),
            namespace: "value".into(),
            container_id: cid.clone(),
            parent_id: None,
            visibility: "private".into(),
            body: text,
            doc: String::new(),
            contract: Contract::new("text", ""),
            refs: BTreeSet::new(),
            order_rank: 0,
            body_hash: String::new(),
            version_hash: String::new(),
            body_commit: String::new(),
            meta_commit: String::new(),
            last_commit: String::new(),
            sym_ver: 1,
            source_line: None,
        };
        sv.rehash();
        view.containers.insert(cid.clone(), container);
        view.symbols.insert(sid, sv);
    }
    diags
}

/// Add to `view` (what `validator` checks `ids` against) every container of `source` that
/// `eligible` admits and that `validator` reads at compile time
/// ([`LanguageAdapter::validation_referenced_paths`] over `view`, e.g. Rust `include_str!`
/// targets), each projected through `project` by [`materialize_validation_inputs`]. The one
/// implementation behind the router (files of other routes) and wrapping adapters such as the
/// Markdown overlay (files the router never sees). `validator` is asked only when some
/// container is eligible, so a single-language snapshot never pays a sidecar round trip.
pub fn inject_referenced_validation_inputs(
    view: &mut std::borrow::Cow<'_, Snapshot>,
    source: &Snapshot,
    validator: &dyn LanguageAdapter,
    ids: &BTreeSet<SymbolId>,
    eligible: impl Fn(&Container) -> bool,
    project: &dyn Fn(&ContainerId) -> Result<ProjectedContainer, String>,
) -> Vec<Diagnostic> {
    let eligible: Vec<(&ContainerId, &str)> = source
        .containers
        .iter()
        .filter(|(_, container)| eligible(container))
        .map(|(id, container)| (id, container.path_meta.as_str()))
        .collect();
    if eligible.is_empty() {
        return Vec::new();
    }
    let referenced: BTreeSet<String> = validator
        .validation_referenced_paths(view, ids)
        .iter()
        .filter_map(|path| normalize_validation_path(path))
        .collect();
    let candidates: Vec<ContainerId> = eligible
        .into_iter()
        .filter(|(_, path)| referenced.contains(*path))
        .map(|(id, _)| id.clone())
        .collect();
    if candidates.is_empty() {
        return Vec::new();
    }
    materialize_validation_inputs(view.to_mut(), source, &candidates, project)
}

/// Plan a verbatim relocation: every container `moves` names (an exact path, or each container
/// under a directory prefix) moves to its new path with its header, member bodies and symbol ids
/// unchanged, and nothing that refers to it is rewritten. `move_containers` uses it for
/// `raw: true` (any language), and adapters whose files hold no path-dependent content (plain
/// text) plan every move with it. `accept` vets each moved container and its destination, e.g.
/// its language or whether the adapter selects the new path.
///
/// Fails closed on an empty `moves`, an unsafe or empty path (absolute, `..`, NUL, empty or `.`
/// segments), a source with no container at or under it, a move onto itself, a container moved
/// twice, duplicate destinations, a destination that already holds a container, and a final
/// layout where one container path is a directory prefix of another.
///
/// # Errors
/// A message naming the offending move.
pub fn plan_verbatim_moves<'a>(
    containers: impl IntoIterator<Item = &'a Container>,
    moves: &[ContainerMoveRequest],
    accept: &dyn Fn(&Container, &str) -> Result<(), String>,
) -> Result<MovePlan, String> {
    if moves.is_empty() {
        return Err("plan_move_containers: `moves` is empty".into());
    }
    let normalize = |raw: &str| -> Result<String, String> {
        let trimmed = raw.trim();
        let path = trimmed.strip_prefix("./").unwrap_or(trimmed);
        let path = path.strip_suffix('/').unwrap_or(path);
        crate::validate_container_path(path)
            .map_err(|e| format!("invalid move path `{raw}`: {e}"))?;
        Ok(path.to_owned())
    };
    let by_path: BTreeMap<&str, &Container> = containers
        .into_iter()
        .map(|c| (c.path_meta.as_str(), c))
        .collect();
    let mut renames: BTreeMap<String, String> = BTreeMap::new();
    let mut destinations: BTreeSet<String> = BTreeSet::new();
    for request in moves {
        let from = normalize(&request.from_path)?;
        let to = normalize(&request.to_path)?;
        let expanded: Vec<(&Container, String)> = if let Some(found) = by_path.get(from.as_str()) {
            vec![(*found, to)]
        } else {
            let prefix = format!("{from}/");
            by_path
                .range(prefix.as_str()..)
                .take_while(|(path, _)| path.starts_with(&prefix))
                .filter_map(|(path, found)| {
                    path.strip_prefix(&prefix)
                        .map(|tail| (*found, format!("{to}/{tail}")))
                })
                .collect()
        };
        if expanded.is_empty() {
            return Err(format!("no container at or under `{from}`"));
        }
        for (container, dest) in expanded {
            let source = &container.path_meta;
            if *source == dest {
                return Err(format!("cannot move `{source}` onto itself"));
            }
            accept(container, &dest)?;
            if by_path.contains_key(dest.as_str()) {
                return Err(format!(
                    "`{source}` -> `{dest}`: a container already exists at the target path"
                ));
            }
            if !destinations.insert(dest.clone()) {
                return Err(format!("duplicate move destination `{dest}`"));
            }
            if renames.insert(source.clone(), dest).is_some() {
                return Err(format!("container `{source}` is moved twice"));
            }
        }
    }
    let mut final_paths: BTreeSet<&str> = by_path
        .keys()
        .copied()
        .filter(|path| !renames.contains_key(*path))
        .collect();
    final_paths.extend(renames.values().map(String::as_str));
    for &path in &final_paths {
        let mut cursor = path;
        while let Some((parent, _)) = cursor.rsplit_once('/') {
            if final_paths.contains(parent) {
                return Err(format!("path `{path}` collides with container `{parent}`"));
            }
            cursor = parent;
        }
    }
    Ok(MovePlan {
        container_renames: renames
            .into_iter()
            .map(|(from_path, to_path)| ContainerRename {
                from_path,
                to_path,
                external_imports: None,
                symbol_rewrites: Vec::new(),
            })
            .collect(),
        ..MovePlan::default()
    })
}
