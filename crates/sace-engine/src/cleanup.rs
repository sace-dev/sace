//! Language-independent term scanning and cleanup policy.

use crate::policy::{normalize_policy_path, policy_glob_matches};
use sace_model::{
    CleanupGate, CleanupItemReport, CleanupReport, CleanupViolation, Container, ForbidTermRule,
    PolicyViolation, Snapshot, SymbolVersion, TermScope,
};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

const CONTROL_PATH: &str = "sace.toml";

struct TermScan<'a> {
    terms: BTreeMap<Cow<'a, str>, &'a str>,
    case_insensitive: bool,
    scopes: &'a [TermScope],
    paths: &'a [String],
    exclude: &'a [String],
}

struct Hit<'a> {
    scope: TermScope,
    path: &'a str,
    symbol: Option<&'a SymbolVersion>,
    term: &'a str,
    line: Option<usize>,
}

impl From<Hit<'_>> for CleanupViolation {
    fn from(hit: Hit<'_>) -> Self {
        Self {
            scope: hit.scope,
            path: hit.path.to_owned(),
            symbol_id: hit.symbol.map(|symbol| symbol.symbol_id.clone()),
            symbol_name: hit.symbol.map(|symbol| symbol.display_name.clone()),
            matched_term: hit.term.to_owned(),
            line: hit.line,
        }
    }
}

impl<'a> TermScan<'a> {
    fn new(
        terms: &'a [String],
        case_insensitive: bool,
        scopes: &'a [TermScope],
        paths: &'a [String],
        exclude: &'a [String],
    ) -> Self {
        let mut normalized = BTreeMap::new();
        for term in terms.iter().filter(|term| !term.is_empty()) {
            normalized
                .entry(comparison_text(term, case_insensitive))
                .or_insert(term.as_str());
        }
        Self {
            terms: normalized,
            case_insensitive,
            scopes,
            paths,
            exclude,
        }
    }

    fn for_gate(gate: &'a CleanupGate) -> Self {
        Self::new(
            &gate.forbid,
            gate.case_insensitive,
            &gate.scopes,
            &gate.paths,
            &gate.exclude,
        )
    }

    fn includes_path(&self, path: &str) -> bool {
        normalize_policy_path(path).as_deref() != Ok(CONTROL_PATH)
            && self
                .paths
                .iter()
                .any(|glob| policy_glob_matches(glob, path))
            && !self
                .exclude
                .iter()
                .any(|glob| policy_glob_matches(glob, path))
    }

