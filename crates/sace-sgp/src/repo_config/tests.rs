//! `sace.toml` / `local.toml` parsing and validation: the documented example parses, every
//! guardrail refuses with the offending key, local values resolve, and dangling paths are named.

use super::{LocalConfig, RepoConfig};
use std::collections::BTreeSet;

/// The `AuST` Workplace shape documented in `docs/REPO_CONFIG.md`.
const WORKPLACE: &str = r#"
# Only what auto-detection cannot know.
[repo]
exclude = ["frontend/vendor/**"]

[[adapters]]
lang = "typescript"
root = "frontend"
project = "frontend/tsconfig.base.json"

[[adapters]]
lang = "text"
include = ["**/*.ps1", "**/*.psm1"]

[tests.frontend]
command = ["bun", "test", "--isolate"]
cwd = "frontend"
match = ["frontend/**/*.test.ts", "frontend/**/*.test.tsx"]

[tests.backend]
command = ["python", "-m", "pytest", "--reuse-db"]
cwd = "backend/django"
match = ["backend/django/**/test_*.py", "backend/django/**/tests.py"]
env = { DJANGO_ENV = "local_test" }
requires_local = ["DJANGO_LOCAL_TEST_PG_PORT"]

[sandbox]
reuse = ["frontend/node_modules", "backend/django/venv_django"]

[bridges.git]
remote = "origin"
branch = "master"
tracking_ref = "origin-main"
"#;

fn issues(text: &str) -> Vec<String> {
    match RepoConfig::parse(text) {
        Ok(c) => panic!("expected issues, parsed {c:?}"),
        Err(issues) => issues.iter().map(ToString::to_string).collect(),
    }
}

fn assert_issue(text: &str, key: &str, needle: &str) {
    let all = issues(text);
    assert!(
        all.iter()
            .any(|i| i.starts_with(&format!("{key}: ")) && i.contains(needle)),
        "no `{key}` issue containing `{needle}` in {all:#?}"
    );
}

fn paths(list: &[&str]) -> BTreeSet<String> {
    list.iter().map(ToString::to_string).collect()
}

#[test]
fn documented_workplace_example_parses_into_every_section() {
    let c = RepoConfig::parse(WORKPLACE).unwrap();
    assert_eq!(c.repo.exclude, ["frontend/vendor/**"]);
    let ts = c.adapter("typescript").unwrap();
    assert_eq!(ts.root.as_deref(), Some("frontend"));
    assert_eq!(ts.project.as_deref(), Some("frontend/tsconfig.base.json"));
    assert_eq!(
        c.adapter("text").unwrap().include,
        ["**/*.ps1", "**/*.psm1"]
    );
    let backend = &c.tests["backend"];
    assert_eq!(backend.command, ["python", "-m", "pytest", "--reuse-db"]);
    assert_eq!(backend.cwd.as_deref(), Some("backend/django"));
    assert_eq!(backend.env["DJANGO_ENV"], "local_test");
    assert_eq!(backend.requires_local, ["DJANGO_LOCAL_TEST_PG_PORT"]);
    assert_eq!(c.sandbox.reuse.len(), 2);
    assert_eq!(c.git.branch.as_deref(), Some("master"));
}

#[test]
fn an_empty_file_is_a_valid_config_that_changes_nothing() {
    let c = RepoConfig::parse("# nothing to override\n").unwrap();
    assert_eq!(c, RepoConfig::default());
    assert!(!c.scopes_paths());
    assert!(c.admits("typescript", "frontend/a.ts"));
}

#[test]
fn unknown_keys_are_refused_with_their_full_key_and_the_valid_ones() {
    assert_issue(
        "[tests.x]\ncommand = [\"a\"]\ncmd = \"b\"\n",
        "tests.x.cmd",
        "unknown key",
    );
    assert_issue(
        "[[adapters]]\nlang = \"ts\"\nroots = \"a\"\n",
        "adapters[0].roots",
        "root",
    );
    assert_issue("workers = \"4\"\n", "workers", "unknown key");
    assert_issue(
        "[bridges.svn]\nremote = \"x\"\n",
        "bridges.svn",
        "expected one of: git",
    );
}

#[test]
fn eol_policy_is_refused_until_issue_61_lands() {
    assert_issue("[repo]\neol = \"lf\"\n", "repo.eol", "#61");
}

#[test]
fn secrets_are_refused_in_env_names_values_and_command_arguments() {
    assert_issue(
        "[tests.x]\ncommand = [\"a\"]\nenv = { GITHUB_TOKEN = \"x\" }\n",
        "tests.x.env.GITHUB_TOKEN",
        "secret",
    );
    assert_issue(
        "[tests.x]\ncommand = [\"a\"]\nenv = { OPENAI_API_KEY = \"x\" }\n",
        "tests.x.env.OPENAI_API_KEY",
        "secret",
    );
    assert_issue(
        "[tests.x]\ncommand = [\"a\"]\nenv = { DATABASE_URL = \"postgres://u:hunter2@db/x\" }\n",
        "tests.x.env.DATABASE_URL",
        "password",
    );
    assert_issue(
        "[tests.x]\ncommand = [\"curl\", \"-H\", \"ghp_0123456789abcdefghij\"]\n",
        "tests.x.command[2]",
        "access token",
    );
}

