//! Issue #69: the exact Git declaration line an adapter reports on import (`source_line`, e.g.
//! `adapters/ts`) survives deserialization and both stores, is never hashed, and is what
//! `read_symbol` / `search_symbols` / `callers` / `grep_graph` (and the `tx_id` reads) report
//! while the container is untouched since import. Once SACE edits the container (a committed
//! write, delete or create, or anything staged in the reading tx), they report the exact line in
//! the projected file instead.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test-crate helpers (not only #[test] fns) abort on setup failure by design; \
              clippy.toml's allow-*-in-tests only covers #[test]/#[cfg(test)] items"
)]

use sace_engine::{CompatClass, LanguageAdapter, MemoryStore, ObjectStore, SoundnessMode};
use sace_model::{
    Commit, Container, ContainerId, Contract, Diagnostic, ProjectedContainer, Snapshot, SymbolId,
    SymbolMapEntry, SymbolVersion,
};
use sace_sgp::{SgpServer, ToolRequest};
use sace_store_sqlite::SqliteStore;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

const CTR: &str = "ctr_src_assets";
const PATH: &str = "src/assets.ts";
const LOAD: &str = "sym_load_config";
const FETCH: &str = "sym_fetch_project_assets";
const NEW: &str = "sym_new_helper";
const DOC: &str = "sym_list_assets";

/// Git declaration lines of the two imported functions. Comments, blank lines and five imports
/// precede them in Git, while the projected file (five imports, a blank line, the bodies) puts
/// them on lines 7 and 11.
const LOAD_LINE: u64 = 31;

const FETCH_LINE: u64 = 47;
const FETCH_PROJECTED: u64 = 11;

/// Git line of the `listAssets` declaration keyword. Like `adapters/ts`, the adapter skips the
/// two leading comment lines for `source_line` but keeps them in the body.
const DOC_LINE: u64 = 60;

/// Toy language whose projection is `imports`, a blank line, then the live members in
/// `(order_rank, symbol_id)` order separated by blank lines, with an exact symbol map.
struct Toy;

impl LanguageAdapter for Toy {
    fn language(&self) -> &'static str {
        "toy"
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
        snapshot: &Snapshot,
        cid: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        let c = snapshot.containers.get(cid).ok_or("no container")?;
        let mut members: Vec<&SymbolVersion> = snapshot
            .symbols
            .values()
            .filter(|s| s.alive && &s.container_id == cid)
            .collect();
        members.sort_by(|a, b| (a.order_rank, &a.symbol_id).cmp(&(b.order_rank, &b.symbol_id)));
        let mut text = String::new();
        if !c.external_imports.is_empty() {
            text.push_str(&c.external_imports.join("\n"));
            text.push_str("\n\n");
        }
        let mut map = Vec::new();
        for (i, sv) in members.iter().enumerate() {
            if i > 0 {
                text.push_str("\n\n");
            }
            let start_byte = text.len();
            text.push_str(&sv.body);
            map.push(SymbolMapEntry {
                start_byte,
                end_byte: text.len(),
                symbol_id: Some(sv.symbol_id.clone()),
                line_offset: 0,
            });
        }
        text.push('\n');
        Ok(ProjectedContainer {
            files: BTreeMap::from([(c.path_meta.clone(), text)]),
            maps: BTreeMap::from([(c.path_meta.clone(), map)]),
        })
    }
}

/// A function record exactly as an adapter's JSON reaches the server (`source_line` included
/// when `line` is set; legacy records omit the key).
fn imported(
    sid: &str,
    name: &str,
    rank: u64,
    body: &str,
    line: Option<u64>,
    calls: &[&str],
) -> SymbolVersion {
    let refs: Vec<Value> = calls
        .iter()
        .map(|to| json!({ "to": to, "kind": "Calls" }))
        .collect();
    let mut record = json!({
        "symbol_id": sid,
        "alive": true,
        "language": "toy",
        "kind": "function",
        "display_name": name,
        "namespace": "value",
        "container_id": CTR,
        "parent_id": null,
        "visibility": "exported",
        "body": body,
        "doc": "",
        "contract": Contract::new("toy", format!("function {name}")),
        "refs": refs,
        "order_rank": rank,
        "body_hash": "",
        "version_hash": "",
        "body_commit": "",
        "meta_commit": "",
        "last_commit": "",
        "sym_ver": 0,
    });
    if let Some(line) = line {
        record["source_line"] = json!(line);
    }
    let mut sv: SymbolVersion = serde_json::from_value(record).unwrap();
    sv.rehash();
    sv
}

