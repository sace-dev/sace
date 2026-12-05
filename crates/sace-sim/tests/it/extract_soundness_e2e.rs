//! Soundness of `write_symbol` / `replace_in_symbol` re-extraction (Workstream A).
//!
//! The hole: a staged body edit used to keep the symbol's previous `refs` and `contract`. Phase 2's
//! outgoing-dependency guard and every reverse-impact query read those STORED fields, so a
//! brand-new call added inside an existing symbol was invisible to the staleness guards, and a
//! signature change made without passing `contract_surface` did not change the public face: a
//! broken commit could land on `main` (`models/extract.qnt`, `proofs/SACE/Extract.lean`).
//!
//! Every scenario runs twice: with the real re-extracting `CommitEngine::stage_write`, and with an
//! ablated adapter whose `analyze_symbol` hands back the stale stored refs and/or contract. The
//! ablated runs are negative controls: they MUST land an unsound commit, proving each test can see
//! the hole it guards against.
//!
//! 1. DST: seeded simulation (64 seeds x {`MemoryStore`, `SqliteStore`}) where agents add brand-new
//!    calls inside existing symbols while others change callee signatures without updating the
//!    stored contract. Oracle: every ref's HEAD is valid under body-derived semantics.
//! 2. TypeScript (`tsgo`) through `sace-sgp`: `orderTotal` gains a new `calculateTax(100, 0.08)` call
//!    while `calculateTax(number, number)` becomes `calculateTax(Money, number)` with no
//!    `contract_surface`. Both commit orders. Stale commit rejected with an exact
//!    `orderTotal:2` TS2322 diagnostic in the MCP `commit` reply; `main` stays clean.
//! 3. Python (`adapters/py`) through `sace-sgp`: the same scenario with an arity-changing
//!    signature (`calculate_tax(amount, rate)` -> `calculate_tax(amount, rate, region)`).
//!
//! Requires `adapters/ts` to be built (`npm ci && npm run build` inside `adapters/ts`) and `python3`.

use sace_adapter_stdio::StdioAdapter;
use sace_engine::{
    CommitEngine, CommitError, CompatClass, LanguageAdapter, MemoryStore, ObjectStore,
    SoundnessMode,
};
use sace_model::{
    Container, ContainerId, Contract, DependencyEdge, Diagnostic, EdgeKind, ProjectedContainer,
    Snapshot, SymbolId, SymbolVersion,
};
use sace_sgp::SgpServer;
use sace_sim::SplitMix64;
use sace_store_sqlite::SqliteStore;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

// ─────────────────────────────────────────────────────────────────────────────────────────────
// Ablation: which half of the re-extraction is switched off (negative controls)
// ─────────────────────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Extraction {
    /// The real protocol: refs AND contract re-extracted on every staged body edit.
    Full,
    /// Planted bug `bugSkipRefExtract`: keep the stale stored `refs`.
    SkipRefs,
    /// Planted bug `bugSkipContractExtract`: keep the stale stored `contract`.
    SkipContract,
}

/// Wraps a real adapter and, when ablated, replaces part of `analyze_symbol`'s answer with the
/// symbol's stale stored value. Everything else is delegated untouched.
struct Ablated<A: LanguageAdapter> {
    inner: A,
    mode: Extraction,
}

impl<A: LanguageAdapter> LanguageAdapter for Ablated<A> {
    fn language(&self) -> &str {
        self.inner.language()
    }
    fn soundness_mode(&self) -> SoundnessMode {
        self.inner.soundness_mode()
    }
    fn compute_derived_writes(
        &self,
        snapshot: &Snapshot,
        writes: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        self.inner.compute_derived_writes(snapshot, writes)
    }
    fn classify_compat(&self, old: &Contract, new: &Contract) -> CompatClass {
        self.inner.classify_compat(old, new)
    }
    fn impacted(&self, snapshot: &Snapshot, target: &SymbolId) -> BTreeSet<SymbolId> {
        self.inner.impacted(snapshot, target)
    }
    fn validate_scoped(
        &self,
        overlay_snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        self.inner.validate_scoped(overlay_snapshot, to_check)
    }
    fn project_container(
        &self,
        snapshot: &Snapshot,
        container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        self.inner.project_container(snapshot, container_id)
    }
    fn analyze_symbol(
        &self,
        overlay_snapshot: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<(BTreeSet<DependencyEdge>, Contract), String> {
        let (refs, contract) = self.inner.analyze_symbol(overlay_snapshot, symbol)?;
        Ok(match self.mode {
            Extraction::Full => (refs, contract),
            Extraction::SkipRefs => (symbol.refs.clone(), contract),
            Extraction::SkipContract => (refs, symbol.contract.clone()),
        })
    }
}

// ─────────────────────────────────────────────────────────────────────────────────────────────
// 1. DST — body-derived mock language
// ─────────────────────────────────────────────────────────────────────────────────────────────

/// A mock language whose refs AND contract are functions of the body (like TS / Python):
/// `{"sig": <own signature>, "calls": {<callee>: <signature it was written against>}}`.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct ExtBody {
    sig: String,
    calls: BTreeMap<SymbolId, String>,
}

impl ExtBody {
    fn decode(s: &str) -> Self {
        serde_json::from_str(s).unwrap_or_default()
    }
    fn encode(&self) -> String {
        serde_json::to_string(self).unwrap()
    }
}

/// Body-derived mock adapter. Validation reads only BODIES (a real type checker compiles the callee's
/// source, not SACE's stored contract); `impacted` reads the STORED refs (exactly what the real
/// adapters and the `SQLite` reverse-edge index do). `extract = false` is the pre-fix behaviour.
struct ExtAdapter {
    extract: Extraction,
}

