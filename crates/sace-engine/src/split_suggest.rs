//! Pure, language-agnostic container split planner (`suggest_split`).
//!
//! Operates strictly on [`Snapshot`] symbol/container graphs, resolved [`DependencyEdge`]s,
//! structural `parent_id` nesting, and an injected [`TestClassifier`] with deterministic
//! `BTreeMap`/`BTreeSet` ordering:
//!
//! 1. Groups every live symbol under its top-level root in the container so structural
//!    enclosures (types, implementations, modules, classes) and their members never split apart.
//! 2. By default (`SplitOptions::include_fragments == false`), suppresses standalone parser
//!    fragments (import declarations, whitespace/comment/trivia glue, blank-body and unreferenced
//!    anonymous synthetic nodes) from forming standalone clusters (`omitted_fragments`).
//! 3. Separates test groups (recognized by `test_classifier`) into an optional `"tests"` cluster.
//! 4. Computes deterministic connected components over production groups via intra-container edges.
//! 5. Names each cluster from its anchor symbol as a deduplicated lowercase `snake_case` slug.
//! 6. Associates suppressed imports with the single cluster referencing them (`associated_imports`)
//!    or places multi-cluster / unattributed imports into `shared_imports`.
//! 7. Reports cross-cluster symbol references (`cross_cluster_exports`).

mod fragments;

use self::fragments::{associate_imports, partition_container_roots};

use crate::bloat_guard::{container_line_count, line_count};
use crate::policy::TestClassifier;
use sace_model::{ContainerId, EdgeKind, Snapshot, SymbolId, SymbolVersion};
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// Configuration options controlling [`suggest_split_with_options`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SplitOptions {
    /// When `true`, include standalone import and trivia/synthetic fragments as clusters
    /// (legacy raw mode). Defaults to `false` (suppress parser fragments, associate imports).
    #[serde(default)]
    pub include_fragments: bool,
}

/// Suggested cohesive split of one container into tests and production clusters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SplitSuggestion {
    pub container_id: ContainerId,
    pub path: String,
    pub total_lines: usize,
    pub test_cluster: Option<SplitCluster>,
    pub clusters: Vec<SplitCluster>,
    pub cross_cluster_exports: Vec<SplitBoundarySymbol>,
    /// Container-level import symbols used by multiple clusters (or not attributable to one cluster).
    #[serde(default)]
    pub shared_imports: Vec<SymbolId>,
    /// Number of standalone parser fragments (imports, whitespace/comment/trivia glue, empty
    /// synthetic nodes) suppressed from forming standalone clusters.
    #[serde(default)]
    pub omitted_fragments: usize,
}

/// One proposed cohesive sub-module in a [`SplitSuggestion`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SplitCluster {
    pub suggested_name: String,
    pub line_count: usize,
    pub symbol_ids: Vec<SymbolId>,
    pub symbols: Vec<String>,
    pub internal_edges: usize,
    pub external_callers: Vec<SymbolId>,
    /// Import symbols from the container that are referenced by this cluster (or whose imported
    /// identifiers are used exclusively by this cluster).
    #[serde(default)]
    pub associated_imports: Vec<SymbolId>,
}

/// A symbol in one suggested cluster referenced by at least one other cluster in the split.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SplitBoundarySymbol {
    pub symbol_id: SymbolId,
    pub name: String,
    pub from_cluster: String,
    pub referenced_by_clusters: Vec<String>,
}

/// Plan a cohesive, deterministic split for `container_id` within `snapshot` using default
/// [`SplitOptions`] (suppresses standalone parser fragments and associates imports with clusters).
///
/// # Errors
/// Returns an error if `container_id` does not exist in `snapshot.containers`.
pub fn suggest_split(
    snapshot: &Snapshot,
    container_id: &str,
    test_classifier: TestClassifier,
) -> Result<SplitSuggestion, String> {
    suggest_split_with_options(
        snapshot,
        container_id,
        test_classifier,
        SplitOptions::default(),
    )
}

