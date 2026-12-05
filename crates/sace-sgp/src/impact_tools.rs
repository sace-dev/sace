//! `find_impacted_tests` and `run_tests(impacted_only: true)`: impact-scoped test selection
//! ([`sace_engine::impact`]) over an OPEN transaction (its staged writes are the seeds) or a
//! committed ref (explicit `symbol_ids`).

use crate::repo_config::ResolvedSuite;
use crate::runner_impact::{find_impacted_tests_in_tx, find_with_suites};
use crate::runner_port;
use crate::test_runner::{ImpactRun, TestRunSpec};
use crate::{SgpServer, repo_config, string_list, to_json};
use sace_engine::{LanguageAdapter, ObjectStore};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

impl SgpServer {
    /// `tools/list` entry of `find_impacted_tests`.
    pub(crate) fn impact_tool_schema() -> Value {
        json!({
            "name": "find_impacted_tests",
            "description": "Impact-scoped test selection: cycle-safe reverse-edge BFS from seeds (YOUR open tx's staged writes + import-changed containers, and/or symbol_ids) to reachable tests (Rust #[test], TS/JS test() / it() in *.test.* / *.spec.*, Python test_*, PHP *Test.php). Returns tests, visited_symbols, suggested_filters per runner, and fallback_to_full + fallback_reason when selection is not provably sound (manifest / build / test-config edit, macro seed, unresolved edge, no tests, BFS cap): then run the FULL suite",
            "inputSchema": { "type": "object", "properties": {
                "tx_id": { "type": "integer", "description": "Seeds = this open tx's staged writes; exclusive with ref" },
                "ref": { "type": "string", "description": "Ref, commit id or Git SHA (default main); needs symbol_ids" },
                "symbol_ids": { "type": "array", "items": { "type": "string" }, "description": "Extra (or, without tx_id, the only) seed symbols" }
            } }
        })
    }

    /// `find_impacted_tests`: the exact [`crate::runner_impact::ImpactTestPlan`] JSON.
    pub(crate) fn find_impacted_tests_tool(
        &self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        params: &Value,
        ref_name: &str,
    ) -> Result<Value, String> {
        let symbols: BTreeSet<String> = string_list(params, "symbol_ids")?
            .unwrap_or_default()
            .into_iter()
            .collect();
        let local = self.local_config();
        let local_suites = local.as_ref().ok().and_then(Option::as_ref);
        let (plan, config, suites) =
            if let Some(tx_id) = params.get("tx_id").and_then(Value::as_u64) {
                if params.get("ref").is_some_and(|r| !r.is_null()) {
                    return Err(
                        "`find_impacted_tests`: `tx_id` and `ref` are mutually exclusive".into(),
                    );
                }
                let tx = self
                    .commit_engine
                    .active_tx(tx_id)
                    .ok_or_else(|| format!("tx not found: {tx_id}"))?;
                let config = repo_config::snapshot::load_in_tx(store, tx);
                let suites = report_suites(
                    config.as_ref().ok().and_then(Option::as_ref),
                    local_suites,
                    self.repo_root(),
                );
                let scopes: Vec<_> = suites
                    .values()
                    .map(|suite| runner_port::suite_scope(suite, self.repo_root()))
                    .collect();
                let plan = find_impacted_tests_in_tx(store, adapter, tx, &symbols, &scopes);
                (plan, config, suites)
            } else {
                if symbols.is_empty() {
                    return Err(
                        "`find_impacted_tests` needs `tx_id` or a non-empty `symbol_ids`".into(),
                    );
                }
                let snapshot_id = Self::head_snapshot_id(store, ref_name)?;
                let config = repo_config::snapshot::load(store, &snapshot_id);
                let suites = report_suites(
                    config.as_ref().ok().and_then(Option::as_ref),
                    local_suites,
                    self.repo_root(),
                );
                let scopes: Vec<_> = suites
                    .values()
                    .map(|suite| runner_port::suite_scope(suite, self.repo_root()))
                    .collect();
                let plan = find_with_suites(
                    store,
                    adapter,
                    &snapshot_id,
                    &symbols,
                    &BTreeSet::new(),
                    &scopes,
                );
                (plan, config, suites)
            };
        let plan = plan.map_err(|e| e.to_string())?;
        let mut out = to_json(&plan)?;
        if let Value::Object(fields) = &mut out {
            if !suites.is_empty() {
                let (grouped, unmatched) = suites_json(&suites, &plan, self.repo_root());
                if let Some(Value::Array(tests)) = fields.get_mut("tests") {
                    for (row, test) in tests.iter_mut().zip(&plan.tests) {
                        let owners: Vec<_> = suites
                            .iter()
                            .filter(|(_, suite)| suite_owns(suite, test, self.repo_root()))
                            .map(|(name, _)| name)
                            .collect();
                        row["suites"] = json!(owners);
                    }
                }
                fields.insert("suites".into(), grouped);
                fields.insert("unmatched_tests".into(), unmatched);
            }
            if let Err(e) = config {
                fields.insert("config_error".into(), json!(e.to_string()));
            }
            if let Err(e) = local {
                fields.insert("local_config_error".into(), json!(e));
            }
        }
        Ok(out)
    }

