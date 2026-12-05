//! Piggybacked stale-contract warning cursor (SACE v3 §4.3, `models/warnings.qnt`).
//!
//! Enforces the verified delivery invariants:
//! 1. Server cursor advances ONLY for items shown in full (never for `+K more` overflow).
//! 2. Runs on EVERY tool call, including reads.
//! 3. Same `(symbol_id, version_hash)` is never reported twice to the same session.

use crate::adapter::LanguageAdapter;
use crate::store::ObjectStore;
use sace_model::{ContainerId, Snapshot, SymbolId, SymbolVersion, VersionHash};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StaleItem {
    pub symbol_id: SymbolId,
    pub previous_version: VersionHash,
    pub current_version: VersionHash,
}

/// A public symbol that landed on a ref's HEAD in a container this session read there, after it
/// read it (#184). Signature only: never a body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SiblingAddition {
    pub symbol_id: SymbolId,
    pub container_id: ContainerId,
    pub path: String,
    pub name: String,
    pub kind: String,
    /// The contract surface collapsed to one line of at most [`MAX_SIBLING_SIGNATURE_CHARS`].
    pub signature: String,
}

/// Most `sibling_additions` one delivery carries; the rest follow on the next tool call.
pub const MAX_SIBLING_ADDITIONS: usize = 5;

/// Containers one session tracks for `sibling_additions`; the least recently read is evicted.
pub const MAX_TRACKED_CONTAINERS: usize = 64;

/// Longest `SiblingAddition::signature`, in chars.
pub const MAX_SIBLING_SIGNATURE_CHARS: usize = 120;

/// The one-line note a delivery carries only when `sibling_additions` is non-empty.
pub const SIBLING_ADDITIONS_NOTE: &str = "Informational: new public symbols landed in containers you read; reuse if overlapping, otherwise ignore.";

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct WarningDelivery {
    pub shown: Vec<StaleItem>,
    pub overflow_count: usize,
    /// Public symbols that landed in containers this session read, after it read them (#184).
    /// Omitted from the wire when empty, so a clean reply costs zero extra tokens.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sibling_additions: Vec<SiblingAddition>,
    /// Public exports from containers created on this branch since the session's last head (#196).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub branch_additions: Vec<SiblingAddition>,
    /// Staged symbol overlaps with live siblings on the same branch.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub in_flight_overlap: Vec<InFlightOverlap>,
    /// Metadata-only count of previously shown sibling/branch additions reused on this call (#198).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sibling_additions_reused: Option<usize>,
    /// [`SIBLING_ADDITIONS_NOTE`] when `sibling_additions` or `branch_additions` is non-empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl WarningDelivery {
    /// Nothing to deliver across any warning category.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.shown.is_empty()
            && self.overflow_count == 0
            && self.sibling_additions.is_empty()
            && self.branch_additions.is_empty()
            && self.in_flight_overlap.is_empty()
            && self.sibling_additions_reused.is_none()
    }

    /// Append `additions` (each symbol once) and set the note when any are present.
    pub fn add_sibling_additions(&mut self, additions: Vec<SiblingAddition>) {
        for addition in additions {
            if !self
                .sibling_additions
                .iter()
                .any(|known| known.symbol_id == addition.symbol_id)
            {
                self.sibling_additions.push(addition);
            }
        }
        if !self.sibling_additions.is_empty() || !self.branch_additions.is_empty() {
            self.note = Some(SIBLING_ADDITIONS_NOTE.to_string());
        }
    }

    /// Append `branch_additions` (each symbol once) and set the note when any are present.
    pub fn add_branch_additions(&mut self, additions: Vec<SiblingAddition>) {
        for addition in additions {
            if !self
                .branch_additions
                .iter()
                .any(|known| known.symbol_id == addition.symbol_id)
            {
                self.branch_additions.push(addition);
            }
        }
        if !self.sibling_additions.is_empty() || !self.branch_additions.is_empty() {
            self.note = Some(SIBLING_ADDITIONS_NOTE.to_string());
        }
    }
}