/// Plan a cohesive, deterministic split for `container_id` within `snapshot` with explicit
/// [`SplitOptions`].
///
/// # Errors
/// Returns an error if `container_id` does not exist in `snapshot.containers`.
pub fn suggest_split_with_options(
    snapshot: &Snapshot,
    container_id: &str,
    test_classifier: TestClassifier,
    options: SplitOptions,
) -> Result<SplitSuggestion, String> {
    let container = snapshot
        .containers
        .get(container_id)
        .ok_or_else(|| format!("container not found: {container_id}"))?;
    let path = container.path_meta.clone();
    let total_lines = container_line_count(snapshot, container_id);

    let container_syms: BTreeMap<&str, &SymbolVersion> = snapshot
        .live_symbols()
        .filter(|(_, sv)| sv.container_id == container_id)
        .map(|(sid, sv)| (sid.as_str(), sv))
        .collect();
    if container_syms.is_empty() {
        return Ok(SplitSuggestion {
            container_id: container_id.to_owned(),
            path,
            total_lines,
            test_cluster: None,
            clusters: Vec::new(),
            cross_cluster_exports: Vec::new(),
            shared_imports: Vec::new(),
            omitted_fragments: 0,
        });
    }

    let mut root_of: BTreeMap<&str, &str> = BTreeMap::new();
    let mut group_members: BTreeMap<&str, Vec<&SymbolVersion>> = BTreeMap::new();
    for (&sid, &sv) in &container_syms {
        let root = resolve_top_level_root(&container_syms, sid);
        root_of.insert(sid, root);
        group_members.entry(root).or_default().push(sv);
    }
    for members in group_members.values_mut() {
        members.sort_by(|a, b| (a.order_rank, &a.symbol_id).cmp(&(b.order_rank, &b.symbol_id)));
    }

    let external_callers_by_sym = collect_external_callers(snapshot, container_id, &container_syms);
    let mut intra_edges: BTreeSet<(&str, &str)> = BTreeSet::new();
    for (&src_id, &sv) in &container_syms {
        for dst_id in intra_container_targets(sv, &container_syms) {
            if src_id != dst_id {
                intra_edges.insert((src_id, dst_id));
            }
        }
    }

    // @sace-calls partition_container_roots
    // @sace-calls associate_imports
    let part = partition_container_roots(
        &group_members,
        &root_of,
        &intra_edges,
        &external_callers_by_sym,
        &path,
        test_classifier,
        options.include_fragments,
    );
    let omitted_fragments = part.imports.len().saturating_add(part.fragments.len());

    let prod_adj = build_prod_adjacency(&part.prod, &root_of, &intra_edges);

    let mut test_cluster = if part.tests.is_empty() {
        None
    } else {
        let syms = collect_cluster_symbols(&part.tests, &group_members);
        Some(build_cluster(
            "tests".to_owned(),
            &syms,
            &intra_edges,
            &external_callers_by_sym,
        ))
    };

    let mut components = connected_components(&part.prod, &prod_adj, &container_syms);
    components.sort_by(|a, b| {
        component_sort_key(a, &container_syms).cmp(&component_sort_key(b, &container_syms))
    });

    let mut taken_names: BTreeSet<String> = BTreeSet::new();
    if test_cluster.is_some() {
        taken_names.insert("tests".to_owned());
    }
    let mut clusters = Vec::with_capacity(components.len());
    for comp in &components {
        let anchor = pick_anchor_root(comp, &prod_adj, &container_syms);
        let base_slug = container_syms.get(anchor).map_or_else(
            || "cluster".to_owned(),
            |sv| to_snake_slug(&sv.display_name),
        );
        let suggested_name = deduplicate_name(&base_slug, &mut taken_names);
        let syms = collect_cluster_symbols(comp, &group_members);
        clusters.push(build_cluster(
            suggested_name,
            &syms,
            &intra_edges,
            &external_callers_by_sym,
        ));
    }

    let shared_imports = if part.imports.is_empty() {
        Vec::new()
    } else {
        associate_imports(
            &part.imports,
            &group_members,
            &root_of,
            &container_syms,
            &intra_edges,
            test_cluster.as_mut(),
            &mut clusters,
        )
    };
    let cross_cluster_exports = compute_cross_cluster_exports(
        test_cluster.as_ref(),
        &clusters,
        &container_syms,
        &intra_edges,
    );

    Ok(SplitSuggestion {
        container_id: container_id.to_owned(),
        path,
        total_lines,
        test_cluster,
        clusters,
        cross_cluster_exports,
        shared_imports,
        omitted_fragments,
    })
}

