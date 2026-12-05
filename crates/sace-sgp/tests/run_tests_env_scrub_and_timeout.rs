//! Security & DX regressions for `run_tests` (issue #97).
//!
//! - The server's secrets (`SACE_TOKEN`, every other `SACE_*`, `GITHUB_TOKEN`,
//!   `ANTHROPIC_API_KEY`) never reach the child command, through the MCP `run_tests` tool and
//!   through the public [`sace_sgp::test_runner::run_tests`] API.
//! - Non-secret environment (inherited and explicit `TestRunSpec::env`) still passes through.
//! - The default-timeout knob honours `SACE_RUN_TESTS_DEFAULT_TIMEOUT_MS` and is clamped to the
//!   `SACE_RUN_TESTS_MAX_TIMEOUT_MS` ceiling: in `TestRunConfig` / `TestRunSpec`, and end to end
//!   (a `run_tests` call that omits `timeout_ms` is killed at the configured default).
//!
//! Secrets and timeout knobs must live in the *server* process env, so the end-to-end tests
//! re-exec this test binary (`scrub_probe_child` / `timeout_probe_child`: `#[ignore]`d probe
//! helpers that do nothing unless re-exec'd) instead of mutating the live process env.
//! `--role agent` (also #97) is a `sace-server` CLI concern, covered by its `auth` unit tests.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test-crate helpers (not only #[test] fns) abort on setup failure by design; \
              clippy.toml's allow-*-in-tests only covers #[test]/#[cfg(test)] items"
)]

use sace_engine::{CompatClass, LanguageAdapter, MemoryStore, ObjectStore, SoundnessMode};
use sace_model::{
    ContainerId, Contract, Diagnostic, ProjectedContainer, Snapshot, SymbolId, SymbolVersion,
};
use sace_sgp::test_runner::{
    self, DEFAULT_TIMEOUT_MS, HARD_MAX_TIMEOUT_MS, MAX_TIMEOUT_MS, MIN_TIMEOUT_MS, ProjectionMode,
    RunTarget, TestRunConfig, TestRunSpec,
};
use sace_sgp::{SgpServer, ToolRequest};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

/// Set (to `1`) only in the re-exec'd probe child.
const PROBE_ENV: &str = "SACE97_SCRUB_PROBE_CHILD";

/// Secrets the server process holds; neither the key nor the sentinel value may reach the child.
const SECRETS: &[(&str, &str)] = &[
    ("SACE_TOKEN", "sentinel-sace-token-97"),
    ("SACE_ADMIN_TOKEN", "sentinel-sace-admin-token-97"),
    ("SACE_SOME_FUTURE_KNOB", "sentinel-sace-wildcard-97"),
    ("GITHUB_TOKEN", "sentinel-github-token-97"),
    ("ANTHROPIC_API_KEY", "sentinel-anthropic-key-97"),
];

/// Non-secret variable inherited from the server process: must pass through unchanged.
const PUBLIC_INHERITED: (&str, &str) = ("RUN_TESTS_PUBLIC_INHERITED", "public-inherited-97");

/// Non-secret variable set explicitly on the [`TestRunSpec`]: must pass through unchanged.
const PUBLIC_EXPLICIT: (&str, &str) = ("RUN_TESTS_PUBLIC_EXPLICIT", "public-explicit-97");

/// Operator knob: timeout applied when a `run_tests` caller omits `timeout_ms`.
const DEFAULT_KEY: &str = "SACE_RUN_TESTS_DEFAULT_TIMEOUT_MS";

/// Operator knob: ceiling for any `run_tests` timeout (requested or defaulted).
const MAX_KEY: &str = "SACE_RUN_TESTS_MAX_TIMEOUT_MS";

/// Set only in the re-exec'd timeout probe: the `timeout_ms` its env knobs must yield.
const EXPECT_TIMEOUT_ENV: &str = "SACE97_EXPECT_DEFAULT_TIMEOUT_MS";

/// Accept-everything adapter: the snapshot is empty, only the child environment is under test.
#[derive(Debug)]
struct OpenAdapter;

