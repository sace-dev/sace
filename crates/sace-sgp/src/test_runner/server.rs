//! SGP tool entry points (`prepare_run_tests`, `begin_run_tests`, `RunTestsCall`) and
//! `commands` batch parsing for `run_tests`.

use super::cache::{
    ClosureDigest, ExecContext, TestCacheCodec, container_ids_at, is_fully_loaded, vitest_slice,
};
use super::{
    CommandBatch, FULL_PROJECTION_MAX_CONTAINERS, PreparedTestRun, ProjectionMode, RunTarget,
    TestRunSpec, WarmSlot, prepare_tests, wall_clock_now,
};
use crate::runner_port::full_run;
use crate::{SgpServer, ToolResponse, str_param, string_list, to_json};
use sace_engine::{LanguageAdapter, ObjectStore, WarningDelivery};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::Path;

/// `run_tests` without `command`, `commands` or `suite` (#298): the `sace.toml` `[tests.*]` suites
/// the run targets (the open tx's view, else `ref_name`'s head, with `local.toml`), else the
/// suites discovered in the server's checkout ([`crate::runner_port::discover_test_suites`]).
/// One suite runs as `run_tests(suite:)` would (narrowable); several root-level suites run as
/// one `commands` batch.
fn default_test_run(
    server: &SgpServer,
    store: &dyn ObjectStore,
    tx_id: Option<u64>,
    ref_name: &str,
) -> Result<
    (
        Option<crate::repo_config::ResolvedSuite>,
        Option<CommandBatch>,
    ),
    String,
