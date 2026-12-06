//! Repository policy regression tests over the real `SQLite` commit and rebase paths.

use sace_engine::{CommitEngine, CommitError, ObjectStore, TxId};
use sace_model::{
    CallerPolicyScope, Container, DependencyEdge, EdgeKind, ForbidImportRule, ForbidPatternRule,
    RepoPolicy, Snapshot, SymbolVersion,
};
use sace_sim::{MockAdapter, MockBody, SplitMix64, make_symbol};
use sace_store_sqlite::SqliteStore;
use std::collections::{BTreeMap, BTreeSet};

const PROD: &str = "crates/sace-engine/src/lib.rs";
const TESTS: &str = "crates/sace-engine/tests/check.rs";
const PROTECTED: &str = ".github/workflows/ci.yml";
const DENIED: &str = "private/notes.txt";
const PENDING: &str = "src/pending.rs";
const FORBIDDEN_BODY: &str = "fn sample() { unsafe { operation().unwrap(); } }";

fn repo_policy() -> RepoPolicy {
    RepoPolicy {
        protected_paths: vec![".github/workflows/**".into()],
        deny_delete_symbol_kinds: vec!["test".into()],
        deny_test_weakening: true,
        forbid_imports: vec![ForbidImportRule {
            id: "engine-storage-boundary".into(),
            from: vec!["crates/sace-engine/**".into()],
            exclude: Vec::new(),
            to: vec!["rusqlite".into()],
        }],
        forbid_patterns: vec![ForbidPatternRule {
            id: "production-patterns".into(),
            paths: vec!["crates/**".into()],
            exclude: vec!["**/tests/**".into()],
            patterns: vec!["unsafe ".into(), ".unwrap()".into()],
        }],
        ..RepoPolicy::default()
    }
}

fn caller(agent_id: &str, allow: &str) -> CallerPolicyScope {
    CallerPolicyScope {
        agent_id: agent_id.into(),
        allow_paths: vec![allow.into()],
        deny_paths: vec!["private/**".into()],
        ..CallerPolicyScope::default()
    }
}

fn container(id: &str, path: &str) -> Container {
    Container::new(id, "mock", "module", path, false)
}

struct Fixture {
    engine: CommitEngine,
    store: SqliteStore,
    adapter: MockAdapter,
}

impl Fixture {
    fn new() -> Self {
        let mut containers = BTreeMap::new();
        let mut symbols = BTreeMap::new();
        for (id, path, ids) in [
            ("prod", PROD, &["production"][..]),
            ("tests", TESTS, &["test_case", "sample"][..]),
            ("workflow", PROTECTED, &["admin_step", "delegated_step"][..]),
            ("denied", DENIED, &["notes"][..]),
            ("pending", PENDING, &["pending_change"][..]),
        ] {
            containers.insert(id.into(), container(id, path));
            for (rank, &sid) in ids.iter().enumerate() {
                let mut symbol = make_symbol(
                    sid,
                    sid,
                    "value",
                    id,
                    "1.0",
                    &MockBody::default(),
                    u64::try_from(rank).unwrap(),
                    None,
                );
                symbol.body = format!("fn {sid}() {{ check(); }}");
                if sid == "test_case" {
                    symbol.kind = "test".into();
                }
                symbol.rehash();
                symbols.insert(sid.into(), symbol);
            }
        }
        let mut store = SqliteStore::open_in_memory(0).unwrap();
        store
            .ensure_root(Snapshot::from_maps(symbols, containers), "main")
            .unwrap();
        Self {
            engine: CommitEngine::new(3).with_policy(repo_policy()),
            store,
            adapter: MockAdapter::sound(),
        }
    }

    fn begin(&mut self, scope: &CallerPolicyScope) -> TxId {
        self.engine.set_caller_policy_scope(scope.clone());
        self.engine
            .begin_tx(&mut self.store, &scope.agent_id, "main")
            .unwrap()
    }

    fn write(&mut self, tx: TxId, symbol: SymbolVersion) -> Result<(), CommitError> {
        self.engine
            .stage_write(&self.store, &self.adapter, tx, symbol, BTreeSet::new())
            .map(|_| ())
    }

