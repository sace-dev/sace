use super::diff::caller_snippet;
use super::{
    AdaptedCaller, CallerRef, ChangeCategory, ClassifyInput, CommitImpact, CommitImpactSummary,
    EntryHint, ExtractionRecord, FileMerge, FileRelocation, FileSplit, MergeSource, MoveInfo,
    MoveKind, RefactorSummary, RenameRecord, ScopeMoveRecord, SplitTarget, SymbolImpactMeta,
    classify_symbol, line_count, material_body_same, public_symbol, rename_equivalent,
    signed_delta, similar_bodies, surface_equivalent, symbol_diff_lines, visibility_label,
};
use sace_model::{Snapshot, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};

const MAX_CALLER_NAMES: usize = 8;
const MAX_ADAPTED_CALLERS: usize = 24;
const MAX_UNCHANGED_CALLERS: usize = 16;

#[derive(Clone, Copy, Debug)]
struct Versions<'a> {
    old: Option<&'a SymbolVersion>,
    new: Option<&'a SymbolVersion>,
    old_path: &'a str,
    new_path: &'a str,
}

/// One symbol written by the commit with a live version on at least one side.
#[derive(Debug)]
struct Change<'a> {
    id: &'a str,
    symbol: &'a SymbolVersion,
    versions: Versions<'a>,
}

type Changes<'a> = BTreeMap<&'a str, Change<'a>>;
type Pairs<'a> = BTreeMap<&'a str, &'a str>;
type CallerMap<'a> = BTreeMap<&'a str, BTreeSet<&'a str>>;
type FileMoveGroups = BTreeMap<String, BTreeMap<String, MoveGroup>>;

fn path_in<'a>(snapshot: &'a Snapshot, symbol: Option<&SymbolVersion>) -> &'a str {
    symbol
        .and_then(|symbol| snapshot.containers.get(&symbol.container_id))
        .map_or("", |container| container.path_meta.as_str())
}

fn same_version(old: &SymbolVersion, new: &SymbolVersion) -> bool {
    old.body == new.body
        && old.contract.contract_hash == new.contract.contract_hash
        && old.container_id == new.container_id
        && old.display_name == new.display_name
        && old.parent_id == new.parent_id
        && old.visibility == new.visibility
        && old.order_rank == new.order_rank
        && old.doc == new.doc
        && old.kind == new.kind
        && old.namespace == new.namespace
}

fn collect_changes<'a>(
    previous: &'a Snapshot,
    current: &'a Snapshot,
    ids: &[String],
) -> Changes<'a> {
    let mut changes = Changes::new();
    for id in ids {
        let old = previous
            .symbols
            .get_key_value(id.as_str())
            .filter(|(_, symbol)| symbol.alive);
        let new = current
            .symbols
            .get_key_value(id.as_str())
            .filter(|(_, symbol)| symbol.alive);
        let Some((key, symbol)) = new.or(old) else {
            continue;
        };
        let (old, new) = (old.map(|(_, symbol)| symbol), new.map(|(_, symbol)| symbol));
        if old
            .zip(new)
            .is_some_and(|(old, new)| same_version(old, new))
        {
            continue;
        }
        let versions = Versions {
            old,
            new,
            old_path: path_in(previous, old),
            new_path: path_in(current, new),
        };
        changes.insert(
            key.as_str(),
            Change {
                id: key.as_str(),
                symbol,
                versions,
            },
        );
    }
    changes
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PairPass {
    Identical,
    Edited,
}

impl PairPass {
    /// `gone` (a removed id) and `added` (a new id) are one symbol relocated across files.
    fn matches(self, gone: &Change<'_>, added: &Change<'_>) -> bool {
        let (Some(old), Some(new)) = (gone.versions.old, added.versions.new) else {
            return false;
        };
        let comparable = old.kind == new.kind
            && old.namespace == new.namespace
            && old.display_name == new.display_name
            && gone.versions.old_path != added.versions.new_path
            && !old.body.trim().is_empty();
        comparable
            && match self {
                Self::Identical => old.body == new.body,
                Self::Edited => similar_bodies(&old.body, &new.body),
            }
    }
}