    // @sace-calls overlapping_offsets
    fn visit_text<'s>(&self, text: &str, mut hit: Hit<'s>, visit: &mut impl FnMut(Hit<'s>))
    where
        'a: 's,
    {
        if text.is_empty() || !self.scopes.contains(&hit.scope) || self.terms.is_empty() {
            return;
        }
        let text = comparison_text(text, self.case_insensitive);
        let first_line = hit.line;
        for (needle, &term) in &self.terms {
            let mut previous_match = 0;
            hit.term = term;
            hit.line = first_line;
            for offset in overlapping_offsets(&text, needle) {
                if let Some(line) = &mut hit.line {
                    *line += text[previous_match..offset].matches('\n').count();
                }
                visit(Hit { ..hit });
                previous_match = offset;
            }
        }
    }

    fn visit_container<'s>(
        &self,
        container: &'s Container,
        previous: Option<&Container>,
        visit: &mut impl FnMut(Hit<'s>),
    ) where
        'a: 's,
    {
        let path = &container.path_meta;
        if previous.is_none_or(|old| old.path_meta != *path) {
            self.visit_text(
                path,
                Hit {
                    scope: TermScope::Paths,
                    path,
                    symbol: None,
                    term: "",
                    line: None,
                },
                visit,
            );
        }
        if self.scopes.contains(&TermScope::Contents)
            && previous.is_none_or(|old| old.external_imports != container.external_imports)
        {
            let imports = container.external_imports.join("\n");
            self.visit_text(
                &imports,
                Hit {
                    scope: TermScope::Contents,
                    path,
                    symbol: None,
                    term: "",
                    line: Some(1),
                },
                visit,
            );
        }
    }

    fn visit_symbol<'s>(
        &self,
        path: &'s str,
        symbol: &'s SymbolVersion,
        previous: Option<&SymbolVersion>,
        visit: &mut impl FnMut(Hit<'s>),
    ) where
        'a: 's,
    {
        let hit = Hit {
            scope: TermScope::Symbols,
            path,
            symbol: Some(symbol),
            term: "",
            line: None,
        };
        if previous.is_none_or(|old| old.symbol_id != symbol.symbol_id) {
            self.visit_text(&symbol.symbol_id, Hit { ..hit }, visit);
        }
        if previous.is_none_or(|old| old.display_name != symbol.display_name) {
            self.visit_text(&symbol.display_name, hit, visit);
        }
        if previous.is_none_or(|old| old.body != symbol.body) {
            self.visit_text(
                &symbol.body,
                Hit {
                    scope: TermScope::Contents,
                    path,
                    symbol: Some(symbol),
                    term: "",
                    line: Some(1),
                },
                visit,
            );
        }
    }

    // @sace-calls ordered_content_parts
    // @sace-calls overlapping_offsets
    fn visit_content_boundaries<'s>(
        &self,
        container: &'s Container,
        members: &[&SymbolVersion],
        previous: &[ContentPart<'_>],
        visit: &mut impl FnMut(Hit<'s>),
    ) where
        'a: 's,
    {
        let parts = ordered_content_parts(container, members);
        if parts.len() < 2 || parts == previous {
            return;
        }
        let previous_positions: BTreeMap<_, _> = previous
            .iter()
            .enumerate()
            .map(|(index, (id, _))| (*id, index))
            .collect();
        let mut text = String::new();
        let mut starts = Vec::with_capacity(parts.len());
        let mut ends = Vec::with_capacity(parts.len());
        for (index, (_, body)) in parts.iter().enumerate() {
            if index > 0 && !text.ends_with('\n') {
                text.push('\n');
            }
            starts.push(text.len());
            text.push_str(&comparison_text(body, self.case_insensitive));
            ends.push(text.len());
        }

        for (needle, &term) in self
            .terms
            .iter()
            .filter(|(needle, _)| needle.contains('\n'))
        {
            let mut line = 1;
            let mut previous_match = 0;
            for offset in overlapping_offsets(&text, needle) {
                line += text[previous_match..offset].matches('\n').count();
                previous_match = offset;
                let first = starts.partition_point(|start| *start <= offset) - 1;
                let last = ends.partition_point(|end| *end < offset + needle.len());
                // The regular scanner already reports matches contained in a single part.
                if first == last {
                    continue;
                }
                let matched_parts = &parts[first..=last];
                // Permanent rules skip matches in the same unedited sequence of parts.
                if previous_positions
                    .get(&parts[first].0)
                    .is_some_and(|&start| {
                        previous.get(start..start + matched_parts.len()) == Some(matched_parts)
                    })
                {
                    continue;
                }
                visit(Hit {
                    scope: TermScope::Contents,
                    path: &container.path_meta,
                    symbol: None,
                    term,
                    line: Some(line),
                });
            }
        }
    }

    // @sace-calls ordered_content_parts
    // @sace-calls visit_content_boundaries
    fn visit_snapshot<'s>(
        &self,
        snapshot: &'s Snapshot,
        previous: Option<&Snapshot>,
        mut visit: impl FnMut(Hit<'s>),
    ) where
        'a: 's,
    {
        let mut containers: Vec<_> = snapshot.containers.values().collect();
        containers
            .sort_unstable_by_key(|container| (&container.path_meta, &container.container_id));
        let symbols = snapshot.live_symbols_by_container();
        let scan_boundaries = self.scopes.contains(&TermScope::Contents)
            && self.terms.keys().any(|term| term.contains('\n'));
        let previous_symbols = previous
            .filter(|_| scan_boundaries)
            .map(Snapshot::live_symbols_by_container);
        for container in containers {
            let path = container.path_meta.as_str();
            if !self.includes_path(path) {
                continue;
            }
            let old_container = previous
                .and_then(|old| old.containers.get(&container.container_id))
                .filter(|old| old.path_meta == path);
            self.visit_container(container, old_container, &mut visit);
            let id = container.container_id.as_str();
            let members = symbols.get(id).map_or(&[][..], Vec::as_slice);
            for symbol in members {
                let old_symbol = previous
                    .filter(|_| old_container.is_some())
                    .and_then(|old| old.symbols.get(&symbol.symbol_id))
                    .filter(|old| old.alive && old.container_id == container.container_id);
                self.visit_symbol(path, symbol, old_symbol, &mut visit);
            }
            if scan_boundaries {
                let old_parts = old_container.map_or_else(Vec::new, |old| {
                    let old_members = previous_symbols
                        .as_ref()
                        .and_then(|groups| groups.get(id))
                        .map_or(&[][..], Vec::as_slice);
                    ordered_content_parts(old, old_members)
                });
                self.visit_content_boundaries(container, members, &old_parts, &mut visit);
            }
        }
    }
}

type ContentPart<'a> = (Option<&'a str>, Cow<'a, str>);

fn ordered_content_parts<'a>(
    container: &Container,
    members: &[&'a SymbolVersion],
) -> Vec<ContentPart<'a>> {
    let mut ordered = members.to_vec();
    ordered.sort_unstable_by_key(|symbol| (symbol.order_rank, symbol.symbol_id.as_str()));
    let imports = (!container.external_imports.is_empty())
        .then(|| (None, Cow::Owned(container.external_imports.join("\n"))));
    imports
        .into_iter()
        .chain(ordered.into_iter().map(|symbol| {
            (
                Some(symbol.symbol_id.as_str()),
                Cow::Borrowed(symbol.body.as_str()),
            )
        }))
        .collect()
}

fn overlapping_offsets<'a>(text: &'a str, needle: &'a str) -> impl Iterator<Item = usize> + 'a {
    let mut from = 0;
    std::iter::from_fn(move || {
        let offset = from + text[from..].find(needle)?;
        // Advance by one character so overlapping occurrences are counted too.
        from = offset + text[offset..].chars().next()?.len_utf8();
        Some(offset)
    })
}

fn comparison_text(text: &str, case_insensitive: bool) -> Cow<'_, str> {
    if case_insensitive {
        Cow::Owned(text.chars().flat_map(char::to_lowercase).collect())
    } else {
        Cow::Borrowed(text)
    }
}

