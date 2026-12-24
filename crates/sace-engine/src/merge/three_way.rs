use crate::commit::{
    is_sal_layout_line, same_container_meta, same_record_but_rank, single_sal_layout,
    validate_sal_layout_imports,
};
use crate::merge3::{merge_text, merge3, unordered_chunk_merge};
use sace_model::{
    CommitId, Container, ContainerId, DepOrderEntry, Diagnostic, Snapshot, SymbolId, SymbolVersion,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// A symbol merged by value against one merge base ([`three_way_symbol`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ValueMerge {
    pub(super) sv: SymbolVersion,
    /// The body is a `diff3` line merge no parent holds.
    pub(super) fresh_body: bool,
    /// refs / contract / doc must be re-extracted (fresh body, or diverged analysis).
    pub(super) reanalyze: bool,
}

/// `a` and `b` have the same semantic content: every field but layout (`order_rank`) and
/// provenance / revision counters (issue #280): `alive`, `body`, `doc`, `language`, `kind`,
/// `display_name`, `namespace`, `container_id`, `parent_id`, `visibility`, `contract`, `refs`.
pub(super) fn same_semantics(a: &SymbolVersion, b: &SymbolVersion) -> bool {
    same_record_but_rank(a, b) && a.contract == b.contract && a.refs == b.refs
}

/// The `order_rank` every merge base agrees on (`None`: no base, absent from one, or the bases
/// disagree).
pub(super) fn agreed_base_rank(bases: Option<&[Option<&SymbolVersion>]>) -> Option<u64> {
    let bases = bases?;
    let first = bases.first().copied().flatten()?.order_rank;
    bases
        .iter()
        .all(|b| b.is_some_and(|sv| sv.order_rank == first))
        .then_some(first)
}

/// 3-way merge of one symbol's layout rank (issue #280, generalizing [`crate::commit`]'s
/// `merged_rank` to N sides): ranks equal to the base are unchanged; one distinct moved rank
/// wins; several moved ranks take the latest position (`max`, matching the grow-only bumps of a
/// placed insert). Never compares content hashes, and never fails.
pub(super) fn merge_rank(base: Option<u64>, ranks: impl Iterator<Item = u64>) -> u64 {
    let ranks: BTreeSet<u64> = ranks.collect();
    ranks
        .iter()
        .copied()
        .filter(|r| Some(*r) != base)
        .max()
        .or(base)
        .unwrap_or(0)
}

/// The single value of `field` that changed from `base` among `versions` (the base's own when
/// none changed it); `None` when several versions changed it to different values.
fn pick_changed<'a, V: PartialEq>(
    base: &'a SymbolVersion,
    versions: &'a [SymbolVersion],
    field: impl Fn(&'a SymbolVersion) -> V,
) -> Option<&'a SymbolVersion> {
    let at_base = field(base);
    let mut winner: Option<(&SymbolVersion, V)> = None;
    for v in versions {
        let value = field(v);
        if value == at_base {
            continue;
        }
        match &winner {
            Some((_, w)) if *w != value => return None,
            Some(_) => {}
            None => winner = Some((v, value)),
        }
    }
    Some(winner.map_or(base, |(v, _)| v))
}

