//! SGP tool entry points (`prepare_run_tests`, `begin_run_tests`, `RunTestsCall`) and
//! `commands` batch parsing for `run_tests`.

use super::cache::{ClosureDigest, ExecContext, TestCacheCodec};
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
    }))
}

impl SgpServer {
    /// Phase A of the `run_tests` tool: parse `params`, apply `impacted_only`, resolve the open
    /// tx (`tx_id`) or the committed `ref` / commit id (default `main`) and plan the workspace.
    // @sace-calls lookup_test_cache
    pub fn prepare_run_tests(
        &self,
        store: &mut dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        params: &Value,
    ) -> Result<PreparedTestRun, String> {
        let ref_name = str_param(params, "ref").unwrap_or("main");
        let batch = parse_command_batch(params)?;
        let mut command = str_param(params, "command").unwrap_or_default().to_string();
        let tx_id = params.get("tx_id").and_then(Value::as_u64);
        let timeout_ms = params.get("timeout_ms").and_then(Value::as_u64);
        let max_out = params.get("max_output_bytes").and_then(Value::as_u64);
        let mut args = string_list(params, "args")?.unwrap_or_default();
        let mode = ProjectionMode::parse(str_param(params, "projection"))?;
        let impacted_only = params
            .get("impacted_only")
            .and_then(Value::as_bool)
            .unwrap_or(false);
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
        let (spec, impact) = if batch.is_some() && impacted_only {
            (
                spec,
                full_run("compound test runs execute each command in full"),
            )
        } else {
            self.impacted_run_spec(store, adapter, tx_id, impacted_only, spec, suite.as_ref())?
        };
        let spec = crate::runner_port::with_local_runner(spec, self.repo_root());
        let cache_key = match self.lookup_test_cache(
            store,
            params,
            tx_id,
            ref_name,
            suite.as_ref(),
            &spec,
            batch.as_ref(),
        )? {
            Ok(hit) => {
                return Ok(PreparedTestRun::cached_hit(
                    spec,
                    batch,
                    tx_id,
                    self.repo_root(),
                    impact,
                    hit,
                ));
            }
            Err(miss_key) => miss_key,
        };
        let target = match tx_id {
            Some(tx_id) => RunTarget::Staged {
                tx_id,
                plan: self.plan_staged_run(store, tx_id, mode)?,
            },
            None => RunTarget::Committed {
                commit: Self::resolve_commit(store, ref_name)?,
                mode,
            },
        };
        let mut run = prepare_tests(store, self.repo_root(), target, spec)?
            .with_impact(impact)
            .with_cache_key(cache_key.clone())
            .with_coalescer(cache_key.is_some().then(|| self.test_coalescer.clone()))
            .with_remote_cache(cache_key.as_ref().and_then(|_| self.remote_cache.clone()));
        run.batch = batch;
        Ok(run)
    }

    /// Check `test_result_cache` before workspace materialization (`models/test_cache.qnt`).
    /// Returns `Ok(Ok(report))` on cache hit, `Ok(Err(Some(key)))` on cacheable miss, or
    /// `Ok(Err(None))` when uncacheable (`no_cache`, uncacheable suite/batch, dirty/non-Git
    /// checkout, or unknown toolchain).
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
    ) -> Result<Result<super::TestRunReport, Option<String>>, String> {
        if spec.command.trim().is_empty() {
            return Err("run_tests requires a non-empty `command`".into());
        }
        let no_cache = params
            .get("no_cache")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if no_cache
            || !suite.is_none_or(|s| s.cacheable)
            || !batch.is_none_or(|b| b.cacheable)
            || crate::runtime_trace::wants_runtime_edges(params)
        {
            return Ok(Err(None));
        }
        let Some(toolchain_digest) = self.toolchain_versions.probe_for_spec(
            spec,
            batch.map(|b| b.commands.as_slice()),
            self.repo_root(),
        ) else {
            return Ok(Err(None));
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
        let Some(checkout_head) = ExecContext::verified_checkout_head(self.repo_root()) else {
            return Ok(Err(None));
        };
        let count = store
            .container_count_in_snapshot(&base_snap_id)
            .map_err(|e| e.to_string())?;
        let (effective_snapshot_id, closure) = if count <= FULL_PROJECTION_MAX_CONTAINERS {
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
            let closure = self.closure_cache.compute_with_head(
                &snapshot,
                has_runtime_edges,
                self.repo_root(),
                checkout_head.as_deref(),
                spec,
                batch.is_some(),
            );
            (snapshot.snapshot_id, closure)
        } else {
            let eff_id = match tx_id {
                Some(id) => {
                    let tx = self
                        .commit_engine()
                        .active_tx(id)
                        .ok_or_else(|| format!("tx not found: {id}"))?;
                    sace_model::content_hash(&(&base_snap_id, sace_model::content_hash(tx)))
                }
                None => base_snap_id,
            };
            let closure = ClosureDigest::full_snapshot_with_head(
                eff_id.clone(),
                self.repo_root(),
                checkout_head.as_deref(),
            );
            (eff_id, closure)
        };
        let suite_name = suite.map(|s| s.name.clone());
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
            return Ok(Ok(report));
        }
        Ok(Err(Some(key)))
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
