//! A dry run reads the host's store and writes only to memory.

use super::PrExportHost;
use crate::GitBridgeError;
use sace_engine::{ObjectStore, Scratch, ScratchStore};
use std::process::Command;

/// `inner`, with every store write of every phase kept in one [`Scratch`]: the tracking ref, the
/// Git cursor, imported snapshots and receipts of the persistent store never change. Keep the
/// same host for any later read of the report's `base_commit_id`, which exists only here.
pub struct DryRunHost<'a, H> {
    inner: &'a mut H,
    scratch: Scratch,
}

impl<H> std::fmt::Debug for DryRunHost<'_, H> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DryRunHost")
            .field("scratch", &self.scratch)
            .finish_non_exhaustive()
    }
}

impl<'a, H: PrExportHost> DryRunHost<'a, H> {
    pub fn new(inner: &'a mut H) -> Self {
        Self {
            inner,
            scratch: Scratch::default(),
        }
    }
}

impl<H: PrExportHost> PrExportHost for DryRunHost<'_, H> {
    fn with_store<R>(&mut self, operation: impl FnOnce(&mut dyn ObjectStore) -> R) -> R {
        let scratch = &mut self.scratch;
        self.inner
            .with_store(|store| operation(&mut ScratchStore::new(store, scratch)))
    }

    fn configure_git(&self, url: &str, command: &mut Command) -> Result<(), GitBridgeError> {
        self.inner.configure_git(url, command)
    }

    fn is_isolated(&self) -> bool {
        true
    }
}
