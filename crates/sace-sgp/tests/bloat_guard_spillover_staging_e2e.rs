//! `min_spillover_lines` is a commit-time guardrail: a file created header-first (and filled in
//! over several staging calls) is not refused while it is still half-populated, but a tiny
//! spillover next to a near-cap sibling is still refused at `commit` / `preview_tx`. The policy
//! also sets `deny_*` rules, which make every staging call run the repository policy.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration test helpers abort on setup failure by design"
)]

use sace_engine::{
    CompatClass, LanguageAdapter, MemoryStore, ObjectStore, SoundnessMode, SymbolAnalysis,
};
use sace_model::{
    Container, ContainerId, Contract, Diagnostic, ProjectedContainer, Snapshot, SymbolId,
    SymbolVersion,
};
use sace_sgp::{SgpServer, ToolRequest};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

const SPILL_POLICY: &str = r#"
[policy]
enforcement = "error"
deny_delete_symbol_kinds = ["test"]
deny_test_weakening = true
duplicate_helpers = false
orphan_symbols = false
max_container_lines = 20
min_spillover_lines = 8
"#;

struct SpillAdapter;

impl LanguageAdapter for SpillAdapter {
    fn language(&self) -> &'static str {
        "generic"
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

    fn classify_compat(&self, _old: &Contract, _new: &Contract) -> CompatClass {
        CompatClass::Compatible
    }

    fn impacted(&self, _snapshot: &Snapshot, _target: &SymbolId) -> BTreeSet<SymbolId> {
        BTreeSet::new()
    }

    fn validate_scoped(
        &self,
        _overlay_snapshot: &Snapshot,
        _to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        Ok(())
    }

    fn project_container(
        &self,
        snapshot: &Snapshot,
        container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        let container = snapshot
            .containers
            .get(container_id)
            .ok_or_else(|| format!("missing container {container_id}"))?;
        let mut text = container.external_imports.join("\n");
        for sid in &container.members {
            if let Some(sv) = snapshot.symbols.get(sid).filter(|sv| sv.alive) {
                text.push('\n');
                text.push_str(&sv.body);
            }
        }
        text.push('\n');
        Ok(ProjectedContainer {
            files: BTreeMap::from([(container.path_meta.clone(), text)]),
            maps: BTreeMap::new(),
        })
    }

    fn analyze_symbol_with_doc(
        &self,
        _snapshot: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<SymbolAnalysis, String> {
        Ok(SymbolAnalysis {
            refs: symbol.refs.clone(),
            contract: Contract::new("generic", &symbol.display_name),
            doc: None,
        })
    }
}

fn spill_symbol(id: &str, container_id: &str, language: &str, body: &str) -> SymbolVersion {
    let mut sv = SymbolVersion {
        symbol_id: id.into(),
        alive: true,
        language: language.into(),
        kind: "fn".into(),
        display_name: id.trim_start_matches("sym_").into(),
        namespace: "value".into(),
        container_id: container_id.into(),
        parent_id: None,
        visibility: "public".into(),
        body: body.into(),
        doc: String::new(),
        contract: Contract::new(language, id),
        refs: BTreeSet::new(),
        order_rank: 0,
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

fn spill_container(id: &str, language: &str, path: &str, member: &str) -> Container {
    let mut c = Container::new(id, language, "module", path, false);
    c.members = vec![member.to_owned()];
    c.rehash();
    c
}

fn spill_lines(n: usize) -> String {
    (0..n)
        .map(|i| format!("let v{i} = {i};"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// `main`: the policy plus an 18-line `src/gen/big.rs` (cap 20, near-cap 17).
fn spill_server() -> (MemoryStore, SgpServer) {
    let containers = [
        spill_container("ctr_sace_toml", "text", "sace.toml", "sym_sace_toml"),
        spill_container("ctr_big", "generic", "src/gen/big.rs", "sym_big"),
    ];
    let symbols = [
        spill_symbol("sym_sace_toml", "ctr_sace_toml", "text", SPILL_POLICY),
        spill_symbol("sym_big", "ctr_big", "generic", &spill_lines(18)),
    ];
    let snapshot = Snapshot::from_maps(
        symbols
            .into_iter()
            .map(|s| (s.symbol_id.clone(), s))
            .collect(),
        containers
            .into_iter()
            .map(|c| (c.container_id.clone(), c))
            .collect(),
    );
    let (store, _root) = MemoryStore::init_with_root(snapshot, "main");
    (store, SgpServer::new(1, 32))
}

fn spill_call(
    server: &mut SgpServer,
    store: &mut dyn ObjectStore,
    tool: &str,
    params: Value,
) -> (bool, Value) {
    let resp = server.handle(
        store,
        &SpillAdapter,
        &ToolRequest {
            session_id: "agent-spill-staging".into(),
            tool: tool.into(),
            params,
        },
    );
    (resp.ok, resp.result)
}

#[test]
fn header_first_create_container_is_checked_for_min_spillover_lines_at_commit() {
    let (mut store, mut server) = spill_server();
    let (ok, begin) = spill_call(
        &mut server,
        &mut store,
        "begin_tx",
        json!({ "ref": "main", "agent_id": "agent-spill-staging" }),
    );
    assert!(ok, "{begin}");
    let tx_id = begin["tx_id"].as_u64().unwrap();

    // A 5-line header staged first: a half-populated file is not refused at staging time.
    let header: Vec<String> = (0..5).map(|i| format!("use crate::m{i};")).collect();
    let (ok, created) = spill_call(
        &mut server,
        &mut store,
        "create_container",
        json!({
            "tx_id": tx_id,
            "container_id": "ctr_spill",
            "language": "generic",
            "path": "src/gen/spill.rs",
            "external_imports": header
        }),
    );
    assert!(ok, "header-first create_container must stage: {created}");
    let (ok, staged) = spill_call(
        &mut server,
        &mut store,
        "create_symbol",
        json!({
            "tx_id": tx_id,
            "container_id": "ctr_spill",
            "display_name": "first_half",
            "kind": "fn",
            "visibility": "public",
            "body": "let a = 1;"
        }),
    );
    assert!(ok, "{staged}");

    // Still a 6-line spillover next to the 18/20 sibling: preview and commit refuse it.
    let (ok, preview) = spill_call(
        &mut server,
        &mut store,
        "preview_tx",
        json!({ "tx_id": tx_id }),
    );
    assert!(
        !ok || preview["would_commit"] == false,
        "preview must report the spillover: {preview}"
    );
    let (ok, refused) = spill_call(
        &mut server,
        &mut store,
        "commit",
        json!({ "tx_id": tx_id, "message": "tiny spillover" }),
    );
    assert!(!ok, "expected micro-spillover denial: {refused}");
    assert_eq!(refused["policy_violation"]["code"], "min_spillover_lines");

    // Completing the file past min_spillover_lines lands it.
    let (ok, filled) = spill_call(
        &mut server,
        &mut store,
        "create_symbol",
        json!({
            "tx_id": tx_id,
            "container_id": "ctr_spill",
            "display_name": "second_half",
            "kind": "fn",
            "visibility": "public",
            "body": spill_lines(4)
        }),
    );
    assert!(ok, "{filled}");
    let (ok, landed) = spill_call(
        &mut server,
        &mut store,
        "commit",
        json!({ "tx_id": tx_id, "message": "complete file" }),
    );
    assert!(ok, "a complete 10-line file must commit: {landed}");
}