/// Pair removed and added ids that are one symbol moved to another file (path-derived ids
/// change on such a move): identical bodies first, then similar bodies of the same name.
fn pair_cross_id_moves<'a>(changes: &Changes<'a>) -> Pairs<'a> {
    let mut added_by_name: BTreeMap<(&str, &str, &str), Vec<&Change<'a>>> = BTreeMap::new();
    for added in changes
        .values()
        .filter(|change| change.versions.old.is_none())
    {
        let symbol = added.symbol;
        added_by_name
            .entry((
                symbol.kind.as_str(),
                symbol.namespace.as_str(),
                symbol.display_name.as_str(),
            ))
            .or_default()
            .push(added);
    }
    let mut pairs = Pairs::new();
    if added_by_name.is_empty() {
        return pairs;
    }
    for pass in [PairPass::Identical, PairPass::Edited] {
        for gone in changes
            .values()
            .filter(|change| change.versions.new.is_none())
        {
            if pairs.contains_key(gone.id) {
                continue;
            }
            let symbol = gone.symbol;
            let key = (
                symbol.kind.as_str(),
                symbol.namespace.as_str(),
                symbol.display_name.as_str(),
            );
            let found = added_by_name
                .get(&key)
                .into_iter()
                .flatten()
                .find(|added| !pairs.contains_key(added.id) && pass.matches(gone, added));
            if let Some(added) = found {
                pairs.insert(gone.id, added.id);
                pairs.insert(added.id, gone.id);
            }
        }
    }
    pairs
}

/// The old / new versions a change is reviewed with: a cross-file move pairs the removed id's
/// old version with the added id's new version.
fn effective<'a>(change: &Change<'a>, partner: Option<&Change<'a>>) -> Versions<'a> {
    match partner {
        Some(partner) if change.versions.new.is_none() => Versions {
            old: change.versions.old,
            new: partner.versions.new,
            old_path: change.versions.old_path,
            new_path: partner.versions.new_path,
        },
        Some(partner) => Versions {
            old: partner.versions.old,
            new: change.versions.new,
            old_path: partner.versions.old_path,
            new_path: change.versions.new_path,
        },
        None => change.versions,
    }
}

fn relocation_kind(
    old: &SymbolVersion,
    new: &SymbolVersion,
    versions: Versions<'_>,
) -> Option<MoveKind> {
    if versions.old_path != versions.new_path || old.container_id != new.container_id {
        let same_body =
            rename_equivalent(&old.body, &new.body, &old.display_name, &new.display_name);
        Some(if same_body {
            MoveKind::PureMove
        } else {
            MoveKind::MovedEdited
        })
    } else if old.display_name != new.display_name {
        Some(MoveKind::SymbolRenamed)
    } else if old.parent_id != new.parent_id || old.visibility != new.visibility {
        Some(MoveKind::ScopeMoved)
    } else if old.order_rank != new.order_rank
        && old.body == new.body
        && old.contract.contract_hash == new.contract.contract_hash
        && old.doc == new.doc
    {
        Some(MoveKind::Reordered)
    } else {
        None
    }
}

fn move_info(
    kind: MoveKind,
    old: &SymbolVersion,
    new: &SymbolVersion,
    versions: Versions<'_>,
    related: Option<&SymbolVersion>,
) -> MoveInfo {
    MoveInfo {
        kind,
        from_path: versions.old_path.to_owned(),
        to_path: versions.new_path.to_owned(),
        old_name: old.display_name.clone(),
        new_name: new.display_name.clone(),
        old_parent: old.parent_id.clone(),
        new_parent: new.parent_id.clone(),
        old_visibility: visibility_label(&old.visibility),
        new_visibility: visibility_label(&new.visibility),
        body_changed: !rename_equivalent(
            &old.body,
            &new.body,
            &old.display_name,
            &new.display_name,
        ),
        related_symbol_id: related.map(|symbol| symbol.symbol_id.clone()),
        related_symbol_name: related.map(|symbol| symbol.display_name.clone()),
        lines_delta: signed_delta(line_count(&old.body), line_count(&new.body)),
    }
}

fn caller_line_delta(caller: &Change<'_>) -> i64 {
    let lines =
        |symbol: Option<&SymbolVersion>| symbol.map_or(0, |symbol| line_count(&symbol.body));
    signed_delta(lines(caller.versions.old), lines(caller.versions.new))
}