/// Walk `parent_id` upward while staying inside `container_syms`, guarding against cycles.
fn resolve_top_level_root<'a>(
    container_syms: &BTreeMap<&'a str, &'a SymbolVersion>,
    start: &'a str,
) -> &'a str {
    let mut current = start;
    let mut path: Vec<&'a str> = vec![current];
    while let Some(parent) = container_syms
        .get(current)
        .and_then(|sv| sv.parent_id.as_deref())
    {
        let Some((&parent_key, _)) = container_syms.get_key_value(parent) else {
            break;
        };
        if let Some(cycle_start) = path.iter().position(|&id| id == parent_key) {
            return path
                .get(cycle_start..)
                .and_then(|cycle| cycle.iter().copied().min())
                .unwrap_or(parent_key);
        }
        path.push(parent_key);
        current = parent_key;
    }
    current
}

/// Resolved intra-container targets referenced by `sv` (`refs` excluding `Unresolved`, plus `parent_id`).
fn intra_container_targets<'a>(
    sv: &'a SymbolVersion,
    container_syms: &BTreeMap<&'a str, &'a SymbolVersion>,
) -> Vec<&'a str> {
    let mut targets = Vec::new();
    for edge in &sv.refs {
        if edge.kind != EdgeKind::Unresolved
            && let Some((&key, _)) = container_syms.get_key_value(edge.to.as_str())
        {
            targets.push(key);
        }
    }
    if let Some(parent) = sv.parent_id.as_deref()
        && let Some((&key, _)) = container_syms.get_key_value(parent)
    {
        targets.push(key);
    }
    targets
}

/// Map each symbol id in `container_syms` to the sorted set of external callers referencing it.
fn collect_external_callers<'a>(
    snapshot: &'a Snapshot,
    container_id: &str,
    container_syms: &BTreeMap<&str, &SymbolVersion>,
) -> BTreeMap<&'a str, BTreeSet<&'a str>> {
    let mut callers: BTreeMap<&'a str, BTreeSet<&'a str>> = BTreeMap::new();
    for (caller_id, caller_sv) in snapshot.live_symbols() {
        if caller_sv.container_id == container_id {
            continue;
        }
        for edge in &caller_sv.refs {
            if edge.kind != EdgeKind::Unresolved && container_syms.contains_key(edge.to.as_str()) {
                callers
                    .entry(edge.to.as_str())
                    .or_default()
                    .insert(caller_id.as_str());
            }
        }
        if let Some(parent) = caller_sv.parent_id.as_deref()
            && container_syms.contains_key(parent)
        {
            callers
                .entry(parent)
                .or_default()
                .insert(caller_id.as_str());
        }
    }
    callers
}

/// Deterministic BFS connected components over `prod_roots` and `prod_adj`.
fn build_prod_adjacency<'a>(
    prod_roots: &BTreeSet<&'a str>,
    root_of: &BTreeMap<&'a str, &'a str>,
    intra_edges: &BTreeSet<(&'a str, &'a str)>,
) -> BTreeMap<&'a str, BTreeSet<&'a str>> {
    let mut prod_adj: BTreeMap<&'a str, BTreeSet<&'a str>> =
        prod_roots.iter().map(|&r| (r, BTreeSet::new())).collect();
    for &(src_id, dst_id) in intra_edges {
        if let (Some(&sr), Some(&dr)) = (root_of.get(src_id), root_of.get(dst_id))
            && sr != dr
            && prod_roots.contains(sr)
            && prod_roots.contains(dr)
        {
            if let Some(n) = prod_adj.get_mut(sr) {
                n.insert(dr);
            }
            if let Some(n) = prod_adj.get_mut(dr) {
                n.insert(sr);
            }
        }
    }
    prod_adj
}