/// Per-MCP-session read-set cursor.
#[derive(Debug, Clone, Default)]
pub struct WarningCursor {
    max_shown: usize,
    /// Server's record of the last `version_hash` this session has actually seen per symbol.
    recorded: BTreeMap<SymbolId, VersionHash>,
    /// Containers this session read, per ref, for passive `sibling_additions` (#184).
    siblings: SiblingTracker,
    branch_heads: BTreeMap<String, String>,
    pending_branch_additions: BTreeMap<(String, SymbolId), SiblingAddition>,
    reported_branch_additions: BTreeMap<SymbolId, String>,
    own_writes: BTreeSet<SymbolId>,
    /// Symbol IDs previously delivered via `sibling_additions` or `branch_additions` (#198).
    shown_additions: BTreeSet<SymbolId>,
    /// Subset of `shown_additions` already counted as reused by this session (#198).
    reused_additions: BTreeSet<SymbolId>,
}

/// One container a session read on one ref: every symbol id it already knows there.
#[derive(Debug, Clone, Default)]
struct ReadContainer {
    /// Members at the read snapshot, ids the session read or wrote since, and every addition
    /// already reported or skipped as non-public: never reported again.
    known: BTreeSet<SymbolId>,
    last_read: u64,
    /// Scan on the next call even when the ref's HEAD did not move (just tracked, or the
    /// per-delivery cap left additions for later).
    pending_scan: bool,
}

/// Bounded per-session container read set behind `sibling_additions`, keyed by
/// `(ref_name, container_id)` so additions are always diffed within ONE ref's history.
#[derive(Debug, Clone, Default)]
struct SiblingTracker {
    containers: BTreeMap<(String, ContainerId), ReadContainer>,
    /// HEAD snapshot of each tracked ref at its last scan.
    scanned: BTreeMap<String, String>,
    tick: u64,
}

impl SiblingTracker {
    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.saturating_add(1);
        self.tick
    }

    /// Drop the least recently read containers beyond [`MAX_TRACKED_CONTAINERS`], then forget
    /// the last scan of every ref that no longer has a tracked container.
    fn evict(&mut self) {
        while self.containers.len() > MAX_TRACKED_CONTAINERS {
            let oldest = self
                .containers
                .iter()
                .min_by_key(|(_, entry)| entry.last_read)
                .map(|(key, _)| key.clone());
            let Some(oldest) = oldest else {
                break;
            };
            self.containers.remove(&oldest);
        }
        let containers = &self.containers;
        self.scanned
            .retain(|ref_name, _| containers.keys().any(|(tracked, _)| tracked == ref_name));
    }
}

impl WarningCursor {
    pub fn new(max_shown: usize) -> Self {
        Self {
            max_shown: max_shown.max(1),
            recorded: BTreeMap::new(),
            ..Self::default()
        }
    }

    pub fn recorded(&self) -> &BTreeMap<SymbolId, VersionHash> {
        &self.recorded
    }

    /// Evaluate staleness on ANY tool call (`reads_returned` = symbols directly returned by this
    /// call; empty for writes/searches). Returns bounded warnings and advances `recorded` ONLY
    /// for `reads_returned ∪ shown` (never overflow!).
    pub fn on_tool_call(
        &mut self,
        head: &Snapshot,
        reads_returned: &BTreeSet<SymbolId>,
    ) -> WarningDelivery {
        let mut stale: Vec<StaleItem> = Vec::new();
        for (sym_id, seen_ver) in &self.recorded {
            // If this call is directly returning the fresh symbol, don't duplicate it as a warning.
            if reads_returned.contains(sym_id) {
                continue;
            }
            let current_ver = head
                .symbols
                .get(sym_id)
                .map(|sv| sv.version_hash.clone())
                .unwrap_or_default();
            if &current_ver != seen_ver {
                stale.push(StaleItem {
                    symbol_id: sym_id.clone(),
                    previous_version: seen_ver.clone(),
                    current_version: current_ver,
                });
            }
        }

        let total_stale = stale.len();
        let shown: Vec<StaleItem> = stale.into_iter().take(self.max_shown).collect();
        let overflow_count = total_stale.saturating_sub(shown.len());

        // Advance cursor ONLY for directly returned reads + items shown in full!
        for sym_id in reads_returned {
            let cur = head
                .symbols
                .get(sym_id)
                .map(|sv| sv.version_hash.clone())
                .unwrap_or_default();
            self.recorded.insert(sym_id.clone(), cur);
        }
        for item in &shown {
            self.recorded
                .insert(item.symbol_id.clone(), item.current_version.clone());
        }

        WarningDelivery {
            shown,
            overflow_count,
            ..WarningDelivery::default()
        }
    }