#[test]
fn ports_worker_limits_and_absolute_paths_are_refused_as_machine_tuning() {
    assert_issue(
        "[tests.x]\ncommand = [\"a\"]\nenv = { PG_PORT = \"5433\" }\n",
        "tests.x.env.PG_PORT",
        "requires_local",
    );
    assert_issue(
        "[tests.x]\ncommand = [\"a\"]\nenv = { CARGO_BUILD_JOBS = \"8\" }\n",
        "tests.x.env.CARGO_BUILD_JOBS",
        "machine tuning",
    );
    assert_issue(
        "[tests.x]\ncommand = [\"C:/Python311/python.exe\"]\n",
        "tests.x.command[0]",
        "absolute",
    );
    assert_issue(
        "[tests.x]\ncommand = [\"a\"]\nenv = { CFG = \"/etc/app.cfg\" }\n",
        "tests.x.env.CFG",
        "absolute",
    );
    assert_issue(
        "[[adapters]]\nlang = \"ts\"\nroot = \"C:\\\\repo\\\\frontend\"\n",
        "adapters[0].root",
        "",
    );
    assert_issue(
        "[sandbox]\nreuse = [\"../outside\"]\n",
        "sandbox.reuse[0]",
        "..",
    );
}

#[test]
fn a_local_value_may_be_named_but_never_committed() {
    assert_issue(
        "[tests.x]\ncommand = [\"a\"]\nenv = { DB_NAME = \"x\" }\nrequires_local = [\"DB_NAME\"]\n",
        "tests.x.requires_local[0]",
        "must not be committed",
    );
}

#[test]
fn non_repo_fact_values_and_bad_toml_report_their_line() {
    let numbers = issues("[tests.x]\ncommand = [\"a\"]\ntimeout = 30\n");
    assert!(numbers[0].contains("line 3"), "{numbers:?}");
    let broken = issues("[tests.x\ncommand = [\"a\"]\n");
    assert!(
        broken[0].contains("line 1") && broken[0].contains("invalid TOML"),
        "{broken:?}"
    );
}

#[test]
fn a_suite_without_a_command_and_duplicate_adapters_are_refused() {
    assert_issue("[tests.x]\ncwd = \"a\"\n", "tests.x.command", "required");
    assert_issue(
        "[[adapters]]\nlang = \"text\"\n[[adapters]]\nlang = \"text\"\n",
        "adapters[1].lang",
        "adapters[0]",
    );
}

#[test]
fn tracking_ref_main_and_option_like_git_names_are_refused() {
    assert_issue(
        "[bridges.git]\ntracking_ref = \"main\"\n",
        "bridges.git.tracking_ref",
        "main",
    );
    assert_issue(
        "[bridges.git]\nremote = \"--upload-pack=x\"\n",
        "bridges.git.remote",
        "`-`",
    );
    // #223: `[bridges.git]` names must be plain, so a value `git` would read as a transport or
    // URL (`ext::`, `host:path`) or a revision expression never reaches `git fetch`.
    for (text, key) in [
        (
            "[bridges.git]\nremote = \"ext::sh\"\n",
            "bridges.git.remote",
        ),
        (
            "[bridges.git]\nremote = \"evil.example:repo\"\n",
            "bridges.git.remote",
        ),
        (
            "[bridges.git]\nbranch = \"main^{tree}\"\n",
            "bridges.git.branch",
        ),
        (
            "[bridges.git]\ntracking_ref = \"origin@{1}\"\n",
            "bridges.git.tracking_ref",
        ),
    ] {
        assert_issue(text, key, "plain Git name");
    }
    let err = LocalConfig::parse("[bridges.git]\nremote = \"ext::sh\"\n").unwrap_err();
    assert_eq!(err[0].key, "bridges.git.remote");
    let c = RepoConfig::parse(
        "[bridges.git]\nremote = \"upstream\"\nbranch = \"release/1.0\"\n\
         tracking_ref = \"upstream-release_1.0\"\n",
    )
    .unwrap();
    assert_eq!(c.git.remote.as_deref(), Some("upstream"));
    assert_eq!(c.git.branch.as_deref(), Some("release/1.0"));
    assert_eq!(c.git.tracking_ref.as_deref(), Some("upstream-release_1.0"));
}

#[test]
fn dangling_paths_name_the_key_and_directories_count_when_they_hold_a_file() {
    let c = RepoConfig::parse(WORKPLACE).unwrap();
    let all = paths(&[
        "frontend/tsconfig.base.json",
        "frontend/apps/web/src/main.ts",
        "backend/django/manage.py",
    ]);
    assert!(c.dangling_paths(&all).is_empty());
    let renamed = paths(&[
        "web/tsconfig.base.json",
        "web/apps/web/src/main.ts",
        "backend/django/manage.py",
    ]);
    let keys: Vec<String> = c
        .dangling_paths(&renamed)
        .into_iter()
        .map(|i| i.key)
        .collect();
    assert_eq!(
        keys,
        [
            "adapters[0].root",
            "adapters[0].project",
            "tests.frontend.cwd"
        ]
    );
    // A sibling sharing the prefix is not the directory.
    let sibling = paths(&["frontend-old/a.ts", "backend/django/manage.py"]);
    assert!(
        c.dangling_paths(&sibling)
            .iter()
            .any(|i| i.key == "adapters[0].root")
    );
}

