//! Symbol Graph Protocol server and tool dispatcher for SACE.
//!
//! Exposes the language-agnostic symbol graph and includes stale-contract warnings
//! in tool replies.

pub mod adapter_catalog;
pub mod branches;
pub mod cargo_manifest;
mod cleanup;
pub mod deps;
mod diff_refs;
pub mod graph_audit;
mod move_containers;
mod read_neighborhood;
mod read_symbols;
pub mod repo_config;
mod response_budget;
pub mod runner_impact;
mod runner_port;
pub mod runtime_trace;
mod rust_cross_crate;
mod seam_signals;
pub mod stage_batch;

// Deferred to #310 split / #135 consolidation: crates/sace-sgp/src/test_runner.rs is owned by #310.
pub mod test_runner;

mod server_tools;
pub mod token_budget;
pub mod tool_registry;
pub mod tx_diff;
pub mod tx_preview;

use sace_engine::{
    CommitEngine, LanguageAdapter, ObjectStore, TxHandle, WarningCursor, WarningDelivery,
};
use sace_model::SymbolId;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
pub(crate) use server_tools::git_handlers::export_pr_reply;
use server_tools::grep::grep_graph_at;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolRequest {
    pub session_id: String,
    pub tool: String,
    pub params: Value,
}

fn warning_delivery_is_empty(w: &WarningDelivery) -> bool {
    WarningDelivery::is_empty(w)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolResponse {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "warning_delivery_is_empty")]
    pub warnings: WarningDelivery,
    pub result: Value,
}

/// Shared `ref` parameter description of every read tool's schema (#72: one short line instead
/// of the same essay per tool).
pub(crate) const REF_PARAM_DESC: &str =
    "Ref, SACE commit id or recorded Git SHA (>= 7 chars); default main";

/// Stateful SGP server bridging agents to any `ObjectStore` (`SqliteStore` in prod, `MemoryStore`
/// in DST), any `LanguageAdapter` (`StdioAdapter` with `tsgo`, Go, Python, etc.), `CommitEngine`,
/// `MergeEngine`, and bounded per-session [`WarningCursor`]s.
#[derive(Debug)]
pub struct SgpServer {
    commit_engine: CommitEngine,
    sessions: BTreeMap<String, sgp_session::SessionCursor>,
    max_warnings: usize,
    max_sessions: usize,
    /// Source repository on disk: scaffolding (manifests, configs, `node_modules`, ...) for
    /// `run_tests` scratch workspaces. Never mutated.
    repo_root: Option<PathBuf>,
    /// Commit author forced by the operator (`--agent-id` / `SACE_AGENT_ID`): wins over
    /// everything except a per-tx `begin_tx(agent_id)`.
    forced_agent: Option<String>,
    /// Source of `Commit::timestamp_ms` ([`SystemClock`] unless a test injects one).
    clock: ClockHandle,
    /// Read-only, lockfile-keyed external dependency index (`include_deps`, `read_dependency`):
    /// private by default, or one cache shared by many servers ([`Self::with_shared_dep_cache`]).
    deps: SharedDepCache,
    /// Soft tx-size advisory threshold (`--tx-warn-threshold`, `0` = off): staging calls on a tx
    /// holding at least this many staged items attach a non-blocking `result.warnings` advisory.
    tx_warn_threshold: usize,
    /// Opt-in sweep of orphaned scratch / Cargo target dirs on `gc_sweep` (#231): instance
    /// state ([`Self::with_scratch_gc`]), `None` for embedded and test servers.
    scratch_gc: Option<scratch_gc::ScratchGcConfig>,
    /// Export receipts (#56) of the last `export_git` / `slice_pr` export whose store refused to
    /// record them (the server's read-only pooled export path): the host drains them with
    /// [`Self::take_pending_export_receipts`] and records them on its writer.
    pending_export_receipts: Vec<ExportReceipt>,
    /// The repo's per-machine `local.toml` (#142; `{data_dir}/{repo_id}.local.toml` under
    /// `sace-server`), read on each `run_tests(suite)` so edits apply without a restart.
    local_config_path: Option<PathBuf>,
    /// Standalone dispatch owns every nested call. Policy-enforcing hosts supply their own dispatcher.
    standalone_sgp: bool,
    /// Server-wide response budget of the unbounded read tools (`SACE_SGP_MAX_RESPONSE_BYTES`,
    /// default 25k tokens / 100 KB, `None` = off; `response_budget.rs`, #72).
    response_budget: Option<token_budget::TokenBudget>,
    /// Bounded immutable merge proposals indexed by `proposal_id` (#25).
    proposals: review_merge::ProposalStore,
    /// Instance-scoped toolchain version probe cache for `run_tests` (`models/test_cache.qnt`).
    toolchain_versions: test_runner::ToolchainVersionCache,
    /// Bounded, thread-safe memoization cache for `ClosureDigest` (#361).
    closure_cache: test_runner::ClosureDigestCache,
    /// Single-flight coalescer for concurrent identical cacheable `run_tests` (#361).
    test_coalescer: test_runner::InFlightTestCoalescer,
    /// Optional L2 shared remote HTTP test cache client (`SACE_CACHE_URL`, #361).
    remote_cache: Option<std::sync::Arc<test_runner::RemoteTestCacheClient>>,
    /// Shared in-memory audit metadata for branches created through this server and its pooled readers (#367).
    branch_audit: branches::SharedBranchAudit,
    /// Per-snapshot memoized `@sace-calls` / `@sace-dynamic` directive index (#374).
    directive_cache: std::sync::Mutex<BTreeMap<String, sace_engine::graph_audit::DirectiveIndex>>,
}

