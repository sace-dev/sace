use crate::{SgpServer, ToolRequest};
use sace_engine::{
    CommitEngine, CompatClass, ContainerMoveRequest, ContainerRename, FileRewrite, LanguageAdapter,
    MemoryStore, MovePlan, RouterAdapter, SoundnessMode, StoreError, SymbolRewrite,
};
use sace_model::{
    Container, ContainerId, Contract, Diagnostic, ProjectedContainer, Snapshot, SymbolId,
    SymbolVersion,
};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};

struct SpyStore<'a> {
    inner: &'a MemoryStore,
    closure_loads: AtomicUsize,
}

fn refuse_write(m: &str) -> StoreError {
    StoreError::Backend(format!("ro: {m}"))
}

sace_engine::delegate_object_store! {
    impl ObjectStore for SpyStore<'_> => |this| this.inner;
    refuse_writes => refuse_write;
    fn get_closure_snapshot(&self, id: &str, seeds: &BTreeSet<String>) -> Result<Snapshot, StoreError> {
        self.closure_loads.fetch_add(1, Ordering::Relaxed); self.inner.get_closure_snapshot(id, seeds)
    }
    fn unpin(&mut self, _pin: &str) {} fn gc_sweep(&mut self) -> usize { 0 }
}

struct MoveMock(&'static str);

impl LanguageAdapter for MoveMock {
    fn language(&self) -> &str {
        self.0
    }
    fn soundness_mode(&self) -> SoundnessMode {
        SoundnessMode::StaticSound
    }
    fn compute_derived_writes(
        &self,
        _: &Snapshot,
        _: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        BTreeMap::new()
    }
    fn classify_compat(&self, a: &Contract, b: &Contract) -> CompatClass {
        if a == b {
            CompatClass::Identical
        } else {
            CompatClass::Compatible
        }
    }
    fn impacted(&self, _: &Snapshot, _: &SymbolId) -> BTreeSet<SymbolId> {
        BTreeSet::new()
    }
    fn validate_scoped(&self, _: &Snapshot, _: &BTreeSet<SymbolId>) -> Result<(), Vec<Diagnostic>> {
        Ok(())
    }
    fn project_container(
        &self,
        _: &Snapshot,
        _: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        Err(String::new())
    }
    fn plan_move_containers(
        &self,
        _: &Snapshot,
        moves: &[ContainerMoveRequest],
    ) -> Result<MovePlan, String> {
        let to = moves[0].to_path.clone();
        let mut file_rewrites = Vec::new();
        let mut n = 0usize;
        for f in 0..20 {
            let count = if f < 10 { 3 } else { 2 };
            let rewrites = (0..count)
                .map(|k| {
                    n += 1;
                    SymbolRewrite {
                        symbol_id: format!("s_{f}_{k}"),
                        body: format!("use {to} #{n}"),
                    }
                })
                .collect();
            file_rewrites.push(FileRewrite {
                path: format!("src/f_{f}.alpha"),
                external_imports: Some(vec![format!("import {to}")]),
                symbol_rewrites: rewrites,
            });
        }
        Ok(MovePlan {
            container_renames: vec![ContainerRename {
                from_path: moves[0].from_path.clone(),
                to_path: to,
                ..ContainerRename::default()
            }],
            file_rewrites,
            ..MovePlan::default()
        })
    }
}

fn sym(id: &str, lang: &str, cid: &str, rank: u64) -> SymbolVersion {
    let mut sv = SymbolVersion {
        symbol_id: id.into(),
        alive: true,
        language: lang.into(),
        kind: "function".into(),
        display_name: id.into(),
        namespace: "value".into(),
        container_id: cid.into(),
        parent_id: None,
        visibility: "pub".into(),
        body: format!("fn {id}() {{}}"),
        doc: String::new(),
        contract: Contract::new(lang, id),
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

fn build_snapshot() -> Snapshot {
    let (mut syms, mut ctrs) = (BTreeMap::new(), BTreeMap::new());
    let mut add = |cid: &str, lang: &str, path: &str, ids: &[String]| {
        let mut c = Container::new(cid, lang, "module", path, false);
        for (i, id) in ids.iter().enumerate() {
            c.members.push(id.clone());
            syms.insert(id.clone(), sym(id, lang, cid, i as u64 + 1));
        }
        c.rehash();
        ctrs.insert(cid.to_string(), c);
    };
    add(
        "ctr_target",
        "alpha",
        "src/target.alpha",
        &["s_target".into()],
    );
    for f in 0..20 {
        let ids: Vec<String> = (0..3).map(|k| format!("s_{f}_{k}")).collect();
        add(
            &format!("ctr_f_{f}"),
            "alpha",
            &format!("src/f_{f}.alpha"),
            &ids,
        );
    }
    for u in 0..60 {
        add(
            &format!("ctr_unrel_{u}"),
            "alpha",
            &format!("src/u_{u}.alpha"),
            &[format!("su_{u}")],
        );
    }
    add("ctr_beta", "beta", "other/b.beta", &["sb_0".into()]);
    Snapshot::from_maps(syms, ctrs)
}

#[test]
fn gate2_50_rewrite_move_across_20_files_meets_complexity_bounds() {
    let router = RouterAdapter::new()
        .with("alpha", Box::new(MoveMock("alpha")))
        .with("beta", Box::new(MoveMock("beta")));
    for validate in [false, true] {
        let (mut mem, _) = MemoryStore::init_with_root(build_snapshot(), "main");
        let mut server = SgpServer::new(3, 128);
        let tx = server
            .handle(
                &mut mem,
                &router,
                &ToolRequest {
                    session_id: "a".into(),
                    tool: "begin_tx".into(),
                    params: json!({}),
                },
            )
            .result["tx_id"]
            .as_u64()
            .expect("tx");
        let spy = SpyStore {
            inner: &mem,
            closure_loads: AtomicUsize::new(0),
        };
        CommitEngine::reset_stage_metrics();
        router.reset_derived_write_passes();
        let res = server.move_containers(&spy, &router, &json!({ "tx_id": tx, "moves": [{ "from_path": "src/target.alpha", "to_path": "src/moved/target.alpha" }], "validate": validate }), false, &mut None).expect("move_containers");
        assert_eq!(res["staged"], json!(true));
        assert!(
            spy.closure_loads.load(Ordering::Relaxed) <= 2,
            "db_closure_loads exceeded 2 (validate={validate})"
        );
        assert!(CommitEngine::stage_db_closure_loads() <= 2);
        assert!(
            router.derived_write_passes() <= 1,
            "derived_write_passes exceeded 1 (validate={validate})"
        );
        assert!(CommitEngine::stage_derived_write_passes() <= 1);
        let commit = server.handle(
            &mut mem,
            &router,
            &ToolRequest {
                session_id: "a".into(),
                tool: "commit".into(),
                params: json!({ "tx_id": tx }),
            },
        );
        assert!(commit.ok, "commit failed: {}", commit.result);
    }
}
