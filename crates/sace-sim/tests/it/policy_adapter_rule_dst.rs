//! Exercise adapter advisory policy against the same deterministic history on both stores.

use sace_adapter_text::TextAdapter;
use sace_engine::{
    CommitEngine, CommitError, CommitMeta, MemoryStore, MergeConflict, MergeEngine, ObjectStore,
    PolicyContext, TxId,
};
use sace_model::{AdapterAdvisory, CallerPolicyScope, Diagnostic, Snapshot, SymbolId};
use sace_sgp::SgpServer;
use sace_store_sqlite::SqliteStore;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};

struct AdvisoryAdapter {
    inner: TextAdapter,
    advisory_calls: AtomicUsize,
}

sace_engine::delegate_language_adapter! {
    impl LanguageAdapter for AdvisoryAdapter => |this| this.inner;

    fn validate_scoped_with_hints(
        &self, overlay: &Snapshot, to_check: &BTreeSet<SymbolId>, _hints: ValidationHints,
    ) -> Result<(), Vec<Diagnostic>> {
        self.validate_scoped(overlay, to_check)
    }

    fn validate_scoped(
        &self, overlay: &Snapshot, to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        let diagnostics: Vec<_> = to_check.iter().filter_map(|id| {
            overlay.symbols.get(id).filter(|symbol| symbol.body.contains("hard_error"))?;
            Some(Diagnostic {
                symbol_id: id.clone(),
                line: 1,
                message: "hard validation failed".into(),
                suggestion: None,
            })
        }).collect();
        if diagnostics.is_empty() { Ok(()) } else { Err(diagnostics) }
    }

    fn advisories_scoped(
        &self, overlay: &Snapshot, to_check: &BTreeSet<SymbolId>,
    ) -> Vec<AdapterAdvisory> {
        self.advisory_calls.fetch_add(1, Ordering::Relaxed);
        to_check.iter().filter_map(|id| {
            let symbol = overlay.symbols.get(id)?;
            let container = overlay.containers.get(&symbol.container_id)?;
            (symbol.alive && symbol.body.contains("advisory_marker")).then(|| AdapterAdvisory {
                code: "example/check".into(),
                symbol_id: id.clone(),
                container_path: container.path_meta.clone(),
                line: 1,
                message: "sample advisory".into(),
                suggestion: Some("remove the marker".into()),
            })
        }).collect()
    }
}

const BROAD_OFF: &str = r#"
[[policy.adapter_rule]]
id = "broad"
paths = ["**"]
rules = ["*"]
enforcement = "off"
"#;

fn narrow(enforcement: &str, code: &str) -> String {
    format!(
        r#"
[[policy.adapter_rule]]
id = "narrow"
paths = ["src/**"]
rules = ["{code}"]
enforcement = "{enforcement}"
"#
    )
}

fn fixture(config: &str) -> Snapshot {
    let mut containers = BTreeMap::new();
    let mut symbols = BTreeMap::new();
    for (path, body, key) in [
        ("sace.toml", config, "config"),
        ("src/example.txt", "clean\n", "example"),
    ] {
        let (container, members) = TextAdapter::build_file(path, body, key);
        containers.insert(container.container_id.clone(), container);
        symbols.extend(
            members
                .into_iter()
                .map(|symbol| (symbol.symbol_id.clone(), symbol)),
        );
    }
    Snapshot::from_maps(symbols, containers)
}

fn adapter() -> AdvisoryAdapter {
    AdvisoryAdapter {
        inner: TextAdapter::new(),
        advisory_calls: AtomicUsize::new(0),
    }
}

fn stage(
    engine: &mut CommitEngine,
    store: &dyn ObjectStore,
    adapter: &AdvisoryAdapter,
    tx: TxId,
    key: &str,
    body: &str,
) -> Result<Vec<Diagnostic>, CommitError> {
    let base = store
        .get_snapshot(&engine.active_tx(tx).unwrap().base_snapshot_id)
        .unwrap();
    let mut symbol = base.symbols[&format!("sym_txt_{key}")].clone();
    symbol.body = body.into();
    engine.stage_write(store, adapter, tx, symbol, BTreeSet::new())
}

fn assert_denied<T: std::fmt::Debug>(result: Result<T, CommitError>, expected: &str) {
    let Err(CommitError::PolicyDenied(violation)) = result else {
        panic!("expected policy denial, got {result:?}");
    };
    assert_eq!(violation.code, expected);
}