    /// `O(|read_set`|) RAM variant of `on_tool_call` querying ONLY tracked `symbol_id` versions from
    /// `store` (never loads a full 100k-symbol `Snapshot` on every MCP call!). Also piggybacks the
    /// session's pending `sibling_additions` (#184), scanned per tracked ref, not `snapshot_id`.
    pub fn on_tool_call_store(
        &mut self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        snapshot_id: &str,
        reads_returned: &BTreeSet<SymbolId>,
    ) -> WarningDelivery {
        self.on_tool_call_store_for_ref(store, adapter, None, snapshot_id, reads_returned)
    }

    /// Like [`Self::on_tool_call_store`], and when `ref_name` is a branch ref, also piggybacks
    /// capped `branch_additions` (public exports from newly created containers on that branch,
    /// #196) and passive metadata-only `sibling_additions_reused` count (#198). Whether an
    /// addition is public is the adapter's call ([`LanguageAdapter::is_public`]).
    pub fn on_tool_call_store_for_ref(
        &mut self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        ref_name: Option<&str>,
        snapshot_id: &str,
        reads_returned: &BTreeSet<SymbolId>,
    ) -> WarningDelivery {
        let reused_delta = self.record_symbol_reuse(reads_returned);
        let siblings = self.sibling_additions_store(store, adapter);
        let branch = ref_name
            .map(|r| self.branch_additions_store(store, adapter, r, snapshot_id))
            .unwrap_or_default();
        for item in siblings.iter().chain(&branch) {
            self.shown_additions.insert(item.symbol_id.clone());
        }
        let mut needed: BTreeSet<SymbolId> = self.recorded.keys().cloned().collect();
        needed.extend(reads_returned.iter().cloned());
        if needed.is_empty() {
            let mut delivery = WarningDelivery::default();
            delivery.add_sibling_additions(siblings);
            delivery.add_branch_additions(branch);
            if reused_delta > 0 {
                delivery.sibling_additions_reused = Some(reused_delta);
            }
            return delivery;
        }
        let versions = store
            .symbol_versions_in_snapshot(snapshot_id, &needed)
            .unwrap_or_default();

        let mut stale: Vec<StaleItem> = Vec::new();
        for (sym_id, seen_ver) in &self.recorded {
            if reads_returned.contains(sym_id) {
                continue;
            }
            let current_ver = versions.get(sym_id).cloned().unwrap_or_default();
            if &current_ver != seen_ver {
                stale.push(StaleItem {
                    symbol_id: sym_id.clone(),
                    previous_version: seen_ver.clone(),
                    current_version: current_ver,
                });
            }
        }

        let total_stale = stale.len();
        let shown: Vec<StaleItem> = stale.into_iter().take(self.max_shown).collect();
        let overflow_count = total_stale.saturating_sub(shown.len());

        for sym_id in reads_returned {
            let cur = versions.get(sym_id).cloned().unwrap_or_default();
            self.recorded.insert(sym_id.clone(), cur);
        }
        for item in &shown {
            self.recorded
                .insert(item.symbol_id.clone(), item.current_version.clone());
        }

        let mut delivery = WarningDelivery {
            shown,
            overflow_count,
            sibling_additions_reused: (reused_delta > 0).then_some(reused_delta),
            ..WarningDelivery::default()
        };
        delivery.add_sibling_additions(siblings);
        delivery.add_branch_additions(branch);
        delivery
    }