/// Report exact cleanup counts with at most `limit` occurrence records per gate.
/// Body lines are symbol-relative, import lines are import-relative, and matches across
/// parts use the reconstructed container's line numbers.
#[must_use]
pub fn evaluate_cleanup_gates(
    snapshot: &Snapshot,
    gates: &[CleanupGate],
    filter_id: Option<&str>,
    limit: usize,
) -> CleanupReport {
    // @sace-calls for_gate
    // @sace-calls visit_snapshot
    let mut report = CleanupReport::default();
    let mut gates: Vec<_> = gates
        .iter()
        .filter(|gate| filter_id.is_none_or(|id| gate.id == id))
        .collect();
    gates.sort_by_key(|gate| &gate.id);
    for gate in gates {
        let mut item = CleanupItemReport {
            id: gate.id.clone(),
            forbid: gate.forbid.clone(),
            remaining: 0,
            container_count: 0,
            by_directory: BTreeMap::new(),
            violations: Vec::new(),
            truncated: false,
            complete: false,
            auto_retire: gate.auto_retire,
        };
        let mut paths = BTreeSet::new();
        TermScan::for_gate(gate).visit_snapshot(snapshot, None, |hit| {
            item.remaining += 1;
            paths.insert(hit.path);
            let directory = hit
                .path
                .rsplit_once(['/', '\\'])
                .map_or(".", |(dir, _)| dir);
            if let Some(count) = item.by_directory.get_mut(directory) {
                *count += 1;
            } else {
                item.by_directory.insert(directory.to_owned(), 1);
            }
            if item.violations.len() < limit {
                item.violations.push(hit.into());
            }
        });
        item.container_count = paths.len();
        item.truncated = item.remaining > item.violations.len();
        item.complete = item.remaining == 0;
        if item.complete && item.auto_retire {
            report.ready_to_retire.push(item.id.clone());
        }
        report.total_remaining += item.remaining;
        report.cleanups.push(item);
    }
    report
}

/// Count occurrences by container path, omitting paths with no occurrences.
#[must_use]
pub fn evaluate_cleanup_gate_counts(
    snapshot: &Snapshot,
    gate: &CleanupGate,
) -> BTreeMap<String, usize> {
    cleanup_counts(snapshot, &TermScan::for_gate(gate))
        .by_path
        .into_iter()
        .map(|(path, count)| (path.to_owned(), count))
        .collect()
}

#[derive(Default)]
struct CleanupCounts<'a> {
    by_path: BTreeMap<&'a str, usize>,
    by_symbol: BTreeMap<(&'a str, &'a str), usize>,
}

fn cleanup_counts<'a>(snapshot: &'a Snapshot, scan: &TermScan<'a>) -> CleanupCounts<'a> {
    let mut counts = CleanupCounts::default();
    scan.visit_snapshot(snapshot, None, |hit| {
        *counts.by_path.entry(hit.path).or_default() += 1;
        if let Some(symbol) = hit.symbol {
            *counts
                .by_symbol
                .entry((hit.path, symbol.symbol_id.as_str()))
                .or_default() += 1;
        }
    });
    counts
}

fn ratchet_violation(
    gate: &CleanupGate,
    path: String,
    symbol_id: Option<String>,
    previous: usize,
    next: usize,
) -> PolicyViolation {
    PolicyViolation {
        rule_id: gate.id.clone(),
        code: "cleanup_ratchet".into(),
        path,
        symbol_id,
        reason: format!("cleanup occurrences increased from {previous} to {next}"),
        fix_hint: "Remove newly introduced occurrences of the cleanup terms.".into(),
    }
}