fn for_each_store(config: &str, test: impl Fn(&mut dyn ObjectStore)) {
    let root = fixture(config);
    let (mut memory, _) = MemoryStore::init_with_root(root.clone(), "main");
    test(&mut memory);
    let mut sqlite = SqliteStore::open_in_memory(0).unwrap();
    sqlite.ensure_root(root, "main").unwrap();
    test(&mut sqlite);
}

#[test]
fn hard_errors_cannot_be_disabled_and_empty_policy_skips_advisories() {
    for config in [BROAD_OFF, "# no policy\n"] {
        for_each_store(config, |store| {
            let adapter = adapter();
            let policy = SgpServer::load_repo_policy(store, "main").unwrap();
            let mut engine = CommitEngine::new(3).with_policy(policy);
            let tx = engine.begin_tx(store, "admin", "main").unwrap();
            stage(
                &mut engine,
                store,
                &adapter,
                tx,
                "example",
                "hard_error advisory_marker\n",
            )
            .unwrap();
            assert!(matches!(
                engine.commit(store, &adapter, tx),
                Err(CommitError::ValidationFailed(_))
            ));
            assert_eq!(adapter.advisory_calls.load(Ordering::Relaxed), 0);
            if config != BROAD_OFF {
                stage(
                    &mut engine,
                    store,
                    &adapter,
                    tx,
                    "example",
                    "advisory_marker\n",
                )
                .unwrap();
                engine.commit(store, &adapter, tx).unwrap();
                assert_eq!(adapter.advisory_calls.load(Ordering::Relaxed), 0);
            }
        });
    }
}

#[test]
fn strictest_rule_wins_in_preview_and_commit() {
    let strict = narrow("error", "example/*");
    for (config, blocked, warned) in [
        (format!("{BROAD_OFF}{strict}"), true, false),
        (format!("{strict}{BROAD_OFF}"), true, false),
        (narrow("warn", "example/check"), false, true),
        (narrow("error", "other/*"), false, false),
    ] {
        for_each_store(&config, |store| {
            let adapter = adapter();
            let policy = SgpServer::load_repo_policy(store, "main").unwrap();
            let mut engine = CommitEngine::new(3).with_policy(policy);
            let tx = engine.begin_tx(store, "admin", "main").unwrap();
            stage(
                &mut engine,
                store,
                &adapter,
                tx,
                "example",
                "advisory_marker\n",
            )
            .unwrap();
            let preview = sace_sgp::tx_preview::preview_tx_report(
                store,
                &adapter,
                engine.active_tx(tx).unwrap(),
            );
            assert_eq!(preview["would_commit"], !blocked, "{preview}");
            assert_eq!(
                preview["adapter_advisory_warnings"]
                    .as_array()
                    .unwrap()
                    .len(),
                usize::from(warned)
            );
            let before = store.get_ref("main").unwrap();
            let result =
                engine.commit_with_meta_and_warnings(store, &adapter, tx, &CommitMeta::default());
            if blocked {
                assert_denied(result, "example/check");
                assert_eq!(store.get_ref("main").unwrap(), before);
            } else {
                let (_, warnings) = result.unwrap();
                assert_eq!(warnings.len(), usize::from(warned));
            }
        });
    }
}

#[test]
fn policy_tamper_is_blocked_at_publication_even_if_staged_by_admin() {
    for (config, candidates, remaining) in [
        ("# no policy\n".to_string(), &[BROAD_OFF][..], 1),
        (
            narrow("warn", "example/*"),
            &[BROAD_OFF, "# removed policy\n"][..],
            0,
        ),
    ] {
        for_each_store(&config, |store| {
            let adapter = adapter();
            let policy = SgpServer::load_repo_policy(store, "main").unwrap();
            let mut engine = CommitEngine::new(3).with_policy(policy);
            let before = store.get_ref("main").unwrap();
            let tx = engine.begin_tx(store, "admin", "main").unwrap();
            for candidate in candidates {
                stage(&mut engine, store, &adapter, tx, "config", candidate).unwrap();
                engine.set_caller_policy_scope(CallerPolicyScope {
                    allow_protected: true,
                    ..CallerPolicyScope::default()
                });
                assert_denied(
                    engine.commit(store, &adapter, tx),
                    "policy_config_protected",
                );
                assert_eq!(store.get_ref("main").unwrap(), before);
                engine.set_caller_policy_scope(CallerPolicyScope::unrestricted_admin());
            }
            engine.commit(store, &adapter, tx).unwrap();
            assert_eq!(
                SgpServer::load_repo_policy(store, "main")
                    .unwrap()
                    .adapter_rules
                    .len(),
                remaining
            );
        });
    }
}

