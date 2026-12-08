//! Memory ceiling for one synchronous source sync, checked at every batch boundary.

use std::cell::RefCell;

const MIB: u64 = 1024 * 1024;

/// Conservative ceiling when live pressure readings are unavailable.
pub const UNSAMPLED_LIMIT_MB: u64 = 256;

type Limit = Box<dyn Fn() -> u64>;

thread_local! {
    static LIMIT: RefCell<Option<Limit>> = const { RefCell::new(None) };
}

struct Restore(Option<Limit>);

impl Drop for Restore {
    fn drop(&mut self) {
        let _ = LIMIT.with(|limit| limit.replace(self.0.take()));
    }
}

/// Scope a live batch ceiling in bytes to a synchronous sync job and restore the previous ceiling
/// on every exit. The planner reads it on the coordinator thread before spawning parser workers.
#[must_use = "dropping the scope restores the previous batch ceiling"]
pub fn scope_batch_limit(limit: impl Fn() -> u64 + 'static) -> impl Drop {
    Restore(LIMIT.with(|current| current.replace(Some(Box::new(limit)))))
}

/// The current live ceiling in bytes. Zero asks the planner to stop before its next allocation.
#[must_use]
pub fn batch_limit_bytes() -> u64 {
    LIMIT.with(|limit| {
        limit
            .borrow()
            .as_ref()
            .map_or(UNSAMPLED_LIMIT_MB * MIB, |read| read())
    })
}

/// Give an offline sync the conservative ceiling and one parser worker. A hosted job keeps
/// its current live admission ceiling.
#[must_use = "keep the scope alive for the sync job"]
pub fn scope_default_batch_limit() -> Option<impl Drop> {
    (!is_scoped()).then(|| scope_batch_limit(|| UNSAMPLED_LIMIT_MB * MIB))
}

pub(crate) fn is_scoped() -> bool {
    LIMIT.with(|limit| limit.borrow().is_some())
}

#[cfg(test)]
mod tests {
    use super::{MIB, UNSAMPLED_LIMIT_MB, batch_limit_bytes, is_scoped, scope_batch_limit};
    use std::cell::Cell;
    use std::rc::Rc;

    #[test]
    fn scope_observes_changed_ceiling_and_restores_default() {
        let fallback = UNSAMPLED_LIMIT_MB * MIB;
        assert_eq!(batch_limit_bytes(), fallback);
        assert!(!is_scoped());
        let ceiling = Rc::new(Cell::new(200 * MIB));
        let reading = Rc::clone(&ceiling);
        {
            let _scope = scope_batch_limit(move || reading.get());
            assert!(is_scoped());
            assert_eq!(batch_limit_bytes(), 200 * MIB);
            ceiling.set(0);
            assert_eq!(batch_limit_bytes(), 0);
            {
                let _nested = scope_batch_limit(|| MIB);
                assert_eq!(batch_limit_bytes(), MIB);
            }
            assert_eq!(batch_limit_bytes(), 0);
        }
        assert_eq!(batch_limit_bytes(), fallback);
        assert!(!is_scoped());
    }
}
