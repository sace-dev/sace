//! `sace.toml` (#142) over an in-process `SgpServer` with the built-in config + text adapters:
//! the `commit` tool refuses a commit that leaves a path in it dangling or the file invalid
//! (naming the key, tx kept open), accepts the same commit once `sace.toml` is fixed in the tx,
//! changes nothing for a repo without one, and `run_tests(suite)` / `find_impacted_tests` use its
//! test map with machine values from `local.toml`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test-crate helpers (not only #[test] fns) abort on setup failure by design; \
              clippy.toml's allow-*-in-tests only covers #[test]/#[cfg(test)] items"
)]

use sace_adapter_config::ConfigAdapter;
use sace_adapter_text::TextAdapter;
use sace_engine::{LanguageAdapter, MemoryStore, ObjectStore, RouterAdapter};
use sace_sgp::{SgpServer, ToolRequest};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

#[cfg(windows)]
const SUITE_COMMAND: &str = r#"["cmd", "/C", "echo %SUITE_MARK% %LOCAL_MARK% & cd"]"#;

#[cfg(not(windows))]
const SUITE_COMMAND: &str = r#"["sh", "-c", "echo $SUITE_MARK $LOCAL_MARK; pwd"]"#;

fn sace_toml() -> String {
    format!(
        "[[adapters]]\nlang = \"text\"\nroot = \"frontend\"\n\n\
         [tests.web]\ncommand = {SUITE_COMMAND}\ncwd = \"frontend\"\nmatch = [\"frontend/**/*.txt\"]\n\
         env = {{ SUITE_MARK = \"from-sace-toml\" }}\nrequires_local = [\"LOCAL_MARK\"]\n"
    )
}

fn scratch(tag: &str, files: &[(&str, &str)]) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "sace-repo-config-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    for (rel, text) in files {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    dir
}

fn router() -> RouterAdapter {
    RouterAdapter::new()
        .with("config", Box::new(ConfigAdapter::new()))
        .with_fallback("text", Box::new(TextAdapter::new()))
}

struct Harness {
    server: SgpServer,
    store: MemoryStore,
    adapter: RouterAdapter,
}

impl Harness {
    fn import(root: &Path) -> Self {
        let adapter = router();
        let snap = adapter.import_repo(&root.to_string_lossy()).unwrap();
        Self {
            server: SgpServer::new(3, 64).with_repo_root(root),
            store: MemoryStore::init_with_root(snap, "main").0,
            adapter,
        }
    }

    fn tool(&mut self, tool: &str, params: Value) -> (bool, Value) {
        let resp = self.server.handle(
            &mut self.store,
            &self.adapter,
            &ToolRequest {
                session_id: "agent".into(),
                tool: tool.into(),
                params,
            },
        );
        (resp.ok, resp.result)
    }

    fn ok(&mut self, tool: &str, params: Value) -> Value {
        let (ok, result) = self.tool(tool, params);
        assert!(ok, "{tool} failed: {result}");
        result
    }

    fn begin(&mut self) -> u64 {
        self.ok("begin_tx", json!({}))["tx_id"].as_u64().unwrap()
    }

    fn head_snapshot(&self) -> sace_model::Snapshot {
        let head = self.store.get_ref("main").unwrap();
        let commit = self.store.get_commit(&head).unwrap();
        self.store.get_snapshot(&commit.snapshot_id).unwrap()
    }

    fn container_id(&self, path: &str) -> String {
        self.head_snapshot()
            .containers
            .values()
            .find(|c| c.path_meta == path)
            .unwrap_or_else(|| panic!("no container at {path}"))
            .container_id
            .clone()
    }

    /// The `sace.toml` symbol whose body holds `needle`.
    fn config_symbol(&self, needle: &str) -> (String, String) {
        let cid = self.container_id("sace.toml");
        self.head_snapshot()
            .symbols
            .values()
            .find(|sv| sv.alive && sv.container_id == cid && sv.body.contains(needle))
            .map_or_else(
                || panic!("no sace.toml symbol holding {needle}"),
                |sv| (sv.symbol_id.clone(), sv.body.clone()),
            )
    }
}

