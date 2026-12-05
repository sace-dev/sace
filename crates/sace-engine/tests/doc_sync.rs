//! Doc sync on `write_symbol` / `create_symbol`: whenever an adapter re-extracts a symbol's doc
//! comment from its new body (`LanguageAdapter::analyze_symbol_with_doc` returns `doc: Some(..)`),
//! `CommitEngine` stores it in `SymbolVersion::doc` BEFORE rehashing, so the committed version
//! and the BM25 doc column match the body immediately (no re-import needed). Exercised directly
//! and through the polyglot `RouterAdapter` (the production `sace-sgp` path).

#![allow(
    clippy::expect_used,
    reason = "integration-test helpers: a failed setup step IS a test failure"
)]

use sace_engine::{
    CommitEngine, CompatClass, LanguageAdapter, MemoryStore, ObjectStore, RouterAdapter,
    SearchFilter, SoundnessMode, SymbolAnalysis,
};
use sace_model::{
    Container, ContainerId, Contract, DependencyEdge, Diagnostic, ProjectedContainer, Snapshot,
    SymbolId, SymbolVersion,
};
use std::collections::{BTreeMap, BTreeSet};

const LANG: &str = "doclang";
const CTR: &str = "ctr_docs";

/// `///` lines of a body are its doc; every other line is its contract surface (so a doc-only
/// edit never moves the face, exactly like the real Rust / TS / Python adapters).
fn split_body(body: &str) -> (String, String) {
    let mut doc = Vec::new();
    let mut code = Vec::new();
    for line in body.lines() {
        if let Some(d) = line.trim_start().strip_prefix("///") {
            doc.push(d.trim());
        } else {
            code.push(line);
        }
    }
    (doc.join("\n"), code.join("\n"))
}

/// Minimal body-derived adapter. `reports_doc = false` models an adapter that predates doc sync
/// (default `analyze_symbol_with_doc`, `doc: None`): the stored doc must then be kept.
#[derive(Debug)]
struct DocAdapter {
    reports_doc: bool,
}

