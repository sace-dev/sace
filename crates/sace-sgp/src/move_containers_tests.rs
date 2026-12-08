use crate::{SgpServer, ToolRequest};
use sace_engine::{
    CommitEngine, CompatClass, ContainerMoveRequest, ContainerRename, FileRewrite, LanguageAdapter,
    MemoryStore, MovePlan, RouterAdapter, SoundnessMode, StoreError, SymbolRewrite,
};
use sace_model::{
    Container, ContainerId, Contract, DependencyEdge, Diagnostic, EdgeKind, ProjectedContainer,
    Snapshot, SymbolId, SymbolVersion,
};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

struct SpyStore<'a> {
    inner: &'a MemoryStore,
    closure_loads: AtomicUsize,
    /// The most containers any one `get_container_slice` materialized.
    widest_slice: AtomicUsize,
    /// How many times one container's symbols were read.
    member_reads: AtomicUsize,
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
    fn get_container_slice(&self, id: &str, ids: &BTreeSet<String>) -> Result<Snapshot, StoreError> {
        self.widest_slice.fetch_max(ids.len(), Ordering::Relaxed); self.inner.get_container_slice(id, ids)
    }
    fn container_members_in_snapshot(&self, id: &str, cid: &str) -> Result<Vec<SymbolVersion>, StoreError> {
        self.member_reads.fetch_add(1, Ordering::Relaxed); self.inner.container_members_in_snapshot(id, cid)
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
            widest_slice: AtomicUsize::new(0),
            member_reads: AtomicUsize::new(0),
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

/// Records which symbols the move planner was handed, and rewrites the two importers.
struct PlanSpy(Mutex<(usize, BTreeSet<SymbolId>)>);

impl LanguageAdapter for PlanSpy {
    fn language(&self) -> &'static str {
        "alpha"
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
    fn classify_compat(&self, _: &Contract, _: &Contract) -> CompatClass {
        CompatClass::Identical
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
        snapshot: &Snapshot,
        moves: &[ContainerMoveRequest],
    ) -> Result<MovePlan, String> {
        *self.0.lock().map_err(|e| e.to_string())? = (
            snapshot.containers.len(),
            snapshot.symbols.keys().cloned().collect(),
        );
        let file_rewrites =
            [("src/graph.alpha", "s_graph"), ("src/text.alpha", "s_text")].map(|(path, id)| {
                FileRewrite {
                    path: path.into(),
                    external_imports: None,
                    symbol_rewrites: vec![SymbolRewrite {
                        symbol_id: id.into(),
                        body: format!("rewritten {id}"),
                    }],
                }
            });
        Ok(MovePlan {
            container_renames: vec![ContainerRename {
                from_path: moves[0].from_path.clone(),
                to_path: moves[0].to_path.clone(),
                ..ContainerRename::default()
            }],
            file_rewrites: file_rewrites.into(),
            ..MovePlan::default()
        })
    }
}

/// A move in a repository of thousands of files loaded every symbol of the language (496k
/// symbols, 1.5 GB). It must load only the moved file, its graph importers and the files that
/// name it, while the planner still sees every path.
#[test]
fn a_large_repository_move_loads_only_the_moved_file_and_its_importers() {
    const UNRELATED: usize = 1_500;
    let (mut syms, mut ctrs) = (BTreeMap::new(), BTreeMap::new());
    let mut add = |name: &str, body: &str, uses: Option<&str>| {
        let (cid, id) = (format!("ctr_{name}"), format!("s_{name}"));
        let mut symbol = sym(&id, "alpha", &cid, 1);
        symbol.body = body.into();
        symbol.refs.extend(uses.map(|to| DependencyEdge {
            to: to.into(),
            kind: EdgeKind::Calls,
        }));
        symbol.rehash();
        let path = format!("src/{name}.alpha");
        let mut container = Container::new(cid.clone(), "alpha", "module", path, false);
        container.members.push(id.clone());
        container.rehash();
        syms.insert(id, symbol);
        ctrs.insert(cid, container);
    };
    add("target", "fn target() {}", None);
    add("graph", "calls it through an alias", Some("s_target"));
    add("text", "require('./target')", None);
    for n in 0..UNRELATED {
        add(&format!("unrelated_{n}"), "fn other() {}", None);
    }
    let (mut mem, _) = MemoryStore::init_with_root(Snapshot::from_maps(syms, ctrs), "main");
    let adapter = PlanSpy(Mutex::default());
    let mut server = SgpServer::new(3, 128);
    let begin = ToolRequest {
        session_id: "a".into(),
        tool: "begin_tx".into(),
        params: json!({}),
    };
    let tx = server.handle(&mut mem, &adapter, &begin).result["tx_id"].clone();
    let spy = SpyStore {
        inner: &mem,
        closure_loads: AtomicUsize::new(0),
        widest_slice: AtomicUsize::new(0),
        member_reads: AtomicUsize::new(0),
    };
    let params = json!({ "tx_id": tx, "moves": [{ "from_path": "src/target.alpha", "to_path": "src/moved/target.alpha" }] });
    let res = server
        .move_containers(&spy, &adapter, &params, false, &mut None)
        .expect("move_containers");

    assert_eq!(res["staged"], json!(true));
    let (containers, symbols) = adapter.0.lock().expect("plan input").clone();
    assert_eq!(containers, UNRELATED + 3, "the planner sees every path");
    assert_eq!(
        symbols,
        ["s_graph", "s_target", "s_text"]
            .map(String::from)
            .into_iter()
            .collect::<BTreeSet<_>>()
    );
    assert!(spy.widest_slice.load(Ordering::Relaxed) <= 3);

    // A directory move names many modules: one pass, one container at a time, finds their
    // importers without a repository grep per name.
    spy.member_reads.store(0, Ordering::Relaxed);
    let (head, snapshot) = mem.head_snapshot("main").expect("head");
    let slice = snapshot.containers.iter().collect();
    let names = BTreeSet::from(["target", "absent_a", "absent_b", "absent_c", "absent_d"]);
    let found = super::text_importers(&spy, &head.snapshot_id, &slice, &names, None).expect("scan");
    assert_eq!(
        found,
        BTreeSet::from(["ctr_target".to_owned(), "ctr_text".to_owned()])
    );
    assert_eq!(spy.member_reads.load(Ordering::Relaxed), UNRELATED + 3);
    assert!(spy.widest_slice.load(Ordering::Relaxed) <= 3);
}

#[test]
fn large_typescript_move_preserves_computed_specifier_warnings() {
    let (mut symbols, mut containers) = (BTreeMap::new(), BTreeMap::new());
    let mut add = |name: &str, body: String| {
        let id = format!("ctr_{name}");
        let mut container =
            Container::new(&id, "typescript", "module", format!("src/{name}.ts"), false);
        let mut symbol = sym(name, "typescript", &id, 1);
        symbol.body = body;
        symbol.rehash();
        container.members.push(name.into());
        container.rehash();
        symbols.insert(name.to_owned(), symbol);
        containers.insert(id, container);
    };
    add("target", "export function target() {}".into());
    add(
        "escaped",
        r"export function escaped(path: string) { return r\u0065quire(path); }".into(),
    );
    add(
        "loader",
        "export async function loader(path: string) { return import /* lazy */ (path); }".into(),
    );
    add(
        "resolver",
        "export function resolver(path: string) { return require.resolve(path); }".into(),
    );
    for n in 0..1_025 {
        add(
            &format!("unrelated_{n}"),
            format!("function unrelated_{n}() {{ return {{ important: 1 }}; }}"),
        );
    }
    let router = RouterAdapter::new().with(
        "typescript",
        Box::new(sace_adapter_ts::TsAdapter::default()),
    );
    let adapter = sace_adapter_md::MarkdownOverlay::new(
        Box::new(router),
        sace_adapter_md::MarkdownAdapter::new(),
    );
    let (mut mem, _) =
        MemoryStore::init_with_root(Snapshot::from_maps(symbols, containers), "main");
    let mut server = SgpServer::new(3, 128);
    let tx = server
        .handle(
            &mut mem,
            &adapter,
            &ToolRequest {
                session_id: "move-advisory".into(),
                tool: "begin_tx".into(),
                params: json!({}),
            },
        )
        .result["tx_id"]
        .clone();
    let spy = SpyStore {
        inner: &mem,
        closure_loads: AtomicUsize::new(0),
        widest_slice: AtomicUsize::new(0),
        member_reads: AtomicUsize::new(0),
    };
    let plan = server
        .move_containers(
            &spy,
            &adapter,
            &json!({"tx_id": tx, "moves": [{"from_path": "src/target.ts", "to_path": "src/new/target.ts"}]}),
            true,
            &mut None,
        )
        .expect("plan");
    let warnings = plan["plan"]["dynamic_string_warnings"]
        .as_array()
        .expect("warnings");
    let paths: Vec<_> = warnings.iter().filter_map(|w| w["path"].as_str()).collect();
    assert_eq!(
        paths,
        ["src/escaped.ts", "src/loader.ts", "src/resolver.ts"]
    );
    assert_eq!(spy.widest_slice.load(Ordering::Relaxed), 4);
}

/// An importer of a directory entry names the directory (or only `.` / `..`), not the file.
#[test]
fn directory_entry_files_are_referenced_by_their_directory() {
    assert_eq!(
        super::referenced_as("src/shared/index.ts"),
        (Some("shared"), Some("src/shared"))
    );
    assert_eq!(
        super::referenced_as("src/a/list.query.ts"),
        (Some("list.query"), None)
    );
    assert_eq!(super::referenced_as("types.d.ts"), (Some("types"), None));
    assert_eq!(super::referenced_as("index.ts"), (None, Some("")));
}