#[test]
fn admits_applies_repo_and_adapter_scopes_and_text_include_only_widens() {
    let c = RepoConfig::parse(
        "[repo]\nexclude = [\"vendor/**\"]\n\
         [[adapters]]\nlang = \"typescript\"\ninclude = [\"frontend/**\"]\nexclude = [\"**/*.gen.ts\"]\n\
         [[adapters]]\nlang = \"text\"\ninclude = [\"**/*.ps1\"]\n",
    )
    .unwrap();
    assert!(c.scopes_paths());
    assert!(c.admits("typescript", "frontend/a.ts"));
    assert!(!c.admits("typescript", "scripts/a.ts"));
    assert!(!c.admits("typescript", "frontend/x.gen.ts"));
    assert!(!c.admits("config", "vendor/pkg.json"));
    assert!(c.admits("config", "package.json"));
    assert!(c.admits("text", "notes.txt"));
}

#[test]
fn suites_for_path_follows_match_globs_and_local_overrides() {
    let c = RepoConfig::parse(WORKPLACE).unwrap();
    assert_eq!(
        c.suites_for_path("frontend/libs/ui/a.test.ts", None),
        ["frontend"]
    );
    assert_eq!(
        c.suites_for_path("backend/django/app/tests/test_x.py", None),
        ["backend"]
    );
    assert!(c.suites_for_path("README.md", None).is_empty());
    let local =
        LocalConfig::parse("[tests.frontend]\nmatch = [\"frontend/**/*.spec.ts\"]\n").unwrap();
    assert!(
        c.suites_for_path("frontend/a.test.ts", Some(&local))
            .is_empty()
    );
    assert_eq!(
        c.suites_for_path("frontend/a.spec.ts", Some(&local)),
        ["frontend"]
    );
}

#[test]
fn resolve_suite_takes_local_values_only_and_names_what_is_missing() {
    let c = RepoConfig::parse(WORKPLACE).unwrap();
    let err = c.resolve_suite("backend", None).unwrap_err().to_string();
    assert!(err.contains("DJANGO_LOCAL_TEST_PG_PORT"), "{err}");
    assert_eq!(c.missing_local_values(None).len(), 1);

    let local = LocalConfig::parse(
        "[env]\nDJANGO_LOCAL_TEST_PG_PORT = \"5434\"\nDB_PASSWORD = \"local-only\"\n\
         [tests.backend]\ncommand = [\"venv_django/Scripts/python.exe\", \"-m\", \"pytest\"]\n",
    )
    .unwrap();
    let r = c.resolve_suite("backend", Some(&local)).unwrap();
    assert_eq!(r.command[0], "venv_django/Scripts/python.exe");
    assert_eq!(r.cwd.as_deref(), Some("backend/django"));
    assert!(r.env.contains(&("DJANGO_ENV".into(), "local_test".into())));
    assert!(
        r.env
            .contains(&("DJANGO_LOCAL_TEST_PG_PORT".into(), "5434".into()))
    );
    assert!(c.missing_local_values(Some(&local)).is_empty());

    let unknown = c.resolve_suite("e2e", None).unwrap_err();
    assert!(
        matches!(&unknown, super::SuiteError::Unknown { name, .. } if name == "e2e"),
        "{unknown}"
    );
    let unknown = unknown.to_string();
    assert!(unknown.contains("backend, frontend"), "{unknown}");
}

#[test]
fn local_toml_takes_machine_values_but_never_graph_settings() {
    let local = LocalConfig::parse(
        "[env]\nGITHUB_TOKEN = \"ghp_localonlylocalonly1234\"\n[bridges.git]\nremote = \"upstream\"\n",
    )
    .unwrap();
    assert_eq!(local.git.remote.as_deref(), Some("upstream"));
    let err =
        LocalConfig::parse("[[adapters]]\nlang = \"typescript\"\nroot = \"x\"\n").unwrap_err();
    assert_eq!(err[0].key, "adapters");
    let err = LocalConfig::parse("[sandbox]\nreuse = [\"x\"]\n").unwrap_err();
    assert_eq!(err[0].key, "sandbox");
}

#[test]
fn git_bridge_local_fields_override_committed_ones_individually() {
    let c = RepoConfig::parse(WORKPLACE).unwrap();
    let local = LocalConfig::parse("[bridges.git]\nremote = \"fork\"\n").unwrap();
    let git = c.git.overlaid(&local.git);
    assert_eq!(git.remote.as_deref(), Some("fork"));
    assert_eq!(git.branch.as_deref(), Some("master"));
}

#[test]
fn toml_value_parser_reads_escapes_literals_dotted_keys_and_multiline_arrays() {
    let c = RepoConfig::parse(
        "[tests.\"e2e\"]\ncommand = [\n  'bun', # program\n  \"te\\u0073t\",\n]\nenv.NODE_ENV = \"test\"\n",
    )
    .unwrap();
    assert_eq!(c.tests["e2e"].command, ["bun", "test"]);
    assert_eq!(c.tests["e2e"].env["NODE_ENV"], "test");
}