impl LanguageAdapter for OpenAdapter {
    fn language(&self) -> &'static str {
        "mock"
    }
    fn soundness_mode(&self) -> SoundnessMode {
        SoundnessMode::StaticSound
    }
    fn compute_derived_writes(
        &self,
        _snapshot: &Snapshot,
        _writes: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        BTreeMap::new()
    }
    fn classify_compat(&self, old: &Contract, new: &Contract) -> CompatClass {
        if old.contract_hash == new.contract_hash {
            CompatClass::Identical
        } else {
            CompatClass::Compatible
        }
    }
    fn impacted(&self, _snapshot: &Snapshot, _target: &SymbolId) -> BTreeSet<SymbolId> {
        BTreeSet::new()
    }
    fn validate_scoped(
        &self,
        _snapshot: &Snapshot,
        _to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        Ok(())
    }
    fn project_container(
        &self,
        _snapshot: &Snapshot,
        _container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        Err("projection not needed: the snapshot is empty".into())
    }
}

/// `main` holds an empty snapshot: the scratch workspace is empty and `env` runs in it.
fn empty_store() -> MemoryStore {
    let (store, _root) = MemoryStore::init_with_root(
        Snapshot::from_maps(BTreeMap::new(), BTreeMap::new()),
        "main",
    );
    store
}

/// `KEY=VALUE` lines of `env` output (continuation lines of multi-line values are skipped).
fn env_map(stdout: &str) -> BTreeMap<String, String> {
    stdout
        .lines()
        .filter_map(|line| line.split_once('='))
        .filter(|(k, _)| !k.is_empty() && !k.contains(char::is_whitespace))
        .map(|(key, value)| {
            let key = if cfg!(windows) {
                key.to_ascii_uppercase()
            } else {
                key.to_string()
            };
            (key, value.to_string())
        })
        .collect()
}

/// No secret key, no secret sentinel value and no `SACE_*` key at all (beyond `allowed_sace`,
/// the ones the caller set explicitly on the spec) appears in the child's `env` output.
fn assert_scrubbed(label: &str, stdout: &str, allowed_sace: &[&str]) {
    let env = env_map(stdout);
    assert!(
        env.contains_key("PATH"),
        "{label}: `env` output parsed (PATH present): {stdout}"
    );
    for (key, value) in SECRETS {
        assert!(
            !env.contains_key(*key),
            "{label}: secret `{key}` leaked into the run_tests child: {stdout}"
        );
        assert!(
            !stdout.contains(value),
            "{label}: value of secret `{key}` leaked into the run_tests child: {stdout}"
        );
    }
    let leaked: Vec<&String> = env
        .keys()
        .filter(|k| k.starts_with("SACE_") && !allowed_sace.contains(&k.as_str()))
        .collect();
    assert!(
        leaked.is_empty(),
        "{label}: SACE_* leaked into the run_tests child: {leaked:?}"
    );
}

/// Non-secret environment still reaches the child: the inherited public marker, `PATH`, and the
/// runner's own explicit vars (`PYTHONDONTWRITEBYTECODE`, `CARGO_TARGET_DIR`); with `explicit`
/// also the spec's [`PUBLIC_EXPLICIT`].
fn assert_public_passes(label: &str, stdout: &str, explicit: bool) {
    let env = env_map(stdout);
    assert_eq!(
        env.get(PUBLIC_INHERITED.0).map(String::as_str),
        Some(PUBLIC_INHERITED.1),
        "{label}: inherited non-secret var must pass through: {stdout}"
    );
    assert!(
        env.get("PATH").is_some_and(|p| !p.is_empty()),
        "{label}: PATH must pass through: {stdout}"
    );
    assert_eq!(
        env.get("PYTHONDONTWRITEBYTECODE").map(String::as_str),
        Some("1"),
        "{label}: runner-set var must pass through: {stdout}"
    );
    assert!(
        env.get("CARGO_TARGET_DIR").is_some_and(|d| !d.is_empty()),
        "{label}: runner-set CARGO_TARGET_DIR must pass through: {stdout}"
    );
    if explicit {
        assert_eq!(
            env.get(PUBLIC_EXPLICIT.0).map(String::as_str),
            Some(PUBLIC_EXPLICIT.1),
            "{label}: explicit spec env must pass through: {stdout}"
        );
    }
}