/// One export receipt (#56): `(symbol_id, version_hash, provenance)`.
pub type ExportReceipt = (
    SymbolId,
    sace_model::VersionHash,
    sace_engine::ExportProvenance,
);

/// Serialize a tool result; a failure becomes a tool error instead of aborting the server.
fn to_json<T: Serialize>(value: T) -> Result<Value, String> {
    serde_json::to_value(value).map_err(|e| format!("response serialization failed: {e}"))
}

/// Saturating `u64` (JSON integer) to `usize` conversion for caller-supplied limits.
fn usize_param(n: u64) -> usize {
    usize::try_from(n).unwrap_or(usize::MAX)
}

fn str_param<'a>(params: &'a Value, key: &str) -> Option<&'a str> {
    params.get(key).and_then(Value::as_str)
}

fn tx_param(params: &Value) -> u64 {
    params.get("tx_id").and_then(Value::as_u64).unwrap_or(0)
}

/// An optional array-of-strings parameter (`Err` when present but not an array of strings).
fn string_list(params: &Value, key: &str) -> Result<Option<Vec<String>>, String> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| {
                v.as_str()
                    .map(ToString::to_string)
                    .ok_or_else(|| format!("`{key}` must be an array of strings"))
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
        Some(_) => Err(format!("`{key}` must be an array of strings")),
    }
}