/// Value-based 3-way merge of a symbol's causally maximal `versions` against its version in
/// ONE merge base (issue #280); `None` is a genuine conflict.
///
/// - Deletion wins only over versions that left the authored content as at the base (they may
///   have moved, i.e. changed `order_rank`, or been re-analysed); delete vs. modify conflicts.
/// - Metadata (`kind`, name, namespace, container, parent, visibility, doc): one distinct change
///   wins; two different changes conflict.
/// - Body: one distinct change wins; otherwise the bodies are `diff3` line-merged in sorted order
///   ([`merge_text`]), and overlapping line edits conflict, blank lines included: they are content
///   (a Markdown paragraph break, a line of a string literal; issue #296), never canonicalised.
/// - `refs` / `contract` follow the chosen body when the versions holding it agree, and are
///   re-extracted otherwise (always for a line-merged body).
/// - `order_rank` is the layout merge `rank`, never part of the decision.
///
/// The result depends only on `base` and the SET of versions (commutative).
fn three_way_symbol(
    base: Option<&SymbolVersion>,
    versions: &[SymbolVersion],
    rank: u64,
) -> Option<ValueMerge> {
    let base = base.filter(|b| b.alive)?;
    if versions.iter().any(|v| v.language != base.language) {
        return None;
    }
    let sym_ver = versions.iter().map(|v| v.sym_ver).max().unwrap_or(0);
    if versions.iter().any(|v| !v.alive) {
        if !versions
            .iter()
            .filter(|v| v.alive)
            .all(|v| same_record_but_rank(v, base))
        {
            return None;
        }
        let tomb = versions.iter().filter(|v| !v.alive).min_by(|a, b| {
            (&a.body, &a.meta_commit, &a.last_commit).cmp(&(
                &b.body,
                &b.meta_commit,
                &b.last_commit,
            ))
        })?;
        let mut sv = tomb.clone();
        sv.sym_ver = sym_ver;
        sv.rehash();
        return Some(ValueMerge {
            sv,
            fresh_body: false,
            reanalyze: false,
        });
    }
    let meta = pick_changed(base, versions, |v| {
        (
            &v.kind,
            &v.display_name,
            &v.namespace,
            &v.container_id,
            &v.parent_id,
            &v.visibility,
            &v.doc,
        )
    })?;
    let mut changed: Vec<&SymbolVersion> = Vec::new();
    for v in versions {
        if v.body != base.body && !changed.iter().any(|c| c.body == v.body) {
            changed.push(v);
        }
    }
    changed.sort_by(|a, b| a.body.cmp(&b.body));
    let (body, fresh_body) = match changed.as_slice() {
        [] => (base.body.clone(), false),
        [only] => (only.body.clone(), false),
        [first, rest @ ..] => {
            let mut acc = first.body.clone();
            for v in rest {
                acc = merge_text(&base.body, &acc, &v.body)?;
            }
            (acc, true)
        }
    };
    // Analysis output follows the chosen body: the 3-way pick among the versions holding it
    // (and the base, when the body is unchanged); a disagreement is re-extracted.
    let holders: Vec<SymbolVersion> = versions
        .iter()
        .filter(|v| v.body == body)
        .cloned()
        .collect();
    let analysis = if base.body == body {
        pick_changed(base, &holders, |v| (&v.refs, &v.contract))
    } else {
        holders.first().filter(|h| {
            holders
                .iter()
                .all(|o| o.refs == h.refs && o.contract == h.contract)
        })
    }
    .map(|w| (w.refs.clone(), w.contract.clone()));
    let mut sv = base.clone();
    sv.kind.clone_from(&meta.kind);
    sv.display_name.clone_from(&meta.display_name);
    sv.namespace.clone_from(&meta.namespace);
    sv.container_id.clone_from(&meta.container_id);
    sv.parent_id.clone_from(&meta.parent_id);
    sv.visibility.clone_from(&meta.visibility);
    sv.doc.clone_from(&meta.doc);
    sv.meta_commit.clone_from(&meta.meta_commit);
    sv.body_commit = if fresh_body {
        String::new()
    } else if base.body == body {
        base.body_commit.clone()
    } else {
        holders
            .iter()
            .map(|v| &v.body_commit)
            .min()
            .cloned()
            .unwrap_or_default()
    };
    sv.body = body;
    let reanalyze = fresh_body || analysis.is_none();
    if let Some((refs, contract)) = analysis {
        sv.refs = refs;
        sv.contract = contract;
    }
    sv.last_commit.clear();
    sv.order_rank = rank;
    sv.sym_ver = sym_ver;
    sv.rehash();
    Some(ValueMerge {
        sv,
        fresh_body,
        reanalyze,
    })
}