fn connected_components<'a>(
    prod_roots: &BTreeSet<&'a str>,
    prod_adj: &BTreeMap<&'a str, BTreeSet<&'a str>>,
    container_syms: &BTreeMap<&'a str, &'a SymbolVersion>,
) -> Vec<BTreeSet<&'a str>> {
    let mut ordered: Vec<&'a str> = prod_roots.iter().copied().collect();
    ordered.sort_by(|&a, &b| {
        let key_a = container_syms
            .get(a)
            .map_or((u64::MAX, a), |sv| (sv.order_rank, a));
        let key_b = container_syms
            .get(b)
            .map_or((u64::MAX, b), |sv| (sv.order_rank, b));
        key_a.cmp(&key_b)
    });

    let mut visited: BTreeSet<&'a str> = BTreeSet::new();
    let mut components = Vec::new();
    for root in ordered {
        if !visited.insert(root) {
            continue;
        }
        let mut comp = BTreeSet::new();
        let mut queue = VecDeque::new();
        comp.insert(root);
        queue.push_back(root);
        while let Some(node) = queue.pop_front() {
            if let Some(neighbors) = prod_adj.get(node) {
                for &next in neighbors {
                    if visited.insert(next) {
                        comp.insert(next);
                        queue.push_back(next);
                    }
                }
            }
        }
        components.push(comp);
    }
    components
}

fn component_sort_key<'a>(
    comp: &BTreeSet<&'a str>,
    container_syms: &BTreeMap<&'a str, &'a SymbolVersion>,
) -> (u64, &'a str) {
    comp.iter()
        .map(|&root| {
            let rank = container_syms
                .get(root)
                .map_or(u64::MAX, |sv| sv.order_rank);
            (rank, root)
        })
        .min()
        .unwrap_or((u64::MAX, ""))
}

/// Choose the anchor root of a component: highest undirected root degree, tie-broken by
/// lowest `(order_rank, symbol_id)`.
fn pick_anchor_root<'a>(
    comp: &BTreeSet<&'a str>,
    prod_adj: &BTreeMap<&'a str, BTreeSet<&'a str>>,
    container_syms: &BTreeMap<&'a str, &'a SymbolVersion>,
) -> &'a str {
    comp.iter()
        .copied()
        .max_by_key(|&root| {
            let degree = prod_adj.get(root).map_or(0, BTreeSet::len);
            let rank = container_syms
                .get(root)
                .map_or(u64::MAX, |sv| sv.order_rank);
            (degree, Reverse((rank, root)))
        })
        .unwrap_or("")
}

fn collect_cluster_symbols<'a>(
    roots: &BTreeSet<&'a str>,
    group_members: &BTreeMap<&'a str, Vec<&'a SymbolVersion>>,
) -> Vec<&'a SymbolVersion> {
    let mut syms = Vec::new();
    for &root in roots {
        if let Some(members) = group_members.get(root) {
            syms.extend(members.iter().copied());
        }
    }
    syms.sort_by(|a, b| (a.order_rank, &a.symbol_id).cmp(&(b.order_rank, &b.symbol_id)));
    syms
}

fn build_cluster(
    suggested_name: String,
    syms: &[&SymbolVersion],
    intra_edges: &BTreeSet<(&str, &str)>,
    external_callers_by_sym: &BTreeMap<&str, BTreeSet<&str>>,
) -> SplitCluster {
    let member_set: BTreeSet<&str> = syms.iter().map(|sv| sv.symbol_id.as_str()).collect();
    let line_count = syms
        .iter()
        .fold(0usize, |acc, sv| acc.saturating_add(line_count(&sv.body)));
    let symbol_ids: Vec<SymbolId> = syms.iter().map(|sv| sv.symbol_id.clone()).collect();
    let symbols: Vec<String> = syms.iter().map(|sv| sv.display_name.clone()).collect();
    let internal_edges = intra_edges
        .iter()
        .filter(|(from, to)| member_set.contains(from) && member_set.contains(to))
        .count();
    let mut ext_callers: BTreeSet<&str> = BTreeSet::new();
    for sv in syms {
        if let Some(callers) = external_callers_by_sym.get(sv.symbol_id.as_str()) {
            ext_callers.extend(callers.iter().copied());
        }
    }
    let external_callers: Vec<SymbolId> = ext_callers.into_iter().map(str::to_owned).collect();
    SplitCluster {
        suggested_name,
        line_count,
        symbol_ids,
        symbols,
        internal_edges,
        external_callers,
        associated_imports: Vec::new(),
    }
}

