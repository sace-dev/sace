//! Permanent regression suite for #313: SGP pipelines and staging steps MUST defer
//! compiler-backed `validate_scoped` via `StageMode::Deferred`, never running N sequential
//! compiler validations for N staging steps.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration-test helpers abort on setup failure by design"
)]

use sace_engine::{
    CompatClass, LanguageAdapter, MemoryStore, ParsedSymbol, SoundnessMode, StageMode,
    ValidationHints,
};
use sace_model::{
    CallerPolicyScope, Container, ContainerId, Contract, DependencyEdge, Diagnostic, EdgeKind,
    ProjectedContainer, Snapshot, SymbolId, SymbolVersion,
};
use sace_sgp::{SgpServer, ToolRequest, ToolResponse};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};

/// Deterministic validating adapter that enforces cross-symbol `NEED:<name>` dependencies and
/// rejects bodies containing `BROKEN`, while delegating through [`CountingAdapter`] so every
/// `validate_scoped` / `validate_scoped_with_hints` call is counted.
#[derive(Debug)]
struct MockValidatingAdapter;

impl LanguageAdapter for MockValidatingAdapter {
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
        if old == new {
            CompatClass::Compatible
        } else {
            CompatClass::Breaking
        }
    }

    fn impacted(&self, snapshot: &Snapshot, target: &SymbolId) -> BTreeSet<SymbolId> {
        let mut out = BTreeSet::new();
        out.insert(target.clone());
        for (sid, sv) in &snapshot.symbols {
            if sv.alive && sv.resolved_deps().contains(target) {
                out.insert(sid.clone());
            }
        }
        out
    }

    fn validate_scoped(
        &self,
        snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        let live_names: BTreeSet<&str> = snapshot
            .symbols
            .values()
            .filter(|sv| sv.alive)
            .map(|sv| sv.display_name.as_str())
            .collect();
        let mut diags = Vec::new();
        for sid in to_check {
            let Some(sv) = snapshot.symbols.get(sid).filter(|s| s.alive) else {
                continue;
            };
            if sv.body.contains("BROKEN") {
                diags.push(Diagnostic {
                    symbol_id: sid.clone(),
                    line: 1,
                    message: format!("{sid}: broken body"),
                    suggestion: None,
                });
            }
            for token in sv.body.split_whitespace() {
                if let Some(required) = token.strip_prefix("NEED:") {
                    let name = required.trim_matches(|c: char| !c.is_alphanumeric() && c != '_');
                    if !live_names.contains(name) {
                        diags.push(Diagnostic {
                            symbol_id: sid.clone(),
                            line: 1,
                            message: format!("{sid}: missing required symbol `{name}`"),
                            suggestion: None,
                        });
                    }
                }
            }
        }
        if diags.is_empty() { Ok(()) } else { Err(diags) }
    }

    fn analyze_symbol(
        &self,
        overlay: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<(BTreeSet<DependencyEdge>, Contract), String> {
        if symbol.body.contains("SYNTAX_ERROR") {
            return Err("syntax error in mock body".into());
        }
        let mut refs = BTreeSet::new();
        for token in symbol.body.split_whitespace() {
            if let Some(target_name) = token.strip_prefix("NEED:") {
                let name = target_name.trim_matches(|c: char| !c.is_alphanumeric() && c != '_');
                for (sid, sv) in &overlay.symbols {
                    if sv.alive && sv.display_name == name && sid != &symbol.symbol_id {
                        refs.insert(DependencyEdge {
                            to: sid.clone(),
                            kind: EdgeKind::Calls,
                        });
                    }
                }
            }
        }
        let header = symbol.body.lines().next().unwrap_or("").trim().to_owned();
        Ok((refs, Contract::new("mock", header)))
    }

    fn parse_symbol(&self, body: &str) -> Result<ParsedSymbol, String> {
        let rest = body
            .trim()
            .strip_prefix("fn ")
            .ok_or_else(|| "mock declaration must start with `fn `".to_string())?;
        let name: String = rest
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        if name.is_empty() {
            return Err("mock declaration missing identifier".into());
        }
        Ok(ParsedSymbol {
            ok: true,
            display_name: Some(name.clone()),
            kind: Some("function".into()),
            namespace: Some("value".into()),
            visibility: Some("exported".into()),
            contract: Some(Contract::new("mock", format!("fn {name}()"))),
            ..ParsedSymbol::default()
        })
    }

    fn project_container(
        &self,
        snapshot: &Snapshot,
        container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        let ctr = snapshot
            .containers
            .get(container_id)
            .ok_or_else(|| format!("missing container {container_id}"))?;
        let mut lines = ctr.external_imports.clone();
        let mut members: Vec<&SymbolVersion> = snapshot
            .symbols
            .values()
            .filter(|sv| sv.alive && &sv.container_id == container_id)
            .collect();
        members.sort_by_key(|sv| (sv.order_rank, sv.symbol_id.as_str()));
        for sv in members {
            lines.push(sv.body.clone());
        }
        Ok(ProjectedContainer {
            files: BTreeMap::from([(ctr.path_meta.clone(), lines.join("\n"))]),
            maps: BTreeMap::new(),
        })
    }
}