/// `[A-Za-z0-9_]` slug of `text` (everything else becomes `_`).
fn slug(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

impl SgpServer {
    pub fn new(max_retries: u32, max_warnings: usize) -> Self {
        Self {
            standalone_sgp: true,
            ..Self::with_limits(max_retries, max_warnings, 256, 512)
        }
    }

    pub fn with_limits(
        max_retries: u32,
        max_warnings: usize,
        max_sessions: usize,
        max_staged_per_tx: usize,
    ) -> Self {
        Self {
            commit_engine: CommitEngine::with_limits(max_retries, max_staged_per_tx)
                // Pin keys must be unique across sace-sgp processes sharing one SQLite DB.
                .with_pin_namespace(std::process::id().to_string())
                .with_unresolved_ratchet(graph_audit::ratchet_from_env())
                .with_test_classifier(runner_impact::is_test),
            sessions: BTreeMap::new(),
            max_warnings,
            max_sessions: max_sessions.max(1),
            repo_root: None,
            forced_agent: None,
            clock: ClockHandle(std::sync::Arc::new(SystemClock)),
            deps: SharedDepCache::new(),
            tx_warn_threshold: stage_batch::DEFAULT_TX_WARN_THRESHOLD,
            scratch_gc: None,
            pending_export_receipts: Vec::new(),
            response_budget: token_budget::budget_from_env(),
            standalone_sgp: false,
            local_config_path: None,
            proposals: review_merge::ProposalStore::default(),
            toolchain_versions: test_runner::ToolchainVersionCache::new(),
            closure_cache: test_runner::ClosureDigestCache::new(),
            test_coalescer: test_runner::InFlightTestCoalescer::new(),
            remote_cache: test_runner::RemoteTestCacheConfig::from_env()
                .and_then(|cfg| test_runner::RemoteTestCacheClient::new(cfg).ok())
                .map(std::sync::Arc::new),
            branch_audit: branches::new_shared_branch_audit(),
            directive_cache: std::sync::Mutex::new(BTreeMap::new()),
        }
    }

    /// Opt this server in to sweeping `config`'s temp dir on every `gc_sweep` call (the
    /// `scratch` section of its reply); `None` turns it off.
    #[must_use]
    pub fn with_scratch_gc(mut self, config: Option<scratch_gc::ScratchGcConfig>) -> Self {
        self.set_scratch_gc(config);
        self
    }

    /// In-place [`Self::with_scratch_gc`] for a server already owned by a host.
    pub fn set_scratch_gc(&mut self, config: Option<scratch_gc::ScratchGcConfig>) {
        self.scratch_gc = config;
    }

    /// The scratch sweep this server runs on `gc_sweep`, if it opted in.
    #[must_use]
    pub fn scratch_gc(&self) -> Option<&scratch_gc::ScratchGcConfig> {
        self.scratch_gc.as_ref()
    }

    /// Read machine values and overrides from `path` (the repo's `local.toml`, #142).
    #[must_use]
    pub fn with_local_config_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.set_local_config_path(path);
        self
    }

    /// In-place form of [`Self::with_local_config_path`].
    pub fn set_local_config_path(&mut self, path: impl Into<PathBuf>) {
        self.local_config_path = Some(path.into());
    }

    /// The repo's `local.toml`: `Ok(None)` when none is configured or the file does not exist.
    pub fn local_config(&self) -> Result<Option<repo_config::LocalConfig>, String> {
        self.local_config_path
            .as_deref()
            .map_or(Ok(None), repo_config::read_local_config)
    }

    /// `[bridges.git]` of `main`'s `sace.toml` overlaid by `local.toml` (#142); empty (built-in
    /// defaults) when either is missing or invalid.
    pub fn git_bridge_defaults(&self, store: &dyn ObjectStore) -> repo_config::GitBridge {
        let committed = repo_config::snapshot::load_at_ref(store, "main")
            .ok()
            .flatten()
            .map(|c| c.git)
            .unwrap_or_default();
        match self.local_config() {
            Ok(Some(local)) => committed.overlaid(&local.git),
            _ => committed,
        }
    }

    /// [`Self::git_bridge_defaults`], but an invalid or unreadable `sace.toml` / `local.toml` is
    /// an error: an export must never fall back to the built-in branch and push there.
    pub fn git_bridge_strict(
        &self,
        store: &dyn ObjectStore,
    ) -> Result<repo_config::GitBridge, String> {
        repo_config::resolve_git_bridge(store, self.local_config_path.as_deref())
    }

    /// The `sace.toml` commit check (#142) of open tx `tx_id` against the head of its target ref.
    /// `Ok(false)` when the tx is not open (the commit itself reports that).
    pub fn check_repo_config_commit(
        &self,
        store: &dyn ObjectStore,
        tx_id: u64,
    ) -> Result<bool, Vec<repo_config::ConfigIssue>> {
        let Some(tx) = self.commit_engine.active_tx(tx_id) else {
            return Ok(false);
        };
        repo_config::snapshot::check_commit(store, tx).map(|c| c.config_changed)
    }

    /// Drain the export receipts (#56) the last export could not record on its (read-only)
    /// store; the host records them on its writer with `ObjectStore::record_export_provenance`.
    pub fn take_pending_export_receipts(&mut self) -> Vec<ExportReceipt> {
        std::mem::take(&mut self.pending_export_receipts)
    }

    /// Inject the clock stamping `Commit::timestamp_ms` (e.g. a deterministic `SimClock`).
    #[must_use]
    pub fn with_clock(mut self, clock: std::sync::Arc<dyn sace_engine::Clock>) -> Self {
        self.clock = ClockHandle(clock);
        self
    }

    /// Force the commit author of every session (`--agent-id` / `SACE_AGENT_ID`). A per-tx
    /// `begin_tx(agent_id)` still overrides it for that tx.
    pub fn with_agent_id(mut self, agent_id: impl Into<String>) -> Self {
        let id = agent_id.into();
        self.forced_agent = (!id.trim().is_empty()).then_some(id);
        self
    }

    /// Commit author for `session_id`, using the configured agent id when present.
    pub fn author_for(&self, session_id: &str) -> String {
        self.forced_agent
            .clone()
            .unwrap_or_else(|| session_id.to_string())
    }

    /// Source repo root used as `run_tests` scaffolding (the `sace-sgp` binary passes
    /// `--repo-root`, or `--import`).
    pub fn with_repo_root(mut self, repo_root: impl Into<PathBuf>) -> Self {
        self.repo_root = Some(repo_root.into());
        self
    }

    pub fn repo_root(&self) -> Option<&Path> {
        self.repo_root.as_deref()
    }

    /// Bounded memoization cache for `ClosureDigest` computations (#361).
    pub fn closure_cache(&self) -> &test_runner::ClosureDigestCache {
        &self.closure_cache
    }

    /// Single-flight coalescer for concurrent identical cacheable `run_tests` (#361).
    pub fn test_coalescer(&self) -> &test_runner::InFlightTestCoalescer {
        &self.test_coalescer
    }

    /// Read-only view of the commit engine (open txs' base snapshot + staged overlay), e.g. for
    /// `sace-server`'s VM delta bundles of an open SGP transaction.
    pub fn commit_engine(&self) -> &CommitEngine {
        &self.commit_engine
    }

    pub(crate) fn begin_from_commit(
        &mut self,
        store: &mut dyn ObjectStore,
        author: &str,
        target_ref: &str,
        base_commit: &str,
    ) -> Result<u64, String> {
        let head = store.get_ref(target_ref).map_err(|e| e.to_string())?;
        let base = store.get_commit(base_commit).map_err(|e| e.to_string())?;
        if head != base.commit_id
            && !store
                .ancestors(&head)
                .map_err(|e| e.to_string())?
                .contains(&base.commit_id)
        {
            return Err(format!(
                "base_commit {base_commit} is not an ancestor of {target_ref}"
            ));
        }
        let mut tx_id = self.commit_engine.next_tx_id();
        while self.commit_engine.active_tx(tx_id).is_some() {
            tx_id = tx_id.checked_add(1).ok_or("transaction ids exhausted")?;
        }
        self.hydrate_tx(
            store,
            TxHandle {
                tx_id,
                agent_id: author.into(),
                target_ref: target_ref.into(),
                base_commit: base.commit_id,
                base_snapshot_id: base.snapshot_id,
                writes: BTreeMap::new(),
                order_touched: BTreeSet::new(),
                contract_overrides: BTreeMap::new(),
                container_writes: BTreeMap::new(),
                deleted_containers: BTreeSet::new(),
                container_bases: BTreeMap::new(),
                unresolved_ratchet: self.commit_engine.unresolved_ratchet(),
            },
        )
    }

    fn session_cursor(&mut self, session_id: &str) -> &mut sgp_session::SessionCursor {
        if !self.sessions.contains_key(session_id)
            && self.sessions.len() >= self.max_sessions
            && let Some(oldest) = self.sessions.keys().next().cloned()
        {
            self.sessions.remove(&oldest);
        }
        let max_w = self.max_warnings;
        self.sessions
            .entry(session_id.to_string())
            .or_insert_with(|| sgp_session::SessionCursor::new(max_w))
    }

    /// Snapshot of `ref_or_commit`: a ref name (`main`) OR a pinned SACE commit id, so every
    /// read tool accepts either.
    fn head_snapshot_id(store: &dyn ObjectStore, ref_or_commit: &str) -> Result<String, String> {
        Self::resolve_commit(store, ref_or_commit).map(|c| c.snapshot_id)
    }

    fn dispatch_read_tool(
        &self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        req: &ToolRequest,
        ref_name: &str,
        returned_reads: &mut BTreeSet<SymbolId>,
    ) -> Option<Result<Value, String>> {
        let on_main = str_param(&req.params, "ref").unwrap_or("main") == "main";
        Some(match req.tool.as_str() {
            // External dependency symbols: read-only, never stageable (see `dep_index`).
            "read_dependency" => self.read_dependency(store, &req.params),
            "read_symbol" if dep_index::is_dep_read(&req.params) => {
                self.read_dependency(store, &req.params)
            }
            tool if dep_index::is_dep_write(tool, &req.params) => {
                Err(dep_index::read_only_error(&req.params))
            }

            // `tx_id` reads see the caller's OWN open tx (`tx.base + staged`), never `main`.
            "read_symbol" | "read_symbols" | "read_neighborhood" | "read_container" | "callers"
            | "grep_graph" | "search_symbols"
                if req.params.get("tx_id").is_some_and(|t| !t.is_null()) =>
            {
                self.read_in_tx(store, adapter, &req.tool, &req.params, returned_reads)
            }

            "search_symbols" => self.search_symbols_at(store, adapter, ref_name, &req.params),

            "grep_graph" => grep_graph_at(store, adapter, ref_name, &req.params),

            "read_symbol" => {
                Self::handle_read_symbol(store, adapter, ref_name, &req.params, returned_reads)
            }

            "read_symbols" => {
                Self::handle_read_symbols(store, adapter, ref_name, &req.params, returned_reads)
            }

            "read_neighborhood" => Self::head_snapshot_id(store, ref_name).and_then(|snapshot| {
                read_neighborhood::read_neighborhood(
                    store,
                    &snapshot,
                    None,
                    &req.params,
                    returned_reads,
                )
            }),

            "read_container" => Self::head_snapshot_id(store, ref_name).and_then(|snap_id| {
                Self::read_container_targets(&req.params, |target| {
                    Self::read_container_at_snapshot(
                        store,
                        adapter,
                        &snap_id,
                        target,
                        returned_reads,
                    )
                })
            }),

            "callers" => self.callers_at_ref(
                store,
                adapter,
                &req.params,
                ref_name,
                on_main,
                returned_reads,
            ),

            _ => return None,
        })
    }

    pub fn handle(
        &mut self,
        store: &mut dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        req: &ToolRequest,
    ) -> ToolResponse {
        if req.tool == "sgp" {
            return self.handle_sgp(store, adapter, req);
        }
        if req.tool == "stage_batch" {
            return self.stage_batch(store, adapter, req);
        }
        if sgp::is_deferred_stage_tool(&req.tool) {
            match req.params.get("validate") {
                Some(Value::Bool(false))
                    if self.commit_engine.stage_mode() == sace_engine::StageMode::Validate =>
                {
                    return self.handle_deferred_stage_tool(store, adapter, req);
                }
                None | Some(Value::Null | Value::Bool(_)) => {}
                Some(_) => {
                    return ToolResponse {
                        ok: false,
                        warnings: WarningDelivery::default(),
                        result: json!({ "error": "`validate` must be a boolean" }),
                    };
                }
            }
        }
        if tool_registry::ToolDescriptor::of(&req.tool).requires_repo_policy
            && let Some(tx) = self.commit_engine.active_tx(tx_param(&req.params))
        {
            match Self::load_repo_policy_with_root(store, &tx.target_ref, self.repo_root.as_deref())
            {
                Ok(policy) => self.commit_engine.set_policy(policy),
                Err(error) => {
                    return ToolResponse {
                        ok: false,
                        warnings: WarningDelivery::default(),
                        result: json!({ "error": error, "tx_id": tx.tx_id, "tx_alive": true }),
                    };
                }
            }
        }
        let include_refs = req.params.get("include_refs").and_then(Value::as_bool) == Some(true);
        let mut returned_reads: BTreeSet<SymbolId> = BTreeSet::new();
        // Extra structured fields merged into an error `result` (e.g. commit diagnostics).
        let mut failure_detail: Option<Value> = None;
        let ref_name = str_param(&req.params, "ref").unwrap_or("main");

        let warning_ref = ref_name;
        // Keep the read and its observation on the same immutable snapshot, including
        // when HTTP runs the read over pooled connections while another tx advances HEAD.
        let observed = if matches!(
            req.tool.as_str(),
            "read_symbol" | "read_symbols" | "read_neighborhood" | "read_container" | "callers"
        ) {
            if let Some(tx_id) = req.params.get("tx_id").and_then(Value::as_u64) {
                self.commit_engine.active_tx(tx_id).map(|tx| {
                    (
                        tx.target_ref.clone(),
                        tx.base_commit.clone(),
                        tx.base_snapshot_id.clone(),
                    )
                })
            } else {
                Self::resolve_commit(store, ref_name)
                    .ok()
                    .map(|c| (ref_name.to_string(), c.commit_id, c.snapshot_id))
            }
        } else {
            None
        };
        let ref_name = observed
            .as_ref()
            .map_or(ref_name, |(_, commit, _)| commit.as_str());

        let outcome: Result<Value, String> = if matches!(
            req.tool.as_str(),
            "head" | "list_containers" | "log_commits" | "commit_info" | "gc_sweep"
        ) {
            self.handle_inspect_tool(store, adapter, req, ref_name)
        } else if let Some(result) = {
            // @sace-calls dispatch_read_tool
            self.dispatch_read_tool(store, adapter, req, ref_name, &mut returned_reads)
        } {
            result
        } else {
            match req.tool.as_str() {
                "begin_tx" | "write_symbol" | "replace_in_symbol" | "rename_symbol"
                | "move_symbol" | "delete_symbol" | "rebase_tx" | "commit" | "abort"
                | "merge_branches" | "preview_merge" => self.handle_tx_tool_guarded(
                    store,
                    adapter,
                    req,
                    ref_name,
                    include_refs,
                    &mut failure_detail,
                ),

                "export_pr" | "export_git" | "slice_pr" | "sync_from_git" | "pull_from_git" => {
                    self.handle_git_tool(store, adapter, req, ref_name)
                }

                "move_containers" => self
                    .check_move_paths(&req.params)
                    .map_err(|error| Self::policy_tool_error(&mut failure_detail, &error))
                    .and_then(|()| {
                        self.move_containers(
                            store,
                            adapter,
                            &req.params,
                            false,
                            &mut failure_detail,
                        )
                    }),

                "plan_move_containers" => {
                    self.move_containers(store, adapter, &req.params, true, &mut failure_detail)
                }

                "create_container"
                | "delete_container"
                | "update_container_imports"
                | "create_symbol" => self.handle_container_and_create_tool(
                    store,
                    adapter,
                    req,
                    include_refs,
                    &mut failure_detail,
                ),

                "write_file" => {
                    self.write_file_tool(store, adapter, &req.params, &mut failure_detail)
                }
                "replace_in_graph" => self.replace_in_graph(
                    store,
                    adapter,
                    &req.params,
                    ref_name,
                    &mut failure_detail,
                ),
                "find_impacted_tests" => {
                    self.find_impacted_tests_tool(store, adapter, &req.params, ref_name)
                }
                "diff_refs" => {
                    Self::diff_refs(store, adapter, self.repo_root.as_deref(), &req.params)
                }
                "audit_bloat" => {
                    bloat_audit::audit_bloat_tool(self, store, adapter, &req.params, ref_name)
                }
                "suggest_split" => {
                    split_suggest::suggest_split_tool(self, store, &req.params, ref_name)
                }
                "cleanup_status" | "cleanup_retire" | "cleanup_cancel" => {
                    self.cleanup_tool(store, adapter, req)
                }
                "diff_tx" => self.diff_tx(store, adapter, &req.params),
                "preview_tx" => self.preview_tx(store, adapter, &req.params),

                "graph_health" => Self::graph_health_tool(store, &req.params, ref_name),
                "list_unresolved" => self.list_unresolved_tool(store, &req.params, ref_name),
                "run_tests" => self.run_tests_tool(store, adapter, &req.params),

                "run_codegen" => self
                    .run_codegen(store, adapter, &req.params)
                    .and_then(|report| {
                        let error = report.error.clone();
                        let value = to_json(report)?;
                        if let Some(error) = error {
                            failure_detail = Some(value);
                            Err(error)
                        } else {
                            Ok(value)
                        }
                    }),

                "install_packages" => self
                    .deps_tool(store, adapter, &req.session_id, &req.params)
                    .map_err(|error| {
                        if let Some(violation) = &error.policy_violation {
                            failure_detail = Some(json!({
                                "error_code": "POLICY_DENIED",
                                "policy_violation": violation,
                            }));
                        }
                        error.to_string()
                    }),

                "create_branch" | "list_branches" | "delete_branch" => {
                    self.branch_tool(store, req, &mut failure_detail)
                }
                "propose_merge" | "approve_merge" => {
                    self.handle_review_merge_tool(store, adapter, req, &mut failure_detail)
                }
                other => Err(format!("unknown tool: {other}")),
            }
        };

        let outcome = outcome.and_then(|value| {
            if let Some((observed_ref, _, snapshot)) = &observed {
                self.session_cursor(&req.session_id)
                    .observe(store, observed_ref, snapshot, &returned_reads)
                    .map_err(|error| error.to_string())?;
            }
            if req.tool == "commit" {
                // `sibling_additions` (#184) never reports the session's own new symbols.
                self.session_cursor(&req.session_id)
                    .note_commit(store, &value);
            }
            Ok(value)
        });

        // Piggybacked stale-contract check runs on EVERY call (O(|read_set|) RAM via SQLite index!)
        if let Some(target_sid) = str_param(&req.params, "symbol_id")
            && matches!(
                req.tool.as_str(),
                "write_symbol" | "replace_in_symbol" | "rename_symbol" | "delete_symbol"
            )
        {
            returned_reads.insert(target_sid.to_string());
        }
        let warnings = Self::head_snapshot_id(store, warning_ref)
            .map(|snap_id| {
                self.session_cursor(&req.session_id)
                    .on_tool_call_store_for_ref(
                        store,
                        adapter,
                        warning_ref,
                        &snap_id,
                        &returned_reads,
                    )
            })
            .unwrap_or_default();

        let (ok, mut result) = match outcome {
            Ok(result) => (true, result),
            Err(msg) => {
                let mut result = json!({ "error": msg });
                if let (Some(Value::Object(extra)), Value::Object(obj)) =
                    (failure_detail, &mut result)
                {
                    obj.extend(extra);
                }
                (false, result)
            }
        };
        // Soft tx-size advisory (issue #40): never changes `ok`, never blocks a commit.
        self.attach_tx_size_advisory(req.tool.as_str(), &req.params, &mut result);
        // Response token budget (#72): oversized successful replies of the unbounded read tools
        // are cut down structurally; errors and every other tool pass through untouched.
        let result = self.enforce_response_budget(req.tool.as_str(), &req.params, ok, result);
        ToolResponse {
            ok,
            warnings,
            result,
        }
    }
    /// Attach or clear the optional L2 shared remote HTTP test cache client (#361).
    #[must_use]
    pub fn with_remote_cache(
        mut self,
        client: Option<std::sync::Arc<test_runner::RemoteTestCacheClient>>,
    ) -> Self {
        self.remote_cache = client;
        self
    }
    /// Optional L2 shared remote HTTP test cache client (`SACE_CACHE_URL`, #361).
    #[must_use]
    pub fn remote_cache(&self) -> Option<&std::sync::Arc<test_runner::RemoteTestCacheClient>> {
        self.remote_cache.as_ref()
    }
}