/// Move info of a helper: code went from `source` to `target`; `lines_delta` is the caller's.
fn helper_move(
    kind: MoveKind,
    source: (&SymbolVersion, &str),
    target: (&SymbolVersion, &str),
    caller: &Change<'_>,
) -> MoveInfo {
    let paths = Versions {
        old: None,
        new: None,
        old_path: source.1,
        new_path: target.1,
    };
    let mut info = move_info(kind, source.0, target.0, paths, Some(caller.symbol));
    info.body_changed = true;
    info.lines_delta = caller_line_delta(caller);
    info
}

fn edge_targets(symbol: &SymbolVersion) -> BTreeSet<&str> {
    symbol
        .refs
        .iter()
        .filter(|edge| edge.to != symbol.symbol_id)
        .map(|edge| edge.to.as_str())
        .collect()
}

/// A new helper that a shrinking caller started calling in the same commit.
fn extracted_from(
    callers: Option<&[&Change<'_>]>,
    helper: &SymbolVersion,
    helper_path: &str,
) -> Option<MoveInfo> {
    let caller = callers?
        .iter()
        .find(|caller| caller_line_delta(caller) < 0)?;
    let source = caller.versions.new?;
    Some(helper_move(
        MoveKind::ExtractedHelper,
        (source, caller.versions.new_path),
        (helper, helper_path),
        caller,
    ))
}

/// A removed helper that a growing caller stopped calling in the same commit.
fn inlined_into(
    callers: Option<&[&Change<'_>]>,
    helper: &SymbolVersion,
    helper_path: &str,
) -> Option<MoveInfo> {
    let caller = callers?
        .iter()
        .find(|caller| caller_line_delta(caller) > 0)?;
    let target = caller.versions.new?;
    Some(helper_move(
        MoveKind::InlinedHelper,
        (helper, helper_path),
        (target, caller.versions.new_path),
        caller,
    ))
}

fn detect_moves<'a>(changes: &Changes<'a>, pairs: &Pairs<'a>) -> BTreeMap<&'a str, MoveInfo> {
    let mut moves = BTreeMap::new();
    for change in changes.values() {
        let partner = pairs.get(change.id).and_then(|id| changes.get(*id));
        let versions = effective(change, partner);
        let (Some(old), Some(new)) = (versions.old, versions.new) else {
            continue;
        };
        if let Some(kind) = relocation_kind(old, new, versions) {
            let related = partner.map(|partner| partner.symbol);
            moves.insert(change.id, move_info(kind, old, new, versions, related));
        }
    }
    moves
}

/// Helpers extracted out of (or inlined into) a caller modified in the same commit.
fn detect_helpers<'a>(
    changes: &Changes<'a>,
    pairs: &Pairs<'a>,
    moves: &mut BTreeMap<&'a str, MoveInfo>,
) {
    let mut gained: BTreeMap<&str, Vec<&Change<'a>>> = BTreeMap::new();
    let mut lost: BTreeMap<&str, Vec<&Change<'a>>> = BTreeMap::new();
    for change in changes.values() {
        let (Some(old), Some(new)) = (change.versions.old, change.versions.new) else {
            continue;
        };
        let (before, after) = (edge_targets(old), edge_targets(new));
        for target in after.difference(&before) {
            gained.entry(*target).or_default().push(change);
        }
        for target in before.difference(&after) {
            lost.entry(*target).or_default().push(change);
        }
    }
    for change in changes.values() {
        if pairs.contains_key(change.id) || moves.contains_key(change.id) {
            continue;
        }
        let versions = change.versions;
        let info = match (versions.old, versions.new) {
            (None, Some(helper)) => extracted_from(
                gained.get(change.id).map(Vec::as_slice),
                helper,
                versions.new_path,
            ),
            (Some(helper), None) => inlined_into(
                lost.get(change.id).map(Vec::as_slice),
                helper,
                versions.old_path,
            ),
            _ => None,
        };
        if let Some(info) = info {
            moves.insert(change.id, info);
        }
    }
}

/// Cross-file moves from one source file to one target file.
#[derive(Debug, Default)]
struct MoveGroup {
    pure: usize,
    edited: usize,
    /// Both ids of every move (a cross-file move has a removed and an added id).
    ids: Vec<String>,
}

impl MoveGroup {
    const fn total(&self) -> usize {
        self.pure + self.edited
    }
}

fn group_file_moves(changes: &Changes<'_>, moves: &BTreeMap<&str, MoveInfo>) -> FileMoveGroups {
    let mut groups = FileMoveGroups::new();
    for (id, info) in moves {
        let destination = changes
            .get(*id)
            .is_some_and(|change| change.versions.new.is_some());
        let file_move = matches!(info.kind, MoveKind::PureMove | MoveKind::MovedEdited);
        if !destination || !file_move || info.from_path == info.to_path {
            continue;
        }
        let group = groups
            .entry(info.from_path.clone())
            .or_default()
            .entry(info.to_path.clone())
            .or_default();
        if info.kind == MoveKind::PureMove {
            group.pure += 1;
        } else {
            group.edited += 1;
        }
        group.ids.push((*id).to_owned());
        group.ids.extend(info.related_symbol_id.clone());
    }
    groups
}

/// Live symbols per path, for the `paths` of interest only.
fn live_counts<'p>(snapshot: &Snapshot, paths: &BTreeSet<&'p str>) -> BTreeMap<&'p str, usize> {
    let mut counts = BTreeMap::new();
    for (_, symbol) in snapshot.live_symbols() {
        if let Some(path) = paths.get(path_in(snapshot, Some(symbol))) {
            *counts.entry(*path).or_insert(0) += 1;
        }
    }
    counts
}