/// One imported `src/assets.ts`: `loadConfig` (Git line 31) and its callers `fetchProjectAssets`
/// (Git line 47) and the commented `listAssets` (Git line 60), behind five imports. `with_lines = false` is the same import from an adapter
/// that reports no `source_line`.
fn root(with_lines: bool) -> Snapshot {
    let load = imported(
        LOAD,
        "loadConfig",
        1,
        "function loadConfig() {\n  return 1;\n}",
        with_lines.then_some(LOAD_LINE),
        &[],
    );
    let fetch = imported(
        FETCH,
        "fetchProjectAssets",
        2,
        "export function fetchProjectAssets() {\n  return loadConfig();\n}",
        with_lines.then_some(FETCH_LINE),
        &[LOAD],
    );
    let doc = imported(
        DOC,
        "listAssets",
        3,
        "// Lists every asset.\n// Cached per project.\nexport function listAssets() {\n  return loadConfig();\n}",
        with_lines.then_some(DOC_LINE),
        &[LOAD],
    );
    let mut c = Container::new(CTR, "toy", "module", PATH, false);
    c.members = vec![LOAD.into(), FETCH.into(), DOC.into()];
    c.external_imports = (1..=5)
        .map(|i| format!("import {{ m{i} }} from \"./m{i}\";"))
        .collect();
    c.rehash();
    Snapshot::from_maps(
        BTreeMap::from([
            (LOAD.to_string(), load),
            (FETCH.to_string(), fetch),
            (DOC.to_string(), doc),
        ]),
        BTreeMap::from([(CTR.to_string(), c)]),
    )
}

struct Harness {
    server: SgpServer,
    store: Box<dyn ObjectStore>,
}

impl Harness {
    /// `main` -> a root commit of [`root`] in `store`.
    fn new(mut store: Box<dyn ObjectStore>) -> Self {
        let snap = store.put_snapshot(root(true)).unwrap();
        let commit = Commit::new(vec![], snap, "system", 0, BTreeSet::new());
        let cid = store.put_commit(commit).unwrap();
        store.cas_ref("main", None, cid).unwrap();
        Self {
            server: SgpServer::new(3, 64),
            store,
        }
    }

    fn ok(&mut self, tool: &str, params: Value) -> Value {
        let resp = self.server.handle(
            self.store.as_mut(),
            &Toy,
            &ToolRequest {
                session_id: "agent".into(),
                tool: tool.into(),
                params,
            },
        );
        assert!(resp.ok, "{tool} failed: {}", resp.result);
        resp.result
    }

    /// `read_symbol(sid).source_line`, at `main` or (with `tx`) the tx overlay.
    fn read_line(&mut self, sid: &str, tx: Option<u64>) -> Value {
        let mut params = json!({ "symbol_id": sid });
        if let Some(tx) = tx {
            params["tx_id"] = json!(tx);
        }
        self.ok("read_symbol", params)["source_line"].clone()
    }

    /// `source_line` of `fetchProjectAssets` as a caller of `loadConfig`.
    fn caller_line(&mut self, tx: Option<u64>) -> Value {
        let mut params = json!({ "symbol_id": LOAD });
        if let Some(tx) = tx {
            params["tx_id"] = json!(tx);
        }
        let res = self.ok("callers", params);
        let callers = res["callers"].as_array().unwrap();
        let hit = callers.iter().find(|c| c["symbol_id"] == json!(FETCH));
        hit.unwrap_or_else(|| panic!("no caller {FETCH}: {res}"))["source_line"].clone()
    }

    fn search_line(&mut self) -> Value {
        let res = self.ok("search_symbols", json!({ "query": "fetchProjectAssets" }));
        let matches = res["matches"].as_array().unwrap();
        let hit = matches.iter().find(|m| m["symbol_id"] == json!(FETCH));
        hit.unwrap_or_else(|| panic!("no match {FETCH}: {res}"))["source_line"].clone()
    }

    /// `(source_line, file_line of the matching body line)` of the `grep_graph` hit for
    /// `return loadConfig()` in `sid`.
    fn grep_lines(&mut self, sid: &str) -> (Value, Value) {
        let res = self.ok("grep_graph", json!({ "pattern": "return loadConfig()" }));
        let hits = res["hits"].as_array().unwrap();
        let hit = hits.iter().find(|h| h["symbol_id"] == json!(sid));
        let hit = hit.unwrap_or_else(|| panic!("no grep hit {sid}: {res}"));
        (
            hit["source_line"].clone(),
            hit["lines"][0]["file_line"].clone(),
        )
    }