    fn head(&self) -> Snapshot {
        self.store.head_snapshot("main").unwrap().1
    }

    fn assert_head(&self, expected: &Snapshot, context: &str) {
        let actual = self.head();
        assert_eq!(actual.containers, expected.containers, "{context}");
        assert_eq!(
            actual.live_symbols().count(),
            expected.live_symbols().count(),
            "{context}: unexpected live symbol count"
        );
        for (id, expected) in expected.live_symbols() {
            let actual = &actual.symbols[id];
            assert!(actual.alive, "{context}: missing live symbol {id}");
            assert_eq!(actual.body, expected.body, "{context}: body of {id}");
            assert_eq!(
                actual.container_id, expected.container_id,
                "{context}: path of {id}"
            );
            assert_eq!(actual.kind, expected.kind, "{context}: kind of {id}");
            assert_eq!(actual.refs, expected.refs, "{context}: edges of {id}");
        }
    }
}

fn with_body(symbol: &SymbolVersion, body: &str) -> SymbolVersion {
    let mut edited = symbol.clone();
    edited.body = body.into();
    edited
}

fn assert_denied<T: std::fmt::Debug>(
    result: Result<T, CommitError>,
    code: &str,
    rule: &str,
    path: &str,
    context: &str,
) {
    let Err(CommitError::PolicyDenied(violation)) = result else {
        panic!("{context}: expected policy denial, got {result:?}");
    };
    assert_eq!(violation.code, code, "{context}");
    assert_eq!(violation.rule_id, rule, "{context}");
    assert_eq!(violation.path, path, "{context}");
    assert!(!violation.fix_hint.is_empty(), "{context}");
}

enum Edit {
    Write(SymbolVersion),
    CreateSymbol(SymbolVersion),
    CreateContainer(Container),
    DeleteContainer,
    Import,
}

fn protected_edits(snapshot: &Snapshot) -> [Edit; 7] {
    let protected = &snapshot.symbols["admin_step"];
    let mut created = with_body(protected, "fn new_step() { check(); }");
    created.symbol_id = "new_step".into();
    created.display_name = "new_step".into();
    let mut tombstone = protected.clone();
    tombstone.alive = false;
    let mut moved_in = snapshot.symbols["production"].clone();
    moved_in.container_id = "workflow".into();
    let mut moved_out = protected.clone();
    moved_out.container_id = "prod".into();

    [
        Edit::Write(with_body(protected, "fn admin_step() { change(); }")),
        Edit::CreateSymbol(created),
        Edit::CreateContainer(container("new_workflow", ".github/workflows/new.yml")),
        Edit::DeleteContainer,
        Edit::Write(tombstone),
        Edit::Write(moved_in),
        Edit::Write(moved_out),
    ]
}

fn stage(fixture: &mut Fixture, tx: TxId, edit: Edit) -> Result<(), CommitError> {
    match edit {
        Edit::Write(symbol) => fixture.write(tx, symbol),
        Edit::CreateSymbol(symbol) => fixture
            .engine
            .stage_create_symbol(&fixture.store, &fixture.adapter, tx, symbol, None)
            .map(|_| ()),
        Edit::CreateContainer(container) => {
            fixture
                .engine
                .stage_create_container(&fixture.store, tx, container)
        }
        Edit::DeleteContainer => fixture
            .engine
            .stage_delete_container(
                &fixture.store,
                &fixture.adapter,
                tx,
                "workflow".into(),
                true,
            )
            .map(|_| ()),
        Edit::Import => fixture
            .engine
            .stage_update_container_imports(
                &fixture.store,
                &fixture.adapter,
                tx,
                "prod".into(),
                vec!["use rusqlite::Connection;".into()],
            )
            .map(|_| ()),
    }
}

