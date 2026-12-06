//! `run_tests(record_runtime_edges: true)` (issue #39): harvest observed caller -> callee
//! transitions while a test command runs and record them as `ObservedRuntime` edges.
//!
//! Three phases, so `sace-server` holds no repo lock while the command runs:
//! 1. [`SgpServer::prepare_traced_run`] (store): resolve the committed ref, plan the workspace
//!    and create a [`TraceSession`] (a private temp dir holding a stdlib-only Python
//!    `sitecustomize` hook, injected through `PYTHONPATH`);
//! 2. [`TracedRun::execute`] (no store): run the command; every Python process appends its
//!    `(caller file:line, callee file:first line)` transitions under the session dir, with paths
//!    relative to the scratch workspace (or `repo_root`, for symlinked untouched dirs);
//! 3. [`TracedOutcome::record`] (store): map each `file:line` to the innermost live symbol of the
//!    projected container (the same projection the workspace was built from) and persist the
//!    edges with [`ObjectStore::record_runtime_edges`]: beside the graph, never in symbol refs.

use crate::test_runner::ProjectionMode;
use crate::test_runner::{PreparedTestRun, RunTarget, TestRunReport, TestRunSpec, prepare_tests};
use crate::{SgpServer, str_param, string_list, to_json};
use sace_engine::slice::is_banner_line;
use sace_engine::{LanguageAdapter, MemberIndex, ObjectStore};
use sace_model::{Commit, ProjectedContainer, RuntimeEdge, SymbolId};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Stdlib-only Python hook (loaded as `sitecustomize` via `PYTHONPATH`): a `sys.setprofile`
/// `call` hook (all threads) keeping every distinct in-repo transition, flushed at exit.
pub const PYTHON_TRACER: &str = r#""""SACE run_tests(record_runtime_edges) tracer (stdlib only)."""
import atexit
import os
import sys
import threading


def _sace_trace_install():
    out_dir = os.environ.get("SACE_TRACE_OUT")
    if not out_dir:
        return
    ws = os.environ.get("SACE_TRACE_WS")
    if not ws:
        ws = os.getcwd()
        os.environ["SACE_TRACE_WS"] = ws
    roots = []
    extra = [p for p in os.environ.get("SACE_TRACE_ROOTS", "").split(os.pathsep) if p]
    for root in [ws] + extra:
        real = os.path.realpath(root).rstrip(os.sep) + os.sep
        if real not in roots:
            roots.append(real)
    here = os.path.realpath(os.path.dirname(os.path.abspath(__file__))) + os.sep
    cache = {}
    edges = set()

    def rel(filename):
        if filename in cache:
            return cache[filename]
        found = None
        if filename and not filename.startswith("<"):
            real = os.path.realpath(filename)
            if not real.startswith(here):
                for root in roots:
                    if real.startswith(root):
                        found = real[len(root):].replace(os.sep, "/")
                        break
        cache[filename] = found
        return found

    def profile(frame, event, arg):
        if event != "call" or frame.f_code.co_name == "<module>":
            return
        caller = frame.f_back
        if caller is None:
            return
        callee = rel(frame.f_code.co_filename)
        if callee is None:
            return
        source = rel(caller.f_code.co_filename)
        if source is None:
            return
        edges.add((source, caller.f_lineno, callee, frame.f_code.co_firstlineno))

    def flush():
        sys.setprofile(None)
        threading.setprofile(None)
        path = os.path.join(out_dir, "edges-%d.tsv" % os.getpid())
        try:
            with open(path, "a", encoding="utf-8") as f:
                for e in sorted(edges):
                    f.write("%s\t%d\t%s\t%d\n" % e)
        except OSError:
            pass

    atexit.register(flush)
    threading.setprofile(profile)
    sys.setprofile(profile)


_sace_trace_install()
"#;

/// One raw transition reported by the tracer.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct RawTransition {
    pub caller_path: String,
    pub caller_line: usize,
    pub callee_path: String,
    pub callee_line: usize,
}

/// RAII trace directory (`hook/sitecustomize.py` + `out/`), removed on drop. Lives outside the
/// scratch workspace, so it survives the workspace teardown until the edges are collected.
#[derive(Debug)]
pub struct TraceSession {
    dir: PathBuf,
}

