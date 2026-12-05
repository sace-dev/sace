use crate::compiler_pool::CompilerPool;
use crate::events::EventBus;
use crate::hot_swap::AdapterSlot;
use crate::promote::AdapterSpec;
use crate::repo_layout::RepoLayout;
use crate::tx_store::DurableTxStore;
use sace_engine::{Clock, LanguageAdapter};
use sace_store_sqlite::SqliteStore;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use super::RepoEntry;
use super::adapters::{LiveRouters, adapter_cache_root, effective_adapters, spawn_live_routers};
use super::types::{AdapterWorkers, RegistryConfig, RegistryError, is_builtin_adapter};

pub(super) struct LiveAdapterStatus {
    specs: Vec<AdapterSpec>,
    workers: AdapterWorkers,
}

/// Direct stdio sidecar residency for one registered language.
#[derive(Debug, Clone, Serialize)]
pub struct AdapterResidency {
    pub language: String,
    /// `active`, `sleeping`, `builtin`, or `unavailable`.
    pub state: &'static str,
    pub live_pids: usize,
    /// Last use in milliseconds from the process-local monotonic epoch.
    pub last_used_ms: Option<u64>,
    pub idle_ttl_secs: u64,
    /// Resident bytes of the sidecars themselves, excluding their compiler descendants.
    pub rss_bytes: u64,
}

pub struct RepoHandle {
    pub(super) entry: RepoEntry,
    pub(super) store: Arc<SqliteStore>,
    /// Polyglot adapter for commit guards / one-off analysis (pool workers have their own): the
    /// [`AdapterSlot`] `guard_slot`, so a live promotion swaps it in place.
    pub(super) adapter: Arc<dyn LanguageAdapter>,
    pub(super) guard_slot: Arc<AdapterSlot>,
    pub(super) admitted_guard_adapter: AdapterSlot,
    /// Fast AST staging lane (issue #100): the [`AdapterSlot`] `fast_slot`, its own sidecar set
    /// (never a compiler-pool worker), so staging never waits for a slow `validate_scoped`.
    pub(super) fast_adapter: Arc<dyn LanguageAdapter>,
    pub(super) fast_slot: Arc<AdapterSlot>,
    /// One slot per compiler-pool worker (each owns its own sidecar set).
    pub(super) worker_slots: Vec<Arc<AdapterSlot>>,
    /// `{data_dir}/adapter-cache/{repo_id}`: per-slot private scratch / target dirs
    /// ([`adapter_slot_dirs`]), `None` without a data dir.
    pub(super) adapter_cache: Option<PathBuf>,
    /// The adapter set the slots route to right now (== the persisted entry's, once settled).
    pub(super) live_adapters: Mutex<LiveAdapterStatus>,
    pub(super) adapter_idle_secs: u64,
    /// The `sace.toml` adapter layout (#142) read from `main` when the handle opened; respawned
    /// routers (hot swap, `add-adapter`) reuse it.
    pub(super) layout: RepoLayout,
    pub(super) tx_store: Arc<DurableTxStore>,
    pub(super) compiler_pool: Arc<CompilerPool>,
    pub(super) events: Arc<EventBus>,
    pub(super) active_txs: AtomicUsize,
    /// MCP JSON-RPC runtime (open MCP txs, warning cursors) over its own writer connection.
    pub(super) mcp: crate::repo_backend::McpRuntime,
    /// This repo's queued `run_tests` jobs (`queue_on_busy`) and their FIFO dispatcher; the
    /// durable gates live in the repo DB (`tx_test_gates`). Dropped with the handle.
    pub(super) test_queue: Arc<crate::repo_backend::queued_tests::Queue>,
}

impl std::fmt::Debug for RepoHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RepoHandle")
            .field("entry", &self.entry)
            .field("store", &self.store)
            .field("tx_store", &self.tx_store)
            .field("compiler_pool", &self.compiler_pool)
            .field("events", &self.events)
            .field("active_txs", &self.active_txs)
            .finish_non_exhaustive()
    }
}