/// Record file splits and merges; returns how many source files fed each target file.
fn record_splits_and_merges(
    groups: &FileMoveGroups,
    after: &BTreeMap<&str, usize>,
    refactors: &mut RefactorSummary,
) -> BTreeMap<String, usize> {
    let mut sources_by_target: BTreeMap<&str, Vec<(&str, &MoveGroup)>> = BTreeMap::new();
    for (from, targets) in groups {
        for (to, group) in targets {
            sources_by_target
                .entry(to.as_str())
                .or_default()
                .push((from.as_str(), group));
        }
        if targets.len() > 1 {
            refactors.file_splits.push(FileSplit {
                from_path: from.clone(),
                targets: targets
                    .iter()
                    .map(|(to, group)| SplitTarget {
                        to_path: to.clone(),
                        symbol_count: group.total(),
                        pure_count: group.pure,
                        edited_count: group.edited,
                    })
                    .collect(),
            });
        }
    }
    for (to, sources) in &sources_by_target {
        if sources.len() > 1 {
            refactors.file_merges.push(FileMerge {
                to_path: (*to).to_owned(),
                sources: sources
                    .iter()
                    .map(|(from, group)| MergeSource {
                        from_path: (*from).to_owned(),
                        symbol_count: group.total(),
                        file_removed: after.get(*from).copied().unwrap_or_default() == 0,
                    })
                    .collect(),
                pure_count: sources.iter().map(|(_, group)| group.pure).sum(),
                edited_count: sources.iter().map(|(_, group)| group.edited).sum(),
            });
        }
    }
    sources_by_target
        .into_iter()
        .map(|(to, sources)| (to.to_owned(), sources.len()))
        .collect()
}

/// File splits, merges and relocations. A relocation (one source, one target, source emptied,
/// no other source feeding the target) with zero body edits upgrades its moves to
/// `file_relocated`.
fn detect_file_moves(
    previous: &Snapshot,
    current: &Snapshot,
    changes: &Changes<'_>,
    moves: &mut BTreeMap<&str, MoveInfo>,
    refactors: &mut RefactorSummary,
) {
    let groups = group_file_moves(changes, moves);
    if groups.is_empty() {
        return;
    }
    let from_paths: BTreeSet<&str> = groups.keys().map(String::as_str).collect();
    let before = live_counts(previous, &from_paths);
    let after = live_counts(current, &from_paths);
    let source_counts = record_splits_and_merges(&groups, &after, refactors);
    for (from, targets) in &groups {
        let mut target_iter = targets.iter();
        let (Some((to, group)), None) = (target_iter.next(), target_iter.next()) else {
            continue;
        };
        let emptied = after.get(from.as_str()).copied().unwrap_or_default() == 0;
        let sole_source = source_counts.get(to).copied().unwrap_or_default() == 1;
        let all_moved = before.get(from.as_str()).copied().unwrap_or_default() == group.total();
        if !emptied || !sole_source || !all_moved {
            continue;
        }
        refactors.file_relocations.push(FileRelocation {
            from_path: from.clone(),
            to_path: to.clone(),
            symbol_count: group.total(),
            body_edits: group.edited,
        });
        if group.edited == 0 {
            for id in &group.ids {
                if let Some(info) = moves.get_mut(id.as_str()) {
                    info.kind = MoveKind::FileRelocated;
                }
            }
        }
    }
}