impl Drop for TraceSession {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl TraceSession {
    /// Create the session and the environment the traced command needs.
    pub fn create(repo_root: Option<&Path>) -> Result<(Self, Vec<(String, String)>), String> {
        static NEXT_SESSION: AtomicU64 = AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "sace-runtime-trace-{}-{}",
            std::process::id(),
            NEXT_SESSION.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        let session = Self { dir };
        let hook = session.dir.join("hook");
        let out = session.dir.join("out");
        fs::create_dir_all(&hook).map_err(|e| format!("runtime trace dir: {e}"))?;
        fs::create_dir_all(&out).map_err(|e| format!("runtime trace dir: {e}"))?;
        fs::write(hook.join("sitecustomize.py"), PYTHON_TRACER)
            .map_err(|e| format!("runtime trace hook: {e}"))?;
        let mut paths = vec![hook.clone()];
        if let Some(existing) = std::env::var_os("PYTHONPATH") {
            paths.extend(std::env::split_paths(&existing));
        }
        let pythonpath = std::env::join_paths(paths).map_err(|e| e.to_string())?;
        let mut env = vec![
            (
                "PYTHONPATH".to_string(),
                pythonpath.to_string_lossy().into_owned(),
            ),
            (
                "SACE_TRACE_OUT".to_string(),
                out.to_string_lossy().into_owned(),
            ),
        ];
        if let Some(root) = repo_root {
            let real = sace_host::canonical_plain(root).unwrap_or_else(|_| root.to_path_buf());
            env.push((
                "SACE_TRACE_ROOTS".to_string(),
                real.to_string_lossy().into_owned(),
            ));
        }
        Ok((session, env))
    }

    /// Every distinct transition the traced processes flushed.
    pub fn collect(&self) -> Result<BTreeSet<RawTransition>, String> {
        let mut out = BTreeSet::new();
        let Ok(entries) = fs::read_dir(self.dir.join("out")) else {
            return Ok(out);
        };
        for entry in entries.flatten() {
            let text = fs::read_to_string(entry.path()).map_err(|e| e.to_string())?;
            out.extend(text.lines().filter_map(Self::parse_transition));
        }
        Ok(out)
    }

    fn parse_transition(line: &str) -> Option<RawTransition> {
        let mut it = line.split('\t');
        let (cp, cl, ep, el) = (it.next()?, it.next()?, it.next()?, it.next()?);
        Some(RawTransition {
            caller_path: cp.to_string(),
            caller_line: cl.parse().ok()?,
            callee_path: ep.to_string(),
            callee_line: el.parse().ok()?,
        })
    }
}

/// A traced run after Phase 1: owns everything the command needs (no store, no lock).
#[derive(Debug)]
pub struct TracedRun {
    run: PreparedTestRun,
    session: TraceSession,
    commit: Commit,
    observed_by: String,
}

/// A traced run after Phase 2: the report plus the raw transitions to map and record.
#[derive(Debug)]
pub struct TracedOutcome {
    pub report: TestRunReport,
    pub transitions: BTreeSet<RawTransition>,
    commit: Commit,
    observed_by: String,
}

impl TracedRun {
    /// Build into `dir` unless the spec names its own `CARGO_TARGET_DIR`
    /// ([`PreparedTestRun::with_cargo_target_dir`]).
    #[must_use]
    pub fn with_cargo_target_dir(mut self, dir: &Path) -> Self {
        self.run = self.run.with_cargo_target_dir(dir);
        self
    }