    /// `run_tests` with `impacted_only`: narrow `spec` to the open tx's impacted tests (see
    /// [`crate::test_runner::apply_impact_plan_in`], which reads runner manifests under `repo_root`); a
    /// no-op when `impacted_only` is false.
    pub(crate) fn impacted_run_spec(
        &self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx_id: Option<u64>,
        impacted_only: bool,
        spec: TestRunSpec,
        suite: Option<&ResolvedSuite>,
    ) -> Result<(TestRunSpec, ImpactRun), String> {
        if !impacted_only {
            return Ok((spec, ImpactRun::default()));
        }
        let tx_id = tx_id.ok_or(
            "`impacted_only` requires `tx_id` (impact is computed from the tx's staged writes)",
        )?;
        let tx = self
            .commit_engine
            .active_tx(tx_id)
            .ok_or_else(|| format!("tx not found: {tx_id}"))?;
        let scopes: Vec<_> = suite
            .into_iter()
            .map(|suite| runner_port::suite_scope(suite, self.repo_root()))
            .collect();
        let plan = find_impacted_tests_in_tx(store, adapter, tx, &BTreeSet::new(), &scopes)
            .map_err(|e| e.to_string())?;
        Ok(runner_port::apply_in_suite(
            spec,
            &plan,
            self.repo_root(),
            suite,
        ))
    }
}

/// `{ suite: { "command": [...], "tests": [paths] } }`: the impacted test files of `plan` grouped
/// by the `sace.toml` suites whose `match` globs select them (#142), and the impacted test files
/// no suite matches.
fn suites_json(
    suites: &BTreeMap<String, ResolvedSuite>,
    plan: &crate::runner_impact::ImpactTestPlan,
    root: Option<&Path>,
) -> (Value, Value) {
    let mut by_suite: BTreeMap<String, BTreeSet<&str>> = suites
        .keys()
        .map(|k| (k.clone(), BTreeSet::new()))
        .collect();
    let mut unmatched: BTreeSet<&str> = BTreeSet::new();
    for test in &plan.tests {
        let names: Vec<_> = suites
            .iter()
            .filter(|(_, suite)| suite_owns(suite, test, root))
            .map(|(name, _)| name.clone())
            .collect();
        if names.is_empty() {
            unmatched.insert(test.path.as_str());
        }
        for name in names {
            by_suite.entry(name).or_default().insert(test.path.as_str());
        }
    }
    let mut out = serde_json::Map::new();
    for (name, tests) in by_suite {
        let command = suites.get(&name).map(|s| s.command.clone());
        out.insert(name, json!({ "command": command, "tests": tests }));
    }
    (Value::Object(out), json!(unmatched))
}

fn suite_owns(
    suite: &ResolvedSuite,
    test: &crate::runner_impact::ImpactedTest,
    root: Option<&Path>,
) -> bool {
    runner_port::suite_scope(suite, root).contains(&test.path)
        && (!suite.matches.is_empty() || runner_port::suite_runner_owns(suite, test, root))
}

/// The suites `find_impacted_tests` groups by: the `sace.toml` / `local.toml` `[tests.*]`, else
/// (#298) the suites discovered in the checkout at `root`.
fn report_suites(
    config: Option<&repo_config::RepoConfig>,
    local: Option<&repo_config::LocalConfig>,
    root: Option<&Path>,
) -> BTreeMap<String, ResolvedSuite> {
    let empty = repo_config::RepoConfig::default();
    let config = config.unwrap_or(&empty);
    let names: BTreeSet<_> = config
        .tests
        .keys()
        .chain(local.into_iter().flat_map(|local| local.tests.keys()))
        .collect();
    if names.is_empty() {
        return root
            .map(|root| runner_port::discover_test_suites(root, None))
            .unwrap_or_default()
            .into_iter()
            .map(|suite| (suite.name.clone(), suite))
            .collect();
    }
    names
        .into_iter()
        .filter_map(|name| {
            config
                .resolve_suite_for_report(name, local)
                .ok()
                .map(|suite| (name.clone(), suite))
        })
        .collect()
}