fn compute_cross_cluster_exports(
    test_cluster: Option<&SplitCluster>,
    clusters: &[SplitCluster],
    container_syms: &BTreeMap<&str, &SymbolVersion>,
    intra_edges: &BTreeSet<(&str, &str)>,
) -> Vec<SplitBoundarySymbol> {
    let mut cluster_of: BTreeMap<&str, &str> = BTreeMap::new();
    if let Some(tc) = test_cluster {
        for sid in &tc.symbol_ids {
            cluster_of.insert(sid.as_str(), tc.suggested_name.as_str());
        }
    }
    for cluster in clusters {
        for sid in &cluster.symbol_ids {
            cluster_of.insert(sid.as_str(), cluster.suggested_name.as_str());
        }
    }

    let mut referenced_by: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for &(src_id, dst_id) in intra_edges {
        let (Some(&src_cluster), Some(&dst_cluster)) =
            (cluster_of.get(src_id), cluster_of.get(dst_id))
        else {
            continue;
        };
        if src_cluster != dst_cluster {
            referenced_by.entry(dst_id).or_default().insert(src_cluster);
        }
    }

    let mut exports: Vec<(u64, SplitBoundarySymbol)> = referenced_by
        .into_iter()
        .filter_map(|(dst_id, ref_clusters)| {
            let sv = container_syms.get(dst_id)?;
            let from_cluster = cluster_of.get(dst_id)?;
            Some((
                sv.order_rank,
                SplitBoundarySymbol {
                    symbol_id: dst_id.to_owned(),
                    name: sv.display_name.clone(),
                    from_cluster: (*from_cluster).to_owned(),
                    referenced_by_clusters: ref_clusters.into_iter().map(str::to_owned).collect(),
                },
            ))
        })
        .collect();
    exports
        .sort_by(|(rank_a, a), (rank_b, b)| (*rank_a, &a.symbol_id).cmp(&(*rank_b, &b.symbol_id)));
    exports.into_iter().map(|(_, item)| item).collect()
}

/// Convert any symbol display name into a deterministic lowercase `snake_case` module slug.
#[must_use]
pub(crate) fn to_snake_slug(name: &str) -> String {
    let chars: Vec<char> = name.chars().collect();
    let mut out = String::with_capacity(name.len() + 4);
    let mut prev_sep = true;
    for (idx, &ch) in chars.iter().enumerate() {
        if !ch.is_ascii_alphanumeric() {
            if !prev_sep {
                out.push('_');
                prev_sep = true;
            }
            continue;
        }
        if ch.is_ascii_uppercase() {
            let prev_lower_or_digit = idx > 0
                && chars
                    .get(idx - 1)
                    .is_some_and(|p| p.is_ascii_lowercase() || p.is_ascii_digit());
            let next_lower = chars.get(idx + 1).is_some_and(char::is_ascii_lowercase);
            let prev_upper = idx > 0 && chars.get(idx - 1).is_some_and(char::is_ascii_uppercase);
            if !prev_sep && (prev_lower_or_digit || (prev_upper && next_lower)) {
                out.push('_');
            }
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
        prev_sep = false;
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        "cluster".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn deduplicate_name(base: &str, taken: &mut BTreeSet<String>) -> String {
    if taken.insert(base.to_owned()) {
        return base.to_owned();
    }
    let mut suffix = 2usize;
    loop {
        let candidate = format!("{base}_{suffix}");
        if taken.insert(candidate.clone()) {
            return candidate;
        }
        suffix = suffix.saturating_add(1);
    }
}

#[cfg(test)]
mod tests;