/// [`three_way_symbol`] against EVERY merge base (`AllBasesAgree`, issue #26): accepted only
/// when every base yields the same result; a criss-cross whose bases disagree stays a conflict.
pub(super) fn three_way_all_bases(
    bases: &[Option<&SymbolVersion>],
    versions: &[SymbolVersion],
    rank: u64,
) -> Option<ValueMerge> {
    let mut results = bases.iter().map(|b| three_way_symbol(*b, versions, rank));
    let first = results.next()??;
    for r in results {
        if r.as_ref() != Some(&first) {
            return None;
        }
    }
    Some(first)
}

/// Top-level (`parent_id == None`) live symbols of every container, in projection order
/// `(order_rank, symbol_id)`.
fn top_level_orders(
    symbols: &BTreeMap<SymbolId, SymbolVersion>,
) -> BTreeMap<&ContainerId, Vec<&SymbolId>> {
    let mut by_ctr: BTreeMap<&ContainerId, Vec<(u64, &SymbolId)>> = BTreeMap::new();
    for (sid, sv) in symbols {
        if sv.alive && sv.parent_id.is_none() {
            by_ctr
                .entry(&sv.container_id)
                .or_default()
                .push((sv.order_rank, sid));
        }
    }
    by_ctr
        .into_iter()
        .map(|(cid, mut v)| {
            v.sort();
            (cid, v.into_iter().map(|(_, sid)| sid).collect())
        })
        .collect()
}

/// Layout merge of every container's top-level order (issue #280).
///
/// The merged order is the `diff3` merge of each branch's order against the base order, folded
/// in commit-id order: unchanged runs keep the base order, a run one branch changed (an insert
/// or move) takes that branch's, and two branches inserting at the same point keep both
/// (first branch first) with no symbol twice. Each merged rank that would not project after
/// its predecessor in that order is bumped to `predecessor + 1` (grow-only, so any high bits an
/// adapter packs into a rank are inherited exactly as for a placed insert). Child symbols
/// (`parent_id` set, e.g. member slots) keep their per-symbol merged ranks. Bumped symbols are
/// new versions (`synthesized`).
pub(super) fn repair_layout(
    merged: &mut BTreeMap<SymbolId, SymbolVersion>,
    base: &Snapshot,
    snaps: &BTreeMap<CommitId, Arc<Snapshot>>,
    synthesized: &mut BTreeSet<SymbolId>,
) {
    let base_orders = top_level_orders(&base.symbols);
    let branch_orders: Vec<BTreeMap<&ContainerId, Vec<&SymbolId>>> = snaps
        .values()
        .map(|s| top_level_orders(&s.symbols))
        .collect();
    let mut bumps: Vec<(SymbolId, u64)> = Vec::new();
    {
        let current_orders = top_level_orders(merged);
        let empty: Vec<&SymbolId> = Vec::new();
        for (cid, current) in &current_orders {
            let mut seqs = branch_orders.iter().map(|o| o.get(cid).unwrap_or(&empty));
            if seqs.clone().all(|sequence| sequence == current) {
                continue;
            }
            let base_seq = base_orders.get(cid).unwrap_or(&empty);
            let Some(first) = seqs.next() else {
                continue;
            };
            let mut acc: Vec<&SymbolId> = first.clone();
            for seq in seqs {
                acc = merge3(base_seq, &acc, seq, |_, a, b| {
                    Some(a.iter().chain(b).copied().collect())
                })
                .unwrap_or_else(|| current.clone());
            }
            let live: BTreeSet<&SymbolId> = current.iter().copied().collect();
            let mut seen: BTreeSet<&SymbolId> = BTreeSet::new();
            let mut order: Vec<&SymbolId> = acc
                .into_iter()
                .filter(|sid| live.contains(sid) && seen.insert(*sid))
                .collect();
            order.extend(current.iter().copied().filter(|sid| !seen.contains(sid)));
            let mut prev: Option<(u64, &SymbolId)> = None;
            for sid in order {
                let Some(sv) = merged.get(sid) else {
                    continue;
                };
                let rank = match prev {
                    Some((pr, ps)) if (sv.order_rank, sid) <= (pr, ps) => pr.saturating_add(1),
                    _ => sv.order_rank,
                };
                if rank != sv.order_rank {
                    bumps.push((sid.clone(), rank));
                }
                prev = Some((rank, sid));
            }
        }
    }
    for (sid, rank) in bumps {
        if let Some(sv) = merged.get_mut(&sid) {
            sv.order_rank = rank;
            sv.rehash();
            synthesized.insert(sid);
        }
    }
}

