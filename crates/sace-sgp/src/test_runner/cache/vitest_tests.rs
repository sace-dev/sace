use super::{ClosureDigest, ExecContext, TestCacheCodec};
use crate::SgpServer;
use crate::test_runner::TestRunSpec;
use sace_engine::{MemoryStore, ObjectStore};
use sace_model::{Container, Contract, DependencyEdge, EdgeKind, Snapshot, SymbolVersion};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

struct TempRepo(PathBuf);

impl TempRepo {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "sace-vitest-cache-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn write(&self, rel: &str, content: &str) {
        let path = self.0.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, content).unwrap();
    }

    #[cfg(unix)]
    fn write_exec(&self, rel: &str, content: &str) {
        use std::os::unix::fs::PermissionsExt as _;
        self.write(rel, content);
        std::fs::set_permissions(self.0.join(rel), std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn git(dir: &Path, args: &[&str]) {
    let out = sace_host::command("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn make_ts_sym(id: &str, ctr: &str, body: &str, refs: Vec<DependencyEdge>) -> SymbolVersion {
    let mut sv = SymbolVersion {
        symbol_id: id.into(),
        alive: true,
        language: "typescript".into(),
        kind: "function".into(),
        display_name: id.into(),
        namespace: "value".into(),
        container_id: ctr.into(),
        parent_id: None,
        visibility: "pub".into(),
        body: body.into(),
        doc: String::new(),
        contract: Contract::new("typescript", format!("function {id}()")),
        refs: refs.into_iter().collect(),
        order_rank: 1,
        body_hash: String::new(),
        version_hash: String::new(),
        body_commit: String::new(),
        meta_commit: String::new(),
        last_commit: String::new(),
        sym_ver: 0,
        source_line: None,
    };
    sv.rehash();
    sv
}

fn build_monorepo_snapshot(
    sace_toml: &str,
    shared_cfg: &str,
    auth_body: &str,
    auth_refs: Vec<DependencyEdge>,
    test_refs: Vec<DependencyEdge>,
    doc_body: &str,
    extra_other_refs: Vec<DependencyEdge>,
) -> Snapshot {
    let entries = vec![
        (
            "ctr_sace",
            "sace.toml",
            vec![make_ts_sym("sym_sace", "ctr_sace", sace_toml, vec![])],
        ),
        (
            "ctr_cfg",
            "apps/web/vitest.config.ts",
            vec![make_ts_sym(
                "sym_cfg",
                "ctr_cfg",
                "import { shared } from './vitest.shared';\nexport default shared;",
                vec![],
            )],
        ),
        (
            "ctr_shared",
            "apps/web/vitest.shared.ts",
            vec![make_ts_sym("sym_shared", "ctr_shared", shared_cfg, vec![])],
        ),
        (
            "ctr_test",
            "apps/web/src/login.test.ts",
            vec![make_ts_sym(
                "sym_test",
                "ctr_test",
                "import { login } from './auth';",
                test_refs,
            )],
        ),
        (
            "ctr_auth",
            "apps/web/src/auth.ts",
            vec![make_ts_sym("sym_auth", "ctr_auth", auth_body, auth_refs)],
        ),
        (
            "ctr_other",
            "packages/other/src/other.ts",
            vec![make_ts_sym(
                "sym_other",
                "ctr_other",
                "export const other = 1;",
                extra_other_refs,
            )],
        ),
        (
            "ctr_doc",
            "docs/README.md",
            vec![make_ts_sym("sym_doc", "ctr_doc", doc_body, vec![])],
        ),
    ];
    let mut syms = BTreeMap::new();
    let mut ctrs = BTreeMap::new();
    for (cid, path, members) in entries {
        let lang = if path == "sace.toml" {
            "config"
        } else {
            "typescript"
        };
        let mut ctr = Container::new(cid, lang, "module", path, false);
        for mut sv in members {
            sv.language = lang.into();
            sv.rehash();
            ctr.members.push(sv.symbol_id.clone());
            syms.insert(sv.symbol_id.clone(), sv);
        }
        ctr.rehash();
        ctrs.insert(cid.to_string(), ctr);
    }
    Snapshot::from_maps(syms, ctrs)
}

fn commit_snapshot(store: &mut MemoryStore, next: Snapshot, message: &str) {
    let head_cid = store.get_ref("main").unwrap();
    let head_commit = store.get_commit(&head_cid).unwrap();
    let mut base = store.get_snapshot(&head_commit.snapshot_id).unwrap();
    for (sid, sv) in next.symbols {
        base.symbols.insert(sid, sv);
    }
    for (cid, ctr) in next.containers {
        base.containers.insert(cid, ctr);
    }
    base.compute_id();
    let commit_id = format!("c_{}_{}", base.snapshot_id, head_commit.seq + 1);
    let commit = sace_model::Commit {
        commit_id: commit_id.clone(),
        parents: vec![head_cid.clone()],
        snapshot_id: base.snapshot_id.clone(),
        agent_id: "test".to_string(),
        seq: head_commit.seq + 1,
        written_symbols: std::collections::BTreeSet::new(),
        message: Some(message.to_string()),
        timestamp_ms: None,
    };
    store.put_snapshot(base).unwrap();
    store.put_commit(commit).unwrap();
    store.cas_ref("main", Some(&head_cid), commit_id).unwrap();
}

#[cfg(unix)]
fn run_suite(
    server: &mut SgpServer,
    store: &mut MemoryStore,
    params: &Value,
    now_ms: u64,
) -> Value {
    let adapter = sace_adapter_text::TextAdapter::new();
    let call = server.begin_run_tests(store, &adapter, "worker", params);
    let cache_key = call.cache_key().map(str::to_owned);
    let resp = call.finish(&adapter);
    assert!(resp.ok, "begin_run_tests/finish failed: {}", resp.result);
    if let Some(key) = cache_key
        && resp.result["cached"] != true
    {
        TestCacheCodec::store_json_result(store, &key, &resp.result, now_ms);
    }
    resp.result
}

#[cfg(unix)]
const VITEST_E2E_SACE_TOML: &str = "\
[tests.vitest_cfg]\n\
command = [\"vitest\", \"run\", \"--config\", \"apps/web/vitest.config.ts\", \"src/login.test.ts\"]\n\
[tests.node_vitest]\n\
command = [\"node\", \"node_modules/vitest/vitest.mjs\", \"run\", \"--config\", \"apps/web/vitest.config.ts\", \"src/login.test.ts\"]\n";

#[cfg(unix)]
struct VitestE2eFixture {
    repo: TempRepo,
    _local: TempRepo,
    store: MemoryStore,
    server: SgpServer,
}

#[cfg(unix)]
// @sace-calls write_exec
// @sace-calls git
fn setup_vitest_e2e_fixture(label: &str) -> VitestE2eFixture {
    let repo = TempRepo::new(label);
    let local = TempRepo::new(&format!("{label}_local"));
    let fake_node_dir = local.0.join("fake-bin");
    local.write_exec(
        "fake-bin/node",
        "#!/bin/sh\nif [ \"$1\" = \"-v\" ]; then echo v22.0.0; exit 0; fi\necho \"node $*\"\n",
    );
    local.write(
        "repo.local.toml",
        &format!("[env]\nPATH = \"{}\"\n", fake_node_dir.display()),
    );
    repo.write_exec(
        "node_modules/.bin/vitest",
        "#!/bin/sh\necho \"vitest $*\"\n",
    );
    repo.write(
        "apps/web/vitest.config.ts",
        "import { shared } from './vitest.shared';\nexport default shared;\n",
    );
    repo.write("apps/web/vitest.shared.ts", "export const shared = {};\n");
    repo.write("apps/web/src/auth.ts", "export const login = () => true;\n");
    repo.write(
        "apps/web/src/login.test.ts",
        "import { login } from './auth';\n",
    );
    repo.write("packages/other/src/other.ts", "export const other = 1;\n");
    repo.write("docs/README.md", "# v1\n");
    repo.write("sace.toml", VITEST_E2E_SACE_TOML);
    git(&repo.0, &["init"]);
    git(&repo.0, &["add", "-A"]);
    git(
        &repo.0,
        &[
            "-c",
            "user.name=sace",
            "-c",
            "user.email=sace@example.com",
            "commit",
            "-m",
            "init",
        ],
    );

    let snap1 = build_monorepo_snapshot(
        VITEST_E2E_SACE_TOML,
        "export const shared = {};",
        "export const login = () => true;",
        vec![],
        vec![DependencyEdge {
            to: "sym_auth".into(),
            kind: EdgeKind::Calls,
        }],
        "# v1",
        vec![],
    );
    let (store, _) = MemoryStore::init_with_root(snap1, "main");
    let server = SgpServer::new(3, 64)
        .with_repo_root(&repo.0)
        .with_local_config_path(local.0.join("repo.local.toml"))
        .with_clock(std::sync::Arc::new(sace_engine::SimClock::default()));
    VitestE2eFixture {
        repo,
        _local: local,
        store,
        server,
    }
}

#[test]
fn vitest_launchers_config_and_target_resolution_normalize_uniformly() {
    let snap = build_monorepo_snapshot(
        "",
        "export const shared = {};",
        "export const login = () => true;",
        vec![],
        vec![DependencyEdge {
            to: "sym_auth".into(),
            kind: EdgeKind::Calls,
        }],
        "# readme",
        vec![],
    );
    let specs = [
        TestRunSpec::new(
            "vitest",
            vec![
                "run".into(),
                "--config".into(),
                "apps/web/vitest.config.ts".into(),
                "src/login.test.ts".into(),
            ],
            None,
            None,
        ),
        TestRunSpec::new(
            "npx",
            vec![
                "vitest".into(),
                "run".into(),
                "--config=apps/web/vitest.config.ts".into(),
                "src/login.test.ts".into(),
            ],
            None,
            None,
        ),
        TestRunSpec::new(
            "pnpm",
            vec![
                "vitest".into(),
                "run".into(),
                "-c".into(),
                "apps/web/vitest.config.ts".into(),
                "login.test.ts".into(),
            ],
            None,
            None,
        ),
        TestRunSpec::new(
            "node",
            vec![
                "node_modules/vitest/vitest.mjs".into(),
                "run".into(),
                "--config".into(),
                "apps/web/vitest.config.ts".into(),
                "apps/web/src/login.test.ts".into(),
            ],
            None,
            None,
        ),
    ];
    for spec in &specs {
        let digest = ClosureDigest::compute(&snap, false, None, spec, false);
        assert!(
            matches!(
                &digest,
                ClosureDigest::Scoped { targets, .. }
                if targets == &vec!["apps/web/src/login.test.ts".to_string()]
            ),
            "expected Scoped digest for {} {:?}, got {digest:?}",
            spec.command,
            spec.args
        );
    }
}

#[test]
fn js_bin_path_prepends_package_and_repo_node_modules_bin() {
    let repo = TempRepo::new("js_bin");
    repo.write("node_modules/.bin/vitest", "#!/bin/sh\n");
    repo.write("apps/web/node_modules/.bin/vitest", "#!/bin/sh\n");
    let mut spec = TestRunSpec::new(
        "vitest",
        vec![
            "run".into(),
            "--config".into(),
            "apps/web/vitest.config.ts".into(),
            "src/login.test.ts".into(),
        ],
        None,
        None,
    );
    let base_path = std::env::join_paths([Path::new("/usr/bin"), Path::new("/bin")])
        .unwrap()
        .to_string_lossy()
        .into_owned();
    spec.env.push(("PATH".into(), base_path));
    let updated = super::with_js_bin_path(spec, Some(&repo.0));
    let path_val = updated
        .env
        .iter()
        .find(|(k, _)| k == "PATH")
        .map(|(_, v)| v.as_str())
        .unwrap();
    let entries: Vec<PathBuf> = std::env::split_paths(path_val).collect();
    assert_eq!(entries[0], repo.0.join("apps/web/node_modules/.bin"));
    assert_eq!(entries[1], repo.0.join("node_modules/.bin"));
    assert_eq!(entries[2], PathBuf::from("/usr/bin"));
    assert_eq!(entries[3], PathBuf::from("/bin"));
}

#[cfg(unix)]
// @sace-calls setup_vitest_e2e_fixture
// @sace-calls run_suite
// @sace-calls commit_snapshot
#[test]
fn vitest_config_node_entrypoint_doclink_and_hooks_stay_cached() {
    let mut fx = setup_vitest_e2e_fixture("e2e_cached");

    // (a) Vitest --config: first run is cold, then cached: true even after unrelated .md commit!
    let cfg_cold = run_suite(
        &mut fx.server,
        &mut fx.store,
        &json!({"suite": "vitest_cfg"}),
        1_000,
    );
    assert_eq!(cfg_cold["passed"], true);
    assert_eq!(cfg_cold["cached"], false);
    assert_eq!(cfg_cold["cache_miss_reason"], "cold");

    // (b) node node_modules/vitest/vitest.mjs run --config ...: cold first.
    let node_cold = run_suite(
        &mut fx.server,
        &mut fx.store,
        &json!({"suite": "node_vitest"}),
        1_000,
    );
    assert_eq!(node_cold["passed"], true);
    assert_eq!(node_cold["cached"], false);
    assert_eq!(node_cold["cache_miss_reason"], "cold");

    // Commit unrelated .md AND add unrelated broken DocLink + unrelated Unresolved edge!
    let snap2 = build_monorepo_snapshot(
        VITEST_E2E_SACE_TOML,
        "export const shared = {};",
        "export const login = () => true;",
        vec![],
        vec![
            DependencyEdge {
                to: "sym_auth".into(),
                kind: EdgeKind::Calls,
            },
            DependencyEdge {
                to: "docs/missing.md#broken".into(),
                kind: EdgeKind::DocLink,
            },
        ],
        "# v2 unrelated markdown change",
        vec![DependencyEdge {
            to: "unresolved::other_pkg".into(),
            kind: EdgeKind::Unresolved,
        }],
    );
    commit_snapshot(&mut fx.store, snap2, "unrelated md and non-closure edges");

    // (a), (b), (c): both suites MUST hit cache (`cached: true`)!
    let cfg_cached = run_suite(
        &mut fx.server,
        &mut fx.store,
        &json!({"suite": "vitest_cfg"}),
        2_000,
    );
    assert_eq!(
        cfg_cached["cached"], true,
        "vitest --config must stay cached after .md commit: {cfg_cached}"
    );
    assert!(cfg_cached.get("cache_miss_reason").is_none());

    let node_cached = run_suite(
        &mut fx.server,
        &mut fx.store,
        &json!({"suite": "node_vitest"}),
        2_000,
    );
    assert_eq!(
        node_cached["cached"], true,
        "node vitest.mjs must stay cached after .md commit: {node_cached}"
    );

    // (d) Writing SACE hook/instruction files on disk MUST NOT bust cache!
    for (p, body) in [
        ("AGENTS.md", "# sace\n"),
        ("CLAUDE.md", "# sace\n"),
        ("GEMINI.md", "# sace\n"),
        (".github/copilot-instructions.md", "# sace\n"),
        (".agents/hooks.json", "{}\n"),
        (".claude/settings.json", "{}\n"),
        (".claude/settings.local.json", "{}\n"),
        (".cursor/hooks.json", "{}\n"),
        (".cursor/rules/sace.mdc", "rule\n"),
    ] {
        fx.repo.write(p, body);
    }
    assert!(ExecContext::is_checkout_clean(Some(&fx.repo.0)));
    let hook_cached = run_suite(
        &mut fx.server,
        &mut fx.store,
        &json!({"suite": "vitest_cfg"}),
        3_000,
    );
    assert_eq!(
        hook_cached["cached"], true,
        "sace hook files must not bust cache: {hook_cached}"
    );
}

#[cfg(unix)]
// @sace-calls setup_vitest_e2e_fixture
// @sace-calls run_suite
// @sace-calls commit_snapshot
#[test]
fn vitest_dep_config_unresolved_nocache_and_dirty_miss_reasons() {
    let mut fx = setup_vitest_e2e_fixture("e2e_miss");

    // Seed cache with initial cold run so subsequent edits report `closure_changed`.
    let cold = run_suite(
        &mut fx.server,
        &mut fx.store,
        &json!({"suite": "vitest_cfg"}),
        1_000,
    );
    assert_eq!(cold["passed"], true);
    assert_eq!(cold["cached"], false);
    assert_eq!(cold["cache_miss_reason"], "cold");

    // (e) Editing a real test dependency MUST miss with `closure_changed`!
    let snap3 = build_monorepo_snapshot(
        VITEST_E2E_SACE_TOML,
        "export const shared = {};",
        "export const login = () => false;",
        vec![],
        vec![DependencyEdge {
            to: "sym_auth".into(),
            kind: EdgeKind::Calls,
        }],
        "# v2 unrelated markdown change",
        vec![],
    );
    commit_snapshot(&mut fx.store, snap3, "real dependency change");
    let dep_miss = run_suite(
        &mut fx.server,
        &mut fx.store,
        &json!({"suite": "vitest_cfg"}),
        4_000,
    );
    assert_eq!(dep_miss["cached"], false);
    assert_eq!(dep_miss["cache_miss_reason"], "closure_changed");

    // Editing an imported/extended config file (`vitest.shared.ts`) also misses with `closure_changed`!
    let snap4 = build_monorepo_snapshot(
        VITEST_E2E_SACE_TOML,
        "export const shared = { globals: true };",
        "export const login = () => false;",
        vec![],
        vec![DependencyEdge {
            to: "sym_auth".into(),
            kind: EdgeKind::Calls,
        }],
        "# v2 unrelated markdown change",
        vec![],
    );
    commit_snapshot(&mut fx.store, snap4, "config chain change");
    let cfg_chain_miss = run_suite(
        &mut fx.server,
        &mut fx.store,
        &json!({"suite": "vitest_cfg"}),
        5_000,
    );
    assert_eq!(cfg_chain_miss["cached"], false);
    assert_eq!(cfg_chain_miss["cache_miss_reason"], "closure_changed");

    // Unresolved executable code edge inside forward closure reports `unresolved_edge:...`.
    let snap5 = build_monorepo_snapshot(
        VITEST_E2E_SACE_TOML,
        "export const shared = { globals: true };",
        "export const login = () => dynCall();",
        vec![DependencyEdge {
            to: "unresolved::dynCall".into(),
            kind: EdgeKind::Unresolved,
        }],
        vec![DependencyEdge {
            to: "sym_auth".into(),
            kind: EdgeKind::Calls,
        }],
        "# v2 unrelated markdown change",
        vec![],
    );
    commit_snapshot(&mut fx.store, snap5, "unresolved closure edge");
    let unres_miss = run_suite(
        &mut fx.server,
        &mut fx.store,
        &json!({"suite": "vitest_cfg"}),
        6_000,
    );
    assert_eq!(unres_miss["cached"], false);
    assert_eq!(
        unres_miss["cache_miss_reason"],
        "unresolved_edge:sym_auth->unresolved::dynCall"
    );

    // Real dirty file reports `dirty_working_tree:<sample>`, and `no_cache` reports `no_cache_flag`.
    let nocache_miss = run_suite(
        &mut fx.server,
        &mut fx.store,
        &json!({"suite": "vitest_cfg", "no_cache": true}),
        7_000,
    );
    assert_eq!(nocache_miss["cached"], false);
    assert_eq!(nocache_miss["cache_miss_reason"], "no_cache_flag");

    fx.repo
        .write("apps/web/src/dirty.ts", "export const x = 1;\n");
    let dirty_miss = run_suite(
        &mut fx.server,
        &mut fx.store,
        &json!({"suite": "vitest_cfg"}),
        8_000,
    );
    assert_eq!(dirty_miss["cached"], false);
    assert_eq!(
        dirty_miss["cache_miss_reason"],
        "dirty_working_tree:apps/web/src/dirty.ts"
    );
}

#[test]
fn cache_miss_reasons_cover_blocked_flag_and_unindexed_target() {
    let snap = build_monorepo_snapshot(
        "",
        "export const shared = {};",
        "export const login = () => true;",
        vec![],
        vec![DependencyEdge {
            to: "sym_auth".into(),
            kind: EdgeKind::Calls,
        }],
        "# v1",
        vec![],
    );
    let blocked_spec = TestRunSpec::new(
        "vitest",
        vec![
            "run".into(),
            "--root".into(),
            "apps/web".into(),
            "src/login.test.ts".into(),
        ],
        None,
        None,
    );
    let blocked_out =
        ClosureDigest::compute_with_head_outcome(&snap, false, None, None, &blocked_spec, false);
    assert!(matches!(
        blocked_out.digest,
        ClosureDigest::FullSnapshot { .. }
    ));
    assert_eq!(
        blocked_out.fallback_reason.as_deref(),
        Some("blocked_flag:--root")
    );

    let unindexed_spec = TestRunSpec::new(
        "vitest",
        vec!["run".into(), "nonexistent.test.ts".into()],
        None,
        None,
    );
    let unindexed_out =
        ClosureDigest::compute_with_head_outcome(&snap, false, None, None, &unindexed_spec, false);
    assert!(matches!(
        unindexed_out.digest,
        ClosureDigest::FullSnapshot { .. }
    ));
    assert_eq!(
        unindexed_out.fallback_reason.as_deref(),
        Some("unindexed_target:nonexistent.test.ts")
    );
}