#[test]
fn rebase_and_merge_use_target_policy_after_head_changes() {
    for_each_store(BROAD_OFF, |store| {
        let adapter = adapter();
        let root = store.get_ref("main").unwrap();
        store.cas_ref("peer", None, root.clone()).unwrap();
        let mut engine =
            CommitEngine::new(3).with_policy(SgpServer::load_repo_policy(store, "main").unwrap());
        let pending = engine.begin_tx(store, "admin", "main").unwrap();
        stage(
            &mut engine,
            store,
            &adapter,
            pending,
            "example",
            "advisory_marker\n",
        )
        .unwrap();

        let peer = engine.begin_tx(store, "peer", "peer").unwrap();
        stage(
            &mut engine,
            store,
            &adapter,
            peer,
            "example",
            "advisory_marker peer\n",
        )
        .unwrap();
        let peer = engine.commit(store, &adapter, peer).unwrap();

        let tighten = engine.begin_tx(store, "admin", "main").unwrap();
        stage(
            &mut engine,
            store,
            &adapter,
            tighten,
            "config",
            &narrow("error", "example/*"),
        )
        .unwrap();
        let tightened = engine.commit(store, &adapter, tighten).unwrap();
        let active = SgpServer::load_repo_policy(store, "main").unwrap();
        engine.set_policy(active.clone());

        assert_denied(engine.rebase_tx(store, &adapter, pending), "example/check");
        assert_eq!(engine.active_tx(pending).unwrap().base_commit, root);
        assert_denied(engine.commit(store, &adapter, pending), "example/check");
        let caller = CallerPolicyScope::unrestricted_admin();
        let context = PolicyContext::caller(&active, &caller);
        let conflicts = MergeEngine::merge_into_ref(
            store,
            &adapter,
            &[peer.commit_id],
            "main",
            "admin",
            &context,
        )
        .unwrap()
        .unwrap_err();
        assert!(
            matches!(&conflicts[..], [MergeConflict::PolicyDenied(v)] if v.code == "example/check")
        );
        assert_eq!(store.get_ref("main").unwrap(), tightened.commit_id);

        // An ancestor-only merge must reject the advisory even when the incoming
        // descendant relaxed its own policy before the change.
        store
            .cas_ref("ancestor", None, tightened.commit_id.clone())
            .unwrap();
        store
            .cas_ref("descendant", None, tightened.commit_id)
            .unwrap();
        let relax = engine.begin_tx(store, "admin", "descendant").unwrap();
        stage(&mut engine, store, &adapter, relax, "config", BROAD_OFF).unwrap();
        engine.commit(store, &adapter, relax).unwrap();
        engine.set_policy(SgpServer::load_repo_policy(store, "descendant").unwrap());
        let incoming = engine.begin_tx(store, "admin", "descendant").unwrap();
        stage(
            &mut engine,
            store,
            &adapter,
            incoming,
            "example",
            "advisory_marker
",
        )
        .unwrap();
        let incoming = engine.commit(store, &adapter, incoming).unwrap();
        let conflicts = MergeEngine::merge_into_ref(
            store,
            &adapter,
            &[incoming.commit_id],
            "ancestor",
            "admin",
            &context,
        )
        .unwrap()
        .unwrap_err();
        assert!(
            matches!(&conflicts[..], [MergeConflict::PolicyDenied(v)] if v.code == "example/check")
        );
    });
}

#[test]
fn warning_is_reported_when_rebase_and_merge_succeed() {
    for_each_store(&narrow("warn", "example/*"), |store| {
        let adapter = adapter();
        let root = store.get_ref("main").unwrap();
        store.cas_ref("peer", None, root.clone()).unwrap();
        let policy = SgpServer::load_repo_policy(store, "main").unwrap();
        let mut engine = CommitEngine::new(3).with_policy(policy.clone());
        let tx = engine.begin_tx(store, "peer", "peer").unwrap();
        stage(
            &mut engine,
            store,
            &adapter,
            tx,
            "example",
            "advisory_marker\n",
        )
        .unwrap();
        let rebase = engine.rebase_tx(store, &adapter, tx).unwrap();
        assert_eq!(rebase.adapter_advisory_warnings[0].code, "example/check");
        let peer = engine.commit(store, &adapter, tx).unwrap();

        let caller = CallerPolicyScope::unrestricted_admin();
        let report = MergeEngine::merge_into_ref_with_warnings(
            store,
            &adapter,
            &[peer.commit_id],
            "main",
            "admin",
            &BTreeMap::new(),
            &PolicyContext::caller(&policy, &caller),
        )
        .unwrap()
        .unwrap();
        assert_eq!(report.adapter_advisory_warnings[0].code, "example/check");
        assert_eq!(store.get_ref("main").unwrap(), report.commit.commit_id);
    });
}

