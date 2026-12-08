//! `sace.toml` (#142) through the registry: the import honours its globs and refuses a stale or
//! unimported file, live routers take the layout from the `main` snapshot (never the checkout),
//! the server's `commit` refuses a commit that leaves it stale, and a repo without one (or with
//! one holding no layout keys) imports exactly the graph it imported before.

use super::{ConfigReport, RepoLayout};
use crate::registry::{RegistryConfig, RepoRegistry, spawn_adapters_with_layout};
use crate::sgp_http::{SgpBackend, tool_response};
use sace_engine::{Clock, SimClock};
use sace_model::Snapshot;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn scratch(name: &str, files: &[(&str, &str)]) -> PathBuf {
    let dir = std::env::temp_dir()
        .join("sace-repo-layout-tests")
        .join(format!("{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for (rel, text) in files {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

type AdapterSpecs = Vec<(String, Vec<String>)>;

fn builtins() -> AdapterSpecs {
    vec![
        ("config".into(), vec!["builtin".into()]),
        ("text".into(), vec!["builtin".into()]),
    ]
}

fn registry(name: &str) -> (RepoRegistry, PathBuf) {
    let data = scratch(&format!("{name}-data"), &[]);
    let clock: Arc<dyn Clock> = Arc::new(SimClock::new(1_700_000_000_000));
    (
        RepoRegistry::open(RegistryConfig::new(&data), clock).unwrap(),
        data,
    )
}

fn head_snapshot(reg: &RepoRegistry, repo: &str) -> Snapshot {
    let handle = reg.open_or_get(repo).unwrap();
    let store = handle.store();
    let head = sace_engine::ObjectStore::get_ref(store.as_ref(), "main").unwrap();
    let commit = sace_engine::ObjectStore::get_commit(store.as_ref(), &head).unwrap();
    sace_engine::ObjectStore::get_snapshot(store.as_ref(), &commit.snapshot_id).unwrap()
}

fn paths(snap: &Snapshot) -> BTreeSet<String> {
    snap.containers
        .values()
        .map(|c| c.path_meta.clone())
        .collect()
}

fn call(handle: &crate::registry::RepoHandle, tool: &str, args: &Value) -> Value {
    let msg = json!({
        "jsonrpc": "2.0", "id": 7, "method": "tools/call",
        "params": { "name": tool, "arguments": args },
    });
    let reply = handle.handle_jsonrpc("session-1", &msg).unwrap();
    tool_response(&reply).unwrap()
}

const LAYOUT: &str = "[repo]\nexclude = [\"vendor/**\"]\n\n\
                      [[adapters]]\nlang = \"text\"\ninclude = [\"**/*.ps1\"]\n\n\
                      [tests.web]\ncommand = [\"bun\", \"test\"]\ncwd = \"frontend\"\n";

fn layout_repo(name: &str) -> PathBuf {
    scratch(
        name,
        &[
            ("sace.toml", LAYOUT),
            ("frontend/a.txt", "hello\n"),
            ("scripts/deploy.ps1", "Write-Host hi\n"),
            ("vendor/lib.txt", "vendored\n"),
            ("notes.txt", "notes\n"),
        ],
    )
}

#[test]
fn initial_import_refuses_an_ignored_operational_config() {
    let root = sace_host::ScratchDir::new("sace-ignored-config").unwrap();
    std::fs::write(
        root.path().join("sace.toml"),
        "[bridges.git]\nbranch = \"release\"\n",
    )
    .unwrap();
    std::fs::write(root.path().join(".saceignore"), "/sace.toml\n").unwrap();
    let error = RepoLayout::for_import(root.path()).unwrap_err();
    assert!(error.contains("cannot import sace.toml"), "{error}");
}

#[test]
fn import_honours_text_include_and_repo_exclude_and_live_routers_read_the_layout_from_main() {
    let root = layout_repo("import");
    let (reg, _data) = registry("import");
    reg.import_repo_with_adapters("r", &root, "seed", builtins())
        .unwrap();
    let imported = paths(&head_snapshot(&reg, "r"));
    assert!(imported.contains("scripts/deploy.ps1"), "{imported:?}");
    assert!(imported.contains("sace.toml"), "{imported:?}");
    assert!(!imported.contains("vendor/lib.txt"), "{imported:?}");
    assert!(imported.contains("notes.txt"), "{imported:?}");

    // Break the checkout's copy: the live layout still comes from the snapshot.
    std::fs::write(root.join("sace.toml"), "this is = not [valid").unwrap();
    let handle = reg.open_or_get("r").unwrap();
    let config = handle.layout().config().expect("layout read from main");
    assert_eq!(config.tests["web"].cwd.as_deref(), Some("frontend"));
    assert_eq!(
        handle.adapter().language_for_path("tools/x.ps1").as_deref(),
        Some("text")
    );
    assert_eq!(handle.adapter().language_for_path("vendor/new.txt"), None);
}

#[test]
fn server_commit_refuses_removing_the_directory_sace_toml_names_and_keeps_the_tx_open() {
    let root = layout_repo("commit");
    let (reg, _data) = registry("commit");
    reg.import_repo_with_adapters("r", &root, "seed", builtins())
        .unwrap();
    let snap = head_snapshot(&reg, "r");
    let cid = snap
        .containers
        .values()
        .find(|c| c.path_meta == "frontend/a.txt")
        .unwrap()
        .container_id
        .clone();
    let handle = reg.open_or_get("r").unwrap();
    let begun = call(&handle, "begin_tx", &json!({ "agent_id": "vm-1" }));
    let tx = begun["result"]["tx_id"].as_u64().unwrap();
    let deleted = call(
        &handle,
        "delete_container",
        &json!({ "tx_id": tx, "container_id": cid, "cascade_symbols": true }),
    );
    assert_eq!(deleted["ok"], json!(true), "{deleted}");
    let refused = call(&handle, "commit", &json!({ "tx_id": tx }));
    assert_eq!(refused["ok"], json!(false), "{refused}");
    assert!(
        refused["result"]["error"]
            .as_str()
            .unwrap()
            .contains("tests.web.cwd"),
        "{refused}"
    );
    assert_eq!(refused["result"]["tx_alive"], json!(true), "{refused}");
    assert_eq!(
        refused["result"]["config_issues"][0]["key"],
        json!("tests.web.cwd")
    );
    // Still open: aborting works.
    assert_eq!(
        call(&handle, "abort", &json!({ "tx_id": tx }))["ok"],
        json!(true)
    );
}

/// `call` from a blocking thread inside a Tokio runtime, as `sace-server` runs SGP calls, so
/// `commit` takes the two-phase `RepoCommitter` path.
async fn call_pooled(
    handle: &Arc<crate::registry::RepoHandle>,
    tool: &'static str,
    args: Value,
) -> Value {
    let handle = Arc::clone(handle);
    tokio::task::spawn_blocking(move || call(&handle, tool, &args))
        .await
        .unwrap()
}

/// Two transactions on one base each add a valid `[[adapters]]` section; the second is refused
/// on the MERGED file by the check the two-phase commit runs under its writer lock.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_phase_commit_refuses_concurrent_sections_invalid_together_under_the_writer_lock() {
    let root = layout_repo("two-phase");
    let (reg, _data) = registry("two-phase");
    reg.import_repo_with_adapters("r", &root, "seed", builtins())
        .unwrap();
    let name = head_snapshot(&reg, "r")
        .symbols
        .values()
        .find(|sv| sv.alive && sv.body.contains("[[adapters]]"))
        .unwrap()
        .display_name
        .clone();
    let handle = reg.open_or_get("r").unwrap();
    let mut txs = Vec::new();
    for n in [2, 3] {
        let begun = call_pooled(&handle, "begin_tx", json!({ "agent_id": "vm-1" })).await;
        let tx = begun["result"]["tx_id"].as_u64().unwrap();
        let created = call_pooled(
            &handle,
            "create_symbol",
            json!({ "tx_id": tx, "path": "sace.toml", "display_name": format!("{name}#{n}"),
                    "body": "[[adapters]]\nlang = \"python\"\n" }),
        )
        .await;
        assert_eq!(created["ok"], json!(true), "{created}");
        txs.push(tx);
    }
    let first = call_pooled(&handle, "commit", json!({ "tx_id": txs[0] })).await;
    assert_eq!(first["ok"], json!(true), "{first}");
    assert!(
        first["result"]["two_phase"].is_object(),
        "the commit must take the two-phase path: {first}"
    );
    let head = head_snapshot(&reg, "r").snapshot_id;
    let refused = call_pooled(&handle, "commit", json!({ "tx_id": txs[1] })).await;
    assert_eq!(refused["ok"], json!(false), "{refused}");
    assert!(
        refused.to_string().contains("already configured"),
        "{refused}"
    );
    assert_eq!(refused["result"]["tx_alive"], json!(true), "{refused}");
    assert!(refused["result"]["config_issues"].is_array(), "{refused}");
    assert_eq!(
        head_snapshot(&reg, "r").snapshot_id,
        head,
        "HEAD must not move"
    );
}

#[test]
fn import_refuses_a_stale_invalid_or_unimported_sace_toml_and_registers_nothing() {
    let cases: [(&str, &str, AdapterSpecs, &str); 3] = [
        (
            "stale",
            "[[adapters]]\nlang = \"text\"\nroot = \"frontend\"\n",
            builtins(),
            "adapters[0].root",
        ),
        (
            "invalid",
            "[tests.x]\ncommand = [\"a\"]\nenv = { API_TOKEN = \"x\" }\n",
            builtins(),
            "tests.x.env.API_TOKEN",
        ),
        (
            "unimported",
            "[tests.x]\ncommand = [\"a\"]\n",
            vec![("text".into(), vec!["builtin:.txt".into()])],
            "config=builtin",
        ),
    ];
    for (name, text, adapters, needle) in cases {
        let root = scratch(name, &[("sace.toml", text), ("notes.txt", "n\n")]);
        let (reg, _data) = registry(name);
        let err = reg
            .import_repo_with_adapters("r", &root, "seed", adapters)
            .unwrap_err()
            .to_string();
        assert!(err.contains(needle), "{name}: {err}");
        assert!(reg.get_entry("r").is_none(), "{name}: nothing registered");
    }
}

/// `snap` without `sace.toml` and its members, as `(path -> container hash, symbol -> version)`.
fn graph_without_config(snap: &Snapshot) -> (BTreeMap<String, String>, BTreeMap<String, String>) {
    let config_cids: BTreeSet<&String> = snap
        .containers
        .values()
        .filter(|c| c.path_meta == "sace.toml")
        .map(|c| &c.container_id)
        .collect();
    (
        snap.containers
            .values()
            .filter(|c| !config_cids.contains(&c.container_id))
            .map(|c| (c.path_meta.clone(), c.container_hash.clone()))
            .collect(),
        snap.symbols
            .values()
            .filter(|s| !config_cids.contains(&s.container_id))
            .map(|s| (s.symbol_id.clone(), s.version_hash.clone()))
            .collect(),
    )
}

fn fixture(name: &str, config: Option<&str>) -> PathBuf {
    let mut files = vec![
        ("frontend/a.txt", "hello\n"),
        ("scripts/deploy.ps1", "Write-Host hi\n"),
        ("vendor/lib.txt", "vendored\n"),
        ("package.json", "{ \"name\": \"x\" }\n"),
        ("notes.txt", "notes\n"),
    ];
    if let Some(config) = config {
        files.push(("sace.toml", config));
    }
    scratch(name, &files)
}

fn import_graph(name: &str, root: &Path) -> Snapshot {
    let (reg, _data) = registry(name);
    reg.import_repo_with_adapters("r", root, "seed", builtins())
        .unwrap();
    head_snapshot(&reg, "r")
}

#[test]
fn without_layout_keys_the_imported_graph_is_identical_to_auto_detection() {
    // No sace.toml: an empty layout, and the registry import equals a plain router import.
    let bare = fixture("ident-bare", None);
    let layout = RepoLayout::for_import(&bare).unwrap();
    assert!(layout.is_empty());
    assert!(layout.path_filter().is_none());
    assert!(layout.text_include().is_empty());
    assert!(layout.sidecar_env("typescript", Some(&bare)).is_empty());
    let plain = spawn_adapters_with_layout(&builtins(), Some(&bare), &RepoLayout::default())
        .unwrap()
        .import_repo(&bare.to_string_lossy())
        .unwrap();
    let registered = import_graph("ident-bare", &bare);
    assert_eq!(registered.snapshot_id, plain.snapshot_id);

    // Empty file, and one with only tests / git facts: the same graph plus the sace.toml container.
    let baseline = graph_without_config(&registered);
    for (name, config) in [
        ("ident-empty", "# nothing to override\n"),
        (
            "ident-facts",
            "[tests.web]\ncommand = [\"bun\", \"test\"]\nmatch = [\"**/*.test.ts\"]\n\n\
             [bridges.git]\nbranch = \"master\"\n",
        ),
    ] {
        let root = fixture(name, Some(config));
        let snap = import_graph(name, &root);
        assert!(paths(&snap).contains("sace.toml"), "{name}");
        assert_eq!(graph_without_config(&snap), baseline, "{name}");
    }
}

#[test]
fn sidecars_get_absolute_root_and_project_only_for_their_language() {
    let config = sace_sgp::repo_config::RepoConfig::parse(
        "[[adapters]]\nlang = \"typescript\"\nroot = \"frontend\"\nproject = \"frontend/tsconfig.base.json\"\n",
    )
    .unwrap();
    let layout = RepoLayout::new(Some(config));
    let root = Path::new("repo-root");
    let env: BTreeMap<String, String> = layout
        .sidecar_env("typescript", Some(root))
        .into_iter()
        .collect();
    assert_eq!(
        env[super::ADAPTER_ROOT_ENV],
        root.join("frontend").to_string_lossy()
    );
    assert_eq!(
        env[super::ADAPTER_PROJECT_ENV],
        root.join("frontend")
            .join("tsconfig.base.json")
            .to_string_lossy()
    );
    assert!(layout.sidecar_env("python", Some(root)).is_empty());
    assert_eq!(layout.unregistered_languages(&builtins()), ["typescript"]);
}

#[test]
fn config_report_fails_on_errors_and_warns_on_missing_machine_values() {
    let text = "[tests.api]\ncommand = [\"pytest\"]\ncwd = \"backend\"\nrequires_local = [\"PG_PORT\"]\n\
                [sandbox]\nreuse = [\"backend/venv\"]\n";
    let paths: BTreeSet<String> = ["backend/manage.py".to_string()].into();
    let host = scratch("report-host", &[]);
    let report = ConfigReport::build(Some(text), Some(&paths), None, &builtins(), Some(&host));
    assert!(report.ok(), "{report:?}");
    assert_eq!(report.warnings.len(), 2, "{report:?}");
    assert!(report.warnings[0].contains("PG_PORT"));
    assert!(report.warnings[1].contains("backend/venv"));
    let check = crate::doctor::evaluate_repo_config(&report);
    assert_eq!(check.status, crate::doctor::CheckStatus::Warn);

    let local = "[env]\nPG_PORT = \"5433\"\n";
    std::fs::create_dir_all(host.join("backend").join("venv")).unwrap();
    let report = ConfigReport::build(
        Some(text),
        Some(&paths),
        Some(local),
        &builtins(),
        Some(&host),
    );
    assert!(report.warnings.is_empty(), "{report:?}");
    assert_eq!(
        crate::doctor::evaluate_repo_config(&report).status,
        crate::doctor::CheckStatus::Ok
    );

    let stale: BTreeSet<String> = ["api/manage.py".to_string()].into();
    let report = ConfigReport::build(Some(text), Some(&stale), Some(local), &builtins(), None);
    assert!(!report.ok());
    assert!(report.errors[0].contains("tests.api.cwd"), "{report:?}");
    assert_eq!(
        crate::doctor::evaluate_repo_config(&report).status,
        crate::doctor::CheckStatus::Fail
    );
}
