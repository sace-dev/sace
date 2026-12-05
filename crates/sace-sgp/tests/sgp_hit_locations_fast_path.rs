//! Issue #75: `search_symbols` / `grep_graph` / `callers` / `read_symbol` locate hits WITHOUT a
//! closure load or an adapter projection (an IPC round trip for out-of-process adapters such as
//! `adapters/ts`) while every hit already carries its exact Git line (`source_line`) on a
//! container untouched since import. Hits lacking a `source_line`, and containers SACE edited,
//! still project, so every reported line stays exact.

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
use std::sync::atomic::{AtomicUsize, Ordering};

/// Toy language whose projection is `imports`, a blank line, then the live members in
/// `(order_rank, symbol_id)` order separated by blank lines, with an exact symbol map. Counts
/// every `project_container` call.
#[derive(Default)]
struct CountingToy {
    projections: AtomicUsize,
}

impl LanguageAdapter for CountingToy {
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
        self.projections.fetch_add(1, Ordering::SeqCst);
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

/// One server over one store, reading through a [`CountingToy`].
struct Harness {
    server: SgpServer,
    store: Box<dyn ObjectStore>,
    adapter: CountingToy,
}

impl Harness {
    /// Imported with Git lines (`source_line`) on every member.
    const LINED: &str = "ctr_src_lined";
    /// Imported by an adapter that reports no `source_line`.
    const LEGACY: &str = "ctr_src_legacy";
    const LOAD: &str = "sym_load_config";
    const FETCH: &str = "sym_fetch_project_assets";
    const OLD: &str = "sym_legacy_helper";
    const LOAD_LINE: u64 = 31;
    const FETCH_LINE: u64 = 47;
    const READS: [&str; 4] = ["search_symbols", "grep_graph", "callers", "read_symbol"];

