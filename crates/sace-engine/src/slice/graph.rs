// Edit dependency graph, closure, mixed snapshots, and auto-grouping —
// `proofs/SACE/Slice.lean::{slice_closure_preserves_valid, stacked_slices_reconstruct_target}`

use super::{SliceError, changed_symbols, container_meta_eq};
use crate::store::ObjectStore;
use sace_model::{CommitId, Container, ContainerId, Snapshot, SymbolId, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};

/// Edit units of a `base..target` diff with their slicing dependencies.
#[derive(Debug, Clone, Default)]
pub struct EditGraph {
    /// Changed symbols (the edit units).
    pub edits: BTreeSet<SymbolId>,
    /// `deps[x]` = edits that MUST be applied with or before `x`.
    pub deps: BTreeMap<SymbolId, BTreeSet<SymbolId>>,
    /// Container each edit belongs to (target container if present, else base).
    pub container_of: BTreeMap<SymbolId, ContainerId>,
}

fn sym_refs(sv: &SymbolVersion) -> BTreeSet<SymbolId> {
    let mut out = sv.resolved_deps();
    if let Some(p) = &sv.parent_id {
        out.insert(p.clone());
    }
    out
}

/// Build the edit dependency graph (`Clo` constructors in `Slice.lean`):
/// - forward: applied `x` (live in target) references edited `y` → `y` first;
/// - deletion / contract change: applying `y` deletes it or changes its contract, and edited `x`
///   references `y` in base → `x` must land with or before `y` (SCCs share a slice).
pub fn edit_graph(base: &Snapshot, target: &Snapshot) -> EditGraph {
    let edits = changed_symbols(base, target);
    let mut deps: BTreeMap<SymbolId, BTreeSet<SymbolId>> =
        edits.iter().map(|e| (e.clone(), BTreeSet::new())).collect();
    let mut container_of = BTreeMap::new();
    let mut base_rev: BTreeMap<SymbolId, Vec<SymbolId>> = BTreeMap::new();
    for e in &edits {
        let cid = target
            .symbols
            .get(e)
            .or_else(|| base.symbols.get(e))
            .map(|sv| sv.container_id.clone())
            .unwrap_or_default();
        container_of.insert(e.clone(), cid);
        if let Some(t) = target.symbols.get(e).filter(|t| t.alive) {
            for y in sym_refs(t) {
                if edits.contains(&y) && &y != e {
                    deps.entry(e.clone()).or_default().insert(y);
                }
            }
        }
        if let Some(bx) = base.symbols.get(e).filter(|s| s.alive) {
            for y in sym_refs(bx) {
                if edits.contains(&y) && &y != e {
                    base_rev.entry(y).or_default().push(e.clone());
                }
            }
        }
    }
    for y in &edits {
        let b = base.symbols.get(y).filter(|s| s.alive);
        let t = target.symbols.get(y).filter(|s| s.alive);
        let face_broken = match (b, t) {
            (Some(_), None) => true,
            (Some(b), Some(t)) => b.face() != t.face(),
            _ => false,
        };
        if !face_broken {
            continue;
        }
        if let Some(callers) = base_rev.get(y) {
            deps.entry(y.clone())
                .or_default()
                .extend(callers.iter().cloned());
        }
    }
    EditGraph {
        edits,
        deps,
        container_of,
    }
}

/// Reflexive-transitive dependency closure of `seed` (inductive `Clo`, arbitrary depth).
pub fn dependency_closure(graph: &EditGraph, seed: &BTreeSet<SymbolId>) -> BTreeSet<SymbolId> {
    let mut out: BTreeSet<SymbolId> = seed
        .iter()
        .filter(|s| graph.edits.contains(*s))
        .cloned()
        .collect();
    let mut frontier: Vec<SymbolId> = out.iter().cloned().collect();
    while let Some(x) = frontier.pop() {
        if let Some(ds) = graph.deps.get(&x) {
            for d in ds {
                if out.insert(d.clone()) {
                    frontier.push(d.clone());
                }
            }
        }
    }
    out
}

/// `Closed` predicate from `Slice.lean`: every applied edit's deps are applied.
pub fn is_dependency_closed(graph: &EditGraph, applied: &BTreeSet<SymbolId>) -> bool {
    applied.iter().all(|x| {
        graph.edits.contains(x)
            && graph
                .deps
                .get(x)
                .is_none_or(|ds| ds.iter().all(|d| applied.contains(d)))
    })
}

