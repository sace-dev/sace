//! Reporting (JSON and human text) and execution of selected suites for `sace impacted-tests`.

use super::super::Result;
use super::cache::Graph;
use super::select::Selection;
use sace_engine::ObjectStore;
use sace_mcp::runner_impact::ImpactTestPlan;
use sace_mcp::test_runner::TestRunSpec;
use sace_model::ContainerId;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

/// Run one selection in its working directory, streaming its output; its exit code.
pub(super) fn run_selection(root: &Path, selection: &Selection) -> Result<i32> {
    let dir = selection
        .spec
        .cwd
        .as_deref()
        .map_or_else(|| root.to_path_buf(), |cwd| root.join(cwd));
    println!(
        "\n==> [{}] {}",
        selection.name,
        shell_words(&selection.spec)
    );
    let status = sace_host::program_command(&selection.spec.command, None)
        .args(&selection.spec.args)
        .envs(selection.env.iter().map(|(k, v)| (k, v)))
        .current_dir(sace_host::plain_path(&dir))
        .status()
        .map_err(|e| format!("cannot start `{}`: {e}", selection.spec.command))?;
    Ok(status.code().unwrap_or(1))
}

/// `spec` as one copy-pasteable shell line.
pub(super) fn shell_words(spec: &TestRunSpec) -> String {
    std::iter::once(&spec.command)
        .chain(&spec.args)
        .map(|word| {
            if !word.is_empty()
                && word
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_./=:+@,".contains(c))
            {
                word.clone()
            } else {
                format!("'{}'", word.replace('\'', r"'\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The command's output.
pub(super) struct Report<'a> {
    pub(super) base: &'a str,
    pub(super) merge_base: &'a str,
    pub(super) changed: &'a BTreeSet<String>,
    pub(super) graph: Option<&'a std::result::Result<Graph, String>>,
    pub(super) plan: Option<&'a ImpactTestPlan>,
    pub(super) selections: &'a [Selection],
    pub(super) elapsed: Duration,
    /// Cumulative elapsed time at the end of each phase.
    pub(super) phases: &'a [(&'static str, Duration)],
}

impl Report<'_> {
    /// `path::name` of every changed symbol.
    fn changed_symbols(&self) -> Result<Vec<String>> {
        let Some(Ok(graph)) = self.graph else {
            return Ok(Vec::new());
        };
        let symbols = graph
            .store
            .get_symbols_in_snapshot(&graph.snapshot_id, &graph.seeds)?;
        let containers: BTreeSet<ContainerId> =
            symbols.values().map(|s| s.container_id.clone()).collect();
        let paths = graph
            .store
            .get_containers_in_snapshot(&graph.snapshot_id, &containers)?;
        let mut out: Vec<String> = symbols
            .values()
            .map(|s| {
                let path = paths
                    .get(&s.container_id)
                    .map_or(s.container_id.as_str(), |c| c.path_meta.as_str());
                let gone = if s.alive { "" } else { " (deleted)" };
                format!("{path}::{}{gone}", s.display_name)
            })
            .collect();
        out.sort();
        Ok(out)
    }

    fn fallback(&self) -> (bool, Option<String>) {
        let full = self.selections.iter().find(|s| s.fallback_to_full);
        (
            full.is_some(),
            full.map(|s| format!("{}: {}", s.name, s.reason)),
        )
    }

    pub(super) fn json(&self) -> Result<Value> {
        let (fallback, reason) = self.fallback();
        let command = match self.selections {
            [only] => json!(shell_words(&only.spec)),
            _ => Value::Null,
        };
        let suites: Vec<Value> = self
            .selections
            .iter()
            .map(|s| {
                json!({
                    "name": s.name,
                    "command": shell_words(&s.spec),
                    "argv": std::iter::once(&s.spec.command).chain(&s.spec.args).collect::<Vec<_>>(),
                    "cwd": s.spec.cwd,
                    "tests": s.tests,
                    "fallback_to_full": s.fallback_to_full,
                    "reason": s.reason,
                })
            })
            .collect();
        let (cache, graph_error) = match self.graph {
            Some(Ok(graph)) => (Some(graph.cache), None),
            Some(Err(error)) => (None, Some(error.clone())),
            None => (None, None),
        };
        Ok(json!({
            "base": self.base,
            "merge_base": self.merge_base,
            "changed_files": self.changed,
            "changed_symbols": self.changed_symbols()?,
            "impacted_tests": self.plan.map(|p| &p.tests),
            "visited_symbols": self.plan.map(|p| p.visited_symbols),
            "fallback_to_full": fallback,
            "fallback_reason": reason,
            "command": command,
            "suites": suites,
            "cache": cache,
            "graph_error": graph_error,
            "elapsed_ms": millis(self.elapsed),
            "phase_end_ms": self
                .phases
                .iter()
                .map(|(name, at)| (*name, millis(*at)))
                .collect::<BTreeMap<_, _>>(),
        }))
    }

    pub(super) fn text(&self) -> Result<String> {
        use std::fmt::Write as _;
        let mut out = String::new();
        let short = self.merge_base.get(..10).unwrap_or(self.merge_base);
        let cache = match self.graph {
            Some(Ok(graph)) => format!(", graph {}", graph.cache),
            Some(Err(_)) => ", graph unavailable".to_owned(),
            None => String::new(),
        };
        let symbols = self.changed_symbols()?;
        let _ = writeln!(
            out,
            "sace impacted-tests: {} changed file(s), {} changed symbol(s) vs {} ({short}){cache} \
             in {:.2}s",
            self.changed.len(),
            symbols.len(),
            self.base,
            self.elapsed.as_secs_f64()
        );
        for path in self.changed {
            let _ = writeln!(out, "  changed  {path}");
        }
        for symbol in &symbols {
            let _ = writeln!(out, "  symbol   {symbol}");
        }
        if let Some(plan) = self.plan {
            let _ = writeln!(
                out,
                "  impact   {} test symbol(s), {} symbol(s) visited",
                plan.tests.len(),
                plan.visited_symbols
            );
        }
        if self.selections.is_empty() {
            let _ = writeln!(out, "no suite is impacted: nothing to run");
        }
        for s in self.selections {
            let what = match (&s.tests, s.fallback_to_full) {
                (Some(tests), _) => format!("{} impacted test(s)", tests.len()),
                (None, true) => "FULL suite".to_owned(),
                (None, false) => "impacted crates".to_owned(),
            };
            let _ = writeln!(out, "[{}] {what}: {}", s.name, s.reason);
            let cwd = s
                .spec
                .cwd
                .as_deref()
                .map_or_else(String::new, |cwd| format!("(cd {cwd} && "));
            let close = if cwd.is_empty() { "" } else { ")" };
            let _ = writeln!(out, "  {cwd}{}{close}", shell_words(&s.spec));
        }
        Ok(out)
    }
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}