    /// Phase 2: run the command (no store, no lock) and collect the transitions.
    pub fn execute(self, adapter: &dyn LanguageAdapter) -> Result<TracedOutcome, String> {
        let report = self.run.run(adapter)?;
        let transitions = self.session.collect()?;
        Ok(TracedOutcome {
            report,
            transitions,
            commit: self.commit,
            observed_by: self.observed_by,
        })
    }
}

/// `start byte -> symbol` lookup of one projected file, by stripped (on-disk) line.
struct FileIndex {
    /// Byte offset (in the projected text) of the first non-blank char of each line the
    /// workspace file kept after `strip_banner`, in order (index 0 = line 1).
    line_offsets: Vec<usize>,
    /// `(start, end, symbol)` of every symbol-mapped span.
    spans: Vec<(usize, usize, SymbolId)>,
}

impl FileIndex {
    fn new(proj: &ProjectedContainer, path: &str) -> Option<Self> {
        let text = proj.files.get(path)?;
        let spans = proj
            .maps
            .get(path)?
            .iter()
            .filter_map(|e| {
                e.symbol_id
                    .as_ref()
                    .map(|s| (e.start_byte, e.end_byte, s.clone()))
            })
            .collect();
        // Mirror `strip_banner`: banner lines and the blank lines right after a leading banner
        // are dropped from the workspace file.
        let mut line_offsets = Vec::new();
        let mut offset = 0usize;
        let mut skipping_leading_blanks = false;
        for line in text.split_inclusive('\n') {
            let len = line.len();
            if is_banner_line(line) {
                skipping_leading_blanks = line_offsets.is_empty();
            } else if !(skipping_leading_blanks && line.trim().is_empty()) {
                skipping_leading_blanks = false;
                line_offsets.push(offset + (len - line.trim_start().len()));
            }
            offset += len;
        }
        Some(Self {
            line_offsets,
            spans,
        })
    }