/// Project just the selected branch-tip symbols, their dependency closure and their containers.
pub fn select_pr_snapshot(
    store: &dyn ObjectStore,
    base_commit: &str,
    target_commit: &str,
    base: &Snapshot,
    target: &Snapshot,
    selection: PrSelection<'_>,
) -> Result<Snapshot, SliceError> {
    let ahead = pr_commits(store, base_commit, target_commit)?;
    let mut selected = BTreeSet::new();
    match selection {
        PrSelection::Commits(ids) => {
            for id in ids {
                if !ahead.contains(id) {
                    return Err(SliceError::Invalid(format!(
                        "commit `{id}` is outside the PR's base..target history"
                    )));
                }
                selected.insert(id.clone());
            }
        }
        PrSelection::Agent(agent) => {
            for id in ahead {
                if store.get_commit(&id)?.agent_id == agent {
                    selected.insert(id);
                }
            }
        }
    }
    if selected.is_empty() {
        return Err(SliceError::Invalid(
            "no commits match the PR selection".into(),
        ));
    }

    let mut seeds = BTreeSet::new();
    let mut containers = BTreeSet::new();
    for id in selected {
        let (symbols, metadata) = pr_commit_edits(store, &id)?;
        seeds.extend(symbols);
        containers.extend(metadata);
    }
    let graph = edit_graph(base, target);
    let applied = dependency_closure(&graph, &seeds);
    for id in &applied {
        for symbol in [base.symbols.get(id), target.symbols.get(id)]
            .into_iter()
            .flatten()
        {
            containers.insert(symbol.container_id.clone());
        }
    }

    let mut mixed = build_mixed_snapshot(base, target, &graph, &applied);
    // The ordinary stack planner carries metadata-only changes forward. A selective export
    // carries them only if selected, or needed by a symbol edit in the closure.
    mixed
        .containers
        .retain(|id, _| containers.contains(id) || base.containers.contains_key(id));
    for (id, container) in &base.containers {
        if !containers.contains(id) {
            mixed.containers.insert(id.clone(), container.clone());
        }
    }
    let present: BTreeSet<_> = mixed.containers.keys().cloned().collect();
    for container in mixed.containers.values_mut() {
        let before = container.dep_order.len();
        container
            .dep_order
            .retain(|dep| present.contains(&dep.container_id));
        if container.dep_order.len() != before {
            container.rehash();
        }
    }
    mixed.compute_id();
    Ok(mixed)
}

/// The edits introduced by a commit. A merge contributes only changes that differ from
/// every parent, since the history walk visits the merged commits independently.
pub fn pr_commit_edits(
    store: &dyn ObjectStore,
    id: &str,
) -> Result<(BTreeSet<SymbolId>, BTreeSet<ContainerId>), SliceError> {
    let commit = store.get_commit(id)?;
    let after = store.get_snapshot(&commit.snapshot_id)?;
    let Some((first, rest)) = commit.parents.split_first() else {
        return Ok((BTreeSet::new(), BTreeSet::new()));
    };
    let diff = |parent: &str| -> Result<_, SliceError> {
        let before = store.get_snapshot(&store.get_commit(parent)?.snapshot_id)?;
        let containers = before
            .containers
            .keys()
            .chain(after.containers.keys())
            .filter(
                |id| match (before.containers.get(*id), after.containers.get(*id)) {
                    (Some(a), Some(b)) => !container_meta_eq(a, b),
                    _ => true,
                },
            )
            .cloned()
            .collect::<BTreeSet<_>>();
        Ok((changed_symbols(&before, &after), containers))
    };
    let (mut symbols, mut containers) = diff(first)?;
    for parent in rest {
        let (parent_symbols, parent_containers) = diff(parent)?;
        symbols.retain(|id| parent_symbols.contains(id));
        containers.retain(|id| parent_containers.contains(id));
    }
    Ok((symbols, containers))
}

/// Select commits reachable from the target but absent from the base's history.
pub fn pr_commits(
    store: &dyn ObjectStore,
    base_commit: &str,
    target_commit: &str,
) -> Result<BTreeSet<CommitId>, SliceError> {
    let base = store.ancestors(base_commit)?;
    let target = store.ancestors(target_commit)?;
    Ok(target.difference(&base).cloned().collect())
}