#[test]
fn rebase_advances_and_returns_advisory_diagnostics_on_hard_error_with_adapter_rules() {
    for_each_store(&narrow("warn", "example/*"), |store| {
        let adapter = adapter();
        let policy = SgpServer::load_repo_policy(store, "main").unwrap();
        let mut engine = CommitEngine::new(3).with_policy(policy);
        let tx = engine.begin_tx(store, "agent-a", "main").unwrap();
        // Stage a hard validation error alongside an advisory warning.
        stage(
            &mut engine,
            store,
            &adapter,
            tx,
            "example",
            "hard_error\nadvisory_marker\n",
        )
        .unwrap();

        // Another commit advances HEAD while tx is open.
        let other = engine.begin_tx(store, "admin", "main").unwrap();
        let updated_config = format!("{}\n# bumped\n", narrow("warn", "example/*"));
        stage(
            &mut engine,
            store,
            &adapter,
            other,
            "config",
            &updated_config,
        )
        .unwrap();
        let head = engine.commit(store, &adapter, other).unwrap();

        // Rebasing MUST advance `new_base_commit` to `head` and surface `advisory_diagnostics`
        // rather than failing with `ValidationFailed` just because `adapter_rules` is non-empty.
        let report = engine.rebase_tx(store, &adapter, tx).unwrap();
        assert_eq!(report.new_base_commit, head.commit_id);
        assert!(
            !report.advisory_diagnostics.is_empty(),
            "hard validation diagnostics must surface non-fatally in RebaseReport"
        );
        assert_eq!(report.adapter_advisory_warnings[0].code, "example/check");

        // Preview with non-admin context must reject policy tampering consistently with commit.
        let tamper = engine.begin_tx(store, "non-admin", "main").unwrap();
        stage(&mut engine, store, &adapter, tamper, "config", BROAD_OFF).unwrap();
        let tx_copy = engine.active_tx(tamper).unwrap().clone();
        let preview = sace_sgp::tx_preview::preview_tx_with_context(
            store,
            &adapter,
            &tx_copy,
            None,
            &CallerPolicyScope::default(),
        );
        assert_eq!(preview["would_commit"], serde_json::Value::Bool(false));
        assert!(preview["policy_violation"].is_object());
    });
}

#[test]
fn merge_candidate_policy_denial_preserves_head_on_both_stores() {
    for_each_store("# no policy\n", |store| {
        let adapter = adapter();
        let head = store.get_ref("main").unwrap();
        store.cas_ref("peer", None, head.clone()).unwrap();
        let mut engine = CommitEngine::new(3);
        let tx = engine.begin_tx(store, "author", "peer").unwrap();
        stage(
            &mut engine,
            store,
            &adapter,
            tx,
            "example",
            "candidate edit\n",
        )
        .unwrap();
        let incoming = engine.commit(store, &adapter, tx).unwrap();

        let policy = SgpServer::load_repo_policy(store, "main").unwrap();
        let caller = CallerPolicyScope::default();
        let context =
            PolicyContext::caller(&policy, &caller).with_snapshot_check(|before, after| {
                assert_eq!(before.symbols["sym_txt_example"].body, "clean\n");
                assert_eq!(after.symbols["sym_txt_example"].body, "candidate edit\n");
                Err(Box::new(sace_model::PolicyViolation {
                    rule_id: "candidate-check".into(),
                    code: "candidate_rejected".into(),
                    path: "src/example.txt".into(),
                    symbol_id: Some("sym_txt_example".into()),
                    reason: "test repository rejected the candidate".into(),
                    fix_hint: "keep the original text".into(),
                }))
            });
        let conflicts = MergeEngine::merge_into_ref(
            store,
            &adapter,
            &[incoming.commit_id],
            "main",
            "merger",
            &context,
        )
        .unwrap()
        .unwrap_err();
        assert!(
            matches!(&conflicts[..], [MergeConflict::PolicyDenied(v)] if v.code == "candidate_rejected")
        );
        assert_eq!(store.get_ref("main").unwrap(), head);
    });
}