    /// Exact 1-based line of `sid` in the projected file from `read_container` `maps`.
    fn projected_line(&mut self, sid: &str, tx: Option<u64>) -> u64 {
        let mut params = json!({ "container_id": CTR, "bodies": true });
        if let Some(tx) = tx {
            params["tx_id"] = json!(tx);
        }
        let res = self.ok("read_container", params);
        let text = res["files"][PATH].as_str().unwrap();
        let entry = res["maps"][PATH]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["symbol_id"] == json!(sid))
            .unwrap_or_else(|| panic!("{sid} not in maps: {res}"));
        let start = usize::try_from(entry["start_byte"].as_u64().unwrap()).unwrap();
        let newlines = text.as_bytes()[..start].iter().filter(|b| **b == b'\n');
        1 + u64::try_from(newlines.count()).unwrap()
    }

    fn begin(&mut self) -> u64 {
        self.ok("begin_tx", json!({}))["tx_id"].as_u64().unwrap()
    }

    fn commit(&mut self, tx: u64) {
        let res = self.ok("commit", json!({ "tx_id": tx }));
        assert!(res["commit_id"].is_string(), "{res}");
    }
}

/// Every location-reporting read agrees on `fetchProjectAssets`'s line at `main`.
fn assert_main_lines(h: &mut Harness, line: u64, label: &str) {
    assert_eq!(
        h.read_line(FETCH, None),
        json!(line),
        "read_symbol ({label})"
    );
    assert_eq!(h.caller_line(None), json!(line), "callers ({label})");
    assert_eq!(h.search_line(), json!(line), "search_symbols ({label})");
    assert_eq!(
        h.grep_lines(FETCH),
        (json!(line), json!(line + 1)),
        "grep_graph source_line / file_line ({label})"
    );
}

/// The whole issue #69 scenario on one store.
fn exact_git_lines_until_edited(store: Box<dyn ObjectStore>) {
    let mut h = Harness::new(store);

    // Untouched since import: the exact Git lines, not the projected ones.
    assert_eq!(h.projected_line(FETCH, None), FETCH_PROJECTED);
    assert_main_lines(&mut h, FETCH_LINE, "pristine");
    assert_eq!(h.read_line(LOAD, None), json!(LOAD_LINE));
    let read = h.ok("read_symbol", json!({ "symbol_id": FETCH }));
    assert_eq!(read["symbol"]["source_line"], json!(FETCH_LINE), "{read}");
    // `source_line` is the declaration line but `file_line` counts body lines from it, so a
    // pristine body that starts with comments reports `file_line` off by their count: the
    // `return` on Git line 61 comes back as 63. Known limitation (the adapter would have to
    // report the body's first line too).
    assert_eq!(h.read_line(DOC, None), json!(DOC_LINE));
    assert_eq!(h.grep_lines(DOC), (json!(DOC_LINE), json!(DOC_LINE + 3)));

    // A tx that stages nothing in the container still reads the Git lines.
    let tx = h.begin();
    assert_eq!(h.read_line(FETCH, Some(tx)), json!(FETCH_LINE));
    assert_eq!(h.caller_line(Some(tx)), json!(FETCH_LINE));

    // Staging a longer `loadConfig` moves the tx reads to the staged projection, while `main`
    // still reports the Git line.
    h.ok(
        "write_symbol",
        json!({
            "tx_id": tx,
            "symbol_id": LOAD,
            "body": "function loadConfig() {\n  const a = 1;\n  const b = 2;\n  return a + b;\n}",
        }),
    );
    let staged = h.projected_line(FETCH, Some(tx));
    assert_eq!(staged, FETCH_PROJECTED + 2);
    assert_eq!(h.read_line(FETCH, Some(tx)), json!(staged));
    assert_eq!(h.caller_line(Some(tx)), json!(staged));
    assert_eq!(h.read_line(FETCH, None), json!(FETCH_LINE));

    // Committed (`sym_ver > 0`): every read switches to the exact projected line, including the
    // untouched `fetchProjectAssets`, whose stored `source_line` is now stale.
    h.commit(tx);
    let projected = h.projected_line(FETCH, None);
    assert_eq!(projected, staged);
    assert_main_lines(&mut h, projected, "after commit");
    assert_eq!(h.read_line(LOAD, None), json!(h.projected_line(LOAD, None)));
    let doc = h.projected_line(DOC, None);
    assert_eq!(h.grep_lines(DOC), (json!(doc), json!(doc + 3)));
    // The top-level `source_line` is the projected line; the stored record keeps the stale
    // imported value.
    let read = h.ok("read_symbol", json!({ "symbol_id": FETCH }));
    assert_eq!(read["symbol"]["source_line"], json!(FETCH_LINE), "{read}");
}

/// Fresh stores for the committed-edit cases: each runs on both backends.
fn stores() -> [Box<dyn ObjectStore>; 2] {
    [
        Box::new(MemoryStore::new()),
        Box::new(SqliteStore::open_in_memory(8).unwrap()),
    ]
}