#[test]
fn tool_policy_checks_structural_edits_batch_rollback_and_commit() {
    use crate::{SgpServer, ToolRequest};
    use sace_adapter_text::TextAdapter;
    use sace_engine::{MemoryStore, ObjectStore};
    use sace_model::{CallerPolicyScope, Snapshot};
    use serde_json::{Value, json};
    use std::collections::BTreeMap;

    let mut containers = BTreeMap::new();
    let mut symbols = BTreeMap::new();
    for (path, body, slug) in [
        (
            "sace.toml",
            "[policy]\nprotected_paths = [\"protected/**\"]\n",
            "config",
        ),
        ("src/lib.txt", "library\n", "src"),
        ("protected/rules.txt", "rules\n", "protected"),
    ] {
        let (container, members) = TextAdapter::build_file(path, body, slug);
        containers.insert(container.container_id.clone(), container);
        symbols.extend(
            members
                .into_iter()
                .map(|symbol| (symbol.symbol_id.clone(), symbol)),
        );
    }
    let (mut store, root) =
        MemoryStore::init_with_root(Snapshot::from_maps(symbols, containers), "main");
    let mut server = SgpServer::new(2, 10);
    let adapter = policy_move_adapter::PlannedMove(TextAdapter::new());
    let call = |server: &mut SgpServer, store: &mut MemoryStore, tool: &str, params: Value| {
        server.handle(
            store,
            &adapter,
            &ToolRequest {
                session_id: "caller".into(),
                tool: tool.to_string(),
                params,
            },
        )
    };
    let scope = CallerPolicyScope {
        agent_id: "test-actor".into(),
        allow_paths: vec!["**".into()],
        deny_paths: vec!["protected/**".into()],
        ..CallerPolicyScope::default()
    };
    server.set_caller_policy_scope(scope.clone());
    let begin = call(&mut server, &mut store, "begin_tx", json!({}));
    let tx_id = begin.result["tx_id"].as_u64().expect("begin transaction");
    for (tool, params) in [
        (
            "rename_symbol",
            json!({"tx_id": tx_id, "symbol_id": "sym_txt_protected", "new_name": "other", "update_references": false}),
        ),
        (
            "move_symbol",
            json!({"tx_id": tx_id, "symbol_id": "sym_txt_src", "container_id": "ctr_txt_protected"}),
        ),
        (
            "move_containers",
            json!({"tx_id": tx_id, "moves": [{"from_path": "src/lib.txt", "to_path": "protected/lib.txt"}]}),
        ),
        (
            "move_containers",
            json!({"tx_id": tx_id, "moves": [{"from_path": "src/lib.txt", "to_path": "src/moved.txt"}]}),
        ),
    ] {
        let result = call(&mut server, &mut store, tool, params);
        assert!(!result.ok, "{tool}: {:?}", result.result);
        assert_eq!(
            result.result["policy_violation"]["code"], "path_denied",
            "{tool}"
        );
    }
    let batch = call(
        &mut server,
        &mut store,
        "stage_batch",
        json!({"tx_id": tx_id, "ops": [
            {"op": "write_symbol", "symbol_id": "sym_txt_src", "body": "change\n"},
            {"op": "delete_symbol", "symbol_id": "sym_txt_protected"},
        ]}),
    );
    assert!(!batch.ok);
    assert_eq!(
        batch.result["op_error"]["policy_violation"]["code"],
        "path_denied"
    );
    assert_eq!(
        server
            .commit_engine()
            .active_tx(tx_id)
            .expect("open tx")
            .staged_len(),
        0
    );

    server.set_caller_policy_scope(CallerPolicyScope::unrestricted_admin());
    let staged = call(
        &mut server,
        &mut store,
        "write_symbol",
        json!({"tx_id": tx_id, "symbol_id": "sym_txt_protected", "body": "changed rules\n"}),
    );
    assert!(staged.ok, "{:?}", staged.result);
    server.set_caller_policy_scope(scope);
    let commit = call(&mut server, &mut store, "commit", json!({"tx_id": tx_id}));
    assert!(!commit.ok);
    assert_eq!(commit.result["policy_violation"]["code"], "path_denied");
    assert_eq!(commit.result["tx_alive"], true);
    assert_eq!(store.get_ref("main").expect("head"), root);
}