/// Live callers of each target id in `snapshot` (self edges excluded).
fn callers_of<'a>(snapshot: &'a Snapshot, targets: &BTreeSet<&str>) -> CallerMap<'a> {
    let mut callers = CallerMap::new();
    for (caller_id, caller) in snapshot.live_symbols() {
        for edge in &caller.refs {
            if edge.to != *caller_id && targets.contains(edge.to.as_str()) {
                callers
                    .entry(edge.to.as_str())
                    .or_default()
                    .insert(caller_id.as_str());
            }
        }
    }
    callers
}

/// Callers of one changed symbol (and of its cross-file move partner).
struct CallerSets<'a> {
    now: BTreeSet<&'a str>,
    adapted: Vec<&'a str>,
    unchanged: Vec<&'a str>,
}

struct Analysis<'a> {
    current: &'a Snapshot,
    changes: Changes<'a>,
    pairs: Pairs<'a>,
    moves: BTreeMap<&'a str, MoveInfo>,
    callers_now: CallerMap<'a>,
    callers_before: CallerMap<'a>,
}

impl<'a> Analysis<'a> {
    fn partner(&self, change: &Change<'a>) -> Option<&Change<'a>> {
        self.pairs
            .get(change.id)
            .and_then(|id| self.changes.get(*id))
    }

    fn caller_sets(&self, change: &Change<'a>) -> CallerSets<'a> {
        let mut identity = vec![change.id];
        identity.extend(self.pairs.get(change.id).copied());
        let gather = |map: &CallerMap<'a>| -> BTreeSet<&'a str> {
            identity
                .iter()
                .filter_map(|id| map.get(*id))
                .flatten()
                .copied()
                .filter(|caller| !identity.contains(caller))
                .collect()
        };
        let now = gather(&self.callers_now);
        let before = gather(&self.callers_before);
        let adapted = now
            .union(&before)
            .copied()
            .filter(|id| {
                self.changes
                    .get(*id)
                    .is_some_and(|caller| caller.versions.new.is_some())
            })
            .collect();
        let unchanged = now
            .iter()
            .copied()
            .filter(|id| !self.changes.contains_key(*id))
            .collect();
        CallerSets {
            now,
            adapted,
            unchanged,
        }
    }

    fn meta(&self, change: &Change<'a>, callers: &CallerSets<'a>) -> SymbolImpactMeta {
        let versions = effective(change, self.partner(change));
        let both = versions.old.zip(versions.new);
        let contract_changed = both.is_some_and(|(old, new)| !surface_equivalent(old, new));
        let material_same = both.is_some_and(|(old, new)| material_body_same(old, new));
        let old_public = versions.old.map(public_symbol);
        let new_public = versions.new.map(public_symbol);
        let move_info = self.moves.get(change.id).cloned();
        let relocated = move_info.as_ref().is_some_and(|info| info.kind.relocates());
        let path = if versions.new.is_some() {
            versions.new_path
        } else {
            versions.old_path
        };
        let category = classify_symbol(&ClassifyInput {
            display_name: &change.symbol.display_name,
            kind: &change.symbol.kind,
            path,
            old_public,
            new_public,
            contract_changed,
            pure_move: relocated && material_same && !contract_changed && old_public == new_public,
            chore_only: material_same && !contract_changed,
        });
        // Signatures only for one id present on both sides (never for an added symbol).
        let signatures = change
            .versions
            .old
            .zip(change.versions.new)
            .filter(|(old, new)| old.contract.surface != new.contract.surface);
        SymbolImpactMeta {
            category,
            visibility: visibility_label(&change.symbol.visibility),
            old_signature: signatures.map(|(old, _)| old.contract.surface.clone()),
            new_signature: signatures.map(|(_, new)| new.contract.surface.clone()),
            callers: callers
                .now
                .iter()
                .take(MAX_CALLER_NAMES)
                .filter_map(|id| self.current.symbols.get(*id))
                .map(|caller| caller.display_name.clone())
                .collect(),
            caller_count: callers.now.len(),
            adapted_callers: callers
                .adapted
                .iter()
                .take(MAX_ADAPTED_CALLERS)
                .filter_map(|id| self.adapted_caller(id, versions))
                .collect(),
            unchanged_callers: callers
                .unchanged
                .iter()
                .take(MAX_UNCHANGED_CALLERS)
                .filter_map(|id| self.caller_ref(id))
                .collect(),
            move_info,
            diff_lines: symbol_diff_lines(
                versions.old.map(|symbol| symbol.body.as_str()),
                versions.new.map(|symbol| symbol.body.as_str()),
            ),
            entry: entry_hint(change),
        }
    }

    /// A caller modified in this commit, with the diff of its (adapted) call site.
    fn adapted_caller(&self, id: &str, target: Versions<'a>) -> Option<AdaptedCaller> {
        let caller = self.changes.get(id)?;
        let versions = effective(caller, self.partner(caller));
        let new = versions.new?;
        let focus: Vec<&str> = [target.old, target.new]
            .into_iter()
            .flatten()
            .map(|symbol| symbol.display_name.as_str())
            .collect();
        Some(AdaptedCaller {
            symbol_id: caller.id.to_owned(),
            name: new.display_name.clone(),
            path: versions.new_path.to_owned(),
            diff_lines: caller_snippet(
                versions.old.map_or("", |symbol| symbol.body.as_str()),
                &new.body,
                &focus,
            ),
        })
    }

    fn caller_ref(&self, id: &str) -> Option<CallerRef> {
        let symbol = self.current.symbols.get(id)?;
        Some(CallerRef {
            symbol_id: id.to_owned(),
            name: symbol.display_name.clone(),
            path: path_in(self.current, Some(symbol)).to_owned(),
        })
    }

    fn populate(&self, impact: &mut CommitImpact) {
        let mut impacted = BTreeSet::new();
        let mut adapted = BTreeSet::new();
        let mut unchanged = BTreeSet::new();
        for change in self.changes.values() {
            let callers = self.caller_sets(change);
            let meta = self.meta(change, &callers);
            tally(&mut impact.summary, change, &meta);
            record_refactor(&mut impact.refactors, change, &meta);
            impacted.extend(callers.now);
            adapted.extend(callers.adapted);
            unchanged.extend(callers.unchanged);
            impact.symbols.insert(change.id.to_owned(), meta);
        }
        impact.summary.callers_impacted = impacted.len();
        impact.summary.callers_adapted = adapted.len();
        impact.summary.callers_unchanged = unchanged.len();
    }
}

/// Row identity of a change whose body and contract are unchanged: `diff_refs` omits it.
fn entry_hint(change: &Change<'_>) -> Option<EntryHint> {
    let (old, new) = change.versions.old.zip(change.versions.new)?;
    (old.body == new.body && old.contract.contract_hash == new.contract.contract_hash).then(|| {
        EntryHint {
            name: new.display_name.clone(),
            kind: new.kind.clone(),
            path: change.versions.new_path.to_owned(),
        }
    })
}

fn tally(summary: &mut CommitImpactSummary, change: &Change<'_>, meta: &SymbolImpactMeta) {
    let Versions { old, new, .. } = change.versions;
    match (old, new) {
        (None, Some(_)) => summary.symbols_added += 1,
        (Some(_), Some(_)) => summary.symbols_modified += 1,
        (Some(_), None) => summary.symbols_removed += 1,
        (None, None) => {}
    }
    summary.contracts_changed += usize::from(
        old.map(|symbol| &symbol.contract.surface) != new.map(|symbol| &symbol.contract.surface),
    );
    match meta.category {
        ChangeCategory::PublicApi => summary.public_api_changed += 1,
        ChangeCategory::InternalContract => summary.internal_contracts_changed += 1,
        ChangeCategory::Move => {}
        ChangeCategory::Ui => summary.ui_changed += 1,
        ChangeCategory::Logic => summary.logic_changed += 1,
        ChangeCategory::Test => summary.tests_changed += 1,
        ChangeCategory::Chore => summary.chores_changed += 1,
    }
    if new.is_some() {
        match meta.move_info.as_ref().map(|info| info.kind) {
            Some(MoveKind::PureMove | MoveKind::FileRelocated) => summary.moves_pure += 1,
            Some(MoveKind::MovedEdited) => summary.moves_edited += 1,
            _ => {}
        }
    }
}

fn record_refactor(refactors: &mut RefactorSummary, change: &Change<'_>, meta: &SymbolImpactMeta) {
    let Some(info) = meta.move_info.as_ref() else {
        return;
    };
    // A cross-file move is recorded once, on its added id; an inlined helper is removed.
    if change.versions.new.is_none() && info.kind != MoveKind::InlinedHelper {
        return;
    }
    match info.kind {
        MoveKind::PureMove | MoveKind::FileRelocated => refactors.pure_move_count += 1,
        MoveKind::Reordered => refactors.reordered_count += 1,
        MoveKind::SymbolRenamed => refactors.renames.push(RenameRecord {
            symbol_id: change.id.to_owned(),
            old_name: info.old_name.clone(),
            new_name: info.new_name.clone(),
            path: info.to_path.clone(),
            adapted_caller_count: meta.adapted_callers.len(),
        }),
        MoveKind::ScopeMoved => refactors.scope_moves.push(ScopeMoveRecord {
            symbol_id: change.id.to_owned(),
            name: info.new_name.clone(),
            path: info.to_path.clone(),
            old_parent: info.old_parent.clone(),
            new_parent: info.new_parent.clone(),
            old_visibility: info.old_visibility.clone(),
            new_visibility: info.new_visibility.clone(),
        }),
        MoveKind::ExtractedHelper | MoveKind::InlinedHelper => {
            refactors.extractions.push(extraction_record(change, info));
        }
        MoveKind::MovedEdited => {}
    }
}

/// `net_lines`: total line change of caller plus helper across the extraction / inlining.
fn extraction_record(change: &Change<'_>, info: &MoveInfo) -> ExtractionRecord {
    let helper_lines = i64::try_from(line_count(&change.symbol.body)).unwrap_or(i64::MAX);
    let caller_id = info.related_symbol_id.clone().unwrap_or_default();
    let extracted = info.kind == MoveKind::ExtractedHelper;
    let (from_symbol_id, to_symbol_id, net_lines) = if extracted {
        (
            caller_id,
            change.id.to_owned(),
            info.lines_delta.saturating_add(helper_lines),
        )
    } else {
        (
            change.id.to_owned(),
            caller_id,
            info.lines_delta.saturating_sub(helper_lines),
        )
    };
    ExtractionRecord {
        from_symbol: info.old_name.clone(),
        to_symbol: info.new_name.clone(),
        from_symbol_id,
        to_symbol_id,
        kind: info.kind,
        path: info.to_path.clone(),
        net_lines,
    }
}

/// Classify, pair, diff and caller-map every changed symbol between two snapshots.
pub(crate) fn analyze_snapshots(
    previous: &Snapshot,
    current: &Snapshot,
    changed_symbol_ids: &[String],
) -> CommitImpact {
    let mut impact = CommitImpact::default();
    let changes = collect_changes(previous, current, changed_symbol_ids);
    if changes.is_empty() {
        return impact;
    }
    let pairs = pair_cross_id_moves(&changes);
    let mut moves = detect_moves(&changes, &pairs);
    detect_helpers(&changes, &pairs, &mut moves);
    detect_file_moves(
        previous,
        current,
        &changes,
        &mut moves,
        &mut impact.refactors,
    );
    let targets: BTreeSet<&str> = changes.keys().copied().collect();
    let callers_now = callers_of(current, &targets);
    let callers_before = callers_of(previous, &targets);
    let analysis = Analysis {
        current,
        changes,
        pairs,
        moves,
        callers_now,
        callers_before,
    };
    analysis.populate(&mut impact);
    impact
}