#[test]
fn memory_store_reports_exact_git_lines_until_the_container_is_edited() {
    exact_git_lines_until_edited(Box::new(MemoryStore::new()));
}

#[test]
fn sqlite_store_reports_exact_git_lines_until_the_container_is_edited() {
    exact_git_lines_until_edited(Box::new(SqliteStore::open_in_memory(8).unwrap()));
}

#[test]
fn committed_delete_or_create_switches_to_projected_lines() {
    // Deleting `fetchProjectAssets` leaves `loadConfig` at `sym_ver == 0`; the container's bumped
    // `order_ver` still marks it as edited.
    for store in stores() {
        let mut h = Harness::new(store);
        let tx = h.begin();
        h.ok("delete_symbol", json!({ "tx_id": tx, "symbol_id": FETCH }));
        assert_eq!(h.read_line(LOAD, Some(tx)), json!(7));
        h.commit(tx);
        assert_eq!(h.projected_line(LOAD, None), 7);
        assert_eq!(h.read_line(LOAD, None), json!(7));
    }

    // An imports-only edit switches the tx reads, but once committed it bumps neither the
    // container's `order_ver` nor any member's `sym_ver`, so `main` keeps reporting the Git
    // line (still exact for the unchanged Git file). Known limitation of the read-time check.
    for store in stores() {
        let mut h = Harness::new(store);
        let tx = h.begin();
        h.ok(
            "update_container_imports",
            json!({ "tx_id": tx, "container_id": CTR, "add": ["import { m6 } from \"./m6\";"] }),
        );
        assert_eq!(h.read_line(LOAD, Some(tx)), json!(8));
        h.commit(tx);
        assert_eq!(h.projected_line(LOAD, None), 8);
        assert_eq!(h.read_line(LOAD, None), json!(LOAD_LINE));
    }

    // Creating a symbol in a pristine container.
    for store in stores() {
        let mut h = Harness::new(store);
        let tx = h.begin();
        h.ok(
            "create_symbol",
            json!({
                "tx_id": tx,
                "container_id": CTR,
                "symbol_id": NEW,
                "display_name": "newHelper",
                "kind": "function",
                "namespace": "value",
                "body": "function newHelper() {\n  return 2;\n}",
                "before_symbol_id": LOAD,
            }),
        );
        let staged = h.projected_line(LOAD, Some(tx));
        assert_eq!(staged, 11);
        assert_eq!(h.read_line(LOAD, Some(tx)), json!(staged));
        h.commit(tx);
        assert_eq!(h.projected_line(LOAD, None), 11);
        assert_eq!(h.read_line(LOAD, None), json!(11));
        assert_eq!(h.projected_line(NEW, None), 7);
        assert_eq!(h.read_line(NEW, None), json!(7));
    }
}

#[test]
fn source_line_round_trips_and_is_never_hashed() {
    let with = imported(FETCH, "f", 2, "f()", Some(FETCH_LINE), &[LOAD]);
    let legacy = imported(FETCH, "f", 2, "f()", None, &[LOAD]);
    assert_eq!(with.source_line, Some(47));
    assert_eq!(legacy.source_line, None);
    assert_eq!(with.body_hash, legacy.body_hash);
    assert_eq!(with.version_hash, legacy.version_hash);
    assert_eq!(with.contract, legacy.contract);
    assert_eq!(root(true).snapshot_id, root(false).snapshot_id);

    // Legacy records re-serialize byte-identically (no `source_line` key).
    let legacy_json = serde_json::to_value(&legacy).unwrap();
    assert!(legacy_json.get("source_line").is_none(), "{legacy_json}");
    assert_eq!(
        serde_json::to_value(&with).unwrap()["source_line"],
        json!(47)
    );
    let back: SymbolVersion = serde_json::from_value(serde_json::to_value(&with).unwrap()).unwrap();
    assert_eq!(back, with);

    // Snapshot identity excludes `source_line`: re-putting identical content into a database
    // that already holds it (here: a pre-#69 import) yields the same snapshot id. Read back
    // after reopening, past the in-process cache.
    let path = std::env::temp_dir().join(format!("sace-srcline-69-{}.db", std::process::id()));
    let cleanup = |p: &std::path::Path| {
        for ext in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{ext}", p.display()));
        }
    };
    cleanup(&path);
    let id = {
        let mut store = SqliteStore::open(&path, 8).unwrap();
        let id = store.put_snapshot(root(false)).unwrap();
        assert_eq!(store.put_snapshot(root(true)).unwrap(), id);
        id
    };
    let kept = SqliteStore::open(&path, 8)
        .unwrap()
        .get_snapshot(&id)
        .unwrap();
    cleanup(&path);
    assert_eq!(kept.symbols[FETCH].source_line, None);
}