/// Issue #212: `merge_branches` cannot bypass the target ref's `sace.toml` policy or the
/// caller's path scope, neither by a clean merge of a branch touching protected / denied paths
/// nor by caller-supplied conflict `resolutions` with forbidden content. An admin (or in-scope
/// caller) merges cleanly; a denial never moves the target ref.
#[test]
fn merge_branches_tool_enforces_policy_and_caller_scope() {
    use crate::{SgpServer, ToolRequest};
    use sace_adapter_text::TextAdapter;
    use sace_engine::{MemoryStore, ObjectStore};
    use sace_model::{CallerPolicyScope, Snapshot};
    use serde_json::{Value, json};
    use std::collections::BTreeMap;

    let mut containers = BTreeMap::new();
    let mut symbols = BTreeMap::new();
    for (path, body, slug) in [
        (
            "sace.toml",
            "[policy]\nprotected_paths = [\"protected/**\"]\n[[policy.forbid_pattern]]\nid = \"no-secrets\"\npaths = [\"src/**\"]\npatterns = [\"SECRET\"]\n",
            "config",
        ),
        ("src/lib.txt", "library\n", "src"),
        ("protected/rules.txt", "rules\n", "protected"),
        ("denied/notes.txt", "notes\n", "denied"),
    ] {
        let (container, members) = TextAdapter::build_file(path, body, slug);
        containers.insert(container.container_id.clone(), container);
        symbols.extend(
            members
                .into_iter()
                .map(|symbol| (symbol.symbol_id.clone(), symbol)),
        );
    }
    let (mut store, root) =
        MemoryStore::init_with_root(Snapshot::from_maps(symbols, containers), "main");
    let mut server = SgpServer::new(2, 10);
    let adapter = TextAdapter::new();
    let call = |server: &mut SgpServer, store: &mut MemoryStore, tool: &str, params: Value| {
        server.handle(
            store,
            &adapter,
            &ToolRequest {
                session_id: "caller".into(),
                tool: tool.to_string(),
                params,
            },
        )
    };
    // An admin prepares branches: each edits one symbol on its own ref.
    server.set_caller_policy_scope(CallerPolicyScope::unrestricted_admin());
    let branch =
        |server: &mut SgpServer, store: &mut MemoryStore, name: &str, sid: &str, body: &str| {
            store.cas_ref(name, None, root.clone()).expect("fork");
            let begin = call(server, store, "begin_tx", json!({ "ref": name }));
            let tx_id = begin.result["tx_id"].as_u64().expect("begin");
            let staged = call(
                server,
                store,
                "write_symbol",
                json!({ "tx_id": tx_id, "symbol_id": sid, "body": body }),
            );
            assert!(staged.ok, "{:?}", staged.result);
            let commit = call(server, store, "commit", json!({ "tx_id": tx_id }));
            assert!(commit.ok, "{:?}", commit.result);
            commit.result["commit_id"]
                .as_str()
                .expect("commit id")
                .to_string()
        };
    let protected = branch(
        &mut server,
        &mut store,
        "feat/protected",
        "sym_txt_protected",
        "changed rules\n",
    );
    let denied = branch(
        &mut server,
        &mut store,
        "feat/denied",
        "sym_txt_denied",
        "changed notes\n",
    );
    let left = branch(
        &mut server,
        &mut store,
        "feat/left",
        "sym_txt_src",
        "left\n",
    );
    let right = branch(
        &mut server,
        &mut store,
        "feat/right",
        "sym_txt_src",
        "right\n",
    );

    let scoped = CallerPolicyScope {
        agent_id: "scoped".into(),
        allow_paths: vec!["src/**".into(), "protected/**".into(), "denied/**".into()],
        deny_paths: vec!["denied/**".into()],
        ..CallerPolicyScope::default()
    };
    server.set_caller_policy_scope(scoped.clone());
    for (commit, code) in [(&protected, "protected_path"), (&denied, "path_denied")] {
        let merged = call(
            &mut server,
            &mut store,
            "merge_branches",
            json!({ "commits": [commit], "target_ref": "main" }),
        );
        assert!(!merged.ok, "{code}: {:?}", merged.result);
        assert_eq!(merged.result["error_code"], "POLICY_DENIED");
        assert_eq!(merged.result["policy_violation"]["code"], code);
        assert_eq!(store.get_ref("main").expect("head"), root);
    }
    // Resolutions are caller content: forbidden text is denied, even though the clean
    // branches never contained it.
    let forbidden = call(
        &mut server,
        &mut store,
        "merge_branches",
        json!({
            "commits": [left, right],
            "target_ref": "main",
            "resolutions": { "sym_txt_src": "left SECRET right\n" },
        }),
    );
    assert!(!forbidden.ok, "{:?}", forbidden.result);
    assert_eq!(
        forbidden.result["policy_violation"]["code"],
        "forbidden_pattern"
    );
    assert_eq!(store.get_ref("main").expect("head"), root);

    // In scope: the resolved merge lands.
    let resolved = call(
        &mut server,
        &mut store,
        "merge_branches",
        json!({
            "commits": [left, right],
            "target_ref": "main",
            "resolutions": { "sym_txt_src": "left right\n" },
        }),
    );
    assert!(resolved.ok, "{:?}", resolved.result);
    assert_ne!(store.get_ref("main").expect("head"), root);

    // An admin token merges the protected and denied branches cleanly.
    server.set_caller_policy_scope(CallerPolicyScope::unrestricted_admin());
    for commit in [&protected, &denied] {
        let merged = call(
            &mut server,
            &mut store,
            "merge_branches",
            json!({ "commits": [commit], "target_ref": "main" }),
        );
        assert!(merged.ok, "{:?}", merged.result);
    }
}

#[test]
fn policy_supports_protected_paths_and_rule_tables() {
    let config = RepoConfig::parse(
        r#"
[policy]
protected_paths = [".github/workflows/**"]
deny_delete_symbol_kinds = ["test"]
deny_test_weakening = true
[[policy.forbid_import]]
id = "storage-boundary"
from = ["core/**"]
to = ["rusqlite", "zstd"]
[[policy.forbid_pattern]]
id = "production-code"
paths = ["core/**"]
exclude = ["**/tests/**"]
patterns = [".unwrap()"]
"#,
    )
    .expect("valid policy");
    assert_eq!(config.policy.protected_paths, [".github/workflows/**"]);
    assert_eq!(config.policy.deny_delete_symbol_kinds, ["test"]);
    assert!(config.policy.deny_test_weakening);
    assert_eq!(config.policy.forbid_imports[0].id, "storage-boundary");
    assert_eq!(config.policy.forbid_imports[0].to, ["rusqlite", "zstd"]);
    assert_eq!(config.policy.forbid_patterns[0].exclude, ["**/tests/**"]);
    assert_eq!(config.policy.forbid_patterns[0].patterns, [".unwrap()"]);
}