impl RepoHandle {
    /// Configure the repo's lazy adapter slots and wire its runtime.
    pub(super) fn open(
        entry: RepoEntry,
        store: SqliteStore,
        events: Arc<EventBus>,
        config: &RegistryConfig,
        clock: &Arc<dyn Clock>,
    ) -> Result<Self, RegistryError> {
        let adapters = effective_adapters(&entry, config).clone();
        let root = entry.repo_root.as_deref();
        let adapter_cache = adapter_cache_root(&config.data_dir, &entry.repo_id);
        // `sace.toml` (#142) at `main`, read from the snapshot, never from the checkout.
        let layout = RepoLayout::at_ref(&store, "main", &entry.repo_id);
        let (routers, health_workers) = spawn_live_routers(
            &adapters,
            root,
            adapter_cache.as_deref(),
            config.compiler.max_workers.max(1),
            &layout,
        )?;
        let guard_slot = Arc::new(AdapterSlot::new(routers.guard));
        let fast_slot = Arc::new(AdapterSlot::new(routers.fast));
        let worker_slots: Vec<Arc<AdapterSlot>> = routers
            .workers
            .into_iter()
            .map(|w| Arc::new(AdapterSlot::new(w)))
            .collect();
        let compiler_pool = CompilerPool::new(config.compiler.clone(), |i| {
            worker_slots.get(i).map_or_else(
                || {
                    let adapter: Arc<dyn LanguageAdapter> = guard_slot.clone();
                    adapter
                },
                |slot| {
                    let worker: Arc<dyn LanguageAdapter> = slot.clone();
                    let Some(remote) = &config.remote_workers else {
                        return worker;
                    };
                    // Phase 1 validation runs on the stateless remote workers (fail-closed);
                    // analysis, projection and impact stay on this slot's local router.
                    let remote_worker: Arc<dyn LanguageAdapter> =
                        Arc::new(crate::remote_worker::RemoteCompilerAdapter::new(
                            worker,
                            Arc::clone(remote),
                        ));
                    remote_worker
                },
            )
        })
        .with_repo(&entry.repo_id);
        let activity = compiler_pool.validation_activity();
        let scheduler = Some(Arc::clone(&config.scheduler));
        let adapter: Arc<dyn LanguageAdapter> =
            Arc::new(guard_slot.tracked_validation(activity.clone(), scheduler.clone()));
        let fast_adapter: Arc<dyn LanguageAdapter> =
            Arc::new(fast_slot.tracked_validation(activity.clone(), scheduler));
        // The legacy commit and non-Tokio preview already hold Compile admission.
        let admitted_guard_adapter = guard_slot.tracked_validation(activity, None);
        let mcp = crate::repo_backend::McpRuntime::open(
            &entry,
            &compiler_pool,
            &adapter,
            clock,
            config.default_lease_ms,
            config.two_phase_max_symbols,
            config.tx_warn_threshold,
        )?
        .with_test_slots(config.test_slots_per_repo)
        .with_scheduler(Arc::clone(&config.scheduler))
        .with_test_targets(Arc::clone(&config.test_targets))
        .with_scratch_gc(config.scratch_gc.clone())
        .with_local_config_path(
            config
                .data_dir
                .join(sace_sgp::repo_config::local_file_name(&entry.repo_id)),
        );
        let store = Arc::new(store);
        let tx_store = DurableTxStore::new(
            Arc::clone(&store),
            Arc::clone(clock),
            config.default_lease_ms,
        )
        .with_idempotency_ttl(crate::tx_store::DURABLE_RECORD_TTL_MS);
        let test_queue = Arc::new(crate::repo_backend::queued_tests::Queue::new(Arc::clone(
            tx_store.store(),
        )));
        let handle = Self {
            entry,
            store,
            adapter,
            guard_slot,
            admitted_guard_adapter,
            fast_adapter,
            fast_slot,
            worker_slots,
            adapter_cache,
            live_adapters: Mutex::new(LiveAdapterStatus {
                specs: adapters,
                workers: health_workers,
            }),
            adapter_idle_secs: config.adapter_idle_secs,
            layout,
            tx_store: Arc::new(tx_store),
            compiler_pool: Arc::new(compiler_pool),
            events,
            active_txs: AtomicUsize::new(0),
            mcp,
            test_queue,
        };
        // Crash recovery (Model 20 `invAckedStageDurable`): a fresh runtime re-opens every live
        // durable MCP tx under its own id with its last acknowledged staged state.
        handle.hydrate_mcp_txs().map_err(|e| RegistryError::Store {
            repo_id: handle.entry.repo_id.clone(),
            message: format!("re-opening durable MCP transactions: {e}"),
        })?;
        Ok(handle)
    }

    /// This repo's MCP JSON-RPC runtime (see [`crate::repo_backend`]).
    pub fn mcp(&self) -> &crate::repo_backend::McpRuntime {
        &self.mcp
    }

    /// This repo's queued `run_tests` jobs ([`crate::repo_backend::queued_tests::Queue`]).
    pub(crate) fn test_queue(&self) -> &Arc<crate::repo_backend::queued_tests::Queue> {
        &self.test_queue
    }

    pub fn repo_id(&self) -> &str {
        &self.entry.repo_id
    }

    /// This repo's entry with its LIVE adapter set.
    pub fn entry(&self) -> RepoEntry {
        RepoEntry {
            adapters: self.adapter_specs(),
            ..self.entry.clone()
        }
    }

    /// The adapter set this handle routes to right now.
    pub fn adapter_specs(&self) -> Vec<AdapterSpec> {
        self.live_adapters
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .specs
            .clone()
    }

    /// Last health observed by the built-in routes and stdio supervisors.
    pub fn adapter_health(&self) -> Vec<(String, &'static str)> {
        let live = self
            .live_adapters
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        live.specs
            .iter()
            .map(|(language, command)| {
                let observed = live.workers.get(language).and_then(|workers| {
                    workers.iter().map(|worker| worker.health().status()).max()
                });
                let health = match observed {
                    Some(sace_adapter_stdio::StdioHealthState::Sleeping) => "healthy",
                    Some(observed) => observed.name(),
                    None if is_builtin_adapter(command) => "healthy",
                    None => "unknown",
                };
                (language.clone(), health)
            })
            .collect()
    }