impl ExtAdapter {
    fn contract_of(body: &ExtBody) -> Contract {
        Contract::new("ext", body.sig.clone())
    }
    fn refs_of(body: &ExtBody) -> BTreeSet<DependencyEdge> {
        body.calls
            .keys()
            .map(|to| DependencyEdge {
                to: to.clone(),
                kind: EdgeKind::Calls,
            })
            .collect()
    }
    /// Whole-snapshot oracle computed purely from bodies (NEVER used by the protocol).
    fn oracle(snap: &Snapshot) -> Result<(), Vec<Diagnostic>> {
        let all: BTreeSet<SymbolId> = snap.live_symbols().map(|(id, _)| id.clone()).collect();
        Self::check_bodies(snap, &all)
    }
    fn check_bodies(snap: &Snapshot, to_check: &BTreeSet<SymbolId>) -> Result<(), Vec<Diagnostic>> {
        let mut diags = Vec::new();
        for sid in to_check {
            let Some(sv) = snap.symbols.get(sid).filter(|s| s.alive) else {
                continue;
            };
            for (callee, expected) in &ExtBody::decode(&sv.body).calls {
                let actual = snap
                    .symbols
                    .get(callee)
                    .filter(|c| c.alive)
                    .map(|c| ExtBody::decode(&c.body).sig);
                if actual.as_deref() != Some(expected.as_str()) {
                    diags.push(Diagnostic {
                        symbol_id: sid.clone(),
                        line: 1,
                        message: format!(
                            "call to `{callee}` expects sig {expected}, callee has {actual:?}"
                        ),
                        suggestion: None,
                    });
                }
            }
        }
        if diags.is_empty() { Ok(()) } else { Err(diags) }
    }
}