#[test]
fn policy_rejects_invalid_paths_empty_rules_and_unknown_fields() {
    assert_issue(
        "[policy]\nprotected_paths = [\"src/../other\"]\n",
        "policy.protected_paths[0]",
        "segments",
    );
    assert_issue(
        "[[policy.forbid_import]]\nid = \"rule\"\nfrom = []\nto = [\"db\"]\n",
        "policy.forbid_imports[0].from",
        "at least one entry",
    );
    assert_issue(
        "[[policy.forbid_pattern]]\nid = \"rule\"\npaths = [\"**\"]\npatterns = [\"\"]\n",
        "policy.forbid_patterns[0].patterns[0]",
        "non-empty",
    );
    assert_issue(
        "[policy]\ndeny_weakening_tests = true\n",
        "policy",
        "unknown field",
    );
}

#[test]
fn policy_rule_ids_are_unique_across_rule_types() {
    assert_issue(
        r#"
[[policy.forbid_import]]
id = "duplicate"
from = ["core/**"]
to = ["db"]
[[policy.forbid_pattern]]
id = "duplicate"
paths = ["core/**"]
patterns = ["unsafe "]
"#,
        "policy.forbid_patterns[0].id",
        "unique",
    );
}

mod policy_move_adapter {
    use sace_adapter_text::TextAdapter;
    use sace_engine::{
        CompatClass, ContainerMoveRequest, ContainerRename, FileRewrite, LanguageAdapter, MovePlan,
        SoundnessMode,
    };
    use sace_model::{
        ContainerId, Contract, Diagnostic, ProjectedContainer, Snapshot, SymbolId, SymbolVersion,
    };
    use std::collections::{BTreeMap, BTreeSet};

    pub(super) struct PlannedMove(pub(super) TextAdapter);

    impl LanguageAdapter for PlannedMove {
        fn language(&self) -> &str {
            self.0.language()
        }

        fn soundness_mode(&self) -> SoundnessMode {
            self.0.soundness_mode()
        }

        fn compute_derived_writes(
            &self,
            snapshot: &Snapshot,
            writes: &BTreeMap<SymbolId, SymbolVersion>,
        ) -> BTreeMap<SymbolId, SymbolVersion> {
            self.0.compute_derived_writes(snapshot, writes)
        }

        fn classify_compat(&self, old: &Contract, new: &Contract) -> CompatClass {
            self.0.classify_compat(old, new)
        }

        fn impacted(&self, snapshot: &Snapshot, target: &SymbolId) -> BTreeSet<SymbolId> {
            self.0.impacted(snapshot, target)
        }

        fn validate_scoped(
            &self,
            snapshot: &Snapshot,
            to_check: &BTreeSet<SymbolId>,
        ) -> Result<(), Vec<Diagnostic>> {
            self.0.validate_scoped(snapshot, to_check)
        }

        fn project_container(
            &self,
            snapshot: &Snapshot,
            container_id: &ContainerId,
        ) -> Result<ProjectedContainer, String> {
            self.0.project_container(snapshot, container_id)
        }

        fn plan_move_containers(
            &self,
            _snapshot: &Snapshot,
            moves: &[ContainerMoveRequest],
        ) -> Result<MovePlan, String> {
            Ok(MovePlan {
                container_renames: moves
                    .iter()
                    .map(|request| ContainerRename {
                        from_path: request.from_path.clone(),
                        to_path: request.to_path.clone(),
                        ..ContainerRename::default()
                    })
                    .collect(),
                file_rewrites: vec![FileRewrite {
                    path: "protected/rules.txt".into(),
                    external_imports: Some(vec!["new dependency".into()]),
                    ..FileRewrite::default()
                }],
                ..MovePlan::default()
            })
        }
    }
}

#[test]
fn repo_exclude_recovery_keeps_valid_globs_in_invalid_configs() {
    use super::extract_repo_excludes_best_effort;

    for text in [
        "[repo]\nexclude = [\"secrets/**\"]\n[tests.web]\ncommand = true\n",
        "[bridges.git]\nremote = 123\n[repo]\nexclude = [\"secrets/**\"]\n",
        "[tests.web]\ncommand = [\n[repo] # scope\nexclude = [\n 'secrets/**',\n]\n",
        "[repo]\nexclude = [\"secrets/**\"]\n[tests.web]\ncommand = [\n",
        "repo.exclude = [\"secrets/**\"]\ninvalid = 123\n",
        "[repo]\nexclude = [\"secrets/**\"]\n[tests.web\ncommand = true\n",
    ] {
        assert!(RepoConfig::parse(text).is_err(), "{text}");
        assert_eq!(
            extract_repo_excludes_best_effort(text),
            ["secrets/**"],
            "{text}"
        );
    }

    let broken_repo = "[repo]\nexclude = [\"secrets/**\"\n[tests.web]\ncommand = true\n";
    assert!(extract_repo_excludes_best_effort(broken_repo).is_empty());

    let fake_repo = "message = '''\n[repo]\nexclude = [\"secrets/**\"]\n'''\n";
    assert!(extract_repo_excludes_best_effort(fake_repo).is_empty());
}

#[test]
fn git_bridge_derives_tracking_ref_from_the_remote_and_branch() {
    let config =
        RepoConfig::parse("[bridges.git]\nremote = \"upstream\"\nbranch = \"develop\"\n").unwrap();
    let target = config.git.export_target();
    assert_eq!(target.tracking_ref, "upstream-develop");

    let custom = RepoConfig::parse("[bridges.git]\ntracking_ref = \"my-cursor\"\n").unwrap();
    assert_eq!(custom.git.export_target().tracking_ref, "my-cursor");
}