/// Runs only as the re-exec'd child of [`run_tests_child_never_sees_server_secrets`], whose
/// environment holds [`SECRETS`] and [`PUBLIC_INHERITED`]: launches an environment probe through the MCP
/// `run_tests` tool and through the public `test_runner::run_tests` API and checks its output.
#[test]
#[ignore = "re-exec'd probe child of run_tests_child_never_sees_server_secrets"]
fn scrub_probe_child() {
    if std::env::var_os(PROBE_ENV).is_none() {
        return;
    }
    for (key, value) in SECRETS {
        assert_eq!(
            std::env::var(key).ok().as_deref(),
            Some(*value),
            "the probe (server) process itself holds `{key}`"
        );
    }

    let exe = std::env::current_exe().expect("current test binary");
    let args = ["--exact", "print_environment_probe", "--nocapture"];

    // 1. Through the MCP tool, exactly as an agent calls it.
    let mut store = empty_store();
    let mut server = SgpServer::new(2, 10);
    let req = ToolRequest {
        session_id: "s".into(),
        tool: "run_tests".into(),
        params: json!({ "command": exe, "args": args, "ref": "main", "timeout_ms": 30_000 }),
    };
    let resp = server.handle(&mut store, &OpenAdapter, &req);
    assert!(resp.ok, "run_tests tool failed: {}", resp.result);
    assert_eq!(resp.result["passed"], json!(true), "{}", resp.result);
    let stdout = resp.result["stdout"].as_str().expect("stdout").to_string();
    assert_scrubbed("mcp run_tests", &stdout, &[]);
    assert_public_passes("mcp run_tests", &stdout, false);

    // 2. Through the public API with an explicit non-secret var on the spec.
    let head = store.get_ref("main").unwrap();
    let commit = store.get_commit(&head).unwrap();
    let mut spec = TestRunSpec::new(
        exe.to_str().unwrap(),
        args.map(String::from).to_vec(),
        Some(30_000),
        None,
    );
    spec.env
        .push((PUBLIC_EXPLICIT.0.to_string(), PUBLIC_EXPLICIT.1.to_string()));
    let report = test_runner::run_tests(
        &mut store,
        &OpenAdapter,
        None,
        RunTarget::Committed {
            commit,
            mode: ProjectionMode::Auto,
        },
        &spec,
    )
    .expect("test_runner::run_tests");
    assert!(report.passed, "{report:?}");
    assert_scrubbed("test_runner::run_tests", &report.stdout, &[]);
    assert_public_passes("test_runner::run_tests", &report.stdout, true);

    // 3. A nested shell sees the same scrubbed environment.
    #[cfg(windows)]
    let (shell, args) = ("cmd.exe", vec!["/D".into(), "/C".into(), "set".into()]);
    #[cfg(not(windows))]
    let (shell, args) = ("sh", vec!["-c".into(), "env".into()]);
    let nested = TestRunSpec::new(shell, args, Some(30_000), None);
    let head = store.get_ref("main").unwrap();
    let commit = store.get_commit(&head).unwrap();
    let report = test_runner::run_tests(
        &mut store,
        &OpenAdapter,
        None,
        RunTarget::Committed {
            commit,
            mode: ProjectionMode::Auto,
        },
        &nested,
    )
    .expect("test_runner::run_tests (nested shell)");
    assert!(report.passed, "{report:?}");
    assert_scrubbed("nested shell", &report.stdout, &[]);
    assert_public_passes("nested shell", &report.stdout, false);

    println!("SACE97_SCRUB_PROBE_OK");
}