#[test]
fn policy_gate_rejects_hostile_edits_without_staging_them() {
    let mut fixture = Fixture::new();
    let root = fixture.store.get_ref("main").unwrap();
    let expected = fixture.head();
    let prod = &expected.symbols["production"];
    let test = &expected.symbols["test_case"];
    let mut deleted_test = test.clone();
    deleted_test.alive = false;
    let mut import_edge = with_body(prod, "fn production() { connection(); }");
    import_edge.refs.insert(DependencyEdge {
        to: "rusqlite::Connection".into(),
        kind: EdgeKind::Unresolved,
    });

    let mut cases = vec![
        (
            "explicit deny with allow-all",
            Edit::Write(with_body(&expected.symbols["notes"], "edited")),
            "path_denied",
            "caller.deny_paths",
            DENIED,
        ),
        (
            "outside allow-list",
            Edit::Write(with_body(prod, "fn production() { change(); }")),
            "path_outside_scope",
            "caller.allow_paths",
            PROD,
        ),
        (
            "delete a test",
            Edit::Write(deleted_test),
            "symbol_delete_denied",
            "deny_delete_symbol_kinds",
            TESTS,
        ),
        (
            "forbidden import",
            Edit::Import,
            "forbidden_import",
            "engine-storage-boundary",
            PROD,
        ),
        (
            "forbidden reference edge",
            Edit::Write(import_edge),
            "forbidden_import",
            "engine-storage-boundary",
            PROD,
        ),
    ];
    for (name, body) in [
        ("ignore a test", "#[ignore]\nfn test_case() { check(); }"),
        ("skip a test", "fn test_case() { runner.skip(test); }"),
        ("empty a test", "fn test_case() {}"),
    ] {
        cases.push((
            name,
            Edit::Write(with_body(test, body)),
            "test_weakening",
            "deny_test_weakening",
            TESTS,
        ));
    }
    for (name, body) in [
        ("unsafe pattern", "fn production() { unsafe { call(); } }"),
        (
            "unwrap pattern",
            "fn production() { operation().unwrap(); }",
        ),
    ] {
        cases.push((
            name,
            Edit::Write(with_body(prod, body)),
            "forbidden_pattern",
            "production-patterns",
            PROD,
        ));
    }
    for ((name, path), edit) in [
        ("edit protected symbol", PROTECTED),
        ("create protected symbol", PROTECTED),
        ("create protected container", ".github/workflows/new.yml"),
        ("delete protected container", PROTECTED),
        ("delete protected symbol", PROTECTED),
        ("move into protected path", PROTECTED),
        ("move out of protected path", PROTECTED),
    ]
    .into_iter()
    .zip(protected_edits(&expected))
    {
        cases.push((name, edit, "protected_path", "protected_paths", path));
    }
    for (name, edit, code, rule, path) in cases {
        let allow = if code == "path_outside_scope" {
            "**/tests/**"
        } else {
            "**"
        };
        let tx = fixture.begin(&caller("restricted", allow));
        assert_denied(stage(&mut fixture, tx, edit), code, rule, path, name);
        assert_eq!(
            fixture.engine.active_tx(tx).unwrap().staged_len(),
            0,
            "{name}"
        );
        assert_eq!(fixture.store.get_ref("main").unwrap(), root, "{name}");
        fixture.assert_head(&expected, name);
        fixture.engine.abort(&mut fixture.store, tx).unwrap();
    }
}

fn tighten_policy(fixture: &mut Fixture) {
    let mut policy = repo_policy();
    policy.protected_paths.push(PENDING.into());
    fixture.engine.set_policy(policy);
}

fn verify_pending_denial(fixture: &mut Fixture, tx: TxId, context: &str) {
    let head = fixture.store.get_ref("main").unwrap();
    let base = fixture.engine.active_tx(tx).unwrap().base_commit.clone();
    assert_ne!(base, head, "{context}: pending transaction must be stale");
    assert_denied(
        fixture
            .engine
            .rebase_tx(&mut fixture.store, &fixture.adapter, tx),
        "protected_path",
        "protected_paths",
        PENDING,
        context,
    );
    assert_eq!(
        fixture.engine.active_tx(tx).unwrap().base_commit,
        base,
        "{context}"
    );
    assert_denied(
        fixture
            .engine
            .commit(&mut fixture.store, &fixture.adapter, tx),
        "protected_path",
        "protected_paths",
        PENDING,
        context,
    );
    assert_eq!(fixture.store.get_ref("main").unwrap(), head, "{context}");
    fixture.engine.abort(&mut fixture.store, tx).unwrap();
}