/// Preserve the parents' agreed order when membership, ranks, and order version are unchanged.
/// Imported source order can differ from `(order_rank, symbol_id)` order.
pub(super) fn inherited_layout<'a>(
    mut parents: impl Iterator<Item = &'a Snapshot>,
    ctr: &Container,
    live: &[(&SymbolId, u64)],
) -> Option<&'a Vec<SymbolId>> {
    let first = parents.next()?;
    let old = first.containers.get(&ctr.container_id)?;
    if old.order_ver != ctr.order_ver
        || old.members.len() != live.len()
        || old.members == ctr.members
        || old.members.iter().collect::<BTreeSet<_>>().len() != live.len()
    {
        return None;
    }
    let ranks: BTreeMap<&SymbolId, u64> = live.iter().copied().collect();
    let ranks_match = |parent: &Snapshot| {
        old.members.iter().all(|id| {
            let rank = parent.symbols.get(id).map(|symbol| symbol.order_rank);
            rank.is_some() && ranks.get(id).copied() == rank
        })
    };
    (ranks_match(first)
        && parents.all(|parent| {
            parent
                .containers
                .get(&ctr.container_id)
                .is_some_and(|container| {
                    container.order_ver == ctr.order_ver && container.members == old.members
                })
                && ranks_match(parent)
        }))
    .then_some(&old.members)
}

/// The fields of a [`MergeResolution::Container`](super::MergeResolution::Container).
#[derive(Debug, Clone, Copy)]
pub(super) struct ContainerFix<'a> {
    pub(super) external_imports: Option<&'a [String]>,
    pub(super) dep_order: Option<&'a [DepOrderEntry]>,
}

/// 3-way merge of an order-insensitive container list (`external_imports`, `dep_order`): the
/// versions that changed it are folded with [`merge3`] + [`unordered_chunk_merge`] in a
/// canonical order (so the result depends only on the set of versions); `None` when two
/// versions rewrote the same base entry differently.
fn merge_list<'a, T: Clone + PartialEq + 'a, K: Ord>(
    base: &[T],
    versions: impl Iterator<Item = &'a Vec<T>>,
    key: impl Fn(&T) -> K + Copy,
) -> Option<Vec<T>> {
    let mut changed: Vec<&Vec<T>> = Vec::new();
    for v in versions {
        if v.as_slice() != base && !changed.contains(&v) {
            changed.push(v);
        }
    }
    changed.sort_by(|a, b| a.iter().map(key).cmp(b.iter().map(key)));
    let mut iter = changed.into_iter();
    let Some(first) = iter.next() else {
        return Some(base.to_vec());
    };
    let mut acc = first.clone();
    for v in iter {
        acc = merge3(base, &acc, v, unordered_chunk_merge(key))?;
    }
    Some(acc)
}