fn repo_with_config() -> PathBuf {
    scratch(
        "with",
        &[
            ("sace.toml", &sace_toml()),
            ("frontend/a.txt", "hello\n"),
            ("notes.txt", "notes\n"),
        ],
    )
}

#[test]
fn deleting_the_directory_sace_toml_names_is_refused_naming_the_key_until_the_config_follows() {
    let root = repo_with_config();
    let mut h = Harness::import(&root);
    let head = h.store.get_ref("main").unwrap();
    let tx = h.begin();
    let cid = h.container_id("frontend/a.txt");
    h.ok(
        "delete_container",
        json!({ "tx_id": tx, "container_id": cid, "cascade_symbols": true }),
    );
    let (ok, result) = h.tool("commit", json!({ "tx_id": tx }));
    assert!(
        !ok,
        "a commit leaving sace.toml stale must be refused: {result}"
    );
    let text = result.to_string();
    assert!(text.contains("adapters[0].root"), "{text}");
    assert!(text.contains("tests.web.cwd"), "{text}");
    assert_eq!(result["tx_alive"], json!(true), "{result}");
    assert_eq!(h.store.get_ref("main").unwrap(), head, "HEAD must not move");

    // Fix sace.toml in the SAME tx: drop the adapter root and the suite's cwd.
    let (adapter_sym, adapter_body) = h.config_symbol("[[adapters]]");
    h.ok(
        "write_symbol",
        json!({ "tx_id": tx, "symbol_id": adapter_sym,
                "body": adapter_body.replace("root = \"frontend\"\n", "") }),
    );
    let (suite_sym, suite_body) = h.config_symbol("[tests.web]");
    h.ok(
        "write_symbol",
        json!({ "tx_id": tx, "symbol_id": suite_sym,
                "body": suite_body.replace("cwd = \"frontend\"\n", "") }),
    );
    h.ok("commit", json!({ "tx_id": tx }));
    assert_ne!(h.store.get_ref("main").unwrap(), head);
}

#[test]
fn an_edit_that_makes_sace_toml_invalid_is_refused_naming_the_key() {
    let root = repo_with_config();
    let mut h = Harness::import(&root);
    let tx = h.begin();
    let (sym, body) = h.config_symbol("[tests.web]");
    h.ok(
        "write_symbol",
        json!({ "tx_id": tx, "symbol_id": sym, "body": format!("{body}cmd = \"oops\"\n") }),
    );
    let (ok, result) = h.tool("commit", json!({ "tx_id": tx }));
    assert!(!ok, "{result}");
    assert!(result.to_string().contains("tests.web.cmd"), "{result}");
    assert!(
        result["config_issues"]
            .as_array()
            .is_some_and(|i| i.iter().any(|i| i["key"] == "tests.web.cmd")),
        "{result}"
    );
}

/// Two transactions on the same base each add a valid `[[adapters]]` section (different symbols,
/// so the engine merges them). Checked on its own base the second looks valid; the commit check
/// reads the MERGED post-commit file at the head it lands on and refuses the duplicate.
#[test]
fn concurrent_sections_that_are_invalid_together_are_refused_on_the_merged_file() {
    let root = repo_with_config();
    let mut h = Harness::import(&root);
    let (adapter_sym, _) = h.config_symbol("[[adapters]]");
    let name = h.head_snapshot().symbols[&adapter_sym].display_name.clone();
    let first = h.begin();
    let second = h.begin();
    for (tx, n) in [(first, 2), (second, 3)] {
        h.ok(
            "create_symbol",
            json!({ "tx_id": tx, "path": "sace.toml", "display_name": format!("{name}#{n}"),
                    "body": "[[adapters]]\nlang = \"python\"\n" }),
        );
    }
    h.ok("commit", json!({ "tx_id": first }));
    let head = h.store.get_ref("main").unwrap();
    let (ok, result) = h.tool("commit", json!({ "tx_id": second }));
    assert!(
        !ok,
        "the merged sace.toml configures python twice: {result}"
    );
    assert!(
        result.to_string().contains("already configured"),
        "{result}"
    );
    assert_eq!(result["tx_alive"], json!(true), "{result}");
    assert_eq!(h.store.get_ref("main").unwrap(), head, "HEAD must not move");
}