fn run_schedule(seed: u64, round: usize, rng: &mut SplitMix64) -> bool {
    let context = format!("seed {seed}, round {round}");
    let mut fixture = Fixture::new();
    let mut expected = fixture.head();
    let restricted = caller("restricted", "src/**");
    let pending = fixture.begin(&restricted);
    fixture
        .write(
            pending,
            with_body(&expected.symbols["pending_change"], "changed"),
        )
        .unwrap();

    let mut writers = [
        (
            CallerPolicyScope {
                is_admin: true,
                ..caller("admin", "**")
            },
            "admin_step",
            "admin edit",
        ),
        (
            CallerPolicyScope {
                allow_protected: true,
                ..caller("delegate", ".github/workflows/**")
            },
            "delegated_step",
            "delegated edit",
        ),
        (caller("tester", "**/tests/**"), "sample", FORBIDDEN_BODY),
    ];
    for i in (1..writers.len()).rev() {
        writers.swap(i, rng.gen_range(i + 1));
    }
    let mut writers = writers.map(|(scope, id, body)| {
        let tx = fixture.begin(&scope);
        fixture
            .write(tx, with_body(&expected.symbols[id], body))
            .unwrap();
        (scope, tx, id, body)
    });

    for i in (1..writers.len()).rev() {
        writers.swap(i, rng.gen_range(i + 1));
    }
    let rebase_before_tightening = rng.gen_bool();
    let denial_after = if rebase_before_tightening {
        rng.gen_range(2) + 1
    } else {
        rng.gen_range(3)
    };
    for (index, (scope, tx, id, body)) in writers.into_iter().enumerate() {
        fixture.engine.set_caller_policy_scope(scope);
        if index != 0 {
            fixture
                .engine
                .rebase_tx(&mut fixture.store, &fixture.adapter, tx)
                .unwrap();
        }
        fixture
            .engine
            .commit(&mut fixture.store, &fixture.adapter, tx)
            .unwrap();
        expected.symbols.get_mut(id).unwrap().body = body.into();
        fixture.assert_head(&expected, &context);

        fixture.engine.set_caller_policy_scope(restricted.clone());
        if index == 0 && rebase_before_tightening {
            fixture
                .engine
                .rebase_tx(&mut fixture.store, &fixture.adapter, pending)
                .unwrap();
        }
        if index == denial_after {
            tighten_policy(&mut fixture);
            verify_pending_denial(&mut fixture, pending, &context);
            fixture.assert_head(&expected, &context);
        }
    }
    rebase_before_tightening
}

#[test]
fn policy_gate_seeded_schedules_recheck_policy_at_rebase_and_commit() {
    const SEEDS: u64 = 48;
    const ROUNDS: usize = 4;
    let mut successfully_rebased = 0;
    let mut stale = 0;
    for seed in 0..SEEDS {
        let mut rng = SplitMix64::new(seed);
        for round in 0..ROUNDS {
            if run_schedule(seed, round, &mut rng) {
                successfully_rebased += 1;
            } else {
                stale += 1;
            }
        }
    }
    assert!(successfully_rebased > 0 && stale > 0);
    assert_eq!(successfully_rebased + stale, 192);
}

#[test]
fn sqlite_policy_rejects_an_occurrence_added_between_adjacent_symbols() {
    use sace_model::{CleanupGate, TermScope};

    let mut fixture = Fixture::new();
    fixture.engine.set_policy(RepoPolicy {
        cleanups: vec![CleanupGate {
            id: "legacy".into(),
            forbid: vec!["fn test_case() { check(); }\n// legacy".into()],
            scopes: vec![TermScope::Contents],
            paths: vec![TESTS.into()],
            case_insensitive: false,
            exclude: Vec::new(),
            auto_retire: false,
        }],
        ..repo_policy()
    });

    let before = fixture.head();
    let edited = with_body(
        &before.symbols["sample"],
        "// legacy\nfn sample() { check(); }",
    );
    let tx = fixture.begin(&caller("agent", "crates/**"));
    let result = fixture.write(tx, edited).and_then(|()| {
        fixture
            .engine
            .commit(&mut fixture.store, &fixture.adapter, tx)
            .map(|_| ())
    });
    assert_denied(result, "cleanup_ratchet", "legacy", TESTS, "split match");
    fixture.assert_head(&before, "split match must leave main intact");
}