/// Crash-durable transaction hooks for hosts that persist their own `tx_id` sequence and every
/// open tx (e.g. `sace-server`, Model 25 `models/durable_tx_restart.qnt`).
impl SgpServer {
    /// Use deterministic GC pin keys (`tx:<prefix>:<tx_id>`) so pins created before a crash are
    /// reclaimed cleanly after [`Self::hydrate_tx`] or crash-expiry.
    #[must_use]
    pub fn with_stable_pin_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.commit_engine = self.commit_engine.with_stable_pin_prefix(prefix);
        self
    }

    /// The GC snapshot pin key used for `tx_id`.
    pub fn tx_pin_key(&self, tx_id: u64) -> String {
        self.commit_engine.tx_pin_key(tx_id)
    }

    /// Make the NEXT `begin_tx` tool call open exactly `tx_id` (allocated by the host from its
    /// crash-durable sequence). The host must compare the id the call returns: an id that is
    /// still open is skipped, never reused.
    pub fn reserve_next_tx_id(&mut self, tx_id: u64) {
        self.commit_engine.reserve_next_tx_id(tx_id);
    }

    /// Re-open a durable copy of an open tx under its own id after a restart (its base
    /// snapshot is pinned first; an id already open is refused).
    pub fn hydrate_tx(&mut self, store: &mut dyn ObjectStore, tx: TxHandle) -> Result<u64, String> {
        self.commit_engine
            .hydrate_tx(store, tx)
            .map_err(|e| e.to_string())
    }
}