#[test]
fn git_bridge_forge_settings_parse_overlay_and_reach_the_export_target() {
    use sace_git::forge::ForgeKind;
    let c = RepoConfig::parse(
        "[bridges.git]\nremote = \"upstream\"\nforge = \"gitlab\"\n\
         forge_host = \"gitlab.corp.internal:8443\"\n",
    )
    .unwrap();
    assert_eq!(c.git.forge.as_deref(), Some("gitlab"));
    let target = c.git.export_target();
    assert_eq!(target.forge, Some(ForgeKind::Gitlab));
    assert_eq!(
        target.forge_host.as_deref(),
        Some("gitlab.corp.internal:8443")
    );
    for kind in ForgeKind::ALL {
        let text = format!("[bridges.git]\nforge = \"{kind}\"\n");
        let parsed = RepoConfig::parse(&text).unwrap();
        assert_eq!(parsed.git.export_target().forge, Some(kind), "{text}");
    }

    // Absent settings leave detection to the remote URL and stay out of the JSON defaults.
    let plain = RepoConfig::parse("[bridges.git]\nremote = \"upstream\"\n").unwrap();
    let target = plain.git.export_target();
    assert_eq!((target.forge, target.forge_host), (None, None));
    let json = serde_json::to_value(&plain.git).unwrap();
    assert!(
        json.get("forge").is_none() && json.get("forge_host").is_none(),
        "{json}"
    );

    // local.toml overrides each forge field on its own.
    let local = LocalConfig::parse("[bridges.git]\nforge = \"none\"\n").unwrap();
    let git = c.git.overlaid(&local.git);
    assert_eq!(git.forge.as_deref(), Some("none"));
    assert_eq!(git.forge_host.as_deref(), Some("gitlab.corp.internal:8443"));
    assert_eq!(git.remote.as_deref(), Some("upstream"));
    assert_eq!(git.export_target().forge, Some(ForgeKind::None));
}

#[test]
fn git_bridge_refuses_unknown_forges_and_hosts_that_are_not_plain() {
    for forge in ["GitHub", "gitea", ""] {
        assert_issue(
            &format!("[bridges.git]\nforge = \"{forge}\"\n"),
            "bridges.git.forge",
            "azure-devops",
        );
    }
    for host in [
        "https://ghe.example",
        "ghe.example/path",
        "-x",
        "ghe.example:0",
        "a b",
        "user:hunter2@ghe.example",
    ] {
        let text = format!("[bridges.git]\nforge_host = \"{host}\"\n");
        assert_issue(&text, "bridges.git.forge_host", "plain host name");
        let refused = format!("{:?}", RepoConfig::parse(&text).unwrap_err());
        assert!(!refused.contains("hunter2"), "{refused}");
        assert!(LocalConfig::parse(&text).is_err(), "{text}");
    }
    assert_issue(
        "[bridges.git]\nforge_url = \"https://ghe.example\"\n",
        "bridges.git.forge_url",
        "forge, forge_host",
    );
}

/// #258 / #264: `[adapters.typescript]` is the per-language table form of `[[adapters]]`; its
/// `checker` picks the TypeScript compiler, and every other value or language is refused.
#[test]
fn adapters_take_a_table_per_language_and_typescript_takes_a_checker() {
    let config = RepoConfig::parse(
        "[adapters.typescript]\nchecker = \"tsc\"\nproject = \"tsconfig.json\"\n\
         [adapters.text]\ninclude = [\"**/*.ps1\"]\n",
    )
    .unwrap();
    let typescript = config.adapter("typescript").unwrap();
    assert_eq!(typescript.checker.as_deref(), Some("tsc"));
    assert_eq!(typescript.project.as_deref(), Some("tsconfig.json"));
    assert_eq!(config.adapter("text").unwrap().include, ["**/*.ps1"]);
    assert_eq!(config.adapter("text").unwrap().checker, None);
    for checker in super::TYPESCRIPT_CHECKERS {
        let text = format!("[[adapters]]\nlang = \"typescript\"\nchecker = \"{checker}\"\n");
        let config = RepoConfig::parse(&text).unwrap();
        assert_eq!(
            config.adapter("typescript").unwrap().checker.as_deref(),
            Some(checker)
        );
    }
    assert_eq!(
        RepoConfig::parse("[adapters.typescript]\n")
            .unwrap()
            .adapters[0]
            .checker,
        None
    );
    assert_issue(
        "[adapters.typescript]\nchecker = \"swc\"\n",
        "adapters.typescript.checker",
        "expected one of: auto, tsgo, tsc",
    );
    assert_issue(
        "[adapters.python]\nchecker = \"tsc\"\n",
        "adapters.python.checker",
        "only the `typescript` and `sal` adapters",
    );
    assert_issue(
        "[adapters.typescript]\nlang = \"typescript\"\n",
        "adapters.typescript.lang",
        "table name",
    );
    assert_issue(
        "[adapters.typescript]\ncheckr = \"tsc\"\n",
        "adapters.typescript.checkr",
        "checker",
    );
    assert_issue("[adapters.TS]\n", "adapters.TS", "language name");
    assert_issue(
        "adapters = \"typescript\"\n",
        "adapters",
        "[adapters.typescript]",
    );
    let err = LocalConfig::parse("[adapters.typescript]\nchecker = \"tsc\"\n").unwrap_err();
    assert_eq!(err[0].key, "adapters");
}