impl LanguageAdapter for ExtAdapter {
    fn language(&self) -> &'static str {
        "ext"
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
    fn impacted(&self, snapshot: &Snapshot, target: &SymbolId) -> BTreeSet<SymbolId> {
        snapshot
            .live_symbols()
            .filter(|(_, sv)| sv.resolved_deps().contains(target))
            .map(|(id, _)| id.clone())
            .collect()
    }
    fn validate_scoped(
        &self,
        overlay: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        Self::check_bodies(overlay, to_check)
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
        _overlay: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<(BTreeSet<DependencyEdge>, Contract), String> {
        let body = ExtBody::decode(&symbol.body);
        Ok(match self.extract {
            Extraction::Full => (Self::refs_of(&body), Self::contract_of(&body)),
            Extraction::SkipRefs => (symbol.refs.clone(), Self::contract_of(&body)),
            Extraction::SkipContract => (Self::refs_of(&body), symbol.contract.clone()),
        })
    }
}

fn ext_symbol(id: &str, ctr: &str, rank: u64, body: &ExtBody) -> SymbolVersion {
    let mut sv = SymbolVersion {
        symbol_id: id.into(),
        alive: true,
        language: "ext".into(),
        kind: "function".into(),
        display_name: id.into(),
        namespace: "value".into(),
        container_id: ctr.into(),
        parent_id: None,
        visibility: "exported".into(),
        body: body.encode(),
        doc: String::new(),
        contract: ExtAdapter::contract_of(body),
        refs: ExtAdapter::refs_of(body),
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

const CALLEES: [&str; 3] = ["f0", "f1", "f2"];
const CALLERS: [&str; 3] = ["g0", "g1", "g2"];

/// Initial, fully consistent snapshot: every caller calls `f0` against its current signature.
fn dst_root() -> Snapshot {
    let mut syms = BTreeMap::new();
    for (i, f) in CALLEES.iter().enumerate() {
        let body = ExtBody {
            sig: "v0".into(),
            calls: BTreeMap::new(),
        };
        syms.insert(f.to_string(), ext_symbol(f, "m1", i as u64 + 1, &body));
    }
    for (i, g) in CALLERS.iter().enumerate() {
        let mut calls = BTreeMap::new();
        calls.insert("f0".to_string(), "v0".to_string());
        let body = ExtBody {
            sig: "g".into(),
            calls,
        };
        syms.insert(g.to_string(), ext_symbol(g, "m2", i as u64 + 1, &body));
    }
    let mut ctrs = BTreeMap::new();
    ctrs.insert(
        "m1".into(),
        Container::new("m1", "ext", "module", "m1.ext", false),
    );
    ctrs.insert(
        "m2".into(),
        Container::new("m2", "ext", "module", "m2.ext", false),
    );
    Snapshot::from_maps(syms, ctrs)
}

fn head_of(store: &dyn ObjectStore, r: &str) -> Snapshot {
    let cid = store.get_ref(r).unwrap();
    let c = store.get_commit(&cid).unwrap();
    store.get_snapshot(&c.snapshot_id).unwrap()
}

#[derive(Debug, Default)]
struct DstStats {
    commits_landed: usize,
    new_call_commits_landed: usize,
    sig_change_commits_landed: usize,
    rejections: usize,
    /// First step at which `main` became unsound (`None` = sound for the whole run).
    unsound_at: Option<(usize, Vec<Diagnostic>)>,
}

/// One seeded run. Agents stage body-only edits: brand-new calls written against the callee's
/// signature at their base, signature changes (stored contract untouched, like an agent that never
/// passes `contract_surface`), and caller fixes for the callers the agent can see at its base.
fn run_extract_dst(
    seed: u64,
    steps: usize,
    store: &mut dyn ObjectStore,
    mode: Extraction,
) -> DstStats {
    let adapter = ExtAdapter { extract: mode };
    let mut rng = SplitMix64::new(seed);
    let mut engine = CommitEngine::new(2);
    let mut open: Vec<(u64, bool, bool)> = Vec::new(); // (tx, adds a new call, changes a signature)
    let mut stats = DstStats::default();

    for step in 0..steps {
        match rng.gen_range(8) {
            0 | 1 => {
                let tx = engine
                    .begin_tx(store, format!("agent-{}", rng.gen_range(4)), "main")
                    .unwrap();
                open.push((tx, false, false));
            }
            2 if !open.is_empty() => {
                // Add a BRAND-NEW call inside an existing caller (body edit only).
                let i = rng.gen_range(open.len());
                let tx = open[i].0;
                let base = store
                    .get_snapshot(&engine.active_tx(tx).unwrap().base_snapshot_id)
                    .unwrap();
                let staged = engine.active_tx(tx).unwrap().writes.clone();
                let g = CALLERS[rng.gen_range(CALLERS.len())];
                let f = CALLEES[rng.gen_range(CALLEES.len())];
                let cur = staged
                    .get(g)
                    .cloned()
                    .unwrap_or_else(|| base.symbols[g].clone());
                let mut body = ExtBody::decode(&cur.body);
                if body.calls.contains_key(f) {
                    continue;
                }
                // Written against the callee as this agent sees it (its staged copy or its base).
                let callee = staged.get(f).unwrap_or(&base.symbols[f]);
                body.calls
                    .insert(f.to_string(), ExtBody::decode(&callee.body).sig);
                let mut next = cur.clone();
                next.body = body.encode();
                if engine
                    .stage_write(&*store, &adapter, tx, next, BTreeSet::new())
                    .is_ok()
                {
                    open[i].1 = true;
                }
            }
            3 if !open.is_empty() => {
                // Change a callee's signature WITHOUT touching the stored contract, and fix the
                // callers this agent can see at its base (stored refs), sometimes forgetting one.
                let i = rng.gen_range(open.len());
                let tx = open[i].0;
                let base = store
                    .get_snapshot(&engine.active_tx(tx).unwrap().base_snapshot_id)
                    .unwrap();
                let staged = engine.active_tx(tx).unwrap().writes.clone();
                let f = CALLEES[rng.gen_range(CALLEES.len())];
                let cur = staged
                    .get(f)
                    .cloned()
                    .unwrap_or_else(|| base.symbols[f].clone());
                let new_sig = format!("v{}", step + 1);
                let mut body = ExtBody::decode(&cur.body);
                body.sig.clone_from(&new_sig);
                let mut next = cur.clone();
                next.body = body.encode();
                if engine
                    .stage_write(&*store, &adapter, tx, next, BTreeSet::new())
                    .is_err()
                {
                    continue;
                }
                open[i].2 = true;
                for g in CALLERS {
                    let gv = staged
                        .get(g)
                        .cloned()
                        .unwrap_or_else(|| base.symbols[g].clone());
                    if !gv.resolved_deps().contains(f) || rng.gen_range(4) == 0 {
                        continue;
                    }
                    let mut gb = ExtBody::decode(&gv.body);
                    gb.calls.insert(f.to_string(), new_sig.clone());
                    let mut gn = gv.clone();
                    gn.body = gb.encode();
                    let _ = engine.stage_write(&*store, &adapter, tx, gn, BTreeSet::new());
                }
            }
            4 if !open.is_empty() => {
                let (tx, adds, sig) = open.remove(rng.gen_range(open.len()));
                if engine.commit(store, &adapter, tx).is_ok() {
                    stats.commits_landed += 1;
                    stats.new_call_commits_landed += usize::from(adds);
                    stats.sig_change_commits_landed += usize::from(sig);
                } else {
                    // A rejected tx stays open (tx survival): this agent gives up on it.
                    engine.abort(store, tx).unwrap();
                    stats.rejections += 1;
                }
            }
            5 if !open.is_empty() => {
                let tx = open[rng.gen_range(open.len())].0;
                let _ = engine.rebase_tx(store, &adapter, tx);
            }
            6 if !open.is_empty() => {
                // Drop one existing call from a caller (its edge must disappear, not linger).
                let i = rng.gen_range(open.len());
                let tx = open[i].0;
                let base = store
                    .get_snapshot(&engine.active_tx(tx).unwrap().base_snapshot_id)
                    .unwrap();
                let staged = engine.active_tx(tx).unwrap().writes.clone();
                let g = CALLERS[rng.gen_range(CALLERS.len())];
                let cur = staged
                    .get(g)
                    .cloned()
                    .unwrap_or_else(|| base.symbols[g].clone());
                let mut body = ExtBody::decode(&cur.body);
                let Some(f) = body.calls.keys().next().cloned() else {
                    continue;
                };
                body.calls.remove(&f);
                let mut next = cur.clone();
                next.body = body.encode();
                let _ = engine.stage_write(&*store, &adapter, tx, next, BTreeSet::new());
            }
            7 if !open.is_empty() => {
                // Revert a staged symbol to its base body within the same tx: the staged copy
                // still carries the refs/contract of the edit, which must NOT survive the revert.
                let i = rng.gen_range(open.len());
                let tx = open[i].0;
                let base = store
                    .get_snapshot(&engine.active_tx(tx).unwrap().base_snapshot_id)
                    .unwrap();
                let staged = engine.active_tx(tx).unwrap().writes.clone();
                let Some((sid, sv)) = staged.iter().nth(rng.gen_range(staged.len().max(1))) else {
                    continue;
                };
                let mut next = sv.clone();
                next.body.clone_from(&base.symbols[sid].body);
                let _ = engine.stage_write(&*store, &adapter, tx, next, BTreeSet::new());
            }
            _ => {}
        }
        if let Err(diags) = ExtAdapter::oracle(&head_of(&*store, "main")) {
            stats.unsound_at = Some((step, diags));
            return stats;
        }
    }
    stats
}

fn dst_memory(seed: u64, mode: Extraction) -> DstStats {
    let (mut store, _) = MemoryStore::init_with_root(dst_root(), "main");
    run_extract_dst(seed, 160, &mut store, mode)
}

fn dst_sqlite(seed: u64, mode: Extraction) -> DstStats {
    let mut store = SqliteStore::open_in_memory(4).unwrap();
    store.ensure_root(dst_root(), "main").unwrap();
    run_extract_dst(seed, 160, &mut store, mode)
}

const DST_SEEDS: u64 = 64;

type DstRunner = fn(u64, Extraction) -> DstStats;

#[test]
fn dst_reextraction_keeps_main_sound_across_64_seeds_on_both_stores() {
    let runners: [(&str, DstRunner); 2] = [("memory", dst_memory), ("sqlite", dst_sqlite)];
    for (label, run) in runners {
        let mut total = DstStats::default();
        for seed in 0..DST_SEEDS {
            let s = run(seed, Extraction::Full);
            if let Some((step, diags)) = &s.unsound_at {
                panic!(
                    "[{label}] seed={seed} step={step}: unsound commit landed on main: {diags:?}"
                );
            }
            total.commits_landed += s.commits_landed;
            total.new_call_commits_landed += s.new_call_commits_landed;
            total.sig_change_commits_landed += s.sig_change_commits_landed;
            total.rejections += s.rejections;
        }
        eprintln!(
            "[extract dst {label}] {DST_SEEDS} seeds: 0 unsound; {} commits landed ({} adding new calls, {} changing signatures), {} rejected",
            total.commits_landed,
            total.new_call_commits_landed,
            total.sig_change_commits_landed,
            total.rejections
        );
        // Non-vacuous: both kinds of edit really land, and real conflicts really get rejected.
        assert!(
            total.new_call_commits_landed >= 50,
            "[{label}] too few new-call commits: {total:?}"
        );
        assert!(
            total.sig_change_commits_landed >= 50,
            "[{label}] too few signature commits: {total:?}"
        );
        assert!(
            total.rejections >= 20,
            "[{label}] too few rejections: {total:?}"
        );
    }
}

#[test]
fn dst_negative_controls_skipping_either_extraction_land_unsound_commits() {
    let runners: [(&str, DstRunner); 2] = [("memory", dst_memory), ("sqlite", dst_sqlite)];
    for mode in [Extraction::SkipRefs, Extraction::SkipContract] {
        for (label, run) in runners {
            let unsound: Vec<u64> = (0..DST_SEEDS)
                .filter(|&seed| run(seed, mode).unsound_at.is_some())
                .collect();
            eprintln!(
                "[extract dst {label} {mode:?}] unsound seeds: {}/{DST_SEEDS}",
                unsound.len()
            );
            assert!(
                !unsound.is_empty(),
                "[{label}] {mode:?} must let at least one unsound commit land (the DST cannot see the hole otherwise)"
            );
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────────────────────
// Shared MCP harness (in-process `SgpServer` + on-disk `SqliteStore` + real adapter sidecar)
// ─────────────────────────────────────────────────────────────────────────────────────────────

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn unique_temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("sace_extract_{label}_{}", super::unique_suffix()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_files(dir: &Path, files: &[(&str, &str)]) {
    for (rel, content) in files {
        let p = dir.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, content).unwrap();
    }
}

fn spawn_tsgo_adapter() -> StdioAdapter {
    let script = workspace_root().join("adapters/ts/dist/index.js");
    assert!(
        script.exists(),
        "build adapters/ts first (npm ci && npm run build): missing {}",
        script.display()
    );
    StdioAdapter::spawn(
        "typescript",
        SoundnessMode::StaticSound,
        "env",
        &["SACE_TS_ENGINE=tsgo", "node", script.to_str().unwrap()],
    )
    .expect("spawn tsgo adapter sidecar")
}

fn spawn_py_adapter() -> StdioAdapter {
    let script = workspace_root().join("adapters/py/sace_adapter_py.py");
    let python = std::env::var("SACE_PYTHON").unwrap_or_else(|_| crate::default_python());
    StdioAdapter::spawn(
        "python",
        SoundnessMode::DynamicPartial,
        &python,
        &["-B", script.to_str().unwrap()],
    )
    .expect("spawn Python adapter sidecar")
}

struct Mcp {
    server: SgpServer,
    store: SqliteStore,
    adapter: Ablated<StdioAdapter>,
    next_rpc_id: u64,
    dir: PathBuf,
}

impl Mcp {
    fn boot(label: &str, files: &[(&str, &str)], adapter: StdioAdapter, mode: Extraction) -> Self {
        let dir = unique_temp_dir(label);
        let repo = dir.join("repo");
        write_files(&repo, files);
        let snapshot = adapter
            .import_repo(repo.to_str().unwrap())
            .expect("import fixture");
        let mut store = SqliteStore::open(dir.join("sace.db"), 4).expect("open WAL db");
        store.ensure_root(snapshot, "main").expect("init main");
        Self {
            server: SgpServer::new(2, 16),
            store,
            adapter: Ablated {
                inner: adapter,
                mode,
            },
            next_rpc_id: 1,
            dir,
        }
    }

    /// Full MCP JSON-RPC 2.0 `tools/call` round trip; returns the decoded `ToolResponse`.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "ergonomic test helper accepting json!(...) by value"
    )]
    fn call(&mut self, session: &str, tool: &str, arguments: Value) -> Value {
        let id = self.next_rpc_id;
        self.next_rpc_id += 1;
        let msg = json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": { "name": tool, "arguments": arguments }
        });
        let reply = self
            .server
            .handle_jsonrpc(&mut self.store, &self.adapter, session, &msg)
            .expect("tools/call must reply");
        let text = reply["result"]["content"][0]["text"]
            .as_str()
            .expect("text content");
        let resp: Value = serde_json::from_str(text).expect("ToolResponse JSON");
        assert_eq!(
            reply["result"]["isError"].as_bool().unwrap(),
            !resp["ok"].as_bool().unwrap()
        );
        resp
    }

    #[expect(
        clippy::needless_pass_by_value,
        reason = "ergonomic test helper accepting json!(...) by value"
    )]
    fn ok(&mut self, session: &str, tool: &str, arguments: Value) -> Value {
        let resp = self.call(session, tool, arguments.clone());
        assert!(
            resp["ok"].as_bool().unwrap(),
            "[{session}] {tool}({arguments}) failed: {resp}"
        );
        resp["result"].clone()
    }