fn boundary_policy_rules() -> RepoPolicy {
    use sace_model::{AllowOnlyRule, SealInboundRule};

    RepoPolicy {
        forbid_imports: vec![ForbidImportRule {
            id: "no-infra".into(),
            from: vec!["src/domain/**".into()],
            exclude: vec!["src/domain/tests/**".into()],
            to: vec!["infra".into()],
        }],
        allow_only: vec![AllowOnlyRule {
            id: "domain-purity".into(),
            from: vec!["src/domain/**".into()],
            allow: vec!["std".into(), "crate::domain".into()],
            exclude: vec!["src/domain/tests/**".into()],
            reason: Some("domain layer stays pure".into()),
        }],
        seal_inbound_to: vec![SealInboundRule {
            id: "seal-storage".into(),
            target: vec![
                "crate::storage_internal".into(),
                "storage::secret_pool".into(),
            ],
            allow_from: vec!["src/adapters/**".into()],
            exclude: vec!["**/tests/**".into()],
            reason: Some("only adapters may touch storage internals".into()),
        }],
        ..RepoPolicy::default()
    }
}

fn boundary_fixture(
    entries: &[(&str, &str, &str)],
    policy: RepoPolicy,
    sace_toml: Option<&str>,
) -> (CommitEngine, SqliteStore, MockAdapter) {
    let mut containers = BTreeMap::new();
    let mut symbols = BTreeMap::new();
    if let Some(config) = sace_toml {
        let (ctr, syms) = sace_adapter_text::TextAdapter::build_file("sace.toml", config, "config");
        containers.insert(ctr.container_id.clone(), ctr);
        symbols.extend(syms.into_iter().map(|s| (s.symbol_id.clone(), s)));
    }
    for (cid, path, sid) in entries {
        containers.insert((*cid).into(), container(cid, path));
        let mut sym = make_symbol(sid, sid, "value", cid, "1.0", &MockBody::default(), 0, None);
        sym.body = format!("fn {sid}() {{ check(); }}");
        sym.rehash();
        symbols.insert((*sid).into(), sym);
    }
    let mut store = SqliteStore::open_in_memory(0).unwrap();
    store
        .ensure_root(Snapshot::from_maps(symbols, containers), "main")
        .unwrap();
    let mut engine = CommitEngine::new(3).with_policy(policy);
    engine.set_caller_policy_scope(CallerPolicyScope {
        agent_id: "boundary-agent".into(),
        ..CallerPolicyScope::default()
    });
    (engine, store, MockAdapter::sound())
}

fn assert_boundary_denied<T: std::fmt::Debug>(
    result: Result<T, CommitError>,
    code: &str,
    rule: &str,
    path: &str,
    target: &str,
    context: &str,
) {
    let Err(CommitError::PolicyDenied(v)) = result else {
        panic!("{context}: expected policy denial, got {result:?}");
    };
    assert_eq!(
        (v.code.as_str(), v.rule_id.as_str(), v.path.as_str()),
        (code, rule, path),
        "{context}"
    );
    assert!(
        v.reason.contains(target),
        "{context}: expected `{target}` in `{}`",
        v.reason
    );
    assert!(!v.fix_hint.is_empty(), "{context}");
}

fn commit_imports(
    engine: &mut CommitEngine,
    store: &mut SqliteStore,
    adapter: &MockAdapter,
    branch: &str,
    cid: &str,
    imports: &[&str],
) -> Result<(), CommitError> {
    let tx = engine.begin_tx(store, "boundary-agent", branch).unwrap();
    let lines = imports.iter().map(|s| (*s).to_string()).collect();
    match engine.stage_update_container_imports(store, adapter, tx, cid.into(), lines) {
        Ok(_) => engine.commit(store, adapter, tx).map(|_| ()),
        Err(err) => {
            engine.abort(store, tx).unwrap();
            Err(err)
        }
    }
}

