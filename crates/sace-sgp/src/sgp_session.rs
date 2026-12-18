//! Per-session state shared by SGP calls.

use std::collections::VecDeque;

/// Maximum number of symbol handles retained by one session.
pub const MAX_SESSION_HANDLES: usize = 1024;

/// Maximum number of evicted handles whose symbol a session still remembers.
pub const MAX_HANDLE_TOMBSTONES: usize = 4096;

/// What a session still knows about a handle it no longer retains.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvictedHandle {
    /// The symbol the handle named when it was retired.
    pub symbol_id: String,
    /// A `path::Name` selector for the symbol, when one was known.
    pub selector: Option<String>,
}

/// Result of resolving a symbol handle within its session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandleLookup {
    /// The handle still names this symbol.
    Found(String),
    /// The session issued this handle but no longer retains it. Carries the symbol it
    /// named while its tombstone is still remembered.
    Evicted(Option<EvictedHandle>),
    /// The handle was malformed or never issued in this session.
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct HandleEntry {
    index: usize,
    symbol_id: String,
    selector: Option<String>,
}

impl HandleEntry {
    fn evicted(&self) -> EvictedHandle {
        EvictedHandle {
            symbol_id: self.symbol_id.clone(),
            selector: self.selector.clone(),
        }
    }
}

/// Session-scoped handles and the active ref used by SGP.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SgpSessionState {
    next_index: usize,
    handles: VecDeque<HandleEntry>,
    tombstones: VecDeque<HandleEntry>,
    capacity: Option<usize>,
    active_ref: Option<String>,
}

impl SgpSessionState {
    /// Create a session with a smaller handle cache when needed.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            capacity: Some(capacity.clamp(1, MAX_SESSION_HANDLES)),
            ..Self::default()
        }
    }

    /// Assign or refresh a handle for a symbol.
    pub fn insert_handle(&mut self, symbol_id: &str) -> String {
        self.insert_handle_with_selector(symbol_id, None)
    }

    /// Assign or refresh a handle for a symbol, remembering a `path::Name` selector for it so
    /// a later `stale_handle` error can name the symbol.
    pub fn insert_handle_with_selector(
        &mut self,
        symbol_id: &str,
        selector: Option<&str>,
    ) -> String {
        if let Some(position) = self
            .handles
            .iter()
            .position(|entry| entry.symbol_id == symbol_id)
            && let Some(mut entry) = self.handles.remove(position)
        {
            if let Some(selector) = selector {
                entry.selector = Some(selector.to_owned());
            }
            let index = entry.index;
            self.handles.push_back(entry);
            return format!("@s{index}");
        }

        let Some(index) = self.next_index.checked_add(1) else {
            return symbol_id.to_owned();
        };
        self.next_index = index;
        if self.handles.len() >= self.capacity.unwrap_or(MAX_SESSION_HANDLES)
            && let Some(evicted) = self.handles.pop_front()
        {
            self.retire(evicted);
        }
        self.handles.push_back(HandleEntry {
            index,
            symbol_id: symbol_id.to_owned(),
            selector: selector.map(ToOwned::to_owned),
        });
        format!("@s{index}")
    }

    fn retire(&mut self, entry: HandleEntry) {
        if self.tombstones.len() >= MAX_HANDLE_TOMBSTONES {
            self.tombstones.pop_front();
        }
        self.tombstones.push_back(entry);
    }

    /// Resolve a handle and refresh it if still retained.
    ///
    /// An evicted handle is never resolved transparently, even while its tombstone still
    /// names the symbol: the caller gets `Evicted` with that symbol so it can re-read it.
    pub fn get_handle(&mut self, handle: &str) -> HandleLookup {
        let Some(index) = handle
            .strip_prefix("@s")
            .and_then(|index| index.parse::<usize>().ok())
        else {
            return HandleLookup::Unknown;
        };
        if let Some(position) = self.handles.iter().position(|entry| entry.index == index)
            && let Some(entry) = self.handles.remove(position)
        {
            let symbol_id = entry.symbol_id.clone();
            self.handles.push_back(entry);
            return HandleLookup::Found(symbol_id);
        }
        if (1..=self.next_index).contains(&index) {
            HandleLookup::Evicted(
                self.tombstones
                    .iter()
                    .rev()
                    .find(|entry| entry.index == index)
                    .map(HandleEntry::evicted),
            )
        } else {
            HandleLookup::Unknown
        }
    }

    /// Return the session's remembered ref.
    #[must_use]
    pub fn active_ref(&self) -> Option<&str> {
        self.active_ref.as_deref()
    }

    /// Remember the ref to use on subsequent calls.
    pub fn set_active_ref(&mut self, ref_name: impl Into<String>) {
        self.active_ref = Some(ref_name.into());
    }

    /// Forget cached handles and the ref while keeping old handle numbers retired. Retired
    /// handles keep a tombstone so a later `stale_handle` error still names their symbol.
    pub fn clear(&mut self) {
        while let Some(entry) = self.handles.pop_front() {
            self.retire(entry);
        }
        self.active_ref = None;
    }
}

#[cfg(test)]
#[path = "sgp_session_tests.rs"]
mod tests;