/// 3-way merge of container `external_imports`: `# sal-layout ` lines merge as a singleton
/// scalar field (identical layouts deduplicate; distinct layouts or modify-vs-delete conflict),
/// while every other import line uses [`merge_list`].
fn merge_external_imports<'a>(
    base: &[String],
    versions: impl Iterator<Item = &'a Vec<String>>,
) -> Option<Vec<String>> {
    let base_layout = single_sal_layout(base).ok()?;
    let versions: Vec<&Vec<String>> = versions.collect();
    let mut layouts = Vec::with_capacity(versions.len());
    for v in &versions {
        layouts.push(single_sal_layout(v).ok()?);
    }
    let winner = *pick_ctr_field(&base_layout, layouts.iter())?;
    let strip = |lines: &[String]| -> Vec<String> {
        lines
            .iter()
            .filter(|l| !is_sal_layout_line(l))
            .cloned()
            .collect()
    };
    let base_rest = strip(base);
    let vs_rest: Vec<Vec<String>> = versions.iter().map(|v| strip(v)).collect();
    let mut merged = merge_list(&base_rest, vs_rest.iter(), |l: &String| l.clone())?;
    if let Some(layout) = winner {
        merged.push(layout.clone());
    }
    Some(merged)
}

/// The single value of a container field that changed from the base among `values` (the base
/// value when none did); `None` when two versions changed it differently.
fn pick_ctr_field<'a, V: PartialEq + ?Sized>(
    base: &'a V,
    values: impl Iterator<Item = &'a V>,
) -> Option<&'a V> {
    let mut winner: Option<&V> = None;
    for v in values {
        if v == base {
            continue;
        }
        match winner {
            Some(w) if w != v => return None,
            Some(_) => {}
            None => winner = Some(v),
        }
    }
    Some(winner.unwrap_or(base))
}

/// The 3-way container merge of the branch `versions` against ONE base `base_c` (`None`:
/// absent at the base), field by field (issue #280). `Ok((None, _))`: the container is deleted;
/// `Ok((Some(c), used))`: merged (`used`: `fix` resolved a conflicting field); `Err(fields)`:
/// the branches changed it incompatibly (deleted vs modified, concurrently created differently,
/// or the named fields changed differently).
///
/// A version equal to the base is unchanged; one distinct change wins; with several changes
/// each scalar field (`path_meta`, `language`, `kind`, `ordering_sensitive`) takes its single
/// changed value, and `external_imports` / `dep_order` are `diff3`-merged ([`merge_list`]):
/// concurrent additions and removals combine canonically (independent of commit ids), while two
/// different rewrites of the same entry conflict (never both lines), unless `fix` supplies it.
fn merge_container_against(
    base_c: Option<&Container>,
    versions: &[Option<&Container>],
    fix: Option<&ContainerFix<'_>>,
) -> Result<(Option<Container>, bool), Vec<&'static str>> {
    let mut changed: Vec<Option<&Container>> = Vec::new();
    for v in versions {
        if !same_container_meta(*v, base_c) && !changed.iter().any(|c| same_container_meta(*c, *v))
        {
            changed.push(*v);
        }
    }
    let many = match changed.as_slice() {
        [] => return Ok((base_c.cloned(), false)),
        [only] => {
            if let Some(c) = only
                && validate_sal_layout_imports(&c.container_id, &c.path_meta, &c.external_imports)
                    .is_err()
            {
                return match fix.and_then(|f| f.external_imports) {
                    Some(x)
                        if validate_sal_layout_imports(&c.container_id, &c.path_meta, x)
                            .is_ok() =>
                    {
                        let mut fixed = (*c).clone();
                        fixed.external_imports = x.to_vec();
                        Ok((Some(fixed), true))
                    }
                    _ => Err(vec!["external_imports"]),
                };
            }
            return Ok((only.cloned(), false));
        }
        many => many,
    };
    let (Some(b), Some(vs)) = (
        base_c,
        many.iter().copied().collect::<Option<Vec<&Container>>>(),
    ) else {
        return Err(vec!["existence"]);
    };
    let mut acc = b.clone();
    let mut bad: Vec<&'static str> = Vec::new();
    let mut used = false;
    match pick_ctr_field(
        b.path_meta.as_str(),
        vs.iter().map(|v| v.path_meta.as_str()),
    ) {
        Some(x) => x.clone_into(&mut acc.path_meta),
        None => bad.push("path_meta"),
    }
    match pick_ctr_field(b.language.as_str(), vs.iter().map(|v| v.language.as_str())) {
        Some(x) => x.clone_into(&mut acc.language),
        None => bad.push("language"),
    }
    match pick_ctr_field(b.kind.as_str(), vs.iter().map(|v| v.kind.as_str())) {
        Some(x) => x.clone_into(&mut acc.kind),
        None => bad.push("kind"),
    }
    match pick_ctr_field(
        &b.ordering_sensitive,
        vs.iter().map(|v| &v.ordering_sensitive),
    ) {
        Some(x) => acc.ordering_sensitive = *x,
        None => bad.push("ordering_sensitive"),
    }
    match merge_external_imports(&b.external_imports, vs.iter().map(|v| &v.external_imports)) {
        Some(x) => acc.external_imports = x,
        None => match fix.and_then(|f| f.external_imports) {
            Some(x) if validate_sal_layout_imports(&b.container_id, &b.path_meta, x).is_ok() => {
                acc.external_imports = x.to_vec();
                used = true;
            }
            _ => bad.push("external_imports"),
        },
    }
    match merge_list(&b.dep_order, vs.iter().map(|v| &v.dep_order), |e| {
        (e.container_id.clone(), e.side_effect_only)
    }) {
        Some(x) => acc.dep_order = x,
        None => match fix.and_then(|f| f.dep_order) {
            Some(x) => {
                acc.dep_order = x.to_vec();
                used = true;
            }
            None => bad.push("dep_order"),
        },
    }
    if bad.is_empty() {
        Ok((Some(acc), used))
    } else {
        Err(bad)
    }
}