> {
    use crate::repo_config::snapshot;
    let config = match tx_id {
        Some(tx_id) => {
            let tx = server
                .commit_engine()
                .active_tx(tx_id)
                .ok_or_else(|| format!("tx not found: {tx_id}"))?;
            snapshot::load_in_tx(store, tx)
        }
        None => snapshot::load(
            store,
            &SgpServer::resolve_commit(store, ref_name)?.snapshot_id,
        ),
    }
    .map_err(|e| format!("`run_tests`: {e}"))?
    .unwrap_or_default();
    let suites = if config.tests.is_empty() {
        let root = server.repo_root().ok_or(
            "`run_tests`: pass `command`, `commands` or `suite` (no checkout to discover test \
             suites in)",
        )?;
        crate::runner_port::discover_test_suites(root, None)
    } else {
        let local = server.local_config()?;
        config
            .tests
            .keys()
            .map(|name| config.resolve_suite(name, local.as_ref()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?
    };
    let names = || {
        suites
            .iter()
            .map(|s| s.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    match suites.as_slice() {
        [] => Err(
            "`run_tests`: no `command`, `commands` or `suite`, and no test suite was found \
             (declare `[tests.<name>]` in sace.toml)"
                .into(),
        ),
        [one] => Ok((Some(one.clone()), None)),
        many if 16 < many.len() || many.iter().any(|s| s.cwd.is_some() || !s.env.is_empty()) => {
            Err(format!(
                "`run_tests`: {} test suites ({}) cannot run as one batch; pass `suite`",
                many.len(),
                names()
            ))
        }
        many => Ok((
            None,
            Some(CommandBatch {
                commands: many
                    .iter()
                    .filter_map(|s| {
                        let (program, args) = s.command.split_first()?;
                        Some((program.clone(), args.to_vec()))
                    })
                    .collect(),
                fail_fast: true,
                cacheable: many.iter().all(|s| s.cacheable),
                timeout_secs: many.iter().filter_map(|s| s.timeout_secs).max(),
            }),
        )),
    }
}

fn parse_command_batch(params: &Value) -> Result<Option<CommandBatch>, String> {
    let Some(commands) = params.get("commands") else {
        return Ok(None);
    };
    if ["command", "args", "suite"]
        .iter()
        .any(|key| params.get(key).is_some())
    {
        return Err(
            "`run_tests`: `commands` is exclusive with `command`, `args` and `suite`".into(),
        );
    }
    if params.get("record_runtime_edges").and_then(Value::as_bool) == Some(true) {
        return Err("`run_tests`: `commands` cannot record runtime edges".into());
    }
    let commands = commands
        .as_array()
        .filter(|commands| (1..=16).contains(&commands.len()))
        .ok_or("`run_tests`: `commands` must contain 1 to 16 command arrays")?;
    let commands = commands
        .iter()
        .enumerate()
        .map(|(index, command)| {
            let words = command
                .as_array()
                .and_then(|words| words.iter().map(Value::as_str).collect::<Option<Vec<_>>>());
            let (program, args) = words
                .as_deref()
                .and_then(<[_]>::split_first)
                .filter(|(program, args)| {
                    !program.trim().is_empty()
                        && !program.contains('\0')
                        && args.iter().all(|arg| !arg.contains('\0'))
                })
                .ok_or_else(|| {
                    format!("`run_tests`: `commands` entry {index} must contain a non-empty program and string arguments without NUL")
                })?;
            Ok((
                (*program).to_string(),
                args.iter().map(|arg| (*arg).to_string()).collect(),
            ))
        })
        .collect::<Result<_, String>>()?;
    let fail_fast = params
        .get("fail_fast")
        .map_or(Some(true), Value::as_bool)
        .ok_or("`run_tests`: `fail_fast` must be a boolean")?;
    Ok(Some(CommandBatch {
        commands,
        fail_fast,
        cacheable: true,
        timeout_secs: None,
    }))
}

impl SgpServer {
    /// Resolve `suite`, `command`, `commands`, default suites (#298), `sandbox`, and
    /// `deps_workspace` into the initial [`InitialTestSpec`].
    fn build_initial_test_spec(
        &self,
        store: &dyn ObjectStore,
        params: &Value,
        tx_id: Option<u64>,
        ref_name: &str,
    ) -> Result<InitialTestSpec, String> {
        let batch = parse_command_batch(params)?;
        let mut command = str_param(params, "command").unwrap_or_default().to_string();
        let timeout_ms = params.get("timeout_ms").and_then(Value::as_u64);
        let max_out = params.get("max_output_bytes").and_then(Value::as_u64);
        let mut args = string_list(params, "args")?.unwrap_or_default();
        let suite = match str_param(params, "suite") {
            None => None,
            Some(_) if !command.is_empty() => {
                return Err("`run_tests`: pass `suite` or `command`, not both".into());
            }
            Some(name) => {
                let (resolved, command_words) =
                    match self.resolve_test_suite(store, tx_id, ref_name, name) {
                        Ok(suite) => {
                            let words = suite.command.clone();
                            (Some(suite), words)
                        }
                        Err(error @ crate::repo_config::SuiteError::Unknown { .. })
                            if params["sgp_cargo_suite_fallback"] == true =>
                        {
                            let fallback = crate::sgp::cargo_suite_fallback(name)
                                .ok_or_else(|| error.to_string())?;
                            (None, fallback.into_iter().map(str::to_owned).collect())
                        }
                        Err(error) => return Err(error.to_string()),
                    };
                let mut words = command_words.into_iter();
                command = words.next().unwrap_or_default();
                let mut full: Vec<String> = words.collect();
                full.append(&mut args);
                args = full;
                resolved
            }
        };
        // #298: neither `command`, `commands` nor `suite`: run the checkout's own suites.
        let (suite, batch) = if batch.is_none() && suite.is_none() && command.is_empty() {
            let (one, many) = default_test_run(self, store, tx_id, ref_name)?;
            if let Some((program, rest)) = one.as_ref().and_then(|s| s.command.split_first()) {
                command.clone_from(program);
                let mut full = rest.to_vec();
                full.append(&mut args);
                args = full;
            }
            (one, many)
        } else {
            (suite, batch)
        };
        if let Some(first) = batch.as_ref().and_then(|batch| batch.commands.first()) {
            (command, args) = first.clone();
        }
        // An explicit `timeout_ms` wins; else the suite's (or batched suites') `timeout_secs`.
        let timeout_ms = timeout_ms.or_else(|| {
            suite
                .as_ref()
                .and_then(|s| s.timeout_secs)
                .or_else(|| batch.as_ref().and_then(|b| b.timeout_secs))
                .map(|secs| secs.saturating_mul(1_000))
        });
        let mut spec = TestRunSpec::new(command, args, timeout_ms, max_out);
        if let Some(suite) = &suite {
            spec.env.clone_from(&suite.env);
            spec.cwd.clone_from(&suite.cwd);
        }
        spec.sandbox = {
            use crate::repo_config::snapshot;
            let loaded = if let Some(tx_id) = tx_id {
                self.commit_engine()
                    .active_tx(tx_id)
                    .and_then(|tx| snapshot::load_in_tx(store, tx).ok().flatten())
            } else {
                Self::resolve_commit(store, ref_name)
                    .ok()
                    .and_then(|c| snapshot::load(store, &c.snapshot_id).ok().flatten())
            };
            loaded.map(|c| c.sandbox).unwrap_or_default()
        };
        let deps_branch = tx_id
            .and_then(|id| {
                self.commit_engine()
                    .active_tx(id)
                    .map(|tx| tx.target_ref.as_str())
            })
            .unwrap_or(ref_name);
        let deps_ws = crate::deps::workspace_dir(
            &crate::deps::default_work_dir(self.repo_root()),
            deps_branch,
        );
        if deps_ws.is_dir() {
            spec.deps_workspace = Some(deps_ws);
        }
        Ok(InitialTestSpec { spec, suite, batch })
    }

    /// Phase A of the `run_tests` tool: parse `params`, apply `impacted_only`, resolve the open
    /// tx (`tx_id`) or the committed `ref` / commit id (default `main`) and plan the workspace.
    // @sace-calls build_initial_test_spec
    // @sace-calls plan_staged_load
    // @sace-calls lookup_test_cache
    // @sace-calls with_js_bin_path
    // @sace-calls with_cache_miss_reason
    pub fn prepare_run_tests(
        &self,
        store: &mut dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        params: &Value,
    ) -> Result<PreparedTestRun, String> {
        let ref_name = str_param(params, "ref").unwrap_or("main");
        let tx_id = params.get("tx_id").and_then(Value::as_u64);
        let mode = ProjectionMode::parse(str_param(params, "projection"))?;
        let impacted_only = params
            .get("impacted_only")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let InitialTestSpec { spec, suite, batch } =
            self.build_initial_test_spec(store, params, tx_id, ref_name)?;
        let (spec, impact) = if batch.is_some() && impacted_only {
            (
                spec,
                full_run("compound test runs execute each command in full"),
            )
        } else {
            self.impacted_run_spec(store, adapter, tx_id, impacted_only, spec, suite.as_ref())?
        };
        let spec = super::with_js_bin_path(
            crate::runner_port::with_local_runner(spec, self.repo_root()),
            self.repo_root(),
        );
        let (cache_key, cache_miss_reason) = match self.lookup_test_cache(
            store,
            params,
            tx_id,
            ref_name,
            suite.as_ref(),
            &spec,
            batch.as_ref(),
        )? {
            CacheLookupOutcome::Hit(hit) => {
                return Ok(PreparedTestRun::cached_hit(
                    spec,
                    batch,
                    tx_id,
                    self.repo_root(),
                    impact,
                    *hit,
                ));
            }
            CacheLookupOutcome::Miss {
                cache_key,
                miss_reason,
            } => (cache_key, Some(miss_reason)),
        };
        let target = match tx_id {
            Some(tx_id) => RunTarget::Staged {
                tx_id,
                plan: self.plan_staged_load(store, tx_id, mode, &spec)?,
            },
            None => RunTarget::Committed {
                commit: Self::resolve_commit(store, ref_name)?,
                mode,
            },
        };
        let mut run = prepare_tests(store, self.repo_root(), target, spec)?
            .with_impact(impact)
            .with_cache_key(cache_key.clone())
            .with_cache_miss_reason(cache_miss_reason)
            .with_coalescer(cache_key.is_some().then(|| self.test_coalescer.clone()))
            .with_remote_cache(cache_key.as_ref().and_then(|_| self.remote_cache.clone()));
        run.batch = batch;
        Ok(run)
    }

    /// Check `test_result_cache` before workspace materialization (`models/test_cache.qnt`).
    /// Returns `CacheLookupOutcome::Hit` on cache hit, or `CacheLookupOutcome::Miss` with an
    /// optional cache key (for storing on pass) and an explicit `miss_reason`.
    // @sace-calls verified_checkout_head_with_reason
    // @sace-calls cache_closure
    // @sace-calls record_invocation_closure
    #[expect(
        clippy::too_many_arguments,
        reason = "internal Phase A cache lookup helper"
    )]
    fn lookup_test_cache(
        &self,
        store: &dyn ObjectStore,
        params: &Value,
        tx_id: Option<u64>,
        ref_name: &str,
        suite: Option<&crate::repo_config::ResolvedSuite>,
        spec: &TestRunSpec,
        batch: Option<&CommandBatch>,
    ) -> Result<CacheLookupOutcome, String> {
        if spec.command.trim().is_empty() {
            return Err("run_tests requires a non-empty `command`".into());
        }
        let miss_uncacheable = |reason: String| {
            Ok(CacheLookupOutcome::Miss {
                cache_key: None,
                miss_reason: reason,
            })
        };
        let no_cache = params
            .get("no_cache")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if no_cache {
            return miss_uncacheable("no_cache_flag".to_string());
        }
        if !suite.is_none_or(|s| s.cacheable) {
            return miss_uncacheable("uncacheable_suite".to_string());
        }
        if !batch.is_none_or(|b| b.cacheable) {
            return miss_uncacheable("uncacheable_batch".to_string());
        }
        if crate::runtime_trace::wants_runtime_edges(params) {
            return miss_uncacheable("recording_runtime_edges".to_string());
        }
        let Some(toolchain_digest) = self.toolchain_versions.probe_for_spec(
            spec,
            batch.map(|b| b.commands.as_slice()),
            self.repo_root(),
        ) else {
            return miss_uncacheable(format!("unknown_toolchain:{}", spec.command));
        };
        let started = wall_clock_now();
        let base_snap_id = match tx_id {
            Some(id) => self
                .commit_engine()
                .active_tx(id)
                .ok_or_else(|| format!("tx not found: {id}"))?
                .base_snapshot_id
                .clone(),
            None => Self::resolve_commit(store, ref_name)?.snapshot_id,
        };
        let checkout_head = match ExecContext::verified_checkout_head_with_reason(self.repo_root())
        {
            Ok(head) => head,
            Err(reason) => return miss_uncacheable(reason),
        };
        let (effective_snapshot_id, closure, fallback_reason) = self.cache_closure(
            store,
            tx_id,
            base_snap_id,
            checkout_head.as_deref(),
            spec,
            batch.is_some(),
        )?;
        let suite_name = suite.map(|s| s.name.clone());
        let closure_hash = sace_model::content_hash(&closure);
        let invocation_miss = self.closure_cache.record_invocation_closure(
            suite_name.as_deref(),
            &spec.command,
            &spec.args,
            spec.cwd.as_deref(),
            &closure_hash,
        );
        let ctx = ExecContext::from_spec(
            suite_name,
            spec,
            batch.map(|b| (b.commands.as_slice(), b.fail_fast)),
            toolchain_digest,
        );
        let key = ctx.cache_key(&closure);
        let now_ms = self.clock.0.now_ms();
        if let Ok(Some(entry)) = store.get_cached_test_result_at(&key, now_ms) {
            let lookup_ms = super::exec::elapsed_ms(started);
            let report =
                TestCacheCodec::report_from_entry(&entry, effective_snapshot_id, tx_id, lookup_ms);
            return Ok(CacheLookupOutcome::Hit(Box::new(report)));
        }
        Ok(CacheLookupOutcome::Miss {
            cache_key: Some(key),
            miss_reason: fallback_reason.unwrap_or(invocation_miss),
        })
    }

    /// The dependency closure the cache key of a run covers: the snapshot id it reports, the
    /// digest, and why the digest fell back to the whole snapshot (if it did).
    // @sace-calls large_vitest_closure
    fn cache_closure(
        &self,
        store: &dyn ObjectStore,
        tx_id: Option<u64>,
        base_snap_id: String,
        checkout_head: Option<&str>,
        spec: &TestRunSpec,
        is_batch: bool,
    ) -> Result<(String, ClosureDigest, Option<String>), String> {
        let count = store
            .container_count_in_snapshot(&base_snap_id)
            .map_err(|e| e.to_string())?;
        if count <= FULL_PROJECTION_MAX_CONTAINERS {
            let snapshot = match tx_id {
                Some(id) => self
                    .commit_engine()
                    .tx_overlay_snapshot(store, id)
                    .map_err(|e| e.to_string())?,
                None => store
                    .get_snapshot(&base_snap_id)
                    .map_err(|e| e.to_string())?,
            };
            let has_runtime_edges = store.runtime_edge_count().unwrap_or(0) != 0;
            let outcome = self.closure_cache.compute_with_head_outcome(
                &snapshot,
                has_runtime_edges,
                self.repo_root(),
                checkout_head,
                spec,
                is_batch,
            );
            return Ok((
                snapshot.snapshot_id,
                outcome.digest,
                outcome.fallback_reason,
            ));
        }
        if tx_id.is_none()
            && !is_batch
            && let Some(scoped) =
                self.large_vitest_closure(store, &base_snap_id, checkout_head, spec)?
        {
            return Ok(scoped);
        }
        let eff_id = if let Some(id) = tx_id {
            let tx = self
                .commit_engine()
                .active_tx(id)
                .ok_or_else(|| format!("tx not found: {id}"))?;
            sace_model::content_hash(&(&base_snap_id, sace_model::content_hash(tx)))
        } else {
            base_snap_id
        };
        let closure =
            ClosureDigest::full_snapshot_with_head(eff_id.clone(), self.repo_root(), checkout_head);
        Ok((eff_id, closure, None))
    }

    /// The scoped closure of a Vitest run on a committed snapshot too large to load whole;
    /// `None` when the run has to be keyed on the whole snapshot.
    // @sace-calls vitest_slice
    // @sace-calls is_fully_loaded
    fn large_vitest_closure(
        &self,
        store: &dyn ObjectStore,
        snapshot_id: &str,
        checkout_head: Option<&str>,
        spec: &TestRunSpec,
    ) -> Result<Option<(String, ClosureDigest, Option<String>)>, String> {
        if !matches!(store.runtime_edge_count(), Ok(0)) {
            return Ok(None);
        }
        let Some(slice) = vitest_slice(
            store,
            snapshot_id,
            self.repo_root(),
            &spec.command,
            &spec.args,
        )?
        else {
            return Ok(None);
        };
        let outcome = self.closure_cache.compute_with_head_outcome(
            &slice,
            false,
            self.repo_root(),
            checkout_head,
            spec,
            false,
        );
        Ok(is_fully_loaded(&outcome.digest).then_some((
            slice.snapshot_id,
            outcome.digest,
            outcome.fallback_reason,
        )))
    }

    /// [`SgpServer::plan_staged_run`], plus what the command loads from the tx's view.
    // @sace-calls plan_load_set
    fn plan_staged_load(
        &self,
        store: &dyn ObjectStore,
        tx_id: u64,
        mode: ProjectionMode,
        spec: &TestRunSpec,
    ) -> Result<super::Materialization, String> {
        let mut plan = self.plan_staged_run(store, tx_id, mode)?;
        let base = self
            .commit_engine()
            .active_tx(tx_id)
            .ok_or_else(|| format!("tx not found: {tx_id}"))?
            .base_snapshot_id
            .clone();
        super::realize::plan_load_set(&mut plan, self.repo_root(), spec, &|paths| {
            let ids = container_ids_at(store, &base, paths)?;
            self.commit_engine()
                .tx_overlay_closure(store, tx_id, &ids)
                .map_err(|e| e.to_string())
        })?;
        Ok(plan)
    }

    /// `run_tests(suite: name)` (#142): the `[tests.<name>]` suite of the `sace.toml` the run
    /// targets (the open tx's view, else `ref_name`'s head), overlaid by the repo's `local.toml`.
    fn resolve_test_suite(
        &self,
        store: &dyn ObjectStore,
        tx_id: Option<u64>,
        ref_name: &str,
        name: &str,
    ) -> Result<crate::repo_config::ResolvedSuite, crate::repo_config::SuiteError> {
        use crate::repo_config::snapshot;
        let config = if let Some(tx_id) = tx_id {
            let tx = self
                .commit_engine()
                .active_tx(tx_id)
                .ok_or_else(|| format!("tx not found: {tx_id}"))?;
            snapshot::load_in_tx(store, tx)
        } else {
            let commit = Self::resolve_commit(store, ref_name)?;
            snapshot::load(store, &commit.snapshot_id)
        }
        .map_err(|e| format!("`run_tests(suite)`: {e}"))?
        .unwrap_or_default();
        let local = self.local_config()?;
        // Never the host environment: `config` may be an uncommitted draft (#142 review).
        config.resolve_suite(name, local.as_ref())
    }

    /// Phase A of a lock-free `run_tests` `tools/call` for `session_id` (`sace-server`): plan
    /// the run and deliver the session's stale-contract warnings now, under the caller's locks.
    /// The caller then releases them and calls [`RunTestsCall::finish`].
    pub fn begin_run_tests(
        &mut self,
        store: &mut dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        session_id: &str,
        params: &Value,
    ) -> RunTestsCall {
        let run = self.prepare_run_tests(store, adapter, params);
        let ref_name = str_param(params, "ref").unwrap_or("main");
        let warnings = Self::head_snapshot_id(store, ref_name)
            .map(|snap_id| {
                self.session_cursor(session_id).on_tool_call_store_for_ref(
                    store,
                    adapter,
                    ref_name,
                    &snap_id,
                    &BTreeSet::new(),
                )
            })
            .unwrap_or_default();
        RunTestsCall { run, warnings }
    }
}

impl RunTestsCall {
    /// Build into `dir` unless the spec names its own `CARGO_TARGET_DIR` (a no-op on a refused
    /// call): `sace-server` gives each concurrent Cargo run its test slot's private target dir.
    #[must_use]
    pub fn with_cargo_target_dir(mut self, dir: &Path) -> Self {
        self.run = self.run.map(|run| run.with_cargo_target_dir(dir));
        self
    }

    /// Run in the stable workspace `dir` ([`PreparedTestRun::with_workspace_slot`]; a no-op on
    /// a refused call): `sace-server` gives each Cargo test slot its own, so repeated Cargo runs
    /// keep the same absolute paths and stay incremental.
    #[must_use]
    pub fn with_workspace_slot(mut self, dir: &Path) -> Self {
        self.run = self.run.map(|run| run.with_workspace_slot(dir));
        self
    }

    /// `true` when Phase A resolved a cached passing result (`test_result_cache`).
    #[must_use]
    pub fn is_cache_hit(&self) -> bool {
        self.run.as_ref().is_ok_and(PreparedTestRun::is_cache_hit)
    }

    /// Content-addressed test cache key eligible to store on pass (`None` on hit or uncacheable).
    #[must_use]
    pub fn cache_key(&self) -> Option<&str> {
        self.run.as_ref().ok().and_then(PreparedTestRun::cache_key)
    }

    /// Phase B: run the prepared command (no store, no lock) and build exactly the
    /// [`ToolResponse`] that [`SgpServer::handle`] returns for `run_tests`.
    pub fn finish(self, adapter: &dyn LanguageAdapter) -> ToolResponse {
        let outcome = self.run.and_then(|run| run.run(adapter)).and_then(to_json);
        let (ok, result) = match outcome {
            Ok(result) => (true, result),
            Err(msg) => (false, json!({ "error": msg })),
        };
        ToolResponse {
            ok,
            warnings: self.warnings,
            result,
        }
    }
}

struct InitialTestSpec {
    spec: TestRunSpec,
    suite: Option<crate::repo_config::ResolvedSuite>,
    batch: Option<CommandBatch>,
}

enum CacheLookupOutcome {
    Hit(Box<super::TestRunReport>),
    Miss {
        cache_key: Option<String>,
        miss_reason: String,
    },
}

/// A `run_tests` tool call after Phase A ([`SgpServer::begin_run_tests`]): the prepared run (or
/// the validation error) plus the caller's piggybacked stale-contract warnings. It holds no store
/// and no server borrow, so [`RunTestsCall::finish`] runs the command with every lock released.
#[derive(Debug)]
pub struct RunTestsCall {
    run: Result<PreparedTestRun, String>,
    warnings: WarningDelivery,
}

impl RunTestsCall {
    /// Set `key=value` in the command's environment unless this run already sets `key`
    /// (server-side resource caps such as a JVM heap limit, issue #101).
    #[must_use]
    pub fn with_default_env(mut self, key: &str, value: &str) -> Self {
        if let Ok(run) = &mut self.run
            && !run.spec.env.iter().any(|(set, _)| set == key)
        {
            run.spec.env.push((key.to_string(), value.to_string()));
        }
        self
    }
}

/// [`RunTestsCall`] seen through its `sace-server` slot helpers (issue #216).
type SlottedRunTestsCall = RunTestsCall;

impl SlottedRunTestsCall {
    /// [`PreparedTestRun::with_warm_workspace_slot`] (a no-op on a refused call): `sace-server`
    /// runs every `run_tests` in its slot's warm stable workspace.
    #[must_use]
    pub fn with_warm_workspace_slot(mut self, dir: &Path, warm: &WarmSlot) -> Self {
        self.run = self.run.map(|run| run.with_warm_workspace_slot(dir, warm));
        self
    }

    /// Every program and argument this call runs (nothing on a refused call): the resolved
    /// command and its args (a `suite`'s command too), or every entry of a compound `commands`
    /// run. `sace-server` classifies the run by them, so `suite: "rust"` is a Cargo run.
    pub fn command_words(&self) -> impl Iterator<Item = &str> {
        let run = self.run.as_ref().ok();
        let single = run.filter(|run| run.batch.is_none()).map(|run| {
            std::iter::once(run.spec.command.as_str())
                .chain(run.spec.args.iter().map(String::as_str))
        });
        let batch = run
            .and_then(|run| run.batch.as_ref())
            .into_iter()
            .flat_map(|batch| batch.commands.iter())
            .flat_map(|(program, args)| {
                std::iter::once(program.as_str()).chain(args.iter().map(String::as_str))
            });
        single.into_iter().flatten().chain(batch)
    }
}