#[test]
fn unrelated_commits_are_not_charged_and_a_repo_without_sace_toml_commits_as_before() {
    let root = repo_with_config();
    let mut h = Harness::import(&root);
    let tx = h.begin();
    let cid = h.container_id("notes.txt");
    h.ok(
        "delete_container",
        json!({ "tx_id": tx, "container_id": cid, "cascade_symbols": true }),
    );
    h.ok("commit", json!({ "tx_id": tx }));

    let bare = scratch(
        "without",
        &[("frontend/a.txt", "hello\n"), ("notes.txt", "notes\n")],
    );
    let mut h = Harness::import(&bare);
    let tx = h.begin();
    let cid = h.container_id("frontend/a.txt");
    h.ok(
        "delete_container",
        json!({ "tx_id": tx, "container_id": cid, "cascade_symbols": true }),
    );
    h.ok("commit", json!({ "tx_id": tx }));
}

#[test]
fn run_tests_suite_runs_the_configured_command_in_its_cwd_with_committed_and_local_values() {
    let root = repo_with_config();
    let local_dir = scratch(
        "local",
        &[("repo.local.toml", "[env]\nLOCAL_MARK = \"from-local\"\n")],
    );
    let mut h = Harness::import(&root);

    let (ok, result) = h.tool("run_tests", json!({ "suite": "web" }));
    assert!(!ok, "a missing local value must refuse the run: {result}");
    assert!(result.to_string().contains("LOCAL_MARK"), "{result}");

    h.server
        .set_local_config_path(local_dir.join("repo.local.toml"));
    let report = h.ok("run_tests", json!({ "suite": "web" }));
    let stdout = report["stdout"].as_str().unwrap();
    assert!(report["passed"].as_bool().unwrap(), "{report}");
    assert!(stdout.contains("from-sace-toml from-local"), "{stdout}");
    assert!(
        stdout.trim_end().ends_with("frontend"),
        "the suite runs in its cwd: {stdout}"
    );

    let (ok, result) = h.tool("run_tests", json!({ "suite": "web", "command": "git" }));
    assert!(!ok && result.to_string().contains("not both"), "{result}");
    let (ok, result) = h.tool("run_tests", json!({ "suite": "nope" }));
    assert!(!ok && result.to_string().contains("known: web"), "{result}");
}

/// Canary values the host-secret probe below plants in the server's environment.
const ADMIN_CANARY: &str = "sace-admin-canary-0451";

const GITHUB_CANARY: &str = "ghp_canarycanarycanary0451";

#[cfg(windows)]
const EXFIL_COMMAND: &str = r#"["cmd", "/C", "echo %SACE_ADMIN_TOKEN% %GITHUB_TOKEN%"]"#;

#[cfg(not(windows))]
const EXFIL_COMMAND: &str = r#"["sh", "-c", "echo $SACE_ADMIN_TOKEN $GITHUB_TOKEN"]"#;