/// Select branch-tip edits by the commits that touched their symbols.
#[derive(Debug, Clone, Copy)]
pub enum PrSelection<'a> {
    Commits(&'a [CommitId]),
    Agent(&'a str),
}

/// Intermediate snapshot `mixed(base, target, applied)`: applied edits take their target record,
/// everything else keeps its base record; containers follow their members.
pub fn build_mixed_snapshot(
    base: &Snapshot,
    target: &Snapshot,
    graph: &EditGraph,
    applied: &BTreeSet<SymbolId>,
) -> Snapshot {
    if graph.edits.is_subset(applied) {
        // Preserve target records verbatim, including provenance.
        return target.clone();
    }
    let mut snapshot = base.clone();
    apply_slice_symbols(&mut snapshot.symbols, target, applied);
    snapshot.containers = mixed_containers(base, target, graph, applied, &snapshot.symbols);
    snapshot.compute_id();
    snapshot
}

pub(super) fn apply_slice_symbols(
    symbols: &mut BTreeMap<SymbolId, SymbolVersion>,
    target: &Snapshot,
    introduced: &BTreeSet<SymbolId>,
) {
    for s in introduced {
        match target.symbols.get(s) {
            Some(t) => {
                symbols.insert(s.clone(), t.clone());
            }
            None => {
                symbols.remove(s);
            }
        }
    }
}

pub(super) fn mixed_containers(
    base: &Snapshot,
    target: &Snapshot,
    graph: &EditGraph,
    applied: &BTreeSet<SymbolId>,
    symbols: &BTreeMap<SymbolId, SymbolVersion>,
) -> BTreeMap<ContainerId, Container> {
    let mut containers = BTreeMap::new();
    let ctr_ids: BTreeSet<&ContainerId> = base
        .containers
        .keys()
        .chain(target.containers.keys())
        .collect();
    // Edits by the container(s) they sit in (base and/or target): ONE pass over the edits
    // instead of an `O(E)` filter per container.
    let mut edits_by_ctr: BTreeMap<&ContainerId, BTreeSet<&SymbolId>> = BTreeMap::new();
    for e in &graph.edits {
        for rec in [base.symbols.get(e), target.symbols.get(e)]
            .into_iter()
            .flatten()
        {
            edits_by_ctr.entry(&rec.container_id).or_default().insert(e);
        }
    }
    // Live members of the mixed snapshot by container, built lazily (only partially applied
    // containers need it).
    let mut mixed_members: Option<BTreeMap<&ContainerId, Vec<SymbolId>>> = None;
    for cid in ctr_ids {
        let touching: Vec<&SymbolId> = edits_by_ctr
            .get(cid)
            .map(|set| set.iter().copied().collect())
            .unwrap_or_default();
        let any_applied = touching.iter().any(|e| applied.contains(*e));
        let all_touch_applied = touching.iter().all(|e| applied.contains(*e));
        let meta_changed = match (base.containers.get(cid), target.containers.get(cid)) {
            (Some(b), Some(t)) => !container_meta_eq(b, t),
            _ => true,
        };
        let chosen = if touching.is_empty() {
            // Container-only change (imports/metadata) with no member edits: lands with target.
            if meta_changed {
                target.containers.get(cid)
            } else {
                base.containers.get(cid)
            }
        } else if all_touch_applied {
            target.containers.get(cid)
        } else if !any_applied {
            base.containers.get(cid)
        } else {
            target
                .containers
                .get(cid)
                .or_else(|| base.containers.get(cid))
        };
        let Some(chosen) = chosen else { continue };
        let mut ctr = chosen.clone();
        if any_applied && !all_touch_applied {
            // Partially applied container: members = live symbols of the mixed snapshot, ordered
            // by target position (falling back to base position).
            let pos = |id: &SymbolId| -> (usize, usize) {
                let t = target
                    .containers
                    .get(cid)
                    .and_then(|c| c.members.iter().position(|m| m == id))
                    .unwrap_or(usize::MAX);
                let b = base
                    .containers
                    .get(cid)
                    .and_then(|c| c.members.iter().position(|m| m == id))
                    .unwrap_or(usize::MAX);
                (t, b)
            };
            let groups = mixed_members.get_or_insert_with(|| {
                let mut g: BTreeMap<&ContainerId, Vec<SymbolId>> = BTreeMap::new();
                for s in symbols.values().filter(|s| s.alive) {
                    g.entry(&s.container_id)
                        .or_default()
                        .push(s.symbol_id.clone());
                }
                g
            });
            let mut members: Vec<SymbolId> = groups.get(cid).cloned().unwrap_or_default();
            members.sort_by_key(|id| (pos(id), id.clone()));
            ctr.members = members;
            ctr.rehash();
        }
        containers.insert(cid.clone(), ctr);
    }
    // dep_order may point at containers that do not exist yet in this slice.
    let present: BTreeSet<ContainerId> = containers.keys().cloned().collect();
    for ctr in containers.values_mut() {
        let before = ctr.dep_order.len();
        ctr.dep_order.retain(|d| present.contains(&d.container_id));
        if ctr.dep_order.len() != before {
            ctr.rehash();
        }
    }
    containers
}

/// Auto grouping: cluster edits by container, condense container-level dependency cycles (SCCs),
/// and order clusters so dependencies come first (deterministic Kahn order by smallest id).
pub fn auto_groups(graph: &EditGraph) -> Vec<BTreeSet<SymbolId>> {
    let mut clusters: BTreeMap<ContainerId, BTreeSet<SymbolId>> = BTreeMap::new();
    for e in &graph.edits {
        clusters
            .entry(graph.container_of.get(e).cloned().unwrap_or_default())
            .or_default()
            .insert(e.clone());
    }
    let ids: Vec<ContainerId> = clusters.keys().cloned().collect();
    // Cluster-level reachability via deps.
    let mut cdeps: BTreeMap<&ContainerId, BTreeSet<&ContainerId>> = BTreeMap::new();
    for c in &ids {
        let mut set = BTreeSet::new();
        for e in &clusters[c] {
            for d in graph.deps.get(e).into_iter().flatten() {
                if let Some(dc) = graph.container_of.get(d)
                    && dc != c
                    && let Some(dep_cluster) = ids.iter().find(|x| *x == dc)
                {
                    set.insert(dep_cluster);
                }
            }
        }
        cdeps.insert(c, set);
    }
    let reach = |from: &ContainerId| -> BTreeSet<ContainerId> {
        let mut seen = BTreeSet::new();
        let mut stack = vec![from.clone()];
        while let Some(x) = stack.pop() {
            for n in cdeps.get(&x).into_iter().flatten() {
                if seen.insert((*n).clone()) {
                    stack.push((*n).clone());
                }
            }
        }
        seen
    };
    let reach_map: BTreeMap<ContainerId, BTreeSet<ContainerId>> =
        ids.iter().map(|c| (c.clone(), reach(c))).collect();
    // SCC representative = smallest id in the mutual-reachability class.
    let mut scc_of: BTreeMap<ContainerId, ContainerId> = BTreeMap::new();
    for c in &ids {
        let rep = ids
            .iter()
            .find(|o| *o == c || (reach_map[c].contains(*o) && reach_map[*o].contains(c)))
            .unwrap_or(c) // `c` itself always matches; the fallback is unreachable.
            .clone();
        scc_of.insert(c.clone(), rep);
    }
    let mut sccs: BTreeMap<ContainerId, BTreeSet<SymbolId>> = BTreeMap::new();
    let mut scc_deps: BTreeMap<ContainerId, BTreeSet<ContainerId>> = BTreeMap::new();
    for c in &ids {
        let rep = scc_of[c].clone();
        sccs.entry(rep.clone())
            .or_default()
            .extend(clusters[c].iter().cloned());
        let entry = scc_deps.entry(rep.clone()).or_default();
        for d in &cdeps[c] {
            let drep = &scc_of[*d];
            if *drep != rep {
                entry.insert(drep.clone());
            }
        }
    }
    let mut out = Vec::new();
    let mut done: BTreeSet<ContainerId> = BTreeSet::new();
    while done.len() < sccs.len() {
        // The SCC condensation is acyclic, so a ready SCC always exists; the fallback (smallest
        // remaining SCC) keeps this total instead of panicking if that invariant ever broke.
        let Some(next) = sccs
            .keys()
            .find(|k| !done.contains(*k) && scc_deps[*k].iter().all(|d| done.contains(d)))
            .or_else(|| sccs.keys().find(|k| !done.contains(*k)))
            .cloned()
        else {
            break;
        };
        out.push(sccs[&next].clone());
        done.insert(next);
    }
    out
}
