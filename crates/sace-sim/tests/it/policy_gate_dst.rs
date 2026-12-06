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