    /// Count previously shown sibling/branch addition symbol IDs now read or referenced by this
    /// session (deduplicated per symbol ID; metadata-only for #198 telemetry).
    pub fn record_symbol_reuse<'a>(
        &mut self,
        used: impl IntoIterator<Item = &'a SymbolId>,
    ) -> usize {
        if self.shown_additions.is_empty() {
            return 0;
        }
        let mut newly_reused = 0usize;
        for id in used {
            if self.shown_additions.contains(id) && self.reused_additions.insert(id.clone()) {
                newly_reused += 1;
            }
        }
        newly_reused
    }

    /// Track the containers of `read` (live symbols a read returned from `snapshot_id` of
    /// `ref_name`) for `sibling_additions`: a newly tracked container knows every member it had
    /// at `snapshot_id`; an already tracked one only learns the returned ids. A no-op when
    /// `ref_name` is not a ref (a commit id never gains members). Best-effort: a store error only
    /// skips that container.
    pub fn track_read_containers(
        &mut self,
        store: &dyn ObjectStore,
        ref_name: &str,
        snapshot_id: &str,
        read: &BTreeMap<SymbolId, SymbolVersion>,
    ) {
        if read.is_empty() || store.get_ref(ref_name).is_err() {
            return;
        }
        let mut by_container: BTreeMap<&ContainerId, Vec<&SymbolId>> = BTreeMap::new();
        for sv in read.values().filter(|sv| sv.alive) {
            by_container
                .entry(&sv.container_id)
                .or_default()
                .push(&sv.symbol_id);
        }
        for (container_id, ids) in by_container {
            let tick = self.siblings.next_tick();
            let key = (ref_name.to_string(), container_id.clone());
            if let Some(entry) = self.siblings.containers.get_mut(&key) {
                entry.known.extend(ids.into_iter().cloned());
                entry.last_read = tick;
                continue;
            }
            let Ok(members) = store.container_members_in_snapshot(snapshot_id, container_id) else {
                continue;
            };
            let mut known: BTreeSet<SymbolId> =
                members.into_iter().map(|sv| sv.symbol_id).collect();
            known.extend(ids.into_iter().cloned());
            let entry = ReadContainer {
                known,
                last_read: tick,
                pending_scan: true,
            };
            self.siblings.containers.insert(key, entry);
        }
        self.siblings.evict();
    }

    /// Mark `written` (symbols this session's own commit wrote, at `snapshot_id`) as known in
    /// every tracked container holding them: a session is never told about its own additions.
    pub fn note_own_writes(
        &mut self,
        store: &dyn ObjectStore,
        snapshot_id: &str,
        written: &BTreeSet<SymbolId>,
    ) {
        self.own_writes.extend(written.iter().cloned());
        if written.is_empty() || self.siblings.containers.is_empty() {
            return;
        }
        let Ok(written) = store.get_symbols_in_snapshot(snapshot_id, written) else {
            return;
        };
        for ((_, container_id), entry) in &mut self.siblings.containers {
            entry.known.extend(
                written
                    .values()
                    .filter(|sv| &sv.container_id == container_id)
                    .map(|sv| sv.symbol_id.clone()),
            );
        }
    }

    /// Fold the container tracking of `other` (a detached read's scratch cursor) into this one.
    /// A container this cursor already tracks learns only the ids `other` actually returned, so
    /// additions that landed since this cursor's own read are still reported.
    pub fn merge_sibling_tracking(&mut self, other: &Self) {
        for (key, theirs) in &other.siblings.containers {
            let tick = self.siblings.next_tick();
            if let Some(entry) = self.siblings.containers.get_mut(key) {
                entry.known.extend(
                    theirs
                        .known
                        .iter()
                        .filter(|id| other.recorded.contains_key(*id))
                        .cloned(),
                );
                entry.last_read = tick;
            } else {
                let entry = ReadContainer {
                    known: theirs.known.clone(),
                    last_read: tick,
                    pending_scan: true,
                };
                self.siblings.containers.insert(key.clone(), entry);
            }
        }
        self.siblings.evict();
    }

    /// Put `additions` back as unreported (they rode a reply that was discarded or truncated):
    /// the next tool call scans their containers again and delivers them.
    pub fn unreport_sibling_additions(&mut self, additions: &[SiblingAddition]) {
        for addition in additions {
            for ((_, container_id), entry) in &mut self.siblings.containers {
                if *container_id == addition.container_id && entry.known.remove(&addition.symbol_id)
                {
                    entry.pending_scan = true;
                }
            }
        }
    }

    fn format_addition(symbol: SymbolVersion, path: String) -> SiblingAddition {
        SiblingAddition {
            signature: one_line_signature(&symbol.contract.surface, &symbol.display_name),
            symbol_id: symbol.symbol_id,
            container_id: symbol.container_id,
            path,
            name: symbol.display_name,
            kind: symbol.kind,
        }
    }

    /// Deliver public exports from containers absent at this session's previous head on `ref_name`.
    /// Keep capped entries pending on that ref so they can ride a later reply.
    pub fn branch_additions_store(
        &mut self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        ref_name: &str,
        head: &str,
    ) -> Vec<SiblingAddition> {
        if store.get_ref(ref_name).is_err() {
            return Vec::new();
        }
        let previous = self
            .branch_heads
            .insert(ref_name.to_string(), head.to_string());
        if let Some(previous) = previous.filter(|previous| previous != head) {
            self.collect_branch_additions(store, adapter, ref_name, &previous, head);
        }
        let mut out = Vec::new();
        while out.len() < MAX_SIBLING_ADDITIONS {
            let Some(key) = self
                .pending_branch_additions
                .range((ref_name.to_string(), String::new())..)
                .next()
                .map(|(key, _)| key.clone())
                .filter(|(branch, _)| branch == ref_name)
            else {
                break;
            };
            let Some(addition) = self.pending_branch_additions.remove(&key) else {
                break;
            };
            if self.own_writes.contains(&addition.symbol_id)
                || self
                    .reported_branch_additions
                    .contains_key(&addition.symbol_id)
            {
                continue;
            }
            if let Ok(Some(symbol)) = store.get_symbol_in_snapshot(head, &addition.symbol_id)
                && symbol.alive
                && symbol.container_id == addition.container_id
                && adapter.is_public(&symbol)
            {
                self.reported_branch_additions
                    .insert(symbol.symbol_id.clone(), key.0);
                out.push(Self::format_addition(symbol, addition.path));
            }
        }
        out
    }

    fn collect_branch_additions(
        &mut self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        ref_name: &str,
        previous: &str,
        head: &str,
    ) {
        let containers = match store.changed_containers_between(previous, head) {
            Ok(Some(changed)) => store.get_containers_in_snapshot(head, &changed),
            _ => store
                .list_containers_in_snapshot(head, "")
                .map(|containers| {
                    containers
                        .into_iter()
                        .map(|c| (c.container_id.clone(), c))
                        .collect()
                }),
        };
        let Ok(containers) = containers else {
            return;
        };
        let ids = containers.keys().cloned().collect();
        let Ok(previous_containers) = store.get_containers_in_snapshot(previous, &ids) else {
            return;
        };
        for (id, container) in containers {
            if previous_containers.contains_key(&id) {
                continue;
            }
            let Ok(members) = store.container_members_in_snapshot(head, &id) else {
                continue;
            };
            for symbol in members
                .into_iter()
                .filter(|symbol| symbol.alive && adapter.is_public(symbol))
            {
                self.pending_branch_additions.insert(
                    (ref_name.to_string(), symbol.symbol_id.clone()),
                    Self::format_addition(symbol, container.path_meta.clone()),
                );
            }
        }
    }

    /// Requeue hints removed from a reply when several tool responses were combined.
    pub fn unreport_branch_additions(&mut self, additions: Vec<SiblingAddition>) {
        for addition in additions {
            if let Some(branch) = self.reported_branch_additions.remove(&addition.symbol_id) {
                self.pending_branch_additions
                    .insert((branch, addition.symbol_id.clone()), addition);
            }
        }
    }

    /// Public symbols that landed, since this session read them, in its tracked containers on
    /// each tracked ref's HEAD: at most [`MAX_SIBLING_ADDITIONS`], each at most once. A ref whose
    /// HEAD did not move since its last scan costs no container read.
    fn sibling_additions_store(
        &mut self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
    ) -> Vec<SiblingAddition> {
        let refs: BTreeSet<String> = self
            .siblings
            .containers
            .keys()
            .map(|(ref_name, _)| ref_name.clone())
            .collect();
        let mut out = Vec::new();
        for ref_name in refs {
            let Some(head) = ref_head_snapshot(store, &ref_name) else {
                continue;
            };
            let changed = match self.siblings.scanned.get(&ref_name) {
                Some(previous) if *previous == head => Some(BTreeSet::new()),
                Some(previous) => store
                    .changed_containers_between(previous, &head)
                    .ok()
                    .flatten(),
                None => None,
            };
            for ((tracked_ref, container_id), entry) in &mut self.siblings.containers {
                if *tracked_ref != ref_name {
                    continue;
                }
                let due = entry.pending_scan
                    || match &changed {
                        Some(set) => set.contains(container_id),
                        None => true,
                    };
                if due {
                    entry.pending_scan =
                        !scan_container(store, adapter, &head, container_id, entry, &mut out);
                }
            }
            self.siblings.scanned.insert(ref_name, head);
        }
        out
    }
}