    /// Snapshot of the current sidecar processes, without opening a repo or starting any worker.
    pub fn adapter_residency(&self) -> Vec<AdapterResidency> {
        let (specs, workers) = {
            let live = self
                .live_adapters
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            (live.specs.clone(), live.workers.clone())
        };
        specs
            .into_iter()
            .map(|(language, command)| {
                let slots = workers.get(&language).into_iter().flatten();
                let pids: Vec<u32> = slots.clone().filter_map(|slot| slot.child_pid()).collect();
                let state = if !pids.is_empty() {
                    "active"
                } else if is_builtin_adapter(&command) {
                    "builtin"
                } else if slots.clone().any(|slot| {
                    slot.health().status() == sace_adapter_stdio::StdioHealthState::Unavailable
                }) {
                    "unavailable"
                } else {
                    "sleeping"
                };
                AdapterResidency {
                    language,
                    state,
                    live_pids: pids.len(),
                    last_used_ms: slots.filter_map(|slot| slot.last_used_ms()).max(),
                    idle_ttl_secs: self.adapter_idle_secs,
                    rss_bytes: crate::metrics::adapter_rss_bytes(&pids),
                }
            })
            .collect()
    }

    /// Reap idle stdio processes. Busy slots are skipped, including during cold startup.
    pub fn reap_idle_adapters(&self) -> usize {
        if self.adapter_idle_secs == 0 {
            return 0;
        }
        let workers = self
            .live_adapters
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .workers
            .clone();
        let ttl = std::time::Duration::from_secs(self.adapter_idle_secs);
        workers
            .values()
            .flatten()
            .filter(|slot| slot.reap_idle(ttl))
            .count()
    }

    /// Compiler-pool workers (each owns one adapter router).
    pub fn worker_count(&self) -> usize {
        self.worker_slots.len()
    }

    /// Hot-swap every router of this handle (guard + workers) to `routers`, now serving
    /// `specs`. Open transactions, leases, the writer connection and the event bus are kept;
    /// calls already running finish on the routers they started with.
    pub fn install_routers(&self, routers: LiveRouters, specs: Vec<AdapterSpec>) {
        self.install_tracked_routers(routers, specs, AdapterWorkers::new());
    }

    pub(super) fn install_tracked_routers(
        &self,
        routers: LiveRouters,
        specs: Vec<AdapterSpec>,
        workers: AdapterWorkers,
    ) {
        let mut live = self
            .live_adapters
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let fallback = Arc::clone(&routers.guard);
        for (i, slot) in self.worker_slots.iter().enumerate() {
            let next = routers
                .workers
                .get(i)
                .map_or_else(|| Arc::clone(&fallback), Arc::clone);
            drop(slot.swap(next));
        }
        drop(self.fast_slot.swap(routers.fast));
        drop(self.guard_slot.swap(routers.guard));
        *live = LiveAdapterStatus { specs, workers };
    }

    /// The dedicated fast AST staging adapter (issue #100): `stage_batch` / `write_symbol` /
    /// `create_symbol` parse and analyze here, never on a compiler-pool worker.
    pub fn fast_adapter(&self) -> &Arc<dyn LanguageAdapter> {
        &self.fast_adapter
    }

    /// `{data_dir}/adapter-cache/{repo_id}`: root of every router slot's private scratch /
    /// target dirs ([`adapter_slot_dirs`]); `None` without a data dir.
    pub fn adapter_cache_dir(&self) -> Option<&Path> {
        self.adapter_cache.as_deref()
    }

    /// The `sace.toml` adapter layout this handle's routers were spawned with (#142).
    pub fn layout(&self) -> &RepoLayout {
        &self.layout
    }

    pub fn store(&self) -> &Arc<SqliteStore> {
        &self.store
    }

    pub fn adapter(&self) -> &Arc<dyn LanguageAdapter> {
        &self.adapter
    }

    pub(crate) fn admitted_guard_adapter(&self) -> &dyn LanguageAdapter {
        &self.admitted_guard_adapter
    }

    pub fn tx_store(&self) -> &Arc<DurableTxStore> {
        &self.tx_store
    }

    pub fn compiler_pool(&self) -> &Arc<CompilerPool> {
        &self.compiler_pool
    }

    /// This repo's commit / invalidation event bus. It is owned by the registry's [`EventHub`],
    /// so seq numbering and live subscribers survive LRU eviction of the handle.
    pub fn events(&self) -> &Arc<EventBus> {
        &self.events
    }

    /// Record an in-flight (request-scoped) transaction; blocks LRU eviction until released.
    /// Durable leased txs in [`Self::tx_store`] block eviction on their own.
    pub fn tx_opened(&self) {
        self.active_txs.fetch_add(1, Ordering::AcqRel);
    }

    /// Record that a transaction finished (commit, abort or lease expiry); saturates at 0.
    pub fn tx_closed(&self) {
        let _ = self
            .active_txs
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1));
    }

    pub fn active_txs(&self) -> usize {
        self.active_txs.load(Ordering::Acquire)
    }
}