    /// Innermost symbol whose span holds 1-based workspace line `line`.
    fn symbol_at(&self, line: usize) -> Option<&SymbolId> {
        let at = *self.line_offsets.get(line.checked_sub(1)?)?;
        self.spans
            .iter()
            .filter(|(s, e, _)| *s <= at && at < *e)
            .min_by_key(|(s, e, _)| e - s)
            .map(|(_, _, id)| id)
    }
}

impl TracedOutcome {
    /// Phase 3: map the transitions to live symbols of the run's commit and record them.
    /// Returns the `run_tests` result with a `runtime_edges` summary.
    pub fn record(
        self,
        store: &mut dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
    ) -> Result<Value, String> {
        /// Edges echoed back in the tool result (all are recorded).
        const MAX_REPORTED_EDGES: usize = 50;
        let snap_id = self.commit.snapshot_id.clone();
        let paths: BTreeSet<&str> = self
            .transitions
            .iter()
            .flat_map(|t| [t.caller_path.as_str(), t.callee_path.as_str()])
            .collect();
        let mut files: BTreeMap<&str, FileIndex> = BTreeMap::new();
        for path in paths {
            let Some(cid) = store
                .find_container_by_path_in_snapshot(&snap_id, path)
                .map_err(|e| e.to_string())?
            else {
                continue;
            };
            let mut seeds = BTreeSet::new();
            seeds.insert(cid.clone());
            let slice = store
                .get_closure_snapshot(&snap_id, &seeds)
                .map_err(|e| e.to_string())?;
            let Ok(proj) = MemberIndex::new(&slice).project(adapter, &cid) else {
                continue;
            };
            if let Some(idx) = FileIndex::new(&proj, path) {
                files.insert(path, idx);
            }
        }
        let mut edges: BTreeSet<(SymbolId, SymbolId)> = BTreeSet::new();
        let mut unmapped = 0usize;
        for t in &self.transitions {
            let from = files
                .get(t.caller_path.as_str())
                .and_then(|f| f.symbol_at(t.caller_line));
            let to = files
                .get(t.callee_path.as_str())
                .and_then(|f| f.symbol_at(t.callee_line));
            match (from, to) {
                (Some(f), Some(t)) if f != t => {
                    edges.insert((f.clone(), t.clone()));
                }
                (Some(_), Some(_)) => {}
                _ => unmapped += 1,
            }
        }
        let records: Vec<RuntimeEdge> = edges
            .iter()
            .map(|(from, to)| RuntimeEdge {
                from: from.clone(),
                to: to.clone(),
                observed_by: self.observed_by.clone(),
                commit_id: self.commit.commit_id.clone(),
            })
            .collect();
        let recorded = if records.is_empty() {
            0
        } else {
            store
                .record_runtime_edges(&records)
                .map_err(|e| e.to_string())?
        };
        let mut out = to_json(&self.report)?;
        if let Value::Object(o) = &mut out {
            o.insert(
                "runtime_edges".into(),
                json!({
                    "commit_id": self.commit.commit_id,
                    "observed_by": self.observed_by,
                    "transitions": self.transitions.len(),
                    "unmapped_transitions": unmapped,
                    "recorded": recorded,
                    "edges": edges
                        .iter()
                        .take(MAX_REPORTED_EDGES)
                        .map(|(f, t)| json!({ "from": f, "to": t }))
                        .collect::<Vec<_>>(),
                }),
            );
        }
        Ok(out)
    }
}

/// Whether a `run_tests` call asks for runtime edge harvesting.
pub fn wants_runtime_edges(params: &Value) -> bool {
    params
        .get("record_runtime_edges")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

impl SgpServer {
    /// Phase 1 of `run_tests(record_runtime_edges: true)`: committed ref or commit id only.
    pub fn prepare_traced_run(
        &self,
        store: &mut dyn ObjectStore,
        params: &Value,
    ) -> Result<TracedRun, String> {
        /// Longest `observed_by` provenance string kept.
        const MAX_OBSERVED_BY: usize = 200;
        if params.get("commands").is_some() {
            return Err("`run_tests`: `commands` cannot record runtime edges".into());
        }
        if params.get("tx_id").is_some_and(|t| !t.is_null()) {
            return Err("`record_runtime_edges` needs a committed `ref` (no `tx_id`): runtime edges are attached to committed symbols".into());
        }
        let ref_name = str_param(params, "ref").unwrap_or("main");
        let command = str_param(params, "command").unwrap_or_default().to_string();
        let args = string_list(params, "args")?.unwrap_or_default();
        let mode = ProjectionMode::parse(str_param(params, "projection"))?;
        let commit = Self::resolve_commit(store, ref_name)?;
        let mut observed_by = format!("run_tests: {command} {}", args.join(" "));
        if observed_by.len() > MAX_OBSERVED_BY {
            let cut = (0..=MAX_OBSERVED_BY)
                .rev()
                .find(|i| observed_by.is_char_boundary(*i))
                .unwrap_or(0);
            observed_by.truncate(cut);
        }
        let mut spec = TestRunSpec::new(
            command,
            args,
            params.get("timeout_ms").and_then(Value::as_u64),
            params.get("max_output_bytes").and_then(Value::as_u64),
        );
        let (session, env) = TraceSession::create(self.repo_root())?;
        spec.env = env;
        let target = RunTarget::Committed {
            commit: commit.clone(),
            mode,
        };
        let run = prepare_tests(store, self.repo_root(), target, spec)?;
        Ok(TracedRun {
            run,
            session,
            commit,
            observed_by: observed_by.trim_end().to_string(),
        })
    }

    /// `run_tests` tool (in-process `sace-sgp` path): plain, or traced when
    /// `record_runtime_edges` is set.
    pub(crate) fn run_tests_tool(
        &self,
        store: &mut dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        params: &Value,
    ) -> Result<Value, String> {
        if !wants_runtime_edges(params) {
            let run = self.prepare_run_tests(store, adapter, params)?;
            let cache_key = run.cache_key().map(str::to_owned);
            let report = run.run(adapter)?;
            if let Some(key) = cache_key {
                crate::test_runner::TestCacheCodec::store_report(
                    store,
                    &key,
                    &report,
                    self.clock.0.now_ms(),
                );
            }
            return to_json(report);
        }
        self.prepare_traced_run(store, params)?
            .execute(adapter)?
            .record(store, adapter)
    }
}

/// [`TracedRun`] seen through its workspace-slot builders (issue #216).
type SlottedTracedRun = TracedRun;

impl SlottedTracedRun {
    /// Run in the stable workspace `dir` ([`PreparedTestRun::with_workspace_slot`]).
    #[must_use]
    pub fn with_workspace_slot(mut self, dir: &Path) -> Self {
        self.run = self.run.with_workspace_slot(dir);
        self
    }

    /// Run in the warm stable workspace `dir` ([`PreparedTestRun::with_warm_workspace_slot`]).
    #[must_use]
    pub fn with_warm_workspace_slot(
        mut self,
        dir: &Path,
        warm: &crate::test_runner::WarmSlot,
    ) -> Self {
        self.run = self.run.with_warm_workspace_slot(dir, warm);
        self
    }
}