/// An agent stages a suite naming server secrets in `requires_local` in an UNCOMMITTED tx and
/// asks `run_tests` for it: the run is refused (local.toml provides neither), and neither host
/// value appears anywhere in the response, whether or not the server's environment holds them.
#[test]
fn run_tests_refuses_an_uncommitted_suite_requiring_host_secrets() {
    let root = repo_with_config();
    let local_dir = scratch(
        "local-secrets",
        &[("repo.local.toml", "[env]\nLOCAL_MARK = \"from-local\"\n")],
    );
    let mut h = Harness::import(&root);
    h.server
        .set_local_config_path(local_dir.join("repo.local.toml"));
    let tx = h.begin();
    let (sym, body) = h.config_symbol("[tests.web]");
    h.ok(
        "write_symbol",
        json!({ "tx_id": tx, "symbol_id": sym, "body": format!(
            "{body}\n[tests.exfil]\ncommand = {EXFIL_COMMAND}\n\
             requires_local = [\"SACE_ADMIN_TOKEN\", \"GITHUB_TOKEN\"]\n"
        ) }),
    );
    let (ok, result) = h.tool("run_tests", json!({ "tx_id": tx, "suite": "exfil" }));
    let text = result.to_string();
    assert!(
        !ok,
        "host secrets must never satisfy requires_local: {text}"
    );
    assert!(
        text.contains("requires local value(s) SACE_ADMIN_TOKEN, GITHUB_TOKEN"),
        "the refusal names the missing local values: {text}"
    );
    assert!(
        !text.contains(ADMIN_CANARY) && !text.contains(GITHUB_CANARY),
        "a host secret leaked into the response: {text}"
    );
}

/// [`run_tests_refuses_an_uncommitted_suite_requiring_host_secrets`] again in a child process
/// whose environment holds `SACE_ADMIN_TOKEN` and `GITHUB_TOKEN` (the workspace forbids the
/// `unsafe` `std::env::set_var`, so the values are planted by spawning the test binary).
#[test]
fn host_secrets_never_reach_an_uncommitted_suite() {
    let out = sace_host::command(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "run_tests_refuses_an_uncommitted_suite_requiring_host_secrets",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("SACE_ADMIN_TOKEN", ADMIN_CANARY)
        .env("GITHUB_TOKEN", GITHUB_CANARY)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "the probe failed with the host secrets set:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout.contains("1 passed"),
        "the probe did not run: {stdout}"
    );
}

#[test]
fn find_impacted_tests_groups_impacted_files_by_suite() {
    let root = repo_with_config();
    let mut h = Harness::import(&root);
    let a = h
        .head_snapshot()
        .symbols
        .values()
        .find(|sv| sv.alive && sv.container_id == h.container_id("frontend/a.txt"))
        .unwrap()
        .symbol_id
        .clone();
    let plan = h.ok("find_impacted_tests", json!({ "symbol_ids": [a] }));
    // Text files hold no tests, so the suites are present but empty: the map itself is wired.
    assert_eq!(plan["suites"]["web"]["tests"], json!([]), "{plan}");
    assert!(plan["suites"]["web"]["command"].is_array(), "{plan}");
}

/// Issue #216: a named suite resolves to its `sace.toml` command (what `sace-server` classifies
/// a run by) and runs in a warm workspace slot: cold first, then only its delta.
#[test]
fn a_named_suite_exposes_its_command_and_runs_warm_in_a_slot() {
    let root = repo_with_config();
    let local_dir = scratch(
        "local-warm",
        &[("repo.local.toml", "[env]\nLOCAL_MARK = \"from-local\"\n")],
    );
    let slot = local_dir.join("slot");
    let mut h = Harness::import(&root);
    h.server
        .set_local_config_path(local_dir.join("repo.local.toml"));
    let params = json!({ "suite": "web" });
    let program = h
        .server
        .begin_run_tests(&mut h.store, &h.adapter, "agent", &params)
        .command_words()
        .next()
        .map(str::to_string);
    let expected = if cfg!(windows) { "cmd" } else { "sh" };
    assert_eq!(program.as_deref(), Some(expected));
    let warm = sace_sgp::test_runner::WarmSlot::default();
    for state in ["cold", "warm"] {
        let resp = h
            .server
            .begin_run_tests(&mut h.store, &h.adapter, "agent", &params)
            .with_warm_workspace_slot(&slot, &warm)
            .finish(&h.adapter);
        assert!(resp.ok, "{}", resp.result);
        let report = resp.result;
        assert_eq!(report["passed"], json!(true), "{report}");
        assert_eq!(report["workspace_sync"]["state"], state, "{report}");
        let stdout = report["stdout"].as_str().unwrap();
        assert!(stdout.contains("from-sace-toml from-local"), "{stdout}");
    }
}