/// Issue #97: a server holding `SACE_TOKEN` & co. must never hand them to `run_tests` children.
#[test]
fn run_tests_child_never_sees_server_secrets() {
    let exe = std::env::current_exe().expect("current test binary");
    let out = sace_host::command(exe)
        .args([
            "scrub_probe_child",
            "--exact",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(PROBE_ENV, "1")
        .envs(SECRETS.iter().copied())
        .env(PUBLIC_INHERITED.0, PUBLIC_INHERITED.1)
        .output()
        .expect("re-exec the probe child");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "probe child failed ({}):\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}",
        out.status
    );
    assert!(
        stdout.contains("SACE97_SCRUB_PROBE_OK"),
        "probe child did not run its checks:\n{stdout}\n{stderr}"
    );
}

/// [`TestRunConfig`] read from exactly `pairs` (never the live process env).
fn config_of(pairs: &[(&str, &str)]) -> TestRunConfig {
    let map: BTreeMap<String, String> = pairs
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect();
    TestRunConfig::from_lookup(|key| map.get(key).cloned())
}

/// `timeout_ms` of a spec built under `pairs` (`requested: None`: the caller omitted it).
fn spec_timeout(pairs: &[(&str, &str)], requested: Option<u64>) -> u64 {
    TestRunSpec::configured(config_of(pairs), "true", Vec::new(), requested, None).timeout_ms
}

/// Issue #97: `SACE_RUN_TESTS_DEFAULT_TIMEOUT_MS` is honoured when `timeout_ms` is omitted and
/// can never push a run past the `SACE_RUN_TESTS_MAX_TIMEOUT_MS` ceiling.
#[test]
fn default_timeout_knob_is_honoured_and_clamped_to_the_ceiling() {
    // Unset: the built-in default under the built-in ceiling.
    let builtin = config_of(&[]);
    assert_eq!(builtin.default_timeout_ms, DEFAULT_TIMEOUT_MS);
    assert_eq!(builtin.max_timeout_ms, MAX_TIMEOUT_MS);
    assert_eq!(spec_timeout(&[], None), DEFAULT_TIMEOUT_MS);

    // Honoured when the caller omits `timeout_ms` (`_` separators allowed); an explicit
    // `timeout_ms` still wins.
    let raised = [(DEFAULT_KEY, "120_000")];
    assert_eq!(config_of(&raised).default_timeout_ms, 120_000);
    assert_eq!(spec_timeout(&raised, None), 120_000);
    assert_eq!(spec_timeout(&raised, Some(5_000)), 5_000);

    // Above the configured ceiling: clamped to it (neither the input nor the built-in default).
    let over = [(MAX_KEY, "600000"), (DEFAULT_KEY, "900000")];
    assert_eq!(config_of(&over).max_timeout_ms, 600_000);
    assert_eq!(config_of(&over).default_timeout_ms, 600_000);
    assert_eq!(spec_timeout(&over, None), 600_000);
    // Under a ceiling raised far enough, the same default is honoured as-is.
    let roomy = [(MAX_KEY, "1200000"), (DEFAULT_KEY, "900000")];
    assert_eq!(config_of(&roomy).default_timeout_ms, 900_000);
    assert_eq!(spec_timeout(&roomy, None), 900_000);
    // Without a MAX knob the built-in ceiling applies.
    assert_eq!(
        spec_timeout(&[(DEFAULT_KEY, "900000")], None),
        MAX_TIMEOUT_MS
    );

    // Absurd values stop at the hard ceiling, tiny ones at the floor.
    let absurd = [(MAX_KEY, "999999999999"), (DEFAULT_KEY, "999999999999")];
    assert_eq!(config_of(&absurd).max_timeout_ms, HARD_MAX_TIMEOUT_MS);
    assert_eq!(config_of(&absurd).default_timeout_ms, HARD_MAX_TIMEOUT_MS);
    assert_eq!(spec_timeout(&absurd, None), HARD_MAX_TIMEOUT_MS);
    let tiny = [(DEFAULT_KEY, "10")];
    assert_eq!(config_of(&tiny).default_timeout_ms, MIN_TIMEOUT_MS);
    assert_eq!(spec_timeout(&tiny, None), MIN_TIMEOUT_MS);

    // Unset-equivalent values keep the built-in default.
    for junk in ["", "   ", "0", "abc", "-5", "1.5"] {
        assert_eq!(
            config_of(&[(DEFAULT_KEY, junk)]).default_timeout_ms,
            DEFAULT_TIMEOUT_MS,
            "{junk:?}"
        );
    }

    // A lowered ceiling also caps the built-in default.
    let lowered = [(MAX_KEY, "10_000")];
    assert_eq!(spec_timeout(&lowered, None), 10_000);

    // Invariant: no knob combination and no request yields a timeout outside
    // `MIN_TIMEOUT_MS..=max_timeout_ms`.
    let cases: [&[(&str, &str)]; 7] = [&[], &raised, &over, &roomy, &absurd, &tiny, &lowered];
    for pairs in cases {
        let ceiling = config_of(pairs).max_timeout_ms;
        assert!(ceiling <= HARD_MAX_TIMEOUT_MS, "{pairs:?}");
        for requested in [None, Some(0), Some(1), Some(5_000), Some(u64::MAX)] {
            let timeout = spec_timeout(pairs, requested);
            assert!(
                (MIN_TIMEOUT_MS..=ceiling).contains(&timeout),
                "{pairs:?} requested {requested:?} -> {timeout} ms"
            );
        }
    }
}

/// Runs only as the re-exec'd child of [`run_timeout_probe`], whose environment holds the
/// timeout knobs under test: a 30-second probe with `timeout_ms` omitted must be killed at
/// [`EXPECT_TIMEOUT_ENV`] ms, through the MCP `run_tests` tool and the public API.
#[test]
#[ignore = "re-exec'd probe child of the run_tests_*_default_timeout_* tests"]
fn timeout_probe_child() {
    let Ok(expected) = std::env::var(EXPECT_TIMEOUT_ENV) else {
        return;
    };
    let expected: u64 = expected.parse().expect("expected timeout_ms");

    // The spec every agent call gets (`TestRunSpec::new` reads the process env).
    let exe = std::env::current_exe().expect("current test binary");
    let args = ["--exact", "slow_command_probe"];
    let spec = TestRunSpec::new(
        exe.to_str().unwrap(),
        args.map(String::from).to_vec(),
        None,
        None,
    );
    assert_eq!(
        spec.timeout_ms, expected,
        "env knobs -> default timeout_ms ({:?})",
        spec.config
    );

    // 1. Through the MCP tool, exactly as an agent calls it: no `timeout_ms`.
    let mut store = empty_store();
    let mut server = SgpServer::new(2, 10);
    let req = ToolRequest {
        session_id: "s".into(),
        tool: "run_tests".into(),
        params: json!({ "command": exe, "args": args, "ref": "main" }),
    };
    let resp = server.handle(&mut store, &OpenAdapter, &req);
    assert!(resp.ok, "run_tests tool failed: {}", resp.result);
    assert_eq!(resp.result["timed_out"], json!(true), "{}", resp.result);
    assert_eq!(resp.result["passed"], json!(false), "{}", resp.result);
    let duration_ms = resp.result["duration_ms"].as_u64().expect("duration_ms");
    assert!(
        duration_ms < 20_000,
        "mcp run_tests took {duration_ms} ms: the env default timeout was not applied"
    );

    // 2. Through the public API with the env-derived spec.
    let head = store.get_ref("main").unwrap();
    let commit = store.get_commit(&head).unwrap();
    let report = test_runner::run_tests(
        &mut store,
        &OpenAdapter,
        None,
        RunTarget::Committed {
            commit,
            mode: ProjectionMode::Auto,
        },
        &spec,
    )
    .expect("test_runner::run_tests");
    assert!(report.timed_out, "{report:?}");
    assert!(!report.passed, "{report:?}");
    assert!(
        report.duration_ms < 20_000,
        "test_runner::run_tests took {} ms",
        report.duration_ms
    );

    println!("SACE97_TIMEOUT_PROBE_OK");
}

/// Re-exec [`timeout_probe_child`] with only `knobs` set among the timeout knobs and require it
/// to observe `expected_ms` as the default timeout (and a killed `sleep 30`).
fn run_timeout_probe(knobs: &[(&str, &str)], expected_ms: u64) {
    let exe = std::env::current_exe().expect("current test binary");
    let out = sace_host::command(exe)
        .args([
            "timeout_probe_child",
            "--exact",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env_remove(DEFAULT_KEY)
        .env_remove(MAX_KEY)
        .envs(knobs.iter().copied())
        .env(EXPECT_TIMEOUT_ENV, expected_ms.to_string())
        .output()
        .expect("re-exec the timeout probe child");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "timeout probe child failed ({}):\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}",
        out.status
    );
    assert!(
        stdout.contains("SACE97_TIMEOUT_PROBE_OK"),
        "timeout probe child did not run its checks:\n{stdout}\n{stderr}"
    );
}

/// Issue #97: with `SACE_RUN_TESTS_DEFAULT_TIMEOUT_MS` set on the server, a `run_tests` call
/// that omits `timeout_ms` is killed at that default (1 s here, not the built-in 60 s).
#[test]
fn run_tests_honours_env_default_timeout_when_timeout_ms_is_omitted() {
    run_timeout_probe(&[(DEFAULT_KEY, "1000")], 1_000);
}

/// Issue #97: a default above the operator ceiling is clamped to it end to end (killed at the
/// 2 s ceiling, not after 15 min).
#[test]
fn run_tests_clamps_env_default_timeout_to_the_max_ceiling() {
    run_timeout_probe(&[(MAX_KEY, "2000"), (DEFAULT_KEY, "900000")], 2_000);
}

#[test]
fn print_environment_probe() {
    if std::env::args().any(|arg| arg == "--exact") {
        println!();
        for (key, value) in std::env::vars_os() {
            println!("{}={}", key.to_string_lossy(), value.to_string_lossy());
        }
    }
}

#[test]
fn slow_command_probe() {
    if std::env::args().any(|arg| arg == "--exact") {
        std::thread::sleep(std::time::Duration::from_secs(30));
    }
}