#[test]
fn policy_supports_opt_in_bloat_guardrails() {
    let default = RepoConfig::parse("[policy]\nprotected_paths = [\".github/**\"]\n")
        .expect("legacy policy still parses");
    assert!(!default.policy.bloat_policy_enabled());
    assert!(!default.policy.has_active_bloat_checks());
    assert_eq!(
        default.policy.effective_enforcement(),
        sace_model::PolicyEnforcement::Warn
    );

    let warn = RepoConfig::parse(
        r#"
[policy]
enforcement = "warn"
max_container_lines = 500
max_symbol_lines = 120
"#,
    )
    .expect("opt-in warn policy");
    assert!(warn.policy.bloat_policy_enabled());
    assert!(warn.policy.duplicate_helpers_enabled());
    assert!(warn.policy.orphan_symbols_enabled());
    assert_eq!(warn.policy.max_container_lines, Some(500));
    assert_eq!(warn.policy.max_symbol_lines, Some(120));
    assert_eq!(
        warn.policy.effective_enforcement(),
        sace_model::PolicyEnforcement::Warn
    );

    assert_eq!(warn.policy.warn_container_lines, None);
    assert_eq!(warn.policy.warn_symbol_lines, None);

    let error = RepoConfig::parse(
        r#"
[policy]
enforcement = "error"
duplicate_helpers = false
orphan_symbols = true
"#,
    )
    .expect("opt-in error policy");
    assert!(error.policy.bloat_policy_enabled());
    assert!(!error.policy.duplicate_helpers_enabled());
    assert!(error.policy.orphan_symbols_enabled());
    assert_eq!(
        error.policy.effective_enforcement(),
        sace_model::PolicyEnforcement::Error
    );

    assert_issue(
        "[policy]\nenforcement = \"strict\"\n",
        "policy",
        "unknown variant",
    );
    assert_issue(
        "[policy]\nmax_container_lines = 0\n",
        "policy.max_container_lines",
        "at least 1",
    );
    assert_issue(
        "[policy]\nmax_symbol_lines = 0\n",
        "policy.max_symbol_lines",
        "at least 1",
    );
    let neg = issues("[policy]\nmax_container_lines = -5\n");
    assert!(neg[0].contains("line 2"), "{neg:?}");
}

#[test]
fn policy_validates_advisory_line_thresholds() {
    let config = RepoConfig::parse(
        "[policy]\nwarn_container_lines = 750\nmax_container_lines = 1_000\nwarn_symbol_lines = 80\n",
    )
    .unwrap();
    assert_eq!(config.policy.warn_container_lines, Some(750));
    assert_eq!(config.policy.warn_symbol_lines, Some(80));
    assert_eq!(config.policy.max_symbol_lines, None);
    assert!(config.policy.bloat_policy_enabled());
    assert!(config.policy.has_active_bloat_checks());

    for scope in ["container", "symbol"] {
        let warn = format!("warn_{scope}_lines");
        let max = format!("max_{scope}_lines");
        let key = format!("policy.{warn}");
        assert!(RepoConfig::parse(&format!("[policy]\n{warn} = 5\n{max} = 5\n")).is_ok());
        assert_issue(&format!("[policy]\n{warn} = 0\n"), &key, "at least 1");
        assert_issue(
            &format!("[policy]\n{warn} = 6\n{max} = 5\n"),
            &key,
            &format!("at most policy.{max}"),
        );
    }
}

#[test]
fn policy_parses_adapter_rule_tables_and_validates_fields() {
    use sace_model::policy::AdapterRuleEnforcement;

    let config = r#"
[[policy.adapter_rule]]
id = "lint"
paths = ["src/**"]
exclude = ["src/generated/**"]
rules = ["example/*", "another/check"]
enforcement = "error"
"#;
    let parsed = RepoConfig::parse(config).unwrap();
    let rule = &parsed.policy.adapter_rules[0];
    assert_eq!(rule.enforcement, AdapterRuleEnforcement::Error);
    assert_eq!(rule.exclude, ["src/generated/**"]);
    assert_eq!(rule.rules, ["example/*", "another/check"]);

    for (old, new, key, message) in [
        (r#""lint""#, r#""""#, "id", "non-empty"),
        (r#"["src/**"]"#, "[]", "paths", "at least one entry"),
        (
            r#"["src/**"]"#,
            r#"["src/../other"]"#,
            "paths[0]",
            "segments",
        ),
        (
            r#"["example/*", "another/check"]"#,
            "[]",
            "rules",
            "at least one entry",
        ),
        (
            r#"["example/*", "another/check"]"#,
            r#"[""]"#,
            "rules[0]",
            "non-empty",
        ),
    ] {
        assert_issue(
            &config.replace(old, new),
            &format!("policy.adapter_rules[0].{key}"),
            message,
        );
    }
}

#[test]
fn policy_validates_min_spillover_lines() {
    let ok = RepoConfig::parse("[policy]\nmax_container_lines = 450\nmin_spillover_lines = 70\n")
        .unwrap();
    assert_eq!(ok.policy.min_spillover_lines, Some(70));
    assert!(ok.policy.bloat_policy_enabled());
    assert!(ok.policy.has_active_bloat_checks());

    assert_issue(
        "[policy]\nmax_container_lines = 450\nmin_spillover_lines = 0\n",
        "policy.min_spillover_lines",
        "at least 1",
    );
    assert_issue(
        "[policy]\nmax_container_lines = 100\nmin_spillover_lines = 51\n",
        "policy.min_spillover_lines",
        "at most half",
    );
    let neg = issues("[policy]\nmin_spillover_lines = -5\n");
    assert!(neg[0].contains("line 2"), "{neg:?}");
}
