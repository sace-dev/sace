//! Hot-swappable [`LanguageAdapter`] slot: the live adapter router of one repo handle (its
//! commit guard and every compiler-pool worker) sits behind an [`AdapterSlot`], so a live adapter
//! promotion (`POST /v1/repos/{repo}/adapters`) replaces the router in place. Open SGP
//! transactions, durable leases, the writer connection and the event bus of the repo all survive;
//! a call already in flight finishes on the router it started with (it holds its own `Arc`).

use crate::{compiler_pool::ValidationActivity, scheduler::LaneScheduler};
use sace_engine::LanguageAdapter;
use sace_model::{Diagnostic, Snapshot, SymbolId};
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, PoisonError, RwLock};

/// Interned adapter labels: [`LanguageAdapter::language`] returns `&str` borrowed from `&self`,
/// which a swappable slot cannot lend out of its lock. Labels are tiny language names (`python`,
/// `polyglot`, ...), interned once per distinct name for the life of the process.
static LABELS: Mutex<BTreeSet<&'static str>> = Mutex::new(BTreeSet::new());

fn intern(label: &str) -> &'static str {
    let mut labels = LABELS.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(existing) = labels.get(label) {
        return existing;
    }
    let leaked: &'static str = Box::leak(label.to_string().into_boxed_str());
    labels.insert(leaked);
    leaked
}

/// See the module docs.
pub struct AdapterSlot {
    inner: Arc<AdapterSlotInner>,
    validation: Option<ValidationActivity>,
    validation_scheduler: Option<Arc<LaneScheduler>>,
}

struct AdapterSlotInner {
    current: RwLock<Arc<dyn LanguageAdapter>>,
    label: RwLock<&'static str>,
}

impl std::fmt::Debug for AdapterSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdapterSlot")
            .field(
                "language",
                &*self
                    .inner
                    .label
                    .read()
                    .unwrap_or_else(PoisonError::into_inner),
            )
            .finish_non_exhaustive()
    }
}

impl AdapterSlot {
    pub fn new(adapter: Arc<dyn LanguageAdapter>) -> Self {
        let label = intern(adapter.language());
        Self {
            inner: Arc::new(AdapterSlotInner {
                current: RwLock::new(adapter),
                label: RwLock::new(label),
            }),
            validation: None,
            validation_scheduler: None,
        }
    }

    pub(crate) fn tracked_validation(
        &self,
        validation: ValidationActivity,
        scheduler: Option<Arc<LaneScheduler>>,
    ) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            validation: Some(validation),
            validation_scheduler: scheduler,
        }
    }

    /// The adapter calls are routed to right now.
    pub fn current(&self) -> Arc<dyn LanguageAdapter> {
        Arc::clone(
            &self
                .inner
                .current
                .read()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }

    /// Route every later call to `next`; returns the previous adapter (its sidecars exit once
    /// the last in-flight call holding it returns).
    pub fn swap(&self, next: Arc<dyn LanguageAdapter>) -> Arc<dyn LanguageAdapter> {
        let label = intern(next.language());
        let mut current = self
            .inner
            .current
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let previous = std::mem::replace(&mut *current, next);
        *self
            .inner
            .label
            .write()
            .unwrap_or_else(PoisonError::into_inner) = label;
        previous
    }
}

// Every method but the three below forwards to the current adapter; the forwarders come from
// the trait's single method list (#296), so a method added to `LanguageAdapter` is forwarded
// without touching this impl instead of silently answering with its default.
sace_engine::delegate_language_adapter! {
    impl LanguageAdapter for AdapterSlot => |this| this.current();

    /// The interned label of the current adapter: a `&str` cannot be lent out of the slot's lock.
    fn language(&self) -> &str {
        *self
            .inner
            .label
            .read()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn validate_scoped(
        &self,
        overlay_snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        self.validate_scoped_with_hints(
            overlay_snapshot,
            to_check,
            ValidationHints::default(),
        )
    }

    /// Admitted by the compile lane and tracked as validation activity.
    fn validate_scoped_with_hints(
        &self,
        overlay_snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
        hints: ValidationHints,
    ) -> Result<(), Vec<Diagnostic>> {
        let _permit = self
            .validation_scheduler
            .as_ref()
            .map(|scheduler| {
                scheduler.try_admit_compile().map_err(|refused| {
                    vec![Diagnostic::not_run(
                        to_check.first().cloned().unwrap_or_default(),
                        0,
                        refused.to_string(),
                        Some("retry once memory is available"),
                    )]
                })
            })
            .transpose()?;
        let _active = self.validation.as_ref().map(ValidationActivity::enter);
        self.current()
            .validate_scoped_with_hints(overlay_snapshot, to_check, hints)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sace_engine::RouterAdapter;

    #[test]
    fn swap_routes_later_calls_and_relabels() {
        let empty: Arc<dyn LanguageAdapter> = Arc::new(RouterAdapter::new());
        let slot = AdapterSlot::new(Arc::clone(&empty));
        assert_eq!(slot.language(), "polyglot");
        assert_eq!(slot.language_for_path("db/schema.sql"), None);
        let sql: Arc<dyn LanguageAdapter> = Arc::new(
            RouterAdapter::new().with("sql", Box::new(sace_adapter_sql::SqlAdapter::new())),
        );
        let previous = slot.swap(sql);
        assert!(Arc::ptr_eq(&previous, &empty));
        assert_eq!(slot.language(), "sql");
        assert_eq!(
            slot.language_for_path("db/schema.sql").as_deref(),
            Some("sql")
        );
        assert_eq!(intern("sql"), intern("sql"));
    }

    /// The slot forwards the capability hooks to the current adapter: an in-memory parse and
    /// the adapter's own visibility vocabulary survive hot swapping.
    #[test]
    fn slot_forwards_parse_in_memory_and_source_conventions() {
        let sql: Arc<dyn LanguageAdapter> = Arc::new(
            RouterAdapter::new().with("sql", Box::new(sace_adapter_sql::SqlAdapter::new())),
        );
        let slot = AdapterSlot::new(Arc::clone(&sql));
        let text = "CREATE TABLE users (id INT);\n";
        let parsed = slot
            .parse_in_memory("db/schema.sql", text)
            .expect("in-memory parse");
        assert_eq!(
            parsed,
            sql.parse_in_memory("db/schema.sql", text).expect("direct")
        );
        let symbol = parsed.symbols.values().next().expect("one table").clone();
        assert_eq!(slot.is_public(&symbol), sql.is_public(&symbol));
        assert!(slot.is_public(&symbol), "{}", symbol.visibility);
        assert_eq!(slot.is_test(&symbol), sql.is_test(&symbol));
        assert_eq!(
            slot.skipped_test_markers(&symbol),
            sql.skipped_test_markers(&symbol)
        );
        assert_eq!(slot.test_probe_markers(), sql.test_probe_markers());
    }
}