impl LanguageAdapter for DocAdapter {
    fn language(&self) -> &str {
        LANG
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
            CompatClass::Breaking
        }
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
        let ctr = snapshot
            .containers
            .get(container_id)
            .ok_or("no container")?;
        let mut files = BTreeMap::new();
        files.insert(ctr.path_meta.clone(), String::new());
        Ok(ProjectedContainer {
            files,
            maps: BTreeMap::new(),
        })
    }
    fn analyze_symbol(
        &self,
        _overlay_snapshot: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<(BTreeSet<DependencyEdge>, Contract), String> {
        let (_, code) = split_body(&symbol.body);
        Ok((symbol.refs.clone(), Contract::new(LANG, code)))
    }
    fn analyze_symbol_with_doc(
        &self,
        overlay_snapshot: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<SymbolAnalysis, String> {
        let (refs, contract) = self.analyze_symbol(overlay_snapshot, symbol)?;
        let doc = self.reports_doc.then(|| split_body(&symbol.body).0);
        Ok(SymbolAnalysis {
            refs,
            contract,
            doc,
        })
    }
}

fn symbol(id: &str, body: &str, doc: &str) -> SymbolVersion {
    let (_, code) = split_body(body);
    let mut sv = SymbolVersion {
        symbol_id: id.into(),
        alive: true,
        language: LANG.into(),
        kind: "function".into(),
        display_name: id.into(),
        namespace: "value".into(),
        container_id: CTR.into(),
        parent_id: None,
        visibility: "exported".into(),
        body: body.into(),
        doc: doc.into(),
        contract: Contract::new(LANG, code),
        refs: BTreeSet::new(),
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

/// One container holding `alpha` with an imported (in-sync) doc.
fn root_store() -> MemoryStore {
    let body = "/// Computes the alpha checksum.\nfn alpha() {}";
    let mut syms = BTreeMap::new();
    syms.insert(
        "alpha".to_string(),
        symbol("alpha", body, "Computes the alpha checksum."),
    );
    let mut ctrs = BTreeMap::new();
    ctrs.insert(
        CTR.to_string(),
        Container::new(CTR, LANG, "module", "src/docs.dl", false),
    );
    MemoryStore::init_with_root(Snapshot::from_maps(syms, ctrs), "main").0
}

fn head_snapshot_id(store: &MemoryStore) -> String {
    let cid = store.get_ref("main").expect("main ref");
    store.get_commit(&cid).expect("head commit").snapshot_id
}

fn head_symbol(store: &MemoryStore, id: &str) -> SymbolVersion {
    store
        .get_symbol_in_snapshot(&head_snapshot_id(store), id)
        .expect("symbol lookup")
        .expect("symbol is live at HEAD")
}

/// Symbol ids of the BM25 (`search_symbols mode=semantic`) hits for `query` at HEAD.
fn bm25_ids(store: &MemoryStore, query: &str) -> Vec<String> {
    store
        .search_symbols_bm25_in_snapshot(&head_snapshot_id(store), query, &SearchFilter::new(10))
        .expect("bm25 search")
        .into_iter()
        .map(|h| h.symbol.symbol_id)
        .collect()
}

/// Stage `alpha` with `body` (a `write_symbol`) and commit it.
fn write_alpha(store: &mut MemoryStore, adapter: &dyn LanguageAdapter, body: &str) {
    let mut engine = CommitEngine::new(2);
    let tx = engine.begin_tx(store, "agent", "main").expect("begin_tx");
    let mut next = head_symbol(store, "alpha");
    next.body = body.into();
    engine
        .stage_write(&*store, adapter, tx, next, BTreeSet::new())
        .expect("stage_write");
    engine.commit(store, adapter, tx).expect("commit");
}

fn adapters() -> Vec<(&'static str, Box<dyn LanguageAdapter>)> {
    let direct: Box<dyn LanguageAdapter> = Box::new(DocAdapter { reports_doc: true });
    let router: Box<dyn LanguageAdapter> =
        Box::new(RouterAdapter::new().with(LANG, Box::new(DocAdapter { reports_doc: true })));
    vec![("direct", direct), ("router", router)]
}

#[test]
fn write_symbol_adding_editing_and_removing_a_doc_comment_resyncs_doc_and_bm25() {
    for (via, adapter) in adapters() {
        let adapter = adapter.as_ref();
        let mut store = root_store();
        assert_eq!(
            bm25_ids(&store, "checksum"),
            vec!["alpha"],
            "{via}: imported doc"
        );

        // Edit the doc comment (body + doc change, contract unchanged).
        write_alpha(
            &mut store,
            adapter,
            "/// Hashes zebrafish telemetry frames.\nfn alpha() {}",
        );
        let sv = head_symbol(&store, "alpha");
        assert_eq!(
            sv.doc, "Hashes zebrafish telemetry frames.",
            "{via}: edited doc"
        );
        let mut rehashed = sv.clone();
        rehashed.rehash();
        assert_eq!(
            rehashed.version_hash, sv.version_hash,
            "{via}: hash covers doc"
        );
        assert_eq!(
            bm25_ids(&store, "zebrafish"),
            vec!["alpha"],
            "{via}: new doc term"
        );
        assert!(
            bm25_ids(&store, "checksum").is_empty(),
            "{via}: stale doc term"
        );

        // Remove the doc comment: `Some("")` clears it.
        write_alpha(&mut store, adapter, "fn alpha() {}");
        assert_eq!(head_symbol(&store, "alpha").doc, "", "{via}: removed doc");
        assert!(
            bm25_ids(&store, "zebrafish").is_empty(),
            "{via}: removed doc term"
        );

        // Add a multi-line doc comment back.
        write_alpha(
            &mut store,
            adapter,
            "/// Validates quokka manifests.\n/// Second line.\nfn alpha() {}",
        );
        assert_eq!(
            head_symbol(&store, "alpha").doc,
            "Validates quokka manifests.\nSecond line.",
            "{via}: added doc"
        );
        assert_eq!(
            bm25_ids(&store, "quokka"),
            vec!["alpha"],
            "{via}: added doc term"
        );
    }
}

#[test]
fn doc_edit_then_revert_in_one_tx_restores_base_doc() {
    for (via, adapter) in adapters() {
        let adapter = adapter.as_ref();
        let mut store = root_store();
        let base = head_symbol(&store, "alpha");
        let mut engine = CommitEngine::new(2);
        let tx = engine
            .begin_tx(&mut store, "agent", "main")
            .expect("begin_tx");

        let mut edited = base.clone();
        edited.body = "/// Hashes zebrafish telemetry frames.\nfn alpha() {}".into();
        engine
            .stage_write(&store, adapter, tx, edited, BTreeSet::new())
            .expect("stage edit");
        let staged = engine.active_tx(tx).expect("tx").writes["alpha"].clone();
        assert_eq!(staged.doc, "Hashes zebrafish telemetry frames.", "{via}");

        // Revert the body only (the staged copy still carries the edited doc).
        let mut reverted = staged;
        reverted.body.clone_from(&base.body);
        engine
            .stage_write(&store, adapter, tx, reverted, BTreeSet::new())
            .expect("stage revert");
        let staged = &engine.active_tx(tx).expect("tx").writes["alpha"];
        assert_eq!(staged.doc, base.doc, "{via}: reverted doc");
        assert_eq!(
            staged.version_hash, base.version_hash,
            "{via}: reverted version"
        );
    }
}

#[test]
fn create_symbol_stores_the_body_doc_and_is_bm25_searchable() {
    for (via, adapter) in adapters() {
        let adapter = adapter.as_ref();
        let mut store = root_store();
        let mut engine = CommitEngine::new(2);
        let tx = engine
            .begin_tx(&mut store, "agent", "main")
            .expect("begin_tx");
        // `create_symbol` without a parsed doc (doc empty): analysis fills it from the body.
        let mut beta = symbol("beta", "/// Reconciles narwhal ledgers.\nfn beta() {}", "");
        beta.order_rank = 2;
        engine
            .stage_create_symbol(&store, adapter, tx, beta, None)
            .expect("stage_create_symbol");
        engine.commit(&mut store, adapter, tx).expect("commit");
        assert_eq!(
            head_symbol(&store, "beta").doc,
            "Reconciles narwhal ledgers.",
            "{via}"
        );
        assert_eq!(
            bm25_ids(&store, "narwhal"),
            vec!["beta"],
            "{via}: created doc term"
        );
    }
}

#[test]
fn adapter_without_doc_support_keeps_the_stored_doc() {
    let adapter = DocAdapter { reports_doc: false };
    let mut store = root_store();
    write_alpha(
        &mut store,
        &adapter,
        "/// Hashes zebrafish frames.\nfn alpha() {}",
    );
    let sv = head_symbol(&store, "alpha");
    assert_eq!(sv.body, "/// Hashes zebrafish frames.\nfn alpha() {}");
    assert_eq!(
        sv.doc, "Computes the alpha checksum.",
        "doc: None keeps stored doc"
    );
}