/// Fresh values for symbols that hit a write conflict at the commit boundary.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct WriteConflictDetail {
    pub code: &'static str,
    pub head_commit: String,
    pub conflicting_symbols: Vec<sace_model::SymbolId>,
    pub fresh_symbols: Vec<serde_json::Value>,
}

impl WriteConflictDetail {
    /// Return fresh values for a write conflict reported by the `CommitEngine`.
    pub fn write(
        store: &dyn sace_engine::ObjectStore,
        target_ref: &str,
        symbols: Vec<sace_model::SymbolId>,
    ) -> Result<Self, sace_engine::StoreError> {
        let head_commit = store.get_ref(target_ref)?;
        let snapshot = store.get_commit(&head_commit)?.snapshot_id;
        let ids = symbols.iter().cloned().collect();
        let current = store.get_symbols_in_snapshot(&snapshot, &ids)?;
        let fresh_symbols = symbols
            .iter()
            .map(|sid| {
                current.get(sid).filter(|sv| sv.alive).map_or_else(
                    || serde_json::json!({ "symbol_id": sid, "alive": false }),
                    |sv| crate::read_symbols::slim_symbol_value(sv, false),
                )
            })
            .collect();
        Ok(Self {
            code: "WriteConflict",
            head_commit,
            conflicting_symbols: symbols,
            fresh_symbols,
        })
    }

    #[must_use]
    pub fn into_result(self) -> serde_json::Value {
        let error = format!("{} on symbols: {:?}", self.code, self.conflicting_symbols);
        let mut result = serde_json::json!(self);
        result["error"] = serde_json::json!(error);
        result["conflict"] = serde_json::Value::Bool(true);
        result
    }
}

/// Per-session warning cursor and SGP handle state.
#[derive(Debug, Clone)]
pub struct SessionCursor {
    pub(crate) warnings: crate::WarningCursor,
    /// SGP handles and active ref of this session (#240).
    pub(crate) sgp: SgpSessionState,
}

impl SessionCursor {
    #[must_use]
    pub fn new(max_warnings: usize) -> Self {
        Self {
            warnings: crate::WarningCursor::new(max_warnings),
            sgp: SgpSessionState::default(),
        }
    }

    pub(crate) fn observe(
        &mut self,
        store: &dyn sace_engine::ObjectStore,
        ref_name: &str,
        snapshot: &str,
        reads: &std::collections::BTreeSet<sace_model::SymbolId>,
    ) -> Result<(), sace_engine::StoreError> {
        if !reads.is_empty() {
            let current = store.get_symbols_in_snapshot(snapshot, reads)?;
            self.warnings
                .track_read_containers(store, ref_name, snapshot, &current);
        }
        Ok(())
    }

    /// Mark the symbols a successful `commit` `result` wrote as this session's own, so they
    /// never come back to it as `sibling_additions` (#184).
    pub(crate) fn note_commit(
        &mut self,
        store: &dyn sace_engine::ObjectStore,
        result: &serde_json::Value,
    ) {
        let Some(snapshot) = result
            .get("snapshot_id")
            .and_then(serde_json::Value::as_str)
        else {
            return;
        };
        let written: std::collections::BTreeSet<sace_model::SymbolId> = result
            .get("written_symbols")
            .and_then(serde_json::Value::as_array)
            .map(|ids| {
                ids.iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default();
        self.note_own_writes(store, snapshot, &written);
    }

    /// Mark `written` (this session's own commit at `snapshot_id`) as known, so those symbols
    /// never come back to it as `sibling_additions`.
    pub fn note_own_writes(
        &mut self,
        store: &dyn sace_engine::ObjectStore,
        snapshot_id: &str,
        written: &std::collections::BTreeSet<sace_model::SymbolId>,
    ) {
        self.warnings.note_own_writes(store, snapshot_id, written);
    }

    /// Keep at most `MAX_SIBLING_ADDITIONS` on a reply that merged several per-step deliveries.
    pub(crate) fn cap_sibling_additions(&mut self, delivery: &mut sace_engine::WarningDelivery) {
        let cap = sace_engine::warnings::MAX_SIBLING_ADDITIONS;
        if delivery.sibling_additions.len() > cap {
            let overflow = delivery.sibling_additions.split_off(cap);
            self.warnings.unreport_sibling_additions(&overflow);
        }
        if delivery.branch_additions.len() > cap {
            let overflow = delivery.branch_additions.split_off(cap);
            self.warnings.unreport_branch_additions(overflow);
        }
    }

    pub(crate) fn on_tool_call_store_for_ref(
        &mut self,
        store: &dyn sace_engine::ObjectStore,
        adapter: &dyn sace_engine::LanguageAdapter,
        ref_name: &str,
        snapshot: &str,
        reads: &std::collections::BTreeSet<sace_model::SymbolId>,
    ) -> sace_engine::WarningDelivery {
        self.warnings
            .on_tool_call_store_for_ref(store, adapter, Some(ref_name), snapshot, reads)
    }

    /// Fold a detached read's watched containers into this session.
    pub fn merge_observations(&mut self, other: &Self) {
        self.warnings.merge_sibling_tracking(&other.warnings);
    }
}