    fn symbol_id(&mut self, name: &str) -> SymbolId {
        let res = self.ok("lead", "search_symbols", json!({ "query": name }));
        let hits: Vec<&Value> = res["matches"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["name"] == name && m["namespace"] == "value")
            .collect();
        assert_eq!(hits.len(), 1, "expected exactly one `{name}`, got {res}");
        hits[0]["symbol_id"].as_str().unwrap().to_string()
    }

    fn begin_tx(&mut self, session: &str) -> u64 {
        self.ok(session, "begin_tx", json!({}))["tx_id"]
            .as_u64()
            .unwrap()
    }

    fn head_commit(&mut self) -> String {
        self.ok("observer", "head", json!({}))["commit_id"]
            .as_str()
            .unwrap()
            .to_string()
    }

    fn callers(&mut self, sid: &str) -> BTreeSet<String> {
        let res = self.ok("observer", "callers", json!({ "symbol_id": sid }));
        res["callers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["symbol_id"].as_str().unwrap().to_string())
            .collect()
    }

    /// Whole-`main` check with the real adapter (every live symbol).
    fn main_diagnostics(&self) -> Vec<Diagnostic> {
        let (_, snap) = self.store.head_snapshot("main").unwrap();
        let all: BTreeSet<SymbolId> = snap.live_symbols().map(|(id, _)| id.clone()).collect();
        self.adapter
            .inner
            .validate_scoped(&snap, &all)
            .err()
            .unwrap_or_default()
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn diag_list(v: &Value) -> Vec<(String, u64, String)> {
    v.as_array()
        .map(|a| {
            a.iter()
                .map(|d| {
                    (
                        d["symbol_id"].as_str().unwrap_or_default().to_string(),
                        d["line"].as_u64().unwrap_or(0),
                        d["message"].as_str().unwrap_or_default().to_string(),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Order {
    /// Agent B's signature change lands first; agent A's new call is the stale commit.
    CalleeFirst,
    /// Agent A's new call lands first (compatible at the time); agent B's change is the stale commit.
    CallerFirst,
}

/// Language-specific pieces of the "new call vs. concurrent signature change" scenario.
struct Scenario {
    files: &'static [(&'static str, &'static str)],
    callee: &'static str,
    /// Caller that already calls `callee` and that agent B updates with its signature change.
    known_caller: &'static str,
    /// Caller that gains a BRAND-NEW call to `callee` (agent A).
    new_caller: &'static str,
    a_old: &'static str,
    a_new: &'static str,
    b_callee_body: &'static str,
    b_known_caller_body: &'static str,
    /// Contract surface B's change re-extracts to (also what B passes in the `SkipRefs` control).
    b_contract: &'static str,
}

struct Outcome {
    a: Value,
    b: Value,
    stale_was_a: bool,
    main_diags: Vec<Diagnostic>,
    callers_after: BTreeSet<String>,
    new_caller_id: SymbolId,
    callee_id: SymbolId,
    root_main: String,
    head_main: String,
}

fn run_scenario(
    sc: &Scenario,
    adapter: StdioAdapter,
    order: Order,
    mode: Extraction,
    label: &str,
) -> Outcome {
    let mut m = Mcp::boot(label, sc.files, adapter, mode);
    let callee = m.symbol_id(sc.callee);
    let known = m.symbol_id(sc.known_caller);
    let new_caller = m.symbol_id(sc.new_caller);
    let root_main = m.head_commit();
    assert!(
        !m.callers(&callee).contains(&new_caller),
        "fixture: {} must not call {} yet",
        sc.new_caller,
        sc.callee
    );

    // Both agents start from the same `main` HEAD.
    let ta = m.begin_tx("agent-A");
    let tb = m.begin_tx("agent-B");

    // Agent A: a brand-new call inside an existing symbol.
    let ra = m.ok(
        "agent-A",
        "replace_in_symbol",
        json!({ "tx_id": ta, "symbol_id": new_caller, "old": sc.a_old, "new": sc.a_new, "include_refs": true }),
    );
    assert_eq!(
        diag_list(&ra["advisory_diagnostics"]),
        vec![],
        "A's edit is valid at its base: {ra}"
    );
    if mode != Extraction::SkipRefs {
        assert!(
            ra["refs"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["to"] == callee.as_str() && e["kind"] == "Calls"),
            "re-extracted refs of {} must include the new Calls edge to {}: {ra}",
            sc.new_caller,
            sc.callee
        );
    }

    // Agent B: signature change. The real run passes NO `contract_surface`; the refs-only control
    // passes the right one so that ONLY the stale refs are at fault there.
    let mut wb = json!({ "tx_id": tb, "symbol_id": callee, "body": sc.b_callee_body });
    if mode == Extraction::SkipRefs {
        wb["contract_surface"] = json!(sc.b_contract);
    }
    let rb = m.ok("agent-B", "write_symbol", wb);
    if mode != Extraction::SkipContract {
        assert_eq!(
            rb["contract"],
            json!(sc.b_contract),
            "contract must be re-extracted from the new body: {rb}"
        );
    }
    m.ok(
        "agent-B",
        "write_symbol",
        json!({ "tx_id": tb, "symbol_id": known, "body": sc.b_known_caller_body }),
    );

    let (first, second, stale_was_a) = match order {
        Order::CalleeFirst => (("agent-B", tb), ("agent-A", ta), true),
        Order::CallerFirst => (("agent-A", ta), ("agent-B", tb), false),
    };
    let r1 = m.call(first.0, "commit", json!({ "tx_id": first.1 }));
    assert!(
        r1["ok"].as_bool().unwrap(),
        "first commit ({}) is compatible and must land: {r1}",
        first.0
    );
    let r2 = m.call(second.0, "commit", json!({ "tx_id": second.1 }));
    let (a, b) = if stale_was_a { (r2, r1) } else { (r1, r2) };

    let callers_after = m.callers(&callee);
    let head_main = m.head_commit();
    Outcome {
        a,
        b,
        stale_was_a,
        main_diags: m.main_diagnostics(),
        callers_after,
        new_caller_id: new_caller,
        callee_id: callee,
        root_main,
        head_main,
    }
}

/// Real protocol: the stale commit is rejected with structured diagnostics anchored at the new
/// call site, and `main` stays globally valid.
fn assert_rejected_cleanly(o: &Outcome, order: Order, expect_code: &str, line: u64) {
    let stale = if o.stale_was_a { &o.a } else { &o.b };
    let landed = if o.stale_was_a { &o.b } else { &o.a };
    assert!(landed["ok"].as_bool().unwrap());
    assert!(
        !stale["ok"].as_bool().unwrap(),
        "{order:?}: stale commit must be rejected: {stale}"
    );
    let err = stale["result"]["error"].as_str().unwrap();
    assert!(
        err.contains("validation failed"),
        "{order:?}: expected ValidationFailed, got {err}"
    );
    let diags = diag_list(&stale["result"]["diagnostics"]);
    assert!(
        diags.iter().any(|(sid, l, msg)| sid == &o.new_caller_id
            && *l == line
            && msg.contains(expect_code)),
        "{order:?}: expected exact {}:{line} {expect_code} in the MCP commit reply, got {diags:?}",
        o.new_caller_id
    );
    eprintln!("[{order:?}] stale commit rejected over MCP with diagnostics {diags:?}");
    assert_eq!(o.main_diags, vec![], "{order:?}: main must stay sound");
    assert_ne!(o.head_main, o.root_main);
    if order == Order::CallerFirst {
        // The compatible new call landed AND its re-extracted edge is persisted in the reverse index.
        assert!(
            o.callers_after.contains(&o.new_caller_id),
            "callers({}) must include the new caller",
            o.callee_id
        );
    }
}

/// Negative control: with re-extraction ablated, the SAME scenario lands a broken commit.
fn assert_lands_unsound(o: &Outcome, order: Order, mode: Extraction) {
    assert!(
        o.a["ok"].as_bool().unwrap() && o.b["ok"].as_bool().unwrap(),
        "{order:?}/{mode:?}: both commits land: a={} b={}",
        o.a,
        o.b
    );
    assert!(
        o.main_diags.iter().any(|d| d.symbol_id == o.new_caller_id),
        "{order:?}/{mode:?}: the ablated protocol must break main at the new call site, got {:?}",
        o.main_diags
    );
}

// ─────────────────────────────────────────────────────────────────────────────────────────────
// 2. TypeScript (`tsgo`) regression through `sace-sgp`
// ─────────────────────────────────────────────────────────────────────────────────────────────

const TS_FILES: &[(&str, &str)] = &[
    (
        "src/types.ts",
        "export interface Money {\n  cents: number;\n  currency: \"USD\";\n}\n",
    ),
    (
        "src/tax.ts",
        r#"import type { Money } from "./types.js";

export function calculateTax(amount: number, rate: number): number {
  return Math.round(amount * rate);
}

export function zeroTax(): Money {
  return { cents: 0, currency: "USD" };
}
"#,
    ),
    (
        "src/orders.ts",
        r#"import type { Money } from "./types.js";
import { calculateTax } from "./tax.js";

export function orderTaxCents(subtotal: Money): number {
  return calculateTax(subtotal.cents, 0.08);
}

export function orderTotal(subtotal: number): number {
  return subtotal;
}
"#,
    ),
];

const TS_SCENARIO: Scenario = Scenario {
    files: TS_FILES,
    callee: "calculateTax",
    known_caller: "orderTaxCents",
    new_caller: "orderTotal",
    a_old: "  return subtotal;",
    a_new: "  const tax: number = calculateTax(100, 0.08);\n  return subtotal + tax;",
    b_callee_body: "export function calculateTax(amount: Money, rate: number): Money {\n  return { cents: Math.round(amount.cents * rate), currency: amount.currency };\n}",
    b_known_caller_body: "export function orderTaxCents(subtotal: Money): number {\n  return calculateTax(subtotal, 0.08).cents;\n}",
    b_contract: "function calculateTax: (amount: Money, rate: number) => Money",
};

#[test]
fn ts_analyze_symbol_reproduces_imported_refs_and_contracts_exactly() {
    let adapter = spawn_tsgo_adapter();
    let dir = unique_temp_dir("ts_parity");
    write_files(&dir, TS_FILES);
    let snap = adapter.import_repo(dir.to_str().unwrap()).unwrap();
    for (sid, sv) in snap.live_symbols() {
        let (refs, contract) = adapter.analyze_symbol(&snap, sv).unwrap();
        assert_eq!(refs, sv.refs, "{sid} ({}) refs drift", sv.display_name);
        assert_eq!(
            contract, sv.contract,
            "{sid} ({}) contract drift",
            sv.display_name
        );
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn ts_new_call_vs_concurrent_signature_change_rejected_over_mcp_both_orders() {
    for order in [Order::CalleeFirst, Order::CallerFirst] {
        let o = run_scenario(
            &TS_SCENARIO,
            spawn_tsgo_adapter(),
            order,
            Extraction::Full,
            "ts",
        );
        // Exact tsgo anchor: `const tax: number = calculateTax(100, 0.08);` is line 2 of orderTotal.
        assert_rejected_cleanly(&o, order, "TS2322", 2);
    }
}

#[test]
fn ts_negative_controls_without_reextraction_land_a_broken_main() {
    for order in [Order::CalleeFirst, Order::CallerFirst] {
        for mode in [Extraction::SkipRefs, Extraction::SkipContract] {
            let o = run_scenario(&TS_SCENARIO, spawn_tsgo_adapter(), order, mode, "ts_ctl");
            assert_lands_unsound(&o, order, mode);
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────────────────────
// 3. Python (`adapters/py`) regression through `sace-sgp`
// ─────────────────────────────────────────────────────────────────────────────────────────────

const PY_FILES: &[(&str, &str)] = &[
    (
        "pkg/__init__.py",
        "\"\"\"Orders package for the SACE extraction soundness test.\"\"\"\n",
    ),
    (
        "pkg/tax.py",
        "def calculate_tax(amount: float, rate: float) -> float:\n    return round(amount * rate, 2)\n",
    ),
    (
        "pkg/orders.py",
        r"from .tax import calculate_tax


def order_tax(subtotal: float) -> float:
    return calculate_tax(subtotal, 0.08)


def order_total(subtotal: float) -> float:
    return subtotal
",
    ),
];

const PY_SCENARIO: Scenario = Scenario {
    files: PY_FILES,
    callee: "calculate_tax",
    known_caller: "order_tax",
    new_caller: "order_total",
    a_old: "    return subtotal",
    a_new: "    return subtotal + calculate_tax(100, 0.08)",
    b_callee_body: "def calculate_tax(amount: float, rate: float, region: str) -> float:\n    surcharge = 0.01 if region == \"EU\" else 0.0\n    return round(amount * (rate + surcharge), 2)",
    b_known_caller_body: "def order_tax(subtotal: float) -> float:\n    return calculate_tax(subtotal, 0.08, \"US\")",
    b_contract: "def calculate_tax(amount: float, rate: float, region: str) -> float: ...",
};

#[test]
fn py_analyze_symbol_reproduces_imported_refs_and_contracts_exactly() {
    let adapter = spawn_py_adapter();
    let dir = unique_temp_dir("py_parity");
    write_files(&dir, PY_FILES);
    let snap = adapter.import_repo(dir.to_str().unwrap()).unwrap();
    assert!(snap.live_symbols().count() >= 3);
    for (sid, sv) in snap.live_symbols() {
        let (refs, contract) = adapter.analyze_symbol(&snap, sv).unwrap();
        assert_eq!(refs, sv.refs, "{sid} ({}) refs drift", sv.display_name);
        assert_eq!(
            contract, sv.contract,
            "{sid} ({}) contract drift",
            sv.display_name
        );
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn py_new_call_vs_concurrent_signature_change_rejected_over_mcp_both_orders() {
    for order in [Order::CalleeFirst, Order::CallerFirst] {
        let o = run_scenario(
            &PY_SCENARIO,
            spawn_py_adapter(),
            order,
            Extraction::Full,
            "py",
        );
        // `return subtotal + calculate_tax(100, 0.08)` is line 2 of order_total.
        assert_rejected_cleanly(&o, order, "does not match its signature", 2);
    }
}

#[test]
fn py_negative_control_stale_refs_land_a_broken_main() {
    // (`SkipContract` cannot land in Python: its validator independently rejects a recorded
    // contract that disagrees with the body, see `py_adapter_e2e.rs`.)
    for order in [Order::CalleeFirst, Order::CallerFirst] {
        let o = run_scenario(
            &PY_SCENARIO,
            spawn_py_adapter(),
            order,
            Extraction::SkipRefs,
            "py_ctl",
        );
        assert_lands_unsound(&o, order, Extraction::SkipRefs);
    }
}

#[test]
fn analysis_failure_fails_the_write_closed() {
    struct Broken;
    impl LanguageAdapter for Broken {
        fn language(&self) -> &'static str {
            "ext"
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
            CompatClass::Unknown
        }
        fn impacted(&self, _: &Snapshot, _: &SymbolId) -> BTreeSet<SymbolId> {
            BTreeSet::new()
        }
        fn validate_scoped(
            &self,
            _: &Snapshot,
            _: &BTreeSet<SymbolId>,
        ) -> Result<(), Vec<Diagnostic>> {
            Ok(())
        }
        fn project_container(
            &self,
            _: &Snapshot,
            _: &ContainerId,
        ) -> Result<ProjectedContainer, String> {
            Err("n/a".into())
        }
        fn analyze_symbol(
            &self,
            _: &Snapshot,
            _: &SymbolVersion,
        ) -> Result<(BTreeSet<DependencyEdge>, Contract), String> {
            Err("sidecar crashed".into())
        }
    }
    let (mut store, _) = MemoryStore::init_with_root(dst_root(), "main");
    let mut engine = CommitEngine::new(1);
    let tx = engine.begin_tx(&mut store, "a", "main").unwrap();
    let mut g = head_of(&store, "main").symbols["g0"].clone();
    g.body = ExtBody {
        sig: "g".into(),
        calls: BTreeMap::new(),
    }
    .encode();
    let err = engine
        .stage_write(&store, &Broken, tx, g, BTreeSet::new())
        .unwrap_err();
    assert!(
        matches!(err, CommitError::AnalysisFailed { ref symbol_id, .. } if symbol_id == "g0"),
        "{err:?}"
    );
    assert!(
        engine.active_tx(tx).unwrap().writes.is_empty(),
        "a write whose analysis failed must not be staged"
    );
}

// ─────────────────────────────────────────────────────────────────────────────────────────────
// 4. Re-analysis paths: edit-then-revert in one tx, and bindings that change after staging
// ─────────────────────────────────────────────────────────────────────────────────────────────

fn edges(v: &Value) -> BTreeSet<(String, String)> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|e| {
            (
                e["to"].as_str().unwrap().to_string(),
                e["kind"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

#[test]
fn ts_edit_then_revert_in_one_tx_restores_imported_refs_and_contract() {
    let mut m = Mcp::boot(
        "ts_revert",
        TS_FILES,
        spawn_tsgo_adapter(),
        Extraction::Full,
    );
    let calc = m.symbol_id("calculateTax");
    let otc = m.symbol_id("orderTaxCents");
    let imported_otc = m.ok(
        "lead",
        "read_symbol",
        json!({ "symbol_id": otc, "include_metadata": true }),
    )["symbol"]
        .clone();
    let imported_calc = m.ok(
        "lead",
        "read_symbol",
        json!({ "symbol_id": calc, "include_metadata": true }),
    )["symbol"]
        .clone();
    let tx = m.begin_tx("agent");

    // Drop the call, then restore it: the second write must regain the `Calls` edge.
    let r1 = m.ok("agent", "replace_in_symbol", json!({ "tx_id": tx, "symbol_id": otc, "old": "calculateTax(subtotal.cents, 0.08)", "new": "0", "include_refs": true }));
    assert!(
        !edges(&r1["refs"]).contains(&(calc.clone(), "Calls".into())),
        "{r1}"
    );
    let r2 = m.ok("agent", "replace_in_symbol", json!({ "tx_id": tx, "symbol_id": otc, "old": "return 0;", "new": "return calculateTax(subtotal.cents, 0.08);", "include_refs": true }));
    assert_eq!(
        edges(&r2["refs"]),
        edges(&imported_otc["refs"]),
        "reverted body must get its imported refs back: {r2}"
    );
    assert_eq!(r2["contract"], imported_otc["contract"]["surface"]);

    // Change the signature, then revert it: the contract must return to the imported one.
    let r3 = m.ok(
        "agent",
        "write_symbol",
        json!({ "tx_id": tx, "symbol_id": calc, "body": TS_SCENARIO.b_callee_body }),
    );
    assert_eq!(r3["contract"], json!(TS_SCENARIO.b_contract));
    let r4 = m.ok(
        "agent",
        "write_symbol",
        json!({ "tx_id": tx, "symbol_id": calc, "body": imported_calc["body"], "include_refs": true }),
    );
    assert_eq!(
        r4["contract"], imported_calc["contract"]["surface"],
        "reverted signature must restore the contract: {r4}"
    );
    assert_eq!(edges(&r4["refs"]), edges(&imported_calc["refs"]));

    m.ok("agent", "commit", json!({ "tx_id": tx }));
    assert!(
        m.callers(&calc).contains(&otc),
        "the restored edge must be persisted"
    );
    assert_eq!(m.main_diagnostics(), vec![]);
}

const TS_BIND_FILES: &[(&str, &str)] = &[
    (
        "src/util.ts",
        "export function helper(): number {\n  return 1;\n}\n",
    ),
    (
        "src/orders.ts",
        "export function orderTotal(subtotal: number): number {\n  return subtotal;\n}\n",
    ),
];

fn orders_ctr(m: &mut Mcp) -> String {
    let res = m.ok("lead", "list_containers", json!({}));
    res["containers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["path"] == "src/orders.ts")
        .unwrap()["container_id"]
        .as_str()
        .unwrap()
        .to_string()
}

#[test]
fn ts_binding_added_later_in_the_same_tx_is_reresolved_at_commit() {
    let mut m = Mcp::boot(
        "ts_bind_tx",
        TS_BIND_FILES,
        spawn_tsgo_adapter(),
        Extraction::Full,
    );
    let helper = m.symbol_id("helper");
    let total = m.symbol_id("orderTotal");
    let orders = orders_ctr(&mut m);
    let tx = m.begin_tx("agent");

    // `helper` is not bound in orders.ts yet: advisory "Cannot find name", no edge.
    let r = m.ok("agent", "replace_in_symbol", json!({ "tx_id": tx, "symbol_id": total, "old": "return subtotal;", "new": "return subtotal + helper();", "include_refs": true }));
    assert!(
        diag_list(&r["advisory_diagnostics"])
            .iter()
            .any(|(_, _, msg)| msg.contains("TS2304")),
        "{r}"
    );
    assert!(
        !edges(&r["refs"]).iter().any(|(to, _)| to == &helper),
        "{r}"
    );

    // A later write in the same tx makes `helper` a same-container member: the commit compiles,
    // and the edge must be re-extracted so later signature changes of `helper` re-check `orderTotal`.
    m.ok(
        "agent",
        "move_symbol",
        json!({ "tx_id": tx, "symbol_id": helper, "container_id": orders }),
    );
    m.ok("agent", "commit", json!({ "tx_id": tx }));
    assert!(
        m.callers(&helper).contains(&total),
        "callers(helper) must include orderTotal"
    );
    assert_eq!(m.main_diagnostics(), vec![]);
}

#[test]
fn ts_binding_added_on_main_is_reresolved_by_rebase_tx() {
    let mut m = Mcp::boot(
        "ts_bind_rebase",
        TS_BIND_FILES,
        spawn_tsgo_adapter(),
        Extraction::Full,
    );
    let helper = m.symbol_id("helper");
    let total = m.symbol_id("orderTotal");
    let orders = orders_ctr(&mut m);
    let t1 = m.begin_tx("agent-1");
    let t2 = m.begin_tx("agent-2");
    m.ok("agent-1", "replace_in_symbol", json!({ "tx_id": t1, "symbol_id": total, "old": "return subtotal;", "new": "return subtotal + helper();" }));
    m.ok(
        "agent-2",
        "move_symbol",
        json!({ "tx_id": t2, "symbol_id": helper, "container_id": orders }),
    );
    m.ok("agent-2", "commit", json!({ "tx_id": t2 }));

    let rb = m.ok("agent-1", "rebase_tx", json!({ "tx_id": t1 }));
    assert_eq!(
        diag_list(&rb["advisory_diagnostics"]),
        vec![],
        "after rebase `helper` is bound: {rb}"
    );
    m.ok("agent-1", "commit", json!({ "tx_id": t1 }));
    assert!(
        m.callers(&helper).contains(&total),
        "callers(helper) must include orderTotal after rebase"
    );
    assert_eq!(m.main_diagnostics(), vec![]);
}