/// Wall clock for commit metadata (`Commit::timestamp_ms`): the injected
/// [`sace_engine::Clock`] of the production server. The pure engine never reads time itself.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl sace_engine::Clock for SystemClock {
    #[expect(
        clippy::disallowed_methods,
        reason = "wall-clock read used ONLY for commit timestamp metadata; the engine receives \
                  it as a plain value and never derives snapshot ids or state from it"
    )]
    fn now_ms(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
    }
}

/// Shared handle to the server's injected clock (`Debug` without requiring it of the clock).
#[derive(Clone)]
struct ClockHandle(std::sync::Arc<dyn sace_engine::Clock>);

impl std::fmt::Debug for ClockHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ClockHandle")
    }
}

mod callers_trace;
mod dep_index;
mod impact_tools;

pub use dep_index::SharedDepCache;

mod codegen;
pub mod sgp;
mod tx_reads;

/// Affected-tests metadata for Git PR exports.
mod affected_tests;

pub mod scratch_gc;
pub mod sgp_session;
mod write_file;

/// Use Git's visible path list for built-in routes when the source is a worktree.
pub fn git_import_candidates(root: &str) -> Result<Option<Vec<String>>, String> {
    sace_git::worktree_file_list(Path::new(root)).map_err(|error| error.to_string())
}

/// Let the fallback select paths before reading any bodies, also in plain directories.
pub fn text_import_candidates(root: &str) -> Result<Option<Vec<String>>, String> {
    if let Some(paths) = git_import_candidates(root)? {
        return Ok(Some(paths));
    }
    sace_adapter_text::TextAdapter::from_spec("**")?
        .discover(Path::new(root))
        .map(Some)
}

pub mod bloat_audit;
pub(crate) mod line_endings;
pub mod replace;
pub mod review_merge;
mod split_suggest;