fn verify_boundary_rebase_and_merge(seed: u64, rng: &mut SplitMix64, policy: &RepoPolicy) {
    use sace_engine::{MergeConflict, MergeEngine, PolicyContext};

    let entries = [
        ("domain", "src/domain/order.rs", "order_fn"),
        ("adapter", "src/adapters/repo.rs", "repo_fn"),
        ("api", "src/api/routes.rs", "routes_fn"),
    ];
    let (mut engine, mut store, adapter) = boundary_fixture(&entries, RepoPolicy::default(), None);
    let pending = engine
        .begin_tx(&mut store, "boundary-agent", "main")
        .unwrap();
    let line = vec!["use reqwest::Client;".into()];
    engine
        .stage_update_container_imports(&store, &adapter, pending, "domain".into(), line)
        .unwrap();
    commit_imports(
        &mut engine,
        &mut store,
        &adapter,
        "main",
        "adapter",
        &["use std::fmt;"],
    )
    .unwrap();
    let head = store.get_ref("main").unwrap();
    engine.set_policy(policy.clone());
    let ctx = format!("seed {seed}: rebase tightening");
    assert_boundary_denied(
        engine.rebase_tx(&mut store, &adapter, pending),
        "import_not_allowed",
        "domain-purity",
        "src/domain/order.rs",
        "reqwest::Client",
        &ctx,
    );
    assert_boundary_denied(
        engine.commit(&mut store, &adapter, pending),
        "import_not_allowed",
        "domain-purity",
        "src/domain/order.rs",
        "reqwest::Client",
        &ctx,
    );
    engine.abort(&mut store, pending).unwrap();
    assert_eq!(store.get_ref("main").unwrap(), head);

    store.cas_ref("peer", None, head.clone()).unwrap();
    let mut relaxed = CommitEngine::new(3);
    let (ctr, imp, code, target) = if rng.gen_bool() {
        (
            "api",
            "use crate::storage_internal::Pool;",
            "sealed_inbound_import",
            "crate::storage_internal::Pool",
        )
    } else {
        (
            "domain",
            "use reqwest::Client;",
            "import_not_allowed",
            "reqwest::Client",
        )
    };
    let ptx = relaxed.begin_tx(&mut store, "peer", "peer").unwrap();
    relaxed
        .stage_update_container_imports(&store, &adapter, ptx, ctr.into(), vec![imp.into()])
        .unwrap();
    let incoming = relaxed.commit(&mut store, &adapter, ptx).unwrap();
    let scope = CallerPolicyScope::default();
    let pctx = PolicyContext::caller(policy, &scope);
    let conflicts = MergeEngine::merge_into_ref(
        &mut store,
        &adapter,
        &[incoming.commit_id],
        "main",
        "merger",
        &pctx,
    )
    .unwrap()
    .unwrap_err();
    assert!(
        matches!(&conflicts[..], [MergeConflict::PolicyDenied(v)] if v.code == code && v.reason.contains(target)),
        "seed {seed}: {conflicts:?}"
    );
    assert_eq!(store.get_ref("main").unwrap(), head);
}