/// Diff `container_id` at `head` against `entry.known`, pushing public additions to `out` (up
/// to [`MAX_SIBLING_ADDITIONS`] in total). Returns whether every new member was settled:
/// `false` when the cap left public additions for the next call or the store failed.
fn scan_container(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    head: &str,
    container_id: &ContainerId,
    entry: &mut ReadContainer,
    out: &mut Vec<SiblingAddition>,
) -> bool {
    let Ok(members) = store.container_members_in_snapshot(head, container_id) else {
        return false;
    };
    let mut fresh: Vec<SymbolVersion> = members
        .into_iter()
        .filter(|sv| sv.alive && !entry.known.contains(&sv.symbol_id))
        .collect();
    if fresh.is_empty() {
        return true;
    }
    fresh.sort_by(|a, b| {
        a.order_rank
            .cmp(&b.order_rank)
            .then_with(|| a.symbol_id.cmp(&b.symbol_id))
    });
    let mut path: Option<String> = None;
    let mut settled = true;
    for sv in fresh {
        if !adapter.is_public(&sv) {
            entry.known.insert(sv.symbol_id);
            continue;
        }
        if out.len() >= MAX_SIBLING_ADDITIONS {
            settled = false;
            continue;
        }
        let path = path
            .get_or_insert_with(|| container_path(store, head, container_id))
            .clone();
        entry.known.insert(sv.symbol_id.clone());
        out.push(WarningCursor::format_addition(sv, path));
    }
    settled
}