/// `AllBasesAgree` (issue #26): merge container `ctr_id` against EVERY merge base and accept
/// the result only when all bases agree on it (same presence and metadata). A criss-cross
/// whose bases lead to different results is reported, never resolved by picking one base.
///
/// `Ok((Some(c), used))`: merged container (highest `(order_ver, hash)` among agreeing
/// results, so the choice is independent of base order; `used`: a [`ContainerFix`] resolved a
/// conflicting field); `Ok((None, _))`: deleted; `Err(diag)`: conflict, naming the fields and
/// how to resolve them.
pub(super) fn merge_container_all_bases(
    ctr_id: &ContainerId,
    bases: &[Arc<Snapshot>],
    versions: &[Option<&Container>],
    fix: Option<&ContainerFix<'_>>,
) -> Result<(Option<Container>, bool), Diagnostic> {
    let conflict = |message: String, suggestion: &str| Diagnostic {
        symbol_id: ctr_id.clone(),
        line: 1,
        message,
        suggestion: Some(suggestion.into()),
    };
    let mut results: Vec<Option<Container>> = Vec::with_capacity(bases.len());
    let mut used = false;
    for base in bases {
        match merge_container_against(base.containers.get(ctr_id), versions, fix) {
            Ok((r, u)) => {
                used |= u;
                results.push(r);
            }
            Err(fields) => {
                return Err(conflict(
                    format!(
                        "container `{ctr_id}` was changed incompatibly on several branches ({}): {}",
                        fields.join(", "),
                        if fields.contains(&"existence") {
                            "deleted vs modified, or created differently"
                        } else {
                            "the same field was edited differently"
                        }
                    ),
                    "pass a container resolution (`{\"external_imports\": [...], \"dep_order\": [...]}`) for its id, or merge the container edits on one branch first",
                ));
            }
        }
    }
    let Some(first) = results.first() else {
        return Ok((None, used));
    };
    if results
        .iter()
        .any(|r| !same_container_meta(r.as_ref(), first.as_ref()))
    {
        return Err(conflict(
            format!(
                "container `{ctr_id}`: the {} merge bases of this criss-cross merge disagree on its merged state (AllBasesAgree failed)",
                bases.len()
            ),
            "merge the branches pairwise first, or make the container edit on one branch",
        ));
    }
    Ok((
        results
            .into_iter()
            .flatten()
            .max_by(|a, b| (a.order_ver, &a.container_hash).cmp(&(b.order_ver, &b.container_hash))),
        used,
    ))
}