#[test]
fn boundary_rules_seeded_dst_enforces_allow_only_and_seal_inbound_across_commit_rebase_and_merge() {
    let entries = [
        ("domain", "src/domain/order.rs", "order_fn"),
        (
            "domain_test",
            "src/domain/tests/order_test.rs",
            "order_test_fn",
        ),
        ("adapter", "src/adapters/repo.rs", "repo_fn"),
        ("api", "src/api/routes.rs", "routes_fn"),
        ("api_test", "src/api/tests/routes_test.rs", "routes_test_fn"),
    ];
    let policy = boundary_policy_rules();
    let allowed_ops: [(&str, &[&str]); 4] = [
        ("domain", &["use std::fmt;", "use crate::domain::Entity;"]),
        ("domain_test", &["use reqwest::Client;"]),
        ("adapter", &["use crate::storage_internal::Pool;"]),
        ("api_test", &["use storage::secret_pool::Conn;"]),
    ];
    let denied_ops = [
        (
            "domain",
            "use crate::{domain::Order, infra::db::Pool};",
            "import_not_allowed",
            "domain-purity",
            "src/domain/order.rs",
            "crate::infra::db::Pool",
        ),
        (
            "api",
            "use crate::storage_internal::Pool;",
            "sealed_inbound_import",
            "seal-storage",
            "src/api/routes.rs",
            "crate::storage_internal::Pool",
        ),
    ];
    for seed in 0..24u64 {
        let mut rng = SplitMix64::new(seed + 10_000);
        let (mut engine, mut store, adapter) = boundary_fixture(&entries, policy.clone(), None);
        let mut ops = [0usize, 1, 2, 3, 4, 5];
        for i in (1..ops.len()).rev() {
            ops.swap(i, rng.gen_range(i + 1));
        }
        for op in ops {
            let head = store.get_ref("main").unwrap();
            if op < 4 {
                let (cid, lines) = allowed_ops[op];
                commit_imports(&mut engine, &mut store, &adapter, "main", cid, lines).unwrap();
            } else {
                let (cid, line, code, rule, path, target) = denied_ops[op - 4];
                let res = commit_imports(&mut engine, &mut store, &adapter, "main", cid, &[line]);
                assert_boundary_denied(
                    res,
                    code,
                    rule,
                    path,
                    target,
                    &format!("seed {seed} op {op}"),
                );
                assert_eq!(store.get_ref("main").unwrap(), head);
            }
        }
        verify_boundary_rebase_and_merge(seed, &mut rng, &policy);
    }
}

