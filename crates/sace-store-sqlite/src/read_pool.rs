//! Bounded pool of read-only WAL connections and per-call read transaction lease guard.

use crate::{backend, check_schema_version, lock};
use rusqlite::Connection;
use sace_engine::StoreError;
use std::path::Path;
use std::sync::{Mutex, MutexGuard};

/// Bounded pool of read-only WAL connections, one `Mutex` per slot, leased round-robin with
/// `try_lock` (blocking on the rotating slot only when every slot is busy). Read-only
/// `ObjectStore` calls run on these in parallel instead of queueing behind the writer
/// connection's mutex. Empty for `:memory:` databases, which a second connection cannot share:
/// every read then uses the writer connection, exactly as before the pool existed.
pub(crate) struct ReadPool {
    pub(crate) slots: Vec<Mutex<Connection>>,
    pub(crate) next: std::sync::atomic::AtomicUsize,
}

impl ReadPool {
    pub(crate) fn disabled() -> Self {
        Self {
            slots: Vec::new(),
            next: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// Open `size` `SQLITE_OPEN_READ_ONLY` connections to the (already WAL-initialized) file.
    pub(crate) fn open(path: &Path, size: usize) -> Result<Self, StoreError> {
        let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
            | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX
            | rusqlite::OpenFlags::SQLITE_OPEN_URI;
        let mut slots = Vec::with_capacity(size);
        for _ in 0..size {
            let conn = Connection::open_with_flags(path, flags).map_err(backend)?;
            conn.busy_timeout(std::time::Duration::from_secs(10))
                .map_err(backend)?;
            conn.execute_batch(
                r"
                PRAGMA query_only = ON;
                PRAGMA temp_store = MEMORY;
                PRAGMA cache_size = -16384;
                PRAGMA mmap_size = 67108864;
                ",
            )
            .map_err(backend)?;
            check_schema_version(&conn)?;
            slots.push(Mutex::new(conn));
        }
        Ok(Self {
            slots,
            next: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    pub(crate) fn len(&self) -> usize {
        self.slots.len()
    }

    pub(crate) fn lease(&self) -> Option<MutexGuard<'_, Connection>> {
        let n = self.slots.len();
        if n == 0 {
            return None;
        }
        let start = self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % n;
        for k in 0..n {
            let Some(slot) = self.slots.get((start + k) % n) else {
                continue;
            };
            match slot.try_lock() {
                Ok(guard) => return Some(guard),
                Err(std::sync::TryLockError::Poisoned(p)) => return Some(p.into_inner()),
                Err(std::sync::TryLockError::WouldBlock) => {}
            }
        }
        self.slots.get(start).map(lock)
    }

    /// Ask `SQLite` to release as much cached page memory as possible on every pooled reader.
    pub(crate) fn shrink_memory(&self) {
        for slot in &self.slots {
            let conn = lock(slot);
            let _ = conn.execute_batch("PRAGMA shrink_memory;");
        }
    }
}

/// A connection leased for ONE read-only `ObjectStore` call.
///
/// A pooled lease starts a deferred transaction. An unpooled lease uses the writer mutex and
/// can pin the same WAL snapshot across statements with [`Self::pin_transaction`].
pub(crate) struct ReadConn<'a> {
    pub(crate) guard: MutexGuard<'a, Connection>,
    pub(crate) in_read_tx: bool,
}

impl ReadConn<'_> {
    pub(crate) fn pin_transaction(&mut self) -> Result<(), StoreError> {
        // A status reader already owns its transaction outside this lease.
        if self.guard.is_autocommit() {
            self.guard
                .execute_batch("BEGIN DEFERRED")
                .map_err(backend)?;
            self.in_read_tx = true;
        }
        Ok(())
    }
}

impl std::ops::Deref for ReadConn<'_> {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        &self.guard
    }
}

impl Drop for ReadConn<'_> {
    fn drop(&mut self) {
        if self.in_read_tx {
            // A read-only transaction has nothing to persist. If ending it fails, the next lease
            // of this slot sees `!is_autocommit()` and rolls it back before reuse.
            let _ = self.guard.execute_batch("ROLLBACK");
        }
    }
}