    /// A function record exactly as an adapter's JSON reaches the server.
    fn imported(ctr: &str, sid: &str, name: &str, body: &str, line: Option<u64>) -> SymbolVersion {
        let calls: &[&str] = if sid == Self::LOAD {
            &[]
        } else {
            &[Self::LOAD]
        };
        let refs: Vec<Value> = calls
            .iter()
            .map(|to| json!({ "to": to, "kind": "Calls" }))
            .collect();
        let rank = u64::from(sid == Self::FETCH) + 1;
        let mut record = json!({
            "symbol_id": sid,
            "alive": true,
            "language": "toy",
            "kind": "function",
            "display_name": name,
            "namespace": "value",
            "container_id": ctr,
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

    /// `src/lined.ts` (`loadConfig` on Git line 31, its caller `fetchProjectAssets` on 47) and
    /// `src/legacy.ts` (`legacyHelper`, also calling `loadConfig`, without a `source_line`), each
    /// behind five imports.
    fn root() -> Snapshot {
        let syms = [
            Self::imported(
                Self::LINED,
                Self::LOAD,
                "loadConfig",
                "function loadConfig() {\n  return 1;\n}",
                Some(Self::LOAD_LINE),
            ),
            Self::imported(
                Self::LINED,
                Self::FETCH,
                "fetchProjectAssets",
                "export function fetchProjectAssets() {\n  return loadConfig();\n}",
                Some(Self::FETCH_LINE),
            ),
            Self::imported(
                Self::LEGACY,
                Self::OLD,
                "legacyHelper",
                "export function legacyHelper() {\n  return loadConfig() + 1;\n}",
                None,
            ),
        ];
        let container = |cid: &str, path: &str, members: &[&str]| {
            let mut c = Container::new(cid, "toy", "module", path, false);
            c.members = members.iter().map(ToString::to_string).collect();
            c.external_imports = (1..=5)
                .map(|i| format!("import {{ m{i} }} from \"./m{i}\";"))
                .collect();
            c.rehash();
            (cid.to_string(), c)
        };
        Snapshot::from_maps(
            syms.into_iter()
                .map(|sv| (sv.symbol_id.clone(), sv))
                .collect(),
            BTreeMap::from([
                container(Self::LINED, "src/lined.ts", &[Self::LOAD, Self::FETCH]),
                container(Self::LEGACY, "src/legacy.ts", &[Self::OLD]),
            ]),
        )
    }

    /// `main` -> a root commit of [`Self::root`] in `store`.
    fn new(mut store: Box<dyn ObjectStore>) -> Self {
        let snap = store.put_snapshot(Self::root()).unwrap();
        let commit = Commit::new(vec![], snap, "system", 0, BTreeSet::new());
        let cid = store.put_commit(commit).unwrap();
        store.cas_ref("main", None, cid).unwrap();
        Self {
            server: SgpServer::new(3, 64),
            store,
            adapter: CountingToy::default(),
        }
    }

    fn ok(&mut self, tool: &str, params: Value) -> Value {
        let resp = self.server.handle(
            self.store.as_mut(),
            &self.adapter,
            &ToolRequest {
                session_id: "agent".into(),
                tool: tool.into(),
                params,
            },
        );
        assert!(resp.ok, "{tool} failed: {}", resp.result);
        resp.result
    }

    /// `(source_line of sid, project_container calls)` of one location-reporting read at `main`.
    fn locate(&mut self, tool: &str, sid: &str) -> (Value, usize) {
        let (name, needle) = match sid {
            Self::FETCH => ("fetchProjectAssets", "return loadConfig();"),
            _ => ("legacyHelper", "return loadConfig() + 1;"),
        };
        let (params, list) = match tool {
            "search_symbols" => (json!({ "query": name }), "matches"),
            "grep_graph" => (json!({ "pattern": needle }), "hits"),
            "callers" => (json!({ "symbol_id": Self::LOAD }), "callers"),
            _ => (json!({ "symbol_id": sid }), ""),
        };
        self.adapter.projections.store(0, Ordering::SeqCst);
        let res = self.ok(tool, params);
        let calls = self.adapter.projections.swap(0, Ordering::SeqCst);
        let line = if list.is_empty() {
            res["source_line"].clone()
        } else {
            let hits = res[list].as_array().unwrap();
            let hit = hits.iter().find(|h| h["symbol_id"] == json!(sid));
            hit.unwrap_or_else(|| panic!("{tool}: no hit {sid}: {res}"))["source_line"].clone()
        };
        (line, calls)
    }

    /// Exact 1-based line of `sid` in its projected file at `main`.
    fn projected_line(&mut self, cid: &str, sid: &str) -> u64 {
        let res = self.ok(
            "read_container",
            json!({ "container_id": cid, "bodies": true }),
        );
        let path = res["path"].as_str().unwrap().to_string();
        let text = res["files"][&path].as_str().unwrap();
        let entry = res["maps"][&path]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["symbol_id"] == json!(sid))
            .unwrap_or_else(|| panic!("{sid} not in maps: {res}"));
        let start = usize::try_from(entry["start_byte"].as_u64().unwrap()).unwrap();
        let newlines = text.as_bytes()[..start].iter().filter(|b| **b == b'\n');
        1 + u64::try_from(newlines.count()).unwrap()
    }

    /// The whole issue #75 scenario on one store.
    fn zero_projection_until_needed(store: Box<dyn ObjectStore>) {
        let mut h = Self::new(store);

        // Pristine containers whose hits all carry a Git line: zero projections, exact Git
        // lines. (`callers` of `loadConfig` also lists `legacyHelper`, whose container alone
        // projects.)
        for tool in Self::READS {
            let expected_calls = usize::from(tool == "callers");
            assert_eq!(
                h.locate(tool, Self::FETCH),
                (json!(Self::FETCH_LINE), expected_calls),
                "{tool} on a pristine lined container must not project it"
            );
        }
        let read = h.ok("read_symbol", json!({ "symbol_id": Self::LOAD }));
        assert_eq!(read["source_line"], json!(Self::LOAD_LINE), "{read}");
        assert_eq!(h.adapter.projections.swap(0, Ordering::SeqCst), 0);

        // A hit without a `source_line` still projects its container (exact projected line).
        let legacy_line = h.projected_line(Self::LEGACY, Self::OLD);
        for tool in Self::READS {
            let (line, calls) = h.locate(tool, Self::OLD);
            assert_eq!(line, json!(legacy_line), "{tool} legacy line");
            assert!(
                calls > 0,
                "{tool} must project a container lacking source_line"
            );
        }

        // Once SACE edits the lined container, its stored Git lines are stale: project again.
        let tx = h.ok("begin_tx", json!({}))["tx_id"].as_u64().unwrap();
        h.ok(
            "write_symbol",
            json!({
                "tx_id": tx,
                "symbol_id": Self::LOAD,
                "body": "function loadConfig() {\n  const a = 1;\n  const b = 2;\n  return a + b;\n}",
            }),
        );
        let res = h.ok("commit", json!({ "tx_id": tx }));
        assert!(res["commit_id"].is_string(), "{res}");
        let projected = h.projected_line(Self::LINED, Self::FETCH);
        assert_ne!(projected, Self::FETCH_LINE);
        for tool in Self::READS {
            let (line, calls) = h.locate(tool, Self::FETCH);
            assert_eq!(line, json!(projected), "{tool} after commit");
            assert!(calls > 0, "{tool} must project an edited container");
        }
    }
}

#[test]
fn imported_hits_are_located_without_projecting_on_both_stores() {
    Harness::zero_projection_until_needed(Box::new(MemoryStore::new()));
    Harness::zero_projection_until_needed(Box::new(SqliteStore::open_in_memory(8).unwrap()));
}