/// Wraps any [`LanguageAdapter`] and counts every `validate_scoped` /
/// `validate_scoped_with_hints` call.
struct CountingAdapter {
    inner: Box<dyn LanguageAdapter>,
    validate_calls: AtomicUsize,
}

impl CountingAdapter {
    fn new(inner: impl LanguageAdapter + 'static) -> Self {
        Self {
            inner: Box::new(inner),
            validate_calls: AtomicUsize::new(0),
        }
    }

    fn validate_calls(&self) -> usize {
        self.validate_calls.load(Ordering::SeqCst)
    }

    fn reset(&self) {
        self.validate_calls.store(0, Ordering::SeqCst);
    }
}

sace_engine::delegate_language_adapter! {
    impl LanguageAdapter for CountingAdapter => |this| this.inner;
    fn validate_scoped(
        &self,
        overlay_snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        self.validate_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.validate_scoped(overlay_snapshot, to_check)
    }
    fn validate_scoped_with_hints(
        &self,
        overlay_snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
        hints: ValidationHints,
    ) -> Result<(), Vec<Diagnostic>> {
        self.validate_calls.fetch_add(1, Ordering::SeqCst);
        self.inner
            .validate_scoped_with_hints(overlay_snapshot, to_check, hints)
    }
}

fn make_sym(cid: &str, id: &str, name: &str, body: &str, rank: u64) -> SymbolVersion {
    let mut sv = SymbolVersion {
        symbol_id: id.into(),
        alive: true,
        language: "mock".into(),
        kind: "function".into(),
        display_name: name.into(),
        namespace: "value".into(),
        container_id: cid.into(),
        parent_id: None,
        visibility: "exported".into(),
        body: body.into(),
        doc: String::new(),
        contract: Contract::new("mock", body.lines().next().unwrap_or("")),
        refs: BTreeSet::new(),
        order_rank: rank,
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

fn boot_repo() -> (SgpServer, MemoryStore, CountingAdapter) {
    let mut app = Container::new("ctr_app", "mock", "module", "src/app.mock", false);
    app.members = vec![
        "sym_a".into(),
        "sym_b".into(),
        "sym_c".into(),
        "sym_d".into(),
        "sym_del".into(),
    ];
    app.rehash();

    let mut protected =
        Container::new("ctr_prot", "mock", "module", "protected/secret.mock", false);
    protected.members = vec!["sym_secret".into()];
    protected.rehash();

    let syms = [
        make_sym("ctr_app", "sym_a", "alpha", "fn alpha() { 1 }", 0),
        make_sym("ctr_app", "sym_b", "beta", "fn beta() { 2 }", 1),
        make_sym("ctr_app", "sym_c", "gamma", "fn gamma() { 3 }", 2),
        make_sym("ctr_app", "sym_d", "delta", "fn delta() { 4 }", 3),
        make_sym("ctr_app", "sym_del", "obsolete", "fn obsolete() { 0 }", 4),
        make_sym("ctr_prot", "sym_secret", "secret", "fn secret() { 99 }", 0),
    ];
    let snap = Snapshot::from_maps(
        syms.into_iter()
            .map(|sv| (sv.symbol_id.clone(), sv))
            .collect(),
        BTreeMap::from([("ctr_app".into(), app), ("ctr_prot".into(), protected)]),
    );
    let (store, _) = MemoryStore::init_with_root(snap, "main");
    let server = SgpServer::new(3, 64);
    let adapter = CountingAdapter::new(MockValidatingAdapter);
    (server, store, adapter)
}

fn run_sgp(
    server: &mut SgpServer,
    store: &mut MemoryStore,
    adapter: &CountingAdapter,
    params: Value,
) -> ToolResponse {
    server.handle(
        store,
        adapter,
        &ToolRequest {
            session_id: "sgp-deferred-test".into(),
            tool: "sgp".into(),
            params,
        },
    )
}

/// Build 20 mixed staging steps (`edit`, `create`, `delete`, `rename`, `imports`).
fn twenty_mixed_steps(prefix: &str) -> Vec<Value> {
    let mut steps = Vec::with_capacity(20);
    for i in 0..5 {
        steps.push(json!({
            "op": "edit",
            "target": "sym_a",
            "body": format!("fn alpha() {{ {prefix}_{i} }}")
        }));
    }
    for i in 0..5 {
        let old = if i == 0 {
            "2".to_string()
        } else {
            format!("{prefix}_b_{}", i - 1)
        };
        steps.push(json!({
            "op": "edit",
            "target": "sym_b",
            "old": old,
            "new": format!("{prefix}_b_{i}")
        }));
    }
    for i in 0..4 {
        steps.push(json!({
            "op": "create",
            "path": "src/app.mock",
            "body": format!("fn {prefix}_helper_{i}() {{ {i} }}")
        }));
    }
    steps.push(json!({
        "op": "delete",
        "target": "sym_del"
    }));
    steps.push(json!({
        "op": "rename",
        "target": "sym_c",
        "new_name": format!("{prefix}_gamma"),
        "update_references": true
    }));
    steps.push(json!({
        "op": "imports",
        "path": "src/app.mock",
        "add": [format!("use {prefix}::one;")]
    }));
    steps.push(json!({
        "op": "imports",
        "path": "src/app.mock",
        "add": [format!("use {prefix}::two;")]
    }));
    steps.push(json!({
        "op": "edit",
        "path": "src/app.mock",
        "old": "fn delta() { 4 }",
        "new": format!("fn delta() {{ {prefix}_d1 }}")
    }));
    steps.push(json!({
        "op": "edit",
        "path": "src/app.mock",
        "old": format!("{prefix}_d1"),
        "new": format!("{prefix}_d2")
    }));
    assert_eq!(steps.len(), 20);
    steps
}

#[test]
fn twenty_step_sgp_pipeline_never_runs_per_step_validation() {
    // 1. 20-step staging-only pipeline (default): 0 validate_scoped calls!
    {
        let (mut server, mut store, adapter) = boot_repo();
        let reply = run_sgp(
            &mut server,
            &mut store,
            &adapter,
            json!({ "steps": twenty_mixed_steps("s0") }),
        );
        assert!(reply.ok, "staging-only 20-step failed: {}", reply.result);
        assert_eq!(
            adapter.validate_calls(),
            0,
            "20 deferred staging steps must NEVER call validate_scoped"
        );
        assert_eq!(server.commit_engine().stage_mode(), StageMode::Validate);
    }

    // 2. 20-step pipeline ending in `preview`: exactly 1 validate_scoped call!
    {
        let (mut server, mut store, adapter) = boot_repo();
        let mut steps = twenty_mixed_steps("s1");
        steps.push(json!({ "op": "preview" }));
        let reply = run_sgp(&mut server, &mut store, &adapter, json!({ "steps": steps }));
        assert!(reply.ok, "20-step + preview failed: {}", reply.result);
        assert_eq!(
            adapter.validate_calls(),
            1,
            "20 steps + preview must validate_scoped ONCE (never 20 or 21)"
        );
        assert_eq!(server.commit_engine().stage_mode(), StageMode::Validate);
    }

    // 3. 20-step pipeline ending in `commit`: exactly 1 validate_scoped call!
    {
        let (mut server, mut store, adapter) = boot_repo();
        let mut steps = twenty_mixed_steps("s2");
        steps.push(json!({ "op": "commit", "message": "20-step commit" }));
        let reply = run_sgp(&mut server, &mut store, &adapter, json!({ "steps": steps }));
        assert!(reply.ok, "20-step + commit failed: {}", reply.result);
        assert_eq!(
            adapter.validate_calls(),
            1,
            "20 steps + commit must validate_scoped ONCE (never 20 or 21)"
        );
        assert_eq!(server.commit_engine().stage_mode(), StageMode::Validate);
    }

    // 4. 20-step pipeline with `tx.validate: true` (no preview/commit): exactly 1 call!
    {
        let (mut server, mut store, adapter) = boot_repo();
        let reply = run_sgp(
            &mut server,
            &mut store,
            &adapter,
            json!({
                "tx": { "validate": true },
                "steps": twenty_mixed_steps("s3")
            }),
        );
        assert!(reply.ok, "20-step + validate failed: {}", reply.result);
        assert_eq!(reply.result["validated"], true);
        assert_eq!(reply.result["would_commit"], true);
        assert_eq!(
            adapter.validate_calls(),
            1,
            "20 steps with validate: true must validate_scoped ONCE at the end"
        );
        assert_eq!(server.commit_engine().stage_mode(), StageMode::Validate);
    }

    // 5. 20-step pipeline with `tx.validate: true` AND ending in `commit`: STILL 1 call!
    {
        let (mut server, mut store, adapter) = boot_repo();
        let mut steps = twenty_mixed_steps("s4");
        steps.push(json!({ "op": "commit", "message": "validated commit" }));
        let reply = run_sgp(
            &mut server,
            &mut store,
            &adapter,
            json!({
                "tx": { "validate": true },
                "steps": steps
            }),
        );
        assert!(
            reply.ok,
            "20-step + validate + commit failed: {}",
            reply.result
        );
        assert_eq!(
            adapter.validate_calls(),
            1,
            "validate: true must NOT double-validate when pipeline already runs commit"
        );
        assert_eq!(server.commit_engine().stage_mode(), StageMode::Validate);
    }
}

#[test]
fn ten_step_broken_intermediate_states_commit_with_one_validation() {
    let (mut server, mut store, adapter) = boot_repo();
    let steps = vec![
        json!({ "op": "edit", "target": "sym_a", "body": "fn alpha() { NEED:final_helper BROKEN }" }),
        json!({ "op": "edit", "target": "sym_b", "body": "fn beta() { NEED:final_helper BROKEN }" }),
        json!({ "op": "edit", "target": "sym_c", "body": "fn gamma() { NEED:mid_helper }" }),
        json!({ "op": "edit", "target": "sym_d", "body": "fn delta() { NEED:final_helper }" }),
        json!({ "op": "create", "path": "src/app.mock", "body": "fn mid_helper() { NEED:final_helper BROKEN }" }),
        json!({ "op": "edit", "target": "sym_a", "body": "fn alpha() { NEED:final_helper }" }),
        json!({ "op": "edit", "target": "sym_b", "body": "fn beta() { NEED:mid_helper NEED:final_helper }" }),
        json!({ "op": "edit", "path": "src/app.mock", "old": "NEED:final_helper BROKEN", "new": "NEED:final_helper" }),
        json!({ "op": "delete", "target": "sym_del" }),
        json!({ "op": "create", "path": "src/app.mock", "body": "fn final_helper() { 42 }" }),
        json!({ "op": "commit", "message": "broken intermediates fixed before commit" }),
    ];
    let reply = run_sgp(&mut server, &mut store, &adapter, json!({ "steps": steps }));
    assert!(
        reply.ok,
        "broken intermediate states fixed by step 10 must commit cleanly: {}",
        reply.result
    );
    assert_eq!(
        adapter.validate_calls(),
        1,
        "only commit must call validate_scoped — intermediate broken states must never trigger it"
    );
    assert_eq!(server.commit_engine().stage_mode(), StageMode::Validate);
}

#[test]
fn raii_restores_stage_mode_on_mid_pipeline_failure() {
    for keep_tx_on_error in [false, true] {
        let (mut server, mut store, adapter) = boot_repo();
        let reply = run_sgp(
            &mut server,
            &mut store,
            &adapter,
            json!({
                "tx": { "keep_tx_on_error": keep_tx_on_error },
                "steps": [
                    { "op": "edit", "target": "sym_a", "body": "fn alpha() { 111 }" },
                    { "op": "edit", "target": "sym_b", "old": "DOES_NOT_EXIST", "new": "nope" },
                    { "op": "edit", "target": "sym_c", "body": "fn gamma() { 333 }" }
                ]
            }),
        );
        assert!(!reply.ok, "step 1 must fail: {}", reply.result);
        assert_eq!(reply.result["error"]["step_index"], 1);
        assert_eq!(
            server.commit_engine().stage_mode(),
            StageMode::Validate,
            "stage_mode must NEVER stay stuck in Deferred (keep_tx_on_error={keep_tx_on_error})"
        );
        assert_eq!(
            adapter.validate_calls(),
            0,
            "failed deferred pipeline must not call validate_scoped"
        );
        assert_eq!(reply.result["tx_alive"], keep_tx_on_error);

        if keep_tx_on_error {
            let tx_id = reply.result["tx_id"].as_u64().expect("kept tx_id");
            let committed = run_sgp(
                &mut server,
                &mut store,
                &adapter,
                json!({
                    "tx": { "tx_id": tx_id },
                    "steps": [{ "op": "commit", "message": "recover kept tx" }]
                }),
            );
            assert!(
                committed.ok,
                "kept tx must commit cleanly: {}",
                committed.result
            );
            assert_eq!(adapter.validate_calls(), 1);
            assert_eq!(server.commit_engine().stage_mode(), StageMode::Validate);
        }
    }
}

#[test]
fn policy_denial_fails_fast_during_deferred_sgp_pipeline() {
    let (mut server, mut store, adapter) = boot_repo();
    server.set_caller_policy_scope(CallerPolicyScope {
        deny_paths: vec!["protected/**".into()],
        ..CallerPolicyScope::default()
    });
    let reply = run_sgp(
        &mut server,
        &mut store,
        &adapter,
        json!({
            "tx": { "keep_tx_on_error": true },
            "steps": [
                { "op": "edit", "target": "sym_a", "body": "fn alpha() { 10 }" },
                { "op": "edit", "target": "sym_secret", "body": "fn secret() { 0 }" },
                { "op": "edit", "target": "sym_b", "body": "fn beta() { 20 }" }
            ]
        }),
    );
    assert!(
        !reply.ok,
        "protected write must fail fast: {}",
        reply.result
    );
    assert_eq!(reply.result["error"]["step_index"], 1);
    assert_eq!(
        reply.result["error"]["detail"]["policy_violation"]["code"],
        "path_denied"
    );
    assert_eq!(
        adapter.validate_calls(),
        0,
        "policy denial must fail before any validate_scoped call"
    );
    assert_eq!(server.commit_engine().stage_mode(), StageMode::Validate);
    let tx_id = reply.result["tx_id"].as_u64().expect("tx_id");
    let tx = server.commit_engine().active_tx(tx_id).expect("open tx");
    assert!(tx.writes.contains_key("sym_a"));
    assert!(!tx.writes.contains_key("sym_secret"));
    assert!(!tx.writes.contains_key("sym_b"));
}

#[test]
fn single_sgp_staging_defers_by_default_and_honors_explicit_validate_and_direct_mcp() {
    let (mut server, mut store, adapter) = boot_repo();

    // Single SGP edit (default): 0 validate_scoped calls.
    let s1 = run_sgp(
        &mut server,
        &mut store,
        &adapter,
        json!({ "steps": [{ "op": "edit", "target": "sym_a", "body": "fn alpha() { 10 }" }] }),
    );
    assert!(s1.ok, "{}", s1.result);
    let tx_id = s1.result["tx_id"].as_u64().expect("tx_id");
    assert_eq!(adapter.validate_calls(), 0);
    assert_eq!(server.commit_engine().stage_mode(), StageMode::Validate);

    // Single SGP edit with explicit `validate: true`: 1 validate_scoped call.
    let s2 = run_sgp(
        &mut server,
        &mut store,
        &adapter,
        json!({
            "tx": { "tx_id": tx_id },
            "steps": [{ "op": "edit", "target": "sym_b", "body": "fn beta() { 20 }", "validate": true }]
        }),
    );
    assert!(s2.ok, "{}", s2.result);
    assert_eq!(adapter.validate_calls(), 1);
    assert_eq!(server.commit_engine().stage_mode(), StageMode::Validate);

    // Direct MCP `write_symbol` with default (omitted `validate`): still validates (backward compat).
    adapter.reset();
    let direct_default = server.handle(
        &mut store,
        &adapter,
        &ToolRequest {
            session_id: "direct".into(),
            tool: "write_symbol".into(),
            params: json!({
                "tx_id": tx_id,
                "symbol_id": "sym_c",
                "body": "fn gamma() { 30 }"
            }),
        },
    );
    assert!(direct_default.ok, "{}", direct_default.result);
    assert_eq!(adapter.validate_calls(), 1);

    // Direct MCP `write_symbol` with explicit `validate: false`: 0 validate_scoped calls.
    adapter.reset();
    let direct_deferred = server.handle(
        &mut store,
        &adapter,
        &ToolRequest {
            session_id: "direct".into(),
            tool: "write_symbol".into(),
            params: json!({
                "tx_id": tx_id,
                "symbol_id": "sym_d",
                "body": "fn delta() { 40 }",
                "validate": false
            }),
        },
    );
    assert!(direct_deferred.ok, "{}", direct_deferred.result);
    assert_eq!(adapter.validate_calls(), 0);
    assert_eq!(server.commit_engine().stage_mode(), StageMode::Validate);
}

#[test]
fn validate_true_surfaces_head_diagnostics_on_stale_tx() {
    let (mut mcp, mut store, adapter) = boot_repo();

    // Agent A opens tx_1 at C1 with a deferred edit on `sym_a`.
    let open = run_sgp(
        &mut mcp,
        &mut store,
        &adapter,
        json!({
            "tx": { "ref": "main" },
            "steps": [
                { "op": "edit", "target": "sym_a", "body": "fn alpha() { 10 }" }
            ]
        }),
    );
    assert!(open.ok, "open failed: {}", open.result);
    let tx_id = open.result["tx_id"].as_u64().expect("tx_id");
    assert_eq!(adapter.validate_calls(), 0);

    // Agent B concurrently commits C2 deleting `sym_del` (`obsolete`).
    let delete_sym = run_sgp(
        &mut mcp,
        &mut store,
        &adapter,
        json!({
            "tx": { "ref": "main" },
            "steps": [
                { "op": "delete", "target": "sym_del" },
                { "op": "commit", "message": "remove obsolete" }
            ]
        }),
    );
    assert!(
        delete_sym.ok,
        "concurrent delete failed: {}",
        delete_sym.result
    );
    adapter.reset();

    // Agent A now edits `sym_a` to require `sym_del` with `validate: true` on the stale tx.
    // `tx.base` (C1) still has `sym_del` so `advisory_diagnostics` is empty, while HEAD (C2)
    // deleted `sym_del`, so `head_diagnostics` and `base_stale` MUST be surfaced.
    let res = run_sgp(
        &mut mcp,
        &mut store,
        &adapter,
        json!({
            "tx": { "tx_id": tx_id, "validate": true },
            "steps": [
                { "op": "edit", "target": "sym_a", "body": "fn alpha() { NEED:obsolete }" }
            ]
        }),
    );
    assert!(res.ok, "validate:true stale tx failed: {}", res.result);
    assert_eq!(res.result["validated"], json!(true));
    assert_eq!(res.result["would_commit"], json!(false));
    assert_eq!(res.result["base_stale"], json!(true));
    assert_eq!(res.result["advisory_diagnostics"], json!([]));
    let head_diags = res.result["head_diagnostics"]
        .as_array()
        .expect("head_diagnostics must be surfaced when stale HEAD fails");
    assert!(
        !head_diags.is_empty(),
        "expected non-empty head_diagnostics, got: {}",
        res.result
    );
    assert!(
        head_diags
            .iter()
            .any(|d| d["message"].as_str().unwrap_or("").contains("sym_del")),
        "expected diagnostic mentioning sym_del, got: {head_diags:?}"
    );
}