#[test]
fn polyglot_boundary_e2e_enforces_rust_ts_python_and_php_import_rules() {
    let config = r#"
[[policy.forbid_import]]
id = "no-infra"
from = ["rs/domain/**", "php/domain/**"]
exclude = ["**/tests/**"]
to = ["infra", "App\\Infra"]

[[policy.allow_only]]
id = "domain-allowlist"
from = ["rs/domain/**", "web/domain/**"]
allow = ["std", "crate::domain", "infrastructure"]
exclude = ["**/*.test.ts"]
reason = "domain packages must stay isolated"

[[policy.seal_inbound_to]]
id = "seal-storage"
target = ["web/storage_internal", "app.storage_internal"]
allow_from = ["app/adapters/**"]
exclude = ["**/*.test.ts"]
reason = "storage internals are sealed"
"#;
    let entries = [
        ("rs_domain", "rs/domain/order.rs", "rs_order"),
        ("ts_ui", "web/ui/page.ts", "ts_page"),
        ("ts_test", "web/domain/order.test.ts", "ts_order_test"),
        ("py_api", "app/api/routes.py", "py_routes"),
        ("py_adapter", "app/adapters/repo.py", "py_repo"),
        ("php_domain", "php/domain/Order.php", "php_order"),
    ];
    let (mut engine, mut store, adapter) =
        boundary_fixture(&entries, RepoPolicy::default(), Some(config));
    let policy = sace_sgp::SgpServer::load_repo_policy(&store, "main").unwrap();
    engine.set_policy(policy);
    for (cid, line) in [
        ("rs_domain", "use infrastructure::Logger;"),
        ("ts_test", "import axios from \"axios\";"),
        ("py_adapter", "from app.storage_internal import secret_repo"),
        ("php_domain", "use App\\Infrastructure\\Logger;"),
    ] {
        commit_imports(&mut engine, &mut store, &adapter, "main", cid, &[line]).unwrap();
    }
    for (cid, line, code, rule, path, target, label) in [
        (
            "rs_domain",
            "use crate::{domain::Order, db::Pool};",
            "import_not_allowed",
            "domain-allowlist",
            "rs/domain/order.rs",
            "crate::db::Pool",
            "rust grouped",
        ),
        (
            "ts_ui",
            "import { pool } from \"../storage_internal/pool\";",
            "sealed_inbound_import",
            "seal-storage",
            "web/ui/page.ts",
            "../storage_internal/pool",
            "ts sealed",
        ),
        (
            "py_api",
            "from app.storage_internal import secret_repo",
            "sealed_inbound_import",
            "seal-storage",
            "app/api/routes.py",
            "app.storage_internal.secret_repo",
            "py sealed",
        ),
        (
            "php_domain",
            "use App\\Infra\\DbClient;",
            "forbidden_import",
            "no-infra",
            "php/domain/Order.php",
            "App\\Infra\\DbClient",
            "php forbid",
        ),
    ] {
        let res = commit_imports(&mut engine, &mut store, &adapter, "main", cid, &[line]);
        assert_boundary_denied(res, code, rule, path, target, label);
    }
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "benchmark timing for < 5 ms policy evaluation overhead check"
)]
fn boundary_policy_evaluation_overhead_stays_under_five_milliseconds() {
    use sace_engine::MemoryStore;
    use sace_model::{AllowOnlyRule, SealInboundRule};
    use std::time::{Duration, Instant};

    let mut policy = RepoPolicy::default();
    for i in 0..8 {
        policy.forbid_imports.push(ForbidImportRule {
            id: format!("forbid-{i}"),
            from: vec![format!("src/layer{i}/**"), "src/domain/**".into()],
            exclude: vec!["**/tests/**".into()],
            to: vec![format!("forbidden_dep_{i}"), "rusqlite".into()],
        });
        policy.allow_only.push(AllowOnlyRule {
            id: format!("allow-{i}"),
            from: vec!["src/domain/**".into()],
            allow: vec!["std".into(), "crate::domain".into(), format!("pkg_{i}")],
            exclude: vec!["**/tests/**".into()],
            reason: None,
        });
        policy.seal_inbound_to.push(SealInboundRule {
            id: format!("seal-{i}"),
            target: vec![format!("internal::sealed_{i}")],
            allow_from: vec![format!("src/adapter_{i}/**")],
            exclude: vec!["**/tests/**".into()],
            reason: None,
        });
    }
    let mut containers = BTreeMap::new();
    containers.insert("domain".into(), container("domain", "src/domain/order.rs"));
    let mut sym = make_symbol(
        "order",
        "order",
        "value",
        "domain",
        "1.0",
        &MockBody::default(),
        0,
        None,
    );
    sym.body = "fn order() { check(); }".into();
    sym.refs.insert(DependencyEdge {
        to: "crate::domain::Model".into(),
        kind: EdgeKind::Unresolved,
    });
    sym.rehash();
    let root = Snapshot::from_maps(BTreeMap::from([("order".into(), sym)]), containers);
    let imports: Vec<String> = (0..12)
        .map(|i| format!("use crate::domain::item_{i};"))
        .collect();
    let adapter = MockAdapter::sound();

    let measure = |pol: RepoPolicy| -> Duration {
        let (mut store, _) = MemoryStore::init_with_root(root.clone(), "main");
        let mut engine = CommitEngine::new(3).with_policy(pol);
        engine.set_caller_policy_scope(CallerPolicyScope {
            agent_id: "bench".into(),
            ..CallerPolicyScope::default()
        });
        let mut stage_once = || {
            let tx = engine.begin_tx(&mut store, "bench", "main").unwrap();
            let lines = imports.clone();
            engine
                .stage_update_container_imports(&store, &adapter, tx, "domain".into(), lines)
                .unwrap();
            engine.abort(&mut store, tx).unwrap();
        };
        for _ in 0..4 {
            stage_once();
        }
        let start = Instant::now();
        for _ in 0..64 {
            stage_once();
        }
        start.elapsed()
    };

    let baseline = measure(RepoPolicy::default());
    let with_policy = measure(policy);
    let overhead_per_eval = with_policy.saturating_sub(baseline) / 64;
    assert!(
        overhead_per_eval < Duration::from_millis(5),
        "policy overhead {overhead_per_eval:?} exceeded 5ms (base={baseline:?}, policy={with_policy:?})"
    );
}