pub(crate) fn check_cleanup_ratchet(
    before: &Snapshot,
    after: &Snapshot,
    gates: &[CleanupGate],
) -> Option<PolicyViolation> {
    for gate in gates {
        let scan = TermScan::for_gate(gate);
        let before = cleanup_counts(before, &scan);
        let after = cleanup_counts(after, &scan);
        for ((path, symbol_id), next) in after.by_symbol {
            let previous = before
                .by_symbol
                .get(&(path, symbol_id))
                .copied()
                .unwrap_or(0);
            if next > previous {
                return Some(ratchet_violation(
                    gate,
                    path.to_owned(),
                    Some(symbol_id.to_owned()),
                    previous,
                    next,
                ));
            }
        }
        for (path, next) in after.by_path {
            let previous = before.by_path.get(path).copied().unwrap_or(0);
            if next > previous {
                return Some(ratchet_violation(
                    gate,
                    path.to_owned(),
                    None,
                    previous,
                    next,
                ));
            }
        }
    }
    None
}

pub(crate) fn check_forbid_terms(
    before: &Snapshot,
    after: &Snapshot,
    rules: &[ForbidTermRule],
) -> Option<PolicyViolation> {
    for rule in rules {
        let scan = TermScan::new(
            &rule.terms,
            rule.case_insensitive,
            &rule.scopes,
            &rule.paths,
            &rule.exclude,
        );
        let mut first = None;
        scan.visit_snapshot(after, Some(before), |hit| {
            first.get_or_insert_with(|| PolicyViolation {
                rule_id: rule.id.clone(),
                code: "forbidden_term".into(),
                path: hit.path.to_owned(),
                symbol_id: hit.symbol.map(|symbol| symbol.symbol_id.clone()),
                reason: format!("{:?} contains prohibited term {:?}", hit.scope, hit.term),
                fix_hint: "Remove the prohibited term from the changed path, symbol or contents."
                    .into(),
            });
        });
        if first.is_some() {
            return first;
        }
    }
    None
}

fn includes_old_globs(old: &[String], new: &[String]) -> bool {
    let new: BTreeSet<_> = new
        .iter()
        .filter_map(|glob| normalize_policy_path(glob).ok())
        .collect();
    old.iter()
        .filter_map(|glob| normalize_policy_path(glob).ok())
        .all(|glob| {
            new.contains(&glob)
                || new.iter().any(|candidate| {
                    candidate == "**"
                        || candidate.strip_suffix("/**").is_some_and(|prefix| {
                            // A literal directory prefix plus a recursive wildcard covers all glob
                            // matches rooted in that literal directory.
                            !prefix.contains(['*', '?'])
                                && (glob == prefix
                                    || glob
                                        .strip_prefix(prefix)
                                        .is_some_and(|rest| rest.starts_with('/')))
                        })
                })
        })
}

fn weakens_gate(base: &CleanupGate, next: &CleanupGate) -> bool {
    if base.case_insensitive && !next.case_insensitive {
        return true;
    }
    let next_terms = TermScan::for_gate(next).terms;
    !base
        .forbid
        .iter()
        .all(|term| next_terms.contains_key(&comparison_text(term, next.case_insensitive)))
        || !base.scopes.iter().all(|scope| next.scopes.contains(scope))
        || !includes_old_globs(&base.paths, &next.paths)
        || !includes_old_globs(&next.exclude, &base.exclude)
}

/// Reject removal or weakening of unfinished cleanups unless an admin explicitly
/// authorized cancellation of that gate. Evaluate the old rules on the candidate snapshot.
#[must_use]
pub fn check_cleanup_tampering(
    base_cleanups: &[CleanupGate],
    next_cleanups: &[CleanupGate],
    next_snapshot: &Snapshot,
    caller_is_admin: bool,
    explicit_cancel_ids: &BTreeSet<String>,
) -> Vec<PolicyViolation> {
    let next_by_id: BTreeMap<_, _> = next_cleanups.iter().map(|gate| (&gate.id, gate)).collect();
    let mut violations = Vec::new();
    for gate in base_cleanups {
        if caller_is_admin && explicit_cancel_ids.contains(&gate.id) {
            continue;
        }
        let next = next_by_id.get(&gate.id);
        if next.is_some_and(|next| !weakens_gate(gate, next)) {
            continue;
        }
        let remaining: usize = evaluate_cleanup_gate_counts(next_snapshot, gate)
            .values()
            .sum();
        if remaining > 0 {
            violations.push(PolicyViolation {
                rule_id: gate.id.clone(),
                code: "cleanup_tampering".into(),
                path: CONTROL_PATH.into(),
                symbol_id: None,
                reason: format!("cleanup still has {remaining} occurrences under its existing rule"),
                fix_hint: format!(
                    "Finish the cleanup or ask an administrator to run sgp cleanup cancel {} --reason <reason>.",
                    gate.id
                ),
            });
        }
    }
    violations
}

#[cfg(test)]
mod tests;
