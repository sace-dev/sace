//! Snapshot heap-size estimation and LRU cache eviction internals.

use crate::BoundedSnapshotCache;
use sace_model::{Container, Snapshot, SnapshotId, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

pub(crate) const MAX_CACHED_SNAP_SYMS: usize = 2_000;

// Two adjacent Command snapshots have just over one million symbols between them.
const LARGE_SNAPSHOT_CAPACITY: usize = 2;

const MAX_LARGE_SNAPSHOT_SYMBOLS: usize = 1_100_000;
const MAX_LARGE_SNAPSHOT_BYTES: usize = 1536 * 1024 * 1024;

/// Conservative estimate of a [`Snapshot`]'s heap footprint in bytes for byte-budgeted LRU
/// eviction in [`BoundedSnapshotCache`] (issue #301).
pub(crate) fn estimate_snapshot_bytes(snap: &Snapshot) -> usize {
    let mut total = size_of::<Snapshot>().saturating_add(snap.snapshot_id.len());
    for (sid, sv) in &snap.symbols {
        let sym_bytes = size_of::<SymbolVersion>()
            .saturating_add(64)
            .saturating_add(sid.len())
            .saturating_add(sv.symbol_id.len())
            .saturating_add(sv.language.len())
            .saturating_add(sv.kind.len())
            .saturating_add(sv.display_name.len())
            .saturating_add(sv.namespace.len())
            .saturating_add(sv.container_id.len())
            .saturating_add(sv.parent_id.as_ref().map_or(0, String::len))
            .saturating_add(sv.visibility.len())
            .saturating_add(sv.body.len())
            .saturating_add(sv.doc.len())
            .saturating_add(sv.contract.surface.len())
            .saturating_add(sv.contract.contract_hash.len())
            .saturating_add(sv.body_hash.len())
            .saturating_add(sv.version_hash.len())
            .saturating_add(
                sv.refs
                    .len()
                    .saturating_mul(size_of::<sace_model::DependencyEdge>().saturating_add(32)),
            );
        total = total.saturating_add(sym_bytes);
    }
    for (cid, ctr) in &snap.containers {
        let members_bytes: usize = ctr
            .members
            .iter()
            .map(String::len)
            .fold(0, usize::saturating_add);
        let imports_bytes: usize = ctr
            .external_imports
            .iter()
            .map(String::len)
            .fold(0, usize::saturating_add);
        let ctr_bytes = size_of::<Container>()
            .saturating_add(64)
            .saturating_add(cid.len())
            .saturating_add(ctr.container_id.len())
            .saturating_add(ctr.language.len())
            .saturating_add(ctr.kind.len())
            .saturating_add(ctr.path_meta.len())
            .saturating_add(ctr.container_hash.len())
            .saturating_add(members_bytes)
            .saturating_add(imports_bytes);
        total = total.saturating_add(ctr_bytes);
    }
    total
}

impl BoundedSnapshotCache {
    pub(crate) fn get(&mut self, id: &str) -> Option<Arc<Snapshot>> {
        if let Some(index) = self.large.iter().position(|(key, _, _)| key == id)
            && let Some(entry) = self.large.remove(index)
        {
            let snap = Arc::clone(&entry.2);
            self.large.push_back(entry);
            return Some(snap);
        }
        let snap = Arc::clone(&self.entries.get(id)?.1);
        self.touch(id);
        Some(snap)
    }

    pub(crate) fn contains(&self, id: &str) -> bool {
        self.large.iter().any(|(key, _, _)| key == id) || self.entries.contains_key(id)
    }

    pub(crate) fn insert(&mut self, id: SnapshotId, snap: impl Into<Arc<Snapshot>>) {
        if self.capacity == 0 || self.max_bytes == 0 {
            return;
        }
        let snap = snap.into();
        let symbol_count = snap.symbols.len();
        if symbol_count > MAX_LARGE_SNAPSHOT_SYMBOLS {
            return;
        }
        let bytes = estimate_snapshot_bytes(&snap);
        if symbol_count > MAX_CACHED_SNAP_SYMS {
            if bytes <= MAX_LARGE_SNAPSHOT_BYTES {
                self.large.retain(|(key, _, _)| *key != id);
                while self.large.len() >= LARGE_SNAPSHOT_CAPACITY
                    || self
                        .large
                        .iter()
                        .map(|(_, size, _)| size)
                        .sum::<usize>()
                        .saturating_add(bytes)
                        > MAX_LARGE_SNAPSHOT_BYTES
                    || self
                        .large
                        .iter()
                        .map(|(_, _, s)| s.symbols.len())
                        .sum::<usize>()
                        + symbol_count
                        > MAX_LARGE_SNAPSHOT_SYMBOLS
                {
                    self.large.pop_front();
                }
                self.large.push_back((id, bytes, snap));
            }
            return;
        }
        if bytes > self.max_bytes {
            return;
        }
        if let Some((old_bytes, _)) = self.entries.remove(&id) {
            self.used_bytes = self.used_bytes.saturating_sub(old_bytes);
            if let Some(pos) = self.order.iter().position(|x| x == &id) {
                let _ = self.order.remove(pos);
            }
        }
        while self.entries.len() >= self.capacity
            || self.used_bytes.saturating_add(bytes) > self.max_bytes
        {
            if let Some(victim) = self.order.pop_front() {
                if let Some((evicted_bytes, _)) = self.entries.remove(&victim) {
                    self.used_bytes = self.used_bytes.saturating_sub(evicted_bytes);
                }
            } else {
                break;
            }
        }
        self.used_bytes = self.used_bytes.saturating_add(bytes);
        self.order.push_back(id.clone());
        self.entries.insert(id, (bytes, snap));
    }

    pub(crate) fn touch(&mut self, id: &str) {
        if let Some(pos) = self.order.iter().position(|x| x == id)
            && let Some(key) = self.order.remove(pos)
        {
            self.order.push_back(key);
        }
    }

    pub(crate) fn retain_only(&mut self, keep: &BTreeSet<SnapshotId>) {
        self.large.retain(|(id, _, _)| keep.contains(id));
        self.entries.retain(|k, _| keep.contains(k));
        self.order.retain(|k| keep.contains(k));
        self.used_bytes = self
            .entries
            .values()
            .map(|(bytes, _)| *bytes)
            .fold(0, usize::saturating_add);
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len() + self.large.len()
    }

    pub(crate) fn total_capacity(&self) -> usize {
        if self.capacity == 0 || self.max_bytes == 0 {
            return self.capacity;
        }
        self.capacity.saturating_add(LARGE_SNAPSHOT_CAPACITY)
    }
}

impl BoundedSnapshotCache {
    pub(crate) fn with_max_bytes(capacity: usize, max_bytes: usize) -> Self {
        Self {
            capacity,
            max_bytes,
            used_bytes: 0,
            order: VecDeque::new(),
            entries: BTreeMap::new(),
            large: VecDeque::new(),
        }
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.large.clear();
        self.order.clear();
        self.used_bytes = 0;
    }

    #[cfg(test)]
    pub(crate) fn used_bytes(&self) -> usize {
        self.used_bytes
            .saturating_add(self.large.iter().map(|(_, size, _)| size).sum())
    }
}