/// `surface` (else `fallback`) with all whitespace runs collapsed to one space, cut to at most
/// [`MAX_SIBLING_SIGNATURE_CHARS`] chars (char-safe, ending in `…` when cut).
fn one_line_signature(surface: &str, fallback: &str) -> String {
    let collapse = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut line = collapse(surface);
    if line.is_empty() {
        line = collapse(fallback);
    }
    if line.chars().count() <= MAX_SIBLING_SIGNATURE_CHARS {
        return line;
    }
    let mut cut: String = line
        .chars()
        .take(MAX_SIBLING_SIGNATURE_CHARS.saturating_sub(1))
        .collect();
    cut.push('…');
    cut
}

/// The snapshot `ref_name`'s HEAD commit points at, when `ref_name` is a live ref.
fn ref_head_snapshot(store: &dyn ObjectStore, ref_name: &str) -> Option<String> {
    let commit_id = store.get_ref(ref_name).ok()?;
    store
        .get_commit(&commit_id)
        .ok()
        .map(|commit| commit.snapshot_id)
}

/// `container_id`'s path in `snapshot_id` (empty when the store cannot say).
fn container_path(
    store: &dyn ObjectStore,
    snapshot_id: &str,
    container_id: &ContainerId,
) -> String {
    let ids = BTreeSet::from([container_id.clone()]);
    match store.get_containers_in_snapshot(snapshot_id, &ids) {
        Ok(mut found) => match found.remove(container_id) {
            Some(container) => container.path_meta,
            None => String::new(),
        },
        Err(_) => String::new(),
    }
}

/// An advisory that another open transaction has staged this symbol.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InFlightOverlap {
    pub symbol_id: SymbolId,
    pub sibling_session_id: String,
    pub sibling_intent: String,
    pub hint: String,
}

#[cfg(test)]
mod sibling_tests;
